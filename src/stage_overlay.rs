use std::{
    collections::{BTreeSet, VecDeque},
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use serde_json::{Value, json};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    data_device_manager::{
        DataDeviceManagerState, WritePipe,
        data_device::{DataDevice, DataDeviceHandler},
        data_offer::{DataOfferHandler, DragOffer},
        data_source::{CopyPasteSource, DataSourceHandler},
    },
    delegate_compositor, delegate_data_device, delegate_keyboard, delegate_layer, delegate_output,
    delegate_pointer, delegate_registry, delegate_seat, delegate_shm, delegate_xdg_shell,
    delegate_xdg_window,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers, RepeatInfo},
        pointer::{
            CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
        },
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        xdg::{
            XdgShell,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{
        wl_callback, wl_data_device, wl_data_device_manager::DndAction, wl_data_source,
        wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface,
    },
};

use crate::{
    animation::Seconds,
    channels::{ChannelListener, ChannelSnapshot},
    clipboard::Clipboard,
    gpu::Gpu,
    image_data,
    interactive::{
        InputEvent, InputRole, InteractiveScene, PointerKind, Validated, validate_nodes_with,
    },
    output_scale::{OutputScaling, ScaleHandler, SurfaceScale, logical_limit, physical},
    render::{self, Renderer},
    resources::{AssetRoots, Waker},
    wayland::Shutdown,
};

mod guests;
mod reserve;
use guests::View;

const MAX_REQUEST: usize = 4096;
const MAX_ERRORS: usize = 32;
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_INLINE_PNG: usize = 512 * 1024;
/// Base64 across the full screenshot and every crop; keeps an inspect reply under `MAX_REPLY`.
const MAX_INLINE_TOTAL: usize = 896 * 1024;
const MAX_REPLY: usize = 1024 * 1024;
/// Exit status `--stage-escape-status` reports when Escape closed the overlay.
pub const ESCAPE_STATUS: i32 = 10;
const NOMINAL_SIZE: (u32, u32) = (1920, 1080);

#[derive(Clone, Debug)]
pub enum Presentation {
    Overlay,
    Window {
        title: String,
        size: (u32, u32),
        min_size: (u32, u32),
    },
}

#[derive(Clone, Debug)]
pub struct StageOptions {
    pub channel_socket: PathBuf,
    pub control_socket: PathBuf,
    pub channel: String,
    pub monitor: Option<String>,
    pub start_visible: bool,
    /// Shows the surface along with the first scene, so it never takes input while empty.
    pub show_with_scene: bool,
    pub exit_on_hide: bool,
    pub presentation: Presentation,
    /// Draws every other channel as a guest panel on this surface.
    pub host: bool,
    /// On the top layer, so that overlays opened earlier still cover it.
    pub under_panels: bool,
    pub assets: Option<std::sync::Arc<crate::resources::AssetRoots>>,
}

fn runtime_directory() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(base).join("hearth"))
}

pub fn default_channel_socket() -> Result<PathBuf> {
    Ok(runtime_directory()?.join("stage.sock"))
}

pub fn default_control_socket() -> Result<PathBuf> {
    Ok(runtime_directory()?.join("stage-control.sock"))
}

/// Creates the private socket directory and clears a socket left by a dead process.
pub fn prepare_socket(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .context("Socket requires a parent directory")?;
    if !parent.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            ensure!(
                metadata.uid() == unsafe { libc::geteuid() },
                "Socket belongs to another user: {}",
                path.display()
            );
            match UnixStream::connect(path) {
                Ok(_) => bail!(
                    "Another hearth stage is already listening on {}",
                    path.display()
                ),
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(path)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(_) => bail!("{} exists and is not a socket", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Show {
        output: Option<String>,
    },
    Hide,
    Suspend,
    Resume {
        token: String,
    },
    Toggle {
        output: Option<String>,
    },
    Status,
    Inspect {
        png: Option<PathBuf>,
        inline: bool,
        crops: Vec<CropRequest>,
    },
}

impl Command {
    pub fn parse(value: &Value) -> Result<Self> {
        let name = value
            .get("command")
            .and_then(Value::as_str)
            .context("Request requires a command string")?;
        let output = match value.get("output") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => {
                ensure!(
                    !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control),
                    "Invalid output name"
                );
                Some(name.clone())
            }
            Some(_) => bail!("output must be a string"),
        };
        match name {
            "resume" => {
                ensure!(output.is_none(), "resume takes no output");
                let token = value
                    .get("token")
                    .and_then(Value::as_str)
                    .context("resume requires a token")?;
                ensure!(
                    token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()),
                    "Invalid suspension token"
                );
                Ok(Self::Resume {
                    token: token.to_owned(),
                })
            }
            "show" => Ok(Self::Show { output }),
            "toggle" => Ok(Self::Toggle { output }),
            "hide" | "suspend" | "status" | "inspect" => {
                ensure!(output.is_none(), "{name} takes no output");
                match name {
                    "hide" => Ok(Self::Hide),
                    "suspend" => Ok(Self::Suspend),
                    "status" => Ok(Self::Status),
                    _ => {
                        let inline = value
                            .get("inline")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let crops = CropRequest::parse_all(value.get("crops"))?;
                        ensure!(inline || crops.is_empty(), "crops require inline");
                        Ok(Self::Inspect {
                            inline,
                            crops,
                            png: match value.get("png") {
                                None | Some(Value::Null) => None,
                                Some(Value::String(path)) => Some(validate_png_path(path)?),
                                Some(_) => bail!("png must be a path string"),
                            },
                        })
                    }
                }
            }
            other => bail!("Unknown command: {other}"),
        }
    }
}

/// One logical rectangle of the rendered frame to return as its own bounded PNG.
#[derive(Clone, Debug, PartialEq)]
pub struct CropRequest {
    pub zone: String,
    pub rect: [f32; 4],
}

pub const MAX_CROPS: usize = 4;

impl CropRequest {
    fn parse_all(value: Option<&Value>) -> Result<Vec<Self>> {
        let Some(value) = value.filter(|v| !v.is_null()) else {
            return Ok(Vec::new());
        };
        let crops = value.as_array().context("crops must be an array")?;
        ensure!(crops.len() <= MAX_CROPS, "at most {MAX_CROPS} crops");
        crops
            .iter()
            .map(|crop| {
                let zone = crop
                    .get("zone")
                    .and_then(Value::as_str)
                    .filter(|z| {
                        (1..=128).contains(&z.len())
                            && z.chars()
                                .all(|c| c.is_ascii_alphanumeric() || "-_.:/".contains(c))
                    })
                    .context("crop zone must be 1..128 letters, digits or -_.:/")?;
                let rect: Vec<f32> = crop
                    .get("rect")
                    .and_then(Value::as_array)
                    .filter(|r| r.len() == 4)
                    .context("crop rect must be [x, y, width, height]")?
                    .iter()
                    .map(|n| n.as_f64().map(|n| n as f32))
                    .collect::<Option<_>>()
                    .context("crop rect must hold numbers")?;
                ensure!(
                    rect.iter()
                        .all(|n| n.is_finite() && (0.0..=16384.0).contains(n))
                        && rect[2] > 0.0
                        && rect[3] > 0.0,
                    "crop rect must be non-negative with positive size, at most 16384"
                );
                Ok(Self {
                    zone: zone.to_owned(),
                    rect: [rect[0], rect[1], rect[2], rect[3]],
                })
            })
            .collect()
    }
}

/// Crops of one rendered frame. `pixels` is the physical-pixel RGBA frame of a
/// `logical` viewport at `scale`; `frame` names the channel state it shows.
pub fn crop_report(
    pixels: &[u8],
    logical: (u32, u32),
    scale: f32,
    crops: &[CropRequest],
    frame: &Value,
) -> Vec<Value> {
    let (width, height) = physical(logical, scale);
    crops
        .iter()
        .map(|crop| {
            let [x, y, w, h] = crop.rect;
            let (x1, y1) = ((x + w).min(logical.0 as f32), (y + h).min(logical.1 as f32));
            if x >= x1 || y >= y1 {
                return json!({"zone":crop.zone,"rect":crop.rect,
                    "error":format!("rect lies outside the {}x{} logical viewport", logical.0, logical.1)});
            }
            let s = scale;
            let physical = [
                (x * s).floor() as u32,
                (y * s).floor() as u32,
                ((x1 * s).ceil() as u32).min(width),
                ((y1 * s).ceil() as u32).min(height),
            ];
            let rect = [physical[0], physical[1], physical[2] - physical[0], physical[3] - physical[1]];
            match image_data::crop_png(pixels, (width, height), rect) {
                Ok(c) => json!({
                    "zone": crop.zone,
                    "png_base64": image_data::base64_encode(&c.png),
                    "bytes": c.png.len(),
                    "width": c.width,
                    "height": c.height,
                    "divisor": c.divisor,
                    "rect": [x, y, x1 - x, y1 - y],
                    "physical_rect": rect,
                    "clipped": x1 < x + w || y1 < y + h,
                    "frame": frame,
                    "source": format!(
                        "offscreen render of the retained scene, cropped to physical {rect:?} at scale {scale} and box-downscaled 1/{}; not a compositor capture",
                        c.divisor
                    ),
                }),
                Err(error) => json!({"zone":crop.zone,"rect":crop.rect,"error":format!("{error:#}")}),
            }
        })
        .collect()
}

/// Screenshot paths come only from the private control socket, never from the stage server.
pub fn validate_png_path(path: &str) -> Result<PathBuf> {
    let path = PathBuf::from(path);
    ensure!(
        path.is_absolute()
            && path.as_os_str().len() <= 4096
            && !path.to_string_lossy().contains('\0')
            && path.extension().is_some_and(|e| e == "png"),
        "png must be an absolute path ending in .png"
    );
    let parent = path.parent().context("png path has no parent")?;
    ensure!(parent.is_dir(), "png parent directory does not exist");
    Ok(path)
}

fn encode_png(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(pixels)?;
    Ok(bytes)
}

