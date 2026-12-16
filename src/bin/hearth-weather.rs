//! Emits `weather` service envelopes: a forecast fetched with curl every
//! fifteen minutes, repeated every five seconds as a heartbeat.

use anyhow::{Context, Result, ensure};
use hearth::{
    services::ServiceEnvelope,
    weather::{self, WeatherState},
};
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const REFRESH: Duration = Duration::from_secs(15 * 60);
const RETRY: Duration = Duration::from_secs(2 * 60);
const HEARTBEAT: Duration = Duration::from_secs(5);
const MAX_BODY: u64 = 512 * 1024;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn fetch() -> Result<WeatherState> {
    let path = weather::config_path().context("Neither XDG_CONFIG_HOME nor HOME is set")?;
    let config = weather::load_config(&path)?;
    let curl = std::env::var("HEARTH_CURL").unwrap_or_else(|_| "curl".into());
    let mut child = Command::new(curl)
        .args(["-fsS", "--max-time", "20", "--proto", "=https"])
        .arg(weather::url(&config))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Could not start curl")?;
    let mut body = String::new();
    child
        .stdout
        .take()
        .context("curl has no output")?
        .take(MAX_BODY)
        .read_to_string(&mut body)?;
    let mut stderr = String::new();
    if let Some(err) = child.stderr.take() {
        err.take(4096).read_to_string(&mut stderr)?;
    }
    let status = child.wait()?;
    ensure!(
        status.success(),
        "Forecast request failed: {}",
        stderr.trim()
    );
    weather::parse(&body, &config, now_ms())
}

fn main() {
    let mut stdout = std::io::stdout();
    loop {
        let result = fetch();
        let next = if result.is_ok() { REFRESH } else { RETRY };
        let envelope = ServiceEnvelope::observed_service("weather", result);
        let deadline = Instant::now() + next;
        while Instant::now() < deadline {
            let mut beat = envelope.clone();
            beat.observed_at_ms = now_ms();
            let line = match beat.json_line() {
                Ok(line) => line,
                Err(error) => {
                    eprintln!("hearth-weather: {error:#}");
                    std::process::exit(1);
                }
            };
            if stdout
                .write_all(&line)
                .and_then(|()| stdout.flush())
                .is_err()
            {
                return;
            }
            thread::sleep(HEARTBEAT);
        }
    }
}
