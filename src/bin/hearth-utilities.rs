use anyhow::{Context, Result, bail};
use hearth::desktop_utilities::{
    ClipboardEntry, ClipboardHistory, EmojiCatalog, UtilityError, copy_to_clipboard,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    io::{self, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
    time::Duration,
};

const MAX_REQUEST_LINE: usize = 64 * 1024;
const MAX_REPLY_LINE: usize = 900 * 1024;
const MAX_REQUEST_ID: usize = 128;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    request_id: String,
    action: String,
    id: Option<String>,
    query: Option<String>,
    queries: Option<Vec<String>>,
    glyph: Option<String>,
}

#[derive(Serialize)]
struct Reply {
    #[serde(rename = "type")]
    kind: &'static str,
    request_id: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    entries: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
    #[serde(skip_serializing_if = "is_false")]
    truncated: bool,
}

struct Utilities {
    cliphist: ClipboardHistory,
    wl_copy: PathBuf,
    emoji: Option<EmojiCatalog>,
    listed_entries: HashMap<String, ClipboardEntry>,
    stop_fd: i32,
}

impl Utilities {
    fn new(stop_fd: i32) -> Self {
        let cliphist = std::env::var_os("HEARTH_CLIPHIST")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("cliphist"));
        let wl_copy = std::env::var_os("HEARTH_WL_COPY")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("wl-copy"));
        let emoji = std::env::var_os("HEARTH_EMOJI_FILE")
            .map(EmojiCatalog::load)
            .unwrap_or_else(|| EmojiCatalog::parse(include_str!("../../assets/data/emojis.txt")))
            .ok();
        Self {
            cliphist: ClipboardHistory::new(cliphist)
                .with_timeout(COMMAND_TIMEOUT)
                .with_stop_fd(stop_fd),
            wl_copy,
            emoji,
            listed_entries: HashMap::new(),
            stop_fd,
        }
    }

    fn handle(&mut self, request: Request) -> Reply {
        let request_id = request.request_id.clone();
        if request_id.is_empty()
            || request_id.len() > MAX_REQUEST_ID
            || request_id.chars().any(char::is_control)
        {
            return rejected(request_id, "Invalid request ID");
        }

        match request.action.as_str() {
            "clipboard-list" if no_action_args(&request) => match self.cliphist.list() {
                Ok(entries) => {
                    self.replace_inventory(&entries);
                    applied_entries(request_id, entries)
                }
                Err(_) => {
                    self.listed_entries.clear();
                    rejected(request_id, "Clipboard history unavailable")
                }
            },
            "clipboard-copy" if only_id(&request) => {
                let Some(id) = request.id.as_deref() else {
                    return rejected(request_id, "Invalid clipboard entry");
                };
                if !self.listed_entries.contains_key(id) {
                    return rejected(request_id, "Clipboard entry is stale");
                }
                match self.refresh_contains(id) {
                    Ok(true) => {}
                    Ok(false) => return rejected(request_id, "Clipboard entry is stale"),
                    Err(_) => return rejected(request_id, "Clipboard history unavailable"),
                }
                match self.cliphist.copy(id, &self.wl_copy) {
                    Ok(()) => applied(request_id),
                    Err(error) => action_error(request_id, error),
                }
            }
            "clipboard-delete" if only_id(&request) => {
                let Some(id) = request.id.as_deref() else {
                    return rejected(request_id, "Invalid clipboard entry");
                };
                if !self.listed_entries.contains_key(id) {
                    return rejected(request_id, "Clipboard entry is stale");
                }
                match self.refresh_contains(id) {
                    Ok(true) => {}
                    Ok(false) => return rejected(request_id, "Clipboard entry is stale"),
                    Err(_) => return rejected(request_id, "Clipboard history unavailable"),
                }
                match self.cliphist.delete(id) {
                    Ok(()) => {
                        self.listed_entries.remove(id);
                        applied(request_id)
                    }
                    Err(error) => action_error(request_id, error),
                }
            }
            "clipboard-wipe" if no_action_args(&request) => match self.cliphist.wipe() {
                Ok(()) => {
                    self.listed_entries.clear();
                    applied(request_id)
                }
                Err(error) => action_error(request_id, error),
            },
            "emoji-search" if only_emoji_query(&request) => {
                let Some(catalog) = self.emoji.as_ref() else {
                    return rejected(request_id, "Emoji catalog unavailable");
                };
                let queries = match (request.query, request.queries) {
                    (Some(query), None) => vec![query],
                    (None, Some(queries)) => queries,
                    (None, None) => vec![String::new()],
                    _ => return rejected(request_id, "Invalid emoji search"),
                };
                match catalog.search(&queries) {
                    Ok(entries) => applied_entries(request_id, entries),
                    Err(_) => rejected(request_id, "Invalid emoji search"),
                }
            }
            "emoji-copy" if only_glyph(&request) => {
                let Some(glyph) = request.glyph else {
                    return rejected(request_id, "Invalid emoji");
                };
                let Some(catalog) = self.emoji.as_ref() else {
                    return rejected(request_id, "Emoji catalog unavailable");
                };
                if !catalog.contains(&glyph) {
                    return rejected(request_id, "Emoji is not in the catalog");
                }
                match copy_to_clipboard(
                    &self.wl_copy,
                    glyph.as_bytes(),
                    COMMAND_TIMEOUT,
                    Some(self.stop_fd),
                ) {
                    Ok(()) => applied(request_id),
                    Err(error) => action_error(request_id, error),
                }
            }
            _ => rejected(request_id, "Invalid utility request"),
        }
    }

    fn replace_inventory(&mut self, entries: &[ClipboardEntry]) {
        self.listed_entries = entries
            .iter()
            .cloned()
            .map(|entry| (entry.id.clone(), entry))
            .collect();
    }

    fn refresh_contains(&mut self, id: &str) -> Result<bool, UtilityError> {
        let previous = self.listed_entries.get(id).cloned();
        match self.cliphist.list() {
            Ok(entries) => {
                let current = entries.iter().find(|entry| entry.id == id);
                let unchanged = previous.as_ref().zip(current).is_some_and(|(old, new)| {
                    old.preview == new.preview && old.binary == new.binary
                });
                Ok(unchanged)
            }
            Err(error) => {
                self.listed_entries.clear();
                Err(error)
            }
        }
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("hearth-utilities: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut serve = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--serve" => serve = true,
            "--help" => {
                println!("Usage: hearth-utilities --serve");
                return Ok(());
            }
            _ => bail!("Usage: hearth-utilities --serve"),
        }
    }
    if !serve {
        bail!("Usage: hearth-utilities --serve");
    }

    let shutdown = Shutdown::new()?;
    let mut input = RequestReader::default();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let stop_fd = shutdown.read.as_raw_fd();
    let mut utilities = Utilities::new(stop_fd);
    loop {
        let line = match input.read(stop_fd) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                write_reply(
                    &mut output,
                    rejected(String::new(), "Invalid utility request"),
                )?;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => break,
            Err(error) => return Err(error).context("Read utility request"),
        };
        let reply = match serde_json::from_slice::<Value>(&line) {
            Ok(value) => {
                let request_id = value
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                match serde_json::from_value::<Request>(value) {
                    Ok(request) => utilities.handle(request),
                    Err(_) => rejected(request_id, "Invalid utility request"),
                }
            }
            Err(_) => rejected(String::new(), "Invalid utility request"),
        };
        write_reply(&mut output, reply)?;
    }
    Ok(())
}