fn write_png_private(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<()> {
    let name = path
        .file_name()
        .context("png path has no file name")?
        .to_string_lossy();
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| -> Result<()> {
        let mut encoder = png::Encoder::new(io::BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header()?.write_image_data(pixels)?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Pixels that differ from the top-left pixel; zero means the frame is one flat colour.
pub fn nonblank_pixels(pixels: &[u8]) -> usize {
    let (chunks, _) = pixels.as_chunks::<4>();
    let Some(first) = chunks.first() else {
        return 0;
    };
    chunks.iter().filter(|p| *p != first).count()
}

struct Request {
    command: Command,
    guest: Option<String>,
    reply: mpsc::SyncSender<Value>,
}

#[derive(Default)]
struct Queue {
    requests: VecDeque<Request>,
    closed: bool,
}

/// Private newline-delimited JSON control socket; one request and one reply per connection.
pub struct ControlServer {
    path: PathBuf,
    identity: (u64, u64),
    queue: Arc<Mutex<Queue>>,
    stop: Arc<AtomicBool>,
    wake: UnixStream,
    notifications: UnixStream,
    worker: Option<JoinHandle<()>>,
}

impl ControlServer {
    pub fn bind(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        prepare_socket(&path)?;
        let parent = path
            .parent()
            .context("Socket requires a parent directory")?;
        let metadata = fs::symlink_metadata(parent)?;
        ensure!(
            metadata.is_dir()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0,
            "Control socket parent must be owned by this user with mode 0700"
        );
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        let metadata = fs::symlink_metadata(&path)?;
        let (wake, worker_wake) = UnixStream::pair()?;
        let (notifications, notify) = UnixStream::pair()?;
        for socket in [&wake, &worker_wake, &notifications, &notify] {
            socket.set_nonblocking(true)?;
        }
        let queue = Arc::new(Mutex::new(Queue::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, stopped) = (queue.clone(), stop.clone());
        let worker = thread::Builder::new()
            .name("hearth-stage-control".into())
            .spawn(move || serve(listener, worker_wake, notify, &stopped, &shared))?;
        Ok(Self {
            path,
            identity: (metadata.dev(), metadata.ino()),
            queue,
            stop,
            wake,
            notifications,
            worker: Some(worker),
        })
    }

    pub fn update_fd(&self) -> RawFd {
        self.notifications.as_raw_fd()
    }

    pub fn drain_notifications(&self) {
        let mut socket = &self.notifications;
        let mut bytes = [0; 64];
        while matches!(socket.read(&mut bytes), Ok(n) if n > 0) {}
    }

    fn take(&self) -> Vec<Request> {
        self.queue
            .lock()
            .map(|mut q| q.requests.drain(..).collect())
            .unwrap_or_default()
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = (&self.wake).write(&[1]);
        // Dropping the unanswered requests releases the clients the worker waits for.
        if let Ok(mut queue) = self.queue.lock() {
            queue.closed = true;
            queue.requests.clear();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && (metadata.dev(), metadata.ino()) == self.identity
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn serve(
    listener: UnixListener,
    wake: UnixStream,
    notify: UnixStream,
    stop: &AtomicBool,
    queue: &Mutex<Queue>,
) {
    thread::scope(|scope| {
        let mut clients: Vec<thread::ScopedJoinHandle<'_, ()>> = Vec::new();
        while !stop.load(Ordering::Acquire) {
            let mut fds = [
                libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // The listener and wake socket outlive this poll call.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if fds[1].revents != 0 {
                return;
            }
            let mut index = 0;
            while index < clients.len() {
                if clients[index].is_finished() {
                    let _ = clients.swap_remove(index).join();
                } else {
                    index += 1;
                }
            }
            while let Ok((client, _)) = listener.accept() {
                if clients.len() >= 8 {
                    drop(client);
                    continue;
                }
                let Ok(client_notify) = notify.try_clone() else {
                    continue;
                };
                clients.push(scope.spawn(move || handle(client, &client_notify, queue)));
            }
        }
    });
}

fn handle(mut client: UnixStream, notify: &UnixStream, queue: &Mutex<Queue>) {
    let _ = client.set_nonblocking(false);
    let _ = client.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
    let reply = (|| -> Result<Value> {
        let mut line = Vec::new();
        BufReader::new(&client)
            .take(MAX_REQUEST as u64 + 1)
            .read_until(b'\n', &mut line)?;
        ensure!(
            line.len() <= MAX_REQUEST && line.ends_with(b"\n"),
            "Request must be one JSON line of at most {MAX_REQUEST} bytes"
        );
        let request: Value = serde_json::from_slice(&line)?;
        let command = Command::parse(&request)?;
        let guest = match request.get("guest") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) if (1..=128).contains(&name.len()) => Some(name.clone()),
            Some(_) => bail!("guest must be a channel name"),
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        {
            let mut queue = queue
                .lock()
                .map_err(|_| anyhow::anyhow!("Control queue poisoned"))?;
            ensure!(!queue.closed, "Overlay is closing");
            queue.requests.push_back(Request {
                command,
                guest,
                reply: sender,
            });
        }
        let _ = notify.try_clone().and_then(|mut n| n.write(&[1]));
        receiver
            .recv_timeout(REPLY_TIMEOUT)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => {
                    anyhow::anyhow!("Overlay did not answer within 10 seconds")
                }
                mpsc::RecvTimeoutError::Disconnected => anyhow::anyhow!("Overlay is closing"),
            })
    })();
    let mut reply = reply
        .unwrap_or_else(|error| json!({"ok":false,"error":error.to_string()}))
        .to_string();
    if reply.len() >= MAX_REPLY {
        reply = json!({"ok":false,"error":format!("reply of {} bytes exceeds {MAX_REPLY}", reply.len())})
            .to_string();
    }
    let _ = writeln!(client, "{reply}");
}

/// Sends one command to a running overlay and returns its reply.
pub fn request(socket: &Path, command: &Value) -> Result<Value> {
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("No hearth stage listening on {}", socket.display()))?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT + Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    writeln!(stream, "{command}")?;
    let mut line = String::new();
    BufReader::new(stream)
        .take(MAX_REPLY as u64)
        .read_line(&mut line)?;
    ensure!(!line.is_empty(), "Overlay closed the connection");
    Ok(serde_json::from_str(&line)?)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyAction {
    Hide,
    Focus { reverse: bool },
    Text(String),
    Press(String),
    Ignore,
}

/// Input rectangles (x, y, w, h) the stage data asks to keep interactive;
/// `None` leaves the whole surface interactive and `"none"` makes it fully
/// pass-through.
pub fn input_rects(data: Option<&Value>, logical: (u32, u32)) -> Option<Vec<[i32; 4]>> {
    let region = data?.get("input_region")?;
    if region.as_str() == Some("none") {
        return Some(Vec::new());
    }
    let list = region.as_array()?;
    if list.is_empty() {
        return None;
    }
    let (lw, lh) = (f64::from(logical.0), f64::from(logical.1));
    let mut out = Vec::new();
    for rect in list.iter().take(INPUT_RECT_LIMIT) {
        let Some(parts) = rect.as_array().filter(|p| p.len() == 4) else {
            continue;
        };
        let nums: Vec<f64> = parts.iter().filter_map(Value::as_f64).collect();
        if nums.len() != 4 || nums.iter().any(|n| !n.is_finite()) {
            continue;
        }
        let x0 = nums[0].floor().clamp(0.0, lw);
        let y0 = nums[1].floor().clamp(0.0, lh);
        let x1 = (nums[0] + nums[2]).ceil().clamp(0.0, lw);
        let y1 = (nums[1] + nums[3]).ceil().clamp(0.0, lh);
        if x1 > x0 && y1 > y0 {
            out.push([x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32]);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn keyboard_for(data: Option<&Value>, rects: Option<&Vec<[i32; 4]>>) -> KeyboardInteractivity {
    if data
        .and_then(|data| data.get("keyboard"))
        .and_then(Value::as_str)
        == Some("none")
    {
        return KeyboardInteractivity::None;
    }
    match rects {
        None => KeyboardInteractivity::Exclusive,
        Some(list) if list.is_empty() => KeyboardInteractivity::None,
        Some(_) => KeyboardInteractivity::OnDemand,
    }
}

/// Whether the stage data limits input to the scene's own input nodes.
fn follows_nodes(data: Option<&Value>) -> bool {
    data.and_then(|data| data.get("input_region"))
        .and_then(Value::as_str)
        == Some("nodes")
}

const INPUT_RECT_LIMIT: usize = 256;

fn is_paste_shortcut(keysym: Keysym, modifiers: &Modifiers) -> bool {
    modifiers.ctrl && !modifiers.alt && !modifiers.logo && matches!(keysym, Keysym::v | Keysym::V)
}

pub fn modifier_names(modifiers: &Modifiers) -> Vec<&'static str> {
    let mut names = Vec::new();
    if modifiers.ctrl {
        names.push("ctrl");
    }
    if modifiers.alt {
        names.push("alt");
    }
    if modifiers.shift {
        names.push("shift");
    }
    if modifiers.logo {
        names.push("logo");
    }
    names
}

fn named_key(keysym: Keysym) -> Option<&'static str> {
    Some(match keysym {
        Keysym::Return | Keysym::KP_Enter => "Return",
        Keysym::BackSpace => "BackSpace",
        Keysym::Delete | Keysym::KP_Delete => "Delete",
        Keysym::Left | Keysym::KP_Left => "Left",
        Keysym::Right | Keysym::KP_Right => "Right",
        Keysym::Up | Keysym::KP_Up => "Up",
        Keysym::Down | Keysym::KP_Down => "Down",
        Keysym::Home | Keysym::KP_Home => "Home",
        Keysym::End | Keysym::KP_End => "End",
        Keysym::Page_Up | Keysym::KP_Page_Up => "PageUp",
        Keysym::Page_Down | Keysym::KP_Page_Down => "PageDown",
        Keysym::Insert | Keysym::KP_Insert => "Insert",
        Keysym::F1 => "F1",
        Keysym::F2 => "F2",
        Keysym::F3 => "F3",
        Keysym::F4 => "F4",
        Keysym::F5 => "F5",
        Keysym::F6 => "F6",
        Keysym::F7 => "F7",
        Keysym::F8 => "F8",
        Keysym::F9 => "F9",
        Keysym::F10 => "F10",
        Keysym::F11 => "F11",
        Keysym::F12 => "F12",
        _ => return None,
    })
}

fn is_modifier(keysym: Keysym) -> bool {
    matches!(
        keysym,
        Keysym::Shift_L
            | Keysym::Shift_R
            | Keysym::Control_L
            | Keysym::Control_R
            | Keysym::Alt_L
            | Keysym::Alt_R
            | Keysym::Super_L
            | Keysym::Super_R
            | Keysym::Meta_L
            | Keysym::Meta_R
            | Keysym::Caps_Lock
            | Keysym::Num_Lock
            | Keysym::ISO_Level3_Shift
            | Keysym::Mode_switch
    )
}

/// Maps a key press to what the overlay does with it. `repeat` suppresses
/// one-shot actions such as hiding on Escape.
pub fn translate(
    keysym: Keysym,
    utf8: Option<&str>,
    modifiers: &Modifiers,
    repeat: bool,
) -> KeyAction {
    if is_modifier(keysym) {
        return KeyAction::Ignore;
    }
    match keysym {
        Keysym::Escape => {
            return if repeat {
                KeyAction::Ignore
            } else {
                KeyAction::Hide
            };
        }
        Keysym::Tab => {
            return KeyAction::Focus {
                reverse: modifiers.shift,
            };
        }
        Keysym::ISO_Left_Tab => return KeyAction::Focus { reverse: true },
        _ => {}
    }
    if let Some(name) = named_key(keysym) {
        return KeyAction::Press(name.into());
    }
    if modifiers.ctrl || modifiers.alt || modifiers.logo {
        return keysym
            .key_char()
            .map(|c| KeyAction::Press(c.to_lowercase().collect()))
            .unwrap_or(KeyAction::Ignore);
    }
    match utf8 {
        Some(text) if !text.is_empty() && !text.chars().any(char::is_control) => {
            KeyAction::Text(text.to_owned())
        }
        _ => KeyAction::Ignore,
    }
}

fn translate_for_role(
    keysym: Keysym,
    utf8: Option<&str>,
    modifiers: &Modifiers,
    repeat: bool,
    role: InputRole,
) -> KeyAction {
    if role == InputRole::Button && keysym == Keysym::space {
        KeyAction::Press("space".into())
    } else {
        translate(keysym, utf8, modifiers, repeat)
    }
}

#[derive(Clone, Debug)]
struct HeldKey {
    raw_code: u32,
    keysym: Keysym,
    utf8: Option<String>,
}

/// Software key repeat: the compositor sends only press and release.
#[derive(Debug, Default)]
pub struct Repeater {
    info: Option<(Duration, Duration)>,
    held: Option<(HeldKey, Instant)>,
}

impl Repeater {
    pub fn set_info(&mut self, rate: Option<(u32, u32)>) {
        self.info = rate.map(|(per_second, delay_ms)| {
            (
                Duration::from_millis(u64::from(delay_ms)),
                Duration::from_secs_f64(1.0 / f64::from(per_second.max(1))),
            )
        });
    }
    fn press(&mut self, key: HeldKey, now: Instant) {
        self.held = self.info.map(|(delay, _)| (key, now + delay));
    }
    fn release(&mut self, raw_code: u32) {
        if self
            .held
            .as_ref()
            .is_some_and(|(key, _)| key.raw_code == raw_code)
        {
            self.held = None;
        }
    }
    fn clear(&mut self) {
        self.held = None;
    }
    fn deadline(&self) -> Option<Instant> {
        self.held.as_ref().map(|(_, at)| *at)
    }
    fn due(&mut self, now: Instant) -> Vec<HeldKey> {
        let (Some((_, interval)), Some((key, at))) = (self.info, self.held.as_mut()) else {
            return Vec::new();
        };
        let mut fired = Vec::new();
        while *at <= now && fired.len() < 8 {
            fired.push(key.clone());
            *at += interval;
        }
        if *at <= now {
            *at = now + interval;
        }
        fired
    }
}

enum Surface {
    Overlay(LayerSurface),
    Window(Window),
}

impl WaylandSurface for Surface {
    fn wl_surface(&self) -> &wl_surface::WlSurface {
        match self {
            Self::Overlay(layer) => layer.wl_surface(),
            Self::Window(window) => window.wl_surface(),
        }
    }
}

struct Visible {
    surface: wgpu::Surface<'static>,
    buffer: SurfaceScale,
    role: Surface,
    config: wgpu::SurfaceConfiguration,
    configured: bool,
    logical: (u32, u32),
    output: Option<String>,
    region: Option<Vec<[i32; 4]>>,
    keyboard: Option<KeyboardInteractivity>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Rendered {
    channel: String,
    epoch: u64,
    seq: u64,
    generation: Option<String>,
    revision: Option<u64>,
}

impl Rendered {
    pub(crate) fn of(state: &ChannelSnapshot) -> Self {
        let data = state.data.as_ref();
        Self {
            channel: state.channel.clone(),
            epoch: state.epoch,
            seq: state.seq,
            generation: data
                .and_then(|d| d.get("generation"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            revision: data.and_then(|d| d.get("revision")).and_then(Value::as_u64),
        }
    }
    fn json(&self) -> Value {
        json!({"channel":self.channel,"epoch":self.epoch,"seq":self.seq,
            "generation":self.generation,"revision":self.revision})
    }
    /// `fields` plus the generation and revision the producer must match to accept input.
    pub(crate) fn extra(&self, mut fields: serde_json::Map<String, Value>) -> Value {
        if let Some(generation) = &self.generation {
            fields.insert("generation".into(), json!(generation));
        }
        if let Some(revision) = self.revision {
            fields.insert("revision".into(), json!(revision));
        }
        Value::Object(fields)
    }
}

/// What a wheel event did.
#[derive(Debug, PartialEq)]
pub(crate) enum Wheel {
    /// A scroll container moved; the caller redraws and refreshes hover.
    Scrolled,
    /// No container moved; deliver `extra` to the input node `key`.
    Relay {
        key: String,
        extra: Value,
    },
    Ignored,
}

/// Scrolls locally whether or not the producer is connected, since the offset belongs to
/// the renderer; only an unconsumed wheel is relayed, and `rendered` is `None` while
/// disconnected.
pub(crate) fn wheel(
    scene: &mut InteractiveScene,
    rendered: Option<&Rendered>,
    position: (f64, f64),
    delta: [f64; 2],
    steps: [f64; 2],
) -> Wheel {
    let pixels = crate::interactive::wheel_pixels(steps[1], delta[1]);
    let notches = pixels / crate::interactive::SCROLL_STEP;
    if scene.graph_wheel(position.0 as f32, position.1 as f32, notches)
        || scene.scroll(position.0 as f32, position.1 as f32, pixels)
    {
        return Wheel::Scrolled;
    }
    let Some(rendered) = rendered else {
        return Wheel::Ignored;
    };
    let Some(key) = scene.wheel_at(position.0 as f32, position.1 as f32) else {
        return Wheel::Ignored;
    };
    let fields = serde_json::Map::from_iter([
        ("delta_x".into(), json!(delta[0])),
        ("delta_y".into(), json!(delta[1])),
        ("steps_x".into(), json!(steps[0])),
        ("steps_y".into(), json!(steps[1])),
    ]);
    Wheel::Relay {
        key,
        extra: rendered.extra(fields),
    }
}

struct PendingInspection {
    receiver: mpsc::Receiver<Result<Value>>,
    frame: Option<Rendered>,
    reply: mpsc::SyncSender<Value>,
}

fn render_inspection(
    gpu: &Gpu,
    scene: &crate::scene::Scene,
    mut report: Value,
    png: Option<&Path>,
    inline: bool,
    crops: &[CropRequest],
) -> Result<Value> {
    let width = report["size"][0]
        .as_u64()
        .context("Missing capture width")? as u32;
    let height = report["size"][1]
        .as_u64()
        .context("Missing capture height")? as u32;
    let scale = report["scale"].as_f64().context("Missing capture scale")? as f32;
    let visible = report["visible"] == true;
    let frame = report["latest"].clone();
    let (pixel_width, pixel_height) = physical((width, height), scale);
    let pixels = render::offscreen(gpu, scene, pixel_width, pixel_height)?;
    let mut screenshot = json!({
        "source": "offscreen render of the retained scene at overlay size; not a compositor capture",
        "on_screen": visible,
        "width": pixel_width,
        "height": pixel_height,
        "nonblank_pixels": nonblank_pixels(&pixels),
        "path": null,
        "frame": frame,
        "presented": report["presented"].clone(),
    });
    screenshot["logical_size"] = json!([width, height]);
    screenshot["size_semantics"] =
        json!("width and height are physical pixels: logical size times scale");
    if let Some(path) = png {
        write_png_private(path, pixel_width, pixel_height, &pixels)?;
        screenshot["path"] = json!(path);
    }
    if inline {
        let crops = crop_report(&pixels, (width, height), scale, crops, &frame);
        let crop_chars: usize = crops
            .iter()
            .filter_map(|c| c["png_base64"].as_str())
            .map(str::len)
            .sum();
        let bytes = encode_png(pixel_width, pixel_height, &pixels)?;
        let full_chars = bytes.len().div_ceil(3) * 4;
        if bytes.len() > MAX_INLINE_PNG {
            screenshot["png_omitted"] = json!(format!(
                "PNG is {} bytes; inline limit is {MAX_INLINE_PNG}",
                bytes.len()
            ));
        } else if crop_chars + full_chars > MAX_INLINE_TOTAL {
            screenshot["png_omitted"] = json!(format!(
                "full PNG ({} bytes) would push inline images past {MAX_INLINE_TOTAL} characters; crops take priority",
                bytes.len()
            ));
        } else {
            screenshot["png_base64"] = json!(image_data::base64_encode(&bytes));
        }
        if !crops.is_empty() {
            screenshot["crops"] = json!(crops);
        }
    }
    report["rendered"] = frame;
    report["screenshot"] = screenshot;
    if !visible {
        report["warning"] =
            json!("overlay hidden: nothing is presented; screenshot is retained state only");
    }
    Ok(report)
}

struct Stage {
    qh: QueueHandle<Self>,
    _connection: Connection,
    instance: wgpu::Instance,
    gpu: Arc<Gpu>,
    renderer: Renderer,
    template: wgpu::SurfaceConfiguration,
    compositor: CompositorState,
    shell: Option<LayerShell>,
    xdg_shell: Option<XdgShell>,
    presentation: Presentation,
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    data_device_manager: Option<DataDeviceManagerState>,
    data_device: Option<(wl_seat::WlSeat, DataDevice)>,
    clipboard: Clipboard,
    clipboard_source: Option<(CopyPasteSource, Arc<str>)>,
    focus_identity: Option<String>,
    focus_epoch: u64,
    shm: Shm,
    keyboard: Option<(wl_seat::WlSeat, wl_keyboard::WlKeyboard)>,
    keyboard_inside: bool,
    keyboard_taken: Option<u64>,
    pointer: Option<(wl_seat::WlSeat, ThemedPointer)>,
    pointer_inside: bool,
    modifiers: Modifiers,
    repeater: Repeater,
    visible: Option<Visible>,
    suspended: Option<Suspended>,
    last_logical: Option<(u32, u32)>,
    scale: f32,
    scaling: OutputScaling,
    channel_listener: ChannelListener,
    control: ControlServer,
    channel: String,
    monitor: Option<String>,
    transparent: bool,
    host: bool,
    assets: Option<Arc<AssetRoots>>,
    /// The surface's own scene, then its guests from bottom to top.
    views: Vec<View>,
    /// The view the event being handled belongs to.
    at: usize,
    next_view: u64,
    pointer_view: u64,
    key_view: u64,
    pressed: bool,
    /// The guest last clicked, which gets keys before the others.
    key_owner: Option<u64>,
    /// Producers already let go, which a snapshot taken earlier may still list.
    forgotten: BTreeSet<(String, u64)>,
    frames: u64,
    frame_pending: bool,
    /// Something changed since the frame in flight.
    redraw_wanted: bool,
    /// The newest pointer position, held until the frame in flight is shown.
    motion: Option<(f64, f64)>,
    /// The next slow frame while only idle animation runs.
    idle_deadline: Option<Instant>,
    graph_cursor: Option<crate::graph::Cursor>,
    last_frame: Option<Instant>,
    started: Instant,
    errors: VecDeque<(u64, String)>,
    show_waiters: Vec<mpsc::SyncSender<Value>>,
    exit: bool,
    exit_on_hide: bool,
    escaped: bool,
    under_panels: bool,
    show_with_scene: bool,
    inspection: Option<PendingInspection>,
    inspection_wake: UnixStream,
    inspection_notify: UnixStream,
    reservation: reserve::Reservation,
}

struct Suspended {
    token: String,
    output: Option<String>,
}

fn suspension_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

struct SuspensionAck {
    token: String,
    guest: Option<String>,
    reply: mpsc::SyncSender<Value>,
}

impl Dispatch<wl_callback::WlCallback, SuspensionAck> for Stage {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        data: &SuspensionAck,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let current = match &data.guest {
            Some(guest) => state.guest_suspension(guest) == Some(data.token.as_str()),
            None => state
                .suspended
                .as_ref()
                .is_some_and(|value| value.token == data.token),
        };
        let response = if current {
            json!({"ok":true,"token":data.token})
        } else {
            json!({"ok":false,"error":"Suspension was cancelled"})
        };
        let _ = data.reply.send(response);
    }
}

/// Hiding keeps the last real size so producers do not re-lay out on every toggle.
fn viewport_size(
    configured: Option<(u32, u32)>,
    last: Option<(u32, u32)>,
    nominal: (u32, u32),
) -> (u32, u32) {
    configured.or(last).unwrap_or(nominal)
}

/// The size every output has, or `None` when they differ or one is unknown.
fn common_size(sizes: impl IntoIterator<Item = Option<(u32, u32)>>) -> Option<(u32, u32)> {
    let mut sizes = sizes.into_iter();
    let first = sizes.next()??;
    sizes.all(|size| size == Some(first)).then_some(first)
}

/// A hidden overlay presents nothing, so it must not claim a current frame.
fn presented_claim(visible: bool, last: Option<&Rendered>) -> Value {
    last.filter(|_| visible).map_or(Value::Null, Rendered::json)
}

fn find_output(outputs: &OutputState, name: &str) -> Result<wl_output::WlOutput> {
    outputs
        .outputs()
        .find(|output| {
            outputs
                .info(output)
                .and_then(|info| info.name)
                .is_some_and(|n| n == name)
        })
        .with_context(|| format!("Wayland output not found: {name}"))
}

impl Stage {
    fn record_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        eprintln!("stage error: {message}");
        if self.errors.len() == MAX_ERRORS {
            self.errors.pop_front();
        }
        self.errors
            .push_back((self.started.elapsed().as_millis() as u64, message));
    }

    fn nominal_size(&self) -> (u32, u32) {
        if let Presentation::Window { size, .. } = self.presentation {
            return size;
        }
        let size_of = |output| {
            let (w, h) = self.outputs.info(&output)?.logical_size?;
            Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)).filter(|(w, h)| *w > 0 && *h > 0)
        };
        let from_output = match self.monitor.as_deref() {
            Some(name) => find_output(&self.outputs, name).ok().and_then(size_of),
            // The compositor picks the output, which matters only if they differ.
            None => common_size(self.outputs.outputs().map(size_of)),
        };
        from_output.unwrap_or(NOMINAL_SIZE)
    }

    fn logical_size(&self) -> (u32, u32) {
        viewport_size(
            self.visible
                .as_ref()
                .filter(|v| v.configured)
                .map(|v| v.logical),
            self.last_logical,
            self.nominal_size(),
        )
    }

    fn is_visible(&self) -> bool {
        self.visible.as_ref().is_some_and(|v| v.configured)
    }

    fn send_viewport(&self) {
        for state in self.views.iter().filter_map(|view| view.live_state()) {
            let (width, height) = self.logical_size();
            if !self.channel_listener.send_viewport(
                state,
                (width, height),
                self.scale,
                self.is_visible(),
            ) {
                eprintln!("viewport delivery unavailable");
            }
        }
    }

    fn extra(&self, state: &ChannelSnapshot, object: serde_json::Map<String, Value>) -> Value {
        Rendered::of(state).extra(object)
    }

    fn relay(&mut self, events: Vec<InputEvent>, position: (f64, f64)) {
        let Some(state) = self.views[self.at].state.clone() else {
            return;
        };
        for input in events {
            let mut fields = serde_json::Map::from_iter([(
                "modifiers".into(),
                json!(modifier_names(&self.modifiers)),
            )]);
            if let Some(within) = self.views[self.at].interactive.within(&input.key, position) {
                fields.insert("within".into(), json!(within));
            }
            let extra = self.extra(&state, fields);
            if !self.channel_listener.send_input_event(
                &state,
                &input.key,
                &input.event,
                position,
                &extra,
            ) {
                self.record_error(format!(
                    "input {} for {} not delivered: producer disconnected or event rejected",
                    input.event, input.key
                ));
            }
        }
    }

    fn refresh_focus_epoch(&mut self) {
        let focused = self.views[self.at].interactive.focused().map(str::to_owned);
        if self.focus_identity != focused {
            self.focus_identity = focused;
            self.focus_epoch = self.focus_epoch.wrapping_add(1);
        }
    }

    fn invalidate_focus_epoch(&mut self) {
        self.focus_epoch = self.focus_epoch.wrapping_add(1);
        self.focus_identity = self.views[self.at].interactive.focused().map(str::to_owned);
    }

    fn copy_selection(&mut self, qh: &QueueHandle<Self>, serial: u32, cut: bool) -> bool {
        let Some(key) = self.views[self.at].interactive.focused() else {
            return false;
        };
        let Some(state) = self.views[self.at]
            .state
            .as_ref()
            .filter(|state| state.connected)
        else {
            return false;
        };
        let Some(text) = state
            .nodes
            .iter()
            .find(|node| node["key"] == key)
            .and_then(|node| node.get("clipboard_text"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty() && text.len() <= crate::clipboard::MAX_PASTE_BYTES)
        else {
            return false;
        };
        let (Some(manager), Some((_, device))) = (&self.data_device_manager, &self.data_device)
        else {
            return false;
        };
        let source = manager.create_copy_paste_source(
            qh,
            vec![
                "text/plain;charset=utf-8".to_owned(),
                "text/plain".to_owned(),
            ],
        );
        source.set_selection(device, serial);
        self.clipboard_source = Some((source, Arc::from(text)));
        if cut {
            let extra = self.extra(
                state,
                serde_json::Map::from_iter([
                    ("name".into(), json!("Cut")),
                    ("repeat".into(), json!(false)),
                ]),
            );
            if !self
                .channel_listener
                .send_input_event(state, key, "keypress", (0.0, 0.0), &extra)
            {
                self.record_error("Selection copied but cut event was not delivered");
            }
        }
        true
    }

    fn request_paste(&mut self) {
        self.route_keys();
        self.refresh_focus_epoch();
        let Some(key) = self.focus_identity.clone() else {
            return;
        };
        let Some(state) = self.views[self.at]
            .state
            .as_ref()
            .filter(|state| state.connected)
        else {
            return;
        };
        let channel_epoch = state.epoch;
        let channel_seq = state.seq;
        let offer = self
            .data_device
            .as_ref()
            .and_then(|(_, device)| device.data().selection_offer());
        if let Err(error) =
            self.clipboard
                .request_paste(offer, self.focus_epoch, channel_epoch, channel_seq, key)
        {
            self.record_error(format!("Cannot receive clipboard text: {error}"));
        }
    }

    fn finish_clipboard(&mut self) {
        let result = match self.clipboard.take_result() {
            Ok(result) => result,
            Err(error) => {
                self.record_error(format!("Cannot read clipboard result: {error}"));
                return;
            }
        };
        let Some(result) = result else {
            return;
        };
        self.route_keys();
        self.refresh_focus_epoch();
        if result.focus_epoch != self.focus_epoch
            || self.focus_identity.as_deref() != Some(result.focused_key.as_str())
            || !self.is_visible()
        {
            return;
        }
        let Some(state) = self.views[self.at].state.clone() else {
            return;
        };
        if !state.connected
            || state.epoch != result.channel_epoch
            || state.seq != result.channel_seq
        {
            return;
        }
        let mut object = serde_json::Map::new();
        object.insert("text".into(), json!(result.text));
        let extra = self.extra(&state, object);
        if !self.channel_listener.send_input_event(
            &state,
            &result.focused_key,
            "text",
            (0.0, 0.0),
            &extra,
        ) {
            self.record_error(format!(
                "clipboard text for {} not delivered",
                result.focused_key
            ));
        }
    }

    fn show(&mut self, output: Option<&str>) -> Result<()> {
        self.suspended = None;
        if self.visible.is_some() {
            return Ok(());
        }
        ensure!(
            matches!(self.presentation, Presentation::Overlay) || output.is_none(),
            "Window placement belongs to the compositor"
        );
        let name = output.or(self.monitor.as_deref());
        let target = name.map(|n| find_output(&self.outputs, n)).transpose()?;
        let surface = self.compositor.create_surface(&self.qh);
        let role = match &self.presentation {
            Presentation::Overlay => {
                let layer = self
                    .shell
                    .as_ref()
                    .context("Compositor has no layer-shell")?
                    .create_layer_surface(
                        &self.qh,
                        surface,
                        if self.under_panels {
                            Layer::Top
                        } else {
                            Layer::Overlay
                        },
                        Some("hearth-stage"),
                        target.as_ref(),
                    );
                layer.set_size(0, 0);
                layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
                layer.set_margin(0, 0, 0, 0);
                layer.set_exclusive_zone(-1);
                // Decided before the first commit so a pass-through overlay never grabs the keyboard.
                let data = self.views[0].data();
                let requested = if follows_nodes(data) {
                    Some(Vec::new())
                } else {
                    input_rects(data, (u32::MAX, u32::MAX))
                };
                layer.set_keyboard_interactivity(if self.transparent {
                    keyboard_for(data, requested.as_ref())
                } else {
                    KeyboardInteractivity::Exclusive
                });
                Surface::Overlay(layer)
            }
            Presentation::Window {
                title, min_size, ..
            } => {
                let window = self
                    .xdg_shell
                    .as_ref()
                    .context("Compositor has no xdg-shell")?
                    .create_window(surface, WindowDecorations::RequestServer, &self.qh);
                window.set_title(title);
                window.set_app_id("io.github.nehrbash.hearth.panel");
                window.set_min_size(Some(*min_size));
                Surface::Window(window)
            }
        };
        let buffer = self.scaling.attach(role.wl_surface(), &self.qh);
        role.commit();
        let display = NonNull::new(self._connection.backend().display_ptr().cast())
            .context("Missing Wayland display")?;
        let window = NonNull::new(role.wl_surface().id().as_ptr().cast())
            .context("Missing Wayland surface")?;
        // The GPU surface must drop before its Wayland role.
        let surface = unsafe {
            self.instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
                        display,
                    )),
                    raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(window)),
                })?
        };
        self.visible = Some(Visible {
            surface,
            buffer,
            role,
            config: self.template.clone(),
            configured: false,
            logical: self.last_logical.unwrap_or_else(|| self.nominal_size()),
            output: name.map(str::to_owned),
            region: None,
            keyboard: None,
        });
        self.apply_reservation();
        Ok(())
    }

    fn apply_reservation(&mut self) {
        let (Some(shell), Some(visible)) = (&self.shell, &self.visible) else {
            return;
        };
        let output = visible
            .output
            .as_deref()
            .and_then(|name| find_output(&self.outputs, name).ok());
        if let Err(error) = self.reservation.apply(
            reserve::requested(self.views[0].data()),
            output.as_ref(),
            shell,
            &self.compositor,
            &self.shm,
            &self.qh,
        ) {
            self.record_error(format!("reserved edges: {error}"));
        }
    }

    fn hide(&mut self) {
        self.suspended = None;
        self.exit |= self.exit_on_hide;
        self.reservation.clear();
        self.unmap();
    }

    fn unmap(&mut self) {
        if self.visible.is_none() {
            return;
        }
        self.repeater.clear();
        for at in 0..self.views.len() {
            self.at = at;
            let leave = self.views[at]
                .interactive
                .pointer(PointerKind::Leave, 0.0, 0.0);
            self.relay(leave, (0.0, 0.0));
        }
        self.at = 0;
        self.pressed = false;
        self.visible = None;
        self.invalidate_focus_epoch();
        self.frame_pending = false;
        self.redraw_wanted = false;
        self.motion = None;
        self.idle_deadline = None;
        self.pointer_inside = false;
        self.keyboard_inside = false;
        self.keyboard_taken = None;
        self.send_viewport();
        for waiter in self.show_waiters.drain(..) {
            let _ =
                waiter.send(json!({"ok":false,"error":"Overlay hidden before the first frame"}));
        }
    }

    fn suspend(&mut self, reply: mpsc::SyncSender<Value>) -> Result<()> {
        ensure!(
            self.visible.is_some() && self.suspended.is_none(),
            "Overlay is not available for suspension"
        );
        let token = suspension_token()?;
        let output = self
            .visible
            .as_ref()
            .and_then(|visible| visible.output.clone());
        self.unmap();
        self.suspended = Some(Suspended {
            token: token.clone(),
            output,
        });
        self._connection.display().sync(
            &self.qh,
            SuspensionAck {
                token,
                guest: None,
                reply,
            },
        );
        Ok(())
    }

    fn resume(&mut self, token: &str, reply: mpsc::SyncSender<Value>) -> Result<Option<Value>> {
        ensure!(
            self.suspended
                .as_ref()
                .is_some_and(|value| value.token == token),
            "Suspension is no longer current"
        );
        let output = self
            .suspended
            .as_ref()
            .and_then(|value| value.output.clone());
        self.begin_show(output.as_deref(), reply)
    }

    fn apply_scale(&mut self) {
        for view in &mut self.views {
            view.interactive.set_scale(self.scale);
        }
        let limit = logical_limit(
            self.gpu.device.limits().max_texture_dimension_2d,
            self.scale,
        );
        if self
            .visible
            .as_ref()
            .is_some_and(|visible| visible.logical.0 > limit || visible.logical.1 > limit)
        {
            self.record_error("Scaled surface dimensions exceed the GPU limit");
            self.hide();
            return;
        }
        if let Some(visible) = &mut self.visible {
            visible.size_buffer(self.scale);
            if visible.configured {
                visible.surface.configure(&self.gpu.device, &visible.config);
            }
        }
    }

    fn configure_surface(&mut self, size: (u32, u32)) {
        let Some(visible) = &mut self.visible else {
            return;
        };
        if size.0 > 0 {
            visible.logical.0 = size.0;
        }
        if size.1 > 0 {
            visible.logical.1 = size.1;
        }
        let limit = logical_limit(
            self.gpu.device.limits().max_texture_dimension_2d,
            self.scale,
        );
        if visible.logical.0 > limit || visible.logical.1 > limit {
            self.record_error("Compositor surface dimensions exceed the GPU limit");
            self.hide();
            return;
        }
        visible.size_buffer(self.scale);
        visible.surface.configure(&self.gpu.device, &visible.config);
        visible.configured = true;
        self.last_logical = Some(visible.logical);
        self.send_viewport();
        self.apply_input_region();
        self.draw();
    }

    fn apply_channels(&mut self) -> Result<()> {
        self.channel_listener.drain_notifications()?;
        if let Some(error) = self.channel_listener.take_error() {
            self.record_error(format!("channel rejected: {error}"));
        }
        let Some(all) = self.channel_listener.take_latest() else {
            return Ok(());
        };
        if self.host {
            self.apply_guests(&all)?;
        }
        let Some(state) = all.channels.get(&self.channel).cloned() else {
            return Ok(());
        };
        self.at = 0;
        let previous = self.views[0].state.clone();
        if previous.as_ref().is_some_and(|old| {
            old.epoch == state.epoch && old.seq == state.seq && old.connected == state.connected
        }) {
            return Ok(());
        }
        let session_changed = previous
            .as_ref()
            .is_none_or(|old| old.epoch != state.epoch || old.connected != state.connected);
        self.advance()?;
        if !state.connected || session_changed {
            // A new or lost producer must not inherit a half-finished gesture.
            self.views[0]
                .interactive
                .pointer(PointerKind::Leave, 0.0, 0.0);
            self.repeater.clear();
        }
        if let Err(error) = self.views[0].interactive.apply(&state.nodes) {
            self.record_error(format!("stage nodes rejected: {error}"));
            return Ok(());
        }
        self.refresh_focus_epoch();
        if state.nodes.is_empty() && state.data.is_some() {
            self.record_error("stage channel carries data but no keyed nodes; nothing to render");
        }
        self.views[0].state = Some(state);
        if std::mem::take(&mut self.show_with_scene) {
            self.show(None)?;
        }
        if session_changed {
            self.send_viewport();
        }
        self.apply_input_region();
        self.apply_reservation();
        self.redraw();
        Ok(())
    }

    fn apply_input_region(&mut self) {
        if !self.transparent {
            return;
        }
        let Some(visible) = self.visible.as_mut().filter(|v| v.configured) else {
            return;
        };
        let Surface::Overlay(layer) = &visible.role else {
            return;
        };
        for view in &mut self.views {
            view.refresh_region(visible.logical);
        }
        // A pass-through overlay must not hold the keyboard while the pointer works the desktop.
        let keyboard = guests::claim(&self.views, self.keyboard_inside, &mut self.keyboard_taken);
        if visible.keyboard != Some(keyboard) {
            layer.set_keyboard_interactivity(keyboard);
            visible.keyboard = Some(keyboard);
        }
        let rects = guests::region(&self.views);
        if visible.region == rects {
            return;
        }
        let wl = visible.role.wl_surface();
        match &rects {
            None => wl.set_input_region(None),
            Some(list) => match Region::new(&self.compositor) {
                Ok(region) => {
                    for [x, y, w, h] in list {
                        region.add(*x, *y, *w, *h);
                    }
                    wl.set_input_region(Some(region.wl_region()));
                }
                Err(error) => {
                    self.record_error(format!("input region: {error}"));
                    return;
                }
            },
        }
        if let Some(visible) = self.visible.as_mut() {
            visible.region = rects;
        }
    }

    fn advance(&mut self) -> Result<()> {
        let now = Instant::now();
        let delta = self
            .last_frame
            .map_or(0.0, |old| now.duration_since(old).as_secs_f64());
        for view in &mut self.views {
            view.advance(Seconds::new(delta)?)?;
        }
        self.last_frame = Some(now);
        Ok(())
    }

    fn tick_idle(&mut self) {
        if self.idle_deadline.is_none_or(|at| at > Instant::now()) {
            return;
        }
        self.idle_deadline = None;
        if let Err(error) = self.advance() {
            self.record_error(format!("idle clock failed: {error}"));
        }
        self.draw();
    }

    fn flush_graph_events(&mut self) {
        let at = self.at;
        for index in 0..self.views.len() {
            self.at = index;
            self.flush_view_graph_events();
        }
        self.at = at;
    }

    fn flush_view_graph_events(&mut self) {
        let events = self.views[self.at].interactive.take_graph_events();
        let Some(state) = self.views[self.at].state.clone().filter(|s| s.connected) else {
            return;
        };
        for (key, event) in events {
            let mut fields = serde_json::Map::from_iter([
                ("action".into(), json!(event.action)),
                ("node".into(), json!(event.node)),
                ("zoom".into(), json!(event.zoom)),
            ]);
            if let Some(near) = event.near {
                fields.insert("near".into(), json!(near));
            }
            if let Some(id) = event.command_id {
                fields.insert("command_id".into(), json!(id));
            }
            let extra = self.extra(&state, fields);
            if !self
                .channel_listener
                .send_input_event(&state, &key, "graph", (0.0, 0.0), &extra)
            {
                self.record_error(format!("graph {} for {key} not delivered", event.action));
            }
        }
    }

    /// Draws now, or once the frame in flight is shown. Drawing on every event instead would
    /// wait for the display each time and leave the pointer ever further behind.
    fn redraw(&mut self) {
        if !self.frame_pending {
            self.draw();
            return;
        }
        self.redraw_wanted = true;
        // A later report would name a scene the producer has replaced.
        self.flush_graph_events();
        // The input region and keyboard mode must not wait for the frame.
        if let Some(visible) = self.visible.as_ref().filter(|v| v.configured) {
            visible.role.wl_surface().commit();
        }
    }

    /// False when no frame reached the surface.
    fn draw(&mut self) -> bool {
        self.flush_graph_events();
        if let Err(error) = self.draw_frame() {
            self.record_error(format!("render failed: {error:#}"));
            return false;
        }
        true
    }

    fn draw_frame(&mut self) -> Result<()> {
        self.drop_finished_guests();
        // Nodes that take input may have moved since the scene was applied.
        self.apply_input_region();
        if !self.is_visible() {
            return Ok(());
        }
        let logical = self.logical_size();
        let scene = guests::compose(&mut self.views, [logical.0 as f32, logical.1 as f32])?;
        let Some(visible) = self.visible.as_mut().filter(|v| v.configured) else {
            return Ok(());
        };
        let started = Instant::now();
        let size = [visible.config.width, visible.config.height];
        let frame = match visible.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                visible.surface.configure(&self.gpu.device, &visible.config);
                visible
                    .surface
                    .get_current_texture()
                    .context("Cannot acquire surface texture after reconfigure")?
            }
            Err(error) => return Err(error.into()),
        };
        let view = frame.texture.create_view(&Default::default());
        if self.transparent {
            self.renderer.retain_images(&scene);
            self.renderer.draw_with_clear(
                &self.gpu,
                &view,
                &scene,
                size,
                wgpu::Color::TRANSPARENT,
            )?;
        } else {
            self.renderer.draw(&self.gpu, &view, &scene, size)?;
        }
        let animating = self.views.iter().any(View::animating);
        self.idle_deadline = self
            .views
            .iter()
            .filter_map(|view| view.interactive.idle_interval())
            .min()
            .filter(|_| !animating)
            .map(|interval| started + interval);
        self.redraw_wanted = false;
        if !self.frame_pending {
            self.frame_pending = true;
            visible
                .role
                .wl_surface()
                .frame(&self.qh, visible.role.wl_surface().clone());
        }
        frame.present();
        self.frames += 1;
        for view in &mut self.views {
            view.interactive.take_damage();
            if let Some(state) = view.live_state() {
                let rendered = Rendered::of(state);
                if view.presented.as_ref() != Some(&rendered) {
                    self.channel_listener
                        .mark_presented_snapshot(state, started.elapsed().as_secs_f64() * 1000.0);
                    view.presented = Some(rendered);
                }
            }
        }
        let status = self.status();
        for waiter in self.show_waiters.drain(..) {
            let _ = waiter.send(status.clone());
        }
        Ok(())
    }

    fn status(&self) -> Value {
        let (width, height) = self.logical_size();
        let producer = self.views[0].state.as_ref();
        json!({
            "ok": true,
            "protocol": "hearth-stage/1",
            "presentation": match self.presentation { Presentation::Overlay => "overlay", Presentation::Window {..} => "window" },
            "visible": self.is_visible(),
            "suspended": self.suspended.is_some(),
            "output": self.visible.as_ref().and_then(|v| v.output.clone()).or_else(|| self.monitor.clone()),
            "size": [width, height],
            "scale": self.scale,
            "connected": producer.is_some_and(|s| s.connected),
            "pointer": self.pointer_inside,
            "focus": self.views[0].interactive.focused(),
            "presented": presented_claim(self.is_visible(), self.views[0].presented.as_ref()),
            "last_presented": self.views[0].presented.as_ref().map(Rendered::json),
            "latest": producer.map(|s| Rendered::of(s).json()),
            "guests": self.guest_names(),
            "frames": self.frames,
            "errors": self.errors.iter().map(|(at, message)| json!({"at_ms":at,"message":message})).collect::<Vec<_>>(),
        })
    }

    fn inspect(
        &mut self,
        png: Option<PathBuf>,
        inline: bool,
        crops: Vec<CropRequest>,
        reply: mpsc::SyncSender<Value>,
    ) -> Result<()> {
        ensure!(
            !self.views[0]
                .state
                .as_ref()
                .is_some_and(|state| state.sensitive()),
            "Private conversation excludes stage inspection"
        );
        ensure!(
            self.inspection.is_none(),
            "An inspection is already running"
        );
        let scene = self.views[0].interactive.scene()?;
        let report = self.status();
        let frame = self.views[0]
            .state
            .as_ref()
            .map(|state| Rendered::of(state));
        let gpu = Arc::clone(&self.gpu);
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut wake = self.inspection_notify.try_clone()?;
        thread::Builder::new()
            .name("hearth-inspect".into())
            .spawn(move || {
                let result =
                    render_inspection(&gpu, &scene, report, png.as_deref(), inline, &crops);
                let _ = sender.send(result);
                let _ = wake.write(&[1]);
            })?;
        self.inspection = Some(PendingInspection {
            receiver,
            frame,
            reply,
        });
        Ok(())
    }

    fn finish_inspection(&mut self) {
        let mut wake = [0; 32];
        let _ = self.inspection_wake.read(&mut wake);
        let Some(pending) = &self.inspection else {
            return;
        };
        let result = match pending.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Inspection worker stopped"))
            }
        };
        let Some(pending) = self.inspection.take() else {
            return;
        };
        let current = self.views[0]
            .state
            .as_ref()
            .map(|state| Rendered::of(state));
        let result = if current != pending.frame
            || self.views[0]
                .state
                .as_ref()
                .is_some_and(|state| state.sensitive())
        {
            Err(anyhow::anyhow!("Frame changed during inspection"))
        } else {
            result
        };
        let reply = match result {
            Ok(value) => value,
            Err(error) => json!({"ok":false,"error":format!("{error:#}")}),
        };
        let _ = pending.reply.send(reply);
    }

    fn control(&mut self) {
        self.control.drain_notifications();
        for Request {
            command,
            guest,
            reply,
        } in self.control.take()
        {
            let result = match command {
                command if guest.is_some() => {
                    self.guest_command(guest.unwrap_or_default(), command, reply.clone())
                }
                Command::Show { output } => self.begin_show(output.as_deref(), reply.clone()),
                Command::Suspend => self.suspend(reply.clone()).map(|()| None),
                Command::Resume { token } => self.resume(&token, reply.clone()),
                Command::Toggle { output } => {
                    if self.visible.is_some() {
                        self.hide();
                        Ok(Some(self.status()))
                    } else {
                        self.begin_show(output.as_deref(), reply.clone())
                    }
                }
                Command::Hide => {
                    self.hide();
                    Ok(Some(self.status()))
                }
                Command::Status => Ok(Some(self.status())),
                Command::Inspect { png, inline, crops } => self
                    .inspect(png, inline, crops, reply.clone())
                    .map(|()| None),
            };
            match result {
                Ok(Some(value)) => {
                    let _ = reply.send(value);
                }
                Ok(None) => {}
                Err(error) => {
                    self.record_error(format!("control request failed: {error:#}"));
                    let _ = reply.send(json!({"ok":false,"error":format!("{error:#}")}));
                }
            }
        }
    }

    /// Replies after the first presented frame; an already-visible overlay answers at once.
    fn begin_show(
        &mut self,
        output: Option<&str>,
        reply: mpsc::SyncSender<Value>,
    ) -> Result<Option<Value>> {
        if self.is_visible() {
            return Ok(Some(self.status()));
        }
        self.show(output)?;
        self.show_waiters.push(reply);
        Ok(None)
    }

    fn key(&mut self, event: KeyEvent, repeat: bool) {
        if !self.is_visible() {
            return;
        }
        self.route_keys();
        let mods = self.modifiers;
        if !repeat
            && is_paste_shortcut(event.keysym, &mods)
            && self.views[self.at].interactive.focused().is_some()
        {
            self.request_paste();
            return;
        }
        if !repeat && mods.ctrl && event.keysym == Keysym::grave {
            self.send_console_toggle();
            return;
        }
        if event.keysym == Keysym::Escape && !repeat && self.console_open() {
            self.send_key_press("Escape", &mods, repeat);
            return;
        }
        let captured = match event.keysym {
            Keysym::Tab | Keysym::ISO_Left_Tab => Some("Tab"),
            Keysym::Escape => Some("Escape"),
            _ => None,
        };
        if let Some(name) = captured
            && self.views[self.at].interactive.captures_key(name)
        {
            if !(repeat && name == "Escape") {
                self.send_key_press(name, &mods, repeat);
            }
            return;
        }
        match translate_for_role(
            event.keysym,
            event.utf8.as_deref(),
            &mods,
            repeat,
            self.views[self.at].interactive.focused_role(),
        ) {
            KeyAction::Ignore => {}
            KeyAction::Hide => {
                if self.at > 0 {
                    self.close_guest(self.at);
                } else if !self.host {
                    self.escaped = true;
                    self.hide();
                }
            }
            KeyAction::Focus { reverse } => {
                if repeat {
                    return;
                }
                if let Err(error) = self.advance() {
                    self.record_error(format!("Focus clock failed: {error}"));
                    return;
                }
                let events = self.views[self.at].interactive.focus_cycle(reverse);
                self.refresh_focus_epoch();
                self.relay(events, (0.0, 0.0));
                self.draw();
            }
            action @ (KeyAction::Text(_) | KeyAction::Press(_)) => {
                let Some(state) = self.views[self.at].state.clone() else {
                    return;
                };
                let Some(key) = self.views[self.at].interactive.focused().map(str::to_owned) else {
                    return;
                };
                let mut object = serde_json::Map::new();
                let name = match action {
                    KeyAction::Text(text) => {
                        object.insert("text".into(), json!(text));
                        "text"
                    }
                    KeyAction::Press(name) => {
                        object.insert("name".into(), json!(name));
                        object.insert("modifiers".into(), json!(modifier_names(&mods)));
                        object.insert("repeat".into(), json!(repeat));
                        "keypress"
                    }
                    _ => return,
                };
                let extra = self.extra(&state, object);
                if !self
                    .channel_listener
                    .send_input_event(&state, &key, name, (0.0, 0.0), &extra)
                {
                    self.record_error(format!("{name} for {key} not delivered"));
                }
            }
        }
    }

    fn console_open(&self) -> bool {
        self.views[self.at]
            .state
            .as_ref()
            .and_then(|s| s.data.as_ref())
            .is_some_and(|d| d.get("console") == Some(&Value::Bool(true)))
    }

    fn send_console_toggle(&mut self) {
        let Some(state) = self.views[self.at].state.clone().filter(|s| s.connected) else {
            return;
        };
        let extra = self.extra(&state, serde_json::Map::new());
        if !self.channel_listener.send_input_event(
            &state,
            "console-handle",
            "activate",
            (0.0, 0.0),
            &extra,
        ) {
            self.record_error("console toggle not delivered");
        }
    }

    fn send_key_press(&mut self, name: &str, mods: &Modifiers, repeat: bool) {
        let Some(state) = self.views[self.at].state.clone() else {
            return;
        };
        let focused = self.views[self.at]
            .interactive
            .focused()
            .map_or_else(|| "console-handle".to_owned(), str::to_owned);
        let mut object = serde_json::Map::new();
        object.insert("name".into(), json!(name));
        object.insert("modifiers".into(), json!(modifier_names(mods)));
        object.insert("repeat".into(), json!(repeat));
        let extra = self.extra(&state, object);
        if !self
            .channel_listener
            .send_input_event(&state, &focused, "keypress", (0.0, 0.0), &extra)
        {
            self.record_error(format!("keypress {name} not delivered"));
        }
    }

    fn fire_repeats(&mut self) {
        for held in self.repeater.due(Instant::now()) {
            if !self.is_visible() {
                break;
            }
            let event = KeyEvent {
                time: 0,
                raw_code: held.raw_code,
                keysym: held.keysym,
                utf8: held.utf8,
            };
            self.key(event, true);
        }
    }

    fn pointer_event(&mut self, kind: PointerKind, position: (f64, f64)) {
        self.route_pointer(kind, position);
        self.deliver_pointer(kind, position);
    }

    fn flush_motion(&mut self) {
        if let Some(position) = self.motion.take() {
            self.pointer_event(PointerKind::Move, position);
        }
    }

    /// Hands a pointer event to the current view.
    fn deliver_pointer(&mut self, kind: PointerKind, position: (f64, f64)) {
        if !self.views[self.at]
            .state
            .as_ref()
            .is_some_and(|s| s.connected)
        {
            return;
        }
        if let Err(error) = self.advance() {
            self.record_error(format!("pointer clock failed: {error}"));
            return;
        }
        let events =
            self.views[self.at]
                .interactive
                .pointer(kind, position.0 as f32, position.1 as f32);
        self.refresh_focus_epoch();
        let graph_cursor = self.views[self.at].interactive.graph_cursor();
        if graph_cursor != self.graph_cursor {
            self.graph_cursor = graph_cursor;
            let icon = match graph_cursor {
                Some(crate::graph::Cursor::Pointer) => CursorIcon::Pointer,
                Some(crate::graph::Cursor::Grabbing) => CursorIcon::Grabbing,
                Some(crate::graph::Cursor::Default) | None => CursorIcon::Default,
            };
            let result = self
                .pointer
                .as_ref()
                .map(|(_, pointer)| pointer.set_cursor(&self._connection, icon));
            if let Some(Err(error)) = result {
                self.record_error(format!("Cannot set pointer cursor: {error}"));
            }
        }
        if let Some(hover) = events
            .iter()
            .rev()
            .find(|event| matches!(event.event.as_str(), "hover_enter" | "hover_leave"))
        {
            let icon = if hover.event == "hover_enter" {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            };
            let result = self
                .pointer
                .as_ref()
                .map(|(_, pointer)| pointer.set_cursor(&self._connection, icon));
            if let Some(Err(error)) = result {
                self.record_error(format!("Cannot set pointer cursor: {error}"));
            }
        }
        self.relay(events, position);
        if self.views[self.at].interactive.take_damage() || self.views[self.at].animating() {
            self.redraw();
        }
    }

    fn scroll_event(&mut self, position: (f64, f64), delta: [f64; 2], steps: [f64; 2]) {
        self.at = guests::view_at(&self.views, position);
        let state = self.views[self.at]
            .state
            .clone()
            .filter(|state| state.connected);
        let rendered = state.as_deref().map(Rendered::of);
        let (key, extra) = match wheel(
            &mut self.views[self.at].interactive,
            rendered.as_ref(),
            position,
            delta,
            steps,
        ) {
            Wheel::Scrolled => {
                // Content moved under a stationary pointer, so hover may change.
                self.pointer_event(PointerKind::Move, position);
                if self
                    .views
                    .iter_mut()
                    .any(|view| view.interactive.take_damage())
                {
                    self.redraw();
                }
                return;
            }
            Wheel::Relay { key, extra } => (key, extra),
            Wheel::Ignored => return,
        };
        let Some(state) = state else {
            return;
        };
        if !self
            .channel_listener
            .send_input_event(&state, &key, "scroll", position, &extra)
        {
            self.record_error(format!("scroll for {key} not delivered"));
        }
    }
}

