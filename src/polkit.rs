//! Password prompts: the polkit authentication agent and the pieces it shares
//! with `hearth-askpass`.
//!
//! Keystrokes stay in this process. The config root's view program draws the
//! prompt but is told only whether something was typed, never what.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    future::poll_fn,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{fs::OpenOptionsExt, net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    task::{Poll, Waker},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zbus::{
    blocking::{Connection, Proxy, connection::Builder},
    message::Header,
    zvariant::{OwnedObjectPath, OwnedValue, Value as Variant},
};
use zeroize::{Zeroize, Zeroizing};

use crate::{config::Config, window_host};

/// `PAM_MAX_RESP_SIZE` less the newline and terminator the helper's read needs.
pub const ENTRY_LIMIT: usize = 510;
pub const AGENT_PATH: &str = "/org/hearth/PolkitAgent";

const POLKIT: &str = "org.freedesktop.PolicyKit1";
const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
const ATTEMPTS: u32 = 3;
const QUEUE: usize = 4;
const TEXT_LIMIT: usize = 300;
const MASK_LIMIT: usize = 40;
const MESSAGE_LIMIT: usize = 1024 * 1024;
const HELPER_LINE_LIMIT: usize = 16 * 1024;
const START_TIMEOUT: Duration = Duration::from_secs(10);
const STEP: Duration = Duration::from_millis(30);

/// What the prompt shows. None of it is typed by the user.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct View {
    pub title: String,
    pub body: String,
    pub detail: String,
    pub prompt: String,
    pub echo: bool,
    pub busy: bool,
    pub error: String,
    pub error_is_error: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Response {
    Submit(Zeroizing<String>),
    Cancel,
}

