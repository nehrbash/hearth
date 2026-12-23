use anyhow::{Context, Result, ensure};
use hearth::{
    channels::{ChannelListener, ChannelsSnapshot},
    gpu::Gpu,
    graph::{self, Graph, GraphEvent, Spec},
    graph_sim::{self, Body, Physics, Sim},
    interactive::{InteractiveScene, PointerKind, validate_nodes},
    render,
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    time::{Duration, Instant},
};

const SIZE: [f32; 2] = [800.0, 600.0];

fn body(x: f32, y: f32, radius: f32) -> Body {
    Body {
        pos: [x, y],
        radius,
        target_radius: radius,
        ..Body::default()
    }
}

fn close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 0.01,
        "expected {expected}, got {actual}"
    );
}

fn sim(bodies: Vec<Body>, edges: &[[u32; 2]], physics: Physics) -> Sim {
    Sim::new(bodies, edges, physics, [1000.0, 800.0])
}

fn pair() -> Vec<Body> {
    vec![body(-50.0, 0.0, 5.0), body(50.0, 0.0, 5.0)]
}

#[test]
fn one_step_matches_hand_computed_forces() {
    let mut free = sim(pair(), &[], Physics::default());
    free.step();
    close(free.bodies[0].pos[0], -50.12);
    close(free.bodies[1].pos[0], 50.12);
    close(free.alpha(), 0.978);

    let mut spring = sim(pair(), &[[0, 1]], Physics::default());
    spring.step();
    close(spring.bodies[0].pos[0], -53.72);
    close(spring.bodies[1].pos[0], 53.72);

    let physics = Physics {
        repulsion: 0.0,
        ..Physics::default()
    };
    let mut collide = sim(
        vec![body(-5.0, 0.0, 10.0), body(5.0, 0.0, 10.0)],
        &[],
        physics,
    );
    collide.step();
    close(collide.bodies[0].pos[0], -11.6);
    close(collide.bodies[1].pos[0], 11.6);
}

#[test]
fn an_isolated_body_stays_put_and_pushes_the_others() {
    let physics = Physics {
        repulsion: 0.0,
        ..Physics::default()
    };
    let mut middle = body(0.0, 0.0, 10.0);
    middle.isolated = true;
    let bodies = vec![middle, body(20.0, 0.0, 5.0), body(-20.0, 0.0, 5.0)];
    let mut sim = sim(bodies, &[], physics);
    sim.step();
    close(sim.bodies[0].pos[0], 0.0);
    close(sim.bodies[1].pos[0], 24.2);
    close(sim.bodies[2].pos[0], -24.2);
}

#[test]
fn fifty_steps_follow_the_spring_recurrence() {
    let mut sim = sim(pair(), &[[0, 1]], Physics::default());
    let (mut x, mut v, mut alpha) = (50.0f32, 0.0f32, 1.0f32);
    for _ in 0..50 {
        sim.step();
        let d = 2.0 * x;
        let mut outward = 2000.0 / (d * d) * alpha;
        if d < 22.0 {
            outward += (22.0 - d) * 0.5;
        }
        outward -= (d - 130.0) * 0.2 * alpha;
        v = ((v + outward) * 0.6).clamp(-30.0, 30.0);
        x += v;
        alpha *= 0.978;
    }
    close(sim.bodies[1].pos[0], x);
    close(sim.bodies[0].pos[0], -x);
}

fn star(count: usize) -> (Vec<Body>, Vec<[u32; 2]>) {
    let bodies = (0..count)
        .map(|i| {
            let [x, y] = graph_sim::seed(i, count, SIZE);
            body(x, y, 8.0)
        })
        .collect();
    let edges = (1..count as u32).map(|i| [0, i]).collect();
    (bodies, edges)
}

#[test]
fn layout_is_deterministic_centred_and_settles() {
    let run = || {
        let (bodies, edges) = star(60);
        let mut sim = Sim::new(bodies, &edges, Physics::default(), SIZE);
        let mut steps = 0;
        while sim.running() && steps < 1000 {
            sim.step();
            steps += 1;
        }
        (sim, steps)
    };
    let (first, steps) = run();
    let (second, _) = run();
    assert_eq!(first.bodies, second.bodies);
    assert!(!first.running());
    assert!(steps <= Physics::default().ticks);
    for axis in 0..2 {
        let mean = first.bodies.iter().map(|b| b.pos[axis]).sum::<f32>() / 60.0;
        assert!(mean.abs() < 0.05, "centroid drifted to {mean}");
    }
}