impl Visible {
    fn size_buffer(&mut self, scale: f32) {
        (self.config.width, self.config.height) =
            self.buffer
                .apply(self.role.wl_surface(), self.logical, scale);
    }
}

impl ScaleHandler for Stage {
    fn preferred_scale(
        &mut self,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        scale: f32,
    ) {
        if scale != self.scale
            && self
                .visible
                .as_ref()
                .is_some_and(|v| v.role.wl_surface() == surface)
        {
            self.scale = scale;
            self.apply_scale();
            self.send_viewport();
            self.draw();
        }
    }
}

impl CompositorHandler for Stage {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if self.visible.as_ref().is_some_and(|v| !v.buffer.exact()) {
            self.preferred_scale(qh, surface, factor.clamp(1, 8) as f32);
        }
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.flush_motion();
        self.frame_pending = false;
        if !self.redraw_wanted && !self.views.iter().any(View::animating) {
            return;
        }
        if let Err(error) = self.advance() {
            self.record_error(format!("frame clock failed: {error}"));
        }
        self.draw();
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for Stage {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if self.reservation.closed(layer) {
            return;
        }
        if self
            .visible
            .as_ref()
            .is_some_and(|visible| visible.role.wl_surface() == layer.wl_surface())
        {
            self.hide();
        }
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        config: LayerSurfaceConfigure,
        _: u32,
    ) {
        if self.reservation.configure(layer) {
            return;
        }
        if self
            .visible
            .as_ref()
            .is_some_and(|visible| visible.role.wl_surface() == layer.wl_surface())
        {
            self.configure_surface(config.new_size);
        }
    }
}

