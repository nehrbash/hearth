use hearth::display::{
    CommandOutput, CommandRunner, CommandSpec, DisplayAction, DisplayAgent, DisplayRequest,
    MonitorConfig,
};
use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

const MONITORS: &[u8] = br#"[{"name":"DP-1","description":"Example Display, Example Inc.","width":1920,"height":1080,"refreshRate":60.0,"x":0,"y":0,"scale":1.0,"transform":0,"vrr":false,"currentFormat":"XRGB8888","availableModes":["1920x1080@60Hz","1280x720@60Hz"]},{"name":"DP-2","description":"Second Display, Example Inc.","width":1280,"height":720,"refreshRate":60.0,"x":1920,"y":0,"scale":1.0,"transform":0,"vrr":false,"currentFormat":"XRGB8888","availableModes":["1280x720@60Hz"]}]"#;
const ORIGINAL_CONFIG: &[u8] = br#"-- generated monitor source
hl.monitor({ output = "desc:Example Display", mode = "1920x1080@60", position = "0x0", scale = 1.0, vrr = 2, transform = 0, bitdepth = 8, custom = "preserve me" })
hl.monitor({ output = "desc:Second Display", mode = "1280x720@60", position = "1920x0", scale = 1.0, vrr = 3, transform = 0, bitdepth = 8 })
-- A disconnected output remains part of the user's monitor policy.
hl.monitor({ output = "desc:Disconnected Display", mode = "preferred", scale = 1.25, vrr = 2 })
"#;

#[derive(Clone)]
struct FakeRunner {
    commands: Arc<Mutex<Vec<CommandSpec>>>,
    calls: Arc<Mutex<Vec<(CommandSpec, i32, bool)>>>,
    fail_next: Arc<Mutex<Vec<String>>>,
    monitors: Arc<Mutex<Vec<u8>>>,
    readback_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    readback_active: Arc<Mutex<bool>>,
    ddc_bus: Arc<Mutex<u8>>,
    observer_hold: Arc<(Mutex<bool>, Condvar)>,
}

