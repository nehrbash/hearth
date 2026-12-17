//! The session hub: runs each shared service worker once and relays it to
//! every client over `$XDG_RUNTIME_DIR/hearth/hub.sock`. See docs/hub.md.

use anyhow::{Context, Result, bail};
use hearth::hub::{Hub, HubOptions};
use std::{os::unix::net::UnixStream, path::PathBuf};

fn parse() -> Result<HubOptions> {
    let mut options = HubOptions::default();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let slot = match arg.to_str() {
            Some("--config") => &mut options.config,
            Some("--socket") => &mut options.socket,
            _ => bail!("usage: hearth-hub [--config DIR] [--socket PATH]"),
        };
        *slot = Some(PathBuf::from(args.next().context("Flag needs a value")?));
    }
    Ok(options)
}

fn main() -> Result<()> {
    let options = parse()?;
    let (read, write) = UnixStream::pair()?;
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::low_level::pipe::register(signal, write.try_clone()?)?;
    }
    Hub::start(&options)?.run(&read)
}
