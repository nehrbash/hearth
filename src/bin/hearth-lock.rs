//! Locks the session through ext-session-lock-v1 and unlocks only after PAM
//! authenticates an attempt this process started. Any failure that ends the
//! process leaves the compositor locked.

use anyhow::{Context, Result, bail, ensure};
use hearth::{
    animation::Seconds,
    gpu::Gpu,
    interactive::{InteractiveScene, PointerKind},
    lock_widgets::{self, Click, Config, Data, FingerprintOptions, Theme, Update},
    output_scale::{OutputScaling, ScaleHandler, SurfaceScale},
    pam::{self, Policy, Supervisor},
    render::Renderer,
    resources::{AssetRef, AssetRoots, Waker},
    scene::Scene,
    session_lock::{
        Backdrop, Face, Key, LockModel, LockPalette, Phase, layout_names, linear,
        stage::{Frame, Layers, Stage},
    },
    wallpaper,
};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use serde_json::Value;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_session_lock, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keymap, Keysym, Modifiers, RawModifiers},
        pointer::{
            CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
        },
    },
    session_lock::{
        SessionLock, SessionLockHandler, SessionLockState, SessionLockSurface,
        SessionLockSurfaceConfigure,
    },
    shm::{Shm, ShmHandler},
};
use std::{
    io,
    os::fd::AsRawFd,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr::NonNull,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
};
use wayland_client::{
    Connection, EventQueue, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface},
};

/// Shorter than pam_fprintd's own 30 s, so a wait with no finger ends as a
/// free timeout instead of a failed try.
const FINGER_DEADLINE: Duration = Duration::from_secs(25);
const LEFT_BUTTON: u32 = 0x110;
/// A gap this long between loop passes means the machine slept.
const SLEPT: Duration = Duration::from_secs(10);
/// The session unlocks this long after authentication whatever the drawing does.
const UNLOCK_LIMIT: Duration = Duration::from_millis(1500);
const EXIT_LIMIT: Duration = Duration::from_secs(2);
const DISPLAY_WAIT: i32 = 16;

// The GPU surface must drop before the lock surface that backs it.
struct View {
    gpu_surface: wgpu::Surface<'static>,
    buffer: SurfaceScale,
    lock_surface: SessionLockSurface,
    output: wl_output::WlOutput,
    config: wgpu::SurfaceConfiguration,
    scene: InteractiveScene,
    backdrop: InteractiveScene,
    /// The password field's moving shapes, apart so a frame of them rebuilds nothing else.
    live: InteractiveScene,
    /// `live` no longer matches the model.
    behind: bool,
    seal: Option<InteractiveScene>,
    logical: (u32, u32),
    scale: f32,
    configured: bool,
    /// The backdrop and seal no longer match the output or what was loaded.
    stale: bool,
    /// The compositor has not yet shown the last frame. An output that is off never does, so
    /// animations wait for it instead of blocking on its next buffer.
    awaiting: bool,
    /// An animation moved since the last frame.
    moved: bool,
    drifted: Instant,
    shown: Option<Frame>,
}

/// The backdrop's shader node and the images it still waits for.
struct PendingShader {
    node: Value,
    images: Vec<AssetRef>,
}

struct Locker {
    conn: Connection,
    instance: wgpu::Instance,
    gpu: Gpu,
    renderer: Renderer,
    stage: Stage,
    motion: bool,
    /// When the compositor confirmed the lock.
    since: Option<Instant>,
    template: wgpu::SurfaceConfiguration,
    compositor: CompositorState,
    scaling: OutputScaling,
    outputs: OutputState,
    registry: RegistryState,
    seats: SeatState,
    shm: Shm,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<ThemedPointer>,
    modifiers: Modifiers,
    /// The keymap's layout names and the active one.
    layouts: Vec<String>,
    layout: usize,
    /// Whether the surfaces can be made to show what lies beneath them.
    see_through: bool,
    lock: Option<SessionLock>,
    views: Vec<View>,
    model: LockModel,
    policy: Policy,
    supervisor: Supervisor,
    finger: Option<(Policy, Supervisor)>,
    widgets: Config,
    theme: Theme,
    data: Data,
    roots: Option<Arc<AssetRoots>>,
    frame: Option<(String, AssetRef)>,
    pending_shader: Option<PendingShader>,
    shader: Option<Value>,
    children: Vec<Child>,
    face: Face,
    backdrop: Option<Backdrop>,
    dirty: bool,
    finished: bool,
    locked: bool,
}

