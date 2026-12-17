use crate::hypr_dispatch::Dispatch;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_BYTES: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_millis(600);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Workspace {
    pub id: i64,
    pub name: String,
    pub monitor: String,
    pub windows: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Monitor {
    pub name: String,
    pub focused: bool,
    pub active_workspace: i64,
    pub special_workspace: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub instance: String,
    pub monitors: Vec<Monitor>,
    pub workspaces: Vec<Workspace>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveClient {
    pub title: String,
    pub class: String,
}

impl WorkspaceSnapshot {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            valid_signature(&self.instance),
            "Invalid compositor instance"
        );
        ensure!(
            self.monitors.len() <= 32 && self.workspaces.len() <= 512,
            "Compositor state exceeds collection limits"
        );
        let mut monitors = HashSet::new();
        let mut ids = HashSet::new();
        for monitor in &self.monitors {
            ensure!(
                !monitor.name.is_empty()
                    && monitor.name.len() <= 256
                    && monitors.insert(&monitor.name),
                "Invalid or duplicate monitor"
            );
        }
        ensure!(
            self.monitors.iter().filter(|m| m.focused).count() <= 1,
            "Multiple focused monitors"
        );
        for workspace in &self.workspaces {
            ensure!(
                ids.insert(workspace.id)
                    && workspace.name.len() <= 1024
                    && workspace.monitor.len() <= 256,
                "Invalid or duplicate workspace"
            );
        }
        Ok(())
    }

    pub fn from_hyprland(instance: &str, monitors: &[u8], workspaces: &[u8]) -> Result<Self> {
        ensure!(
            monitors.len() <= MAX_BYTES && workspaces.len() <= MAX_BYTES,
            "Compositor reply exceeds 1 MiB"
        );
        #[derive(Deserialize)]
        struct RawMonitor {
            name: String,
            focused: bool,
            #[serde(rename = "activeWorkspace")]
            active: WorkspaceRef,
            #[serde(rename = "specialWorkspace")]
            special: WorkspaceRef,
        }
        #[derive(Deserialize)]
        struct RawWorkspace {
            id: Option<i64>,
            name: String,
            monitor: String,
            windows: u32,
        }
        let raw: Vec<RawMonitor> = serde_json::from_slice(monitors)?;
        let raw_workspaces: Vec<RawWorkspace> = serde_json::from_slice(workspaces)?;
        let mut result = Self {
            instance: instance.into(),
            monitors: raw
                .into_iter()
                .map(|m| {
                    Ok(Monitor {
                        name: m.name,
                        focused: m.focused,
                        active_workspace: m
                            .active
                            .id
                            .context("Monitor active workspace has no id")?,
                        special_workspace: special_ref_id(&m.special),
                    })
                })
                .collect::<Result<_>>()?,
            workspaces: raw_workspaces
                .into_iter()
                .map(|w| {
                    let id = match w.id {
                        Some(id) => id,
                        None => special_name_id(&w.name).with_context(|| {
                            format!("Workspace {:?} has no id and is not special", w.name)
                        })?,
                    };
                    Ok(Workspace {
                        id,
                        name: w.name,
                        monitor: w.monitor,
                        windows: w.windows,
                    })
                })
                .collect::<Result<_>>()?,
        };
        result.monitors.sort_by(|a, b| a.name.cmp(&b.name));
        result.workspaces.sort_by_key(|w| w.id);
        result.validate()?;
        Ok(result)
    }
}

// Hyprland >= 0.57 sends null ids for special workspaces; consumers expect a stable negative id.
fn special_name_id(name: &str) -> Option<i64> {
    name.starts_with("special:").then(|| {
        let hash = name.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
        -(1_000_000 + (hash % 1_000_000_000) as i64)
    })
}

#[derive(Deserialize)]
struct WorkspaceRef {
    id: Option<i64>,
    #[serde(default)]
    name: String,
}

fn special_ref_id(special: &WorkspaceRef) -> Option<i64> {
    match special.id {
        Some(id) if id != 0 => Some(id),
        _ => special_name_id(&special.name),
    }
}

#[derive(Clone, Debug)]
pub struct Instance {
    pub signature: String,
    pub wayland_socket: String,
    pub directory: PathBuf,
}

