use anyhow::{Context, Result, ensure};
use hearth::{
    capture::{CaptureAgent, CapturePaths, CaptureResult, SystemCommandRunner},
    config::Config,
    services::ServiceEnvelope,
    stage_overlay,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
};

const MAX_INPUT: usize = 16 * 1024;
const MAX_OUTPUT: usize = 128 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionInput {
    #[serde(rename = "type")]
    kind: String,
    request_id: String,
    action: String,
    #[serde(default)]
    item_id: Option<String>,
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

fn snapshot(agent: &mut CaptureAgent<SystemCommandRunner>, stop_fd: i32) -> Result<bool> {
    let state = agent.snapshot()?;
    emit(
        &serde_json::to_value(ServiceEnvelope::observed_service("capture", Ok(state)))?,
        stop_fd,
    )
}

fn record_args(action: &str) -> Option<&'static [&'static str]> {
    match action {
        "record_screen" => Some(&["start", "--audio"]),
        "record_region" => Some(&["start", "--select", "--audio"]),
        "record_stop" => Some(&["stop"]),
        _ => None,
    }
}

/// Runs the sibling `hearth-record`; its last stdout line is the video path.
fn record(args: &[&str]) -> Result<Option<CaptureResult>> {
    let program = std::env::current_exe()?
        .parent()
        .context("Capture worker has no directory")?
        .join("hearth-record");
    let out = std::process::Command::new(program).args(args).output()?;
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
    }))
}

fn request(
    agent: &mut CaptureAgent<SystemCommandRunner>,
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
    let action = if let Some(args) = record_args(&input.action) {
        // The panel stays hidden for a selection so it is never part of the target.
        let run = || record(args);
        if input.action == "record_region" {
            match PanelLease::suspend() {
                Err(_) => Err(anyhow::anyhow!("Could not suspend panel")),
                Ok(mut panel) => {
                    let result = run();
                    let _ = panel.resume();
                    result
                }
            }
        } else {
            run()
        }
    } else if matches!(
        input.action.as_str(),
        "capture_full" | "capture_region" | "pick_color"
    ) {
        match PanelLease::suspend() {
            Err(_) => Err(anyhow::anyhow!("Could not suspend panel")),
            Ok(mut panel) => {
                let result = agent.execute(&input.action, input.item_id.as_deref(), stop_fd);
                match panel.resume() {
                    Ok(()) => result,
                    Err(_) => Err(anyhow::anyhow!("Could not resume panel")),
                }
            }
        }
    } else {
        agent.execute(&input.action, input.item_id.as_deref(), stop_fd)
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
    snapshot(agent, stop_fd).map(|_| ())
}

fn read_line(stdin: i32, stop_fd: i32, pending: &mut Vec<u8>) -> Result<Option<Vec<u8>>> {
    loop {
        if let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<_> = pending.drain(..=end).collect();
            line.pop();
            return Ok(Some(line));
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
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[0].revents != 0 {
            return Ok(None);
        }
        if fds[1].revents != 0 {
            let mut bytes = [0; 4096];
            let count = unsafe { libc::read(stdin, bytes.as_mut_ptr().cast(), bytes.len()) };
            if count == 0 {
                return if pending.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(std::mem::take(pending)))
                };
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

fn run() -> Result<()> {
    const USAGE: &str = "Usage: hearth-capture [--once] [--config DIR] [--cache DIR] [--saved DIR]";
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--help"] || args == ["-h"] {
        println!("{USAGE}");
        return Ok(());
    }
    let (mut once, mut config, mut cache, mut saved) = (false, None, None, None::<PathBuf>);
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
            _ => anyhow::bail!("{USAGE}"),
        }
    }
    let settings = Config::resolve(config.as_deref())?.settings()?;
    let paths = CapturePaths::resolve(cache, saved, &settings)?;
    let mut agent = CaptureAgent::new(paths, SystemCommandRunner);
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
    if !snapshot(&mut agent, signal_read.as_raw_fd())? {
        return Ok(());
    }
    if once {
        return Ok(());
    }
    let mut pending = Vec::new();
    loop {
        let Some(input) = read_line(libc::STDIN_FILENO, signal_read.as_raw_fd(), &mut pending)?
        else {
            return Ok(());
        };
        ensure!(input.len() <= MAX_INPUT, "Capture request exceeds 16 KiB");
        let action: ActionInput =
            serde_json::from_slice(&input).context("Invalid capture request")?;
        request(&mut agent, action, signal_read.as_raw_fd())?;
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("hearth-capture: {error:#}");
        std::process::exit(1);
    }
}