impl Locker {
    fn add_output(&mut self, qh: &QueueHandle<Self>, output: wl_output::WlOutput) -> Result<()> {
        let Some(lock) = &self.lock else {
            return Ok(());
        };
        let surface = self.compositor.create_surface(qh);
        let lock_surface = lock.create_lock_surface(surface, &output, qh);
        let display = NonNull::new(self.conn.backend().display_ptr().cast())
            .context("Missing Wayland display")?;
        let window = NonNull::new(lock_surface.wl_surface().id().as_ptr().cast())
            .context("Missing Wayland surface")?;
        // View drops the GPU surface before its Wayland surface.
        let gpu_surface = unsafe {
            self.instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
                        display,
                    )),
                    raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(window)),
                })?
        };
        let scale = self
            .outputs
            .info(&output)
            .map_or(1.0, |info| info.scale_factor.max(1) as f32);
        let scene = || {
            let mut scene = InteractiveScene::with_assets(self.roots.clone());
            scene.set_scale(scale);
            scene
        };
        let buffer = self.scaling.attach(lock_surface.wl_surface(), qh);
        let (content, backdrop, seal) = (scene(), scene(), scene());
        let live = scene();
        self.views.push(View {
            gpu_surface,
            buffer,
            lock_surface,
            output,
            config: self.template.clone(),
            scene: content,
            backdrop,
            live,
            behind: true,
            seal: self.motion.then_some(seal),
            logical: (0, 0),
            scale,
            configured: false,
            stale: true,
            awaiting: false,
            moved: false,
            drifted: Instant::now(),
            shown: None,
        });
        Ok(())
    }

    fn takes_input(&self) -> bool {
        // An unlock before the compositor confirms the lock would be ignored.
        self.locked && self.model.phase != Phase::Unlocked
    }

    fn key(&mut self, key: Key) {
        if !self.takes_input() {
            return;
        }
        if let Some(input) = self.model.key(key)
            && self.supervisor.command(&input).is_err()
        {
            self.restart_password();
        }
        self.dirty = true;
    }

    fn tell_layout(&mut self) {
        // The first layout is the usual one and needs no notice.
        let name = (self.layout > 0)
            .then(|| self.layouts.get(self.layout).filter(|n| !n.is_empty()))
            .flatten()
            .cloned();
        self.model.set_layout(name);
        self.dirty = true;
    }

    fn restart_password(&mut self) {
        match Supervisor::new(self.policy.clone()) {
            Ok(supervisor) => {
                self.model.reset_password(supervisor.session.clone());
                self.supervisor = supervisor;
            }
            Err(error) => eprintln!("hearth-lock: authentication unavailable: {error:#}"),
        }
        self.dirty = true;
    }

    fn pump_password(&mut self) -> Result<()> {
        self.supervisor.tick()?;
        while let Some(event) = self.supervisor.events.pop_front() {
            if let Some(input) = self.model.event(&event) {
                self.supervisor.command(&input)?;
            }
            self.dirty = true;
        }
        Ok(())
    }

    fn pump(&mut self, now: Instant) {
        if let Err(error) = self.pump_password() {
            eprintln!("hearth-lock: password authentication: {error:#}");
            self.restart_password();
        }
        let Some((policy, supervisor)) = &mut self.finger else {
            return;
        };
        match drive_finger(supervisor, &mut self.model, self.locked, now) {
            Ok(changed) => self.dirty |= changed,
            Err(error) => {
                eprintln!("hearth-lock: fingerprint: {error:#}");
                match Supervisor::new(policy.clone()) {
                    Ok(fresh) => {
                        self.model.fingerprint_failed(fresh.session.clone(), now);
                        *supervisor = fresh;
                    }
                    Err(_) => {
                        self.model.disarm_fingerprint();
                        self.finger = None;
                    }
                }
                self.dirty = true;
            }
        }
    }

    fn arm_finger(&mut self, options: &FingerprintOptions) {
        let policy = Policy {
            service: options.service.clone(),
            config_dir: self.policy.config_dir.clone(),
            timeout: FINGER_DEADLINE,
        };
        match Supervisor::new(policy.clone()) {
            Ok(supervisor) => {
                self.model.arm_fingerprint(
                    supervisor.session.clone(),
                    options.max_tries,
                    Instant::now(),
                );
                self.finger = Some((policy, supervisor));
                self.dirty = true;
            }
            Err(error) => eprintln!("hearth-lock: fingerprint: {error:#}"),
        }
    }

    fn spawn(&mut self, argv: &[String]) {
        let Some((program, args)) = argv.split_first() else {
            return;
        };
        match Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .spawn()
        {
            Ok(child) => self.children.push(child),
            Err(error) => eprintln!("hearth-lock: cannot start {program}: {error}"),
        }
    }

    fn click(&mut self, key: &str) {
        match lock_widgets::click(key) {
            Some(Click::Submit) => self.key(Key::Submit),
            Some(Click::Session(index)) => {
                if let Some(argv) = self.widgets.session.get(index).map(|s| s.command.clone()) {
                    self.spawn(&argv);
                }
            }
            Some(media) => {
                if let Some(request) =
                    lock_widgets::media_request(&self.widgets, &self.data, &media)
                {
                    thread::spawn(move || {
                        if let Err(error) = hearth::mpris::execute(&request) {
                            eprintln!("hearth-lock: media: {error:#}");
                        }
                    });
                }
            }
            None => {}
        }
    }

    /// Makes the avatar frame drawable once its decode has finished.
    fn load_frame(&mut self) {
        if self.data.frame.is_some() {
            return;
        }
        let (Some(roots), Some((name, asset))) = (&self.roots, &self.frame) else {
            return;
        };
        let ignore: Waker = Arc::new(|| {});
        match roots.request(asset, &ignore) {
            Ok(Some(_)) => {
                self.data.frame = Some(name.clone());
                self.dirty = true;
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("hearth-lock: avatar frame: {error:#}");
                self.frame = None;
            }
        }
    }

    /// Makes the backdrop's shader drawable once the session is locked and its images are
    /// decoded.
    fn load_shader(&mut self) {
        if !self.locked {
            return;
        }
        let (Some(roots), Some(pending)) = (&self.roots, &mut self.pending_shader) else {
            return;
        };
        let ignore: Waker = Arc::new(|| {});
        let mut failed = None;
        pending
            .images
            .retain(|asset| match roots.request(asset, &ignore) {
                Ok(image) => image.is_none(),
                Err(error) => {
                    failed = Some(error);
                    false
                }
            });
        if let Some(error) = failed {
            eprintln!("hearth-lock: backdrop: {error:#}");
            self.pending_shader = None;
        } else if pending.images.is_empty() {
            self.shader = self.pending_shader.take().map(|pending| pending.node);
            self.backdrop_changed();
        }
    }

    fn backdrop_changed(&mut self) {
        for view in &mut self.views {
            view.stale = true;
        }
        self.dirty = true;
    }

    fn pose(&self, now: Instant) -> Frame {
        if !self.motion {
            return Frame::REST;
        }
        let seal = self.face.icon_font.is_some() && self.face.lock_icon.is_some();
        self.since.map_or(Frame::START, |since| {
            Frame::arriving(now.saturating_duration_since(since), seal)
        })
    }

    /// Applies the current state when `apply` and presents every output, else only those
    /// where something moved. A frame that fails is drawn again without its effects:
    /// ending the process would take the password field with it.
    fn draw(&mut self, qh: &QueueHandle<Self>, frame: &Frame, apply: bool) {
        self.dirty = false;
        let now = Instant::now();
        let mut failed = false;
        for view in self.views.iter_mut().filter(|v| v.configured) {
            let (w, h) = (view.logical.0 as f32, view.logical.1 as f32);
            let moving = apply || (view.behind && !view.awaiting);
            if apply {
                if view.stale {
                    view.stale = false;
                    lay_backdrop(
                        &mut view.backdrop,
                        &self.model,
                        (w, h),
                        self.backdrop.as_ref(),
                        self.shader.as_ref(),
                    );
                    if let Some(nodes) = self.model.seal(w, h, &self.face)
                        && let Some(Err(error)) = view.seal.as_mut().map(|seal| seal.apply(&nodes))
                    {
                        eprintln!("hearth-lock: seal: {error:#}");
                        view.seal = None;
                    }
                }
                let core = self.model.scene(w, h, &self.face);
                let widgets = catch_unwind(AssertUnwindSafe(|| {
                    lock_widgets::scene(&self.widgets, &self.data, &self.theme, w, h)
                }))
                .unwrap_or_default();
                if let Err(error) = lock_widgets::apply(&mut view.scene, core, widgets) {
                    eprintln!("hearth-lock: scene: {error:#}");
                }
            }
            if moving {
                view.behind = false;
                let nodes = self.model.entry_nodes(w, h, now, self.motion);
                if let Err(error) = view.live.apply(&nodes) {
                    eprintln!("hearth-lock: password field: {error:#}");
                }
            } else if view.awaiting || (!view.moved && view.shown == Some(*frame)) {
                continue;
            }
            if let Err(error) = present(
                &self.gpu,
                &mut self.renderer,
                &mut self.stage,
                view,
                qh,
                frame,
            ) {
                eprintln!("hearth-lock: draw: {error:#}");
                failed = true;
                // The next change draws again; until then a broken output is left alone.
                view.moved = false;
                view.shown = Some(*frame);
            }
        }
        if failed && self.plain() {
            self.backdrop_changed();
        }
    }

    /// Gives up everything the password field does not need, with a fresh renderer; `false`
    /// when there was nothing left to give up.
    fn plain(&mut self) -> bool {
        let had = self.motion || self.shader.is_some() || self.pending_shader.is_some();
        self.motion = false;
        self.shader = None;
        self.pending_shader = None;
        self.renderer = Renderer::new(&self.gpu, self.template.format);
        self.stage = Stage::new(self.template.format, linear(self.model.palette().bg));
        had
    }

    /// Moves the scenes on by `delta`. The backdrop's drift keeps its own slower pace.
    fn advance(&mut self, now: Instant, delta: Seconds) -> Result<()> {
        for view in &mut self.views {
            if view.scene.is_active() {
                view.moved |= view.scene.advance(delta).changed;
            }
            let pace = view.backdrop.idle_interval().unwrap_or_default();
            let passed = now.saturating_duration_since(view.drifted);
            if !view.backdrop.is_active() {
                view.drifted = now;
            } else if passed >= pace {
                let step = Seconds::new(passed.as_secs_f64().min(0.1))?;
                view.moved |= view.backdrop.advance(step).changed;
                view.drifted = now;
            }
        }
        Ok(())
    }

    /// How long the loop may sleep, in milliseconds.
    fn rest(&self, attempts: bool, now: Instant) -> i32 {
        if self.dirty {
            return DISPLAY_WAIT;
        }
        let mut wait = if attempts || self.model.flashing() || self.pending_shader.is_some() {
            50
        } else {
            250
        };
        let frame = self.pose(now);
        for view in self.views.iter().filter(|v| v.configured && !v.awaiting) {
            if view.moved || view.behind || view.shown != Some(frame) || view.scene.is_active() {
                return DISPLAY_WAIT;
            }
            if view.backdrop.is_active() {
                let pace = view.backdrop.idle_interval().unwrap_or_default();
                let passed = now.saturating_duration_since(view.drifted);
                let left = pace.saturating_sub(passed).as_millis() as i32 + 1;
                wait = wait.min(left);
            }
        }
        wait
    }

    /// Lets the surfaces turn transparent for the leaving. They stay opaque until
    /// authentication, so nothing beneath can show while the session is locked.
    fn uncover(&mut self) {
        if !self.see_through || self.model.phase != Phase::Unlocked {
            return;
        }
        let configured = catch_unwind(AssertUnwindSafe(|| {
            for view in self.views.iter_mut().filter(|v| v.configured) {
                view.config.alpha_mode = wgpu::CompositeAlphaMode::PreMultiplied;
                view.gpu_surface.configure(&self.gpu.device, &view.config);
            }
        }));
        if configured.is_ok() {
            self.stage.reveal();
        }
    }

    /// Plays the leaving animation for as long as it lasts or until something fails.
    fn farewell(&mut self, events: &mut EventQueue<Self>, qh: &QueueHandle<Self>) {
        self.uncover();
        let began = Instant::now();
        let from = self.pose(began);
        while let Some(frame) = from.leaving(began.elapsed()) {
            for view in self
                .views
                .iter_mut()
                .filter(|v| v.configured && !v.awaiting)
            {
                if let Err(error) = present(
                    &self.gpu,
                    &mut self.renderer,
                    &mut self.stage,
                    view,
                    qh,
                    &frame,
                ) {
                    eprintln!("hearth-lock: draw: {error:#}");
                    return;
                }
            }
            if let Err(error) = self.wait_for_display(events) {
                eprintln!("hearth-lock: {error:#}");
                return;
            }
        }
    }

    fn wait_for_display(&mut self, events: &mut EventQueue<Self>) -> Result<()> {
        events.flush()?;
        if let Some(guard) = events.prepare_read() {
            let mut fd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // The prepared read owns this descriptor through poll.
            if unsafe { libc::poll(&mut fd, 1, DISPLAY_WAIT) } > 0 {
                guard.read()?;
            }
        }
        events.dispatch_pending(self)?;
        Ok(())
    }

    fn pointer_input(
        &mut self,
        surface: &wl_surface::WlSurface,
        kind: PointerKind,
        at: (f64, f64),
    ) {
        let Some(view) = self
            .views
            .iter_mut()
            .find(|v| v.lock_surface.wl_surface() == surface)
        else {
            return;
        };
        let events = view.scene.pointer(kind, at.0 as f32, at.1 as f32);
        if events.is_empty() {
            return;
        }
        self.dirty = true;
        if !self.takes_input() {
            return;
        }
        for event in events {
            if event.event == "activate" {
                self.click(&event.key);
            }
        }
    }
}

