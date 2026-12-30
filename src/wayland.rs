use std::{
    io,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
    process::{Child, Command},
    ptr::NonNull,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm,
    output::{OutputData, OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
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
    },
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_output, wl_pointer, wl_seat, wl_surface},
};

use crate::{
    animation::Seconds,
    animation_demo::Demo,
    bar_runtime::BarRuntime,
    bar_status::BarStatus,
    gpu::Gpu,
    liveness::{self, Appearance, Heartbeat, Liveness},
    output_scale::{OutputScaling, ScaleHandler, SurfaceScale},
    owner::{CommandRequest, OwnerActions},
    owner_panel::{self, OwnerButton},
    panel::{self, Panel},
    protocol::{Snapshot, SnapshotListener, SnapshotStore},
    render::{PanelRenderer, Renderer},
    scene::Scene,
    scene_data,
    text::Label,
    workspace_panel,
    workspaces::{Instance, WorkspaceAction, WorkspaceActions, WorkspaceFeed, WorkspaceSnapshot},
};

const MAX_PANEL_CHILDREN: usize = 8;
const MAX_THICKNESS: u32 = 4096;
const MIN_STALL_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            other => anyhow::bail!("--edge must be left, right, top or bottom, not {other}"),
        }
    }

    fn vertical(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    fn anchor(self) -> Anchor {
        match self {
            Self::Left => Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM,
            Self::Right => Anchor::RIGHT | Anchor::TOP | Anchor::BOTTOM,
            Self::Top => Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            Self::Bottom => Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
        }
    }
}

/// Value-taking flags of `main`'s parser besides the layer flags; their values are
/// skipped so a title of `--layer` is not read as the flag. Keep in sync with `main`.
const OTHER_VALUE_FLAGS: &[&str] = &[
    "--listen",
    "--ui-socket",
    "--channel",
    "--size",
    "--min-size",
    "--frames",
    "--snapshot",
    "--view",
    "--zones",
    "--state",
    "--legacy-listen",
    "--workspace-state",
    "--hyprland-instance",
    "--config",
    "--asset-root",
    "--shader-root",
    "--window",
    "--stage-control",
    "--animation-snapshots",
];

fn parse_level(value: &str) -> Result<Layer> {
    match value {
        "background" => Ok(Layer::Background),
        "bottom" => Ok(Layer::Bottom),
        "top" => Ok(Layer::Top),
        other => anyhow::bail!("--level is background, bottom or top, not {other}"),
    }
}

/// An edge-docked layer surface: `--layer --edge E --thickness N [--exclusive]
/// [--monitor OUT] [--stall-timeout 2s|off]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerOptions {
    pub edge: Edge,
    pub thickness: u32,
    pub exclusive: bool,
    pub monitor: Option<String>,
    pub level: Layer,
    /// Silence after which the producer is declared stalled; `None` disables the watchdog.
    pub stall_timeout: Option<Duration>,
}

impl LayerOptions {
    /// The workspace bar's geometry, so it takes the generic layer path.
    pub fn workspace_bar(width: u32, monitor: Option<String>) -> Self {
        Self {
            edge: Edge::Right,
            thickness: width,
            exclusive: true,
            monitor,
            level: Layer::Top,
            stall_timeout: None,
        }
    }

    /// Reads the layer flags from a full argument list and ignores every other flag.
    /// Returns `None` without `--layer`; layer-only flags without it are an error.
    pub fn from_args(args: &[String]) -> Result<Option<Self>> {
        let mut layer = false;
        let mut exclusive = false;
        let mut edge = None;
        let mut thickness = None;
        let mut monitor = None;
        let mut level = Layer::Top;
        let mut stall_timeout = Some(liveness::DEFAULT_STALL_TIMEOUT);
        let mut stall_given = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = |name: &str| {
                args.next()
                    .map(String::as_str)
                    .with_context(|| format!("{name} requires a value"))
            };
            match arg.as_str() {
                "--layer" => layer = true,
                "--exclusive" => exclusive = true,
                "--edge" => edge = Some(Edge::parse(value("--edge")?)?),
                "--thickness" => {
                    let parsed: u32 = value("--thickness")?
                        .parse()
                        .context("--thickness requires pixels")?;
                    anyhow::ensure!(
                        (1..=MAX_THICKNESS).contains(&parsed),
                        "--thickness must be 1..{MAX_THICKNESS} pixels"
                    );
                    thickness = Some(parsed);
                }
                "--monitor" => monitor = Some(value("--monitor")?.to_owned()),
                "--level" => level = parse_level(value("--level")?)?,
                "--stall-timeout" => {
                    stall_timeout = parse_stall_timeout(value("--stall-timeout")?)?;
                    stall_given = true;
                }
                flag if OTHER_VALUE_FLAGS.contains(&flag) => {
                    args.next();
                }
                _ => {}
            }
        }
        if !layer {
            anyhow::ensure!(
                edge.is_none()
                    && thickness.is_none()
                    && !exclusive
                    && !stall_given
                    && level == Layer::Top,
                "--edge, --thickness, --exclusive, --level and --stall-timeout require --layer"
            );
            return Ok(None);
        }
        Ok(Some(Self {
            edge: edge.context("--layer requires --edge")?,
            thickness: thickness.context("--layer requires --thickness")?,
            exclusive,
            monitor,
            level,
            stall_timeout,
        }))
    }

    /// Surface dimensions to request before the compositor configures it, given the
    /// extent along the edge.
    fn initial_size(&self, along: (u32, u32)) -> (u32, u32) {
        if self.edge.vertical() {
            (self.thickness, along.1)
        } else {
            (along.0, self.thickness)
        }
    }

    fn apply(&self, layer: &LayerSurface) {
        layer.set_size(
            if self.edge.vertical() {
                self.thickness
            } else {
                0
            },
            if self.edge.vertical() {
                0
            } else {
                self.thickness
            },
        );
        layer.set_anchor(self.edge.anchor());
        layer.set_margin(0, 0, 0, 0);
        layer.set_exclusive_zone(if self.exclusive {
            self.thickness as i32
        } else {
            0
        });
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    }
}

fn reserved_zone(data: &serde_json::Value, thickness: u32) -> Option<u32> {
    let zone = data.get("exclusive_zone")?.as_u64()?;
    u32::try_from(zone).ok().filter(|zone| *zone < thickness)
}

pub fn parse_stall_timeout(value: &str) -> Result<Option<Duration>> {
    if value == "off" {
        return Ok(None);
    }
    let (number, unit) = value
        .strip_suffix("ms")
        .map(|number| (number, Duration::from_millis as fn(u64) -> Duration))
        .or_else(|| {
            value
                .strip_suffix('s')
                .map(|number| (number, Duration::from_secs as fn(u64) -> Duration))
        })
        .context("--stall-timeout takes a duration like 2s or 500ms, or off")?;
    let timeout = unit(
        number
            .parse()
            .context("--stall-timeout needs a whole number")?,
    );
    anyhow::ensure!(
        timeout >= MIN_STALL_TIMEOUT,
        "--stall-timeout must be at least 100ms"
    );
    Ok(Some(timeout))
}

/// Applies the producer's scene with the liveness overlay on top. The producer's committed
/// scene is valid alone but may collide with the overlay (a reserved key, the node cap); the
/// renderer then drops the overlay rather than exit on wire data.
fn apply_with_overlay(
    interactive: &mut crate::interactive::InteractiveScene,
    base: &[serde_json::Value],
    overlay: Vec<serde_json::Value>,
) -> Result<()> {
    if !overlay.is_empty() {
        let mut nodes = base.to_vec();
        nodes.extend(overlay);
        match interactive.apply(&nodes) {
            Ok(_) => return Ok(()),
            Err(error) => eprintln!("liveness: overlay dropped: {error}"),
        }
    }
    // The base scene passed channel validation, so a failure here is a resource
    // problem (an asset that changed on disk); the last frame stays up.
    if let Err(error) = interactive.apply(base) {
        eprintln!("scene not applied, keeping the last frame: {error:#}");
    }
    Ok(())
}

/// Pixel rectangles `[x, y, w, h]` rounded outward so the region never clips a control.
pub fn region_rect([x, y, width, height]: [f32; 4]) -> Option<(i32, i32, i32, i32)> {
    if ![x, y, width, height].iter().all(|v| v.is_finite()) || width <= 0.0 || height <= 0.0 {
        return None;
    }
    let (left, top) = (x.floor() as i32, y.floor() as i32);
    let (right, bottom) = ((x + width).ceil() as i32, (y + height).ceil() as i32);
    Some((left, top, right - left, bottom - top))
}

/// The rectangles that take input; `None` is the whole surface.
type InputRegion = Option<Vec<(i32, i32, i32, i32)>>;

#[derive(Clone)]
enum BarPress {
    Workspace(WorkspaceAction),
    Control(workspace_panel::BarControlKind),
    Tray {
        button: u32,
        request: crate::tray::ActionRequest,
    },
}

pub struct SurfaceOptions {
    pub channel_socket: Option<PathBuf>,
    pub channel: String,
    pub workspaces: bool,
    pub workspace_snapshot: Option<WorkspaceSnapshot>,
    pub hyprland_instance: Option<String>,
    pub monitor: Option<String>,
    pub owner_controls: bool,
    pub view: panel::View,
    pub width: u32,
    pub height: u32,
    pub frames: Option<u32>,
    pub scene: Option<Scene>,
    pub animate: bool,
    pub snapshot: Option<Snapshot>,
    pub listen: Option<PathBuf>,
    pub layer: Option<LayerOptions>,
    pub assets: Option<Arc<crate::resources::AssetRoots>>,
}

