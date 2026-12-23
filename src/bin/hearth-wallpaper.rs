//! Paints the selected wallpaper on every output's background layer.

use anyhow::{Context, Result, bail};
use hearth::{config::Overlay, wallpaper};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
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
};
use wayland_client::{
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm, wl_surface},
};

const USAGE: &str =
    "hearth-wallpaper [--config DIR] [--fallback-selection FILE] [run] | set IMAGE | get | serve";

static FALLBACK: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

fn current(file: &Path) -> Option<PathBuf> {
    wallpaper::current_selection(file, FALLBACK.get().and_then(|path| path.as_deref()))
}

/// Removes the config flags from `arguments`, records the fallback selection and
/// returns the configured overlays.
fn configure(arguments: &mut Vec<String>) -> Result<Vec<Result<Overlay>>> {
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
    let config = hearth::config::Config::resolve(config.as_deref())?;
    let _ = FALLBACK.set(fallback.or(config.settings()?.wallpaper_fallback));
    Ok(config
        .wallpaper_overlays()
        .unwrap_or_else(|error| vec![Err(error)]))
}
/// How often the selection file is re-read.
const POLL_MS: i32 = 1000;

struct Surface {
    output: wl_output::WlOutput,
    layer: LayerSurface,
    size: (u32, u32),
    scale: i32,
    configured: bool,
    drawn: Option<(Option<PathBuf>, u32, u32)>,
    buffer: Option<Buffer>,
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
}

impl Wallpapers {
    fn composite(&mut self, pixels: &mut [u8], output: Option<&str>, size: (u32, u32), scale: u32) {
        let (width, height) = size;
        for slot in &mut self.overlays {
            let Some(overlay) = slot.as_ref().filter(|overlay| overlay.covers(output)) else {
                continue;
            };
            let overlay_width = overlay.width * scale;
            match wallpaper::render_overlay(&overlay.image, overlay_width, height) {
                Ok(art) => {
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
        layer.set_size(0, 0);
        layer.wl_surface().set_buffer_scale(scale);
        layer.commit();
        self.surfaces.push(Surface {
            output,
            layer,
            size: (0, 0),
            scale,
            configured: false,
            drawn: None,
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
        let target = (selection.clone(), width, height);
        if surface.drawn.as_ref() == Some(&target) {
            return;
        }
        let output = surface.output.clone();
        let mut pixels = selection
            .as_deref()
            .map(|image| wallpaper::render(image, width, height))
            .unwrap_or_else(|| Ok(wallpaper::fill(width, height)))
            .unwrap_or_else(|error| {
                eprintln!("hearth-wallpaper: {error:#}");
                wallpaper::fill(width, height)
            });
        let name = self.outputs.info(&output).and_then(|info| info.name);
        self.composite(&mut pixels, name.as_deref(), (width, height), scale);
        let Some(surface) = self.surfaces.get_mut(index) else {
            return;
        };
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
                return;
            }
        };
        let Some(destination) = canvas.get_mut(..pixels.len()) else {
            eprintln!("hearth-wallpaper: buffer smaller than a {width}x{height} wallpaper");
            return;
        };
        destination.copy_from_slice(&pixels);
        let wl_surface = surface.layer.wl_surface();
        wl_surface.set_buffer_scale(surface.scale);
        if let Err(error) = buffer.attach_to(wl_surface) {
            eprintln!("hearth-wallpaper: cannot attach buffer: {error}");
            return;
        }
        wl_surface.damage_buffer(0, 0, width as i32, height as i32);
        surface.layer.commit();
        surface.buffer = Some(buffer);
        surface.drawn = Some(target);
    }

    fn draw_all(&mut self) {
        for index in 0..self.surfaces.len() {
            self.draw(index);
        }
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
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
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

fn run(selection_file: &Path, overlays: Vec<Result<Overlay>>) -> Result<()> {
    let overlays = overlays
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
        overlays,
    };
    events.roundtrip(&mut state)?;
    let outputs: Vec<_> = state.outputs.outputs().collect();
    for output in outputs {
        state.add_output(&qh, output);
    }
    loop {
        events.dispatch_pending(&mut state)?;
        let selection = current(selection_file);
        if selection != state.selection {
            state.selection = selection;
            state.draw_all();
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
        let ready = unsafe { libc::poll(&mut fd, 1, POLL_MS) };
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
        .and_then(|overlays| Ok((wallpaper::selection_file()?, overlays)))
        .and_then(|(file, overlays)| {
            match arguments
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                [] | ["run"] => run(&file, overlays),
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
