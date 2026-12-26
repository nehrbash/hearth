use crate::{recording::Recording, toplevel_capture::Raster};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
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
const MAX_RECORDINGS: usize = 50;
const THUMB_LIMIT: usize = 60;
const THUMB_SIZE: (u32, u32) = (320, 180);
const VIEW_SIZE: (u32, u32) = (960, 540);
/// Small enough that an incompressible RGBA tile stays under the renderer's
/// 16 MiB asset file limit.
const TILE_SIDE: u32 = 1920;
/// Keeps a frozen frame under the renderer's decoded-image budget.
const MAX_FRAME_PIXELS: u64 = 15_000_000;

/// The private directory renderers read frozen frames and thumbnails from, as
/// the asset root `hearth-frames`.
pub fn frame_root() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty())?;
    let directory = PathBuf::from(runtime).join("hearth-frames");
    private_dir(&directory).ok()?;
    Some(directory)
}

fn asset_name(file: &str) -> String {
    format!("hearth-frames:{file}")
}

/// How long a recording has been paused, kept beside the recorder's state file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseState {
    pub paused_since_ms: Option<u64>,
    pub paused_total_ms: u64,
}

impl PauseState {
    pub fn path(state: &Path) -> PathBuf {
        state.with_extension("pause")
    }

    pub fn read(state: &Path) -> Self {
        fs::read(Self::path(state))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn toggled(self, now_ms: u64) -> Self {
        match self.paused_since_ms {
            Some(since) => Self {
                paused_since_ms: None,
                paused_total_ms: self.paused_total_ms + now_ms.saturating_sub(since),
            },
            None => Self {
                paused_since_ms: Some(now_ms),
                ..self
            },
        }
    }

    /// Recorded time, excluding pauses.
    pub fn elapsed_ms(self, started_ms: u64, now_ms: u64) -> u64 {
        let until = self.paused_since_ms.unwrap_or(now_ms);
        until
            .saturating_sub(started_ms)
            .saturating_sub(self.paused_total_ms)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecorderState {
    /// `idle`, `recording` or `paused`.
    pub state: &'static str,
    pub elapsed_ms: u64,
}

pub fn recorder_state(
    recording: Option<&Recording>,
    pause: PauseState,
    now_ms: u64,
) -> RecorderState {
    match recording {
        None => RecorderState {
            state: "idle",
            elapsed_ms: 0,
        },
        Some(recording) => RecorderState {
            state: if pause.paused_since_ms.is_some() {
                "paused"
            } else {
                "recording"
            },
            elapsed_ms: pause.elapsed_ms(recording.started_at_ms, now_ms),
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecordingItem {
    pub id: String,
    pub name: String,
    /// `YYYYMMDDHHMMSS` when the file name carries one.
    pub stamp: Option<String>,
}

fn recording_stamp(name: &str) -> Option<String> {
    let rest = name
        .strip_prefix("recording-")
        .or_else(|| name.strip_prefix("recording_"))?
        .strip_suffix(".mp4")?;
    let digits: String = rest.chars().filter(char::is_ascii_digit).take(14).collect();
    (digits.len() == 14).then_some(digits)
}

/// Newest first.
fn list_recordings(directory: &Path) -> Vec<(RecordingItem, PathBuf)> {
    let Ok(read) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut found: Vec<(RecordingItem, PathBuf)> = read
        .take(MAX_HISTORY_SCAN)
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let stamp = recording_stamp(&name);
            if !(name.ends_with(".mp4") && name.starts_with("recording")) {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            metadata.is_file().then(|| {
                let id = format!("r{:x}-{:x}", metadata.dev(), metadata.ino());
                (RecordingItem { id, name, stamp }, entry.path())
            })
        })
        .collect();
    found.sort_by(|a, b| (&b.0.stamp, &b.0.name).cmp(&(&a.0.stamp, &a.0.name)));
    found.truncate(MAX_RECORDINGS);
    found
}

/// A piece of a frozen frame, in frame pixels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Tile {
    pub asset: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub tiles: Vec<Tile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Asset {
    pub asset: String,
    pub width: u32,
    pub height: u32,
}

/// `(x, y, width, height)` in the displayed frame.
type PlannedTile = (u32, u32, u32, u32);

/// The displayed size of a frame and the tiles that cover it, each within the
/// renderer's limits.
fn tile_plan(width: u32, height: u32) -> (u32, u32, Vec<PlannedTile>) {
    let pixels = u64::from(width) * u64::from(height);
    let factor = if pixels > MAX_FRAME_PIXELS {
        (MAX_FRAME_PIXELS as f64 / pixels as f64).sqrt()
    } else {
        1.0
    };
    let scaled = |side: u32| ((f64::from(side) * factor) as u32).max(1);
    let (width, height) = (scaled(width), scaled(height));
    let (columns, rows) = (width.div_ceil(TILE_SIDE), height.div_ceil(TILE_SIDE));
    let mut tiles = Vec::new();
    for row in 0..rows {
        for column in 0..columns {
            let x = column * width / columns;
            let y = row * height / rows;
            tiles.push((
                x,
                y,
                (column + 1) * width / columns - x,
                (row + 1) * height / rows - y,
            ));
        }
    }
    (width, height, tiles)
}

/// The frame pixels under `region`, a rectangle in a `logical`-sized output.
pub fn pixel_rect(
    region: [f64; 4],
    logical: [f64; 2],
    frame: (u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    if !region.iter().chain(&logical).all(|v| v.is_finite()) || logical.iter().any(|&v| v <= 0.0) {
        return None;
    }
    let edge = |value: f64, logical: f64, side: u32| {
        (value * f64::from(side) / logical)
            .round()
            .clamp(0.0, f64::from(side)) as u32
    };
    let left = edge(region[0], logical[0], frame.0);
    let top = edge(region[1], logical[1], frame.1);
    let right = edge(region[0] + region[2], logical[0], frame.0);
    let bottom = edge(region[1] + region[3], logical[1], frame.1);
    (right > left && bottom > top).then(|| (left, top, right - left, bottom - top))
}

/// Parameters of the actions that take more than an item ID.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Params {
    pub item_id: Option<String>,
    pub output: Option<String>,
    pub region: Option<[f64; 4]>,
    pub logical: Option<[f64; 2]>,
    pub geometry: Option<String>,
    pub clipboard_only: bool,
}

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

    /// Starts a program that outlives the request, such as an editor.
    fn spawn(&mut self, program: &OsStr, args: &[OsString]) -> Result<()>;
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

    fn spawn(&mut self, program: &OsStr, args: &[OsString]) -> Result<()> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .with_context(|| format!("Start {}", program.to_string_lossy()))?;
        std::thread::spawn(move || child.wait());
        Ok(())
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

/// Runs a program in its own process group and waits for it, unless `stop_fd`
/// becomes readable or `timeout` passes, which kill the whole group.  A program
/// that is about to finish gets `grace` to do so first.  Its output must fit a
/// pipe buffer.
pub fn run_cancellable(
    command: &mut Command,
    stop_fd: i32,
    timeout: Duration,
    grace: Duration,
) -> Result<Option<std::process::Output>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("Start command")?;
    let deadline = std::time::Instant::now() + timeout;
    let finished = match wait_child(&mut child, stop_fd, deadline) {
        Ok(Some(_)) => Ok(true),
        other => {
            let until = std::time::Instant::now() + grace;
            while std::time::Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(20));
            }
            if matches!(child.try_wait(), Ok(None)) {
                if let Ok(group) = i32::try_from(child.id()) {
                    // The child leads its own group, so this reaches its helpers.
                    unsafe { libc::kill(-group, libc::SIGKILL) };
                }
                let _ = child.wait();
            }
            other.map(|_| false)
        }
    };
    if !finished? {
        return Ok(None);
    }
    Ok(Some(child.wait_with_output()?))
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
    /// Asset name of the thumbnail, once one is made.
    pub thumb: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CaptureSnapshot {
    pub items: Vec<CaptureItem>,
    pub last_color: Option<String>,
    pub truncated: bool,
    /// A `hearth-record` recording is running.
    pub recording: bool,
    pub recorder: RecorderState,
    pub recordings: Vec<RecordingItem>,
    /// `None` when there is no polish switch.
    pub polish: Option<bool>,
}

impl CaptureSnapshot {
    /// The snapshot without what changes by itself, to tell real changes apart.
    pub fn settled(&self) -> Self {
        let mut copy = self.clone();
        copy.recorder.elapsed_ms = 0;
        copy
    }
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<Frame>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<Asset>,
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
    items: HashMap<String, HistoryEntry>,
    /// Item IDs in history order, newest first.
    order: Vec<String>,
    last_color: Option<String>,
    frames: Option<PathBuf>,
    frozen: Option<Raster>,
    freezes: u64,
    unreadable: HashSet<String>,
    recordings_dir: Option<PathBuf>,
    recordings: HashMap<String, PathBuf>,
    polish_state: Option<PathBuf>,
    app_name: String,
}

impl<R: CommandRunner> CaptureAgent<R> {
    pub fn new(paths: CapturePaths, runner: R) -> Self {
        Self {
            paths,
            runner,
            items: HashMap::new(),
            order: Vec::new(),
            last_color: None,
            frames: None,
            frozen: None,
            freezes: 0,
            unreadable: HashSet::new(),
            recordings_dir: None,
            recordings: HashMap::new(),
            polish_state: None,
            app_name: "hearth".into(),
        }
    }

    /// The directory of [`frame_root`], needed to freeze and for thumbnails.
    pub fn with_frames(mut self, directory: Option<PathBuf>) -> Self {
        self.frames = directory;
        self
    }

    pub fn with_recordings(mut self, directory: Option<PathBuf>) -> Self {
        self.recordings_dir = directory;
        self
    }

    pub fn with_polish_state(mut self, file: Option<PathBuf>) -> Self {
        self.polish_state = file;
        self
    }

    /// The application name notifications carry.
    pub fn with_app_name(mut self, name: String) -> Self {
        self.app_name = name;
        self
    }

    pub fn snapshot(&mut self) -> Result<CaptureSnapshot> {
        let (entries, truncated) = history(&self.paths)?;
        self.items.clear();
        self.order.clear();
        let mut items = Vec::with_capacity(entries.len());
        for entry in entries {
            let id = format!("c{:x}-{:x}", entry.identity.device, entry.identity.inode);
            // A hard-linked second name would make the ID ambiguous.
            if self.items.contains_key(&id) {
                continue;
            }
            items.push(CaptureItem {
                id: id.clone(),
                name: entry
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                path: entry.path.to_string_lossy().into_owned(),
                saved: entry.saved,
                bytes: entry.bytes,
                thumb: self
                    .thumb_file(&id, &entry)
                    .and_then(|(file, path)| path.is_file().then(|| asset_name(&file))),
            });
            self.order.push(id.clone());
            self.items.insert(id, entry);
        }
        let recordings = self
            .recordings_dir
            .as_deref()
            .map(list_recordings)
            .unwrap_or_default();
        self.recordings = recordings
            .iter()
            .map(|(item, path)| (item.id.clone(), path.clone()))
            .collect();
        let state = crate::recording::state_path().ok();
        let running = state
            .as_deref()
            .and_then(crate::recording::read_state)
            .filter(|r| crate::recording::is_recorder(r.pid));
        let pause = state.as_deref().map(PauseState::read).unwrap_or_default();
        self.prune_previews();
        Ok(CaptureSnapshot {
            items,
            last_color: self.last_color.clone(),
            truncated,
            recording: running.is_some(),
            recorder: recorder_state(running.as_ref(), pause, now_ms()),
            recordings: recordings.into_iter().map(|(item, _)| item).collect(),
            polish: self.polish_state.as_deref().map(read_polish),
        })
    }

    /// Removes thumbnails and views whose screenshot is gone or has changed, so
    /// no readable copy outlives it.
    fn prune_previews(&self) {
        let Some(directory) = &self.frames else {
            return;
        };
        let wanted: HashSet<String> = self
            .items
            .iter()
            .flat_map(|(id, entry)| {
                [
                    self.thumb_file(id, entry).map(|(file, _)| file),
                    Some(format!("view-{id}.png")),
                ]
            })
            .flatten()
            .collect();
        let Ok(read) = fs::read_dir(directory) else {
            return;
        };
        for entry in read.take(MAX_HISTORY_SCAN).filter_map(Result::ok) {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (name.starts_with("thumb-") || name.starts_with("view-"))
                && name.ends_with(".png")
                && !wanted.contains(name.as_ref())
            {
                remove_if_exists(&entry.path());
            }
        }
    }

    fn thumb_file(&self, id: &str, entry: &HistoryEntry) -> Option<(String, PathBuf)> {
        let file = format!("thumb-{id}-{:x}.png", entry.identity.modified.0);
        let path = self.frames.as_ref()?.join(&file);
        Some((file, path))
    }

    /// Makes one missing thumbnail, newest first; `false` when none is left.
    /// One at a time: a screenshot of a large display decodes to tens of MiB.
    pub fn thumbnail_step(&mut self) -> bool {
        let next = self.order.iter().take(THUMB_LIMIT).find_map(|id| {
            let entry = self.items.get(id)?;
            let (file, path) = self.thumb_file(id, entry)?;
            (!path.exists() && !self.unreadable.contains(&file))
                .then(|| (file, path, entry.path.clone()))
        });
        let Some((file, path, source)) = next else {
            return false;
        };
        let made = load_raster(&source)
            .and_then(|raster| raster.covering(THUMB_SIZE.0, THUMB_SIZE.1))
            .and_then(|raster| write_private(&path, &raster.encode_png()?));
        if made.is_err() {
            self.unreadable.insert(file);
        }
        true
    }

    /// Actions that need more than an item ID; the rest go to [`Self::execute`].
    pub fn execute_with(
        &mut self,
        action: &str,
        params: &Params,
        stop_fd: i32,
    ) -> Result<Option<CaptureResult>> {
        match action {
            "freeze" => self.freeze(params.output.as_deref(), stop_fd),
            "capture_frame" => {
                let (Some(region), Some(logical)) = (params.region, params.logical) else {
                    anyhow::bail!("Missing frame region");
                };
                let frozen = self.frozen.as_ref().context("No frozen frame")?;
                let (x, y, width, height) =
                    pixel_rect(region, logical, (frozen.width, frozen.height))
                        .context("Empty frame region")?;
                let bytes = frozen.crop(x, y, width, height)?.encode_png()?;
                private_dir(&self.paths.cache)?;
                let (temp, final_path) = unused_paths(&self.paths.cache, &timestamp(), "")?;
                fs::write(&temp.0, bytes)?;
                fs::hard_link(&temp.0, &final_path)
                    .context("Store screenshot without replacing an existing file")?;
                self.deliver(&final_path, params.clipboard_only, stop_fd)
            }
            "capture_geometry" => {
                let geometry = params.geometry.as_deref().context("Missing geometry")?;
                parse_region(geometry)?;
                let result = self.capture(Some(geometry.to_owned()), stop_fd)?;
                let Some(path) = result
                    .as_ref()
                    .and_then(|r| r.item.as_ref())
                    .map(|item| PathBuf::from(&item.path))
                else {
                    return Ok(result);
                };
                self.open_capture(&path, params.clipboard_only)?;
                Ok(result)
            }
            _ => self.execute(action, params.item_id.as_deref(), stop_fd),
        }
    }

    fn deliver(
        &mut self,
        path: &Path,
        clipboard_only: bool,
        stop_fd: i32,
    ) -> Result<Option<CaptureResult>> {
        let Some(copied) = self.runner.input_file(
            OsStr::new("wl-copy"),
            &["--type".into(), "image/png".into()],
            path,
            stop_fd,
            CAPTURE_TIMEOUT,
        )?
        else {
            return Ok(None);
        };
        self.open_capture(path, clipboard_only)?;
        let message =
            (!copied.status.success()).then_some("Screenshot saved, but clipboard copy failed");
        Ok(Some(result("captured", self.item_for(path), None, message)))
    }

    /// What follows an area capture: a notification, or the annotation editor.
    fn open_capture(&mut self, path: &Path, clipboard_only: bool) -> Result<()> {
        if clipboard_only {
            let args: Vec<OsString> = vec![
                "-a".into(),
                self.app_name.clone().into(),
                "-i".into(),
                path.into(),
                "Screenshot taken".into(),
                "Screenshot copied to clipboard".into(),
            ];
            self.runner.spawn(OsStr::new("notify-send"), &args)
        } else {
            self.runner
                .spawn(OsStr::new("satty"), &["-f".into(), path.into()])
        }
    }

    fn freeze(&mut self, output: Option<&str>, stop_fd: i32) -> Result<Option<CaptureResult>> {
        let directory = self.frames.clone().context("No frame directory")?;
        let output = output.context("Missing output")?;
        ensure!(
            !output.is_empty()
                && output.len() <= 64
                && output.chars().all(|c| c.is_ascii_graphic()),
            "Invalid output name"
        );
        clear_frames(&directory);
        self.freezes += 1;
        let stem = format!("frame-{:x}-{:x}", std::process::id(), self.freezes);
        let full = TempFile(directory.join(format!(".{stem}.part")));
        let captured = self.runner.output(
            OsStr::new("grim"),
            &[
                "-l".into(),
                "1".into(),
                "-o".into(),
                output.into(),
                full.0.as_os_str().to_owned(),
            ],
            stop_fd,
            CAPTURE_TIMEOUT,
        )?;
        let Some(captured) = captured else {
            return Ok(None);
        };
        if !captured.status.success() {
            return Ok(Some(result(
                "failed",
                None,
                None,
                Some("Screen capture failed"),
            )));
        }
        let raster = load_raster(&full.0)?;
        let (width, height, plan) = tile_plan(raster.width, raster.height);
        let shown = raster.downscale(width, height)?;
        let mut tiles = Vec::new();
        for (index, (x, y, w, h)) in plan.into_iter().enumerate() {
            let file = format!("{stem}-{index}.png");
            write_private(
                &directory.join(&file),
                &shown.crop(x, y, w, h)?.encode_png()?,
            )?;
            tiles.push(Tile {
                asset: asset_name(&file),
                x,
                y,
                width: w,
                height: h,
            });
        }
        self.frozen = Some(raster);
        let mut frozen = result("frozen", None, None, None);
        frozen.frame = Some(Frame {
            width,
            height,
            tiles,
        });
        Ok(Some(frozen))
    }

    fn view_item(&mut self, item_id: Option<&str>) -> Result<Option<CaptureResult>> {
        let source = self.item_path(item_id)?;
        let directory = self.frames.clone().context("No frame directory")?;
        let id = item_id.context("Missing screenshot ID")?;
        let file = format!("view-{id}.png");
        let view = load_raster(&source)?.fitted(VIEW_SIZE.0, VIEW_SIZE.1)?;
        write_private(&directory.join(&file), &view.encode_png()?)?;
        let mut shown = result("viewed", None, None, None);
        shown.item_id = Some(id.to_owned());
        shown.view = Some(Asset {
            asset: asset_name(&file),
            width: view.width,
            height: view.height,
        });
        Ok(Some(shown))
    }

    fn toggle_polish(&mut self) -> Result<Option<CaptureResult>> {
        let path = self.polish_state.clone().context("No polish switch")?;
        let enabled = !read_polish(&path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, format!("{{\"enabled\":{enabled}}}"))?;
        Ok(Some(result(
            "polish",
            None,
            None,
            Some(if enabled {
                "Copied annotations get rounded corners and a shadow"
            } else {
                "Copied annotations stay plain"
            }),
        )))
    }

    fn recording_path(&self, item_id: Option<&str>) -> Result<PathBuf> {
        let path = self
            .recordings
            .get(item_id.context("Missing recording ID")?)
            .context("Recordings changed; refresh before acting")?;
        ensure!(
            fs::symlink_metadata(path)?.file_type().is_file(),
            "Recording is not a regular file"
        );
        Ok(path.clone())
    }

    fn open_path(&mut self, path: &Path, status: &str) -> Result<Option<CaptureResult>> {
        self.runner
            .spawn(OsStr::new("xdg-open"), &[path.as_os_str().to_owned()])?;
        Ok(Some(result(status, None, None, None)))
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
            "preview" => self.view_item(item_id),
            "edit_image" => {
                let path = self.item_path(item_id)?;
                self.open_capture(&path, false)?;
                Ok(Some(result("editing", None, None, None)))
            }
            "copy_path" => {
                let path = self.item_path(item_id)?;
                let Some(output) = self.runner.input_bytes(
                    OsStr::new("wl-copy"),
                    &[],
                    path.to_string_lossy().as_bytes(),
                    stop_fd,
                    CAPTURE_TIMEOUT,
                )?
                else {
                    return Ok(None);
                };
                Ok(Some(if output.status.success() {
                    result("path_copied", None, None, None)
                } else {
                    result("failed", None, None, Some("Clipboard copy failed"))
                }))
            }
            // The directory, so a file manager browses it rather than opening the file.
            "reveal" => {
                let path = self.item_path(item_id)?;
                let parent = path.parent().context("Screenshot has no directory")?;
                self.open_path(parent, "revealed")
            }
            "toggle_polish" => self.toggle_polish(),
            "play_recording" => {
                let path = self.recording_path(item_id)?;
                self.open_path(&path, "playing")
            }
            "open_recordings" => {
                let path = self
                    .recordings_dir
                    .clone()
                    .context("No recordings directory")?;
                self.open_path(&path, "revealed")
            }
            "delete_recording" => {
                let path = self.recording_path(item_id)?;
                fs::remove_file(path)?;
                Ok(Some(result(
                    "deleted",
                    None,
                    None,
                    Some("Recording deleted"),
                )))
            }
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
        match move_into(&self.paths.saved, &source) {
            Ok(destination) => {
                let body = format!("Kept in {}", shorten_home(&self.paths.saved));
                self.notify(&destination, "Saved", &body);
                Ok(Some(result(
                    "saved",
                    self.item_for(&destination),
                    None,
                    None,
                )))
            }
            Err(error) => {
                self.notify(
                    &source,
                    "Could not save screenshot",
                    "Check that the source exists and the destination is writable.",
                );
                Err(error)
            }
        }
    }

    /// A missing notification daemon never fails the action it reports.
    fn notify(&mut self, icon: &Path, summary: &str, body: &str) {
        let args: Vec<OsString> = vec![
            "-a".into(),
            self.app_name.clone().into(),
            "-i".into(),
            icon.into(),
            summary.into(),
            body.into(),
        ];
        let _ = self.runner.spawn(OsStr::new("notify-send"), &args);
    }

    fn delete_item(&mut self, item_id: Option<&str>) -> Result<Option<CaptureResult>> {
        let path = self.item_path(item_id)?;
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.file_type().is_file(),
            "Screenshot is not a regular file"
        );
        fs::remove_file(&path)?;
        if let (Some(id), Some(directory)) = (item_id, &self.frames) {
            remove_if_exists(&directory.join(format!("view-{id}.png")));
            if let Some((_, thumb)) = self.items.get(id).and_then(|e| self.thumb_file(id, e)) {
                remove_if_exists(&thumb);
            }
        }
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
        item_id: None,
        frame: None,
        view: None,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn read_polish(path: &Path) -> bool {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|value| value["enabled"] == true)
}

fn load_raster(path: &Path) -> Result<Raster> {
    validate_png(path, None)?;
    Raster::decode_png(BufReader::new(File::open(path)?))
}

/// Writes through a temporary name so a reader never sees half a file.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = TempFile(path.with_extension("part"));
    remove_if_exists(&temp.0);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp.0)?
        .write_all(bytes)?;
    fs::rename(&temp.0, path)?;
    Ok(())
}

/// Removes the pieces of earlier frozen frames.
pub fn clear_frames(directory: &Path) {
    let Ok(read) = fs::read_dir(directory) else {
        return;
    };
    for entry in read.take(MAX_HISTORY_SCAN).filter_map(Result::ok) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("frame-") || name.starts_with("view-") {
            remove_if_exists(&entry.path());
        }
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
    // Names are timestamps, so this interleaves both directories newest first.
    entries.sort_by(|a, b| {
        let stem = |entry: &HistoryEntry| entry.path.file_stem().map(OsStr::to_os_string);
        stem(b).cmp(&stem(a))
    });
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
fn move_into(directory: &Path, source: &Path) -> Result<PathBuf> {
    fs::create_dir_all(directory)?;
    validate_png(source, None)?;
    let name = source.file_name().context("Screenshot has no filename")?;
    let destination = unique_destination(directory, name, ".png")?;
    let temp = destination.with_extension("png.part");
    let mut from = File::open(source)?;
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
    fs::remove_file(source)?;
    Ok(destination)
}
fn shorten_home(path: &Path) -> String {
    std::env::var_os("HOME")
        .and_then(|home| path.strip_prefix(home).ok())
        .map_or_else(
            || path.display().to_string(),
            |rest| format!("~/{}", rest.display()),
        )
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
