use anyhow::{Context, Result, bail, ensure};
use hearth::{
    hub::{Class, Policy, builtins, check_workers, parse_workers},
    hub_client::HubStream,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
const BUILTINS: [&str; 11] = [
    "hyprland",
    "upower",
    "mpris",
    "weather",
    "network",
    "bluetooth",
    "tasks",
    "audio",
    "tray",
    "tailscale",
    "syncthing",
];

// Observations are padded so that even coalesced they overflow a socket buffer.
const OBS: &str = r#"echo $$ > "$D/obs.pid"
env='"version":1,"service":"obs","status":"available","observed_at_ms":1,"state":null,"error":null'
printf '{%s,"n":0}\n' "$env"
w=0
while [ ! -e "$D/go" ] && [ $w -lt 400 ]; do sleep 0.05; w=$((w+1)); done
pad=$(head -c 8000 /dev/zero | tr '\0' x)
i=0
while [ $i -lt 2000 ]; do i=$((i+1)); printf '{%s,"n":%d,"pad":"%s"}\n' "$env" $i "$pad"; done
touch "$D/done"
cat > /dev/null
"#;

const ACT: &str = r#"echo started >> "$D/act.starts"
n=$(wc -l < "$D/act.starts" | tr -d ' ')
printf '{"version":1,"service":"act","status":"available","observed_at_ms":1,"state":null,"error":null,"start":%s}\n' "$n"
reply() { printf '{"type":"result","request_id":"%s","status":"applied","error":null}\n' "$id"; }
while read -r line; do
  printf '%s\n' "$line" >> "$D/act.log"
  id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"mode":"crash"'*) exit 3 ;;
    *'"mode":"hang"'*) ;;
    *'"mode":"slow"'*) sleep 1; reply ;;
    *) reply ;;
  esac
done
"#;

const LEASE: &str = r#"printf '{"busy":false,"n":0}\n'
touch "$D/lease.ready"
pad=$(head -c 1000 /dev/zero | tr '\0' x)
while read -r line; do
  case "$line" in
    *'"toggle"'*) printf '{"busy":true}\n'; sleep 0.2; printf '{"busy":false}\n' ;;
    *'"hold"'*)
      printf '{"busy":true}\n'
      while [ ! -e "$D/release" ]; do sleep 0.05; done
      printf '{"busy":false}\n' ;;
    *'"flood"'*)
      i=0
      while [ $i -lt 3000 ]; do i=$((i+1)); printf '{"busy":true,"pad":"%s"}\n' "$pad"; done
      printf '{"busy":false}\n'
      touch "$D/flood.done" ;;
  esac
done
"#;

const NOISY: &str = r#"echo $$ > "$D/noisy.pid"
echo 'hello world'
echo '[1,2]'
echo '{"nokey":1}'
head -c 1100000 /dev/zero | tr '\0' x
echo
printf '{"service":"noisy","ok":true}\n'
cat > /dev/null
"#;

const DEMAND: &str = r#"echo $$ > "$D/demand.pid"
echo started >> "$D/demand.starts"
printf '{"service":"demand","ok":true}\n'
cat > /dev/null
"#;

struct Harness {
    dir: PathBuf,
    socket: PathBuf,
    hub: Option<Child>,
    args: &'static [&'static str],
}

impl Harness {
    fn start(workers: Value) -> Result<Self> {
        Self::start_with(workers, &[])
    }

