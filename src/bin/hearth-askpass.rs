//! `SUDO_ASKPASS`: shows the password prompt and writes the answer to stdout.
//! Any failure exits non-zero with no output, which sudo reads as a cancel.

use std::{
    fs::File,
    io::Write,
    mem::ManuallyDrop,
    os::fd::FromRawFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use hearth::{
    pam,
    polkit::{self, Host, HostDialog},
};
use zeroize::Zeroizing;

const TIMEOUT: Duration = Duration::from_secs(300);

fn run() -> Result<bool> {
    pam::harden()?;
    let prompt = std::env::args_os().nth(1).map_or_else(
        || "Password:".into(),
        |arg| arg.to_string_lossy().into_owned(),
    );
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGHUP,
    ] {
        signal_hook::flag::register(signal, stop.clone())?;
    }
    let host = Host::resolve(None, None)?;
    // One prompt at a time: a second asker is refused rather than queued.
    let _lock = polkit::try_lock(&polkit::lock_path()?)?.context("Another prompt is open")?;
    let answer = {
        let mut dialog = HostDialog::open(&host)?;
        polkit::ask(
            &mut dialog,
            &prompt,
            &|| stop.load(Ordering::SeqCst),
            Instant::now() + TIMEOUT,
        )?
    };
    let Some(secret) = answer else {
        return Ok(false);
    };
    let mut line = Zeroizing::new(Vec::with_capacity(secret.len() + 1));
    line.extend_from_slice(secret.as_bytes());
    line.push(b'\n');
    // std's stdout buffers, which would keep an unwiped copy.
    // SAFETY: descriptor 1 stays open; ManuallyDrop never closes it.
    let mut out = ManuallyDrop::new(unsafe { File::from_raw_fd(libc::STDOUT_FILENO) });
    out.write_all(&line)?;
    Ok(true)
}

fn main() {
    match run() {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(error) => {
            eprintln!("hearth-askpass: {error:#}");
            std::process::exit(1);
        }
    }
}
