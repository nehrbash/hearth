use anyhow::{Context, Result, ensure};
use hearth::{
    network::{ActionRequest, NetworkClient},
    services::{ServiceEnvelope, capture_probe, capture_probe_input},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::{self, Read},
    os::{fd::AsRawFd, unix::net::UnixStream},
    process::Command,
    time::{Duration, Instant},
};
use zeroize::Zeroize;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Action {
        request_id: String,
        request: ActionRequest,
    },
}

fn client(address: Option<&str>) -> Result<NetworkClient> {
    match address {
        Some(value) => NetworkClient::with_address(value),
        None => NetworkClient::system(),
    }
}

fn child_args(mode: &str, address: Option<&str>) -> Command {
    let mut command =
        Command::new(std::env::current_exe().unwrap_or_else(|_| "hearth-network".into()));
    command.arg(mode);
    if let Some(address) = address {
        command.args(["--address", address]);
    }
    command
}

fn probe_child(address: Option<&str>) -> Result<()> {
    let snapshot = client(address)?.inspect()?;
    serde_json::to_writer(io::stdout().lock(), &snapshot)?;
    Ok(())
}

fn action_child(address: Option<&str>) -> Result<()> {
    let mut input = Vec::new();
    io::stdin().take(16 * 1024 + 1).read_to_end(&mut input)?;
    ensure!(input.len() <= 16 * 1024, "Network action exceeds 16 KiB");
    let decoded = serde_json::from_slice::<Input>(&input);
    input.zeroize();
    match decoded? {
        Input::Action {
            request_id,
            request,
        } => {
            ensure!(
                !request_id.is_empty()
                    && request_id.len() <= 128
                    && !request_id.chars().any(char::is_control),
                "Invalid request ID"
            );
            let result = client(address)?.execute(request);
            let event = match result {
                Ok(status) => {
                    json!({"type":"result","request_id":request_id,"status":status,"error":null})
                }
                Err(_) => {
                    json!({"type":"result","request_id":request_id,"status":"unknown","error":"Network action failed or outcome may be unknown; inspect current state"})
                }
            };
            serde_json::to_writer(io::stdout().lock(), &event)?;
            Ok(())
        }
    }
}

fn queue(out: &mut VecDeque<Vec<u8>>, value: Value) -> Result<()> {
    let mut line = serde_json::to_vec(&value)?;
    line.push(b'\n');
    ensure!(
        line.len() <= 128 * 1024
            && out.len() < 32
            && out.iter().map(Vec::len).sum::<usize>() + line.len() <= 256 * 1024,
        "Network output backlog exceeded"
    );
    out.push_back(line);
    Ok(())
}