impl WindowHandler for Stage {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        if self
            .visible
            .as_ref()
            .is_some_and(|visible| visible.role.wl_surface() == window.wl_surface())
        {
            self.hide();
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        window: &Window,
        config: WindowConfigure,
        _: u32,
    ) {
        if self
            .visible
            .as_ref()
            .is_some_and(|visible| visible.role.wl_surface() == window.wl_surface())
        {
            self.configure_surface((
                config.new_size.0.map_or(0, |v| v.get()),
                config.new_size.1.map_or(0, |v| v.get()),
            ));
        }
    }
}

impl OutputHandler for Stage {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ProvidesRegistryState for Stage {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

impl SeatHandler for Stage {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.add_data_device(qh, &seat);
    }
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        self.add_data_device(qh, &seat);
        match capability {
            Capability::Pointer if self.pointer.is_none() => {
                let surface = self.compositor.create_surface(qh);
                match self.seats.get_pointer_with_theme(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    surface,
                    ThemeSpec::System,
                ) {
                    Ok(pointer) => self.pointer = Some((seat, pointer)),
                    Err(error) => self.record_error(format!("Cannot create pointer: {error}")),
                }
            }
            Capability::Keyboard if self.keyboard.is_none() => {
                match self.seats.get_keyboard(qh, &seat, None) {
                    Ok(keyboard) => self.keyboard = Some((seat, keyboard)),
                    Err(error) => self.record_error(format!("Cannot create keyboard: {error}")),
                }
            }
            _ => {}
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Pointer => self.remove_pointer(&seat),
            Capability::Keyboard => self.remove_keyboard(&seat),
            _ => {}
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.remove_pointer(&seat);
        self.remove_keyboard(&seat);
        if self
            .data_device
            .as_ref()
            .is_some_and(|(owner, _)| owner == &seat)
        {
            self.data_device = None;
        }
    }
}

impl Stage {
    fn remove_pointer(&mut self, seat: &wl_seat::WlSeat) {
        if self
            .pointer
            .as_ref()
            .is_some_and(|(owner, _)| owner == seat)
        {
            if let Some((_, pointer)) = self.pointer.take() {
                drop(pointer);
            }
            self.pointer_event(PointerKind::Leave, (0.0, 0.0));
        }
    }
    fn remove_keyboard(&mut self, seat: &wl_seat::WlSeat) {
        if self
            .keyboard
            .as_ref()
            .is_some_and(|(owner, _)| owner == seat)
        {
            if let Some((_, keyboard)) = self.keyboard.take() {
                keyboard.release();
            }
            self.repeater.clear();
            self.invalidate_focus_epoch();
        }
    }

