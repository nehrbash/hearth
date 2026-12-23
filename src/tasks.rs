use crate::services::{HEARTBEAT, MAX_LINE, ServiceEnvelope};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const MAX_TASKS: usize = 4096;
const MAX_TAGS_PER_TASK: usize = 128;
const MAX_TEXT: usize = 4096;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct TasksSnapshot {
    pub generated_at: f64,
    pub filter: String,
    pub pomodoro: Pomodoro,
    pub prefs: Preferences,
    pub counts: TaskCounts,
    pub tasks: Vec<TaskItem>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Pomodoro {
    pub enabled: bool,
    #[serde(rename = "on-break")]
    pub on_break: bool,
    #[serde(rename = "clocked-in")]
    pub clocked_in: bool,
    pub percent: f64,
    pub time: String,
    #[serde(rename = "remaining-seconds")]
    pub remaining_seconds: u64,
    #[serde(rename = "total-seconds")]
    pub total_seconds: u64,
    pub task: String,
    pub summary: String,
    pub keystrokes: u64,
    #[serde(rename = "keystrokes-target")]
    pub keystrokes_target: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Preferences {
    #[serde(rename = "pomodoro-on-clock-in")]
    pub pomodoro_on_clock_in: bool,
    #[serde(rename = "clock-in-reminders")]
    pub clock_in_reminders: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct TaskCounts {
    pub total: u32,
    pub visible: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct TaskItem {
    pub title: String,
    pub state: String,
    pub project: String,
    #[serde(rename = "projectKey")]
    pub project_key: String,
    #[serde(rename = "projectHeading", default)]
    pub project_heading: bool,
    pub tags: Vec<String>,
}

impl TasksSnapshot {
    pub fn remaining_seconds_at(&self, now_epoch: f64) -> u64 {
        let pomodoro = &self.pomodoro;
        if !pomodoro.enabled
            || !(pomodoro.clocked_in || pomodoro.on_break)
            || !now_epoch.is_finite()
        {
            return pomodoro.remaining_seconds;
        }
        let elapsed = (now_epoch - self.generated_at).floor().max(0.0);
        if elapsed >= u64::MAX as f64 {
            0
        } else {
            pomodoro.remaining_seconds.saturating_sub(elapsed as u64)
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.generated_at.is_finite() && self.generated_at >= 0.0,
            "Invalid task snapshot timestamp"
        );
        bounded_text(&self.filter, 128, "filter")?;
        ensure!(
            self.pomodoro.percent.is_finite() && (0.0..=100.0).contains(&self.pomodoro.percent),
            "Invalid pomodoro percentage"
        );
        bounded_text(&self.pomodoro.time, 32, "pomodoro time")?;
        bounded_text(&self.pomodoro.task, MAX_TEXT, "pomodoro task")?;
        bounded_text(&self.pomodoro.summary, MAX_TEXT, "pomodoro summary")?;
        ensure!(
            self.counts.visible <= self.counts.total,
            "Visible task count exceeds total"
        );
        ensure!(
            self.tasks.len() <= MAX_TASKS,
            "Task snapshot has too many tasks"
        );
        for task in &self.tasks {
            bounded_text(&task.title, 1024, "task title")?;
            bounded_text(&task.state, 64, "task state")?;
            bounded_text(&task.project, 1024, "project title")?;
            bounded_text(&task.project_key, 1024, "project key")?;
            ensure!(
                task.tags.len() <= MAX_TAGS_PER_TASK,
                "Task has too many tags"
            );
            for tag in &task.tags {
                bounded_text(tag, 256, "task tag")?;
            }
        }
        Ok(())
    }
}

fn bounded_text(value: &str, max_bytes: usize, field: &str) -> Result<()> {
    ensure!(
        value.len() <= max_bytes,
        "Task snapshot {field} is too long"
    );
    Ok(())
}

pub fn state_file_from_env() -> Result<PathBuf> {
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty() && Path::new(value).is_absolute())
    {
        return Ok(PathBuf::from(cache).join("sn-tasks-state.json"));
    }
    let home = std::env::var_os("HOME").context("HOME is missing")?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("sn-tasks-state.json"))
}

pub fn read_snapshot(path: &Path) -> Result<(Vec<u8>, TasksSnapshot)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("Open task state file {}", path.display()))?;
    let metadata = file.metadata().context("Read task state metadata")?;
    ensure!(metadata.is_file(), "Task state path is not a regular file");
    ensure!(
        metadata.len() <= MAX_LINE as u64,
        "Task state file exceeds 1 MiB"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take((MAX_LINE + 1) as u64)
        .read_to_end(&mut bytes)
        .context("Read task state file")?;
    ensure!(bytes.len() <= MAX_LINE, "Task state file exceeds 1 MiB");
    let snapshot: TasksSnapshot =
        serde_json::from_slice(&bytes).context("Parse task state JSON")?;
    snapshot.validate()?;
    Ok((bytes, snapshot))
}

pub struct TasksFileObserver {
    path: PathBuf,
    last_bytes: Option<Vec<u8>>,
    last_failure: Option<String>,
    last_emit: Option<Instant>,
}

impl TasksFileObserver {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            last_bytes: None,
            last_failure: None,
            last_emit: None,
        }
    }

    pub fn poll(&mut self) -> Option<ServiceEnvelope<TasksSnapshot>> {
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        self.poll_at(Instant::now(), epoch)
    }

    pub fn poll_at(
        &mut self,
        monotonic_now: Instant,
        epoch_now: f64,
    ) -> Option<ServiceEnvelope<TasksSnapshot>> {
        let (snapshot, changed) = match read_snapshot(&self.path) {
            Ok((bytes, snapshot)) => {
                let changed = self.last_bytes.as_deref() != Some(bytes.as_slice())
                    || self.last_failure.is_some();
                self.last_bytes = Some(bytes);
                self.last_failure = None;
                (snapshot, changed)
            }
            Err(error) => {
                let failure = bounded_error(format!("{error:#}"));
                let changed =
                    self.last_failure.as_ref() != Some(&failure) || self.last_bytes.is_some();
                self.last_bytes = None;
                self.last_failure = Some(failure.clone());
                let envelope =
                    ServiceEnvelope::observed_service("tasks", Err(anyhow::anyhow!(failure)));
                if changed || heartbeat_due(self.last_emit, monotonic_now) {
                    self.last_emit = Some(monotonic_now);
                    return Some(stamp(envelope, epoch_now));
                }
                return None;
            }
        };
        if changed || heartbeat_due(self.last_emit, monotonic_now) {
            self.last_emit = Some(monotonic_now);
            Some(stamp(
                ServiceEnvelope::observed_service("tasks", Ok(snapshot)),
                epoch_now,
            ))
        } else {
            None
        }
    }
}

fn stamp<T>(mut envelope: ServiceEnvelope<T>, epoch_now: f64) -> ServiceEnvelope<T> {
    if epoch_now.is_finite() && epoch_now >= 0.0 {
        envelope.observed_at_ms = (epoch_now * 1000.0).min(u64::MAX as f64) as u64;
    }
    envelope
}

fn heartbeat_due(last_emit: Option<Instant>, now: Instant) -> bool {
    last_emit.is_none_or(|last| now.saturating_duration_since(last) >= HEARTBEAT)
}

fn bounded_error(message: String) -> String {
    if message.len() <= 512 {
        return message;
    }
    let mut end = 509;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &message[..end])
}
