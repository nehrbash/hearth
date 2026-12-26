use anyhow::Result;
use hearth::channels::{ChannelListener, ChannelSnapshot, ChannelsSnapshot};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Directory(PathBuf);
impl Directory {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "hearth-v2-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self(path))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Client {
    socket: UnixStream,
    reader: BufReader<UnixStream>,
}
impl Client {
    fn raw(path: &Path) -> Result<Self> {
        let socket = UnixStream::connect(path)?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
        Ok(Self {
            reader: BufReader::new(socket.try_clone()?),
            socket,
        })
    }
    fn connect(path: &Path) -> Result<Self> {
        let mut client = Self::raw(path)?;
        client.send(json!({"type":"hello","major":2,"capabilities":[],"future_option":true}))?;
        let reply = client.read()?;
        assert_eq!(reply["type"], "hello");
        assert_eq!(reply["major"], 2);
        assert!(reply["session_id"].is_string());
        Ok(client)
    }
    fn send(&mut self, value: Value) -> Result<()> {
        serde_json::to_writer(&mut self.socket, &value)?;
        self.socket.write_all(b"\n")?;
        Ok(())
    }
    fn read(&mut self) -> Result<Value> {
        let mut line = String::new();
        self.reader.read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }
    fn baseline(&mut self, channel: &str, epoch: u64, seq: u64) -> Result<Value> {
        self.send(json!({"type":"baseline","channel":channel,"epoch":epoch,"seq":seq,"nodes":[node("button")],"data":{"test":true},"future_option":99}))?;
        self.read()
    }
}
fn node(key: &str) -> Value {
    json!({"key":key,"kind":"rect","bounds":[0,0,20,20],"input":true,"future_style":true})
}
fn latest(
    listener: &ChannelListener,
    predicate: impl Fn(&ChannelsSnapshot) -> bool,
) -> Result<Arc<ChannelsSnapshot>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        listener.drain_notifications()?;
        if let Some(snapshot) = listener.take_latest()
            && predicate(&snapshot)
        {
            return Ok(snapshot);
        }
        anyhow::ensure!(Instant::now() < deadline, "No matching renderer update");
        let mut fd = libc::pollfd {
            fd: listener.update_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut fd, 1, 50);
        }
    }
}
#[test]
fn keyed_patches_are_atomic_and_channels_do_not_clobber_each_other() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut a = Client::connect(&path)?;
    let mut b = Client::connect(&path)?;
    assert_eq!(a.baseline("ui", 1, 1)?["status"], "applied");
    assert_eq!(b.baseline("service", 1, 1)?["status"], "applied");
    a.send(json!({"type":"patch","channel":"ui","epoch":1,"seq":2,"upsert":[node("second")],"remove":[]}))?;
    assert_eq!(a.read()?["status"], "applied");
    a.send(json!({"type":"patch","channel":"ui","epoch":1,"seq":3,"upsert":[{"key":"bad","kind":"rect","bounds":[0,0,-1,2]}],"remove":["button"]}))?;
    assert_eq!(a.read()?["status"], "rejected");
    let state = latest(&listener, |state| {
        state.channels.len() == 2 && state.channels["ui"].seq == 2
    })?;
    assert_eq!(state.channels["ui"].nodes.len(), 2);
    assert_eq!(state.channels["service"].seq, 1);
    a.send(json!({"type":"inspect","channel":"ui","request_id":"read-1"}))?;
    let response = a.read()?;
    assert_eq!(response["type"], "inspect");
    assert_eq!(response["request_id"], "read-1");
    assert_eq!(response["seq"], 2);
    assert_eq!(response["data"]["test"], true);
    a.send(json!({"type":"patch","channel":"ui","epoch":1,"seq":3,"upsert":[],"remove":[]}))?;
    assert_eq!(a.read()?["status"], "applied");
    assert!(listener.mark_presented_snapshot(&state.channels["ui"], 0.5));
    let receipt = a.read()?;
    assert_eq!(receipt["type"], "presented");
    assert_eq!(receipt["seq"], 2);
    assert!(receipt.get("_connection").is_none());
    Ok(())
}
#[test]
fn epochs_survive_more_than_64_restarts_and_disconnects() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    {
        let mut client = Client::connect(&path)?;
        for epoch in 1..=80 {
            assert_eq!(client.baseline("ui", epoch, 1)?["status"], "applied");
        }
    }
    latest(&listener, |state| {
        state
            .channels
            .get("ui")
            .is_some_and(|s| s.epoch == 80 && !s.connected)
    })?;
    let mut next = Client::connect(&path)?;
    assert_eq!(next.baseline("ui", 79, 100)?["status"], "rejected");
    assert_eq!(next.baseline("ui", 80, 2)?["status"], "applied");
    latest(&listener, |state| {
        state.channels["ui"].seq == 2 && state.channels["ui"].connected
    })?;
    Ok(())
}
#[test]
fn ownership_input_receipts_and_subscriptions_are_channel_scoped() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut a = Client::connect(&path)?;
    let mut b = Client::connect(&path)?;
    let mut subscriber = Client::connect(&path)?;
    subscriber.send(json!({"type":"subscribe","channel":"ui"}))?;
    assert_eq!(subscriber.read()?["type"], "subscribed");
    assert_eq!(a.baseline("ui", 1, 1)?["status"], "applied");
    assert_eq!(subscriber.read()?["type"], "channel_update");
    assert_eq!(b.baseline("ui", 1, 2)?["status"], "rejected");
    assert_eq!(b.baseline("ui", 2, 1)?["status"], "applied");
    assert_eq!(subscriber.read()?["epoch"], 2);
    assert!(listener.send_input("ui", 2, 1, "button", "activate", 5.0, 6.0));
    let input = b.read()?;
    assert_eq!(input["type"], "input");
    assert_eq!(input["key"], "button");
    assert!(listener.mark_presented("ui", 2, 1, 0.5));
    let receipt = b.read()?;
    assert_eq!(receipt["type"], "presented");
    assert!(receipt["change_to_presented_ms"].is_number());
    assert!(listener.send_input("ui", 1, 1, "button", "activate", 0.0, 0.0));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        listener.drain_notifications()?;
        if let Some(error) = listener.take_error() {
            assert!(error.contains("Stale"));
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    drop(b);
    assert_eq!(subscriber.read()?["connected"], false);
    Ok(())
}

