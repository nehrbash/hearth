//! Locks the session through ext-session-lock-v1 and unlocks only after PAM
//! authenticates an attempt this process started. Any failure exits without
//! unlocking, which leaves the compositor locked.

use anyhow::{Context, Result, bail, ensure};
use hearth::{
    gpu::Gpu,
    interactive::InteractiveScene,
    pam::{self, Policy, Supervisor},
    render::Renderer,
    session_lock::{Backdrop, Face, Key, LockModel, LockPalette, Phase, load_backdrop},
    text,
};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_output, delegate_registry, delegate_seat,
    delegate_session_lock,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
    },
    session_lock::{
        SessionLock, SessionLockHandler, SessionLockState, SessionLockSurface,
        SessionLockSurfaceConfigure,
    },
};
use std::{io, os::fd::AsRawFd, path::PathBuf, ptr::NonNull, sync::mpsc, thread, time::Duration};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_seat, wl_surface},
};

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
    keyboard: Option<wl_keyboard::WlKeyboard>,
    modifiers: Modifiers,
    lock: Option<SessionLock>,
    views: Vec<View>,
    model: LockModel,
    supervisor: Supervisor,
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
        let mut scene = InteractiveScene::new();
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
            self.model.message = "Authentication unavailable".into();
        }
        self.dirty = true;
    }

    fn pump(&mut self) -> Result<()> {
        self.supervisor.tick()?;
        while let Some(event) = self.supervisor.events.pop_front() {
            if let Some(input) = self.model.event(&event) {
                self.supervisor.command(&input)?;
            }
            self.dirty = true;
        }
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        for view in self.views.iter_mut().filter(|v| v.configured) {
            let (w, h) = view.logical;
            view.scene.apply(&self.model.scene(
                w as f32,
                h as f32,
                &self.face,
                self.backdrop.as_ref(),
            ))?;
            let scene = view.scene.scene()?;
            let frame = match view.gpu_surface.get_current_texture() {
                Ok(frame) => frame,
                Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                    view.gpu_surface.configure(&self.gpu.device, &view.config);
                    view.gpu_surface.get_current_texture()?
                }
                Err(error) => return Err(error.into()),
            };
            let target = frame.texture.create_view(&Default::default());
            self.renderer.draw(
                &self.gpu,
                &target,
                &scene,
                [view.config.width, view.config.height],
            )?;
            frame.present();
        }
        self.dirty = false;
        Ok(())
    }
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
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];

/// The local "HH:MM" clock and "WEEKDAY • D MON" date.
fn local_time() -> (String, String) {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // localtime_r fills the caller-owned tm.
    if unsafe { libc::localtime_r(&now, tm.as_mut_ptr()) }.is_null() {
        return (String::new(), String::new());
    }
    let tm = unsafe { tm.assume_init() };
    let day = DAYS.get(tm.tm_wday as usize).unwrap_or(&"");
    let month = MONTHS.get(tm.tm_mon as usize).unwrap_or(&"");
    (
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min),
        format!("{day} • {} {month}", tm.tm_mday),
    )
}

/// Measures the clock and date with the renderer's fonts so they can be centred.
fn face((clock, date): (String, String)) -> Face {
    let request = serde_json::json!({"items":[
        {"text": clock, "width": 4096, "font_size": 96},
        {"text": date, "width": 4096, "font_size": 18},
    ]});
    let (reply, _) = text::layout_json(request.to_string().as_bytes());
    let advance = |index: usize, fallback: f32| {
        reply["items"][index]["widths"][0]
            .as_f64()
            .map_or(fallback, |w| w as f32)
    };
    Face {
        clock_width: advance(0, clock.chars().count() as f32 * 56.0),
        date_width: advance(1, date.chars().count() as f32 * 11.0),
        clock,
        date,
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
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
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
delegate_session_lock!(Locker);
delegate_registry!(Locker);

struct Options {
    policy: Policy,
    attempt: bool,
    wallpaper: Option<PathBuf>,
    config: Option<PathBuf>,
}

/// A broken config root costs the lock its theme, never its password field.
fn config_root(explicit: Option<&std::path::Path>) -> Option<PathBuf> {
    match hearth::config::Config::resolve(explicit) {
        Ok(config) => config.root().map(std::path::Path::to_owned),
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
        config: config_root(config.as_deref()),
    })
}

fn run() -> Result<()> {
    pam::harden()?;
    let options = options()?;
    if options.attempt {
        return pam::run_attempt(&options.policy);
    }
    let supervisor = Supervisor::new(options.policy)?;
    let conn = Connection::connect_to_env().context("Cannot connect to Wayland")?;
    let (globals, mut events) = registry_queue_init(&conn)?;
    let qh = events.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let lock_state = SessionLockState::new(&globals, &qh);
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
        keyboard: None,
        modifiers: Modifiers::default(),
        lock: None,
        views: Vec::new(),
        model: LockModel::new(session).with_palette(LockPalette::load(options.config.as_deref())),
        supervisor,
        // Measured on the first pass of the loop, after the lock is requested.
        face: Face {
            clock: String::new(),
            clock_width: 0.0,
            date: String::new(),
            date_width: 0.0,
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
    for output in locker.outputs.outputs().collect::<Vec<_>>() {
        locker.add_output(&qh, output)?;
    }
    loop {
        events.dispatch_pending(&mut locker)?;
        ensure!(!locker.finished, "The compositor refused or ended the lock");
        locker.pump()?;
        if locker.model.phase == Phase::Unlocked {
            locker.views.clear();
            if let Some(lock) = locker.lock.take() {
                lock.unlock();
            }
            events.roundtrip(&mut locker)?;
            return Ok(());
        }
        let now = local_time();
        if now.0 != locker.face.clock {
            locker.face = face(now);
            locker.dirty = true;
        }
        if let Some(result) = backdrops.as_ref().and_then(|r| r.try_recv().ok()) {
            match result {
                Ok(backdrop) => locker.backdrop = Some(backdrop),
                Err(error) => eprintln!("hearth-lock: wallpaper: {error:#}"),
            }
            locker.dirty = true;
        }
        if locker.dirty {
            locker.draw()?;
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
        if let Some(fd) = locker.supervisor.active_fd() {
            fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // The prepared read and the supervisor own these descriptors through poll.
        let timeout = if fds.len() > 1 { 50 } else { 1000 };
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