    fn start_with(workers: Value, args: &'static [&'static str]) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "hearth-hub-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("cfg"))?;
        fs::write(dir.join("cfg/config.scm"), "")?;
        for (name, body) in [
            ("obs.sh", OBS),
            ("act.sh", ACT),
            ("lease.sh", LEASE),
            ("noisy.sh", NOISY),
            ("demand.sh", DEMAND),
        ] {
            fs::write(dir.join("cfg").join(name), body)?;
        }
        let mut builtins = serde_json::Map::new();
        for name in BUILTINS {
            builtins.insert(name.into(), json!({"policy": "disabled"}));
        }
        fs::write(
            dir.join("cfg/workers.json"),
            serde_json::to_vec(&json!({
                "version": 1, "workers": workers, "builtins": builtins
            }))?,
        )?;
        let socket = dir.join("run/hub.sock");
        let mut harness = Self {
            dir,
            socket,
            hub: None,
            args,
        };
        harness.hub = Some(harness.spawn_hub()?);
        harness.wait_socket()?;
        Ok(harness)
    }

    fn spawn_hub(&self) -> Result<Child> {
        Command::new(env!("CARGO_BIN_EXE_hearth-hub"))
            .arg("--config")
            .arg(self.dir.join("cfg"))
            .arg("--socket")
            .arg(&self.socket)
            .args(self.args)
            .env("D", &self.dir)
            .stderr(Stdio::null())
            .spawn()
            .context("Start hearth-hub")
    }

    fn wait_socket(&self) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if UnixStream::connect(&self.socket).is_ok() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(20));
        }
        bail!("Hub socket never appeared")
    }

    fn kill_hub(&mut self) {
        if let Some(mut hub) = self.hub.take() {
            let _ = hub.kill();
            let _ = hub.wait();
        }
    }

    fn client(&self) -> Result<Client> {
        Client::connect(&self.socket)
    }

    fn hello(&self) -> Result<(Client, Value)> {
        let mut client = self.client()?;
        let hello = client.hello()?;
        Ok((client, hello))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn touch(&self, name: &str) -> Result<()> {
        fs::write(self.path(name), "")?;
        Ok(())
    }

    fn wait_file(&self, name: &str) -> Result<()> {
        eventually(|| self.path(name).exists())
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.kill_hub();
        for pid_file in ["obs.pid", "noisy.pid", "demand.pid"] {
            if let Some(pid) = read_pid(&self.dir.join(pid_file)) {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn read_pid(path: &Path) -> Option<i32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn eventually(mut check: impl FnMut() -> bool) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(8);
    while Instant::now() < end {
        if check() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    }
    bail!("Condition never held")
}

enum Event {
    Frame(Value),
    Timeout,
    Eof,
}

struct Client {
    stream: UnixStream,
    buffer: Vec<u8>,
}

impl Client {
    fn connect(socket: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket).context("Connect hub")?;
        Ok(Self {
            stream,
            buffer: Vec::new(),
        })
    }

    fn send(&mut self, value: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(value)?;
        bytes.push(b'\n');
        self.stream.write_all(&bytes)?;
        Ok(())
    }

    fn hello(&mut self) -> Result<Value> {
        self.send(&json!({"type": "hello", "major": 1, "client": "test"}))?;
        match self.next(Duration::from_secs(3))? {
            Event::Frame(frame) if frame["type"] == "hello" => Ok(frame),
            _ => bail!("No hello reply"),
        }
    }

    fn next(&mut self, timeout: Duration) -> Result<Event> {
        let end = Instant::now() + timeout;
        loop {
            if let Some(index) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=index).collect();
                return Ok(Event::Frame(serde_json::from_slice(&line)?));
            }
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(Event::Timeout);
            }
            self.stream.set_read_timeout(Some(remaining))?;
            let mut bytes = [0u8; 65536];
            match self.stream.read(&mut bytes) {
                Ok(0) => return Ok(Event::Eof),
                Ok(count) => self.buffer.extend_from_slice(&bytes[..count]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(Event::Timeout);
                }
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {
                    return Ok(Event::Eof);
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn wait_for(&mut self, mut matches: impl FnMut(&Value) -> bool) -> Result<Value> {
        let end = Instant::now() + Duration::from_secs(8);
        while Instant::now() < end {
            match self.next(end.saturating_duration_since(Instant::now()))? {
                Event::Frame(frame) if matches(&frame) => return Ok(frame),
                Event::Frame(_) => {}
                Event::Timeout => break,
                Event::Eof => bail!("Hub closed the connection"),
            }
        }
        bail!("Expected frame never arrived")
    }

    fn quiet(&mut self, window: Duration) -> Result<Vec<Value>> {
        let end = Instant::now() + window;
        let mut frames = Vec::new();
        while Instant::now() < end {
            match self.next(end.saturating_duration_since(Instant::now()))? {
                Event::Frame(frame) => frames.push(frame),
                Event::Timeout => break,
                Event::Eof => bail!("Hub closed the connection"),
            }
        }
        Ok(frames)
    }

    fn eof(&mut self) -> Result<bool> {
        let end = Instant::now() + Duration::from_secs(8);
        while Instant::now() < end {
            match self
                .stream
                .set_read_timeout(Some(Duration::from_millis(200)))
            {
                Ok(()) => {}
                Err(_) => return Ok(true),
            }
            let mut bytes = [0u8; 65536];
            match self.stream.read(&mut bytes) {
                Ok(0) => return Ok(true),
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return Ok(true),
            }
        }
        Ok(false)
    }

    fn subscribe_observed(&mut self, service: &str) -> Result<Value> {
        let end = Instant::now() + Duration::from_secs(8);
        while Instant::now() < end {
            self.send(&json!({"type": "subscribe", "service": service}))?;
            match self.next(Duration::from_millis(300))? {
                Event::Frame(frame) if frame["type"] == "observation" => return Ok(frame),
                Event::Frame(_) | Event::Timeout => thread::sleep(Duration::from_millis(100)),
                Event::Eof => bail!("Hub closed the connection"),
            }
        }
        bail!("No observation for {service}")
    }

    fn action(&mut self, service: &str, id: &str, body: Value) -> Result<()> {
        self.send(&json!({
            "type": "action", "service": service, "request_id": id, "body": body
        }))
    }

    fn result(&mut self, id: &str) -> Result<Value> {
        self.wait_for(|frame| frame["type"] == "result" && frame["request_id"] == id)
    }
}

fn sh(script: &str) -> Value {
    json!(["/bin/sh", script])
}

fn standard_workers() -> Value {
    json!({
        "obs": {"argv": sh("obs.sh"), "class": "shared"},
        "act": {"argv": sh("act.sh"), "class": "shared-actions"},
        "lease": {"argv": sh("lease.sh"), "class": "lease",
                  "retain": {"field": "busy", "equals": false}},
    })
}

#[test]
fn hello_lists_services_and_builtins_can_be_disabled() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (_client, hello) = harness.hello()?;
    assert_eq!(hello["major"], 1);
    assert_eq!(hello["instance"].as_str().map(str::len), Some(32));
    let first = hello["subscriber"].as_u64().context("subscriber")?;
    let services = hello["services"].as_array().context("services")?;
    assert_eq!(services.len(), BUILTINS.len() + 3);
    let audio = services
        .iter()
        .find(|s| s["name"] == "audio")
        .context("audio")?;
    assert_eq!(audio["class"], "shared-actions");
    assert_eq!(audio["policy"], "disabled");
    assert_eq!(audio["generation"], 0);
    let act = services
        .iter()
        .find(|s| s["name"] == "act")
        .context("act")?;
    assert_eq!(act["policy"], "resident");
    let (_second, again) = harness.hello()?;
    assert!(again["subscriber"].as_u64() > Some(first));
    assert_eq!(again["instance"], hello["instance"]);
    Ok(())
}

#[test]
fn disabled_service_reports_unavailable() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut client, _) = harness.hello()?;
    client.send(&json!({"type": "subscribe", "service": "audio"}))?;
    let frame = client.wait_for(|f| f["type"] == "unavailable")?;
    assert_eq!(frame["error"], "disabled");
    client.send(&json!({"type": "lease", "service": "tailscale"}))?;
    let frame = client.wait_for(|f| f["type"] == "unavailable")?;
    assert_eq!(frame["error"], "disabled");
    Ok(())
}