    fn add_data_device(&mut self, qh: &QueueHandle<Self>, seat: &wl_seat::WlSeat) {
        if self.data_device.is_none()
            && let Some(manager) = &self.data_device_manager
        {
            self.data_device = Some((seat.clone(), manager.get_data_device(qh, seat)));
        }
    }
}

impl PointerHandler for Stage {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if !self
                .visible
                .as_ref()
                .is_some_and(|v| &event.surface == v.role.wl_surface())
            {
                continue;
            }
            if matches!(event.kind, PointerEventKind::Motion { .. }) && self.frame_pending {
                self.motion = Some(event.position);
                continue;
            }
            self.flush_motion();
            if let PointerEventKind::Axis {
                horizontal,
                vertical,
                ..
            } = event.kind
            {
                let steps = |axis: smithay_client_toolkit::seat::pointer::AxisScroll| {
                    if axis.value120 != 0 {
                        f64::from(axis.value120) / 120.0
                    } else {
                        f64::from(axis.discrete)
                    }
                };
                self.scroll_event(
                    event.position,
                    [horizontal.absolute, vertical.absolute],
                    [steps(horizontal), steps(vertical)],
                );
                continue;
            }
            if matches!(event.kind, PointerEventKind::Enter { .. }) {
                self.pointer_inside = true;
                self.graph_cursor = None;
                let result = self
                    .pointer
                    .as_ref()
                    .map(|(_, pointer)| pointer.set_cursor(conn, CursorIcon::Default));
                if let Some(Err(error)) = result {
                    self.record_error(format!("Cannot set pointer cursor: {error}"));
                }
            }
            if matches!(event.kind, PointerEventKind::Release { button: 0x111, .. }) {
                self.context_event(event.position);
                continue;
            }
            let kind = match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    Some(PointerKind::Move)
                }
                PointerEventKind::Press { button: 0x110, .. } => Some(PointerKind::Press),
                PointerEventKind::Release { button: 0x110, .. } => Some(PointerKind::Release),
                PointerEventKind::Leave { .. } => {
                    self.pointer_inside = false;
                    Some(PointerKind::Leave)
                }
                _ => None,
            };
            if let Some(kind) = kind {
                self.pointer_event(kind, event.position);
            }
        }
    }
}

