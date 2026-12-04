use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

struct WorkerFixture {
    root: PathBuf,
    cache: PathBuf,
}

impl WorkerFixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("hearth-tasks-worker-{}-{id}", std::process::id()));
        let cache = root.join("cache");
        fs::create_dir_all(&cache).expect("fixture cache");
        Self { root, cache }
    }

    fn start(&self) -> (ObserverProcess, Receiver<Value>) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hearth-tasks"))
            .arg("--observe")
            .env("XDG_CACHE_HOME", &self.cache)
            .env("HOME", &self.root)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start task observer");
        let stdout = child.stdout.take().expect("worker stdout");
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(value) = serde_json::from_str(&line) else {
                    break;
                };
                if sender.send(value).is_err() {
                    break;
                }
            }
        });
        (ObserverProcess(child), receiver)
    }

    fn state_path(&self) -> PathBuf {
        self.cache.join("sn-tasks-state.json")
    }

    fn publish(&self, contents: &str) {
        let temporary = self.cache.join("sn-tasks-state.json.tmp");
        fs::write(&temporary, contents).expect("write temporary task snapshot");
        fs::rename(temporary, self.state_path()).expect("publish task snapshot");
    }
}

struct ObserverProcess(Child);

impl Drop for ObserverProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for WorkerFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn fixture_json(generated_at: u64) -> String {
    format!(
        r#"{{"generated_at":{generated_at},"filter":"work","pomodoro":{{"enabled":true,"on-break":false,"clocked-in":true,"percent":50,"time":"10:00","remaining-seconds":600,"total-seconds":1200,"task":"Task","summary":"Task 10:00","keystrokes":1,"keystrokes-target":10}},"prefs":{{"pomodoro-on-clock-in":true,"clock-in-reminders":true}},"counts":{{"total":1,"visible":1}},"tasks":[{{"title":"Task","state":"TODO","project":"Project","projectKey":"project","projectHeading":false,"tags":["work"]}}]}}"#
    )
}

fn next_event(receiver: &Receiver<Value>) -> Value {
    receiver
        .recv_timeout(Duration::from_secs(4))
        .expect("task observer event")
}

#[test]
fn worker_observes_private_state_and_reports_invalid_then_recovered_data() {
    let fixture = WorkerFixture::new();
    let (_child, receiver) = fixture.start();

    let unavailable = next_event(&receiver);
    assert_eq!(unavailable["service"], "tasks");
    assert_eq!(unavailable["status"], "unavailable");

    fixture.publish(&fixture_json(1));
    let available = next_event(&receiver);
    assert_eq!(available["status"], "available");
    assert_eq!(available["state"]["generated_at"].as_f64(), Some(1.0));
    assert_eq!(available["state"]["tasks"][0]["projectKey"], "project");

    fixture.publish("invalid");
    let invalid = next_event(&receiver);
    assert_eq!(invalid["status"], "unavailable");

    fixture.publish(&fixture_json(2));
    let recovered = next_event(&receiver);
    assert_eq!(recovered["status"], "available");
    assert_eq!(recovered["state"]["generated_at"].as_f64(), Some(2.0));
}
