use crate::services::{MAX_LINE, ServiceEnvelope, nonblocking};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::VecDeque,
    ffi::OsStr,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::net::UnixStream,
    },
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const COMMAND_CAPACITY: usize = 32;
const RESULT_CAPACITY: usize = 64;
const POLL_INTERVAL_MS: i32 = 100;
const TERM_GRACE: Duration = Duration::from_millis(300);
const INITIAL_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub struct ServiceStreamBatch {
    pub observation: Option<ServiceEnvelope<Value>>,
    pub observation_changed: bool,
    pub action_results: Vec<Value>,
    pub failure: Option<String>,
}

#[derive(Default)]
struct Shared {
    running: bool,
    observation: Option<ServiceEnvelope<Value>>,
    observation_changed: bool,
    action_results: VecDeque<Value>,
    outstanding: VecDeque<String>,
    failure: Option<String>,
    service: Option<String>,
}

pub struct ServiceStream {
    commands: SyncSender<Vec<u8>>,
    command_wake: UnixStream,
    notifications_read: UnixStream,
    shared: Arc<Mutex<Shared>>,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ServiceStream {
    pub fn spawn(program: impl AsRef<OsStr>, args: &[std::ffi::OsString]) -> Result<Self> {
        let (commands, command_rx) = mpsc::sync_channel(COMMAND_CAPACITY);
        let (command_wake, worker_wake) = UnixStream::pair()?;
        let (notifications_read, notifications_write) = UnixStream::pair()?;
        command_wake.set_nonblocking(true)?;
        worker_wake.set_nonblocking(true)?;
        notifications_read.set_nonblocking(true)?;
        notifications_write.set_nonblocking(true)?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let stopping = Arc::new(AtomicBool::new(false));
        let actor_shared = shared.clone();
        let actor_stopping = stopping.clone();
        let program = program.as_ref().to_owned();
        let args = args.to_vec();
        let thread = thread::Builder::new()
            .name("hearth-service-stream".into())
            .spawn(move || {
                run_stream(
                    program,
                    args,
                    command_rx,
                    worker_wake,
                    notifications_write,
                    actor_shared,
                    actor_stopping,
                );
            })
            .context("Start service stream thread")?;
        Ok(Self {
            commands,
            command_wake,
            notifications_read,
            shared,
            stopping,
            thread: Some(thread),
        })
    }

    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.notifications_read.as_fd()
    }

    pub fn send_command(&self, command: &Value) -> Result<()> {
        let request_id = command
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 128)
            .context("Service command needs a request_id of 1–128 bytes")?;
        let mut line = serde_json::to_vec(command).context("Encode service command")?;
        ensure!(line.len() < MAX_LINE, "Service command exceeds 1 MiB");
        line.push(b'\n');
        let mut shared = self.shared.lock().expect("service stream state poisoned");
        ensure!(shared.running, "Service worker is unavailable");
        ensure!(
            shared.action_results.len() + shared.outstanding.len() < RESULT_CAPACITY,
            "Service result queue is full"
        );
        ensure!(
            !shared.outstanding.iter().any(|id| id == request_id),
            "Service request_id is already outstanding"
        );
        self.commands.try_send(line).map_err(|error| match error {
            TrySendError::Full(_) => anyhow::anyhow!("Service command queue is full"),
            TrySendError::Disconnected(_) => anyhow::anyhow!("Service worker is stopped"),
        })?;
        shared.outstanding.push_back(request_id.into());
        signal(&self.command_wake);
        Ok(())
    }

    pub fn drain(&mut self) -> ServiceStreamBatch {
        drain_signal(&self.notifications_read);
        let mut shared = self.shared.lock().expect("service stream state poisoned");
        ServiceStreamBatch {
            observation: shared.observation.take(),
            observation_changed: std::mem::take(&mut shared.observation_changed),
            action_results: shared.action_results.drain(..).collect(),
            failure: shared.failure.take(),
        }
    }
}

