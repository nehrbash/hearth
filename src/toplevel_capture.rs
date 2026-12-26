//! Still previews of toplevels and outputs through `ext-image-copy-capture-v1`,
//! and the small raster operations screenshots share with them.

use crate::capture::frame_root;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::fs::{FileExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop, event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::{self, WlCallback},
        wl_output::{self, WlOutput},
        wl_registry::{self, WlRegistry},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
        ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
        ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
        ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
    },
};

const MAX_SIDE: u32 = 16384;
const MAX_PIXELS: u64 = 64_000_000;
const MAX_TOPLEVELS: usize = 256;
const MAX_OUTPUTS: usize = 16;
const MAX_INPUT: usize = 16 * 1024;
const MAX_WINDOWS_PER_REQUEST: usize = 32;
const MAX_PNG_BYTES: usize = 90_000;
/// A hidden window may never produce a frame.
const FRAME_TIMEOUT: Duration = Duration::from_millis(700);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raster {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Raster {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self> {
        ensure!(
            (1..=MAX_SIDE).contains(&width)
                && (1..=MAX_SIDE).contains(&height)
                && u64::from(width) * u64::from(height) <= MAX_PIXELS
                && rgba.len() == width as usize * height as usize * 4,
            "Invalid raster"
        );
        Ok(Self {
            width,
            height,
            rgba,
        })
    }

    fn pixel(&self, x: u32, y: u32) -> &[u8] {
        let at = (y as usize * self.width as usize + x as usize) * 4;
        &self.rgba[at..at + 4]
    }

    pub fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> Result<Self> {
        ensure!(
            width > 0
                && height > 0
                && x.checked_add(width).is_some_and(|r| r <= self.width)
                && y.checked_add(height).is_some_and(|b| b <= self.height),
            "Crop outside the image"
        );
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for row in y..y + height {
            let start = (row as usize * self.width as usize + x as usize) * 4;
            rgba.extend_from_slice(&self.rgba[start..start + width as usize * 4]);
        }
        Self::new(width, height, rgba)
    }

    /// Area average; asking for a size no smaller than the source returns a copy.
    pub fn downscale(&self, width: u32, height: u32) -> Result<Self> {
        let (width, height) = (width.min(self.width).max(1), height.min(self.height).max(1));
        if (width, height) == (self.width, self.height) {
            return Ok(self.clone());
        }
        let span = |index: u32, out: u32, source: u32| {
            let start = u64::from(index) * u64::from(source) / u64::from(out);
            let end = u64::from(index + 1) * u64::from(source) / u64::from(out);
            (start as u32, (end as u32).max(start as u32 + 1))
        };
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for row in 0..height {
            let (top, bottom) = span(row, height, self.height);
            for column in 0..width {
                let (left, right) = span(column, width, self.width);
                let mut sum = [0u64; 4];
                for y in top..bottom {
                    for x in left..right {
                        for (total, channel) in sum.iter_mut().zip(self.pixel(x, y)) {
                            *total += u64::from(*channel);
                        }
                    }
                }
                let count = u64::from(bottom - top) * u64::from(right - left);
                rgba.extend(sum.map(|total| (total / count) as u8));
            }
        }
        Self::new(width, height, rgba)
    }

    /// Scales to fit inside the box, keeping the aspect ratio.
    pub fn fitted(&self, max_width: u32, max_height: u32) -> Result<Self> {
        let (width, height) = fit(self.width, self.height, max_width, max_height);
        self.downscale(width, height)
    }

    /// Fills the box, trimming whatever overhangs it equally from both sides.
    pub fn covering(&self, width: u32, height: u32) -> Result<Self> {
        ensure!(width > 0 && height > 0, "Empty thumbnail box");
        let wide = u64::from(self.width) * u64::from(height);
        let tall = u64::from(self.height) * u64::from(width);
        let (cw, ch) = if wide > tall {
            (((tall / u64::from(height)) as u32).max(1), self.height)
        } else {
            (self.width, ((wide / u64::from(width)) as u32).max(1))
        };
        self.crop((self.width - cw) / 2, (self.height - ch) / 2, cw, ch)?
            .downscale(width, height)
    }

    /// Turns clockwise by `quarters` quarter turns.
    pub fn rotated(&self, quarters: u32) -> Result<Self> {
        let quarters = quarters % 4;
        if quarters == 0 {
            return Ok(self.clone());
        }
        let (width, height) = if quarters == 2 {
            (self.width, self.height)
        } else {
            (self.height, self.width)
        };
        let mut rgba = Vec::with_capacity(self.rgba.len());
        for y in 0..height {
            for x in 0..width {
                let (sx, sy) = match quarters {
                    1 => (y, self.height - 1 - x),
                    2 => (self.width - 1 - x, self.height - 1 - y),
                    _ => (self.width - 1 - y, x),
                };
                rgba.extend_from_slice(self.pixel(sx, sy));
            }
        }
        Self::new(width, height, rgba)
    }

    pub fn encode_png(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, self.width, self.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&self.rgba)?;
        }
        Ok(bytes)
    }

    pub fn decode_png(reader: impl io::BufRead + io::Seek) -> Result<Self> {
        let mut decoder = png::Decoder::new(reader);
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info()?;
        let info = reader.info();
        ensure!(
            u64::from(info.width) * u64::from(info.height) <= MAX_PIXELS,
            "Image exceeds limits"
        );
        let mut pixels = vec![0; reader.output_buffer_size().context("Invalid PNG size")?];
        let frame = reader.next_frame(&mut pixels)?;
        let pixels = &pixels[..frame.buffer_size()];
        let rgba = match frame.color_type {
            png::ColorType::Rgba => pixels.to_vec(),
            png::ColorType::Rgb => pixels
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect(),
            png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [g, g, g, 255]).collect(),
            png::ColorType::GrayscaleAlpha => pixels
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[0], p[0], p[1]])
                .collect(),
            png::ColorType::Indexed => bail!("Unexpanded palette"),
        };
        Self::new(frame.width, frame.height, rgba)
    }

    /// The largest rendition inside the box whose PNG is at most `max_bytes`.
    pub fn png_within(
        &self,
        max_width: u32,
        max_height: u32,
        max_bytes: usize,
    ) -> Result<(u32, u32, Vec<u8>)> {
        let (mut width, mut height) = fit(self.width, self.height, max_width, max_height);
        for _ in 0..8 {
            let scaled = self.downscale(width, height)?;
            let bytes = scaled.encode_png()?;
            if bytes.len() <= max_bytes {
                return Ok((scaled.width, scaled.height, bytes));
            }
            width = (width * 3 / 4).max(1);
            height = (height * 3 / 4).max(1);
        }
        bail!("Preview does not fit its byte budget")
    }
}

