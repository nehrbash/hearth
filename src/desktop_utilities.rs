use serde::Serialize;
use std::{
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{fs::OpenOptionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const CLIPBOARD_LIST_LIMIT: usize = 4 * 1024 * 1024;
const CLIPBOARD_ENTRY_LIMIT: usize = 200;
const CLIPBOARD_PREVIEW_LIMIT: usize = 4096;
const CLIPBOARD_ID_LIMIT: usize = 64;
const CLIPBOARD_DECODE_LIMIT: usize = 32 * 1024 * 1024;
const EMOJI_FILE_LIMIT: usize = 8 * 1024 * 1024;
const EMOJI_ENTRY_LIMIT: usize = 20_000;
const EMOJI_GLYPH_LIMIT: usize = 64;
const EMOJI_KEYWORDS_LIMIT: usize = 1024;
const EMOJI_QUERY_LIMIT: usize = 16;
const EMOJI_QUERY_BYTES_LIMIT: usize = 128;
const EMOJI_MATCH_LIMIT: usize = 40;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_CLIPBOARD_ENTRIES: usize = CLIPBOARD_ENTRY_LIMIT;
pub const MAX_EMOJI_MATCHES: usize = EMOJI_MATCH_LIMIT;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UtilityError {
    Spawn(String),
    Io(String),
    Timeout,
    Cancelled,
    OutputLimit,
    CommandFailed(Option<i32>),
    InvalidId,
    InvalidUtf8,
    CatalogLimit,
    QueryLimit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClipboardEntry {
    pub id: String,
    pub preview: String,
    pub binary: bool,
}

pub struct ClipboardHistory {
    executable: PathBuf,
    timeout: Duration,
    stop_fd: Option<RawFd>,
}

impl ClipboardHistory {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            timeout: COMMAND_TIMEOUT,
            stop_fd: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.min(COMMAND_TIMEOUT);
        self
    }

    pub fn with_stop_fd(mut self, stop_fd: RawFd) -> Self {
        self.stop_fd = Some(stop_fd);
        self
    }

    pub fn list(&self) -> Result<Vec<ClipboardEntry>, UtilityError> {
        let output = run_bounded(
            &self.executable,
            &[OsStr::new("list")],
            None,
            CLIPBOARD_LIST_LIMIT,
            self.timeout,
            self.stop_fd,
        )?;
        let text = std::str::from_utf8(&output).map_err(|_| UtilityError::InvalidUtf8)?;
        let mut entries = Vec::new();
        for line in text.lines() {
            if entries.len() >= CLIPBOARD_ENTRY_LIMIT {
                break;
            }
            let Some((id, preview)) = line.split_once('\t') else {
                continue;
            };
            if !valid_id(id) {
                continue;
            }
            let preview = truncate_utf8(preview, CLIPBOARD_PREVIEW_LIMIT);
            entries.push(ClipboardEntry {
                id: id.to_owned(),
                binary: preview.starts_with("[[ binary data"),
                preview,
            });
        }
        Ok(entries)
    }

    pub fn decode(&self, id: &str) -> Result<Vec<u8>, UtilityError> {
        validate_id(id)?;
        run_bounded(
            &self.executable,
            &[OsStr::new("decode"), OsStr::new(id)],
            None,
            CLIPBOARD_DECODE_LIMIT,
            self.timeout,
            self.stop_fd,
        )
    }

    pub fn copy(&self, id: &str, wl_copy: impl AsRef<Path>) -> Result<(), UtilityError> {
        let bytes = self.decode(id)?;
        copy_to_clipboard(wl_copy, &bytes, self.timeout, self.stop_fd)
    }

    pub fn delete(&self, id: &str) -> Result<(), UtilityError> {
        validate_id(id)?;
        let mut entry = id.as_bytes().to_vec();
        entry.push(b'\n');
        run_bounded(
            &self.executable,
            &[OsStr::new("delete")],
            Some(&entry),
            0,
            self.timeout,
            self.stop_fd,
        )?;
        Ok(())
    }

    pub fn wipe(&self) -> Result<(), UtilityError> {
        run_bounded(
            &self.executable,
            &[OsStr::new("wipe")],
            None,
            0,
            self.timeout,
            self.stop_fd,
        )?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EmojiEntry {
    pub glyph: String,
    pub keywords: String,
}

#[derive(Clone, Debug, Default)]
pub struct EmojiCatalog {
    entries: Vec<EmojiEntry>,
}

impl EmojiCatalog {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, UtilityError> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path.as_ref())
            .map_err(io_error)?;
        let metadata = file.metadata().map_err(io_error)?;
        if !metadata.is_file() || metadata.len() > EMOJI_FILE_LIMIT as u64 {
            return Err(UtilityError::CatalogLimit);
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take((EMOJI_FILE_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        if bytes.len() > EMOJI_FILE_LIMIT {
            return Err(UtilityError::CatalogLimit);
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| UtilityError::InvalidUtf8)?;
        Self::parse(text)
    }

    pub fn parse(text: &str) -> Result<Self, UtilityError> {
        if text.len() > EMOJI_FILE_LIMIT {
            return Err(UtilityError::CatalogLimit);
        }
        let mut entries = Vec::new();
        for line in text.lines() {
            let Some((glyph, keywords)) = line.split_once(' ') else {
                continue;
            };
            if glyph.is_empty()
                || glyph.len() > EMOJI_GLYPH_LIMIT
                || keywords.is_empty()
                || keywords.len() > EMOJI_KEYWORDS_LIMIT
            {
                continue;
            }
            if entries.len() == EMOJI_ENTRY_LIMIT {
                return Err(UtilityError::CatalogLimit);
            }
            entries.push(EmojiEntry {
                glyph: glyph.to_owned(),
                keywords: keywords.to_lowercase(),
            });
        }
        Ok(Self { entries })
    }

    pub fn entries(&self) -> &[EmojiEntry] {
        &self.entries
    }

    pub fn contains(&self, glyph: &str) -> bool {
        self.entries.iter().any(|entry| entry.glyph == glyph)
    }

    pub fn search(&self, queries: &[String]) -> Result<Vec<EmojiEntry>, UtilityError> {
        if queries.len() > EMOJI_QUERY_LIMIT
            || queries
                .iter()
                .any(|query| query.len() > EMOJI_QUERY_BYTES_LIMIT)
        {
            return Err(UtilityError::QueryLimit);
        }
        let queries: Vec<Vec<String>> = queries
            .iter()
            .map(|query| {
                query
                    .trim()
                    .to_lowercase()
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect()
            })
            .collect();
        if queries.is_empty() || queries.iter().any(Vec::is_empty) {
            return Ok(self
                .entries
                .iter()
                .take(EMOJI_MATCH_LIMIT)
                .cloned()
                .collect());
        }

        let mut prefix = Vec::new();
        let mut rest = Vec::new();
        for entry in &self.entries {
            let mut matched = false;
            let mut word_prefix = false;
            for query in &queries {
                let positions: Option<Vec<usize>> =
                    query.iter().map(|word| entry.keywords.find(word)).collect();
                let Some(positions) = positions else {
                    continue;
                };
                matched = true;
                if positions.iter().all(|&index| {
                    index == 0
                        || entry.keywords.as_bytes().get(index.wrapping_sub(1)) == Some(&b' ')
                }) {
                    word_prefix = true;
                }
            }
            if !matched {
                continue;
            }
            if word_prefix {
                prefix.push(entry.clone());
                if prefix.len() >= EMOJI_MATCH_LIMIT {
                    break;
                }
            } else {
                if rest.len() < EMOJI_MATCH_LIMIT {
                    rest.push(entry.clone());
                }
            }
        }
        prefix.extend(
            rest.into_iter()
                .take(EMOJI_MATCH_LIMIT.saturating_sub(prefix.len())),
        );
        Ok(prefix)
    }
}

pub fn copy_to_clipboard(
    wl_copy: impl AsRef<Path>,
    bytes: &[u8],
    timeout: Duration,
    stop_fd: Option<RawFd>,
) -> Result<(), UtilityError> {
    if bytes.len() > CLIPBOARD_DECODE_LIMIT {
        return Err(UtilityError::OutputLimit);
    }
    run_bounded(
        wl_copy.as_ref(),
        &[],
        Some(bytes),
        0,
        timeout.min(COMMAND_TIMEOUT),
        stop_fd,
    )?;
    Ok(())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= CLIPBOARD_ID_LIMIT && id.bytes().all(|byte| byte.is_ascii_digit())
}

fn validate_id(id: &str) -> Result<(), UtilityError> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(UtilityError::InvalidId)
    }
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let boundary = value
        .char_indices()
        .map(|(index, _)| index)
        .take_while(|&index| index <= max_bytes)
        .last()
        .unwrap_or(0);
    value[..boundary].to_owned()
}

fn run_bounded(
    program: &Path,
    args: &[&OsStr],
    input: Option<&[u8]>,
    output_limit: usize,
    timeout: Duration,
    stop_fd: Option<RawFd>,
) -> Result<Vec<u8>, UtilityError> {
    if stop_requested(stop_fd)? {
        return Err(UtilityError::Cancelled);
    }
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|error| UtilityError::Spawn(error.kind().to_string()))?;
    let result = run_child(&mut child, input, output_limit, timeout, stop_fd);
    if result.is_err() {
        let _ = unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.kill();
    }
    let _ = child.wait();
    result
}

fn run_child(
    child: &mut std::process::Child,
    input: Option<&[u8]>,
    output_limit: usize,
    timeout: Duration,
    stop_fd: Option<RawFd>,
) -> Result<Vec<u8>, UtilityError> {
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| UtilityError::Io("missing stdout".into()))?;
    set_nonblocking(stdout.as_raw_fd())?;
    let mut stdin = child.stdin.take();
    if let Some(pipe) = stdin.as_ref() {
        set_nonblocking(pipe.as_raw_fd())?;
    }
    let mut sent = 0;
    let mut output = Vec::new();
    let mut eof = false;
    let deadline = Instant::now() + timeout;
    let mut buffer = [0u8; 8192];

    loop {
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(count) => {
                    if output.len().saturating_add(count) > output_limit {
                        return Err(UtilityError::OutputLimit);
                    }
                    output.extend_from_slice(&buffer[..count]);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(io_error(error)),
            }
        }

        if let Some(success) = observed_exit(child.id())? {
            if !success {
                return Err(UtilityError::CommandFailed(None));
            }
            if eof {
                return Ok(output);
            }
        }
        if stop_requested(stop_fd)? {
            return Err(UtilityError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(UtilityError::Timeout);
        }

        if let (Some(pipe), Some(bytes)) = (stdin.as_mut(), input) {
            while sent < bytes.len() {
                match pipe.write(&bytes[sent..]) {
                    Ok(0) => return Err(UtilityError::Io("stdin closed".into())),
                    Ok(count) => sent += count,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(io_error(error)),
                }
            }
            if sent == bytes.len() {
                stdin = None;
            }
        }

        let mut fds = [
            libc::pollfd {
                fd: stdout.as_raw_fd(),
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
            libc::pollfd {
                fd: stdin.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLOUT | libc::POLLHUP,
                revents: 0,
            },
            libc::pollfd {
                fd: stop_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait_ms = remaining.as_millis().clamp(1, 10) as i32;
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, wait_ms) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(io_error(error));
            }
        } else if fds[2].revents != 0 {
            return Err(UtilityError::Cancelled);
        }
    }
}

fn stop_requested(stop_fd: Option<RawFd>) -> Result<bool, UtilityError> {
    let Some(fd) = stop_fd else {
        return Ok(false);
    };
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let result = unsafe { libc::poll(&mut poll, 1, 0) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(io_error(error));
    }
    Ok(result > 0 && poll.revents != 0)
}

fn observed_exit(pid: u32) -> Result<Option<bool>, UtilityError> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result < 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    let info = unsafe { info.assume_init() };
    if unsafe { info.si_pid() } == 0 {
        Ok(None)
    } else {
        Ok(Some(
            info.si_code == libc::CLD_EXITED && unsafe { info.si_status() } == 0,
        ))
    }
}

fn set_nonblocking(fd: i32) -> Result<(), UtilityError> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    Ok(())
}

fn io_error(error: io::Error) -> UtilityError {
    UtilityError::Io(error.kind().to_string())
}
