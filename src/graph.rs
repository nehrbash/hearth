//! The `graph_model` and `graph` wire nodes: a retained node-link view whose layout,
//! camera and pointer handling live in the renderer. It knows numbers, styles, classes and
//! opaque ids only.

use crate::{
    graph_sim::{self, Body, Physics, Sim},
    resources::{AssetRef, AssetRoots, Waker},
    scene::{Bounds, ImageAsset},
    text::Label,
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub const MAX_NODES: usize = 2048;
pub const MAX_EDGES: usize = 8192;
const MAX_STYLES: usize = 64;
const MAX_CLASSES: usize = 64;
const MAX_ID: usize = 256;
const MAX_LABEL: usize = 512;
const MAX_LABELLED: usize = 64;
const MAX_MEMO: usize = 4;

pub const TILE: usize = 128;
pub const TILE_CONTENT: usize = 112;
const GUTTER: usize = (TILE - TILE_CONTENT) / 2;
pub const TILE_LEVELS: usize = 4;
pub const ATLAS_SIDE: usize = 2048;
pub const TILES_PER_LAYER: usize = (ATLAS_SIDE / TILE) * (ATLAS_SIDE / TILE);
pub const MAX_TILES: usize = 1024;
const MAX_IMAGE_SIDE: u32 = 512;
/// Font size of a glyph inside its tile; the quad is scaled from this to `glyph_size`.
const GLYPH_EM: f32 = 80.0;
const MAX_IN_FLIGHT: usize = 32;
const TILE_BUDGET: Duration = Duration::from_millis(4);

const WARMUP_STEPS: u32 = 320;
const STEP_SECONDS: f32 = 0.008;
const MAX_CATCH_UP: u32 = 4;
/// The share of a frame hidden layout may take, and its limits in seconds.
const WARMUP_SHARE: f32 = 0.35;
const WARMUP_BUDGET: (f32, f32) = (0.001, 0.004);
/// How long a relayout may stay hidden before the nodes set out for it anyway.
const RELAYOUT_HOLD: f32 = 0.2;
const CLASS_SECONDS: f32 = 0.18;
/// Light reaches a hovered node quickly and leaves it slowly.
const LIT_SECONDS: (f32, f32) = (0.14, 0.45);
const HOVER_GROWTH: f32 = 0.14;
/// How fast drawn nodes follow the layout, per second.
const FOLLOW_RATE: f32 = 13.0;
const ENTER_SECONDS: f32 = 0.4;
const ENTER_SPREAD: f32 = 0.35;
const PICK_LERP: f32 = 0.22;
const RELAYOUT_HEAT: f32 = 0.18;
const DRAG_HEAT: f32 = 0.45;
const DRAG_THRESHOLD: f32 = 4.0;
const HIT_SLOP: f32 = 2.0;
const ZOOM_STEP: f32 = 1.12;
const ZOOM_RANGE: (f32, f32) = (0.25, 4.0);
const CAMERA_REPORT_SECONDS: f32 = 0.1;

/// Sprite kinds `shaders/graph.wgsl` draws.
pub mod sprite {
    pub const GLOW: f32 = 0.0;
    pub const DISC: f32 = 1.0;
    pub const TILE: f32 = 2.0;
    pub const HIRES: f32 = 3.0;
    pub const BAR: f32 = 4.0;
    pub const RING: f32 = 5.0;
}

pub type Rgba = [f32; 4];

fn finite(values: &[f32]) -> bool {
    values.iter().all(|v| v.is_finite() && v.abs() <= 1e6)
}

fn color_ok(color: &Rgba) -> bool {
    color.iter().all(|v| (0.0..=1.0).contains(v))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LineWire {
    Pair(f32, Rgba),
    Named { width: f32, color: Rgba },
}

/// A stroke, written `[width, rgba]` or `{"width", "color"}`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(from = "LineWire")]
pub struct Line {
    pub width: f32,
    pub color: Rgba,
}

impl From<LineWire> for Line {
    fn from(wire: LineWire) -> Self {
        match wire {
            LineWire::Pair(width, color) | LineWire::Named { width, color } => {
                Self { width, color }
            }
        }
    }
}

impl Line {
    fn mix(self, other: Self, t: f32) -> Self {
        let blend = |a: f32, b: f32| a + (b - a) * t;
        Self {
            width: blend(self.width, other.width),
            color: std::array::from_fn(|k| blend(self.color[k], other.color[k])),
        }
    }
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            finite(&[self.width]) && self.width >= 0.0 && color_ok(&self.color),
            "Invalid stroke"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Curve {
    Linear,
    InCubic,
    #[default]
    OutCubic,
    InOutCubic,
    OutBack,
}

impl Curve {
    pub fn sample(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear => t,
            Self::InCubic => t * t * t,
            Self::OutCubic => 1.0 - (1.0 - t).powi(3),
            Self::InOutCubic if t < 0.5 => 4.0 * t * t * t,
            Self::InOutCubic => 1.0 - (2.0 - 2.0 * t).powi(3) / 2.0,
            Self::OutBack => {
                let back = t - 1.0;
                1.0 + back * back * (2.701_58 * back + 1.701_58)
            }
        }
    }
}

/// A value moving between two numbers on the graph's own clock.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tween {
    from: f32,
    to: f32,
    start: f32,
    seconds: f32,
    curve: Curve,
}

impl Tween {
    pub fn fixed(value: f32) -> Self {
        Self {
            from: value,
            to: value,
            ..Self::default()
        }
    }
    pub fn new(from: f32, to: f32, now: f32, seconds: f32, curve: Curve) -> Self {
        Self {
            from,
            to,
            start: now,
            seconds: seconds.max(0.0),
            curve,
        }
    }
    pub fn value(&self, now: f32) -> f32 {
        if self.seconds <= 0.0 {
            return self.to;
        }
        let t = self.curve.sample((now - self.start) / self.seconds);
        self.from + (self.to - self.from) * t
    }
    pub fn active(&self, now: f32) -> bool {
        self.from != self.to && now < self.start + self.seconds
    }
    /// Eases to `to` over the class duration unless already heading there.
    fn retarget(&mut self, to: f32, now: f32) {
        self.retarget_over(to, now, CLASS_SECONDS);
    }
    fn retarget_over(&mut self, to: f32, now: f32, seconds: f32) {
        if self.to != to {
            *self = Self::new(self.value(now), to, now, seconds, Curve::OutCubic);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Fit {
    #[default]
    Contain,
    Cover,
}

fn glyph_size() -> f32 {
    0.6
}
fn white() -> Rgba {
    [1.0; 4]
}
fn one() -> f32 {
    1.0
}
fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct NodeStyle {
    pub fill: Rgba,
    #[serde(default)]
    pub glyph: Option<String>,
    #[serde(default)]
    pub font_family: Option<String>,
    #[serde(default = "white")]
    pub glyph_color: Rgba,
    #[serde(default = "glyph_size")]
    pub glyph_size: f32,
    #[serde(default)]
    pub image: Fit,
}

#[derive(Deserialize)]
struct ModelWire {
    styles: Vec<NodeStyle>,
    ids: Vec<String>,
    style: Vec<usize>,
    radius: Vec<f32>,
    glow: Vec<f32>,
    label: Vec<String>,
    #[serde(default)]
    image: Vec<Option<String>>,
    #[serde(default)]
    hires: Vec<Option<String>>,
    #[serde(default)]
    glyph: Vec<Option<String>>,
    #[serde(default)]
    edges: Vec<u32>,
}

/// The static half of a graph: what every node is and how they connect.
#[derive(Debug, PartialEq)]
pub struct Model {
    pub styles: Vec<NodeStyle>,
    pub ids: Vec<String>,
    pub style: Vec<usize>,
    /// Pixels; the wire carries sixteenths.
    pub radius: Vec<f32>,
    /// Idle glow opacity; the wire carries hundredths.
    pub glow: Vec<f32>,
    pub label: Vec<String>,
    pub image: Vec<Option<String>>,
    pub hires: Vec<Option<String>>,
    pub glyph: Vec<Option<String>>,
    pub edges: Vec<[u32; 2]>,
    pub adjacency: Vec<Vec<u32>>,
    pub index: HashMap<String, usize>,
}

impl Model {
    fn parse(value: &Value) -> Result<Self> {
        let wire = ModelWire::deserialize(value)?;
        let n = wire.ids.len();
        ensure!(n <= MAX_NODES, "graph model exceeds {MAX_NODES} nodes");
        ensure!(
            wire.styles.len() <= MAX_STYLES,
            "graph model exceeds {MAX_STYLES} styles"
        );
        for style in &wire.styles {
            ensure!(
                color_ok(&style.fill)
                    && color_ok(&style.glyph_color)
                    && (0.0..=4.0).contains(&style.glyph_size)
                    && style.glyph.as_ref().is_none_or(|g| g.len() <= 64)
                    && style.font_family.as_ref().is_none_or(|f| f.len() <= 256),
                "invalid graph node style"
            );
        }
        ensure!(
            [
                wire.style.len(),
                wire.radius.len(),
                wire.glow.len(),
                wire.label.len()
            ]
            .iter()
            .all(|len| *len == n),
            "graph model arrays differ in length"
        );
        let optional = |list: Vec<Option<String>>, limit: usize| -> Result<Vec<Option<String>>> {
            ensure!(
                list.is_empty() || list.len() == n,
                "graph model arrays differ in length"
            );
            ensure!(
                list.iter().flatten().all(|text| text.len() <= limit),
                "graph model string is too long"
            );
            let mut list = list;
            list.resize(n, None);
            Ok(list)
        };
        ensure!(
            wire.style.iter().all(|s| *s < wire.styles.len()),
            "graph style index out of range"
        );
        ensure!(
            finite(&wire.radius) && wire.radius.iter().all(|r| *r >= 0.0 && *r <= 16.0 * 1024.0),
            "invalid graph radius"
        );
        ensure!(
            wire.glow.iter().all(|g| (0.0..=100.0).contains(g)),
            "invalid graph glow"
        );
        ensure!(
            wire.label.iter().all(|l| l.len() <= MAX_LABEL),
            "graph label exceeds {MAX_LABEL} bytes"
        );
        let mut index = HashMap::with_capacity(n);
        for (i, id) in wire.ids.iter().enumerate() {
            ensure!(
                !id.is_empty() && id.len() <= MAX_ID,
                "graph id must be 1..{MAX_ID} bytes"
            );
            ensure!(index.insert(id.clone(), i).is_none(), "duplicate graph id");
        }
        ensure!(
            wire.edges.len().is_multiple_of(2) && wire.edges.len() <= 2 * MAX_EDGES,
            "graph edges must be at most {MAX_EDGES} index pairs"
        );
        let mut edges = Vec::with_capacity(wire.edges.len() / 2);
        for &[a, b] in wire.edges.as_chunks::<2>().0 {
            ensure!(
                a != b && (a as usize) < n && (b as usize) < n,
                "invalid graph edge"
            );
            edges.push([a.min(b), a.max(b)]);
        }
        edges.sort_unstable();
        edges.dedup();
        let mut adjacency = vec![Vec::new(); n];
        for [a, b] in &edges {
            adjacency[*a as usize].push(*b);
            adjacency[*b as usize].push(*a);
        }
        Ok(Self {
            image: optional(wire.image, 255)?,
            hires: optional(wire.hires, 255)?,
            glyph: optional(wire.glyph, 64)?,
            styles: wire.styles,
            ids: wire.ids,
            style: wire.style,
            radius: wire.radius.iter().map(|r| r / 16.0).collect(),
            glow: wire.glow.iter().map(|g| g / 100.0).collect(),
            label: wire.label,
            edges,
            adjacency,
            index,
        })
    }
}

type Memo = Mutex<Vec<(Value, Arc<Model>)>>;
static MODELS: LazyLock<Memo> = LazyLock::new(Mutex::default);

/// Parses a `graph_model` payload once; an equal value returns the same `Arc`, which is
/// how a state-only patch costs a comparison instead of a parse.
pub fn model(value: &Value) -> Result<Arc<Model>> {
    if let Ok(memo) = MODELS.lock()
        && let Some((_, model)) = memo.iter().find(|(known, _)| known == value)
    {
        return Ok(model.clone());
    }
    let model = Arc::new(Model::parse(value)?);
    if let Ok(mut memo) = MODELS.lock() {
        if memo.len() >= MAX_MEMO {
            memo.remove(0);
        }
        memo.push((value.clone(), model.clone()));
    }
    Ok(model)
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Class {
    /// `[mul, add]` applied to the rest radius.
    pub radius: [f32; 2],
    #[serde(default)]
    pub cap: Option<f32>,
    #[serde(default = "one")]
    pub opacity: f32,
    #[serde(default)]
    pub attract: f32,
    #[serde(default)]
    pub z: i32,
    #[serde(default)]
    pub glow: Option<f32>,
    #[serde(default)]
    pub border: Option<Line>,
    #[serde(default = "one")]
    pub image_opacity: f32,
    #[serde(default)]
    pub rank: usize,
    #[serde(default = "yes")]
    pub pickable: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Pick {
    pub node: String,
    pub radius: f32,
    #[serde(default)]
    pub attract: f32,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Selected {
    pub node: String,
    pub radius: f32,
    #[serde(default)]
    pub ms: f32,
    #[serde(default)]
    pub others_cap: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Focus,
    Rank,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Focus {
    pub dim: f32,
    pub incident: Line,
    pub other: Line,
    pub idle: Line,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Borders {
    pub current: Line,
    pub hover: Line,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Glow {
    pub image: String,
    pub scale: f32,
    pub current: f32,
    pub hover: f32,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Labels {
    #[serde(default)]
    pub nodes: Vec<usize>,
    pub width: f32,
    pub size: f32,
    pub hover_size: f32,
    pub gap: f32,
    pub color: Rgba,
    pub outline: Rgba,
    #[serde(default)]
    pub font_family: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Fade {
    pub from: f32,
    pub to: f32,
    #[serde(default)]
    pub ms: f32,
    #[serde(default)]
    pub easing: Curve,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Heat {
    pub id: u64,
    pub alpha: f32,
}

/// How the first layout unfolds: every node starts at `scale` of its distance from the
/// centre, moving sideways at `swirl` times that distance a second, and is drawn home at
/// `rate` per second.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct Enter {
    pub scale: f32,
    #[serde(default)]
    pub swirl: f32,
    pub rate: f32,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct View {
    pub id: u64,
    #[serde(default)]
    pub zoom: Option<f32>,
    #[serde(default)]
    pub x: Option<f32>,
    #[serde(default)]
    pub y: Option<f32>,
    #[serde(default)]
    pub node: Option<String>,
    /// `[left, top, right, bottom]`: a node already inside them is left where it is.
    #[serde(default)]
    pub margins: Option<[f32; 4]>,
    #[serde(default)]
    pub ms: f32,
    #[serde(default)]
    pub easing: Curve,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Step,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Command {
    pub id: u64,
    pub op: Op,
    pub direction: [f32; 2],
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct PhysicsWire {
    cell: Option<f32>,
    repulsion: Option<f32>,
    spring_length: Option<f32>,
    spring_k: Option<f32>,
    collide_padding: Option<f32>,
    damping: Option<f32>,
    max_speed: Option<f32>,
    alpha_decay: Option<f32>,
    alpha_min: Option<f32>,
    ticks: Option<u32>,
    radius_lerp: Option<f32>,
}

impl PhysicsWire {
    fn resolve(&self) -> Physics {
        let d = Physics::default();
        let pick = |value: Option<f32>, default: f32, low: f32, high: f32| {
            value
                .filter(|v| v.is_finite())
                .map_or(default, |v| v.clamp(low, high))
        };
        Physics {
            cell: pick(self.cell, d.cell, 16.0, 4096.0),
            repulsion: pick(self.repulsion, d.repulsion, 0.0, 1e6),
            spring_length: pick(self.spring_length, d.spring_length, 0.0, 4096.0),
            spring_k: pick(self.spring_k, d.spring_k, 0.0, 1.0),
            collide_padding: pick(self.collide_padding, d.collide_padding, 0.0, 512.0),
            damping: pick(self.damping, d.damping, 0.0, 1.0),
            max_speed: pick(self.max_speed, d.max_speed, 0.0, 1000.0),
            alpha_decay: pick(self.alpha_decay, d.alpha_decay, 0.001, 1.0),
            alpha_min: pick(self.alpha_min, d.alpha_min, 1e-6, 1.0),
            ticks: self.ticks.map_or(d.ticks, |t| t.min(10_000)),
            radius_lerp: pick(self.radius_lerp, d.radius_lerp, 0.01, 1.0),
        }
    }
}

/// The small, frequently patched half of a graph.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Spec {
    pub model: String,
    pub classes: Vec<Class>,
    pub class: Vec<usize>,
    /// `[index, x, y, radius × 16, attract × 1000]`
    #[serde(default)]
    pub place: Vec<[f32; 5]>,
    #[serde(default)]
    pub pick: Option<Pick>,
    #[serde(default)]
    pub selected: Option<Selected>,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub focus: Option<Focus>,
    #[serde(default)]
    pub ranks: Option<[Line; 5]>,
    #[serde(default)]
    pub links: Option<Line>,
    #[serde(default)]
    pub borders: Option<Borders>,
    #[serde(default)]
    pub glow: Option<Glow>,
    #[serde(default)]
    pub labels: Option<Labels>,
    #[serde(default)]
    pub orbit: bool,
    /// How far past its bounds the graph still draws, in logical pixels.
    #[serde(default)]
    pub bleed: f32,
    #[serde(default = "yes")]
    pub motion: bool,
    #[serde(default)]
    pub fade: Option<Fade>,
    #[serde(default)]
    pub enter: Option<Enter>,
    #[serde(default)]
    pub heat: Option<Heat>,
    #[serde(default)]
    pub view: Option<View>,
    #[serde(default)]
    pub command: Option<Command>,
    #[serde(default)]
    pub physics: PhysicsWire,
}

impl Spec {
    pub fn parse(value: &Value) -> Result<Self> {
        let spec = Self::deserialize(value)?;
        ensure!(
            spec.classes.len() <= MAX_CLASSES,
            "graph exceeds {MAX_CLASSES} classes"
        );
        ensure!(
            finite(&[spec.bleed]) && spec.bleed >= 0.0,
            "invalid graph bleed"
        );
        for class in &spec.classes {
            ensure!(
                finite(&class.radius)
                    && class.cap.is_none_or(|c| finite(&[c]) && c >= 0.0)
                    && finite(&[class.opacity, class.attract, class.image_opacity])
                    && class.glow.is_none_or(|g| finite(&[g])),
                "invalid graph class"
            );
            if let Some(border) = &class.border {
                border.validate()?;
            }
        }
        ensure!(
            spec.class.len() <= MAX_NODES && spec.place.len() <= MAX_NODES,
            "graph state exceeds {MAX_NODES} nodes"
        );
        ensure!(
            spec.class.iter().all(|c| *c < spec.classes.len()),
            "graph class index out of range"
        );
        ensure!(
            spec.place.iter().all(|row| finite(row) && row[0] >= 0.0),
            "invalid graph placement"
        );
        let radius_ok = |r: f32| finite(&[r]) && (0.0..=1024.0).contains(&r);
        ensure!(
            spec.pick
                .as_ref()
                .is_none_or(|p| radius_ok(p.radius) && finite(&[p.attract])),
            "invalid graph pick"
        );
        ensure!(
            spec.selected.as_ref().is_none_or(|s| radius_ok(s.radius)
                && finite(&[s.ms])
                && s.others_cap.is_none_or(radius_ok)),
            "invalid graph selection"
        );
        let mut lines: Vec<&Line> = Vec::new();
        if let Some(focus) = &spec.focus {
            ensure!((0.0..=1.0).contains(&focus.dim), "invalid graph dim");
            lines.extend([&focus.incident, &focus.other, &focus.idle]);
        }
        lines.extend(spec.ranks.iter().flatten());
        lines.extend(spec.links.iter());
        if let Some(borders) = &spec.borders {
            lines.extend([&borders.current, &borders.hover]);
        }
        for line in lines {
            line.validate()?;
        }
        ensure!(
            spec.glow.as_ref().is_none_or(|g| g.image.len() <= 255
                && finite(&[g.scale, g.current, g.hover])
                && (0.0..=16.0).contains(&g.scale)),
            "invalid graph glow"
        );
        if let Some(labels) = &spec.labels {
            ensure!(
                labels.nodes.len() <= MAX_LABELLED
                    && finite(&[labels.width, labels.size, labels.hover_size, labels.gap])
                    && (1.0..=1024.0).contains(&labels.width)
                    && (1.0..=128.0).contains(&labels.size)
                    && (1.0..=128.0).contains(&labels.hover_size)
                    && color_ok(&labels.color)
                    && color_ok(&labels.outline)
                    && labels.font_family.as_ref().is_none_or(|f| f.len() <= 256),
                "invalid graph labels"
            );
        }
        ensure!(
            spec.fade
                .as_ref()
                .is_none_or(|f| finite(&[f.from, f.to, f.ms])),
            "invalid graph fade"
        );
        ensure!(
            spec.enter.is_none_or(|e| (0.0..=4.0).contains(&e.scale)
                && (-20.0..=20.0).contains(&e.swirl)
                && (0.5..=60.0).contains(&e.rate)),
            "invalid graph entrance"
        );
        ensure!(
            spec.heat.as_ref().is_none_or(|h| finite(&[h.alpha])),
            "invalid graph heat"
        );
        ensure!(
            spec.view.as_ref().is_none_or(|v| finite(&[
                v.zoom.unwrap_or(1.0),
                v.x.unwrap_or(0.0),
                v.y.unwrap_or(0.0),
                v.ms
            ]) && v.margins.is_none_or(|m| finite(&m))),
            "invalid graph view"
        );
        ensure!(
            spec.command.as_ref().is_none_or(|c| finite(&c.direction)),
            "invalid graph command"
        );
        Ok(spec)
    }

    /// Per-node lengths and indices must agree with the model.
    pub fn check(&self, model: &Model) -> Result<()> {
        let n = model.ids.len();
        ensure!(
            self.class.len() == n,
            "graph class has {} entries for {n} nodes",
            self.class.len()
        );
        ensure!(
            self.place.iter().all(|row| (row[0] as usize) < n),
            "graph placement index out of range"
        );
        ensure!(
            self.labels
                .as_ref()
                .is_none_or(|l| l.nodes.iter().all(|i| *i < n)),
            "graph label index out of range"
        );
        Ok(())
    }
}

/// Premultiplied linear colour of one tile level pyramid.
#[derive(Debug)]
pub struct Tile {
    pub levels: [Vec<u8>; TILE_LEVELS],
}

/// Append-only tiles; a new `store` id means every slot changed.
#[derive(Clone, Debug, Default)]
pub struct TileSet {
    pub store: u64,
    pub tiles: Vec<Arc<Tile>>,
}

impl PartialEq for TileSet {
    fn eq(&self, other: &Self) -> bool {
        self.store == other.store && self.tiles.len() == other.tiles.len()
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Sprite {
    /// Centre and half size, physical pixels.
    pub rect: [f32; 4],
    pub color: Rgba,
    pub uv: [f32; 4],
    /// Kind, stroke width, opacity, atlas layer.
    pub params: [f32; 4],
    /// Angle, circle clip, hires slot, unused.
    pub extra: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct EdgeSprite {
    pub ends: [f32; 4],
    /// Control point, width, unused.
    pub control: [f32; 4],
    pub color: Rgba,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LabelSprite {
    pub text: String,
    pub family: Option<String>,
    pub centre: f32,
    pub top: f32,
    /// Physical font size and elision width.
    pub size: f32,
    pub width: f32,
    pub color: Rgba,
    pub outline: Rgba,
    /// Physical outline width.
    pub spread: f32,
    pub opacity: f32,
}

/// One frame of a graph in physical surface pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphFrame {
    pub bounds: Bounds,
    pub edges: Vec<EdgeSprite>,
    pub labels: Vec<LabelSprite>,
    pub sprites: Vec<Sprite>,
    pub tiles: TileSet,
    pub glow: Option<ImageAsset>,
    pub hires: [Option<ImageAsset>; 2],
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Ring {
    /// Diameter added to the node's.
    pub gap: f32,
    pub width: f32,
    pub color: Rgba,
    #[serde(default)]
    pub ticks: u32,
    #[serde(default)]
    pub major_every: u32,
    /// `[width, length, opacity]`
    #[serde(default)]
    pub major: [f32; 3],
    #[serde(default)]
    pub minor: [f32; 3],
}

impl Ring {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            finite(&[self.gap, self.width])
                && color_ok(&self.color)
                && self.ticks <= 360
                && finite(&self.major)
                && finite(&self.minor),
            "invalid graph ring"
        );
        Ok(())
    }
}

/// Something the producer is told about.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphEvent {
    pub action: &'static str,
    pub node: Option<String>,
    /// North, east, south, west of `node`.
    pub near: Option<[Option<String>; 4]>,
    pub zoom: f32,
    pub command_id: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Default,
    Pointer,
    Grabbing,
}

#[derive(Clone, Copy, Debug)]
enum Press {
    Node {
        index: usize,
        start: [f32; 2],
        moved: bool,
    },
    Pan {
        start: [f32; 2],
        pan: [f32; 2],
    },
}

#[derive(Clone, Copy, Debug)]
struct Look {
    opacity: Tween,
    image: Tween,
    glow: Tween,
    /// Hover or selection light.
    lit: Tween,
    /// Growth into the scene; heading for 0 until the node has a place.
    enter: Tween,
}

/// Where a node is drawn as it follows its body, and how fast it moves.
#[derive(Clone, Copy, Debug, Default)]
struct Follow {
    pos: [f32; 2],
    vel: [f32; 2],
}

impl Follow {
    fn at(pos: [f32; 2]) -> Self {
        Self { pos, vel: [0.0; 2] }
    }
    /// A critically damped step towards `target`; `false` once it has arrived.
    fn step(&mut self, target: [f32; 2], rate: f32, delta: f32) -> bool {
        let decay = (-rate * delta).exp();
        for ((pos, vel), target) in self.pos.iter_mut().zip(&mut self.vel).zip(target) {
            let away = *pos - target;
            let push = (*vel + rate * away) * delta;
            *pos = target + (away + push) * decay;
            *vel = (*vel - rate * push) * decay;
        }
        let away = (self.pos[0] - target[0]).hypot(self.pos[1] - target[1]);
        if away < 0.05 && self.vel[0].hypot(self.vel[1]) < 0.5 {
            *self = Self::at(target);
            return false;
        }
        true
    }
}

#[derive(Debug)]
enum Slot {
    Ready(u32),
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TileKey {
    Image(String, Fit),
    Glyph(String, String, [u8; 4]),
}

#[derive(Default)]
struct Art {
    tiles: TileSet,
    slots: HashMap<TileKey, Slot>,
    pending: HashMap<TileKey, AssetRef>,
    /// Full-size glow and hires images; `None` once a name has failed.
    full: HashMap<String, Option<ImageAsset>>,
    /// Per node `[image, glyph]` slot, so a frame allocates no keys.
    nodes: Vec<[Option<u32>; 2]>,
    stale: bool,
    waiting: bool,
}

static NEXT_STORE: AtomicU64 = AtomicU64::new(1);

pub struct Graph {
    model: Arc<Model>,
    spec: Spec,
    sim: Sim,
    size: [f32; 2],
    clock: f32,
    drift: f32,
    debt: f32,
    warmup: u32,
    /// When the first layout was done.
    laid_at: Option<f32>,
    warmup_since: f32,
    follow: Vec<Follow>,
    following: bool,
    /// 1 while a selection dims the rest.
    dimmed: Tween,
    looks: Vec<Look>,
    frozen: Vec<(usize, [f32; 2])>,
    zoom: Tween,
    pan: [Tween; 2],
    fade: Tween,
    grown: Option<(usize, Tween)>,
    heat_id: Option<u64>,
    view_id: Option<u64>,
    command_id: Option<u64>,
    view: Option<View>,
    command: Option<Command>,
    hover: Option<usize>,
    press: Option<Press>,
    events: Vec<GraphEvent>,
    /// The node `near` was reported around; `Some(None)` is the screen centre.
    near_of: Option<Option<usize>>,
    near: [Option<usize>; 4],
    was_running: bool,
    reported: (f32, [f32; 2]),
    reported_at: f32,
    camera_dirty: bool,
    art: Art,
}

/// Events are bounded: a producer that stops draining loses the oldest.
const MAX_EVENTS: usize = 64;

impl Graph {
    pub fn new(model: Arc<Model>, spec: Spec, size: [f32; 2]) -> Self {
        let fade = spec.fade.as_ref().map_or(1.0, |f| f.from);
        let mut graph = Self {
            model: model.clone(),
            sim: Sim::new(Vec::new(), &[], Physics::default(), size),
            size,
            clock: 0.0,
            drift: 0.0,
            debt: 0.0,
            warmup: WARMUP_STEPS,
            laid_at: None,
            warmup_since: 0.0,
            follow: Vec::new(),
            following: false,
            dimmed: Tween::fixed(0.0),
            looks: Vec::new(),
            frozen: Vec::new(),
            zoom: Tween::fixed(1.0),
            pan: [Tween::fixed(0.0); 2],
            fade: Tween::fixed(fade),
            grown: None,
            heat_id: None,
            view_id: None,
            command_id: None,
            view: None,
            command: None,
            hover: None,
            press: None,
            events: Vec::new(),
            near_of: None,
            near: [None; 4],
            was_running: false,
            reported: (1.0, [0.0; 2]),
            reported_at: 0.0,
            camera_dirty: false,
            art: Art {
                tiles: TileSet {
                    store: NEXT_STORE.fetch_add(1, Ordering::Relaxed),
                    tiles: Vec::new(),
                },
                ..Art::default()
            },
            spec: spec.clone(),
        };
        graph.rebuild(None, &spec);
        graph.apply_spec(spec, true);
        graph
    }

    pub fn update(&mut self, model: Arc<Model>, spec: Spec, size: [f32; 2]) -> bool {
        let new_model = !Arc::ptr_eq(&self.model, &model);
        let resized = self.size != size;
        if !new_model && !resized && self.spec == spec {
            return false;
        }
        self.size = size;
        self.sim.set_size(size);
        if new_model {
            let old = std::mem::replace(&mut self.model, model);
            self.rebuild(Some(old), &spec);
        }
        self.apply_spec(spec, false);
        true
    }

    /// Bodies for the current model, keeping the motion of ids the previous one had.
    /// The new layout is found out of sight; until then nodes are drawn where they were.
    fn rebuild(&mut self, old: Option<Arc<Model>>, spec: &Spec) {
        let model = self.model.clone();
        let n = model.ids.len();
        let physics = spec.physics.resolve();
        let previous = |i: usize| {
            old.as_ref()
                .and_then(|old| old.index.get(&model.ids[i]).copied())
        };
        let mut bodies: Vec<Option<Body>> = (0..n)
            .map(|i| previous(i).and_then(|j| self.sim.bodies.get(j).copied()))
            .collect();
        for i in 0..n {
            if bodies[i].is_some() {
                continue;
            }
            let neighbour = model.adjacency[i]
                .iter()
                .find_map(|j| bodies[*j as usize].map(|body| body.pos));
            let pos = match neighbour {
                Some(at) => {
                    let near = graph_sim::orbit(0.0, i);
                    [at[0] + near[0] * 12.0, at[1] + near[1] * 12.0]
                }
                None => graph_sim::seed(i, n, self.size),
            };
            let radius = self.rest_radius(spec, i);
            bodies[i] = Some(Body {
                pos,
                radius,
                target_radius: radius,
                ..Body::default()
            });
        }
        let now = self.clock;
        self.follow = (0..n)
            .map(|i| {
                previous(i)
                    .and_then(|j| self.follow.get(j).copied())
                    .or_else(|| bodies[i].map(|body| Follow::at(body.pos)))
                    .unwrap_or_default()
            })
            .collect();
        let looks = (0..n)
            .map(|i| match previous(i).and_then(|j| self.looks.get(j)) {
                Some(look) => *look,
                None => {
                    let class = &spec.classes[spec.class[i]];
                    Look {
                        opacity: Tween::fixed(class.opacity),
                        image: Tween::fixed(class.image_opacity),
                        glow: Tween::new(model.glow[i], model.glow[i], now, 0.0, Curve::Linear),
                        lit: Tween::fixed(0.0),
                        enter: Tween::fixed(0.0),
                    }
                }
            })
            .collect();
        let hover = self.hover.and_then(|j| {
            let id = old.as_ref()?.ids.get(j)?;
            model.index.get(id).copied()
        });
        self.near_of = match self.near_of {
            Some(Some(j)) => old
                .as_ref()
                .and_then(|old| old.ids.get(j))
                .and_then(|id| model.index.get(id).copied())
                .map(Some),
            centre => centre,
        };
        self.grown = None;
        self.frozen.clear();
        self.hover = hover;
        self.press = None;
        self.looks = looks;
        self.sim = Sim::new(
            bodies.into_iter().flatten().collect(),
            &model.edges,
            physics,
            self.size,
        );
        // Art that no node names any more would otherwise hold its slot forever.
        if self.art.tiles.tiles.len() + n > MAX_TILES {
            self.art = Art {
                tiles: TileSet {
                    store: NEXT_STORE.fetch_add(1, Ordering::Relaxed),
                    tiles: Vec::new(),
                },
                ..Art::default()
            };
        }
        if self.laid_at.is_some() {
            self.sim.heat(RELAYOUT_HEAT);
        }
        self.warmup = WARMUP_STEPS;
        self.warmup_since = self.clock;
    }

    fn rest_radius(&self, spec: &Spec, i: usize) -> f32 {
        let class = &spec.classes[spec.class[i]];
        let radius = self.model.radius[i] * class.radius[0] + class.radius[1];
        radius.min(class.cap.unwrap_or(f32::INFINITY)).max(0.0)
    }

    fn lookup(&self, id: &str) -> Option<usize> {
        self.model.index.get(id).copied()
    }

    fn selected(&self) -> Option<usize> {
        self.lookup(&self.spec.selected.as_ref()?.node)
    }

    fn picked(&self) -> Option<usize> {
        self.lookup(&self.spec.pick.as_ref()?.node)
    }

    fn apply_spec(&mut self, spec: Spec, first: bool) {
        let old_selected = if first { None } else { self.selected() };
        let fade_changed = !first && self.spec.fade != spec.fade;
        self.spec = spec;
        let spec = self.spec.clone();
        self.sim.physics = spec.physics.resolve();
        for i in 0..self.model.ids.len() {
            let class = &spec.classes[spec.class[i]];
            let radius = self.rest_radius(&spec, i);
            let body = &mut self.sim.bodies[i];
            body.target_radius = radius;
            body.pickable = class.pickable;
            body.isolated = false;
            // An unplaced node is held near where it is, not dragged to the middle.
            body.target = body.pos;
            body.attract = class.attract;
        }
        for row in &spec.place {
            if let Some(body) = self.sim.bodies.get_mut(row[0] as usize) {
                body.target = [row[1], row[2]];
                body.target_radius = (row[3] / 16.0).max(0.0);
                body.attract = row[4] / 1000.0;
            }
        }
        if let (Some(index), Some(pick)) = (self.picked(), &spec.pick) {
            let body = &mut self.sim.bodies[index];
            body.target = [0.0; 2];
            body.target_radius = pick.radius;
            body.attract = pick.attract;
            body.isolated = true;
        }
        let selected = self.selected();
        let picked = self.picked();
        let drift = self.drift;
        self.frozen
            .retain(|(i, _)| Some(*i) == selected || Some(*i) == picked);
        for index in [selected, picked].into_iter().flatten() {
            if !self.frozen.iter().any(|(i, _)| *i == index) {
                let offset = if spec.orbit {
                    graph_sim::orbit(drift, index)
                } else {
                    [0.0; 2]
                };
                self.frozen.push((index, offset));
            }
        }
        match (selected, &spec.selected) {
            (Some(index), Some(wanted)) => {
                if old_selected != Some(index)
                    || self.grown.is_none_or(|(_, t)| t.to != wanted.radius)
                {
                    let from = self.sim.bodies[index].radius;
                    let seconds = if spec.motion { wanted.ms / 1000.0 } else { 0.0 };
                    self.grown = Some((
                        index,
                        Tween::new(from, wanted.radius, self.clock, seconds, Curve::OutCubic),
                    ));
                }
            }
            _ => self.grown = None,
        }
        if let Some(fade) = &spec.fade
            && (fade_changed || first)
        {
            let seconds = if spec.motion { fade.ms / 1000.0 } else { 0.0 };
            self.fade = Tween::new(fade.from, fade.to, self.clock, seconds, fade.easing);
        }
        if let Some(heat) = &spec.heat
            && self.heat_id != Some(heat.id)
        {
            self.heat_id = Some(heat.id);
            // A reheat follows a rescore, after which the producer has dropped `near`.
            self.near_of = None;
            if self.laid_at.is_some() {
                self.sim.heat(heat.alpha);
            }
        }
        if let Some(view) = &spec.view
            && self.view_id != Some(view.id)
        {
            self.view_id = Some(view.id);
            self.view = Some(view.clone());
        }
        if let Some(command) = &spec.command
            && self.command_id != Some(command.id)
        {
            self.command_id = Some(command.id);
            self.command = Some(command.clone());
        }
        self.art.stale = true;
        self.retarget_looks();
        self.run_pending();
    }

    /// The selection whose surroundings stand out.
    fn neighbourhood(&self) -> Option<usize> {
        match self.spec.mode {
            Mode::Focus => self.selected(),
            Mode::Rank => None,
        }
    }

    fn retarget_looks(&mut self) {
        let now = self.clock;
        let selected = self.selected();
        let focus = self.neighbourhood();
        let dim = self.spec.focus.as_ref().map_or(1.0, |f| f.dim);
        self.dimmed
            .retarget(f32::from(u8::from(focus.is_some())), now);
        let mut lit = vec![focus.is_none(); self.looks.len()];
        if let Some(focus) = focus {
            lit[focus] = true;
            for &j in &self.model.adjacency[focus] {
                lit[j as usize] = true;
            }
        }
        for (i, (look, lit)) in self.looks.iter_mut().zip(lit).enumerate() {
            let class = &self.spec.classes[self.spec.class[i]];
            let current = selected == Some(i);
            let opacity = match () {
                () if current => 1.0,
                () if lit => class.opacity,
                () => class.opacity * dim,
            };
            let image = if current { 1.0 } else { class.image_opacity };
            let glow = match &self.spec.glow {
                Some(glow) if current => glow.current,
                Some(glow) if self.hover == Some(i) => class.glow.unwrap_or(glow.hover),
                _ => class.glow.unwrap_or(self.model.glow[i]),
            };
            look.opacity.retarget(opacity, now);
            look.image.retarget(image, now);
            look.glow.retarget(glow, now);
            let light = current || self.hover == Some(i);
            let seconds = if light { LIT_SECONDS.0 } else { LIT_SECONDS.1 };
            look.lit
                .retarget_over(f32::from(u8::from(light)), now, seconds);
        }
    }

    fn offset(&self, i: usize) -> [f32; 2] {
        if let Some((_, offset)) = self.frozen.iter().find(|(j, _)| *j == i) {
            return *offset;
        }
        if self.spec.orbit {
            graph_sim::orbit(self.drift, i)
        } else {
            [0.0; 2]
        }
    }

    /// Where a node is drawn, in world coordinates.
    fn position(&self, i: usize) -> [f32; 2] {
        let pos = self.follow[i].pos;
        let offset = self.offset(i);
        [pos[0] + offset[0], pos[1] + offset[1]]
    }

    fn radius(&self, i: usize) -> f32 {
        if let Some((index, tween)) = &self.grown
            && *index == i
        {
            return tween.value(self.clock);
        }
        let radius = self.sim.bodies[i].radius;
        let cap = self
            .spec
            .selected
            .as_ref()
            .and_then(|s| s.others_cap)
            .filter(|_| self.picked() != Some(i));
        radius.min(cap.unwrap_or(f32::INFINITY))
    }

    fn zoom_now(&self) -> f32 {
        self.zoom.value(self.clock)
    }

    fn pan_now(&self) -> [f32; 2] {
        [self.pan[0].value(self.clock), self.pan[1].value(self.clock)]
    }

    /// World to local logical pixels.
    fn screen(&self, world: [f32; 2]) -> [f32; 2] {
        let (zoom, pan) = (self.zoom_now(), self.pan_now());
        [
            world[0] * zoom + pan[0] + self.size[0] * 0.5,
            world[1] * zoom + pan[1] + self.size[1] * 0.5,
        ]
    }

    fn world(&self, screen: [f32; 2]) -> [f32; 2] {
        let (zoom, pan) = (self.zoom_now(), self.pan_now());
        [
            (screen[0] - pan[0] - self.size[0] * 0.5) / zoom,
            (screen[1] - pan[1] - self.size[1] * 0.5) / zoom,
        ]
    }

    /// Centre and radius on screen of a node, once the first layout is done.
    pub fn node_screen(&self, id: &str) -> Option<([f32; 2], f32)> {
        let index = self.lookup(id)?;
        self.laid_out().then(|| {
            (
                self.screen(self.position(index)),
                self.radius(index) * self.zoom_now(),
            )
        })
    }

    /// `(pan_x, pan_y, zoom)` in logical pixels.
    pub fn camera(&self) -> [f32; 3] {
        let pan = self.pan_now();
        [pan[0], pan[1], self.zoom_now()]
    }

    pub fn laid_out(&self) -> bool {
        self.laid_at.is_some()
    }

    pub fn alpha(&self) -> f32 {
        self.sim.alpha()
    }

    /// World position of a node, without the idle sway.
    pub fn body(&self, id: &str) -> Option<[f32; 2]> {
        Some(self.sim.bodies[self.lookup(id)?].pos)
    }

    fn step_from(&self, origin: Option<usize>, direction: [f32; 2]) -> Option<usize> {
        let from = match origin {
            Some(i) => self.position(i),
            None => self.world([self.size[0] * 0.5, self.size[1] * 0.5]),
        };
        let candidates = (0..self.sim.bodies.len())
            .filter(|i| Some(*i) != origin && self.sim.bodies[*i].pickable)
            .map(|i| (i, self.position(i)));
        graph_sim::directional(candidates, from, direction)
    }

    /// North, east, south, west.
    fn around(&self, origin: Option<usize>) -> [Option<usize>; 4] {
        [[0.0, -1.0], [1.0, 0.0], [0.0, 1.0], [-1.0, 0.0]]
            .map(|direction| self.step_from(origin, direction))
    }

    fn emit(&mut self, action: &'static str, node: Option<usize>, command_id: Option<u64>) {
        let near = matches!(action, "select" | "step" | "near").then(|| {
            self.around(node)
                .map(|n| n.map(|i| self.model.ids[i].clone()))
        });
        if self.events.len() >= MAX_EVENTS {
            self.events.remove(0);
        }
        self.events.push(GraphEvent {
            action,
            node: node.map(|i| self.model.ids[i].clone()),
            near,
            zoom: self.zoom_now(),
            command_id,
        });
    }

    pub fn take_events(&mut self) -> Vec<GraphEvent> {
        std::mem::take(&mut self.events)
    }

    fn report_near(&mut self, force: bool) {
        let current = self.selected().or_else(|| self.picked());
        let near = self.around(current);
        if self.near_of != Some(current) || (force && near != self.near) {
            self.near_of = Some(current);
            self.near = near;
            self.emit("near", current, None);
        }
    }

    /// Runs a waiting view or command once positions exist.
    fn run_pending(&mut self) {
        if self.warmup > 0 {
            return;
        }
        if let Some(view) = self.view.take() {
            self.run_view(&view);
        }
        if let Some(command) = self.command.take() {
            let origin = self.selected().or_else(|| self.picked());
            let result = self.step_from(origin, command.direction);
            self.emit("step", result, Some(command.id));
        }
        self.report_near(false);
    }

    fn run_view(&mut self, view: &View) {
        let now = self.clock;
        let (zoom, pan) = (self.zoom_now(), self.pan_now());
        let next_zoom = view
            .zoom
            .map_or(zoom, |z| z.clamp(ZOOM_RANGE.0, ZOOM_RANGE.1));
        let target = match &view.node {
            Some(id) => {
                let Some(index) = self.lookup(id) else {
                    return;
                };
                let at = self.screen(self.position(index));
                if let Some([left, top, right, bottom]) = view.margins
                    && at[0] >= left
                    && at[0] <= self.size[0] - right
                    && at[1] >= top
                    && at[1] <= self.size[1] - bottom
                {
                    return;
                }
                self.position(index)
            }
            None => [view.x.unwrap_or(0.0), view.y.unwrap_or(0.0)],
        };
        let seconds = if self.spec.motion {
            view.ms / 1000.0
        } else {
            0.0
        };
        self.zoom = Tween::new(zoom, next_zoom, now, seconds, view.easing);
        self.pan = [0, 1].map(|axis| {
            Tween::new(
                pan[axis],
                -target[axis] * next_zoom,
                now,
                seconds,
                view.easing,
            )
        });
        self.camera_dirty = true;
    }

    fn stop_camera(&mut self) {
        let (zoom, pan) = (self.zoom_now(), self.pan_now());
        self.zoom = Tween::fixed(zoom);
        self.pan = pan.map(Tween::fixed);
        self.view = None;
    }

    fn hit(&self, at: [f32; 2]) -> Option<usize> {
        if !self.laid_out() {
            return None;
        }
        let preferred: Vec<usize> = [self.selected(), self.picked()]
            .into_iter()
            .flatten()
            .collect();
        graph_sim::hit(
            (0..self.sim.bodies.len()).map(|i| (i, self.position(i), self.radius(i))),
            self.world(at),
            HIT_SLOP / self.zoom_now(),
            &preferred,
        )
    }

    /// Pointer positions are local logical pixels.
    pub fn press(&mut self, at: [f32; 2]) {
        self.stop_camera();
        self.press = Some(match self.hit(at) {
            Some(index) => {
                self.sim.bodies[index].pin = Some(self.sim.bodies[index].pos);
                Press::Node {
                    index,
                    start: at,
                    moved: false,
                }
            }
            None => Press::Pan {
                start: at,
                pan: self.pan_now(),
            },
        });
    }

    pub fn motion(&mut self, at: [f32; 2]) {
        match self.press {
            Some(Press::Node {
                index,
                start,
                moved,
            }) => {
                let travelled = (at[0] - start[0]).hypot(at[1] - start[1]);
                if !moved && travelled <= DRAG_THRESHOLD {
                    return;
                }
                if !moved {
                    self.sim.heat(DRAG_HEAT);
                }
                let world = self.world(at);
                let offset = self.offset(index);
                let pos = [world[0] - offset[0], world[1] - offset[1]];
                self.sim.bodies[index].pin = Some(pos);
                self.sim.bodies[index].pos = pos;
                self.follow[index] = Follow::at(pos);
                self.press = Some(Press::Node {
                    index,
                    start,
                    moved: true,
                });
            }
            Some(Press::Pan { start, pan }) => {
                self.pan = [0, 1].map(|a| Tween::fixed(pan[a] + at[a] - start[a]));
                self.camera_dirty = true;
            }
            None => self.hover_at(Some(at)),
        }
    }

    fn hover_at(&mut self, at: Option<[f32; 2]>) {
        let hit = at.and_then(|at| self.hit(at));
        if hit != self.hover {
            self.hover = hit;
            self.retarget_looks();
            self.emit("hover", hit, None);
        }
    }

    pub fn release(&mut self, at: [f32; 2]) {
        match self.press.take() {
            Some(Press::Node { index, moved, .. }) => {
                self.sim.bodies[index].pin = None;
                if moved {
                    self.sim.heat(DRAG_HEAT);
                } else if self.hit(at) == Some(index) {
                    let again = self.selected() == Some(index) || self.picked() == Some(index);
                    let action = if again { "activate" } else { "select" };
                    self.emit(action, Some(index), None);
                }
            }
            Some(Press::Pan { .. }) | None => {}
        }
    }

    pub fn leave(&mut self) {
        if let Some(Press::Node { index, .. }) = self.press.take()
            && let Some(body) = self.sim.bodies.get_mut(index)
        {
            body.pin = None;
        }
        self.hover_at(None);
    }

    pub fn pressed(&self) -> bool {
        self.press.is_some()
    }

    pub fn cursor(&self) -> Cursor {
        match self.press {
            Some(Press::Pan { .. } | Press::Node { moved: true, .. }) => Cursor::Grabbing,
            _ if self.hover.is_some() => Cursor::Pointer,
            _ => Cursor::Default,
        }
    }

    /// Zooms about the pointer; `steps` is positive scrolling down.
    pub fn wheel(&mut self, at: [f32; 2], steps: f32) {
        if !steps.is_finite() || steps == 0.0 {
            return;
        }
        self.stop_camera();
        let world = self.world(at);
        let zoom = (self.zoom_now() * ZOOM_STEP.powf(-steps.clamp(-8.0, 8.0)))
            .clamp(ZOOM_RANGE.0, ZOOM_RANGE.1);
        self.zoom = Tween::fixed(zoom);
        self.pan = [0, 1].map(|a| Tween::fixed(at[a] - self.size[a] * 0.5 - world[a] * zoom));
        self.camera_dirty = true;
    }

    fn settling(&self) -> bool {
        self.sim.running() || self.sim.radii_moving()
    }

    fn pick_off_centre(&self) -> bool {
        self.picked().is_some_and(|i| {
            let body = &self.sim.bodies[i];
            body.pin.is_none() && body.pos[0].hypot(body.pos[1]) > 0.25
        })
    }

    /// Anything that needs a frame at display rate.
    pub fn busy(&self) -> bool {
        let now = self.clock;
        self.warmup > 0
            || self.following
            || self.settling()
            || self.pick_off_centre()
            || self.press.is_some()
            || self.zoom.active(now)
            || self.pan.iter().any(|t| t.active(now))
            || self.fade.active(now)
            || self.grown.is_some_and(|(_, t)| t.active(now))
            || self.art.waiting
            || self.looks.iter().any(|l| {
                [l.opacity, l.image, l.glow, l.lit, l.enter]
                    .iter()
                    .any(|t| t.active(now))
            })
    }

    /// Only the idle sway is left, which a lower frame rate carries.
    pub fn idling(&self) -> bool {
        self.spec.motion && self.spec.orbit && !self.sim.bodies.is_empty()
    }

    pub fn advance(&mut self, delta: f32, assets: Option<&AssetRoots>) {
        let delta = delta.clamp(0.0, 0.05);
        self.clock += delta;
        if self.art.stale || self.art.waiting {
            self.load_art(assets, Some(Instant::now() + TILE_BUDGET));
        }
        if self.warmup > 0 {
            let budget = (delta * WARMUP_SHARE).clamp(WARMUP_BUDGET.0, WARMUP_BUDGET.1);
            self.warm(Some(Instant::now() + Duration::from_secs_f32(budget)));
            return;
        }
        if self.spec.orbit && self.spec.motion {
            self.drift += delta;
        }
        if self.settling() {
            self.debt += delta;
            let due = (self.debt / STEP_SECONDS) as u32;
            // A stalled frame drops its backlog rather than sustaining one.
            self.debt = if due > MAX_CATCH_UP {
                0.0
            } else {
                self.debt - due as f32 * STEP_SECONDS
            };
            for _ in 0..due.min(MAX_CATCH_UP) {
                if self.sim.running() {
                    self.sim.step();
                } else {
                    self.sim.ease_radii();
                }
            }
        } else {
            self.debt = 0.0;
        }
        self.centre_pick(delta);
        self.follow_bodies(delta);
        let running = self.sim.running();
        if self.was_running && !running {
            self.report_near(true);
        }
        self.was_running = running;
        self.report_camera();
    }

    fn follow_bodies(&mut self, delta: f32) {
        let entrance = self
            .spec
            .enter
            .filter(|e| {
                self.laid_at
                    .is_some_and(|at| self.clock - at < 8.0 / e.rate)
            })
            .map(|e| e.rate);
        self.following = false;
        for (i, (follow, body)) in self.follow.iter_mut().zip(&self.sim.bodies).enumerate() {
            if body.pin.is_some_and(|pin| pin == follow.pos) || !self.spec.motion {
                *follow = Follow::at(body.pos);
                continue;
            }
            // Uneven rates keep the entrance from moving as one sheet.
            let rate = entrance.map_or(FOLLOW_RATE, |rate| rate * (0.85 + (i % 7) as f32 * 0.06));
            self.following |= follow.step(body.pos, rate, delta);
        }
    }

    /// Places the first layout's nodes at the start of their entrance.
    fn unfold(&mut self) {
        let reach = self
            .sim
            .bodies
            .iter()
            .map(|b| b.pos[0].hypot(b.pos[1]))
            .fold(1.0, f32::max);
        let enter = self.spec.enter.filter(|_| self.spec.motion);
        for (i, body) in self.sim.bodies.iter().enumerate() {
            let [x, y] = body.pos;
            let Some(enter) = enter else {
                self.follow[i] = Follow::at(body.pos);
                self.looks[i].enter = Tween::fixed(1.0);
                continue;
            };
            self.follow[i] = Follow {
                pos: [x * enter.scale, y * enter.scale],
                vel: [-y * enter.swirl, x * enter.swirl],
            };
            let delay = x.hypot(y) / reach * ENTER_SPREAD;
            self.looks[i].enter =
                Tween::new(0.0, 1.0, self.clock + delay, ENTER_SECONDS, Curve::OutCubic);
        }
    }

    /// Grows nodes a new model brought in, at the place the layout found for them.
    fn admit(&mut self) {
        for (i, body) in self.sim.bodies.iter().enumerate() {
            if self.looks[i].enter.to > 0.0 {
                continue;
            }
            self.follow[i] = Follow::at(body.pos);
            self.looks[i].enter = if self.spec.motion {
                let delay = (i % 8) as f32 / 8.0 * ENTER_SPREAD;
                Tween::new(0.0, 1.0, self.clock + delay, ENTER_SECONDS, Curve::OutCubic)
            } else {
                Tween::fixed(1.0)
            };
        }
    }

    fn centre_pick(&mut self, delta: f32) {
        if !self.pick_off_centre() {
            return;
        }
        if let Some(index) = self.picked() {
            let keep = (1.0 - PICK_LERP).powf(delta * 1000.0 / 16.67);
            let body = &mut self.sim.bodies[index];
            body.pos = [body.pos[0] * keep, body.pos[1] * keep];
        }
    }

    fn report_camera(&mut self) {
        let now = self.clock;
        let moving = self.zoom.active(now) || self.pan.iter().any(|t| t.active(now));
        let camera = (self.zoom_now(), self.pan_now());
        if camera == self.reported {
            self.camera_dirty = false;
            return;
        }
        let resting = !moving && self.press.is_none();
        if now - self.reported_at >= CAMERA_REPORT_SECONDS || (resting && self.camera_dirty) {
            self.reported = camera;
            self.reported_at = now;
            self.camera_dirty = false;
            self.emit("camera", None, None);
            if resting {
                self.report_near(true);
            }
        }
    }

    /// Runs warmup steps until done or `deadline`; the new layout is hidden until done.
    fn warm(&mut self, deadline: Option<Instant>) {
        if self.warmup == 0 {
            return;
        }
        while self.warmup > 0 {
            self.sim.step();
            self.warmup -= 1;
            let held = self.laid_at.is_some() && self.clock - self.warmup_since > RELAYOUT_HOLD;
            if !self.sim.running() || held {
                self.warmup = 0;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
        }
        if self.warmup == 0 {
            if self.laid_at.is_some() {
                self.admit();
                self.run_pending();
                return;
            }
            self.laid_at = Some(self.clock);
            self.unfold();
            if let Some(fade) = &self.spec.fade {
                let seconds = if self.spec.motion {
                    fade.ms / 1000.0
                } else {
                    0.0
                };
                self.fade = Tween::new(fade.from, fade.to, self.clock, seconds, fade.easing);
            }
            self.run_pending();
        }
    }

    /// Finishes layout, art and transitions at once, for offline rendering.
    pub fn settle(&mut self, assets: Option<&AssetRoots>) {
        self.load_art(assets, None);
        self.warm(None);
        for _ in 0..self.sim.physics.ticks {
            if !self.settling() {
                break;
            }
            self.sim.step();
            self.sim.ease_radii();
        }
        if let Some(index) = self.picked() {
            self.sim.bodies[index].pos = [0.0; 2];
        }
        for (follow, body) in self.follow.iter_mut().zip(&self.sim.bodies) {
            *follow = Follow::at(body.pos);
        }
        self.following = false;
        self.clock += 60.0;
    }

    fn glyph_key(&self, i: usize) -> Option<TileKey> {
        let style = &self.model.styles[self.model.style[i]];
        let glyph = self.model.glyph[i].as_ref().or(style.glyph.as_ref())?;
        (!glyph.is_empty()).then(|| {
            TileKey::Glyph(
                glyph.clone(),
                style.font_family.clone().unwrap_or_default(),
                srgb_bytes(style.glyph_color),
            )
        })
    }

    fn image_key(&self, i: usize) -> Option<TileKey> {
        let style = &self.model.styles[self.model.style[i]];
        let name = self.model.image[i].as_ref()?;
        Some(TileKey::Image(name.clone(), style.image))
    }

    fn slot(&self, key: Option<TileKey>) -> Option<u32> {
        match self.art.slots.get(&key?) {
            Some(Slot::Ready(slot)) => Some(*slot),
            _ => None,
        }
    }

    fn push_tile(&mut self, key: TileKey, tile: Option<Tile>) {
        let slot = match tile {
            Some(tile) if self.art.tiles.tiles.len() < MAX_TILES => {
                self.art.tiles.tiles.push(Arc::new(tile));
                Slot::Ready(self.art.tiles.tiles.len() as u32 - 1)
            }
            _ => Slot::Failed,
        };
        self.art.slots.insert(key, slot);
    }

    /// Makes tiles for what the model names. Unreadable art is logged once and leaves the
    /// glyph in its place; it never rejects a patch.
    fn load_art(&mut self, assets: Option<&AssetRoots>, deadline: Option<Instant>) {
        let late = || deadline.is_some_and(|d| Instant::now() >= d);
        let mut waiting = false;
        let ignore: Waker = Arc::new(|| {});
        for i in 0..self.model.ids.len() {
            if let Some(key) = self.glyph_key(i)
                && !self.art.slots.contains_key(&key)
            {
                if late() {
                    waiting = true;
                    break;
                }
                let tile = match &key {
                    TileKey::Glyph(glyph, family, color) => glyph_tile(glyph, family, *color),
                    TileKey::Image(..) => continue,
                };
                if let Err(error) = &tile {
                    eprintln!("graph glyph not drawn: {error:#}");
                }
                self.push_tile(key, tile.ok());
            }
        }
        for i in 0..self.model.ids.len() {
            let Some(key) = self.image_key(i) else {
                continue;
            };
            if self.art.slots.contains_key(&key) {
                continue;
            }
            let TileKey::Image(name, fit) = &key else {
                continue;
            };
            if late()
                || (!self.art.pending.contains_key(&key) && self.art.pending.len() >= MAX_IN_FLIGHT)
            {
                waiting = true;
                continue;
            }
            let loaded = request(
                assets,
                name,
                self.art.pending.remove(&key),
                deadline,
                &ignore,
            );
            match loaded {
                Ok(Loaded::Ready(image)) => {
                    let tile = image_tile(&image, *fit);
                    self.push_tile(key, Some(tile));
                }
                Ok(Loaded::Waiting(asset)) => {
                    waiting = true;
                    self.art.pending.insert(key, asset);
                }
                Err(error) => {
                    eprintln!("graph image not drawn: {error:#}");
                    self.art.slots.insert(key, Slot::Failed);
                }
            }
        }
        let mut full: Vec<String> = [self.selected(), self.picked()]
            .into_iter()
            .flatten()
            .filter_map(|i| self.model.hires[i].clone())
            .collect();
        full.extend(self.spec.glow.as_ref().map(|g| g.image.clone()));
        // Only what is on screen stays held, so the asset cache can drop the rest.
        self.art.full.retain(|name, _| full.contains(name));
        for name in full {
            if self.art.full.contains_key(&name) {
                continue;
            }
            match request(assets, &name, None, deadline, &ignore) {
                Ok(Loaded::Ready(image)) => {
                    self.art.full.insert(name, Some(image));
                }
                Ok(Loaded::Waiting(_)) => waiting = true,
                Err(error) => {
                    eprintln!("graph image not drawn: {error:#}");
                    self.art.full.insert(name, None);
                }
            }
        }
        self.art.nodes = (0..self.model.ids.len())
            .map(|i| [self.slot(self.image_key(i)), self.slot(self.glyph_key(i))])
            .collect();
        self.art.stale = false;
        self.art.waiting = waiting;
    }

    fn full(&self, name: Option<&String>) -> Option<ImageAsset> {
        self.art.full.get(name?).cloned().flatten()
    }

    /// The graph in physical pixels at `origin` (logical) and `scale`. `only` draws one
    /// node with its ring; `skip` leaves out nodes another layer draws.
    pub fn frame(
        &self,
        origin: [f32; 2],
        scale: f32,
        only: Option<(&str, Option<&Ring>)>,
        skip: &[String],
    ) -> GraphFrame {
        let bounds = Bounds::new(
            origin[0] * scale,
            origin[1] * scale,
            self.size[0] * scale,
            self.size[1] * scale,
        );
        let bleed = self.spec.bleed * scale;
        let mut frame = GraphFrame {
            bounds: Bounds::new(
                bounds.x - bleed,
                bounds.y - bleed,
                bounds.width + 2.0 * bleed,
                bounds.height + 2.0 * bleed,
            ),
            edges: Vec::new(),
            labels: Vec::new(),
            sprites: Vec::new(),
            tiles: self.art.tiles.clone(),
            glow: self.full(self.spec.glow.as_ref().map(|g| &g.image)),
            hires: [None, None],
        };
        if !self.laid_out() {
            return frame;
        }
        let fade = self.fade.value(self.clock).clamp(0.0, 1.0);
        let unit = self.zoom_now() * scale;
        let place = |world: [f32; 2]| {
            let local = self.screen(world);
            [bounds.x + local[0] * scale, bounds.y + local[1] * scale]
        };
        let selected = self.selected();
        match only {
            Some((id, ring)) => {
                if let Some(index) = self.lookup(id) {
                    let centre = place(self.position(index));
                    self.node_sprites(&mut frame, index, centre, unit, fade);
                    if let Some(ring) = ring {
                        let radius = self.radius(index) + ring.gap * 0.5;
                        ring_sprites(&mut frame.sprites, ring, centre, radius, unit, fade);
                    }
                }
            }
            None => {
                self.edge_sprites(&mut frame, &place, unit, fade);
                self.label_sprites(&mut frame, &place, unit, scale, fade);
                let mut order: Vec<(i32, usize)> = (0..self.model.ids.len())
                    .filter(|i| !skip.contains(&self.model.ids[*i]))
                    .map(|i| {
                        let z = if selected == Some(i) {
                            100
                        } else {
                            self.spec.classes[self.spec.class[i]].z
                        };
                        (z, i)
                    })
                    .collect();
                order.sort_unstable();
                for (_, index) in order {
                    let centre = place(self.position(index));
                    self.node_sprites(&mut frame, index, centre, unit, fade);
                }
            }
        }
        frame
    }

    fn node_sprites(
        &self,
        frame: &mut GraphFrame,
        i: usize,
        centre: [f32; 2],
        unit: f32,
        fade: f32,
    ) {
        let now = self.clock;
        let style = &self.model.styles[self.model.style[i]];
        let look = &self.looks[i];
        let selected = self.selected() == Some(i);
        let enter = look.enter.value(now);
        let hover = if selected { 0.0 } else { look.lit.value(now) };
        let radius = self.radius(i) * unit * enter * (1.0 + HOVER_GROWTH * hover);
        let fade = fade * enter;
        let opacity = look.opacity.value(now) * fade;
        if radius <= 0.0 || opacity <= 0.0 {
            return;
        }
        let glow_scale = self.spec.glow.as_ref().map_or(0.0, |g| g.scale);
        let reach = radius * glow_scale.max(3.0);
        let b = frame.bounds;
        if centre[0] + reach < b.x
            || centre[1] + reach < b.y
            || centre[0] - reach > b.x + b.width
            || centre[1] - reach > b.y + b.height
        {
            return;
        }
        let square = |half: f32| [centre[0], centre[1], half, half];
        if frame.glow.is_some() {
            let alpha = look.glow.value(now).clamp(0.0, 1.0) * opacity;
            frame.sprites.push(Sprite {
                rect: square(radius * glow_scale),
                params: [sprite::GLOW, 0.0, alpha, 0.0],
                ..Sprite::default()
            });
        }
        frame.sprites.push(Sprite {
            rect: square(radius),
            color: style.fill,
            params: [sprite::DISC, 0.0, opacity, 0.0],
            ..Sprite::default()
        });
        let image_opacity = look.image.value(now) * fade;
        let cover = style.image == Fit::Cover;
        let image_half = if cover { radius } else { radius * 0.75 };
        let [image_slot, glyph_slot] = self.art.nodes.get(i).copied().unwrap_or_default();
        if let Some(slot) = image_slot {
            let wanted = [self.selected(), self.picked()].contains(&Some(i));
            let hires = self.full(self.model.hires[i].as_ref()).filter(|_| wanted);
            let free = frame.hires.iter().position(Option::is_none);
            // The selection's growth doubles as the crossfade clock.
            let mix = match (&hires, &self.grown) {
                (Some(_), Some((index, tween))) if *index == i => {
                    ((now - tween.start) / CLASS_SECONDS).clamp(0.0, 1.0)
                }
                (Some(_), _) => 1.0,
                _ => 0.0,
            };
            frame.sprites.push(tile_sprite(
                slot,
                square(image_half),
                image_opacity * (1.0 - mix),
                cover,
            ));
            if let (Some(image), Some(free)) = (hires, free) {
                let (w, h) = (image.width() as f32, image.height() as f32);
                let side = w.max(h).max(1.0);
                let (half, uv) = if cover {
                    let crop = w.min(h);
                    let (u, v) = (crop / w.max(1.0), crop / h.max(1.0));
                    (
                        [image_half; 2],
                        [
                            (1.0 - u) / 2.0,
                            (1.0 - v) / 2.0,
                            (1.0 + u) / 2.0,
                            (1.0 + v) / 2.0,
                        ],
                    )
                } else {
                    (
                        [image_half * w / side, image_half * h / side],
                        [0.0, 0.0, 1.0, 1.0],
                    )
                };
                frame.sprites.push(Sprite {
                    rect: [centre[0], centre[1], half[0], half[1]],
                    uv,
                    params: [sprite::HIRES, 0.0, image_opacity * mix, 0.0],
                    extra: [0.0, f32::from(u8::from(cover)), free as f32, 0.0],
                    ..Sprite::default()
                });
                frame.hires[free] = Some(image);
            }
        } else if let Some(slot) = glyph_slot {
            let em = style.glyph_size * radius * 2.0;
            let half = (em / GLYPH_EM * TILE_CONTENT as f32 / 2.0).max(0.0);
            frame
                .sprites
                .push(tile_sprite(slot, square(half), opacity, false));
        }
        let border = match &self.spec.borders {
            Some(borders) if selected => Some(borders.current),
            Some(borders) => self.spec.classes[self.spec.class[i]]
                .border
                .or((hover > 0.0).then(|| {
                    let mut line = borders.hover;
                    line.color[3] *= hover;
                    line
                })),
            None => self.spec.classes[self.spec.class[i]].border,
        };
        if let Some(line) = border.filter(|line| line.width > 0.0) {
            frame.sprites.push(Sprite {
                rect: square(radius),
                color: line.color,
                params: [sprite::RING, line.width * unit, opacity, 0.0],
                ..Sprite::default()
            });
        }
    }

    fn edge_sprites(
        &self,
        frame: &mut GraphFrame,
        place: &dyn Fn([f32; 2]) -> [f32; 2],
        unit: f32,
        fade: f32,
    ) {
        if fade <= 0.0 {
            return;
        }
        let now = self.clock;
        let dimmed = self.dimmed.value(now);
        let light: Vec<[f32; 2]> = self
            .looks
            .iter()
            .map(|look| [look.lit.value(now), look.enter.value(now)])
            .collect();
        let rank = |i: usize| self.spec.classes[self.spec.class[i]].rank;
        for &[a, b] in &self.model.edges {
            let (i, j) = (a as usize, b as usize);
            let line = match self.spec.mode {
                Mode::Rank => self.spec.ranks.map(|r| r[rank(i).min(rank(j)).min(4)]),
                Mode::Focus => self.spec.focus.as_ref().map(|f| {
                    f.idle
                        .mix(f.other, dimmed)
                        .mix(f.incident, light[i][0].max(light[j][0]))
                }),
            };
            let Some(line) = line else {
                continue;
            };
            let fade = fade * light[i][1].min(light[j][1]);
            let (from, to) = (self.position(i), self.position(j));
            let mid = [(from[0] + to[0]) / 2.0, (from[1] + to[1]) / 2.0];
            let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
            // Bowed away from the middle of the world.
            let bow = if dx * mid[1] - dy * mid[0] >= 0.0 {
                0.07
            } else {
                -0.07
            };
            let control = [mid[0] - dy * bow, mid[1] + dx * bow];
            // The reveal draws each curve outward from its start.
            let (t, u) = (fade, 1.0 - fade);
            let partial = [0, 1].map(|x| from[x] + (control[x] - from[x]) * t);
            let end = [0, 1].map(|x| u * u * from[x] + 2.0 * u * t * control[x] + t * t * to[x]);
            push_edge(
                frame,
                place(from),
                place(partial),
                place(end),
                line,
                unit,
                fade,
            );
        }
        if let (Some(selected), Some(links)) = (self.selected(), self.spec.links) {
            for neighbour in self.near.into_iter().flatten() {
                if self.near_of == Some(Some(selected))
                    && self.model.adjacency[selected].contains(&(neighbour as u32))
                {
                    let from = place(self.position(selected));
                    let to = place(self.position(neighbour));
                    let mid = [(from[0] + to[0]) / 2.0, (from[1] + to[1]) / 2.0];
                    push_edge(frame, from, mid, to, links, unit, fade);
                }
            }
        }
    }

    fn label_sprites(
        &self,
        frame: &mut GraphFrame,
        place: &dyn Fn([f32; 2]) -> [f32; 2],
        unit: f32,
        scale: f32,
        fade: f32,
    ) {
        let Some(labels) = &self.spec.labels else {
            return;
        };
        let mut nodes = labels.nodes.clone();
        nodes.extend(self.hover);
        nodes.sort_unstable();
        nodes.dedup();
        for i in nodes {
            if self.selected() == Some(i) || self.model.label[i].is_empty() {
                continue;
            }
            let size = if self.hover == Some(i) {
                labels.hover_size
            } else {
                labels.size
            };
            let centre = place(self.position(i));
            let opacity = if labels.nodes.contains(&i) {
                fade
            } else {
                fade * self.looks[i].lit.value(self.clock)
            };
            frame.labels.push(LabelSprite {
                text: self.model.label[i].clone(),
                family: labels.font_family.clone(),
                centre: centre[0],
                top: centre[1] + (self.radius(i) + labels.gap) * unit,
                size: size * unit,
                width: labels.width * unit,
                color: labels.color,
                outline: labels.outline,
                spread: scale,
                opacity: opacity * self.looks[i].enter.value(self.clock),
            });
        }
    }
}

fn push_edge(
    frame: &mut GraphFrame,
    from: [f32; 2],
    control: [f32; 2],
    to: [f32; 2],
    line: Line,
    unit: f32,
    fade: f32,
) {
    let mut color = line.color;
    color[3] *= fade;
    if color[3] <= 0.0 || line.width <= 0.0 {
        return;
    }
    frame.edges.push(EdgeSprite {
        ends: [from[0], from[1], to[0], to[1]],
        control: [control[0], control[1], line.width * unit, 0.0],
        color,
    });
}

fn ring_sprites(
    sprites: &mut Vec<Sprite>,
    ring: &Ring,
    centre: [f32; 2],
    radius: f32,
    unit: f32,
    fade: f32,
) {
    sprites.push(Sprite {
        rect: [centre[0], centre[1], radius * unit, radius * unit],
        color: ring.color,
        params: [sprite::RING, ring.width * unit, fade, 0.0],
        ..Sprite::default()
    });
    for k in 0..ring.ticks {
        let major = ring.major_every > 0 && k.is_multiple_of(ring.major_every);
        let [width, length, opacity] = if major { ring.major } else { ring.minor };
        let angle = k as f32 / ring.ticks as f32 * std::f32::consts::TAU;
        // Ticks start 2 px outside the ring line and point inward.
        let distance = (radius + 2.0 - length / 2.0) * unit;
        let mut color = ring.color;
        color[3] = opacity.clamp(0.0, 1.0);
        sprites.push(Sprite {
            rect: [
                centre[0] + angle.sin() * distance,
                centre[1] - angle.cos() * distance,
                width * unit / 2.0,
                length * unit / 2.0,
            ],
            color,
            params: [sprite::BAR, 0.0, fade, 0.0],
            extra: [angle, 0.0, 0.0, 0.0],
            ..Sprite::default()
        });
    }
}

fn tile_sprite(slot: u32, rect: [f32; 4], opacity: f32, circle: bool) -> Sprite {
    let slot = slot as usize;
    let across = ATLAS_SIDE / TILE;
    let local = slot % TILES_PER_LAYER;
    let (x, y) = (
        local % across * TILE + GUTTER,
        local / across * TILE + GUTTER,
    );
    let uv = |v: usize| v as f32 / ATLAS_SIDE as f32;
    Sprite {
        rect,
        uv: [uv(x), uv(y), uv(x + TILE_CONTENT), uv(y + TILE_CONTENT)],
        params: [sprite::TILE, 0.0, opacity, (slot / TILES_PER_LAYER) as f32],
        extra: [0.0, f32::from(u8::from(circle)), 0.0, 0.0],
        ..Sprite::default()
    }
}

enum Loaded {
    Ready(ImageAsset),
    Waiting(AssetRef),
}

/// Without a deadline the decode happens here; with one it runs on the asset worker.
fn request(
    assets: Option<&AssetRoots>,
    name: &str,
    pending: Option<AssetRef>,
    deadline: Option<Instant>,
    waker: &Waker,
) -> Result<Loaded> {
    let roots = assets.ok_or_else(|| anyhow::anyhow!("no asset root is configured"))?;
    let asset = match pending {
        Some(asset) => asset,
        None => roots.resolve(name)?,
    };
    ensure!(
        asset.width() <= MAX_IMAGE_SIDE && asset.height() <= MAX_IMAGE_SIDE,
        "graph image {name:?} exceeds {MAX_IMAGE_SIDE} px"
    );
    if deadline.is_none() {
        return roots.load(&asset).map(Loaded::Ready);
    }
    Ok(match roots.request(&asset, waker)? {
        Some(image) => Loaded::Ready(image),
        None => Loaded::Waiting(asset),
    })
}

pub(crate) fn to_linear(byte: u8) -> f32 {
    let c = f32::from(byte) / 255.0;
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub(crate) fn to_srgb(linear: f32) -> u8 {
    let c = linear.clamp(0.0, 1.0);
    let c = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (c * 255.0).round() as u8
}

/// Straight sRGB RGBA to premultiplied linear.
pub(crate) fn premultiply(pixel: &[u8]) -> [f32; 4] {
    let alpha = f32::from(pixel[3]) / 255.0;
    [
        to_linear(pixel[0]) * alpha,
        to_linear(pixel[1]) * alpha,
        to_linear(pixel[2]) * alpha,
        alpha,
    ]
}

pub(crate) fn encode(pixels: &[[f32; 4]]) -> Vec<u8> {
    pixels.iter().flat_map(|pixel| srgb_bytes(*pixel)).collect()
}

/// A linear colour as the sRGB bytes a text label takes; alpha is linear in both.
pub(crate) fn srgb_bytes([r, g, b, a]: Rgba) -> [u8; 4] {
    [
        to_srgb(r),
        to_srgb(g),
        to_srgb(b),
        (a.clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

/// Lays `content` (a `TILE_CONTENT` square) into a tile, replicating its edge into the
/// gutter so mip sampling never bleeds in a neighbour, and builds the mip pyramid.
fn tile(content: &[[f32; 4]]) -> Tile {
    let clamp = |v: usize| v.saturating_sub(GUTTER).min(TILE_CONTENT - 1);
    let mut level: Vec<[f32; 4]> = (0..TILE * TILE)
        .map(|i| content[clamp(i / TILE) * TILE_CONTENT + clamp(i % TILE)])
        .collect();
    let mut side = TILE;
    let levels = std::array::from_fn(|index| {
        if index > 0 {
            let half = side / 2;
            level = (0..half * half)
                .map(|i| {
                    let (x, y) = (i % half * 2, i / half * 2);
                    let at = |dx: usize, dy: usize| level[(y + dy) * side + x + dx];
                    let (a, b, c, d) = (at(0, 0), at(1, 0), at(0, 1), at(1, 1));
                    std::array::from_fn(|k| (a[k] + b[k] + c[k] + d[k]) / 4.0)
                })
                .collect();
            side = half;
        }
        encode(&level)
    });
    Tile { levels }
}

/// Area-averages the source rectangle `crop` down (or up) to `to` pixels.
fn resample(rgba: &[u8], width: usize, crop: [usize; 4], to: [usize; 2]) -> Vec<[f32; 4]> {
    let [cx, cy, cw, ch] = crop;
    let span = |i: usize, from: usize, into: usize| {
        let start = i * from / into;
        start..((i + 1) * from).div_ceil(into).clamp(start + 1, from)
    };
    let mut out = Vec::with_capacity(to[0] * to[1]);
    for y in 0..to[1] {
        for x in 0..to[0] {
            let mut sum = [0.0f32; 4];
            let mut n = 0.0f32;
            for sy in span(y, ch, to[1]) {
                for sx in span(x, cw, to[0]) {
                    let at = ((cy + sy) * width + cx + sx) * 4;
                    let pixel = premultiply(&rgba[at..at + 4]);
                    sum = std::array::from_fn(|k| sum[k] + pixel[k]);
                    n += 1.0;
                }
            }
            out.push(sum.map(|v| v / n));
        }
    }
    out
}

fn image_tile(image: &ImageAsset, fit: Fit) -> Tile {
    let (w, h) = (image.width() as usize, image.height() as usize);
    if fit == Fit::Cover {
        let side = w.min(h);
        let crop = [(w - side) / 2, (h - side) / 2, side, side];
        return tile(&resample(image.rgba(), w, crop, [TILE_CONTENT; 2]));
    }
    let long = w.max(h);
    let size = [w, h].map(|v| (v * TILE_CONTENT / long).clamp(1, TILE_CONTENT));
    let art = resample(image.rgba(), w, [0, 0, w, h], size);
    let mut content = vec![[0.0f32; 4]; TILE_CONTENT * TILE_CONTENT];
    let (left, top) = ((TILE_CONTENT - size[0]) / 2, (TILE_CONTENT - size[1]) / 2);
    for y in 0..size[1] {
        let start = (top + y) * TILE_CONTENT + left;
        content[start..start + size[0]].copy_from_slice(&art[y * size[0]..(y + 1) * size[0]]);
    }
    tile(&content)
}

fn glyph_tile(glyph: &str, family: &str, color: [u8; 4]) -> Result<Tile> {
    let side = TILE_CONTENT as f32;
    let mut label = Label::new(glyph, [0.0, 0.0, side, side], GLYPH_EM, color).ellipsis();
    if !family.is_empty() {
        label = label.with_family(family);
    }
    let pixels = crate::text::raster_line(&label)?;
    let content: Vec<[f32; 4]> = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| premultiply(pixel))
        .collect();
    ensure!(
        content.len() == TILE_CONTENT * TILE_CONTENT,
        "glyph raster has the wrong size"
    );
    Ok(tile(&content))
}
