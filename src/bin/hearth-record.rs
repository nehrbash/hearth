//! `hearth-record start [--select | --region WxH+X+Y] [--audio] | pause | stop | status`.
//! Start returns once gpu-screen-recorder runs; stop interrupts it so the file
//! is finalised, then prints the saved path. `toggle` takes `start`'s arguments
//! and stops a running recording instead of refusing.
//!
//! `HEARTH_RECORD_DIR` sets where recordings go, and `HEARTH_RECORD_NOTIFY`
//! names the application that announces them.

use anyhow::{Context, Result, bail, ensure};
use hearth::{
    capture::PauseState,
    recording::{self, Recording},
};
use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const USAGE: &str =
    "hearth-record start|toggle [--select | --region WxH+X+Y] [--audio] | pause | stop | status";

fn output(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("Could not run {program}"))?;
    ensure!(out.status.success(), "{program} failed or was cancelled");
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn videos() -> Result<PathBuf> {
    let dir = match std::env::var_os("HEARTH_RECORD_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = std::env::var_os("HOME").context("HOME is missing")?;
            std::env::var_os("XDG_VIDEOS_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&home).join("Videos"))
                .join("Recordings")
        }
    };
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn local_name() -> String {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // localtime_r fills the caller-owned tm.
    if unsafe { libc::localtime_r(&now, tm.as_mut_ptr()) }.is_null() {
        return format!("recording-{now}.mp4");
    }
    let tm = unsafe { tm.assume_init() };
    recording::file_name(
        tm.tm_year + 1900,
        (tm.tm_mon + 1) as u32,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
        tm.tm_sec as u32,
    )
}

fn active() -> Result<Option<Recording>> {
    let path = recording::state_path()?;
    Ok(recording::read_state(&path).filter(|r| recording::is_recorder(r.pid)))
}

/// `WxH+X+Y` as `[x, y, width, height]`.
fn region_rect(region: &str) -> Option<[i64; 4]> {
    let (size, offsets) = region.split_once('+')?;
    let (w, h) = size.split_once('x')?;
    let (x, y) = offsets.split_once('+')?;
    Some([
        x.parse().ok()?,
        y.parse().ok()?,
        w.parse().ok()?,
        h.parse().ok()?,
    ])
}

/// The frame rate of the target: the named monitor's, or the fastest monitor a
/// region touches.
fn refresh_rate(monitors_json: &str, target: &str) -> u32 {
    let monitors: serde_json::Value = serde_json::from_str(monitors_json).unwrap_or_default();
    let region = region_rect(target);
    monitors
        .as_array()
        .into_iter()
        .flatten()
        .filter(|monitor| match region {
            Some([x, y, w, h]) => {
                let side = |key: &str| monitor[key].as_i64().unwrap_or(0);
                side("x") < x + w
                    && side("x") + side("width") > x
                    && side("y") < y + h
                    && side("y") + side("height") > y
            }
            None => monitor["name"].as_str() == Some(target),
        })
        .filter_map(|monitor| monitor["refreshRate"].as_f64())
        .map(|rate| rate.round() as u32)
        .filter(|rate| (1..=1000).contains(rate))
        .max()
        .unwrap_or(60)
}

fn set_rate(args: &mut [String], rate: u32) {
    if let Some(flag) = args.iter().position(|arg| arg == "-f")
        && let Some(value) = args.get_mut(flag + 1)
    {
        *value = rate.to_string();
    }
}

fn notify(summary: &str, body: &str) {
    let Some(name) = std::env::var_os("HEARTH_RECORD_NOTIFY") else {
        return;
    };
    let _ = Command::new("notify-send")
        .arg("-a")
        .arg(name)
        .args([summary, body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Offers Watch, Open and Delete for a finished recording, and does the choice.
fn announce(path: &Path) -> Result<()> {
    let name = std::env::var("HEARTH_RECORD_NOTIFY").unwrap_or_else(|_| "hearth".into());
    let out = Command::new("notify-send")
        .args(["-a", &name])
        .args([
            "--action=watch=Watch",
            "--action=open=Open",
            "--action=delete=Delete",
            "Recording stopped",
        ])
        .arg(format!("Recording saved in {}", path.display()))
        .stderr(Stdio::null())
        .output()
        .context("Could not run notify-send")?;
    match String::from_utf8_lossy(&out.stdout).trim() {
        "watch" => {
            Command::new("xdg-open").arg(path).status()?;
        }
        "open" => {
            let parent = path.parent().context("Recording has no directory")?;
            Command::new("xdg-open").arg(parent).status()?;
        }
        "delete" => std::fs::remove_file(path)?,
        _ => {}
    }
    Ok(())
}

fn start(args: &[String]) -> Result<()> {
    ensure!(active()?.is_none(), "A recording is already running");
    let (region, audio) = recording::parse_start(args)?;
    let monitors = output("hyprctl", &["-j", "monitors"])?;
    let target = match region {
        Some(region) if region.is_empty() => {
            let selected = output("slurp", &["-f", "%wx%h+%x+%y"])?;
            ensure!(
                recording::valid_region(&selected),
                "No usable region selected"
            );
            selected
        }
        Some(region) => region,
        None => recording::focused_monitor(&monitors)?,
    };
    let path = videos()?.join(local_name());
    let log = recording::state_path()?.with_extension("log");
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(PauseState::path(&recording::state_path()?));
    let mut recorder = recording::recorder_args(&target, &path, audio);
    set_rate(&mut recorder, refresh_rate(&monitors, &target));
    let mut command = Command::new("gpu-screen-recorder");
    command
        .args(recorder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log)?)
        .process_group(0);
    let driver_lib = recording::SYSTEM_DRIVER_LIB;
    if let Some(path) = recording::recorder_library_path(
        std::env::var("LD_LIBRARY_PATH").ok().as_deref(),
        driver_lib,
        Path::new(driver_lib).join("libcuda.so.1").exists(),
    ) {
        command.env("LD_LIBRARY_PATH", path);
    }
    let mut child = command
        .spawn()
        .context("Could not start gpu-screen-recorder")?;
    thread::sleep(Duration::from_millis(500));
    if let Some(status) = child.try_wait()? {
        let detail = std::fs::read_to_string(&log).unwrap_or_default();
        let reason = detail
            .lines()
            .find(|line| line.contains("gsr error"))
            .or_else(|| detail.lines().last())
            .unwrap_or("no output");
        bail!("gpu-screen-recorder exited at start ({status}): {reason}");
    }
    recording::write_state(
        &recording::state_path()?,
        &Recording {
            pid: child.id(),
            path: path.clone(),
            target,
            started_at_ms: now_ms(),
        },
    )?;
    notify("Recording started", "Recording...");
    println!("{}", path.display());
    Ok(())
}

fn signal(recording: &Recording, signal: i32) -> Result<()> {
    let pid = i32::try_from(recording.pid).context("Invalid recorder PID")?;
    ensure!(
        unsafe { libc::kill(pid, signal) } == 0,
        "Could not signal the recorder"
    );
    Ok(())
}

fn pause() -> Result<()> {
    let state = recording::state_path()?;
    let recording = active()?.context("No recording is running")?;
    let next = PauseState::read(&state).toggled(now_ms());
    // gpu-screen-recorder toggles its own pause on SIGUSR2.
    signal(&recording, libc::SIGUSR2)?;
    std::fs::write(PauseState::path(&state), serde_json::to_vec(&next)?)?;
    println!(
        "{}",
        if next.paused_since_ms.is_some() {
            "paused"
        } else {
            "resumed"
        }
    );
    Ok(())
}

fn stop() -> Result<()> {
    let state = recording::state_path()?;
    let recording = active()?.context("No recording is running")?;
    // SIGINT makes gpu-screen-recorder write the container trailer.
    signal(&recording, libc::SIGINT)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    while recording::is_recorder(recording.pid) {
        ensure!(Instant::now() < deadline, "The recorder did not finish");
        thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_file(PauseState::path(&state));
    let _ = std::fs::remove_file(state);
    // The offer waits for a click, so it runs apart from this process.
    if std::env::var_os("HEARTH_RECORD_NOTIFY").is_some() {
        let mut child = Command::new(std::env::current_exe()?);
        child
            .arg("announce")
            .arg(&recording.path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let _ = child.spawn();
    }
    println!("{}", recording.path.display());
    Ok(())
}

fn status() -> Result<()> {
    match active()? {
        Some(recording) => {
            let pause = PauseState::read(&recording::state_path()?);
            let state = if pause.paused_since_ms.is_some() {
                "paused"
            } else {
                "recording"
            };
            let elapsed_ms = pause.elapsed_ms(recording.started_at_ms, now_ms());
            println!(
                "{}",
                serde_json::json!({"state":state,"elapsed_ms":elapsed_ms,"recording":recording})
            );
        }
        None => println!("{}", serde_json::json!({"state":"idle"})),
    }
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("start") => start(&args[1..]),
        Some("toggle") if active()?.is_some() => stop(),
        Some("toggle") => start(&args[1..]),
        Some("pause") => pause(),
        Some("stop") => stop(),
        Some("status") => status(),
        Some("announce") => announce(Path::new(args.get(1).context(USAGE)?)),
        _ => bail!("{USAGE}"),
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("hearth-record: {error:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITORS: &str = r#"[
        {"name":"DP-1","x":0,"y":0,"width":3840,"height":2160,"refreshRate":59.997},
        {"name":"DP-2","x":3840,"y":0,"width":2560,"height":1440,"refreshRate":143.9}
    ]"#;

    #[test]
    fn the_rate_follows_the_monitor_or_the_fastest_one_under_a_region() {
        assert_eq!(refresh_rate(MONITORS, "DP-1"), 60);
        assert_eq!(refresh_rate(MONITORS, "100x100+10+10"), 60);
        assert_eq!(refresh_rate(MONITORS, "400x100+3700+10"), 144);
        assert_eq!(refresh_rate(MONITORS, "DP-9"), 60);
        assert_eq!(refresh_rate("", "DP-1"), 60);
    }

    #[test]
    fn the_rate_replaces_the_default_argument() {
        let mut args = recording::recorder_args("DP-2", Path::new("/v/r.mp4"), false);
        set_rate(&mut args, 144);
        assert_eq!(&args[2..4], ["-f", "144"]);
    }
}