#[test]
fn pinned_bodies_do_not_move() {
    let mut bodies = pair();
    bodies[0].pin = Some([-50.0, 0.0]);
    let mut sim = sim(bodies, &[[0, 1]], Physics::default());
    for _ in 0..20 {
        sim.step();
    }
    assert_eq!(sim.bodies[0].pos, [-50.0, 0.0]);
}

#[test]
fn step_prefers_near_and_on_axis() {
    let go = |nodes: &[[f32; 2]]| {
        graph_sim::directional(nodes.iter().copied().enumerate(), [0.0; 2], [1.0, 0.0])
    };
    assert_eq!(go(&[[100.0, 0.0], [60.0, 60.0], [-50.0, 0.0]]), Some(0));
    assert_eq!(go(&[[200.0, 0.0], [60.0, 60.0]]), Some(1));
    assert_eq!(go(&[[10.0, 100.0], [-50.0, 0.0]]), None);
}

#[test]
fn hit_takes_the_preferred_disc_then_the_nearest() {
    let discs = [(0, [0.0, 0.0], 20.0), (1, [10.0, 0.0], 20.0)];
    assert_eq!(graph_sim::hit(discs, [9.0, 0.0], 2.0, &[]), Some(1));
    assert_eq!(graph_sim::hit(discs, [9.0, 0.0], 2.0, &[0]), Some(0));
    assert_eq!(graph_sim::hit(discs, [31.0, 0.0], 2.0, &[]), Some(1));
    assert_eq!(graph_sim::hit(discs, [40.0, 0.0], 2.0, &[]), None);
}

fn model_json(ids: &[&str], edges: &[u32]) -> Value {
    let n = ids.len();
    json!({
        "styles": [{"fill": [1, 0, 0, 1]}],
        "ids": ids,
        "style": vec![0; n],
        "radius": vec![320; n],
        "glow": vec![0; n],
        "label": vec![""; n],
        "edges": edges,
    })
}

fn spec_json(n: usize) -> Value {
    json!({"model": "m", "classes": [{"radius": [1, 0]}], "class": vec![0; n]})
}

fn with(mut value: Value, name: &str, field: Value) -> Value {
    value[name] = field;
    value
}

fn graph_of(ids: &[&str], edges: &[u32], spec: Value) -> Result<Graph> {
    let mut graph = Graph::new(
        graph::model(&model_json(ids, edges))?,
        Spec::parse(&spec)?,
        SIZE,
    );
    graph.settle(None);
    graph.take_events();
    Ok(graph)
}

fn at(graph: &Graph, id: &str) -> Result<[f32; 2]> {
    Ok(graph.node_screen(id).context("node is not laid out")?.0)
}

fn actions(events: &[GraphEvent]) -> Vec<&str> {
    events
        .iter()
        .map(|e| e.action)
        .filter(|a| matches!(*a, "select" | "activate" | "step"))
        .collect()
}

#[test]
fn a_settled_graph_stops_asking_for_frames() -> Result<()> {
    let graph = graph_of(&["a", "b"], &[0, 1], spec_json(2))?;
    assert!(graph.laid_out());
    assert!(!graph.busy());
    assert!(!graph.idling());
    let orbiting = graph_of(&["a"], &[], with(spec_json(1), "orbit", json!(true)))?;
    assert!(orbiting.idling());
    Ok(())
}

#[test]
fn positions_survive_a_model_change() -> Result<()> {
    let mut graph = graph_of(&["a", "b"], &[0, 1], spec_json(2))?;
    let before = graph.body("a").context("a")?;
    let next = graph::model(&model_json(&["c", "b", "a"], &[2, 1, 0, 2]))?;
    assert!(graph.update(next, Spec::parse(&spec_json(3))?, SIZE));
    assert_eq!(graph.body("a"), Some(before));
    assert!(graph.body("c").is_some());
    close(graph.alpha(), 0.18);
    Ok(())
}