impl FakeRunner {
    fn with_monitors(monitors: &[u8]) -> Self {
        Self {
            commands: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_next: Arc::new(Mutex::new(Vec::new())),
            monitors: Arc::new(Mutex::new(monitors.to_vec())),
            readback_frames: Arc::new(Mutex::new(Vec::new())),
            readback_active: Arc::new(Mutex::new(false)),
            ddc_bus: Arc::new(Mutex::new(4)),
            observer_hold: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    fn hold_observer() -> Self {
        let runner = Self::default();
        *runner
            .observer_hold
            .0
            .lock()
            .expect("display test operation succeeds") = true;
        runner
    }

    fn release_observer(&self) {
        let (held, changed) = &*self.observer_hold;
        *held.lock().expect("display test operation succeeds") = false;
        changed.notify_all();
    }
}

impl Default for FakeRunner {
    fn default() -> Self {
        Self::with_monitors(MONITORS)
    }
}

fn monitors_for_configs(source: &[u8], configs: &[MonitorConfig]) -> Vec<u8> {
    let mut monitors: serde_json::Value =
        serde_json::from_slice(source).expect("monitor fixture is valid JSON");
    let outputs = monitors
        .as_array_mut()
        .expect("monitor fixture is an array");
    for output in outputs {
        let output = output
            .as_object_mut()
            .expect("monitor fixture is an object");
        let description = output
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let prefix = description.split(',').next().unwrap_or_default().trim();
        let identity = if prefix.is_empty() {
            output
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned()
        } else {
            format!("desc:{prefix}")
        };
        let Some(config) = configs.iter().find(|config| config.identity == identity) else {
            continue;
        };
        output.insert("disabled".into(), serde_json::json!(!config.enabled));
        output.insert("x".into(), serde_json::json!(config.x));
        output.insert("y".into(), serde_json::json!(config.y));
        output.insert("scale".into(), serde_json::json!(config.scale));
        output.insert("transform".into(), serde_json::json!(config.transform));
        output.insert(
            "currentFormat".into(),
            serde_json::json!(if config.bit_depth == 10 {
                "XRGB2101010"
            } else {
                "XRGB8888"
            }),
        );
        if let Some(mode) = config.mode {
            output.insert("width".into(), serde_json::json!(mode.width));
            output.insert("height".into(), serde_json::json!(mode.height));
            output.insert("refreshRate".into(), serde_json::json!(mode.refresh_hz));
        }
    }
    serde_json::to_vec(&monitors).expect("readback fixture serializes")
}

impl CommandRunner for FakeRunner {
    fn run(
        &mut self,
        command: &CommandSpec,
        stop_fd: i32,
        cleanup: bool,
    ) -> anyhow::Result<Option<CommandOutput>> {
        if command.program != "hyprctl" {
            let (held, changed) = &*self.observer_hold;
            let mut waiting = held.lock().expect("display test operation succeeds");
            while *waiting {
                waiting = changed
                    .wait(waiting)
                    .expect("display test operation succeeds");
            }
        }
        self.commands
            .lock()
            .expect("display test operation succeeds")
            .push(command.clone());
        self.calls
            .lock()
            .expect("display test operation succeeds")
            .push((command.clone(), stop_fd, cleanup));
        if command.program == "hyprctl" {
            assert_eq!(command.args.first().map(String::as_str), Some("-i"));
            assert_eq!(
                command.args.get(1).map(String::as_str),
                Some("test_instance")
            );
        }
        let command_index = if command.program == "hyprctl" { 2 } else { 0 };
        let key = command
            .args
            .get(command_index)
            .map(String::as_str)
            .unwrap_or_default();
        let mut failures = self
            .fail_next
            .lock()
            .expect("display test operation succeeds");
        let success = failures
            .iter()
            .position(|pending| pending == key)
            .map(|index| {
                failures.remove(index);
                false
            })
            .unwrap_or(true);
        drop(failures);
        let stdout = match command.program.as_str() {
            "hyprctl" if key == "monitors" => {
                let active = *self
                    .readback_active
                    .lock()
                    .expect("display test operation succeeds");
                if active {
                    let next = {
                        let mut frames = self
                            .readback_frames
                            .lock()
                            .expect("display test operation succeeds");
                        (!frames.is_empty()).then(|| frames.remove(0))
                    };
                    if let Some(frame) = next {
                        *self
                            .monitors
                            .lock()
                            .expect("display test operation succeeds") = frame;
                    }
                }
                self.monitors
                    .lock()
                    .expect("display test operation succeeds")
                    .clone()
            }
            "hyprctl" if key == "reload" => {
                *self
                    .readback_active
                    .lock()
                    .expect("display test operation succeeds") = true;
                Vec::new()
            }
            "ddcutil" if command.args.first().map(String::as_str) == Some("detect") => format!(
                "Display 1\n I2C bus: /dev/i2c-{}\n DRM connector: card1-DP-1\n",
                *self
                    .ddc_bus
                    .lock()
                    .expect("display test operation succeeds")
            )
            .into_bytes(),
            "ddcutil" if command.args.iter().any(|arg| arg == "getvcp") => {
                b"VCP 10 C 40 100\n".to_vec()
            }
            "brightnessctl" | "ddcutil" | "hyprctl" => Vec::new(),
            _ => panic!("unexpected command: {}", command.program),
        };
        Ok(Some(CommandOutput {
            success,
            stdout,
            stderr: Vec::new(),
        }))
    }
}

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    commands: Arc<Mutex<Vec<CommandSpec>>>,
    calls: Arc<Mutex<Vec<(CommandSpec, i32, bool)>>>,
    failures: Arc<Mutex<Vec<String>>>,
    ddc_bus: Arc<Mutex<u8>>,
    monitors: Arc<Mutex<Vec<u8>>>,
    readback_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    agent: DisplayAgent<FakeRunner>,
}

impl Fixture {
    fn new(original: &[u8]) -> Self {
        Self::with_runner(original, FakeRunner::with_monitors(MONITORS))
    }

