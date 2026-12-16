use std::{
    fs::OpenOptions,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};

use crate::{stage_overlay, wayland::Shutdown, window_host};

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
                | "clipboard"
                | "emoji"
        ),
        "Unknown panel; choose apps, windows, audio, bluetooth, notifications, tray, media, network, display, capture, dashboard, cheatsheet, reminders, session, share, clipboard or emoji"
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
    let mut renderer_command = Command::new(bin.join("hearth"));
    if matches!(name, "apps" | "windows" | "clipboard" | "emoji") {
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
    let controller = window_host::Process::spawn(
        Command::new("guile")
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