#[test]
fn a_short_movement_is_a_click_and_a_longer_one_drags() -> Result<()> {
    let mut graph = graph_of(&["a", "b"], &[0, 1], spec_json(2))?;
    let start = at(&graph, "a")?;
    let body = graph.body("a");

    graph.press(start);
    graph.motion([start[0] + 3.0, start[1]]);
    graph.release([start[0] + 3.0, start[1]]);
    assert_eq!(graph.body("a"), body);
    assert_eq!(actions(&graph.take_events()), ["select"]);

    let neighbour = graph.body("b");
    let end = [start[0] + 200.0, start[1]];
    graph.press(start);
    graph.motion(end);
    for _ in 0..30 {
        graph.advance(0.016, None);
    }
    close(at(&graph, "a")?[0], end[0]);
    assert_ne!(graph.body("b"), neighbour);
    graph.release(end);
    assert!(actions(&graph.take_events()).is_empty());
    Ok(())
}

#[test]
fn neighbours_are_reported_with_nothing_selected() -> Result<()> {
    let mut graph = Graph::new(
        graph::model(&model_json(&["a", "b", "c"], &[0, 1]))?,
        Spec::parse(&spec_json(3))?,
        SIZE,
    );
    graph.settle(None);
    let events = graph.take_events();
    let near = events
        .iter()
        .rfind(|e| e.action == "near")
        .context("no near event")?;
    assert_eq!(near.node, None);
    assert!(near.near.iter().flatten().any(Option::is_some));
    Ok(())
}

#[test]
fn clicking_the_selected_node_activates_it() -> Result<()> {
    let spec = with(spec_json(1), "selected", json!({"node": "a", "radius": 30}));
    let mut graph = graph_of(&["a"], &[], spec)?;
    let point = at(&graph, "a")?;
    graph.press(point);
    graph.release(point);
    assert_eq!(actions(&graph.take_events()), ["activate"]);
    Ok(())
}

#[test]
fn a_command_runs_once_per_id() -> Result<()> {
    let spec = |id: u64, dim: f32| {
        let line = json!([1, [1, 1, 1, 1]]);
        let spec = with(spec_json(2), "selected", json!({"node": "a", "radius": 30}));
        let spec = with(
            spec,
            "focus",
            json!({"dim": dim, "incident": line, "other": line, "idle": line}),
        );
        with(
            spec,
            "command",
            json!({"id": id, "op": "step", "direction": [1, 0]}),
        )
    };
    let mut graph = graph_of(&["a", "b"], &[0, 1], spec_json(2))?;
    let model = graph::model(&model_json(&["a", "b"], &[0, 1]))?;
    let mut steps = |spec: Value| -> Result<Vec<Option<u64>>> {
        graph.update(model.clone(), Spec::parse(&spec)?, SIZE);
        Ok(graph
            .take_events()
            .iter()
            .filter(|e| e.action == "step")
            .map(|e| e.command_id)
            .collect())
    };
    assert_eq!(steps(spec(1, 0.5))?, [Some(1)]);
    assert!(steps(spec(1, 0.4))?.is_empty());
    assert_eq!(steps(spec(2, 0.4))?, [Some(2)]);
    Ok(())
}

#[test]
fn wheel_zoom_is_clamped_and_keeps_the_pointed_node() -> Result<()> {
    let mut graph = graph_of(&["a", "b"], &[0, 1], spec_json(2))?;
    let point = at(&graph, "a")?;
    graph.wheel(point, -1.0);
    close(graph.camera()[2], 1.12);
    close(at(&graph, "a")?[0], point[0]);
    close(at(&graph, "a")?[1], point[1]);
    for _ in 0..10 {
        graph.wheel(point, -8.0);
    }
    close(graph.camera()[2], 4.0);
    for _ in 0..10 {
        graph.wheel(point, 8.0);
    }
    close(graph.camera()[2], 0.25);
    graph.wheel(point, f32::NAN);
    close(graph.camera()[2], 0.25);
    Ok(())
}

