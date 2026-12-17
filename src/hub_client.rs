//! Client for one hub service, with the surface of `ServiceStream`: a wake fd,
//! `drain` and `send_command`. It reconnects with backoff and resubscribes
//! after every reconnect; see `docs/hub.md`.

use crate::{
    hub::{MAJOR, MAX_ID, default_socket},
    service_stream::ServiceStreamBatch,
    services::{MAX_LINE, ServiceEnvelope, nonblocking},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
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
const INITIAL_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const MAX_FRAME: usize = MAX_LINE + 4096;
const CLIENT_NAME: &str = "hearth-client";

#[derive(Default)]
struct Shared {
    running: bool,
    observation: Option<ServiceEnvelope<Value>>,
    raw: Option<String>,
    observation_changed: bool,
    action_results: VecDeque<Value>,
    outstanding: VecDeque<String>,
    failure: Option<String>,
}

pub struct HubStream {
    commands: SyncSender<Vec<u8>>,
    command_wake: UnixStream,
    notifications_read: UnixStream,
    shared: Arc<Mutex<Shared>>,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    service: String,
}

impl HubStream {
    /// Subscribes to `service` on the default hub socket.
    pub fn spawn(service: &str) -> Result<Self> {
        Self::spawn_at(default_socket()?, service)
    }

    pub fn spawn_at(socket: PathBuf, service: &str) -> Result<Self> {
        let (commands, command_rx) = mpsc::sync_channel(COMMAND_CAPACITY);
        let (command_wake, worker_wake) = UnixStream::pair()?;
        let (notifications_read, notifications_write) = UnixStream::pair()?;
        for stream in [
            &command_wake,
            &worker_wake,
            &notifications_read,
            &notifications_write,
        ] {
            stream.set_nonblocking(true)?;
        }
        let shared = Arc::new(Mutex::new(Shared::default()));
        let stopping = Arc::new(AtomicBool::new(false));
        let context = ClientThread {
            socket,
            service: service.to_owned(),
            commands: command_rx,
            wake: worker_wake,
            notifications: notifications_write,
            shared: shared.clone(),
            stopping: stopping.clone(),
        };
        let thread = thread::Builder::new()
            .name("hearth-hub-client".into())
            .spawn(move || run(context))
            .context("Start hub client thread")?;
        Ok(Self {
            commands,
            command_wake,
            notifications_read,
            shared,
            stopping,
            thread: Some(thread),
            service: service.to_owned(),
        })
    }

    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.notifications_read.as_fd()
    }

    /// Takes the worker command `{type:"action", request_id, request}` and
    /// sends the request to the hub as an action on this service.
    pub fn send_command(&self, command: &Value) -> Result<()> {
        let request_id = command
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= MAX_ID && !id.chars().any(char::is_control))
            .context("Hub command needs a request_id of 1–116 bytes")?;
        let request = command
            .get("request")
            .filter(|request| request.is_object())
            .context("Hub command needs an object request")?;
        let mut line = serde_json::to_vec(&json!({
            "type": "action", "service": self.service,
            "request_id": request_id, "body": request
        }))
        .context("Encode hub action")?;
        ensure!(
            line.len() < crate::hub::MAX_CLIENT_LINE,
            "Hub action is too large"
        );
        line.push(b'\n');
        let mut shared = self.shared.lock().expect("hub client state poisoned");
        ensure!(shared.running, "Hub is unavailable");
        ensure!(
            shared.action_results.len() + shared.outstanding.len() < RESULT_CAPACITY,
            "Hub result queue is full"
        );
        ensure!(
            !shared.outstanding.iter().any(|id| id == request_id),
            "Hub request_id is already outstanding"
        );
        self.commands.try_send(line).map_err(|error| match error {
            TrySendError::Full(_) => anyhow::anyhow!("Hub command queue is full"),
            TrySendError::Disconnected(_) => anyhow::anyhow!("Hub client is stopped"),
        })?;
        shared.outstanding.push_back(request_id.into());
        signal(&self.command_wake);
        Ok(())
    }

    pub fn drain(&mut self) -> ServiceStreamBatch {
        self.drain_with_raw().0
    }

    /// Also returns the body of the latest observation exactly as the hub
    /// sent it. Hub-synthesized unavailability has no raw body.
    pub fn drain_with_raw(&mut self) -> (ServiceStreamBatch, Option<String>) {
        drain_signal(&self.notifications_read);
        let mut shared = self.shared.lock().expect("hub client state poisoned");
        let batch = ServiceStreamBatch {
            observation: shared.observation.take(),
            observation_changed: std::mem::take(&mut shared.observation_changed),
            action_results: shared.action_results.drain(..).collect(),
            failure: shared.failure.take(),
        };
        (batch, shared.raw.take())
    }
}

