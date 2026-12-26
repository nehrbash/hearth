//! Generic launcher: one renderer and one Guile controller, supervised
//! together. `hearth run` and `hearth bar` build on it.

use std::{
    ffi::OsString,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    config::Config,
    shell::Host,
    wayland::{Edge, Shutdown},
    window_host,
};

pub const RUN_USAGE: &str = "hearth run SCRIPT --surface window|overlay|layer [--host|--hidden] [--config DIR] [--channel NAME] [--title TEXT] [--size WxH] [--min-size WxH] [--monitor OUT] [--edge left|right|top|bottom --thickness N [--exclusive] [--level bottom|top]] [-- ARGS...]";
pub const BAR_USAGE: &str = "hearth bar --monitor OUT [--config DIR] [--edge left|right|top|bottom] [--thickness N] [--no-exclusive]";

const BAR_SCRIPT: &str = "bar.scm";
const DEFAULT_BAR_THICKNESS: u32 = 60;
/// A layer controller that stays silent this long is killed and its surface dimmed.
const STALL_TIMEOUT: &str = "2s";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Window,
    Overlay,
    Layer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layer {
    pub edge: Edge,
    pub thickness: u32,
    pub exclusive: bool,
    /// On the bottom layer, under windows.
    pub below: bool,
}

pub type Size = (u32, u32);

pub fn parse_size(value: &str) -> Result<Size> {
    let (width, height) = value
        .split_once('x')
        .context("Size requires WIDTHxHEIGHT")?;
    let size = (width.parse::<u32>()?, height.parse::<u32>()?);
    ensure!(
        (1..=4096).contains(&size.0) && (1..=4096).contains(&size.1),
        "Size must be 1..4096 pixels per side"
    );
    Ok(size)
}

#[derive(Clone, Debug)]
pub struct RunSpec {
    pub script: PathBuf,
    pub surface: Surface,
    pub config: Config,
    pub channel: String,
    pub title: Option<String>,
    pub size: Option<Size>,
    pub min_size: Option<Size>,
    pub monitor: Option<String>,
    /// The overlay also draws the panels opened on its output.
    pub host: bool,
    /// The overlay stays unmapped until the controller shows it.
    pub hidden: bool,
    pub layer: Option<Layer>,
    pub args: Vec<String>,
}

fn value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    args.next()
        .with_context(|| format!("{flag} requires a value"))
}

impl RunSpec {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self> {
        Self::parse_with(args, Config::resolve)
    }