#[test]
fn subscribe_replays_retained_observation() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut first, _) = harness.hello()?;
    let frame = first.subscribe_observed("obs")?;
    assert_eq!(frame["generation"], 1);
    assert_eq!(frame["body"]["service"], "obs");
    let (mut late, _) = harness.hello()?;
    late.send(&json!({"type": "subscribe", "service": "obs"}))?;
    let replay = late.wait_for(|f| f["type"] == "observation")?;
    assert_eq!(replay["retained"], true);
    assert_eq!(replay["body"]["n"], 0);
    late.send(&json!({"type": "subscribe", "service": "obs"}))?;
    let again = late.wait_for(|f| f["type"] == "observation")?;
    assert_eq!(again["retained"], true);
    Ok(())
}

#[test]
fn observations_coalesce_for_a_slow_subscriber() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut client, _) = harness.hello()?;
    client.subscribe_observed("obs")?;
    harness.touch("go")?;
    harness.wait_file("done")?;
    let mut count = 0;
    loop {
        match client.next(Duration::from_millis(500))? {
            Event::Frame(frame) if frame["type"] == "observation" => {
                if frame["retained"] == true {
                    continue;
                }
                count += 1;
                if frame["body"]["n"] == 2000 {
                    break;
                }
            }
            Event::Frame(_) => {}
            Event::Timeout | Event::Eof => bail!("Final observation never arrived"),
        }
    }
    assert!(count < 2000, "{count} frames means nothing coalesced");
    Ok(())
}

#[test]
fn results_go_only_to_the_requester_with_prefixed_ids() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut a, hello_a) = harness.hello()?;
    let (mut b, _) = harness.hello()?;
    a.subscribe_observed("act")?;
    b.subscribe_observed("act")?;
    a.action("act", "x", json!({"mode": "ok"}))?;
    let result = a.result("x")?;
    assert_eq!(result["generation"], 1);
    assert_eq!(result["body"]["status"], "applied");
    assert_eq!(result["body"]["request_id"], "x");
    assert!(
        b.quiet(Duration::from_millis(300))?
            .iter()
            .all(|frame| frame["type"] != "result")
    );
    let prefix = format!("s{}:x", hello_a["subscriber"]);
    let log = fs::read_to_string(harness.path("act.log"))?;
    assert!(
        log.contains(&format!("\"request_id\":\"{prefix}\"")),
        "{log}"
    );

    b.action("act", "x", json!({"mode": "ok"}))?;
    assert_eq!(b.result("x")?["body"]["status"], "applied");
    assert!(
        a.quiet(Duration::from_millis(200))?
            .iter()
            .all(|frame| frame["type"] != "result")
    );
    Ok(())
}

#[test]
fn clients_cannot_inject_worker_commands() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut a, _) = harness.hello()?;
    a.subscribe_observed("act")?;
    a.action(
        "act",
        "inj",
        json!({"type": "cancel", "request_id": "evil"}),
    )?;
    a.result("inj")?;
    a.send(&json!({"type": "cancel", "service": "act", "request_id": "inj"}))?;
    let error = a.wait_for(|f| f["type"] == "error")?;
    assert_eq!(error["reason"], "unsupported");
    let log = fs::read_to_string(harness.path("act.log"))?;
    let line: Value = serde_json::from_str(log.lines().next().context("log")?)?;
    assert_eq!(line["type"], "action");
    assert_eq!(line["request"]["type"], "cancel");
    assert_eq!(log.lines().count(), 1);
    Ok(())
}

