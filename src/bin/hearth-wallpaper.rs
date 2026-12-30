//! Paints the selected wallpaper on every output's background layer, and runs
//! the video wallpaper in place of it.

use anyhow::{Context, Result, bail};
use hearth::{
    config::Overlay,
    scene::Tone,
    wallpaper::{self, video},
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use std::{
    io::{self, BufRead, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm, wl_surface},
};

const USAGE: &str = "hearth-wallpaper [--config DIR] [--fallback-selection FILE] [--transition MS] [--video-settings FILE] [--video-pointer POINTER] [run] | set IMAGE | get | serve";

static FALLBACK: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

fn current(file: &Path) -> Option<PathBuf> {
    wallpaper::current_selection(file, FALLBACK.get().and_then(|path| path.as_deref()))
}

struct Flags {
    overlays: Vec<Result<Overlay>>,
    transition: Duration,
    video: Option<video::Source>,
}

/// Removes the flags from `arguments` and records the fallback selection.
fn configure(arguments: &mut Vec<String>) -> Result<Flags> {
    let mut take = |flag: &str| -> Result<Option<PathBuf>> {
        let Some(at) = arguments.iter().position(|argument| argument == flag) else {
            return Ok(None);
        };
        anyhow::ensure!(at + 1 < arguments.len(), "{flag} needs a value");
        let value = arguments.remove(at + 1);
        arguments.remove(at);
        Ok(Some(value.into()))
    };
    let config = take("--config")?;
    let fallback = take("--fallback-selection")?;
    let video_settings = take("--video-settings")?;
    let video_pointer = match take("--video-pointer")? {
        Some(value) => value
            .into_os_string()
            .into_string()
            .ok()
            .context("--video-pointer is not UTF-8")?,
        None => String::new(),
    };
    let video = video_settings.map(|file| video::Source::new(file, video_pointer));
    let transition = match take("--transition")? {
        Some(value) => Duration::from_millis(
            value
                .to_str()
                .and_then(|text| text.parse().ok())
                .context("--transition needs milliseconds")?,
        )
        .min(wallpaper::MAX_TRANSITION),
        None => wallpaper::DEFAULT_TRANSITION,
    };
    let config = hearth::config::Config::resolve(config.as_deref())?;
    let _ = FALLBACK.set(fallback.or(config.settings()?.wallpaper_fallback));
    let overlays = config
        .wallpaper_overlays()
        .unwrap_or_else(|error| vec![Err(error)]);
    Ok(Flags {
        overlays,
        transition,
        video,
    })
}
/// How often the selection file is re-read.
const POLL_MS: i32 = 1000;
/// How often the video player is looked after.
const VIDEO_POLL_MS: i32 = 250;
/// Lets a burst of output changes end before the player is restarted.
const OUTPUT_SETTLE: Duration = Duration::from_millis(1500);

struct Surface {
    output: wl_output::WlOutput,
    layer: LayerSurface,
    size: (u32, u32),
    scale: i32,
    configured: bool,
    /// A video plays here: the surface is on the bottom layer, clear but for
    /// the overlays.
    video: bool,
    drawn: Option<Drawn>,
    /// The image of `drawn`, which a running fade ends on.
    shown: Option<Vec<u8>>,
    fade: Option<Fade>,
    frame_pending: bool,
    buffer: Option<Buffer>,
}

struct Fade {
    from: Vec<u8>,
    started: Instant,
}

#[derive(PartialEq)]
struct Drawn {
    selection: Option<PathBuf>,
    tones: Vec<Option<Tone>>,
    width: u32,
    height: u32,
    video: bool,
}

struct Wallpapers {
    registry: RegistryState,
    outputs: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    surfaces: Vec<Surface>,
    selection: Option<PathBuf>,
    /// A slot empties once its overlay fails, so it is reported only once.
    overlays: Vec<Option<Overlay>>,
    /// The tone of each overlay.
    tones: Vec<Option<Tone>>,
    transition: Duration,
    qh: QueueHandle<Self>,
}

fn read_tones(overlays: &[Option<Overlay>]) -> Vec<Option<Tone>> {
    overlays
        .iter()
        .map(|slot| wallpaper::read_tone(slot.as_ref()?.tone.as_deref()?))
        .collect()
}

impl Wallpapers {
    fn composite(&mut self, pixels: &mut [u8], output: Option<&str>, size: (u32, u32), scale: u32) {
        let (width, height) = size;
        for (slot, tone) in self.overlays.iter_mut().zip(&self.tones) {
            let Some(overlay) = slot.as_ref().filter(|overlay| overlay.covers(output)) else {
                continue;
            };
            let overlay_width = overlay.width * scale;
            match wallpaper::render_overlay(&overlay.image, overlay_width, height) {
                Ok(mut art) => {
                    if let Some(tone) = tone {
                        wallpaper::recolour(&mut art, tone);
                    }
                    let x = wallpaper::overlay_x(
                        overlay.edge,
                        i64::from(overlay.offset) * i64::from(scale),
                        overlay_width,
                        width,
                    );
                    wallpaper::blend_over(pixels, width, &art, overlay_width, x);
                }
                Err(error) => {
                    eprintln!("hearth-wallpaper: skipping overlay: {error:#}");
                    *slot = None;
                }
            }
        }
    }

    fn add_output(&mut self, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.surfaces.iter().any(|surface| surface.output == output) {
            return;
        }
        let scale = self
            .outputs
            .info(&output)
            .map_or(1, |info| info.scale_factor.max(1));
        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Background,
            Some("hearth-wallpaper"),
            Some(&output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        // Over a video this sits above other bottom surfaces.
        match Region::new(&self.compositor) {
            Ok(region) => layer
                .wl_surface()
                .set_input_region(Some(region.wl_region())),
            Err(error) => eprintln!("hearth-wallpaper: input region: {error}"),
        }
        layer.set_size(0, 0);
        layer.wl_surface().set_buffer_scale(scale);
        layer.commit();
        self.surfaces.push(Surface {
            output,
            layer,
            size: (0, 0),
            scale,
            configured: false,
            video: false,
            drawn: None,
            shown: None,
            fade: None,
            frame_pending: false,
            buffer: None,
        });
    }

    fn draw(&mut self, index: usize) {
        let selection = self.selection.clone();
        let Some(surface) = self.surfaces.get_mut(index) else {
            return;
        };
        if !surface.configured || surface.size.0 == 0 || surface.size.1 == 0 {
            return;
        }
        let scale = surface.scale.max(1) as u32;
        let (width, height) = (surface.size.0 * scale, surface.size.1 * scale);
        let video = surface.video;
        let selection = selection.filter(|_| !video);
        let target = Drawn {
            selection: selection.clone(),
            tones: self.tones.clone(),
            width,
            height,
            video,
        };
        if surface.drawn.as_ref() == Some(&target) {
            return;
        }
        let output = surface.output.clone();
        let mut pixels = selection
            .as_deref()
            .map(|image| wallpaper::render(image, width, height))
            .unwrap_or_else(|| {
                Ok(if video {
                    vec![0; width as usize * height as usize * 4]
                } else {
                    wallpaper::fill(width, height)
                })
            })
            .unwrap_or_else(|error| {
                eprintln!("hearth-wallpaper: {error:#}");
                wallpaper::fill(width, height)
            });
        let name = self.outputs.info(&output).and_then(|info| info.name);
        self.composite(&mut pixels, name.as_deref(), (width, height), scale);
        let transition = self.transition;
        let Some(surface) = self.surfaces.get_mut(index) else {
            return;
        };
        let from = match (&surface.drawn, &surface.shown) {
            _ if transition.is_zero() || video => None,
            (Some(Drawn { video: true, .. }), _) => None,
            // The first image fades in from the background colour.
            (None, _) => selection.is_some().then(|| wallpaper::fill(width, height)),
            (Some(previous), Some(shown))
                if (previous.selection != selection || previous.tones != self.tones)
                    && shown.len() == pixels.len() =>
            {
                Some(match &surface.fade {
                    Some(fade) => {
                        let mut current = vec![0; shown.len()];
                        let weight = wallpaper::fade_weight(fade.started.elapsed(), transition);
                        wallpaper::crossfade(&mut current, &fade.from, shown, weight);
                        current
                    }
                    None => shown.clone(),
                })
            }
            _ => None,
        };
        surface.fade = from.map(|from| Fade {
            from,
            started: Instant::now(),
        });
        surface.shown = Some(pixels);
        surface.drawn = Some(target);
        self.present(index);
    }

    /// Commits the surface's image, or the current step of its fade, and asks
    /// for the next frame while the fade runs.
    fn present(&mut self, index: usize) {
        let Some(surface) = self.surfaces.get_mut(index) else {
            return;
        };
        let (Some(shown), Some(Drawn { width, height, .. })) = (&surface.shown, &surface.drawn)
        else {
            return;
        };
        let (width, height) = (*width, *height);
        let created = self.pool.create_buffer(
            width as i32,
            height as i32,
            width as i32 * 4,
            wl_shm::Format::Argb8888,
        );
        let (buffer, canvas) = match created {
            Ok(created) => created,
            Err(error) => {
                eprintln!("hearth-wallpaper: cannot allocate a {width}x{height} buffer: {error}");
                surface.drawn = None;
                return;
            }
        };
        let Some(destination) = canvas.get_mut(..shown.len()) else {
            eprintln!("hearth-wallpaper: buffer smaller than a {width}x{height} wallpaper");
            surface.drawn = None;
            return;
        };
        let weight = surface.fade.as_ref().map_or(wallpaper::FADE_STEPS, |fade| {
            wallpaper::fade_weight(fade.started.elapsed(), self.transition)
        });
        match &surface.fade {
            Some(fade) if weight < wallpaper::FADE_STEPS => {
                wallpaper::crossfade(destination, &fade.from, shown, weight);
            }
            _ => destination.copy_from_slice(shown),
        }
        let wl_surface = surface.layer.wl_surface();
        wl_surface.set_buffer_scale(surface.scale);
        if weight >= wallpaper::FADE_STEPS {
            surface.fade = None;
        } else if !surface.frame_pending {
            wl_surface.frame(&self.qh, wl_surface.clone());
            surface.frame_pending = true;
        }
        if let Err(error) = buffer.attach_to(wl_surface) {
            eprintln!("hearth-wallpaper: cannot attach buffer: {error}");
            return;
        }
        wl_surface.damage_buffer(0, 0, width as i32, height as i32);
        surface.layer.commit();
        surface.buffer = Some(buffer);
    }

    fn draw_all(&mut self) {
        for index in 0..self.surfaces.len() {
            self.draw(index);
        }
    }

    /// Moves each surface under or over the video as `shown` says.
    fn follow_video(&mut self, shown: Option<&video::Video>) {
        for index in 0..self.surfaces.len() {
            let surface = &self.surfaces[index];
            let name = self
                .outputs
                .info(&surface.output)
                .and_then(|info| info.name);
            let video = shown.is_some_and(|video| video.covers(name.as_deref()));
            if surface.video == video {
                continue;
            }
            let surface = &mut self.surfaces[index];
            surface.video = video;
            surface.layer.set_layer(if video {
                Layer::Bottom
            } else {
                Layer::Background
            });
            surface.layer.commit();
            self.draw(index);
        }
    }

    /// What a running player cannot adapt to.
    fn geometry(&self) -> Vec<String> {
        let mut outputs: Vec<_> = self
            .outputs
            .outputs()
            .filter_map(|output| self.outputs.info(&output))
            .map(|info| {
                format!(
                    "{:?}",
                    (
                        info.name,
                        info.scale_factor,
                        info.logical_position,
                        info.logical_size,
                        info.transform
                    )
                )
            })
            .collect();
        outputs.sort();
        outputs
    }
}

impl CompositorHandler for Wallpapers {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if let Some(index) = self
            .surfaces
            .iter()
            .position(|candidate| candidate.layer.wl_surface() == surface)
        {
            self.surfaces[index].scale = new_factor.max(1);
            self.draw(index);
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
    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        let Some(index) = self
            .surfaces
            .iter()
            .position(|candidate| candidate.layer.wl_surface() == surface)
        else {
            return;
        };
        self.surfaces[index].frame_pending = false;
        if self.surfaces[index].fade.is_some() {
            self.present(index);
        }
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

impl OutputHandler for Wallpapers {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.add_output(qh, output);
    }
    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let scale = self
            .outputs
            .info(&output)
            .map(|info| info.scale_factor.max(1));
        if let Some(index) = self
            .surfaces
            .iter()
            .position(|surface| surface.output == output)
            && let Some(scale) = scale
            && self.surfaces[index].scale != scale
        {
            self.surfaces[index].scale = scale;
            self.draw(index);
        }
    }
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.surfaces.retain(|surface| surface.output != output);
    }
}

impl LayerShellHandler for Wallpapers {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        self.surfaces.retain(|surface| &surface.layer != layer);
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if let Some(index) = self
            .surfaces
            .iter()
            .position(|surface| &surface.layer == layer)
        {
            let surface = &mut self.surfaces[index];
            surface.size = configure.new_size;
            surface.configured = true;
            self.draw(index);
        }
    }
}

