use hearth::desktop_utilities::{
    ClipboardHistory, EmojiCatalog, MAX_CLIPBOARD_ENTRIES, MAX_EMOJI_MATCHES, UtilityError,
};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    sync::mpsc::{self, Receiver},
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use serde_json::{Value, json};

// Held for the fixture's lifetime: a fork in a parallel test inherits the fd writing a
// fake executable, and exec of that file then fails with ETXTBSY.
struct Fixture(PathBuf, #[allow(dead_code)] MutexGuard<'static, ()>);

impl Fixture {
    fn new() -> Self {
        static SERIAL: Mutex<()> = Mutex::new(());
        let serial = SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "hearth-desktop-utilities-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create fixture");
        Self(root, serial)
    }

    fn executable(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, format!("#!{}\n{body}\n", shell_path().display()))
            .expect("write fake executable");
        let mut permissions = fs::metadata(&path).expect("fake metadata").permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&path, permissions).expect("make fake executable");
        path
    }
}

fn shell_path() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("test PATH"))
        .map(|directory| directory.join("sh"))
        .find(|path| path.is_file())
        .expect("sh in test PATH")
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct UtilityWorker {
    child: Child,
    input: ChildStdin,
    responses: Receiver<Value>,
}

impl UtilityWorker {
    fn start(cliphist: &Path, wl_copy: &Path, emoji: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hearth-utilities"))
            .arg("--serve")
            .env("HEARTH_CLIPHIST", cliphist)
            .env("HEARTH_WL_COPY", wl_copy)
            .env("HEARTH_EMOJI_FILE", emoji)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start utility worker");
        let input = child.stdin.take().expect("worker stdin");
        let output = child.stdout.take().expect("worker stdout");
        let (sender, responses) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                let Ok(reply) = serde_json::from_str(&line) else {
                    break;
                };
                if sender.send(reply).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            responses,
        }
    }

    fn request(&mut self, request: Value) -> Value {
        self.send(&request);
        self.receive()
    }

    fn send(&mut self, request: &Value) {
        serde_json::to_writer(&mut self.input, &request).expect("encode worker request");
        self.input.write_all(b"\n").expect("write request line");
        self.input.flush().expect("flush worker request");
    }

    fn receive(&self) -> Value {
        self.responses
            .recv_timeout(Duration::from_secs(3))
            .expect("bounded wait for utility result")
    }

    fn terminate(&mut self) {
        assert_eq!(
            unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) },
            0
        );
    }

    fn wait_for_exit(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if self.child.try_wait().expect("poll worker").is_some() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "worker did not stop");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for UtilityWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct ProcessGuard(i32);

impl ProcessGuard {
    fn stop(&mut self) {
        if self.0 > 0 {
            unsafe { libc::kill(self.0, libc::SIGKILL) };
            self.0 = 0;
        }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

#[test]
fn cliphist_actions_use_bounded_argv_and_delete_only_the_requested_id() {
    let fixture = Fixture::new();
    let executable = fixture.executable(
        "cliphist",
        r#"case "$1" in
  list) printf '2\tsecond\n1\t[[ binary data 12 bytes PNG]]\n';;
  decode) test "$2" = 2 || exit 3; printf '2\n3\n';;
  delete) actual=$(cat; printf '.'); test "$actual" = "$(printf '2\n.')" || exit 4;;
  wipe) test "$#" -eq 1;;
  *) exit 5;;
esac"#,
    );
    let history = ClipboardHistory::new(executable);

    let entries = history.list().expect("fake list");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].id, "2");
    assert!(!entries[0].binary);
    assert!(entries[1].binary);
    assert_eq!(history.decode("2").expect("fake decode"), b"2\n3\n");
    history.delete("2").expect("fake delete");
    history.wipe().expect("fake wipe");
    assert_eq!(
        history
            .decode("2; touch /tmp/unwanted")
            .expect_err("invalid ID"),
        UtilityError::InvalidId
    );
}

