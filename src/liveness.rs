//! Producer liveness for a layer renderer: a silence watchdog, the stale and no-baseline
//! appearances, and the pidfd kill that stops a hung producer.

use std::{
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};

pub const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(2);
/// Keeps a quick producer respawn from flickering the stale marker.
pub const STALE_GRACE: Duration = Duration::from_millis(500);
pub const NO_BASELINE_TEXT_AFTER: Duration = Duration::from_secs(3);
pub const NO_BASELINE_TEXT: &str = "bar controller not running";

const KEY_PREFIX: &str = "hearth-liveness-";
const OVERLAY_ORDER: i64 = 1_000_000;
const STRIP: [f64; 4] = [0.10, 0.11, 0.13, 1.0];
const DIM: [f64; 4] = [0.04, 0.04, 0.05, 0.55];
const MARK: [f64; 4] = [0.72, 0.73, 0.76, 0.9];
const TEXT: [f64; 4] = [0.80, 0.81, 0.84, 1.0];

/// A process that can be killed without racing pid reuse.
#[derive(Debug)]
pub struct ProducerHandle(OwnedFd);

impl ProducerHandle {
    /// Resolves the connected peer's pid from `SO_PEERCRED` and pins it with a pidfd.
    ///
    /// Refuses this process: a producer that shares the renderer's pid must never be killed.
    pub fn from_peer(socket: &UnixStream) -> io::Result<Self> {
        let pid = peer_pid(socket)?;
        refuse(pid)?;
        // SO_PEERCRED is fixed at connect, so pidfd_open on its pid can pin a recycled pid if
        // the peer already exited; SO_PEERPIDFD (Linux 6.5) pins the connecting process itself.
        match peer_pidfd(socket) {
            Ok(fd) => Ok(Self(fd)),
            Err(error) if error.raw_os_error() == Some(libc::ENOPROTOOPT) => Self::from_pid(pid),
            Err(error) => Err(error),
        }
    }

    pub fn from_pid(pid: i32) -> io::Result<Self> {
        refuse(pid)?;
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd as i32) }))
    }

    pub fn kill(&self) -> io::Result<()> {
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn refuse(pid: i32) -> io::Result<()> {
    if pid <= 1 || pid == std::process::id() as i32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to track pid",
        ));
    }
    Ok(())
}

/// The asm-generic value; libc does not export it for every Linux target yet.
const SO_PEERPIDFD: libc::c_int = 77;

fn peer_pidfd(socket: &UnixStream) -> io::Result<OwnedFd> {
    let mut fd: libc::c_int = -1;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_PEERPIDFD,
            (&raw mut fd).cast(),
            &mut length,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    if fd < 0 {
        return Err(io::Error::other("SO_PEERPIDFD returned no descriptor"));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn peer_pid(socket: &UnixStream) -> io::Result<i32> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut length,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(credentials.pid)
}

/// Shared between the channel thread, which records pings and the producer, and the
/// render loop, which reads them. Lock-free for the ping path.
#[derive(Debug)]
pub struct Heartbeat {
    base: Instant,
    /// Milliseconds since `base` plus one; zero means never.
    last: AtomicU64,
    producer: Mutex<Option<ProducerHandle>>,
}

impl Default for Heartbeat {
    fn default() -> Self {
        Self::new()
    }
}

impl Heartbeat {
    pub fn new() -> Self {
        Self {
            base: Instant::now(),
            last: AtomicU64::new(0),
            producer: Mutex::new(None),
        }
    }

    pub fn beat(&self) {
        let elapsed = self
            .base
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX - 1)) as u64;
        self.last.fetch_max(elapsed + 1, Ordering::AcqRel);
    }

    pub fn last_beat(&self) -> Option<Instant> {
        match self.last.load(Ordering::Acquire) {
            0 => None,
            stamp => Some(self.base + Duration::from_millis(stamp - 1)),
        }
    }

    /// Replaces the tracked producer and counts the adoption as a beat.
    pub fn adopt(&self, producer: ProducerHandle) {
        if let Ok(mut slot) = self.producer.lock() {
            *slot = Some(producer);
        }
        self.beat();
    }

    /// Kills the tracked producer once; returns whether one was tracked.
    pub fn kill_producer(&self) -> bool {
        let Some(producer) = self.producer.lock().ok().and_then(|mut slot| slot.take()) else {
            return false;
        };
        match producer.kill() {
            Ok(()) => true,
            Err(error) => {
                eprintln!("liveness: cannot kill stalled producer: {error}");
                false
            }
        }
    }
}

