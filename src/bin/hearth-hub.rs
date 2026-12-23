//! The session hub: runs each shared service worker once and relays it to
//! every client over `$XDG_RUNTIME_DIR/hearth/hub.sock`. See docs/hub.md.

use anyhow::{Context, Result, bail};
use hearth::{
    hub::{Hub, HubOptions},
    wayland::parse_stall_timeout,
};
use std::{os::unix::net::UnixStream, path::PathBuf};

fn parse() -> Result<HubOptions> {
    let mut options = HubOptions::default();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().context("Flag needs a value");
        match arg.to_str() {
            Some("--config") => options.config = Some(PathBuf::from(value()?)),
            Some("--socket") => options.socket = Some(PathBuf::from(value()?)),
            Some("--stall-timeout") => {
                let value = value()?;
                let value = value
                    .to_str()
                    .context("--stall-timeout is not valid UTF-8")?;
                options.stall_timeout =
                    Some(parse_stall_timeout(value)?.context("--stall-timeout cannot be off")?);
            }
            _ => bail!("usage: hearth-hub [--config DIR] [--socket PATH] [--stall-timeout TIME]"),
        }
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
