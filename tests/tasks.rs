use std::{
    fs,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    time::{Duration, Instant},
};

use hearth::{
    services::Status,
    tasks::{TasksFileObserver, TasksSnapshot, read_snapshot},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("hearth-tasks-{}-{id}", std::process::id()));
        fs::create_dir(&path).expect("fixture directory");
        Self(path)
    }

    fn state(&self) -> PathBuf {
        self.0.join("sn-tasks-state.json")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn snapshot(generated_at: f64) -> String {
    format!(
        r#"{{
          "generated_at":{generated_at},"filter":"work",
          "pomodoro":{{"enabled":true,"on-break":false,"clocked-in":true,"percent":50.0,"time":"10:00","remaining-seconds":600,"total-seconds":1200,"task":"Write code","summary":"Write code 10:00","keystrokes":12,"keystrokes-target":100}},
          "prefs":{{"pomodoro-on-clock-in":true,"clock-in-reminders":false}},
          "counts":{{"total":2,"visible":2}},
          "tasks":[{{"title":"Build UI","state":"TODO","project":"Hearth","projectKey":"hearth","projectHeading":false,"tags":["work","native"]}}]
        }}"#
    )
}

#[test]
fn parses_emacs_snapshot_and_preserves_dashboard_fields() {
    let fixture = Fixture::new();
    fs::write(fixture.state(), snapshot(1.0)).expect("write snapshot");
    let (_, parsed) = read_snapshot(&fixture.state()).expect("parse old snapshot");

    assert_eq!(parsed.filter, "work");
    assert!(parsed.prefs.pomodoro_on_clock_in);
    assert!(!parsed.prefs.clock_in_reminders);
    assert_eq!(parsed.counts.visible, 2);
    assert_eq!(parsed.tasks[0].project_key, "hearth");
    assert_eq!(parsed.tasks[0].tags.len(), 2);
    assert_eq!(parsed.tasks[0].tags[0], "work");
    assert_eq!(parsed.tasks[0].tags[1], "native");
    assert_eq!(parsed.pomodoro.summary, "Write code 10:00");
    assert_eq!(parsed.remaining_seconds_at(7.9), 594);
}

#[test]
fn countdown_runs_during_work_and_break_then_clamps_without_phase_changes() {
    let mut parsed: TasksSnapshot = serde_json::from_str(&snapshot(10.0)).expect("fixture JSON");
    assert_eq!(parsed.remaining_seconds_at(9.0), 600);
    assert_eq!(parsed.remaining_seconds_at(10.9), 600);
    assert_eq!(parsed.remaining_seconds_at(11.0), 599);

    parsed.pomodoro.clocked_in = false;
    parsed.pomodoro.on_break = true;
    assert_eq!(parsed.remaining_seconds_at(20.0), 590);
    parsed.pomodoro.remaining_seconds = 3;
    assert_eq!(parsed.remaining_seconds_at(20.0), 0);
    assert!(parsed.pomodoro.on_break);

    parsed.pomodoro.enabled = false;
    parsed.pomodoro.remaining_seconds = 600;
    assert_eq!(parsed.remaining_seconds_at(100.0), 600);
}

#[test]
fn observer_emits_unavailable_changes_and_keeps_old_snapshots_available() {
    let fixture = Fixture::new();
    let mut observer = TasksFileObserver::new(fixture.state());
    let start = Instant::now();
    let missing = observer
        .poll_at(start, 1_700_000_000.0)
        .expect("missing state event");
    assert_eq!(missing.status, Status::Unavailable);

    fs::write(fixture.state(), snapshot(1.0)).expect("write old snapshot");
    let available = observer
        .poll_at(start + Duration::from_secs(1), 1_700_000_001.0)
        .expect("state event");
    assert_eq!(available.status, Status::Available);
    assert_eq!(available.observed_at_ms, 1_700_000_001_000);
    assert_eq!(available.state.expect("snapshot").generated_at, 1.0);

    fs::write(fixture.state(), "not json").expect("corrupt state");
    let invalid = observer
        .poll_at(start + Duration::from_secs(2), 1_700_000_002.0)
        .expect("invalid state event");
    assert_eq!(invalid.status, Status::Unavailable);
    assert!(
        observer
            .poll_at(start + Duration::from_secs(3), 1_700_000_003.0)
            .is_none()
    );
    assert!(
        observer
            .poll_at(start + Duration::from_secs(6), 1_700_000_006.0)
            .is_none()
    );
    assert!(
        observer
            .poll_at(start + Duration::from_secs(7), 1_700_000_007.0)
            .is_some()
    );
}

#[test]
fn non_regular_paths_and_oversized_files_are_rejected() {
    let fixture = Fixture::new();
    let fifo = fixture.0.join("fifo");
    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("fifo path");
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let started = Instant::now();
    assert!(read_snapshot(&fifo).is_err());
    assert!(started.elapsed() < Duration::from_secs(1));

    let oversized = fixture.0.join("oversized.json");
    fs::write(&oversized, vec![b' '; 1024 * 1024 + 1]).expect("write oversized state");
    assert!(
        read_snapshot(&oversized)
            .expect_err("oversized state")
            .to_string()
            .contains("exceeds 1 MiB")
    );
}
