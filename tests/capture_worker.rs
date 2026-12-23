use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::{fd::AsRawFd, unix::net::UnixListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DEADLINE: Duration = Duration::from_secs(4);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!("hc-{}-{nonce:x}", std::process::id()));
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

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct FakeSelector(Option<(u32, u64)>);

impl FakeSelector {
    fn track(&mut self, pid: u32) -> Result<()> {
        let (state, start) = process_identity(pid)?;
        ensure!(
            state != 'Z',
            "fake selector exited before cleanup could be tracked"
        );
        self.0 = Some((pid, start));
        Ok(())
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for FakeSelector {
    fn drop(&mut self) {
        if let Some((pid, start)) = self.0
            && process_identity(pid)
                .is_ok_and(|(state, current_start)| state != 'Z' && current_start == start)
        {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    }
}

struct PanelServer {
    requests: mpsc::Receiver<Vec<Value>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl PanelServer {
    fn new(socket: &Path) -> Result<Self> {
        let listener = UnixListener::bind(socket)?;
        listener.set_nonblocking(true)?;
        let (send, requests) = mpsc::channel();
        let thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(6);
            let mut seen = Vec::new();
            while seen.len() < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stream
                            .set_read_timeout(Some(Duration::from_secs(1)))
                            .is_err()
                            || stream
                                .set_write_timeout(Some(Duration::from_secs(1)))
                                .is_err()
                        {
                            break;
                        }
                        let mut line = String::new();
                        let Ok(reader) = stream.try_clone() else {
                            break;
                        };
                        if BufReader::new(reader).read_line(&mut line).is_err() {
                            break;
                        }
                        let request: Value = match serde_json::from_str(&line) {
                            Ok(request) => request,
                            Err(_) => break,
                        };
                        let reply = match request["command"].as_str() {
                            Some("suspend") => {
                                json!({"ok":true,"token":"0123456789abcdef0123456789abcdef"})
                            }
                            Some("resume") => json!({"ok":true}),
                            _ => json!({"ok":false}),
                        };
                        if writeln!(stream, "{reply}").is_err() {
                            break;
                        }
                        seen.push(request);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            let _ = send.send(seen);
        });
        Ok(Self {
            requests,
            thread: Some(thread),
        })
    }

    fn finish(mut self) -> Result<Vec<Value>> {
        let requests = self
            .requests
            .recv_timeout(Duration::from_secs(7))
            .context("panel did not receive suspend and resume requests")?;
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("panel server panicked"))?;
        }
        Ok(requests)
    }
}

impl Drop for PanelServer {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_line(child: &mut Child, timeout: Duration) -> Result<String> {
    let fd = child.stdout.as_ref().context("worker stdout")?.as_raw_fd();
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
            anyhow::bail!("Capture worker closed stdout before emitting a line")
        }
    }
    anyhow::bail!("Capture worker did not emit a line before the deadline")
}

fn wait_exit(child: &mut Child, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!("Capture worker did not exit before the deadline")
}

fn process_identity(pid: u32) -> Result<(char, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let fields = stat.rsplit_once(')').context("malformed process stat")?.1;
    let mut fields = fields.split_whitespace();
    let state = fields
        .next()
        .and_then(|state| state.chars().next())
        .context("missing process state")?;
    let start = fields
        .nth(19)
        .context("missing process start time")?
        .parse()?;
    Ok((state, start))
}

fn find_executable(name: &str) -> Result<PathBuf> {
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    anyhow::bail!("Could not find {name} on the test PATH")
}

#[test]
fn sigterm_reaps_a_blocked_region_selector_and_resumes_private_panel() -> Result<()> {
    let temp = TempDir::new()?;
    let home = temp.path().join("home");
    let bin = temp.path().join("bin");
    let runtime = temp.path().join("runtime");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&runtime)?;
    let pid_file = temp.path().join("selector.pid");
    let sleep = find_executable("sleep")?;
    let shell = find_executable("sh")?;
    let selector = bin.join("slurp");
    fs::write(
        &selector,
        format!(
            "#!{}\nprintf '%s\\n' \"$$\" > \"$SELECTOR_PID_FILE\"\nexec \"$SELECTOR_SLEEP\" 60\n",
            shell.display()
        ),
    )?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&selector, fs::Permissions::from_mode(0o700))?;
    for command in ["grim", "wl-copy"] {
        let fake = bin.join(command);
        fs::write(&fake, format!("#!{}\nexit 1\n", shell.display()))?;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700))?;
    }
    let mut fake_selector = FakeSelector::default();

    let socket = runtime.join("panel.sock");
    let panel = PanelServer::new(&socket)?;
    let mut process = Worker(
        Command::new(env!("CARGO_BIN_EXE_hearth-capture"))
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", temp.path().join("cache"))
            .env("XDG_PICTURES_DIR", temp.path().join("pictures"))
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("HEARTH_PANEL_CONTROL", &socket)
            .env("SELECTOR_PID_FILE", &pid_file)
            .env("SELECTOR_SLEEP", &sleep)
            .env("PATH", &bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let worker = &mut process.0;
    let snapshot: Value = serde_json::from_str(&read_line(worker, DEADLINE)?)?;
    ensure!(
        snapshot["service"] == "capture",
        "unexpected initial snapshot"
    );
    writeln!(
        worker.stdin.as_mut().context("worker stdin")?,
        "{}",
        json!({"type":"action","request_id":"region-stop","action":"capture_region"})
    )?;
    let started: Value = serde_json::from_str(&read_line(worker, DEADLINE)?)?;
    ensure!(
        started["status"] == "started",
        "capture action did not start"
    );

    let deadline = Instant::now() + DEADLINE;
    let selector_pid = loop {
        // The file exists before the selector has written its pid.
        if let Ok(pid) = fs::read_to_string(&pid_file)
            .unwrap_or_default()
            .trim()
            .parse::<u32>()
        {
            break pid;
        }
        ensure!(Instant::now() < deadline, "fake selector did not start");
        thread::sleep(Duration::from_millis(10));
    };
    fake_selector.track(selector_pid)?;
    let deadline = Instant::now() + DEADLINE;
    loop {
        if process_identity(selector_pid).is_ok_and(|(state, _)| state != 'Z')
            && fs::read_to_string(format!("/proc/{selector_pid}/comm"))
                .is_ok_and(|name| name.trim() == "sleep")
        {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "fake selector did not remain blocked"
        );
        thread::sleep(Duration::from_millis(10));
    }

    ensure!(
        unsafe { libc::kill(worker.id() as i32, libc::SIGTERM) } == 0,
        "could not signal capture worker"
    );
    wait_exit(worker, DEADLINE)?;
    ensure!(
        !Path::new(&format!("/proc/{selector_pid}")).exists(),
        "capture worker left its selector child unreaped"
    );
    fake_selector.disarm();

    let requests = panel.finish()?;
    ensure!(
        requests.len() == 2,
        "panel did not receive both lease requests"
    );
    ensure!(
        requests[0]["command"] == "suspend",
        "panel was not suspended"
    );
    ensure!(requests[1]["command"] == "resume", "panel was not resumed");
    ensure!(
        requests[1]["token"] == "0123456789abcdef0123456789abcdef",
        "panel resume used the wrong token"
    );
    Ok(())
}