impl ShmHandler for Wallpapers {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Wallpapers {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_compositor!(Wallpapers);
delegate_output!(Wallpapers);
delegate_layer!(Wallpapers);
delegate_shm!(Wallpapers);
delegate_registry!(Wallpapers);

fn player() -> video::Supervisor {
    let program = std::env::var_os("HEARTH_MPVPAPER").unwrap_or_else(|| "mpvpaper".into());
    let socket = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|runtime| PathBuf::from(runtime).join("hearth-video-wallpaper.sock"));
    video::Supervisor::new(program, socket)
}

fn run(selection_file: &Path, flags: Flags) -> Result<()> {
    let Flags {
        overlays,
        transition,
        video: mut source,
    } = flags;
    let overlays: Vec<_> = overlays
        .into_iter()
        .map(|overlay| {
            overlay
                .inspect_err(|error| eprintln!("hearth-wallpaper: skipping overlay: {error:#}"))
                .ok()
        })
        .collect();
    let connection = Connection::connect_to_env().context("Cannot connect to Wayland")?;
    let (globals, mut events) = registry_queue_init(&connection)?;
    let qh = events.handle();
    let shm = Shm::bind(&globals, &qh).context("Compositor has no wl_shm")?;
    let pool = SlotPool::new(4096, &shm)?;
    let mut state = Wallpapers {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        compositor: CompositorState::bind(&globals, &qh)
            .context("Compositor has no wl_compositor")?,
        layer_shell: LayerShell::bind(&globals, &qh).context("Compositor has no layer-shell")?,
        shm,
        pool,
        surfaces: Vec::new(),
        selection: current(selection_file),
        tones: read_tones(&overlays),
        overlays,
        transition,
        qh: qh.clone(),
    };
    events.roundtrip(&mut state)?;
    let outputs: Vec<_> = state.outputs.outputs().collect();
    for output in outputs {
        state.add_output(&qh, output);
    }
    let mut player = player();
    let mut geometry = state.geometry();
    let mut moved: Option<Instant> = None;
    let poll_ms = if source.is_some() {
        VIDEO_POLL_MS
    } else {
        POLL_MS
    };
    loop {
        events.dispatch_pending(&mut state)?;
        let selection = current(selection_file);
        let tones = read_tones(&state.overlays);
        if selection != state.selection || tones != state.tones {
            state.selection = selection;
            state.tones = tones;
            state.draw_all();
        }
        if let Some(source) = &mut source {
            let now = Instant::now();
            let next = state.geometry();
            if next != geometry {
                geometry = next;
                moved = Some(now);
            }
            if moved.is_some_and(|at| now.duration_since(at) >= OUTPUT_SETTLE) {
                moved = None;
                player.restart(now);
            }
            let connected: Vec<String> = state
                .outputs
                .outputs()
                .filter_map(|output| state.outputs.info(&output).and_then(|info| info.name))
                .collect();
            player.tick(source.poll_for(&connected).as_ref(), now);
            state.follow_video(player.shown(now));
        }
        events.flush()?;
        let Some(guard) = events.prepare_read() else {
            continue;
        };
        let mut fd = libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut fd, 1, poll_ms) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fd.revents & libc::POLLIN != 0 {
            guard.read()?;
        }
    }
}

