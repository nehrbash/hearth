//! Panels drawn as guests of a surface that stays mapped. Every extra channel on a host
//! stage is a guest; the renderer moves it in and out, so the compositor never sees a
//! surface appear and has nothing to animate.

use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::{scene::Bounds, stage_overlay, wayland::Edge, window_host};

const OPEN_SECONDS: f64 = 0.35;
const CLOSE_SECONDS: f64 = 0.22;
const MAX_REQUEST: u64 = 4096;

/// How a guest enters and leaves, from the `reveal` object of its channel data.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Reveal {
    /// The screen edge it slides out of and that edge's coordinate; it fades without one.
    pub edge: Option<(Edge, f32)>,
    /// The node whose rectangle is the panel.
    pub key: Option<String>,
    /// The host's blob node that draws the panel's background, and its corner radius.
    pub blob: Option<(String, f32)>,
}

impl Reveal {
    /// `None` without a `reveal` object: such a guest comes and goes in one frame.
    pub(crate) fn parse(data: Option<&Value>) -> Option<Self> {
        let value = data?.get("reveal")?.as_object()?;
        let text = |name: &str| value.get(name).and_then(Value::as_str);
        let number = |name: &str| {
            value
                .get(name)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && v.abs() <= 16384.0)
                .map(|v| v as f32)
        };
        Some(Self {
            edge: text("edge")
                .and_then(|edge| Edge::parse(edge).ok())
                .zip(number("at")),
            key: text("key").map(str::to_owned),
            blob: text("blob").map(|key| (key.to_owned(), number("radius").unwrap_or(0.0))),
        })
    }
}

/// Where a guest is drawn at one moment of its motion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Pose {
    pub offset: [f32; 2],
    pub clip: Option<Bounds>,
    pub opacity: f32,
}

impl Pose {
    pub(crate) const REST: Self = Self {
        offset: [0.0, 0.0],
        clip: None,
        opacity: 1.0,
    };

    /// `shown` runs from 0, hidden behind the edge, to 1. `panel` is the panel's rectangle
    /// at rest on a surface of `size`.
    pub(crate) fn of(reveal: &Reveal, panel: Option<[f32; 4]>, size: [f32; 2], shown: f32) -> Self {
        let hidden = 1.0 - shown;
        let (Some((edge, at)), Some([x, y, width, height])) = (reveal.edge, panel) else {
            return Self {
                opacity: shown,
                ..Self::REST
            };
        };
        let [w, h] = size;
        let (offset, clip) = match edge {
            Edge::Left => (
                [-(x + width - at) * hidden, 0.0],
                Bounds::new(at, 0.0, (w - at).max(0.0), h),
            ),
            Edge::Right => (
                [(at - x) * hidden, 0.0],
                Bounds::new(0.0, 0.0, at.max(0.0), h),
            ),
            Edge::Top => (
                [0.0, -(y + height - at) * hidden],
                Bounds::new(0.0, at, w, (h - at).max(0.0)),
            ),
            Edge::Bottom => (
                [0.0, (at - y) * hidden],
                Bounds::new(0.0, 0.0, w, at.max(0.0)),
            ),
        };
        Self {
            offset,
            clip: Some(clip),
            opacity: 1.0,
        }
    }
}

/// Progress of a guest between hidden and shown; closing mid-way turns around from there.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Motion {
    from: f64,
    elapsed: f64,
    closing: bool,
}

