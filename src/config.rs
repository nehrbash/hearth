//! The config root: one directory that configures a Hearth session.
//!
//! `config.scm` and the Guile modules under `scheme/` run as the user, so the
//! root is a trust boundary; Hearth validates the data files but never
//! sandboxes the code.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::hub::{PrivateWorker, ServiceSpec};

const MAX_DATA_FILE: u64 = 1024 * 1024;
const MAX_SURFACE_SIDE: u32 = 4096;

/// Colour tokens every toolkit module may rely on.
pub const CORE_COLORS: [&str; 12] = [
    "background",
    "surface",
    "surface-raised",
    "primary",
    "primary-soft",
    "on-primary",
    "accent",
    "text",
    "text-muted",
    "danger",
    "on-danger",
    "scrim",
];

/// A resolved config root, or the neutral default when none exists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    root: Option<PathBuf>,
}

impl Config {
    pub fn neutral() -> Self {
        Self::default()
    }

    /// An explicit `--config` must exist. The default location may be absent,
    /// which gives the neutral default, but a present one must be sound.
    pub fn resolve(explicit: Option<&Path>) -> Result<Self> {
        Self::resolve_with(
            explicit,
            std::env::var_os("XDG_CONFIG_HOME"),
            std::env::var_os("HOME"),
        )
    }

    pub fn resolve_with(
        explicit: Option<&Path>,
        xdg_config_home: Option<OsString>,
        home: Option<OsString>,
    ) -> Result<Self> {
        let (path, required) = match explicit {
            Some(path) => (path.to_owned(), true),
            None => match default_root(xdg_config_home, home) {
                Some(path) => (path, false),
                None => return Ok(Self::neutral()),
            },
        };
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => {
                return Ok(Self::neutral());
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Cannot read config {}", path.display()));
            }
        }
        let root = fs::canonicalize(&path).with_context(|| {
            format!("Config {} does not resolve to a directory", path.display())
        })?;
        ensure!(
            root.is_dir(),
            "Config {} is not a directory",
            root.display()
        );
        ensure!(
            root.join("config.scm").is_file(),
            "Config {} has no config.scm",
            root.display()
        );
        Ok(Self { root: Some(root) })
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub fn scheme_dir(&self) -> Option<PathBuf> {
        self.dir("scheme")
    }

    pub fn ccache_dir(&self) -> Option<PathBuf> {
        self.dir("ccache")
    }

    pub fn assets_dir(&self) -> Option<PathBuf> {
        self.dir("assets")
    }

    pub fn shaders_dir(&self) -> Option<PathBuf> {
        self.dir("shaders")
    }

    /// The writable second asset root `settings.json` names, created private. It is only
    /// meaningful after `assets_dir`, whose names stay unprefixed.
    pub fn asset_cache_dir(&self) -> Result<Option<PathBuf>> {
        let Some(dir) = self.settings()?.asset_cache else {
            return Ok(None);
        };
        if self.assets_dir().is_none() {
            return Ok(None);
        }
        std::os::unix::fs::DirBuilderExt::mode(fs::DirBuilder::new().recursive(true), 0o700)
            .create(&dir)
            .with_context(|| format!("Cannot create {}", dir.display()))?;
        Ok(Some(dir))
    }

    /// Fonts text nodes may name in `font_family`.
    pub fn fonts_dir(&self) -> Option<PathBuf> {
        self.dir("fonts")
    }

    pub fn config_script(&self) -> Option<PathBuf> {
        self.file("config.scm")
    }

    pub fn panels_file(&self) -> Option<PathBuf> {
        self.file("panels.json")
    }

    pub fn tokens_file(&self) -> Option<PathBuf> {
        self.file("tokens.json")
    }

    pub fn workers_file(&self) -> Option<PathBuf> {
        self.file("workers.json")
    }

    /// Arguments that hand this root to a child entry point.
    pub fn child_args(&self) -> Vec<OsString> {
        match &self.root {
            Some(root) => vec!["--config".into(), root.clone().into_os_string()],
            None => Vec::new(),
        }
    }