impl Default for SurfaceOptions {
    fn default() -> Self {
        Self {
            channel_socket: None,
            channel: "widget".into(),
            workspaces: false,
            workspace_snapshot: None,
            hyprland_instance: None,
            monitor: None,
            owner_controls: false,
            view: panel::View::Zones,
            width: 480,
            height: 320,
            frames: None,
            scene: None,
            animate: false,
            snapshot: None,
            listen: None,
            layer: None,
            assets: None,
        }
    }
}

struct OutputProbe {
    registry: RegistryState,
    outputs: OutputState,
}

impl OutputHandler for OutputProbe {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ProvidesRegistryState for OutputProbe {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_output!(OutputProbe);
delegate_registry!(OutputProbe);

fn named_output(outputs: &OutputState, name: &str) -> Result<wl_output::WlOutput> {
    // Resolve names before App exists; its queue also carries surface/GPU events.
    let conn = Connection::connect_to_env().context("Cannot inspect Wayland outputs")?;
    let (globals, mut queue) = registry_queue_init(&conn)?;
    let mut probe = OutputProbe {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &queue.handle()),
    };
    queue.roundtrip(&mut probe)?;
    let id = probe.outputs.outputs().find_map(|output| {
        let info = probe.outputs.info(&output)?;
        (info.name.as_deref() == Some(name)).then_some(info.id)
    });
    let id = id.with_context(|| format!("Wayland output not found: {name}"))?;
    outputs
        .outputs()
        .find(|output| {
            output
                .data::<OutputData>()
                .is_some_and(|data| data.with_output_info(|info| info.id == id))
        })
        .with_context(|| format!("Wayland output changed during startup: {name}"))
}

pub(crate) struct Shutdown {
    read: UnixStream,
    handlers: Vec<signal_hook::SigId>,
}

impl Shutdown {
    pub(crate) fn read_fd(&self) -> std::os::fd::RawFd {
        self.read.as_raw_fd()
    }
    pub(crate) fn new() -> io::Result<Self> {
        let (read, write) = UnixStream::pair()?;
        let mut shutdown = Self {
            read,
            handlers: Vec::new(),
        };
        for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            shutdown
                .handlers
                .push(signal_hook::low_level::pipe::register(
                    signal,
                    write.try_clone()?,
                )?);
        }
        Ok(shutdown)
    }
}

impl Drop for Shutdown {
    fn drop(&mut self) {
        for handler in self.handlers.drain(..) {
            signal_hook::low_level::unregister(handler);
        }
    }
}