impl Motion {
    pub(crate) fn open() -> Self {
        Self {
            from: 0.0,
            elapsed: 0.0,
            closing: false,
        }
    }
    pub(crate) fn close(&mut self) {
        if !self.closing {
            *self = Self {
                from: self.shown(),
                elapsed: 0.0,
                closing: true,
            };
        }
    }
    pub(crate) fn closing(&self) -> bool {
        self.closing
    }
    fn duration(&self) -> f64 {
        if self.closing {
            CLOSE_SECONDS
        } else {
            OPEN_SECONDS
        }
    }
    /// A panel's first frame can follow a long idle gap, which must not skip its motion.
    pub(crate) fn advance(&mut self, seconds: f64) {
        self.elapsed = (self.elapsed + seconds.clamp(0.0, 0.05)).min(self.duration());
    }
    pub(crate) fn moving(&self) -> bool {
        self.elapsed < self.duration()
    }
    pub(crate) fn finished(&self) -> bool {
        self.closing && !self.moving()
    }
    pub(crate) fn shown(&self) -> f64 {
        let eased = 1.0 - (1.0 - self.elapsed / self.duration()).powi(3);
        if self.closing {
            self.from * (1.0 - eased)
        } else {
            self.from + (1.0 - self.from) * eased
        }
    }
}

/// The sockets of the host stage on one output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    pub socket: PathBuf,
    pub control: PathBuf,
    /// The surface's logical size, once a running host has told it.
    pub size: Option<(u64, u64)>,
}

impl Host {
    /// Creates the private directory that holds the sockets.
    pub fn prepare(output: &str) -> Result<Self> {
        let host = Self::on(output)?;
        let shell = host
            .socket
            .parent()
            .and_then(Path::parent)
            .context("Missing shell directory")?;
        let hearth = shell.parent().context("Missing runtime directory")?;
        for directory in [hearth, shell, &shell.join(output)] {
            window_host::private_directory(directory)?;
        }
        ensure!(
            host.control.as_os_str().as_bytes().len() < 108,
            "XDG runtime path is too long for a Hearth socket"
        );
        Ok(host)
    }

    fn on(output: &str) -> Result<Self> {
        ensure!(
            !output.is_empty()
                && output != "."
                && output != ".."
                && output
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
            "Invalid output name"
        );
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
        let directory = PathBuf::from(runtime).join("hearth/shell").join(output);
        Ok(Self {
            socket: directory.join("ui.sock"),
            control: directory.join("ctl.sock"),
            size: None,
        })
    }

    /// The running host on `output`, or on the focused output.
    pub fn find(output: Option<&str>) -> Option<Self> {
        let mut host = match output {
            Some(output) => Self::on(output),
            None => Self::on(&focused_output()?),
        }
        .ok()?;
        let status = stage_overlay::request(&host.control, &json!({"command":"status"})).ok()?;
        host.size = status["size"][0]
            .as_u64()
            .zip(status["size"][1].as_u64())
            .filter(|&(width, height)| width > 0 && height > 0);
        Some(host)
    }
}

fn focused_output() -> Option<String> {
    let state = crate::workspaces::Instance::discover(None)
        .ok()?
        .snapshot()
        .ok()?;
    state
        .monitors
        .into_iter()
        .find(|monitor| monitor.focused)
        .map(|monitor| monitor.name)
}

/// The control socket of one hosted panel, so its clients need not know where it is drawn.
/// `hide` ends this process, whose controller then leaves the host.
pub(crate) struct Relay(PathBuf);