#[test]
fn a_key_removed_and_upserted_in_one_patch_moves_to_the_end() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut client = Client::connect(&path)?;
    client.send(json!({"type":"baseline","channel":"ui","epoch":1,"seq":1,"nodes":[node("a"),node("b")],"data":{}}))?;
    assert_eq!(client.read()?["status"], "applied");
    client.send(json!({"type":"patch","channel":"ui","epoch":1,"seq":2,"upsert":[node("new"),node("a")],"remove":["a"]}))?;
    assert_eq!(client.read()?["status"], "applied");
    let state = latest(&listener, |state| {
        state.channels.get("ui").is_some_and(|ui| ui.seq == 2)
    })?;
    let keys: Vec<_> = state.channels["ui"]
        .nodes
        .iter()
        .map(|node| node["key"].clone())
        .collect();
    assert_eq!(keys, ["b", "new", "a"]);
    Ok(())
}

#[test]
fn typing_against_an_older_scene_is_delivered() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut client = Client::connect(&path)?;
    assert_eq!(client.baseline("desktop", 4, 1)?["status"], "applied");
    let old = latest(&listener, |state| state.channels.contains_key("desktop"))?;
    let old = old.channels["desktop"].clone();
    assert_eq!(client.baseline("desktop", 4, 2)?["status"], "applied");
    latest(&listener, |state| state.channels["desktop"].seq == 2)?;
    assert!(listener.send_input_event(&old, "button", "text", (0.0, 0.0), &json!({"text":"x"})));
    assert_eq!(client.read()?["text"], "x");
    Ok(())
}

