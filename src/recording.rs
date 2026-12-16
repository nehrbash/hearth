//! Screen recording through gpu-screen-recorder, tracked in a runtime state
//! file so any process can stop it.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Recording {
    pub pid: u32,
    pub path: PathBuf,
    pub target: String,
    pub started_at_ms: u64,
}

/// `HEARTH_RECORD_STATE` overrides the path so tests never touch the session's.
pub fn state_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("HEARTH_RECORD_STATE") {
        return Ok(PathBuf::from(path));
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is missing")?;
    Ok(PathBuf::from(runtime).join("hearth/recording.json"))
}

pub fn read_state(path: &Path) -> Option<Recording> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write_state(path: &Path, recording: &Recording) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec(recording)?)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    Ok(())
}

/// A region as gpu-screen-recorder takes it: `WxH+X+Y`, offsets may be negative.
pub fn valid_region(region: &str) -> bool {
    let Some((size, offsets)) = region.split_once('+') else {
        return false;
    };
    let Some((w, h)) = size.split_once('x') else {
        return false;
    };
    let positive = |s: &str| s.parse::<u32>().is_ok_and(|n| (2..=16384).contains(&n));
    let Some((x, y)) = offsets.split_once('+') else {
        return false;
    };
    positive(w) && positive(h) && x.parse::<i32>().is_ok() && y.parse::<i32>().is_ok()
}

/// The focused monitor's name from `hyprctl -j monitors` output.
pub fn focused_monitor(json: &str) -> Result<String> {
    let monitors: serde_json::Value = serde_json::from_str(json).context("Invalid monitor list")?;
    let list = monitors
        .as_array()
        .context("Monitor list is not an array")?;
    let focused = list
        .iter()
        .find(|m| m["focused"].as_bool() == Some(true))
        .or_else(|| list.first())
        .context("No monitors")?;
    let name = focused["name"].as_str().context("Monitor has no name")?;
    ensure!(
        !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_graphic()),
        "Unexpected monitor name"
    );
    Ok(name.to_owned())
}

pub fn recorder_args(target: &str, output: &Path, audio: bool) -> Vec<String> {
    let mut args = vec![
        "-w".into(),
        target.into(),
        "-f".into(),
        "60".into(),
        "-o".into(),
        output.display().to_string(),
    ];
    if audio {
        args.extend(["-a".into(), "default_output".into()]);
    }
    args
}

/// True when `pid` is still the recorder this state names, so a reused PID
/// never receives the stop signal.
pub fn is_recorder(pid: u32) -> bool {
    fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .and_then(|cmdline| {
            cmdline
                .split(|b| *b == 0)
                .next()
                .map(|argv0| argv0.ends_with(b"gpu-screen-recorder"))
        })
        .unwrap_or(false)
}

pub fn file_name(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> String {
    format!("recording-{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}.mp4")
}

/// Guix System installs the NVIDIA driver's `libcuda` outside every default
/// loader path, and gpu-screen-recorder `dlopen`s it at start.
pub const SYSTEM_DRIVER_LIB: &str = "/run/current-system/profile/lib";

/// `LD_LIBRARY_PATH` for the recorder: `existing` with `driver_lib` appended
/// when that directory holds `libcuda` and is not already listed.
pub fn recorder_library_path(
    existing: Option<&str>,
    driver_lib: &str,
    has_cuda: bool,
) -> Option<String> {
    let existing = existing.filter(|path| !path.is_empty());
    if !has_cuda || existing.is_some_and(|path| path.split(':').any(|dir| dir == driver_lib)) {
        return existing.map(str::to_string);
    }
    Some(match existing {
        Some(path) => format!("{path}:{driver_lib}"),
        None => driver_lib.to_string(),
    })
}

pub fn parse_start(args: &[String]) -> Result<(Option<String>, bool)> {
    let mut region = None;
    let mut audio = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--region" => {
                let value = args.next().context("--region requires WxH+X+Y")?;
                ensure!(valid_region(value), "Invalid region {value}");
                region = Some(value.clone());
            }
            "--select" => region = Some(String::new()),
            "--audio" => audio = true,
            other => bail!("Unknown start argument {other}"),
        }
    }
    Ok((region, audio))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_the_driver_directory_only_when_it_has_cuda() {
        let lib = SYSTEM_DRIVER_LIB;
        assert_eq!(recorder_library_path(None, lib, false), None);
        assert_eq!(
            recorder_library_path(Some(""), lib, true).as_deref(),
            Some(lib)
        );
        assert_eq!(
            recorder_library_path(Some("/a"), lib, true).as_deref(),
            Some("/a:/run/current-system/profile/lib")
        );
        let listed = format!("{lib}:/a");
        assert_eq!(
            recorder_library_path(Some(&listed), lib, true).as_deref(),
            Some(listed.as_str())
        );
    }

    #[test]
    fn regions_must_be_sized_with_signed_offsets() {
        assert!(valid_region("800x600+0+0"));
        assert!(valid_region("800x600+-1920+-40"));
        assert!(!valid_region("1x600+0+0"));
        assert!(!valid_region("800x600"));
        assert!(!valid_region("800x600+a+0"));
        assert!(!valid_region("-800x600+0+0"));
    }

    #[test]
    fn picks_the_focused_monitor() {
        let json = r#"[{"name":"DP-1","focused":false},{"name":"eDP-1","focused":true}]"#;
        assert_eq!(focused_monitor(json).ok().as_deref(), Some("eDP-1"));
        assert!(focused_monitor("[]").is_err());
        assert!(focused_monitor(r#"[{"name":"bad name","focused":true}]"#).is_err());
    }

    #[test]
    fn recorder_arguments_and_names() {
        assert_eq!(
            recorder_args("eDP-1", Path::new("/v/r.mp4"), true),
            [
                "-w",
                "eDP-1",
                "-f",
                "60",
                "-o",
                "/v/r.mp4",
                "-a",
                "default_output"
            ]
        );
        assert_eq!(
            file_name(2026, 12, 5, 9, 3, 7),
            "recording-20261205-090307.mp4"
        );
        assert!(
            !is_recorder(std::process::id()),
            "this test binary is not a recorder"
        );
    }

    #[test]
    fn start_arguments() {
        let args = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(parse_start(&args(&[])).ok(), Some((None, false)));
        assert_eq!(
            parse_start(&args(&["--region", "10x10+0+0", "--audio"])).ok(),
            Some((Some("10x10+0+0".into()), true))
        );
        assert_eq!(
            parse_start(&args(&["--select"])).ok(),
            Some((Some(String::new()), false))
        );
        assert!(parse_start(&args(&["--region", "bad"])).is_err());
    }

    #[test]
    fn state_round_trips() {
        let dir = std::env::temp_dir().join(format!("hearth-rec-{}", std::process::id()));
        let path = dir.join("recording.json");
        let recording = Recording {
            pid: 42,
            path: "/v/r.mp4".into(),
            target: "eDP-1".into(),
            started_at_ms: 7,
        };
        assert!(write_state(&path, &recording).is_ok());
        assert_eq!(read_state(&path), Some(recording));
        let _ = fs::remove_dir_all(&dir);
    }
}
