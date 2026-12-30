use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use hearth::{
    animation_demo,
    config::Config,
    gpu::Gpu,
    panel,
    protocol::Snapshot,
    render, scene,
    wayland::{LayerOptions, SurfaceOptions, run},
    workspace_panel,
    workspaces::{Instance, WorkspaceSnapshot},
};

fn stage_command(args: Vec<String>) -> Result<()> {
    use hearth::stage_overlay::{default_control_socket, request, snapshot_scrolled};
    use serde_json::{Value, json};
    let mut args = args.into_iter();
    let action = args.next().context(STAGE_USAGE)?;
    let (mut socket, mut output, mut png) = (None::<PathBuf>, None::<String>, None::<String>);
    let (mut size, mut scale) = ((1920, 1080), 1.0);
    let mut positional = Vec::new();
    let mut inline = false;
    let mut crops = None::<Value>;
    let mut token = None::<String>;
    let mut scrolls = Vec::<(String, f32)>::new();
    let mut tooltip = None::<String>;
    let mut config = None::<PathBuf>;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                config = Some(args.next().context("--config requires a directory")?.into())
            }
            "--socket" => socket = Some(args.next().context("--socket requires a path")?.into()),
            "--output" => output = Some(args.next().context("--output requires a name")?),
            "--png" => png = Some(args.next().context("--png requires an absolute path")?),
            "--inline" => inline = true,
            "--token" => token = Some(args.next().context("--token requires a suspension token")?),
            "--crops" => {
                let text = args.next().context("--crops requires a JSON array")?;
                crops = Some(serde_json::from_str(&text).context("--crops must be JSON")?);
            }
            "--scroll" => {
                let value = args.next().context("--scroll requires KEY=PIXELS")?;
                let (key, pixels) = value
                    .split_once('=')
                    .context("--scroll requires KEY=PIXELS")?;
                scrolls.push((key.to_owned(), pixels.parse()?));
            }
            "--tooltip" => tooltip = Some(args.next().context("--tooltip requires a node KEY")?),
            "--scale" => scale = args.next().context("--scale requires 1..4")?.parse()?,
            "--size" => {
                let value = args.next().context("--size requires WIDTHxHEIGHT")?;
                let (w, h) = value
                    .split_once('x')
                    .context("--size requires WIDTHxHEIGHT")?;
                size = (w.parse()?, h.parse()?);
            }
            other if !other.starts_with("--") => positional.push(other.to_owned()),
            other => bail!("Unknown argument: {other}"),
        }
    }
    if action == "snapshot" {
        let [nodes, out] = positional.as_slice() else {
            bail!("stage snapshot requires NODES.json OUT.png");
        };
        let bytes = std::fs::read(nodes).with_context(|| format!("Cannot read {nodes}"))?;
        anyhow::ensure!(bytes.len() <= 1024 * 1024, "Nodes file exceeds 1 MiB");
        let value: Value = serde_json::from_slice(&bytes)?;
        let list = value.get("nodes").unwrap_or(&value);
        let list = list.as_array().context("Nodes must be a JSON array")?;
        let out = std::path::absolute(out)?;
        let assets = match config {
            Some(root) => {
                let config = Config::resolve(Some(&root))?;
                if let Some(fonts) = config.fonts_dir() {
                    hearth::text::load_config_fonts(&fonts)?;
                }
                if let Some(shaders) = config.shaders_dir() {
                    hearth::shader_node::install_root(&shaders)?;
                }
                let roots: Vec<PathBuf> = config
                    .assets_dir()
                    .into_iter()
                    .chain(config.asset_cache_dir()?)
                    .collect();
                (!roots.is_empty())
                    .then(|| hearth::resources::AssetRoots::open(&roots).map(Arc::new))
                    .transpose()?
            }
            None => None,
        };
        println!(
            "{}",
            snapshot_scrolled(
                list,
                size,
                scale,
                &scrolls,
                tooltip.as_deref(),
                assets,
                &out
            )?
        );
        return Ok(());
    }
    anyhow::ensure!(config.is_none(), "--config requires snapshot");
    anyhow::ensure!(scrolls.is_empty(), "--scroll requires snapshot");
    anyhow::ensure!(tooltip.is_none(), "--tooltip requires snapshot");
    anyhow::ensure!(positional.is_empty(), "{STAGE_USAGE}");
    let mut message = json!({"command": action});
    if let Some(output) = output {
        message["output"] = json!(output);
    }
    if let Some(png) = png {
        message["png"] = json!(std::path::absolute(png)?);
    }
    if inline {
        message["inline"] = json!(true);
    }
    if let Some(crops) = crops {
        message["crops"] = crops;
    }
    if let Some(token) = token {
        anyhow::ensure!(action == "resume", "--token requires resume");
        message["token"] = token.into();
    }
    let socket = match socket {
        Some(socket) => socket,
        None => default_control_socket()?,
    };
    let reply = request(&socket, &message)?;
    println!("{reply}");
    anyhow::ensure!(reply["ok"] == true, "Overlay refused: {}", reply["error"]);
    Ok(())
}