#[test]
fn input_is_accepted_while_scenes_are_being_published() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut client = Client::connect(&path)?;
    assert_eq!(client.baseline("desktop", 1, 1)?["status"], "applied");
    let state = latest(&listener, |state| state.channels.contains_key("desktop"))?;
    let state = state.channels["desktop"].clone();
    let mut busy = Client::connect(&path)?;
    let publisher = std::thread::spawn(move || -> Result<()> {
        for seq in 1..=400 {
            busy.baseline("other", 1, seq)?;
        }
        Ok(())
    });
    let mut refused = 0;
    while !publisher.is_finished() {
        for _ in 0..50 {
            refused += u32::from(!listener.send_viewport(&state, (10, 10), 1, true));
        }
        while client.read()?["type"] != "viewport" {}
        for _ in 1..50 {
            client.read()?;
        }
    }
    publisher.join().expect("publisher")?;
    assert_eq!(refused, 0);
    Ok(())
}

#[test]
fn superseded_advisory_input_is_dropped_but_stale_activation_is_rejected() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut client = Client::connect(&path)?;
    assert_eq!(client.baseline("desktop", 4, 1)?["status"], "applied");
    let old = latest(&listener, |state| state.channels.contains_key("desktop"))?;
    let old = old.channels["desktop"].clone();
    assert_eq!(client.baseline("desktop", 4, 2)?["status"], "applied");
    let current = latest(&listener, |state| state.channels["desktop"].seq == 2)?;
    let current = current.channels["desktop"].clone();

    assert!(listener.send_input_event(&old, "button", "hover_enter", (2.0, 3.0), &json!({})));
    assert!(listener.send_input_event(&current, "button", "activate", (2.0, 3.0), &json!({})));
    let delivered = client.read()?;
    assert_eq!(delivered["event"], "activate");
    assert_eq!(delivered["seq"], 2);
    assert!(listener.take_error().is_none());

    assert!(listener.send_input_event(&old, "button", "activate", (2.0, 3.0), &json!({})));
    assert!(listener.send_input_event(&current, "button", "activate", (2.0, 3.0), &json!({})));
    assert_eq!(client.read()?["seq"], 2);
    assert!(
        listener
            .take_error()
            .is_some_and(|error| error.contains("Stale or disconnected renderer event"))
    );
    Ok(())
}

#[test]
fn a_late_click_counts_only_on_an_unchanged_target_of_a_channel_that_asks() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut client = Client::connect(&path)?;
    let label = |text: &str| {
        json!({"key":"label","parent":"button","kind":"text","text":text,"font_size":12,
            "color":[1,1,1,1],"bounds":[0,0,20,20]})
    };
    let mut states = Vec::new();
    for (seq, text) in [(1, "Open"), (2, "Open"), (3, "Close")] {
        client.send(
            json!({"type":"baseline","channel":"panel","epoch":1,"seq":seq,
            "data":{"late_gestures":true},"nodes":[
                {"key":"button","kind":"group","input":true,"input_rect":[0,0,20,20]},
                label(text)]}),
        )?;
        let ack = client.read()?;
        assert_eq!(ack["status"], "applied", "{ack}");
        let state = latest(&listener, |state| {
            state
                .channels
                .get("panel")
                .is_some_and(|panel| panel.seq == seq)
        })?;
        states.push(state.channels["panel"].clone());
        if seq == 2 {
            assert!(click(&listener, &states[0]));
            let late = client.read()?;
            assert_eq!(
                (&late["event"], &late["seq"]),
                (&json!("activate"), &json!(2))
            );
            assert!(late.get("_target").is_none());
        }
    }
    assert!(click(&listener, &states[1]) && click(&listener, &states[2]));
    assert_eq!(client.read()?["seq"], 3, "only the current click arrives");
    assert!(
        listener
            .take_error()
            .is_some_and(|error| error.contains("Stale"))
    );
    Ok(())
}
fn click(listener: &ChannelListener, state: &ChannelSnapshot) -> bool {
    listener.send_input_event(state, "button", "activate", (2.0, 3.0), &json!({}))
}