#[test]
fn actions_need_a_subscription_and_a_valid_request() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut a, _) = harness.hello()?;
    a.action("act", "early", json!({}))?;
    let rejected = a.result("early")?;
    assert_eq!(rejected["body"]["status"], "rejected");
    a.subscribe_observed("act")?;
    let long = "i".repeat(117);
    a.action("act", &long, json!({}))?;
    assert_eq!(a.result(&long)?["body"]["status"], "rejected");
    let max = "m".repeat(116);
    a.action("act", &max, json!({}))?;
    assert_eq!(a.result(&max)?["body"]["status"], "applied");
    a.action("act", "ctl\u{1}", json!({}))?;
    assert_eq!(a.result("ctl\u{1}")?["body"]["status"], "rejected");
    a.action("act", "big", json!({"pad": "x".repeat(20_000)}))?;
    let big = a.result("big")?;
    assert_eq!(big["body"]["status"], "rejected");
    a.action("act", "orphan", json!({"mode": "slow"}))?;
    a.send(&json!({"type": "unsubscribe", "service": "act"}))?;
    a.subscribe_observed("act")?;
    a.action("act", "orphan", json!({}))?;
    let reused = a.result("orphan")?;
    assert_eq!(
        reused["body"]["status"], "rejected",
        "the worker still holds the id"
    );
    a.action("act", "fresh", json!({}))?;
    let fresh = a.wait_for(|f| f["type"] == "result")?;
    assert_eq!(
        fresh["request_id"], "fresh",
        "the orphaned result is dropped"
    );
    assert_eq!(fresh["body"]["status"], "applied");
    a.send(&json!({"type": "action", "service": "obs", "request_id": "w", "body": {}}))?;
    assert_eq!(a.result("w")?["body"]["status"], "rejected");
    a.send(&json!({"type": "action", "service": "nope", "request_id": "v", "body": {}}))?;
    assert_eq!(a.result("v")?["body"]["status"], "rejected");
    a.send(&json!({"type": "action", "service": "nope", "body": {}}))?;
    assert_eq!(
        a.wait_for(|f| f["type"] == "error")?["reason"],
        "unknown-service"
    );
    Ok(())
}

#[test]
fn in_flight_actions_are_capped_per_service() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut a, _) = harness.hello()?;
    let (mut b, _) = harness.hello()?;
    a.subscribe_observed("act")?;
    b.subscribe_observed("act")?;
    for index in 0..16 {
        let client = if index % 2 == 0 { &mut a } else { &mut b };
        client.action("act", &format!("h{index}"), json!({"mode": "hang"}))?;
    }
    thread::sleep(Duration::from_millis(200));
    a.action("act", "over", json!({"mode": "ok"}))?;
    let over = a.result("over")?;
    assert_eq!(over["body"]["status"], "rejected");
    assert_eq!(over["body"]["error"], "In-flight limit reached");
    Ok(())
}

#[test]
fn worker_exit_answers_unknown_and_starts_a_new_generation() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut a, _) = harness.hello()?;
    a.subscribe_observed("act")?;
    a.action("act", "h1", json!({"mode": "hang"}))?;
    a.action("act", "c1", json!({"mode": "crash"}))?;
    let mut seen = Vec::new();
    let stopped = a.wait_for(|frame| {
        if frame["type"] == "result" {
            seen.push((
                frame["request_id"].as_str().unwrap_or("").to_owned(),
                frame["body"]["status"].as_str().unwrap_or("").to_owned(),
            ));
        }
        frame["type"] == "worker" && frame["state"] == "stopped"
    })?;
    assert_eq!(stopped["generation"], 1);
    assert_eq!(
        seen,
        [
            ("h1".into(), "unknown".into()),
            ("c1".into(), "unknown".into())
        ]
    );
    let mut after = Vec::new();
    let observed = a.wait_for(|frame| {
        after.push(frame.clone());
        frame["type"] == "observation" && frame["generation"] == 2
    })?;
    assert_eq!(observed["body"]["start"], 2);
    assert!(
        after.iter().all(|frame| frame["generation"] != 1
            || matches!(frame["type"].as_str(), Some("worker" | "unavailable"))),
        "a generation-1 frame followed the stop: {after:?}"
    );
    assert!(
        after
            .iter()
            .any(|f| f["type"] == "worker" && f["state"] == "running")
    );
    let (_c, hello) = harness.hello()?;
    let act = hello["services"]
        .as_array()
        .and_then(|list| list.iter().find(|s| s["name"] == "act"))
        .context("act")?;
    assert_eq!(act["generation"], 2);
    Ok(())
}

#[test]
fn disconnect_cancels_nothing_and_drops_owed_results() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut a, _) = harness.hello()?;
    let (mut b, _) = harness.hello()?;
    a.subscribe_observed("act")?;
    b.subscribe_observed("act")?;
    a.action("act", "slow", json!({"mode": "slow"}))?;
    thread::sleep(Duration::from_millis(100));
    drop(a);
    b.action("act", "mine", json!({"mode": "ok"}))?;
    let frames = {
        let mine = b.result("mine")?;
        assert_eq!(mine["body"]["status"], "applied");
        b.quiet(Duration::from_millis(300))?
    };
    assert!(frames.iter().all(|frame| frame["type"] != "result"));
    let log = fs::read_to_string(harness.path("act.log"))?;
    assert!(log.contains("\"mode\":\"slow\""));
    assert!(!log.contains("cancel"));
    Ok(())
}