impl Stage {
    fn context_event(&mut self, (x, y): (f64, f64)) {
        self.at = guests::view_at(&self.views, (x, y));
        let Some(state) = self.views[self.at]
            .state
            .as_ref()
            .filter(|state| state.connected)
        else {
            return;
        };
        if let Some(key) = self.views[self.at].interactive.input_at(x as f32, y as f32)
            && !self.channel_listener.send_input(
                &state.channel,
                state.epoch,
                state.seq,
                &key,
                "context",
                x,
                y,
            )
        {
            self.record_error(format!("Input delivery unavailable for {key}"));
        }
    }
}

impl KeyboardHandler for Stage {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.invalidate_focus_epoch();
        self.keyboard_inside = true;
        self.apply_input_region();
        self.redraw();
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.repeater.clear();
        self.invalidate_focus_epoch();
        self.keyboard_inside = false;
    }
    fn press_key(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.route_keys();
        if self.is_visible()
            && self.modifiers.ctrl
            && !self.modifiers.alt
            && !self.modifiers.logo
            && matches!(event.keysym, Keysym::c | Keysym::C | Keysym::x | Keysym::X)
        {
            self.repeater.clear();
            self.copy_selection(qh, serial, matches!(event.keysym, Keysym::x | Keysym::X));
            return;
        }
        if !is_paste_shortcut(event.keysym, &self.modifiers)
            && translate(event.keysym, event.utf8.as_deref(), &self.modifiers, false)
                != KeyAction::Ignore
        {
            self.repeater.press(
                HeldKey {
                    raw_code: event.raw_code,
                    keysym: event.keysym,
                    utf8: event.utf8.clone(),
                },
                Instant::now(),
            );
        }
        self.key(event, false);
    }
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.repeater.release(event.raw_code);
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        self.modifiers = modifiers;
    }
    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        info: RepeatInfo,
    ) {
        self.repeater.set_info(match info {
            RepeatInfo::Repeat { rate, delay } => Some((rate.get(), delay)),
            RepeatInfo::Disable => None,
        });
    }
}

