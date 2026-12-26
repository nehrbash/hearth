use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};

use crate::{config::Config, wayland::Shutdown};

static DIRECTORY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) struct Process {
    child: Child,
    shutdown_grace: Duration,
}

impl Process {
    pub(crate) fn spawn(
        command: &mut Command,
        shutdown_grace: Duration,
        context: &str,
    ) -> Result<Self> {
        Ok(Self {
            child: command.spawn().with_context(|| context.to_owned())?,
            shutdown_grace,
        })
    }

    fn child(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + self.shutdown_grace;
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) struct PrivateDirectory(PathBuf);

impl PrivateDirectory {
    pub(crate) fn unique_child(parent: &Path, prefix: &str) -> Result<Self> {
        private_directory(parent)?;
        for _ in 0..16 {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as u64;
            let sequence = DIRECTORY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(
                "{prefix}-{:x}-{:x}-{:x}",
                std::process::id(),
                stamp & 0x0000_ffff_ffff_ffff,
                sequence & 0xffff
            ));
            match fs::create_dir(&path) {
                Ok(()) => {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
                    return Ok(Self(path));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!("Cannot allocate a unique private directory")
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    // Private from the start: another process may check it as soon as it exists.
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 == 0,
        "{} must be private and owned by this user",
        path.display()
    );
    Ok(())
}

pub(crate) fn scheme_directory(executable: &Path) -> Result<PathBuf> {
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

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn find_program(name: &str, dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|path| path.is_absolute() && is_executable(path))
}

/// `guile` as an absolute path, so a session started with an empty
/// environment (`env -i`) still finds it: `PATH` first, then beside the Hearth
/// binaries, then the Guix profiles.
pub(crate) fn guile_program() -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let profiles = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".guix-home/profile/bin"))
        .into_iter()
        .chain([
            PathBuf::from("/run/current-system/profile/bin"),
            PathBuf::from("/usr/bin"),
        ]);
    find_program(
        "guile",
        std::env::split_paths(&path).chain(beside).chain(profiles),
    )
    .context("Cannot find guile; put it on PATH")
}

/// A `guile` command whose load paths put the config's modules ahead of
/// Hearth's.
pub(crate) fn guile_command(modules: &Path, config: &Config) -> Result<Command> {
    let mut command = Command::new(guile_program()?);
    command.arg("--no-auto-compile");
    command.envs(config.guile_env(modules));
    Ok(command)
}

pub(crate) fn supervise(
    mut children: Vec<Process>,
    shutdown: &Shutdown,
    label: &str,
) -> Result<()> {
    loop {
        for child in &mut children {
            if let Some(status) = child.child().try_wait()? {
                ensure!(status.success(), "{label} process exited with {status}");
                return Ok(());
            }
        }
        let mut fd = libc::pollfd {
            fd: shutdown.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut fd, 1, 25) };
        if result > 0 {
            return Ok(());
        }
        if result < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Err(std::io::Error::last_os_error().into());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_found_by_absolute_path_only() {
        let root = std::env::temp_dir().join(format!("hearth-wh-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let tool = root.join("tool");
        fs::write(&tool, "").unwrap();
        assert_eq!(find_program("tool", [root.clone()]), None);
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(find_program("tool", [root.clone()]), Some(tool));
        assert_eq!(find_program("tool", [PathBuf::from("relative")]), None);
        fs::remove_dir_all(&root).unwrap();
    }
}
