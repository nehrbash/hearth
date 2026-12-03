use std::{
    fs::{self, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};

use crate::{stage_overlay, wayland::Shutdown};

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_some() {
            return;
        }
        unsafe {
            libc::kill(self.0.id() as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(18);
        while Instant::now() < deadline {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn private_directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => fs::set_permissions(path, fs::Permissions::from_mode(0o700))?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 == 0,
        "Panel directory must be private and owned by this user"
    );
    Ok(())
}

fn scheme_directory(executable: &Path) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("HEARTH_SCHEME_PATH") {
        return Ok(PathBuf::from(path));
    }
    let installed = executable
        .parent()
        .and_then(Path::parent)
        .context("Cannot locate Hearth installation")?
        .join("share/hearth/scheme");
    if installed.is_dir() {
        return Ok(installed);
    }
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("scheme");
    ensure!(source.is_dir(), "Cannot locate Hearth Scheme modules");
    Ok(source)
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
        ),
        "Unknown panel; choose apps, windows, audio, bluetooth, notifications, tray, media, network, display or capture"
    );
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?);
    let directory = runtime.join("hearth");
    private_directory(&directory)?;
    let directory = directory.join("panel");
    private_directory(&directory)?;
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
    let modules = scheme_directory(&executable)?;
    let bin = executable
        .parent()
        .context("Cannot locate Hearth binaries")?;
    let socket = directory.join("ui.sock");
    let shutdown = Shutdown::new()?;
    let mut renderer = Process(
        Command::new(bin.join("hearth"))
            .args([
                "--stage",
                "--stage-visible",
                "--stage-exit-on-hide",
                "--channel",
                "desktop",
                "--ui-socket",
            ])
            .arg(&socket)
            .arg("--stage-control")
            .arg(&control)
            .stdin(Stdio::null())
            .spawn()
            .context("Cannot start panel renderer")?,
    );
    let mut controller = Process(
        Command::new("guile")
            .args(["--no-auto-compile", "-L"])
            .arg(&modules)
            .arg(modules.join("desktop-ui.scm"))
            .arg(&socket)
            .arg(name)
            .arg(bin)
            .env("HEARTH_PANEL_CONTROL", &control)
            .stdin(Stdio::null())
            .spawn()
            .context("Cannot start panel controller")?,
    );
    loop {
        if let Some(status) = renderer.0.try_wait()? {
            ensure!(status.success(), "Panel renderer exited with {status}");
            return Ok(());
        }
        if let Some(status) = controller.0.try_wait()? {
            ensure!(status.success(), "Panel controller exited with {status}");
            return Ok(());
        }
        let mut fd = libc::pollfd {
            fd: shutdown.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut fd, 1, 25) };
        if result > 0 {
            drop(renderer);
            drop(controller);
            return Ok(());
        }
        if result < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Err(std::io::Error::last_os_error().into());
        }
    }
}