fn valid_signature(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

impl Instance {
    pub fn from_instances_json(
        runtime: &Path,
        display: &str,
        explicit: Option<&str>,
        bytes: &[u8],
    ) -> Result<Self> {
        ensure!(bytes.len() <= MAX_BYTES, "Instance list exceeds 1 MiB");
        #[derive(Deserialize)]
        struct Record {
            instance: String,
            wl_socket: String,
        }
        let instances: Vec<Record> = serde_json::from_slice(bytes)?;
        let matches: Vec<_> = instances
            .into_iter()
            .filter(|i| {
                explicit.map_or(i.wl_socket == display, |signature| {
                    i.instance == signature && i.wl_socket == display
                })
            })
            .collect();
        ensure!(
            matches.len() == 1,
            "Expected one compositor matching Wayland display {display}; select an explicit current instance"
        );
        let selected = &matches[0];
        ensure!(
            valid_signature(&selected.instance),
            "Invalid compositor signature"
        );
        Ok(Self {
            signature: selected.instance.clone(),
            wayland_socket: selected.wl_socket.clone(),
            directory: runtime.join("hypr").join(&selected.instance),
        })
    }

    pub fn discover(explicit: Option<&str>) -> Result<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is missing")?;
        let display = std::env::var("WAYLAND_DISPLAY").context("WAYLAND_DISPLAY is missing")?;
        let output = Command::new("hyprctl")
            .args(["instances", "-j"])
            .output()
            .context("Discover compositor instances")?;
        ensure!(output.status.success(), "hyprctl instance discovery failed");
        // Session environments can retain the signature of an exited compositor.
        Self::from_instances_json(Path::new(&runtime), &display, explicit, &output.stdout)
    }

    pub fn snapshot(&self) -> Result<WorkspaceSnapshot> {
        let monitors = request(&self.directory.join(".socket.sock"), b"j/monitors")?;
        let workspaces = request(&self.directory.join(".socket.sock"), b"j/workspaces")?;
        let after = request(&self.directory.join(".socket.sock"), b"j/monitors")?;
        let before = WorkspaceSnapshot::from_hyprland(&self.signature, &monitors, &workspaces)?;
        let after = WorkspaceSnapshot::from_hyprland(&self.signature, &after, &workspaces)?;
        ensure!(
            before.monitors == after.monitors,
            "Monitor/workspace selection changed during inspection"
        );
        Ok(after)
    }

    pub fn active_client(&self) -> Result<Option<ActiveClient>> {
        let bytes = request(&self.directory.join(".socket.sock"), b"j/activewindow")?;
        decode_active_client(&bytes)
    }
}

fn decode_active_client(bytes: &[u8]) -> Result<Option<ActiveClient>> {
    ensure!(
        bytes.len() <= MAX_BYTES,
        "Active client reply exceeds 1 MiB"
    );
    #[derive(Deserialize)]
    struct RawActiveClient {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        class: Option<String>,
        #[serde(default, rename = "initialClass")]
        initial_class: Option<String>,
    }
    let raw: RawActiveClient = serde_json::from_slice(bytes)?;
    let class = raw.class.or(raw.initial_class).unwrap_or_default();
    let title = raw.title.unwrap_or_else(|| class.clone());
    ensure!(
        title.len() <= 4096
            && class.len() <= 4096
            && !title.contains('\0')
            && !class.contains('\0'),
        "Active client text exceeds bounds"
    );
    if title.is_empty() && class.is_empty() {
        Ok(None)
    } else {
        Ok(Some(ActiveClient { title, class }))
    }
}

#[derive(Clone, Debug)]
pub struct WorkspaceAction {
    observed: WorkspaceSnapshot,
    monitor: String,
    workspace_id: i64,
}

impl WorkspaceAction {
    pub fn capture(observed: &WorkspaceSnapshot, monitor: &str, workspace_id: i64) -> Result<Self> {
        observed.validate()?;
        ensure!(
            observed.monitors.iter().any(|entry| entry.name == monitor),
            "Selected monitor is not present in the displayed state"
        );
        ensure!(
            observed
                .workspaces
                .iter()
                .any(|workspace| workspace.id == workspace_id)
                || (1..=7).contains(&workspace_id),
            "Workspace is not present in the displayed state"
        );
        Ok(Self {
            observed: observed.clone(),
            monitor: monitor.into(),
            workspace_id,
        })
    }

    pub fn workspace_id(&self) -> i64 {
        self.workspace_id
    }

