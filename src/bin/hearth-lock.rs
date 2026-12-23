//! Locks the session through ext-session-lock-v1 and unlocks only after PAM
//! authenticates an attempt this process started. Any failure that ends the
//! process leaves the compositor locked.

use anyhow::{Context, Result, bail, ensure};
use hearth::{
    animation::Seconds,
    gpu::Gpu,
    interactive::{InteractiveScene, PointerKind},
    lock_widgets::{self, Click, Config, Data, FingerprintOptions, Theme, Update},
    pam::{self, Policy, Supervisor},
    render::Renderer,
    resources::{AssetRef, AssetRoots, Waker},
    session_lock::{
        Backdrop, Face, Key, LockModel, LockPalette, Phase, load_backdrop, token_colors,
    },
};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_session_lock, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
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
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr::NonNull,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface},
};

/// Shorter than pam_fprintd's own 30 s, so a wait with no finger ends as a
/// free timeout instead of a failed try.
const FINGER_DEADLINE: Duration = Duration::from_secs(25);
const LEFT_BUTTON: u32 = 0x110;
/// A gap this long between loop passes means the machine slept.
const SLEPT: Duration = Duration::from_secs(10);

// The GPU surface must drop before the lock surface that backs it.
struct View {
    gpu_surface: wgpu::Surface<'static>,
    lock_surface: SessionLockSurface,
    output: wl_output::WlOutput,
    config: wgpu::SurfaceConfiguration,
    scene: InteractiveScene,
    logical: (u32, u32),
    scale: u32,
    configured: bool,
    entered: bool,
}

