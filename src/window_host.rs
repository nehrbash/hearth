use std::{
    ffi::OsString,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};

use crate::wayland::Shutdown;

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
        "Directory must be private and owned by this user"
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

/// Guile load directories, highest priority first: the config's own modules,
/// then Hearth's.
fn guile_load_dirs(modules: &Path, config: Option<&Path>) -> Vec<PathBuf> {
    config
        .map(|config| config.join("scheme"))
        .filter(|dir| dir.is_dir())
        .into_iter()
        .chain([modules.to_path_buf()])
        .collect()
}

/// `GUILE_LOAD_COMPILED_PATH` with the config's `ccache` ahead of `existing`.
fn guile_compiled_path(config: Option<&Path>, existing: Option<OsString>) -> Option<OsString> {
    let ccache = config
        .map(|config| config.join("ccache"))
        .filter(|dir| dir.is_dir())?;
    let mut paths = vec![ccache];
    paths.extend(existing.iter().flat_map(std::env::split_paths));
    std::env::join_paths(paths).ok()
}

/// A `guile` command with Hearth's modules and, when a config directory is
/// given, its `scheme/` and `ccache/` ahead of them.
pub(crate) fn guile_command(modules: &Path, config: Option<&Path>) -> Command {
    let mut command = Command::new("guile");
    command.arg("--no-auto-compile");
    for dir in guile_load_dirs(modules, config) {
        command.arg("-L").arg(dir);
    }
    if let Some(compiled) = guile_compiled_path(
        config,
        std::env::var_os("GUILE_LOAD_COMPILED_PATH").filter(|value| !value.is_empty()),
    ) {
        command.env("GUILE_LOAD_COMPILED_PATH", compiled);
    }
    command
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
    fn config_directories_come_first_and_only_when_present() {
        let root = std::env::temp_dir().join(format!("hearth-wh-{}", std::process::id()));
        fs::create_dir_all(root.join("scheme")).unwrap();
        let modules = Path::new("/hearth/scheme");
        assert_eq!(
            guile_load_dirs(modules, Some(&root)),
            [root.join("scheme"), modules.to_path_buf()]
        );
        assert_eq!(guile_load_dirs(modules, None), [modules.to_path_buf()]);
        assert_eq!(guile_compiled_path(Some(&root), None), None);
        fs::create_dir_all(root.join("ccache")).unwrap();
        let joined = guile_compiled_path(Some(&root), Some("/a:/b".into())).unwrap();
        let paths: Vec<_> = std::env::split_paths(&joined).collect();
        assert_eq!(
            paths,
            [
                root.join("ccache"),
                PathBuf::from("/a"),
                PathBuf::from("/b")
            ]
        );
        assert_eq!(guile_compiled_path(None, Some("/a".into())), None);
        fs::remove_dir_all(&root).unwrap();
    }
}