    fn with_monitors(original: &[u8], monitors: &[u8]) -> Self {
        Self::with_runner(original, FakeRunner::with_monitors(monitors))
    }

    fn with_runner(original: &[u8], runner: FakeRunner) -> Self {
        let root = std::env::temp_dir().join(format!(
            "hearth-display-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("display test operation succeeds")
                .as_nanos()
        ));
        fs::create_dir_all(root.join("hypr")).expect("display test operation succeeds");
        let config = root.join("hypr/monitors-generated.lua");
        fs::write(&config, original).expect("display test operation succeeds");
        let commands = runner.commands.clone();
        let calls = runner.calls.clone();
        let failures = runner.fail_next.clone();
        let ddc_bus = runner.ddc_bus.clone();
        let monitors = runner.monitors.clone();
        let readback_frames = runner.readback_frames.clone();
        let agent = DisplayAgent::new(runner, "test_instance".into(), config.clone(), -1)
            .expect("display test operation succeeds");
        Self {
            root,
            config,
            commands,
            calls,
            failures,
            ddc_bus,
            monitors,
            readback_frames,
            agent,
        }
    }

    fn preview(&mut self, enabled: bool) -> u64 {
        let snapshot = self
            .agent
            .snapshot()
            .expect("display test operation succeeds");
        let mut configs: Vec<MonitorConfig> = snapshot
            .monitors
            .into_iter()
            .map(|monitor| monitor.config)
            .collect();
        configs[0].scale = 1.25;
        configs[0].enabled = enabled;
        let baseline = self
            .monitors
            .lock()
            .expect("display test operation succeeds")
            .clone();
        let mut frames = self
            .readback_frames
            .lock()
            .expect("display test operation succeeds");
        frames.push(baseline.clone());
        frames.push(monitors_for_configs(&baseline, &configs));
        drop(frames);
        self.agent
            .handle(DisplayRequest {
                request_id: "preview-1".into(),
                owner: "test_instance".into(),
                generation: snapshot.generation,
                action: DisplayAction::Preview { configs },
            })
            .expect("display test operation succeeds");
        snapshot.generation
    }

    fn fail_next(&self, command: &str) {
        self.failures
            .lock()
            .expect("display test operation succeeds")
            .push(command.into());
    }

    fn snapshot_with_brightness(&mut self) -> hearth::display::DisplaySnapshot {
        for _ in 0..100 {
            let snapshot = self
                .agent
                .snapshot()
                .expect("display test operation succeeds");
            if snapshot
                .monitors
                .iter()
                .any(|monitor| monitor.brightness.percent.is_some())
            {
                return snapshot;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("background brightness observation did not complete");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.agent.shutdown();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn live_preview_keep_persists_generated_configuration() {
    let mut fixture = Fixture::new(ORIGINAL_CONFIG);
    let generation = fixture.preview(true);
    fixture
        .agent
        .handle(DisplayRequest {
            request_id: "keep-1".into(),
            owner: "test_instance".into(),
            generation,
            action: DisplayAction::Keep {},
        })
        .expect("display test operation succeeds");
    let persisted = fs::read(&fixture.config).expect("display test operation succeeds");
    let text = String::from_utf8(persisted).expect("display test operation succeeds");
    assert!(text.contains("scale = 1.25"));
    assert!(text.contains("vrr = 2"));
    assert!(text.contains("vrr = 3"));
    assert!(text.contains("custom = \"preserve me\""));
    assert!(text.contains("desc:Disconnected Display"));
    assert!(text.contains("-- generated monitor source"));
    let commands = fixture
        .commands
        .lock()
        .expect("display test operation succeeds");
    assert!(
        commands
            .iter()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "reload"))
    );
    assert!(
        !commands
            .iter()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "eval"))
    );
}

#[test]
fn preview_rejects_a_candidate_that_disables_every_output() {
    let mut fixture = Fixture::new(ORIGINAL_CONFIG);
    let snapshot = fixture
        .agent
        .snapshot()
        .expect("display snapshot is readable");
    let mut configs: Vec<_> = snapshot
        .monitors
        .iter()
        .map(|monitor| monitor.config.clone())
        .collect();
    for config in &mut configs {
        config.enabled = false;
    }
    let result = fixture.agent.handle(DisplayRequest {
        request_id: "blackout-1".into(),
        owner: "test_instance".into(),
        generation: snapshot.generation,
        action: DisplayAction::Preview { configs },
    });
    assert!(result.is_err());
    assert_eq!(
        fs::read(&fixture.config).expect("config remains readable"),
        ORIGINAL_CONFIG
    );
    assert!(
        !fixture
            .config
            .with_file_name("monitors-generated.lua.hearth-recovery")
            .exists()
    );
    assert!(
        !fixture
            .commands
            .lock()
            .expect("commands are readable")
            .iter()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "reload"))
    );
}

