//! The hub: one resident process that runs each shared service worker once
//! and relays it to every client. The protocol is specified in `docs/hub.md`.
//!
//! The whole hub is one poll loop on one thread. Worker readers never wait on
//! a client, and a client that cannot keep up is coalesced or disconnected.

use crate::{
    config::{Config, WorkerTable},
    services::{MAX_LINE, nonblocking},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
            process::ExitStatusExt,
        },
    },
    path::{Component, Path, PathBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

pub const MAJOR: u64 = 1;
pub const MAX_CLIENT_LINE: usize = 64 * 1024;
pub const MAX_BODY: usize = 16 * 1024;
pub const MAX_ID: usize = 116;
const MAX_QUEUE_FRAMES: usize = 256;
const MAX_QUEUE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PER_SUBSCRIBER: usize = 64;
const MAX_IN_FLIGHT: usize = 16;
const MAX_CONNECTIONS: usize = 64;
const MAX_STDIN_LINES: usize = 16;
const MAX_STDIN_BYTES: usize = 256 * 1024;
const MAX_STDERR_LINE: usize = 4096;
const MAX_WORKERS_FILE: usize = 64 * 1024;
const MAX_ENTRIES: usize = 64;
const DEFAULT_STALL: Duration = Duration::from_secs(10);
const HELLO_DEADLINE: Duration = Duration::from_secs(2);
const STOP_TERM_AFTER: Duration = Duration::from_millis(500);
const STOP_KILL_AFTER: Duration = Duration::from_secs(1);
const INITIAL_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const BACKOFF_RESET: Duration = Duration::from_secs(60);
const LOG_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_IDLE: Duration = Duration::from_millis(60_000);
/// Subscriber numbers start at 1, so 0 owns nothing.
const ORPHAN: u32 = 0;
const UNKNOWN_ERROR: &str = "Worker restarted; outcome unknown";
const UNSENT_ERROR: &str = "Worker restarted; request not sent";

fn log(message: impl std::fmt::Display) {
    eprintln!("hearth-hub: {message}");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Shared,
    SharedActions,
    Lease,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::SharedActions => "shared-actions",
            Self::Lease => "lease",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "shared" => Self::Shared,
            "shared-actions" => Self::SharedActions,
            "lease" => Self::Lease,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    Resident,
    OnDemand,
    Disabled,
}

impl Policy {
    pub fn name(self) -> &'static str {
        match self {
            Self::Resident => "resident",
            Self::OnDemand => "on-demand",
            Self::Disabled => "disabled",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "resident" => Self::Resident,
            "on-demand" => Self::OnDemand,
            "disabled" => Self::Disabled,
            _ => return None,
        })
    }
}

/// Lease lines are retained when `field` equals `equals`.
#[derive(Clone, Debug, PartialEq)]
pub struct Retain {
    pub field: String,
    pub equals: Value,
}

#[derive(Clone, Debug)]
pub struct ServiceSpec {
    pub name: String,
    pub class: Class,
    pub policy: Policy,
    pub idle: Duration,
    pub argv: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub retain: Option<Retain>,
    pub release_line: Option<Value>,
    builtin: bool,
}

/// The services Hearth ships, with workers resolved next to `bin_dir`.
pub fn builtins(bin_dir: &Path) -> Vec<ServiceSpec> {
    let busy = Retain {
        field: "busy".into(),
        equals: Value::Bool(false),
    };
    type Row<'a> = (&'a str, &'a str, &'a [&'a str], Class, Option<&'a Retain>);
    let table: [Row; 11] = [
        (
            "hyprland",
            "hearth-service",
            &["hyprland"],
            Class::Shared,
            None,
        ),
        ("upower", "hearth-service", &["upower"], Class::Shared, None),
        ("mpris", "hearth-service", &["mpris"], Class::Shared, None),
        ("weather", "hearth-weather", &[], Class::Shared, None),
        (
            "network",
            "hearth-network",
            &["--observe"],
            Class::Shared,
            None,
        ),
        (
            "bluetooth",
            "hearth-bluetooth",
            &["--observe"],
            Class::Shared,
            None,
        ),
        ("tasks", "hearth-tasks", &["--observe"], Class::Shared, None),
        ("audio", "hearth-audio", &[], Class::SharedActions, None),
        ("tray", "hearth-tray", &[], Class::SharedActions, None),
        (
            "tailscale",
            "hearth-tailscale",
            &[],
            Class::Lease,
            Some(&busy),
        ),
        (
            "syncthing",
            "hearth-syncthing",
            &[],
            Class::Lease,
            Some(&busy),
        ),
    ];
    table
        .into_iter()
        .map(|(name, program, args, class, retain)| {
            let mut argv: Vec<OsString> = vec![bin_dir.join(program).into_os_string()];
            argv.extend(args.iter().map(OsString::from));
            ServiceSpec {
                name: name.into(),
                class,
                policy: Policy::Resident,
                idle: DEFAULT_IDLE,
                argv,
                cwd: None,
                retain: retain.cloned(),
                release_line: None,
                builtin: true,
            }
        })
        .collect()
}

fn valid_service_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && name.len() <= 32
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A worker only a panel controller runs, declared without a `class`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivateWorker {
    pub name: String,
    /// The program as written: absolute, or relative to the config root.
    pub argv: Vec<String>,
    pub oneshot: bool,
}

#[derive(Debug, Default)]
pub struct Loaded {
    pub specs: Vec<ServiceSpec>,
    pub private: Vec<PrivateWorker>,
    pub problems: Vec<String>,
}

/// Merges the config's `workers.json` into the built-ins, format in
/// `docs/hub.md`. Problems are returned, never fatal: a config error must not
/// take the bar's services down.
pub fn parse_workers(text: &str, root: &Path, bin_dir: &Path) -> Loaded {
    let mut loaded = Loaded {
        specs: builtins(bin_dir),
        private: Vec::new(),
        problems: Vec::new(),
    };
    if text.len() > MAX_WORKERS_FILE {
        loaded.problems.push("exceeds 64 KiB".into());
        return loaded;
    }
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            loaded.problems.push(error.to_string());
            return loaded;
        }
    };
    let Some(top) = value.as_object() else {
        loaded.problems.push("must be an object".into());
        return loaded;
    };
    if top.get("version") != Some(&json!(1)) {
        loaded.problems.push("version must be 1".into());
        return loaded;
    }
    let mut seen = 0usize;
    for key in top.keys() {
        if !matches!(key.as_str(), "version" | "workers" | "builtins") {
            loaded.problems.push(format!("unknown field {key}"));
        }
    }
    let empty = Map::new();
    let section = |key: &str, problems: &mut Vec<String>| match top.get(key) {
        None => empty.clone(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            problems.push(format!("{key} must be an object"));
            Map::new()
        }
    };
    let builtins_section = section("builtins", &mut loaded.problems);
    let workers_section = section("workers", &mut loaded.problems);
    for (name, entry) in builtins_section {
        seen += 1;
        if seen > MAX_ENTRIES {
            loaded
                .problems
                .push("too many entries; rest skipped".into());
            break;
        }
        match builtin_policy(&entry) {
            Ok(policy) => match loaded.specs.iter_mut().find(|spec| spec.name == name) {
                Some(spec) => spec.policy = policy,
                None => loaded
                    .problems
                    .push(format!("builtins.{name}: not a built-in service")),
            },
            Err(error) => loaded.problems.push(format!("builtins.{name}: {error:#}")),
        }
    }
    for (name, entry) in workers_section {
        seen += 1;
        if seen > MAX_ENTRIES {
            loaded
                .problems
                .push("too many entries; rest skipped".into());
            break;
        }
        if entry
            .as_object()
            .is_some_and(|map| !map.contains_key("class"))
        {
            match private_worker(&name, &entry) {
                Ok(worker) => loaded.private.push(worker),
                Err(error) => loaded.problems.push(format!("workers.{name}: {error:#}")),
            }
            continue;
        }
        if loaded.specs.iter().any(|spec| spec.name == name) {
            loaded.problems.push(format!(
                "workers.{name}: name is taken; a config cannot replace a service"
            ));
            continue;
        }
        match worker_spec(&name, &entry, root) {
            Ok(spec) => loaded.specs.push(spec),
            Err(error) => loaded.problems.push(format!("workers.{name}: {error:#}")),
        }
    }
    loaded
}

