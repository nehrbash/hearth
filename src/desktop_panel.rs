use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{Read, Seek, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    config::Config,
    shell::{Host, Relay},
    stage_overlay,
    wayland::{Edge, Shutdown},
    window_host,
};

use crate::config::PanelAlign;
pub use crate::config::PanelSpec as PanelEntry;
pub use crate::config::PanelSurface as Surface;

/// How long a dismissed panel may take to animate out and stop its workers.
const LEAVE_LIMIT: Duration = Duration::from_secs(6);

/// The panel manifest: panel name to presentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest(BTreeMap<String, PanelEntry>);

const BUILTIN_PANELS: [(&str, Surface, u32, u32); 21] = [
    ("audio", Surface::Popout, 744, 784),
    ("bluetooth", Surface::Popout, 744, 784),
    ("notifications", Surface::Popout, 744, 784),
    ("tray", Surface::Popout, 744, 784),
    ("media", Surface::Popout, 744, 784),
    ("network", Surface::Popout, 744, 784),
    ("display", Surface::Popout, 744, 784),
    ("capture", Surface::Popout, 744, 784),
    ("dashboard", Surface::Popout, 744, 784),
    ("apps", Surface::Overlay, 744, 784),
    ("windows", Surface::Overlay, 744, 784),
    ("clipboard", Surface::Overlay, 744, 784),
    ("emoji", Surface::Overlay, 744, 784),
    ("cheatsheet", Surface::Window, 1240, 840),
    ("reminders", Surface::Window, 744, 784),
    ("session", Surface::Window, 744, 784),
    ("share", Surface::Window, 744, 784),
    ("wallpaper", Surface::Window, 744, 784),
    ("tailscale", Surface::Window, 744, 784),
    ("syncthing", Surface::Window, 744, 784),
    ("guix", Surface::Window, 744, 784),
];

impl Manifest {
    /// The panels deployed before manifests existed.
    pub fn builtin() -> Self {
        Self(
            BUILTIN_PANELS
                .iter()
                .map(|&(name, surface, max_width, max_height)| {
                    (
                        name.to_owned(),
                        PanelEntry {
                            surface,
                            align: PanelAlign::default(),
                            max_width,
                            max_height,
                            min_width: (name == "cheatsheet").then_some(840),
                            min_height: (name == "cheatsheet").then_some(600),
                            hosted: false,
                            exclusive: true,
                            every_output: false,
                        },
                    )
                })
                .collect(),
        )
    }

    /// The config's `panels.json`; the built-in list when the root has none.
    pub fn from_config(config: &Config) -> Result<Self> {
        if config.panels_file().is_none() {
            return Ok(Self::builtin());
        }
        Ok(Self(config.panels()?.0))
    }