    fn command(&self, current: &WorkspaceSnapshot) -> Result<Vec<Dispatch>> {
        current.validate()?;
        ensure!(
            current.instance == self.observed.instance,
            "Compositor instance changed since the workspace was displayed"
        );
        ensure!(
            current
                .monitors
                .iter()
                .any(|monitor| monitor.name == self.monitor),
            "Selected monitor disappeared"
        );
        ensure!(
            valid_dispatch_name(&self.monitor),
            "Invalid selected monitor name"
        );
        let old_workspace = self
            .observed
            .workspaces
            .iter()
            .find(|workspace| workspace.id == self.workspace_id);
        if let Some(old) = old_workspace {
            let fresh = current
                .workspaces
                .iter()
                .find(|workspace| workspace.id == old.id)
                .context("Workspace disappeared since the click target was displayed")?;
            ensure!(
                fresh.name == old.name && fresh.monitor == old.monitor,
                "Workspace identity or monitor changed since it was displayed"
            );
        }
        let target_monitor = current
            .workspaces
            .iter()
            .find(|workspace| workspace.id == self.workspace_id)
            .map_or(self.monitor.as_str(), |workspace| {
                workspace.monitor.as_str()
            });
        ensure!(
            valid_dispatch_name(target_monitor)
                && current
                    .monitors
                    .iter()
                    .any(|monitor| monitor.name == target_monitor),
            "Workspace output is unavailable"
        );
        let target = if self.workspace_id < 0 {
            let workspace = current
                .workspaces
                .iter()
                .find(|workspace| workspace.id == self.workspace_id)
                .context("Special workspace disappeared")?;
            let name = workspace
                .name
                .strip_prefix("special:")
                .context("Invalid special workspace name")?;
            ensure!(valid_dispatch_name(name), "Invalid special workspace name");
            Dispatch::ToggleSpecial(name.into())
        } else {
            Dispatch::Workspace(self.workspace_id)
        };
        Ok(vec![Dispatch::FocusMonitor(target_monitor.into()), target])
    }
}

fn valid_dispatch_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

pub struct WorkspaceActions {
    requests: Option<mpsc::SyncSender<WorkspaceAction>>,
    worker: Option<JoinHandle<()>>,
}

impl WorkspaceActions {
    pub fn start(instance: Instance) -> Result<Self> {
        let (requests, receiver) = mpsc::sync_channel::<WorkspaceAction>(1);
        let worker = thread::Builder::new()
            .name("hearth-workspace-action".into())
            .spawn(move || {
                while let Ok(action) = receiver.recv() {
                    let result = instance
                        .snapshot()
                        .and_then(|snapshot| action.command(&snapshot))
                        .and_then(|dispatches| crate::hypr_dispatch::run(&instance, &dispatches));
                    if let Err(error) = result {
                        eprintln!("Workspace action cancelled or failed: {error}");
                    }
                }
            })?;
        Ok(Self {
            requests: Some(requests),
            worker: Some(worker),
        })
    }

    pub fn submit(&self, action: WorkspaceAction) -> Result<()> {
        self.requests
            .as_ref()
            .context("Workspace action worker is stopped")?
            .try_send(action)
            .context("Workspace action worker is busy")
    }
}

impl Drop for WorkspaceActions {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn wait_fd(fd: RawFd, events: i16, deadline: Instant) -> io::Result<()> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Compositor IPC deadline exceeded",
            ));
        }
        let mut poll = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let result = unsafe {
            libc::poll(
                &mut poll,
                1,
                left.as_millis().max(1).min(i32::MAX as u128) as i32,
            )
        };
        if result > 0 {
            return Ok(());
        }
        if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error());
        }
    }
}

pub(crate) fn connect(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid IPC socket path",
        ));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (target, byte) in address.sun_path.iter_mut().zip(bytes) {
        *target = *byte as libc::c_char;
    }
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let result = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            &address as *const _ as *const libc::sockaddr,
            std::mem::size_of_val(&address) as libc::socklen_t,
        )
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
        wait_fd(fd.as_raw_fd(), libc::POLLOUT, deadline)?;
    }
    let stream = UnixStream::from(fd);
    if let Some(error) = stream.take_error()? {
        return Err(error);
    }
    Ok(stream)
}