#[test]
fn cliphist_results_stop_at_the_bounded_entry_count() {
    let fixture = Fixture::new();
    let executable = fixture.executable(
        "cliphist",
        "id=0; while [ \"$id\" -lt 260 ]; do id=$((id + 1)); printf '%s\\titem\\n' \"$id\"; done",
    );
    let entries = ClipboardHistory::new(executable).list().expect("fake list");
    assert_eq!(entries.len(), MAX_CLIPBOARD_ENTRIES);
    assert_eq!(entries.last().map(|entry| entry.id.as_str()), Some("200"));
}

#[test]
fn emoji_search_prioritizes_word_prefixes_and_supports_or_branches() {
    let catalog = EmojiCatalog::parse(
        "🐈 black cat animal feline\n📜 certificate scroll paper\n🐱 cat smiling face\n❤️ red heart love\n",
    )
    .expect("catalog");
    let matches = catalog
        .search(&["cat".into(), "heart red".into()])
        .expect("search");

    assert_eq!(
        matches
            .iter()
            .map(|entry| entry.glyph.as_str())
            .collect::<Vec<_>>(),
        ["🐈", "🐱", "❤️", "📜"]
    );
    assert!(
        catalog
            .search(&["cat heart".into()])
            .expect("AND query")
            .is_empty()
    );
    assert_eq!(catalog.entries().len(), 4);
    assert_eq!(MAX_EMOJI_MATCHES, 40);
}

#[test]
fn emoji_search_returns_only_the_capped_prefix_for_an_empty_query() {
    let rows = (0..60)
        .map(|index| format!("😀 emoji{index} face\n"))
        .collect::<String>();
    let catalog = EmojiCatalog::parse(&rows).expect("catalog");

    assert_eq!(
        catalog.search(&[]).expect("search").len(),
        MAX_EMOJI_MATCHES
    );
    assert_eq!(
        catalog
            .search(&["emoji".repeat(100)])
            .expect_err("oversized query"),
        UtilityError::QueryLimit
    );
}

#[test]
fn oversized_child_output_is_rejected_and_the_child_is_reaped() {
    let fixture = Fixture::new();
    let pid_path = fixture.0.join("output-child-pid");
    let executable = fixture.executable(
        "cliphist",
        &format!(
            "tmp='{}.tmp'; printf '%s\\n' \"$$\" > \"$tmp\"; mv \"$tmp\" '{}'; exec head -c 4194305 /dev/zero",
            pid_path.display(),
            pid_path.display()
        ),
    );
    let history = ClipboardHistory::new(executable);
    let result = history.list();
    let pid = wait_for_pid(&pid_path);
    let _child = ProcessGuard(pid);

    assert_eq!(
        result.expect_err("oversized output"),
        UtilityError::OutputLimit
    );
    assert_process_reaped(pid);
}

#[test]
fn timed_out_fake_child_is_stopped() {
    let fixture = Fixture::new();
    let leader_path = fixture.0.join("timeout-leader-pid");
    let descendant_path = fixture.0.join("timeout-descendant-pid");
    let executable = fixture.executable(
        "cliphist",
        &format!(
            "tmp='{}.tmp'; printf '%s\\n' \"$$\" > \"$tmp\"; mv \"$tmp\" '{}'; sleep 30 >/dev/null 2>&1 & child=$!; tmp='{}.tmp'; printf '%s\\n' \"$child\" > \"$tmp\"; mv \"$tmp\" '{}'; wait \"$child\"",
            leader_path.display(),
            leader_path.display(),
            descendant_path.display(),
            descendant_path.display()
        ),
    );
    let history = ClipboardHistory::new(executable).with_timeout(Duration::from_millis(500));
    let result = history.list();
    let leader = wait_for_pid(&leader_path);
    let descendant = wait_for_pid(&descendant_path);
    let _leader = ProcessGuard(leader);
    let _descendant = ProcessGuard(descendant);

    assert_eq!(result.expect_err("stalled process"), UtilityError::Timeout);
    assert_process_reaped(leader);
    assert_process_stopped(descendant);
}

#[test]
fn json_worker_revalidates_clipboard_ids_and_copies_only_catalog_emojis() {
    let fixture = Fixture::new();
    let clipboard_path = fixture.0.join("clipboard-output");
    let cliphist = fixture.executable(
        "cliphist",
        r#"case "$1" in
  list) printf '2\tprivate preview\n';;
  decode) printf '2\n3\n';;
  delete) actual=$(cat; printf '.'); test "$actual" = "$(printf '2\n.')";;
  wipe) exit 0;;
  *) exit 5;;
