//! Runs commands after the session stays idle, when logind asks for a lock and
//! before the system sleeps. Idle uses ext-idle-notify-v1; sleep uses a logind
//! delay inhibitor so a locker can start first.

use anyhow::{Context, Result};
use hearth::idle::{self, Policy, Runner};
use smithay_client_toolkit::reexports::protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};
use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat},
};
use zbus::blocking::{Connection as Bus, MessageIterator, Proxy};

/// How long a before-sleep command gets before logind may suspend.
const SLEEP_GRACE: Duration = Duration::from_secs(2);
const INHIBIT_POLL: Duration = Duration::from_secs(2);

/// The options beyond [`idle::parse`].
#[derive(Debug, Default, PartialEq, Eq)]
struct Extras {
    lock: Option<String>,
    inhibit_file: Option<PathBuf>,
    audio: bool,
    charging: bool,
}

impl Extras {
    fn inhibits(&self) -> bool {
        self.audio || self.charging || self.inhibit_file.is_some()
    }
}

/// Splits this binary's own flags from the arguments of [`idle::parse`]. The
/// values of those are skipped so a command is never read as a flag.
fn split(args: impl IntoIterator<Item = String>) -> Result<(Extras, Vec<String>)> {
    let mut extras = Extras::default();
    let mut rest = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--inhibit-when-audio" => extras.audio = true,
            "--inhibit-when-charging" => extras.charging = true,
            "--inhibit-file" => {
                extras.inhibit_file = Some(
                    args.next()
                        .context("--inhibit-file requires a PATH")?
                        .into(),
                );
            }
            "--lock" => {
                let command = args.next().context("--lock requires a COMMAND")?;
                anyhow::ensure!(!command.trim().is_empty(), "--lock COMMAND is empty");
                extras.lock = Some(command);
            }
            _ => {
                let values = match arg.as_str() {
                    "--timeout" => 2,
                    "--resume" | "--before-sleep" => 1,
                    _ => 0,
                };
                rest.push(arg);
                rest.extend(args.by_ref().take(values));
            }
        }
    }
    Ok((extras, rest))
}

/// Which stages are idle, and whether idling is held off.
#[derive(Default)]
struct Gate {
    idled: Vec<bool>,
    inhibited: bool,
}

impl Gate {
    fn new(stages: usize) -> Self {
        Self {
            idled: vec![false; stages],
            inhibited: false,
        }
    }

    /// Whether `stage` should run its idle command.
    fn idled(&mut self, stage: usize) -> bool {
        match self.idled.get_mut(stage) {
            Some(idled) if !self.inhibited => {
                *idled = true;
                true
            }
            _ => false,
        }
    }

    /// Whether `stage` should run its resume command.
    fn resumed(&mut self, stage: usize) -> bool {
        self.idled.get_mut(stage).is_some_and(std::mem::take)
    }

    /// Sets the hold, returning the stages it wakes.
    fn inhibit(&mut self, inhibited: bool) -> Vec<usize> {
        self.inhibited = inhibited;
        if !inhibited {
            return Vec::new();
        }
        (0..self.idled.len()).filter(|s| self.resumed(*s)).collect()
    }
}

struct Idle {
    policy: Policy,
    runner: Runner,
    gate: Gate,
}

impl Idle {
    fn run(&mut self, command: &str) {
        if let Err(error) = self.runner.run(command) {
            eprintln!("hearth-idle: {error:#}");
        }
    }