impl Drop for HubStream {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        signal(&self.command_wake);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct ClientThread {
    socket: PathBuf,
    service: String,
    commands: mpsc::Receiver<Vec<u8>>,
    wake: UnixStream,
    notifications: UnixStream,
    shared: Arc<Mutex<Shared>>,
    stopping: Arc<AtomicBool>,
}

fn run(context: ClientThread) {
    let mut backoff = INITIAL_BACKOFF;
    while !context.stopping.load(Ordering::SeqCst) {
        let (reason, connected) = match connect(&context.socket) {
            Ok(stream) => {
                let mut ran = false;
                let reason = serve(&context, stream, &mut ran);
                (reason, ran)
            }
            Err(error) => (format!("Connect hub: {error:#}"), false),
        };
        if connected {
            backoff = INITIAL_BACKOFF;
        }
        {
            let mut state = context.shared.lock().expect("hub client state poisoned");
            state.running = false;
            discard(&context.commands);
            invalidate(&mut state, &context.service, &reason);
            finish_outstanding(&mut state, "Hub connection lost");
        }
        signal(&context.notifications);
        if wait(backoff, &context.wake, &context.stopping) {
            break;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
    let mut state = context.shared.lock().expect("hub client state poisoned");
    state.running = false;
    discard(&context.commands);
    finish_outstanding(&mut state, "Hub client stopped before command result");
    drop(state);
    signal(&context.notifications);
}

fn connect(path: &Path) -> Result<UnixStream> {
    let stream = UnixStream::connect(path).with_context(|| path.display().to_string())?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

/// Returns why the connection ended; `ran` records a completed handshake.
fn serve(context: &ClientThread, stream: UnixStream, ran: &mut bool) -> String {
    let hello = json!({"type": "hello", "major": MAJOR, "client": CLIENT_NAME});
    let subscribe = json!({"type": "subscribe", "service": context.service});
    let mut output: Vec<u8> = Vec::new();
    for message in [&hello, &subscribe] {
        output.extend(serde_json::to_vec(message).unwrap_or_default());
        output.push(b'\n');
    }
    let mut input: Vec<u8> = Vec::new();
    let mut greeted = false;
    loop {
        if context.stopping.load(Ordering::SeqCst) {
            return "Hub client stopped".into();
        }
        let mut fds = [
            libc::pollfd {
                fd: context.wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN | if output.is_empty() { 0 } else { libc::POLLOUT },
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, 1000) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return format!("Poll hub: {error}");
        }
        if fds[0].revents != 0 {
            drain_signal(&context.wake);
            while let Ok(line) = context.commands.try_recv() {
                output.extend(line);
            }
        }
        if fds[1].revents & libc::POLLOUT != 0 || !output.is_empty() {
            match (&stream).write(&output) {
                Ok(count) => {
                    output.drain(..count);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return format!("Write hub: {error}"),
            }
        }
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let mut bytes = [0u8; 16384];
            loop {
                match (&stream).read(&mut bytes) {
                    Ok(0) => return "Hub closed the connection".into(),
                    Ok(count) => input.extend_from_slice(&bytes[..count]),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return format!("Read hub: {error}"),
                }
            }
            while let Some(end) = input.iter().position(|byte| *byte == b'\n') {
                if end >= MAX_FRAME {
                    return "Hub frame exceeds its size bound".into();
                }
                let line: Vec<u8> = input.drain(..=end).collect();
                match accept(context, &line, &mut greeted) {
                    Ok(()) => *ran |= greeted,
                    Err(error) => return format!("{error:#}"),
                }
            }
            if input.len() >= MAX_FRAME {
                return "Hub frame exceeds its size bound".into();
            }
        }
    }
}

fn accept(context: &ClientThread, line: &[u8], greeted: &mut bool) -> Result<()> {
    let value: Value = serde_json::from_slice(line).context("Invalid hub frame")?;
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    if !*greeted {
        ensure!(kind == "hello", "Hub spoke before hello");
        ensure!(
            value.get("major").and_then(Value::as_u64) == Some(MAJOR),
            "Hub speaks another protocol major"
        );
        *greeted = true;
        context
            .shared
            .lock()
            .expect("hub client state poisoned")
            .running = true;
        signal(&context.notifications);
        return Ok(());
    }
    if value.get("service").and_then(Value::as_str) != Some(context.service.as_str()) {
        return Ok(());
    }
    let mut state = context.shared.lock().expect("hub client state poisoned");
    match kind {
        "observation" => {
            let Some(body) = value.get("body") else {
                return Ok(());
            };
            match serde_json::from_value::<ServiceEnvelope<Value>>(body.clone()) {
                Ok(envelope) => {
                    state.observation = Some(envelope);
                    state.raw = serde_json::to_string(body).ok();
                    state.observation_changed = true;
                }
                Err(error) => {
                    invalidate(
                        &mut state,
                        &context.service,
                        &format!("Bad observation: {error}"),
                    );
                }
            }
        }
        "unavailable" => {
            let reason = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Service unavailable");
            invalidate(&mut state, &context.service, reason);
        }
        "result" => {
            let Some(body) = value.get("body") else {
                return Ok(());
            };
            let id = body.get("request_id").and_then(Value::as_str).unwrap_or("");
            if let Some(index) = state.outstanding.iter().position(|pending| pending == id) {
                state.outstanding.remove(index);
                state.action_results.push_back(body.clone());
            }
        }
        _ => {}
    }
    drop(state);
    signal(&context.notifications);
    Ok(())
}

fn invalidate(state: &mut Shared, service: &str, reason: &str) {
    state.observation = Some(ServiceEnvelope::observed_service(
        service,
        Err(anyhow::anyhow!(reason.to_owned())),
    ));
    state.raw = None;
    state.observation_changed = true;
    state.failure = Some(reason.to_owned());
}

fn finish_outstanding(state: &mut Shared, reason: &str) {
    while let Some(request_id) = state.outstanding.pop_front() {
        state.action_results.push_back(json!({
            "type": "result", "request_id": request_id,
            "status": "unknown", "error": reason,
        }));
    }
}

fn discard(commands: &mpsc::Receiver<Vec<u8>>) {
    while !matches!(
        commands.try_recv(),
        Err(TryRecvError::Empty | TryRecvError::Disconnected)
    ) {}
}

fn signal(stream: &UnixStream) {
    let _ = (&*stream).write(&[1]);
}

fn drain_signal(stream: &UnixStream) {
    let mut bytes = [0; 128];
    loop {
        match (&*stream).read(&mut bytes) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// True when `stopping` was set during the wait.
fn wait(delay: Duration, wake: &UnixStream, stopping: &AtomicBool) -> bool {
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
        if unsafe { libc::poll(&mut fd, 1, timeout) } > 0 {
            drain_signal(wake);
        }
    }
    true
}

/// `hearth hub-cat SERVICE`: writes each observation body to stdout, one per
/// line, until SIGTERM or a closed stdout.
pub fn hub_cat(service: &str, socket: Option<&Path>) -> Result<()> {
    let (signals, write) = UnixStream::pair()?;
    nonblocking(signals.as_raw_fd())?;
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::low_level::pipe::register(signal, write.try_clone()?)?;
    }
    let mut stream = match socket {
        Some(path) => HubStream::spawn_at(path.to_owned(), service)?,
        None => HubStream::spawn(service)?,
    };
    let mut stdout = io::stdout().lock();
    loop {
        let mut fds = [
            libc::pollfd {
                fd: signals.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stream.wake_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(io::Error::last_os_error()).context("poll");
        }
        if fds[0].revents != 0 {
            return Ok(());
        }
        if let (_, Some(raw)) = stream.drain_with_raw()
            && (writeln!(stdout, "{raw}").is_err() || stdout.flush().is_err())
        {
            return Ok(());
        }
    }
}