esac"#,
    );
    let wl_copy = fixture.executable("wl-copy", &format!("cat > '{}'", clipboard_path.display()));
    let emoji = fixture.0.join("emojis.txt");
    fs::write(&emoji, "🐱 cat smiling face\n❤️ red heart love\n").expect("write emoji fixture");
    let mut worker = UtilityWorker::start(&cliphist, &wl_copy, &emoji);

    let listed = worker.request(json!({"request_id":"1","action":"clipboard-list"}));
    assert_eq!(listed["status"], "applied");
    assert_eq!(listed["entries"][0]["preview"], "private preview");
    assert_eq!(
        worker.request(json!({"request_id":"2","action":"clipboard-copy","id":"2"}))["status"],
        "applied"
    );
    assert_eq!(
        fs::read(&clipboard_path).expect("copied clipboard fixture"),
        b"2\n3\n"
    );
    assert_eq!(
        worker.request(json!({"request_id":"3","action":"clipboard-delete","id":"2"}))["status"],
        "applied"
    );
    assert_eq!(
        worker.request(json!({"request_id":"4","action":"clipboard-wipe"}))["status"],
        "applied"
    );
    assert_eq!(
        worker.request(json!({"request_id":"5","action":"clipboard-copy","id":"2"}))["status"],
        "rejected"
    );
    let matches = worker.request(json!({
        "request_id":"6",
        "action":"emoji-search",
        "queries":["cat", "heart red"]
    }));
    assert_eq!(matches["status"], "applied");
    assert_eq!(matches["entries"][0]["glyph"], "🐱");
    assert_eq!(matches["entries"][1]["glyph"], "❤️");
    assert_eq!(
        worker.request(json!({"request_id":"7","action":"emoji-copy","glyph":"🐱"}))["status"],
        "applied"
    );
    assert_eq!(
        fs::read(&clipboard_path).expect("copied emoji fixture"),
        "🐱".as_bytes()
    );
    assert_eq!(
        worker.request(json!({"request_id":"8","action":"emoji-copy","glyph":"private text"}))["status"],
        "rejected"
    );
}

#[test]
fn worker_does_not_authorize_an_unseen_replacement_after_stale_rejections() {
    let fixture = Fixture::new();
    let counter = fixture.0.join("list-count");
    let deleted_path = fixture.0.join("deleted-id");
    let cliphist = fixture.executable(
        "cliphist",
        &format!(
            r#"case "$1" in
  list) count=0; if [ -f '{counter}' ]; then read count < '{counter}'; fi; count=$((count + 1)); printf '%s\n' "$count" > '{counter}'; if [ "$count" -eq 1 ]; then preview=old; else preview=new; fi; printf '2\t%s\n' "$preview";;
  delete) cat > '{deleted_path}';;
esac"#,
            counter = counter.display(),
            deleted_path = deleted_path.display(),
        ),
    );
    let wl_copy = fixture.executable("wl-copy", "cat >/dev/null");
    let emoji = fixture.0.join("emojis.txt");
    fs::write(&emoji, "🐱 cat smiling face\n").expect("write emoji fixture");
    let mut worker = UtilityWorker::start(&cliphist, &wl_copy, &emoji);

    assert_eq!(
        worker.request(json!({"request_id":"1","action":"clipboard-list"}))["status"],
        "applied"
    );
    for request_id in ["2", "3"] {
        let stale =
            worker.request(json!({"request_id":request_id,"action":"clipboard-delete","id":"2"}));
        assert_eq!(stale["status"], "rejected");
        assert_eq!(stale["error"], "Clipboard entry is stale");
    }
    assert!(!deleted_path.exists());
    let fresh = worker.request(json!({"request_id":"4","action":"clipboard-list"}));
    assert_eq!(fresh["entries"][0]["preview"], "new");
    assert_eq!(
        worker.request(json!({"request_id":"5","action":"clipboard-delete","id":"2"}))["status"],
        "applied"
    );
    assert_eq!(fs::read(deleted_path).expect("deleted ID"), b"2\n");
}