#[test]
fn malformed_graphs_are_rejected_and_missing_art_is_not() -> Result<()> {
    let good = || model_json(&["a", "b"], &[0, 1]);
    for bad in [
        with(good(), "style", json!([0])),
        with(good(), "style", json!([0, 1])),
        with(good(), "edges", json!([0, 2])),
        with(good(), "edges", json!([1, 1])),
        with(good(), "edges", json!([0])),
        with(good(), "ids", json!(["a", "a"])),
        with(good(), "radius", json!([320, 1e9])),
        model_json(
            &(0..=graph::MAX_NODES)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            &[],
        ),
    ] {
        ensure!(graph::model(&bad).is_err(), "accepted {bad}");
    }
    for bad in [
        with(spec_json(2), "class", json!([0, 1])),
        with(spec_json(2), "place", json!([[0, 1e9, 0, 0, 0]])),
        with(spec_json(2), "pick", json!({"node": "a", "radius": -1})),
    ] {
        ensure!(Spec::parse(&bad).is_err(), "accepted {bad}");
    }
    let model = graph::model(&good())?;
    assert!(Spec::parse(&spec_json(1))?.check(&model).is_err());
    let placed = with(spec_json(2), "place", json!([[2, 0, 0, 0, 0]]));
    assert!(Spec::parse(&placed)?.check(&model).is_err());

    let missing = with(good(), "image", json!(["gone.png", null]));
    let mut graph = Graph::new(graph::model(&missing)?, Spec::parse(&spec_json(2))?, SIZE);
    graph.settle(None);
    assert!(graph.laid_out());
    assert!(!graph.busy());
    Ok(())
}

fn scene_nodes() -> Vec<Value> {
    vec![
        json!({"key":"m","kind":"graph_model","model":model_json(&["a","b"], &[0, 1])}),
        json!({"key":"g","kind":"graph","bounds":[100,50,800,600],"input":true,
               "graph":spec_json(2)}),
    ]
}

fn centre(scene: &InteractiveScene, id: &str) -> Result<[f32; 2]> {
    let graph = scene.graph("g").context("graph")?;
    let [x, y] = at(graph, id)?;
    Ok([x + 100.0, y + 50.0])
}

#[test]
fn a_scene_routes_pointer_and_wheel_to_the_graph() -> Result<()> {
    let mut scene = InteractiveScene::new();
    scene.apply(&scene_nodes())?;
    scene.settle();
    scene.take_graph_events();
    let [x, y] = centre(&scene, "a")?;
    scene.pointer(PointerKind::Press, x, y);
    scene.pointer(PointerKind::Release, x, y);
    let events = scene.take_graph_events();
    let select = events
        .iter()
        .find(|(_, e)| e.action == "select")
        .context("no select event")?;
    assert_eq!(select.0, "g");
    assert_eq!(select.1.node.as_deref(), Some("a"));
    assert!(select.1.near.is_some());
    assert!(scene.graph_wheel(x, y, -1.0));
    assert!(!scene.graph_wheel(10.0, 10.0, -1.0));
    Ok(())
}

#[test]
fn an_anchored_group_follows_its_node() -> Result<()> {
    let mut nodes = scene_nodes();
    nodes.push(json!({"key":"card","kind":"group","bounds":[0,0,40,40],
                      "anchor_to":{"graph":"g","node":"a","edge":"right"}}));
    nodes.push(json!({"key":"button","kind":"rect","parent":"card",
                      "bounds":[0,0,10,10],"input":true}));
    let mut scene = InteractiveScene::new();
    scene.apply(&nodes)?;
    scene.settle();
    let [x, y] = centre(&scene, "a")?;
    assert_eq!(scene.input_at(x + 25.0, y + 5.0).as_deref(), Some("button"));
    Ok(())
}

#[test]
fn references_to_other_nodes_are_checked() {
    let nodes = scene_nodes();
    assert!(validate_nodes(&nodes).is_ok());
    assert!(validate_nodes(&nodes[1..]).is_err());
    let mut dangling = nodes;
    dangling.push(json!({"key":"card","kind":"group","anchor_to":{"graph":"m","node":"a"}}));
    assert!(validate_nodes(&dangling).is_err());
}