    fn resume(&mut self, stage: usize) {
        if let Some(command) = self.policy.stages.get(stage).and_then(|s| s.resume.clone()) {
            self.run(&command);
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
        match event {
            ext_idle_notification_v1::Event::Idled if state.gate.idled(*stage) => {
                if let Some(command) = state.policy.stages.get(*stage).map(|s| s.idle.clone()) {
                    state.run(&command);
                }
            }
            ext_idle_notification_v1::Event::Resumed if state.gate.resumed(*stage) => {
                state.resume(*stage);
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

enum Notice {
    Sleep,
    Lock,
    Inhibit(bool),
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

/// Sends one notice per PrepareForSleep(true), holding a delay inhibitor
/// between sleeps and releasing it SLEEP_GRACE after each notice.
fn watch_sleep(sender: mpsc::Sender<Notice>) -> Result<()> {
    let bus = Bus::system().context("Could not reach the system bus")?;
    let manager = manager(&bus)?;
    let mut inhibitor = Some(delay_sleep(&manager)?);
    for signal in manager.receive_signal("PrepareForSleep")? {
        let starting: bool = signal.body().deserialize()?;
        if starting {
            if sender.send(Notice::Sleep).is_err() {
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

type Session = (String, u32, String, String, zbus::zvariant::OwnedObjectPath);

/// Forwards `loginctl lock-session` for any session of this user.
fn watch_lock(sender: mpsc::Sender<Notice>) -> Result<()> {
    let bus = Bus::system().context("Could not reach the system bus")?;
    let manager = manager(&bus)?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.login1")?
        .interface("org.freedesktop.login1.Session")?
        .member("Lock")?
        .build();
    let uid = unsafe { libc::getuid() };
    for message in MessageIterator::for_match_rule(rule, &bus, Some(16))? {
        let message = message?;
        let header = message.header();
        let Some(path) = header.path() else {
            continue;
        };
        let sessions: Vec<Session> = manager.call("ListSessions", &())?;
        let ours = sessions
            .iter()
            .any(|s| s.1 == uid && s.4.as_str() == path.as_str());
        if ours && sender.send(Notice::Lock).is_err() {
            break;
        }
    }
    Ok(())
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// Mains power, or no battery at all: no system battery is discharging.
fn charging(supplies: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(supplies) else {
        return false;
    };
    !entries.flatten().map(|e| e.path()).any(|p| {
        read(&p.join("type")) == "Battery"
            && read(&p.join("scope")) != "Device"
            && read(&p.join("status")) == "Discharging"
    })
}

fn playing() -> bool {
    // An unreadable player must not keep the session unlocked for good.
    hearth::mpris::inspect().is_ok_and(|snapshot| {
        snapshot
            .players
            .iter()
            .any(|p| p.playback_status == hearth::mpris::PlaybackStatus::Playing)
    })
}

fn watch_inhibit(extras: Extras, sender: mpsc::Sender<Notice>) {
    let mut held = false;
    loop {
        let now = extras.inhibit_file.as_deref().is_some_and(Path::exists)
            || extras.charging && charging(Path::new("/sys/class/power_supply"))
            || extras.audio && playing();
        if now != held {
            held = now;
            if sender.send(Notice::Inhibit(held)).is_err() {
                return;
            }
        }
        thread::sleep(INHIBIT_POLL);
    }
}

fn run() -> Result<()> {
    let (mut extras, rest) = split(std::env::args().skip(1))?;
    let lock = extras.lock.take();
    let policy = if rest.is_empty() && lock.is_some() {
        Policy::default()
    } else {
        idle::parse(rest)?
    };
    let conn = Connection::connect_to_env().context("Could not connect to Wayland")?;
    let (globals, mut events) = registry_queue_init::<Idle>(&conn)?;
    let qh = events.handle();
    let mut state = Idle {
        gate: Gate::new(policy.stages.len()),
        policy,
        runner: Runner::default(),
    };
    let notifications = if state.policy.stages.is_empty() {
        None
    } else {
        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 1..=1, ())
            .context("Compositor has no seat")?;
        let notifier: ExtIdleNotifierV1 = globals
            .bind(&qh, 1..=1, ())
            .context("Compositor lacks ext-idle-notify-v1")?;
        Some((seat, notifier))
    };
    let arm = |stages: &[idle::Stage]| -> Vec<ExtIdleNotificationV1> {
        let Some((seat, notifier)) = &notifications else {
            return Vec::new();
        };
        stages
            .iter()
            .enumerate()
            .map(|(index, stage)| {
                notifier.get_idle_notification(stage.seconds.saturating_mul(1000), seat, &qh, index)
            })
            .collect()
    };
    let mut armed = arm(&state.policy.stages);
    let (sender, notices) = mpsc::channel();
    if state.policy.before_sleep.is_some() {
        let sender = sender.clone();
        thread::spawn(move || {
            if let Err(error) = watch_sleep(sender) {
                eprintln!("hearth-idle: before-sleep disabled: {error:#}");
            }
        });
    }
    if lock.is_some() {
        let sender = sender.clone();
        thread::spawn(move || {
            if let Err(error) = watch_lock(sender) {
                eprintln!("hearth-idle: lock requests disabled: {error:#}");
            }
        });
    }
    if notifications.is_some() && extras.inhibits() {
        thread::spawn(move || watch_inhibit(extras, sender));
    }
    loop {
        events.dispatch_pending(&mut state)?;
        while let Ok(notice) = notices.try_recv() {
            match notice {
                Notice::Sleep => {
                    if let Some(command) = state.policy.before_sleep.clone() {
                        state.run(&command);
                    }
                }
                Notice::Lock => {
                    if let Some(command) = &lock {
                        state.run(command);
                    }
                }
                // Destroying the notifications restarts every countdown when
                // the hold ends.
                Notice::Inhibit(true) => {
                    armed.drain(..).for_each(|n| n.destroy());
                    for stage in state.gate.inhibit(true) {
                        state.resume(stage);
                    }
                }
                Notice::Inhibit(false) => {
                    state.gate.inhibit(false);
                    armed = arm(&state.policy.stages);
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn its_own_flags_are_split_from_the_policy() {
        let split = split(args(&[
            "--inhibit-when-audio",
            "--timeout",
            "5",
            "--lock",
            "--resume",
            "--inhibit-file",
            "--lock",
            "locker",
            "--inhibit-file",
            "/run/awake",
        ]))
        .ok();
        let expected = Extras {
            lock: Some("locker".into()),
            inhibit_file: Some("/run/awake".into()),
            audio: true,
            charging: false,
        };
        assert_eq!(
            split,
            Some((
                expected,
                args(&["--timeout", "5", "--lock", "--resume", "--inhibit-file"])
            )),
            "values of policy flags stay with them"
        );
        assert!(super::split(args(&["--lock"])).is_err());
    }

    #[test]
    fn a_hold_wakes_idle_stages_and_blocks_new_ones() {
        let mut gate = Gate::new(2);
        assert!(gate.idled(0));
        assert_eq!(gate.inhibit(true), vec![0]);
        assert!(!gate.idled(1), "held stages do not fire");
        assert!(!gate.resumed(0), "a woken stage resumes once");
        assert!(gate.inhibit(false).is_empty());
        assert!(gate.idled(1));
        assert!(gate.resumed(1));
        assert!(!gate.idled(7));
    }

    #[test]
    fn only_a_discharging_system_battery_is_not_charging() {
        let root = std::env::temp_dir().join(format!("hearth-idle-power-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let supply = |name: &str, fields: &[(&str, &str)]| {
            std::fs::create_dir_all(root.join(name)).expect("supply");
            for (field, value) in fields {
                std::fs::write(root.join(name).join(field), value).expect("field");
            }
        };
        supply(
            "mouse",
            &[
                ("type", "Battery"),
                ("scope", "Device"),
                ("status", "Discharging"),
            ],
        );
        assert!(charging(&root), "a peripheral battery does not count");
        supply("BAT0", &[("type", "Battery"), ("status", "Discharging\n")]);
        assert!(!charging(&root));
        let _ = std::fs::remove_dir_all(&root);
    }
}