fn drive_finger(
    supervisor: &mut Supervisor,
    model: &mut LockModel,
    locked: bool,
    now: Instant,
) -> Result<bool> {
    let mut changed = false;
    supervisor.tick()?;
    while let Some(event) = supervisor.events.pop_front() {
        if let Some(input) = model.fingerprint_event(&event, now) {
            supervisor.command(&input)?;
        }
        changed = true;
    }
    if locked
        && model.phase != Phase::Unlocked
        && let Some(input) = model.start_fingerprint(now)
    {
        supervisor.command(&input)?;
        changed = true;
    }
    Ok(changed)
}

/// Fills the backdrop, dropping first the shader and then the picture if they are refused.
fn lay_backdrop(
    scene: &mut InteractiveScene,
    model: &LockModel,
    (width, height): (f32, f32),
    picture: Option<&Backdrop>,
    shader: Option<&Value>,
) {
    for (picture, shader) in [(picture, shader), (picture, None), (None, None)] {
        let nodes = model.backdrop(width, height, picture, shader);
        let laid = catch_unwind(AssertUnwindSafe(|| {
            scene.apply(&nodes).and_then(|_| scene.scene().map(|_| ()))
        }));
        match laid {
            Ok(Ok(())) => return,
            Ok(Err(error)) => eprintln!("hearth-lock: backdrop refused: {error:#}"),
            Err(_) => eprintln!("hearth-lock: backdrop panicked"),
        }
    }
}