#[test]
fn unsubscribe_drops_owed_results() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut a, _) = harness.hello()?;
    a.subscribe_observed("act")?;
    a.action("act", "slow", json!({"mode": "slow"}))?;
    a.send(&json!({"type": "unsubscribe", "service": "act"}))?;
    assert!(
        a.quiet(Duration::from_millis(1500))?
            .iter()
            .all(|frame| frame["type"] != "result")
    );
    Ok(())
}

#[test]
fn lease_is_exclusive_and_replays_retained_then_latest() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    harness.wait_file("lease.ready")?;
    thread::sleep(Duration::from_millis(300));
    let (mut a, _) = harness.hello()?;
    let (mut b, _) = harness.hello()?;
    let leased = {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            a.send(&json!({"type": "lease", "service": "lease"}))?;
            let frame = a.wait_for(|f| f["type"] == "leased" || f["type"] == "unavailable")?;
            if frame["type"] == "leased" || Instant::now() > end {
                break frame;
            }
        }
    };
    assert_eq!(leased["generation"], 1);
    let retained = a.wait_for(|f| f["type"] == "line")?;
    assert_eq!(retained["retained"], true);
    assert_eq!(retained["body"]["busy"], false);

    b.send(&json!({"type": "lease", "service": "lease"}))?;
    let refused = b.wait_for(|f| f["type"] == "refused")?;
    assert_eq!(refused["reason"], "leased");

    a.send(&json!({"type": "line", "service": "lease", "body": {"type": "toggle"}}))?;
    let busy = a.wait_for(|f| f["type"] == "line" && f["body"]["busy"] == true)?;
    assert_eq!(busy["retained"], false);
    a.wait_for(|f| f["type"] == "line" && f["body"]["busy"] == false)?;

    b.send(&json!({"type": "line", "service": "lease", "body": {}}))?;
    assert_eq!(
        b.wait_for(|f| f["type"] == "error")?["reason"],
        "not-leased"
    );

    a.send(&json!({"type": "release", "service": "lease"}))?;
    a.wait_for(|f| f["type"] == "released")?;
    b.send(&json!({"type": "lease", "service": "lease"}))?;
    b.wait_for(|f| f["type"] == "leased")?;

    b.send(&json!({"type": "line", "service": "lease", "body": {"type": "hold"}}))?;
    b.wait_for(|f| f["type"] == "line" && f["body"]["busy"] == true)?;
    drop(b);
    let mut c = harness.client()?;
    c.hello()?;
    let end = Instant::now() + Duration::from_secs(5);
    let mut frames = loop {
        c.send(&json!({"type": "lease", "service": "lease"}))?;
        let first = c.wait_for(|f| f["type"] == "leased" || f["type"] == "refused")?;
        if first["type"] == "leased" {
            break vec![first];
        }
        ensure!(Instant::now() < end, "Lease was not freed on disconnect");
        thread::sleep(Duration::from_millis(50));
    };
    frames.push(c.wait_for(|f| f["type"] == "line")?);
    frames.push(c.wait_for(|f| f["type"] == "line")?);
    assert_eq!(frames[1]["retained"], true);
    assert_eq!(frames[1]["body"]["busy"], false);
    assert_eq!(frames[2]["retained"], false);
    assert_eq!(frames[2]["body"]["busy"], true);
    harness.touch("release")?;
    c.wait_for(|f| f["type"] == "line" && f["body"]["busy"] == false)?;
    Ok(())
}

#[test]
fn ordered_overflow_disconnects_the_slow_lessee() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let (mut a, _) = harness.hello()?;
    a.send(&json!({"type": "lease", "service": "lease"}))?;
    a.wait_for(|f| f["type"] == "leased")?;
    a.send(&json!({"type": "line", "service": "lease", "body": {"type": "flood"}}))?;
    harness.wait_file("flood.done")?;
    assert!(a.eof()?, "The slow lessee stayed connected");
    let (mut b, _) = harness.hello()?;
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        b.send(&json!({"type": "lease", "service": "lease"}))?;
        if b.wait_for(|f| f["type"] == "leased" || f["type"] == "refused")?["type"] == "leased" {
            break;
        }
        ensure!(Instant::now() < end, "Lease was not freed");
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

#[test]
fn protocol_errors_keep_or_close_the_connection() -> Result<()> {
    let harness = Harness::start(standard_workers())?;

    let mut early = harness.client()?;
    early.send(&json!({"type": "subscribe", "service": "obs"}))?;
    assert!(early.eof()?, "A message before hello must close");

    let mut wrong = harness.client()?;
    wrong.send(&json!({"type": "hello", "major": 2, "client": "x"}))?;
    let frame = wrong.wait_for(|f| f["type"] == "error")?;
    assert_eq!(frame["reason"], "major");
    assert_eq!(frame["major"], 1);
    assert!(wrong.eof()?);

    let (mut client, _) = harness.hello()?;
    client.send(&json!({"type": "bogus"}))?;
    let frame = client.wait_for(|f| f["type"] == "error")?;
    assert_eq!(
        (frame["reason"].as_str(), frame["request_type"].as_str()),
        (Some("unknown-type"), Some("bogus"))
    );
    client.stream.write_all(b"not json\n")?;
    assert_eq!(
        client.wait_for(|f| f["type"] == "error")?["reason"],
        "invalid-json"
    );
    client.send(&json!({"type": "ping"}))?;
    client.wait_for(|f| f["type"] == "pong")?;
    client.send(&json!({"type": "subscribe", "service": "lease"}))?;
    assert_eq!(
        client.wait_for(|f| f["type"] == "error")?["reason"],
        "class"
    );

    let mut oversize = harness.client()?;
    oversize.hello()?;
    let mut line = vec![b'x'; 70 * 1024];
    line.push(b'\n');
    let _ = oversize.stream.write_all(&line);
    assert!(oversize.eof()?, "An oversize client line must close");
    Ok(())
}

