use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::{stage_overlay, wayland::Shutdown, window_host};

/// How a panel is presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Surface {
    /// Beside the activating bar control; an ordinary window without an anchor.
    Popout,
    Window,
    Overlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct PanelEntry {
    pub surface: Surface,
    pub max_width: u32,
    pub max_height: u32,
    /// Window minimum; the smaller of the maximum and 744x784 when absent.
    #[serde(default)]
    pub min_width: Option<u32>,
    #[serde(default)]
    pub min_height: Option<u32>,
}

impl PanelEntry {
    fn minimum(&self) -> (u32, u32) {
        (
            self.min_width.unwrap_or(self.max_width.min(744)),
            self.min_height.unwrap_or(self.max_height.min(784)),
        )
    }
}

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

fn valid_panel_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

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
                            max_width,
                            max_height,
                            min_width: (name == "cheatsheet").then_some(840),
                            min_height: (name == "cheatsheet").then_some(600),
                        },
                    )
                })
                .collect(),
        )
    }

    pub fn parse(text: &str) -> Result<Self> {
        let entries: BTreeMap<String, PanelEntry> =
            serde_json::from_str(text).context("Invalid panel manifest")?;
        for (name, entry) in &entries {
            ensure!(valid_panel_name(name), "Invalid panel name {name:?}");
            ensure!(
                entry.max_width > 0 && entry.max_height > 0,
                "Panel {name} needs a positive max_width and max_height"
            );
        }
        Ok(Self(entries))
    }

    /// `<config>/panels.json`; the built-in list when the file is absent. A
    /// present but broken file is an error.
    pub fn load(config: Option<&Path>) -> Result<Self> {
        let Some(config) = config else {
            return Ok(Self::builtin());
        };
        match std::fs::read_to_string(config.join("panels.json")) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::builtin()),
            Err(error) => Err(error).context("Cannot read panels.json"),
        }
    }

    pub fn get(&self, name: &str) -> Option<&PanelEntry> {
        self.0.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "top" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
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
            edge: Edge::parse(edge)?,
            x: finite(x)?,
            y: finite(y)?,
            width,
            height,
        })
    }

    /// From the legacy `HEARTH_PANEL_ANCHOR` ("OUTPUT BAR_WIDTH Y"), which
    /// always describes a right-edge bar.
    pub fn from_legacy(text: &str) -> Option<Self> {
        let fields: Vec<&str> = text.split(' ').collect();
        let [output, width, y] = fields.as_slice() else {
            return None;
        };
        let width = width.parse::<u32>().ok()?;
        valid_output(output).then_some(())?;
        Some(Self {
            output: (*output).to_owned(),
            edge: Edge::Right,
            x: 0.0,
            y: finite(y)?,
            width: f64::from(width),
            height: 0.0,
        })
    }

    /// `HEARTH_PANEL_ANCHOR` for `desktop-ui.scm`, which places only beside a
    /// right-edge bar; other edges get `None` and a centred panel.
    fn legacy_field(&self) -> Option<String> {
        (self.edge == Edge::Right)
            .then(|| format!("{} {} {}", self.output, self.width.round() as u32, self.y))
    }
}

#[derive(Debug, PartialEq)]
pub struct PanelArgs {
    pub name: String,
    pub anchor: Option<Anchor>,
    pub config: Option<PathBuf>,
}