    pub fn get(&self, name: &str) -> Option<&PanelEntry> {
        self.0.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

/// The bar edge and the activating control's rectangle, in output logical pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Anchor {
    pub output: String,
    pub edge: Edge,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

fn valid_output(output: &str) -> bool {
    !output.is_empty()
        && output
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn finite(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|value| value.is_finite())
}

impl Anchor {
    /// From `OUTPUT EDGE X Y W H`.
    pub fn from_fields(fields: &[&str]) -> Option<Self> {
        let [output, edge, x, y, width, height] = fields else {
            return None;
        };
        let (width, height) = (finite(width)?, finite(height)?);
        (valid_output(output) && width >= 0.0 && height >= 0.0).then_some(())?;
        Some(Self {
            output: (*output).to_owned(),
            edge: Edge::parse(edge).ok()?,
            x: finite(x)?,
            y: finite(y)?,
            width,
            height,
        })
    }

    /// The `--anchor` values the panel controller takes.
    fn fields(&self) -> [String; 6] {
        [
            self.output.clone(),
            self.edge.as_str().to_owned(),
            self.x.to_string(),
            self.y.to_string(),
            self.width.to_string(),
            self.height.to_string(),
        ]
    }

    /// `HEARTH_PANEL_ANCHOR` ("OUTPUT BAR_WIDTH Y", Y the control's centre) for
    /// `desktop-ui.scm`, which places only beside a right-edge bar whose width
    /// is the anchor's; other edges get `None` and a centred panel.
    fn legacy_field(&self) -> Option<String> {
        (self.edge == Edge::Right).then(|| {
            format!(
                "{} {} {}",
                self.output,
                self.width.round() as u32,
                (self.y + self.height / 2.0).round()
            )
        })
    }
}

#[derive(Debug, PartialEq)]
pub struct PanelArgs {
    pub name: String,
    pub anchor: Option<Anchor>,
    pub config: Option<PathBuf>,
    /// Opened by hovering: takes input only over its card and never replaces an open panel.
    pub hover: bool,
    pub query: Option<Query>,
}

/// What to do about a panel that may be open, instead of opening it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Query {
    Status,
    Close,
}

/// Parses `NAME [--anchor OUTPUT EDGE X Y W H [--hover] | --status | --close] [--config DIR]`.
pub fn parse_args(mut args: impl Iterator<Item = String>) -> Result<PanelArgs> {
    let mut name = None;
    let mut anchor = None;
    let mut config = None;
    let mut hover = false;
    let mut query = None;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--hover" => hover = true,
            "--status" => query = Some(Query::Status),
            "--close" => query = Some(Query::Close),
            "--anchor" => {
                let fields: Vec<String> = args.by_ref().take(6).collect();
                let refs: Vec<&str> = fields.iter().map(String::as_str).collect();
                anchor = Some(Anchor::from_fields(&refs).context(
                    "--anchor takes OUTPUT EDGE X Y W H (edge left|right|top|bottom, pixel values)",
                )?);
            }
            "--config" => {
                config = Some(PathBuf::from(
                    args.next().context("--config requires a directory")?,
                ));
            }
            flag if flag.starts_with("--") => bail!("Unknown panel option {flag}"),
            _ => {
                ensure!(name.is_none(), "hearth panel takes one panel name");
                name = Some(argument);
            }
        }
    }
    ensure!(!hover || anchor.is_some(), "--hover needs --anchor");
    ensure!(
        query.is_none() || anchor.is_none(),
        "--status and --close take no --anchor"
    );
    Ok(PanelArgs {
        name: name
            .context("hearth panel NAME [--anchor OUTPUT EDGE X Y W H [--hover] | --status | --close] [--config DIR]")?,
        anchor,
        config,
        hover,
        query,
    })
}

/// The output a popout opens on; `None` opens an ordinary window.
pub fn popout_output(entry: &PanelEntry, anchor: Option<&Anchor>) -> Option<String> {
    (entry.surface == Surface::Popout)
        .then_some(anchor?)
        .map(|anchor| anchor.output.clone())
}

pub fn run_from_args(args: impl Iterator<Item = String>) -> Result<()> {
    let args = parse_args(args)?;
    run(
        &args.name,
        args.anchor.as_ref(),
        args.config,
        args.hover,
        args.query,
    )
}

fn dismiss(control: &Path) -> Result<()> {
    let reply = stage_overlay::request(control, &serde_json::json!({"command":"hide"}))?;
    ensure!(reply["ok"] == true, "Cannot dismiss panel: {reply}");
    Ok(())
}

/// The holder of the lock file names itself in it.
fn holder(lock: &mut File) -> String {
    let mut name = String::new();
    let _ = lock.take(256).read_to_string(&mut name);
    name
}

fn try_lock(lock: &File) -> Result<bool> {
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    ensure!(
        error.raw_os_error() == Some(libc::EWOULDBLOCK),
        "Cannot lock panel: {error}"
    );
    Ok(false)
}