/// What the renderer should draw on top of the producer's retained scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appearance {
    Live,
    /// Within the grace the scene is drawn as it was.
    Stale {
        dimmed: bool,
    },
    NoBaseline {
        message: bool,
    },
}

impl Appearance {
    /// Whether the producer may receive input and the surface may take it.
    pub fn takes_input(self) -> bool {
        matches!(self, Self::Live)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Live,
    Stale { since: Instant },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tick {
    pub appearance: Appearance,
    /// True once per stall: the caller should kill the producer.
    pub kill: bool,
    /// When `tick` next needs calling to see a change without any other event.
    pub deadline: Option<Instant>,
}

#[derive(Debug)]
pub struct Liveness {
    timeout: Option<Duration>,
    started: Instant,
    baseline: bool,
    connected: bool,
    last_beat: Instant,
    phase: Phase,
}

impl Liveness {
    pub fn new(timeout: Option<Duration>, now: Instant) -> Self {
        Self {
            timeout,
            started: now,
            baseline: false,
            connected: false,
            last_beat: now,
            phase: Phase::Live,
        }
    }

    /// The channel's committed state, from a baseline, a patch, or the owner leaving.
    pub fn snapshot(&mut self, connected: bool, now: Instant) {
        self.connected = connected;
        if connected {
            self.baseline = true;
            self.beat(now);
        } else if self.baseline {
            self.mark_stale(now);
        }
    }

    pub fn beat(&mut self, at: Instant) {
        if !self.baseline || !self.connected || at < self.last_beat {
            return;
        }
        self.last_beat = at;
        self.phase = Phase::Live;
    }

    fn mark_stale(&mut self, now: Instant) {
        if matches!(self.phase, Phase::Live) {
            self.phase = Phase::Stale { since: now };
        }
    }

    pub fn tick(&mut self, now: Instant) -> Tick {
        if !self.baseline {
            let since = now.saturating_duration_since(self.started);
            let message = since >= NO_BASELINE_TEXT_AFTER;
            return Tick {
                appearance: Appearance::NoBaseline { message },
                kill: false,
                deadline: (!message).then_some(self.started + NO_BASELINE_TEXT_AFTER),
            };
        }
        let mut kill = false;
        if let (Phase::Live, Some(timeout)) = (self.phase, self.timeout)
            && now.saturating_duration_since(self.last_beat) >= timeout
        {
            self.phase = Phase::Stale { since: now };
            kill = true;
        }
        match self.phase {
            Phase::Live => Tick {
                appearance: Appearance::Live,
                kill,
                deadline: self.timeout.map(|timeout| self.last_beat + timeout),
            },
            Phase::Stale { since } => {
                let dimmed = now.saturating_duration_since(since) >= STALE_GRACE;
                Tick {
                    appearance: Appearance::Stale { dimmed },
                    kill,
                    deadline: (!dimmed).then_some(since + STALE_GRACE),
                }
            }
        }
    }
}

fn node(key: &str, value: Value) -> Value {
    let mut value = value;
    value["key"] = json!(format!("{KEY_PREFIX}{key}"));
    value
}

/// Nodes the renderer appends to the producer's own for `appearance`, in surface pixels.
pub fn overlay_nodes(appearance: Appearance, width: f32, height: f32) -> Vec<Value> {
    let (width, height) = (f64::from(width.max(1.0)), f64::from(height.max(1.0)));
    match appearance {
        Appearance::Live | Appearance::Stale { dimmed: false } => Vec::new(),
        Appearance::Stale { dimmed: true } => {
            let side = 6.0_f64.min(width / 2.0).min(height / 2.0);
            vec![
                node(
                    "dim",
                    json!({"kind":"rect","order":OVERLAY_ORDER,"bounds":[0.0,0.0,width,height],"color":DIM}),
                ),
                node(
                    "mark",
                    json!({"kind":"rect","order":OVERLAY_ORDER + 1,"bounds":[2.0,2.0,side,side],"color":MARK}),
                ),
            ]
        }
        Appearance::NoBaseline { message } => {
            let mut nodes = vec![node(
                "strip",
                json!({"kind":"rect","order":OVERLAY_ORDER,"bounds":[0.0,0.0,width,height],"color":STRIP}),
            )];
            if message {
                nodes.push(node(
                    "text",
                    json!({"kind":"text","order":OVERLAY_ORDER + 1,"text":NO_BASELINE_TEXT,
                        "font_size":10.0,"bounds":[4.0,4.0,(width - 8.0).max(1.0),(height - 8.0).max(1.0)],
                        "color":TEXT}),
                ));
            }
            nodes
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use anyhow::{Context, Result};

    use super::*;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    fn live(base: Instant) -> Liveness {
        let mut liveness = Liveness::new(Some(DEFAULT_STALL_TIMEOUT), base);
        liveness.snapshot(true, base);
        liveness
    }

    #[test]
    fn silence_past_the_timeout_goes_stale_and_kills_once() {
        let base = Instant::now();
        let mut liveness = live(base);
        assert_eq!(liveness.tick(at(base, 1999)).appearance, Appearance::Live);
        let tick = liveness.tick(at(base, 2000));
        assert!(tick.kill);
        assert_eq!(tick.appearance, Appearance::Stale { dimmed: false });
        assert!(!liveness.tick(at(base, 2100)).kill);
    }

    #[test]
    fn dim_waits_out_the_grace() {
        let base = Instant::now();
        let mut liveness = live(base);
        liveness.tick(at(base, 2000));
        assert_eq!(
            liveness.tick(at(base, 2499)).appearance,
            Appearance::Stale { dimmed: false }
        );
        assert_eq!(
            liveness.tick(at(base, 2500)).appearance,
            Appearance::Stale { dimmed: true }
        );
    }

    #[test]
    fn pings_keep_the_producer_live() {
        let base = Instant::now();
        let mut liveness = live(base);
        for step in 1..=20 {
            liveness.beat(at(base, step * 250));
            assert_eq!(
                liveness.tick(at(base, step * 250 + 100)).appearance,
                Appearance::Live
            );
        }
    }

    #[test]
    fn disconnect_is_stale_at_once_and_a_new_baseline_recovers() {
        let base = Instant::now();
        let mut liveness = live(base);
        liveness.snapshot(false, at(base, 100));
        let tick = liveness.tick(at(base, 100));
        assert_eq!(tick.appearance, Appearance::Stale { dimmed: false });
        assert!(!tick.kill);
        liveness.beat(at(base, 150));
        assert!(!liveness.tick(at(base, 160)).appearance.takes_input());
        liveness.snapshot(true, at(base, 300));
        assert_eq!(liveness.tick(at(base, 310)).appearance, Appearance::Live);
    }

    #[test]
    fn a_late_ping_revives_a_connected_stall() {
        let base = Instant::now();
        let mut liveness = live(base);
        liveness.tick(at(base, 2000));
        liveness.beat(at(base, 2100));
        assert_eq!(liveness.tick(at(base, 2110)).appearance, Appearance::Live);
    }

    #[test]
    fn no_baseline_strips_then_explains_and_never_kills() {
        let base = Instant::now();
        let mut liveness = Liveness::new(Some(DEFAULT_STALL_TIMEOUT), base);
        let first = liveness.tick(at(base, 10));
        assert_eq!(first.appearance, Appearance::NoBaseline { message: false });
        assert_eq!(first.deadline, Some(at(base, 3000)));
        let later = liveness.tick(at(base, 3000));
        assert_eq!(later.appearance, Appearance::NoBaseline { message: true });
        assert!(!later.kill);
        liveness.beat(at(base, 3100));
        assert!(!liveness.tick(at(base, 9000)).appearance.takes_input());
    }

    #[test]
    fn no_timeout_never_stalls() {
        let base = Instant::now();
        let mut liveness = Liveness::new(None, base);
        liveness.snapshot(true, base);
        let tick = liveness.tick(at(base, 60_000));
        assert_eq!(tick.appearance, Appearance::Live);
        assert_eq!(tick.deadline, None);
    }

    #[test]
    fn overlay_nodes_are_valid_scene_nodes() -> Result<()> {
        for appearance in [
            Appearance::Live,
            Appearance::Stale { dimmed: true },
            Appearance::NoBaseline { message: false },
            Appearance::NoBaseline { message: true },
        ] {
            let nodes = overlay_nodes(appearance, 48.0, 1080.0);
            crate::interactive::validate_nodes(&nodes)?;
        }
        assert!(overlay_nodes(Appearance::Stale { dimmed: false }, 48.0, 1080.0).is_empty());
        let text = overlay_nodes(Appearance::NoBaseline { message: true }, 48.0, 1080.0);
        assert_eq!(
            text.last().and_then(|n| n["text"].as_str()),
            Some(NO_BASELINE_TEXT)
        );
        Ok(())
    }

    #[test]
    fn overlay_survives_a_tiny_surface() -> Result<()> {
        let nodes = overlay_nodes(Appearance::Stale { dimmed: true }, 1.0, 1.0);
        crate::interactive::validate_nodes(&nodes)
    }

    #[test]
    fn heartbeat_reports_the_latest_beat() {
        let heartbeat = Heartbeat::new();
        assert_eq!(heartbeat.last_beat(), None);
        heartbeat.beat();
        let first = heartbeat.last_beat();
        assert!(first.is_some());
        std::thread::sleep(Duration::from_millis(3));
        heartbeat.beat();
        assert!(heartbeat.last_beat() > first);
    }

    #[test]
    fn pidfd_kill_stops_the_tracked_process() -> Result<()> {
        let mut child = Command::new("sleep").arg("30").spawn()?;
        let heartbeat = Heartbeat::new();
        heartbeat.adopt(ProducerHandle::from_pid(child.id() as i32)?);
        assert!(heartbeat.kill_producer());
        let status = child.wait()?;
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(9)
        );
        assert!(!heartbeat.kill_producer());
        Ok(())
    }

    #[test]
    fn a_peer_that_is_this_process_is_never_tracked() -> Result<()> {
        let (ours, _theirs) = UnixStream::pair()?;
        assert!(ProducerHandle::from_peer(&ours).is_err());
        assert!(ProducerHandle::from_pid(1).is_err());
        assert!(ProducerHandle::from_pid(std::process::id() as i32).is_err());
        Ok(())
    }

    #[test]
    fn peer_pidfd_pins_the_connecting_process() -> Result<()> {
        let (ours, _theirs) = UnixStream::pair()?;
        let fd = peer_pidfd(&ours)?;
        let status = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?;
        let pid = status
            .lines()
            .find_map(|line| line.strip_prefix("Pid:"))
            .map(str::trim)
            .context("pidfd fdinfo has no Pid")?;
        assert_eq!(pid, std::process::id().to_string());
        Ok(())
    }

    #[test]
    fn peer_credentials_name_the_other_process() -> Result<()> {
        let (ours, theirs) = UnixStream::pair()?;
        assert_eq!(peer_pid(&ours)?, std::process::id() as i32);
        drop(theirs);
        Ok(())
    }
}
