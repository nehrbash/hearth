use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAX_HISTORY: usize = 200;
const MAX_HISTORY_SCAN: usize = 4096;
const MAX_IMAGE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 16384;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(30);
const SELECT_TIMEOUT: Duration = Duration::from_secs(180);

pub struct CommandOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub trait CommandRunner {
    fn output(
        &mut self,
        program: &OsStr,
        args: &[OsString],
        stop_fd: i32,
        timeout: Duration,
    ) -> Result<Option<CommandOutput>>;

    fn input_bytes(
        &mut self,
        program: &OsStr,
        args: &[OsString],
        bytes: &[u8],
        stop_fd: i32,
        timeout: Duration,
    ) -> Result<Option<CommandOutput>>;

    fn input_file(
        &mut self,
        program: &OsStr,
        args: &[OsString],
        path: &Path,
        stop_fd: i32,
        timeout: Duration,
    ) -> Result<Option<CommandOutput>>;
}

#[derive(Default)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn output(
        &mut self,
        program: &OsStr,
        args: &[OsString],
        stop_fd: i32,
        timeout: Duration,
    ) -> Result<Option<CommandOutput>> {
        let mut command = Command::new(program);
        command.args(args);
        let output = crate::services::capture_probe(&mut command, stop_fd, timeout)?;
        Ok(output.map(|output| CommandOutput {
            status: output.status,
            stdout: output.stdout,
            stderr: output.stderr,
        }))
    }

    fn input_bytes(
        &mut self,
        program: &OsStr,
        args: &[OsString],
        bytes: &[u8],
        stop_fd: i32,
        timeout: Duration,
    ) -> Result<Option<CommandOutput>> {
        let mut command = Command::new(program);
        command.args(args);
        let output = crate::services::capture_probe_input(&mut command, stop_fd, timeout, bytes)?;
        Ok(output.map(|output| CommandOutput {
            status: output.status,
            stdout: output.stdout,
            stderr: output.stderr,
        }))
    }

    fn input_file(
        &mut self,
        program: &OsStr,
        args: &[OsString],
        path: &Path,
        stop_fd: i32,
        timeout: Duration,
    ) -> Result<Option<CommandOutput>> {
        stream_file_to_child(program, args, path, stop_fd, timeout)
    }
}