impl Relay {
    pub(crate) fn bind(path: &Path, host: PathBuf, guest: String) -> Result<Self> {
        stage_overlay::prepare_socket(path)?;
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        std::thread::Builder::new()
            .name("hearth-relay".into())
            .spawn(move || {
                for client in listener.incoming().flatten() {
                    let (host, guest) = (host.clone(), guest.clone());
                    std::thread::spawn(move || {
                        let _ = answer(client, &host, &guest);
                    });
                }
            })?;
        Ok(Self(path.to_path_buf()))
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn answer(mut client: UnixStream, host: &Path, guest: &str) -> Result<()> {
    client.set_read_timeout(Some(Duration::from_secs(2)))?;
    client.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut line = String::new();
    BufReader::new(&client)
        .take(MAX_REQUEST)
        .read_line(&mut line)?;
    let request = serde_json::from_str::<Value>(&line).context("Request must be one JSON line");
    let hides = request
        .as_ref()
        .is_ok_and(|request| matches!(request["command"].as_str(), Some("hide" | "toggle")));
    let reply = request
        .and_then(|mut request| {
            if hides {
                return Ok(json!({"ok":true,"visible":false}));
            }
            request
                .as_object_mut()
                .context("Request must be an object")?
                .insert("guest".into(), json!(guest));
            stage_overlay::request(host, &request)
        })
        .unwrap_or_else(|error| json!({"ok":false,"error":format!("{error:#}")}));
    let sent = writeln!(client, "{reply}");
    if hides {
        // The panel's own shutdown handler closes the controller in order.
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    }
    Ok(sent?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_reveal_needs_its_edge_position() {
        assert_eq!(Reveal::parse(None), None);
        assert_eq!(Reveal::parse(Some(&json!({"keyboard":"none"}))), None);
        let fade = Reveal::parse(Some(&json!({"reveal":{}}))).unwrap();
        assert_eq!((fade.edge, fade.key, fade.blob), (None, None, None));
        let parsed = Reveal::parse(Some(&json!({"reveal":{
            "edge":"left","at":60,"key":"panel-body","blob":"frame","radius":18}})))
        .unwrap();
        assert_eq!(parsed.edge, Some((Edge::Left, 60.0)));
        assert_eq!(parsed.blob, Some(("frame".into(), 18.0)));
        let unplaced = Reveal::parse(Some(&json!({"reveal":{"edge":"left"}}))).unwrap();
        assert_eq!(unplaced.edge, None);
    }

    #[test]
    fn a_hidden_panel_lies_wholly_behind_its_edge() {
        let panel = [60.0, 200.0, 300.0, 400.0];
        let reveal = |edge, at| Reveal {
            edge: Some((edge, at)),
            key: None,
            blob: None,
        };
        let size = [1920.0, 1080.0];
        let left = Pose::of(&reveal(Edge::Left, 60.0), Some(panel), size, 0.0);
        assert_eq!(left.offset, [-300.0, 0.0]);
        assert_eq!(left.clip, Some(Bounds::new(60.0, 0.0, 1860.0, 1080.0)));
        let right = Pose::of(&reveal(Edge::Right, 360.0), Some(panel), size, 0.0);
        assert_eq!(right.offset, [300.0, 0.0]);
        let top = Pose::of(&reveal(Edge::Top, 200.0), Some(panel), size, 0.0);
        assert_eq!(top.offset, [0.0, -400.0]);
        let bottom = Pose::of(&reveal(Edge::Bottom, 600.0), Some(panel), size, 0.5);
        assert_eq!(bottom.offset, [0.0, 200.0]);
        let shown = Pose::of(&reveal(Edge::Left, 60.0), Some(panel), size, 1.0);
        assert_eq!(shown.offset, [0.0, 0.0]);
    }

    #[test]
    fn a_panel_without_an_edge_or_a_rectangle_fades() {
        let fade = Reveal {
            edge: None,
            key: None,
            blob: None,
        };
        let pose = Pose::of(&fade, Some([0.0; 4]), [10.0, 10.0], 0.25);
        assert_eq!((pose.offset, pose.opacity), ([0.0, 0.0], 0.25));
        let edge = Reveal {
            edge: Some((Edge::Left, 0.0)),
            ..fade
        };
        assert_eq!(Pose::of(&edge, None, [10.0, 10.0], 0.5).opacity, 0.5);
    }

    #[test]
    fn closing_turns_around_without_a_jump() {
        let mut motion = Motion::open();
        motion.advance(10.0);
        assert!(motion.moving(), "one long frame must not skip the motion");
        motion.advance(0.05);
        let before = motion.shown();
        assert!(before > 0.0 && before < 1.0);
        motion.close();
        assert!((motion.shown() - before).abs() < 1e-9);
        for _ in 0..5 {
            motion.advance(0.05);
        }
        assert!(motion.finished());
        assert!(motion.shown().abs() < 1e-9);
    }
}