    /// Flags for a renderer child: the root itself, then the asset and shader
    /// roots it holds, the only places a renderer reads art from.
    pub fn renderer_args(&self) -> Vec<OsString> {
        let mut args = self.child_args();
        if let Some(assets) = self.assets_dir() {
            args.extend(["--asset-root".into(), assets.into_os_string()]);
            match self.asset_cache_dir() {
                Ok(Some(cache)) => {
                    args.extend(["--asset-root".into(), cache.into_os_string()]);
                }
                Ok(None) => {}
                Err(error) => eprintln!("asset cache not used: {error:#}"),
            }
        }
        if let Some(shaders) = self.shaders_dir() {
            args.extend(["--shader-root".into(), shaders.into_os_string()]);
        }
        args
    }

    /// Guile search paths for a child: the config's modules shadow the
    /// toolkit's, which shadow anything inherited.
    pub fn guile_env(&self, toolkit_modules: &Path) -> Vec<(OsString, OsString)> {
        self.guile_env_from(
            toolkit_modules,
            std::env::var_os("GUILE_LOAD_PATH"),
            std::env::var_os("GUILE_LOAD_COMPILED_PATH"),
        )
    }

    pub fn guile_env_from(
        &self,
        toolkit_modules: &Path,
        load_path: Option<OsString>,
        compiled_path: Option<OsString>,
    ) -> Vec<(OsString, OsString)> {
        let load = join_paths(
            self.scheme_dir()
                .into_iter()
                .chain([toolkit_modules.to_owned()]),
            load_path,
        );
        let mut env = vec![("GUILE_LOAD_PATH".into(), load)];
        if let Some(ccache) = self.ccache_dir() {
            env.push((
                "GUILE_LOAD_COMPILED_PATH".into(),
                join_paths([ccache], compiled_path),
            ));
        }
        env
    }

    pub fn panels(&self) -> Result<PanelManifest> {
        self.panels_file()
            .map_or_else(|| Ok(PanelManifest::default()), |path| read_json(&path))
            .and_then(|manifest: PanelManifest| manifest.validate().map(|()| manifest))
    }

    pub fn tokens(&self) -> Result<Option<Tokens>> {
        let Some(path) = self.tokens_file() else {
            return Ok(None);
        };
        let tokens: Tokens = read_json(&path)?;
        tokens.validate()?;
        Ok(Some(tokens))
    }

    pub fn workers(&self) -> Result<WorkerTable> {
        crate::hub::check_workers(self)
    }

    pub fn settings_file(&self) -> Option<PathBuf> {
        self.file("settings.json")
    }

    /// Paths the generic workers read. A root without `settings.json` has
    /// none, so each worker uses its Hearth-named default; only the absence
    /// of any root selects the legacy defaults.
    pub fn settings(&self) -> Result<Settings> {
        let Some(root) = &self.root else {
            return Ok(crate::legacy::deployed_settings());
        };
        let Some(path) = self.settings_file() else {
            return Ok(Settings::default());
        };
        let raw: RawSettings = read_json(&path)?;
        raw.resolve(root, std::env::var_os("HOME").as_deref())
    }

    /// `wallpaper_overlays` from `settings.json`, each entry checked on its own
    /// so one bad overlay does not cost the others.
    pub fn wallpaper_overlays(&self) -> Result<Vec<Result<Overlay>>> {
        let (Some(root), Some(path)) = (&self.root, self.settings_file()) else {
            return Ok(Vec::new());
        };
        let raw: RawSettings = read_json(&path)?;
        parse_overlays(raw.wallpaper_overlays, root)
    }

    /// Validates the data files without starting a session.
    pub fn check(&self) -> Result<CheckReport> {
        let panels = self.panels()?;
        let tokens = self.tokens()?;
        let workers = self.workers()?;
        self.settings()?;
        self.wallpaper_overlays()?
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        Ok(CheckReport {
            root: self.root.clone(),
            panels: panels.0.len(),
            colors: tokens.as_ref().map_or(0, |t| t.colors.len()),
            workers: workers.len(),
        })
    }

    fn dir(&self, name: &str) -> Option<PathBuf> {
        let path = self.root.as_ref()?.join(name);
        path.is_dir().then_some(path)
    }

