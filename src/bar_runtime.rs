use crate::{
    audio::AudioSnapshot,
    bar_status::{ActiveWindow, BarStatus},
    bluetooth::BluetoothSnapshot,
    network::NetworkSnapshot,
    service_stream::{ServiceStream, ServiceStreamBatch},
    services::{ServiceEnvelope, Status},
    tray::{ActionRequest as TrayActionRequest, TraySnapshot},
    upower::UpowerSnapshot,
    workspaces::{ActiveClient, Instance},
};
use anyhow::{Context, Result, ensure};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    ffi::OsString,
    io::{Read, Write},
    os::fd::AsRawFd,
    os::unix::net::UnixStream,
    path::Path,
    process,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const ACTIVE_CLIENT_INTERVAL: i32 = 1000;
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

pub struct BarRuntimeUpdate {
    pub changed: bool,
    pub errors: Vec<String>,
    pub action_results: Vec<Value>,
}

pub struct BarRuntime {
    status: BarStatus,
    audio: ServiceStream,
    network: ServiceStream,
    bluetooth: ServiceStream,
    tray: ServiceStream,
    upower: ServiceStream,
    active_client: ActiveClientFeed,
    tasks: ServiceStream,
    next_tick: Instant,
}

impl BarRuntime {
    pub fn spawn(instance: Instance) -> Result<Self> {
        let directory = std::env::current_exe()?
            .parent()
            .context("Hearth executable has no parent directory")?
            .to_owned();
        let now = Instant::now();
        Ok(Self {
            status: BarStatus::unavailable(),
            audio: spawn_sibling(&directory, "hearth-audio", &["--observe"])?,
            network: spawn_sibling(&directory, "hearth-network", &["--observe"])?,
            bluetooth: spawn_sibling(&directory, "hearth-bluetooth", &["--observe"])?,
            tray: spawn_sibling(&directory, "hearth-tray", &[])?,
            upower: spawn_sibling(&directory, "hearth-service", &["upower"])?,
            active_client: ActiveClientFeed::spawn(instance)?,
            tasks: spawn_sibling(&directory, "hearth-tasks", &["--observe"])?,
            next_tick: now + Duration::from_secs(1),
        })
    }

    pub fn status(&self) -> &BarStatus {
        &self.status
    }

    pub fn wake_fds(&self) -> Vec<i32> {
        vec![
            self.audio.wake_fd().as_raw_fd(),
            self.network.wake_fd().as_raw_fd(),
            self.bluetooth.wake_fd().as_raw_fd(),
            self.tray.wake_fd().as_raw_fd(),
            self.upower.wake_fd().as_raw_fd(),
            self.tasks.wake_fd().as_raw_fd(),
            self.active_client.wake_fd(),
        ]
    }

    pub fn next_deadline(&self) -> Instant {
        self.next_tick
    }