struct Locker {
    conn: Connection,
    instance: wgpu::Instance,
    gpu: Gpu,
    renderer: Renderer,
    template: wgpu::SurfaceConfiguration,
    compositor: CompositorState,
    outputs: OutputState,
    registry: RegistryState,
    seats: SeatState,
    shm: Shm,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<ThemedPointer>,
    modifiers: Modifiers,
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
            .map_or(1, |info| info.scale_factor.max(1) as u32);
        let mut scene = InteractiveScene::with_assets(self.roots.clone());
        scene.set_scale(scale);
        self.views.push(View {
            gpu_surface,
            lock_surface,
            output,
            config: self.template.clone(),
            scene,
            logical: (0, 0),
            scale,
            configured: false,
            entered: false,
        });
        Ok(())
    }

    fn key(&mut self, key: Key) {
        // An unlock before the compositor confirms the lock would be ignored.
        if !self.locked {
            return;
        }
        if let Some(input) = self.model.key(key)
            && self.supervisor.command(&input).is_err()
        {
            self.restart_password();
        }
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

    /// Applies the current state when `apply`, and presents every output. A
    /// frame that fails is retried or skipped: ending the process would take the
    /// password field with it.
    fn draw(&mut self, apply: bool) {
        self.dirty = false;
        let mut again = false;
        for view in self.views.iter_mut().filter(|v| v.configured) {
            if apply {
                let (w, h) = (view.logical.0 as f32, view.logical.1 as f32);
                let core = self.model.scene(w, h, &self.face, self.backdrop.as_ref());
                let widgets = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    lock_widgets::scene(&self.widgets, &self.data, &self.theme, w, h, view.entered)
                }))
                .unwrap_or_default();
                if let Err(error) = lock_widgets::apply(&mut view.scene, core, widgets) {
                    eprintln!("hearth-lock: scene: {error:#}");
                }
                if !view.entered {
                    view.entered = true;
                    again = true;
                }
            }
            if let Err(error) = present(&self.gpu, &mut self.renderer, view) {
                eprintln!("hearth-lock: draw: {error:#}");
            }
        }
        self.dirty |= again;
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
        if !self.locked {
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

fn present(gpu: &Gpu, renderer: &mut Renderer, view: &mut View) -> Result<()> {
    let scene = view.scene.scene()?;
    let frame = match view.gpu_surface.get_current_texture() {
        Ok(frame) => frame,
        Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
            view.gpu_surface.configure(&gpu.device, &view.config);
            view.gpu_surface.get_current_texture()?
        }
        // An output that is powered off hands out no frames.
        Err(wgpu::SurfaceError::Timeout) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let target = frame.texture.create_view(&Default::default());
    renderer.draw(
        gpu,
        &target,
        &scene,
        [view.config.width, view.config.height],
    )?;
    frame.present();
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
fn tell_time(face: &mut Face, twelve_hour: bool) -> bool {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // localtime_r fills the caller-owned tm.
    if unsafe { libc::localtime_r(&now, tm.as_mut_ptr()) }.is_null() {
        return false;
    }
    let tm = unsafe { tm.assume_init() };
    let day = DAYS.get(tm.tm_wday as usize).unwrap_or(&"");
    let month = MONTHS.get(tm.tm_mon as usize).unwrap_or(&"");
    let (hour, meridiem) = clock_hour(tm.tm_hour, twelve_hour);
    let hours = format!("{hour:02}");
    let minutes = format!("{:02}", tm.tm_min);
    let meridiem = meridiem.map(str::to_owned);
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
            view.config.width = configure.new_size.0.max(1) * view.scale;
            view.config.height = configure.new_size.1.max(1) * view.scale;
            view.lock_surface
                .wl_surface()
                .set_buffer_scale(view.scale as i32);
            view.gpu_surface.configure(device, &view.config);
            view.configured = true;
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
        self.model
            .set_locks(modifiers.caps_lock, modifiers.num_lock);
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
delegate_session_lock!(Locker);
delegate_registry!(Locker);

struct Options {
    policy: Policy,
    attempt: bool,
    wallpaper: Option<PathBuf>,
    config: Option<PathBuf>,
}

/// A broken config root costs the lock its theme, never its password field.
fn config_root(explicit: Option<&Path>) -> Option<PathBuf> {
    match hearth::config::Config::resolve(explicit) {
        Ok(config) => config.root().map(Path::to_owned),
        Err(error) => {
            eprintln!("hearth-lock: {error:#}; using default colours");
            None
        }
    }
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
                    "Usage: hearth-lock --service PAM_SERVICE [--config DIR] [--config-dir PAM_DIR] [--wallpaper PNG]"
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
            config_root(config.as_deref())
        },
    })
}