#[test]
fn canonical_enable_mismatch_blocks_edits_before_reload() {
    let source = br#"hl.monitor({ output = "desc:Example Display", mode = "1920x1080@60", position = "0x0", scale = 1.0, vrr = 2 })
hl.monitor({ output = "desc:Second Display", mode = "1280x720@60", position = "1920x0", scale = 1.0, disabled = true, vrr = 3 })
"#;
    let mut fixture = Fixture::new(source);
    let snapshot = fixture
        .agent
        .snapshot()
        .expect("display snapshot is readable");
    assert!(snapshot.config_error.is_some());
    let mut configs: Vec<_> = snapshot
        .monitors
        .iter()
        .map(|monitor| monitor.config.clone())
        .collect();
    configs[0].enabled = false;
    let result = fixture.agent.handle(DisplayRequest {
        request_id: "mismatch-1".into(),
        owner: "test_instance".into(),
        generation: snapshot.generation,
        action: DisplayAction::Preview { configs },
    });
    assert!(result.is_err());
    assert_eq!(
        fs::read(&fixture.config).expect("config remains readable"),
        source
    );
    assert!(
        !fixture
            .commands
            .lock()
            .expect("commands are readable")
            .iter()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "reload"))
    );
}

#[test]
fn unsupported_lua_is_rejected_before_preview_side_effects() {
    let source = b"os.execute(\"unsafe\")\nhl.monitor({ output = \"desc:Example Display\" })\n";
    let mut fixture = Fixture::new(source);
    let snapshot = fixture
        .agent
        .snapshot()
        .expect("display snapshot is readable");
    assert!(snapshot.config_error.is_some());
    let configs: Vec<_> = snapshot
        .monitors
        .iter()
        .map(|monitor| monitor.config.clone())
        .collect();
    let result = fixture.agent.handle(DisplayRequest {
        request_id: "unsafe-1".into(),
        owner: "test_instance".into(),
        generation: snapshot.generation,
        action: DisplayAction::Preview { configs },
    });
    assert!(result.is_err());
    assert_eq!(
        fs::read(&fixture.config).expect("config remains readable"),
        source
    );
    assert!(
        !fixture
            .commands
            .lock()
            .expect("commands are readable")
            .iter()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "reload"))
    );
}

#[test]
fn timed_preview_reverts_live_state_with_cleanup_runner() {
    let mut fixture = Fixture::new(ORIGINAL_CONFIG);
    fixture.preview(true);
    let result = fixture
        .agent
        .tick(Instant::now() + Duration::from_secs(20))
        .expect("display test operation succeeds");
    assert_eq!(
        result.expect("display test operation succeeds").status,
        "expired"
    );
    let commands = fixture
        .commands
        .lock()
        .expect("display test operation succeeds");
    assert!(
        commands
            .iter()
            .rev()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "reload"))
    );
    assert!(
        fixture
            .calls
            .lock()
            .expect("display test operation succeeds")
            .iter()
            .any(|(command, stop_fd, cleanup)| command
                .args
                .get(2)
                .is_some_and(|arg| arg == "reload")
                && *stop_fd == -1
                && *cleanup)
    );
}

