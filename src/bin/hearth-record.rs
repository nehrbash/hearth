//! `hearth-record start [--select | --region WxH+X+Y] [--audio] | stop | status`.
//! Start returns once gpu-screen-recorder runs; stop interrupts it so the file
//! is finalised, then prints the saved path.

use anyhow::{Context, Result, bail, ensure};
use hearth::recording::{self, Recording};
use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const USAGE: &str = "hearth-record start [--select | --region WxH+X+Y] [--audio] | stop | status";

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
    let home = std::env::var_os("HOME").context("HOME is missing")?;
    let dir = std::env::var_os("XDG_VIDEOS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&home).join("Videos"))
        .join("Recordings");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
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

fn start(args: &[String]) -> Result<()> {
    ensure!(active()?.is_none(), "A recording is already running");
    let (region, audio) = recording::parse_start(args)?;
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
        None => recording::focused_monitor(&output("hyprctl", &["-j", "monitors"])?)?,
    };
    let path = videos()?.join(local_name());
    let log = recording::state_path()?.with_extension("log");
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut command = Command::new("gpu-screen-recorder");
    command
        .args(recording::recorder_args(&target, &path, audio))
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
    let started_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    recording::write_state(
        &recording::state_path()?,
        &Recording {
            pid: child.id(),
            path: path.clone(),
            target,
            started_at_ms,
        },
    )?;
    println!("{}", path.display());
    Ok(())
}

fn stop() -> Result<()> {
    let state = recording::state_path()?;
    let recording = active()?.context("No recording is running")?;
    // SIGINT makes gpu-screen-recorder write the container trailer.
    let pid = i32::try_from(recording.pid).context("Invalid recorder PID")?;
    ensure!(
        unsafe { libc::kill(pid, libc::SIGINT) } == 0,
        "Could not signal the recorder"
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while recording::is_recorder(recording.pid) {
        ensure!(Instant::now() < deadline, "The recorder did not finish");
        thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_file(state);
    println!("{}", recording.path.display());
    Ok(())
}

fn status() -> Result<()> {
    match active()? {
        Some(recording) => println!(
            "{}",
            serde_json::json!({"state":"recording","recording":recording})
        ),
        None => println!("{}", serde_json::json!({"state":"idle"})),
    }
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("start") => start(&args[1..]),
        Some("stop") => stop(),
        Some("status") => status(),
        _ => bail!("{USAGE}"),
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("hearth-record: {error:#}");
        std::process::exit(1);
    }
}