pub enum Gesture<'a> {
    Text(&'a str),
    Key {
        node: &'a str,
        name: &'a str,
        ctrl: bool,
    },
    Activate(&'a str),
}

/// The password field. It is allocated at full size once, because growing
/// would free an unwiped copy.
pub struct Form {
    entry: Zeroizing<String>,
    pub busy: bool,
}

fn empty_entry() -> Zeroizing<String> {
    Zeroizing::new(String::with_capacity(ENTRY_LIMIT))
}

impl Default for Form {
    fn default() -> Self {
        Self {
            entry: empty_entry(),
            busy: false,
        }
    }
}

impl Form {
    pub fn is_empty(&self) -> bool {
        self.entry.is_empty()
    }

    pub fn clear(&mut self) {
        self.entry.zeroize();
    }

    /// The field's contents as drawn: `None` while empty.
    pub fn display(&self, echo: bool) -> Option<String> {
        if self.entry.is_empty() {
            None
        } else if echo {
            Some(self.entry.to_string())
        } else {
            Some("•".repeat(self.entry.chars().count().min(MASK_LIMIT)))
        }
    }

    pub fn apply(&mut self, gesture: Gesture<'_>) -> Option<Response> {
        match gesture {
            Gesture::Activate("auth-cancel") => Some(Response::Cancel),
            Gesture::Activate("auth-submit" | "auth-enter") => self.submit(),
            Gesture::Activate(_) => None,
            Gesture::Key { name: "Escape", .. } => Some(Response::Cancel),
            Gesture::Key {
                node: "auth-cancel",
                name: "Return" | "space",
                ..
            } => Some(Response::Cancel),
            Gesture::Key { name: "Return", .. } => self.submit(),
            Gesture::Key {
                node: "auth-submit" | "auth-enter",
                name: "space",
                ..
            } => self.submit(),
            Gesture::Key { name, ctrl, .. } => {
                if (ctrl && name == "u") || (ctrl && name == "BackSpace") {
                    self.clear();
                } else if name == "BackSpace" {
                    self.entry.pop();
                }
                None
            }
            Gesture::Text(text) => {
                let text = text.trim_end_matches(['\r', '\n']);
                if !self.busy
                    && !text.chars().any(char::is_control)
                    && self.entry.len() + text.len() <= ENTRY_LIMIT
                {
                    self.entry.push_str(text);
                }
                None
            }
        }
    }

    /// Applies `gesture`; the flag says whether the field now draws differently.
    pub fn edit(&mut self, gesture: Gesture<'_>) -> (Option<Response>, bool) {
        let before = self.entry.len();
        let response = self.apply(gesture);
        (response, self.entry.len() != before)
    }

    fn submit(&mut self) -> Option<Response> {
        (!self.busy).then(|| Response::Submit(std::mem::replace(&mut self.entry, empty_entry())))
    }
}

/// A prompt on screen.
pub trait Dialog {
    fn show(&mut self, view: &View) -> Result<()>;
    /// Waits up to `wait` for the user. A dialog that went away reports `Cancel`.
    fn next(&mut self, wait: Duration) -> Result<Option<Response>>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperEvent {
    Prompt { echo: bool, text: String },
    Info(String),
    Error(String),
    Success,
    Failure,
}

/// One PAM conversation run by `polkit-agent-helper-1`.
pub trait Conversation {
    fn next(&mut self, wait: Duration) -> Result<Option<HelperEvent>>;
    fn respond(&mut self, secret: &str) -> Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Authenticated,
    Cancelled,
    TimedOut,
    Failed,
}

/// Control and bidirectional-override characters could disguise what is asked.
pub fn sanitize(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .take(TEXT_LIMIT)
        .collect();
    flat.trim().to_owned()
}

/// Drives one polkit authentication to its end. Every path other than the
/// helper reporting success denies.
pub fn converse(
    dialog: &mut dyn Dialog,
    start: &mut dyn FnMut() -> Result<Box<dyn Conversation>>,
    view: View,
    cancelled: &dyn Fn() -> bool,
    deadline: Instant,
) -> Outcome {
    drive(dialog, start, view, cancelled, deadline).unwrap_or_else(|error| {
        eprintln!("authentication failed: {error:#}");
        Outcome::Failed
    })
}

fn drive(
    dialog: &mut dyn Dialog,
    start: &mut dyn FnMut() -> Result<Box<dyn Conversation>>,
    mut view: View,
    cancelled: &dyn Fn() -> bool,
    deadline: Instant,
) -> Result<Outcome> {
    view.busy = true;
    view.prompt = "Password".into();
    dialog.show(&view)?;
    let mut helper = start()?;
    let mut failures = 0;
    loop {
        if cancelled() {
            return Ok(Outcome::Cancelled);
        }
        if Instant::now() >= deadline {
            return Ok(Outcome::TimedOut);
        }
        match helper.next(STEP)? {
            Some(HelperEvent::Prompt { echo, text }) => {
                view.prompt = sanitize(text.trim_end().trim_end_matches(':'));
                view.echo = echo;
                view.busy = false;
                dialog.show(&view)?;
            }
            Some(HelperEvent::Info(text)) => {
                view.error = sanitize(&text);
                view.error_is_error = false;
                dialog.show(&view)?;
            }
            Some(HelperEvent::Error(text)) => {
                view.error = sanitize(&text);
                view.error_is_error = true;
                dialog.show(&view)?;
            }
            Some(HelperEvent::Success) => return Ok(Outcome::Authenticated),
            Some(HelperEvent::Failure) => {
                failures += 1;
                if failures >= ATTEMPTS {
                    return Ok(Outcome::Failed);
                }
                view.error = "Authentication failed. Try again.".into();
                view.error_is_error = true;
                view.busy = true;
                dialog.show(&view)?;
                helper = start()?;
            }
            None => {}
        }
        match dialog.next(STEP)? {
            Some(Response::Cancel) => return Ok(Outcome::Cancelled),
            Some(Response::Submit(secret)) if !view.busy => {
                view.busy = true;
                view.error.clear();
                helper.respond(&secret)?;
                dialog.show(&view)?;
            }
            Some(Response::Submit(_)) | None => {}
        }
    }
}

/// The askpass prompt: the password, or `None` for cancel, timeout and failure.
pub fn ask(
    dialog: &mut dyn Dialog,
    prompt: &str,
    cancelled: &dyn Fn() -> bool,
    deadline: Instant,
) -> Result<Option<Zeroizing<String>>> {
    dialog.show(&View {
        title: "Authentication required".into(),
        body: sanitize(prompt),
        prompt: "Password".into(),
        ..View::default()
    })?;
    loop {
        if cancelled() || Instant::now() >= deadline {
            return Ok(None);
        }
        match dialog.next(STEP)? {
            Some(Response::Submit(secret)) => return Ok(Some(secret)),
            Some(Response::Cancel) => return Ok(None),
            None => {}
        }
    }
}

/// Newline framing over a buffer that never reallocates and is wiped as it drains.
pub struct LineBuffer {
    bytes: Zeroizing<Vec<u8>>,
    limit: usize,
}

const CHUNK: usize = 4096;

impl LineBuffer {
    pub fn new(limit: usize) -> Self {
        Self {
            bytes: Zeroizing::new(Vec::with_capacity(limit + CHUNK)),
            limit,
        }
    }

    /// One read; `false` at end of stream.
    pub fn read_from(&mut self, source: &mut dyn Read) -> Result<bool> {
        ensure!(self.bytes.len() <= self.limit, "Message exceeds its limit");
        let mut chunk = Zeroizing::new([0u8; CHUNK]);
        let count = source.read(&mut chunk[..])?;
        self.bytes.extend_from_slice(&chunk[..count]);
        Ok(count > 0)
    }

    pub fn next_line(&mut self) -> Option<Zeroizing<Vec<u8>>> {
        let end = self.bytes.iter().position(|byte| *byte == b'\n')?;
        let line = Zeroizing::new(self.bytes[..end].to_vec());
        let length = self.bytes.len();
        self.bytes.copy_within(end + 1.., 0);
        let rest = length - end - 1;
        self.bytes[rest..].fill(0);
        self.bytes.truncate(rest);
        Some(line)
    }
}

fn readable(fd: i32, wait: Duration) -> Result<bool> {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let wait = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: one initialised pollfd, and the count matches.
    let ready = unsafe { libc::poll(&mut poll, 1, wait) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        ensure!(error.kind() == io::ErrorKind::Interrupted, "poll: {error}");
    }
    Ok(ready > 0)
}

/// Undoes `g_strescape`, which the helper applies to what PAM says.
pub fn unescape(line: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(line.len());
    let mut bytes = line.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        match bytes.next() {
            Some(b'b') => out.push(8),
            Some(b'f') => out.push(12),
            Some(b'n') => out.push(b'\n'),
            Some(b'r') => out.push(b'\r'),
            Some(b't') => out.push(b'\t'),
            Some(b'v') => out.push(11),
            Some(first @ b'0'..=b'7') => {
                let mut value = u32::from(first - b'0');
                for _ in 0..2 {
                    match bytes.peek() {
                        Some(digit @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(digit - b'0');
                            bytes.next();
                        }
                        _ => break,
                    }
                }
                out.push((value & 0xff) as u8);
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

pub fn parse_helper_line(line: &[u8]) -> Option<HelperEvent> {
    let text = String::from_utf8_lossy(&unescape(line)).into_owned();
    let (word, rest) = text.split_once(' ').unwrap_or((text.as_str(), ""));
    let rest = rest.to_owned();
    match word.trim_end() {
        "PAM_PROMPT_ECHO_OFF" => Some(HelperEvent::Prompt {
            echo: false,
            text: rest,
        }),
        "PAM_PROMPT_ECHO_ON" => Some(HelperEvent::Prompt {
            echo: true,
            text: rest,
        }),
        "PAM_TEXT_INFO" => Some(HelperEvent::Info(rest)),
        "PAM_ERROR_MSG" => Some(HelperEvent::Error(rest)),
        "SUCCESS" => Some(HelperEvent::Success),
        "FAILURE" => Some(HelperEvent::Failure),
        _ => None,
    }
}

/// How to reach the privileged helper: the setuid binary, or the socket that
/// newer polkit activates it on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Helper {
    Binary(PathBuf),
    Socket(PathBuf),
}

impl Helper {
    pub fn find() -> Result<Self> {
        let socket = Path::new("/run/polkit/agent-helper.socket");
        if socket.exists() {
            return Ok(Self::Socket(socket.into()));
        }
        [
            "/run/privileged/bin/polkit-agent-helper-1",
            "/usr/lib/polkit-1/polkit-agent-helper-1",
            "/usr/libexec/polkit-agent-helper-1",
        ]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .map(Self::Binary)
        .context("Cannot find polkit-agent-helper-1; pass --helper")
    }

    /// The cookie goes over the pipe, never in argv where any user could read it.
    pub fn start(&self, user: &str, cookie: &str) -> Result<Box<dyn Conversation>> {
        ensure!(
            !user.is_empty() && !user.starts_with('-') && !user.contains(['\n', '\0']),
            "Invalid user name"
        );
        ensure!(
            !cookie.is_empty() && cookie.len() <= 4096 && !cookie.contains(['\n', '\0']),
            "Invalid polkit cookie"
        );
        let (reader, mut writer, child, greeting) = match self {
            Self::Binary(path) => {
                let mut child = Command::new(path)
                    .arg(user)
                    .env_clear()
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .context("Cannot start the polkit helper")?;
                let writer = child.stdin.take().context("Helper has no input")?;
                let reader = child.stdout.take().context("Helper has no output")?;
                (
                    File::from(OwnedFd::from(reader)),
                    File::from(OwnedFd::from(writer)),
                    Some(child),
                    format!("{cookie}\n"),
                )
            }
            Self::Socket(path) => {
                let stream = UnixStream::connect(path).context("Cannot reach the polkit helper")?;
                (
                    File::from(OwnedFd::from(stream.try_clone()?)),
                    File::from(OwnedFd::from(stream)),
                    None,
                    format!("{user}\n{cookie}\n"),
                )
            }
        };
        writer.write_all(greeting.as_bytes())?;
        Ok(Box::new(HelperProcess {
            reader,
            writer: Some(writer),
            child,
            lines: LineBuffer::new(HELPER_LINE_LIMIT),
        }))
    }
}

struct HelperProcess {
    reader: File,
    writer: Option<File>,
    child: Option<Child>,
    lines: LineBuffer,
}

impl Conversation for HelperProcess {
    fn next(&mut self, wait: Duration) -> Result<Option<HelperEvent>> {
        if let Some(line) = self.lines.next_line() {
            return Ok(parse_helper_line(&line));
        }
        if readable(self.reader.as_raw_fd(), wait)? {
            ensure!(
                self.lines.read_from(&mut self.reader)?,
                "The polkit helper ended without a result"
            );
        }
        Ok(self
            .lines
            .next_line()
            .and_then(|line| parse_helper_line(&line)))
    }

    fn respond(&mut self, secret: &str) -> Result<()> {
        let writer = self.writer.as_mut().context("Helper input is closed")?;
        let mut line = Zeroizing::new(Vec::with_capacity(secret.len() + 1));
        line.extend_from_slice(secret.as_bytes());
        line.push(b'\n');
        writer.write_all(&line)?;
        Ok(())
    }
}

impl Drop for HelperProcess {
    fn drop(&mut self) {
        // End of input ends the PAM conversation even where the kill is refused.
        self.writer = None;
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = child.kill();
        if child.try_wait().ok().flatten().is_none() {
            thread::spawn(move || child.wait());
        }
    }
}

fn runtime_directory() -> Result<PathBuf> {
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?);
    let directory = runtime.join("hearth");
    window_host::private_directory(&directory)?;
    Ok(directory)
}

pub fn lock_path() -> Result<PathBuf> {
    Ok(runtime_directory()?.join("auth.lock"))
}

/// Held while a prompt is on screen, across every process that can show one.
pub fn try_lock(path: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)?;
    // SAFETY: the descriptor is open for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = io::Error::last_os_error();
    ensure!(
        error.kind() == io::ErrorKind::WouldBlock,
        "Cannot lock the prompt: {error}"
    );
    Ok(None)
}

/// Where the prompt's renderer and view program come from.
#[derive(Clone, Debug)]
pub struct Host {
    pub config: Config,
    pub view: PathBuf,
}

impl Host {
    pub const VIEW_NAME: &'static str = "auth-view.scm";

    pub fn resolve(config: Option<&Path>, view: Option<PathBuf>) -> Result<Self> {
        let config = Config::resolve(config)?;
        let view = view
            .or_else(|| config.scheme_dir().map(|dir| dir.join(Self::VIEW_NAME)))
            .filter(|path| path.is_file())
            .context("No prompt view: the config has no scheme/auth-view.scm")?;
        Ok(Self { config, view })
    }
}

fn die_with_parent(command: &mut Command) {
    // SAFETY: prctl is async-signal-safe and touches no memory of the parent.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

struct ViewProcess {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    lines: LineBuffer,
}

impl ViewProcess {
    fn start(host: &Host, modules: &Path) -> Result<Self> {
        let mut command = window_host::guile_command(modules, &host.config)?;
        command
            .arg(&host.view)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        die_with_parent(&mut command);
        let mut child = command.spawn().context("Cannot start the prompt view")?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            bail!("The prompt view has no pipes");
        };
        Ok(Self {
            child,
            input,
            output,
            lines: LineBuffer::new(MESSAGE_LIMIT),
        })
    }

    fn render(&mut self, request: &Value) -> Result<Vec<Value>> {
        #[derive(Deserialize)]
        struct Reply {
            nodes: Vec<Value>,
        }
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        self.input.write_all(&line)?;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if let Some(line) = self.lines.next_line() {
                return Ok(serde_json::from_slice::<Reply>(&line)
                    .context("Invalid prompt view reply")?
                    .nodes);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "The prompt view did not answer");
            if readable(self.output.as_raw_fd(), left)? {
                ensure!(
                    self.lines.read_from(&mut self.output)?,
                    "The prompt view stopped"
                );
            }
        }
    }
}

impl Drop for ViewProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Deserialize)]
struct RendererMessage {
    r#type: String,
    status: Option<String>,
    reason: Option<String>,
    event: Option<String>,
    key: Option<String>,
    name: Option<String>,
    text: Option<String>,
    modifiers: Option<Vec<String>>,
    visible: Option<bool>,
    width: Option<u32>,
    height: Option<u32>,
}