#[test]
fn output_enable_preview_restores_exact_file_on_revert() {
    let original = b"-- manual comments and spacing\nhl.monitor({ output = \"desc:Example Display\", mode = \"1920x1080@60\", position = \"0x0\", scale = 1.0, vrr = 2, transform = 0, bitdepth = 8 })\nhl.monitor({ output = \"desc:Second Display\", mode = \"1280x720@60\", position = \"1920x0\", scale = 1.0, vrr = 3, transform = 0, bitdepth = 8 })\n";
    let mut fixture = Fixture::new(original);
    fixture.preview(false);
    assert_ne!(
        fs::read(&fixture.config).expect("display test operation succeeds"),
        original
    );
    fixture
        .agent
        .shutdown()
        .expect("display test operation succeeds");
    assert_eq!(
        fs::read(&fixture.config).expect("display test operation succeeds"),
        original
    );
    assert!(
        fixture
            .commands
            .lock()
            .expect("display test operation succeeds")
            .iter()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "reload"))
    );
}

#[test]
fn nested_output_preview_is_rejected_without_replacing_recovery_state() {
    let original = ORIGINAL_CONFIG;
    let mut fixture = Fixture::new(original);
    fixture.preview(false);
    let candidate = fs::read(&fixture.config).expect("display test operation succeeds");
    let journal_path = fixture
        .config
        .with_file_name("monitors-generated.lua.hearth-recovery");
    let journal = fs::read(&journal_path).expect("preview recovery journal exists");
    let snapshot = fixture
        .agent
        .snapshot()
        .expect("display test operation succeeds");
    let mut configs: Vec<_> = snapshot
        .monitors
        .into_iter()
        .map(|monitor| monitor.config)
        .collect();
    configs[0].scale = 1.25;
    let result = fixture.agent.handle(DisplayRequest {
        request_id: "nested-preview".into(),
        owner: "test_instance".into(),
        generation: snapshot.generation,
        action: DisplayAction::Preview { configs },
    });
    assert!(result.is_err());
    assert_eq!(
        fs::read(&fixture.config).expect("display test operation succeeds"),
        candidate
    );
    assert_eq!(
        fs::read(&journal_path).expect("display test operation succeeds"),
        journal
    );
    fixture
        .agent
        .shutdown()
        .expect("original display settings are restored");
    assert_eq!(
        fs::read(&fixture.config).expect("display test operation succeeds"),
        original
    );
}

#[test]
fn keep_preserves_an_external_config_writer() {
    let mut fixture = Fixture::new(ORIGINAL_CONFIG);
    let generation = fixture.preview(true);
    fs::write(&fixture.config, b"external writer\n").expect("display test operation succeeds");
    let result = fixture.agent.handle(DisplayRequest {
        request_id: "keep-1".into(),
        owner: "test_instance".into(),
        generation,
        action: DisplayAction::Keep {},
    });
    assert!(result.is_err());
    assert_eq!(
        fs::read(&fixture.config).expect("display test operation succeeds"),
        b"external writer\n"
    );
}

#[test]
fn failed_keep_keeps_preview_live_for_retry() {
    let mut fixture = Fixture::new(ORIGINAL_CONFIG);
    let generation = fixture.preview(true);
    let preview = fs::read(&fixture.config).expect("display test operation succeeds");
    fs::remove_file(&fixture.config).expect("display test operation succeeds");
    #[cfg(unix)]
    std::os::unix::fs::symlink("missing-target", &fixture.config)
        .expect("display test operation succeeds");
    let request = DisplayRequest {
        request_id: "keep-1".into(),
        owner: "test_instance".into(),
        generation,
        action: DisplayAction::Keep {},
    };
    assert!(fixture.agent.handle(request.clone()).is_err());
    fs::remove_file(&fixture.config).expect("display test operation succeeds");
    fs::write(&fixture.config, preview).expect("display test operation succeeds");
    assert_eq!(
        fixture
            .agent
            .handle(request)
            .expect("display test operation succeeds")
            .status,
        "kept"
    );
    assert!(
        String::from_utf8(fs::read(&fixture.config).expect("display test operation succeeds"))
            .expect("display test operation succeeds")
            .contains("scale = 1.25")
    );
}

