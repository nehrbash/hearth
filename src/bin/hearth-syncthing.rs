//! Syncthing status worker: JSON lines on stdout, one request per line on stdin.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use hearth::syncthing::{
    Client, Device, Folder, FolderStatus, MAX_DEVICES, MAX_FOLDERS, api_key, device_view,
    encode_component, folder_view, gui_address, local_base, summary,
};
use serde_json::{Value, json};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

fn config_path() -> Result<PathBuf> {
    let env = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(path) = env("HEARTH_SYNCTHING_CONFIG") {
        return Ok(PathBuf::from(path));
    }
    let state = env("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .context("Neither XDG_STATE_HOME nor HOME is set")?;
    Ok(state.join("syncthing/config.xml"))
}

/// Re-reads the configuration every time so a rotated key or moved GUI address is picked up.
fn make_client() -> Result<Client> {
    let xml = std::fs::read_to_string(config_path()?)
        .map_err(|_| anyhow!("Cannot read the Syncthing configuration file"))?;
    let key = api_key(&xml)
        .ok_or_else(|| anyhow!("Cannot read an API key from the Syncthing configuration"))?;
    let url = match std::env::var("HEARTH_SYNCTHING_URL")
        .ok()
        .filter(|value| !value.is_empty())
    {
        Some(url) => url,
        None => {
            let gui = gui_address(&xml);
            if gui.as_ref().is_some_and(|gui| gui.tls) {
                bail!("Syncthing GUI uses TLS; set HEARTH_SYNCTHING_URL");
            }
            let address = gui
                .and_then(|gui| gui.address)
                .unwrap_or_else(|| "127.0.0.1:8384".to_owned());
            format!("http://{address}")
        }
    };
    Ok(Client::new(local_base(&url)?, key))
}

fn fetch(client: &Client, now: u64) -> Result<(Vec<Folder>, Vec<Device>)> {
    let system = client.get("system/status")?;
    let my_id = system["myID"].as_str().unwrap_or_default();
    let configs = client.get("config/devices")?;
    let connections = client.get("system/connections")?;
    let device_stats = client.get("stats/device")?;
    let mut devices = Vec::new();
    for config in configs
        .as_array()
        .into_iter()
        .flatten()
        .filter(|config| config["deviceID"].as_str() != Some(my_id))
        .take(MAX_DEVICES)
    {
        let id = config["deviceID"].as_str().unwrap_or_default();
        let completion = if config["paused"] == true {
            None
        } else {
            client
                .get(&format!("db/completion?device={}", encode_component(id)))
                .ok()
        };
        devices.extend(device_view(
            config,
            connections["connections"].get(id),
            device_stats.get(id),
            completion.as_ref(),
            now,
        ));
    }
    let configs = client.get("config/folders")?;
    let folder_stats = client.get("stats/folder")?;
    let mut folders = Vec::new();
    for config in configs.as_array().into_iter().flatten().take(MAX_FOLDERS) {
        let id = config["id"].as_str().unwrap_or_default();
        let status = if config["paused"] == true {
            FolderStatus::default()
        } else {
            client
                .get(&format!("db/status?folder={}", encode_component(id)))
                .map_or_else(
                    |_| FolderStatus::failed(),
                    |value| FolderStatus::from_json(&value),
                )
        };
        folders.extend(folder_view(config, &status, folder_stats.get(id)));
    }
    Ok((folders, devices))
}

struct Worker {
    folders: Vec<Folder>,
    devices: Vec<Device>,
    available: bool,
    error: Option<String>,
    action_error: Option<String>,
    busy: bool,
    updated_ms: u64,
}

struct Action {
    method: &'static str,
    path: String,
    body: Option<Value>,
}

impl Worker {
    fn new() -> Self {
        Self {
            folders: Vec::new(),
            devices: Vec::new(),
            available: false,
            error: None,
            action_error: None,
            busy: false,
            updated_ms: 0,
        }
    }

    fn emit(&self) -> Result<()> {
        let status = json!({
            "type": "status",
            "available": self.available,
            "error": self.error,
            "action_error": self.action_error,
            "busy": self.busy,
            "summary": summary(self.available, self.error.is_some(), &self.folders),
            "folders": self.folders,
            "devices": self.devices,
            "updated_ms": self.updated_ms,
        });
        let mut stdout = io::stdout().lock();
        serde_json::to_writer(&mut stdout, &status)?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
        Ok(())
    }

    fn refresh(&mut self) -> Result<()> {
        match make_client().and_then(|client| fetch(&client, now_ms())) {
            Ok((folders, devices)) => {
                self.folders = folders;
                self.devices = devices;
                self.available = true;
                self.error = None;
            }
            Err(error) => {
                self.folders.clear();
                self.devices.clear();
                self.available = false;
                self.error = Some(error.to_string());
            }
        }
        self.updated_ms = now_ms();
        self.emit()
    }

    fn plan(&self, request: &Value) -> Result<Action, &'static str> {
        let id = request["id"].as_str().unwrap_or_default();
        let encoded = encode_component(id);
        match request["type"].as_str().unwrap_or_default() {
            "scan_folder" => self
                .folders
                .iter()
                .any(|folder| folder.id == id)
                .then(|| Action {
                    method: "POST",
                    path: format!("db/scan?folder={encoded}"),
                    body: None,
                })
                .ok_or("Unknown folder"),
            "pause_folder" => self
                .folders
                .iter()
                .find(|folder| folder.id == id)
                .map(|folder| Action {
                    method: "PATCH",
                    path: format!("config/folders/{encoded}"),
                    body: Some(json!({"paused": !folder.paused})),
                })
                .ok_or("Unknown folder"),
            "pause_device" => self
                .devices
                .iter()
                .find(|device| device.id == id)
                .map(|device| Action {
                    method: "PATCH",
                    path: format!("config/devices/{encoded}"),
                    body: Some(json!({"paused": !device.paused})),
                })
                .ok_or("Unknown device"),
            _ => Err("Unknown request"),
        }
    }

    fn act(&mut self, request: &Value) -> Result<()> {
        let action = match self.plan(request) {
            Ok(action) => action,
            Err(message) => {
                self.action_error = Some(message.to_owned());
                return self.emit();
            }
        };
        self.busy = true;
        self.action_error = None;
        self.emit()?;
        let result = make_client()
            .and_then(|client| client.request(action.method, &action.path, action.body.as_ref()));
        self.busy = false;
        self.action_error = result.err().map(|error| error.to_string());
        self.refresh()
    }
}

fn run() -> Result<()> {
    let (sender, receiver) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if sender.send(request).is_err() {
                break;
            }
        }
    });
    let mut worker = Worker::new();
    worker.emit()?;
    worker.refresh()?;
    let mut next_refresh = Instant::now() + REFRESH_INTERVAL;
    loop {
        match receiver.recv_timeout(next_refresh.saturating_duration_since(Instant::now())) {
            Ok(request) if request["type"] == "refresh" => worker.refresh()?,
            Ok(request) => worker.act(&request)?,
            Err(RecvTimeoutError::Timeout) => worker.refresh()?,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        next_refresh = Instant::now() + REFRESH_INTERVAL;
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hearth-syncthing: {error:#}");
            ExitCode::FAILURE
        }
    }
}