/// Unlocks if the returned sender is still held after [`UNLOCK_LIMIT`], and ends the process
/// if it is held for [`EXIT_LIMIT`] more. `None` when no thread can be started.
fn unlock_regardless(lock: SessionLock, conn: Connection) -> Option<mpsc::Sender<()>> {
    let (done, finished) = mpsc::channel::<()>();
    let watch = move || {
        let held = |limit| finished.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout);
        if !held(UNLOCK_LIMIT) {
            return;
        }
        eprintln!("hearth-lock: drawing stalled; unlocking without it");
        lock.unlock();
        let _ = conn.flush();
        if held(EXIT_LIMIT) {
            // The stalled thread may hold any lock, so nothing is torn down.
            unsafe { libc::_exit(0) };
        }
    };
    thread::Builder::new().spawn(watch).ok().map(|_| done)
}

/// Presents one output, with a panic in the drawing turned into an error.
fn present(
    gpu: &Gpu,
    renderer: &mut Renderer,
    stage: &mut Stage,
    view: &mut View,
    qh: &QueueHandle<Locker>,
    frame: &Frame,
) -> Result<()> {
    catch_unwind(AssertUnwindSafe(|| {
        present_unguarded(gpu, renderer, stage, view, qh, frame)
    }))
    .unwrap_or_else(|_| Err(anyhow::anyhow!("drawing panicked")))
}

