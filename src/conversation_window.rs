use std::{
    fs::File,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};

use crate::{config::Config, wayland::Shutdown, window_host};

fn identity(value: &str, name: &str, limit: usize) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= limit
            && !value.contains('\0')
            && !value.chars().any(char::is_control),
        "Invalid {name}"
    );
    Ok(())
}

pub fn run(participant: &str, origin: &str, session: Option<&str>, config: &Config) -> Result<()> {
    identity(participant, "participant", 128)?;
    identity(origin, "origin", 128)?;
    if let Some(session) = session {
        identity(session, "session", 256)?;
    }

    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?);
    let hearth_dir = runtime.join("hearth");
    window_host::private_directory(&hearth_dir)?;
    let root = hearth_dir.join("conversations");
    window_host::private_directory(&root)?;
    let directory = window_host::PrivateDirectory::unique_child(&root, "c")?;
    let socket = directory.path().join("ui.sock");
    let control = directory.path().join("ctl.sock");
    ensure!(
        socket.as_os_str().as_bytes().len() < 108,
        "XDG runtime path is too long for a conversation socket"
    );
    let executable = std::env::current_exe()?;
    let modules = window_host::scheme_directory(&executable)?;
    let bin = executable
        .parent()
        .context("Cannot locate Hearth binaries")?;
    let hearth = bin.join("hearth");
    let shutdown = Shutdown::new()?;
    let ready_fd = std::env::var("HEARTH_CONVERSATION_READY_FD")
        .ok()
        .map(|value| value.parse::<i32>())
        .transpose()
        .context("Invalid conversation ready descriptor")?;
    let ready = if let Some(fd) = ready_fd {
        ensure!(fd == 1 || fd >= 3, "Invalid conversation ready descriptor");
        let owned = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
        ensure!(owned >= 3, "Cannot duplicate conversation ready descriptor");
        if fd >= 3 {
            ensure!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
                "Cannot protect inherited conversation ready descriptor"
            );
        }
        Some(unsafe { File::from_raw_fd(owned) })
    } else {
        None
    };

    if let Some(ready) = &ready {
        ensure!(
            unsafe { libc::fcntl(ready.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
            "Cannot protect conversation ready descriptor"
        );
    }
    let renderer = window_host::Process::spawn(
        Command::new(&hearth)
            .args([
                "--stage",
                "--window",
                &format!("Hearth — {participant}"),
                "--window-retain",
                "--size",
                "920x900",
                "--min-size",
                "560x420",
                "--channel",
                "conversation",
                "--ui-socket",
            ])
            .arg(&socket)
            .arg("--stage-control")
            .arg(&control)
            .args(config.renderer_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null()),
        Duration::from_secs(3),
        "Cannot start conversation renderer",
    )?;

    if let Some(ready) = &ready {
        ensure!(
            unsafe { libc::fcntl(ready.as_raw_fd(), libc::F_SETFD, 0) } == 0,
            "Cannot pass conversation ready descriptor"
        );
    }
    let mut controller_command = window_host::guile_command(&modules, config)?;
    controller_command.env_remove("HEARTH_CONVERSATION_READY_FD");
    if let Some(ready) = &ready {
        controller_command.env(
            "HEARTH_CONVERSATION_READY_FD",
            ready.as_raw_fd().to_string(),
        );
    }
    let controller = window_host::Process::spawn(
        controller_command
            .arg(modules.join("conversation-host.scm"))
            .arg(&socket)
            .arg(participant)
            .arg(origin)
            .arg(session.unwrap_or(""))
            .arg(&hearth)
            .env("HEARTH_CONVERSATION_CONTROL", &control)
            .stdin(Stdio::null())
            .stdout(Stdio::null()),
        Duration::from_secs(3),
        "Cannot start conversation controller",
    )?;
    drop(ready);
    window_host::supervise(vec![renderer, controller], &shutdown, "Conversation window")
}

#[cfg(test)]
mod tests {
    use super::identity;

    #[test]
    fn identity_is_bounded_text_without_controls() {
        assert!(identity("codex:thread", "participant", 128).is_ok());
        assert!(identity("", "participant", 128).is_err());
        assert!(identity("bad\nname", "participant", 128).is_err());
        assert!(identity(&"x".repeat(129), "participant", 128).is_err());
    }
}
