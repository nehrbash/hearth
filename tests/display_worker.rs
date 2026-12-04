use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const WAIT: Duration = Duration::from_secs(5);
const INITIAL_MONITORS: &str = r#"[{"name":"DP-1","description":"Alpha Display, Example Inc.","width":1920,"height":1080,"refreshRate":60.0,"x":0,"y":0,"scale":1.0,"transform":0,"currentFormat":"XRGB8888","availableModes":["1920x1080@60Hz"]},{"name":"DP-2","description":"Zulu Display, Example Inc.","width":1280,"height":720,"refreshRate":60.0,"x":1920,"y":0,"scale":1.0,"transform":0,"currentFormat":"XRGB8888","availableModes":["1280x720@60Hz"]}]"#;
const PREVIEW_MONITORS: &str = r#"[{"name":"DP-1","description":"Alpha Display, Example Inc.","width":1920,"height":1080,"refreshRate":60.0,"x":0,"y":0,"scale":1.25,"transform":0,"currentFormat":"XRGB8888","availableModes":["1920x1080@60Hz"]},{"name":"DP-2","description":"Zulu Display, Example Inc.","width":1280,"height":720,"refreshRate":60.0,"x":1920,"y":0,"scale":1.0,"transform":0,"currentFormat":"XRGB8888","availableModes":["1280x720@60Hz"]}]"#;
const ORIGINAL_CONFIG: &[u8] = b"hl.monitor({ output = \"desc:Alpha Display\", vrr = 2 })\nhl.monitor({ output = \"desc:Zulu Display\", vrr = 3 })\n";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!(
            "hearth-display-worker-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

impl ChildGuard {
    fn kill(&mut self) -> Result<()> {
        if self.0.try_wait()?.is_none() {
            self.0.kill()?;
        }
        wait_exit(&mut self.0, WAIT)
    }
}

struct Fixture {
    _temp: TempDir,
    home: PathBuf,
    config_home: PathBuf,
    runtime: PathBuf,
    bin: PathBuf,
    monitor_config: PathBuf,
    command_log: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = TempDir::new()?;
        let home = temp.path().join("home");
        let config_home = temp.path().join("config");
        let runtime = temp.path().join("runtime");
        let bin = temp.path().join("bin");
        for path in [
            &home,
            &config_home,
            &runtime,
            &bin,
            &config_home.join("hypr"),
        ] {
            fs::create_dir_all(path)?;
        }
        let monitor_config = config_home.join("hypr/monitors-generated.lua");
        fs::write(&monitor_config, ORIGINAL_CONFIG)?;
        let command_log = temp.path().join("hyprctl.log");
        let hyprctl = bin.join("hyprctl");
        let shell = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|directory| directory.join("sh"))
            .find(|path| path.is_file())
            .context("Could not find sh on the test PATH")?;
        fs::write(
            &hyprctl,
            format!(
                "#!{}\n{}",
                shell.display(),
                r##"
printf '%s\n' "$*" >> "$COMMAND_LOG"
if [ "$1" = "instances" ]; then
  printf '%s\n' '[{"instance":"test_instance","wl_socket":"wayland-test"}]'
  exit 0
fi
if [ "$1" = "-i" ]; then shift 2; fi
case "$1" in
  monitors)
    preview=0
    while IFS= read -r line; do
      case "$line" in *"scale = 1.25"*) preview=1 ;; esac
    done < "$MONITOR_CONFIG"
    if [ "$preview" -eq 1 ]; then
      printf '%s\n' "$PREVIEW_MONITORS"
    else
      printf '%s\n' "$INITIAL_MONITORS"
    fi
    ;;
  reload|eval) : ;;
  *) exit 2 ;;
esac
"##
            ),
        )?;
        fs::set_permissions(&hyprctl, fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            _temp: temp,
            home,
            config_home,
            runtime,
            bin,
            monitor_config,
            command_log,
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hearth-display"));
        command
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("WAYLAND_DISPLAY", "wayland-test")
            .env("PATH", &self.bin)
            .env("MONITOR_CONFIG", &self.monitor_config)
            .env("COMMAND_LOG", &self.command_log)
            .env("INITIAL_MONITORS", INITIAL_MONITORS)
            .env("PREVIEW_MONITORS", PREVIEW_MONITORS);
        command
    }

    fn start_editor(&self) -> Result<ChildGuard> {
        Ok(ChildGuard(
            self.command()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?,
        ))
    }

    fn start_watcher(&self) -> Result<ChildGuard> {
        Ok(ChildGuard(
            self.command()
                .arg("--watch-recovery")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        ))
    }

    fn log(&self) -> Result<String> {
        Ok(fs::read_to_string(&self.command_log).unwrap_or_default())
    }
}