fn present_unguarded(
    gpu: &Gpu,
    renderer: &mut Renderer,
    stage: &mut Stage,
    view: &mut View,
    qh: &QueueHandle<Locker>,
    pose: &Frame,
) -> Result<()> {
    let layers = Layers {
        backdrop: Some(view.backdrop.scene()?),
        seal: view
            .seal
            .as_ref()
            .filter(|_| !pose.at_rest())
            .map(InteractiveScene::scene)
            .transpose()?,
        content: Scene::stack(vec![view.scene.scene()?, view.live.scene()?])?,
    };
    let frame = match view.gpu_surface.get_current_texture() {
        Ok(frame) => frame,
        Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
            view.gpu_surface.configure(&gpu.device, &view.config);
            view.gpu_surface.get_current_texture()?
        }
        // An output that is powered off hands out no frames.
        Err(wgpu::SurfaceError::Timeout) => {
            view.awaiting = true;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let target = frame.texture.create_view(&Default::default());
    stage.draw(
        gpu,
        renderer,
        &target,
        [view.config.width, view.config.height],
        layers,
        pose,
    )?;
    // Presenting commits the surface, and the callback with it.
    let surface = view.lock_surface.wl_surface();
    surface.frame(qh, surface.clone());
    frame.present();
    view.awaiting = true;
    view.moved = false;
    view.shown = Some(*pose);
    Ok(())
}

const DAYS: [&str; 7] = [
    "SUNDAY",
    "MONDAY",
    "TUESDAY",
    "WEDNESDAY",
    "THURSDAY",
    "FRIDAY",
    "SATURDAY",
];
const MONTHS: [&str; 12] = [
    "JANUARY",
    "FEBRUARY",
    "MARCH",
    "APRIL",
    "MAY",
    "JUNE",
    "JULY",
    "AUGUST",
    "SEPTEMBER",
    "OCTOBER",
    "NOVEMBER",
    "DECEMBER",
];

/// Sets the local time and "WEEKDAY • D MONTH" date; `true` when they changed.
fn tell_time(face: &mut Face, clock: &lock_widgets::Clock) -> bool {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // localtime_r fills the caller-owned tm.
    if unsafe { libc::localtime_r(&now, tm.as_mut_ptr()) }.is_null() {
        return false;
    }
    let tm = unsafe { tm.assume_init() };
    let day = DAYS.get(tm.tm_wday as usize).unwrap_or(&"");
    let month = MONTHS.get(tm.tm_mon as usize).unwrap_or(&"");
    let (hour, meridiem) = clock_hour(tm.tm_hour, clock.twelve_hour);
    let hours = format!("{hour:02}");
    let minutes = format!("{:02}", tm.tm_min);
    let meridiem = meridiem.filter(|_| clock.meridiem).map(str::to_owned);
    if hours == face.hours && minutes == face.minutes && meridiem == face.meridiem {
        return false;
    }
    face.date = format!("{day} • {} {month}", tm.tm_mday);
    (face.hours, face.minutes, face.meridiem) = (hours, minutes, meridiem);
    true
}

fn clock_hour(hour: i32, twelve_hour: bool) -> (i32, Option<&'static str>) {
    if twelve_hour {
        let marker = if hour < 12 { "AM" } else { "PM" };
        ((hour + 11) % 12 + 1, Some(marker))
    } else {
        (hour, None)
    }
}

impl SessionLockHandler for Locker {
    fn locked(&mut self, _: &Connection, _: &QueueHandle<Self>, _: SessionLock) {
        self.locked = true;
        self.since = Some(Instant::now());
        self.dirty = true;
    }
    fn finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: SessionLock) {
        self.finished = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: SessionLockSurface,
        configure: SessionLockSurfaceConfigure,
        _: u32,
    ) {
        let device = &self.gpu.device;
        if let Some(view) = self
            .views
            .iter_mut()
            .find(|v| v.lock_surface.wl_surface() == surface.wl_surface())
        {
            view.logical = configure.new_size;
            view.size_buffer();
            view.gpu_surface.configure(device, &view.config);
            view.configured = true;
            view.stale = true;
            view.awaiting = false;
        }
        self.dirty = true;
    }
}

impl View {
    fn size_buffer(&mut self) {
        let logical = (self.logical.0.max(1), self.logical.1.max(1));
        (self.config.width, self.config.height) =
            self.buffer
                .apply(self.lock_surface.wl_surface(), logical, self.scale);
    }
}

impl ScaleHandler for Locker {
    fn preferred_scale(
        &mut self,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        scale: f32,
    ) {
        let Some(view) = self
            .views
            .iter_mut()
            .find(|v| v.lock_surface.wl_surface() == surface && v.scale != scale)
        else {
            return;
        };
        view.scale = scale;
        for scene in [&mut view.scene, &mut view.backdrop, &mut view.live]
            .into_iter()
            .chain(&mut view.seal)
        {
            scene.set_scale(scale);
        }
        if view.configured {
            view.size_buffer();
            view.gpu_surface.configure(&self.gpu.device, &view.config);
            view.stale = true;
            view.awaiting = false;
        }
        self.dirty = true;
    }
}

