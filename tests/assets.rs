use anyhow::{Result, ensure};
use hearth::{
    channels::{ChannelListener, ChannelsSnapshot},
    gpu::Gpu,
    interactive::{InteractiveScene, Validated, validate_nodes_with},
    render,
    resources::{AssetRoots, Waker},
    scene::{Bounds, PaintOp},
};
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

struct Dir(PathBuf);
impl Dir {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "hearth-assets-it-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("assets"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self(path))
    }
    fn assets(&self) -> PathBuf {
        self.0.join("assets")
    }
    fn roots(&self) -> Result<Arc<AssetRoots>> {
        Ok(Arc::new(AssetRoots::open(&[self.assets()])?))
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn png_with(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Result<Vec<u8>> {
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            data.extend_from_slice(&pixel(x, y));
        }
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&data)?;
    Ok(out)
}
fn png(width: u32, height: u32) -> Result<Vec<u8>> {
    png_with(width, height, |_, _| [9, 9, 9, 255])
}
fn write(dir: &Dir, name: &str, bytes: &[u8]) -> Result<()> {
    fs::write(dir.assets().join(name), bytes)?;
    Ok(())
}
fn asset_node(key: &str, asset: &str) -> Value {
    json!({"key":key,"kind":"image","bounds":[0,0,8,8],"image":{"asset":asset}})
}
fn waker() -> Waker {
    Arc::new(|| {})
}
/// Drives validation until its assets are decoded, as a channel's retry would.
fn settle(nodes: &[Value], roots: &Arc<AssetRoots>) -> Result<Vec<hearth::scene::ImageAsset>> {
    let wake = waker();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match validate_nodes_with(nodes, Some(roots), &wake)? {
            Validated::Ready(pins) => return Ok(pins),
            Validated::Held => {
                ensure!(Instant::now() < deadline, "assets never became ready");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

#[test]
fn asset_nodes_need_a_root_and_a_valid_name() -> Result<()> {
    let dir = Dir::new()?;
    write(&dir, "a.png", &png(4, 4)?)?;
    let node = [asset_node("i", "a.png")];
    assert!(InteractiveScene::new().apply(&node).is_err());
    assert!(validate_nodes_with(&node, None, &waker()).is_err());
    let roots = dir.roots()?;
    for bad in ["../a.png", "/a.png", "missing.png", "a.png/x"] {
        assert!(
            validate_nodes_with(&[asset_node("i", bad)], Some(&roots), &waker()).is_err(),
            "accepted {bad}"
        );
    }
    let mut sized = asset_node("i", "a.png");
    sized["image"]["width"] = json!(4);
    assert!(validate_nodes_with(&[sized], Some(&roots), &waker()).is_err());
    let mut both = asset_node("i", "a.png");
    both["image"]["rgba"] = json!([0, 0, 0, 0]);
    assert!(validate_nodes_with(&[both], Some(&roots), &waker()).is_err());
    Ok(())
}

#[test]
fn applying_a_scene_loads_the_asset_and_shares_it_between_nodes() -> Result<()> {
    let dir = Dir::new()?;
    write(&dir, "a.png", &png(6, 3)?)?;
    let roots = dir.roots()?;
    let nodes = [asset_node("one", "a.png"), asset_node("two", "a.png")];
    let pins = settle(&nodes, &roots)?;
    assert_eq!(pins.len(), 1);
    let mut scene = InteractiveScene::with_assets(Some(roots.clone()));
    assert!(scene.apply(&nodes)?);
    let ops = scene.scene()?.paint_ops(Bounds::new(0.0, 0.0, 64.0, 64.0));
    let ids: Vec<_> = ops
        .iter()
        .filter_map(|op| match op {
            PaintOp::Image { image, source, .. } => Some((image.clone(), *source)),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids[0].0 == ids[1].0 && ids[0].0 == pins[0]);
    assert_eq!((ids[0].1.width, ids[0].1.height), (6.0, 3.0));
    assert!(!scene.apply(&nodes)?, "an unchanged asset is not damage");
    Ok(())
}

#[test]
fn source_rectangles_crop_every_image_kind_and_are_bounds_checked() -> Result<()> {
    let dir = Dir::new()?;
    write(&dir, "a.png", &png(10, 4)?)?;
    let roots = dir.roots()?;
    let mut asset = asset_node("asset", "a.png");
    asset["source"] = json!([2, 1, 5, 3]);
    let mut rgba = json!({"key":"rgba","kind":"image","bounds":[0,0,8,8],
        "image":{"width":2,"height":2,"rgba":[0,0,0,255,0,0,0,255,0,0,0,255,0,0,0,255]},
        "source":[1,0,1,2]});
    let _pins = settle(&[asset.clone(), rgba.clone()], &roots)?;
    let mut scene = InteractiveScene::with_assets(Some(roots.clone()));
    scene.apply(&[asset.clone(), rgba.clone()])?;
    let ops = scene.scene()?.paint_ops(Bounds::new(0.0, 0.0, 64.0, 64.0));
    let sources: Vec<_> = ops
        .iter()
        .filter_map(|op| match op {
            PaintOp::Image { source, .. } => {
                Some([source.x, source.y, source.width, source.height])
            }
            _ => None,
        })
        .collect();
    assert_eq!(sources, [[2.0, 1.0, 5.0, 3.0], [1.0, 0.0, 1.0, 2.0]]);
    for bad in [
        json!([8, 0, 3, 1]),
        json!([0, 0, 0, 1]),
        json!([-1, 0, 2, 2]),
        json!([0, 0, 11, 4]),
        json!([0, 0, 1, 5]),
        json!([0, 0, null, 1]),
    ] {
        asset["source"] = bad.clone();
        assert!(scene.apply(&[asset.clone()]).is_err(), "accepted {bad}");
    }
    rgba["source"] = json!([0, 0, 3, 1]);
    assert!(scene.apply(&[rgba.clone()]).is_err());
    let text = json!({"key":"t","kind":"text","text":"x","source":[0,0,1,1]});
    assert!(scene.apply(&[text]).is_err());
    Ok(())
}

#[test]
fn a_laid_out_image_measures_as_its_source_rectangle() -> Result<()> {
    let dir = Dir::new()?;
    write(&dir, "a.png", &png(40, 20)?)?;
    let roots = dir.roots()?;
    let nodes = [
        json!({"key":"row","kind":"group","bounds":[0,0,200,100],"layout":{"direction":"row"}}),
        json!({"key":"i","kind":"image","parent":"row","layout":{},
            "image":{"asset":"a.png"},"source":[0,0,10,10]}),
    ];
    let _pins = settle(&nodes, &roots)?;
    let mut scene = InteractiveScene::with_assets(Some(roots));
    scene.apply(&nodes)?;
    let ops = scene
        .scene()?
        .paint_ops(Bounds::new(0.0, 0.0, 200.0, 100.0));
    let bounds = ops.iter().find_map(|op| match op {
        PaintOp::Image { bounds, .. } => Some(*bounds),
        _ => None,
    });
    let bounds = bounds.ok_or_else(|| anyhow::anyhow!("no image op"))?;
    assert_eq!((bounds.width, bounds.height), (10.0, 10.0));
    Ok(())
}

#[test]
fn a_channel_is_capped_at_128_assets_over_committed_state_and_patch() -> Result<()> {
    let dir = Dir::new()?;
    let tiny = png(1, 1)?;
    for i in 0..129 {
        write(&dir, &format!("a{i}.png"), &tiny)?;
    }
    let roots = dir.roots()?;
    let nodes: Vec<_> = (0..129)
        .map(|i| asset_node(&format!("n{i}"), &format!("a{i}.png")))
        .collect();
    let wake = waker();
    assert!(validate_nodes_with(&nodes[..128], Some(&roots), &wake).is_ok());
    let error = validate_nodes_with(&nodes, Some(&roots), &wake)
        .err()
        .ok_or_else(|| anyhow::anyhow!("129 assets accepted"))?;
    assert!(format!("{error:#}").contains("128"), "{error:#}");
    Ok(())
}

#[test]
fn a_channel_is_capped_at_64_mib_decoded() -> Result<()> {
    let dir = Dir::new()?;
    let full = png(4096, 4096)?;
    write(&dir, "one.png", &full)?;
    write(&dir, "two.png", &full)?;
    write(&dir, "small.png", &png(1, 1)?)?;
    let roots = dir.roots()?;
    let wake = waker();
    // One 4096x4096 image is exactly 64 MiB decoded; validation never decodes it.
    assert!(
        validate_nodes_with(&[asset_node("a", "one.png")], Some(&roots), &wake).is_ok(),
        "a single full-size asset fits"
    );
    for nodes in [
        vec![asset_node("a", "one.png"), asset_node("b", "two.png")],
        vec![asset_node("a", "one.png"), asset_node("b", "small.png")],
    ] {
        let error = validate_nodes_with(&nodes, Some(&roots), &wake)
            .err()
            .ok_or_else(|| anyhow::anyhow!("over-cap channel accepted"))?;
        assert!(format!("{error:#}").contains("budget"), "{error:#}");
    }
    let same_twice = [asset_node("a", "one.png"), asset_node("b", "one.png")];
    assert!(validate_nodes_with(&same_twice, Some(&roots), &wake).is_ok());
    Ok(())
}

#[test]
fn a_decode_failure_rejects_the_scene_once() -> Result<()> {
    let dir = Dir::new()?;
    let mut body = png(16, 16)?;
    let cut = body.len() - 16;
    body.truncate(cut);
    write(&dir, "cut.png", &body)?;
    let roots = dir.roots()?;
    let nodes = [asset_node("i", "cut.png")];
    let wake = waker();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match validate_nodes_with(&nodes, Some(&roots), &wake) {
            Err(error) => {
                assert!(format!("{error:#}").contains("cut.png"));
                return Ok(());
            }
            Ok(Validated::Ready(_)) => anyhow::bail!("truncated PNG decoded"),
            Ok(Validated::Held) => {
                ensure!(Instant::now() < deadline, "decode never failed");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

#[test]
fn pinned_assets_survive_the_cache_bound_and_go_after_their_scene() -> Result<()> {
    let dir = Dir::new()?;
    write(&dir, "a.png", &png(64, 64)?)?;
    let roots = Arc::new(AssetRoots::open_with(&[dir.assets()], 1)?);
    let nodes = [asset_node("i", "a.png")];
    let pins = settle(&nodes, &roots)?;
    roots.trim();
    assert_eq!(roots.cached_entries(), 1);
    drop(pins);
    roots.trim();
    assert_eq!(roots.cached_entries(), 0);
    assert_eq!(roots.cached_bytes(), 0);
    Ok(())
}

#[test]
fn source_crop_reaches_the_pixels() -> Result<()> {
    let Ok(gpu) = pollster::block_on(Gpu::request(&Gpu::instance(), None)) else {
        eprintln!("no GPU adapter; skipping");
        return Ok(());
    };
    let dir = Dir::new()?;
    write(
        &dir,
        "halves.png",
        &png_with(8, 4, |x, _| {
            if x < 4 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            }
        })?,
    )?;
    let mut node = asset_node("i", "halves.png");
    node["bounds"] = json!([0, 0, 8, 8]);
    node["source"] = json!([4, 0, 4, 4]);
    let roots = dir.roots()?;
    let _pins = settle(std::slice::from_ref(&node), &roots)?;
    let mut scene = InteractiveScene::with_assets(Some(roots));
    scene.apply(&[node])?;
    let pixels = render::offscreen(&gpu, &scene.scene()?, 8, 8)?;
    let center = (4 * 8 + 4) * 4;
    assert_eq!(pixels[center + 2], 255, "blue half fills the node");
    assert_eq!(pixels[center], 0);
    Ok(())
}

struct Client {
    socket: UnixStream,
    reader: BufReader<UnixStream>,
}
impl Client {
    fn raw(path: &Path) -> Result<Self> {
        let socket = UnixStream::connect(path)?;
        socket.set_read_timeout(Some(Duration::from_secs(20)))?;
        Ok(Self {
            reader: BufReader::new(socket.try_clone()?),
            socket,
        })
    }
    fn connect(path: &Path) -> Result<Self> {
        let mut client = Self::raw(path)?;
        client.send(
            &json!({"type":"hello","major":2,"required_capabilities":["asset","image_source"]}),
        )?;
        let reply = client.read()?;
        ensure!(reply["type"] == "hello", "{reply}");
        ensure!(reply["status"] != "rejected", "{reply}");
        let capabilities = reply["capabilities"].to_string();
        assert!(capabilities.contains("\"asset\"") && capabilities.contains("image_source"));
        Ok(client)
    }
    fn send(&mut self, value: &Value) -> Result<()> {
        serde_json::to_writer(&mut self.socket, value)?;
        self.socket.write_all(b"\n")?;
        Ok(())
    }
    fn read(&mut self) -> Result<Value> {
        let mut line = String::new();
        self.reader.read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }
}
fn baseline(channel: &str, seq: u64, nodes: Vec<Value>) -> Value {
    json!({"type":"baseline","channel":channel,"epoch":1,"seq":seq,"nodes":nodes})
}
fn latest(
    listener: &ChannelListener,
    predicate: impl Fn(&ChannelsSnapshot) -> bool,
) -> Result<Arc<ChannelsSnapshot>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        listener.drain_notifications()?;
        if let Some(snapshot) = listener.take_latest()
            && predicate(&snapshot)
        {
            return Ok(snapshot);
        }
        ensure!(Instant::now() < deadline, "no matching renderer update");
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
fn a_held_patch_does_not_block_other_channels_and_acks_after_its_decode() -> Result<()> {
    let dir = Dir::new()?;
    write(&dir, "huge.png", &png(4096, 2048)?)?;
    let socket = dir.0.join("socket");
    let listener = ChannelListener::bind_with_assets(&socket, Some(dir.roots()?))?;
    let mut client = Client::connect(&socket)?;
    let plain = json!({"key":"r","kind":"rect","bounds":[0,0,4,4]});
    let both = format!(
        "{}\n{}\n",
        baseline("slow", 1, vec![asset_node("i", "huge.png")]),
        baseline("fast", 1, vec![plain])
    );
    client.socket.write_all(both.as_bytes())?;
    let first = client.read()?;
    assert_eq!(first["channel"], "fast", "the other channel acks first");
    assert_eq!(first["status"], "applied");
    let second = client.read()?;
    assert_eq!(second["channel"], "slow");
    assert_eq!(second["status"], "applied");
    let state = latest(&listener, |s| s.channels.len() == 2)?;
    assert_eq!(state.channels["slow"].nodes.len(), 1);
    Ok(())
}

#[test]
fn updates_behind_a_held_patch_on_the_same_channel_apply_in_order() -> Result<()> {
    let dir = Dir::new()?;
    write(&dir, "huge.png", &png(4096, 2048)?)?;
    let socket = dir.0.join("socket");
    let listener = ChannelListener::bind_with_assets(&socket, Some(dir.roots()?))?;
    let mut client = Client::connect(&socket)?;
    let plain = json!({"key":"r","kind":"rect","bounds":[0,0,4,4]});
    let patch =
        json!({"type":"patch","channel":"ui","epoch":1,"seq":2,"upsert":[plain],"remove":[]});
    let batch = format!(
        "{}\n{}\n",
        baseline("ui", 1, vec![asset_node("i", "huge.png")]),
        patch
    );
    client.socket.write_all(batch.as_bytes())?;
    for seq in [1, 2] {
        let ack = client.read()?;
        assert_eq!(
            (ack["seq"].as_u64(), ack["status"].as_str()),
            (Some(seq), Some("applied"))
        );
    }
    let state = latest(&listener, |s| {
        s.channels.get("ui").is_some_and(|c| c.seq == 2)
    })?;
    assert_eq!(state.channels["ui"].nodes.len(), 2);
    Ok(())
}

#[test]
fn a_missing_asset_rejects_the_patch_and_leaves_the_channel_untouched() -> Result<()> {
    let dir = Dir::new()?;
    let socket = dir.0.join("socket");
    let listener = ChannelListener::bind_with_assets(&socket, Some(dir.roots()?))?;
    let mut client = Client::connect(&socket)?;
    client.send(&baseline("ui", 1, vec![]))?;
    assert_eq!(client.read()?["status"], "applied");
    client.send(&json!({"type":"patch","channel":"ui","epoch":1,"seq":2,
        "upsert":[asset_node("i","../escape.png")],"remove":[]}))?;
    let reply = client.read()?;
    assert_eq!(reply["status"], "rejected");
    let state = latest(&listener, |s| s.channels.contains_key("ui"))?;
    assert_eq!(state.channels["ui"].seq, 1);
    Ok(())
}

#[test]
fn without_asset_roots_the_listener_rejects_asset_nodes_and_keeps_other_behaviour() -> Result<()> {
    let dir = Dir::new()?;
    let socket = dir.0.join("socket");
    let _listener = ChannelListener::bind(&socket)?;
    assert!(
        Client::connect(&socket).is_err(),
        "a listener without roots must refuse a producer that requires asset"
    );
    let mut client = Client::raw(&socket)?;
    client.send(&json!({"type":"hello","major":2,"required_capabilities":["image_source"]}))?;
    let reply = client.read()?;
    assert!(reply["session_id"].is_string());
    assert!(!reply["capabilities"].to_string().contains("\"asset\""));
    client.send(&baseline("ui", 1, vec![asset_node("i", "a.png")]))?;
    assert_eq!(client.read()?["status"], "rejected");
    client.send(&baseline(
        "ui",
        2,
        vec![json!({"key":"r","kind":"rect","bounds":[0,0,4,4]})],
    ))?;
    assert_eq!(client.read()?["status"], "applied");
    Ok(())
}

#[test]
fn a_changed_file_is_decoded_off_the_frame_loop_and_swapped_in_later() -> Result<()> {
    let dir = Dir::new()?;
    write(&dir, "a.png", &png(6, 3)?)?;
    let roots = dir.roots()?;
    let nodes = [asset_node("i", "a.png")];
    let _pins = settle(&nodes, &roots)?;
    let mut scene = InteractiveScene::with_assets(Some(roots));
    scene.apply(&nodes)?;
    let size = |scene: &InteractiveScene| -> Result<(f32, f32)> {
        scene
            .scene()?
            .paint_ops(Bounds::new(0.0, 0.0, 64.0, 64.0))
            .iter()
            .find_map(|op| match op {
                PaintOp::Image { source, .. } => Some((source.width, source.height)),
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("no image op"))
    };
    assert_eq!(size(&scene)?, (6.0, 3.0));

    write(&dir, "a.tmp", &png(8, 5)?)?;
    fs::rename(dir.assets().join("a.tmp"), dir.assets().join("a.png"))?;
    scene.apply(&nodes)?;
    assert_eq!(size(&scene)?, (6.0, 3.0), "the last image stays up");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        scene.apply(&nodes)?;
        if size(&scene)? == (8.0, 5.0) {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "the new file never swapped in");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_source_past_the_image_still_shown_is_refused_not_drawn() -> Result<()> {
    let dir = Dir::new()?;
    write(&dir, "a.png", &png(6, 3)?)?;
    let roots = dir.roots()?;
    let nodes = [asset_node("i", "a.png")];
    let _pins = settle(&nodes, &roots)?;
    let mut scene = InteractiveScene::with_assets(Some(roots));
    scene.apply(&nodes)?;

    write(&dir, "a.tmp", &png(8, 5)?)?;
    fs::rename(dir.assets().join("a.tmp"), dir.assets().join("a.png"))?;
    let mut cropped = asset_node("i", "a.png");
    cropped["source"] = json!([0, 0, 8, 5]);
    assert!(scene.apply(&[cropped]).is_err());
    scene.scene()?;
    Ok(())
}