    /// Tests pass a `resolve` that ignores the real default root.
    pub fn parse_with(
        args: impl IntoIterator<Item = String>,
        resolve: impl FnOnce(Option<&Path>) -> Result<Config>,
    ) -> Result<Self> {
        let mut args = args.into_iter();
        let script = PathBuf::from(args.next().context(RUN_USAGE)?);
        let mut surface = None;
        let mut config = None::<PathBuf>;
        let mut channel = "run".to_owned();
        let (mut title, mut size, mut min_size, mut monitor) = (None, None, None, None);
        let (mut edge, mut thickness, mut exclusive, mut below) = (None, None, false, false);
        let (mut host, mut hidden) = (false, false);
        let mut rest = Vec::new();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--surface" => {
                    surface = Some(match value(&mut args, "--surface")?.as_str() {
                        "window" => Surface::Window,
                        "overlay" => Surface::Overlay,
                        "layer" => Surface::Layer,
                        other => bail!("Unknown surface: {other}"),
                    })
                }
                "--config" => config = Some(value(&mut args, "--config")?.into()),
                "--channel" => channel = value(&mut args, "--channel")?,
                "--title" => title = Some(value(&mut args, "--title")?),
                "--size" => size = Some(parse_size(&value(&mut args, "--size")?)?),
                "--min-size" => min_size = Some(parse_size(&value(&mut args, "--min-size")?)?),
                "--monitor" => monitor = Some(value(&mut args, "--monitor")?),
                "--edge" => edge = Some(Edge::parse(&value(&mut args, "--edge")?)?),
                "--thickness" => thickness = Some(value(&mut args, "--thickness")?.parse::<u32>()?),
                "--exclusive" => exclusive = true,
                "--host" => host = true,
                "--hidden" => hidden = true,
                "--level" => {
                    below = match value(&mut args, "--level")?.as_str() {
                        "bottom" => true,
                        "top" => false,
                        other => bail!("--level is bottom or top, not {other}"),
                    }
                }
                "--" => rest.extend(args.by_ref()),
                other => bail!("Unknown argument: {other}\n{RUN_USAGE}"),
            }
        }
        let surface = surface.with_context(|| format!("--surface is required\n{RUN_USAGE}"))?;
        let layer = match surface {
            Surface::Layer => {
                let thickness = thickness.context("--surface layer requires --thickness")?;
                ensure!(
                    (1..=4096).contains(&thickness),
                    "--thickness must be 1..4096"
                );
                Some(Layer {
                    edge: edge.context("--surface layer requires --edge")?,
                    thickness,
                    exclusive,
                    below,
                })
            }
            _ => {
                ensure!(
                    edge.is_none() && thickness.is_none() && !exclusive && !below,
                    "--edge, --thickness, --exclusive and --level require --surface layer"
                );
                None
            }
        };
        ensure!(
            !host || surface == Surface::Overlay && monitor.is_some(),
            "--host requires --surface overlay and --monitor"
        );
        ensure!(
            !hidden || surface == Surface::Overlay && !host,
            "--hidden requires --surface overlay without --host"
        );
        ensure!(
            surface == Surface::Window || (title.is_none() && min_size.is_none()),
            "--title and --min-size require --surface window"
        );
        ensure!(
            surface != Surface::Layer || size.is_none(),
            "--size does not apply to --surface layer; use --thickness"
        );
        Ok(Self {
            script,
            surface,
            config: resolve(config.as_deref())?,
            channel,
            title,
            size,
            min_size,
            monitor,
            host,
            hidden,
            layer,
            args: rest,
        })
    }

    /// Flags for the renderer. The config root is handed over so every
    /// process of one session reads the same generation.
    pub fn renderer_args(&self, socket: &Path, control: &Path) -> Vec<OsString> {
        let mut out: Vec<OsString> = Vec::new();
        match (self.surface, self.layer) {
            (Surface::Layer, Some(layer)) => {
                out.extend(
                    ["--layer", "--edge", layer.edge.as_str(), "--thickness"].map(Into::into),
                );
                out.push(layer.thickness.to_string().into());
                if layer.exclusive {
                    out.push("--exclusive".into());
                }
                if layer.below {
                    out.extend(["--level", "bottom"].map(OsString::from));
                }
                out.extend(["--stall-timeout", STALL_TIMEOUT].map(OsString::from));
            }
            (Surface::Overlay, _) => {
                out.push("--stage".into());
                if !self.hidden {
                    out.extend(["--stage-visible", "--stage-exit-on-hide"].map(OsString::from));
                }
                if self.host {
                    out.push("--stage-host".into());
                }
            }
            _ => {
                out.extend(["--stage", "--window"].map(Into::into));
                out.push(
                    self.title
                        .clone()
                        .unwrap_or_else(|| "Hearth".to_owned())
                        .into(),
                );
                let (width, height) = self.size.unwrap_or((744, 784));
                out.extend(["--size".into(), format!("{width}x{height}").into()]);
                let (width, height) = self.min_size.unwrap_or((360, 240));
                out.extend(["--min-size".into(), format!("{width}x{height}").into()]);
            }
        }
        if let Some(monitor) = &self.monitor {
            out.extend(["--monitor".into(), monitor.into()]);
        }
        out.extend([
            "--channel".into(),
            self.channel.clone().into(),
            "--ui-socket".into(),
        ]);
        out.push(socket.into());
        if self.surface != Surface::Layer {
            out.push("--stage-control".into());
            out.push(control.into());
        }
        out.extend(self.config.renderer_args());
        out
    }

    /// Controller arguments after the script: sockets, the binary directory,
    /// the config root, then the caller's own arguments.
    pub fn controller_args(&self, socket: &Path, control: &Path, bin: &Path) -> Vec<OsString> {
        let mut out: Vec<OsString> = vec!["--ui-socket".into(), socket.into()];
        if self.surface != Surface::Layer {
            out.extend(["--control".into(), control.into()]);
        }
        out.extend(["--bin".into(), bin.into()]);
        out.extend(self.config.child_args());
        if !self.args.is_empty() {
            out.push("--".into());
            out.extend(self.args.iter().map(OsString::from));
        }
        out
    }
}

