//! `hearth-outputs`: keeps a set of commands running on every connected output.
//!
//! Connector names change across reboots and cable moves, so a session cannot
//! name its outputs ahead of time. Each command runs once per output, is
//! restarted when it ends and stops when its output goes away.

use std::{
    collections::BTreeMap,
    io,
    os::fd::AsRawFd,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use smithay_client_toolkit::{
    delegate_output, delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
};
use wayland_client::{
    Connection, QueueHandle, backend::WaylandError, globals::registry_queue_init,
    protocol::wl_output,
};

use crate::{wayland::Shutdown, window_host::Process};

pub const USAGE: &str = "hearth-outputs SPEC.json [--only OUTPUT]...\nRuns SPEC's commands on every connected output, or only on the named ones. SPEC is {\"commands\": [{\"name\": NAME, \"argv\": [PROGRAM, ARG...], \"delay_ms\": N}]}; {output} in an argument is the output's name.";

const OUTPUT: &str = "{output}";
/// `hearth run` gives its own children three seconds each.
const GRACE: Duration = Duration::from_secs(8);
const LONGEST_WAIT: Duration = Duration::from_secs(30);
/// A command that ran this long starts over with the shortest wait.
const SETTLED: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    name: String,
    argv: Vec<String>,
    /// Starts this much after the output appears, to stack above another command's surface.
    #[serde(default)]
    delay_ms: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    commands: Vec<Entry>,
}

impl Spec {
    pub fn parse(text: &str) -> Result<Self> {
        let spec: Self = serde_json::from_str(text).context("Invalid outputs file")?;
        for entry in &spec.commands {
            ensure!(!entry.argv.is_empty(), "{} has no program", entry.name);
            ensure!(
                entry.argv.iter().any(|argument| argument.contains(OUTPUT)),
                "{} does not name its output",
                entry.name
            );
        }
        Ok(spec)
    }
}

impl Entry {
    fn argv(&self, output: &str) -> Vec<String> {
        self.argv
            .iter()
            .map(|argument| argument.replace(OUTPUT, output))
            .collect()
    }
}

/// The wait before the next start after `failures` earlier short runs.
fn backoff(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.min(5)).min(LONGEST_WAIT)
}

enum Phase {
    Waiting(Instant),
    Running(Process, Instant),
}

struct Job {
    entry: Entry,
    output: String,
    failures: u32,
    phase: Phase,
}

impl Job {
    fn new(entry: &Entry, output: &str, now: Instant) -> Self {
        Self {
            entry: entry.clone(),
            output: output.to_owned(),
            failures: 0,
            phase: Phase::Waiting(now + Duration::from_millis(entry.delay_ms)),
        }
    }

    fn retry(&mut self, now: Instant) {
        self.phase = Phase::Waiting(now + backoff(self.failures));
        self.failures = self.failures.saturating_add(1);
    }

    fn step(&mut self, now: Instant) {
        match &mut self.phase {
            Phase::Waiting(at) if *at <= now => match self.spawn() {
                Ok(process) => self.phase = Phase::Running(process, now),
                Err(error) => {
                    eprintln!(
                        "hearth-outputs: {} on {}: {error:#}",
                        self.entry.name, self.output
                    );
                    self.retry(now);
                }
            },
            Phase::Waiting(_) => {}
            Phase::Running(process, started) => {
                let status = match process.finished() {
                    Ok(None) => return,
                    Ok(Some(status)) => status.to_string(),
                    Err(error) => error.to_string(),
                };
                eprintln!(
                    "hearth-outputs: {} on {} ended: {status}",
                    self.entry.name, self.output
                );
                if now.duration_since(*started) >= SETTLED {
                    self.failures = 0;
                }
                self.retry(now);
            }
        }
    }

    fn spawn(&self) -> Result<Process> {
        let argv = self.entry.argv(&self.output);
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]).stdin(Stdio::null());
        Process::spawn(&mut command, GRACE, "Cannot start")
    }
}

/// Ends all of `jobs` at once instead of one grace period after another.
fn stop(jobs: Vec<Job>) {
    for job in &jobs {
        if let Phase::Running(process, _) = &job.phase {
            process.terminate();
        }
    }
}

struct Outputs {
    registry: RegistryState,
    outputs: OutputState,
}

impl Outputs {
    fn names(&self) -> Vec<String> {
        self.outputs
            .outputs()
            .filter_map(|output| self.outputs.info(&output)?.name)
            .collect()
    }
}