fn read_line(child: &mut Child, timeout: Duration) -> Result<String> {
    let fd = child
        .stdout
        .as_ref()
        .context("display worker stdout")?
        .as_raw_fd();
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    while Instant::now() < deadline {
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(1, 100) as i32;
        if unsafe { libc::poll(&mut descriptor, 1, wait) } <= 0 {
            continue;
        }
        let count = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
        if count == 1 {
            bytes.push(byte[0]);
            if byte[0] == b'\n' {
                return Ok(String::from_utf8(bytes)?);
            }
        } else if count == 0 {
            anyhow::bail!("Display worker closed stdout before emitting a line")
        }
    }
    anyhow::bail!("Display worker did not emit a line before the deadline")
}

fn wait_exit(child: &mut Child, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!("Display worker did not exit before the deadline")
}

fn wait_until(
    mut ready: impl FnMut() -> Result<bool>,
    timeout: Duration,
    message: &str,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if ready()? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!("{message}")
}

fn preview(editor: &mut ChildGuard, fixture: &Fixture) -> Result<Vec<u8>> {
    let snapshot: Value = serde_json::from_str(&read_line(&mut editor.0, WAIT)?)?;
    ensure!(
        snapshot["service"] == "display",
        "unexpected initial snapshot"
    );
    ensure!(
        snapshot["status"] == "available",
        "display service is unavailable"
    );
    let state = snapshot["state"].clone();
    let generation = state["generation"]
        .as_u64()
        .context("snapshot generation")?;
    let mut configs = state["monitors"]
        .as_array()
        .context("snapshot monitor list")?
        .iter()
        .map(|monitor| monitor["config"].clone())
        .collect::<Vec<_>>();
    ensure!(configs.len() == 2, "expected two fixture monitors");
    configs[0]["scale"] = json!(1.25);
    let request = json!({
        "type":"action",
        "request":{
            "request_id":"preview-lifecycle",
            "owner":"test_instance",
            "generation":generation,
            "action":{"action":"preview","configs":configs}
        }
    });
    writeln!(
        editor.0.stdin.as_mut().context("display worker stdin")?,
        "{request}"
    )?;
    loop {
        let value: Value = serde_json::from_str(&read_line(&mut editor.0, WAIT)?)?;
        if value["type"] == "result" && value["request_id"] == "preview-lifecycle" {
            ensure!(
                value["status"] == "previewing",
                "display preview failed: {value}"
            );
            break;
        }
    }
    let preview_file = fs::read(&fixture.monitor_config)?;
    let text = std::str::from_utf8(&preview_file)?;
    ensure!(
        text.contains("scale = 1.25"),
        "preview config was not written"
    );
    ensure!(
        text.contains("vrr = 2") && text.contains("vrr = 3"),
        "preview did not preserve VRR policies"
    );
    Ok(preview_file)
}

fn wait_for_recovery(fixture: &Fixture) -> Result<()> {
    wait_until(
        || {
            Ok(fs::read(&fixture.monitor_config)
                .is_ok_and(|bytes| bytes.as_slice() == ORIGINAL_CONFIG))
        },
        WAIT,
        "recovery watcher did not restore the original monitor config",
    )?;
    wait_until(
        || {
            Ok(fixture
                .log()?
                .lines()
                .filter(|line| *line == "-i test_instance reload")
                .count()
                >= 2)
        },
        WAIT,
        "recovery watcher did not reload Hyprland",
    )?;
    let journal = fixture
        .monitor_config
        .with_file_name("monitors-generated.lua.hearth-recovery");
    wait_until(
        || Ok(!journal.exists()),
        WAIT,
        "recovery watcher did not clear the journal",
    )
}

#[test]
fn watcher_recovers_a_crashed_preview_started_after_the_crash() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut editor = fixture.start_editor()?;
    let _preview_file = preview(&mut editor, &fixture)?;
    editor.kill()?;
    let journal = fixture
        .monitor_config
        .with_file_name("monitors-generated.lua.hearth-recovery");
    ensure!(
        journal.is_file(),
        "SIGKILL did not leave a recovery journal"
    );

    let mut watcher = fixture.start_watcher()?;
    wait_for_recovery(&fixture)?;
    watcher.kill()?;
    Ok(())
}

#[test]
fn watcher_waits_for_the_editor_lock_before_recovering() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut editor = fixture.start_editor()?;
    let preview_file = preview(&mut editor, &fixture)?;
    let mut watcher = fixture.start_watcher()?;

    wait_until(
        || {
            Ok(fixture
                .log()?
                .lines()
                .filter(|line| *line == "instances -j")
                .count()
                >= 2)
        },
        WAIT,
        "recovery watcher did not discover the private compositor",
    )?;
    thread::sleep(Duration::from_millis(1200));
    ensure!(
        fs::read(&fixture.monitor_config)? == preview_file,
        "watcher changed a preview while the editor lock was held"
    );
    ensure!(
        fixture
            .monitor_config
            .with_file_name("monitors-generated.lua.hearth-recovery")
            .is_file(),
        "watcher cleared the journal while the editor lock was held"
    );
    ensure!(
        fixture
            .log()?
            .lines()
            .filter(|line| *line == "-i test_instance reload")
            .count()
            == 1,
        "watcher reloaded Hyprland while the editor lock was held"
    );

    editor.kill()?;
    wait_for_recovery(&fixture)?;
    watcher.kill()?;
    Ok(())
}