#[test]
fn failed_revert_keeps_rollback_available_for_retry() {
    let mut fixture = Fixture::new(ORIGINAL_CONFIG);
    let generation = fixture.preview(true);
    fixture.fail_next("reload");
    let request = DisplayRequest {
        request_id: "revert-1".into(),
        owner: "test_instance".into(),
        generation,
        action: DisplayAction::Revert {},
    };
    assert!(fixture.agent.handle(request.clone()).is_err());
    assert_eq!(
        fixture
            .agent
            .handle(request)
            .expect("display test operation succeeds")
            .status,
        "reverted"
    );
    let commands = fixture
        .commands
        .lock()
        .expect("display test operation succeeds");
    assert!(
        commands
            .iter()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "reload"))
    );
}

#[test]
fn abandoned_journal_restores_saved_file_and_live_configuration() {
    let root = std::env::temp_dir().join(format!(
        "hearth-display-recovery-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("display test operation succeeds")
            .as_nanos()
    ));
    fs::create_dir_all(root.join("hypr")).expect("display test operation succeeds");
    let config_path = root.join("hypr/monitors-generated.lua");
    let original = b"persisted monitor configuration\n";
    let candidate = b"preview monitor configuration\n";
    fs::write(&config_path, candidate).expect("display test operation succeeds");
    let baseline = serde_json::json!({
        "identity":"desc:Example Display", "enabled":true,
        "mode":{"width":1920,"height":1080,"refresh_hz":60},
        "x":0,"y":0,"scale":1.0,"transform":0,"vrr":false,"bit_depth":8
    });
    let journal = serde_json::json!({
        "version":1,"owner":"test_instance","phase":"preview",
        "baseline":[baseline], "candidate":[baseline],
        "original_file":{"exists":true,"bytes":original,"mode":384,"fingerprint":fnv(original)},
        "preview_fingerprint":fnv(candidate),"temporary_file":true
    });
    fs::write(
        config_path.with_file_name("monitors-generated.lua.hearth-recovery"),
        serde_json::to_vec(&journal).expect("display test operation succeeds"),
    )
    .expect("display test operation succeeds");
    let runner = FakeRunner::default();
    let commands = runner.commands.clone();
    let agent = DisplayAgent::new(runner, "test_instance".into(), config_path.clone(), -1)
        .expect("display test operation succeeds");
    assert_eq!(
        fs::read(&config_path).expect("display test operation succeeds"),
        original
    );
    let calls = commands.lock().expect("display test operation succeeds");
    assert!(
        calls
            .iter()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "reload"))
    );
    assert!(
        !calls
            .iter()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "eval"))
    );
    drop(calls);
    drop(agent);
    fs::remove_dir_all(root).expect("display test operation succeeds");
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

#[test]
fn action_schema_rejects_unknown_mutation_fields() {
    let request = serde_json::json!({
        "request_id":"x", "owner":"test_instance", "generation":1,
        "action":{"action":"keep", "force":true}
    });
    assert!(serde_json::from_value::<DisplayRequest>(request).is_err());
}

#[test]
fn brightness_request_uses_fresh_ddc_bus_mapping() {
    let mut fixture = Fixture::new(ORIGINAL_CONFIG);
    let snapshot = fixture.snapshot_with_brightness();
    assert_eq!(snapshot.monitors[0].brightness.percent, Some(40));
    let identity = snapshot.monitors[0].identity.clone();
    *fixture
        .ddc_bus
        .lock()
        .expect("display test operation succeeds") = 7;
    fixture
        .agent
        .handle(DisplayRequest {
            request_id: "brightness-1".into(),
            owner: "test_instance".into(),
            generation: snapshot.generation,
            action: DisplayAction::SetBrightness {
                identity,
                percent: 55,
            },
        })
        .expect("display test operation succeeds");
    assert!(
        fixture
            .commands
            .lock()
            .expect("display test operation succeeds")
            .iter()
            .any(|command| command.program == "ddcutil"
                && command.args == ["-b", "7", "setvcp", "10", "55"])
    );
}

