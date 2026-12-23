use anyhow::Result;
use hearth::{
    channels::{ChannelListener, ChannelsSnapshot},
    gpu::Gpu,
    image_data::{MAX_CROP_PNG, base64_decode, base64_encode, decode_png_rgba},
    interactive::{InputRole, InteractiveScene, PointerKind},
    render,
    stage_overlay::{Command, CropRequest, crop_report, snapshot_nodes},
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

// HEARTH_REQUIRE_DISPLAY makes a missing WAYLAND_DISPLAY fail instead of skip;
// tests/nested-hyprland.sh sets both, so this guards manual runs and harness bugs.
fn display_available() -> bool {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return true;
    }
    assert!(
        std::env::var_os("HEARTH_REQUIRE_DISPLAY").is_none(),
        "HEARTH_REQUIRE_DISPLAY is set but WAYLAND_DISPLAY is not"
    );
    false
}

fn form() -> Vec<Value> {
    vec![
        json!({"key":"bg","kind":"rect","bounds":[0,0,400,240],"color":[0.02,0.03,0.06,1]}),
        json!({"key":"name","kind":"rect","bounds":[20,20,200,40],"color":[0.2,0.3,0.5,1],"input":true}),
        json!({"key":"label","kind":"text","bounds":[24,28,190,24],"text":"Stage","font_size":18,"color":[1,1,1,1]}),
        json!({"key":"send","kind":"rect","bounds":[20,80,100,40],"color":[0.1,0.5,0.3,1],"input":true}),
    ]
}

