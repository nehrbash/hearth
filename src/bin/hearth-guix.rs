//! `hearth-guix serve` is the Guix panel's worker; `hearth-guix run ID` is the
//! detached runner it starts so an action outlives the panel.

use anyhow::{Context, Result};
use hearth::guix_actions::{
    self, Status, cancel_marker, derive, is_running, log_file, now_ms, pid_alive, process_env,
    read_log_tail, read_status, state_dir, write_status,
};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

const USAGE: &str = "hearth-guix [--config DIR] [--defaults FILE] serve | run ID";

/// The defaults file for this process and the runners it starts.
static DEFAULTS: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
/// The config flags a runner needs to load the same actions as its server.
static RUNNER_ARGS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

fn defaults() -> Option<&'static Path> {
    DEFAULTS.get().and_then(|path| path.as_deref())
}

/// Removes `--config DIR` and `--defaults FILE` and records the defaults file.
fn configure(arguments: &mut Vec<String>) -> Result<()> {
    let mut take = |flag: &str| -> Result<Option<PathBuf>> {
        let Some(at) = arguments.iter().position(|argument| argument == flag) else {
            return Ok(None);
        };
        anyhow::ensure!(at + 1 < arguments.len(), "{flag} needs a value");
        let value = arguments.remove(at + 1);
        arguments.remove(at);
        Ok(Some(value.into()))
    };
    let config = take("--config")?;
    let flag = take("--defaults")?;
    let mut forwarded = Vec::new();
    for (name, value) in [("--config", &config), ("--defaults", &flag)] {
        if let Some(value) = value {
            forwarded.push(name.to_owned());
            forwarded.push(value.to_string_lossy().into_owned());
        }
    }
    let _ = RUNNER_ARGS.set(forwarded);
    let settings = hearth::config::Config::resolve(config.as_deref())?.settings()?;
    let _ = DEFAULTS.set(flag.or(settings.guix_defaults));
    Ok(())
}
const POLL: Duration = Duration::from_millis(500);

fn emit(value: &Value) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn guix_system() -> bool {
    Path::new("/run/current-system").exists()
}

fn run(id: &str) -> Result<()> {
    let env = &process_env;
    let dir = state_dir(env)?;
    fs::create_dir_all(&dir)?;
    let (actions, _) = guix_actions::load_actions(env, guix_system(), defaults())?;
    let action = actions
        .iter()
        .find(|action| action.id == id)
        .with_context(|| format!("Unknown action {id}"))?;
    let argv: Vec<String> = action
        .command
        .iter()
        .map(|arg| guix_actions::expand_arg(arg, env))
        .collect();
    let (program, arguments) = argv.split_first().context("Action has an empty command")?;

    let _ = fs::remove_file(cancel_marker(&dir));
    let log_path = log_file(&dir);
    fs::File::create(&log_path)?;
    let log = OpenOptions::new().append(true).open(&log_path)?;

    let mut status = Status {
        id: action.id.clone(),
        label: action.label.clone(),
        runner_pid: i32::try_from(std::process::id()).unwrap_or(0),
        child_pid: None,
        started_ms: now_ms(),
        finished_ms: None,
        exit: None,
        cancelled: false,
    };
    let spawned = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .process_group(0)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            let mut log = log;
            let _ = writeln!(log, "Cannot run {program}: {error}");
            status.exit = Some(127);
            status.finished_ms = Some(now_ms());
            return write_status(&dir, &status);
        }
    };
    status.child_pid = i32::try_from(child.id()).ok();
    write_status(&dir, &status)?;

    let outcome = child.wait()?;
    status.exit = Some(
        outcome
            .code()
            .or_else(|| outcome.signal().map(|signal| 128 + signal))
            .unwrap_or(-1),
    );
    status.cancelled = fs::remove_file(cancel_marker(&dir)).is_ok();
    status.finished_ms = Some(now_ms());
    write_status(&dir, &status)
}

