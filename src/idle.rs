//! Idle policy for `hearth-idle`: argument parsing and single-instance command
//! running. The Wayland and logind plumbing lives in the binary.

use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    process::{Child, Command},
};

pub const USAGE: &str = "hearth-idle [--timeout SECONDS COMMAND [--resume COMMAND]]... [--before-sleep COMMAND] [--lock COMMAND] [--inhibit-when-audio] [--inhibit-when-charging] [--inhibit-file PATH]\nCommands run with sh -c. A command still running from its last trigger is not started again.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stage {
    pub seconds: u32,
    pub idle: String,
    pub resume: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    pub stages: Vec<Stage>,
    pub before_sleep: Option<String>,
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Policy> {
    let mut policy = Policy::default();
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--timeout" => {
                let seconds: u32 = args
                    .next()
                    .context("--timeout requires SECONDS")?
                    .parse()
                    .context("--timeout SECONDS must be a whole number")?;
                ensure!(
                    (1..=86_400).contains(&seconds),
                    "--timeout SECONDS must be between 1 and 86400"
                );
                let idle = command(args.next(), "--timeout")?;
                let resume = if args.peek().map(String::as_str) == Some("--resume") {
                    args.next();
                    Some(command(args.next(), "--resume")?)
                } else {
                    None
                };
                policy.stages.push(Stage {
                    seconds,
                    idle,
                    resume,
                });
            }
            "--before-sleep" => {
                ensure!(
                    policy.before_sleep.is_none(),
                    "--before-sleep may be given once"
                );
                policy.before_sleep = Some(command(args.next(), "--before-sleep")?);
            }
            "--resume" => bail!("--resume must follow a --timeout command"),
            other => bail!("Unknown argument {other}\n{USAGE}"),
        }
    }
    ensure!(
        !policy.stages.is_empty() || policy.before_sleep.is_some(),
        "Nothing to do\n{USAGE}"
    );
    Ok(policy)
}

fn command(value: Option<String>, flag: &str) -> Result<String> {
    let value = value.with_context(|| format!("{flag} requires a COMMAND"))?;
    ensure!(!value.trim().is_empty(), "{flag} COMMAND is empty");
    Ok(value)
}

/// Starts shell commands, refusing one whose previous run has not exited so a
/// long-lived locker is never stacked.
#[derive(Default)]
pub struct Runner {
    running: HashMap<String, Child>,
}

impl Runner {
    pub fn run(&mut self, command: &str) -> Result<bool> {
        self.reap();
        if self.running.contains_key(command) {
            return Ok(false);
        }
        let child = Command::new("sh")
            .arg("-c")
            .arg(command)
            .spawn()
            .with_context(|| format!("Could not start {command}"))?;
        self.running.insert(command.to_owned(), child);
        Ok(true)
    }

    pub fn reap(&mut self) {
        self.running
            .retain(|_, child| matches!(child.try_wait(), Ok(None)));
    }

    pub fn is_running(&mut self, command: &str) -> bool {
        self.reap();
        self.running.contains_key(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_stages_resume_and_before_sleep() {
        let policy = parse(args(&[
            "--timeout",
            "300",
            "hearth-lock",
            "--timeout",
            "600",
            "dpms off",
            "--resume",
            "dpms on",
            "--before-sleep",
            "hearth-lock",
        ]))
        .ok();
        assert_eq!(
            policy,
            Some(Policy {
                stages: vec![
                    Stage {
                        seconds: 300,
                        idle: "hearth-lock".into(),
                        resume: None
                    },
                    Stage {
                        seconds: 600,
                        idle: "dpms off".into(),
                        resume: Some("dpms on".into())
                    },
                ],
                before_sleep: Some("hearth-lock".into()),
            })
        );
    }

    #[test]
    fn rejects_bad_arguments() {
        for bad in [
            &[][..],
            &["--timeout", "0", "x"],
            &["--timeout", "abc", "x"],
            &["--timeout", "5"],
            &["--timeout", "5", " "],
            &["--resume", "x"],
            &["--before-sleep", "a", "--before-sleep", "b"],
            &["--bogus"],
        ] {
            assert!(parse(args(bad)).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn runner_does_not_stack_a_running_command() {
        let mut runner = Runner::default();
        assert!(runner.run("sleep 5").unwrap_or(false));
        assert!(!runner.run("sleep 5").unwrap_or(true));
        assert!(runner.is_running("sleep 5"));
        assert!(runner.run("true").unwrap_or(false));
        for child in runner.running.values_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(!runner.is_running("sleep 5"));
    }
}