pub fn run(spec: &RunSpec) -> Result<()> {
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?);
    let hearth = runtime.join("hearth");
    window_host::private_directory(&hearth)?;
    let root = hearth.join("run");
    window_host::private_directory(&root)?;
    let directory = window_host::PrivateDirectory::unique_child(&root, "r")?;
    let (socket, control) = match spec.monitor.as_deref().filter(|_| spec.host) {
        Some(output) => {
            let host = Host::prepare(output)?;
            (host.socket, host.control)
        }
        None => (
            directory.path().join("ui.sock"),
            directory.path().join("ctl.sock"),
        ),
    };
    ensure!(
        socket.as_os_str().as_bytes().len() < 108,
        "XDG runtime path is too long for a Hearth socket"
    );
    let executable = std::env::current_exe()?;
    let modules = window_host::scheme_directory(&executable)?;
    let bin = executable
        .parent()
        .context("Cannot locate Hearth binaries")?;
    let shutdown = Shutdown::new()?;
    let renderer = window_host::Process::spawn(
        Command::new(bin.join("hearth"))
            .args(spec.renderer_args(&socket, &control))
            .stdin(Stdio::null()),
        Duration::from_secs(3),
        "Cannot start renderer",
    )?;
    let controller = window_host::Process::spawn(
        window_host::guile_command(&modules, &spec.config)?
            .arg(&spec.script)
            .args(spec.controller_args(&socket, &control, bin))
            .stdin(Stdio::null()),
        Duration::from_secs(3),
        "Cannot start controller",
    )?;
    window_host::supervise(vec![renderer, controller], &shutdown, "Run")
}

