use anyhow::{Context, Result, ensure};
use hearth::{
    display::{DisplayAgent, DisplayRequest, ProbeRunner, config_path_from_env, recover_abandoned},
    services::{ServiceEnvelope, discover_hyprland},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io,
    os::{fd::AsRawFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

const MAX_INPUT: usize = 32 * 1024;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Action { request: DisplayRequest },
}

fn queue(output: &mut VecDeque<Vec<u8>>, value: Value) -> Result<()> {
    let mut line = serde_json::to_vec(&value)?;
    line.push(b'\n');
    ensure!(
        line.len() <= hearth::services::MAX_LINE && output.len() < 32,
        "Display output backlog exceeded"
    );
    output.push_back(line);
    Ok(())
}

fn queue_snapshot(
    output: &mut VecDeque<Vec<u8>>,
    result: Result<hearth::display::DisplaySnapshot>,
) -> Result<()> {
    queue(
        output,
        serde_json::to_value(ServiceEnvelope::observed_service("display", result))?,
    )
}

fn result_value(result: hearth::display::DisplayResult) -> Result<Value> {
    let mut value = serde_json::to_value(result)?;
    value
        .as_object_mut()
        .context("Display result is not an object")?
        .insert("type".into(), Value::String("result".into()));
    Ok(value)
}

fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next();
    if mode.as_deref() == Some("--help") {
        println!("Usage: hearth-display [--once | --watch-recovery]");
        return Ok(());
    }
    ensure!(
        matches!(mode.as_deref(), None | Some("--once" | "--watch-recovery")),
        "Usage: hearth-display [--once | --watch-recovery]"
    );
    let once = mode.as_deref() == Some("--once");
    ensure!(args.next().is_none(), "Unexpected display worker argument");

    let (signal_read, signal_write) = UnixStream::pair()?;
    let mut handlers = Vec::new();
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        handlers.push(signal_hook::low_level::pipe::register(
            signal,
            signal_write.try_clone()?,
        )?);
    }
    let instance = discover_hyprland()?;
    if mode.as_deref() == Some("--watch-recovery") {
        let result = watch_recovery(&instance.signature, signal_read.as_raw_fd());
        for handler in handlers {
            signal_hook::low_level::unregister(handler);
        }
        return result;
    }

    for fd in [libc::STDOUT_FILENO, libc::STDIN_FILENO] {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        ensure!(
            flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
            "Cannot configure display worker pipes"
        );
    }

    let mut agent = DisplayAgent::new(
        ProbeRunner,
        instance.signature,
        config_path_from_env()?,
        signal_read.as_raw_fd(),
    )?;
    let (mut input, mut output, mut offset) = (Vec::new(), VecDeque::<Vec<u8>>::new(), 0usize);
    let mut last_snapshot = Instant::now() - Duration::from_secs(1);
    loop {
        if let Some(result) = agent.tick(Instant::now())? {
            queue(&mut output, result_value(result)?)?;
            last_snapshot = Instant::now() - Duration::from_secs(1);
        }
        if last_snapshot.elapsed() >= Duration::from_secs(1) {
            queue_snapshot(&mut output, agent.snapshot())?;
            last_snapshot = Instant::now();
            if once {
                break;
            }
        }
        let timeout = agent.next_deadline().map_or(1000, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(1000) as i32
        });
        let mut fds = [
            libc::pollfd {
                fd: signal_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if output.is_empty() {
                    -1
                } else {
                    libc::STDOUT_FILENO
                },
                events: libc::POLLOUT,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout.max(1)) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[0].revents != 0 {
            input.fill(0);
            agent.shutdown()?;
            return Ok(());
        }
        if fds[2].revents != 0
            && let Some(line) = output.front()
        {
            let written = unsafe {
                libc::write(
                    libc::STDOUT_FILENO,
                    line[offset..].as_ptr().cast(),
                    line.len() - offset,
                )
            };
            if written < 0 {
                let error = io::Error::last_os_error();
                if !matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) {
                    input.fill(0);
                    agent.shutdown()?;
                    return Err(error.into());
                }
            } else {
                offset += written as usize;
                if offset == line.len() {
                    output.pop_front();
                    offset = 0;
                }
            }
        }
        if fds[1].revents != 0 {
            let mut byte = [0u8; 1];
            loop {
                let count = unsafe { libc::read(libc::STDIN_FILENO, byte.as_mut_ptr().cast(), 1) };
                if count == 0 {
                    input.fill(0);
                    agent.shutdown()?;
                    return Ok(());
                }
                if count < 0 {
                    let error = io::Error::last_os_error();
                    if !matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) {
                        input.fill(0);
                        agent.shutdown()?;
                        return Err(error.into());
                    }
                    break;
                }
                input.push(byte[0]);
                ensure!(input.len() <= MAX_INPUT, "Display request exceeds 32 KiB");
                if input.last() == Some(&b'\n') {
                    let mut line = std::mem::take(&mut input);
                    let decoded = serde_json::from_slice::<Input>(&line);
                    line.fill(0);
                    match decoded {
                        Ok(Input::Action { request }) => {
                            let request_id = request.request_id.clone();
                            match agent.handle(request) {
                                Ok(result) => queue(&mut output, result_value(result)?)?,
                                Err(_) => queue(
                                    &mut output,
                                    json!({
                                        "type":"result", "request_id":request_id,
                                        "status":"unknown", "error":"Display action failed; inspect current display state"
                                    }),
                                )?,
                            }
                            last_snapshot = Instant::now() - Duration::from_secs(1);
                        }
                        Err(_) => queue(
                            &mut output,
                            json!({"type":"error","error":"Invalid display request"}),
                        )?,
                    }
                }
            }
        }
        if fds[1].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            input.fill(0);
            agent.shutdown()?;
            return Ok(());
        }
    }
    while let Some(line) = output.pop_front() {
        let mut written = 0;
        while written < line.len() {
            let mut descriptor = libc::pollfd {
                fd: libc::STDOUT_FILENO,
                events: libc::POLLOUT,
                revents: 0,
            };
            if unsafe { libc::poll(&mut descriptor, 1, 250) } <= 0 {
                return Ok(());
            }
            let count = unsafe {
                libc::write(
                    libc::STDOUT_FILENO,
                    line[written..].as_ptr().cast(),
                    line.len() - written,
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
            written += count as usize;
        }
    }
    Ok(())
}

fn watch_recovery(owner: &str, stop_fd: i32) -> Result<()> {
    let path = config_path_from_env()?;
    let mut last_error = None;
    loop {
        match recover_abandoned(ProbeRunner, owner.to_owned(), path.clone(), stop_fd) {
            Ok(recovered) => {
                if recovered {
                    eprintln!("Recovered abandoned display settings");
                }
                last_error = None;
            }
            Err(error) => {
                let message = format!("{error:#}");
                if last_error.as_ref() != Some(&message) {
                    eprintln!("Display recovery pending: {message}");
                    last_error = Some(message);
                }
            }
        }
        let mut signal = libc::pollfd {
            fd: stop_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut signal, 1, 1000) };
        if ready > 0 {
            return Ok(());
        }
        if ready < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error().into());
        }
    }
}

fn main() -> Result<()> {
    run().context("Display service stopped")
}
