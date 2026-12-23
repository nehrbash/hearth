//! The session's polkit authentication agent.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use hearth::{
    pam,
    polkit::{self, AgentOptions, Helper, Host, HostDialog, Outcome, Request},
};

const USAGE: &str = "hearth-polkit [--config DIR] [--view FILE] [--helper FILE] [--session-id ID] [--timeout-s 5..600]";

fn prompt(
    host: &Host,
    helper: &Helper,
    request: &Request,
    cancelled: &AtomicBool,
    timeout: Duration,
) -> Result<Outcome> {
    let deadline = Instant::now() + timeout;
    let gone = || cancelled.load(Ordering::SeqCst);
    let path = polkit::lock_path()?;
    // An askpass prompt may hold the screen.
    let _lock = loop {
        if gone() {
            return Ok(Outcome::Cancelled);
        }
        if Instant::now() >= deadline {
            return Ok(Outcome::TimedOut);
        }
        if let Some(lock) = polkit::try_lock(&path)? {
            break lock;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut dialog = HostDialog::open(host)?;
    Ok(polkit::converse(
        &mut dialog,
        &mut || helper.start(&request.user, &request.cookie),
        request.view(),
        &gone,
        deadline,
    ))
}

fn run() -> Result<()> {
    pam::harden()?;
    let (mut config, mut view, mut helper, mut session_id) = (None::<PathBuf>, None, None, None);
    let mut timeout = 120u64;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().context(USAGE);
        match arg.as_str() {
            "--config" => config = Some(value()?.into()),
            "--view" => view = Some(PathBuf::from(value()?)),
            "--helper" => helper = Some(Helper::Binary(value()?.into())),
            "--session-id" => session_id = Some(value()?),
            "--timeout-s" => timeout = value()?.parse()?,
            "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => bail!(USAGE),
        }
    }
    ensure!((5..=600).contains(&timeout), "{USAGE}");
    let timeout = Duration::from_secs(timeout);
    let host = Host::resolve(config.as_deref(), view)?;
    let helper = match helper {
        Some(helper) => helper,
        None => Helper::find()?,
    };
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(signal, stop.clone())?;
    }
    let locale = std::env::var("LC_MESSAGES")
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_else(|_| "en_US.UTF-8".into());
    polkit::serve(
        AgentOptions {
            address: None,
            session_id,
            locale,
        },
        Box::new(move |request: &Request, cancelled: &AtomicBool| {
            prompt(&host, &helper, request, cancelled, timeout).unwrap_or_else(|error| {
                eprintln!("hearth-polkit: {error:#}");
                Outcome::Failed
            })
        }),
        &stop,
    )
}

fn main() {
    if let Err(error) = run() {
        eprintln!("hearth-polkit: {error:#}");
        std::process::exit(1);
    }
}