/// The validated `argv` of a worker entry: 1 to 64 strings, a program that
/// never climbs out of its directory.
fn entry_argv(object: &Map<String, Value>) -> Result<Vec<&str>> {
    let argv = object
        .get("argv")
        .and_then(Value::as_array)
        .context("argv is required")?;
    ensure!((1..=64).contains(&argv.len()), "argv needs 1 to 64 strings");
    let mut args = Vec::with_capacity(argv.len());
    for arg in argv {
        let arg = arg.as_str().context("argv must hold strings")?;
        ensure!(!arg.contains('\0'), "argv must not contain NUL");
        args.push(arg);
    }
    ensure!(!args[0].is_empty(), "argv[0] is empty");
    ensure!(
        !Path::new(args[0])
            .components()
            .any(|component| component == Component::ParentDir),
        "argv[0] must not contain .."
    );
    Ok(args)
}

fn private_worker(name: &str, entry: &Value) -> Result<PrivateWorker> {
    ensure!(valid_service_name(name), "invalid worker name");
    let object = entry.as_object().context("must be an object")?;
    for key in object.keys() {
        ensure!(
            matches!(key.as_str(), "argv" | "oneshot"),
            "{key} needs a class; a worker without one is private to panels"
        );
    }
    let oneshot = match object.get("oneshot") {
        None => false,
        Some(value) => value.as_bool().context("oneshot must be a boolean")?,
    };
    Ok(PrivateWorker {
        name: name.into(),
        argv: entry_argv(object)?.into_iter().map(String::from).collect(),
        oneshot,
    })
}

fn builtin_policy(entry: &Value) -> Result<Policy> {
    let object = entry.as_object().context("must be an object")?;
    for key in object.keys() {
        ensure!(key == "policy", "only policy may change, not {key}");
    }
    let name = object
        .get("policy")
        .and_then(Value::as_str)
        .context("policy is required")?;
    Policy::parse(name).with_context(|| format!("unknown policy {name:?}"))
}

fn worker_spec(name: &str, entry: &Value, root: &Path) -> Result<ServiceSpec> {
    ensure!(valid_service_name(name), "invalid service name");
    let object = entry.as_object().context("must be an object")?;
    for key in object.keys() {
        ensure!(
            matches!(
                key.as_str(),
                "argv" | "class" | "policy" | "idle_ms" | "retain" | "release_line"
            ),
            "unknown field {key}"
        );
    }
    let args = entry_argv(object)?;
    let program = Path::new(args[0]);
    let class = object
        .get("class")
        .and_then(Value::as_str)
        .and_then(Class::parse)
        .context("class must be shared, shared-actions or lease")?;
    let policy = match object.get("policy") {
        None => Policy::Resident,
        Some(value) => value
            .as_str()
            .and_then(Policy::parse)
            .context("unknown policy")?,
    };
    let idle = match object.get("idle_ms") {
        None => DEFAULT_IDLE,
        Some(value) => {
            ensure!(policy == Policy::OnDemand, "idle_ms needs policy on-demand");
            let ms = value.as_u64().context("idle_ms must be a number")?;
            ensure!((1000..=3_600_000).contains(&ms), "idle_ms out of range");
            Duration::from_millis(ms)
        }
    };
    let retain = match object.get("retain") {
        None => None,
        Some(value) => {
            ensure!(class == Class::Lease, "retain needs class lease");
            let map = value.as_object().context("retain must be an object")?;
            let field = map
                .get("field")
                .and_then(Value::as_str)
                .context("retain.field is required")?;
            let equals = map.get("equals").context("retain.equals is required")?;
            ensure!(
                map.len() == 2 && !equals.is_object() && !equals.is_array(),
                "retain takes field and a scalar equals"
            );
            Some(Retain {
                field: field.into(),
                equals: equals.clone(),
            })
        }
    };
    let release_line = match object.get("release_line") {
        None => None,
        Some(value) => {
            ensure!(class == Class::Lease, "release_line needs class lease");
            ensure!(value.is_object(), "release_line must be an object");
            Some(value.clone())
        }
    };
    let mut argv: Vec<OsString> = args.iter().map(OsString::from).collect();
    if program.is_relative() {
        argv[0] = root.join(program).into_os_string();
    }
    Ok(ServiceSpec {
        name: name.into(),
        class,
        policy,
        idle,
        argv,
        cwd: Some(root.to_owned()),
        retain,
        release_line,
        builtin: false,
    })
}

/// Reads `workers.json` from the config root. Problems stay in the result.
pub fn load_services(config: &Config, bin_dir: &Path) -> Loaded {
    let plain = |problems| Loaded {
        specs: builtins(bin_dir),
        private: Vec::new(),
        problems,
    };
    let (Some(root), Some(path)) = (config.root(), config.workers_file()) else {
        return plain(Vec::new());
    };
    match fs::read_to_string(&path) {
        Ok(text) => {
            let mut loaded = parse_workers(&text, root, bin_dir);
            loaded.problems = loaded
                .problems
                .into_iter()
                .map(|problem| format!("{}: {problem}", path.display()))
                .collect();
            loaded
        }
        Err(error) => plain(vec![format!("Cannot read {}: {error}", path.display())]),
    }
}

/// `hearth check`: the same parse as the hub, but any problem is an error.
pub fn check_workers(config: &Config) -> Result<WorkerTable> {
    let loaded = load_services(config, Path::new("/"));
    ensure!(loaded.problems.is_empty(), "{}", loaded.problems.join("; "));
    Ok(WorkerTable {
        services: loaded
            .specs
            .into_iter()
            .filter(|spec| !spec.builtin)
            .collect(),
        private: loaded.private,
    })
}

pub fn default_socket() -> Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(runtime).join("hearth/hub.sock"))
}

type Frame = Rc<Vec<u8>>;

fn frame(value: &Value) -> Frame {
    let mut bytes = serde_json::to_vec(value).unwrap_or_default();
    bytes.push(b'\n');
    Rc::new(bytes)
}

fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
}

fn spliced(kind: &str, service: &str, generation: u64, retained: bool, body: &str) -> Frame {
    Rc::new(
        format!(
            "{{\"type\":\"{kind}\",\"service\":{},\"generation\":{generation},\"retained\":{retained},\"body\":{body}}}\n",
            quoted(service)
        )
        .into_bytes(),
    )
}

