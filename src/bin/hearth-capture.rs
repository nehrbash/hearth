use anyhow::{Context, Result, ensure};
use hearth::{
    capture::{
        CaptureAgent, CapturePaths, CaptureResult, CaptureSnapshot, Params, SystemCommandRunner,
        clear_frames, frame_root, run_cancellable,
    },
    config::Config,
    services::ServiceEnvelope,
    stage_overlay, toplevel_capture,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_INPUT: usize = 16 * 1024;
const MAX_OUTPUT: usize = 128 * 1024;
/// How often outside changes to the history and the recorder are looked for.
const REFRESH: Duration = Duration::from_secs(2);
/// Long enough to choose a region.
const RECORD_TIMEOUT: Duration = Duration::from_secs(180);
/// Covers a recorder that has started but not yet written its state.
const RECORD_GRACE: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionInput {
    #[serde(rename = "type")]
    kind: String,
    request_id: String,
    action: String,
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    region: Option<[f64; 4]>,
    #[serde(default)]
    logical: Option<[f64; 2]>,
    #[serde(default)]
    geometry: Option<String>,
    #[serde(default)]
    clipboard_only: bool,
}

/// Settings of the recorder this worker starts.
#[derive(Default)]
struct RecorderEnv {
    directory: Option<PathBuf>,
    notify: Option<String>,
}

struct PanelLease {
    socket: Option<PathBuf>,
    token: Option<String>,
}

impl PanelLease {
    fn suspend() -> Result<Self> {
        let Some(socket) = std::env::var_os("HEARTH_PANEL_CONTROL").map(PathBuf::from) else {
            return Ok(Self {
                socket: None,
                token: None,
            });
        };
        let reply = stage_overlay::request(&socket, &json!({"command":"suspend"}))?;
        ensure!(reply["ok"] == true, "Could not suspend capture panel");
        let token = reply["token"]
            .as_str()
            .context("Capture panel returned no suspension token")?;
        ensure!(
            token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Invalid panel suspension token"
        );
        Ok(Self {
            socket: Some(socket),
            token: Some(token.to_owned()),
        })
    }

    fn resume(&mut self) -> Result<()> {
        let (Some(socket), Some(token)) = (&self.socket, &self.token) else {
            return Ok(());
        };
        let reply = stage_overlay::request(socket, &json!({"command":"resume","token":token}))?;
        ensure!(reply["ok"] == true, "Could not resume capture panel");
        self.token = None;
        Ok(())
    }
}

impl Drop for PanelLease {
    fn drop(&mut self) {
        if let (Some(socket), Some(token)) = (&self.socket, self.token.take()) {
            let _ = stage_overlay::request(socket, &json!({"command":"resume","token":token}));
        }
    }
}

fn emit(value: &Value, stop_fd: i32) -> Result<bool> {
    let mut output = serde_json::to_vec(value)?;
    output.push(b'\n');
    ensure!(output.len() <= MAX_OUTPUT, "Capture output exceeds limit");
    let mut offset = 0;
    while offset < output.len() {
        let mut fds = [
            libc::pollfd {
                fd: stop_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: libc::STDOUT_FILENO,
                events: libc::POLLOUT,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[0].revents != 0 {
            return Ok(false);
        }
        if fds[1].revents != 0 {
            let count = unsafe {
                libc::write(
                    libc::STDOUT_FILENO,
                    output[offset..].as_ptr().cast(),
                    output.len() - offset,
                )
            };
            if count < 0 {
                let error = io::Error::last_os_error();
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) {
                    continue;
                }
                return Err(error.into());
            }
            if count == 0 {
                return Ok(false);
            }
            offset += count as usize;
        }
    }
    Ok(true)
}

/// Sends the service state; the history is cut until its line fits.
fn send_state(mut state: CaptureSnapshot, stop_fd: i32) -> Result<bool> {
    loop {
        let value = serde_json::to_value(ServiceEnvelope::observed_service(
            "capture",
            Ok(state.clone()),
        ))?;
        if serde_json::to_vec(&value)?.len() < MAX_OUTPUT || state.items.is_empty() {
            return emit(&value, stop_fd);
        }
        state.items.truncate(state.items.len() * 3 / 4);
        state.truncated = true;
    }
}

/// Sends the state if it differs from `last`, or regardless when `force`.
fn publish(
    agent: &mut CaptureAgent<SystemCommandRunner>,
    last: &mut Option<CaptureSnapshot>,
    force: bool,
    stop_fd: i32,
) -> Result<bool> {
    let state = agent.snapshot()?;
    let settled = state.settled();
    if !force && last.as_ref() == Some(&settled) {
        return Ok(true);
    }
    *last = Some(settled);
    send_state(state, stop_fd)
}

fn record_args(action: &str) -> Option<&'static [&'static str]> {
    match action {
        "record_screen" => Some(&["start"]),
        "record_screen_sound" => Some(&["start", "--audio"]),
        "record_region" => Some(&["start", "--select"]),
        "record_region_sound" => Some(&["start", "--select", "--audio"]),
        "record_pause" => Some(&["pause"]),
        "record_stop" => Some(&["stop"]),
        _ => None,
    }
}

/// Runs the sibling `hearth-record`; its last stdout line is the video path.
/// `None` when the worker was told to stop first.
fn record(args: &[&str], environment: &RecorderEnv, stop_fd: i32) -> Result<Option<CaptureResult>> {
    let program = std::env::current_exe()?
        .parent()
        .context("Capture worker has no directory")?
        .join("hearth-record");
    let mut command = std::process::Command::new(program);
    command.args(args);
    if let Some(directory) = &environment.directory {
        command.env("HEARTH_RECORD_DIR", directory);
    }
    if let Some(name) = &environment.notify {
        command.env("HEARTH_RECORD_NOTIFY", name);
    }
    let Some(out) = run_cancellable(&mut command, stop_fd, RECORD_TIMEOUT, RECORD_GRACE)? else {
        return Ok(None);
    };
    let text = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .lines()
            .last()
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect::<String>()
    };
    let (status, message) = match (out.status.success(), args.first()) {
        (true, Some(&"stop")) => (
            "recording_saved",
            format!("Recording saved to {}", text(&out.stdout)),
        ),
        (true, Some(&"pause")) => ("recording", format!("Recording {}", text(&out.stdout))),
        (true, _) => ("recording", format!("Recording to {}", text(&out.stdout))),
        (false, _) => (
            "failed",
            text(&out.stderr)
                .trim_start_matches("hearth-record: ")
                .to_owned(),
        ),
    };
    Ok(Some(CaptureResult {
        status: status.into(),
        item: None,
        color: None,
        message: Some(message),
        item_id: None,
        frame: None,
        view: None,
    }))
}