impl Drop for ServiceStream {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        signal(&self.command_wake);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_stream(
    program: std::ffi::OsString,
    args: Vec<std::ffi::OsString>,
    command_rx: mpsc::Receiver<Vec<u8>>,
    wake: UnixStream,
    notifications: UnixStream,
    shared: Arc<Mutex<Shared>>,
    stopping: Arc<AtomicBool>,
) {
    let mut backoff = INITIAL_BACKOFF;
    loop {
        if stopping.load(Ordering::SeqCst) {
            break;
        }
        match spawn_child(&program, &args) {
            Ok(mut child) => {
                {
                    let mut state = shared.lock().expect("service stream state poisoned");
                    state.running = true;
                }
                signal(&notifications);
                let outcome = serve_child(
                    &mut child,
                    &command_rx,
                    &wake,
                    &notifications,
                    &shared,
                    &stopping,
                );
                {
                    let mut state = shared.lock().expect("service stream state poisoned");
                    state.running = false;
                    discard_queued_commands(&command_rx);
                    invalidate(
                        &mut state,
                        outcome.as_deref().unwrap_or("Service worker stopped"),
                    );
                    finish_outstanding(
                        &mut state,
                        outcome.as_deref().unwrap_or("Service worker stopped"),
                    );
                }
                signal(&notifications);
                if stopping.load(Ordering::SeqCst) {
                    terminate(&mut child.child);
                    break;
                }
                terminate(&mut child.child);
                if wait_backoff(backoff, &wake, &stopping) {
                    break;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            Err(error) => {
                {
                    let mut state = shared.lock().expect("service stream state poisoned");
                    state.running = false;
                    discard_queued_commands(&command_rx);
                    invalidate(&mut state, &format!("Start service worker: {error:#}"));
                    finish_outstanding(&mut state, "Service worker exited before command result");
                }
                signal(&notifications);
                if wait_backoff(backoff, &wake, &stopping) {
                    break;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
    let mut state = shared.lock().expect("service stream state poisoned");
    state.running = false;
    discard_queued_commands(&command_rx);
    finish_outstanding(&mut state, "Service stream stopped before command result");
    drop(state);
    signal(&notifications);
}

struct ChildStream {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    input: Vec<u8>,
    output: VecDeque<Vec<u8>>,
    output_offset: usize,
}

fn spawn_child(program: &OsStr, args: &[std::ffi::OsString]) -> Result<ChildStream> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Spawn {}", program.to_string_lossy()))?;
    let stdin = child.stdin.take().context("Service worker has no stdin")?;
    let stdout = child
        .stdout
        .take()
        .context("Service worker has no stdout")?;
    if let Err(error) =
        nonblocking(stdin.as_raw_fd()).and_then(|()| nonblocking(stdout.as_raw_fd()))
    {
        terminate(&mut child);
        return Err(error).context("Set service worker pipes nonblocking");
    }
    Ok(ChildStream {
        child,
        stdin,
        stdout,
        input: Vec::new(),
        output: VecDeque::new(),
        output_offset: 0,
    })
}

fn serve_child(
    stream: &mut ChildStream,
    commands: &mpsc::Receiver<Vec<u8>>,
    wake: &UnixStream,
    notifications: &UnixStream,
    shared: &Mutex<Shared>,
    stopping: &AtomicBool,
) -> Option<String> {
    let mut exited = None;
    loop {
        if stopping.load(Ordering::SeqCst) {
            return None;
        }
        match stream.child.try_wait() {
            Ok(Some(_)) => {
                let at = exited.get_or_insert_with(Instant::now);
                if at.elapsed() >= TERM_GRACE {
                    return Some("Service worker exited without closing stdout".into());
                }
            }
            Ok(None) => {}
            Err(error) => return Some(format!("Check service worker: {error}")),
        }
        let mut fds = [
            libc::pollfd {
                fd: wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stream.stdout.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if stream.output.is_empty() {
                    -1
                } else {
                    stream.stdin.as_raw_fd()
                },
                events: libc::POLLOUT,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, POLL_INTERVAL_MS) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Some(format!("Poll service worker: {error}"));
        }
        if fds[0].revents != 0 {
            drain_signal(wake);
            while let Ok(line) = commands.try_recv() {
                stream.output.push_back(line);
            }
        }
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            match read_output(stream, shared, notifications) {
                Ok(true) => {}
                Ok(false) => return Some("Service worker closed stdout".into()),
                Err(error) => return Some(format!("{error:#}")),
            }
            if exited.is_some() || fds[1].revents & libc::POLLHUP != 0 {
                continue;
            }
        }
        if fds[1].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            return Some("Service worker stdout failed".into());
        }
        if fds[2].revents & libc::POLLOUT != 0
            && let Some(line) = stream.output.front()
        {
            match stream.stdin.write(&line[stream.output_offset..]) {
                Ok(0) => return Some("Service worker closed stdin".into()),
                Ok(count) => {
                    stream.output_offset += count;
                    if stream.output_offset == line.len() {
                        stream.output.pop_front();
                        stream.output_offset = 0;
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Some(format!("Write service command: {error}")),
            }
        }
        if fds[2].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Some("Service worker closed stdin".into());
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Some("Service stream wake fd failed".into());
        }
    }
}

fn read_output(
    stream: &mut ChildStream,
    shared: &Mutex<Shared>,
    notifications: &UnixStream,
) -> Result<bool> {
    let mut bytes = [0; 8192];
    for _ in 0..32 {
        match stream.stdout.read(&mut bytes) {
            Ok(0) => return Ok(false),
            Ok(count) => {
                stream.input.extend_from_slice(&bytes[..count]);
                while let Some(end) = stream.input.iter().position(|byte| *byte == b'\n') {
                    ensure!(end < MAX_LINE, "Service worker line exceeds 1 MiB");
                    let line: Vec<_> = stream.input.drain(..=end).collect();
                    let value: Value = serde_json::from_slice(&line)
                        .context("Invalid service worker JSON line")?;
                    accept_message(value, shared)?;
                    signal(notifications);
                }
                ensure!(
                    stream.input.len() <= MAX_LINE,
                    "Unterminated service worker line exceeds 1 MiB"
                );
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("Read service worker stdout"),
        }
    }
    Ok(true)
}

fn accept_message(value: Value, shared: &Mutex<Shared>) -> Result<()> {
    if value.get("type").and_then(Value::as_str) == Some("result") {
        let mut state = shared.lock().expect("service stream state poisoned");
        ensure!(
            state.action_results.len() < RESULT_CAPACITY,
            "Service action result queue overflow"
        );
        let id = value
            .get("request_id")
            .and_then(Value::as_str)
            .context("Service result has no request_id")?;
        let index = state
            .outstanding
            .iter()
            .position(|pending| pending == id)
            .context("Service result does not match an outstanding request")?;
        state.outstanding.remove(index);
        state.action_results.push_back(value);
        return Ok(());
    }
    let envelope: ServiceEnvelope<Value> =
        serde_json::from_value(value).context("Expected a service observation or action result")?;
    let mut state = shared.lock().expect("service stream state poisoned");
    state.service = Some(envelope.service.clone());
    state.observation = Some(envelope);
    state.observation_changed = true;
    Ok(())
}

fn discard_queued_commands(commands: &mpsc::Receiver<Vec<u8>>) {
    loop {
        match commands.try_recv() {
            Ok(_) => {}
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
        }
    }
}

fn invalidate(state: &mut Shared, reason: &str) {
    let service = state.service.as_deref().unwrap_or("unknown");
    state.observation = Some(ServiceEnvelope::observed_service(
        service,
        Err(anyhow::anyhow!(reason.to_owned())),
    ));
    state.observation_changed = true;
    state.failure = Some(reason.to_owned());
}

fn finish_outstanding(state: &mut Shared, reason: &str) {
    while let Some(request_id) = state.outstanding.pop_front() {
        state.action_results.push_back(serde_json::json!({
            "type": "result",
            "request_id": request_id,
            "status": "unknown",
            "error": reason,
        }));
    }
}

fn signal(stream: &UnixStream) {
    match (&*stream).write(&[1]) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(_) => {}
    }
}

fn drain_signal(stream: &UnixStream) {
    let mut bytes = [0; 128];
    loop {
        match (&*stream).read(&mut bytes) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

fn wait_backoff(delay: Duration, wake: &UnixStream, stopping: &AtomicBool) -> bool {
    let deadline = Instant::now() + delay;
    while !stopping.load(Ordering::SeqCst) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let mut fd = libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let result = unsafe { libc::poll(&mut fd, 1, timeout) };
        if result > 0 {
            drain_signal(wake);
        }
    }
    true
}

fn terminate(child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
}