#[test]
fn advisory_input_from_old_connection_is_not_rebased_after_reconnect() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut old_client = Client::connect(&path)?;
    assert_eq!(old_client.baseline("desktop", 8, 1)?["status"], "applied");
    let old = latest(&listener, |state| state.channels.contains_key("desktop"))?;
    let old = old.channels["desktop"].clone();
    drop(old_client);
    latest(&listener, |state| !state.channels["desktop"].connected)?;

    let mut new_client = Client::connect(&path)?;
    assert_eq!(new_client.baseline("desktop", 8, 2)?["status"], "applied");
    let current = latest(&listener, |state| {
        state.channels["desktop"].connected
            && state.channels["desktop"].epoch == 8
            && state.channels["desktop"].seq == 2
    })?;
    let current = current.channels["desktop"].clone();
    assert!(listener.send_input_event(&old, "button", "focus", (0.0, 0.0), &json!({})));
    assert!(listener.send_input_event(&current, "button", "activate", (0.0, 0.0), &json!({})));
    assert_eq!(new_client.read()?["event"], "activate");
    assert!(
        listener
            .take_error()
            .is_some_and(|error| error.contains("Stale or disconnected renderer event"))
    );
    Ok(())
}

#[test]
fn wheel_metadata_reaches_only_the_displayed_channel_owner() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut client = Client::connect(&path)?;
    assert_eq!(client.baseline("chat", 3, 1)?["status"], "applied");
    let state = latest(&listener, |state| state.channels.contains_key("chat"))?;
    let snapshot = &state.channels["chat"];
    assert!(listener.send_input_event(
        snapshot,
        "button",
        "scroll",
        (5.0, 6.0),
        &json!({"delta_x":0.0,"delta_y":-4.5,"steps_x":0.0,"steps_y":-0.25})
    ));
    let input = client.read()?;
    assert_eq!(input["event"], "scroll");
    assert_eq!(input["steps_y"], -0.25);
    assert_eq!(input["delta_y"], -4.5);
    assert_eq!(input["epoch"], 3);
    let pasted = "λ".repeat(1024);
    assert!(listener.send_input_event(
        snapshot,
        "button",
        "text",
        (0.0, 0.0),
        &json!({"text":pasted})
    ));
    assert_eq!(client.read()?["text"], pasted);
    assert!(!listener.send_input_event(
        snapshot,
        "button",
        "scroll",
        (5.0, 6.0),
        &json!({"delta_y":"invalid"})
    ));
    assert!(!listener.send_input_event(
        snapshot,
        "button",
        "scroll",
        (5.0, 6.0),
        &json!({"steps_y":1_000_001})
    ));
    Ok(())
}