fn error_frame(reason: &str, kind: Option<&str>, service: Option<&str>) -> Frame {
    let mut value = json!({"type": "error", "reason": reason});
    if let Some(kind) = kind {
        value["request_type"] = kind.into();
    }
    if let Some(service) = service {
        value["service"] = service.into();
    }
    frame(&value)
}

fn unavailable_frame(service: &str, generation: u64, error: &str) -> Frame {
    frame(&json!({
        "type": "unavailable", "service": service, "generation": generation, "error": error
    }))
}

fn worker_frame(service: &str, generation: u64, state: &str, error: Option<&str>) -> Frame {
    frame(&json!({
        "type": "worker", "service": service, "generation": generation,
        "state": state, "error": error
    }))
}

fn synthetic_result(
    service: &str,
    generation: u64,
    client_id: &str,
    status: &str,
    error: &str,
) -> Frame {
    frame(&json!({
        "type": "result", "service": service, "generation": generation,
        "request_id": client_id,
        "body": {"type": "result", "request_id": client_id, "status": status, "error": error}
    }))
}

fn valid_request_id(id: &str) -> bool {
    (1..=MAX_ID).contains(&id.len()) && !id.chars().any(char::is_control)
}

struct Pending {
    id: String,
    owner: u32,
    client_id: String,
    started: bool,
}

struct Queued {
    bytes: Vec<u8>,
    id: Option<String>,
}

struct Stop {
    at: Instant,
    termed: bool,
}

struct Worker {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    stderr: Option<ChildStderr>,
    input: Vec<u8>,
    skipping: bool,
    errors: Vec<u8>,
    queue: VecDeque<Queued>,
    queue_bytes: usize,
    offset: usize,
    stop: Option<Stop>,
    started: Instant,
}

struct Service {
    spec: ServiceSpec,
    generation: u64,
    worker: Option<Worker>,
    seq: u64,
    retained: Option<(u64, String)>,
    latest: Option<(u64, String)>,
    lessee: Option<u32>,
    subscribers: BTreeSet<u32>,
    pending: Vec<Pending>,
    restart_at: Option<Instant>,
    backoff: Duration,
    restarts: u64,
    idle_since: Option<Instant>,
    dropped: u32,
    dropped_logged: Option<Instant>,
    last_drop: String,
}

impl Service {
    fn new(spec: ServiceSpec) -> Self {
        Self {
            spec,
            generation: 0,
            worker: None,
            seq: 0,
            retained: None,
            latest: None,
            lessee: None,
            subscribers: BTreeSet::new(),
            pending: Vec::new(),
            restart_at: None,
            backoff: INITIAL_BACKOFF,
            restarts: 0,
            idle_since: None,
            dropped: 0,
            dropped_logged: None,
            last_drop: String::new(),
        }
    }

    fn running(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.stop.is_none())
    }

    fn has_clients(&self) -> bool {
        !self.subscribers.is_empty() || self.lessee.is_some()
    }

    fn wanted(&self) -> bool {
        match self.spec.policy {
            Policy::Resident => true,
            Policy::OnDemand => self.has_clients(),
            Policy::Disabled => false,
        }
    }

    /// Keeps `sub`'s dispatched actions in flight, since the worker still
    /// answers them, but owned by no one: their results are dropped and their
    /// ids no longer count against `sub`.
    fn orphan(&mut self, sub: u32) {
        for pending in &mut self.pending {
            if pending.owner == sub {
                pending.owner = ORPHAN;
            }
        }
    }

    fn note_dropped(&mut self, why: &str) {
        self.dropped += 1;
        self.last_drop = why.into();
        self.log_dropped(false);
    }

    /// Logs the dropped-line count at most once per `LOG_INTERVAL`, or at once
    /// when `force`d, so the tail of a burst is reported after drops stop.
    fn log_dropped(&mut self, force: bool) {
        if self.dropped == 0
            || !(force
                || self
                    .dropped_logged
                    .is_none_or(|at| at.elapsed() >= LOG_INTERVAL))
        {
            return;
        }
        log(format!(
            "{}: dropped {} worker line(s), last: {}",
            self.spec.name, self.dropped, self.last_drop
        ));
        self.dropped = 0;
        self.dropped_logged = Some(Instant::now());
    }

    fn drop_log_due(&self) -> Option<Instant> {
        (self.dropped > 0).then(|| {
            self.dropped_logged
                .map_or_else(Instant::now, |at| at + LOG_INTERVAL)
        })
    }
}

struct Conn {
    stream: UnixStream,
    sub: u32,
    label: String,
    input: Vec<u8>,
    hello: bool,
    deadline: Instant,
    ordered: VecDeque<Frame>,
    ordered_bytes: usize,
    current: Option<(Frame, usize)>,
    slots: BTreeMap<usize, Frame>,
    subscribed: BTreeSet<usize>,
    last_progress: Instant,
    close_after_flush: bool,
}