fn run() -> Result<()> {
    let mut address = None;
    let mut observe = false;
    let mut once = false;
    let mut args = std::env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("--probe-network") {
        let mut probe_address = None;
        while let Some(arg) = args.next() {
            if arg == "--address" {
                probe_address = Some(args.next().context("Missing bus address")?);
            } else {
                anyhow::bail!("Invalid internal network probe argument");
            }
        }
        return probe_child(probe_address.as_deref());
    }
    if first.as_deref() == Some("--action-network") {
        let mut probe_address = None;
        while let Some(arg) = args.next() {
            if arg == "--address" {
                probe_address = Some(args.next().context("Missing bus address")?);
            } else {
                anyhow::bail!("Invalid internal network action argument");
            }
        }
        return action_child(probe_address.as_deref());
    }
    let mut next = first;
    while let Some(arg) = next.take().or_else(|| args.next()) {
        match arg.as_str() {
            "--address" => {
                ensure!(address.is_none(), "Duplicate bus address");
                address = Some(args.next().context("Missing bus address")?);
            }
            "--observe" => observe = true,
            "--once" => {
                observe = true;
                once = true;
            }
            "--help" => {
                println!("Usage: hearth-network [--observe] [--once] [--address PRIVATE_TEST_BUS]");
                return Ok(());
            }
            _ => anyhow::bail!(
                "Usage: hearth-network [--observe] [--once] [--address PRIVATE_TEST_BUS]"
            ),
        }
    }
    if let Some(address) = &address {
        ensure!(
            !address.is_empty() && address.len() <= 4096 && !address.contains('\0'),
            "Invalid bus address"
        );
    }
    let (signal_read, signal_write) = UnixStream::pair()?;
    let mut handlers = Vec::new();
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        handlers.push(signal_hook::low_level::pipe::register(
            signal,
            signal_write.try_clone()?,
        )?);
    }
    for fd in [libc::STDOUT_FILENO]
        .into_iter()
        .chain((!observe).then_some(libc::STDIN_FILENO))
    {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        ensure!(
            flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
            "Cannot configure network worker pipes"
        );
    }
    let (mut input, mut output, mut offset) = (
        Vec::with_capacity(16 * 1024),
        VecDeque::<Vec<u8>>::new(),
        0usize,
    );
    let mut observed = false;
    let mut last_snapshot = Instant::now() - Duration::from_secs(2);
    loop {
        if last_snapshot.elapsed() >= Duration::from_secs(1) {
            let probe = capture_probe(
                &mut child_args("--probe-network", address.as_deref()),
                signal_read.as_raw_fd(),
                Duration::from_secs(5),
            );
            let state: anyhow::Result<hearth::network::NetworkSnapshot> = match probe {
                Ok(Some(output)) if output.status.success() => {
                    serde_json::from_slice(&output.stdout).context("Decode NetworkManager snapshot")
                }
                Ok(Some(_)) => Err(anyhow::anyhow!("NetworkManager is unavailable")),
                Ok(None) => return Ok(()),
                Err(_) => Err(anyhow::anyhow!(
                    "NetworkManager is unavailable or timed out"
                )),
            };
            queue(
                &mut output,
                serde_json::to_value(ServiceEnvelope::observed_service("network", state))?,
            )?;
            last_snapshot = Instant::now();
            observed = true;
            if once {
                break;
            }
        }
        let mut fds = [
            libc::pollfd {
                fd: signal_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if observe { -1 } else { libc::STDIN_FILENO },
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
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 25) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[0].revents != 0 {
            input.zeroize();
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
                if error.kind() != io::ErrorKind::WouldBlock
                    && error.kind() != io::ErrorKind::Interrupted
                {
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
        if !observe && fds[1].revents != 0 {
            let mut buffer = [0u8; 1];
            loop {
                let read = unsafe {
                    libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len())
                };
                if read == 0 {
                    input.zeroize();
                    return Ok(());
                }
                if read < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::WouldBlock
                        && error.kind() != io::ErrorKind::Interrupted
                    {
                        return Err(error.into());
                    }
                    break;
                }
                input.push(buffer[0]);
                ensure!(input.len() <= 16 * 1024, "Network command exceeds 16 KiB");
                if input.last() == Some(&b'\n') {
                    let mut line = std::mem::replace(&mut input, Vec::with_capacity(16 * 1024));
                    let id =
                        serde_json::from_slice::<Input>(&line)
                            .ok()
                            .map(|request| match request {
                                Input::Action { request_id, .. } => request_id,
                            });
                    let child = capture_probe_input(
                        &mut child_args("--action-network", address.as_deref()),
                        signal_read.as_raw_fd(),
                        Duration::from_secs(5),
                        &line,
                    );
                    line.zeroize();
                    match child {
                        Ok(Some(reply)) if reply.status.success() => {
                            queue(
                                &mut output,
                                serde_json::from_slice(&reply.stdout)
                                    .context("Decode NetworkManager action result")?,
                            )?;
                        }
                        Ok(None) => return Ok(()),
                        _ => {
                            if let Some(request_id) = id {
                                queue(
                                    &mut output,
                                    json!({"type":"result","request_id":request_id,"status":"unknown","error":"Network action failed or outcome may be unknown; inspect current state"}),
                                )?;
                            }
                        }
                    }
                    last_snapshot = Instant::now() - Duration::from_secs(2);
                }
            }
        }
        ensure!(
            observed || last_snapshot.elapsed() < Duration::from_secs(4),
            "Network observation deadline exceeded"
        );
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
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::Interrupted
                {
                    continue;
                }
                return Err(error.into());
            }
            written += count as usize;
        }
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}
