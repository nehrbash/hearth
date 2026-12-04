use serde_json::{Value, json};
use std::{
    fs,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use hearth::{service_stream::ServiceStream, services};

struct Fixture(PathBuf);

impl Fixture {
    fn new(script: impl FnOnce(&Path) -> String) -> Self {
        let path = std::env::temp_dir().join(format!("hss-{}-{}", std::process::id(), nonce()));
        fs::create_dir(&path).expect("fixture directory");
        fs::write(path.join("worker.sh"), script(&path)).expect("fixture script");
        Self(path)
    }

    fn stream(&self) -> ServiceStream {
        ServiceStream::spawn("sh", &[self.0.join("worker.sh").into_os_string()])
            .expect("start stream")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn nonce() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn available(sequence: u64) -> String {
    format!(
        "{{\"version\":1,\"service\":\"fixture\",\"status\":\"available\",\"observed_at_ms\":{sequence},\"state\":{{\"sequence\":{sequence}}},\"error\":null}}"
    )
}

fn wait_for(timeout: Duration, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(predicate(), "condition timed out");
}

fn send_when_ready(stream: &ServiceStream, command: &Value) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if stream.send_command(command).is_ok() {
            return;
        }
        assert!(Instant::now() < deadline, "worker did not become ready");
        thread::sleep(Duration::from_millis(10));
    }
}

fn drain_wake(fd: std::os::fd::BorrowedFd<'_>) {
    let mut bytes = [0; 256];
    loop {
        let count = unsafe { libc::read(fd.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        if count <= 0 {
            break;
        }
    }
}

#[test]
fn coalesces_observations_and_preserves_ordered_results() {
    let fixture = Fixture::new(|_| {
        format!(
            "printf '%s\\n' '{}' '{}'\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *one*) printf '%s\\n' '{{\"type\":\"result\",\"request_id\":\"one\",\"status\":\"applied\",\"error\":null}}' ;;\n    *two*) printf '%s\\n' '{{\"type\":\"result\",\"request_id\":\"two\",\"status\":\"applied\",\"error\":null}}' ;;\n  esac\ndone\n",
            available(1),
            available(2)
        )
    });
    let mut stream = fixture.stream();
    wait_for(Duration::from_secs(2), || {
        let batch = stream.drain();
        batch.observation_changed
            && batch
                .observation
                .is_some_and(|value| value.observed_at_ms == 2)
    });
    assert!(stream.wake_fd().as_raw_fd() >= 0);

    send_when_ready(&stream, &json!({"type":"action","request_id":"one"}));
    send_when_ready(&stream, &json!({"type":"action","request_id":"two"}));
    let mut results = Vec::new();
    wait_for(Duration::from_secs(2), || {
        results.extend(stream.drain().action_results);
        results.len() == 2
    });
    assert_eq!(results[0]["request_id"], "one");
    assert_eq!(results[1]["request_id"], "two");
    let batch = stream.drain();
    assert!(!batch.observation_changed);
    assert!(batch.observation.is_none());
}

#[test]
fn malformed_and_oversized_lines_invalidate_the_observation() {
    for oversized in [false, true] {
        let fixture = Fixture::new(|_| {
            if oversized {
                format!(
                    "printf '%s\\n' '{}'\nprintf '{{\"padding\":\"%1048577s\"}}\\n' x\nexec sleep 30\n",
                    available(1)
                )
            } else {
                format!(
                    "printf '%s\\n' '{}'\nprintf '%s\\n' 'not-json'\nexec sleep 30\n",
                    available(1)
                )
            }
        });
        let mut stream = fixture.stream();
        let mut invalidated = None;
        wait_for(Duration::from_secs(2), || {
            let batch = stream.drain();
            if batch.observation_changed
                && batch.observation.as_ref().is_some_and(|envelope| {
                    matches!(&envelope.status, services::Status::Unavailable)
                })
            {
                invalidated = Some(batch);
                true
            } else {
                false
            }
        });
        let failure = invalidated
            .expect("invalidated observation")
            .failure
            .expect("protocol failure");
        assert!(
            failure.contains(if oversized {
                "exceeds 1 MiB"
            } else {
                "Invalid service worker JSON"
            }),
            "{failure}"
        );
    }
}

#[test]
fn worker_exit_reports_unknown_and_never_replays_a_command() {
    let fixture = Fixture::new(|root| {
        let counter = root.join("count").display().to_string();
        let log = root.join("commands").display().to_string();
        format!(
            "counter='{}'\nlog='{}'\ncount=0\n[ -f \"$counter\" ] && count=$(cat \"$counter\")\ncount=$((count + 1))\nprintf '%s\\n' \"$count\" > \"$counter\"\nprintf '%s\\n' '{}'\nif [ \"$count\" -eq 1 ]; then\n  IFS= read -r line || exit 0\n  printf '%s\\n' \"$line\" >> \"$log\"\n  exit 0\nfi\nwhile IFS= read -r line; do printf '%s\\n' \"$line\" >> \"$log\"; done\n",
            counter,
            log,
            available(1)
        )
    });
    let mut stream = fixture.stream();
    wait_for(Duration::from_secs(2), || {
        stream.drain().observation_changed
    });
    let mut accepted = Vec::new();
    for id in 0..32 {
        let request_id = format!("lost-{id}");
        if stream
            .send_command(&json!({"type":"action","request_id":request_id}))
            .is_ok()
        {
            accepted.push(request_id);
        } else {
            break;
        }
    }
    assert!(!accepted.is_empty());
    let mut unknown = Vec::new();
    wait_for(Duration::from_secs(3), || {
        unknown.extend(stream.drain().action_results);
        unknown.len() >= accepted.len()
    });
    for request_id in &accepted {
        let result = unknown
            .iter()
            .find(|result| result["request_id"] == request_id.as_str())
            .expect("unknown action result");
        assert_eq!(result["status"], "unknown");
    }
    wait_for(Duration::from_secs(3), || {
        fs::read_to_string(fixture.0.join("count"))
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .is_some_and(|count| count >= 2)
    });
    send_when_ready(&stream, &json!({"type":"action","request_id":"probe"}));
    wait_for(Duration::from_secs(2), || {
        fs::read_to_string(fixture.0.join("commands")).is_ok_and(|log| log.contains("probe"))
    });
    let log = fs::read_to_string(fixture.0.join("commands")).expect("command log");
    assert_eq!(log.lines().count(), 2);
}

#[test]
fn command_submission_is_bounded_and_nonblocking() {
    let fixture = Fixture::new(|_| format!("printf '%s\\n' '{}'\nexec sleep 5\n", available(1)));
    let mut stream = fixture.stream();
    wait_for(Duration::from_secs(2), || {
        stream.drain().observation_changed
    });
    let started = Instant::now();
    let mut accepted = 0;
    for id in 0..96 {
        if stream
            .send_command(&json!({"type":"action","request_id":format!("r{id}")}))
            .is_ok()
        {
            accepted += 1;
        }
    }
    assert!((1..=64).contains(&accepted));
    assert!(accepted < 96);
    assert!(started.elapsed() < Duration::from_millis(100));
}

#[test]
fn drop_sends_sigterm_and_reaps_the_worker() {
    let fixture = Fixture::new(|root| {
        let stopped = root.join("stopped").display().to_string();
        format!(
            "trap 'printf stopped > \"{}\"; exit 0' TERM\nprintf '%s\\n' '{}'\nwhile :; do sleep 0.02; done\n",
            stopped,
            available(1)
        )
    });
    let mut stream = fixture.stream();
    wait_for(Duration::from_secs(2), || {
        stream.drain().observation_changed
    });
    drain_wake(stream.wake_fd());
    drop(stream);
    assert!(fixture.0.join("stopped").exists());
}

#[test]
fn flushed_action_result_survives_worker_exit() {
    let fixture = Fixture::new(|_| {
        format!(
            "printf '%s\\n' '{}'\nIFS= read -r line\nprintf '%s\\n' '{{\"type\":\"result\",\"request_id\":\"last\",\"status\":\"applied\"}}'\n",
            available(1)
        )
    });
    let mut stream = fixture.stream();
    send_when_ready(&stream, &json!({"type":"action","request_id":"last"}));
    let mut results = Vec::new();
    wait_for(Duration::from_secs(2), || {
        results.extend(stream.drain().action_results);
        !results.is_empty()
    });
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["status"], "applied");
}

#[test]
fn continuous_observations_do_not_prevent_shutdown() {
    let fixture =
        Fixture::new(|_| format!("while :; do printf '%s\\n' '{}'; done\n", available(1)));
    let mut stream = fixture.stream();
    wait_for(Duration::from_secs(2), || {
        stream.drain().observation_changed
    });
    let started = Instant::now();
    drop(stream);
    assert!(started.elapsed() < Duration::from_secs(2));
}