#[test]
fn partial_lines_bad_major_and_optional_fields_do_not_block_other_clients() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let _listener = ChannelListener::bind(&path)?;
    let mut partial = Client::raw(&path)?;
    partial
        .socket
        .write_all(b"{\"type\":\"hello\",\"major\":2")?;
    let mut good = Client::connect(&path)?;
    assert_eq!(good.baseline("other", 1, 1)?["status"], "applied");
    partial.socket.write_all(b"}\n")?;
    assert_eq!(partial.read()?["major"], 2);
    let mut old = Client::raw(&path)?;
    old.send(json!({"type":"hello","major":1}))?;
    assert_eq!(old.read()?["status"], "rejected");
    let mut unintroduced = Client::raw(&path)?;
    assert_eq!(
        unintroduced.baseline("no-hello", 1, 1)?["status"],
        "rejected"
    );
    Ok(())
}
#[test]
fn required_capabilities_reject_unknown_or_malformed_and_close() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let _listener = ChannelListener::bind(&path)?;
    for required in [
        json!(["future-capability"]),
        json!("patch"),
        Value::Null,
        json!([1]),
        json!([""]),
        json!(["x".repeat(129)]),
        json!(vec!["patch"; 33]),
        json!(["asset"]),
    ] {
        let mut client = Client::raw(&path)?;
        client.send(json!({"type":"hello","major":2,"required_capabilities":required}))?;
        let reply = client.read()?;
        assert_eq!(reply["type"], "hello");
        assert_eq!(reply["status"], "rejected");
        assert!(reply["reason"].is_string());
        assert!(!reply["session_id"].is_string());
        assert_eq!(client.reader.read_line(&mut String::new())?, 0);
    }
    let mut client = Client::raw(&path)?;
    client.send(json!({"type":"hello","major":2,"capabilities":["future-capability"],"required_capabilities":["channels","patch","inspect","input","presented","subscribe","path","layout","flow_order","image_source","letter_spacing"]}))?;
    let reply = client.read()?;
    assert!(reply["session_id"].is_string());
    assert_eq!(reply["capabilities"].as_array().map(Vec::len), Some(19));
    assert!(reply["capabilities"].as_array().is_some_and(|c| {
        ["path", "layout", "flow_order", "image_source"]
            .iter()
            .all(|name| c.contains(&json!(name)))
            && !c.contains(&json!("asset"))
    }));
    assert_eq!(client.baseline("ui", 1, 1)?["status"], "applied");
    Ok(())
}

#[test]
fn letter_spacing_outside_its_range_is_rejected() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let _listener = ChannelListener::bind(&path)?;
    let mut client = Client::connect(&path)?;
    let mut seq = 0;
    for (spacing, status) in [
        (-100.0, "applied"),
        (100.0, "applied"),
        (-100.5, "rejected"),
        (101.0, "rejected"),
        (1e39, "rejected"),
    ] {
        seq += 1;
        client.send(
            json!({"type":"baseline","channel":"ui","epoch":1,"seq":seq,"nodes":[
                {"key":"t","kind":"text","bounds":[0,0,50,20],"text":"x","letter_spacing":spacing}
            ]}),
        )?;
        assert_eq!(client.read()?["status"], status, "letter_spacing {spacing}");
    }
    Ok(())
}

#[test]
fn private_socket_cleanup_and_channel_limits_are_bounded() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut client = Client::connect(&path)?;
    for index in 0..32 {
        assert_eq!(
            client.baseline(&format!("channel-{index}"), 1, 1)?["status"],
            "applied"
        );
    }
    assert_eq!(client.baseline("overflow", 1, 1)?["status"], "rejected");
    assert_eq!(client.baseline("channel-0", 100, 1)?["status"], "applied");
    drop(listener);
    assert!(!path.exists());
    fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o755))?;
    assert!(ChannelListener::bind(&path).is_err());
    Ok(())
}

#[test]
fn oversized_frames_disconnect_without_changing_committed_state() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let listener = ChannelListener::bind(&path)?;
    let mut owner = Client::connect(&path)?;
    assert_eq!(owner.baseline("ui", 1, 1)?["status"], "applied");
    let _ = owner.socket.write_all(&vec![b'x'; 1024 * 1024 + 1]);
    let state = latest(&listener, |state| {
        state.channels.get("ui").is_some_and(|s| !s.connected)
    })?;
    assert_eq!(state.channels["ui"].seq, 1);
    let mut next = Client::connect(&path)?;
    assert_eq!(next.baseline("ui", 2, 1)?["status"], "applied");
    Ok(())
}