fn stream_file_to_child(
    program: &OsStr,
    args: &[OsString],
    path: &Path,
    stop_fd: i32,
    timeout: Duration,
) -> Result<Option<CommandOutput>> {
    let deadline = std::time::Instant::now() + timeout;
    let mut input = File::open(path)?;
    let mut child = ChildGuard(
        Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Start clipboard command")?,
    );
    let mut stdin = child.0.stdin.take().context("Missing clipboard input")?;
    nonblocking(stdin.as_raw_fd())?;
    let mut buffer = [0u8; 16384];
    let mut pending = 0;
    let mut offset = 0;
    loop {
        if cancelled(stop_fd)? {
            return Ok(None);
        }
        ensure!(
            std::time::Instant::now() < deadline,
            "Clipboard command timed out"
        );
        if pending == offset {
            pending = input.read(&mut buffer)?;
            offset = 0;
            if pending == 0 {
                drop(stdin);
                let status = wait_child(&mut child.0, stop_fd, deadline)?;
                return Ok(status.map(|status| CommandOutput {
                    status,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                }));
            }
        }
        let mut fds = [
            libc::pollfd {
                fd: stop_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stdin.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            },
        ];
        let timeout_ms = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis()
            .clamp(1, 20) as i32;
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout_ms) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[0].revents != 0 {
            return Ok(None);
        }
        if fds[1].revents != 0 {
            match stdin.write(&buffer[offset..pending]) {
                Ok(0) => anyhow::bail!("Clipboard command closed its input"),
                Ok(count) => offset += count,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn nonblocking(fd: i32) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    ensure!(
        flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
        "Cannot configure command pipe"
    );
    Ok(())
}

fn cancelled(stop_fd: i32) -> Result<bool> {
    let mut fd = libc::pollfd {
        fd: stop_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let result = unsafe { libc::poll(&mut fd, 1, 0) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error.into());
    }
    Ok(fd.revents != 0)
}

fn wait_child(
    child: &mut Child,
    stop_fd: i32,
    deadline: std::time::Instant,
) -> Result<Option<ExitStatus>> {
    loop {
        if cancelled(stop_fd)? {
            return Ok(None);
        }
        ensure!(std::time::Instant::now() < deadline, "Command timed out");
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let mut fd = libc::pollfd {
            fd: stop_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let _ = unsafe { libc::poll(&mut fd, 1, 20) };
    }
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CaptureItem {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    pub path: String,
    pub saved: bool,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CaptureSnapshot {
    pub items: Vec<CaptureItem>,
    pub last_color: Option<String>,
    pub truncated: bool,
    /// A `hearth-record` recording is running.
    pub recording: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CaptureResult {
    pub status: String,
    #[serde(skip_serializing)]
    pub item: Option<CaptureItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturePaths {
    pub cache: PathBuf,
    pub saved: PathBuf,
}

impl CapturePaths {
    /// Captures are cached in `cache`, else the settings', else
    /// `$XDG_CACHE_HOME/hearth/screenshots`, and saved to `saved`, else the
    /// settings', else `$XDG_PICTURES_DIR/Screenshots`.
    pub fn resolve(
        cache: Option<PathBuf>,
        saved: Option<PathBuf>,
        settings: &crate::config::Settings,
    ) -> Result<Self> {
        let home = std::env::var_os("HOME").context("HOME is unavailable")?;
        let nonempty = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let cache = cache
            .or_else(|| settings.screenshot_cache.clone())
            .unwrap_or_else(|| {
                nonempty("XDG_CACHE_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(&home).join(".cache"))
                    .join("hearth/screenshots")
            });
        let saved = saved
            .or_else(|| settings.screenshot_dir.clone())
            .unwrap_or_else(|| {
                nonempty("XDG_PICTURES_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(home).join("Pictures"))
                    .join("Screenshots")
            });
        let paths = Self { cache, saved };
        for path in [&paths.cache, &paths.saved] {
            ensure!(
                path.is_absolute() && path.as_os_str().len() <= 1024,
                "XDG screenshot path is invalid"
            );
        }
        Ok(paths)
    }

    pub fn new(cache: impl Into<PathBuf>, saved: impl Into<PathBuf>) -> Self {
        Self {
            cache: cache.into(),
            saved: saved.into(),
        }
    }
}

pub struct CaptureAgent<R: CommandRunner> {
    paths: CapturePaths,
    runner: R,
    generation: u64,
    items: HashMap<String, HistoryEntry>,
    last_color: Option<String>,
}

impl<R: CommandRunner> CaptureAgent<R> {
    pub fn new(paths: CapturePaths, runner: R) -> Self {
        Self {
            paths,
            runner,
            generation: 0,
            items: HashMap::new(),
            last_color: None,
        }
    }

    pub fn snapshot(&mut self) -> Result<CaptureSnapshot> {
        let (entries, truncated) = history(&self.paths)?;
        self.generation = self.generation.wrapping_add(1);
        self.items.clear();
        let items = entries
            .into_iter()
            .enumerate()
            .map(|(index, entry)| {
                let id = format!("c{:x}-{index:x}", self.generation);
                self.items.insert(id.clone(), entry.clone());
                CaptureItem {
                    id,
                    name: entry
                        .path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    path: entry.path.to_string_lossy().into_owned(),
                    saved: entry.saved,
                    bytes: entry.bytes,
                }
            })
            .collect();
        Ok(CaptureSnapshot {
            items,
            last_color: self.last_color.clone(),
            truncated,
            recording: crate::recording::state_path()
                .ok()
                .and_then(|path| crate::recording::read_state(&path))
                .is_some_and(|r| crate::recording::is_recorder(r.pid)),
        })
    }

    pub fn execute(
        &mut self,
        action: &str,
        item_id: Option<&str>,
        stop_fd: i32,
    ) -> Result<Option<CaptureResult>> {
        match action {
            "capture_full" => self.capture(None, stop_fd),
            "capture_region" => {
                let selected = self.runner.output(
                    OsStr::new("slurp"),
                    &["-f".into(), "%x,%y %wx%h".into()],
                    stop_fd,
                    SELECT_TIMEOUT,
                )?;
                let Some(output) = selected else {
                    return Ok(None);
                };
                if !output.status.success() {
                    return Ok(Some(result("cancelled", None, None, None)));
                }
                let region =
                    String::from_utf8(output.stdout).context("slurp returned invalid text")?;
                let region = region.trim();
                parse_region(region)?;
                self.capture(Some(region.to_owned()), stop_fd)
            }
            "pick_color" => self.pick_color(stop_fd),
            "copy_image" => self.copy_item(item_id, stop_fd),
            "save" => self.save_item(item_id),
            "delete" => self.delete_item(item_id),
            _ => anyhow::bail!("Unknown capture action"),
        }
    }

    fn capture(&mut self, region: Option<String>, stop_fd: i32) -> Result<Option<CaptureResult>> {
        private_dir(&self.paths.cache)?;
        let timestamp = timestamp();
        let (temp, final_path) = unused_paths(&self.paths.cache, &timestamp, "")?;
        let mut args = Vec::new();
        if let Some(region) = region {
            args.extend(["-g".into(), region.into()]);
        }
        args.push(temp.0.as_os_str().to_owned());
        let output = self
            .runner
            .output(OsStr::new("grim"), &args, stop_fd, CAPTURE_TIMEOUT)?;
        let Some(output) = output else {
            return Ok(None);
        };
        if !output.status.success() {
            return Ok(Some(result(
                "failed",
                None,
                None,
                Some("Screenshot capture failed"),
            )));
        }
        validate_png(&temp.0, None)?;
        fs::set_permissions(&temp.0, fs::Permissions::from_mode(0o600))?;
        fs::hard_link(&temp.0, &final_path)
            .context("Store screenshot without replacing an existing file")?;
        let copied = self.runner.input_file(
            OsStr::new("wl-copy"),
            &["--type".into(), "image/png".into()],
            &final_path,
            stop_fd,
            CAPTURE_TIMEOUT,
        )?;
        let Some(copied) = copied else {
            return Ok(None);
        };
        if !copied.status.success() {
            return Ok(Some(result(
                "captured",
                self.item_for(&final_path),
                None,
                Some("Screenshot saved, but clipboard copy failed"),
            )));
        }
        Ok(Some(result(
            "captured",
            self.item_for(&final_path),
            None,
            None,
        )))
    }

    fn pick_color(&mut self, stop_fd: i32) -> Result<Option<CaptureResult>> {
        let selected = self.runner.output(
            OsStr::new("slurp"),
            &["-p".into(), "-f".into(), "%x,%y".into()],
            stop_fd,
            SELECT_TIMEOUT,
        )?;
        let Some(selected) = selected else {
            return Ok(None);
        };
        if !selected.status.success() {
            return Ok(Some(result("cancelled", None, None, None)));
        }
        let coordinates =
            String::from_utf8(selected.stdout).context("slurp returned invalid coordinates")?;
        let (x, y) = parse_point(coordinates.trim())?;
        private_dir(&self.paths.cache)?;
        let (temp, _) = unused_paths(&self.paths.cache, &timestamp(), "-pixel")?;
        let region = format!("{x},{y} 1x1");
        let output = self.runner.output(
            OsStr::new("grim"),
            &[
                "-s".into(),
                "1".into(),
                "-g".into(),
                region.into(),
                temp.0.as_os_str().to_owned(),
            ],
            stop_fd,
            CAPTURE_TIMEOUT,
        )?;
        let Some(output) = output else {
            return Ok(None);
        };
        if !output.status.success() {
            return Ok(Some(result(
                "failed",
                None,
                None,
                Some("Pixel capture failed"),
            )));
        }
        let color = pixel_color(&temp.0)?;
        let copied = self.runner.input_bytes(
            OsStr::new("wl-copy"),
            &["--type".into(), "text/plain;charset=utf-8".into()],
            color.as_bytes(),
            stop_fd,
            CAPTURE_TIMEOUT,
        )?;
        let Some(copied) = copied else {
            return Ok(None);
        };
        if !copied.status.success() {
            return Ok(Some(result(
                "failed",
                None,
                Some(color),
                Some("Color picked, but clipboard copy failed"),
            )));
        }
        self.last_color = Some(color.clone());
        Ok(Some(result("color_picked", None, Some(color), None)))
    }

    fn copy_item(&mut self, item_id: Option<&str>, stop_fd: i32) -> Result<Option<CaptureResult>> {
        let path = self.item_path(item_id)?;
        validate_png(&path, None)?;
        let output = self.runner.input_file(
            OsStr::new("wl-copy"),
            &["--type".into(), "image/png".into()],
            &path,
            stop_fd,
            CAPTURE_TIMEOUT,
        )?;
        let Some(output) = output else {
            return Ok(None);
        };
        Ok(Some(if output.status.success() {
            result("copied", None, None, None)
        } else {
            result("failed", None, None, Some("Clipboard copy failed"))
        }))
    }

    fn save_item(&mut self, item_id: Option<&str>) -> Result<Option<CaptureResult>> {
        let source = self.item_path(item_id)?;
        if is_within(&source, &self.paths.saved) {
            return Ok(Some(result("saved", self.item_for(&source), None, None)));
        }
        fs::create_dir_all(&self.paths.saved)?;
        validate_png(&source, None)?;
        let name = source.file_name().context("Screenshot has no filename")?;
        let destination = unique_destination(&self.paths.saved, name, ".png")?;
        let temp = destination.with_extension("png.part");
        let mut from = File::open(&source)?;
        let mut to = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let temp = TempFile(temp);
        io::copy(&mut from, &mut to)?;
        to.sync_all()?;
        fs::hard_link(&temp.0, &destination)
            .context("Save screenshot without replacing an existing file")?;
        drop(to);
        drop(temp);
        fs::remove_file(&source)?;
        Ok(Some(result(
            "saved",
            self.item_for(&destination),
            None,
            None,
        )))
    }

    fn delete_item(&mut self, item_id: Option<&str>) -> Result<Option<CaptureResult>> {
        let path = self.item_path(item_id)?;
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.file_type().is_file(),
            "Screenshot is not a regular file"
        );
        fs::remove_file(&path)?;
        Ok(Some(result("deleted", None, None, None)))
    }

    fn item_path(&self, item_id: Option<&str>) -> Result<PathBuf> {
        let entry = self
            .items
            .get(item_id.context("Missing screenshot ID")?)
            .context("Screenshot history changed; refresh before acting")?;
        let metadata = fs::symlink_metadata(&entry.path)?;
        ensure!(
            metadata.file_type().is_file() && entry.identity == FileIdentity::from(&metadata),
            "Screenshot changed; refresh before acting"
        );
        Ok(entry.path.clone())
    }

    fn item_for(&mut self, path: &Path) -> Option<CaptureItem> {
        self.snapshot()
            .ok()?
            .items
            .into_iter()
            .find(|item| Path::new(&item.path) == path)
    }
}

fn result(
    status: &str,
    item: Option<CaptureItem>,
    color: Option<String>,
    message: Option<&str>,
) -> CaptureResult {
    CaptureResult {
        status: status.into(),
        item,
        color,
        message: message.map(str::to_owned),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<&fs::Metadata> for FileIdentity {
    fn from(value: &fs::Metadata) -> Self {
        Self {
            device: value.dev(),
            inode: value.ino(),
            bytes: value.len(),
            modified: (value.mtime(), value.mtime_nsec()),
            changed: (value.ctime(), value.ctime_nsec()),
        }
    }
}

#[derive(Clone)]
struct HistoryEntry {
    path: PathBuf,
    identity: FileIdentity,
    saved: bool,
    bytes: u64,
}
fn history(paths: &CapturePaths) -> Result<(Vec<HistoryEntry>, bool)> {
    let mut entries = Vec::new();
    let mut scanned = 0;
    let mut truncated = false;
    for (directory, saved) in [(&paths.cache, false), (&paths.saved, true)] {
        let Ok(read) = fs::read_dir(directory) else {
            continue;
        };
        for entry in read {
            if scanned >= MAX_HISTORY_SCAN {
                truncated = true;
                break;
            }
            scanned += 1;
            let entry = entry?;
            let metadata = entry.file_type()?;
            if !metadata.is_file() || entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if metadata.len() > MAX_IMAGE_BYTES || validate_png(&path, None).is_err() {
                continue;
            }
            entries.push(HistoryEntry {
                path,
                identity: FileIdentity::from(&metadata),
                saved,
                bytes: metadata.len(),
            });
        }
    }
    entries.sort_by(|a, b| b.path.file_name().cmp(&a.path.file_name()));
    truncated |= entries.len() > MAX_HISTORY;
    entries.truncate(MAX_HISTORY);
    Ok((entries, truncated))
}

fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn timestamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut local = unsafe { std::mem::zeroed::<libc::tm>() };
    let result = unsafe { libc::localtime_r(&seconds, &mut local) };
    if result.is_null() {
        return format!("{}", seconds);
    }
    format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}",
        local.tm_year + 1900,
        local.tm_mon + 1,
        local.tm_mday,
        local.tm_hour,
        local.tm_min,
        local.tm_sec
    )
}

struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        remove_if_exists(&self.0);
    }
}

fn unused_paths(directory: &Path, stem: &str, suffix: &str) -> Result<(TempFile, PathBuf)> {
    for sequence in 0..1000 {
        let name = if sequence == 0 {
            format!("{stem}{suffix}")
        } else {
            format!("{stem}{suffix}-{sequence}")
        };
        let final_path = directory.join(&name);
        let temp = directory.join(format!(".{name}.part"));
        if final_path.exists() {
            continue;
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
        {
            Ok(_) => return Ok((TempFile(temp), final_path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("Screenshot filename space exhausted")
}

fn unique_destination(directory: &Path, name: &OsStr, extension: &str) -> Result<PathBuf> {
    let stem = Path::new(name)
        .file_stem()
        .unwrap_or(name)
        .to_string_lossy();
    for sequence in 0..1000 {
        let candidate = if sequence == 0 {
            format!("{stem}{extension}")
        } else {
            format!("{stem}-{sequence}{extension}")
        };
        let path = directory.join(candidate);
        if !path.exists() {
            return Ok(path);
        }
    }
    anyhow::bail!("Saved screenshot filename space exhausted")
}

fn remove_if_exists(path: &Path) {
    let _ = fs::remove_file(path);
}
fn is_within(path: &Path, directory: &Path) -> bool {
    path.parent() == Some(directory)
}

fn parse_region(value: &str) -> Result<(u32, u32, i32, i32)> {
    ensure!(
        value.len() <= 96
            && !value.bytes().any(|byte| byte.is_ascii_control())
            && value.matches(' ').count() == 1,
        "Invalid region"
    );
    let (coords, size) = value.split_once(' ').context("Invalid region")?;
    let (x, y) = coords
        .split_once(',')
        .context("Invalid region coordinates")?;
    let (width, height) = size.split_once('x').context("Invalid region size")?;
    let width: u32 = width.parse().context("Invalid region width")?;
    let height: u32 = height.parse().context("Invalid region height")?;
    ensure!(
        (1..=MAX_IMAGE_SIDE).contains(&width)
            && (1..=MAX_IMAGE_SIDE).contains(&height)
            && u64::from(width) * u64::from(height) <= 100_000_000,
        "Region exceeds capture limits"
    );
    let x: i32 = x.parse().context("Invalid region x")?;
    let y: i32 = y.parse().context("Invalid region y")?;
    ensure!(
        x.unsigned_abs() <= 32768 && y.unsigned_abs() <= 32768,
        "Region exceeds capture limits"
    );
    Ok((width, height, x, y))
}

fn parse_point(value: &str) -> Result<(i32, i32)> {
    let (x, y) = value.split_once(',').context("Invalid pixel coordinates")?;
    let x: i32 = x.parse().context("Invalid pixel x")?;
    let y: i32 = y.parse().context("Invalid pixel y")?;
    ensure!(
        x.unsigned_abs() <= 32768 && y.unsigned_abs() <= 32768,
        "Invalid pixel coordinates"
    );
    Ok((x, y))
}

fn validate_png(path: &Path, dimensions: Option<(u32, u32)>) -> Result<(u32, u32)> {
    let metadata = fs::metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_IMAGE_BYTES && metadata.len() >= 24,
        "Screenshot file size is invalid"
    );
    let mut file = File::open(path)?;
    let mut header = [0; 24];
    file.read_exact(&mut header)?;
    ensure!(
        &header[..8] == b"\x89PNG\r\n\x1a\n" && &header[12..16] == b"IHDR",
        "Screenshot is not PNG"
    );
    let width = u32::from_be_bytes(header[16..20].try_into().context("Invalid PNG width")?);
    let height = u32::from_be_bytes(header[20..24].try_into().context("Invalid PNG height")?);
    ensure!(
        width > 0
            && height > 0
            && width <= MAX_IMAGE_SIDE
            && height <= MAX_IMAGE_SIDE
            && u64::from(width) * u64::from(height) <= 100_000_000,
        "Screenshot dimensions exceed limits"
    );
    if let Some(expected) = dimensions {
        ensure!((width, height) == expected, "Pixel capture was not 1×1");
    }
    Ok((width, height))
}

fn pixel_color(path: &Path) -> Result<String> {
    validate_png(path, Some((1, 1)))?;
    let mut decoder = png::Decoder::new(BufReader::new(File::open(path)?));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let capacity = reader
        .output_buffer_size()
        .context("Invalid pixel PNG size")?;
    ensure!(capacity <= 8, "Pixel capture exceeds one pixel");
    let mut pixels = vec![0; capacity];
    let frame = reader.next_frame(&mut pixels)?;
    let pixel = &pixels[..frame.buffer_size()];
    let rgb = match frame.color_type {
        png::ColorType::Rgba | png::ColorType::Rgb => [pixel[0], pixel[1], pixel[2]],
        png::ColorType::Grayscale => [pixel[0]; 3],
        png::ColorType::GrayscaleAlpha => [pixel[0]; 3],
        png::ColorType::Indexed => anyhow::bail!("Unexpanded pixel palette"),
    };
    Ok(format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]))
}