#[test]
fn monitor_snapshot_returns_while_brightness_observation_is_blocked() {
    let runner = FakeRunner::hold_observer();
    let release = runner.clone();
    let mut fixture = Fixture::with_runner(ORIGINAL_CONFIG, runner);
    let release_thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        release.release_observer();
    });
    let started = Instant::now();
    let snapshot = fixture
        .agent
        .snapshot()
        .expect("display test operation succeeds");
    assert!(started.elapsed() < Duration::from_millis(200));
    assert!(
        snapshot
            .monitors
            .iter()
            .all(|monitor| monitor.brightness.percent.is_none())
    );
    release_thread
        .join()
        .expect("observer release thread exits");
    assert!(
        fixture
            .snapshot_with_brightness()
            .monitors
            .iter()
            .any(|monitor| monitor.brightness.percent == Some(40))
    );
}

#[test]
fn hostile_identity_is_preserved_as_a_literal_without_eval() {
    let monitors = serde_json::to_vec(&serde_json::json!([{
        "name":"DP-1",
        "description":"Panel;dispatch exec \"payload\"\\tail;end, Example Inc.",
        "width":1920,"height":1080,"refreshRate":60.0,"x":0,"y":0,
        "scale":1.0,"transform":0,"vrr":false,"currentFormat":"XRGB8888",
        "availableModes":["1920x1080@60Hz"]
    }]))
    .expect("monitor fixture serializes");
    let original = br#"hl.monitor({ output = "desc:Panel;dispatch exec \"payload\"\\tail;end", mode = "1920x1080@60", position = "0x0", scale = 1.0, vrr = 3, transform = 0, bitdepth = 8 })
"#;
    let mut fixture = Fixture::with_monitors(original, &monitors);
    fixture.preview(true);
    let persisted = fs::read(&fixture.config).expect("display test operation succeeds");
    let persisted = String::from_utf8(persisted).expect("display config remains UTF-8");
    assert!(persisted.contains("desc:Panel;dispatch exec \\\"payload\\\"\\\\tail;end"));
    assert!(persisted.contains("vrr = 3"));
    let commands = fixture
        .commands
        .lock()
        .expect("display test operation succeeds");
    assert!(commands.iter().any(|command| {
        command.program == "hyprctl" && command.args.get(2).is_some_and(|arg| arg == "reload")
    }));
    assert!(!commands.iter().any(|command| {
        command.program == "hyprctl" && command.args.get(2).is_some_and(|arg| arg == "eval")
    }));
}

#[test]
fn retired_preview_recovers_its_file_without_replaying_to_another_compositor() {
    let root = std::env::temp_dir().join(format!(
        "hearth-display-owner-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos()
    ));
    fs::create_dir_all(root.join("hypr")).expect("fixture directory is created");
    let config = root.join("hypr/monitors-generated.lua");
    let original = b"original config\n";
    let preview = b"preview config\n";
    fs::write(&config, preview).expect("preview config is written");
    let candidate = serde_json::json!({
        "identity":"desc:Example Display", "enabled":true,
        "mode":{"width":1920,"height":1080,"refresh_hz":60.0},
        "x":0,"y":0,"scale":1.0,"transform":0,"vrr":false,"bit_depth":8
    });
    let journal = serde_json::json!({
        "version":1,"owner":"stale_instance","phase":"preview",
        "baseline":[candidate], "candidate":[candidate],
        "original_file":{"exists":true,"bytes":original,"mode":384,"fingerprint":fnv(original)},
        "preview_fingerprint":fnv(preview),"temporary_file":true
    });
    fs::write(
        config.with_file_name("monitors-generated.lua.hearth-recovery"),
        serde_json::to_vec(&journal).expect("journal serializes"),
    )
    .expect("journal is written");
    let runner = FakeRunner::default();
    let commands = runner.commands.clone();
    runner
        .fail_next
        .lock()
        .expect("failures")
        .push("reload".into());
    assert!(
        hearth::display::recover_abandoned(
            runner.clone(),
            "test_instance".into(),
            config.clone(),
            -1
        )
        .is_err()
    );
    assert_eq!(fs::read(&config).expect("restored file"), original);
    assert!(
        config
            .with_file_name("monitors-generated.lua.hearth-recovery")
            .exists()
    );
    let result = DisplayAgent::new(runner, "test_instance".into(), config.clone(), -1);
    assert!(result.is_ok());
    assert_eq!(
        fs::read(&config).expect("display test operation succeeds"),
        original
    );
    assert!(
        commands
            .lock()
            .expect("display test operation succeeds")
            .iter()
            .any(|command| command.args.get(2).is_some_and(|arg| arg == "reload"))
    );
    assert!(
        !config
            .with_file_name("monitors-generated.lua.hearth-recovery")
            .exists()
    );
    drop(result);
    fs::remove_dir_all(root).expect("fixture directory is removed");
}