pub(crate) fn request(path: &Path, command: &[u8]) -> Result<Vec<u8>> {
    let deadline = Instant::now() + DEADLINE;
    let mut stream = connect(path, deadline)?;
    let mut written = 0;
    while written < command.len() {
        match stream.write(&command[written..]) {
            Ok(0) => bail!("Compositor closed command socket"),
            Ok(count) => written += count,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                wait_fd(stream.as_raw_fd(), libc::POLLOUT, deadline)?
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    let mut result = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return Ok(result),
            Ok(count) => {
                ensure!(
                    result.len() + count <= MAX_BYTES,
                    "Compositor reply exceeds 1 MiB"
                );
                result.extend_from_slice(&buffer[..count]);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                wait_fd(stream.as_raw_fd(), libc::POLLIN, deadline)?
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
        ensure!(
            Instant::now() < deadline,
            "Compositor IPC deadline exceeded"
        );
    }
}

#[derive(Default)]
pub struct WorkspaceUpdate {
    pub snapshot: Option<WorkspaceSnapshot>,
    pub error: Option<String>,
}

pub struct WorkspaceFeed {
    updates: Arc<Mutex<WorkspaceUpdate>>,
    notifications: UnixStream,
    stop: UnixStream,
    worker: Option<JoinHandle<()>>,
}

impl WorkspaceFeed {
    pub fn start(instance: Instance) -> io::Result<Self> {
        let (notifications, mut notify) = UnixStream::pair()?;
        notifications.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        let (stop, stop_reader) = UnixStream::pair()?;
        let updates = Arc::new(Mutex::new(WorkspaceUpdate::default()));
        let worker_updates = updates.clone();
        let worker = thread::Builder::new()
            .name("hearth-compositor".into())
            .spawn(move || {
                let mut previous = None;
                let mut previous_error = None;
                let mut publish = |result: Result<WorkspaceSnapshot>| {
                    if let Ok(mut slot) = worker_updates.lock() {
                        match result {
                            Ok(snapshot) => {
                                if previous.as_ref() == Some(&snapshot) && previous_error.is_none()
                                {
                                    return;
                                }
                                previous = Some(snapshot.clone());
                                previous_error = None;
                                slot.snapshot = Some(snapshot);
                                slot.error = None;
                            }
                            Err(error) => {
                                let message = error.to_string();
                                if previous_error.as_ref() == Some(&message) {
                                    return;
                                }
                                previous_error = Some(message.clone());
                                slot.error = Some(message);
                            }
                        }
                        let _ = notify.write(&[1]);
                    }
                };
                loop {
                    let result = follow_events(&instance, &stop_reader, &mut publish);
                    match result {
                        Ok(()) => break,
                        Err(error) => publish(Err(error)),
                    }
                    if stop_ready(&stop_reader, 1000) {
                        break;
                    }
                }
            })?;
        Ok(Self {
            updates,
            notifications,
            stop,
            worker: Some(worker),
        })
    }

    pub fn update_fd(&self) -> RawFd {
        self.notifications.as_raw_fd()
    }

    pub fn drain_notifications(&self) -> io::Result<()> {
        let mut reader = &self.notifications;
        let mut bytes = [0; 128];
        loop {
            match reader.read(&mut bytes) {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    pub fn take_update(&self) -> WorkspaceUpdate {
        self.updates
            .lock()
            .map(|mut slot| std::mem::take(&mut *slot))
            .unwrap_or_default()
    }
}

impl Drop for WorkspaceFeed {
    fn drop(&mut self) {
        let _ = self.stop.write(&[1]);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn stop_ready(stop: &UnixStream, timeout: i32) -> bool {
    let mut poll = libc::pollfd {
        fd: stop.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut poll, 1, timeout) > 0 }
}

fn relevant_event(line: &[u8]) -> bool {
    let event = line.split(|byte| *byte == b'>').next().unwrap_or_default();
    [
        b"workspace".as_slice(),
        b"focusedmon",
        b"createworkspace",
        b"destroyworkspace",
        b"moveworkspace",
        b"monitoradded",
        b"monitorremoved",
        b"openwindow",
        b"closewindow",
        b"movewindow",
        b"activespecial",
        b"configreloaded",
    ]
    .iter()
    .any(|prefix| event.starts_with(prefix))
}

fn follow_events(
    instance: &Instance,
    stop: &UnixStream,
    publish: &mut impl FnMut(Result<WorkspaceSnapshot>),
) -> Result<()> {
    let mut stream = connect(
        &instance.directory.join(".socket2.sock"),
        Instant::now() + DEADLINE,
    )?;
    // Subscribe before reading state so changes during the initial fetch remain queued.
    publish(instance.snapshot());
    let mut partial = Vec::new();
    loop {
        let mut fds = [
            libc::pollfd {
                fd: stop.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let result = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[0].revents != 0 {
            return Ok(());
        }
        if stop_ready(stop, 25) {
            return Ok(());
        }
        let mut changed = false;
        let mut buffer = [0; 8192];
        let mut received = 0;
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => bail!("Compositor event socket disconnected; retaining last known state"),
                Ok(count) => {
                    partial.extend_from_slice(&buffer[..count]);
                    received += count;
                    ensure!(partial.len() <= 65536, "Compositor event exceeds 64 KiB");
                    while let Some(end) = partial.iter().position(|byte| *byte == b'\n') {
                        changed |= relevant_event(&partial[..end]);
                        partial.drain(..=end);
                    }
                    if received >= 65536 {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        if changed {
            publish(instance.snapshot());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    const MONITORS: &[u8] = br#"[{"name":"DP-1","focused":true,"activeWorkspace":{"id":12},"specialWorkspace":{"id":-98}}]"#;
    const WORKSPACES: &[u8] = br#"[{"id":12,"name":"writing","monitor":"DP-1","windows":2},{"id":-98,"name":"special:mini","monitor":"DP-1","windows":1}]"#;

    #[test]
    fn active_client_decoder_handles_empty_and_fallback_class() {
        assert!(
            decode_active_client(b"{}\n")
                .expect("empty active client")
                .is_none()
        );
        assert_eq!(
            decode_active_client(br#"{"initialClass":"editor"}"#).expect("active client"),
            Some(ActiveClient {
                title: "editor".into(),
                class: "editor".into(),
            })
        );
    }

    #[test]
    fn discovers_current_display_and_rejects_ambiguous_or_stale_explicit_instances() {
        let instances=br#"[{"instance":"current","wl_socket":"wayland-1"},{"instance":"other","wl_socket":"wayland-2"}]"#;
        let instance = Instance::from_instances_json(
            Path::new("/run/user/1000"),
            "wayland-1",
            None,
            instances,
        )
        .expect("current");
        assert_eq!(instance.signature, "current");
        assert!(
            Instance::from_instances_json(Path::new("/tmp"), "wayland-1", Some("stale"), instances)
                .is_err()
        );
        assert!(
            Instance::from_instances_json(Path::new("/tmp"), "wayland-1", Some("other"), instances)
                .is_err()
        );
        let ambiguous=br#"[{"instance":"a","wl_socket":"wayland-1"},{"instance":"b","wl_socket":"wayland-1"}]"#;
        assert!(
            Instance::from_instances_json(Path::new("/tmp"), "wayland-1", None, ambiguous).is_err()
        );
        assert!(
            Instance::from_instances_json(Path::new("/tmp"), "wayland-1", Some("a"), ambiguous)
                .is_ok()
        );
    }

    #[test]
    fn preserves_named_and_negative_workspaces_and_rejects_duplicates() {
        let mut snapshot =
            WorkspaceSnapshot::from_hyprland("current", MONITORS, WORKSPACES).expect("snapshot");
        assert_eq!(snapshot.workspaces[0].id, -98);
        assert_eq!(snapshot.workspaces[1].name, "writing");
        snapshot.workspaces.push(snapshot.workspaces[0].clone());
        assert!(snapshot.validate().is_err());
        assert!(WorkspaceSnapshot::from_hyprland("../other", MONITORS, WORKSPACES).is_err());
        assert!(WorkspaceSnapshot::from_hyprland("current", b"[]", b"bad").is_err());
    }

    const NEW_MONITORS: &[u8] = br#"[{"name":"DP-3","focused":true,"activeWorkspace":{"address":"5","id":5,"type":"normal","name":"5"},"specialWorkspace":{"address":"special:mini","type":"special","name":"special:mini"}},{"name":"DP-4","focused":false,"activeWorkspace":{"address":"6","id":6,"type":"normal","name":"6"},"specialWorkspace":{"address":"","type":"","name":""}}]"#;
    const NEW_WORKSPACES: &[u8] = br#"[{"id":5,"name":"5","monitor":"DP-3","windows":1},{"id":null,"name":"special:mini","monitor":"DP-3","windows":1},{"id":6,"name":"6","monitor":"DP-4","windows":0}]"#;

    fn assert_special_mini(snapshot: &WorkspaceSnapshot, monitor: &str) -> i64 {
        let special = snapshot
            .workspaces
            .iter()
            .find(|w| w.name == "special:mini")
            .expect("special workspace");
        assert!(special.id < 0);
        let entry = snapshot
            .monitors
            .iter()
            .find(|m| m.name == monitor)
            .expect("monitor");
        assert_eq!(entry.special_workspace, Some(special.id));
        let action = WorkspaceAction::capture(snapshot, monitor, special.id).expect("action");
        assert_eq!(
            action.command(snapshot).expect("command"),
            [
                Dispatch::FocusMonitor(monitor.into()),
                Dispatch::ToggleSpecial("mini".into())
            ]
        );
        special.id
    }

    #[test]
    fn null_special_ids_get_stable_synthetic_negative_ids() {
        let first = WorkspaceSnapshot::from_hyprland("current", NEW_MONITORS, NEW_WORKSPACES)
            .expect("snapshot");
        let second = WorkspaceSnapshot::from_hyprland("current", NEW_MONITORS, NEW_WORKSPACES)
            .expect("snapshot");
        let id = assert_special_mini(&first, "DP-3");
        assert_eq!(id, assert_special_mini(&second, "DP-3"));
        assert_eq!(first.monitors[1].special_workspace, None);
        assert_eq!(first.monitors[0].active_workspace, 5);
        assert!(
            WorkspaceSnapshot::from_hyprland(
                "current",
                NEW_MONITORS,
                br#"[{"id":null,"name":"plain","monitor":"DP-3","windows":0}]"#
            )
            .is_err()
        );
    }

    #[test]
    fn legacy_special_shapes_keep_their_real_ids() {
        let monitors = br#"[{"name":"DP-1","focused":true,"activeWorkspace":{"id":12,"name":"writing"},"specialWorkspace":{"id":-98,"name":"special:mini"}},{"name":"DP-2","focused":false,"activeWorkspace":{"id":3,"name":"3"},"specialWorkspace":{"id":0,"name":""}}]"#;
        let snapshot =
            WorkspaceSnapshot::from_hyprland("current", monitors, WORKSPACES).expect("snapshot");
        assert_eq!(assert_special_mini(&snapshot, "DP-1"), -98);
        assert_eq!(snapshot.monitors[1].special_workspace, None);
    }

    #[test]
    fn workspace_action_builds_output_bound_commands_and_rejects_stale_targets() {
        let observed =
            WorkspaceSnapshot::from_hyprland("current", MONITORS, WORKSPACES).expect("snapshot");
        let action = WorkspaceAction::capture(&observed, "DP-1", 12).expect("action");
        assert_eq!(
            action.command(&observed).expect("command"),
            [
                Dispatch::FocusMonitor("DP-1".into()),
                Dispatch::Workspace(12)
            ]
        );
        let mut observed_with_remote = observed.clone();
        observed_with_remote.monitors.push(Monitor {
            name: "DP-2".into(),
            focused: false,
            active_workspace: 4,
            special_workspace: None,
        });
        observed_with_remote.workspaces.push(Workspace {
            id: 4,
            name: "4".into(),
            monitor: "DP-2".into(),
            windows: 1,
        });
        let moved_action =
            WorkspaceAction::capture(&observed_with_remote, "DP-1", 4).expect("move action");
        assert_eq!(
            moved_action
                .command(&observed_with_remote)
                .expect("move command"),
            [
                Dispatch::FocusMonitor("DP-2".into()),
                Dispatch::Workspace(4)
            ]
        );
        let moved = WorkspaceSnapshot::from_hyprland(
            "current",
            br#"[{"name":"DP-1","focused":true,"activeWorkspace":{"id":1},"specialWorkspace":{"id":0}}]"#,
            br#"[{"id":12,"name":"writing","monitor":"DP-2","windows":2}]"#,
        );
        assert!(action.command(&moved.expect("fresh snapshot")).is_err());
        let other_instance = WorkspaceSnapshot {
            instance: "other".into(),
            ..observed.clone()
        };
        assert!(action.command(&other_instance).is_err());
        let stale_workspace = WorkspaceSnapshot {
            workspaces: vec![
                Workspace {
                    monitor: "DP-2".into(),
                    ..observed.workspaces[1].clone()
                },
                observed.workspaces[0].clone(),
            ],
            ..observed.clone()
        };
        assert!(action.command(&stale_workspace).is_err());
    }

    #[test]
    fn special_workspace_actions_validate_names_before_building_commands() {
        let observed =
            WorkspaceSnapshot::from_hyprland("current", MONITORS, WORKSPACES).expect("snapshot");
        let action = WorkspaceAction::capture(&observed, "DP-1", -98).expect("action");
        assert_eq!(
            action.command(&observed).expect("command"),
            [
                Dispatch::FocusMonitor("DP-1".into()),
                Dispatch::ToggleSpecial("mini".into())
            ]
        );
        let unsafe_snapshot = WorkspaceSnapshot {
            workspaces: vec![
                Workspace {
                    name: "special:mini,dispatch exit".into(),
                    ..observed.workspaces[0].clone()
                },
                observed.workspaces[1].clone(),
            ],
            ..observed.clone()
        };
        assert!(action.command(&unsafe_snapshot).is_err());
    }

    #[test]
    fn ignores_title_noise_but_refreshes_selection_and_occupancy() {
        assert!(!relevant_event(b"windowtitle>>address,title"));
        for event in [
            "workspacev2>>12,writing",
            "focusedmon>>DP-1,12",
            "openwindow>>address",
            "closewindow>>address",
            "movewindowv2>>address,12",
            "activespecial>>special:mini,DP-1",
        ] {
            assert!(relevant_event(event.as_bytes()));
        }
    }

    fn temp_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hearth-workspaces-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).expect("temp dir");
        path
    }

    fn await_update(feed: &WorkspaceFeed) -> WorkspaceUpdate {
        let mut fd = libc::pollfd {
            fd: feed.update_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 3000) }, 1);
        feed.drain_notifications().expect("drain");
        feed.take_update()
    }

    #[test]
    fn mock_compositor_publishes_initial_state_events_and_disconnect_without_dispatch() {
        let directory = temp_dir();
        let commands =
            UnixListener::bind(directory.join(".socket.sock")).expect("command listener");
        let events = UnixListener::bind(directory.join(".socket2.sock")).expect("events listener");
        let (advance, receive) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut event_stream, _) = events.accept().expect("event client");
            for cycle in 0..2 {
                if cycle == 1 {
                    receive.recv().expect("advance");
                    event_stream
                        .write_all(b"windowtitle>>ignored\nworkspacev2>>12,writing\n")
                        .expect("event");
                }
                for command in [b"j/monitors".as_slice(), b"j/workspaces", b"j/monitors"] {
                    let (mut stream, _) = commands.accept().expect("command");
                    let mut bytes = vec![0; command.len()];
                    stream.read_exact(&mut bytes).expect("request");
                    assert_eq!(bytes, command);
                    let changed = String::from_utf8(WORKSPACES.to_vec())
                        .expect("utf8")
                        .replace("\"windows\":2", "\"windows\":3");
                    let reply = if command == b"j/monitors" {
                        MONITORS
                    } else if cycle == 0 {
                        WORKSPACES
                    } else {
                        changed.as_bytes()
                    };
                    stream.write_all(reply).expect("reply");
                }
            }
            receive.recv().expect("disconnect");
        });
        let feed = WorkspaceFeed::start(Instance {
            signature: "mock".into(),
            wayland_socket: "test".into(),
            directory: directory.clone(),
        })
        .expect("feed");
        let first = await_update(&feed);
        assert!(first.error.is_none());
        assert_eq!(first.snapshot.expect("snapshot").workspaces[1].windows, 2);
        advance.send(()).expect("event");
        let changed = await_update(&feed);
        assert_eq!(
            changed.snapshot.expect("updated snapshot").workspaces[1].windows,
            3
        );
        advance.send(()).expect("disconnect");
        let disconnected = await_update(&feed);
        assert!(disconnected.error.is_some());
        assert!(disconnected.snapshot.is_none());
        let start = Instant::now();
        drop(feed);
        assert!(start.elapsed() < Duration::from_secs(1));
        server.join().expect("server");
        std::fs::remove_dir_all(directory).expect("cleanup");
    }

    #[test]
    fn stalled_ipc_is_bounded() {
        let directory = temp_dir();
        let path = directory.join("socket");
        let listener = UnixListener::bind(&path).expect("listener");
        let server = thread::spawn(move || {
            let (_stream, _) = listener.accept().expect("accept");
            thread::sleep(Duration::from_millis(800));
        });
        let start = Instant::now();
        assert!(request(&path, b"j/workspaces").is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
        server.join().expect("server");
        std::fs::remove_dir_all(directory).expect("cleanup");
    }
}