pub fn run(options: SurfaceOptions) -> Result<()> {
    anyhow::ensure!(
        options.width > 0 && options.height > 0,
        "Surface dimensions must be positive"
    );
    anyhow::ensure!(options.frames != Some(0), "Frame count must be positive");
    anyhow::ensure!(
        !options.owner_controls || matches!(options.view, panel::View::Owner),
        "Owner controls require the owner view"
    );
    let workspace_mode = options.workspaces || options.workspace_snapshot.is_some();
    let layer_mode = options.layer.is_some();
    anyhow::ensure!(
        !(layer_mode && workspace_mode),
        "--layer cannot be combined with --workspaces"
    );
    anyhow::ensure!(
        !layer_mode || options.channel_socket.is_some(),
        "--layer requires --ui-socket"
    );
    let (workspace_feed, workspace_actions, bar_runtime) = if options.workspaces {
        let instance = Instance::discover(options.hyprland_instance.as_deref())?;
        eprintln!("workspace_instance={}", instance.signature);
        (
            Some(WorkspaceFeed::start(instance.clone())?),
            Some(WorkspaceActions::start(instance.clone())?),
            Some(BarRuntime::spawn(instance)?),
        )
    } else {
        (None, None, None)
    };
    let shutdown = Shutdown::new()?;
    let listener = options
        .listen
        .as_ref()
        .map(SnapshotListener::bind)
        .transpose()?;
    let heartbeat = Arc::new(Heartbeat::new());
    let channel_listener = options
        .channel_socket
        .as_ref()
        .map(|path| {
            crate::channels::ChannelListener::bind_with(
                path,
                options.assets.clone(),
                options
                    .layer
                    .is_some()
                    .then(|| (heartbeat.clone(), options.channel.clone())),
            )
        })
        .transpose()?;
    let channel_mode = channel_listener.is_some();
    let mut snapshots = SnapshotStore::default();
    if let Some(snapshot) = options.snapshot {
        snapshots.apply(snapshot)?;
    }
    let zones_mode = listener.is_some() || snapshots.current().is_some();
    let conn = Connection::connect_to_env().context("Cannot connect to Wayland")?;
    let (globals, mut events) = registry_queue_init(&conn)?;
    let qh = events.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let shell = LayerShell::bind(&globals, &qh).context("Compositor has no layer-shell")?;
    let shm = Shm::bind(&globals, &qh)?;
    let outputs = OutputState::new(&globals, &qh);
    let monitor_name = options
        .layer
        .as_ref()
        .and_then(|layer| layer.monitor.clone())
        .or_else(|| options.monitor.clone())
        .or_else(|| {
            options
                .workspace_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.monitors.iter().find(|monitor| monitor.focused))
                .map(|monitor| monitor.name.clone())
        });
    let geometry = options
        .layer
        .clone()
        .or_else(|| workspace_mode.then(|| LayerOptions::workspace_bar(options.width, None)));
    let target = monitor_name
        .as_deref()
        .map(|name| named_output(&outputs, name))
        .transpose()?;
    let layer = shell.create_layer_surface(
        &qh,
        compositor.create_surface(&qh),
        geometry.as_ref().map_or(Layer::Top, |layer| layer.level),
        Some("hearth"),
        target.as_ref(),
    );
    if let Some(geometry) = &geometry {
        geometry.apply(&layer);
    } else {
        layer.set_size(options.width, options.height);
        layer.set_anchor(Anchor::TOP | Anchor::RIGHT);
        layer.set_margin(40, 40, 0, 0);
        layer.set_exclusive_zone(0);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    }
    let buffer = if channel_mode {
        OutputScaling::bind(&globals, &qh).attach(layer.wl_surface(), &qh)
    } else {
        SurfaceScale::whole()
    };
    if let Some(geometry) = &geometry {
        let region = Region::new(&compositor)?;
        layer
            .wl_surface()
            .set_input_region(Some(region.wl_region()));
        eprintln!(
            "layer_input_region=empty exclusive_zone={}",
            if geometry.exclusive {
                geometry.thickness
            } else {
                0
            }
        );
    }
    layer.commit();
    let instance = Gpu::instance();
    let display =
        NonNull::new(conn.backend().display_ptr().cast()).context("Missing Wayland display")?;
    let window =
        NonNull::new(layer.wl_surface().id().as_ptr().cast()).context("Missing Wayland surface")?;
    // App drops the GPU surface before the layer and its retained connection.
    let surface = unsafe {
        instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display)),
            raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(window)),
        })?
    };
    let gpu = pollster::block_on(Gpu::request(&instance, Some(&surface)))?;
    let info = gpu.adapter.get_info();
    eprintln!(
        "adapter={} backend={:?} driver={}",
        info.name, info.backend, info.driver
    );
    let (initial_width, initial_height) = geometry.as_ref().map_or_else(
        || (options.width, options.height),
        |geometry| geometry.initial_size((options.width, options.height)),
    );
    let mut config = surface
        .get_default_config(&gpu.adapter, initial_width, initial_height)
        .context("No supported surface configuration")?;
    let blends = channel_mode
        && geometry.is_some()
        && surface
            .get_capabilities(&gpu.adapter)
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied);
    if blends {
        config.alpha_mode = wgpu::CompositeAlphaMode::PreMultiplied;
    }
    let transparent = blends && geometry.as_ref().is_some_and(|layer| !layer.exclusive);
    let animation = if options.animate {
        Some(Demo::new()?)
    } else {
        None
    };
    let scene = match &animation {
        Some(demo) => Some(demo.scene()?),
        None => options.scene,
    };
    let snapshot_scene =
        if matches!(options.view, panel::View::Scene) && !workspace_mode && !channel_mode {
            let nodes = snapshots
                .current()
                .map(|snapshot| scene_data::build_nodes(snapshot.scene.as_deref().unwrap_or(&[])))
                .transpose()?
                .unwrap_or_default();
            Some(Scene::new(nodes)?)
        } else {
            None
        };
    let renderer = (scene.is_some() || snapshot_scene.is_some() || channel_mode)
        .then(|| Renderer::new(&gpu, config.format));
    let panel_renderer = ((zones_mode || workspace_mode || channel_mode)
        && snapshot_scene.is_none())
    .then(|| PanelRenderer::new(&gpu, config.format));
    let mut app = App {
        channel_listener,
        geometry,
        transparent,
        blends,
        reserved: None,
        scale: 1.0,
        liveness: layer_mode
            .then(|| options.layer.as_ref().and_then(|layer| layer.stall_timeout))
            .map(|timeout| Liveness::new(timeout, Instant::now())),
        heartbeat,
        appearance: if layer_mode {
            Appearance::NoBaseline { message: false }
        } else {
            Appearance::Live
        },
        liveness_deadline: None,
        gpu_instance: instance,
        layer_shell: shell,
        explicit_monitor: options.monitor.clone(),
        layer_output: target.clone(),
        selected_channel: options.channel,
        channel_state: None,
        interactive: channel_mode
            .then(|| crate::interactive::InteractiveScene::with_assets(options.assets.clone())),
        workspace_mode,
        workspace_feed,
        workspace_actions,
        bar_runtime,
        workspace_snapshot: options.workspace_snapshot,
        workspace_error: None,
        workspace_outputs: Vec::new(),
        workspace_slots: Vec::new(),
        workspace_controls: Vec::new(),
        tray_items: Vec::new(),
        tray_images: workspace_panel::TrayImageCache::default(),
        workspace_monitor: None,
        workspace_pressed: None,
        panel_children: Vec::new(),
        clock_refresh: next_clock_refresh(),
        surface,
        buffer,
        layer,
        _connection: conn.clone(),
        gpu,
        config,
        scene,
        snapshot_scene,
        animation,
        last_frame: None,
        frame_pending: false,
        redraw_wanted: false,
        motion: None,
        input_region: None,
        renderer,
        panel_renderer,
        panel: None,
        owner_controls: options.owner_controls,
        owner_actions: OwnerActions::new(options.owner_controls)?,
        owner_buttons: Vec::new(),
        pressed: None,
        compositor,
        seats: SeatState::new(&globals, &qh),
        shm,
        pointer: None,
        snapshots,
        view: options.view,
        listener,
        configured: false,
        registry: RegistryState::new(&globals),
        outputs,
        frames: 0,
        limit: options.frames,
        exit: false,
        error: None,
    };
    while !app.exit {
        events.dispatch_pending(&mut app)?;
        app.apply_workspace_updates(&qh)?;
        app.apply_bar_updates(&qh)?;
        app.apply_updates(&qh)?;
        app.apply_channels(&qh)?;
        app.refresh_liveness(&qh)?;
        app.apply_completions(&qh)?;
        if app.exit {
            break;
        }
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
        let mut fds = vec![
            libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: interests,
                revents: 0,
            },
            libc::pollfd {
                fd: app
                    .listener
                    .as_ref()
                    .map_or(-1, SnapshotListener::update_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: app.owner_actions.completion_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: app
                    .workspace_feed
                    .as_ref()
                    .map_or(-1, WorkspaceFeed::update_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: shutdown.read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: app
                    .channel_listener
                    .as_ref()
                    .map_or(-1, crate::channels::ChannelListener::update_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if let Some(runtime) = &app.bar_runtime {
            fds.extend(runtime.wake_fds().into_iter().map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            }));
        }
        // The prepared Wayland read and listener own these descriptors through poll.
        let timeout = if app.workspace_mode {
            app.bar_runtime
                .as_ref()
                .map_or(app.clock_refresh, |runtime| {
                    runtime.next_deadline().min(app.clock_refresh)
                })
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(i32::MAX as u128) as i32
        } else {
            -1
        };
        let timeout = match app.liveness_deadline {
            Some(deadline) => {
                let wait = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .saturating_add(1)
                    .min(i32::MAX as u128) as i32;
                if timeout < 0 { wait } else { timeout.min(wait) }
            }
            None => timeout,
        };
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[4].revents & libc::POLLIN != 0 {
            break;
        }
        anyhow::ensure!(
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
        app.reap_panel_children();
        if app.workspace_mode && Instant::now() >= app.clock_refresh {
            app.clock_refresh = next_clock_refresh();
            app.rebuild_panel()?;
            if app.configured {
                app.draw(&qh);
            }
        }
    }
    if let Some(error) = app.error {
        return Err(error);
    }
    eprintln!("presented_frames={}", app.frames);
    Ok(())
}

fn next_clock_refresh() -> Instant {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let remaining = std::time::Duration::from_secs(60)
        - std::time::Duration::new(elapsed.as_secs() % 60, elapsed.subsec_nanos());
    Instant::now() + remaining
}

struct App {
    channel_listener: Option<crate::channels::ChannelListener>,
    geometry: Option<LayerOptions>,
    /// The layer floats over other content, so it clears to nothing and shows
    /// no producer status of its own.
    transparent: bool,
    /// The compositor blends the buffer's alpha.
    blends: bool,
    /// The exclusive zone the channel's data asks for, when narrower than the surface.
    reserved: Option<u32>,
    /// Buffer scale of a channel layer; every other view draws at 1.
    scale: f32,
    liveness: Option<Liveness>,
    heartbeat: Arc<Heartbeat>,
    appearance: Appearance,
    liveness_deadline: Option<Instant>,
    layer_shell: LayerShell,
    explicit_monitor: Option<String>,
    layer_output: Option<wl_output::WlOutput>,
    selected_channel: String,
    channel_state: Option<std::sync::Arc<crate::channels::ChannelSnapshot>>,
    interactive: Option<crate::interactive::InteractiveScene>,
    workspace_mode: bool,
    workspace_feed: Option<WorkspaceFeed>,
    workspace_actions: Option<WorkspaceActions>,
    bar_runtime: Option<BarRuntime>,
    workspace_snapshot: Option<WorkspaceSnapshot>,
    workspace_error: Option<String>,
    workspace_outputs: Vec<wl_output::WlOutput>,
    workspace_slots: Vec<workspace_panel::WorkspaceSlot>,
    workspace_controls: Vec<workspace_panel::BarControl>,
    tray_items: Vec<workspace_panel::TrayItemControl>,
    tray_images: workspace_panel::TrayImageCache,
    workspace_monitor: Option<String>,
    workspace_pressed: Option<BarPress>,
    panel_children: Vec<Child>,
    clock_refresh: Instant,
    owner_controls: bool,
    owner_actions: OwnerActions,
    owner_buttons: Vec<OwnerButton>,
    pressed: Option<CommandRequest>,
    compositor: CompositorState,
    seats: SeatState,
    shm: Shm,
    pointer: Option<(wl_seat::WlSeat, ThemedPointer)>,
    view: panel::View,
    surface: wgpu::Surface<'static>,
    buffer: SurfaceScale,
    layer: LayerSurface,
    _connection: Connection,
    gpu_instance: wgpu::Instance,
    gpu: Gpu,
    config: wgpu::SurfaceConfiguration,
    scene: Option<Scene>,
    snapshot_scene: Option<Scene>,
    renderer: Option<Renderer>,
    panel_renderer: Option<PanelRenderer>,
    panel: Option<Panel>,
    snapshots: SnapshotStore,
    listener: Option<SnapshotListener>,
    configured: bool,
    animation: Option<Demo>,
    last_frame: Option<Instant>,
    frame_pending: bool,
    /// Something changed since the frame in flight.
    redraw_wanted: bool,
    /// The newest pointer position, held until the frame in flight is shown.
    motion: Option<(f64, f64)>,
    /// The region last given to the compositor.
    input_region: Option<InputRegion>,
    registry: RegistryState,
    outputs: OutputState,
    frames: u32,
    limit: Option<u32>,
    exit: bool,
    error: Option<anyhow::Error>,
}

impl App {
    fn advance_interactive(&mut self) -> Result<()> {
        let now = Instant::now();
        if let Some(interactive) = &mut self.interactive {
            let delta = self
                .last_frame
                .map_or(0.0, |old| now.duration_since(old).as_secs_f64());
            interactive.advance(Seconds::new(delta)?);
        }
        self.last_frame = Some(now);
        Ok(())
    }

    fn apply_channels(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let Some(listener) = &self.channel_listener else {
            return Ok(());
        };
        listener.drain_notifications()?;
        if let Some(error) = listener.take_error() {
            eprintln!("channel rejected: {error}");
        }
        let Some(all) = listener.take_latest() else {
            return Ok(());
        };
        let Some(state) = all.channels.get(&self.selected_channel).cloned() else {
            return Ok(());
        };
        if self.channel_state.as_ref().is_some_and(|old| {
            old.epoch == state.epoch && old.seq == state.seq && old.connected == state.connected
        }) {
            return Ok(());
        }
        if let Some(liveness) = &mut self.liveness {
            liveness.snapshot(state.connected, Instant::now());
        }
        self.sync_appearance();
        let session_changed = self
            .channel_state
            .as_ref()
            .is_none_or(|old| old.epoch != state.epoch || old.connected != state.connected);
        let overlay = self.overlay();
        self.advance_interactive()?;
        if let Some(interactive) = &mut self.interactive {
            if !state.connected
                || self
                    .channel_state
                    .as_ref()
                    .is_some_and(|old| old.epoch != state.epoch)
            {
                interactive.pointer(crate::interactive::PointerKind::Leave, 0.0, 0.0);
            }
            apply_with_overlay(interactive, &state.nodes, overlay)?;
        }
        self.panel = None;
        if !self.transparent
            && state.nodes.is_empty()
            && let Some(data) = &state.data
        {
            match serde_json::from_value::<Snapshot>(data.clone()) {
                Ok(snapshot) => {
                    let (width, height) = self.logical_size();
                    match panel::build(&snapshot, width, height, self.view) {
                        Ok(panel) => self.panel = Some(panel),
                        Err(error) => eprintln!("channel panel rejected: {error}"),
                    }
                }
                Err(error) => eprintln!("channel data is not a workspace panel: {error}"),
            }
        }
        self.channel_state = Some(state);
        if session_changed && self.configured {
            self.send_viewport();
        }
        self.apply_reserved();
        self.update_layer_input_region()?;
        if self.configured {
            self.redraw(qh);
        }
        Ok(())
    }

    /// `exclusive_zone` in the channel's data lets an exclusive layer give up part of its
    /// column, which then shows what lies behind.
    fn apply_reserved(&mut self) {
        let Some(geometry) = self.geometry.as_ref().filter(|layer| layer.exclusive) else {
            return;
        };
        let thickness = geometry.thickness;
        let reserved = self
            .channel_state
            .as_ref()
            .and_then(|state| state.data.as_ref())
            .and_then(|data| reserved_zone(data, thickness));
        if reserved != self.reserved {
            self.reserved = reserved;
            self.layer
                .set_exclusive_zone(reserved.unwrap_or(thickness) as i32);
            self.layer.commit();
        }
    }

    fn clears_to_nothing(&self) -> bool {
        self.transparent || (self.blends && self.reserved.is_some())
    }

    /// Folds heartbeat and silence into `appearance`; true when it changed.
    fn sync_appearance(&mut self) -> bool {
        let Some(liveness) = &mut self.liveness else {
            return false;
        };
        if let Some(at) = self.heartbeat.last_beat() {
            liveness.beat(at);
        }
        let tick = liveness.tick(Instant::now());
        if tick.kill {
            let killed = self.heartbeat.kill_producer();
            eprintln!("liveness: producer stalled; killed={killed}");
        }
        self.liveness_deadline = tick.deadline;
        let changed = tick.appearance != self.appearance;
        self.appearance = tick.appearance;
        changed
    }

    fn overlay(&self) -> Vec<serde_json::Value> {
        if self.transparent {
            return Vec::new();
        }
        let (width, height) = self.logical_size();
        liveness::overlay_nodes(self.appearance, width as f32, height as f32)
    }

    fn logical_size(&self) -> (u32, u32) {
        let side = |pixels: u32| (pixels as f32 / self.scale).round() as u32;
        (side(self.config.width), side(self.config.height))
    }

    fn send_viewport(&self) {
        if let (Some(listener), Some(state)) = (&self.channel_listener, &self.channel_state)
            && state.connected
            && !listener.send_viewport(state, self.logical_size(), self.scale, true)
        {
            eprintln!("viewport delivery unavailable");
        }
    }

    /// Sizes the buffer for a LOGICAL surface at the current scale.
    fn resize_buffer(&mut self, logical: (u32, u32)) {
        (self.config.width, self.config.height) =
            self.buffer
                .apply(self.layer.wl_surface(), logical, self.scale);
        self.surface.configure(&self.gpu.device, &self.config);
    }

    fn refresh_liveness(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        if self.liveness.is_none() || !self.sync_appearance() {
            return Ok(());
        }
        let base = self
            .channel_state
            .as_ref()
            .map(|state| state.nodes.clone())
            .unwrap_or_default();
        let overlay = self.overlay();
        self.advance_interactive()?;
        if let Some(interactive) = &mut self.interactive {
            if !self.appearance.takes_input() {
                interactive.pointer(crate::interactive::PointerKind::Leave, 0.0, 0.0);
            }
            apply_with_overlay(interactive, &base, overlay)?;
        }
        self.update_layer_input_region()?;
        if self.configured {
            self.draw(qh);
        }
        Ok(())
    }

    /// Rectangles that take input once the producer is live.
    fn layer_input_rects(&self) -> Option<Vec<[f32; 4]>> {
        Some(
            self.interactive
                .as_ref()
                .map_or_else(Vec::new, crate::interactive::InteractiveScene::input_rects),
        )
    }

    /// Stale and baseline-less surfaces take no input; a live one takes its input nodes.
    fn update_layer_input_region(&mut self) -> Result<()> {
        self.set_layer_input_region()?;
        if self.liveness.is_some() {
            self.layer.wl_surface().commit();
        }
        Ok(())
    }

    /// Takes effect with the surface's next commit.
    fn set_layer_input_region(&mut self) -> Result<()> {
        if self.liveness.is_none() {
            return Ok(());
        }
        let wanted = match (self.appearance.takes_input(), self.layer_input_rects()) {
            (true, None) => None,
            (true, Some(rects)) => Some(rects.into_iter().filter_map(region_rect).collect()),
            (false, _) => Some(Vec::new()),
        };
        if self.input_region.as_ref() == Some(&wanted) {
            return Ok(());
        }
        let wl_surface = self.layer.wl_surface();
        match &wanted {
            None => wl_surface.set_input_region(None),
            Some(rects) => {
                let region = Region::new(&self.compositor)?;
                for &(x, y, width, height) in rects {
                    region.add(x, y, width, height);
                }
                wl_surface.set_input_region(Some(region.wl_region()));
            }
        }
        self.input_region = Some(wanted);
        Ok(())
    }

    fn interactive_pointer(
        &mut self,
        kind: crate::interactive::PointerKind,
        position: (f64, f64),
        qh: &QueueHandle<Self>,
    ) -> Result<()> {
        if !self
            .channel_state
            .as_ref()
            .is_some_and(|state| state.connected)
            || !self.appearance.takes_input()
        {
            return Ok(());
        }
        self.advance_interactive()?;
        let Some(interactive) = &mut self.interactive else {
            return Ok(());
        };
        let inputs = interactive.pointer(kind, position.0 as f32, position.1 as f32);
        if let Some(hover) = inputs
            .iter()
            .rev()
            .find(|input| matches!(input.event.as_str(), "hover_enter" | "hover_leave"))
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
                eprintln!("Cannot set pointer cursor: {error}");
            }
        }
        if let (Some(listener), Some(state)) = (&self.channel_listener, &self.channel_state) {
            for input in inputs {
                let extra = interactive.within(&input.key, position).map_or_else(
                    || serde_json::json!({}),
                    |within| serde_json::json!({ "within": within }),
                );
                if !listener.send_input_event(state, &input.key, &input.event, position, &extra) {
                    eprintln!("input delivery unavailable for {}", input.key);
                }
            }
        }
        if (interactive.take_damage() || interactive.is_active()) && self.configured {
            self.redraw(qh);
        }
        Ok(())
    }

    /// Relays a secondary click to the input node under the pointer.
    fn interactive_context(&mut self, position: (f64, f64)) {
        if !self.appearance.takes_input() {
            return;
        }
        let (Some(scene), Some(listener), Some(state)) = (
            &self.interactive,
            &self.channel_listener,
            &self.channel_state,
        ) else {
            return;
        };
        let Some(key) = scene.input_at(position.0 as f32, position.1 as f32) else {
            return;
        };
        if state.connected
            && !listener.send_input_event(state, &key, "context", position, &serde_json::json!({}))
        {
            eprintln!("input delivery unavailable for {key}");
        }
    }

    /// Moves a scroll container under the pointer, else relays the wheel to the input node
    /// there, like the stage overlay does.
    fn interactive_scroll(
        &mut self,
        position: (f64, f64),
        delta: [f64; 2],
        steps: [f64; 2],
        qh: &QueueHandle<Self>,
    ) -> Result<()> {
        let state = self
            .channel_state
            .as_ref()
            .filter(|state| state.connected && self.appearance.takes_input())
            .cloned();
        self.advance_interactive()?;
        let Some(interactive) = &mut self.interactive else {
            return Ok(());
        };
        let rendered = state.as_deref().map(crate::stage_overlay::Rendered::of);
        let (key, extra) = match crate::stage_overlay::wheel(
            interactive,
            rendered.as_ref(),
            position,
            delta,
            steps,
        ) {
            crate::stage_overlay::Wheel::Scrolled => {
                let damaged = state.is_none() && interactive.take_damage();
                self.update_layer_input_region()?;
                if state.is_none() {
                    if damaged && self.configured {
                        self.redraw(qh);
                    }
                    return Ok(());
                }
                // Content moved under a stationary pointer, so hover may change; this
                // also draws the scroll's damage.
                return self.interactive_pointer(
                    crate::interactive::PointerKind::Move,
                    position,
                    qh,
                );
            }
            crate::stage_overlay::Wheel::Relay { key, extra } => (key, extra),
            crate::stage_overlay::Wheel::Ignored => return Ok(()),
        };
        let (Some(listener), Some(state)) = (&self.channel_listener, &state) else {
            return Ok(());
        };
        if !listener.send_input_event(state, &key, "scroll", position, &extra) {
            eprintln!("scroll for {key} not delivered");
        }
        Ok(())
    }

    fn rebuild_panel(&mut self) -> Result<()> {
        if self.channel_listener.is_some() {
            self.panel = None;
            if let Some(state) = &self.channel_state
                && !self.transparent
                && state.nodes.is_empty()
                && let Some(data) = &state.data
            {
                match serde_json::from_value::<Snapshot>(data.clone())
                    .map_err(anyhow::Error::from)
                    .and_then(|snapshot| {
                        let (width, height) = self.logical_size();
                        panel::build(&snapshot, width, height, self.view)
                    }) {
                    Ok(panel) => self.panel = Some(panel),
                    Err(error) => eprintln!("channel panel rejected: {error}"),
                }
            }
            return Ok(());
        }
        if self.workspace_mode {
            self.panel = Some(self.build_workspace_panel()?);
            self.update_workspace_input_region()?;
            return Ok(());
        }
        if self.panel_renderer.is_some() {
            let waiting = Snapshot {
                version: 1,
                kind: "snapshot".into(),
                workspace: "Awaiting Weft".into(),
                generation: "awaiting".into(),
                revision: 0,
                zones: Vec::new(),
                activity: None,
                scene: None,
            };
            let current = self.snapshots.current();
            let (panel, buttons) = self.build_panel(current.as_deref().unwrap_or(&waiting))?;
            self.panel = Some(panel);
            self.owner_buttons = buttons;
        }
        Ok(())
    }

    fn build_workspace_panel(&mut self) -> Result<Panel> {
        self.workspace_slots.clear();
        self.workspace_controls.clear();
        self.tray_items.clear();
        self.workspace_monitor = None;
        let unavailable_status = BarStatus::unavailable();
        let status = self
            .bar_runtime
            .as_ref()
            .map_or(&unavailable_status, BarRuntime::status);
        let expected_monitor = self.explicit_monitor.clone().or_else(|| {
            self.desired_workspace_output()
                .and_then(|output| self.outputs.info(&output).and_then(|info| info.name))
        });
        let names: Vec<_> = self
            .workspace_outputs
            .iter()
            .filter_map(|output| self.outputs.info(output).and_then(|info| info.name))
            .filter(|name| {
                expected_monitor
                    .as_deref()
                    .is_none_or(|expected| expected == name)
            })
            .collect();
        let result = self
            .workspace_snapshot
            .as_ref()
            .context("Awaiting compositor state")
            .and_then(|state| {
                anyhow::ensure!(
                    names.len() == 1,
                    "Awaiting one actual output for this surface"
                );
                workspace_panel::build(
                    state,
                    &names[0],
                    (self.config.width, self.config.height),
                    7,
                    &workspace_panel::Clock::now(),
                    status,
                    &mut self.tray_images,
                )
            });
        let (mut panel, error) = match result {
            Ok(view) => {
                self.workspace_slots = view.slots;
                self.workspace_controls = view.controls;
                self.tray_items = view.tray_items;
                self.workspace_monitor = names.first().cloned();
                (view.panel, self.workspace_error.as_deref())
            }
            Err(error) => {
                let unavailable = workspace_panel::unavailable(
                    self.config.width,
                    self.config.height,
                    &format!("{error}"),
                    &workspace_panel::Clock::now(),
                    status,
                    &mut self.tray_images,
                )?;
                self.workspace_controls = unavailable.controls;
                self.tray_items = unavailable.tray_items;
                return Ok(unavailable.panel);
            }
        };
        if let Some(error) = error {
            eprintln!("workspace state stale: {error}");
            panel.labels.push(Label::new(
                "Offline",
                [
                    4.0,
                    self.config.height as f32 - 26.0,
                    self.config.width as f32 - 8.0,
                    24.0,
                ],
                11.0,
                [235, 195, 130, 255],
            ));
        }
        Ok(panel)
    }

    fn update_workspace_input_region(&self) -> Result<()> {
        let region = Region::new(&self.compositor)?;
        for slot in &self.workspace_slots {
            let x = slot.bounds.x.floor() as i32;
            let y = slot.bounds.y.floor() as i32;
            let right = (slot.bounds.x + slot.bounds.width).ceil() as i32;
            let bottom = (slot.bounds.y + slot.bounds.height).ceil() as i32;
            region.add(x, y, right - x, bottom - y);
        }
        for control in &self.workspace_controls {
            let x = control.bounds.x.floor() as i32;
            let y = control.bounds.y.floor() as i32;
            let right = (control.bounds.x + control.bounds.width).ceil() as i32;
            let bottom = (control.bounds.y + control.bounds.height).ceil() as i32;
            region.add(x, y, right - x, bottom - y);
        }
        for item in &self.tray_items {
            let bounds = item.bounds;
            region.add(
                bounds.x.floor() as i32,
                bounds.y.floor() as i32,
                bounds.width.ceil() as i32,
                bounds.height.ceil() as i32,
            );
        }
        self.layer
            .wl_surface()
            .set_input_region(Some(region.wl_region()));
        self.layer.wl_surface().commit();
        Ok(())
    }

    fn apply_bar_updates(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let Some(runtime) = &mut self.bar_runtime else {
            return Ok(());
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64;
        let update = runtime.drain(Instant::now(), now_ms);
        for result in update.action_results {
            if !matches!(result["status"].as_str(), Some("applied" | "executed")) {
                eprintln!(
                    "Tray action {}: {} ({})",
                    result["request_id"], result["status"], result["error"]
                );
            }
        }
        for error in update.errors {
            eprintln!("Bar service: {error}");
        }
        if update.changed {
            self.rebuild_panel()?;
            if self.configured {
                self.draw(qh);
            }
        }
        Ok(())
    }

    fn apply_workspace_updates(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let Some(feed) = &self.workspace_feed else {
            return Ok(());
        };
        feed.drain_notifications()?;
        let update = feed.take_update();
        if update.snapshot.is_none() && update.error.is_none() {
            return Ok(());
        }
        if let Some(snapshot) = update.snapshot {
            eprintln!(
                "workspace_update instance={} workspaces={}",
                snapshot.instance,
                snapshot.workspaces.len()
            );
            self.workspace_snapshot = Some(snapshot);
            self.workspace_error = None;
        }
        if let Some(error) = update.error {
            eprintln!("workspace_unavailable={error}");
            self.workspace_error = Some(error);
        }
        self.workspace_output_changed(qh);
        Ok(())
    }

    fn workspace_output_changed(&mut self, qh: &QueueHandle<Self>) {
        if !self.workspace_mode {
            return;
        }
        let output = self.desired_workspace_output();
        if output != self.layer_output {
            if let Err(error) = self.recreate_workspace_layer(qh, output) {
                self.error = Some(error);
                self.exit = true;
            }
            return;
        }
        if let Err(error) = self.rebuild_panel() {
            self.error = Some(error);
            self.exit = true;
        } else if self.configured {
            self.draw(qh);
        }
    }

    fn build_panel(&self, snapshot: &Snapshot) -> Result<(Panel, Vec<OwnerButton>)> {
        if matches!(self.view, panel::View::Owner) {
            let view = owner_panel::build_with_controls(
                snapshot,
                self.config.width,
                self.config.height,
                self.owner_controls,
                self.owner_actions.is_busy(),
            )?;
            Ok((view.panel, view.buttons))
        } else {
            Ok((
                panel::build(snapshot, self.config.width, self.config.height, self.view)?,
                Vec::new(),
            ))
        }
    }

    fn apply_completions(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        self.owner_actions.drain_notifications()?;
        if let Some(completion) = self.owner_actions.take_completion() {
            match completion.result {
                Ok(response) => eprintln!(
                    "owner decision #{} broker response: {:?}; waiting for snapshot state",
                    completion.request.id, response
                ),
                Err(error) => eprintln!(
                    "owner decision #{} unconfirmed: {:?}",
                    completion.request.id, error
                ),
            }
            self.rebuild_panel()?;
            if self.configured {
                self.draw(qh);
            }
        }
        Ok(())
    }

    fn request_at(&self, position: (f64, f64)) -> Option<CommandRequest> {
        self.owner_buttons
            .iter()
            .find(|button| button.contains(position.0 as f32, position.1 as f32))?
            .request
            .clone()
    }

    fn apply_updates(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let Some(listener) = &self.listener else {
            return Ok(());
        };
        listener.drain_notifications()?;
        if let Some(error) = listener.take_error() {
            eprintln!("snapshot rejected: {error}");
        }
        let Some(snapshot) = listener.take_latest() else {
            return Ok(());
        };
        if let Some(scene) = &mut self.snapshot_scene {
            let nodes = match scene_data::build_nodes(snapshot.scene.as_deref().unwrap_or(&[])) {
                Ok(nodes) => nodes,
                Err(error) => {
                    eprintln!("snapshot rejected: {error}");
                    return Ok(());
                }
            };
            if let Err(error) = self.snapshots.apply((*snapshot).clone()) {
                eprintln!("snapshot rejected: {error}");
                return Ok(());
            }
            scene.replace(nodes)?;
            let changed = scene.take_damage();
            eprintln!(
                "scene_snapshot revision={} changed={changed}",
                snapshot.revision
            );
            if changed && self.configured {
                self.draw(qh);
            }
            return Ok(());
        }
        let (next, buttons) = match self.build_panel(&snapshot) {
            Ok(panel) => panel,
            Err(error) => {
                eprintln!("snapshot rejected: {error}");
                return Ok(());
            }
        };
        match self.snapshots.apply((*snapshot).clone()) {
            Ok(_) => {
                eprintln!(
                    "snapshot workspace={} generation={} revision={}",
                    snapshot.workspace, snapshot.generation, snapshot.revision
                );
                self.panel = Some(next);
                self.owner_buttons = buttons;
                if self.configured {
                    self.draw(qh);
                }
            }
            Err(error) => eprintln!("snapshot rejected: {error}"),
        }
        Ok(())
    }

    /// Draws now, or once the frame in flight is shown, so that a fast pointer or producer
    /// never waits for the display once per event.
    fn redraw(&mut self, qh: &QueueHandle<Self>) {
        if self.frame_pending {
            self.redraw_wanted = true;
            // The reserved zone and input region must not wait for the frame.
            self.layer.wl_surface().commit();
        } else {
            self.draw(qh);
        }
    }

    fn flush_motion(&mut self, qh: &QueueHandle<Self>) {
        if let Some(position) = self.motion.take()
            && let Err(error) =
                self.interactive_pointer(crate::interactive::PointerKind::Move, position, qh)
        {
            eprintln!("interactive input failed: {error}");
        }
    }

    fn animating(&self) -> bool {
        self.limit.is_some()
            || self.animation.as_ref().is_some_and(Demo::active)
            || self
                .interactive
                .as_ref()
                .is_some_and(crate::interactive::InteractiveScene::is_active)
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        if let Err(error) = self.draw_frame(qh) {
            self.error = Some(error);
            self.exit = true;
        }
    }

    fn draw_frame(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let clears_to_nothing = self.clears_to_nothing();
        let now = Instant::now();
        let delta = self
            .last_frame
            .map_or(0.0, |previous| now.duration_since(previous).as_secs_f64());
        self.last_frame = Some(now);
        if let Some(interactive) = &mut self.interactive {
            interactive.advance(Seconds::new(delta)?);
            let scale = interactive.scale();
            interactive.set_room([self.config.width, self.config.height].map(|v| v as f32 / scale));
            self.scene = Some(interactive.scene()?);
        }
        // Nodes that take input may have moved since the scene was applied.
        self.set_layer_input_region()?;
        if let Some(animation) = &mut self.animation
            && animation.advance(Seconds::new(delta)?)
        {
            self.scene = Some(animation.scene()?);
        }
        let frame = self
            .surface
            .get_current_texture()
            .context("Cannot acquire surface texture")?;
        let view = frame.texture.create_view(&Default::default());
        if let (Some(scene), Some(renderer)) = (&mut self.snapshot_scene, &mut self.renderer) {
            renderer.draw(
                &self.gpu,
                &view,
                scene,
                [self.config.width, self.config.height],
            )?;
            scene.take_damage();
        } else if let (Some(panel), Some(renderer)) = (&self.panel, &mut self.panel_renderer) {
            renderer.draw(
                &self.gpu,
                &view,
                panel,
                [self.config.width, self.config.height],
            )?;
        } else if let (Some(scene), Some(renderer)) = (&mut self.scene, &mut self.renderer) {
            renderer.draw_with_clear(
                &self.gpu,
                &view,
                scene,
                [self.config.width, self.config.height],
                if clears_to_nothing {
                    wgpu::Color::TRANSPARENT
                } else {
                    crate::render::BACKGROUND
                },
            )?;
            scene.take_damage();
        } else if clears_to_nothing {
            self.gpu.clear(&view, wgpu::Color::TRANSPARENT);
        } else {
            self.gpu.clear(
                &view,
                wgpu::Color {
                    r: 0.035,
                    g: 0.065,
                    b: 0.11,
                    a: 1.0,
                },
            );
        }
        self.frames += 1;
        // A service's log would otherwise gain a line for every frame.
        if self.channel_listener.is_none() {
            eprintln!(
                "presented_frame={} interval_ms={:.3} animation_active={} x={:.3}",
                self.frames,
                delta * 1000.0,
                self.animating(),
                self.animation.as_ref().map_or(0.0, Demo::position)
            );
        }
        self.redraw_wanted = false;
        if self.limit.is_some_and(|limit| self.frames >= limit) {
            self.exit = true;
        } else if !self.frame_pending {
            self.frame_pending = true;
            self.layer
                .wl_surface()
                .frame(qh, self.layer.wl_surface().clone());
        }
        frame.present();
        if let (Some(listener), Some(state)) = (&self.channel_listener, &self.channel_state) {
            listener.mark_presented_snapshot(state, now.elapsed().as_secs_f64() * 1000.0);
        }
        Ok(())
    }
}

impl ScaleHandler for App {
    fn preferred_scale(
        &mut self,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        scale: f32,
    ) {
        if self.channel_listener.is_none()
            || surface != self.layer.wl_surface()
            || scale == self.scale
        {
            return;
        }
        let Some(interactive) = &mut self.interactive else {
            return;
        };
        interactive.set_scale(scale);
        let logical = self.logical_size();
        self.scale = scale;
        if self.configured {
            self.resize_buffer(logical);
            self.send_viewport();
            self.draw(qh);
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        scale: i32,
    ) {
        if !self.buffer.exact() {
            self.preferred_scale(qh, surface, scale.clamp(1, 8) as f32);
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
    fn frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.flush_motion(qh);
        self.frame_pending = false;
        if self.redraw_wanted || self.animating() {
            self.draw(qh);
        }
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if surface == self.layer.wl_surface() && !self.workspace_outputs.contains(output) {
            self.workspace_outputs.push(output.clone());
            eprintln!(
                "workspace_surface_output={:?}",
                self.outputs.info(output).and_then(|info| info.name)
            );
            self.workspace_output_changed(qh);
        }
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if surface == self.layer.wl_surface() {
            self.workspace_outputs.retain(|existing| existing != output);
            self.workspace_output_changed(qh);
        }
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, qh: &QueueHandle<Self>, layer: &LayerSurface) {
        if layer != &self.layer {
            return;
        }
        if self.workspace_mode {
            self.layer_output = None;
            if let Err(error) = self.recreate_workspace_layer(qh, self.desired_workspace_output()) {
                self.error = Some(error);
                self.exit = true;
            }
        } else {
            self.exit = true;
        }
    }
    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        config: LayerSurfaceConfigure,
        _: u32,
    ) {
        if layer != &self.layer {
            return;
        }
        let mut logical = self.logical_size();
        if config.new_size.0 > 0 {
            logical.0 = config.new_size.0;
        }
        if config.new_size.1 > 0 {
            logical.1 = config.new_size.1;
        }
        let resized = !self.configured || logical != self.logical_size();
        self.resize_buffer(logical);
        self.configured = true;
        if resized {
            self.send_viewport();
        }
        if self.liveness.is_some() {
            self.sync_appearance();
            let base = self
                .channel_state
                .as_ref()
                .map(|state| state.nodes.clone())
                .unwrap_or_default();
            let overlay = self.overlay();
            let applied = match &mut self.interactive {
                Some(interactive) => apply_with_overlay(interactive, &base, overlay),
                None => Ok(()),
            };
            if let Err(error) = applied.and_then(|()| self.update_layer_input_region()) {
                self.error = Some(error);
                self.exit = true;
                return;
            }
        }
        if let Err(error) = self.rebuild_panel() {
            self.error = Some(error);
            self.exit = true;
            return;
        }
        self.draw(qh);
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.workspace_output_changed(qh);
    }
    fn update_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: wl_output::WlOutput) {
        if self.workspace_mode {
            self.workspace_output_changed(qh);
        }
    }
    fn output_destroyed(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.workspace_outputs
            .retain(|existing| existing != &output);
        if self.workspace_mode && self.layer_output.as_ref() == Some(&output) {
            self.layer_output = None;
            let replacement = self.desired_workspace_output();
            if let Err(error) = self.recreate_workspace_layer(qh, replacement) {
                self.error = Some(error);
                self.exit = true;
            }
        } else {
            self.workspace_output_changed(qh);
        }
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_layer!(App);
delegate_output!(App);
delegate_registry!(App);
delegate_shm!(App);
crate::delegate_output_scaling!(App);

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            let surface = self.compositor.create_surface(qh);
            match self.seats.get_pointer_with_theme(
                qh,
                &seat,
                self.shm.wl_shm(),
                surface,
                ThemeSpec::System,
            ) {
                Ok(pointer) => self.pointer = Some((seat, pointer)),
                Err(error) => eprintln!("Cannot create owner pointer: {error}"),
            }
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            self.remove_pointer(&seat, qh);
        }
    }
    fn remove_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.remove_pointer(&seat, qh);
    }
}
impl App {
    fn remove_pointer(&mut self, seat: &wl_seat::WlSeat, qh: &QueueHandle<Self>) {
        if self
            .pointer
            .as_ref()
            .is_some_and(|(owner, _)| owner == seat)
        {
            if let Some((_, pointer)) = self.pointer.take() {
                drop(pointer);
            }
            self.pressed = None;
            if let Err(error) =
                self.interactive_pointer(crate::interactive::PointerKind::Leave, (0.0, 0.0), qh)
            {
                eprintln!("pointer cancellation failed: {error}");
            }
        }
    }
}
impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if &event.surface != self.layer.wl_surface() {
                continue;
            }
            if matches!(event.kind, PointerEventKind::Enter { .. })
                || (self.interactive.is_none()
                    && matches!(event.kind, PointerEventKind::Motion { .. }))
            {
                let icon = if (self.owner_controls && self.request_at(event.position).is_some())
                    || self.workspace_target_at(event.position).is_some()
                    || self.workspace_control_at(event.position).is_some()
                    || self.tray_item_at(event.position).is_some()
                {
                    CursorIcon::Pointer
                } else {
                    CursorIcon::Default
                };
                let result = self
                    .pointer
                    .as_ref()
                    .map(|(_, pointer)| pointer.set_cursor(conn, icon));
                if let Some(Err(error)) = result {
                    eprintln!("Cannot set pointer cursor: {error}");
                }
            }
            if self.interactive.is_some() {
                if matches!(event.kind, PointerEventKind::Motion { .. }) && self.frame_pending {
                    self.motion = Some(event.position);
                    continue;
                }
                self.flush_motion(qh);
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
                    if let Err(error) = self.interactive_scroll(
                        event.position,
                        [horizontal.absolute, vertical.absolute],
                        [steps(horizontal), steps(vertical)],
                        qh,
                    ) {
                        eprintln!("interactive scroll failed: {error}");
                    }
                    continue;
                }
                if matches!(event.kind, PointerEventKind::Release { button: 0x111, .. }) {
                    self.interactive_context(event.position);
                    continue;
                }
                let kind = match event.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        Some(crate::interactive::PointerKind::Move)
                    }
                    PointerEventKind::Press { button: 0x110, .. } => {
                        Some(crate::interactive::PointerKind::Press)
                    }
                    PointerEventKind::Release { button: 0x110, .. } => {
                        Some(crate::interactive::PointerKind::Release)
                    }
                    PointerEventKind::Leave { .. } => Some(crate::interactive::PointerKind::Leave),
                    _ => None,
                };
                if let Some(kind) = kind
                    && let Err(error) = self.interactive_pointer(kind, event.position, qh)
                {
                    eprintln!("interactive input failed: {error}");
                }
                continue;
            }
            if self.workspace_mode {
                match event.kind {
                    PointerEventKind::Leave { .. } => self.workspace_pressed = None,
                    PointerEventKind::Press { button, .. }
                        if matches!(button, 0x110..=0x112)
                            && self.tray_item_at(event.position).is_some() =>
                    {
                        self.workspace_pressed = self
                            .tray_request_at(event.position, button)
                            .map(|request| BarPress::Tray { button, request });
                    }
                    PointerEventKind::Press { button: 0x110, .. } => {
                        self.workspace_pressed = self
                            .workspace_action_at(event.position)
                            .map(BarPress::Workspace)
                            .or_else(|| {
                                self.workspace_control_at(event.position)
                                    .map(BarPress::Control)
                            });
                    }
                    PointerEventKind::Release { button, .. } if matches!(button, 0x110..=0x112) => {
                        let Some(pressed) = self.workspace_pressed.take() else {
                            continue;
                        };
                        match pressed {
                            BarPress::Workspace(action) => {
                                if button != 0x110
                                    || workspace_panel::hit_test(
                                        &self.workspace_slots,
                                        event.position.0 as f32,
                                        event.position.1 as f32,
                                    ) != Some(action.workspace_id())
                                {
                                    continue;
                                }
                                if let Some(actions) = &self.workspace_actions
                                    && let Err(error) = actions.submit(action)
                                {
                                    eprintln!("Workspace action not submitted: {error}");
                                }
                            }
                            BarPress::Control(kind) => {
                                if button == 0x110
                                    && self.workspace_control_at(event.position) == Some(kind)
                                {
                                    self.launch_panel(kind);
                                }
                            }
                            BarPress::Tray {
                                button: pressed_button,
                                request,
                            } => {
                                let has_menu = self
                                    .tray_item_at(event.position)
                                    .filter(|item| {
                                        item.service == request.service
                                            && item.owner == request.owner
                                            && item.path == request.path
                                    })
                                    .map(|item| item.has_menu);
                                let Some(has_menu) = has_menu else {
                                    continue;
                                };
                                if button != pressed_button {
                                    continue;
                                }
                                // Most items expect the host to draw their dbusmenu
                                // rather than handle ContextMenu themselves.
                                if has_menu
                                    && matches!(
                                        request.action,
                                        crate::tray::Action::ContextMenu { .. }
                                    )
                                {
                                    let anchor = self
                                        .tray_item_at(event.position)
                                        .map(|item| (item.bounds.y, item.bounds.height))
                                        .and_then(|(y, height)| self.panel_anchor(y, height));
                                    self.spawn_panel(
                                        "tray",
                                        Some(format!("{}\n{}", request.service, request.path)),
                                        anchor,
                                    );
                                    continue;
                                }
                                if let Some(runtime) = &mut self.bar_runtime
                                    && let Err(error) = runtime.send_tray_action(request)
                                {
                                    eprintln!("Tray action not submitted: {error}");
                                }
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            }
            match event.kind {
                PointerEventKind::Leave { .. } => self.pressed = None,
                PointerEventKind::Press { button: 0x110, .. } => {
                    self.pressed = self.request_at(event.position)
                }
                PointerEventKind::Release { button: 0x110, .. } => {
                    let Some(request) = self.pressed.take() else {
                        continue;
                    };
                    if let Err(error) = self.apply_updates(qh) {
                        eprintln!("Owner decision cancelled: {error}");
                        continue;
                    }
                    if self.request_at(event.position).as_ref() != Some(&request) {
                        continue;
                    }
                    let current = self.snapshots.current();
                    let Some(activity) = current
                        .as_ref()
                        .and_then(|snapshot| snapshot.activity.as_ref())
                    else {
                        continue;
                    };
                    if let Err(error) = self.owner_actions.submit(request, activity) {
                        eprintln!("Owner decision not submitted: {error}");
                    }
                    if let Err(error) = self.rebuild_panel() {
                        self.error = Some(error);
                        self.exit = true;
                    } else if self.configured {
                        self.draw(qh);
                    }
                }
                _ => {}
            }
        }
    }
}

impl App {
    fn tray_item_at(&self, position: (f64, f64)) -> Option<&workspace_panel::TrayItemControl> {
        self.tray_items.iter().find(|item| {
            let b = item.bounds;
            position.0 >= f64::from(b.x)
                && position.1 >= f64::from(b.y)
                && position.0 < f64::from(b.x + b.width)
                && position.1 < f64::from(b.y + b.height)
        })
    }

    fn tray_request_at(
        &self,
        position: (f64, f64),
        button: u32,
    ) -> Option<crate::tray::ActionRequest> {
        let item = self.tray_item_at(position)?;
        let output = self.workspace_outputs.first()?;
        let (origin_x, origin_y) = self.outputs.info(output)?.logical_position?;
        let x = origin_x.saturating_add(position.0.round() as i32);
        let y = origin_y.saturating_add(position.1.round() as i32);
        let action = match button {
            0x110 if !item.item_is_menu => crate::tray::Action::Activate { x, y },
            0x112 => crate::tray::Action::SecondaryActivate { x, y },
            _ => crate::tray::Action::ContextMenu { x, y },
        };
        Some(crate::tray::ActionRequest {
            session: item.session.clone(),
            service: item.service.clone(),
            owner: item.owner.clone(),
            path: item.path.clone(),
            action,
        })
    }

    fn workspace_target_at(&self, position: (f64, f64)) -> Option<i64> {
        if self.workspace_error.is_some()
            || self.workspace_actions.is_none()
            || self.workspace_snapshot.is_none()
            || self.workspace_monitor.is_none()
        {
            return None;
        }
        workspace_panel::hit_test(&self.workspace_slots, position.0 as f32, position.1 as f32)
    }

    fn workspace_action_at(&self, position: (f64, f64)) -> Option<WorkspaceAction> {
        let workspace_id = self.workspace_target_at(position)?;
        WorkspaceAction::capture(
            self.workspace_snapshot.as_ref()?,
            self.workspace_monitor.as_deref()?,
            workspace_id,
        )
        .ok()
    }

    fn workspace_control_at(
        &self,
        position: (f64, f64),
    ) -> Option<workspace_panel::BarControlKind> {
        workspace_panel::control_hit_test(
            &self.workspace_controls,
            position.0 as f32,
            position.1 as f32,
        )
    }

    fn desired_workspace_output(&self) -> Option<wl_output::WlOutput> {
        let outputs: Vec<_> = self
            .outputs
            .outputs()
            .filter_map(|output| {
                let name = self.outputs.info(&output)?.name?;
                Some((name, output))
            })
            .collect();
        if let Some(name) = &self.explicit_monitor {
            return outputs
                .into_iter()
                .find_map(|(output_name, output)| (output_name == *name).then_some(output));
        }
        let focused: Vec<_> = self
            .workspace_snapshot
            .iter()
            .flat_map(|snapshot| snapshot.monitors.iter())
            .filter(|monitor| monitor.focused)
            .collect();
        if focused.len() == 1
            && let Some((_, output)) = outputs.iter().find(|(name, _)| name == &focused[0].name)
        {
            return Some(output.clone());
        }
        if let Some(current) = &self.layer_output
            && outputs.iter().any(|(_, output)| output == current)
        {
            return Some(current.clone());
        }
        if outputs.len() == 1 {
            return outputs.first().map(|(_, output)| output.clone());
        }
        let mut entered: Vec<_> = self
            .workspace_outputs
            .iter()
            .filter_map(|output| self.outputs.info(output).and_then(|info| info.name))
            .collect();
        entered.sort();
        entered.dedup();
        if entered.len() == 1 {
            return outputs
                .iter()
                .find(|(name, _)| name == &entered[0])
                .map(|(_, output)| output.clone());
        }
        None
    }

    fn recreate_workspace_layer(
        &mut self,
        qh: &QueueHandle<Self>,
        output: Option<wl_output::WlOutput>,
    ) -> Result<()> {
        let layer = self.layer_shell.create_layer_surface(
            qh,
            self.compositor.create_surface(qh),
            self.geometry
                .as_ref()
                .map_or(Layer::Top, |layer| layer.level),
            Some("hearth"),
            output.as_ref(),
        );
        if let Some(geometry) = &self.geometry {
            geometry.apply(&layer);
        }
        let region = Region::new(&self.compositor)?;
        layer
            .wl_surface()
            .set_input_region(Some(region.wl_region()));
        layer.commit();

        let display = NonNull::new(self._connection.backend().display_ptr().cast())
            .context("Missing Wayland display")?;
        let window = NonNull::new(layer.wl_surface().id().as_ptr().cast())
            .context("Missing Wayland surface")?;
        let surface = unsafe {
            self.gpu_instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
                        display,
                    )),
                    raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(window)),
                })?
        };
        let mut config = surface
            .get_default_config(&self.gpu.adapter, self.config.width, self.config.height)
            .context("No supported surface configuration for selected output")?;
        config.width = self.config.width;
        config.height = self.config.height;
        surface.configure(&self.gpu.device, &config);

        let old_layer = std::mem::replace(&mut self.layer, layer);
        let old_surface = std::mem::replace(&mut self.surface, surface);
        self.config = config;
        self.panel_renderer = Some(PanelRenderer::new(&self.gpu, self.config.format));
        self.layer_output = output;
        self.workspace_outputs.clear();
        self.workspace_slots.clear();
        self.workspace_controls.clear();
        self.tray_items.clear();
        self.workspace_monitor = None;
        self.workspace_pressed = None;
        self.panel = None;
        self.configured = false;
        self.frame_pending = false;
        self.redraw_wanted = false;
        self.motion = None;
        drop(old_surface);
        drop(old_layer);
        Ok(())
    }

    fn reap_panel_children(&mut self) {
        self.panel_children
            .retain_mut(|child| match child.try_wait() {
                Ok(Some(_)) => false,
                Ok(None) => true,
                Err(error) => {
                    eprintln!("Cannot inspect panel process: {error}");
                    true
                }
            });
    }

    fn launch_panel(&mut self, kind: workspace_panel::BarControlKind) {
        let name = match kind {
            workspace_panel::BarControlKind::Apps => "apps",
            workspace_panel::BarControlKind::Windows => "windows",
            workspace_panel::BarControlKind::Network => "network",
            workspace_panel::BarControlKind::Audio => "audio",
            workspace_panel::BarControlKind::Media => "media",
            workspace_panel::BarControlKind::Bluetooth => "bluetooth",
            workspace_panel::BarControlKind::Notifications => "notifications",
            workspace_panel::BarControlKind::Tray => "tray",
            workspace_panel::BarControlKind::Display => "display",
            workspace_panel::BarControlKind::Capture => "capture",
            workspace_panel::BarControlKind::Battery => "dashboard",
            workspace_panel::BarControlKind::Tasks => "dashboard",
        };
        let anchor = self
            .workspace_controls
            .iter()
            .find(|control| control.kind == kind)
            .and_then(|control| self.panel_anchor(control.bounds.y, control.bounds.height));
        self.spawn_panel(name, None, anchor);
    }

    /// `hearth panel --anchor` values: the bar's output, its right edge, and
    /// the control's rectangle (the bar's full width at the control's height).
    fn panel_anchor(&self, y: f32, height: f32) -> Option<Vec<String>> {
        let output = self.layer_output.as_ref()?;
        let info = self.outputs.info(output)?;
        let name = info.name?;
        let bar = self.config.width as i32;
        let output_width = info.logical_size.map_or(bar, |(width, _)| width);
        Some(vec![
            name,
            "right".to_owned(),
            (output_width - bar).max(0).to_string(),
            y.to_string(),
            bar.to_string(),
            height.to_string(),
        ])
    }

    /// `tray_menu` is "SERVICE\nPATH" of an item whose menu the tray panel opens.
    fn spawn_panel(&mut self, name: &str, tray_menu: Option<String>, anchor: Option<Vec<String>>) {
        self.reap_panel_children();
        if self.panel_children.len() >= MAX_PANEL_CHILDREN {
            eprintln!("Panel launch limit reached");
            return;
        }
        let result = std::env::current_exe()
            .map_err(anyhow::Error::from)
            .and_then(|executable| {
                let mut command = Command::new(executable);
                command.args(["panel", name]);
                if let Some(menu) = &tray_menu {
                    command.env("HEARTH_TRAY_MENU", menu);
                }
                if let Some(anchor) = &anchor {
                    command.arg("--anchor").args(anchor);
                }
                command.env_remove("HEARTH_PANEL_ANCHOR");
                command.spawn().map_err(anyhow::Error::from)
            });
        match result {
            Ok(child) => self.panel_children.push(child),
            Err(error) => eprintln!("Cannot launch {name} panel: {error}"),
        }
    }
}
delegate_seat!(App);
delegate_pointer!(App);

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn layer_flags_parse_with_defaults() -> Result<()> {
        let layer = LayerOptions::from_args(&args(&[
            "--ui-socket",
            "/x",
            "--layer",
            "--edge",
            "top",
            "--thickness",
            "36",
            "--exclusive",
            "--monitor",
            "DP-1",
        ]))?
        .context("layer expected")?;
        assert_eq!(layer.edge, Edge::Top);
        assert_eq!(layer.thickness, 36);
        assert!(layer.exclusive);
        assert_eq!(layer.monitor.as_deref(), Some("DP-1"));
        assert_eq!(layer.stall_timeout, Some(liveness::DEFAULT_STALL_TIMEOUT));
        Ok(())
    }

    #[test]
    fn stall_timeout_accepts_units_and_off() -> Result<()> {
        assert_eq!(
            parse_stall_timeout("500ms")?,
            Some(Duration::from_millis(500))
        );
        assert_eq!(parse_stall_timeout("3s")?, Some(Duration::from_secs(3)));
        assert_eq!(parse_stall_timeout("off")?, None);
        assert!(parse_stall_timeout("10ms").is_err());
        assert!(parse_stall_timeout("2").is_err());
        Ok(())
    }

    #[test]
    fn layer_parsing_skips_values_of_other_flags() -> Result<()> {
        assert_eq!(
            LayerOptions::from_args(&args(&["--window", "--layer", "--ui-socket", "--edge"]))?,
            None
        );
        let layer = LayerOptions::from_args(&args(&[
            "--config",
            "--layer",
            "--layer",
            "--edge",
            "top",
            "--thickness",
            "9",
        ]))?;
        assert_eq!(layer.map(|layer| layer.edge), Some(Edge::Top));
        Ok(())
    }

    #[test]
    fn layer_flags_are_validated() {
        assert!(LayerOptions::from_args(&args(&["--layer", "--thickness", "10"])).is_err());
        assert!(LayerOptions::from_args(&args(&["--layer", "--edge", "left"])).is_err());
        assert!(
            LayerOptions::from_args(&args(&["--layer", "--edge", "up", "--thickness", "9"]))
                .is_err()
        );
        assert!(
            LayerOptions::from_args(&args(&["--layer", "--edge", "left", "--thickness", "0"]))
                .is_err()
        );
        assert!(LayerOptions::from_args(&args(&["--edge", "left"])).is_err());
    }

    #[test]
    fn channel_data_only_narrows_the_exclusive_zone() {
        let zone = |value| reserved_zone(&serde_json::json!({ "exclusive_zone": value }), 60);
        assert_eq!(zone(serde_json::json!(10)), Some(10));
        assert_eq!(zone(serde_json::json!(60)), None);
        assert_eq!(zone(serde_json::json!(-1)), None);
        assert_eq!(zone(serde_json::json!("10")), None);
        assert_eq!(reserved_zone(&serde_json::json!({}), 60), None);
    }

    #[test]
    fn a_colliding_overlay_is_dropped_not_fatal() -> Result<()> {
        let mut scene = crate::interactive::InteractiveScene::new();
        let base = vec![serde_json::json!({
            "key": "hearth-liveness-dim", "kind": "rect", "input": true,
            "bounds": [0.0, 0.0, 10.0, 10.0], "color": [1.0, 1.0, 1.0, 1.0]
        })];
        let overlay = liveness::overlay_nodes(Appearance::Stale { dimmed: true }, 10.0, 10.0);
        let mut merged = base.clone();
        merged.extend(overlay.clone());
        assert!(crate::interactive::validate_nodes(&merged).is_err());
        apply_with_overlay(&mut scene, &base, overlay)?;
        assert_eq!(
            scene.input_at(5.0, 5.0).as_deref(),
            Some("hearth-liveness-dim")
        );
        Ok(())
    }

    #[test]
    fn region_rects_round_outward_and_reject_degenerate() {
        assert_eq!(region_rect([1.4, 2.6, 10.2, 5.0]), Some((1, 2, 11, 6)));
        assert_eq!(region_rect([0.0, 0.0, 0.0, 5.0]), None);
        assert_eq!(region_rect([f32::NAN, 0.0, 5.0, 5.0]), None);
    }
}