#[test]
fn worker_sigterm_kills_an_inflight_helper_process_group() {
    let fixture = Fixture::new();
    let pid_path = fixture.0.join("descendant-pid");
    let cliphist = fixture.executable(
        "cliphist",
        &format!(
            "sleep 30 >/dev/null 2>&1 & child=$!; tmp='{}.tmp'; printf '%s\\n' \"$child\" > \"$tmp\"; mv \"$tmp\" '{}'; wait \"$child\"",
            pid_path.display(),
            pid_path.display()
        ),
    );
    let wl_copy = fixture.executable("wl-copy", "cat >/dev/null");
    let emoji = fixture.0.join("emojis.txt");
    fs::write(&emoji, "🐱 cat smiling face\n").expect("write emoji fixture");
    let mut worker = UtilityWorker::start(&cliphist, &wl_copy, &emoji);
    worker.send(&json!({"request_id":"1","action":"clipboard-list"}));

    let pid = wait_for_pid(&pid_path);
    let _descendant = ProcessGuard(pid);

    worker.terminate();
    worker.wait_for_exit();
    assert!(
        !process_running(pid),
        "helper descendant survived worker shutdown"
    );
}

#[test]
fn successful_clipboard_owner_survives_worker_shutdown() {
    let fixture = Fixture::new();
    let pid_path = fixture.0.join("clipboard-owner-pid");
    let cliphist = fixture.executable("cliphist", "exit 0");
    let wl_copy = fixture.executable(
        "wl-copy",
        &format!(
            "sleep 30 </dev/null >/dev/null 2>&1 & printf '%s\\n' \"$!\" > '{}'",
            pid_path.display()
        ),
    );
    let emoji = fixture.0.join("emojis.txt");
    fs::write(&emoji, "🐱 cat smiling face\n").expect("write emoji fixture");
    let mut worker = UtilityWorker::start(&cliphist, &wl_copy, &emoji);
    assert_eq!(
        worker.request(json!({"request_id":"1","action":"emoji-copy","glyph":"🐱"}))["status"],
        "applied"
    );
    let pid = wait_for_pid(&pid_path);
    let mut owner = ProcessGuard(pid);

    worker.terminate();
    worker.wait_for_exit();
    assert!(
        process_running(pid),
        "successful clipboard owner was killed"
    );
    owner.stop();
}

fn process_running(pid: i32) -> bool {
    process_state(pid).is_some_and(|state| state != "Z")
}

fn process_state(pid: i32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')
        .and_then(|(_, tail)| tail.split_whitespace().next())
        .map(str::to_owned)
}

fn wait_for_pid(path: &Path) -> i32 {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(value) = fs::read_to_string(path)
            && let Ok(pid) = value.trim().parse::<i32>()
            && pid > 1
        {
            return pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "process did not publish a valid PID"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_process_reaped(pid: i32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while process_state(pid).is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        process_state(pid).is_none(),
        "child process {pid} was not reaped"
    );
}

fn assert_process_stopped(pid: i32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while process_running(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !process_running(pid),
        "helper descendant {pid} is still running"
    );
}

#[test]
fn worker_trims_large_private_previews_to_the_json_line_budget() {
    let fixture = Fixture::new();
    let cliphist = fixture.executable(
        "cliphist",
        "preview=$(printf '%4096s' '' | tr ' ' '\"'); id=0; while [ \"$id\" -lt 200 ]; do id=$((id + 1)); printf '%s\\t%s\\n' \"$id\" \"$preview\"; done",
    );
    let wl_copy = fixture.executable("wl-copy", "cat >/dev/null");
    let emoji = fixture.0.join("emojis.txt");
    fs::write(&emoji, "🐱 cat smiling face\n").expect("write emoji fixture");
    let mut worker = UtilityWorker::start(&cliphist, &wl_copy, &emoji);

    let reply = worker.request(json!({"request_id":"1","action":"clipboard-list"}));
    let encoded = serde_json::to_vec(&reply).expect("encode bounded reply");
    assert!(encoded.len() <= 900 * 1024);
    assert_eq!(reply["truncated"], true);
    assert!(reply["entries"].as_array().expect("entry array").len() < 200);
}