/// The size of a `width`×`height` image scaled down into the box.
pub fn fit(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let (w, h) = (u64::from(width.max(1)), u64::from(height.max(1)));
    let (mw, mh) = (u64::from(max_width.max(1)), u64::from(max_height.max(1)));
    if w <= mw && h <= mh {
        return (w as u32, h as u32);
    }
    if w * mh >= h * mw {
        (mw as u32, ((h * mw / w) as u32).max(1))
    } else {
        (((w * mh / h) as u32).max(1), mh as u32)
    }
}

pub fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = chunk
            .iter()
            .chain([0, 0].iter())
            .take(3)
            .fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
        for position in 0..4 {
            if position <= chunk.len() {
                out.push(TABLE[(group >> (18 - 6 * position) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Byte order of the shm formats we accept; `None` for the rest.
fn swaps_red_blue(format: wl_shm::Format) -> Option<bool> {
    match format {
        wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => Some(true),
        wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => Some(false),
        _ => None,
    }
}

fn to_rgba(pixels: &mut [u8], swap: bool) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        if swap {
            pixel.swap(0, 2);
        }
        // Window buffers carry their own alpha, which would fade the preview.
        pixel[3] = 255;
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewRequest {
    #[serde(rename = "type")]
    kind: String,
    request_id: String,
    #[serde(default)]
    windows: Vec<String>,
    #[serde(default)]
    outputs: Vec<String>,
    width: u32,
    height: u32,
    max_bytes: usize,
    /// Answer with files under the frame root instead of inline PNG.
    #[serde(default)]
    assets: bool,
}

impl PreviewRequest {
    pub fn parse(line: &[u8]) -> Result<Self> {
        ensure!(line.len() <= MAX_INPUT, "Preview request exceeds 16 KiB");
        let request: Self = serde_json::from_slice(line).context("Invalid preview request")?;
        let token = |text: &String| {
            !text.is_empty() && text.len() <= 128 && !text.chars().any(char::is_control)
        };
        ensure!(
            request.kind == "capture" && token(&request.request_id),
            "Invalid preview request"
        );
        ensure!(
            request.windows.len() <= MAX_WINDOWS_PER_REQUEST
                && request.outputs.len() <= MAX_OUTPUTS
                && request.windows.iter().chain(&request.outputs).all(token),
            "Too many preview sources"
        );
        ensure!(
            (16..=1024).contains(&request.width)
                && (16..=1024).contains(&request.height)
                && (2048..=MAX_PNG_BYTES).contains(&request.max_bytes),
            "Preview size out of range"
        );
        Ok(request)
    }
}

#[derive(Default)]
struct Session {
    serial: u64,
    size: Option<(u32, u32)>,
    formats: Vec<wl_shm::Format>,
    done: bool,
    stopped: bool,
    ready: bool,
    failed: bool,
    quarters: u32,
}

struct Toplevel {
    handle: ExtForeignToplevelHandleV1,
    identifier: Option<String>,
}

#[derive(Default)]
struct State {
    toplevels: Vec<Toplevel>,
    outputs: Vec<(WlOutput, Option<String>)>,
    session: Session,
    synced: bool,
}

struct Client {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    shm: WlShm,
    capture: ExtImageCopyCaptureManagerV1,
    window_sources: ExtForeignToplevelImageCaptureSourceManagerV1,
    output_sources: ExtOutputImageCaptureSourceManagerV1,
    _list: ExtForeignToplevelListV1,
}

fn pump(
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    done: impl Fn(&State) -> bool,
) -> Result<bool> {
    loop {
        queue.dispatch_pending(state)?;
        if done(state) {
            return Ok(true);
        }
        queue.flush()?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        let mut fd = libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `fd` is one valid pollfd for the duration of the call.
        let ready = unsafe { libc::poll(&mut fd, 1, remaining.as_millis().clamp(1, 100) as i32) };
        if ready > 0 {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn memory_file(size: usize) -> Result<File> {
    // SAFETY: the name is a NUL-terminated literal.
    let fd = unsafe { libc::memfd_create(c"hearth-preview".as_ptr(), libc::MFD_CLOEXEC) };
    ensure!(fd >= 0, "memfd_create: {}", io::Error::last_os_error());
    // SAFETY: `fd` was just returned to us and has no other owner.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.set_len(size as u64)?;
    Ok(file)
}

fn bind<I>(globals: &GlobalList, queue: &QueueHandle<State>) -> Result<I>
where
    I: wayland_client::Proxy + 'static,
    State: Dispatch<I, ()>,
{
    globals
        .bind::<I, State, ()>(queue, 1..=1, ())
        .with_context(|| format!("Compositor lacks {}", I::interface().name))
}

impl Client {
    fn connect() -> Result<Self> {
        let connection = Connection::connect_to_env().context("No Wayland display")?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
        let handle = queue.handle();
        let shm = bind::<WlShm>(&globals, &handle)?;
        let capture = bind::<ExtImageCopyCaptureManagerV1>(&globals, &handle)?;
        let window_sources =
            bind::<ExtForeignToplevelImageCaptureSourceManagerV1>(&globals, &handle)?;
        let output_sources = bind::<ExtOutputImageCaptureSourceManagerV1>(&globals, &handle)?;
        let list = bind::<ExtForeignToplevelListV1>(&globals, &handle)?;
        let mut state = State::default();
        for global in globals.contents().clone_list() {
            // Output names arrive from version 4.
            if global.interface == "wl_output"
                && global.version >= 4
                && state.outputs.len() < MAX_OUTPUTS
            {
                let index = state.outputs.len();
                let output: WlOutput = globals.registry().bind(global.name, 4, &handle, index);
                state.outputs.push((output, None));
            }
        }
        connection.display().sync(&handle, ());
        ensure!(
            pump(
                &mut queue,
                &mut state,
                Instant::now() + Duration::from_secs(3),
                |state| state.synced
            )?,
            "Compositor did not answer"
        );
        Ok(Self {
            connection,
            queue,
            state,
            shm,
            capture,
            window_sources,
            output_sources,
            _list: list,
        })
    }

    /// Takes in toplevels opened and closed since the last request.
    fn refresh(&mut self) -> Result<()> {
        self.state.synced = false;
        self.connection.display().sync(&self.queue.handle(), ());
        pump(
            &mut self.queue,
            &mut self.state,
            Instant::now() + Duration::from_secs(1),
            |state| state.synced,
        )?;
        Ok(())
    }

    fn window(&mut self, identifier: &str) -> Result<Raster> {
        let handle = self
            .state
            .toplevels
            .iter()
            .find(|t| t.identifier.as_deref() == Some(identifier))
            .map(|t| t.handle.clone())
            .context("No such window")?;
        let source = self
            .window_sources
            .create_source(&handle, &self.queue.handle(), ());
        let result = self.grab(&source);
        source.destroy();
        result
    }

    fn output(&mut self, name: &str) -> Result<Raster> {
        let output = self
            .state
            .outputs
            .iter()
            .find(|(_, n)| n.as_deref() == Some(name))
            .map(|(output, _)| output.clone())
            .context("No such output")?;
        let source = self
            .output_sources
            .create_source(&output, &self.queue.handle(), ());
        let result = self.grab(&source);
        source.destroy();
        result
    }

    fn grab(&mut self, source: &ExtImageCaptureSourceV1) -> Result<Raster> {
        let serial = self.state.session.serial + 1;
        self.state.session = Session {
            serial,
            ..Session::default()
        };
        let handle = self.queue.handle();
        let session = self
            .capture
            .create_session(source, Options::empty(), &handle, serial);
        let result = self.grab_in(&session, serial);
        session.destroy();
        result
    }

    fn grab_in(&mut self, session: &ExtImageCopyCaptureSessionV1, serial: u64) -> Result<Raster> {
        let deadline = Instant::now() + FRAME_TIMEOUT;
        ensure!(
            pump(&mut self.queue, &mut self.state, deadline, |s| s
                .session
                .done
                || s.session.stopped)?
                && !self.state.session.stopped,
            "Capture session was refused"
        );
        let (width, height) = self.state.session.size.context("No buffer size")?;
        ensure!(
            (1..=MAX_SIDE).contains(&width)
                && (1..=MAX_SIDE).contains(&height)
                && u64::from(width) * u64::from(height) <= MAX_PIXELS / 2,
            "Capture exceeds limits"
        );
        let (format, swap) = self
            .state
            .session
            .formats
            .iter()
            .find_map(|&f| swaps_red_blue(f).map(|swap| (f, swap)))
            .context("No supported shm format")?;
        let stride = width as usize * 4;
        let size = stride * height as usize;
        let file = memory_file(size)?;
        let handle = self.queue.handle();
        let pool = self.shm.create_pool(file.as_fd(), size as i32, &handle, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            &handle,
            (),
        );
        let frame = session.create_frame(&handle, serial);
        frame.attach_buffer(&buffer);
        frame.damage_buffer(0, 0, width as i32, height as i32);
        frame.capture();
        let done = pump(&mut self.queue, &mut self.state, deadline, |s| {
            s.session.ready || s.session.failed
        });
        frame.destroy();
        buffer.destroy();
        pool.destroy();
        ensure!(done? && self.state.session.ready, "No frame arrived");
        let mut pixels = vec![0; size];
        file.read_exact_at(&mut pixels, 0)?;
        to_rgba(&mut pixels, swap);
        Raster::new(width, height, pixels)?.rotated(self.state.session.quarters)
    }
}

struct Published {
    hash: u64,
    /// Which of the source's two files was written last.
    second: bool,
}

/// Preview files named to the renderer. Each source alternates between two
/// names, so the renderer's cache holds two entries per source.
struct Files {
    directory: PathBuf,
    published: HashMap<(String, String), Published>,
}

/// Removes the preview files whose writer's process ID satisfies `stale`.
fn remove_previews(directory: &Path, stale: impl Fn(u32) -> bool) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let writer: Option<u32> = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("preview-"))
            .and_then(|name| name.split_once('-'))
            .and_then(|(pid, _)| pid.parse().ok());
        if writer.is_some_and(&stale) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn preview_name(kind: &str, id: &str, second: bool) -> String {
    let id: String = id
        .chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let turn = if second { 'b' } else { 'a' };
    format!("preview-{}-{kind}-{id}-{turn}.png", std::process::id())
}

impl Files {
    /// `None` when the source looks as it did last time, else the new file's
    /// asset name.
    fn publish(&mut self, kind: &str, id: &str, image: &Raster) -> Result<Option<String>> {
        let mut hasher = DefaultHasher::new();
        (image.width, image.height, &image.rgba).hash(&mut hasher);
        let hash = hasher.finish();
        let key = (kind.to_owned(), id.to_owned());
        let previous = self.published.get(&key);
        if previous.is_some_and(|previous| previous.hash == hash) {
            return Ok(None);
        }
        let second = previous.is_some_and(|previous| !previous.second);
        let name = preview_name(kind, id, second);
        let temporary = self.directory.join(format!("{name}.tmp"));
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?
            .write_all(&image.encode_png()?)?;
        std::fs::rename(&temporary, self.directory.join(&name))?;
        self.published.insert(key, Published { hash, second });
        Ok(Some(format!("hearth-frames:{name}")))
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let own = std::process::id();
        remove_previews(&self.directory, |pid| pid == own);
    }
}

/// The preview directory, swept of what dead workers left. The panel host ends
/// its workers with SIGTERM, which would otherwise leave window contents behind.
fn preview_files() -> Result<Option<Files>> {
    let Some(directory) = frame_root() else {
        return Ok(None);
    };
    remove_previews(&directory, |pid| {
        !Path::new(&format!("/proc/{pid}")).exists()
    });
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
    ])?;
    let own_directory = directory.clone();
    std::thread::spawn(move || {
        if signals.forever().next().is_some() {
            let own = std::process::id();
            remove_previews(&own_directory, |pid| pid == own);
            std::process::exit(0);
        }
    });
    Ok(Some(Files {
        directory,
        published: HashMap::new(),
    }))
}

fn preview(
    client: &mut Client,
    files: Option<&mut Files>,
    request: &PreviewRequest,
    kind: &str,
    id: &str,
    emit: &mut impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    let raster = if kind == "window" {
        client.window(id)
    } else {
        client.output(id)
    };
    let body = raster.and_then(|raster| {
        match files.filter(|_| request.assets) {
        Some(files) => {
            let image = raster.fitted(request.width, request.height)?;
            Ok(match files.publish(kind, id, &image)? {
                Some(asset) => {
                    json!({"width": image.width, "height": image.height, "asset": asset})
                }
                None => json!({"unchanged": true}),
            })
        }
        None => raster
            .png_within(request.width, request.height, request.max_bytes)
            .map(|(width, height, bytes)| {
                json!({"width": width, "height": height, "png": base64(&bytes)})
            }),
    }
    });
    let mut reply = body.unwrap_or_else(|error| json!({"error": error.to_string()}));
    reply["type"] = "preview".into();
    reply["request_id"] = request.request_id.as_str().into();
    reply["kind"] = kind.into();
    reply["id"] = id.into();
    emit(reply)
}

enum Input {
    Line(Vec<u8>),
    Closed,
}

fn next_line(pending: &mut Vec<u8>) -> Result<Input> {
    loop {
        if let Some(end) = pending.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = pending.drain(..=end).collect();
            line.pop();
            return Ok(Input::Line(line));
        }
        ensure!(pending.len() <= MAX_INPUT, "Preview request exceeds 16 KiB");
        let mut bytes = [0; 4096];
        // SAFETY: the buffer is valid for its whole length.
        let count = unsafe { libc::read(0, bytes.as_mut_ptr().cast(), bytes.len()) };
        match count {
            0 => return Ok(Input::Closed),
            n if n > 0 => pending.extend_from_slice(&bytes[..n as usize]),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::WouldBlock {
                    let mut fd = libc::pollfd {
                        fd: 0,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: one valid pollfd.
                    unsafe { libc::poll(&mut fd, 1, -1) };
                } else if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error.into());
                }
            }
        }
    }
}

/// Answers JSON preview requests on stdin until it closes. Each source yields
/// one `preview` line, and each request ends with `done`.
pub fn run_previews() -> Result<()> {
    let mut stdout = io::stdout().lock();
    let mut emit = |value: Value| -> Result<()> {
        serde_json::to_writer(&mut stdout, &value)?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
        Ok(())
    };
    let mut client = Client::connect()?;
    let mut files = preview_files()?;
    let mut pending = Vec::new();
    loop {
        let Input::Line(line) = next_line(&mut pending)? else {
            return Ok(());
        };
        let request = PreviewRequest::parse(&line)?;
        client.refresh()?;
        for name in &request.outputs {
            preview(
                &mut client,
                files.as_mut(),
                &request,
                "output",
                name,
                &mut emit,
            )?;
        }
        for identifier in &request.windows {
            preview(
                &mut client,
                files.as_mut(),
                &request,
                "window",
                identifier,
                &mut emit,
            )?;
        }
        emit(json!({"type": "done", "request_id": request.request_id}))?;
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.synced = true;
        }
    }
}

impl Dispatch<WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        &index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(output) = state.outputs.get_mut(index)
        {
            output.1 = Some(name);
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            if state.toplevels.len() < MAX_TOPLEVELS {
                state.toplevels.push(Toplevel {
                    handle: toplevel,
                    identifier: None,
                });
            } else {
                toplevel.destroy();
            }
        }
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                if let Some(t) = state.toplevels.iter_mut().find(|t| &t.handle == handle) {
                    t.identifier = Some(identifier);
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                state.toplevels.retain(|t| &t.handle != handle);
                handle.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, u64> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        &serial: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if serial != state.session.serial {
            return;
        }
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                state.session.size = Some((width, height));
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat {
                format: WEnum::Value(format),
            } if state.session.formats.len() < 64 => state.session.formats.push(format),
            ext_image_copy_capture_session_v1::Event::Done => state.session.done = true,
            ext_image_copy_capture_session_v1::Event::Stopped => state.session.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, u64> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        &serial: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if serial != state.session.serial {
            return;
        }
        match event {
            ext_image_copy_capture_frame_v1::Event::Transform {
                transform: WEnum::Value(transform),
            } => {
                // Undoing the buffer transform, so clockwise by its counter-turn.
                state.session.quarters = match transform {
                    wl_output::Transform::_90 => 1,
                    wl_output::Transform::_180 => 2,
                    wl_output::Transform::_270 => 3,
                    _ => 0,
                };
            }
            ext_image_copy_capture_frame_v1::Event::Ready => state.session.ready = true,
            ext_image_copy_capture_frame_v1::Event::Failed { .. } => state.session.failed = true,
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ExtImageCaptureSourceV1);
delegate_noop!(State: ExtImageCopyCaptureManagerV1);
delegate_noop!(State: ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, pixel: [u8; 4]) -> Raster {
        Raster {
            width,
            height,
            rgba: pixel.repeat((width * height) as usize),
        }
    }

    #[test]
    fn fitting_keeps_the_aspect_ratio_and_never_enlarges() {
        assert_eq!(fit(7680, 2160, 300, 170), (300, 84));
        assert_eq!(fit(100, 1000, 300, 170), (17, 170));
        assert_eq!(fit(40, 30, 300, 170), (40, 30));
    }

    #[test]
    fn downscaling_averages_each_cell() -> Result<()> {
        let raster = Raster::new(2, 1, vec![0, 0, 0, 255, 200, 100, 50, 255])?;
        assert_eq!(raster.downscale(1, 1)?.rgba, [100, 50, 25, 255]);
        Ok(())
    }

    #[test]
    fn covering_trims_the_overhang_from_the_middle() -> Result<()> {
        let mut raster = solid(4, 1, [0, 0, 0, 255]);
        raster.rgba[4..12].copy_from_slice(&[9, 9, 9, 255, 9, 9, 9, 255]);
        assert_eq!(raster.covering(2, 1)?.rgba, [9, 9, 9, 255, 9, 9, 9, 255]);
        Ok(())
    }

    #[test]
    fn quarter_turns_move_the_left_pixel_to_the_top() -> Result<()> {
        let raster = Raster::new(2, 1, vec![1, 1, 1, 255, 2, 2, 2, 255])?;
        let turned = raster.rotated(1)?;
        assert_eq!((turned.width, turned.height), (1, 2));
        assert_eq!(turned.rgba[0], 1);
        assert_eq!(raster.rotated(3)?.rgba[0], 2);
        assert_eq!(raster.rotated(2)?.rgba[0], 2);
        Ok(())
    }

    #[test]
    fn png_round_trips_and_respects_its_budget() -> Result<()> {
        let raster = solid(64, 32, [3, 5, 7, 255]);
        let bytes = raster.encode_png()?;
        assert_eq!(Raster::decode_png(io::Cursor::new(&bytes))?, raster);
        let (width, height, small) = raster.png_within(32, 32, 4096)?;
        assert_eq!((width, height), (32, 16));
        assert!(small.len() <= 4096);
        assert!(raster.png_within(32, 32, 8).is_err());
        Ok(())
    }

    #[test]
    fn base64_pads_short_groups() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn publishing_alternates_names_and_skips_unchanged_images() -> Result<()> {
        let directory =
            std::env::temp_dir().join(format!("hearth-previews-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        let mut files = Files {
            directory: directory.clone(),
            published: HashMap::new(),
        };
        let (dark, light) = (solid(2, 2, [0, 0, 0, 255]), solid(2, 2, [9, 9, 9, 255]));
        let first = files.publish("window", "a/b", &dark)?.context("first")?;
        assert!(first.starts_with("hearth-frames:preview-") && first.ends_with("-a_b-a.png"));
        assert_eq!(files.publish("window", "a/b", &dark)?, None);
        let second = files.publish("window", "a/b", &light)?.context("second")?;
        assert!(second.ends_with("-b.png"));
        assert_eq!(files.publish("window", "a/b", &dark)?, Some(first));
        drop(files);
        assert_eq!(std::fs::read_dir(&directory)?.count(), 0);
        std::fs::remove_dir_all(&directory)?;
        Ok(())
    }

    #[test]
    fn requests_are_bounded() {
        let good = br#"{"type":"capture","request_id":"a","windows":["18"],"width":300,"height":170,"max_bytes":40000}"#;
        assert!(PreviewRequest::parse(good).is_ok());
        for bad in [
            r#"{"type":"capture","request_id":"a","width":4000,"height":170,"max_bytes":40000}"#,
            r#"{"type":"capture","request_id":"a","width":300,"height":170,"max_bytes":900000}"#,
            r#"{"type":"other","request_id":"a","width":300,"height":170,"max_bytes":40000}"#,
        ] {
            assert!(PreviewRequest::parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}