/// Runs `action` with the panel unmapped, so it is never part of the target.
fn without_panel(
    action: impl FnOnce() -> Result<Option<CaptureResult>>,
) -> Result<Option<CaptureResult>> {
    let mut panel = PanelLease::suspend().context("Could not suspend panel")?;
    let result = action();
    panel.resume().context("Could not resume panel")?;
    result
}

fn request(
    agent: &mut CaptureAgent<SystemCommandRunner>,
    environment: &RecorderEnv,
    last: &mut Option<CaptureSnapshot>,
    input: ActionInput,
    stop_fd: i32,
) -> Result<()> {
    ensure!(input.kind == "action", "Unexpected capture request type");
    ensure!(
        !input.request_id.is_empty()
            && input.request_id.len() <= 128
            && !input.request_id.chars().any(char::is_control),
        "Invalid capture request ID"
    );
    ensure!(
        input.action.len() <= 32
            && input
                .action
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_'),
        "Invalid capture action"
    );
    if !emit(
        &json!({"type":"result","request_id":input.request_id,"status":"started"}),
        stop_fd,
    )? {
        return Ok(());
    }
    let params = Params {
        item_id: input.item_id,
        output: input.output,
        region: input.region,
        logical: input.logical,
        geometry: input.geometry,
        clipboard_only: input.clipboard_only,
    };
    let name = input.action.as_str();
    let action = if let Some(args) = record_args(name) {
        if args.contains(&"--select") {
            without_panel(|| record(args, environment, stop_fd))
        } else {
            record(args, environment, stop_fd)
        }
    } else if matches!(name, "capture_full" | "capture_region" | "pick_color") {
        without_panel(|| agent.execute_with(name, &params, stop_fd))
    } else {
        agent.execute_with(name, &params, stop_fd)
    };
    let mut value = match action {
        Ok(Some(result)) => serde_json::to_value(result)?,
        Ok(None) => json!({"status":"cancelled"}),
        Err(_) => json!({"status":"failed","message":"Capture action failed"}),
    };
    let object = value
        .as_object_mut()
        .context("Capture result is not an object")?;
    object.insert("type".into(), Value::String("result".into()));
    object.insert("request_id".into(), Value::String(input.request_id));
    if !emit(&value, stop_fd)? {
        return Ok(());
    }
    publish(agent, last, true, stop_fd).map(|_| ())
}

enum Input {
    Line(Vec<u8>),
    Idle,
    Closed,
}