impl CompositorHandler for Locker {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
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
        if let Some(view) = self
            .views
            .iter_mut()
            .find(|v| v.lock_surface.wl_surface() == surface)
        {
            view.awaiting = false;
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

impl OutputHandler for Locker {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if let Err(error) = self.add_output(qh, output) {
            eprintln!("hearth-lock: cannot cover new output: {error:#}");
        }
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.views.retain(|v| v.output != output);
    }
}

impl SeatHandler for Locker {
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
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            match self.seats.get_keyboard(qh, &seat, None) {
                Ok(keyboard) => self.keyboard = Some(keyboard),
                Err(error) => eprintln!("hearth-lock: no keyboard: {error}"),
            }
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            let surface = self.compositor.create_surface(qh);
            match self.seats.get_pointer_with_theme(
                qh,
                &seat,
                self.shm.wl_shm(),
                surface,
                ThemeSpec::System,
            ) {
                Ok(pointer) => self.pointer = Some(pointer),
                Err(error) => eprintln!("hearth-lock: no pointer: {error}"),
            }
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(keyboard) = self.keyboard.take()
        {
            keyboard.release();
        }
        if capability == Capability::Pointer {
            self.pointer = None;
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for Locker {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            let kind = match event.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(pointer) = &self.pointer
                        && let Err(error) = pointer.set_cursor(conn, CursorIcon::Default)
                    {
                        eprintln!("hearth-lock: cursor: {error}");
                    }
                    PointerKind::Move
                }
                PointerEventKind::Motion { .. } => PointerKind::Move,
                PointerEventKind::Leave { .. } => PointerKind::Leave,
                PointerEventKind::Press { button, .. } if button == LEFT_BUTTON => {
                    PointerKind::Press
                }
                PointerEventKind::Release { button, .. } if button == LEFT_BUTTON => {
                    PointerKind::Release
                }
                _ => continue,
            };
            self.pointer_input(&event.surface, kind, event.position);
        }
    }
}

impl ShmHandler for Locker {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl KeyboardHandler for Locker {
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
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        let key = match event.keysym {
            Keysym::Return | Keysym::KP_Enter => Key::Submit,
            Keysym::BackSpace if self.modifiers.ctrl => Key::Clear,
            Keysym::BackSpace => Key::Backspace,
            Keysym::Escape => Key::Clear,
            Keysym::u | Keysym::U if self.modifiers.ctrl => Key::Clear,
            _ => match event.utf8 {
                Some(text) if !self.modifiers.ctrl && !self.modifiers.logo => Key::Text(text),
                _ => return,
            },
        };
        self.key(key);
    }
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        if event.keysym == Keysym::BackSpace {
            self.key(Key::Backspace);
        }
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn update_keymap(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        keymap: Keymap<'_>,
    ) {
        self.layouts = layout_names(&keymap.as_string());
        self.tell_layout();
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        layout: u32,
    ) {
        self.modifiers = modifiers;
        self.model
            .set_locks(modifiers.caps_lock, modifiers.num_lock);
        self.layout = layout as usize;
        self.tell_layout();
        self.dirty = true;
    }
}

impl ProvidesRegistryState for Locker {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(Locker);
delegate_output!(Locker);
delegate_seat!(Locker);
delegate_keyboard!(Locker);
delegate_pointer!(Locker);
delegate_shm!(Locker);
hearth::delegate_output_scaling!(Locker);
delegate_session_lock!(Locker);
delegate_registry!(Locker);

struct Options {
    policy: Policy,
    attempt: bool,
    wallpaper: Option<PathBuf>,
    config: Option<hearth::config::Config>,
}

/// A broken config root costs the lock its theme, never its password field.
fn resolve_config(explicit: Option<&Path>) -> Option<hearth::config::Config> {
    hearth::config::Config::resolve(explicit)
        .map_err(|error| eprintln!("hearth-lock: {error:#}; using default colours"))
        .ok()
}

fn options() -> Result<Options> {
    let mut service = None;
    let mut config: Option<PathBuf> = None;
    let mut config_dir = None;
    let mut attempt = false;
    let mut wallpaper = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--service" => service = Some(args.next().context("Missing service")?),
            "--config" => config = Some(args.next().context("Missing config root")?.into()),
            "--config-dir" => {
                config_dir = Some(args.next().context("Missing config directory")?.into())
            }
            "--pam-attempt" => attempt = true,
            "--wallpaper" => wallpaper = Some(args.next().context("Missing wallpaper")?.into()),
            "--help" => {
                println!(
                    "Usage: hearth-lock --service PAM_SERVICE [--config DIR] [--config-dir PAM_DIR] [--wallpaper IMAGE]"
                );
                std::process::exit(0);
            }
            _ => bail!("Invalid arguments"),
        }
    }
    Ok(Options {
        policy: Policy {
            service: service.context("Explicit PAM service required")?,
            config_dir,
            timeout: Duration::from_secs(60),
        },
        attempt,
        wallpaper,
        // A PAM attempt needs no config.
        config: if attempt {
            None
        } else {
            resolve_config(config.as_deref())
        },
    })
}

/// The blurred wallpaper, decoded off the main thread so the lock never waits for it:
/// `explicit`, or the one selected for the desktop.
fn load_picture(
    explicit: Option<PathBuf>,
    config: Option<hearth::config::Config>,
) -> mpsc::Receiver<Result<Backdrop>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let selected = || {
            let fallback = config
                .and_then(|config| config.settings().ok())
                .and_then(|settings| settings.wallpaper_fallback);
            wallpaper::current_selection(&wallpaper::selection_file().ok()?, fallback.as_deref())
        };
        if let Some(path) = explicit.or_else(selected) {
            let _ = sender.send(lock_widgets::load_wallpaper(&path));
        }
    });
    receiver
}

