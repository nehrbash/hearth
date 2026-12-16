//! Tailscale panel worker: JSON-lines status on stdout, requests on stdin.

use anyhow::Result;
use hearth::tailscale::{self, Status};
use std::{
    io::{self, BufRead, Read, Write},
    process::{Command, ExitCode, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const POLL_INTERVAL: Duration = Duration::from_secs(15);
const POLL_TIMEOUT: Duration = Duration::from_secs(10);
const ACTION_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_ACTION_ERROR: usize = 300;

enum Event {
    Request(serde_json::Value),
    ActionDone(Option<String>),
    StdinClosed,
}

struct Finished {
    success: bool,
    stdout: String,
    stderr: String,
}

fn program() -> String {
    std::env::var("HEARTH_TAILSCALE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "tailscale".to_string())
}

fn drain<R: Read + Send + 'static>(mut pipe: R) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

fn run(args: &[String], timeout: Duration) -> Result<Finished, String> {
    let mut child = Command::new(program())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(error) => return Err(error.to_string()),
        }
    };
    let collect = |handle: Option<thread::JoinHandle<String>>| {
        handle
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    };
    let (stdout, stderr) = (collect(stdout), collect(stderr));
    match status {
        Some(status) => Ok(Finished {
            success: status.success(),
            stdout,
            stderr,
        }),
        None => Err("timed out".to_string()),
    }
}

fn fetch() -> Status {
    let args = ["status".to_string(), "--json".to_string()];
    match run(&args, POLL_TIMEOUT) {
        Ok(done) if done.success => {
            tailscale::parse_status(&done.stdout).unwrap_or_else(|_| Status::unreadable())
        }
        _ => Status::unreadable(),
    }
}

fn emit(status: &Status) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, status)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn action_error(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        "Tailscale action failed".to_string()
    } else {
        trimmed.chars().take(MAX_ACTION_ERROR).collect()
    }
}

fn serve() -> Result<()> {
    let (sender, receiver) = mpsc::channel();
    let input = sender.clone();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(request) = serde_json::from_str(&line) else {
                continue;
            };
            if input.send(Event::Request(request)).is_err() {
                return;
            }
        }
        let _ = input.send(Event::StdinClosed);
    });

    let mut status = fetch();
    let mut busy = false;
    let mut failure: Option<String> = None;
    let mut next_poll = Instant::now() + POLL_INTERVAL;
    let publish = |status: &Status, busy: bool, failure: &Option<String>| {
        let mut shown = status.clone();
        shown.busy = busy;
        shown.action_error = failure.clone();
        emit(&shown)
    };
    publish(&status, busy, &failure)?;

    loop {
        let wait = next_poll.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(wait) {
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !busy {
                    status = fetch();
                    publish(&status, busy, &failure)?;
                }
                next_poll = Instant::now() + POLL_INTERVAL;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) | Ok(Event::StdinClosed) => return Ok(()),
            Ok(Event::ActionDone(result)) => {
                busy = false;
                failure = result;
                status = fetch();
                publish(&status, busy, &failure)?;
                next_poll = Instant::now() + POLL_INTERVAL;
            }
            Ok(Event::Request(request)) => {
                let kind = request["type"].as_str().unwrap_or_default();
                if kind == "refresh" {
                    if !busy {
                        status = fetch();
                        next_poll = Instant::now() + POLL_INTERVAL;
                    }
                    publish(&status, busy, &failure)?;
                    continue;
                }
                if busy {
                    continue;
                }
                let args = match kind {
                    "toggle" => Ok(tailscale::toggle_args(&status.state)),
                    "exit_node" => tailscale::exit_node_args(
                        &status,
                        request["ip"].as_str().unwrap_or_default(),
                    )
                    .map_err(|error| error.to_string()),
                    _ => Err("Unknown request".to_string()),
                };
                match args {
                    Err(message) => {
                        failure = Some(message);
                        publish(&status, busy, &failure)?;
                    }
                    Ok(args) => {
                        busy = true;
                        failure = None;
                        publish(&status, busy, &failure)?;
                        let done = sender.clone();
                        thread::spawn(move || {
                            let result = match run(&args, ACTION_TIMEOUT) {
                                Ok(finished) if finished.success => None,
                                Ok(finished) => Some(action_error(&finished.stderr)),
                                Err(message) if message == "timed out" => {
                                    Some("Tailscale action timed out".to_string())
                                }
                                Err(message) => Some(action_error(&message)),
                            };
                            let _ = done.send(Event::ActionDone(result));
                        });
                    }
                }
            }
        }
    }
}

fn main() -> ExitCode {
    match serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hearth-tailscale: {error:#}");
            ExitCode::FAILURE
        }
    }
}