/// Dismisses the open panel and takes its lock once it has gone.
fn take_over(lock: &File, control: &Path) -> Result<()> {
    // A panel already on its way out may no longer answer.
    let asked = dismiss(control);
    let deadline = Instant::now() + LEAVE_LIMIT;
    while !try_lock(lock)? {
        if Instant::now() > deadline {
            asked?;
            bail!("The open panel did not close");
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    Ok(())
}

/// Opens one transient desktop panel in place of any other; naming the open panel
/// dismisses it. A hover never disturbs an open panel.
pub fn run(
    name: &str,
    anchor: Option<&Anchor>,
    config: Option<PathBuf>,
    hover: bool,
    query: Option<Query>,
) -> Result<()> {
    let config = Config::resolve(config.as_deref())?;
    let manifest = Manifest::from_config(&config)?;
    let Some(entry) = manifest.get(name).copied() else {
        bail!(
            "Unknown panel; choose {}",
            manifest.names().collect::<Vec<_>>().join(", ")
        );
    };
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?);
    let directory = runtime.join("hearth");
    window_host::private_directory(&directory)?;
    let directory = directory.join("panel");
    window_host::private_directory(&directory)?;
    let directory = if entry.exclusive {
        directory
    } else {
        let own = directory.join(name);
        window_host::private_directory(&own)?;
        own
    };
    let mut lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory.join("lock"))?;
    let control = directory.join("control.sock");
    let taken = try_lock(&lock)?;
    let open = !taken && holder(&mut lock) == name;
    match query {
        Some(Query::Status) => {
            println!("{}", if open { "open" } else { "closed" });
            return Ok(());
        }
        Some(Query::Close) => {
            return if open {
                take_over(&lock, &control)
            } else {
                Ok(())
            };
        }
        None if taken => {}
        None if hover => return Ok(()),
        None if open => return dismiss(&control),
        None => take_over(&lock, &control)?,
    }
    lock.set_len(0)?;
    lock.rewind()?;
    lock.write_all(name.as_bytes())?;
    let executable = std::env::current_exe()?;
    let modules = window_host::scheme_directory(&executable)?;
    let bin = executable
        .parent()
        .context("Cannot locate Hearth binaries")?;
    let socket = directory.join("ui.sock");
    let shutdown = Shutdown::new()?;
    let hosts =
        if !entry.hosted || entry.surface == Surface::Window || config.panels_file().is_none() {
            Vec::new()
        } else if entry.every_output && anchor.is_none() {
            Host::all()
        } else {
            Host::find(anchor.map(|anchor| anchor.output.as_str()))
                .into_iter()
                .collect()
        };
    if let Some(first) = hosts.first() {
        let channel = format!("panel-{name}");
        let _relay = Relay::bind(&control, first.control.clone(), channel.clone())?;
        let mut controllers = Vec::new();
        for host in &hosts {
            let mut command = panel_controller(&modules, &config, &host.socket, name, bin)?;
            command.args(["--channel", &channel, "--hosted"]);
            if let Some((width, height)) = host.size {
                command.arg("--size").arg(format!("{width}x{height}"));
            }
            if let Some(anchor) = anchor {
                add_anchor(&mut command, anchor, hover);
            }
            controllers.push(window_host::Process::spawn(
                command
                    .env("HEARTH_PANEL_CONTROL", &control)
                    .env("HEARTH_PANEL_OUTPUT", &host.output)
                    .stdin(Stdio::null()),
                Duration::from_secs(18),
                "Cannot start panel controller",
            )?);
        }
        return window_host::supervise(controllers, &shutdown, "Panel");
    }
    let popout = popout_output(&entry, anchor);
    let mut renderer_command = Command::new(bin.join("hearth"));
    match (entry.surface, &popout) {
        (Surface::Popout, Some(output)) => {
            renderer_command
                .args([
                    "--stage",
                    if hover {
                        "--stage-show-with-scene"
                    } else {
                        "--stage-visible"
                    },
                    "--stage-exit-on-hide",
                    "--monitor",
                ])
                .arg(output);
        }
        (Surface::Overlay, _) => {
            renderer_command.args(["--stage", "--stage-visible", "--stage-exit-on-hide"]);
        }
        (Surface::Popout | Surface::Window, _) => {
            let (width, height) = (entry.max_width, entry.max_height);
            let (min_width, min_height) = entry.minimum();
            renderer_command
                .arg("--window")
                .arg(format!("Hearth — {name}"))
                .args([
                    "--size".to_owned(),
                    format!("{width}x{height}"),
                    "--min-size".to_owned(),
                    format!("{min_width}x{min_height}"),
                ]);
        }
    }
    let renderer = window_host::Process::spawn(
        renderer_command
            .args(["--channel", "desktop", "--ui-socket"])
            .arg(&socket)
            .arg("--stage-control")
            .arg(&control)
            .args(config.renderer_args())
            .stdin(Stdio::null()),
        Duration::from_secs(18),
        "Cannot start panel renderer",
    )?;
    let popout_anchor = anchor.filter(|_| popout.is_some());
    let mut controller_command;
    if config.panels_file().is_some() {
        controller_command = panel_controller(&modules, &config, &socket, name, bin)?;
        if let Some(anchor) = popout_anchor {
            add_anchor(&mut controller_command, anchor, hover);
        }
    } else {
        controller_command = window_host::guile_command(&modules, &config)?;
        match popout_anchor.and_then(Anchor::legacy_field) {
            Some(legacy) => controller_command.env("HEARTH_PANEL_ANCHOR", legacy),
            None => controller_command.env_remove("HEARTH_PANEL_ANCHOR"),
        };
        controller_command
            .arg(modules.join("desktop-ui.scm"))
            .arg(&socket)
            .arg(name)
            .arg(bin);
    }
    let controller = window_host::Process::spawn(
        controller_command
            .env("HEARTH_PANEL_CONTROL", &control)
            .stdin(Stdio::null()),
        Duration::from_secs(18),
        "Cannot start panel controller",
    )?;
    window_host::supervise(vec![renderer, controller], &shutdown, "Panel")
}

