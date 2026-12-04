use anyhow::{Context, Result, bail};
use hearth::tasks::{TasksFileObserver, state_file_from_env};
use std::{
    io::{self, Write},
    thread,
    time::Duration,
};

fn main() {
    if let Err(error) = run() {
        eprintln!("hearth-tasks: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut observe = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--observe" => observe = true,
            "--help" => {
                println!("Usage: hearth-tasks --observe");
                return Ok(());
            }
            _ => bail!("Usage: hearth-tasks --observe"),
        }
    }
    if !observe {
        bail!("Usage: hearth-tasks --observe");
    }
    let path = state_file_from_env()?;
    let mut source = TasksFileObserver::new(path);
    let stdout = io::stdout();
    let mut output = stdout.lock();
    loop {
        if let Some(envelope) = source.poll() {
            output
                .write_all(&envelope.json_line().context("Encode task observation")?)
                .context("Write task observation")?;
            output.flush().context("Flush task observation")?;
        }
        thread::sleep(Duration::from_secs(1));
    }
}