#[test]
fn silent_connections_time_out_and_the_connection_count_is_capped() -> Result<()> {
    let harness = Harness::start(standard_workers())?;
    let held: Vec<Client> = (0..64).map(|_| harness.client()).collect::<Result<_>>()?;
    thread::sleep(Duration::from_millis(200));
    let mut extra = harness.client()?;
    assert!(extra.eof()?, "The 65th connection must be refused");
    let mut first = held.into_iter().next().context("held")?;
    assert!(
        first.eof()?,
        "A silent client must be dropped after the hello deadline"
    );
    Ok(())
}

#[test]
fn bad_worker_lines_are_dropped_without_stopping_the_worker() -> Result<()> {
    let harness = Harness::start(json!({"noisy": {"argv": sh("noisy.sh"), "class": "shared"}}))?;
    let (mut client, _) = harness.hello()?;
    let frame = client.subscribe_observed("noisy")?;
    assert_eq!(frame["body"]["ok"], true);
    assert_eq!(frame["generation"], 1);
    Ok(())
}

#[test]
fn on_demand_workers_start_on_subscribe_and_stop_when_idle() -> Result<()> {
    let harness = Harness::start(json!({
        "demand": {"argv": sh("demand.sh"), "class": "shared",
                   "policy": "on-demand", "idle_ms": 1000}
    }))?;
    thread::sleep(Duration::from_millis(300));
    assert!(!harness.path("demand.starts").exists());
    let (mut client, _) = harness.hello()?;
    let frame = client.subscribe_observed("demand")?;
    assert_eq!(frame["generation"], 1);
    let pid = read_pid(&harness.path("demand.pid")).context("pid")?;
    client.send(&json!({"type": "unsubscribe", "service": "demand"}))?;
    thread::sleep(Duration::from_millis(400));
    assert!(alive(pid), "stopped before the idle time");
    eventually(|| !alive(pid))?;
    let (_c, hello) = harness.hello()?;
    let service = hello["services"]
        .as_array()
        .and_then(|list| list.iter().find(|s| s["name"] == "demand"))
        .context("demand")?;
    assert_eq!(service["state"], "stopped");
    client.quiet(Duration::from_millis(200))?;
    let frame = client.subscribe_observed("demand")?;
    assert_eq!(frame["generation"], 2);
    Ok(())
}

#[test]
fn a_second_hub_is_refused_and_a_stale_socket_is_replaced() -> Result<()> {
    let mut harness = Harness::start(standard_workers())?;
    let mut second = harness.spawn_hub()?;
    let end = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = second.try_wait()? {
            break status;
        }
        ensure!(Instant::now() < end, "The second hub kept running");
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(status.code(), Some(1));
    harness.hello()?;

    harness.kill_hub();
    assert!(harness.socket.exists(), "SIGKILL leaves the socket behind");
    harness.hub = Some(harness.spawn_hub()?);
    harness.wait_socket()?;
    harness.hello()?;
    let mode = fs::metadata(&harness.socket)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dir_mode = fs::metadata(harness.dir.join("run"))?.permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    Ok(())
}

#[test]
fn sigterm_stops_workers_and_removes_the_socket() -> Result<()> {
    let mut harness = Harness::start(standard_workers())?;
    harness.wait_file("obs.pid")?;
    let pid = read_pid(&harness.path("obs.pid")).context("pid")?;
    let mut hub = harness.hub.take().context("hub")?;
    unsafe { libc::kill(hub.id() as i32, libc::SIGTERM) };
    let end = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = hub.try_wait()? {
            break status;
        }
        ensure!(Instant::now() < end, "The hub ignored SIGTERM");
        thread::sleep(Duration::from_millis(25));
    };
    assert!(status.success());
    assert!(!alive(pid), "A worker outlived the hub");
    assert!(!harness.socket.exists());
    Ok(())
}