fn emit(value: &serde_json::Value) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn listing(file: &Path, count: usize, truncated: bool, status: &str) -> serde_json::Value {
    let current = current(file).map(|path| path.display().to_string());
    serde_json::json!({"type": "listing", "current": current, "count": count,
                       "truncated": truncated, "status": status})
}

/// The picker's worker: one `entry` line per image with its thumbnail, then a
/// `listing`; each `{"type":"set","index":N}` request on stdin selects a
/// listed image and answers with a new `listing`.
fn serve(file: &Path) -> Result<()> {
    let directory = wallpaper::wallpaper_directory()?;
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .context("Neither XDG_CACHE_HOME nor HOME is set")?
        .join("hearth/wallpaper-thumbs");
    let (images, truncated) = wallpaper::list_images(&directory);
    let (width, height) = wallpaper::THUMB_SIZE;
    for (index, image) in images.iter().enumerate() {
        let thumb = wallpaper::thumbnail(image, &cache)
            .map(|png| {
                serde_json::json!({"width": width, "height": height,
                                   "png": hearth::image_data::base64_encode(&png)})
            })
            .unwrap_or(serde_json::Value::Null);
        let name = image
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        emit(&serde_json::json!({"type": "entry", "index": index,
                                 "path": image.display().to_string(), "name": name,
                                 "thumb": thumb}))?;
    }
    let status = if images.is_empty() {
        format!("No images in {}", directory.display())
    } else {
        "ready".to_string()
    };
    emit(&listing(file, images.len(), truncated, &status))?;
    for line in io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: serde_json::Value = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                emit(&listing(
                    file,
                    images.len(),
                    truncated,
                    &format!("Bad request: {error}"),
                ))?;
                continue;
            }
        };
        let image = (request["type"] == "set")
            .then(|| request["index"].as_u64())
            .flatten()
            .and_then(|index| images.get(usize::try_from(index).ok()?));
        let status = match image {
            Some(image) => match wallpaper::write_selection(file, image) {
                Ok(()) => "applied".to_string(),
                Err(error) => format!("Failed: {error:#}"),
            },
            None => "Unknown wallpaper".to_string(),
        };
        emit(&listing(file, images.len(), truncated, &status))?;
    }
    Ok(())
}

fn main() -> ExitCode {
    let mut arguments: Vec<String> = std::env::args().skip(1).collect();
    let result = configure(&mut arguments)
        .and_then(|flags| Ok((wallpaper::selection_file()?, flags)))
        .and_then(|(file, flags)| {
            match arguments
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                [] | ["run"] => run(&file, flags),
                ["set", image] => wallpaper::write_selection(&file, Path::new(image)),
                ["serve"] => serve(&file),
                ["get"] => {
                    match current(&file) {
                        Some(path) => println!("{}", path.display()),
                        None => bail!("No wallpaper selected"),
                    }
                    Ok(())
                }
                _ => bail!("Usage: {USAGE}"),
            }
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hearth-wallpaper: {error:#}");
            ExitCode::FAILURE
        }
    }
}
