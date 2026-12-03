use anyhow::Result;
use hearth::{
    channels::{ChannelListener, ChannelsSnapshot},
    interactive::{InteractiveScene, PointerKind},
    render,
    stage_overlay::snapshot_nodes,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

fn form() -> Vec<Value> {
    vec![
        json!({"key":"bg","kind":"rect","bounds":[0,0,400,240],"color":[0.02,0.03,0.06,1]}),
        json!({"key":"name","kind":"rect","bounds":[20,20,200,40],"color":[0.2,0.3,0.5,1],"input":true}),
        json!({"key":"label","kind":"text","bounds":[24,28,190,24],"text":"Stage","font_size":18,"color":[1,1,1,1]}),
        json!({"key":"send","kind":"rect","bounds":[20,80,100,40],"color":[0.1,0.5,0.3,1],"input":true}),
    ]
}

struct Directory(PathBuf);
impl Directory {
    fn new(tag: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!("hearth-stage-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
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
    fn connect(path: &Path) -> Result<Self> {
        let socket = UnixStream::connect(path)?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut client = Self {
            reader: BufReader::new(socket.try_clone()?),
            socket,
        };
        client.send(json!({"type":"hello","major":2,"capabilities":[]}))?;
        assert_eq!(client.read()?["type"], "hello");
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
}

fn latest(listener: &ChannelListener, seq: u64) -> Result<Arc<ChannelsSnapshot>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        listener.drain_notifications()?;
        if let Some(all) = listener.take_latest()
            && all.channels.get("stage").is_some_and(|s| s.seq >= seq)
        {
            return Ok(all);
        }
        anyhow::ensure!(Instant::now() < deadline, "No renderer update");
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
fn focus_is_opt_in_follows_pointer_and_tab_order() -> Result<()> {
    let mut legacy = InteractiveScene::new();
    legacy.apply(&form())?;
    let events = legacy.pointer(PointerKind::Press, 30.0, 30.0);
    assert!(
        events.iter().all(|e| e.event != "focus"),
        "focus must not leak into other channels"
    );

    let mut scene = InteractiveScene::new();
    scene.enable_focus();
    scene.apply(&form())?;
    let names = |events: Vec<hearth::interactive::InputEvent>| {
        events
            .into_iter()
            .map(|e| format!("{}:{}", e.event, e.key))
            .collect::<Vec<_>>()
    };
    let press = names(scene.pointer(PointerKind::Press, 30.0, 30.0));
    assert!(press.contains(&"focus:name".to_owned()));
    assert_eq!(scene.focused(), Some("name"));
    scene.pointer(PointerKind::Release, 30.0, 30.0);
    assert_eq!(names(scene.focus_cycle(false)), ["blur:name", "focus:send"]);
    assert_eq!(
        names(scene.focus_cycle(false)),
        ["blur:send", "focus:name"],
        "wraps"
    );
    assert_eq!(names(scene.focus_cycle(true)), ["blur:name", "focus:send"]);
    let outside = names(scene.pointer(PointerKind::Press, 300.0, 200.0));
    assert_eq!(outside, ["hover_leave:name", "blur:send"]);
    assert_eq!(scene.focused(), None);
    scene.pointer(PointerKind::Release, 300.0, 200.0);
    scene.focus_cycle(false);
    scene.apply(&form()[..2])?;
    assert_eq!(scene.focused(), Some("name"));
    scene.apply(&form()[..1])?;
    assert_eq!(scene.focused(), None, "focus cannot outlive its node");
    Ok(())
}

#[test]
fn hit_testing_stays_logical_while_rendering_scales() -> Result<()> {
    let mut scene = InteractiveScene::new();
    scene.set_scale(2);
    scene.apply(&form())?;
    let events = scene.pointer(PointerKind::Move, 30.0, 30.0);
    assert_eq!(events[0].key, "name");
    let gpu = pollster::block_on(hearth::gpu::Gpu::request(
        &hearth::gpu::Gpu::instance(),
        None,
    ))?;
    let pixels = render::offscreen(&gpu, &scene.scene()?, 800, 480)?;
    let at = |x: usize, y: usize| &pixels[(y * 800 + x) * 4..(y * 800 + x) * 4 + 4];
    assert_ne!(
        at(100, 80),
        at(10, 10),
        "input node covers physical 40..440 x 40..120"
    );
    assert_eq!(at(450, 80), at(10, 10), "and stops at its doubled edge");
    Ok(())
}

#[test]
fn keyboard_events_carry_generation_and_stale_ones_are_refused() -> Result<()> {
    let directory = Directory::new("relay")?;
    let path = directory.0.join("stage.sock");
    let listener = ChannelListener::bind(&path)?;
    let mut producer = Client::connect(&path)?;
    producer.send(
        json!({"type":"baseline","channel":"stage","epoch":1,"seq":1,"nodes":form(),
        "data":{"generation":"g7","revision":42}}),
    )?;
    assert_eq!(producer.read()?["status"], "applied");
    let all = latest(&listener, 1)?;
    let state = all.channels["stage"].clone();

    assert!(listener.send_input_event(
        &state,
        "name",
        "focus",
        (0.0, 0.0),
        &json!({"generation":"g7","revision":42})
    ));
    let focus = producer.read()?;
    assert_eq!(
        (focus["event"].as_str(), focus["key"].as_str()),
        (Some("focus"), Some("name"))
    );
    assert_eq!(focus["generation"], "g7");
    assert_eq!(focus["revision"], 42);

    assert!(listener.send_input_event(
        &state,
        "name",
        "text",
        (0.0, 0.0),
        &json!({"text":"é","generation":"g7","revision":42})
    ));
    let text = producer.read()?;
    assert_eq!(
        (text["event"].as_str(), text["text"].as_str()),
        (Some("text"), Some("é"))
    );

    assert!(listener.send_input_event(
        &state,
        "name",
        "keypress",
        (0.0, 0.0),
        &json!({"name":"BackSpace","modifiers":["ctrl"],"repeat":true})
    ));
    let press = producer.read()?;
    assert_eq!(press["name"], "BackSpace");
    assert_eq!(press["repeat"], true);

    assert!(
        !listener.send_input_event(
            &state,
            "name",
            "text",
            (0.0, 0.0),
            &json!({"owner_token":"x"})
        ),
        "unknown fields refused"
    );
    assert!(!listener.send_input_event(&state, "name", "explode", (0.0, 0.0), &json!({})));
    assert!(!listener.send_input_event(
        &state,
        "name",
        "text",
        (0.0, 0.0),
        &json!({"text":"x".repeat(300)})
    ));
    assert!(!listener.send_input_event(
        &state,
        "name",
        "keypress",
        (0.0, 0.0),
        &json!({"modifiers":["super"]})
    ));

    assert!(listener.send_viewport(&state, (1920, 1080), 2, true));
    let viewport = producer.read()?;
    assert_eq!(viewport["type"], "viewport");
    assert_eq!(
        (
            viewport["width"].as_u64(),
            viewport["scale"].as_u64(),
            viewport["visible"].as_bool()
        ),
        (Some(1920), Some(2), Some(true))
    );
    assert!(viewport.get("_connection").is_none());

    producer.send(json!({"type":"patch","channel":"stage","epoch":1,"seq":2,"upsert":[],"remove":[],"data":{"generation":"g8","revision":1}}))?;
    assert_eq!(producer.read()?["status"], "applied");
    latest(&listener, 2)?;
    assert!(listener.send_input_event(&state, "name", "text", (0.0, 0.0), &json!({"text":"late"})));
    producer
        .socket
        .set_read_timeout(Some(Duration::from_millis(300)))?;
    let mut line = String::new();
    let stale = producer.reader.read_line(&mut line);
    assert!(
        stale.is_err() || line.is_empty(),
        "input for a superseded state is not delivered: {line}"
    );
    assert!(listener.take_error().is_some_and(|e| e.contains("Stale")));
    Ok(())
}

#[test]
fn offline_snapshot_renders_nonblank_png_at_scale() -> Result<()> {
    let directory = Directory::new("shot")?;
    let path = directory.0.join("stage.png");
    let report = snapshot_nodes(&form(), (400, 240), 2, &path)?;
    assert_eq!(
        (report["width"].as_u64(), report["height"].as_u64()),
        (Some(800), Some(480))
    );
    assert!(report["nonblank_pixels"].as_u64().is_some_and(|n| n > 1000));
    let (width, height, _) = render::read_png(&path)?;
    assert_eq!((width, height), (800, 480));
    assert_eq!(
        fs::metadata(&path)?.permissions().mode() & 0o077,
        0,
        "private file"
    );
    snapshot_nodes(&form(), (400, 240), 1, &path)?;
    assert_eq!(
        render::read_png(&path)?.0,
        400,
        "existing screenshot is replaced"
    );
    assert!(snapshot_nodes(&form(), (0, 240), 1, &path).is_err());
    Ok(())
}