#[test]
fn hub_client_has_the_service_stream_surface() -> Result<()> {
    let mut harness = Harness::start(standard_workers())?;
    let mut stream = HubStream::spawn_at(harness.socket.clone(), "act")?;
    let mut observed = false;
    let mut results: Vec<Value> = Vec::new();
    let mut failure = false;
    let wake = |stream: &HubStream| {
        let mut fd = libc::pollfd {
            fd: stream.wake_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut fd, 1, 100) };
    };
    let end = Instant::now() + Duration::from_secs(8);
    while !observed && Instant::now() < end {
        wake(&stream);
        let batch = stream.drain();
        observed = batch.observation_changed
            && batch
                .observation
                .is_some_and(|e| e.status == hearth::services::Status::Available);
    }
    assert!(observed, "No observation through the client");

    stream
        .send_command(&json!({"type": "action", "request_id": "c1", "request": {"mode": "ok"}}))?;
    assert!(stream.send_command(&json!({"request_id": "c9"})).is_err());
    let end = Instant::now() + Duration::from_secs(8);
    while results.is_empty() && Instant::now() < end {
        wake(&stream);
        results.extend(stream.drain().action_results);
    }
    assert_eq!(results[0]["request_id"], "c1");
    assert_eq!(results[0]["status"], "applied");

    stream.send_command(
        &json!({"type": "action", "request_id": "c2", "request": {"mode": "hang"}}),
    )?;
    thread::sleep(Duration::from_millis(200));
    harness.kill_hub();
    results.clear();
    let end = Instant::now() + Duration::from_secs(8);
    while (results.is_empty() || !failure) && Instant::now() < end {
        wake(&stream);
        let batch = stream.drain();
        failure |= batch.failure.is_some();
        results.extend(batch.action_results);
    }
    assert_eq!(results[0]["request_id"], "c2");
    assert_eq!(results[0]["status"], "unknown");
    assert!(failure);
    assert!(
        stream
            .send_command(&json!({"request_id": "c3", "request": {}}))
            .is_err()
    );

    harness.hub = Some(harness.spawn_hub()?);
    let mut back = false;
    let end = Instant::now() + Duration::from_secs(15);
    while !back && Instant::now() < end {
        wake(&stream);
        let batch = stream.drain();
        back = batch.observation_changed
            && batch
                .observation
                .is_some_and(|e| e.status == hearth::services::Status::Available);
    }
    assert!(back, "The client did not reconnect and resubscribe");
    Ok(())
}

#[test]
fn workers_json_merges_with_the_built_ins() {
    let root = Path::new("/cfg");
    let bin = Path::new("/bin-dir");
    let text = json!({
        "version": 1,
        "workers": {
            "tasks2": {"argv": ["bin/w", "--flag"], "class": "shared"},
            "tool": {"argv": ["/abs/w"], "class": "lease", "policy": "on-demand",
                     "idle_ms": 5000, "retain": {"field": "busy", "equals": false},
                     "release_line": {"type": "stop"}},
            "audio": {"argv": ["/abs/w"], "class": "shared"},
            "Bad": {"argv": ["/abs/w"], "class": "shared"},
            "up": {"argv": ["../escape"], "class": "shared"},
            "cls": {"argv": ["/abs/w"], "class": "private"},
            "idle": {"argv": ["/abs/w"], "class": "shared", "idle_ms": 5000},
            "empty": {"argv": [], "class": "shared"},
            "extra": {"argv": ["/abs/w"], "class": "shared", "shell": true},
        },
        "builtins": {
            "syncthing": {"policy": "disabled"},
            "tray": {"policy": "on-demand"},
            "audio": {"argv": ["/evil"]},
            "ghost": {"policy": "disabled"},
        },
    })
    .to_string();
    let loaded = parse_workers(&text, root, bin);
    let find = |name: &str| loaded.specs.iter().find(|s| s.name == name);
    assert_eq!(find("syncthing").map(|s| s.policy), Some(Policy::Disabled));
    assert_eq!(find("tray").map(|s| s.policy), Some(Policy::OnDemand));
    let audio = find("audio").expect("audio");
    assert_eq!(audio.policy, Policy::Resident);
    assert!(audio.argv[0].to_string_lossy().starts_with("/bin-dir/"));
    let tasks2 = find("tasks2").expect("tasks2");
    assert_eq!(tasks2.argv[0], "/cfg/bin/w");
    assert_eq!(tasks2.cwd.as_deref(), Some(root));
    let tool = find("tool").expect("tool");
    assert_eq!(tool.class, Class::Lease);
    assert_eq!(tool.policy, Policy::OnDemand);
    assert_eq!(tool.idle, Duration::from_secs(5));
    assert_eq!(tool.release_line, Some(json!({"type": "stop"})));
    for rejected in ["Bad", "up", "cls", "idle", "empty", "extra", "ghost"] {
        assert!(find(rejected).is_none(), "{rejected} should be skipped");
    }
    assert_eq!(loaded.problems.len(), 9, "{:?}", loaded.problems);
    assert_eq!(loaded.specs.len(), builtins(bin).len() + 2);
}

#[test]
fn a_broken_workers_file_leaves_the_built_ins() {
    let root = Path::new("/cfg");
    let bin = Path::new("/bin-dir");
    for text in ["{", "[]", r#"{"version":2}"#, &" ".repeat(70 * 1024)] {
        let loaded = parse_workers(text, root, bin);
        assert_eq!(loaded.specs.len(), builtins(bin).len());
        assert!(!loaded.problems.is_empty());
    }
}