/// Parses `NAME [--anchor OUTPUT EDGE X Y W H] [--config DIR]`.
pub fn parse_args(mut args: impl Iterator<Item = String>) -> Result<PanelArgs> {
    let mut name = None;
    let mut anchor = None;
    let mut config = None;
    while let Some(argument) = args.next() {
        match argument.as_str() {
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
    Ok(PanelArgs {
        name: name.context("hearth panel NAME [--anchor OUTPUT EDGE X Y W H] [--config DIR]")?,
        anchor,
        config,
    })
}

/// `$XDG_CONFIG_HOME/hearth/active` (or `~/.config/hearth/active`) when that
/// name exists, even as a dangling link, so a broken link is an error rather
/// than a silent fallback.
fn default_config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    let active = base.join("hearth/active");
    active.symlink_metadata().is_ok().then_some(active)
}

fn canonical_config(dir: &Path) -> Result<PathBuf> {
    let canonical = dir
        .canonicalize()
        .with_context(|| format!("Cannot open config {}", dir.display()))?;
    ensure!(
        canonical.is_dir(),
        "Config {} is not a directory",
        dir.display()
    );
    Ok(canonical)
}

fn resolve_config(explicit: Option<PathBuf>) -> Result<Option<PathBuf>> {
    explicit
        .or_else(default_config_dir)
        .map(|dir| canonical_config(&dir))
        .transpose()
}

/// The output a popout opens on; `None` opens an ordinary window.
pub fn popout_output(entry: &PanelEntry, anchor: Option<&Anchor>) -> Option<String> {
    (entry.surface == Surface::Popout)
        .then_some(anchor?)
        .map(|anchor| anchor.output.clone())
}

pub fn run_from_args(args: impl Iterator<Item = String>) -> Result<()> {
    let args = parse_args(args)?;
    let anchor = match args.anchor {
        Some(anchor) => Some(anchor),
        None => std::env::var("HEARTH_PANEL_ANCHOR")
            .ok()
            .and_then(|value| Anchor::from_legacy(&value)),
    };
    run(&args.name, anchor.as_ref(), args.config)
}

/// Opens one transient desktop panel; another invocation dismisses the active panel.
pub fn run(name: &str, anchor: Option<&Anchor>, config: Option<PathBuf>) -> Result<()> {
    let config = resolve_config(config)?;
    let manifest = Manifest::load(config.as_deref())?;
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
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory.join("lock"))?;
    let control = directory.join("control.sock");
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        ensure!(
            error.raw_os_error() == Some(libc::EWOULDBLOCK),
            "Cannot lock panel: {error}"
        );
        let reply = stage_overlay::request(&control, &serde_json::json!({"command":"hide"}))?;
        ensure!(reply["ok"] == true, "Cannot dismiss panel: {reply}");
        return Ok(());
    }
    let executable = std::env::current_exe()?;
    let modules = window_host::scheme_directory(&executable)?;
    let bin = executable
        .parent()
        .context("Cannot locate Hearth binaries")?;
    let socket = directory.join("ui.sock");
    let shutdown = Shutdown::new()?;
    let popout = popout_output(&entry, anchor);
    let mut renderer_command = Command::new(bin.join("hearth"));
    match (entry.surface, &popout) {
        (Surface::Popout, Some(output)) => {
            renderer_command
                .args([
                    "--stage",
                    "--stage-visible",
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
            .stdin(Stdio::null()),
        Duration::from_secs(18),
        "Cannot start panel renderer",
    )?;
    let mut controller_command = window_host::guile_command(&modules, config.as_deref());
    match anchor
        .filter(|_| popout.is_some())
        .and_then(Anchor::legacy_field)
    {
        Some(legacy) => controller_command.env("HEARTH_PANEL_ANCHOR", legacy),
        None => controller_command.env_remove("HEARTH_PANEL_ANCHOR"),
    };
    let controller = window_host::Process::spawn(
        controller_command
            .arg(modules.join("desktop-ui.scm"))
            .arg(&socket)
            .arg(name)
            .arg(bin)
            .env("HEARTH_PANEL_CONTROL", &control)
            .stdin(Stdio::null()),
        Duration::from_secs(18),
        "Cannot start panel controller",
    )?;
    window_host::supervise(vec![renderer, controller], &shutdown, "Panel")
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
    fn builtin_manifest_keeps_the_deployed_panels() {
        let manifest = Manifest::builtin();
        assert_eq!(manifest.names().count(), 21);
        assert_eq!(manifest.get("audio").unwrap().surface, Surface::Popout);
        assert_eq!(manifest.get("apps").unwrap().surface, Surface::Overlay);
        assert_eq!(manifest.get("guix").unwrap().surface, Surface::Window);
        let cheatsheet = manifest.get("cheatsheet").unwrap();
        assert_eq!((cheatsheet.max_width, cheatsheet.max_height), (1240, 840));
        assert_eq!(cheatsheet.minimum(), (840, 600));
        assert_eq!(manifest.get("reminders").unwrap().minimum(), (744, 784));
        assert!(manifest.get("nope").is_none());
    }

    #[test]
    fn missing_manifest_falls_back_and_broken_one_fails() {
        let dir = std::env::temp_dir().join(format!("hearth-panels-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(Manifest::load(Some(&dir)).unwrap(), Manifest::builtin());
        assert_eq!(Manifest::load(None).unwrap(), Manifest::builtin());
        std::fs::write(dir.join("panels.json"), "{").unwrap();
        assert!(Manifest::load(Some(&dir)).is_err());
        std::fs::write(
            dir.join("panels.json"),
            r#"{"hud":{"surface":"popout","max_width":400,"max_height":300}}"#,
        )
        .unwrap();
        let manifest = Manifest::load(Some(&dir)).unwrap();
        assert_eq!(manifest.names().collect::<Vec<_>>(), ["hud"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn manifest_rejects_bad_entries() {
        assert!(
            Manifest::parse(r#"{"a b":{"surface":"window","max_width":1,"max_height":1}}"#)
                .is_err()
        );
        assert!(
            Manifest::parse(r#"{"a":{"surface":"dock","max_width":1,"max_height":1}}"#).is_err()
        );
        assert!(
            Manifest::parse(r#"{"a":{"surface":"window","max_width":0,"max_height":1}}"#).is_err()
        );
    }

    #[test]
    fn config_root_must_be_an_existing_directory() {
        let dir = std::env::temp_dir().join(format!("hearth-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("file");
        std::fs::write(&file, "").unwrap();
        let dangling = dir.join("dangling");
        std::os::unix::fs::symlink(dir.join("missing"), &dangling).unwrap();
        assert_eq!(canonical_config(&dir).unwrap(), dir.canonicalize().unwrap());
        assert!(canonical_config(&file).is_err());
        assert!(canonical_config(&dangling).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn anchor_parses_rectangle_and_legacy_forms() {
        let anchor = Anchor::from_fields(&["DP-1", "left", "0", "412.5", "64", "32"]).unwrap();
        assert_eq!(anchor.edge, Edge::Left);
        assert_eq!((anchor.y, anchor.width, anchor.height), (412.5, 64.0, 32.0));
        assert!(Anchor::from_fields(&["DP-1", "middle", "0", "0", "1", "1"]).is_none());
        assert!(Anchor::from_fields(&["bad/name", "top", "0", "0", "1", "1"]).is_none());
        assert!(Anchor::from_fields(&["DP-1", "top", "0", "NaN", "1", "1"]).is_none());
        assert!(Anchor::from_fields(&["DP-1", "top", "0", "0", "-1", "1"]).is_none());
        assert!(Anchor::from_fields(&["DP-1", "top", "0", "0", "1"]).is_none());
        let legacy = Anchor::from_legacy("DP-1 64 412").unwrap();
        assert_eq!((legacy.edge, legacy.output.as_str()), (Edge::Right, "DP-1"));
        assert_eq!(legacy.legacy_field().as_deref(), Some("DP-1 64 412"));
        assert_eq!(anchor.legacy_field(), None);
        assert!(Anchor::from_legacy("DP-1 64").is_none());
        assert!(Anchor::from_legacy("DP-1 64 NaN").is_none());
    }

    #[test]
    fn arguments_accept_name_anchor_and_config() {
        let args = parse_args(strings(&[
            "audio", "--anchor", "DP-1", "bottom", "10", "20", "30", "40", "--config", "/c",
        ]))
        .unwrap();
        assert_eq!(args.name, "audio");
        assert_eq!(args.anchor.unwrap().edge, Edge::Bottom);
        assert_eq!(args.config, Some(PathBuf::from("/c")));
        assert!(parse_args(strings(&[])).is_err());
        assert!(parse_args(strings(&["a", "b"])).is_err());
        assert!(parse_args(strings(&["a", "--anchor", "DP-1", "top"])).is_err());
        assert!(parse_args(strings(&["a", "--wat"])).is_err());
    }

    #[test]
    fn only_popout_panels_with_an_anchor_pop_out() {
        let manifest = Manifest::builtin();
        let anchor = Anchor::from_legacy("DP-1 64 412").unwrap();
        let audio = manifest.get("audio").unwrap();
        assert_eq!(popout_output(audio, Some(&anchor)).as_deref(), Some("DP-1"));
        assert_eq!(popout_output(audio, None), None);
        let cheatsheet = manifest.get("cheatsheet").unwrap();
        assert_eq!(popout_output(cheatsheet, Some(&anchor)), None);
    }
}