const STAGE_USAGE: &str = "hearth stage show|hide|toggle|suspend|resume|status|inspect [--socket PATH] [--output NAME] [--token TOKEN] [--png PATH] [--inline [--crops '[{\"zone\":ID,\"rect\":[X,Y,W,H]}]']]\nhearth stage snapshot NODES.json OUT.png [--size WxH] [--scale N] [--scroll KEY=PIXELS]... [--tooltip KEY] [--config DIR]";

/// Removes `--config DIR` from `args`.
fn take_config(args: &mut Vec<String>) -> Result<Option<PathBuf>> {
    let Some(at) = args.iter().position(|arg| arg == "--config") else {
        return Ok(None);
    };
    anyhow::ensure!(at + 1 < args.len(), "--config requires a directory");
    let path = args.remove(at + 1);
    args.remove(at);
    Ok(Some(path.into()))
}

/// Accepts only an optional `--config DIR` and resolves it.
fn resolve_trailing_config(args: impl Iterator<Item = String>, usage: &str) -> Result<Config> {
    let mut rest = args.collect::<Vec<_>>();
    let config = take_config(&mut rest)?;
    anyhow::ensure!(rest.is_empty(), "{usage}");
    Config::resolve(config.as_deref())
}

const HELP: &str = "hearth panel NAME [--anchor OUTPUT EDGE X Y W H [--hover] | --status | --close] [--config DIR]\n  Opens a panel named in the config root's panels.json; OUTPUT EDGE X Y W H place a popout beside the bar control (EDGE is left|right|top|bottom); --hover leaves the desktop beside it usable; --status prints open or closed; --close closes it.\n  Without a config root the built-in desktop panels apply: apps|windows|audio|bluetooth|media|tray|notifications|network|display|capture|dashboard|cheatsheet|reminders|session|share|wallpaper|tailscale|syncthing|guix|clipboard|emoji.\nhearth check [--config DIR]\n  Validates the config root's data files and checks panels.json against define-panel.\nhearth run SCRIPT --surface window|overlay|layer [--config DIR] [--channel NAME] [--title TEXT] [--size WxH] [--min-size WxH] [--monitor OUT [--host]] [--under-panels] [--edge left|right|top|bottom --thickness N [--exclusive] [--level bottom|top]] [-- ARGS...]\n  Starts a renderer and a Guile controller together; --host makes an overlay draw that output's panels.\nhearth bar --monitor OUT [--config DIR] [--edge left|right|top|bottom] [--thickness N] [--no-exclusive]\n  Runs DIR/scheme/bar.scm on a layer surface.\nhearth conversation-window PARTICIPANT ORIGIN [SESSION] [--config DIR]\nhearth stage show|hide|toggle|suspend|resume|status|inspect|snapshot ...   (see `hearth stage`)\nhearth text-layout < REQUEST.json\nRenderer: hearth [--ui-socket SOCKET] [--channel NAME] [--size WxH] [--config DIR] [--asset-root DIR] [--shader-root DIR]\n  --layer --edge left|right|top|bottom --thickness N [--exclusive] [--level background|bottom|top] [--monitor OUT] [--stall-timeout 2s|500ms|off]   edge-docked layer surface\n  --stage [--stage-control SOCKET] [--monitor OUT] [--stage-visible] [--stage-exit-on-hide] [--stage-host] [--stage-under-panels] [--stage-escape-status]   overlay\n  --window TITLE [--size WxH] [--min-size WxH]   ordinary window\n  --workspaces [--monitor NAME] [--hyprland-instance SIG]   workspace bar; or --workspace-state FILE --snapshot PNG\n  --scene | --animate | --state FILE [--view zones|activity|owner|scene] [--owner-controls] [--legacy-listen SOCKET] [--frames COUNT] [--snapshot PATH] [--animation-snapshots DIR]\nThe config root is --config DIR, else $XDG_CONFIG_HOME/hearth/active when it exists; a root that exists but is broken is an error.";