#[test]
fn check_fails_on_any_workers_problem() -> Result<()> {
    let dir = std::env::temp_dir().join(format!(
        "hearth-hub-check-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("config.scm"), "")?;
    let config = hearth::config::Config::resolve(Some(&dir))?;
    fs::write(
        dir.join("workers.json"),
        r#"{"version":1,"workers":{"ok":{"argv":["/w"],"class":"shared"}}}"#,
    )?;
    assert_eq!(check_workers(&config)?.len(), 1);
    fs::write(
        dir.join("workers.json"),
        r#"{"version":1,"workers":{"audio":{"argv":["/w"],"class":"shared"}}}"#,
    )?;
    assert!(check_workers(&config).is_err());
    fs::write(dir.join("workers.json"), r#"{"w":{"argv":["/w"]}}"#)?;
    assert!(check_workers(&config).is_err(), "unversioned flat form");
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn workers_without_a_class_are_private_to_panels() {
    let text = json!({
        "version": 1,
        "workers": {
            "media-action": {"argv": ["bin/act", "--once"], "oneshot": true},
            "audio": {"argv": ["/abs/w"]},
            "plain": {"argv": ["/abs/w"], "oneshot": false},
            "bad-policy": {"argv": ["/abs/w"], "policy": "resident"},
            "bad-flag": {"argv": ["/abs/w"], "oneshot": "yes"},
            "up": {"argv": ["../w"]},
        },
    })
    .to_string();
    let loaded = parse_workers(&text, Path::new("/cfg"), Path::new("/bin-dir"));
    let names: Vec<&str> = loaded.private.iter().map(|w| w.name.as_str()).collect();
    assert_eq!(names, ["audio", "media-action", "plain"]);
    let action = &loaded.private[1];
    assert_eq!(action.argv, ["bin/act", "--once"]);
    assert!(action.oneshot);
    assert!(!loaded.private[2].oneshot);
    assert_eq!(loaded.problems.len(), 3, "{:?}", loaded.problems);
    assert_eq!(loaded.specs.len(), builtins(Path::new("/bin-dir")).len());
}

#[test]
fn a_broken_config_root_still_serves_the_built_ins() -> Result<()> {
    for setup in ["missing-config-scm", "not-a-directory", "dangling"] {
        let dir = std::env::temp_dir().join(format!(
            "hearth-hub-broken-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        let root = dir.join("cfg");
        match setup {
            "missing-config-scm" => {
                fs::create_dir(&root)?;
                fs::write(
                    root.join("workers.json"),
                    r#"{"version":1,"workers":{"x":{"argv":["/bin/true"],"class":"shared"}}}"#,
                )?;
            }
            "not-a-directory" => fs::write(&root, "")?,
            _ => std::os::unix::fs::symlink(dir.join("gone"), &root)?,
        }
        let socket = dir.join("run/hub.sock");
        let mut hub = Command::new(env!("CARGO_BIN_EXE_hearth-hub"))
            .arg("--config")
            .arg(&root)
            .arg("--socket")
            .arg(&socket)
            .stderr(Stdio::piped())
            .spawn()
            .context("Start hearth-hub")?;
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end && UnixStream::connect(&socket).is_err() {
            thread::sleep(Duration::from_millis(20));
        }
        let mut client = Client::connect(&socket)?;
        let hello = client.hello();
        let _ = hub.kill();
        let mut log = String::new();
        if let Some(mut stderr) = hub.stderr.take() {
            stderr.read_to_string(&mut log)?;
        }
        let _ = hub.wait();
        let _ = fs::remove_dir_all(&dir);
        let hello = hello.with_context(|| format!("{setup}: no hello; log: {log}"))?;
        let names: Vec<&str> = hello["services"]
            .as_array()
            .context("services")?
            .iter()
            .filter_map(|service| service["name"].as_str())
            .collect();
        assert!(names.contains(&"hyprland"), "{setup}: {names:?}");
        assert!(!names.contains(&"x"), "{setup}: config extension loaded");
        assert!(log.contains("ERROR"), "{setup}: not logged loudly: {log}");
    }
    Ok(())
}

#[test]
fn a_stalled_subscriber_is_cut_off_and_the_others_keep_flowing() -> Result<()> {
    let harness = Harness::start_with(standard_workers(), &["--stall-timeout", "2s"])?;
    let (mut stalled, _) = harness.hello()?;
    stalled.subscribe_observed("obs")?;
    let (mut healthy, _) = harness.hello()?;
    healthy.subscribe_observed("obs")?;
    let started = Instant::now();
    harness.touch("go")?;
    let mut last = 0;
    while last != 2000 {
        let frame = healthy.wait_for(|f| f["type"] == "observation")?;
        last = frame["body"]["n"].as_u64().unwrap_or(0);
    }
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "The healthy subscriber was held up"
    );
    // The stalled client has not read since it subscribed, so its socket
    // buffer is full and its write has made no progress for the stall window.
    thread::sleep(
        Duration::from_secs(3)
            .checked_sub(started.elapsed())
            .unwrap_or_default(),
    );
    assert!(stalled.eof()?, "The stalled subscriber stayed connected");
    healthy.send(&json!({"type": "ping"}))?;
    healthy.wait_for(|f| f["type"] == "pong")?;
    Ok(())
}