#[test]
fn retired_preview_preserves_a_file_changed_by_another_writer() {
    let root = std::env::temp_dir().join(format!(
        "hearth-display-external-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos()
    ));
    fs::create_dir_all(root.join("hypr")).expect("fixture directory is created");
    let config = root.join("hypr/monitors-generated.lua");
    let original = b"original config\n";
    let preview = b"preview config\n";
    let external = b"external writer config\n";
    fs::write(&config, external).expect("external config is written");
    let candidate = serde_json::json!({
        "identity":"desc:Example Display", "enabled":true,
        "mode":{"width":1920,"height":1080,"refresh_hz":60.0},
        "x":0,"y":0,"scale":1.0,"transform":0,"vrr":false,"bit_depth":8
    });
    let journal = serde_json::json!({
        "version":1,"owner":"stale_instance","phase":"preview",
        "baseline":[candidate], "candidate":[candidate],
        "original_file":{"exists":true,"bytes":original,"mode":384,"fingerprint":fnv(original)},
        "preview_fingerprint":fnv(preview),"temporary_file":true
    });
    fs::write(
        config.with_file_name("monitors-generated.lua.hearth-recovery"),
        serde_json::to_vec(&journal).expect("journal serializes"),
    )
    .expect("journal is written");
    let runner = FakeRunner::default();
    let commands = runner.commands.clone();
    let agent = DisplayAgent::new(runner, "test_instance".into(), config.clone(), -1)
        .expect("retired journal reconciles without targeting another compositor");
    assert_eq!(
        fs::read(&config).expect("display test operation succeeds"),
        external
    );
    assert!(
        commands
            .lock()
            .expect("display test operation succeeds")
            .is_empty()
    );
    assert!(
        !config
            .with_file_name("monitors-generated.lua.hearth-recovery")
            .exists()
    );
    drop(agent);
    fs::remove_dir_all(root).expect("fixture directory is removed");
}

#[test]
fn unconfirmed_readback_restores_declared_file_and_cannot_be_kept() {
    let mut fixture = Fixture::new(ORIGINAL_CONFIG);
    let snapshot = fixture.agent.snapshot().expect("snapshot");
    let mut configs: Vec<_> = snapshot
        .monitors
        .into_iter()
        .map(|monitor| monitor.config)
        .collect();
    configs[0].scale = 1.25;
    let started = Instant::now();
    assert!(
        fixture
            .agent
            .handle(DisplayRequest {
                request_id: "mismatch".into(),
                owner: "test_instance".into(),
                generation: snapshot.generation,
                action: DisplayAction::Preview { configs },
            })
            .is_err()
    );
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        fs::read(&fixture.config).expect("restored configuration"),
        ORIGINAL_CONFIG
    );
    assert!(fixture.agent.next_deadline().is_none());
    assert!(
        fixture
            .agent
            .handle(DisplayRequest {
                request_id: "keep-mismatch".into(),
                owner: "test_instance".into(),
                generation: snapshot.generation,
                action: DisplayAction::Keep {},
            })
            .is_err()
    );
}