impl DataDeviceHandler for Stage {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
        _: f64,
        _: f64,
        _: &wl_surface::WlSurface,
    ) {
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_device::WlDataDevice) {}

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
        _: f64,
        _: f64,
    ) {
    }

    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
    ) {
    }

    fn drop_performed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
    ) {
    }
}

impl DataOfferHandler for Stage {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

impl DataSourceHandler for Stage {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_source::WlDataSource,
        _: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &wl_data_source::WlDataSource,
        mime: String,
        pipe: WritePipe,
    ) {
        if matches!(mime.as_str(), "text/plain;charset=utf-8" | "text/plain")
            && let Some((owned, text)) = &self.clipboard_source
            && owned.inner() == source
            && let Err(error) = self.clipboard.send_text(pipe, text.clone())
        {
            self.record_error(format!("Cannot send clipboard selection: {error}"));
        }
    }

    fn cancelled(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &wl_data_source::WlDataSource,
    ) {
        if self
            .clipboard_source
            .as_ref()
            .is_some_and(|(owned, _)| owned.inner() == source)
        {
            self.clipboard_source = None;
        }
    }

    fn dnd_dropped(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_source::WlDataSource,
    ) {
    }

    fn dnd_finished(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_source::WlDataSource,
    ) {
    }

    fn action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_source::WlDataSource,
        _: DndAction,
    ) {
    }
}

delegate_compositor!(Stage);
delegate_data_device!(Stage);
delegate_layer!(Stage);
delegate_xdg_shell!(Stage);
delegate_xdg_window!(Stage);
delegate_output!(Stage);
delegate_registry!(Stage);
delegate_seat!(Stage);
delegate_pointer!(Stage);
delegate_keyboard!(Stage);
delegate_shm!(Stage);
crate::delegate_output_scaling!(Stage);

impl ShmHandler for Stage {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

/// Shows the overlay until it exits; true when Escape closed it.
pub fn run(options: StageOptions) -> Result<bool> {
    prepare_socket(&options.channel_socket)?;
    let shutdown = Shutdown::new()?;
    let channel_listener =
        ChannelListener::bind_with_assets(&options.channel_socket, options.assets.clone())?;
    let control = ControlServer::bind(&options.control_socket)?;
    let conn = Connection::connect_to_env().context("Cannot connect to Wayland")?;
    let (globals, mut events) = registry_queue_init(&conn)?;
    let qh = events.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let shell = LayerShell::bind(&globals, &qh).ok();
    let xdg_shell = XdgShell::bind(&globals, &qh).ok();
    match &options.presentation {
        Presentation::Overlay => ensure!(shell.is_some(), "Compositor has no layer-shell"),
        Presentation::Window {
            size,
            title,
            min_size,
        } => {
            ensure!(xdg_shell.is_some(), "Compositor has no xdg-shell");
            ensure!(
                (1..=4096).contains(&size.0) && (1..=4096).contains(&size.1),
                "Invalid window size"
            );
            ensure!(title.len() <= 256, "Window title exceeds 256 bytes");
            ensure!(
                min_size.0 > 0 && min_size.1 > 0 && min_size.0 <= size.0 && min_size.1 <= size.1,
                "Window minimum size must fit its initial size"
            );
            ensure!(
                options.monitor.is_none(),
                "Window placement belongs to the compositor"
            );
        }
    }
    let shm = Shm::bind(&globals, &qh)?;
    let data_device_manager = DataDeviceManagerState::bind(&globals, &qh).ok();
    let scaling = OutputScaling::bind(&globals, &qh);
    let instance = Gpu::instance();
    // A role-less surface selects a presentation-capable adapter without mapping anything.
    let probe = compositor.create_surface(&qh);
    let display =
        NonNull::new(conn.backend().display_ptr().cast()).context("Missing Wayland display")?;
    let window = NonNull::new(probe.id().as_ptr().cast()).context("Missing Wayland surface")?;
    // The probe surface is dropped below, before its wl_surface is destroyed.
    let probe_surface = unsafe {
        instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display)),
            raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(window)),
        })?
    };
    let gpu = Arc::new(pollster::block_on(Gpu::request(
        &instance,
        Some(&probe_surface),
    ))?);
    let mut template = probe_surface
        .get_default_config(&gpu.adapter, NOMINAL_SIZE.0, NOMINAL_SIZE.1)
        .context("No supported surface configuration")?;
    let transparent = matches!(options.presentation, Presentation::Overlay)
        && probe_surface
            .get_capabilities(&gpu.adapter)
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied);
    if transparent {
        template.alpha_mode = wgpu::CompositeAlphaMode::PreMultiplied;
    }
    drop(probe_surface);
    probe.destroy();
    let renderer = Renderer::new(&gpu, template.format);
    ensure!(
        !options.host || transparent,
        "A host stage needs a transparent overlay"
    );
    let (inspection_wake, inspection_notify) = UnixStream::pair()?;
    inspection_wake.set_nonblocking(true)?;
    inspection_notify.set_nonblocking(true)?;
    let mut stage = Stage {
        qh: qh.clone(),
        _connection: conn.clone(),
        instance,
        gpu,
        renderer,
        template,
        compositor,
        shell,
        xdg_shell,
        presentation: options.presentation,
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats: SeatState::new(&globals, &qh),
        data_device_manager,
        data_device: None,
        clipboard: Clipboard::new()?,
        clipboard_source: None,
        focus_identity: None,
        focus_epoch: 0,
        shm,
        keyboard: None,
        pointer: None,
        pointer_inside: false,
        keyboard_inside: false,
        keyboard_taken: None,
        modifiers: Modifiers::default(),
        repeater: Repeater::default(),
        visible: None,
        suspended: None,
        last_logical: None,
        scale: 1.0,
        scaling,
        channel_listener,
        control,
        channel: options.channel,
        monitor: options.monitor,
        transparent,
        host: options.host,
        views: vec![View::new(0, String::new(), options.assets.clone(), 1.0)],
        assets: options.assets,
        at: 0,
        next_view: 1,
        pointer_view: 0,
        key_view: 0,
        pressed: false,
        key_owner: None,
        forgotten: BTreeSet::new(),
        frames: 0,
        frame_pending: false,
        redraw_wanted: false,
        motion: None,
        idle_deadline: None,
        graph_cursor: None,
        last_frame: None,
        started: Instant::now(),
        errors: VecDeque::new(),
        show_waiters: Vec::new(),
        exit: false,
        exit_on_hide: options.exit_on_hide,
        escaped: false,
        under_panels: options.under_panels,
        show_with_scene: options.show_with_scene,
        inspection: None,
        inspection_wake,
        inspection_notify,
        reservation: reserve::Reservation::default(),
    };
    stage.repeater.set_info(Some((25, 600)));
    events.roundtrip(&mut stage)?;
    events.roundtrip(&mut stage)?;
    eprintln!(
        "stage_ready channel={} control={}",
        stage.channel,
        options.control_socket.display()
    );
    if options.start_visible {
        stage.show(None)?;
    }
    while !stage.exit {
        events.dispatch_pending(&mut stage)?;
        stage.apply_channels()?;
        stage.finish_clipboard();
        stage.finish_inspection();
        stage.control();
        if stage.exit {
            break;
        }
        stage.fire_repeats();
        stage.tick_idle();
        stage.close_overdue_guests();
        let Some(guard) = events.prepare_read() else {
            continue;
        };
        let mut interests = libc::POLLIN;
        match events.flush() {
            Ok(()) => {}
            Err(wayland_client::backend::WaylandError::Io(error))
                if error.kind() == io::ErrorKind::WouldBlock =>
            {
                interests |= libc::POLLOUT
            }
            Err(error) => return Err(error.into()),
        }
        let mut fds = [
            libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: interests,
                revents: 0,
            },
            libc::pollfd {
                fd: shutdown.read_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stage.channel_listener.update_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stage.control.update_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stage.inspection_wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stage.clipboard.wake_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let deadline = stage
            .repeater
            .deadline()
            .into_iter()
            .chain(stage.idle_deadline)
            .chain(stage.leave_deadline())
            .min();
        let timeout = deadline.map_or(-1, |at| {
            at.saturating_duration_since(Instant::now())
                .as_millis()
                .min(1000) as i32
                + 1
        });
        // The prepared Wayland read and both listeners own these descriptors through poll.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[1].revents & libc::POLLIN != 0 {
            break;
        }
        ensure!(
            fds.iter()
                .all(|fd| fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0),
            "Wayland or update channel disconnected"
        );
        if fds[0].revents & libc::POLLIN != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    eprintln!("stage_frames={}", stage.frames);
    Ok(stage.escaped && stage.exit)
}

/// Offline render of v2 keyed nodes to a PNG, for smoke tests without a compositor.
pub fn snapshot_nodes(nodes: &[Value], size: (u32, u32), scale: f32, path: &Path) -> Result<Value> {
    snapshot_scrolled(nodes, size, scale, &[], None, None, path)
}

