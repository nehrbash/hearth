use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::net::UnixStream,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_MONITORS: usize = 32;
const MAX_MODES: usize = 256;
const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_JOURNAL_BYTES: usize = 768 * 1024;
const MAX_IDENTITY_BYTES: usize = 512;
const MAX_DISPLAY_NAME_BYTES: usize = 256;
const MAX_PREVIEW: Duration = Duration::from_secs(15);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const MONITOR_OBSERVE_TIMEOUT: Duration = Duration::from_millis(1200);
const PREVIEW_OBSERVE_TIMEOUT: Duration = Duration::from_millis(750);
const PREVIEW_READBACK_BUDGET: Duration = Duration::from_secs(3);
const BRIGHTNESS_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const DDC_DETECT_TIMEOUT: Duration = Duration::from_secs(2);
const BACKLIGHT_LIST_TIMEOUT: Duration = Duration::from_secs(1);
const BRIGHTNESS_READ_TIMEOUT: Duration = Duration::from_secs(2);
const BRIGHTNESS_OBSERVE_BUDGET: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: f64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorConfig {
    pub identity: String,
    pub enabled: bool,
    pub mode: Option<DisplayMode>,
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u8,
    #[serde(default, deserialize_with = "deserialize_vrr_policy")]
    pub vrr: Option<u8>,
    pub bit_depth: u8,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayMonitor {
    pub identity: String,
    pub name: String,
    pub description: String,
    pub config: MonitorConfig,
    pub available_modes: Vec<DisplayMode>,
    pub brightness: BrightnessState,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DisplaySnapshot {
    pub owner: String,
    pub generation: u64,
    pub monitors: Vec<DisplayMonitor>,
    pub config_fingerprint: Option<u64>,
    pub config_error: Option<String>,
    pub preview_deadline_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BrightnessState {
    pub adapter: BrightnessAdapter,
    pub percent: Option<u8>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrightnessAdapter {
    Ddc { bus: u8 },
    Backlight { device: String },
    Unsupported { reason: String },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayRequest {
    pub request_id: String,
    pub owner: String,
    pub generation: u64,
    pub action: DisplayAction,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum DisplayAction {
    Preview { configs: Vec<MonitorConfig> },
    Keep {},
    Revert {},
    SetBrightness { identity: String, percent: u8 },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayResult {
    pub request_id: String,
    pub status: String,
    pub error: Option<String>,
    pub deadline_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub stdin: Vec<u8>,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub trait CommandRunner: Clone + Send + 'static {
    fn run(
        &mut self,
        command: &CommandSpec,
        stop_fd: i32,
        cleanup: bool,
    ) -> Result<Option<CommandOutput>>;
}

#[derive(Clone, Copy)]
pub struct ProbeRunner;

impl CommandRunner for ProbeRunner {
    fn run(
        &mut self,
        command: &CommandSpec,
        stop_fd: i32,
        cleanup: bool,
    ) -> Result<Option<CommandOutput>> {
        let mut child = Command::new(&command.program);
        child.args(&command.args);
        let result = crate::services::capture_probe_input(
            &mut child,
            if cleanup { -1 } else { stop_fd },
            command.timeout,
            &command.stdin,
        )?;
        Ok(result.map(|output| CommandOutput {
            success: output.status.success(),
            stdout: output.stdout,
            stderr: output.stderr,
        }))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum JournalPhase {
    Preview,
    Keep,
    Revert,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FileSnapshot {
    exists: bool,
    bytes: Vec<u8>,
    mode: u32,
    fingerprint: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryJournal {
    version: u32,
    owner: String,
    phase: JournalPhase,
    baseline: Vec<MonitorConfig>,
    candidate: Vec<MonitorConfig>,
    original_file: FileSnapshot,
    #[serde(default)]
    preview_file: Vec<u8>,
    preview_fingerprint: Option<u64>,
    temporary_file: bool,
}

struct PreviewSession {
    journal: RecoveryJournal,
    deadline: Instant,
}

struct BrightnessInventory {
    refreshed: Instant,
    monitors: Vec<String>,
    ddc_by_connector: HashMap<String, u8>,
    backlight_by_monitor: HashMap<String, String>,
}

struct BrightnessObservation {
    monitors: Vec<String>,
    ddc_by_connector: HashMap<String, u8>,
    backlight_by_monitor: HashMap<String, String>,
    states: HashMap<String, BrightnessState>,
}

struct BrightnessObserver {
    worker: JoinHandle<Option<BrightnessObservation>>,
    cancel: UnixStream,
}

pub struct DisplayAgent<R: CommandRunner> {
    runner: R,
    stop_fd: i32,
    owner: String,
    config_path: PathBuf,
    journal_path: PathBuf,
    _lock: File,
    preview: Option<PreviewSession>,
    cached: Option<DisplaySnapshot>,
    brightness_inventory: Option<BrightnessInventory>,
    brightness_cache: HashMap<String, BrightnessState>,
    brightness_observer: Option<BrightnessObserver>,
    brightness_gate: Arc<Mutex<()>>,
}

impl<R: CommandRunner> DisplayAgent<R> {
    pub fn new(runner: R, owner: String, config_path: PathBuf, stop_fd: i32) -> Result<Self> {
        validate_owner(&owner)?;
        let journal_path = sibling_path(&config_path, ".hearth-recovery")?;
        let lock_path = sibling_path(&config_path, ".hearth-lock")?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(lock_path)?;
        ensure!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "Another display editor owns the monitor configuration"
        );
        let mut agent = Self::from_lock(runner, owner, config_path, stop_fd, journal_path, lock);
        agent.recover_journal(true)?;
        Ok(agent)
    }

    fn from_lock(
        runner: R,
        owner: String,
        config_path: PathBuf,
        stop_fd: i32,
        journal_path: PathBuf,
        lock: File,
    ) -> Self {
        Self {
            runner,
            stop_fd,
            owner,
            config_path,
            journal_path,
            _lock: lock,
            preview: None,
            cached: None,
            brightness_inventory: None,
            brightness_cache: HashMap::new(),
            brightness_observer: None,
            brightness_gate: Arc::new(Mutex::new(())),
        }
    }

    pub fn snapshot(&mut self) -> Result<DisplaySnapshot> {
        let previewing = self.preview.is_some();
        let cached_brightness: HashMap<_, _> = self
            .cached
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .monitors
                    .iter()
                    .map(|monitor| (monitor.identity.clone(), monitor.brightness.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let bytes = self.checked_command(CommandSpec {
            program: "hyprctl".into(),
            args: vec!["monitors".into(), "all".into(), "-j".into()],
            stdin: Vec::new(),
            timeout: if previewing {
                PREVIEW_OBSERVE_TIMEOUT
            } else {
                MONITOR_OBSERVE_TIMEOUT
            },
        })?;
        let mut monitors = parse_monitors(&self.owner, &bytes)?;
        let config_file = read_file_snapshot(&self.config_path);
        let (config_fingerprint, config_error) = match &config_file {
            Ok(file) if file.exists => {
                let selectors = monitors
                    .iter()
                    .map(|monitor| monitor.identity.clone())
                    .collect::<Vec<_>>();
                match crate::display_config::monitor_policies(&file.bytes, &selectors) {
                    Ok(policies) => {
                        let mut mismatch = None;
                        for monitor in &mut monitors {
                            let policy = policies[&monitor.identity];
                            monitor.config.vrr = policy.vrr;
                            if monitor.config.enabled != policy.enabled {
                                mismatch = Some(format!(
                                    "Monitor config enable state does not match {}",
                                    monitor.name
                                ));
                            }
                        }
                        (file.fingerprint, mismatch)
                    }
                    Err(error) => (
                        file.fingerprint,
                        Some(format!("Monitor config is not editable: {error}")),
                    ),
                }
            }
            Ok(_) => (
                None,
                Some("Monitor config is missing; display edits are unavailable".into()),
            ),
            Err(error) => (
                None,
                Some(format!("Monitor config is not editable: {error}")),
            ),
        };
        if previewing {
            for monitor in &mut monitors {
                monitor.brightness = cached_brightness
                    .get(&monitor.identity)
                    .cloned()
                    .or_else(|| self.brightness_cache.get(&monitor.identity).cloned())
                    .unwrap_or_else(|| BrightnessState {
                        adapter: BrightnessAdapter::Unsupported {
                            reason: "Brightness inventory paused during display preview".into(),
                        },
                        percent: None,
                        error: None,
                    });
            }
        } else {
            self.refresh_brightness_observation(&monitors);
            let mut output_names: Vec<_> = monitors
                .iter()
                .map(|monitor| monitor.name.clone())
                .collect();
            output_names.sort();
            let inventory_matches = self
                .brightness_inventory
                .as_ref()
                .is_some_and(|inventory| inventory.monitors == output_names);
            let identities: std::collections::HashSet<_> = monitors
                .iter()
                .map(|monitor| monitor.identity.as_str())
                .collect();
            self.brightness_cache
                .retain(|identity, _| identities.contains(identity.as_str()));
            for monitor in &mut monitors {
                let (ddc_bus, backlight) = if inventory_matches {
                    self.brightness_mapping(&monitor.name)
                } else {
                    (None, None)
                };
                let adapter = brightness_adapter(&monitor.name, ddc_bus, backlight.as_deref());
                monitor.brightness = self
                    .brightness_cache
                    .get(&monitor.identity)
                    .filter(|state| state.adapter == adapter)
                    .cloned()
                    .unwrap_or(BrightnessState {
                        adapter,
                        percent: None,
                        error: None,
                    });
            }
        }
        let generation = generation(&monitors, config_fingerprint)?;
        let deadline_ms = self.preview.as_ref().map(|session| {
            wall_ms()
                + session
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64
        });
        let snapshot = DisplaySnapshot {
            owner: self.owner.clone(),
            generation,
            monitors,
            config_fingerprint,
            config_error,
            preview_deadline_ms: deadline_ms,
        };
        self.cached = Some(snapshot.clone());
        Ok(snapshot)
    }

    pub fn handle(&mut self, request: DisplayRequest) -> Result<DisplayResult> {
        validate_request_id(&request.request_id)?;
        ensure!(request.owner == self.owner, "Display compositor changed");
        ensure!(
            !matches!(&request.action, DisplayAction::Preview { .. }) || self.preview.is_none(),
            "Finish the current display preview before starting another"
        );
        let request_id = request.request_id;
        let (status, deadline_ms) = match request.action {
            DisplayAction::Keep {} => {
                self.keep()?;
                ("kept", None)
            }
            DisplayAction::Revert {} => {
                self.revert()?;
                ("reverted", None)
            }
            action => {
                let snapshot = self.snapshot()?;
                ensure!(
                    request.generation == snapshot.generation,
                    "Display state changed; refresh before acting"
                );
                match action {
                    DisplayAction::Preview { configs } => {
                        self.preview(configs, &snapshot)?;
                        let remaining = self
                            .next_deadline()
                            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                            .unwrap_or_default();
                        let deadline = wall_ms().saturating_add(remaining.as_millis() as u64);
                        ("previewing", Some(deadline))
                    }
                    DisplayAction::SetBrightness { identity, percent } => {
                        self.set_brightness(&identity, percent, &snapshot)?;
                        ("brightness_set", None)
                    }
                    DisplayAction::Keep {} | DisplayAction::Revert {} => unreachable!(),
                }
            }
        };
        Ok(DisplayResult {
            request_id,
            status: status.into(),
            error: None,
            deadline_ms,
        })
    }

    pub fn tick(&mut self, now: Instant) -> Result<Option<DisplayResult>> {
        if self
            .preview
            .as_ref()
            .is_none_or(|session| now < session.deadline)
        {
            return Ok(None);
        }
        self.revert()?;
        Ok(Some(DisplayResult {
            request_id: "preview-timeout".into(),
            status: "expired".into(),
            error: None,
            deadline_ms: None,
        }))
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.preview.as_ref().map(|session| session.deadline)
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.cancel_brightness_observation();
        if self.preview.is_some() {
            self.revert()?;
        }
        Ok(())
    }

    fn preview(&mut self, configs: Vec<MonitorConfig>, snapshot: &DisplaySnapshot) -> Result<()> {
        ensure!(
            self.preview.is_none(),
            "A display preview is already active"
        );
        ensure!(
            snapshot.config_error.is_none(),
            "{}",
            snapshot
                .config_error
                .as_deref()
                .unwrap_or("Monitor config is not editable")
        );
        let baseline = snapshot
            .monitors
            .iter()
            .map(|monitor| monitor.config.clone())
            .collect::<Vec<_>>();
        validate_configs(&configs, &snapshot.monitors)?;
        ensure!(
            configs.iter().any(|config| config.enabled),
            "At least one display must remain enabled"
        );
        let original_file = read_file_snapshot(&self.config_path)?;
        ensure!(
            original_file.exists && original_file.fingerprint == snapshot.config_fingerprint,
            "Monitor config changed or became unavailable; refresh before editing"
        );
        let preview_file = candidate_file(&original_file.bytes, &baseline, &configs)?;
        let journal = RecoveryJournal {
            version: 2,
            owner: self.owner.clone(),
            phase: JournalPhase::Preview,
            baseline,
            candidate: configs.clone(),
            original_file: original_file.clone(),
            preview_fingerprint: Some(fingerprint(&preview_file)),
            preview_file: preview_file.clone(),
            temporary_file: true,
        };
        self.write_journal(&journal)?;
        self.preview = Some(PreviewSession {
            journal: journal.clone(),
            deadline: Instant::now() + MAX_PREVIEW,
        });
        let apply = (|| -> Result<()> {
            ensure!(
                read_file_snapshot(&self.config_path)?.fingerprint
                    == journal.original_file.fingerprint,
                "Monitor config changed before preview"
            );
            write_atomic(&self.config_path, &preview_file, journal.original_file.mode)?;
            self.checked_command(CommandSpec {
                program: "hyprctl".into(),
                args: vec!["reload".into()],
                stdin: Vec::new(),
                timeout: COMMAND_TIMEOUT,
            })?;
            self.verify_preview(snapshot, &configs)
        })();
        if let Err(error) = apply {
            if self.revert().is_err() {
                return Err(error.context("Display preview failed; recovery journal retained"));
            }
            return Err(error);
        }
        Ok(())
    }

    fn verify_preview(
        &mut self,
        baseline: &DisplaySnapshot,
        configs: &[MonitorConfig],
    ) -> Result<()> {
        let deadline = Instant::now() + PREVIEW_READBACK_BUDGET;
        let mut last_error = anyhow::anyhow!("Monitor change was not observed");
        loop {
            let result = self
                .checked_command(CommandSpec {
                    program: "hyprctl".into(),
                    args: vec!["monitors".into(), "all".into(), "-j".into()],
                    stdin: Vec::new(),
                    timeout: PREVIEW_OBSERVE_TIMEOUT,
                })
                .and_then(|bytes| parse_monitors(&self.owner, &bytes))
                .and_then(|observed| {
                    verify_requested_changes(&baseline.monitors, &observed, configs)
                });
            match result {
                Ok(()) => return Ok(()),
                Err(error) => last_error = error,
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if wait_for_stop(self.stop_fd, remaining.min(Duration::from_millis(100)))? {
                bail!("Display preview was cancelled while waiting for monitor readback");
            }
        }
        Err(last_error.context("Display preview was not confirmed by monitor readback"))
    }

    fn keep(&mut self) -> Result<()> {
        let Some(mut journal) = self.preview.as_ref().map(|session| session.journal.clone()) else {
            bail!("No display preview is waiting to be kept")
        };
        journal.phase = JournalPhase::Keep;
        self.write_journal(&journal)?;
        let current = read_file_snapshot(&self.config_path)?;
        if current.fingerprint != journal.preview_fingerprint {
            self.revert()?;
            bail!("Monitor configuration changed elsewhere; display preview was reverted")
        }
        self.clear_journal()?;
        self.preview = None;
        Ok(())
    }

    fn revert(&mut self) -> Result<()> {
        let Some(mut journal) = self.preview.as_ref().map(|session| session.journal.clone()) else {
            bail!("No display preview is active")
        };
        journal.phase = JournalPhase::Revert;
        self.write_journal(&journal)?;
        self.restore_journal(&journal)?;
        self.clear_journal()?;
        self.preview = None;
        Ok(())
    }

    fn set_brightness(
        &mut self,
        identity: &str,
        percent: u8,
        snapshot: &DisplaySnapshot,
    ) -> Result<()> {
        ensure!(percent <= 100, "Brightness must be between 0 and 100");
        ensure!(
            self.preview.is_none(),
            "Brightness cannot change during a display preview"
        );
        ensure!(
            snapshot
                .monitors
                .iter()
                .any(|monitor| monitor.identity == identity),
            "Display identity is not present"
        );
        let generation = snapshot.generation;
        self.refresh_brightness_inventory_now(&snapshot.monitors);
        let fresh = self.snapshot()?;
        ensure!(
            fresh.generation == generation,
            "Display changed during brightness selection"
        );
        let monitor = fresh
            .monitors
            .iter()
            .find(|monitor| monitor.identity == identity)
            .context("Display disappeared before brightness change")?;
        let name = monitor.name.clone();
        let (ddc_bus, backlight) = self.brightness_mapping(&name);
        let adapter = brightness_adapter(&name, ddc_bus, backlight.as_deref());
        let command = match adapter {
            BrightnessAdapter::Ddc { bus } => CommandSpec {
                program: "ddcutil".into(),
                args: vec![
                    "-b".into(),
                    bus.to_string(),
                    "setvcp".into(),
                    "10".into(),
                    percent.to_string(),
                ],
                stdin: Vec::new(),
                timeout: Duration::from_secs(8),
            },
            BrightnessAdapter::Backlight { device } => CommandSpec {
                program: "brightnessctl".into(),
                args: vec![
                    "-d".into(),
                    device.clone(),
                    "s".into(),
                    format!("{percent}%"),
                ],
                stdin: Vec::new(),
                timeout: COMMAND_TIMEOUT,
            },
            BrightnessAdapter::Unsupported { reason } => bail!("{reason}"),
        };
        let gate = self.brightness_gate.clone();
        let _guard = gate
            .lock()
            .map_err(|_| anyhow::anyhow!("Brightness command lock is poisoned"))?;
        self.checked_command(command)?;
        Ok(())
    }

    fn checked_command(&mut self, command: CommandSpec) -> Result<Vec<u8>> {
        let output = self
            .run_command(command)?
            .context("Display command was cancelled")?;
        ensure!(
            output.success,
            "Display command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output.stdout)
    }

    fn optional_command(&mut self, command: CommandSpec) -> Option<Vec<u8>> {
        match self.run_command(command) {
            Ok(Some(output)) if output.success => Some(output.stdout),
            _ => None,
        }
    }

    fn refresh_brightness_observation(&mut self, monitors: &[DisplayMonitor]) {
        self.collect_brightness_observation();
        let mut names: Vec<_> = monitors
            .iter()
            .map(|monitor| monitor.name.clone())
            .collect();
        names.sort();
        let stale = self.brightness_inventory.as_ref().is_none_or(|inventory| {
            inventory.refreshed.elapsed() >= BRIGHTNESS_REFRESH_INTERVAL
                || inventory.monitors != names
        });
        if !stale || self.brightness_observer.is_some() {
            return;
        }
        let (cancel_read, cancel) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(_) => return,
        };
        let runner = self.runner.clone();
        let gate = self.brightness_gate.clone();
        let observations = monitors.to_vec();
        let worker = thread::spawn(move || {
            let stop_fd = cancel_read.as_raw_fd();
            let _cancel_read = cancel_read;
            observe_brightness(runner, &gate, stop_fd, &observations)
        });
        self.brightness_observer = Some(BrightnessObserver { worker, cancel });
    }

    fn collect_brightness_observation(&mut self) {
        let finished = self
            .brightness_observer
            .as_ref()
            .is_some_and(|observer| observer.worker.is_finished());
        if !finished {
            return;
        }
        let Some(observer) = self.brightness_observer.take() else {
            return;
        };
        if let Ok(Some(observation)) = observer.worker.join() {
            self.brightness_inventory = Some(BrightnessInventory {
                refreshed: Instant::now(),
                monitors: observation.monitors,
                ddc_by_connector: observation.ddc_by_connector,
                backlight_by_monitor: observation.backlight_by_monitor,
            });
            self.brightness_cache = observation.states;
        }
    }

    fn brightness_mapping(&self, name: &str) -> (Option<u8>, Option<String>) {
        let Some(inventory) = &self.brightness_inventory else {
            return (None, None);
        };
        (
            inventory.ddc_by_connector.get(name).copied(),
            inventory.backlight_by_monitor.get(name).cloned(),
        )
    }

    fn refresh_brightness_inventory_now(&mut self, monitors: &[DisplayMonitor]) {
        self.cancel_brightness_observation();
        let ddc_by_connector = self
            .optional_command(CommandSpec {
                program: "ddcutil".into(),
                args: vec!["detect".into(), "--brief".into()],
                stdin: Vec::new(),
                timeout: DDC_DETECT_TIMEOUT,
            })
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .map(parse_ddc_detect)
            .unwrap_or_default();
        let backlights = self
            .optional_command(CommandSpec {
                program: "brightnessctl".into(),
                args: vec!["--list".into()],
                stdin: Vec::new(),
                timeout: BACKLIGHT_LIST_TIMEOUT,
            })
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .map(parse_backlight_devices)
            .unwrap_or_default();
        let mut names: Vec<_> = monitors
            .iter()
            .map(|monitor| monitor.name.clone())
            .collect();
        names.sort();
        self.brightness_inventory = Some(BrightnessInventory {
            refreshed: Instant::now(),
            monitors: names,
            ddc_by_connector,
            backlight_by_monitor: map_backlights(monitors, &backlights),
        });
    }

    fn cancel_brightness_observation(&mut self) {
        if let Some(observer) = self.brightness_observer.take() {
            let mut cancel = observer.cancel;
            let _ = cancel.write_all(&[1]);
            let _ = observer.worker.join();
        }
    }

    fn run_command(&mut self, command: CommandSpec) -> Result<Option<CommandOutput>> {
        let command = self.scoped_command(command);
        self.runner.run(&command, self.stop_fd, false)
    }

    fn run_cleanup(&mut self, command: CommandSpec) -> Result<Option<CommandOutput>> {
        let mut cleanup = self.scoped_command(command);
        cleanup.timeout = cleanup.timeout.min(COMMAND_TIMEOUT);
        self.runner.run(&cleanup, -1, true)
    }

    fn scoped_command(&self, mut command: CommandSpec) -> CommandSpec {
        if command.program == "hyprctl" {
            command.args.splice(0..0, ["-i".into(), self.owner.clone()]);
        }
        command
    }

    fn write_journal(&self, journal: &RecoveryJournal) -> Result<()> {
        let bytes = serde_json::to_vec(journal)?;
        ensure!(
            bytes.len() <= MAX_JOURNAL_BYTES,
            "Display recovery journal exceeds limit"
        );
        write_atomic(&self.journal_path, &bytes, 0o600)
    }

    fn clear_journal(&self) -> Result<()> {
        match fs::remove_file(&self.journal_path) {
            Ok(()) => sync_parent(&self.journal_path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn recover_journal(&mut self, reload_retired_restore: bool) -> Result<bool> {
        let bytes = match read_bounded(&self.journal_path, MAX_JOURNAL_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let journal: RecoveryJournal = serde_json::from_slice(&bytes)?;
        ensure!(
            matches!(journal.version, 1 | 2),
            "Unsupported display recovery journal"
        );
        ensure!(
            journal.baseline.len() <= MAX_MONITORS && journal.candidate.len() <= MAX_MONITORS,
            "Display recovery inventory exceeds limit"
        );
        if journal.version == 2 {
            ensure!(
                journal.temporary_file
                    && journal.preview_file.len() <= MAX_CONFIG_BYTES
                    && Some(fingerprint(&journal.preview_file)) == journal.preview_fingerprint,
                "Invalid display recovery file"
            );
        }
        if journal.owner != self.owner {
            let restored = match journal.phase {
                JournalPhase::Keep => false,
                JournalPhase::Preview | JournalPhase::Revert => {
                    self.recover_retired_preview(&journal)?
                }
            };
            if restored && reload_retired_restore {
                self.cleanup_command(reload_command())?;
            }
            self.clear_journal()?;
            return Ok(true);
        }
        match journal.phase {
            JournalPhase::Keep => {
                let current = read_file_snapshot(&self.config_path)?;
                if current.fingerprint != journal.preview_fingerprint
                    && current.fingerprint != journal.original_file.fingerprint
                {
                    self.cleanup_command(reload_command())?;
                }
            }
            JournalPhase::Preview | JournalPhase::Revert => {
                self.restore_journal(&journal)?;
            }
        }
        self.clear_journal()?;
        Ok(true)
    }

    fn recover_retired_preview(&mut self, journal: &RecoveryJournal) -> Result<bool> {
        let current = read_file_snapshot(&self.config_path)?;
        if current.fingerprint == journal.preview_fingerprint {
            restore_file(&self.config_path, &journal.original_file)?;
            return Ok(true);
        }
        Ok(current.fingerprint == journal.original_file.fingerprint)
    }

    fn restore_journal(&mut self, journal: &RecoveryJournal) -> Result<bool> {
        let current = read_file_snapshot(&self.config_path)?;
        let restored = current.fingerprint == journal.preview_fingerprint;
        if restored {
            restore_file(&self.config_path, &journal.original_file)?;
        }
        self.cleanup_command(reload_command())?;
        if !restored && current.fingerprint != journal.original_file.fingerprint {
            return Ok(false);
        }
        Ok(restored)
    }

    fn cleanup_command(&mut self, command: CommandSpec) -> Result<Vec<u8>> {
        let output = self
            .run_cleanup(command)?
            .context("Display cleanup command was cancelled")?;
        ensure!(output.success, "Display cleanup command failed");
        Ok(output.stdout)
    }
}

impl<R: CommandRunner> Drop for DisplayAgent<R> {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

pub fn recover_abandoned<R: CommandRunner>(
    runner: R,
    owner: String,
    config_path: PathBuf,
    stop_fd: i32,
) -> Result<bool> {
    validate_owner(&owner)?;
    let journal_path = sibling_path(&config_path, ".hearth-recovery")?;
    let lock_path = sibling_path(&config_path, ".hearth-lock")?;
    let lock = match OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(lock_path)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(false);
        }
        return Err(error.into());
    }
    let mut agent =
        DisplayAgent::from_lock(runner, owner, config_path, stop_fd, journal_path, lock);
    agent.recover_journal(true)
}

fn reload_command() -> CommandSpec {
    CommandSpec {
        program: "hyprctl".into(),
        args: vec!["reload".into()],
        stdin: Vec::new(),
        timeout: COMMAND_TIMEOUT,
    }
}

fn observe_brightness<R: CommandRunner>(
    mut runner: R,
    gate: &Mutex<()>,
    stop_fd: i32,
    monitors: &[DisplayMonitor],
) -> Option<BrightnessObservation> {
    let deadline = Instant::now() + BRIGHTNESS_OBSERVE_BUDGET;
    let mut names: Vec<_> = monitors
        .iter()
        .map(|monitor| monitor.name.clone())
        .collect();
    names.sort();
    let ddc_output = observe_brightness_command(
        &mut runner,
        gate,
        stop_fd,
        CommandSpec {
            program: "ddcutil".into(),
            args: vec!["detect".into(), "--brief".into()],
            stdin: Vec::new(),
            timeout: remaining_timeout(deadline, DDC_DETECT_TIMEOUT),
        },
        deadline,
    );
    if stop_requested(stop_fd) {
        return None;
    }
    let ddc_by_connector = match ddc_output {
        Ok(Some(output)) if output.success => String::from_utf8(output.stdout)
            .ok()
            .map(|text| parse_ddc_detect(&text))
            .unwrap_or_default(),
        _ => HashMap::new(),
    };
    let backlight_output = observe_brightness_command(
        &mut runner,
        gate,
        stop_fd,
        CommandSpec {
            program: "brightnessctl".into(),
            args: vec!["--list".into()],
            stdin: Vec::new(),
            timeout: remaining_timeout(deadline, BACKLIGHT_LIST_TIMEOUT),
        },
        deadline,
    );
    if stop_requested(stop_fd) {
        return None;
    }
    let backlights = match backlight_output {
        Ok(Some(output)) if output.success => String::from_utf8(output.stdout)
            .ok()
            .map(|text| parse_backlight_devices(&text))
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let backlight_by_monitor = map_backlights(monitors, &backlights);
    let mut states = HashMap::new();
    for monitor in monitors {
        let bus = ddc_by_connector.get(&monitor.name).copied();
        let backlight = backlight_by_monitor.get(&monitor.name).map(String::as_str);
        let adapter = brightness_adapter(&monitor.name, bus, backlight);
        let state = match adapter {
            BrightnessAdapter::Ddc { bus } => observe_brightness_value(
                &mut runner,
                gate,
                stop_fd,
                deadline,
                CommandSpec {
                    program: "ddcutil".into(),
                    args: vec![
                        "-b".into(),
                        bus.to_string(),
                        "getvcp".into(),
                        "10".into(),
                        "--brief".into(),
                    ],
                    stdin: Vec::new(),
                    timeout: remaining_timeout(deadline, BRIGHTNESS_READ_TIMEOUT),
                },
                BrightnessAdapter::Ddc { bus },
                parse_ddc_brightness,
            ),
            BrightnessAdapter::Backlight { device } => observe_brightness_value(
                &mut runner,
                gate,
                stop_fd,
                deadline,
                CommandSpec {
                    program: "brightnessctl".into(),
                    args: vec!["-m".into(), "-d".into(), device.clone(), "get".into()],
                    stdin: Vec::new(),
                    timeout: remaining_timeout(deadline, BRIGHTNESS_READ_TIMEOUT),
                },
                BrightnessAdapter::Backlight { device },
                parse_brightnessctl,
            ),
            BrightnessAdapter::Unsupported { reason } => BrightnessState {
                adapter: BrightnessAdapter::Unsupported { reason },
                percent: None,
                error: None,
            },
        };
        if stop_requested(stop_fd) {
            return None;
        }
        states.insert(monitor.identity.clone(), state);
    }
    Some(BrightnessObservation {
        monitors: names,
        ddc_by_connector,
        backlight_by_monitor,
        states,
    })
}

fn observe_brightness_command(
    runner: &mut impl CommandRunner,
    gate: &Mutex<()>,
    stop_fd: i32,
    mut command: CommandSpec,
    deadline: Instant,
) -> Result<Option<CommandOutput>> {
    let _guard = gate
        .lock()
        .map_err(|_| anyhow::anyhow!("Brightness command lock is poisoned"))?;
    command.timeout = remaining_timeout(deadline, command.timeout);
    runner.run(&command, stop_fd, false)
}

fn observe_brightness_value(
    runner: &mut impl CommandRunner,
    gate: &Mutex<()>,
    stop_fd: i32,
    deadline: Instant,
    command: CommandSpec,
    adapter: BrightnessAdapter,
    parse: impl Fn(&[u8]) -> Option<u8>,
) -> BrightnessState {
    if Instant::now() >= deadline {
        return BrightnessState {
            adapter,
            percent: None,
            error: Some("Brightness observation time budget expired".into()),
        };
    }
    match observe_brightness_command(runner, gate, stop_fd, command, deadline) {
        Ok(Some(output)) if output.success => BrightnessState {
            adapter,
            percent: parse(&output.stdout),
            error: None,
        },
        _ => BrightnessState {
            adapter,
            percent: None,
            error: Some("Brightness could not be read".into()),
        },
    }
}

fn remaining_timeout(deadline: Instant, maximum: Duration) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .min(maximum)
        .max(Duration::from_millis(1))
}

fn stop_requested(fd: i32) -> bool {
    let mut descriptor = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut descriptor, 1, 0) > 0 && descriptor.revents != 0 }
}

fn wait_for_stop(fd: i32, duration: Duration) -> Result<bool> {
    let mut descriptor = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout_ms = duration.as_millis().min(i32::MAX as u128) as i32;
    let result = unsafe { libc::poll(&mut descriptor, 1, timeout_ms) };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error.into());
    }
    Ok(result > 0 && descriptor.revents != 0)
}

fn validate_owner(owner: &str) -> Result<()> {
    ensure!(
        !owner.is_empty()
            && owner.len() <= 256
            && owner
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
        "Invalid Hyprland instance identity"
    );
    Ok(())
}

fn validate_request_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control),
        "Invalid display request ID"
    );
    Ok(())
}

fn validate_configs(configs: &[MonitorConfig], monitors: &[DisplayMonitor]) -> Result<()> {
    ensure!(
        configs.len() == monitors.len() && !configs.is_empty() && configs.len() <= MAX_MONITORS,
        "Display configuration must include every current output"
    );
    let observed: BTreeMap<_, _> = monitors
        .iter()
        .map(|monitor| (monitor.identity.as_str(), monitor))
        .collect();
    let mut seen = std::collections::HashSet::new();
    for config in configs {
        ensure!(
            seen.insert(config.identity.as_str()),
            "Duplicate display identity"
        );
        let monitor = observed
            .get(config.identity.as_str())
            .context("Display identity is not present")?;
        ensure!(
            config.x.abs() <= 1_000_000 && config.y.abs() <= 1_000_000,
            "Display position exceeds limit"
        );
        ensure!(
            config.scale.is_finite() && (0.5..=3.0).contains(&config.scale),
            "Display scale must be between 0.5 and 3"
        );
        ensure!(config.transform <= 7, "Invalid display transform");
        ensure!(
            config.vrr == monitor.config.vrr || config.vrr.is_some_and(|policy| policy <= 3),
            "Invalid VRR policy"
        );
        ensure!(
            matches!(config.bit_depth, 8 | 10),
            "Invalid display bit depth"
        );
        if let Some(mode) = &config.mode {
            ensure!(
                mode.width > 0
                    && mode.width <= 32768
                    && mode.height > 0
                    && mode.height <= 32768
                    && mode.refresh_hz.is_finite()
                    && mode.refresh_hz > 0.0
                    && mode.refresh_hz <= 1000.0,
                "Invalid display mode"
            );
            ensure!(
                monitor.available_modes.contains(mode)
                    || monitor.config.mode.as_ref() == Some(mode),
                "Display mode is no longer available"
            );
        }
        ensure!(valid_identity(&config.identity), "Invalid display identity");
    }
    Ok(())
}

fn parse_monitors(owner: &str, bytes: &[u8]) -> Result<Vec<DisplayMonitor>> {
    validate_owner(owner)?;
    ensure!(
        bytes.len() <= crate::services::MAX_LINE,
        "Monitor reply exceeds 1 MiB"
    );
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RawMonitor {
        name: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        disabled: bool,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
        #[serde(default)]
        refresh_rate: f64,
        #[serde(default)]
        x: i32,
        #[serde(default)]
        y: i32,
        #[serde(default = "default_scale")]
        scale: f64,
        #[serde(default)]
        transform: u8,
        #[serde(default)]
        current_format: String,
        #[serde(default)]
        available_modes: Vec<String>,
    }
    let raw: Vec<RawMonitor> = serde_json::from_slice(bytes)?;
    ensure!(raw.len() <= MAX_MONITORS, "Too many display outputs");
    let mut monitors = Vec::with_capacity(raw.len());
    let mut identities = std::collections::HashSet::new();
    for item in raw {
        ensure!(
            !item.name.is_empty() && item.name.len() <= MAX_DISPLAY_NAME_BYTES,
            "Invalid display name"
        );
        ensure!(
            item.description.len() <= 4096,
            "Display description exceeds limit"
        );
        ensure!(
            item.width <= 32768 && item.height <= 32768 && item.transform <= 7,
            "Invalid display geometry"
        );
        let identity = identity(&item.description, &item.name);
        ensure!(
            valid_identity(&identity) && identities.insert(identity.clone()),
            "Duplicate or invalid display identity"
        );
        let config = MonitorConfig {
            identity: identity.clone(),
            enabled: !item.disabled,
            mode: if item.width > 0
                && item.height > 0
                && item.refresh_rate.is_finite()
                && item.refresh_rate > 0.0
            {
                Some(DisplayMode {
                    width: item.width,
                    height: item.height,
                    refresh_hz: item.refresh_rate,
                })
            } else {
                None
            },
            x: item.x,
            y: item.y,
            scale: item.scale,
            transform: item.transform,
            vrr: None,
            bit_depth: if item.current_format.contains("2101010") {
                10
            } else {
                8
            },
        };
        ensure!(
            config.scale.is_finite() && (0.0..=10.0).contains(&config.scale),
            "Invalid display scale"
        );
        let mut available_modes = item
            .available_modes
            .iter()
            .filter_map(|mode| parse_mode(mode))
            .collect::<Vec<_>>();
        available_modes.sort_by(|a, b| {
            a.width
                .cmp(&b.width)
                .then_with(|| a.height.cmp(&b.height))
                .then_with(|| a.refresh_hz.total_cmp(&b.refresh_hz))
        });
        available_modes.dedup();
        ensure!(
            available_modes.len() <= MAX_MODES,
            "Too many available display modes"
        );
        monitors.push(DisplayMonitor {
            identity,
            name: item.name,
            description: item.description,
            config,
            available_modes,
            brightness: BrightnessState {
                adapter: BrightnessAdapter::Unsupported {
                    reason: "Brightness not inspected".into(),
                },
                percent: None,
                error: None,
            },
        });
    }
    monitors.sort_by(|a, b| a.identity.cmp(&b.identity));
    Ok(monitors)
}

fn default_scale() -> f64 {
    1.0
}

fn deserialize_vrr_policy<'de, D>(deserializer: D) -> std::result::Result<Option<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) => Ok(None),
        serde_json::Value::Number(value) => value
            .as_u64()
            .filter(|value| *value <= 3)
            .map(|value| Some(value as u8))
            .ok_or_else(|| {
                serde::de::Error::custom("VRR policy must be an integer from 0 through 3")
            }),
        _ => Err(serde::de::Error::custom("Invalid VRR policy")),
    }
}

fn identity(description: &str, name: &str) -> String {
    let description = description.split(',').next().unwrap_or_default().trim();
    if description.is_empty() {
        name.to_owned()
    } else {
        format!("desc:{description}")
    }
}

fn valid_identity(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_IDENTITY_BYTES && !value.chars().any(char::is_control)
}

fn parse_mode(value: &str) -> Option<DisplayMode> {
    let value = value.strip_suffix("Hz").unwrap_or(value);
    let (resolution, refresh) = value.split_once('@')?;
    let (width, height) = resolution.split_once('x')?;
    let mode = DisplayMode {
        width: width.parse().ok()?,
        height: height.parse().ok()?,
        refresh_hz: refresh.parse().ok()?,
    };
    (mode.width > 0
        && mode.width <= 32768
        && mode.height > 0
        && mode.height <= 32768
        && mode.refresh_hz.is_finite()
        && mode.refresh_hz > 0.0
        && mode.refresh_hz <= 1000.0)
        .then_some(mode)
}

fn generation(monitors: &[DisplayMonitor], config_fingerprint: Option<u64>) -> Result<u64> {
    let bytes = serde_json::to_vec(&(
        config_fingerprint,
        monitors
            .iter()
            .map(|monitor| (&monitor.identity, &monitor.config, &monitor.available_modes))
            .collect::<Vec<_>>(),
    ))?;
    Ok(fingerprint(&bytes))
}

fn format_refresh(value: f64) -> String {
    let formatted = format!("{value:.3}");
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn rounded_scale(value: f64) -> Result<String> {
    ensure!(
        value.is_finite() && (0.5..=3.0).contains(&value),
        "Invalid display scale"
    );
    let rounded = (value * 1_000_000.0).round() / 1_000_000.0;
    if rounded.fract() == 0.0 {
        Ok(format!("{rounded:.1}"))
    } else {
        Ok(rounded.to_string())
    }
}

fn candidate_file(
    source: &[u8],
    baseline: &[MonitorConfig],
    candidate: &[MonitorConfig],
) -> Result<Vec<u8>> {
    ensure!(
        baseline.len() == candidate.len()
            && !candidate.is_empty()
            && candidate.len() <= MAX_MONITORS,
        "Invalid monitor layout"
    );
    let edits = baseline
        .iter()
        .zip(candidate)
        .map(|(before, after)| {
            ensure!(
                before.identity == after.identity,
                "Display identities changed"
            );
            let mut fields = Vec::new();
            if before.vrr != after.vrr {
                let policy = after.vrr.context("A VRR policy cannot be removed")?;
                fields.push(("vrr".into(), policy.to_string()));
            }
            if before.enabled != after.enabled {
                fields.push(("disabled".into(), (!after.enabled).to_string()));
            }
            if before.mode != after.mode {
                let mode = after.mode.as_ref().map_or_else(
                    || "preferred".to_owned(),
                    |mode| {
                        format!(
                            "{}x{}@{}",
                            mode.width,
                            mode.height,
                            format_refresh(mode.refresh_hz)
                        )
                    },
                );
                fields.push(("mode".into(), crate::display_config::lua_string(&mode)));
            }
            if before.x != after.x || before.y != after.y {
                let position = format!("{}x{}", after.x, after.y);
                fields.push((
                    "position".into(),
                    crate::display_config::lua_string(&position),
                ));
            }
            if before.scale != after.scale {
                fields.push(("scale".into(), rounded_scale(after.scale)?));
            }
            if before.transform != after.transform {
                fields.push(("transform".into(), after.transform.to_string()));
            }
            if before.bit_depth != after.bit_depth {
                fields.push(("bitdepth".into(), after.bit_depth.to_string()));
            }
            Ok(crate::display_config::MonitorEdit {
                selector: after.identity.clone(),
                fields,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let updated = crate::display_config::update_monitor_rules(source, &edits)?;
    let selectors = candidate
        .iter()
        .map(|config| config.identity.clone())
        .collect::<Vec<_>>();
    let policies = crate::display_config::monitor_policies(&updated, &selectors)?;
    ensure!(
        candidate
            .iter()
            .all(|config| policies[&config.identity].enabled == config.enabled),
        "Declared output enable state does not match the display layout"
    );
    ensure!(
        policies.values().any(|policy| policy.enabled),
        "At least one display must remain enabled"
    );
    Ok(updated)
}

fn verify_requested_changes(
    baseline: &[DisplayMonitor],
    observed: &[DisplayMonitor],
    candidate: &[MonitorConfig],
) -> Result<()> {
    ensure!(
        candidate.len() == baseline.len() && observed.len() == baseline.len(),
        "Monitor inventory changed during preview"
    );
    ensure!(
        candidate.iter().any(|config| config.enabled),
        "At least one display must remain enabled"
    );
    for config in candidate {
        let before = baseline
            .iter()
            .find(|monitor| monitor.identity == config.identity)
            .context("Display disappeared during preview")?;
        let actual = observed
            .iter()
            .find(|monitor| monitor.identity == config.identity)
            .context("Display disappeared during preview")?;
        ensure!(
            actual.config.enabled == config.enabled,
            "Display enable state was not applied"
        );
        if before.config.mode != config.mode
            && let Some(requested) = config.mode
        {
            let actual_mode = actual.config.mode.context("Display mode was not applied")?;
            ensure!(
                actual_mode.width == requested.width
                    && actual_mode.height == requested.height
                    && (actual_mode.refresh_hz - requested.refresh_hz).abs() <= 0.1,
                "Display mode change was not applied"
            );
        }
        if before.config.x != config.x || before.config.y != config.y {
            ensure!(
                actual.config.x == config.x && actual.config.y == config.y,
                "Display position change was not applied"
            );
        }
        if before.config.scale != config.scale {
            ensure!(
                (actual.config.scale - config.scale).abs() <= 0.16,
                "Display scale change was not applied"
            );
        }
        if before.config.transform != config.transform {
            ensure!(
                actual.config.transform == config.transform,
                "Display rotation change was not applied"
            );
        }
        if before.config.bit_depth != config.bit_depth {
            ensure!(
                actual.config.bit_depth == config.bit_depth,
                "Display bit-depth change was not applied"
            );
        }
    }
    Ok(())
}

fn parse_ddc_detect(text: &str) -> HashMap<String, u8> {
    let mut result = HashMap::new();
    for block in text.split("\n\n") {
        let bus = block.lines().find_map(|line| {
            let path = line.split_once("I2C bus:")?.1.trim();
            path.rsplit_once('-')?.1.parse::<u8>().ok()
        });
        let connector = block.lines().find_map(|line| {
            let value = line.split_once("DRM connector:")?.1.trim();
            Some(value.strip_prefix("card")?.split_once('-')?.1.to_owned())
        });
        if let (Some(bus), Some(connector)) = (bus, connector)
            && !connector.is_empty()
            && !connector.chars().any(char::is_control)
        {
            result.insert(connector, bus);
        }
    }
    result
}

fn brightness_adapter(
    name: &str,
    ddc_bus: Option<u8>,
    backlight: Option<&str>,
) -> BrightnessAdapter {
    if let Some(bus) = ddc_bus {
        BrightnessAdapter::Ddc { bus }
    } else if let Some(device) = backlight {
        BrightnessAdapter::Backlight {
            device: device.into(),
        }
    } else {
        BrightnessAdapter::Unsupported {
            reason: format!("No supported brightness adapter for {name}"),
        }
    }
}

fn parse_backlight_devices(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with("Device '") || !line.contains("of class 'backlight'") {
                return None;
            }
            let start = "Device '".len();
            let end = line[start..].find('\'')? + start;
            let device = &line[start..end];
            (!device.is_empty() && device.len() <= 128 && !device.chars().any(char::is_control))
                .then(|| device.to_owned())
        })
        .collect()
}

fn map_backlights(monitors: &[DisplayMonitor], devices: &[String]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if devices.len() == 1 {
        let internal: Vec<_> = monitors
            .iter()
            .filter(|monitor| monitor.name.starts_with("eDP") || monitor.name.starts_with("LVDS"))
            .collect();
        if internal.len() == 1 {
            map.insert(internal[0].name.clone(), devices[0].clone());
        } else if monitors.len() == 1 {
            map.insert(monitors[0].name.clone(), devices[0].clone());
        }
    }
    for monitor in monitors {
        let matches: Vec<_> = devices
            .iter()
            .filter(|device| {
                device.contains(&monitor.name) || monitor.name.contains(device.as_str())
            })
            .collect();
        if matches.len() == 1 {
            map.insert(monitor.name.clone(), matches[0].clone());
        }
    }
    map
}

fn parse_ddc_brightness(bytes: &[u8]) -> Option<u8> {
    let text = std::str::from_utf8(bytes).ok()?;
    let numbers: Vec<_> = text
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|token| !token.is_empty())
        .filter_map(|token| token.parse::<u16>().ok())
        .collect();
    let current = *numbers.get(numbers.len().checked_sub(2)?)?;
    let maximum = *numbers.last()?;
    (maximum > 0 && current <= maximum)
        .then(|| ((u32::from(current) * 100) / u32::from(maximum)) as u8)
}

fn parse_brightnessctl(bytes: &[u8]) -> Option<u8> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    let fields: Vec<_> = text.split(',').collect();
    if fields.len() >= 5 {
        let percentage = fields[4].trim().trim_end_matches('%').parse::<u8>().ok()?;
        return (percentage <= 100).then_some(percentage);
    }
    None
}

pub fn config_path_from_env() -> Result<PathBuf> {
    let root = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .context("XDG_CONFIG_HOME or HOME is missing")?;
    Ok(root.join("hypr/monitors-generated.lua"))
}

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

fn fingerprint(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

fn sibling_path(path: &Path, suffix: &str) -> Result<PathBuf> {
    let name = path
        .file_name()
        .context("Monitor config path has no file name")?;
    let mut file_name = name.to_os_string();
    file_name.push(suffix);
    Ok(path.with_file_name(file_name))
}

fn read_bounded(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > limit as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Display file is not a bounded regular file",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Display file exceeds size limit",
        ));
    }
    Ok(bytes)
}

fn read_file_snapshot(path: &Path) -> Result<FileSnapshot> {
    match read_bounded(path, MAX_CONFIG_BYTES) {
        Ok(bytes) => {
            let metadata = fs::symlink_metadata(path)?;
            Ok(FileSnapshot {
                fingerprint: Some(fingerprint(&bytes)),
                bytes,
                mode: metadata.mode() & 0o777,
                exists: true,
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FileSnapshot {
            exists: false,
            bytes: Vec::new(),
            mode: 0o600,
            fingerprint: None,
        }),
        Err(error) => Err(error.into()),
    }
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    ensure!(
        bytes.len() <= MAX_CONFIG_BYTES,
        "Display file exceeds size limit"
    );
    let parent = path.parent().context("Display file has no parent")?;
    ensure!(
        parent.is_dir(),
        "Display configuration directory is missing"
    );
    let name = path
        .file_name()
        .context("Display file has no name")?
        .to_string_lossy();
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode & 0o777)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&temporary)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        sync_parent(path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn restore_file(path: &Path, snapshot: &FileSnapshot) -> Result<()> {
    if snapshot.exists {
        write_atomic(path, &snapshot.bytes, snapshot.mode)
    } else {
        match fs::remove_file(path) {
            Ok(()) => sync_parent(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn sync_parent(path: &Path) -> Result<()> {
    File::open(path.parent().context("Display file has no parent")?)?.sync_all()?;
    Ok(())
}