fn read_line(stdin: i32, stop_fd: i32, pending: &mut Vec<u8>, wait: Duration) -> Result<Input> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<_> = pending.drain(..=end).collect();
            line.pop();
            return Ok(Input::Line(line));
        }
        ensure!(pending.len() <= MAX_INPUT, "Capture request exceeds 16 KiB");
        let mut fds = [
            libc::pollfd {
                fd: stop_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stdin,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let remaining = deadline.saturating_duration_since(Instant::now());
        let ready = unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                fds.len() as _,
                remaining.as_millis() as i32,
            )
        };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if ready == 0 {
            return Ok(Input::Idle);
        }
        if fds[0].revents != 0 {
            return Ok(Input::Closed);
        }
        if fds[1].revents != 0 {
            let mut bytes = [0; 4096];
            let count = unsafe { libc::read(stdin, bytes.as_mut_ptr().cast(), bytes.len()) };
            if count == 0 {
                return Ok(if pending.is_empty() {
                    Input::Closed
                } else {
                    Input::Line(std::mem::take(pending))
                });
            }
            if count < 0 {
                let error = io::Error::last_os_error();
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) {
                    continue;
                }
                return Err(error.into());
            }
            pending.extend_from_slice(&bytes[..count as usize]);
        }
    }
}

/// Removes frozen frames when the worker ends.
struct Frames(Option<PathBuf>);

impl Drop for Frames {
    fn drop(&mut self) {
        if let Some(directory) = &self.0 {
            clear_frames(directory);
        }
    }
}

fn run() -> Result<()> {
    const USAGE: &str = "Usage: hearth-capture [--once] [--config DIR] [--cache DIR] [--saved DIR] \
[--recordings DIR] [--polish-state FILE] [--app-name NAME] | --previews";
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--help"] || args == ["-h"] {
        println!("{USAGE}");
        return Ok(());
    }
    // `hearth panel` puts --config first, so look anywhere.
    if args.iter().any(|arg| arg == "--previews") {
        return toplevel_capture::run_previews();
    }
    let (mut once, mut config, mut cache, mut saved) = (false, None, None, None::<PathBuf>);
    let (mut polish, mut app_name) = (None, None);
    let mut environment = RecorderEnv::default();
    let mut rest = args.into_iter();
    while let Some(flag) = rest.next() {
        let mut value = |what: &str| {
            rest.next()
                .map(PathBuf::from)
                .with_context(|| format!("{flag} needs {what}\n{USAGE}"))
        };
        match flag.as_str() {
            "--once" => once = true,
            "--config" => config = Some(value("a directory")?),
            "--cache" => cache = Some(value("a directory")?),
            "--saved" => saved = Some(value("a directory")?),
            "--recordings" => environment.directory = Some(value("a directory")?),
            "--polish-state" => polish = Some(value("a file")?),
            "--app-name" => app_name = Some(value("a name")?.to_string_lossy().into_owned()),
            _ => anyhow::bail!("{USAGE}"),
        }
    }
    let settings = Config::resolve(config.as_deref())?.settings()?;
    let paths = CapturePaths::resolve(cache, saved, &settings)?;
    let frames = frame_root();
    let _cleanup = Frames(frames.clone());
    let recordings = environment.directory.clone().or_else(default_recordings);
    environment.directory = recordings.clone();
    environment.notify = app_name.clone();
    let mut agent = CaptureAgent::new(paths, SystemCommandRunner)
        .with_frames(frames)
        .with_recordings(recordings)
        .with_polish_state(polish);
    if let Some(name) = app_name {
        agent = agent.with_app_name(name);
    }
    let (signal_read, signal_write) = UnixStream::pair()?;
    let mut handlers = Vec::new();
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        handlers.push(signal_hook::low_level::pipe::register(
            signal,
            signal_write.try_clone()?,
        )?);
    }
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO] {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        ensure!(
            flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
            "Cannot configure capture worker pipes"
        );
    }
    let stop = signal_read.as_raw_fd();
    let mut last = None;
    if !publish(&mut agent, &mut last, true, stop)? || once {
        return Ok(());
    }
    let mut pending = Vec::new();
    let mut thumbnails = true;
    loop {
        let wait = if thumbnails { Duration::ZERO } else { REFRESH };
        match read_line(libc::STDIN_FILENO, stop, &mut pending, wait)? {
            Input::Closed => return Ok(()),
            Input::Line(line) => {
                ensure!(line.len() <= MAX_INPUT, "Capture request exceeds 16 KiB");
                let action: ActionInput =
                    serde_json::from_slice(&line).context("Invalid capture request")?;
                request(&mut agent, &environment, &mut last, action, stop)?;
                thumbnails = true;
            }
            Input::Idle => {
                thumbnails = agent.thumbnail_step();
                if !publish(&mut agent, &mut last, false, stop)? {
                    return Ok(());
                }
            }
        }
    }
}

/// `$XDG_VIDEOS_DIR/Recordings`, as `hearth-record` chooses without a setting.
fn default_recordings() -> Option<PathBuf> {
    let videos = std::env::var_os("XDG_VIDEOS_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join("Videos")))?;
    Some(videos.join("Recordings"))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("hearth-capture: {error:#}");
        std::process::exit(1);
    }
}