    fn file(&self, name: &str) -> Option<PathBuf> {
        let path = self.root.as_ref()?.join(name);
        path.is_file().then_some(path)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CheckReport {
    pub root: Option<PathBuf>,
    pub panels: usize,
    pub colors: usize,
    pub workers: usize,
}

impl std::fmt::Display for CheckReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.root {
            Some(root) => write!(f, "{}: ", root.display())?,
            None => write!(f, "no config root, neutral default: ")?,
        }
        write!(
            f,
            "{} panels, {} colours, {} workers",
            self.panels, self.colors, self.workers
        )
    }
}

fn default_root(xdg_config_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let base = match xdg_config_home.filter(|value| Path::new(value).is_absolute()) {
        Some(base) => PathBuf::from(base),
        None => PathBuf::from(home.filter(|value| !value.is_empty())?).join(".config"),
    };
    Some(base.join("hearth/active"))
}

fn join_paths(first: impl IntoIterator<Item = PathBuf>, rest: Option<OsString>) -> OsString {
    let mut parts: Vec<PathBuf> = first.into_iter().collect();
    if let Some(rest) = rest.filter(|value| !value.is_empty()) {
        parts.extend(std::env::split_paths(&rest));
    }
    std::env::join_paths(parts).unwrap_or_default()
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let file = fs::File::open(path).with_context(|| format!("Cannot read {}", path.display()))?;
    let mut text = Vec::new();
    file.take(MAX_DATA_FILE + 1)
        .read_to_end(&mut text)
        .with_context(|| format!("Cannot read {}", path.display()))?;
    ensure!(
        text.len() as u64 <= MAX_DATA_FILE,
        "{} exceeds 1 MiB",
        path.display()
    );
    serde_json::from_slice(&text).with_context(|| format!("Invalid {}", path.display()))
}