/// Reports once whether a finger is enrolled. A policy PAM does not have would only fail, so
/// it counts as no finger.
fn probe_finger(options: &FingerprintOptions, policies: Option<&Path>) -> mpsc::Receiver<bool> {
    let (sender, receiver) = mpsc::channel();
    let policy = policies
        .unwrap_or(Path::new("/etc/pam.d"))
        .join(&options.service);
    let user = std::env::var("USER").unwrap_or_default();
    let argv: Vec<String> = options
        .available
        .iter()
        .map(|a| a.replace("{user}", &user))
        .collect();
    thread::spawn(move || {
        let enrolled = policy.is_file()
            && (argv.is_empty()
                || lock_widgets::run_bounded(&argv, Duration::from_secs(5))
                    .is_ok_and(|output| !output.contains("no fingers enrolled")));
        let _ = sender.send(enrolled);
    });
    receiver
}

/// Loads the theme, widgets and assets of the config root. Each failure costs only its part.
fn load_config(locker: &mut Locker, root: Option<&Path>) {
    if let Some(root) = root {
        let fonts = root.join("fonts");
        if fonts.is_dir()
            && let Err(error) = hearth::text::load_config_fonts(&fonts)
        {
            eprintln!("hearth-lock: fonts: {error:#}");
        }
    }
    let widgets = Config::load(root);
    let colors = lock_widgets::colors(&widgets, root);
    let palette = LockPalette::from_colors(&colors).unwrap_or_else(|_| LockPalette::load(root));
    locker.model.set_palette(palette);
    locker.stage = Stage::new(locker.template.format, linear(palette.bg));
    locker.theme = Theme::new(colors);
    let clock = &widgets.clock;
    let color = |spec: &Option<String>| spec.as_deref().and_then(|s| locker.theme.color(s));
    locker.face.clock_color = color(&clock.color);
    locker.face.date_color = color(&clock.date_color);
    locker.face.font_family = clock.font_family.clone();
    if (-100.0..=100.0).contains(&clock.letter_spacing) {
        locker.face.letter_spacing = clock.letter_spacing;
    }
    locker.face.icon_font = widgets.icon_font.clone();
    locker.face.lock_icon = widgets.icons.get("lock").cloned();
    locker.motion = widgets.motion;
    let frame = widgets.avatar.as_ref().and_then(|a| a.frame.clone());
    let shader = widgets.backdrop.shader_node(widgets.motion);
    let images = widgets.backdrop.images.clone();
    locker.widgets = widgets;
    let Some(root) = root.filter(|_| frame.is_some() || shader.is_some()) else {
        return;
    };
    let roots = match AssetRoots::open(&[root.join("assets")]) {
        Ok(roots) => Arc::new(roots),
        Err(error) => {
            eprintln!("hearth-lock: assets: {error:#}");
            return;
        }
    };
    if let Some(name) = frame {
        match roots.resolve(&name) {
            Ok(asset) => locker.frame = Some((name, asset)),
            Err(error) => eprintln!("hearth-lock: avatar frame: {error:#}"),
        }
    }
    if let Some(node) = shader {
        let ready: Result<Vec<AssetRef>> = hearth::shader_node::install_root(&root.join("shaders"))
            .and_then(|()| images.iter().map(|name| roots.resolve(name)).collect());
        match ready {
            Ok(images) => locker.pending_shader = Some(PendingShader { node, images }),
            Err(error) => eprintln!("hearth-lock: backdrop: {error:#}"),
        }
    }
    locker.roots = Some(roots);
}

