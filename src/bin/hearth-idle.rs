//! Runs commands after the session stays idle and before the system sleeps.
//! Idle uses ext-idle-notify-v1 notifications that honour idle inhibitors;
//! sleep uses a logind delay inhibitor so a locker can start first.

use anyhow::{Context, Result};
use hearth::idle::{self, Policy, Runner};
use smithay_client_toolkit::reexports::protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};
use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    sync::mpsc,
    thread,
    time::Duration,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat},
};
use zbus::blocking::{Connection as Bus, Proxy};

/// How long a before-sleep command gets before logind may suspend.
const SLEEP_GRACE: Duration = Duration::from_secs(2);

struct Idle {
    policy: Policy,
    runner: Runner,
}

impl Idle {
    fn run(&mut self, command: &str) {
        if let Err(error) = self.runner.run(command) {
            eprintln!("hearth-idle: {error:#}");
        }
    }
}

impl Dispatch<ExtIdleNotificationV1, usize> for Idle {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        stage: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(stage) = state.policy.stages.get(*stage).cloned() else {
            return;
        };
        match event {
            ext_idle_notification_v1::Event::Idled => state.run(&stage.idle),
            ext_idle_notification_v1::Event::Resumed => {
                if let Some(resume) = &stage.resume {
                    state.run(resume);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Idle {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Idle {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotifierV1, ()> for Idle {
    fn event(
        _: &mut Self,
        _: &ExtIdleNotifierV1,
        _: <ExtIdleNotifierV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

fn manager(bus: &Bus) -> Result<Proxy<'static>> {
    Ok(Proxy::new(
        bus,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?)
}

fn delay_sleep(manager: &Proxy<'_>) -> Result<OwnedFd> {
    let fd: zbus::zvariant::OwnedFd = manager.call(
        "Inhibit",
        &(
            "sleep",
            "hearth-idle",
            "Run the before-sleep command",
            "delay",
        ),
    )?;
    Ok(fd.into())
}

/// Sends one message per PrepareForSleep(true), holding a delay inhibitor
/// between sleeps and releasing it SLEEP_GRACE after each notice.
fn watch_sleep(sender: mpsc::Sender<()>) -> Result<()> {
    let bus = Bus::system().context("Could not reach the system bus")?;
    let manager = manager(&bus)?;
    let mut inhibitor = Some(delay_sleep(&manager)?);
    for signal in manager.receive_signal("PrepareForSleep")? {
        let starting: bool = signal.body().deserialize()?;
        if starting {
            if sender.send(()).is_err() {
                return Ok(());
            }
            thread::sleep(SLEEP_GRACE);
            inhibitor = None;
        } else if inhibitor.is_none() {
            inhibitor = Some(delay_sleep(&manager)?);
        }
    }
    drop(inhibitor);
    Ok(())
}

fn run() -> Result<()> {
    let policy = idle::parse(std::env::args().skip(1))?;
    let conn = Connection::connect_to_env().context("Could not connect to Wayland")?;
    let (globals, mut events) = registry_queue_init::<Idle>(&conn)?;
    let qh = events.handle();
    let mut state = Idle {
        policy,
        runner: Runner::default(),
    };
    if !state.policy.stages.is_empty() {
        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 1..=1, ())
            .context("Compositor has no seat")?;
        let notifier: ExtIdleNotifierV1 = globals
            .bind(&qh, 1..=1, ())
            .context("Compositor lacks ext-idle-notify-v1")?;
        for (index, stage) in state.policy.stages.iter().enumerate() {
            notifier.get_idle_notification(stage.seconds.saturating_mul(1000), &seat, &qh, index);
        }
    }
    let (sender, sleeps) = mpsc::channel();
    if state.policy.before_sleep.is_some() {
        thread::spawn(move || {
            if let Err(error) = watch_sleep(sender) {
                eprintln!("hearth-idle: before-sleep disabled: {error:#}");
            }
        });
    }
    loop {
        events.dispatch_pending(&mut state)?;
        while sleeps.try_recv().is_ok() {
            if let Some(command) = state.policy.before_sleep.clone() {
                state.run(&command);
            }
        }
        state.runner.reap();
        events.flush()?;
        let Some(guard) = events.prepare_read() else {
            continue;
        };
        let mut fd = libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Short enough that a before-sleep notice runs well inside SLEEP_GRACE.
        let ready = unsafe { libc::poll(&mut fd, 1, 100) };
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

fn main() {
    if let Err(error) = run() {
        eprintln!("hearth-idle: {error:#}");
        std::process::exit(1);
    }
}