/// Loads the root as a panel controller does and fails when `panels.json`
/// names a panel that `config.scm` never registers. A neutral config has
/// nothing to check.
pub fn check_registry(config: &Config) -> Result<()> {
    let Some(root) = config.root() else {
        return Ok(());
    };
    let executable = std::env::current_exe()?;
    let modules = window_host::scheme_directory(&executable)?;
    let output = window_host::guile_command(&modules, config)?
        .arg(modules.join("hearth/check-main.scm"))
        .arg(root)
        .stdin(Stdio::null())
        .output()
        .context("Cannot run guile to check the config")?;
    ensure!(
        output.status.success(),
        "Config {} does not load: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// `hearth bar`: the config's bar controller on a layer surface.
pub fn bar_spec(args: impl IntoIterator<Item = String>) -> Result<RunSpec> {
    let mut args = args.into_iter();
    let mut config = None::<String>;
    let mut monitor = None::<String>;
    let mut edge = Edge::Left;
    let mut thickness = DEFAULT_BAR_THICKNESS;
    let mut exclusive = true;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => config = Some(value(&mut args, "--config")?),
            "--monitor" => monitor = Some(value(&mut args, "--monitor")?),
            "--edge" => edge = Edge::parse(&value(&mut args, "--edge")?)?,
            "--thickness" => thickness = value(&mut args, "--thickness")?.parse()?,
            "--no-exclusive" => exclusive = false,
            other => bail!("Unknown argument: {other}\n{BAR_USAGE}"),
        }
    }
    let monitor = monitor.with_context(|| format!("--monitor is required\n{BAR_USAGE}"))?;
    let mut forwarded = vec![
        BAR_SCRIPT.to_owned(),
        "--surface".into(),
        "layer".into(),
        "--channel".into(),
        "bar".into(),
        "--monitor".into(),
        monitor.clone(),
        "--edge".into(),
        edge.as_str().into(),
        "--thickness".into(),
        thickness.to_string(),
    ];
    if exclusive {
        forwarded.push("--exclusive".into());
    }
    if let Some(config) = config {
        forwarded.extend(["--config".into(), config]);
    }
    forwarded.extend([
        "--".into(),
        monitor,
        thickness.to_string(),
        edge.as_str().into(),
    ]);
    let mut spec = RunSpec::parse(forwarded)?;
    spec.script = spec
        .config
        .scheme_dir()
        .map(|dir| dir.join(BAR_SCRIPT))
        .filter(|path| path.is_file())
        .context("No bar controller: the config has no scheme/bar.scm")?;
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<RunSpec> {
        RunSpec::parse_with(args.iter().map(|s| (*s).to_owned()), |path| {
            Config::resolve_with(path, None, None)
        })
    }

    fn strings(args: Vec<OsString>) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn bar_controller_learns_its_output_thickness_and_edge() {
        let root = std::env::temp_dir().join(format!("hearth-bar-spec-{}", std::process::id()));
        std::fs::create_dir_all(root.join("scheme")).expect("root");
        std::fs::write(root.join("scheme").join(BAR_SCRIPT), "").expect("script");
        std::fs::write(root.join("config.scm"), "").expect("config");
        let config = root.to_string_lossy().into_owned();
        let args = ["--monitor", "DP-1", "--edge", "right", "--thickness", "48"];
        let spec = bar_spec(
            args.into_iter()
                .map(str::to_owned)
                .chain(["--config".into(), config]),
        );
        std::fs::remove_dir_all(&root).expect("cleanup");
        assert_eq!(spec.expect("spec").args, ["DP-1", "48", "right"]);
    }

    #[test]
    fn layer_requires_edge_and_thickness() {
        assert!(parse(&["x.scm", "--surface", "layer"]).is_err());
        assert!(parse(&["x.scm", "--surface", "layer", "--edge", "left"]).is_err());
        let spec = parse(&[
            "x.scm",
            "--surface",
            "layer",
            "--edge",
            "top",
            "--thickness",
            "32",
            "--exclusive",
            "--level",
            "bottom",
            "--monitor",
            "DP-1",
        ])
        .expect("layer");
        let text = strings(spec.renderer_args(Path::new("/s"), Path::new("/c")));
        assert_eq!(
            text,
            [
                "--layer",
                "--edge",
                "top",
                "--thickness",
                "32",
                "--exclusive",
                "--level",
                "bottom",
                "--stall-timeout",
                "2s",
                "--monitor",
                "DP-1",
                "--channel",
                "run",
                "--ui-socket",
                "/s"
            ]
        );
    }

    #[test]
    fn window_and_overlay_pass_the_control_socket() {
        let window = parse(&["x.scm", "--surface", "window", "--title", "T"]).expect("window");
        let text = strings(window.renderer_args(Path::new("/s"), Path::new("/c")));
        assert!(text.windows(2).any(|w| w == ["--window", "T"]));
        assert!(text.windows(2).any(|w| w == ["--stage-control", "/c"]));
        let overlay = parse(&["x.scm", "--surface", "overlay", "--", "a", "b"]).expect("overlay");
        assert_eq!(overlay.args, ["a", "b"]);
        assert!(parse(&["x.scm", "--surface", "overlay", "--host"]).is_err());
        assert!(
            parse(&[
                "x.scm",
                "--surface",
                "window",
                "--host",
                "--monitor",
                "DP-1"
            ])
            .is_err()
        );
        let host = parse(&[
            "x.scm",
            "--surface",
            "overlay",
            "--host",
            "--monitor",
            "DP-1",
        ])
        .expect("host");
        let text = strings(host.renderer_args(Path::new("/s"), Path::new("/c")));
        assert!(text.contains(&"--stage-host".to_owned()));
        assert!(parse(&["x.scm", "--surface", "overlay", "--edge", "left"]).is_err());
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse(&["x.scm"]).is_err());
        assert!(parse(&["x.scm", "--surface", "dock"]).is_err());
        assert!(parse(&["x.scm", "--surface", "window", "--size", "0x5"]).is_err());
        assert!(parse(&["x.scm", "--surface", "window", "--bogus"]).is_err());
        assert!(
            parse(&[
                "x.scm",
                "--surface",
                "window",
                "--config",
                "/nonexistent-hearth"
            ])
            .is_err()
        );
    }

    #[test]
    fn controller_receives_trailing_arguments() {
        let spec = parse(&["x.scm", "--surface", "overlay", "--", "DP-1"]).expect("spec");
        let text =
            strings(spec.controller_args(Path::new("/s"), Path::new("/c"), Path::new("/bin")));
        assert_eq!(
            text,
            [
                "--ui-socket",
                "/s",
                "--control",
                "/c",
                "--bin",
                "/bin",
                "--",
                "DP-1"
            ]
        );
    }
}