impl Drop for RendererMessage {
    fn drop(&mut self) {
        self.text.zeroize();
    }
}

/// The overlay renderer with this process as the owner of its channel.
pub struct HostDialog {
    // Declared first so the window closes before its socket directory goes.
    _renderer: window_host::Process,
    stream: UnixStream,
    lines: LineBuffer,
    view_process: ViewProcess,
    form: Form,
    view: View,
    size: Option<(u32, u32)>,
    template: Vec<Value>,
    drawn: Option<(View, bool, (u32, u32))>,
    epoch: u64,
    seq: u64,
    shown_at: Instant,
    _directory: window_host::PrivateDirectory,
}

const CHANNEL: &str = "auth";

impl HostDialog {
    pub fn open(host: &Host) -> Result<Self> {
        let executable = std::env::current_exe()?;
        let modules = window_host::scheme_directory(&executable)?;
        let renderer_program = executable
            .parent()
            .context("Cannot locate Hearth binaries")?
            .join("hearth");
        let root = runtime_directory()?.join("auth");
        window_host::private_directory(&root)?;
        let directory = window_host::PrivateDirectory::unique_child(&root, "p")?;
        let socket = directory.path().join("ui.sock");
        let view_process = ViewProcess::start(host, &modules)?;
        let mut command = Command::new(renderer_program);
        command
            .args(["--stage", "--stage-visible", "--stage-exit-on-hide"])
            .args(["--channel", CHANNEL, "--ui-socket"])
            .arg(&socket)
            .arg("--stage-control")
            .arg(directory.path().join("ctl.sock"))
            .args(host.config.renderer_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        die_with_parent(&mut command);
        let renderer = window_host::Process::spawn(
            &mut command,
            Duration::from_secs(1),
            "Cannot start the prompt renderer",
        )?;
        let deadline = Instant::now() + START_TIMEOUT;
        let stream = loop {
            match UnixStream::connect(&socket) {
                Ok(stream) => break stream,
                Err(error) if Instant::now() >= deadline => {
                    return Err(error).context("The prompt renderer did not start");
                }
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        };
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as u64;
        let mut dialog = Self {
            _renderer: renderer,
            stream,
            lines: LineBuffer::new(MESSAGE_LIMIT),
            view_process,
            form: Form::default(),
            view: View::default(),
            size: None,
            template: Vec::new(),
            drawn: None,
            epoch,
            seq: 0,
            shown_at: Instant::now(),
            _directory: directory,
        };
        dialog.send(&json!({"type":"hello","major":2,
            "capabilities":["channels","patch","input"],
            "required_capabilities":["patch","layout","flow_order","input_region","font"]}))?;
        dialog.baseline(Vec::new())?;
        Ok(dialog)
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let mut line = Zeroizing::new(serde_json::to_vec(message)?);
        line.push(b'\n');
        self.stream.write_all(&line)?;
        Ok(())
    }

    fn baseline(&mut self, nodes: Vec<Value>) -> Result<()> {
        self.seq += 1;
        self.send(
            &json!({"type":"baseline","channel":CHANNEL,"epoch":self.epoch,"seq":self.seq,
            "nodes":nodes,"data":{"sensitive":true}}),
        )
    }

    fn draw(&mut self) -> Result<()> {
        let Some(size) = self.size else {
            return Ok(());
        };
        let filled = !self.form.is_empty();
        let key = (self.view.clone(), filled, size);
        if self.drawn.as_ref() != Some(&key) {
            let mut request = serde_json::to_value(&self.view)?;
            request["width"] = size.0.into();
            request["height"] = size.1.into();
            request["filled"] = filled.into();
            self.template = self.view_process.render(&request)?;
            self.drawn = Some(key);
        }
        let mut nodes = self.template.clone();
        set_entry(&mut nodes, self.form.display(self.view.echo));
        self.baseline(nodes)
    }

    fn handle(&mut self, mut message: RendererMessage) -> Result<Option<Response>> {
        match message.r#type.as_str() {
            "hello" | "ack" => ensure!(
                message.status.as_deref() != Some("rejected"),
                "The renderer refused the prompt: {}",
                message.reason.as_deref().unwrap_or("no reason")
            ),
            "viewport" if message.visible == Some(true) => {
                if let (Some(width), Some(height)) = (message.width, message.height)
                    && width > 0
                    && height > 0
                    && self.size != Some((width, height))
                {
                    self.size = Some((width, height));
                    self.draw()?;
                }
            }
            "input" => {
                let text = Zeroizing::new(message.text.take().unwrap_or_default());
                let node = message.key.as_deref().unwrap_or_default();
                let gesture = match message.event.as_deref() {
                    Some("activate") => Gesture::Activate(node),
                    Some("text") => Gesture::Text(&text),
                    Some("keypress") => Gesture::Key {
                        node,
                        name: message.name.as_deref().unwrap_or_default(),
                        ctrl: message
                            .modifiers
                            .as_ref()
                            .is_some_and(|list| list.iter().any(|m| m == "ctrl")),
                    },
                    _ => return Ok(None),
                };
                let (response, changed) = self.form.edit(gesture);
                // Each redraw moves the scene on, so idle ones are skipped.
                if changed {
                    self.draw()?;
                }
                return Ok(response);
            }
            _ => {}
        }
        Ok(None)
    }
}

/// Puts the typed text into the view's placeholder node.
pub fn set_entry(nodes: &mut [Value], shown: Option<String>) {
    let Some(shown) = shown else {
        return;
    };
    if let Some(node) = nodes.iter_mut().find(|node| node["key"] == "auth-entry") {
        node["text"] = shown.into();
    }
}

impl Dialog for HostDialog {
    fn show(&mut self, view: &View) -> Result<()> {
        // A new request for input must not inherit what was typed before it.
        if view.busy {
            self.form.clear();
        }
        self.form.busy = view.busy;
        self.view = view.clone();
        self.draw()
    }