    pub fn drain(&mut self, now: Instant, now_ms: u64) -> BarRuntimeUpdate {
        let mut changed = false;
        let mut errors = Vec::new();
        let mut action_results = Vec::new();

        apply_batch::<AudioSnapshot>(
            &mut self.status.audio,
            self.audio.drain(),
            "pipewire",
            now_ms,
            &mut changed,
            &mut errors,
            &mut action_results,
        );
        apply_batch::<NetworkSnapshot>(
            &mut self.status.network,
            self.network.drain(),
            "network",
            now_ms,
            &mut changed,
            &mut errors,
            &mut action_results,
        );
        apply_batch::<BluetoothSnapshot>(
            &mut self.status.bluetooth,
            self.bluetooth.drain(),
            "bluetooth",
            now_ms,
            &mut changed,
            &mut errors,
            &mut action_results,
        );
        apply_batch::<TraySnapshot>(
            &mut self.status.tray,
            self.tray.drain(),
            "tray",
            now_ms,
            &mut changed,
            &mut errors,
            &mut action_results,
        );
        apply_batch::<UpowerSnapshot>(
            &mut self.status.power,
            self.upower.drain(),
            "upower",
            now_ms,
            &mut changed,
            &mut errors,
            &mut action_results,
        );

        apply_batch::<crate::tasks::TasksSnapshot>(
            &mut self.status.tasks,
            self.tasks.drain(),
            "tasks",
            now_ms,
            &mut changed,
            &mut errors,
            &mut action_results,
        );

        if let Some(observation) = self.active_client.take_latest() {
            if observation.status == Status::Unavailable
                && let Some(error) = observation.error.as_ref()
                && self.status.active_window.error.as_ref() != Some(error)
            {
                errors.push(error.clone());
            }
            changed |= replace_envelope(&mut self.status.active_window, observation);
        }
        let was_available = [
            self.status.active_window.status == Status::Available,
            self.status.tray.status == Status::Available,
            self.status.audio.status == Status::Available,
            self.status.network.status == Status::Available,
            self.status.bluetooth.status == Status::Available,
            self.status.power.status == Status::Available,
            self.status.tasks.status == Status::Available,
        ];
        self.status.expire_stale(now_ms);
        let is_available = [
            self.status.active_window.status == Status::Available,
            self.status.tray.status == Status::Available,
            self.status.audio.status == Status::Available,
            self.status.network.status == Status::Available,
            self.status.bluetooth.status == Status::Available,
            self.status.power.status == Status::Available,
            self.status.tasks.status == Status::Available,
        ];
        changed |= was_available
            .iter()
            .zip(is_available.iter())
            .any(|(before, after)| before != after);

        let remaining = crate::bar_status::available(&self.status.tasks).map_or(0, |snapshot| {
            snapshot.remaining_seconds_at(now_ms as f64 / 1000.0)
        });
        changed |= self.status.task_remaining_seconds != remaining;
        self.status.task_remaining_seconds = remaining;
        if now >= self.next_tick {
            let missed = now
                .duration_since(self.next_tick)
                .as_secs()
                .saturating_add(1);
            self.next_tick += Duration::from_secs(missed);
        }

        BarRuntimeUpdate {
            changed,
            errors,
            action_results,
        }
    }

    pub fn send_tray_action(&mut self, request: TrayActionRequest) -> Result<String> {
        self.status.expire_stale(now_ms());
        let snapshot = crate::bar_status::available(&self.status.tray)
            .context("Tray is unavailable or stale")?;
        ensure!(request.session == snapshot.session, "Tray session changed");
        ensure!(
            snapshot.items.iter().any(|item| {
                item.service == request.service
                    && item.owner == request.owner
                    && item.path == request.path
            }),
            "Tray item changed since it was displayed"
        );
        let request_id = format!(
            "bar-{}-{}",
            process::id(),
            NEXT_REQUEST.fetch_add(1, Ordering::Relaxed)
        );
        let command = serde_json::json!({
            "type": "action",
            "request_id": request_id,
            "request": request,
        });
        self.tray.send_command(&command)?;
        Ok(request_id)
    }
}

fn spawn_sibling(directory: &Path, name: &str, args: &[&str]) -> Result<ServiceStream> {
    let program = directory.join(name);
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    ServiceStream::spawn(program.as_os_str(), &args)
        .with_context(|| format!("Start {name} service stream"))
}

fn apply_batch<T: DeserializeOwned + PartialEq + serde::Serialize>(
    target: &mut ServiceEnvelope<T>,
    batch: ServiceStreamBatch,
    service: &str,
    now_ms: u64,
    changed: &mut bool,
    errors: &mut Vec<String>,
    action_results: &mut Vec<Value>,
) {
    if batch.observation_changed {
        let next = batch
            .observation
            .map(|observation| typed_envelope(observation, service, now_ms, errors))
            .unwrap_or_else(|| unavailable(service, "Observation invalidated", now_ms));
        *changed |= replace_envelope(target, next);
    }
    if let Some(failure) = batch.failure {
        errors.push(failure);
    }
    action_results.extend(batch.action_results);
}