#[test]
fn private_frame_stays_private_until_a_public_scene_applies() -> Result<()> {
    fn applied(client: &mut Client) -> Result<()> {
        loop {
            let message = client.read()?;
            if message["type"] == "ack" {
                assert_eq!(message["status"], "applied", "{message}");
                return Ok(());
            }
        }
    }
    if !display_available() {
        eprintln!("private native stage test requires a Wayland display");
        return Ok(());
    }
    struct Process(std::process::Child);
    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let directory = Directory::new("private")?;
    let socket = directory.0.join("ui.sock");
    let control = directory.0.join("control.sock");
    let mut process = Process(
        std::process::Command::new(env!("CARGO_BIN_EXE_hearth"))
            .arg("--stage")
            .arg("--ui-socket")
            .arg(&socket)
            .arg("--stage-control")
            .arg(&control)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !socket.exists() || !control.exists() {
        anyhow::ensure!(
            process.0.try_wait()?.is_none(),
            "private stage exited during startup"
        );
        anyhow::ensure!(Instant::now() < deadline, "private stage startup timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut producer = Client::connect(&socket)?;
    producer.send(json!({"type":"baseline","channel":"stage","epoch":1,"seq":1,"nodes":form(),"data":{"sensitive":true}}))?;
    applied(&mut producer)?;
    loop {
        let status = hearth::stage_overlay::request(&control, &json!({"command":"status"}))?;
        if status["latest"]["seq"] == 1 {
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "private frame was not retained");
        std::thread::sleep(Duration::from_millis(20));
    }
    let inspect =
        || hearth::stage_overlay::request(&control, &json!({"command":"inspect","inline":true}));
    assert_eq!(inspect()?["ok"], false);
    producer.send(json!({"type":"patch","channel":"stage","epoch":1,"seq":2,
        "upsert":[{"key":"broken","kind":"image","bounds":[0,0,10,10],"image":{"width":1,"height":1,"png":"invalid"}}],
        "remove":[],"data":{"sensitive":false}}))?;
    loop {
        let message = producer.read()?;
        if message["type"] == "ack" {
            assert_eq!(message["status"], "rejected");
            break;
        }
    }
    assert_eq!(
        inspect()?["ok"],
        false,
        "failed public update cannot declassify retained private pixels"
    );
    producer.send(json!({"type":"patch","channel":"stage","epoch":1,"seq":3,"upsert":[],"remove":[],"data":{"sensitive":false}}))?;
    applied(&mut producer)?;
    loop {
        let status = hearth::stage_overlay::request(&control, &json!({"command":"status"}))?;
        if status["latest"]["seq"] == 3 {
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "public frame was not retained");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(inspect()?["screenshot"]["png_base64"].is_string());
    std::thread::scope(|scope| -> Result<()> {
        let started = Instant::now();
        let capture = scope.spawn(inspect);
        let mut maximum = Duration::ZERO;
        let mut samples = 0;
        while !capture.is_finished() {
            let before = Instant::now();
            let status = hearth::stage_overlay::request(&control, &json!({"command":"status"}))?;
            maximum = maximum.max(before.elapsed());
            assert_eq!(status["ok"], true);
            samples += 1;
            std::thread::sleep(Duration::from_millis(5));
        }
        let result = capture
            .join()
            .map_err(|_| anyhow::anyhow!("Capture thread panicked"))??;
        assert_eq!(result["ok"], true);
        assert!(
            samples > 0,
            "No control request overlapped the capture thread"
        );
        assert!(
            maximum < Duration::from_millis(250),
            "Control stalled during capture: {maximum:?}"
        );
        eprintln!(
            "capture={:?} control_max={maximum:?} samples={samples}",
            started.elapsed()
        );
        Ok(())
    })?;
    Ok(())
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
fn ordinary_window_preserves_scene_through_suspend_and_closes_cleanly() -> Result<()> {
    ordinary_window_lifecycle(false)
}

#[test]
fn retained_window_hides_and_reopens_on_the_same_connection() -> Result<()> {
    ordinary_window_lifecycle(true)
}

fn ordinary_window_lifecycle(retain: bool) -> Result<()> {
    if !display_available() {
        return Ok(());
    }
    struct Process(std::process::Child);
    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let directory = Directory::new("window")?;
    let socket = directory.0.join("ui.sock");
    let control = directory.0.join("control.sock");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_hearth"));
    if retain {
        command.arg("--window-retain");
    }
    let mut process = Process(
        command
            .args([
                "--window",
                "Hearth window fixture",
                "--size",
                "640x480",
                "--ui-socket",
            ])
            .arg(&socket)
            .arg("--stage-control")
            .arg(&control)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !socket.exists() || !control.exists() {
        anyhow::ensure!(
            process.0.try_wait()?.is_none(),
            "Window exited during startup"
        );
        anyhow::ensure!(Instant::now() < deadline, "Window startup timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut producer = Client::connect(&socket)?;
    producer.send(json!({"type":"baseline","channel":"stage","epoch":1,"seq":1,"nodes":form()}))?;
    let request = |value: Value| hearth::stage_overlay::request(&control, &value);
    loop {
        let status = request(json!({"command":"status"}))?;
        if status["presented"]["seq"] == 1 {
            assert_eq!(status["presentation"], "window");
            assert_eq!(status["errors"], json!([]));
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "Window did not present its scene"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let suspended = request(json!({"command":"suspend"}))?;
    assert_eq!(suspended["ok"], true, "{suspended}");
    assert_eq!(request(json!({"command":"status"}))?["visible"], false);
    let resumed = request(json!({"command":"resume","token":suspended["token"]}))?;
    assert_eq!(resumed["ok"], true, "{resumed}");
    assert_eq!(resumed["presented"]["seq"], 1);
    assert_eq!(request(json!({"command":"hide"}))?["ok"], true);
    if retain {
        assert!(process.0.try_wait()?.is_none());
        let hidden = request(json!({"command":"status"}))?;
        assert_eq!(hidden["visible"], false);
        assert_eq!(hidden["connected"], true);
        let shown = request(json!({"command":"show"}))?;
        assert_eq!(shown["ok"], true, "{shown}");
        assert_eq!(shown["presented"]["seq"], 1);
        assert!(process.0.try_wait()?.is_none());
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = process.0.try_wait()? {
            anyhow::ensure!(status.success(), "Window exited unsuccessfully: {status}");
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "Window did not exit after close");
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[test]
fn focus_feedback_is_native_and_does_not_spill_into_nested_controls() -> Result<()> {
    use hearth::{animation::Seconds, scene::Bounds};
    let mut scene = InteractiveScene::new();
    scene.enable_focus();
    let nodes = vec![
        json!({"key":"button","kind":"group","input":true,"input_role":"button","autofocus":true,"bounds":[0,0,100,100]}),
        json!({"key":"background","parent":"button","kind":"rect","bounds":[0,0,100,100],"color":[0,0,0,1],"states":{"focus":{"color":[1,0,0,1]}}}),
        json!({"key":"nested","parent":"button","kind":"rect","input":true,"bounds":[10,10,10,10],"color":[0,0,0,1],"states":{"focus":{"color":[0,1,0,1]}}}),
    ];
    let colors = |scene: &InteractiveScene| -> Result<Vec<[f32; 4]>> {
        Ok(scene
            .scene()?
            .quads(Bounds::new(0.0, 0.0, 100.0, 100.0))
            .into_iter()
            .map(|quad| quad.color)
            .collect())
    };
    scene.apply(&nodes)?;
    assert_eq!(scene.focused_role(), InputRole::Button);
    scene.advance(Seconds::new(1.0)?);
    assert_eq!(
        colors(&scene)?,
        vec![[1.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0]]
    );
    scene.focus_cycle(false);
    assert_eq!(scene.focused_role(), InputRole::Generic);
    scene.advance(Seconds::new(1.0)?);
    assert_eq!(
        colors(&scene)?,
        vec![[0.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0]]
    );
    scene.apply(&nodes)?;
    assert_eq!(scene.focused(), Some("nested"));
    scene.blur();
    scene.advance(Seconds::new(1.0)?);
    assert_eq!(colors(&scene)?, vec![[0.0, 0.0, 0.0, 1.0]; 2]);
    Ok(())
}

#[test]
fn initial_focus_is_declarative_and_does_not_steal_later_focus() -> Result<()> {
    let mut scene = InteractiveScene::new();
    scene.enable_focus();
    let nodes = vec![
        json!({"key":"query","kind":"rect","bounds":[0,0,100,40],"input":true,"autofocus":true}),
        json!({"key":"result","kind":"rect","bounds":[0,50,100,40],"input":true}),
    ];
    scene.apply(&nodes)?;
    assert_eq!(scene.focused(), Some("query"));
    scene.focus_cycle(false);
    scene.apply(&nodes)?;
    assert_eq!(scene.focused(), Some("result"));
    scene.pointer(PointerKind::Press, 200.0, 200.0);
    scene.apply(&nodes)?;
    assert_eq!(scene.focused(), None);
    let invalid = vec![json!({"key":"bad","kind":"rect","autofocus":true})];
    assert!(scene.apply(&invalid).is_err());
    Ok(())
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
        &json!({"text":"x".repeat(hearth::clipboard::MAX_PASTE_BYTES + 1)})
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
    assert_eq!(
        producer.read()?["text"],
        "late",
        "typing outruns its redraw"
    );
    assert!(listener.send_input_event(&state, "name", "activate", (0.0, 0.0), &json!({})));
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

#[test]
fn inspect_crops_parse_bounded_rectangles_and_require_inline() -> Result<()> {
    let crop = |zone: &str, rect: Value| json!({"zone":zone,"rect":rect});
    let parse = |crops: Value, inline: bool| {
        Command::parse(&json!({"command":"inspect","inline":inline,"crops":crops}))
    };
    assert_eq!(
        parse(json!([crop("photo", json!([10, 20, 300, 200]))]), true)?,
        Command::Inspect {
            png: None,
            inline: true,
            crops: vec![CropRequest {
                zone: "photo".into(),
                rect: [10.0, 20.0, 300.0, 200.0]
            }]
        }
    );
    assert!(parse(json!([crop("photo", json!([0, 0, 1, 1]))]), false).is_err());
    assert!(parse(json!(vec![crop("z", json!([0, 0, 1, 1])); 5]), true).is_err());
    for bad in [
        crop("", json!([0, 0, 1, 1])),
        crop("a b", json!([0, 0, 1, 1])),
        crop("z", json!([0, 0, 0, 1])),
        crop("z", json!([-1, 0, 1, 1])),
        crop("z", json!([0, 0, 1])),
        crop("z", json!([0, 0, 1, 99999])),
        crop("z", json!(["0", 0, 1, 1])),
    ] {
        assert!(parse(json!([bad.clone()]), true).is_err(), "{bad}");
    }
    Ok(())
}

#[test]
fn photographic_zone_crops_come_from_rendered_pixels_within_budget() -> Result<()> {
    let photo = fs::read("fixtures/image-egret-320x213.png")?;
    let source = decode_png_rgba(&photo, 320, 213)?;
    let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
    let (logical, zone) = ((1280u32, 720u32), [40.0f32, 60.0, 960.0, 639.0]);
    let nodes = vec![
        json!({"key":"bg","kind":"rect","bounds":[0,0,1280,720],"color":[0.02,0.03,0.06,1]}),
        json!({"key":"photo","kind":"image","bounds":zone,
            "image":{"width":320,"height":213,"png":base64_encode(&photo)}}),
    ];
    let frame = json!({"channel":"stage","epoch":3,"seq":9});
    for scale in [1u32, 2] {
        let mut scene = InteractiveScene::new();
        scene.set_scale(scale);
        scene.apply(&nodes)?;
        let (width, height) = (logical.0 * scale, logical.1 * scale);
        let pixels = render::offscreen(&gpu, &scene.scene()?, width, height)?;
        let crops = crop_report(
            &pixels,
            logical,
            scale,
            &[
                CropRequest {
                    zone: "photo".into(),
                    rect: zone,
                },
                CropRequest {
                    zone: "corner".into(),
                    rect: [1200.0, 680.0, 500.0, 500.0],
                },
                CropRequest {
                    zone: "whole".into(),
                    rect: [0.0, 0.0, 1280.0, 720.0],
                },
                CropRequest {
                    zone: "away".into(),
                    rect: [2000.0, 0.0, 10.0, 10.0],
                },
            ],
            &frame,
        );
        let mut total = 0;
        for crop in &crops[..3] {
            let png = base64_decode(crop["png_base64"].as_str().unwrap_or_default())?;
            assert!(png.len() <= MAX_CROP_PNG, "{} bytes", png.len());
            assert_eq!(crop["bytes"].as_u64(), Some(png.len() as u64));
            total += png.len();
            let (w, h) = (
                crop["width"].as_u64().unwrap_or(0) as u32,
                crop["height"].as_u64().unwrap_or(0) as u32,
            );
            decode_png_rgba(&png, w, h)?;
            assert_eq!(crop["frame"], frame);
            assert!(
                crop["source"]
                    .as_str()
                    .is_some_and(|s| s.contains("not a compositor capture"))
            );
        }
        assert!(total <= 4 * MAX_CROP_PNG);
        let photo_crop = &crops[0];
        let divisor = photo_crop["divisor"].as_u64().unwrap_or(0) as u32;
        assert_eq!(
            photo_crop["physical_rect"],
            json!([40 * scale, 60 * scale, 960 * scale, 639 * scale])
        );
        assert_eq!(
            photo_crop["width"].as_u64(),
            Some(u64::from((960 * scale).div_ceil(divisor)))
        );
        assert_eq!(photo_crop["clipped"], false);
        // The crop shows the photograph, not the background: its mean colour matches the source.
        let png = base64_decode(photo_crop["png_base64"].as_str().unwrap_or_default())?;
        let (w, h) = (
            photo_crop["width"].as_u64().unwrap_or(0) as u32,
            photo_crop["height"].as_u64().unwrap_or(0) as u32,
        );
        let mean = |rgba: &[u8]| -> [f64; 3] {
            let n = (rgba.len() / 4) as f64;
            [0, 1, 2].map(|c| {
                rgba.iter()
                    .skip(c)
                    .step_by(4)
                    .map(|&v| f64::from(v))
                    .sum::<f64>()
                    / n
            })
        };
        let (shown, original) = (mean(&decode_png_rgba(&png, w, h)?), mean(&source));
        for c in 0..3 {
            assert!(
                (shown[c] - original[c]).abs() < 6.0,
                "{shown:?} vs {original:?}"
            );
        }
        assert_eq!(crops[1]["clipped"], true);
        assert_eq!(crops[1]["rect"], json!([1200.0, 680.0, 80.0, 40.0]));
        assert!(
            crops[3]["error"]
                .as_str()
                .is_some_and(|e| e.contains("outside"))
        );
        assert!(crops[3].get("png_base64").is_none());
    }
    Ok(())
}