    fn next(&mut self, wait: Duration) -> Result<Option<Response>> {
        ensure!(
            self.size.is_some() || self.shown_at.elapsed() < START_TIMEOUT,
            "The prompt never appeared"
        );
        let mut wait = wait;
        // Drained whole: one keystroke brings several renderer messages.
        for _ in 0..16 {
            while let Some(line) = self.lines.next_line() {
                let message = serde_json::from_slice(&line).context("Invalid renderer message")?;
                if let Some(response) = self.handle(message)? {
                    return Ok(Some(response));
                }
            }
            if !readable(self.stream.as_raw_fd(), wait)? {
                break;
            }
            // Escape hides the overlay, which ends the renderer.
            if !matches!(self.lines.read_from(&mut self.stream), Ok(true)) {
                return Ok(Some(Response::Cancel));
            }
            wait = Duration::ZERO;
        }
        Ok(None)
    }
}

/// One `BeginAuthentication` call, with every field as polkit reported it.
#[derive(Clone)]
pub struct Request {
    pub action_id: String,
    pub message: String,
    pub cookie: String,
    pub uid: u32,
    pub user: String,
    pub caller_pid: Option<u32>,
}

impl Request {
    pub fn view(&self) -> View {
        let user = sanitize(&self.user);
        let body = match self.caller_pid {
            Some(pid) => format!("Authenticating as {user} · requested by process {pid}"),
            None => format!("Authenticating as {user}"),
        };
        View {
            title: sanitize(&self.message),
            body,
            detail: sanitize(&self.action_id),
            ..View::default()
        }
    }
}

pub type Identity = (String, HashMap<String, OwnedValue>);

/// The session user when polkit accepts them, else the first user it offers.
pub fn choose_identity(identities: &[Identity], own: u32) -> Option<u32> {
    let users: Vec<u32> = identities
        .iter()
        .filter(|(kind, _)| kind == "unix-user")
        .filter_map(|(_, details)| details.get("uid").and_then(|v| u32::try_from(v).ok()))
        .collect();
    users
        .iter()
        .find(|uid| **uid == own)
        .or_else(|| users.first())
        .copied()
}

fn user_name(uid: u32) -> Option<String> {
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: passwd is plain data that getpwuid_r fills.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result = std::ptr::null_mut();
    // SAFETY: every pointer is valid and the buffer length matches.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return None;
    }
    // SAFETY: on success pw_name is a terminated string inside the buffer.
    let name = unsafe { std::ffi::CStr::from_ptr(entry.pw_name) };
    name.to_str().ok().map(str::to_owned)
}