impl Conn {
    fn has_output(&self) -> bool {
        self.current.is_some() || !self.ordered.is_empty() || !self.slots.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
pub struct HubOptions {
    pub config: Option<PathBuf>,
    pub socket: Option<PathBuf>,
    /// How long a client's pending output may make no progress; 10 s when unset.
    pub stall_timeout: Option<Duration>,
}

pub struct Hub {
    services: Vec<Service>,
    conns: BTreeMap<u32, Conn>,
    doomed: BTreeSet<u32>,
    next_sub: u64,
    instance: String,
    listener: UnixListener,
    socket: PathBuf,
    stall: Duration,
    _lock: fs::File,
}

fn secure_dir(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_err() {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .with_context(|| format!("Create {}", path.display()))?;
    }
    let meta = fs::symlink_metadata(path).with_context(|| format!("Stat {}", path.display()))?;
    ensure!(
        meta.file_type().is_dir(),
        "{} is not a real directory",
        path.display()
    );
    ensure!(
        meta.uid() == unsafe { libc::geteuid() },
        "{} is not owned by this user",
        path.display()
    );
    ensure!(
        meta.mode() & 0o077 == 0,
        "{} must have mode 0700",
        path.display()
    );
    Ok(())
}

fn random_instance() -> Result<String> {
    let mut bytes = [0u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .context("Read /dev/urandom")?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

enum Source {
    Shutdown,
    Listener,
    Conn(u32),
    Stdout(usize),
    Stderr(usize),
    Stdin(usize),
}

impl Hub {
    /// Takes the instance lock, binds the socket and spawns resident workers.
    pub fn start(options: &HubOptions) -> Result<Self> {
        let socket = match &options.socket {
            Some(path) => path.clone(),
            None => default_socket()?,
        };
        let dir = socket.parent().context("Socket path has no directory")?;
        secure_dir(dir)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join("hub.lock"))
            .context("Open hub.lock")?;
        ensure!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "Another hub holds {}",
            dir.join("hub.lock").display()
        );
        match fs::symlink_metadata(&socket) {
            Ok(meta) if meta.file_type().is_socket() => {
                fs::remove_file(&socket).context("Remove stale socket")?;
            }
            Ok(_) => bail!("{} exists and is not a socket", socket.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Stat socket"),
        }
        let listener =
            UnixListener::bind(&socket).with_context(|| format!("Bind {}", socket.display()))?;
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let config = Config::resolve(options.config.as_deref()).unwrap_or_else(|error| {
            log(format!(
                "ERROR: config unusable, serving the built-in services only: {error:#}"
            ));
            Config::neutral()
        });
        let bin_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_owned))
            .unwrap_or_default();
        let loaded = load_services(&config, &bin_dir);
        for problem in &loaded.problems {
            log(format!("ERROR: {problem}"));
        }
        let mut hub = Self {
            services: loaded.specs.into_iter().map(Service::new).collect(),
            conns: BTreeMap::new(),
            doomed: BTreeSet::new(),
            next_sub: 1,
            instance: random_instance()?,
            listener,
            socket,
            stall: options.stall_timeout.unwrap_or(DEFAULT_STALL),
            _lock: lock,
        };
        for index in 0..hub.services.len() {
            if hub.services[index].spec.policy == Policy::Resident {
                hub.spawn(index);
            }
        }
        Ok(hub)
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Serves until `shutdown` becomes readable, then stops every worker.
    pub fn run(mut self, shutdown: &UnixStream) -> Result<()> {
        let result = self.serve(shutdown);
        self.finish();
        result
    }

    fn serve(&mut self, shutdown: &UnixStream) -> Result<()> {
        loop {
            let mut fds = vec![
                libc::pollfd {
                    fd: shutdown.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let mut sources = vec![Source::Shutdown, Source::Listener];
            for (sub, conn) in &self.conns {
                let mut events = libc::POLLIN;
                if conn.has_output() {
                    events |= libc::POLLOUT;
                }
                fds.push(libc::pollfd {
                    fd: conn.stream.as_raw_fd(),
                    events,
                    revents: 0,
                });
                sources.push(Source::Conn(*sub));
            }
            for (index, service) in self.services.iter().enumerate() {
                let Some(worker) = &service.worker else {
                    continue;
                };
                fds.push(libc::pollfd {
                    fd: worker.stdout.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                sources.push(Source::Stdout(index));
                if let Some(stderr) = &worker.stderr {
                    fds.push(libc::pollfd {
                        fd: stderr.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    sources.push(Source::Stderr(index));
                }
                if let (Some(stdin), false) = (&worker.stdin, worker.queue.is_empty()) {
                    fds.push(libc::pollfd {
                        fd: stdin.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    });
                    sources.push(Source::Stdin(index));
                }
            }
            let timeout = self.timeout_ms();
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error).context("poll");
            }
            for (fd, source) in fds.iter().zip(&sources) {
                if fd.revents == 0 {
                    continue;
                }
                match source {
                    Source::Shutdown => return Ok(()),
                    Source::Listener => self.accept(),
                    Source::Conn(sub) => {
                        if fd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                            self.read_conn(*sub);
                        }
                    }
                    Source::Stdout(index) => self.read_stdout(*index),
                    Source::Stderr(index) => self.read_stderr(*index),
                    Source::Stdin(index) => self.pump_stdin(*index),
                }
                self.reap();
            }
            self.tick();
            self.flush_all();
            self.reap();
        }
    }

    fn timeout_ms(&self) -> i32 {
        let now = Instant::now();
        let mut next = Duration::from_millis(250);
        let mut consider = |at: Instant| {
            next = next.min(at.saturating_duration_since(now));
        };
        for conn in self.conns.values() {
            if !conn.hello {
                consider(conn.deadline);
            }
            if conn.has_output() {
                consider(conn.last_progress + self.stall);
            }
        }
        for service in &self.services {
            if let Some(at) = service.restart_at {
                consider(at);
            }
            if let Some(at) = service.drop_log_due() {
                consider(at);
            }
            if let Some(at) = service.idle_since
                && service.running()
            {
                consider(at + service.spec.idle);
            }
            if service.worker.as_ref().is_some_and(|w| w.stop.is_some()) {
                consider(now + Duration::from_millis(20));
            }
        }
        next.as_millis().clamp(1, 250) as i32
    }

    fn accept(&mut self) {
        loop {
            let stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    log(format!("accept: {error}"));
                    return;
                }
            };
            match peer_uid(&stream) {
                Ok(uid) if uid == unsafe { libc::geteuid() } => {}
                Ok(uid) => {
                    log(format!("refused a connection from uid {uid}"));
                    continue;
                }
                Err(error) => {
                    log(format!("SO_PEERCRED: {error}"));
                    continue;
                }
            }
            if self.conns.len() >= MAX_CONNECTIONS {
                log("connection limit reached");
                continue;
            }
            if self.next_sub > u64::from(u32::MAX) || stream.set_nonblocking(true).is_err() {
                continue;
            }
            let sub = self.next_sub as u32;
            self.next_sub += 1;
            let now = Instant::now();
            self.conns.insert(
                sub,
                Conn {
                    stream,
                    sub,
                    label: String::new(),
                    input: Vec::new(),
                    hello: false,
                    deadline: now + HELLO_DEADLINE,
                    ordered: VecDeque::new(),
                    ordered_bytes: 0,
                    current: None,
                    slots: BTreeMap::new(),
                    subscribed: BTreeSet::new(),
                    last_progress: now,
                    close_after_flush: false,
                },
            );
        }
    }

    fn doom(&mut self, sub: u32) {
        self.doomed.insert(sub);
    }

    fn reap(&mut self) {
        while let Some(sub) = self.doomed.pop_first() {
            self.drop_conn(sub);
        }
    }

    fn drop_conn(&mut self, sub: u32) {
        let Some(conn) = self.conns.remove(&sub) else {
            return;
        };
        let _ = conn.label;
        for index in 0..self.services.len() {
            let service = &mut self.services[index];
            service.subscribers.remove(&sub);
            service.orphan(sub);
            if service.lessee == Some(sub) {
                service.lessee = None;
                self.release_lease_line(index);
            }
            self.note_idle(index);
        }
    }

    fn note_idle(&mut self, index: usize) {
        let service = &mut self.services[index];
        // Only a running worker has an idle clock; one left on a stopped
        // service would wake the poll loop continuously.
        if service.spec.policy == Policy::OnDemand && !service.has_clients() && service.running() {
            service.idle_since.get_or_insert_with(Instant::now);
        }
    }

    fn release_lease_line(&mut self, index: usize) {
        if let Some(line) = self.services[index].spec.release_line.clone() {
            let mut bytes = serde_json::to_vec(&line).unwrap_or_default();
            bytes.push(b'\n');
            let _ = self.queue_to_worker(index, bytes, None);
        }
    }

    fn touch(conn: &mut Conn) {
        if !conn.has_output() {
            conn.last_progress = Instant::now();
        }
    }

    fn send_event(&mut self, sub: u32, frame: Frame) {
        if self.doomed.contains(&sub) {
            return;
        }
        let Some(conn) = self.conns.get_mut(&sub) else {
            return;
        };
        if conn.ordered.len() >= MAX_QUEUE_FRAMES
            || conn.ordered_bytes + frame.len() > MAX_QUEUE_BYTES
        {
            log(format!(
                "{}: ordered queue overflow; disconnecting",
                conn.label
            ));
            self.doom(sub);
            return;
        }
        Self::touch(conn);
        conn.ordered_bytes += frame.len();
        conn.ordered.push_back(frame);
    }

    fn set_slot(&mut self, sub: u32, index: usize, frame: Frame) {
        if let Some(conn) = self.conns.get_mut(&sub) {
            Self::touch(conn);
            conn.slots.insert(index, frame);
        }
    }

    fn flush_all(&mut self) {
        let subs: Vec<u32> = self
            .conns
            .iter()
            .filter(|(_, conn)| conn.has_output() || conn.close_after_flush)
            .map(|(sub, _)| *sub)
            .collect();
        for sub in subs {
            self.flush(sub);
        }
    }

    fn flush(&mut self, sub: u32) {
        let Some(conn) = self.conns.get_mut(&sub) else {
            return;
        };
        let mut failed = false;
        loop {
            if conn.current.is_none() {
                let next = if let Some(frame) = conn.ordered.pop_front() {
                    conn.ordered_bytes -= frame.len();
                    Some(frame)
                } else {
                    conn.slots.pop_first().map(|(_, frame)| frame)
                };
                match next {
                    Some(frame) => conn.current = Some((frame, 0)),
                    None => break,
                }
            }
            let Some((frame, offset)) = &mut conn.current else {
                break;
            };
            match (&conn.stream).write(&frame[*offset..]) {
                Ok(0) => {
                    failed = true;
                    break;
                }
                Ok(count) => {
                    conn.last_progress = Instant::now();
                    *offset += count;
                    if *offset == frame.len() {
                        conn.current = None;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        if failed || (conn.close_after_flush && !conn.has_output()) {
            self.doom(sub);
        }
    }

    fn read_conn(&mut self, sub: u32) {
        let mut lines = Vec::new();
        let mut closed = false;
        {
            let Some(conn) = self.conns.get_mut(&sub) else {
                return;
            };
            let mut buffer = [0u8; 16384];
            for _ in 0..8 {
                match (&conn.stream).read(&mut buffer) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(count) => conn.input.extend_from_slice(&buffer[..count]),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
            let mut oversize = false;
            while let Some(end) = conn.input.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = conn.input.drain(..=end).collect();
                if line.len() > MAX_CLIENT_LINE {
                    oversize = true;
                    break;
                }
                lines.push(line);
            }
            if oversize || conn.input.len() > MAX_CLIENT_LINE {
                self.doom(sub);
                return;
            }
        }
        for line in lines {
            if self.doomed.contains(&sub) || !self.conns.contains_key(&sub) {
                break;
            }
            self.client_line(sub, &line);
        }
        // Lines that arrived with the EOF still count: a client may write an
        // action and close at once.
        if closed {
            self.doom(sub);
        }
    }

    fn reply(&mut self, sub: u32, frame: Frame) {
        self.send_event(sub, frame);
    }

    fn client_line(&mut self, sub: u32, line: &[u8]) {
        let hello = self.conns.get(&sub).is_some_and(|conn| conn.hello);
        let message = serde_json::from_slice::<Value>(line)
            .ok()
            .filter(Value::is_object);
        let Some(message) = message else {
            if hello {
                self.reply(sub, error_frame("invalid-json", None, None));
            } else {
                self.doom(sub);
            }
            return;
        };
        let Some(kind) = message.get("type").and_then(Value::as_str) else {
            if hello {
                self.reply(sub, error_frame("type", None, None));
            } else {
                self.doom(sub);
            }
            return;
        };
        if !hello {
            if kind == "hello" {
                self.hello(sub, &message);
            } else {
                self.doom(sub);
            }
            return;
        }
        match kind {
            "ping" => self.reply(sub, frame(&json!({"type": "pong"}))),
            "subscribe" => self.subscribe(sub, &message),
            "unsubscribe" => self.unsubscribe(sub, &message),
            "action" => self.action(sub, &message),
            "lease" => self.lease(sub, &message),
            "release" => self.release(sub, &message),
            "line" => self.lease_line(sub, &message),
            "cancel" => {
                let service = message.get("service").and_then(Value::as_str);
                self.reply(sub, error_frame("unsupported", Some("cancel"), service));
            }
            other => self.reply(sub, error_frame("unknown-type", Some(other), None)),
        }
    }

    fn hello(&mut self, sub: u32, message: &Value) {
        if message.get("major").and_then(Value::as_u64) != Some(MAJOR) {
            self.reply(
                sub,
                frame(&json!({"type": "error", "reason": "major", "major": MAJOR})),
            );
            self.close_after_flush(sub);
            return;
        }
        let label = message.get("client").and_then(Value::as_str).unwrap_or("");
        if !(1..=64).contains(&label.len()) || !label.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            self.reply(sub, error_frame("client", Some("hello"), None));
            self.close_after_flush(sub);
            return;
        }
        let services: Vec<Value> = self
            .services
            .iter()
            .map(|service| {
                json!({
                    "name": service.spec.name,
                    "class": service.spec.class.name(),
                    "policy": service.spec.policy.name(),
                    "generation": service.generation,
                    "state": if service.running() { "running" } else { "stopped" },
                })
            })
            .collect();
        let reply = frame(&json!({
            "type": "hello", "major": MAJOR, "instance": self.instance,
            "subscriber": sub, "services": services
        }));
        if let Some(conn) = self.conns.get_mut(&sub) {
            conn.hello = true;
            conn.label = label.into();
        }
        self.reply(sub, reply);
    }

    fn close_after_flush(&mut self, sub: u32) {
        if let Some(conn) = self.conns.get_mut(&sub) {
            conn.close_after_flush = true;
        }
    }

    fn lookup(&mut self, sub: u32, message: &Value, class: Option<Class>) -> Option<usize> {
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(name) = message.get("service").and_then(Value::as_str) else {
            self.reply(sub, error_frame("service", Some(kind), None));
            return None;
        };
        let Some(index) = self.services.iter().position(|s| s.spec.name == name) else {
            self.reply(sub, error_frame("unknown-service", Some(kind), Some(name)));
            return None;
        };
        if let Some(class) = class
            && self.services[index].spec.class != class
        {
            self.reply(sub, error_frame("class", Some(kind), Some(name)));
            return None;
        }
        Some(index)
    }

    fn lookup_observed(&mut self, sub: u32, message: &Value) -> Option<usize> {
        let index = self.lookup(sub, message, None)?;
        if self.services[index].spec.class == Class::Lease {
            let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
            let name = self.services[index].spec.name.clone();
            self.reply(sub, error_frame("class", Some(kind), Some(&name)));
            return None;
        }
        Some(index)
    }

    fn unavailable_reason(&self, index: usize) -> &'static str {
        let service = &self.services[index];
        if service.spec.policy == Policy::Disabled {
            "disabled"
        } else if service.running() {
            "No observation yet"
        } else {
            "Worker not running"
        }
    }

    fn subscribe(&mut self, sub: u32, message: &Value) {
        let Some(index) = self.lookup_observed(sub, message) else {
            return;
        };
        let service = &mut self.services[index];
        service.subscribers.insert(sub);
        service.idle_since = None;
        if let Some(conn) = self.conns.get_mut(&sub) {
            conn.subscribed.insert(index);
        }
        self.ensure_started(index);
        let service = &self.services[index];
        let replay = match &service.retained {
            Some((_, body)) => spliced(
                "observation",
                &service.spec.name,
                service.generation,
                true,
                body,
            ),
            None => unavailable_frame(
                &service.spec.name,
                service.generation,
                self.unavailable_reason(index),
            ),
        };
        self.set_slot(sub, index, replay);
    }

    fn unsubscribe(&mut self, sub: u32, message: &Value) {
        let Some(index) = self.lookup_observed(sub, message) else {
            return;
        };
        self.services[index].subscribers.remove(&sub);
        self.services[index].orphan(sub);
        if let Some(conn) = self.conns.get_mut(&sub) {
            conn.subscribed.remove(&index);
            conn.slots.remove(&index);
        }
        self.note_idle(index);
    }

    fn reject(&mut self, sub: u32, index: usize, client_id: &str, error: &str) {
        let service = &self.services[index];
        let frame = synthetic_result(
            &service.spec.name,
            service.generation,
            client_id,
            "rejected",
            error,
        );
        self.send_event(sub, frame);
    }

    fn action(&mut self, sub: u32, message: &Value) {
        // Every request with an id gets exactly one result, even when the
        // service cannot take actions; an `error` would leave it outstanding.
        if let (Some(name), Some(client_id)) = (
            message.get("service").and_then(Value::as_str),
            message.get("request_id").and_then(Value::as_str),
        ) {
            let index = self.services.iter().position(|s| s.spec.name == name);
            if !index.is_some_and(|i| self.services[i].spec.class == Class::SharedActions) {
                let generation = index.map_or(0, |i| self.services[i].generation);
                let frame = synthetic_result(
                    name,
                    generation,
                    client_id,
                    "rejected",
                    "Not an action service",
                );
                self.send_event(sub, frame);
                return;
            }
        }
        let Some(index) = self.lookup(sub, message, Some(Class::SharedActions)) else {
            return;
        };
        let Some(client_id) = message.get("request_id").and_then(Value::as_str) else {
            let name = self.services[index].spec.name.clone();
            self.reply(sub, error_frame("request_id", Some("action"), Some(&name)));
            return;
        };
        let subscribed = self
            .conns
            .get(&sub)
            .is_some_and(|conn| conn.subscribed.contains(&index));
        let service = &self.services[index];
        let id = format!("s{sub}:{client_id}");
        let body = message.get("body");
        let body_len = body.map_or(0, |body| serde_json::to_vec(body).map_or(0, |v| v.len()));
        let refusal = if !subscribed {
            Some("Not subscribed")
        } else if !valid_request_id(client_id) {
            Some("Invalid request_id")
        } else if !body.is_some_and(Value::is_object) {
            Some("Action body must be an object")
        } else if body_len > MAX_BODY {
            Some("Action body too large")
        } else if service.pending.iter().any(|p| p.id == id) {
            // Includes orphaned requests: the worker still holds that id.
            Some("Duplicate request_id")
        } else if !service.running() {
            Some("Worker not running")
        } else if service.pending.iter().filter(|p| p.owner == sub).count() >= MAX_PER_SUBSCRIBER {
            Some("Outstanding limit reached")
        } else if service.pending.len() >= MAX_IN_FLIGHT {
            Some("In-flight limit reached")
        } else {
            None
        };
        if let Some(reason) = refusal {
            self.reject(sub, index, client_id, reason);
            return;
        }
        let request = json!({
            "type": "action", "request_id": id,
            "request": body.cloned().unwrap_or(Value::Null)
        });
        let mut bytes = serde_json::to_vec(&request).unwrap_or_default();
        bytes.push(b'\n');
        self.services[index].pending.push(Pending {
            id: id.clone(),
            owner: sub,
            client_id: client_id.into(),
            started: false,
        });
        if let Err(reason) = self.queue_to_worker(index, bytes, Some(id.clone())) {
            self.services[index].pending.retain(|p| p.id != id);
            self.reject(sub, index, client_id, reason);
            return;
        }
        self.pump_stdin(index);
    }

    fn queue_to_worker(
        &mut self,
        index: usize,
        bytes: Vec<u8>,
        id: Option<String>,
    ) -> Result<(), &'static str> {
        let Some(worker) = self.services[index].worker.as_mut() else {
            return Err("Worker not running");
        };
        if worker.stop.is_some() || worker.stdin.is_none() {
            return Err("Worker not running");
        }
        if worker.queue.len() >= MAX_STDIN_LINES
            || worker.queue_bytes + bytes.len() > MAX_STDIN_BYTES
        {
            return Err("Worker input queue is full");
        }
        worker.queue_bytes += bytes.len();
        worker.queue.push_back(Queued { bytes, id });
        Ok(())
    }

    fn lease(&mut self, sub: u32, message: &Value) {
        let Some(index) = self.lookup(sub, message, Some(Class::Lease)) else {
            return;
        };
        let name = self.services[index].spec.name.clone();
        if self.services[index].spec.policy == Policy::Disabled {
            let frame = unavailable_frame(&name, self.services[index].generation, "disabled");
            self.send_event(sub, frame);
            return;
        }
        if self.services[index]
            .lessee
            .is_some_and(|other| other != sub)
        {
            self.send_event(
                sub,
                frame(&json!({"type": "refused", "service": name, "reason": "leased"})),
            );
            return;
        }
        self.services[index].lessee = Some(sub);
        self.services[index].idle_since = None;
        self.ensure_started(index);
        let service = &self.services[index];
        let generation = service.generation;
        let mut frames = vec![frame(&json!({
            "type": "leased", "service": name, "generation": generation
        }))];
        if let Some((seq, body)) = &service.retained {
            frames.push(spliced("line", &name, generation, true, body));
            if let Some((latest_seq, latest)) = &service.latest
                && latest_seq > seq
                && latest != body
            {
                frames.push(spliced("line", &name, generation, false, latest));
            }
        } else if let Some((_, latest)) = &service.latest {
            frames.push(spliced("line", &name, generation, false, latest));
        }
        for frame in frames {
            self.send_event(sub, frame);
        }
    }

    fn release(&mut self, sub: u32, message: &Value) {
        let Some(index) = self.lookup(sub, message, Some(Class::Lease)) else {
            return;
        };
        let name = self.services[index].spec.name.clone();
        if self.services[index].lessee != Some(sub) {
            self.reply(sub, error_frame("not-leased", Some("release"), Some(&name)));
            return;
        }
        self.services[index].lessee = None;
        self.release_lease_line(index);
        self.note_idle(index);
        self.send_event(
            sub,
            frame(&json!({"type": "released", "service": name, "reason": "released"})),
        );
    }

    fn lease_line(&mut self, sub: u32, message: &Value) {
        let Some(index) = self.lookup(sub, message, Some(Class::Lease)) else {
            return;
        };
        let name = self.services[index].spec.name.clone();
        if self.services[index].lessee != Some(sub) {
            self.reply(sub, error_frame("not-leased", Some("line"), Some(&name)));
            return;
        }
        let Some(body) = message.get("body").filter(|body| body.is_object()) else {
            self.reply(sub, error_frame("body", Some("line"), Some(&name)));
            return;
        };
        let mut bytes = serde_json::to_vec(body).unwrap_or_default();
        if bytes.len() > MAX_BODY {
            self.reply(sub, error_frame("too-large", Some("line"), Some(&name)));
            return;
        }
        bytes.push(b'\n');
        match self.queue_to_worker(index, bytes, None) {
            Ok(()) => self.pump_stdin(index),
            Err(_) => self.reply(sub, error_frame("unavailable", Some("line"), Some(&name))),
        }
    }

    fn ensure_started(&mut self, index: usize) {
        let service = &mut self.services[index];
        service.idle_since = None;
        if service.spec.policy != Policy::Disabled
            && service.worker.is_none()
            && service.restart_at.is_none()
        {
            self.spawn(index);
        }
    }

    fn spawn(&mut self, index: usize) {
        let service = &mut self.services[index];
        service.restart_at = None;
        service.generation += 1;
        let spec = &service.spec;
        let mut command = Command::new(&spec.argv[0]);
        command
            .args(&spec.argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        let spawned = command
            .spawn()
            .map_err(|error| format!("Spawn {}: {error}", Path::new(&spec.argv[0]).display()));
        let worker = spawned.and_then(|mut child| {
            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Worker pipes missing".to_owned());
            };
            if let Err(error) = [stdin.as_raw_fd(), stdout.as_raw_fd(), stderr.as_raw_fd()]
                .into_iter()
                .try_for_each(nonblocking)
            {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Set worker pipes nonblocking: {error}"));
            }
            Ok(Worker {
                child,
                stdin: Some(stdin),
                stdout,
                stderr: Some(stderr),
                input: Vec::new(),
                skipping: false,
                errors: Vec::new(),
                queue: VecDeque::new(),
                queue_bytes: 0,
                offset: 0,
                stop: None,
                started: Instant::now(),
            })
        });
        match worker {
            Ok(worker) => {
                let service = &mut self.services[index];
                service.worker = Some(worker);
                let frame = worker_frame(&service.spec.name, service.generation, "running", None);
                self.announce(index, &frame);
            }
            Err(error) => self.exited(index, &error, false, Duration::ZERO),
        }
    }

    fn announce(&mut self, index: usize, frame: &Frame) {
        let service = &self.services[index];
        let targets: Vec<u32> = service
            .subscribers
            .iter()
            .copied()
            .chain(service.lessee)
            .collect();
        for sub in targets {
            self.send_event(sub, frame.clone());
        }
    }

    fn exited(&mut self, index: usize, status: &str, expected: bool, ran: Duration) {
        let service = &mut self.services[index];
        service.worker = None;
        let generation = service.generation;
        let name = service.spec.name.clone();
        let pending = std::mem::take(&mut service.pending);
        service.retained = None;
        service.latest = None;
        let (started, unsent): (Vec<_>, Vec<_>) = pending.into_iter().partition(|p| p.started);
        for (list, state, reason) in [
            (started, "unknown", UNKNOWN_ERROR),
            (unsent, "rejected", UNSENT_ERROR),
        ] {
            for pending in list {
                let delivered = self
                    .conns
                    .get(&pending.owner)
                    .is_some_and(|conn| conn.subscribed.contains(&index));
                if delivered {
                    let frame =
                        synthetic_result(&name, generation, &pending.client_id, state, reason);
                    self.send_event(pending.owner, frame);
                }
            }
        }
        let subscribers: Vec<u32> = self.services[index].subscribers.iter().copied().collect();
        for sub in &subscribers {
            if let Some(conn) = self.conns.get_mut(sub) {
                conn.slots.remove(&index);
            }
        }
        let stopped = worker_frame(&name, generation, "stopped", Some(status));
        self.announce(index, &stopped);
        let unavailable = unavailable_frame(&name, generation, status);
        for sub in subscribers {
            self.set_slot(sub, index, unavailable.clone());
        }
        let service = &mut self.services[index];
        if ran >= BACKOFF_RESET {
            service.backoff = INITIAL_BACKOFF;
        }
        if expected && service.wanted() {
            // A client arrived while an idle worker was stopping.
            service.restart_at = Some(Instant::now());
        } else if !expected && service.wanted() {
            service.restarts += 1;
            log(format!(
                "{name}: worker stopped ({status}); restart {} in {:?}",
                service.restarts, service.backoff
            ));
            service.restart_at = Some(Instant::now() + service.backoff);
            service.backoff = (service.backoff * 2).min(MAX_BACKOFF);
        }
        if service.spec.policy == Policy::OnDemand && !service.has_clients() {
            service.idle_since = None;
        }
    }

    fn fail_worker(&mut self, index: usize, reason: &str) {
        let Some(mut worker) = self.services[index].worker.take() else {
            return;
        };
        let expected = worker.stop.is_some();
        let _ = worker.child.kill();
        let status = worker.child.wait().ok();
        let ran = worker.started.elapsed();
        drop(worker);
        let text = status.map_or_else(|| reason.to_owned(), |s| describe(&s, reason));
        self.exited(index, &text, expected, ran);
    }

    fn begin_stop(&mut self, index: usize) {
        if let Some(worker) = self.services[index].worker.as_mut()
            && worker.stop.is_none()
        {
            worker.stdin = None;
            worker.queue.clear();
            worker.queue_bytes = 0;
            worker.stop = Some(Stop {
                at: Instant::now(),
                termed: false,
            });
            self.services[index].idle_since = None;
        }
    }

    fn pump_stdin(&mut self, index: usize) {
        let mut failure = None;
        {
            let service = &mut self.services[index];
            let Some(worker) = service.worker.as_mut() else {
                return;
            };
            let Some(stdin) = worker.stdin.as_mut() else {
                return;
            };
            while let Some(front) = worker.queue.front() {
                match stdin.write(&front.bytes[worker.offset..]) {
                    Ok(0) => {
                        failure = Some("Worker closed stdin");
                        break;
                    }
                    Ok(count) => {
                        if let Some(id) = &front.id
                            && let Some(pending) = service.pending.iter_mut().find(|p| &p.id == id)
                        {
                            pending.started = true;
                        }
                        worker.offset += count;
                        if worker.offset == front.bytes.len() {
                            worker.queue_bytes -= front.bytes.len();
                            worker.queue.pop_front();
                            worker.offset = 0;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        failure = Some("Worker stdin failed");
                        break;
                    }
                }
            }
        }
        if let Some(reason) = failure {
            self.fail_worker(index, reason);
        }
    }

    fn read_stdout(&mut self, index: usize) {
        let mut lines = Vec::new();
        let mut eof = false;
        {
            let service = &mut self.services[index];
            let name = service.spec.name.clone();
            let Some(worker) = service.worker.as_mut() else {
                return;
            };
            let mut buffer = [0u8; 65536];
            for _ in 0..4 {
                match worker.stdout.read(&mut buffer) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(count) => worker.input.extend_from_slice(&buffer[..count]),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        eof = true;
                        break;
                    }
                }
            }
            loop {
                let newline = worker.input.iter().position(|byte| *byte == b'\n');
                if worker.skipping {
                    match newline {
                        Some(end) => {
                            worker.input.drain(..=end);
                            worker.skipping = false;
                            continue;
                        }
                        None => {
                            worker.input.clear();
                            break;
                        }
                    }
                }
                match newline {
                    Some(end) => {
                        let line: Vec<u8> = worker.input.drain(..=end).collect();
                        if line.len() > MAX_LINE {
                            log(format!("{name}: skipped an oversize worker line"));
                        } else {
                            lines.push(line);
                        }
                    }
                    None => {
                        if worker.input.len() >= MAX_LINE {
                            log(format!("{name}: skipping an oversize worker line"));
                            worker.input.clear();
                            worker.skipping = true;
                        }
                        break;
                    }
                }
            }
        }
        for line in lines {
            self.worker_line(index, &line);
        }
        if eof {
            self.fail_worker(index, "Worker closed stdout");
        }
    }

    fn read_stderr(&mut self, index: usize) {
        let service = &mut self.services[index];
        let name = service.spec.name.clone();
        let Some(worker) = service.worker.as_mut() else {
            return;
        };
        let Some(stderr) = worker.stderr.as_mut() else {
            return;
        };
        let mut buffer = [0u8; 8192];
        let mut closed = false;
        for _ in 0..4 {
            match stderr.read(&mut buffer) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(count) => worker.errors.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }
        // A worker may close stderr and keep running; polling the hung-up fd
        // would spin.
        if closed {
            worker.stderr = None;
        }
        while let Some(end) = worker.errors.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = worker.errors.drain(..=end).collect();
            log_worker_line(&name, &line[..line.len() - 1]);
        }
        if worker.errors.len() > MAX_STDERR_LINE || (closed && !worker.errors.is_empty()) {
            let line = std::mem::take(&mut worker.errors);
            log_worker_line(&name, &line);
        }
    }

    fn worker_line(&mut self, index: usize, line: &[u8]) {
        let text = std::str::from_utf8(line).map(str::trim);
        let value = serde_json::from_slice::<Value>(line).ok();
        let (Ok(text), Some(Value::Object(object))) = (text, value) else {
            self.services[index].note_dropped("not a JSON object");
            return;
        };
        let service = &mut self.services[index];
        let name = service.spec.name.clone();
        let generation = service.generation;
        match service.spec.class {
            Class::Lease => {
                service.seq += 1;
                let seq = service.seq;
                let keep = match &service.spec.retain {
                    Some(rule) => object.get(&rule.field) == Some(&rule.equals),
                    None => true,
                };
                service.latest = Some((seq, text.to_owned()));
                if keep {
                    service.retained = Some((seq, text.to_owned()));
                }
                if let Some(lessee) = service.lessee {
                    self.send_event(lessee, spliced("line", &name, generation, false, text));
                }
            }
            class => {
                if class == Class::SharedActions
                    && object.get("type").and_then(Value::as_str) == Some("result")
                    && object.get("request_id").is_some_and(Value::is_string)
                {
                    self.worker_result(index, object);
                } else if object.get("service").is_some_and(Value::is_string) {
                    service.seq += 1;
                    service.latest = Some((service.seq, text.to_owned()));
                    service.retained = service.latest.clone();
                    let frame = spliced("observation", &name, generation, false, text);
                    let subscribers: Vec<u32> = service.subscribers.iter().copied().collect();
                    for sub in subscribers {
                        self.set_slot(sub, index, frame.clone());
                    }
                } else {
                    service.note_dropped("not an observation or result");
                }
            }
        }
    }

    fn worker_result(&mut self, index: usize, mut object: Map<String, Value>) {
        let service = &mut self.services[index];
        let id = object
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let Some(position) = service.pending.iter().position(|p| p.id == id) else {
            service.note_dropped("result for an unknown request");
            return;
        };
        let pending = service.pending.remove(position);
        let delivered = self
            .conns
            .get(&pending.owner)
            .is_some_and(|conn| conn.subscribed.contains(&index));
        if !delivered {
            return;
        }
        object.insert("request_id".into(), pending.client_id.clone().into());
        let service = &self.services[index];
        let frame = frame(&json!({
            "type": "result", "service": service.spec.name,
            "generation": service.generation, "request_id": pending.client_id,
            "body": Value::Object(object)
        }));
        self.send_event(pending.owner, frame);
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let overdue: Vec<u32> = self
            .conns
            .values()
            .filter(|conn| {
                (!conn.hello && now >= conn.deadline)
                    || (conn.has_output() && now.duration_since(conn.last_progress) >= self.stall)
            })
            .map(|conn| conn.sub)
            .collect();
        for sub in overdue {
            self.doom(sub);
        }
        for index in 0..self.services.len() {
            self.tick_service(index, now);
        }
    }

    fn tick_service(&mut self, index: usize, now: Instant) {
        self.services[index].log_dropped(false);
        if let Some(worker) = self.services[index].worker.as_mut() {
            match worker.child.try_wait() {
                Ok(Some(status)) => {
                    self.read_stdout(index);
                    if self.services[index].worker.is_some() {
                        let worker = self.services[index].worker.take();
                        if let Some(worker) = worker {
                            let expected = worker.stop.is_some();
                            let ran = worker.started.elapsed();
                            drop(worker);
                            self.exited(index, &describe(&status, "Worker exited"), expected, ran);
                        }
                    }
                    return;
                }
                Ok(None) => {}
                Err(error) => {
                    self.fail_worker(index, &format!("Check worker: {error}"));
                    return;
                }
            }
            if let Some(stop) = worker.stop.as_mut() {
                let age = now.duration_since(stop.at);
                if age >= STOP_KILL_AFTER + STOP_TERM_AFTER {
                    let _ = worker.child.kill();
                } else if age >= STOP_TERM_AFTER && !stop.termed {
                    stop.termed = true;
                    unsafe {
                        libc::kill(worker.child.id() as i32, libc::SIGTERM);
                    }
                }
            }
            let service = &self.services[index];
            if service.spec.policy == Policy::OnDemand
                && !service.has_clients()
                && service
                    .idle_since
                    .is_some_and(|since| now.duration_since(since) >= service.spec.idle)
            {
                self.begin_stop(index);
            }
            return;
        }
        let service = &mut self.services[index];
        if service.restart_at.is_some_and(|at| now >= at) {
            if service.wanted() {
                self.spawn(index);
            } else {
                service.restart_at = None;
            }
        }
    }

    fn finish(&mut self) {
        self.conns.clear();
        let _ = fs::remove_file(&self.socket);
        for service in &mut self.services {
            service.log_dropped(true);
            if let Some(worker) = service.worker.as_mut() {
                worker.stdin = None;
            }
        }
        let started = Instant::now();
        let mut termed = false;
        loop {
            let mut alive = false;
            for service in &mut self.services {
                let Some(worker) = service.worker.as_mut() else {
                    continue;
                };
                if worker.child.try_wait().ok().flatten().is_some() {
                    service.worker = None;
                    continue;
                }
                alive = true;
                let age = started.elapsed();
                if age >= STOP_TERM_AFTER + STOP_KILL_AFTER {
                    let _ = worker.child.kill();
                    let _ = worker.child.wait();
                } else if age >= STOP_TERM_AFTER && !termed {
                    unsafe {
                        libc::kill(worker.child.id() as i32, libc::SIGTERM);
                    }
                }
            }
            termed |= started.elapsed() >= STOP_TERM_AFTER;
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn describe(status: &ExitStatus, fallback: &str) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("{fallback}: exit status {code}"),
        (None, Some(signal)) => format!("{fallback}: signal {signal}"),
        _ => fallback.to_owned(),
    }
}

fn log_worker_line(name: &str, line: &[u8]) {
    let end = line.len().min(MAX_STDERR_LINE);
    log(format!("{name}: {}", String::from_utf8_lossy(&line[..end])));
}