fn typed_envelope<T: DeserializeOwned + serde::Serialize>(
    raw: ServiceEnvelope<Value>,
    expected_service: &str,
    now_ms: u64,
    errors: &mut Vec<String>,
) -> ServiceEnvelope<T> {
    let parsed = raw.state.map(serde_json::from_value::<T>).transpose();
    match parsed {
        Ok(Some(state))
            if raw.version == 1
                && raw.service == expected_service
                && raw.status == Status::Available =>
        {
            ServiceEnvelope {
                version: raw.version,
                service: raw.service,
                status: Status::Available,
                observed_at_ms: raw.observed_at_ms,
                state: Some(state),
                error: raw.error,
            }
        }
        Ok(None) if raw.version == 1 && raw.status == Status::Unavailable => ServiceEnvelope {
            version: raw.version,
            service: raw.service,
            status: Status::Unavailable,
            observed_at_ms: raw.observed_at_ms,
            state: None,
            error: raw.error,
        },
        Ok(_) => {
            let reason = format!("Invalid {expected_service} observation envelope");
            errors.push(reason.clone());
            unavailable(expected_service, &reason, now_ms)
        }
        Err(error) => {
            let reason = format!("Decode {expected_service} observation: {error}");
            errors.push(reason.clone());
            unavailable(expected_service, &reason, now_ms)
        }
    }
}

fn replace_envelope<T: PartialEq>(
    current: &mut ServiceEnvelope<T>,
    next: ServiceEnvelope<T>,
) -> bool {
    let changed =
        current.status != next.status || current.state != next.state || current.error != next.error;
    *current = next;
    changed
}

fn unavailable<T: serde::Serialize>(
    service: &str,
    reason: &str,
    observed_at_ms: u64,
) -> ServiceEnvelope<T> {
    let mut envelope =
        ServiceEnvelope::<T>::observed_service(service, Err(anyhow::anyhow!("{reason}")));
    envelope.observed_at_ms = observed_at_ms;
    envelope
}

struct ActiveClientFeed {
    notification: UnixStream,
    stop: UnixStream,
    latest: Arc<Mutex<Option<ServiceEnvelope<ActiveWindow>>>>,
    worker: Option<JoinHandle<()>>,
}

impl ActiveClientFeed {
    fn spawn(instance: Instance) -> Result<Self> {
        let (notification, mut notify) = UnixStream::pair()?;
        let (stop, stop_reader) = UnixStream::pair()?;
        notification.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        stop.set_nonblocking(true)?;
        stop_reader.set_nonblocking(true)?;
        let latest = Arc::new(Mutex::new(None::<ServiceEnvelope<ActiveWindow>>));
        let worker_latest = latest.clone();
        let worker = thread::Builder::new()
            .name("hearth-active-client".into())
            .spawn(move || {
                loop {
                    let result = instance.active_client().map(|client| match client {
                        Some(ActiveClient { title, class }) => ActiveWindow { title, class },
                        None => ActiveWindow {
                            title: "Desktop".into(),
                            class: String::new(),
                        },
                    });
                    let observed = ServiceEnvelope::observed_service("active-window", result);
                    let signal = if let Ok(mut slot) = worker_latest.lock() {
                        let changed = slot.as_ref().is_none_or(|old| {
                            old.status != observed.status
                                || old.state != observed.state
                                || old.error != observed.error
                        });
                        *slot = Some(observed);
                        changed
                    } else {
                        return;
                    };
                    if signal {
                        let _ = notify.write(&[1]);
                    }
                    if stop_readable(&stop_reader, ACTIVE_CLIENT_INTERVAL) {
                        break;
                    }
                }
            })?;
        Ok(Self {
            notification,
            stop,
            latest,
            worker: Some(worker),
        })
    }

    fn wake_fd(&self) -> i32 {
        self.notification.as_raw_fd()
    }

    fn take_latest(&self) -> Option<ServiceEnvelope<ActiveWindow>> {
        let _ = drain_fd(&self.notification);
        self.latest.lock().ok().and_then(|mut slot| slot.take())
    }
}

impl Drop for ActiveClientFeed {
    fn drop(&mut self) {
        let _ = (&self.stop).write(&[1]);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn stop_readable(stop: &UnixStream, timeout_ms: i32) -> bool {
    let mut descriptor = libc::pollfd {
        fd: stop.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut descriptor, 1, timeout_ms) > 0 }
}

fn drain_fd(stream: &UnixStream) -> std::io::Result<()> {
    let mut reader = stream;
    let mut bytes = [0; 128];
    loop {
        match reader.read(&mut bytes) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