#[test]
fn stalled_clients_are_bounded_and_listener_remains_responsive() -> Result<()> {
    let directory = Directory::new()?;
    let path = directory.0.join("socket");
    let _listener = ChannelListener::bind(&path)?;
    let mut clients = Vec::new();
    for _ in 0..16 {
        clients.push(Client::connect(&path)?);
    }
    let mut extra = Client::raw(&path)?;
    let _ = extra.send(json!({"type":"hello","major":2}));
    assert!(extra.read().is_err());
    assert_eq!(clients[0].baseline("ui", 1, 1)?["status"], "applied");
    Ok(())
}
fn edge(key: &str) -> Value {
    json!({"key":key,"kind":"path","bounds":[0,0,20,20],"color":[1.0,0.5,0.0,1.0],
        "path":{"commands":[["M",0,0],["L",9,9]],"stroke":{"width":1}}})
}
fn giant(key: &str) -> Value {
    json!({"key":key,"kind":"path","bounds":[0,0,20,20],"color":[1.0,0.5,0.0,1.0],
        "path":{"commands":[["M",-1000000,-1000000],["C",1000000,-1000000,-1000000,1000000,1000000,1000000]],
        "stroke":{"width":16}}})
}
#[test]
fn path_scene_budgets_are_refused_before_the_ack_and_keep_the_committed_scene() -> Result<()> {
    let directory = Directory::new()?;
    let socket = directory.0.join("socket");
    let listener = ChannelListener::bind(&socket)?;
    let mut client = Client::connect(&socket)?;
    // 1365 paths x 3 scene nodes + 1 rect fills the 4096-node scene exactly.
    let mut nodes: Vec<Value> = (0..1365).map(|i| edge(&format!("e{i}"))).collect();
    nodes.push(node("button"));
    client.send(
        json!({"type":"baseline","channel":"graph","epoch":1,"seq":1,"nodes":nodes,"data":{}}),
    )?;
    assert_eq!(client.read()?["status"], "applied");
    client.send(json!({"type":"patch","channel":"graph","epoch":1,"seq":2,"upsert":[edge("e1365")],"remove":[]}))?;
    let reply = client.read()?;
    assert_eq!(reply["status"], "rejected");
    assert!(
        reply["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("path node e1365: scene exceeds 4096 rendered nodes")),
        "{reply}"
    );
    let state = latest(&listener, |state| state.channels["graph"].seq == 1)?;
    assert_eq!(state.channels["graph"].nodes.len(), 1366);
    // Fifty widest curves fit the vertex budget; a 51st exceeds it before any ack.
    let giants: Vec<Value> = (0..50).map(|i| giant(&format!("g{i}"))).collect();
    client.send(
        json!({"type":"baseline","channel":"mesh","epoch":1,"seq":1,"nodes":giants,"data":{}}),
    )?;
    assert_eq!(client.read()?["status"], "applied");
    client.send(json!({"type":"patch","channel":"mesh","epoch":1,"seq":2,"upsert":[giant("g50")],"remove":[]}))?;
    let reply = client.read()?;
    assert_eq!(reply["status"], "rejected");
    assert!(
        reply["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("path node g50: scene exceeds the path mesh budget")),
        "{reply}"
    );
    client.send(
        json!({"type":"patch","channel":"graph","epoch":1,"seq":2,"upsert":[],"remove":["e0"]}),
    )?;
    assert_eq!(
        client.read()?["status"],
        "applied",
        "the refused seq was not consumed"
    );
    Ok(())
}
fn flow_row(key: &str) -> Value {
    json!({"key":key,"kind":"rect","parent":"list","layout":{"height":10}})
}
fn flow_list(keys: &[&str]) -> Value {
    json!({"key":"list","kind":"group","bounds":[0,0,100,0],"layout":{},"children":keys})
}
#[test]
fn children_lists_must_match_the_flow_children_after_every_patch() -> Result<()> {
    let directory = Directory::new()?;
    let socket = directory.0.join("socket");
    let listener = ChannelListener::bind(&socket)?;
    let mut client = Client::connect(&socket)?;
    client.send(json!({"type":"baseline","channel":"ui","epoch":1,"seq":1,
        "nodes":[flow_list(&["a","b"]), flow_row("a"), flow_row("b")],"data":{}}))?;
    assert_eq!(client.read()?["status"], "applied");
    // A new child without its parent's list is stale by construction.
    client.send(json!({"type":"patch","channel":"ui","epoch":1,"seq":2,
        "upsert":[flow_row("mid")],"remove":[]}))?;
    let reply = client.read()?;
    assert_eq!(reply["status"], "rejected");
    assert!(
        reply["reason"]
            .as_str()
            .is_some_and(|r| r.contains("lists 2 of its 3 flow children")),
        "{reply}"
    );
    client.send(json!({"type":"patch","channel":"ui","epoch":1,"seq":2,
        "upsert":[flow_list(&["a","mid","b"]), flow_row("mid")],"remove":[]}))?;
    assert_eq!(client.read()?["status"], "applied");
    // Removing a child without resending the list is rejected too.
    client.send(json!({"type":"patch","channel":"ui","epoch":1,"seq":3,
        "upsert":[],"remove":["a"]}))?;
    assert_eq!(client.read()?["status"], "rejected");
    client.send(json!({"type":"patch","channel":"ui","epoch":1,"seq":3,
        "upsert":[flow_list(&["b","mid"])],"remove":["a"]}))?;
    assert_eq!(client.read()?["status"], "applied");
    let state = latest(&listener, |state| state.channels["ui"].seq == 3)?;
    assert_eq!(state.channels["ui"].nodes.len(), 3);
    Ok(())
}
fn noise_png(key: &str, seed: u32) -> Value {
    let side = 120u32;
    let mut state = seed.wrapping_mul(2654435761).wrapping_add(1);
    let data: Vec<u8> = (0..side * side * 3)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, side, side);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&data))
        .expect("encode");
    json!({"key":key,"kind":"image","bounds":[0,0,8,8],
        "image":{"width":side,"height":side,"png":hearth::image_data::base64_encode(&png)}})
}
/// `cargo test --release --test channels validation_timing -- --ignored --nocapture`
#[test]
#[ignore]
fn validation_timing() -> Result<()> {
    let directory = Directory::new()?;
    let socket = directory.0.join("socket");
    let listener = ChannelListener::bind(&socket)?;
    let mut client = Client::connect(&socket)?;
    for images in [0usize, 12] {
        let channel = format!("big{images}");
        let mut nodes = vec![flow_list(&[])];
        let mut keys = Vec::new();
        for i in 0..125 {
            for part in ["row", "icon", "name", "state"] {
                keys.push(format!("{part}{i}"));
            }
        }
        for key in &keys {
            nodes.push(flow_row(key));
        }
        nodes[0] = flow_list(&keys.iter().map(String::as_str).collect::<Vec<_>>());
        nodes.extend((0..images).map(|i| noise_png(&format!("photo{i}"), i as u32)));
        client.send(
            json!({"type":"baseline","channel":channel,"epoch":1,"seq":1,
            "nodes":nodes,"data":{}}),
        )?;
        assert_eq!(client.read()?["status"], "applied");
        let mut samples = Vec::new();
        for seq in 2..102u64 {
            let mut row = flow_row("row0");
            row["layout"]["height"] = json!(10 + seq % 7);
            client.send(json!({"type":"patch","channel":channel,"epoch":1,"seq":seq,
                "upsert":[row],"remove":[]}))?;
            assert_eq!(client.read()?["status"], "applied");
            let state = latest(&listener, |state| state.channels[&channel].seq == seq)?;
            samples.push(state.channels[&channel].validation_us);
        }
        samples.sort_unstable();
        println!(
            "{} nodes, {images} PNGs: one-node patch validation_us p50 {} p99 {}",
            nodes.len(),
            samples[samples.len() / 2],
            samples[samples.len() * 99 / 100]
        );
    }
    Ok(())
}