impl OutputHandler for Outputs {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ProvidesRegistryState for Outputs {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_output!(Outputs);
delegate_registry!(Outputs);

/// Starts the jobs of new outputs and stops those of outputs that left.
fn reconcile(jobs: &mut BTreeMap<String, Vec<Job>>, spec: &Spec, names: &[String], now: Instant) {
    let gone: Vec<String> = jobs
        .keys()
        .filter(|name| !names.contains(name))
        .cloned()
        .collect();
    stop(
        gone.iter()
            .filter_map(|name| jobs.remove(name))
            .flatten()
            .collect(),
    );
    for name in names {
        jobs.entry(name.clone()).or_insert_with(|| {
            spec.commands
                .iter()
                .map(|entry| Job::new(entry, name, now))
                .collect()
        });
    }
}

pub fn run(args: impl IntoIterator<Item = String>) -> Result<()> {
    let mut args = args.into_iter();
    let path = args.next().context(USAGE)?;
    if path == "--help" {
        println!("Usage: {USAGE}");
        return Ok(());
    }
    let mut only = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--only" => only.push(args.next().context("--only requires an output")?),
            other => bail!("Unknown argument: {other}\n{USAGE}"),
        }
    }
    let text = std::fs::read_to_string(Path::new(&path)).with_context(|| format!("Read {path}"))?;
    supervise(&Spec::parse(&text)?, &only)
}

fn supervise(spec: &Spec, only: &[String]) -> Result<()> {
    let shutdown = Shutdown::new()?;
    let conn = Connection::connect_to_env().context("Cannot connect to Wayland")?;
    let (globals, mut events) = registry_queue_init(&conn)?;
    let qh = events.handle();
    let mut state = Outputs {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
    };
    events.roundtrip(&mut state)?;
    events.roundtrip(&mut state)?;
    let mut jobs = BTreeMap::new();
    loop {
        events.dispatch_pending(&mut state)?;
        let now = Instant::now();
        let mut names = state.names();
        names.retain(|name| only.is_empty() || only.contains(name));
        reconcile(&mut jobs, spec, &names, now);
        for job in jobs.values_mut().flatten() {
            job.step(now);
        }
        let Some(guard) = events.prepare_read() else {
            continue;
        };
        events.flush()?;
        let readable = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = vec![
            readable(guard.connection_fd().as_raw_fd()),
            readable(shutdown.read_fd()),
        ];
        let mut deadline = None::<Instant>;
        for job in jobs.values().flatten() {
            match &job.phase {
                Phase::Waiting(at) => deadline = Some(deadline.map_or(*at, |old| old.min(*at))),
                Phase::Running(process, _) => fds.push(readable(process.exit_fd())),
            }
        }
        let timeout = deadline.map_or(-1, |at| {
            at.saturating_duration_since(Instant::now()).as_millis() as i32 + 1
        });
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if fds[1].revents != 0 {
            break;
        }
        if fds[0].revents != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => {
                    stop(jobs.into_values().flatten().collect());
                    return Err(error.into());
                }
            }
        }
    }
    stop(jobs.into_values().flatten().collect());
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn spec(argv: &str) -> Result<Spec> {
        Spec::parse(&format!(
            r#"{{"commands":[{{"name":"bar","argv":{argv},"delay_ms":5}}]}}"#
        ))
    }

    #[test]
    fn commands_are_told_their_output() {
        let spec = spec(r#"["hearth","bar","--monitor","{output}","ui-{output}.sock"]"#).unwrap();
        assert_eq!(
            spec.commands[0].argv("DP-3"),
            ["hearth", "bar", "--monitor", "DP-3", "ui-DP-3.sock"]
        );
        assert!(self::spec(r#"["hearth"]"#).is_err());
        assert!(self::spec("[]").is_err());
        assert!(Spec::parse(r#"{"commands":[],"extra":1}"#).is_err());
    }

    #[test]
    fn restarts_back_off_and_settle() {
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(40), LONGEST_WAIT);
    }

    #[test]
    fn jobs_follow_the_outputs() {
        let spec = spec(r#"["sleep","60","{output}"]"#).unwrap();
        let (mut jobs, now) = (BTreeMap::new(), Instant::now());
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        reconcile(&mut jobs, &spec, &names(&["DP-1", "DP-2"]), now);
        assert_eq!(jobs.keys().collect::<Vec<_>>(), ["DP-1", "DP-2"]);
        reconcile(&mut jobs, &spec, &names(&["DP-2", "DP-5"]), now);
        assert_eq!(jobs.keys().collect::<Vec<_>>(), ["DP-2", "DP-5"]);
    }

    #[test]
    fn a_command_that_ends_is_started_again() {
        let spec = spec(r#"["sh","-c","exit 3","{output}"]"#).unwrap();
        let now = Instant::now();
        let mut job = Job::new(&spec.commands[0], "DP-1", now);
        job.step(now);
        assert!(matches!(job.phase, Phase::Waiting(_)), "the delay holds");
        let started = now + Duration::from_millis(5);
        job.step(started);
        let Phase::Running(process, _) = &mut job.phase else {
            panic!("not started")
        };
        process.wait_exit();
        job.step(started);
        assert!(matches!(job.phase, Phase::Waiting(at) if at == started + backoff(0)));
        assert_eq!(job.failures, 1);
    }
}