fn write_reply(output: &mut impl Write, reply: Reply) -> Result<()> {
    let mut bytes = serde_json::to_vec(&reply).context("Encode utility result")?;
    bytes.push(b'\n');
    output.write_all(&bytes).context("Write utility result")?;
    output.flush().context("Flush utility result")?;
    Ok(())
}

struct Shutdown {
    read: UnixStream,
    handlers: Vec<signal_hook::SigId>,
}

impl Shutdown {
    fn new() -> io::Result<Self> {
        let (read, write) = UnixStream::pair()?;
        let mut result = Self {
            read,
            handlers: Vec::new(),
        };
        for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            result.handlers.push(signal_hook::low_level::pipe::register(
                signal,
                write.try_clone()?,
            )?);
        }
        Ok(result)
    }
}

impl Drop for Shutdown {
    fn drop(&mut self) {
        for handler in self.handlers.drain(..) {
            signal_hook::low_level::unregister(handler);
        }
    }
}

#[derive(Default)]
struct RequestReader {
    pending: Vec<u8>,
    discarding: bool,
}

impl RequestReader {
    fn read(&mut self, stop_fd: i32) -> io::Result<Option<Vec<u8>>> {
        loop {
            if let Some(newline) = self.pending.iter().position(|byte| *byte == b'\n') {
                let mut line = self.pending.drain(..=newline).collect::<Vec<_>>();
                if self.discarding {
                    self.discarding = false;
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "request too large",
                    ));
                }
                if line.len() > MAX_REQUEST_LINE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "request too large",
                    ));
                }
                line.pop();
                return Ok(Some(line));
            }
            if self.pending.len() > MAX_REQUEST_LINE {
                self.pending.clear();
                self.discarding = true;
            }

            let mut fds = [
                libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN | libc::POLLHUP,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_fd,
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
                return Err(error);
            }
            if fds[1].revents != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "shutdown requested",
                ));
            }
            if fds[0].revents != 0 {
                let mut buffer = [0u8; 4096];
                let count = unsafe {
                    libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len())
                };
                if count < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                if count == 0 {
                    if self.discarding || self.pending.len() > MAX_REQUEST_LINE {
                        self.discarding = false;
                        self.pending.clear();
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "request too large",
                        ));
                    }
                    return if self.pending.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some(std::mem::take(&mut self.pending)))
                    };
                }
                if !self.discarding {
                    self.pending.extend_from_slice(&buffer[..count as usize]);
                } else if let Some(consumed) = buffer[..count as usize]
                    .iter()
                    .position(|byte| *byte == b'\n')
                {
                    self.pending
                        .extend_from_slice(&buffer[consumed + 1..count as usize]);
                    self.discarding = false;
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "request too large",
                    ));
                }
            }
        }
    }
}