/// Reports once whether a finger is enrolled.
fn probe_finger(options: &FingerprintOptions) -> mpsc::Receiver<bool> {
    let (sender, receiver) = mpsc::channel();
    let user = std::env::var("USER").unwrap_or_default();
    let argv: Vec<String> = options
        .available
        .iter()
        .map(|a| a.replace("{user}", &user))
        .collect();
    thread::spawn(move || {
        let enrolled = argv.is_empty()
            || lock_widgets::run_bounded(&argv, Duration::from_secs(5))
                .is_ok_and(|output| !output.contains("no fingers enrolled"));
        let _ = sender.send(enrolled);
    });
    receiver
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
    let template = probe_surface
        .get_default_config(&gpu.adapter, 1, 1)
        .context("No supported surface configuration")?;
    drop(probe_surface);
    probe.destroy();
    let renderer = Renderer::new(&gpu, template.format);
    let session = supervisor.session.clone();
    // Decoded off the main thread so the lock never waits on a large wallpaper.
    let backdrops = options.wallpaper.map(|path| {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(load_backdrop(&path));
        });
        receiver
    });
    let root = options.config;
    let mut locker = Locker {
        conn: conn.clone(),
        instance,
        gpu,
        renderer,
        template,
        compositor,
        outputs: OutputState::new(&globals, &qh),
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        shm,
        keyboard: None,
        pointer: None,
        modifiers: Modifiers::default(),
        lock: None,
        views: Vec::new(),
        model: LockModel::new(session).with_palette(LockPalette::load(root.as_deref())),
        policy,
        supervisor,
        finger: None,
        widgets: Config::default(),
        theme: Theme::default(),
        data: Data::default(),
        roots: None,
        frame: None,
        children: Vec::new(),
        face: Face {
            hours: String::new(),
            minutes: String::new(),
            meridiem: None,
            date: String::new(),
            font_family: None,
            letter_spacing: 0.0,
        },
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
    if let Some(root) = &root {
        let fonts = root.join("fonts");
        if fonts.is_dir()
            && let Err(error) = hearth::text::load_config_fonts(&fonts)
        {
            eprintln!("hearth-lock: fonts: {error:#}");
        }
    }
    locker.widgets = Config::load(root.as_deref());
    locker.theme = Theme::new(token_colors(root.as_deref()));
    locker.face.font_family = locker.widgets.clock.font_family.clone();
    let spacing = locker.widgets.clock.letter_spacing;
    if (-100.0..=100.0).contains(&spacing) {
        locker.face.letter_spacing = spacing;
    }
    let frame = locker.widgets.avatar.as_ref().and_then(|a| a.frame.clone());
    if let (Some(root), Some(name)) = (&root, frame) {
        let assets = root.join("assets");
        match AssetRoots::open(&[assets]).and_then(|roots| {
            let asset = roots.resolve(&name)?;
            Ok((roots, asset))
        }) {
            Ok((roots, asset)) => {
                locker.roots = Some(Arc::new(roots));
                locker.frame = Some((name, asset));
            }
            Err(error) => eprintln!("hearth-lock: avatar frame: {error:#}"),
        }
    }
    for output in locker.outputs.outputs().collect::<Vec<_>>() {
        locker.add_output(&qh, output)?;
    }
    let updates: mpsc::Receiver<Update> = lock_widgets::collect(&locker.widgets);
    let fingerprint = locker.widgets.fingerprint.clone();
    let mut probe = fingerprint.as_ref().map(probe_finger);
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
            locker.views.clear();
            if let Some(lock) = locker.lock.take() {
                lock.unlock();
            }
            events.roundtrip(&mut locker)?;
            let command = locker.widgets.on_unlock.clone();
            locker.spawn(&command);
            return Ok(());
        }
        locker
            .children
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        if tell_time(&mut locker.face, locker.widgets.clock.twelve_hour) {
            locker.dirty = true;
        }
        if let Some(result) = backdrops.as_ref().and_then(|r| r.try_recv().ok()) {
            match result {
                Ok(backdrop) => locker.backdrop = Some(backdrop),
                Err(error) => eprintln!("hearth-lock: wallpaper: {error:#}"),
            }
            locker.dirty = true;
        }
        while let Ok(update) = updates.try_recv() {
            locker.dirty |= locker.data.apply(update);
        }
        locker.load_frame();
        locker.dirty |= locker.model.expire(now);
        let delta = Seconds::new(now.duration_since(last).as_secs_f64().min(0.1))?;
        last = now;
        let mut animating = false;
        let mut moved = false;
        for view in &mut locker.views {
            if view.scene.is_active() {
                let change = view.scene.advance(delta);
                moved |= change.changed;
                animating |= change.active;
            }
        }
        if locker.dirty {
            locker.draw(true);
        } else if moved {
            locker.draw(false);
        }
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
        let timeout = if animating || locker.dirty {
            16
        } else if fds.len() > 1 {
            50
        } else {
            250
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_twelve_hour_clock_tells_morning_from_evening() {
        assert_eq!(clock_hour(7, true), (7, Some("AM")));
        assert_eq!(clock_hour(19, true), (7, Some("PM")));
        assert_eq!(clock_hour(0, true), (12, Some("AM")));
        assert_eq!(clock_hour(12, true), (12, Some("PM")));
        assert_eq!(clock_hour(19, false), (19, None));
    }
}