/// Loads the fonts of the config root ROOT, or of the default one.
fn load_fonts(root: Option<&std::path::Path>) -> Result<()> {
    match Config::resolve(root)?.fonts_dir() {
        Some(fonts) => hearth::text::load_config_fonts(&fonts),
        None => Ok(()),
    }
}

fn main() -> Result<()> {
    let mut raw = std::env::args().skip(1).peekable();
    if raw.peek().is_some_and(|first| first == "panel") {
        raw.next();
        return hearth::desktop_panel::run_from_args(raw);
    }
    if raw.peek().is_some_and(|first| first == "check") {
        raw.next();
        let config = resolve_trailing_config(raw, "hearth check [--config DIR]")?;
        let report = config.check()?;
        hearth::runner::check_registry(&config)?;
        println!("{report}");
        return Ok(());
    }
    if raw.peek().is_some_and(|first| first == "hub-cat") {
        raw.next();
        const USAGE: &str = "hearth hub-cat SERVICE [--hub PATH]";
        let (mut service, mut hub) = (None::<String>, None::<PathBuf>);
        while let Some(arg) = raw.next() {
            match arg.as_str() {
                "--hub" => hub = Some(raw.next().context(USAGE)?.into()),
                other if !other.starts_with("--") && service.is_none() => {
                    service = Some(other.to_owned())
                }
                _ => bail!(USAGE),
            }
        }
        return hearth::hub_client::hub_cat(&service.context(USAGE)?, hub.as_deref());
    }
    if raw.peek().is_some_and(|first| first == "run") {
        raw.next();
        return hearth::runner::run(&hearth::runner::RunSpec::parse(raw)?);
    }
    if raw.peek().is_some_and(|first| first == "bar") {
        raw.next();
        return hearth::runner::run(&hearth::runner::bar_spec(raw)?);
    }
    if raw
        .peek()
        .is_some_and(|first| first == "conversation-window")
    {
        raw.next();
        let participant = raw
            .next()
            .context("conversation-window requires a participant ID")?;
        let origin = raw
            .next()
            .context("conversation-window requires an origin")?;
        let mut rest = raw.collect::<Vec<_>>();
        let config = take_config(&mut rest)?;
        let mut rest = rest.into_iter();
        let session = rest.next();
        anyhow::ensure!(
            rest.next().is_none(),
            "conversation-window accepts participant, origin, and optional session"
        );
        let config = Config::resolve(config.as_deref())?;
        return hearth::conversation_window::run(
            &participant,
            &origin,
            session.as_deref(),
            &config,
        );
    }
    if raw.peek().is_some_and(|first| first == "text-layout") {
        anyhow::ensure!(
            raw.nth(1).is_none(),
            "text-layout reads JSON on stdin and takes no arguments"
        );
        // Measured with the fonts its caller's renderer draws; a broken root must not cost the reply.
        let _ = load_fonts(None);
        let mut input = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(std::io::stdin(), 1024 * 1024 + 1),
            &mut input,
        )?;
        let (reply, ok) = hearth::text::layout_json(&input);
        println!("{reply}");
        std::process::exit(if ok { 0 } else { 1 });
    }
    if raw.peek().is_some_and(|first| first == "stage") {
        return stage_command(raw.skip(1).collect());
    }
    let mut options = SurfaceOptions::default();
    let mut stage = false;
    let mut stage_control: Option<PathBuf> = None;
    let mut stage_visible = false;
    let mut stage_show_with_scene = false;
    let mut stage_exit_on_hide = false;
    let mut stage_host = false;
    let mut stage_under_panels = false;
    let mut stage_escape_status = false;
    let mut window_title = None;
    let mut window_min_size = None;
    let mut window_retain = false;
    let mut snapshot: Option<PathBuf> = None;
    let mut show_scene = false;
    let mut zones: Option<PathBuf> = None;
    let mut workspace_file: Option<PathBuf> = None;
    let mut monitor: Option<String> = None;
    let mut channel_size: Option<(u32, u32)> = None;
    let mut animation_snapshots: Option<PathBuf> = None;
    let mut config_root: Option<PathBuf> = None;
    let mut asset_roots: Vec<PathBuf> = Vec::new();
    let mut shader_root: Option<PathBuf> = None;
    let all_args: Vec<String> = std::env::args().skip(1).collect();
    let mut args = all_args.iter().cloned();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--listen" | "--ui-socket" => {
                options.channel_socket =
                    Some(args.next().context("--ui-socket requires a path")?.into())
            }
            "--channel" => options.channel = args.next().context("--channel requires a name")?,
            "--size" | "--min-size" => {
                let value = args.next().context("Size requires WIDTHxHEIGHT")?;
                let (width, height) = value
                    .split_once('x')
                    .context("--size requires WIDTHxHEIGHT")?;
                let (width, height) = (width.parse::<u32>()?, height.parse::<u32>()?);
                anyhow::ensure!(
                    (1..=4096).contains(&width) && (1..=4096).contains(&height),
                    "Channel size must be 1..4096 pixels per side"
                );
                if arg == "--min-size" {
                    window_min_size = Some((width, height));
                } else {
                    channel_size = Some((width, height));
                }
            }
            "--frames" => {
                options.frames = Some(args.next().context("--frames requires a count")?.parse()?)
            }
            "--snapshot" => {
                snapshot = Some(
                    args.next()
                        .context("--snapshot requires a PNG path")?
                        .into(),
                )
            }
            "--scene" => show_scene = true,
            "--view" => {
                options.view = match args
                    .next()
                    .context("--view requires zones, activity, owner, or scene")?
                    .as_str()
                {
                    "zones" => panel::View::Zones,
                    "activity" => panel::View::Activity,
                    "owner" => panel::View::Owner,
                    "scene" => panel::View::Scene,
                    other => bail!("Unknown view: {other}"),
                };
            }
            "--zones" | "--state" => {
                zones = Some(args.next().context("--state requires a JSON path")?.into())
            }
            "--legacy-listen" => {
                options.listen = Some(
                    args.next()
                        .context("--legacy-listen requires a socket path")?
                        .into(),
                )
            }
            "--workspaces" => options.workspaces = true,
            "--workspace-state" => {
                workspace_file = Some(
                    args.next()
                        .context("--workspace-state requires a JSON path")?
                        .into(),
                )
            }
            "--hyprland-instance" => {
                options.hyprland_instance = Some(
                    args.next()
                        .context("--hyprland-instance requires a signature")?,
                )
            }
            "--monitor" => {
                monitor = Some(args.next().context("--monitor requires an output name")?)
            }
            "--config" => {
                config_root = Some(args.next().context("--config requires a directory")?.into())
            }
            "--asset-root" => asset_roots.push(
                args.next()
                    .context("--asset-root requires a directory")?
                    .into(),
            ),
            "--shader-root" => {
                shader_root = Some(
                    args.next()
                        .context("--shader-root requires a directory")?
                        .into(),
                )
            }
            "--layer" | "--exclusive" => {}
            "--edge" | "--thickness" | "--stall-timeout" | "--level" => {
                args.next()
                    .with_context(|| format!("{arg} requires a value"))?;
            }
            "--owner-controls" => options.owner_controls = true,
            "--stage" => stage = true,
            "--window" => {
                stage = true;
                stage_visible = true;
                stage_exit_on_hide = true;
                window_title = Some(args.next().context("--window requires a title")?);
            }
            "--stage-visible" => stage_visible = true,
            "--stage-show-with-scene" => stage_show_with_scene = true,
            "--window-retain" => window_retain = true,
            "--stage-exit-on-hide" => stage_exit_on_hide = true,
            "--stage-host" => stage_host = true,
            "--stage-under-panels" => stage_under_panels = true,
            "--stage-escape-status" => stage_escape_status = true,
            "--stage-control" => {
                stage_control = Some(
                    args.next()
                        .context("--stage-control requires a socket path")?
                        .into(),
                )
            }
            "--animate" => options.animate = true,
            "--animation-snapshots" => {
                animation_snapshots = Some(
                    args.next()
                        .context("--animation-snapshots requires a directory")?
                        .into(),
                )
            }
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            _ => bail!("Unknown argument: {arg}"),
        }
    }
    options.layer = LayerOptions::from_args(&all_args)?;
    if config_root.is_some() || options.layer.is_some() || stage {
        load_fonts(config_root.as_deref())?;
    }
    for (flag, root) in asset_roots
        .iter()
        .map(|root| ("--asset-root", root))
        .chain(shader_root.iter().map(|root| ("--shader-root", root)))
    {
        anyhow::ensure!(
            root.is_dir(),
            "{flag} {} is not a directory",
            root.display()
        );
    }
    if let Some(root) = &shader_root {
        hearth::shader_node::install_root(root)?;
    }
    anyhow::ensure!(
        options.layer.is_none() || !stage,
        "--layer cannot be combined with --stage or --window"
    );
    let assets = (!asset_roots.is_empty())
        .then(|| {
            asset_roots.extend(hearth::capture::frame_root());
            hearth::resources::AssetRoots::open(&asset_roots).map(Arc::new)
        })
        .transpose()?;
    options.assets = assets.clone();
    anyhow::ensure!(
        window_min_size.is_none() || window_title.is_some(),
        "--min-size requires --window"
    );
    anyhow::ensure!(
        !window_retain || window_title.is_some(),
        "--window-retain requires --window"
    );
    if stage {
        anyhow::ensure!(
            !stage_host || window_title.is_none(),
            "--stage-host requires an overlay"
        );
        anyhow::ensure!(
            snapshot.is_none()
                && zones.is_none()
                && workspace_file.is_none()
                && options.listen.is_none()
                && !options.workspaces
                && !options.owner_controls
                && !show_scene
                && !options.animate
                && animation_snapshots.is_none(),
            "Stage and window presentation require a standalone scene"
        );
        let channel = if options.channel == "widget" {
            "stage".to_owned()
        } else {
            options.channel.clone()
        };
        let escaped = hearth::stage_overlay::run(hearth::stage_overlay::StageOptions {
            channel_socket: match options.channel_socket {
                Some(path) => path,
                None => hearth::stage_overlay::default_channel_socket()?,
            },
            control_socket: match stage_control {
                Some(path) => path,
                None => hearth::stage_overlay::default_control_socket()?,
            },
            channel,
            monitor,
            start_visible: stage_visible,
            show_with_scene: stage_show_with_scene,
            exit_on_hide: stage_exit_on_hide && !window_retain,
            host: stage_host,
            under_panels: stage_under_panels,
            presentation: match window_title {
                Some(title) => hearth::stage_overlay::Presentation::Window {
                    title,
                    size: channel_size.unwrap_or((744, 784)),
                    min_size: window_min_size.unwrap_or((360, 240)),
                },
                None => hearth::stage_overlay::Presentation::Overlay,
            },
            assets,
        })?;
        if escaped && stage_escape_status {
            std::process::exit(hearth::stage_overlay::ESCAPE_STATUS);
        }
        return Ok(());
    }
    anyhow::ensure!(
        stage_control.is_none()
            && !stage_host
            && !stage_visible
            && !stage_show_with_scene
            && !stage_exit_on_hide
            && !stage_escape_status,
        "Stage lifecycle options require --stage"
    );
    anyhow::ensure!(
        !options.owner_controls || (options.view == panel::View::Owner && snapshot.is_none()),
        "--owner-controls requires a native owner view"
    );
    anyhow::ensure!(
        options.channel_socket.is_none()
            || (options.listen.is_none()
                && snapshot.is_none()
                && zones.is_none()
                && !options.owner_controls
                && !options.workspaces
                && workspace_file.is_none()
                && !show_scene
                && !options.animate
                && animation_snapshots.is_none()),
        "--ui-socket requires a standalone native channel surface"
    );
    if options.channel_socket.is_some() {
        options.width = if options.channel == "weft" { 920 } else { 420 };
        options.height = if options.channel == "weft" { 900 } else { 250 };
    }
    anyhow::ensure!(
        channel_size.is_none() || options.channel_socket.is_some(),
        "--size requires --listen"
    );
    if let Some((width, height)) = channel_size {
        options.width = width;
        options.height = height;
    }
    let workspace_mode = options.workspaces || workspace_file.is_some();
    anyhow::ensure!(
        !(options.workspaces && workspace_file.is_some()),
        "Choose live --workspaces or --workspace-state"
    );
    anyhow::ensure!(
        !workspace_mode
            || !(zones.is_some()
                || options.listen.is_some()
                || show_scene
                || options.animate
                || animation_snapshots.is_some()
                || options.owner_controls
                || options.view != panel::View::Zones),
        "Workspace bar cannot be combined with Weft or scene modes"
    );
    anyhow::ensure!(
        monitor.is_none() || workspace_mode || options.layer.is_some(),
        "--monitor requires a workspace bar or a layer surface"
    );
    anyhow::ensure!(
        options.hyprland_instance.is_none() || options.workspaces,
        "--hyprland-instance requires --workspaces"
    );
    if let Some(path) = workspace_file {
        let bytes =
            std::fs::read(&path).with_context(|| format!("Cannot read {}", path.display()))?;
        anyhow::ensure!(
            bytes.len() <= 1024 * 1024,
            "Workspace snapshot exceeds 1 MiB"
        );
        let state: WorkspaceSnapshot = serde_json::from_slice(&bytes)?;
        state.validate()?;
        options.workspace_snapshot = Some(state);
    }
    if workspace_mode {
        options.width = 60;
        options.height = 1440;
        if snapshot.is_some() && options.workspaces {
            options.workspace_snapshot =
                Some(Instance::discover(options.hyprland_instance.as_deref())?.snapshot()?);
        }
    }
    let zones_mode = zones.is_some() || options.listen.is_some();
    anyhow::ensure!(
        options.view == panel::View::Zones || zones_mode || options.channel_socket.is_some(),
        "--view requires --state or --listen"
    );
    anyhow::ensure!(
        !(zones_mode && (show_scene || options.animate || animation_snapshots.is_some())),
        "Zones mode cannot be combined with a scene or animation demo"
    );
    anyhow::ensure!(
        !(options.listen.is_some() && snapshot.is_some()),
        "--legacy-listen requires a native surface"
    );
    if let Some(path) = zones {
        let bytes =
            std::fs::read(&path).with_context(|| format!("Cannot read {}", path.display()))?;
        options.snapshot = Some(Snapshot::decode(&bytes)?);
    }
    if zones_mode {
        options.width = 920;
        options.height = if options.view != panel::View::Zones {
            900
        } else {
            680
        };
    }
    if zones_mode && options.view == panel::View::Scene {
        options.width = 640;
        options.height = 400;
    }
    if let Some(directory) = animation_snapshots {
        std::fs::create_dir_all(&directory)?;
        let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
        for (name, frames) in animation_demo::SNAPSHOTS {
            let pixels =
                render::offscreen(&gpu, &animation_demo::sampled_scene(frames)?, 640, 400)?;
            let path = directory.join(name);
            render::write_png(&path, 640, 400, &pixels)?;
            println!("{}", path.display());
        }
        return Ok(());
    }
    if let Some(path) = snapshot {
        let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
        let (width, height, pixels) = if let Some(state) = &options.workspace_snapshot {
            let monitor = monitor
                .as_deref()
                .or_else(|| {
                    state
                        .monitors
                        .iter()
                        .find(|m| m.focused)
                        .map(|m| m.name.as_str())
                })
                .context("No focused monitor; specify --monitor for this snapshot")?;
            let view = workspace_panel::build(
                state,
                monitor,
                (options.width, options.height),
                7,
                &workspace_panel::Clock::now(),
                &hearth::bar_status::BarStatus::unavailable(),
                &mut workspace_panel::TrayImageCache::default(),
            )?;
            (
                options.width,
                options.height,
                render::offscreen_panel(&gpu, &view.panel, options.width, options.height)?,
            )
        } else if let Some(snapshot) = &options.snapshot {
            (
                options.width,
                options.height,
                render::offscreen_panel(
                    &gpu,
                    &panel::build(snapshot, options.width, options.height, options.view)?,
                    options.width,
                    options.height,
                )?,
            )
        } else {
            (
                640,
                400,
                render::offscreen(&gpu, &scene::demo()?, 640, 400)?,
            )
        };
        render::write_png(&path, width, height, &pixels)?;
        println!("{}", path.display());
        return Ok(());
    }
    if show_scene || options.animate {
        options.width = 640;
        options.height = 400;
        options.scene = Some(scene::demo()?);
    }
    options.monitor = monitor;
    run(options)
}