#[derive(Default)]
struct Slot(Mutex<(Option<Outcome>, Option<Waker>)>);

impl Slot {
    fn finish(&self, outcome: Outcome) {
        if let Ok(mut state) = self.0.lock() {
            state.0 = Some(outcome);
            if let Some(waker) = state.1.take() {
                waker.wake();
            }
        }
    }

    async fn wait(&self) -> Outcome {
        poll_fn(|context| {
            let Ok(mut state) = self.0.lock() else {
                return Poll::Ready(Outcome::Failed);
            };
            match state.0 {
                Some(outcome) => Poll::Ready(outcome),
                None => {
                    state.1 = Some(context.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
}

struct Job {
    request: Request,
    cancelled: Arc<AtomicBool>,
    slot: Arc<Slot>,
}

type Active = Arc<Mutex<Vec<(String, Arc<AtomicBool>)>>>;

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
pub enum AgentError {
    Failed(String),
    Cancelled(String),
}

struct Agent {
    authority: String,
    uid: u32,
    jobs: SyncSender<Job>,
    active: Active,
}

impl Agent {
    /// Anyone on the system bus can address us; only polkitd may raise a prompt.
    fn verify(&self, header: &Header<'_>) -> std::result::Result<(), AgentError> {
        if header.sender().map(|sender| sender.as_str()) == Some(self.authority.as_str()) {
            Ok(())
        } else {
            Err(AgentError::Failed("Caller is not polkit".into()))
        }
    }

    fn enqueue(&self, request: Request) -> std::result::Result<Arc<Slot>, AgentError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let slot = Arc::new(Slot::default());
        let mut active = self
            .active
            .lock()
            .map_err(|_| AgentError::Failed("Agent unavailable".into()))?;
        if active.len() >= QUEUE || active.iter().any(|(c, _)| *c == request.cookie) {
            return Err(AgentError::Failed(
                "Too many authentication requests".into(),
            ));
        }
        active.push((request.cookie.clone(), cancelled.clone()));
        let cookie = request.cookie.clone();
        if self
            .jobs
            .try_send(Job {
                request,
                cancelled,
                slot: slot.clone(),
            })
            .is_err()
        {
            active.retain(|(c, _)| *c != cookie);
            return Err(AgentError::Failed("Agent is busy".into()));
        }
        Ok(slot)
    }
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl Agent {
    #[allow(clippy::too_many_arguments)]
    async fn begin_authentication(
        &self,
        action_id: &str,
        message: &str,
        _icon_name: &str,
        details: HashMap<String, String>,
        cookie: &str,
        identities: Vec<Identity>,
        #[zbus(header)] header: Header<'_>,
    ) -> std::result::Result<(), AgentError> {
        self.verify(&header)?;
        let uid = choose_identity(&identities, self.uid)
            .ok_or_else(|| AgentError::Failed("No user identity to authenticate".into()))?;
        let user =
            user_name(uid).ok_or_else(|| AgentError::Failed("Unknown user identity".into()))?;
        let slot = self.enqueue(Request {
            action_id: action_id.into(),
            message: message.into(),
            cookie: cookie.into(),
            uid,
            user,
            caller_pid: details
                .get("polkit.caller-pid")
                .and_then(|pid| pid.parse().ok()),
        })?;
        match slot.wait().await {
            Outcome::Authenticated => Ok(()),
            Outcome::Cancelled => Err(AgentError::Cancelled("Cancelled".into())),
            Outcome::TimedOut => Err(AgentError::Cancelled("Timed out".into())),
            Outcome::Failed => Err(AgentError::Failed("Authentication failed".into())),
        }
    }

    fn cancel_authentication(
        &self,
        cookie: &str,
        #[zbus(header)] header: Header<'_>,
    ) -> std::result::Result<(), AgentError> {
        self.verify(&header)?;
        if let Ok(active) = self.active.lock()
            && let Some((_, cancelled)) = active.iter().find(|(c, _)| c == cookie)
        {
            cancelled.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

pub type Handler = Box<dyn FnMut(&Request, &AtomicBool) -> Outcome + Send>;

pub struct AgentOptions {
    /// Private bus address for tests; the system bus otherwise.
    pub address: Option<String>,
    pub session_id: Option<String>,
    pub locale: String,
}

fn session_id(connection: &Connection, uid: u32) -> Result<String> {
    if let Ok(id) = std::env::var("XDG_SESSION_ID")
        && !id.is_empty()
    {
        return Ok(id);
    }
    const LOGIN: &str = "org.freedesktop.login1";
    let manager = Proxy::new(
        connection,
        LOGIN,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    let own: zbus::Result<OwnedObjectPath> =
        manager.call("GetSessionByPID", &(std::process::id(),));
    if let Ok(path) = own {
        let session = Proxy::new(
            connection,
            LOGIN,
            path.as_str(),
            "org.freedesktop.login1.Session",
        )?;
        return Ok(session.get_property::<String>("Id")?);
    }
    // A user service belongs to no session, so take the user's seated one.
    let sessions: Vec<(String, u32, String, String, OwnedObjectPath)> =
        manager.call("ListSessions", &())?;
    sessions
        .into_iter()
        .find(|(_, owner, _, seat, _)| *owner == uid && !seat.is_empty())
        .map(|(id, ..)| id)
        .context("No login session to register for")
}

/// Registers with polkit and serves until `stop`, running one prompt at a time.
pub fn serve(options: AgentOptions, mut handler: Handler, stop: &AtomicBool) -> Result<()> {
    let connection = match &options.address {
        Some(address) => Builder::address(address.as_str())?,
        None => Builder::system()?,
    }
    .method_timeout(Duration::from_secs(10))
    .build()?;
    let bus = Proxy::new(
        &connection,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )?;
    let _: zbus::Result<u32> = bus.call("StartServiceByName", &(POLKIT, 0u32));
    let authority: String = bus
        .call("GetNameOwner", &(POLKIT,))
        .context("polkit is not running")?;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let session = match options.session_id {
        Some(id) => id,
        None => session_id(&connection, uid)?,
    };
    let active: Active = Arc::default();
    let (jobs, queue) = mpsc::sync_channel::<Job>(QUEUE);
    let done = active.clone();
    thread::Builder::new()
        .name("hearth-polkit-prompt".into())
        .spawn(move || {
            for job in queue {
                let outcome = if job.cancelled.load(Ordering::SeqCst) {
                    Outcome::Cancelled
                } else {
                    handler(&job.request, &job.cancelled)
                };
                if let Ok(mut active) = done.lock() {
                    active.retain(|(cookie, _)| *cookie != job.request.cookie);
                }
                job.slot.finish(outcome);
            }
        })?;
    connection.object_server().at(
        AGENT_PATH,
        Agent {
            authority: authority.clone(),
            uid,
            jobs,
            active: active.clone(),
        },
    )?;
    let proxy = Proxy::new(
        &connection,
        authority.as_str(),
        AUTHORITY_PATH,
        "org.freedesktop.PolicyKit1.Authority",
    )?;
    let subject = (
        "unix-session",
        HashMap::from([("session-id", Variant::from(session.as_str()))]),
    );
    let _: () = proxy
        .call(
            "RegisterAuthenticationAgent",
            &(&subject, options.locale.as_str(), AGENT_PATH),
        )
        .context("Cannot register; another agent may already serve this session")?;
    let mut checked = Instant::now();
    let result = loop {
        if stop.load(Ordering::SeqCst) {
            break Ok(());
        }
        thread::sleep(Duration::from_millis(100));
        if checked.elapsed() >= Duration::from_secs(2) {
            checked = Instant::now();
            let owner: zbus::Result<String> = bus.call("GetNameOwner", &(POLKIT,));
            if owner.ok().as_deref() != Some(authority.as_str()) {
                break Err(anyhow::anyhow!("polkit restarted or the bus was lost"));
            }
        }
    };
    if let Ok(active) = active.lock() {
        for (_, cancelled) in active.iter() {
            cancelled.store(true, Ordering::SeqCst);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && active.lock().is_ok_and(|list| !list.is_empty()) {
        thread::sleep(Duration::from_millis(20));
    }
    let _: zbus::Result<()> = proxy.call("UnregisterAuthenticationAgent", &(&subject, AGENT_PATH));
    result
}