#[test]
fn capture_keys_apply_to_the_focused_input_only() -> Result<()> {
    let field = |keys: Value| {
        json!({"key":"field","kind":"rect","bounds":[0,0,20,20],"input":true,
               "autofocus":true,"capture_keys":keys})
    };
    let mut scene = InteractiveScene::new();
    scene.enable_focus();
    scene.apply(&[field(json!(["Tab"]))])?;
    assert!(scene.captures_key("Tab"));
    assert!(!scene.captures_key("Escape"));
    scene.apply(&[field(json!([]))])?;
    assert!(!scene.captures_key("Tab"));
    assert!(validate_nodes(&[field(json!(["Return"]))]).is_err());
    let inert = json!({"key":"x","kind":"rect","bounds":[0,0,1,1],"capture_keys":["Tab"]});
    assert!(validate_nodes(&[inert]).is_err());
    Ok(())
}

#[test]
fn graph_events_pass_the_channel_whitelist() -> Result<()> {
    let directory = std::env::temp_dir().join(format!("hearth-graph-{}", std::process::id()));
    std::fs::create_dir(&directory)?;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    let result = whitelist(&directory.join("socket"));
    std::fs::remove_dir_all(&directory)?;
    result
}

fn whitelist(path: &std::path::Path) -> Result<()> {
    let listener = ChannelListener::bind(path)?;
    let mut socket = UnixStream::connect(path)?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(socket.try_clone()?);
    let mut read = move || -> Result<Value> {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    };
    let mut send = |value: Value| -> Result<()> {
        serde_json::to_writer(&mut socket, &value)?;
        socket.write_all(b"\n")?;
        Ok(())
    };
    send(json!({"type":"hello","major":2,"capabilities":[]}))?;
    let hello = read()?;
    for name in ["graph", "shapes", "key_capture"] {
        ensure!(
            hello["capabilities"]
                .as_array()
                .is_some_and(|list| list.iter().any(|c| c == name)),
            "{name} is not advertised: {hello}"
        );
    }
    send(json!({"type":"baseline","channel":"ui","epoch":1,"seq":1,
                "nodes":scene_nodes(),"data":{}}))?;
    ensure!(read()?["status"] == "applied");
    let deadline = Instant::now() + Duration::from_secs(2);
    let snapshot: std::sync::Arc<ChannelsSnapshot> = loop {
        listener.drain_notifications()?;
        if let Some(snapshot) = listener.take_latest()
            && snapshot.channels.contains_key("ui")
        {
            break snapshot;
        }
        ensure!(Instant::now() < deadline, "no renderer update");
        std::thread::sleep(Duration::from_millis(2));
    };
    let state = &snapshot.channels["ui"];
    let deliver = |extra: Value| listener.send_input_event(state, "g", "graph", (0.0, 0.0), &extra);
    assert!(deliver(
        json!({"action":"select","node":"a","near":[null,"b",null,null],
                           "zoom":1.0})
    ));
    assert!(deliver(
        json!({"action":"step","node":null,"zoom":1.0,"command_id":4})
    ));
    assert!(!deliver(json!({"action":"delete","node":"a"})));
    assert!(!deliver(json!({"action":"near","near":["a"]})));
    assert_eq!(read()?["action"], "select");
    Ok(())
}

#[test]
fn a_settled_graph_paints_its_nodes() -> Result<()> {
    let Ok(gpu) = pollster::block_on(Gpu::request(&Gpu::instance(), None)) else {
        return Ok(());
    };
    let mut scene = InteractiveScene::new();
    scene.apply(&scene_nodes())?;
    scene.settle();
    let [width, height] = [1000u32, 700u32];
    let pixels = render::offscreen(&gpu, &scene.scene()?, width, height)?;
    let pixel = |[x, y]: [f32; 2]| {
        let start = (y as usize * width as usize + x as usize) * 4;
        pixels[start..start + 4].to_vec()
    };
    let node = pixel(centre(&scene, "a")?);
    assert!(node[0] > 200 && node[1] < 60, "no disc: {node:?}");
    assert_ne!(node, pixel([2.0, 2.0]));
    Ok(())
}