fn snapshot(dir: &Path) -> Value {
    let status = read_status(dir);
    let alive = status
        .as_ref()
        .is_some_and(|status| status.exit.is_none() && pid_alive(status.runner_pid));
    let (running, last) = derive(status.as_ref(), alive, now_ms());
    let lines = guix_actions::clean_lines(&read_log_tail(&log_file(dir)));
    let phase = if running.is_null() {
        ""
    } else {
        guix_actions::phase_of_lines(&lines)
    };
    let skip = lines.len().saturating_sub(guix_actions::LOG_LINES);
    json!({"type": "state", "running": running, "last": last, "phase": phase,
           "log": &lines[skip..]})
}

fn publish(dir: &Path, previous: &mut Option<Value>, force: bool) -> Result<()> {
    let state = snapshot(dir);
    if force || previous.as_ref() != Some(&state) {
        emit(&state)?;
        *previous = Some(state);
    }
    Ok(())
}

fn running_status(dir: &Path) -> Option<Status> {
    read_status(dir).filter(|status| is_running(status, pid_alive(status.runner_pid)))
}

fn spawn_runner(id: &str) -> Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args(RUNNER_ARGS.get().into_iter().flatten());
    command
        .args(["run", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn handle(
    request: &Value,
    dir: &Path,
    known: &[String],
    previous: &mut Option<Value>,
) -> Result<()> {
    match request["type"].as_str() {
        Some("run") => {
            let Some(id) = request["id"]
                .as_str()
                .filter(|id| known.iter().any(|k| k == id))
            else {
                return emit(&json!({"type": "error", "message": "Unknown action"}));
            };
            if running_status(dir).is_some() {
                return emit(&json!({"type": "error", "message": "Another action is running"}));
            }
            if let Err(error) = spawn_runner(id) {
                return emit(&json!({"type": "error",
                                    "message": format!("Cannot start {id}: {error}")}));
            }
            // The panel stays pending until a state arrives, so wait for the
            // runner's first status before answering.
            for _ in 0..100 {
                if running_status(dir).is_some_and(|status| status.id == id) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            publish(dir, previous, true)
        }
        Some("cancel") => {
            // -0 and -1 would signal this group or every process.
            if let Some(pid) = running_status(dir)
                .and_then(|status| status.child_pid)
                .filter(|pid| *pid > 1)
            {
                let _ = fs::write(cancel_marker(dir), b"");
                // SAFETY: a negative pid signals the action's process group.
                unsafe {
                    libc::kill(-pid, libc::SIGTERM);
                }
            }
            publish(dir, previous, false)
        }
        _ => emit(&json!({"type": "error", "message": "Bad request"})),
    }
}

fn serve() -> Result<()> {
    let env = &process_env;
    let dir = state_dir(env)?;
    let known = match guix_actions::load_actions(env, guix_system(), defaults()) {
        Ok((actions, file)) => {
            if actions.is_empty() {
                emit(&json!({"type": "actions", "actions": [],
                             "error": format!("No Guix actions configured in {}", file.display())}))?;
            } else {
                let listed: Vec<Value> = actions
                    .iter()
                    .map(|a| json!({"id": a.id, "label": a.label, "confirm": a.confirm}))
                    .collect();
                emit(&json!({"type": "actions", "actions": listed}))?;
            }
            actions.into_iter().map(|action| action.id).collect()
        }
        Err(error) => {
            emit(&json!({"type": "actions", "actions": [], "error": format!("{error:#}")}))?;
            Vec::new()
        }
    };

    let (sender, receiver) = mpsc::channel::<Value>();
    thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(request) = serde_json::from_str::<Value>(&line)
                && sender.send(request).is_err()
            {
                break;
            }
        }
    });

    let mut previous = None;
    publish(&dir, &mut previous, true)?;
    loop {
        match receiver.recv_timeout(POLL) {
            Ok(request) => handle(&request, &dir, &known, &mut previous)?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        publish(&dir, &mut previous, false)?;
    }
}

fn main() -> ExitCode {
    let mut arguments: Vec<String> = std::env::args().skip(1).collect();
    let result = configure(&mut arguments).and_then(|()| {
        match arguments
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["serve"] => serve(),
            ["run", id] => run(id),
            _ => Err(anyhow::anyhow!("Usage: {USAGE}")),
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hearth-guix: {error:#}");
            ExitCode::FAILURE
        }
    }
}