fn entry_name(name: &str, what: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "Invalid {what} name {name:?}"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PanelSurface {
    Popout,
    Window,
    Overlay,
}

/// Where a popout sits along the bar edge relative to the control that opened it.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PanelAlign {
    /// Hangs from the control's near end.
    #[default]
    Top,
    /// Its maximum size is centred on the control.
    Center,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PanelSpec {
    pub surface: PanelSurface,
    #[serde(default)]
    pub align: PanelAlign,
    pub max_width: u32,
    pub max_height: u32,
    /// Window minimum; the smaller of the maximum and 744x784 when absent.
    #[serde(default)]
    pub min_width: Option<u32>,
    #[serde(default)]
    pub min_height: Option<u32>,
    /// Drawn on the output's host stage when one runs.
    #[serde(default = "enabled")]
    pub hosted: bool,
    /// Closes and is closed by the other exclusive panels; a panel that is not may be
    /// open beside them.
    #[serde(default = "enabled")]
    pub exclusive: bool,
    /// Opens on every output with a host stage, one controller each; the first to close
    /// closes them all.
    #[serde(default)]
    pub every_output: bool,
}

fn enabled() -> bool {
    true
}

impl PanelSpec {
    pub fn minimum(&self) -> (u32, u32) {
        (
            self.min_width.unwrap_or(self.max_width.min(744)),
            self.min_height.unwrap_or(self.max_height.min(784)),
        )
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct PanelManifest(pub BTreeMap<String, PanelSpec>);

impl PanelManifest {
    fn validate(&self) -> Result<()> {
        for (name, panel) in &self.0 {
            entry_name(name, "panel")?;
            let sides = [panel.max_width, panel.max_height]
                .into_iter()
                .chain(panel.min_width)
                .chain(panel.min_height);
            ensure!(
                sides
                    .into_iter()
                    .all(|side| (1..=MAX_SURFACE_SIDE).contains(&side)),
                "Panel {name} size must be 1..{MAX_SURFACE_SIDE} pixels per side"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tokens {
    pub colors: BTreeMap<String, String>,
    #[serde(default)]
    pub spacing: BTreeMap<String, f64>,
    #[serde(default)]
    pub font_size: BTreeMap<String, f64>,
}

impl Tokens {
    fn validate(&self) -> Result<()> {
        for core in CORE_COLORS {
            ensure!(self.colors.contains_key(core), "Missing core colour {core}");
        }
        for (name, value) in &self.colors {
            entry_name(name, "colour")?;
            ensure!(
                is_color(value),
                "Colour {name} must be #rrggbb or #rrggbbaa"
            );
        }
        for (group, values) in [("spacing", &self.spacing), ("font_size", &self.font_size)] {
            for (name, value) in values {
                entry_name(name, group)?;
                ensure!(
                    value.is_finite() && *value >= 0.0,
                    "{group} {name} must be a non-negative number"
                );
            }
        }
        Ok(())
    }
}

fn is_color(value: &str) -> bool {
    value
        .strip_prefix('#')
        .is_some_and(|hex| matches!(hex.len(), 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The config's extra workers: the hub services it adds and the workers only
/// panels run. Both come from one `workers.json`, parsed by `hub::parse_workers`.
#[derive(Clone, Debug, Default)]
pub struct WorkerTable {
    pub services: Vec<ServiceSpec>,
    pub private: Vec<PrivateWorker>,
}

impl WorkerTable {
    pub fn len(&self) -> usize {
        self.services.len() + self.private.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// File locations the generic workers read, derived from `settings.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub keybinds: Option<PathBuf>,
    pub task_actions: Option<PathBuf>,
    /// Task actions compiled in for the legacy defaults, used when `task_actions` is `None`.
    pub inline_task_actions: BTreeMap<String, String>,
    pub screenshot_cache: Option<PathBuf>,
    pub screenshot_dir: Option<PathBuf>,
    pub wallpaper_fallback: Option<PathBuf>,
    pub guix_defaults: Option<PathBuf>,
    pub asset_cache: Option<PathBuf>,
}

const MAX_OVERLAYS: usize = 8;
const MAX_OVERLAY_OFFSET: i32 = 16384;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OverlayEdge {
    Left,
    Right,
}

/// Art the wallpaper painter composites over the wallpaper, full output height.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overlay {
    pub image: PathBuf,
    pub edge: OverlayEdge,
    /// Logical pixels inward from `edge`.
    pub offset: i32,
    /// Logical pixels.
    pub width: u32,
    /// Output names; every output when absent.
    pub outputs: Option<Vec<String>>,
    /// A file holding the tone to recolour the image with, followed as it changes.
    pub tone: Option<PathBuf>,
}

impl Overlay {
    pub fn covers(&self, output: Option<&str>) -> bool {
        self.outputs
            .as_ref()
            .is_none_or(|names| names.iter().any(|name| Some(name.as_str()) == output))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOverlay {
    image: String,
    edge: OverlayEdge,
    offset: i32,
    width: u32,
    #[serde(default)]
    outputs: Option<Vec<String>>,
    #[serde(default)]
    tone: Option<String>,
}

impl RawOverlay {
    fn resolve(self, root: &Path) -> Result<Overlay> {
        let image = Path::new(&self.image);
        ensure!(
            !self.image.is_empty()
                && !self.image.contains('\0')
                && image
                    .components()
                    .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
            "image {:?} must be a path inside the config root",
            self.image
        );
        ensure!(
            (1..=MAX_SURFACE_SIDE).contains(&self.width),
            "width must be 1..{MAX_SURFACE_SIDE}"
        );
        ensure!(
            (-MAX_OVERLAY_OFFSET..=MAX_OVERLAY_OFFSET).contains(&self.offset),
            "offset must be within {MAX_OVERLAY_OFFSET}"
        );
        let tone = self
            .tone
            .map(|tone| match tone.strip_prefix("~/") {
                Some(rest) => std::env::var_os("HOME")
                    .map(|home| Path::new(&home).join(rest))
                    .context("tone needs HOME"),
                None => Ok(root.join(tone)),
            })
            .transpose()?;
        Ok(Overlay {
            image: root.join(image),
            edge: self.edge,
            offset: self.offset,
            width: self.width,
            outputs: self.outputs,
            tone,
        })
    }
}

fn parse_overlays(value: Option<serde_json::Value>, root: &Path) -> Result<Vec<Result<Overlay>>> {
    let entries = match value {
        None | Some(serde_json::Value::Null) => return Ok(Vec::new()),
        Some(serde_json::Value::Array(entries)) => entries,
        Some(_) => anyhow::bail!("settings wallpaper_overlays is not an array"),
    };
    ensure!(
        entries.len() <= MAX_OVERLAYS,
        "settings wallpaper_overlays has more than {MAX_OVERLAYS} entries"
    );
    Ok(entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            serde_json::from_value::<RawOverlay>(entry)
                .map_err(anyhow::Error::from)
                .and_then(|raw| raw.resolve(root))
                .with_context(|| format!("settings wallpaper_overlays[{index}]"))
        })
        .collect())
}

/// `settings.json`: each path is absolute, `~/…`, or relative to the config
/// root, except overlay images, which stay inside it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    keybinds: Option<String>,
    task_actions: Option<String>,
    screenshot_cache: Option<String>,
    screenshot_dir: Option<String>,
    wallpaper_fallback: Option<String>,
    guix_defaults: Option<String>,
    asset_cache: Option<String>,
    // Untyped so a bad overlay cannot fail the workers that read paths.
    wallpaper_overlays: Option<serde_json::Value>,
}

impl RawSettings {
    fn resolve(self, root: &Path, home: Option<&std::ffi::OsStr>) -> Result<Settings> {
        let path = |name: &str, value: Option<String>| -> Result<Option<PathBuf>> {
            let Some(value) = value else {
                return Ok(None);
            };
            ensure!(
                !value.is_empty() && !value.contains('\0') && value.len() <= 1024,
                "settings {name} is not a path"
            );
            if let Some(rest) = value.strip_prefix("~/") {
                let home = home
                    .filter(|home| Path::new(home).is_absolute())
                    .with_context(|| format!("settings {name} needs HOME"))?;
                return Ok(Some(Path::new(home).join(rest)));
            }
            Ok(Some(root.join(value)))
        };
        Ok(Settings {
            keybinds: path("keybinds", self.keybinds)?,
            task_actions: path("task_actions", self.task_actions)?,
            inline_task_actions: BTreeMap::new(),
            screenshot_cache: path("screenshot_cache", self.screenshot_cache)?,
            screenshot_dir: path("screenshot_dir", self.screenshot_dir)?,
            wallpaper_fallback: path("wallpaper_fallback", self.wallpaper_fallback)?,
            guix_defaults: path("guix_defaults", self.guix_defaults)?,
            asset_cache: path("asset_cache", self.asset_cache)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn overlays_are_checked_one_by_one() -> Result<()> {
        let value = json!([
            {"image": "assets/a.png", "edge": "left", "offset": -63, "width": 359},
            {"image": "b.png", "edge": "right", "offset": 4, "width": 10,
             "outputs": ["DP-3"], "tone": "/state/tone.json"},
            {"image": "/etc/a.png", "edge": "left", "offset": 0, "width": 1},
            {"image": "assets/../../a.png", "edge": "left", "offset": 0, "width": 1},
            {"image": "a.png", "edge": "top", "offset": 0, "width": 1},
            {"image": "a.png", "edge": "left", "offset": 0, "width": 0},
        ]);
        let parsed = parse_overlays(Some(value), Path::new("/root"))?;
        let ok: Vec<_> = parsed.iter().map(Result::is_ok).collect();
        assert_eq!(ok, [true, true, false, false, false, false]);
        let first = parsed[0].as_ref().ok().context("first")?;
        assert_eq!(first.image, Path::new("/root/assets/a.png"));
        assert_eq!((first.offset, first.width), (-63, 359));
        assert!(first.covers(Some("DP-4")) && first.covers(None));
        let second = parsed[1].as_ref().ok().context("second")?;
        assert_eq!(second.edge, OverlayEdge::Right);
        assert_eq!(second.tone.as_deref(), Some(Path::new("/state/tone.json")));
        assert!(second.covers(Some("DP-3")) && !second.covers(Some("DP-4")));
        Ok(())
    }
}
