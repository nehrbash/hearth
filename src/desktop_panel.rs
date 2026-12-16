use std::{
    fs::OpenOptions,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};

use crate::{stage_overlay, wayland::Shutdown, window_host};

/// Panels the bar opens as popouts beside the clicked control.
const POPOUT_PANELS: [&str; 9] = [
    "audio",
    "bluetooth",
    "notifications",
    "tray",
    "media",
    "network",
    "display",
    "capture",
    "dashboard",
];

/// The output a popout opens on, from the bar's `HEARTH_PANEL_ANCHOR`
/// ("OUTPUT BAR_WIDTH Y"); `None` opens an ordinary window.
pub fn popout_output(name: &str, anchor: Option<&str>) -> Option<String> {
    if !POPOUT_PANELS.contains(&name) {
        return None;
    }
    let fields: Vec<&str> = anchor?.split(' ').collect();
    let [output, width, y] = fields.as_slice() else {
        return None;
    };
    let valid_output = !output.is_empty()
        && output
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    (valid_output && width.parse::<u32>().is_ok() && y.parse::<f64>().is_ok_and(f64::is_finite))
        .then(|| (*output).to_string())
}

/// Opens one transient desktop panel; another invocation dismisses the active panel.
pub fn run(name: &str) -> Result<()> {
    ensure!(
        matches!(
            name,
            "apps"
                | "windows"
                | "audio"
                | "bluetooth"
                | "notifications"
                | "tray"
                | "media"
                | "network"
                | "display"
                | "capture"
                | "dashboard"
                | "cheatsheet"
                | "reminders"
                | "session"
                | "share"
                | "wallpaper"
                | "tailscale"
                | "syncthing"
                | "guix"
                | "clipboard"
                | "emoji"
        ),
        "Unknown panel; choose apps, windows, audio, bluetooth, notifications, tray, media, network, display, capture, dashboard, cheatsheet, reminders, session, share, wallpaper, tailscale, syncthing, guix, clipboard or emoji"
    );
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?);
    let directory = runtime.join("hearth");
    window_host::private_directory(&directory)?;
    let directory = directory.join("panel");
    window_host::private_directory(&directory)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory.join("lock"))?;
    let control = directory.join("control.sock");
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        ensure!(
            error.raw_os_error() == Some(libc::EWOULDBLOCK),
            "Cannot lock panel: {error}"
        );
        let reply = stage_overlay::request(&control, &serde_json::json!({"command":"hide"}))?;
        ensure!(reply["ok"] == true, "Cannot dismiss panel: {reply}");
        return Ok(());
    }
    let executable = std::env::current_exe()?;
    let modules = window_host::scheme_directory(&executable)?;
    let bin = executable
        .parent()
        .context("Cannot locate Hearth binaries")?;
    let socket = directory.join("ui.sock");
    let shutdown = Shutdown::new()?;
    let anchor = std::env::var("HEARTH_PANEL_ANCHOR").ok();
    let popout = popout_output(name, anchor.as_deref());
    let mut renderer_command = Command::new(bin.join("hearth"));
    if let Some(output) = &popout {
        renderer_command
            .args([
                "--stage",
                "--stage-visible",
                "--stage-exit-on-hide",
                "--monitor",
            ])
            .arg(output);
    } else if matches!(name, "apps" | "windows" | "clipboard" | "emoji") {
        renderer_command.args(["--stage", "--stage-visible", "--stage-exit-on-hide"]);
    } else {
        let (size, minimum) = if name == "cheatsheet" {
            ("1240x840", "840x600")
        } else {
            ("744x784", "744x784")
        };
        renderer_command
            .arg("--window")
            .arg(format!("Hearth — {name}"))
            .args(["--size", size, "--min-size", minimum]);
    }
    let renderer = window_host::Process::spawn(
        renderer_command
            .args(["--channel", "desktop", "--ui-socket"])
            .arg(&socket)
            .arg("--stage-control")
            .arg(&control)
            .stdin(Stdio::null()),
        Duration::from_secs(18),
        "Cannot start panel renderer",
    )?;
    let mut controller_command = Command::new("guile");
    if popout.is_none() {
        controller_command.env_remove("HEARTH_PANEL_ANCHOR");
    }
    let controller = window_host::Process::spawn(
        controller_command
            .args(["--no-auto-compile", "-L"])
            .arg(&modules)
            .arg(modules.join("desktop-ui.scm"))
            .arg(&socket)
            .arg(name)
            .arg(bin)
            .env("HEARTH_PANEL_CONTROL", &control)
            .stdin(Stdio::null()),
        Duration::from_secs(18),
        "Cannot start panel controller",
    )?;
    window_host::supervise(vec![renderer, controller], &shutdown, "Panel")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bar_panels_with_a_valid_anchor_pop_out() {
        assert_eq!(
            popout_output("audio", Some("DP-1 64 412")).as_deref(),
            Some("DP-1")
        );
        assert_eq!(popout_output("audio", None), None);
        assert_eq!(popout_output("cheatsheet", Some("DP-1 64 412")), None);
        assert_eq!(popout_output("audio", Some("DP-1 64")), None);
        assert_eq!(popout_output("audio", Some("bad/name 64 412")), None);
        assert_eq!(popout_output("audio", Some("DP-1 64 NaN")), None);
    }
}
