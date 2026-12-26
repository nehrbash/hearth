//! The animated wallpaper: an `mpvpaper` child of `hearth-wallpaper`.

use serde_json::Value;
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    os::unix::{net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// How long the old process gets to release its layer surfaces.
const RELEASE: Duration = Duration::from_millis(150);
/// A child alive this long is taken to be painting.
const SETTLE: Duration = Duration::from_secs(1);
/// A child that lived this long starts the backoff over.
const STABLE: Duration = Duration::from_secs(30);
const MAX_SETTINGS: u64 = 1024 * 1024;

/// What the settings file asks to have played.
#[derive(Clone, Debug, PartialEq)]
pub struct Video {
    pub path: PathBuf,
    /// Output names; every output when empty.
    pub outputs: Vec<String>,
    pub speed: f64,
}

impl Video {
    pub fn covers(&self, output: Option<&str>) -> bool {
        self.outputs.is_empty()
            || self
                .outputs
                .iter()
                .any(|name| Some(name.as_str()) == output)
    }

    /// Whether `other` needs a different process; speed alone does not.
    fn same_process(&self, other: &Self) -> bool {
        self.path == other.path && self.outputs == other.outputs
    }
}

/// The video named by the object at `pointer`, with members `path`, `output`
/// (space-separated names, empty for all), `speed` and `enabled`.
pub fn parse(document: &Value, pointer: &str, home: Option<&OsStr>) -> Option<Video> {
    let object = document.pointer(pointer)?.as_object()?;
    if object.get("enabled") == Some(&Value::Bool(false)) {
        return None;
    }
    let path = object.get("path")?.as_str()?;
    if path.is_empty() || path.chars().any(char::is_control) {
        return None;
    }
    let path = match path.strip_prefix("~/") {
        Some(rest) => Path::new(home?).join(rest),
        None => PathBuf::from(path),
    };
    if !path.is_absolute() {
        return None;
    }
    let output = object.get("output").and_then(Value::as_str).unwrap_or("");
    let named: Vec<_> = output.split_whitespace().collect();
    let outputs: Vec<String> = named
        .iter()
        .filter(|name| {
            !name.starts_with('-')
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .map(|name| (*name).to_owned())
        .collect();
    // An unusable list must not widen to every output.
    if outputs.is_empty() && !named.is_empty() {
        return None;
    }
    let speed = object
        .get("speed")
        .and_then(Value::as_f64)
        .filter(|speed| speed.is_finite())
        .map_or(1.0, |speed| speed.clamp(0.01, 100.0));
    Some(Video {
        path,
        outputs,
        speed,
    })
}

/// The settings file, re-read on each poll.
pub struct Source {
    file: PathBuf,
    pointer: String,
    last: Option<Video>,
}

impl Source {
    pub fn new(file: PathBuf, pointer: String) -> Self {
        Self {
            file,
            pointer,
            last: None,
        }
    }

    /// A file caught half written keeps the previous answer; a missing one
    /// means no video.
    pub fn poll(&mut self) -> Option<&Video> {
        let mut text = Vec::new();
        match fs::File::open(&self.file) {
            Ok(file) => {
                if file.take(MAX_SETTINGS).read_to_end(&mut text).is_ok()
                    && let Ok(document) = serde_json::from_slice(&text)
                {
                    let home = std::env::var_os("HOME");
                    self.last = parse(&document, &self.pointer, home.as_deref());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.last = None,
            Err(_) => {}
        }
        self.last.as_ref()
    }

    /// [`Source::poll`] without the `connected` outputs whose own
    /// `monitors/NAME/shell.json`, beside the settings file, has `enabled` false.
    pub fn poll_for(&mut self, connected: &[String]) -> Option<Video> {
        let file = self.file.clone();
        let pointer = self.pointer.clone();
        restrict(self.poll()?, connected, |output| {
            opted_out(&file, &pointer, output)
        })
    }
}

fn opted_out(settings: &Path, pointer: &str, output: &str) -> bool {
    // The name becomes a path component.
    if matches!(output, "" | "." | "..") || output.contains('/') {
        return false;
    }
    let Some(directory) = settings.parent() else {
        return false;
    };
    let mut text = Vec::new();
    let read = fs::File::open(directory.join("monitors").join(output).join("shell.json"))
        .and_then(|file| file.take(MAX_SETTINGS).read_to_end(&mut text));
    read.is_ok()
        && serde_json::from_slice::<Value>(&text).is_ok_and(|document| {
            document
                .pointer(pointer)
                .and_then(|video| video.get("enabled"))
                == Some(&Value::Bool(false))
        })
}

/// Names the remaining outputs only when one opts out, so that the player
/// otherwise keeps following every output.
fn restrict(
    video: &Video,
    connected: &[String],
    opted_out: impl Fn(&str) -> bool,
) -> Option<Video> {
    let covered: Vec<&String> = connected
        .iter()
        .filter(|name| video.covers(Some(name.as_str())))
        .collect();
    let mut kept: Vec<String> = covered
        .iter()
        .filter(|name| !opted_out(name))
        .map(|name| (*name).clone())
        .collect();
    if kept.len() == covered.len() {
        return Some(video.clone());
    }
    kept.sort();
    (!kept.is_empty()).then(|| Video {
        outputs: kept,
        ..video.clone()
    })
}

/// `-p -a FULL` pauses only under a real fullscreen window; `MAX` would stop
/// under any tiled one.
pub fn arguments(video: &Video, socket: Option<&Path>) -> Vec<OsString> {
    let mut options = format!(
        "speed={} no-config no-audio loop-file=inf hwdec=auto-safe \
         video-sync=display-resample panscan=1.0 msg-level=all=warn",
        video.speed
    );
    if let Some(socket) = socket.and_then(Path::to_str) {
        options.push_str(" input-ipc-server=");
        options.push_str(socket);
    }
    let outputs = if video.outputs.is_empty() {
        "*".to_owned()
    } else {
        video.outputs.join(" ")
    };
    let mut arguments: Vec<OsString> = ["-p", "-a", "FULL", "-l", "background", "-o"]
        .map(OsString::from)
        .into();
    arguments.extend([options.into(), outputs.into(), video.path.clone().into()]);
    arguments
}

/// The wait after the `failures`th early exit in a row, counting from 0.
pub fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs((1 << failures.min(5)).min(30))
}

struct Running {
    child: Child,
    started: Instant,
    /// The speed the process is known to play at.
    speed: f64,
}

/// Keeps one player process matching the wanted video.
pub struct Supervisor {
    program: OsString,
    socket: Option<PathBuf>,
    target: Option<Video>,
    running: Option<Running>,
    ipc: Option<UnixStream>,
    failures: u32,
    not_before: Option<Instant>,
}

impl Supervisor {
    pub fn new(program: OsString, socket: Option<PathBuf>) -> Self {
        // mpvpaper splits its options on spaces.
        let socket = socket.filter(|path| path.to_str().is_some_and(|text| !text.contains(' ')));
        Self {
            program,
            socket,
            target: None,
            running: None,
            ipc: None,
            failures: 0,
            not_before: None,
        }
    }

    /// The video on screen, once its process has had time to map.
    pub fn shown(&self, now: Instant) -> Option<&Video> {
        let running = self.running.as_ref()?;
        (now.saturating_duration_since(running.started) >= SETTLE)
            .then_some(self.target.as_ref())
            .flatten()
    }

    /// Replaces the process: `mpvpaper` cannot follow an output changing mode,
    /// scale or position.
    pub fn restart(&mut self, now: Instant) {
        if self.stop() {
            self.not_before = Some(now + RELEASE);
        }
    }

    pub fn tick(&mut self, wanted: Option<&Video>, now: Instant) {
        self.reap(now);
        let replaced = match (&self.target, wanted) {
            (Some(old), Some(new)) => !old.same_process(new),
            (None, None) => false,
            _ => true,
        };
        if replaced {
            self.failures = 0;
            self.not_before = self.stop().then(|| now + RELEASE);
            if let Some(video) = wanted
                && !video.path.is_file()
            {
                eprintln!("hearth-wallpaper: no video at {}", video.path.display());
            }
        }
        self.target = wanted.cloned();
        let Some(video) = wanted else {
            return;
        };
        if self.running.is_some() {
            self.set_speed(video.speed);
        } else if self.not_before.is_none_or(|at| now >= at) && video.path.is_file() {
            self.start(video, now);
        }
    }

    fn start(&mut self, video: &Video, now: Instant) {
        if let Some(socket) = &self.socket {
            let _ = fs::remove_file(socket);
        }
        let parent = std::process::id();
        let mut command = Command::new(&self.program);
        command
            .args(arguments(video, self.socket.as_deref()))
            .stdin(Stdio::null());
        // SAFETY: only async-signal-safe calls run between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                    return Err(io::Error::last_os_error());
                }
                // The painter may have died before the signal was armed.
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        match command.spawn() {
            Ok(child) => {
                self.running = Some(Running {
                    child,
                    started: now,
                    speed: video.speed,
                });
            }
            Err(error) => {
                eprintln!("hearth-wallpaper: cannot start the video player: {error}");
                self.back_off(now);
            }
        }
    }

    fn back_off(&mut self, now: Instant) {
        self.not_before = Some(now + retry_delay(self.failures));
        self.failures = self.failures.saturating_add(1);
    }

    fn reap(&mut self, now: Instant) {
        let Some(running) = &mut self.running else {
            return;
        };
        let status = match running.child.try_wait() {
            Ok(None) => return,
            Ok(Some(status)) => status.to_string(),
            Err(error) => error.to_string(),
        };
        eprintln!("hearth-wallpaper: video player ended: {status}");
        if now.saturating_duration_since(running.started) >= STABLE {
            self.failures = 0;
        }
        self.stop();
        self.back_off(now);
    }

    /// Whether there was a process to end.
    fn stop(&mut self) -> bool {
        self.ipc = None;
        let Some(mut running) = self.running.take() else {
            return false;
        };
        let _ = running.child.kill();
        let _ = running.child.wait();
        true
    }

    /// Changes the speed over mpv's socket, so the video does not restart.
    fn set_speed(&mut self, speed: f64) {
        if let Some(ipc) = &mut self.ipc {
            // mpv answers every command; an unread socket fills up.
            let mut replies = [0; 1024];
            while matches!(ipc.read(&mut replies), Ok(count) if count > 0) {}
        }
        let Some(running) = &mut self.running else {
            return;
        };
        if running.speed == speed {
            return;
        }
        let Some(socket) = &self.socket else {
            self.stop();
            return;
        };
        if self.ipc.is_none() {
            // Not there until mpv is up; the next tick tries again.
            self.ipc = UnixStream::connect(socket)
                .and_then(|stream| stream.set_nonblocking(true).map(|()| stream))
                .ok();
        }
        let Some(ipc) = &mut self.ipc else {
            return;
        };
        let command = serde_json::json!({"command": ["set_property", "speed", speed]});
        if writeln!(ipc, "{command}").is_ok() {
            running.speed = speed;
        } else {
            self.ipc = None;
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result};
    use serde_json::json;

    #[test]
    fn reads_the_video_at_the_pointer() {
        let parsed = |video: Value| {
            parse(
                &json!({"background": {"video": video}}),
                "/background/video",
                Some(OsStr::new("/home/u")),
            )
        };
        assert_eq!(
            parsed(json!({"path": "~/v.mp4", "output": "DP-1  DP-2", "speed": 0.5})),
            Some(Video {
                path: "/home/u/v.mp4".into(),
                outputs: vec!["DP-1".into(), "DP-2".into()],
                speed: 0.5,
            })
        );
        assert_eq!(
            parsed(json!({"path": "/v.mp4"})).map(|v| (v.outputs.len(), v.speed)),
            Some((0, 1.0))
        );
        for none in [
            json!({"path": ""}),
            json!({"path": "v.mp4"}),
            json!({"path": "/v.mp4", "enabled": false}),
            json!({"path": "/v.mp4", "output": "--fork"}),
        ] {
            assert_eq!(parsed(none.clone()), None, "{none}");
        }
    }

    #[test]
    fn leaves_out_the_outputs_that_opt_out() {
        let video = Video {
            path: "/v.mp4".into(),
            outputs: Vec::new(),
            speed: 1.0,
        };
        let connected: Vec<String> = ["DP-2", "DP-1"].map(String::from).into();
        assert_eq!(restrict(&video, &connected, |_| false), Some(video.clone()));
        assert_eq!(
            restrict(&video, &connected, |name| name == "DP-2").map(|v| v.outputs),
            Some(vec!["DP-1".to_owned()])
        );
        assert_eq!(restrict(&video, &connected, |_| true), None);
    }

    #[test]
    fn reads_the_opt_out_beside_the_settings() -> Result<()> {
        let root = std::env::temp_dir().join(format!("hearth-optout-{}", std::process::id()));
        let monitor = root.join("monitors/DP-1");
        fs::create_dir_all(&monitor)?;
        fs::write(
            monitor.join("shell.json"),
            r#"{"background":{"video":{"enabled":false}}}"#,
        )?;
        let settings = root.join("shell.json");
        assert!(opted_out(&settings, "/background/video", "DP-1"));
        assert!(!opted_out(&settings, "/background/video", "DP-2"));
        assert!(!opted_out(&settings, "/background/video", ".."));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn runs_the_player_under_the_stills_layer_contract() {
        let video = Video {
            path: "/v.mp4".into(),
            outputs: Vec::new(),
            speed: 0.5,
        };
        let arguments = arguments(&video, Some(Path::new("/run/s.sock")));
        assert_eq!(
            arguments[..6],
            ["-p", "-a", "FULL", "-l", "background", "-o"].map(OsString::from)
        );
        let options = arguments[6].to_string_lossy();
        assert!(options.starts_with("speed=0.5 "), "{options}");
        assert!(options.ends_with(" input-ipc-server=/run/s.sock"));
        assert_eq!(arguments[7..], ["*", "/v.mp4"].map(OsString::from));
        assert!(video.covers(Some("DP-1")) && video.covers(None));
    }

    #[test]
    fn backs_off_a_player_that_keeps_exiting() -> Result<()> {
        assert_eq!(retry_delay(0), Duration::from_secs(1));
        assert_eq!(retry_delay(40), Duration::from_secs(30));
        let video = Video {
            path: std::env::current_exe()?,
            outputs: Vec::new(),
            speed: 1.0,
        };
        let mut supervisor = Supervisor::new("false".into(), None);
        let start = Instant::now();
        supervisor.tick(Some(&video), start);
        supervisor
            .running
            .as_mut()
            .context("not started")?
            .child
            .wait()?;
        supervisor.tick(Some(&video), start);
        assert!(supervisor.running.is_none());
        assert_eq!(supervisor.not_before, Some(start + retry_delay(0)));
        supervisor.tick(Some(&video), start + retry_delay(0));
        assert!(supervisor.running.is_some());
        supervisor.tick(None, start + retry_delay(0));
        assert!(supervisor.running.is_none());
        Ok(())
    }
}