fn no_action_args(request: &Request) -> bool {
    request.id.is_none()
        && request.query.is_none()
        && request.queries.is_none()
        && request.glyph.is_none()
}

fn only_id(request: &Request) -> bool {
    request.id.is_some()
        && request.query.is_none()
        && request.queries.is_none()
        && request.glyph.is_none()
}

fn only_emoji_query(request: &Request) -> bool {
    request.id.is_none()
        && request.glyph.is_none()
        && !(request.query.is_some() && request.queries.is_some())
        && request
            .queries
            .as_ref()
            .is_none_or(|queries| queries.len() <= 16)
}

fn only_glyph(request: &Request) -> bool {
    request.id.is_none()
        && request.query.is_none()
        && request.queries.is_none()
        && request.glyph.is_some()
}

fn applied(request_id: String) -> Reply {
    Reply {
        kind: "result",
        request_id,
        status: "applied",
        entries: None,
        error: None,
        truncated: false,
    }
}

fn applied_entries<T: Serialize>(request_id: String, entries: Vec<T>) -> Reply {
    let entries = match serde_json::to_value(entries) {
        Ok(Value::Array(entries)) => entries,
        _ => return rejected(request_id, "Could not encode utility results"),
    };
    let mut reply = Reply {
        kind: "result",
        request_id,
        status: "applied",
        entries: Some(Value::Array(Vec::new())),
        error: None,
        truncated: true,
    };
    let Ok(envelope) = serde_json::to_vec(&reply) else {
        return rejected(reply.request_id, "Could not encode utility results");
    };
    let mut size = envelope.len();
    let mut bounded = Vec::new();
    reply.truncated = false;
    for entry in entries {
        let Ok(encoded) = serde_json::to_vec(&entry) else {
            return rejected(reply.request_id, "Could not encode utility results");
        };
        size += encoded.len() + usize::from(!bounded.is_empty());
        if size > MAX_REPLY_LINE {
            reply.truncated = true;
            break;
        }
        bounded.push(entry);
    }
    reply.entries = Some(Value::Array(bounded));
    reply
}

fn rejected(request_id: String, error: &'static str) -> Reply {
    Reply {
        kind: "result",
        request_id,
        status: "rejected",
        entries: None,
        error: Some(error),
        truncated: false,
    }
}

fn action_error(request_id: String, error: UtilityError) -> Reply {
    match error {
        UtilityError::Spawn(_) | UtilityError::InvalidId | UtilityError::InvalidUtf8 => {
            rejected(request_id, "Utility action rejected")
        }
        UtilityError::Timeout
        | UtilityError::Cancelled
        | UtilityError::OutputLimit
        | UtilityError::Io(_)
        | UtilityError::CommandFailed(_) => Reply {
            kind: "result",
            request_id,
            status: "unknown",
            entries: None,
            error: Some("Utility action outcome is unknown"),
            truncated: false,
        },
        UtilityError::CatalogLimit | UtilityError::QueryLimit => {
            rejected(request_id, "Invalid utility request")
        }
    }
}

fn is_false(value: &bool) -> bool {
    !value
}