fn run() -> Result<()> {
    pam::harden()?;
    let options = options()?;
    if options.attempt {
        return pam::run_attempt(&options.policy);
    }
    let policy = options.policy.clone();
    let supervisor = Supervisor::new(options.policy)?;
    let conn = Connection::connect_to_env().context("Cannot connect to Wayland")?;
    let (globals, mut events) = registry_queue_init(&conn)?;
    let qh = events.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let lock_state = SessionLockState::new(&globals, &qh);
    let shm = Shm::bind(&globals, &qh)?;
    // Choose the adapter and format before locking, so a GPU failure never
    // leaves a locked session with nothing drawn.
    let instance = Gpu::instance();
    let probe = compositor.create_surface(&qh);
    let display =
        NonNull::new(conn.backend().display_ptr().cast()).context("Missing Wayland display")?;
    let window = NonNull::new(probe.id().as_ptr().cast()).context("Missing Wayland surface")?;
    // The probe GPU surface is dropped before its wl_surface is destroyed.
    let probe_surface = unsafe {
        instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display)),
            raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(window)),
        })?
    };
    let gpu = pollster::block_on(Gpu::request(&instance, Some(&probe_surface)))?;
    let mut template = probe_surface
        .get_default_config(&gpu.adapter, 1, 1)
        .context("No supported surface configuration")?;
    let modes = probe_surface.get_capabilities(&gpu.adapter).alpha_modes;
    let see_through = modes.contains(&wgpu::CompositeAlphaMode::PreMultiplied);
    // The compositor may draw the desktop beneath a lock surface, so it must be opaque.
    if modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
        template.alpha_mode = wgpu::CompositeAlphaMode::Opaque;
    }
    drop(probe_surface);
    probe.destroy();
    let renderer = Renderer::new(&gpu, template.format);
    let model = LockModel::new(supervisor.session.clone());
    let stage = Stage::new(template.format, linear(model.palette().bg));
    let mut locker = Locker {
        conn: conn.clone(),
        instance,
        gpu,
        renderer,
        stage,
        motion: false,
        since: None,
        template,
        compositor,
        scaling: OutputScaling::bind(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        shm,
        keyboard: None,
        pointer: None,
        modifiers: Modifiers::default(),
        layouts: Vec::new(),
        layout: 0,
        see_through,
        lock: None,
        views: Vec::new(),
        model,
        policy,
        supervisor,
        finger: None,
        widgets: Config::default(),
        theme: Theme::default(),
        data: Data::default(),
        roots: None,
        frame: None,
        pending_shader: None,
        shader: None,
        children: Vec::new(),
        face: Face::default(),
        backdrop: None,
        dirty: true,
        finished: false,
        locked: false,
    };
    events.roundtrip(&mut locker)?;
    locker.lock = Some(
        lock_state
            .lock(&qh)
            .context("Compositor has no ext-session-lock")?,
    );
    // Everything from the config root loads after the lock is requested, so
    // none of it can keep the session unlocked.
    conn.flush()?;
    load_config(
        &mut locker,
        options.config.as_ref().and_then(|config| config.root()),
    );
    let pictures = (options.wallpaper.is_some() || locker.widgets.backdrop.wallpaper)
        .then(|| load_picture(options.wallpaper, options.config));
    for output in locker.outputs.outputs().collect::<Vec<_>>() {
        locker.add_output(&qh, output)?;
    }
    let updates: mpsc::Receiver<Update> = lock_widgets::collect(&locker.widgets);
    let fingerprint = locker.widgets.fingerprint.clone();
    let mut probe = fingerprint
        .as_ref()
        .map(|options| probe_finger(options, locker.policy.config_dir.as_deref()));
    let mut last = Instant::now();
    let mut wall = SystemTime::now();
    let mut announced = false;
    loop {
        events.dispatch_pending(&mut locker)?;
        ensure!(!locker.finished, "The compositor refused or ended the lock");
        let now = Instant::now();
        if wall.elapsed().is_ok_and(|gap| gap > SLEPT) {
            locker.model.fingerprint_resume(now);
            locker.dirty = true;
        }
        wall = SystemTime::now();
        if let (Some(options), Some(Ok(enrolled))) =
            (&fingerprint, probe.as_ref().map(mpsc::Receiver::try_recv))
        {
            probe = None;
            if enrolled {
                locker.arm_finger(options);
            }
        }
        if locker.locked && !announced {
            announced = true;
            let command = locker.widgets.on_lock.clone();
            locker.spawn(&command);
        }
        locker.pump(now);
        if locker.model.phase == Phase::Unlocked {
            // Releases the fingerprint reader before anything else wants it.
            locker.finger = None;
            let watchdog = locker
                .lock
                .clone()
                .filter(|_| locker.motion)
                .and_then(|lock| unlock_regardless(lock, conn.clone()));
            if watchdog.is_some() {
                locker.farewell(&mut events, &qh);
            }
            if let Some(lock) = locker.lock.take() {
                lock.unlock();
            }
            conn.flush()?;
            locker.views.clear();
            events.roundtrip(&mut locker)?;
            drop(watchdog);
            let command = locker.widgets.on_unlock.clone();
            locker.spawn(&command);
            return Ok(());
        }
        locker
            .children
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        if tell_time(&mut locker.face, &locker.widgets.clock) {
            locker.dirty = true;
        }
        if let Some(result) = pictures.as_ref().and_then(|r| r.try_recv().ok()) {
            match result {
                Ok(picture) => {
                    locker.backdrop = Some(picture);
                    locker.backdrop_changed();
                }
                Err(error) => eprintln!("hearth-lock: wallpaper: {error:#}"),
            }
        }
        while let Ok(update) = updates.try_recv() {
            locker.dirty |= locker.data.apply(update);
        }
        locker.load_frame();
        locker.load_shader();
        locker.dirty |= locker.model.expire(now);
        if locker.model.animate(now, locker.motion) {
            for view in &mut locker.views {
                view.behind = true;
            }
        }
        let delta = Seconds::new(now.duration_since(last).as_secs_f64().min(0.1))?;
        last = now;
        locker.advance(now, delta)?;
        let frame = locker.pose(now);
        let apply = locker.dirty;
        locker.draw(&qh, &frame, apply);
        events.flush()?;
        let Some(guard) = events.prepare_read() else {
            continue;
        };
        let mut fds = vec![libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let attempts = [
            locker.supervisor.active_fd(),
            locker.finger.as_ref().and_then(|(_, s)| s.active_fd()),
        ];
        fds.extend(attempts.into_iter().flatten().map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        }));
        // The prepared read and the supervisors own these descriptors through poll.
        let timeout = locker.rest(fds.len() > 1, Instant::now());
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[0].revents & libc::POLLIN != 0 {
            guard.read()?;
        }
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("hearth-lock: {error:#}");
        std::process::exit(1);
    }
}