/// [`snapshot_nodes`] with scroll containers moved to `(key, pixels)` offsets first, the
/// label of the node `tooltip` showing and asset images read from `assets`.
pub fn snapshot_scrolled(
    nodes: &[Value],
    size: (u32, u32),
    scale: f32,
    scrolls: &[(String, f32)],
    tooltip: Option<&str>,
    assets: Option<Arc<AssetRoots>>,
    path: &Path,
) -> Result<Value> {
    ensure!(
        (1..=4096).contains(&size.0)
            && (1..=4096).contains(&size.1)
            && (1.0..=4.0).contains(&scale),
        "Snapshot size must be 1..4096 and scale 1..4"
    );
    if let Some(roots) = assets.as_deref() {
        let waker: Waker = Arc::new(|| {});
        let started = Instant::now();
        while matches!(
            validate_nodes_with(nodes, Some(roots), &waker)?,
            Validated::Held
        ) {
            ensure!(
                started.elapsed() < Duration::from_secs(30),
                "Assets took longer than 30 s to decode"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let mut scene = InteractiveScene::with_assets(assets);
    scene.set_scale(scale);
    scene.apply(nodes)?;
    scene.settle();
    for (key, pixels) in scrolls {
        ensure!(
            scene.scroll_to(key, *pixels),
            "No scroll container {key} in the nodes"
        );
    }
    scene.set_room([size.0 as f32, size.1 as f32]);
    if let Some(key) = tooltip {
        ensure!(scene.show_tooltip(key), "No tooltip on {key} in the nodes");
    }
    let (width, height) = physical(size, scale);
    let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
    let pixels = render::offscreen(&gpu, &scene.scene()?, width, height)?;
    write_png_private(path, width, height, &pixels)?;
    Ok(
        json!({"path":path,"width":width,"height":height,"nonblank_pixels":nonblank_pixels(&pixels)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, shift: bool) -> Modifiers {
        Modifiers {
            ctrl,
            shift,
            ..Default::default()
        }
    }

    #[test]
    fn commands_parse_and_reject_bad_input() -> Result<()> {
        assert_eq!(
            Command::parse(&json!({"command":"show","output":"DP-1"}))?,
            Command::Show {
                output: Some("DP-1".into())
            }
        );
        assert_eq!(Command::parse(&json!({"command":"hide"}))?, Command::Hide);
        assert_eq!(
            Command::parse(&json!({"command":"suspend"}))?,
            Command::Suspend
        );
        assert!(Command::parse(&json!({"command":"resume"})).is_err());
        assert!(Command::parse(&json!({"command":"resume","token":"stale"})).is_err());
        let token = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            Command::parse(&json!({"command":"resume","token":token}))?,
            Command::Resume {
                token: token.into()
            }
        );
        assert!(Command::parse(&json!({"command":"hide","output":"DP-1"})).is_err());
        assert!(Command::parse(&json!({"command":"nope"})).is_err());
        assert!(Command::parse(&json!({"command":"show","output":7})).is_err());
        assert!(Command::parse(&json!({"command":"inspect","png":"relative.png"})).is_err());
        assert!(Command::parse(&json!({"command":"inspect","png":"/tmp/x.txt"})).is_err());
        assert!(
            Command::parse(&json!({"command":"inspect","png":"/nonexistent-dir/x.png"})).is_err()
        );
        assert!(Command::parse(&json!({"command":"inspect","png":"/tmp/x.png"})).is_ok());
        Ok(())
    }

    #[test]
    fn input_rects_clamp_cap_and_reject_bad_values() {
        let data = json!({"input_region": [[-10, -10, 30, 30], [90, 90, 50, 50], [0, 0, 0, 5], [0, 0, "x", 5], [1, 2, 3]]});
        assert_eq!(
            input_rects(Some(&data), (100, 100)),
            Some(vec![[0, 0, 20, 20], [90, 90, 10, 10]])
        );
        let many: Vec<Value> = (0..300).map(|_| json!([0, 0, 1, 1])).collect();
        let data = json!({"input_region": many});
        assert_eq!(
            input_rects(Some(&data), (10, 10)).map(|rects| rects.len()),
            Some(256)
        );
        let all_bad = json!({"input_region": [[0, 0, 0, 0]]});
        assert_eq!(input_rects(Some(&all_bad), (10, 10)), None);
    }

    #[test]
    fn input_region_none_passes_through_without_keyboard() {
        assert!(follows_nodes(Some(&json!({"input_region": "nodes"}))));
        assert!(!follows_nodes(Some(&json!({"input_region": "none"}))));
        assert!(!follows_nodes(None));
        let rects = input_rects(Some(&json!({"input_region": "none"})), (10, 10));
        assert_eq!(rects, Some(Vec::new()));
        assert_eq!(
            keyboard_for(None, rects.as_ref()),
            KeyboardInteractivity::None
        );
        assert_eq!(keyboard_for(None, None), KeyboardInteractivity::Exclusive);
        assert_eq!(
            keyboard_for(None, Some(&vec![[0, 0, 1, 1]])),
            KeyboardInteractivity::OnDemand
        );
        assert_eq!(
            keyboard_for(
                Some(&json!({"keyboard": "none"})),
                Some(&vec![[0, 0, 1, 1]])
            ),
            KeyboardInteractivity::None
        );
    }

    #[test]
    fn escape_hides_once_and_tab_cycles_focus() {
        assert_eq!(
            translate(Keysym::Escape, None, &mods(false, false), false),
            KeyAction::Hide
        );
        assert_eq!(
            translate(Keysym::Escape, None, &mods(false, false), true),
            KeyAction::Ignore
        );
        assert_eq!(
            translate(Keysym::Tab, None, &mods(false, false), false),
            KeyAction::Focus { reverse: false }
        );
        assert_eq!(
            translate(Keysym::Tab, None, &mods(false, true), false),
            KeyAction::Focus { reverse: true }
        );
        assert_eq!(
            translate(Keysym::ISO_Left_Tab, None, &mods(false, true), false),
            KeyAction::Focus { reverse: true }
        );
    }

    #[test]
    fn text_and_named_keys_are_distinguished() {
        let plain = mods(false, false);
        assert_eq!(
            translate(Keysym::a, Some("a"), &plain, false),
            KeyAction::Text("a".into())
        );
        assert_eq!(
            translate(Keysym::space, Some(" "), &plain, false),
            KeyAction::Text(" ".into())
        );
        assert_eq!(
            translate(Keysym::Return, Some("\r"), &plain, false),
            KeyAction::Press("Return".into())
        );
        assert_eq!(
            translate(Keysym::BackSpace, Some("\u{8}"), &plain, false),
            KeyAction::Press("BackSpace".into())
        );
        assert_eq!(
            translate(Keysym::Shift_L, None, &plain, false),
            KeyAction::Ignore
        );
        assert_eq!(
            translate(Keysym::a, Some("\u{1}"), &mods(true, false), false),
            KeyAction::Press("a".into())
        );
        assert_eq!(translate(Keysym::a, None, &plain, false), KeyAction::Ignore);
        assert_eq!(
            translate_for_role(Keysym::space, Some(" "), &plain, false, InputRole::Button),
            KeyAction::Press("space".into())
        );
        assert_eq!(
            translate_for_role(Keysym::space, Some(" "), &plain, false, InputRole::Generic),
            KeyAction::Text(" ".into())
        );
    }

    #[test]
    fn repeater_waits_for_the_delay_then_ticks_at_the_rate() {
        let mut repeater = Repeater::default();
        let start = Instant::now();
        let key = HeldKey {
            raw_code: 14,
            keysym: Keysym::BackSpace,
            utf8: None,
        };
        repeater.press(key.clone(), start);
        assert!(repeater.deadline().is_none(), "no repeat info, no repeat");
        repeater.set_info(Some((10, 500)));
        repeater.press(key, start);
        assert!(repeater.due(start + Duration::from_millis(499)).is_empty());
        assert_eq!(repeater.due(start + Duration::from_millis(500)).len(), 1);
        assert_eq!(repeater.due(start + Duration::from_millis(720)).len(), 2);
        repeater.release(99);
        assert!(repeater.deadline().is_some());
        repeater.release(14);
        assert!(repeater.deadline().is_none());
    }

    #[test]
    fn hidden_overlay_claims_no_presented_frame() {
        let frame = Rendered {
            channel: "stage".into(),
            epoch: 1,
            seq: 2,
            generation: Some("g".into()),
            revision: Some(3),
        };
        assert_eq!(presented_claim(false, Some(&frame)), Value::Null);
        assert_eq!(presented_claim(true, None), Value::Null);
        assert_eq!(presented_claim(true, Some(&frame))["seq"], 2);
    }

    #[test]
    fn control_socket_round_trips_and_cleans_up() -> Result<()> {
        let directory =
            std::env::temp_dir().join(format!("hearth-stage-test-{}", std::process::id()));
        fs::create_dir_all(&directory)?;
        fs::set_permissions(
            &directory,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )?;
        let path = directory.join("control.sock");
        {
            let server = ControlServer::bind(&path)?;
            assert!(
                ControlServer::bind(&path).is_err(),
                "a live socket is not replaced"
            );
            let client_path = path.clone();
            let client = thread::spawn(move || request(&client_path, &json!({"command":"status"})));
            let deadline = Instant::now() + Duration::from_secs(5);
            let requests = loop {
                let taken = server.take();
                if !taken.is_empty() || Instant::now() > deadline {
                    break taken;
                }
                thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].command, Command::Status);
            requests[0].reply.send(json!({"ok":true,"visible":false}))?;
            let reply = client
                .join()
                .map_err(|_| anyhow::anyhow!("client panicked"))??;
            assert_eq!(reply["visible"], false);
            let bad = request(&path, &json!({"command":"explode"}))?;
            assert_eq!(bad["ok"], false);

            let client_path = path.clone();
            let client = thread::spawn(move || request(&client_path, &json!({"command":"status"})));
            while server.queue.lock().is_ok_and(|q| q.requests.is_empty()) {
                assert!(Instant::now() < deadline, "the request never arrived");
                thread::sleep(Duration::from_millis(5));
            }
            let closing = Instant::now();
            drop(server);
            assert!(
                closing.elapsed() < Duration::from_secs(2),
                "an unanswered request must not hold up the exit"
            );
            let reply = client
                .join()
                .map_err(|_| anyhow::anyhow!("client panicked"))??;
            assert_eq!(reply["ok"], false);
        }
        assert!(!path.exists(), "dropping the server removes its socket");
        fs::remove_dir_all(&directory)?;
        Ok(())
    }

    #[test]
    fn stale_sockets_are_replaced_but_files_are_not() -> Result<()> {
        let directory =
            std::env::temp_dir().join(format!("hearth-stage-stale-{}", std::process::id()));
        fs::create_dir_all(&directory)?;
        let stale = directory.join("stale.sock");
        drop(UnixListener::bind(&stale)?);
        assert!(stale.exists());
        prepare_socket(&stale)?;
        assert!(!stale.exists());
        let file = directory.join("file");
        fs::write(&file, b"x")?;
        assert!(prepare_socket(&file).is_err());
        fs::remove_dir_all(&directory)?;
        Ok(())
    }

    fn wheel_scene() -> Result<InteractiveScene> {
        let mut nodes = vec![
            json!({"key":"panel","kind":"group","bounds":[0,0,100,100],"layout":{}}),
            json!({"key":"list","kind":"group","parent":"panel",
                   "layout":{"overflow":"scroll","grow":1}}),
        ];
        nodes.extend((0..6).map(|i| {
            json!({"key":format!("r{i}"),"kind":"rect","parent":"list","input":true,
                   "layout":{"height":30}})
        }));
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        Ok(scene)
    }

    fn rendered() -> Rendered {
        Rendered {
            channel: "stage".into(),
            epoch: 1,
            seq: 2,
            generation: Some("g".into()),
            revision: Some(3),
        }
    }

    #[test]
    fn wheel_relays_only_when_nothing_scrolls_and_a_producer_is_connected() -> Result<()> {
        let mut scene = wheel_scene()?;
        let at = (10.0, 10.0);
        assert_eq!(
            wheel(&mut scene, None, at, [0.0, -30.0], [0.0, -1.0]),
            Wheel::Ignored,
            "at the top, scrolling up moves nothing"
        );
        let Wheel::Relay { key, extra } =
            wheel(&mut scene, Some(&rendered()), at, [0.0, -30.0], [0.0, -1.0])
        else {
            panic!("an unconsumed wheel is relayed");
        };
        assert_eq!(key, "r0");
        assert_eq!(extra["generation"], "g");
        assert_eq!(extra["revision"], 3);
        assert_eq!(extra["delta_y"], -30.0);
        assert_eq!(extra["steps_y"], -1.0);
        assert_eq!(
            wheel(
                &mut scene,
                Some(&rendered()),
                (10.0, 150.0),
                [0.0, -30.0],
                [0.0, -1.0]
            ),
            Wheel::Ignored,
            "no input node under the pointer"
        );
        Ok(())
    }
}