fn panel_controller(
    modules: &Path,
    config: &Config,
    socket: &Path,
    name: &str,
    bin: &Path,
) -> Result<Command> {
    let mut command = window_host::guile_command(modules, config)?;
    command
        .arg(modules.join("hearth/panel-main.scm"))
        .arg(socket)
        .arg(name)
        .arg("--bin")
        .arg(bin)
        .args(config.child_args())
        .env_remove("HEARTH_PANEL_ANCHOR")
        .env_remove("HEARTH_PANEL_OUTPUT");
    Ok(command)
}

fn add_anchor(command: &mut Command, anchor: &Anchor, hover: bool) {
    command
        .arg("--anchor")
        .args(anchor.fields().map(OsString::from));
    if hover {
        command.arg("--hover");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> impl Iterator<Item = String> {
        items
            .iter()
            .map(|item| (*item).to_owned())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn missing_manifest_falls_back_and_broken_one_fails() {
        let dir = std::env::temp_dir().join(format!("hearth-panels-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.scm"), "").unwrap();
        let config = Config::resolve(Some(&dir)).unwrap();
        assert_eq!(Manifest::from_config(&config).unwrap(), Manifest::builtin());
        assert_eq!(
            Manifest::from_config(&Config::neutral()).unwrap(),
            Manifest::builtin()
        );
        std::fs::write(dir.join("panels.json"), "{").unwrap();
        assert!(Manifest::from_config(&config).is_err());
        std::fs::write(
            dir.join("panels.json"),
            r#"{"hud":{"surface":"popout","max_width":400,"max_height":300}}"#,
        )
        .unwrap();
        let manifest = Manifest::from_config(&config).unwrap();
        assert_eq!(manifest.names().collect::<Vec<_>>(), ["hud"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn anchor_parses_rectangle_and_bridges_the_legacy_form() {
        let anchor = Anchor::from_fields(&["DP-1", "left", "0", "412.5", "64", "32"]).unwrap();
        assert_eq!(anchor.edge, Edge::Left);
        assert_eq!((anchor.y, anchor.width, anchor.height), (412.5, 64.0, 32.0));
        assert_eq!(
            anchor.fields(),
            ["DP-1", "left", "0", "412.5", "64", "32"].map(String::from)
        );
        assert!(Anchor::from_fields(&["DP-1", "middle", "0", "0", "1", "1"]).is_none());
        assert!(Anchor::from_fields(&["bad/name", "top", "0", "0", "1", "1"]).is_none());
        assert!(Anchor::from_fields(&["DP-1", "top", "0", "NaN", "1", "1"]).is_none());
        assert!(Anchor::from_fields(&["DP-1", "top", "0", "0", "-1", "1"]).is_none());
        assert!(Anchor::from_fields(&["DP-1", "top", "0", "0", "1"]).is_none());
        assert_eq!(anchor.legacy_field(), None);
        let right = Anchor::from_fields(&["DP-1", "right", "1856", "400", "64", "24"]).unwrap();
        assert_eq!(right.legacy_field().as_deref(), Some("DP-1 64 412"));
    }

    #[test]
    fn arguments_accept_name_anchor_and_config() {
        let args = parse_args(strings(&[
            "audio", "--anchor", "DP-1", "bottom", "10", "20", "30", "40", "--config", "/c",
        ]))
        .unwrap();
        assert_eq!(args.name, "audio");
        assert_eq!(args.anchor.unwrap().edge, Edge::Bottom);
        assert!(!args.hover);
        assert!(parse_args(strings(&["a", "--hover"])).is_err());
        let hovered = [
            "a", "--anchor", "DP-1", "left", "0", "0", "1", "1", "--hover",
        ];
        assert!(parse_args(strings(&hovered)).unwrap().hover);
        let close = parse_args(strings(&["a", "--close"])).unwrap();
        assert_eq!(close.query, Some(Query::Close));
        assert_eq!(args.config, Some(PathBuf::from("/c")));
        assert!(parse_args(strings(&[])).is_err());
        assert!(parse_args(strings(&["a", "b"])).is_err());
        assert!(parse_args(strings(&["a", "--anchor", "DP-1", "top"])).is_err());
        assert!(parse_args(strings(&["a", "--wat"])).is_err());
    }
}
