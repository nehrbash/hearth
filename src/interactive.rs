use crate::{
    animation::{Easing, FrameChange, Prop, Rgba, Seconds, Transition},
    graph::{self, Graph, GraphEvent},
    image_data, layout,
    path::{Command, Fill, FillRule, LineCap, LineJoin, PathData, Stroke},
    resources::{AssetRef, AssetRoots, MAX_CHANNEL_BYTES, Waker},
    scene::{
        Bounds, ImageAsset, MAX_PATH_INDICES, MAX_PATH_VERTICES, MAX_SCENE_NODES, Node, Scene,
    },
    scene_data::TextOverflow,
    shader_node::{MAX_PARAMS, ShaderFrame, ShaderSpec},
    shape_render::{
        Blob, BlobRect, BlobSpec, CurveWire, Gradient, MAX_BLOB_RECTS, MAX_CURVES, Shape,
    },
    text::{Font, Label, Overflow},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{
    Arc, LazyLock, Mutex,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Rect,
    Text,
    Group,
    Image,
    Path,
    GraphModel,
    Graph,
    GraphNode,
    Curves,
    Shader,
    Blob,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AnchorEdge {
    #[default]
    Center,
    Left,
    Right,
    Top,
    Bottom,
}

/// Pins a group's origin to a graph node's screen position.
#[derive(Clone, Debug, Deserialize, PartialEq)]
struct AnchorTo {
    graph: String,
    node: String,
    #[serde(default)]
    edge: AnchorEdge,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct GraphNodeSpec {
    graph: String,
    node: String,
    #[serde(default)]
    ring: Option<graph::Ring>,
}

#[derive(Clone, Debug)]
struct ModelRef(Arc<graph::Model>);
impl PartialEq for ModelRef {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// The kind-specific payload of a node, parsed once per patch.
#[derive(Clone, Debug, Default, PartialEq)]
enum Extra {
    #[default]
    None,
    Model(ModelRef),
    Graph(Box<graph::Spec>),
    GraphNode(Box<GraphNodeSpec>),
    Anchor(Box<AnchorTo>),
    Curves(Arc<[CurveWire]>),
    Shader(Box<ShaderSpec>),
    Blob(Box<BlobSpec>),
}

fn parse_extra(kind: &Kind, value: &Value) -> Result<Extra> {
    let field = |name: &str| {
        value
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("requires {name}"))
    };
    Ok(match kind {
        Kind::GraphModel => Extra::Model(ModelRef(graph::model(field("model")?)?)),
        Kind::Graph => Extra::Graph(Box::new(graph::Spec::parse(field("graph")?)?)),
        Kind::GraphNode => {
            let spec = GraphNodeSpec::deserialize(value)?;
            if let Some(ring) = &spec.ring {
                ring.validate()?;
            }
            Extra::GraphNode(Box::new(spec))
        }
        Kind::Curves => {
            let curves = Vec::<CurveWire>::deserialize(field("curves")?)?;
            ensure!(curves.len() <= MAX_CURVES, "more than {MAX_CURVES} curves");
            for curve in &curves {
                curve.validate()?;
            }
            Extra::Curves(curves.into())
        }
        Kind::Shader => {
            let spec = ShaderSpec::deserialize(field("shader")?)?;
            spec.validate()?;
            Extra::Shader(Box::new(spec))
        }
        Kind::Blob => {
            let spec = BlobSpec::deserialize(value)?;
            spec.validate()?;
            Extra::Blob(Box::new(spec))
        }
        Kind::Group => match value.get("anchor_to").filter(|v| !v.is_null()) {
            Some(anchor) => Extra::Anchor(Box::new(AnchorTo::deserialize(anchor)?)),
            None => Extra::None,
        },
        Kind::Rect | Kind::Text | Kind::Image | Kind::Path => Extra::None,
    })
}

/// Checks the references one node's payload makes to others.
fn check_extra(
    nodes: &[Definition],
    extras: &[Extra],
    keys: &HashMap<&str, usize>,
    index: usize,
) -> Result<()> {
    let graph = |key: &str| {
        keys.get(key)
            .filter(|at| nodes[**at].kind == Kind::Graph)
            .ok_or_else(|| anyhow::anyhow!("{key} is not a graph node"))
    };
    match &extras[index] {
        Extra::Graph(spec) => {
            let model = keys.get(spec.model.as_str()).map(|at| &extras[*at]);
            let Some(Extra::Model(model)) = model else {
                anyhow::bail!("{} is not a graph_model node", spec.model);
            };
            spec.check(&model.0)?;
        }
        Extra::GraphNode(spec) => {
            graph(&spec.graph)?;
        }
        Extra::Anchor(anchor) => {
            graph(&anchor.graph)?;
        }
        Extra::Shader(spec) => {
            if let Some(key) = &spec.camera_of {
                graph(key)?;
            }
        }
        Extra::None | Extra::Model(_) | Extra::Curves(_) | Extra::Blob(_) => {}
    }
    Ok(())
}

/// `rgba` is raw pixels from Scheme; `png` is base64 PNG from a stage image zone; `asset`
/// names a PNG in the renderer's asset root and takes its size from the file.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash)]
struct ImageDefinition {
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    rgba: Option<Vec<u8>>,
    #[serde(default)]
    png: Option<String>,
    #[serde(default)]
    asset: Option<String>,
}
enum ImageSource<'a> {
    Rgba(&'a [u8]),
    Png(&'a str),
    Asset(&'a str),
}
impl ImageDefinition {
    fn source(&self) -> Result<ImageSource<'_>> {
        match (&self.rgba, &self.png, &self.asset) {
            (Some(rgba), None, None) => Ok(ImageSource::Rgba(rgba)),
            (None, Some(png), None) => Ok(ImageSource::Png(png)),
            (None, None, Some(asset)) => Ok(ImageSource::Asset(asset)),
            _ => anyhow::bail!("image needs exactly one of rgba, png or asset"),
        }
    }
    /// Checks dimensions and encoded size without decoding; returns decoded RGBA bytes.
    /// Asset images are sized by [`AssetRoots::resolve`] instead.
    fn validate(&self) -> Result<usize> {
        let side = match self.source()? {
            ImageSource::Asset(_) => anyhow::bail!("asset images are validated by their root"),
            ImageSource::Rgba(_) => 256,
            ImageSource::Png(png) => {
                ensure!(
                    png.len() <= image_data::MAX_PNG_BASE64,
                    "PNG base64 is {} characters; limit is {}",
                    png.len(),
                    image_data::MAX_PNG_BASE64
                );
                image_data::MAX_PNG_SIDE
            }
        };
        ensure!(
            (1..=side).contains(&self.width) && (1..=side).contains(&self.height),
            "Image dimensions must be 1..{side}"
        );
        let bytes = self.width as usize * self.height as usize * 4;
        if let ImageSource::Rgba(rgba) = self.source()? {
            ensure!(
                rgba.len() == bytes,
                "Image RGBA byte length does not match dimensions"
            );
        }
        Ok(bytes)
    }
    /// Decodes inline pixels; asset images load through their root instead.
    fn decode(&self) -> Result<ImageAsset> {
        match self.source()? {
            ImageSource::Rgba(rgba) => {
                ImageAsset::from_rgba(self.width, self.height, rgba.to_vec())
            }
            ImageSource::Png(png) => decoded_png(png, self.width, self.height),
            ImageSource::Asset(_) => anyhow::bail!("asset images load through their root"),
        }
    }
}

/// Decoded PNGs keyed by a fast content hash. Every patch revalidates the whole channel with
/// fresh copies of each payload, and `image_data`'s own cache would SipHash all of it again.
#[derive(Default)]
struct DecodedPngs {
    entries: HashMap<u64, DecodedPng>,
    bytes: usize,
    rgba: usize,
    tick: u64,
}
struct DecodedPng {
    png: Box<str>,
    size: (u32, u32),
    asset: ImageAsset,
    used: u64,
}
impl DecodedPngs {
    const MAX_BYTES: usize = 2 * 1024 * 1024;
    /// Entries share pixels with `image_data`'s cache, so without this bound they would keep
    /// alive pixels its RGBA limit already evicted.
    const MAX_RGBA: usize = 2 * image_data::MAX_PNG_SCENE_RGBA;
    const MAX_ENTRIES: usize = 256;
    fn rgba_of(asset: &ImageAsset) -> usize {
        asset.width() as usize * asset.height() as usize * 4
    }
    fn insert(&mut self, hash: u64, png: &str, size: (u32, u32), asset: &ImageAsset) {
        self.tick += 1;
        let entry = DecodedPng {
            png: png.into(),
            size,
            asset: asset.clone(),
            used: self.tick,
        };
        self.bytes += png.len();
        self.rgba += Self::rgba_of(asset);
        if let Some(old) = self.entries.insert(hash, entry) {
            self.bytes -= old.png.len();
            self.rgba -= Self::rgba_of(&old.asset);
        }
        while self.bytes > Self::MAX_BYTES
            || self.rgba > Self::MAX_RGBA
            || self.entries.len() > Self::MAX_ENTRIES
        {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(key, _)| **key != hash)
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes -= old.png.len();
                self.rgba -= Self::rgba_of(&old.asset);
            }
        }
    }
}
static DECODED_PNGS: LazyLock<Mutex<DecodedPngs>> = LazyLock::new(Mutex::default);

/// FxHash over 8-byte words; collisions are caught by comparing the payload.
fn content_hash(text: &str) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mix = |hash: u64, word: u64| (hash.rotate_left(5) ^ word).wrapping_mul(K);
    let (words, rest) = text.as_bytes().as_chunks::<8>();
    let hash = words
        .iter()
        .fold(0, |hash, word| mix(hash, u64::from_le_bytes(*word)));
    let tail = rest
        .iter()
        .fold(0u64, |tail, byte| tail << 8 | u64::from(*byte));
    mix(mix(hash, tail), text.len() as u64)
}

fn decoded_png(png: &str, width: u32, height: u32) -> Result<ImageAsset> {
    let hash = content_hash(png);
    if let Ok(mut memo) = DECODED_PNGS.lock() {
        memo.tick += 1;
        let tick = memo.tick;
        if let Some(hit) = memo
            .entries
            .get_mut(&hash)
            .filter(|hit| hit.size == (width, height) && *hit.png == *png)
        {
            hit.used = tick;
            return Ok(hit.asset.clone());
        }
    }
    let asset = image_data::decode_cached(png, width, height)?;
    if let Ok(mut memo) = DECODED_PNGS.lock() {
        memo.insert(hash, png, (width, height), &asset);
    }
    Ok(asset)
}
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
struct Style {
    color: Option<[f32; 4]>,
    offset: Option<[f32; 2]>,
    border: Option<graph::Line>,
}
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
struct Durations {
    color: Option<u32>,
    offset: Option<u32>,
    easing: Option<graph::Curve>,
}
fn white() -> [f32; 4] {
    [1.0; 4]
}
fn font_size() -> f32 {
    16.0
}
fn duration() -> u32 {
    150
}
const MAX_PATH_COMMANDS: usize = 64;
const MAX_SCENE_PATH_COMMANDS: usize = 4096;
const MAX_PATH_COORDINATE: f64 = 1_000_000.0;
/// Buffer scales `set_scale` can select; mesh size is not monotonic in scale, so each is checked.
const SCALES: std::ops::RangeInclusive<u32> = 1..=8;
/// Scene nodes one path expands to: Group, Clip and Path.
const PATH_SCENE_NODES: usize = 3;
const STATS_CACHE_ENTRIES: usize = 2048;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPath {
    commands: Vec<Vec<Value>>,
    #[serde(default)]
    fill: bool,
    #[serde(default)]
    stroke: Option<RawStroke>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStroke {
    #[serde(default = "stroke_width")]
    width: f32,
}
fn stroke_width() -> f32 {
    1.0
}

/// A validated path: commands relative to the node's bounds origin, painted in the node colour.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(try_from = "RawPath")]
struct PathShape {
    commands: Vec<Command>,
    fill: bool,
    stroke: Option<f32>,
}
impl TryFrom<RawPath> for PathShape {
    type Error = String;
    fn try_from(raw: RawPath) -> std::result::Result<Self, String> {
        let count = raw.commands.len();
        if !(1..=MAX_PATH_COMMANDS).contains(&count) {
            return Err(format!(
                "needs 1..={MAX_PATH_COMMANDS} commands, has {count}"
            ));
        }
        let stroke = raw.stroke.map(|s| s.width);
        if let Some(width) = stroke
            && !(width.is_finite() && (0.5..=16.0).contains(&width))
        {
            return Err("stroke width must be 0.5..16".into());
        }
        if !raw.fill && stroke.is_none() {
            return Err("needs fill or stroke".into());
        }
        let mut commands = Vec::with_capacity(count);
        let (mut open, mut drawn) = (false, false);
        for (index, entry) in raw.commands.iter().enumerate() {
            let tag = entry
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| format!("command {index} must start with a string tag"))?;
            let arity = match tag {
                "M" | "L" => 2,
                "Q" => 4,
                "C" => 6,
                "Z" => 0,
                other => return Err(format!("command {index} has unknown tag {other:?}")),
            };
            if entry.len() != arity + 1 {
                return Err(format!(
                    "command {index} ({tag}) needs {arity} numbers, has {}",
                    entry.len() - 1
                ));
            }
            let mut n = [[0.0f32; 2]; 3];
            for (i, value) in entry[1..].iter().enumerate() {
                let v = value
                    .as_f64()
                    .filter(|v| v.is_finite() && v.abs() <= MAX_PATH_COORDINATE)
                    .ok_or_else(|| {
                        format!("command {index} ({tag}) coordinates must be finite numbers within +/-1e6")
                    })?;
                n[i / 2][i % 2] = v as f32;
            }
            match tag {
                "M" => {
                    ensure_string(!open || drawn, index, "M follows an empty subpath")?;
                    (open, drawn) = (true, false);
                    commands.push(Command::Move(n[0]));
                }
                "Z" => {
                    ensure_string(open && drawn, index, "Z needs a drawn subpath")?;
                    (open, drawn) = (false, false);
                    commands.push(Command::Close);
                }
                _ => {
                    ensure_string(
                        open,
                        index,
                        if index == 0 {
                            "path must begin with M"
                        } else {
                            "segment needs an open subpath; start it with M"
                        },
                    )?;
                    drawn = true;
                    commands.push(match tag {
                        "L" => Command::Line(n[0]),
                        "Q" => Command::Quad(n[0], n[1]),
                        _ => Command::Cubic(n[0], n[1], n[2]),
                    });
                }
            }
        }
        ensure_string(
            !open || drawn,
            count - 1,
            "path ends with a move that draws nothing",
        )?;
        Ok(Self {
            commands,
            fill: raw.fill,
            stroke,
        })
    }
}
fn ensure_string(ok: bool, index: usize, message: &str) -> std::result::Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(format!("command {index}: {message}"))
    }
}
impl PathShape {
    fn build(&self, scale: f32, color: [f32; 4]) -> Result<PathData> {
        #[cfg(test)]
        BUILDS.with(|builds| builds.set(builds.get() + 1));
        let scaled: Vec<Command> = self
            .commands
            .iter()
            .map(|command| {
                let s = |p: [f32; 2]| [p[0] * scale, p[1] * scale];
                match *command {
                    Command::Move(a) => Command::Move(s(a)),
                    Command::Line(a) => Command::Line(s(a)),
                    Command::Quad(a, b) => Command::Quad(s(a), s(b)),
                    Command::Cubic(a, b, c) => Command::Cubic(s(a), s(b), s(c)),
                    Command::Close => Command::Close,
                }
            })
            .collect();
        PathData::new(
            &scaled,
            self.fill.then_some(Fill {
                color,
                rule: FillRule::NonZero,
            }),
            self.stroke.map(|width| Stroke {
                color,
                width: width * scale,
                cap: LineCap::Round,
                join: LineJoin::Round,
            }),
        )
    }
}

impl PathShape {
    fn key(&self) -> Vec<u32> {
        let mut key = vec![
            u32::from(self.fill),
            u32::from(self.stroke.is_some()),
            self.stroke.map_or(0, f32::to_bits),
        ];
        for command in &self.commands {
            let (tag, points): (u32, Vec<[f32; 2]>) = match *command {
                Command::Move(a) => (1, vec![a]),
                Command::Line(a) => (2, vec![a]),
                Command::Quad(a, b) => (3, vec![a, b]),
                Command::Cubic(a, b, c) => (4, vec![a, b, c]),
                Command::Close => (5, Vec::new()),
            };
            key.push(tag);
            key.extend(points.iter().flatten().map(|v| v.to_bits()));
        }
        key
    }
}

/// Largest vertex and index counts of a shape over every supported scale.
type MeshStats = (usize, usize);

/// Validation counts by exact shape. Channel validation and apply both parse the
/// full scene with no shared state, so this keeps unchanged paths from being
/// tessellated at every scale twice per patch. Counts only; LRU-bounded.
type StatsTable = HashMap<Vec<u32>, (MeshStats, u64)>;
static PATH_STATS: LazyLock<Mutex<StatsTable>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static STATS_TICK: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    static BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn mesh_stats(shape: &PathShape) -> Result<MeshStats> {
    let key = shape.key();
    let tick = STATS_TICK.fetch_add(1, Ordering::Relaxed);
    {
        let mut table = PATH_STATS
            .lock()
            .map_err(|_| anyhow::anyhow!("Path stats poisoned"))?;
        if let Some((stats, used)) = table.get_mut(&key) {
            *used = tick;
            return Ok(*stats);
        }
    }
    let mut stats = (0, 0);
    for scale in SCALES {
        let path = shape
            .build(scale as f32, [1.0; 4])
            .map_err(|error| anyhow::anyhow!("at scale {scale}: {error:#}"))?;
        stats = (
            stats.0.max(path.vertices().len()),
            stats.1.max(path.indices().len()),
        );
    }
    let mut table = PATH_STATS
        .lock()
        .map_err(|_| anyhow::anyhow!("Path stats poisoned"))?;
    if table.len() >= STATS_CACHE_ENTRIES
        && let Some(oldest) = table
            .iter()
            .min_by_key(|(_, (_, used))| *used)
            .map(|(k, _)| k.clone())
    {
        table.remove(&oldest);
    }
    table.insert(key, (stats, tick));
    Ok(stats)
}

#[cfg(test)]
fn stats_entries() -> usize {
    PATH_STATS.lock().map(|t| t.len()).unwrap_or_default()
}

/// Tessellation kept with its node; reused until the shape or scale changes.
type CachedPath = (PathShape, f32, [f32; 4], PathData);
#[derive(Clone, Default)]
struct PathCache(Arc<Mutex<Option<CachedPath>>>);
impl PathCache {
    fn get(&self, shape: &PathShape, scale: f32, color: [f32; 4]) -> Result<PathData> {
        let mut slot = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("Path cache poisoned"))?;
        if let Some((cached, s, c, path)) = slot.as_ref()
            && cached == shape
            && *s == scale
        {
            if *c == color {
                return Ok(path.clone());
            }
            return path.with_colors(color, color);
        }
        let path = shape.build(scale, color)?;
        *slot = Some((shape.clone(), scale, color, path.clone()));
        Ok(path)
    }
}

/// The wire form of `input`: the legacy boolean, or one of the mode names.
#[derive(Deserialize)]
#[serde(untagged)]
enum InputWire {
    Flag(bool),
    Name(InputName),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum InputName {
    Auto,
    Block,
    Wheel,
    None,
}

impl From<InputWire> for InputMode {
    fn from(wire: InputWire) -> Self {
        match wire {
            InputWire::Flag(true) => Self::Activate,
            InputWire::Flag(false) | InputWire::Name(InputName::Auto) => Self::Auto,
            InputWire::Name(InputName::Block) => Self::Block,
            InputWire::Name(InputName::Wheel) => Self::Wheel,
            InputWire::Name(InputName::None) => Self::None,
        }
    }
}

/// How a node takes pointer input. `true` is `Activate`; `false` and `"auto"` are `Auto`.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(from = "InputWire")]
enum InputMode {
    /// Not hit-tested; a scrolling group still takes the wheel.
    #[default]
    Auto,
    /// Hit-tested: hover, press, focus and activation.
    Activate,
    /// Takes pointer events away from what is beneath without reporting them.
    Block,
    /// Reports only the wheel: no hover, press or focus.
    Wheel,
    /// Passes everything through, even a scrolling group's wheel.
    None,
}

impl InputMode {
    fn activates(self) -> bool {
        self == Self::Activate
    }
    fn takes_wheel(self) -> bool {
        matches!(self, Self::Activate | Self::Wheel)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputRole {
    #[default]
    Generic,
    Button,
}

/// Where a [`ScrollHint`] moves a scroll container.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(tag = "to", rename_all = "snake_case")]
enum ScrollTarget {
    Top,
    Bottom,
    PageUp,
    PageDown,
    Offset { pixels: f32 },
}

/// A producer's request to move a scroll container. Rust applies it once, when the hint
/// differs from the one the node carried before; bump `id` to repeat the same target.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
struct ScrollHint {
    #[serde(flatten)]
    target: ScrollTarget,
    #[serde(default)]
    id: u64,
}

impl ScrollHint {
    /// The offset this hint asks for, unclamped.
    fn resolve(self, current: f32, viewport: f32) -> f32 {
        let page = (viewport - SCROLL_STEP).max(SCROLL_STEP);
        match self.target {
            ScrollTarget::Top => 0.0,
            ScrollTarget::Bottom => f32::INFINITY,
            ScrollTarget::PageUp => current - page,
            ScrollTarget::PageDown => current + page,
            ScrollTarget::Offset { pixels } => pixels,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct Definition {
    key: String,
    kind: Kind,
    #[serde(default)]
    image: Option<ImageDefinition>,
    /// Image-pixel rectangle `[x, y, w, h]` drawn instead of the whole image.
    #[serde(default)]
    source: Option<[f32; 4]>,
    #[serde(default)]
    path: Option<PathShape>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    order: i32,
    #[serde(default)]
    bounds: [f32; 4],
    #[serde(default = "white")]
    color: [f32; 4],
    #[serde(default)]
    offset: [f32; 2],
    #[serde(default)]
    text: String,
    #[serde(default = "font_size")]
    font_size: f32,
    #[serde(default)]
    font_family: Option<String>,
    #[serde(default)]
    font_weight: Option<u16>,
    #[serde(default)]
    letter_spacing: f32,
    #[serde(default)]
    overflow: TextOverflow,
    #[serde(default)]
    layout: Option<layout::Style>,
    /// Flow order of this group's children; must list exactly its flow children.
    #[serde(default)]
    children: Option<Vec<String>>,
    #[serde(default)]
    scroll: Option<ScrollHint>,
    #[serde(default)]
    input: InputMode,
    #[serde(default)]
    input_role: InputRole,
    #[serde(default)]
    autofocus: bool,
    #[serde(default)]
    clipboard_text: Option<String>,
    /// Keys delivered to this node while focused instead of acting on the surface.
    #[serde(default)]
    capture_keys: Vec<String>,
    /// Rect corner radius.
    #[serde(default)]
    radius: f32,
    #[serde(default)]
    border: Option<graph::Line>,
    #[serde(default)]
    gradient: Option<Gradient>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    states: BTreeMap<String, Style>,
    #[serde(default = "duration")]
    transition_ms: u32,
    #[serde(default)]
    transitions: Durations,
}
fn bounded(values: &[f32]) -> bool {
    values
        .iter()
        .all(|v| v.is_finite() && v.abs() <= 1_000_000.0)
}
impl Definition {
    fn font(&self) -> Font<'_> {
        let default = Font::default();
        Font {
            family: self.font_family.as_deref().unwrap_or(default.family),
            weight: self.font_weight.unwrap_or(default.weight),
            letter_spacing: self.letter_spacing,
        }
    }
}
fn valid_color(color: &[f32; 4]) -> bool {
    color
        .iter()
        .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
}
fn parse(values: &[Value], roots: Option<&AssetRoots>) -> Result<Parsed> {
    ensure!(values.len() <= 4096, "Interactive scene exceeds 4096 nodes");
    let nodes: Vec<Definition> = values
        .iter()
        .map(|value| {
            let path_key = (value.get("kind").and_then(Value::as_str) == Some("path")).then(|| {
                value
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_owned()
            });
            Definition::deserialize(value).map_err(|error| match path_key {
                Some(key) => anyhow::anyhow!("path node {key}: {error}"),
                None => anyhow::Error::from(error),
            })
        })
        .collect::<Result<_>>()?;
    let mut keys = HashMap::new();
    ensure!(
        nodes.iter().filter(|node| node.autofocus).count() <= 1,
        "Only one node may request initial focus"
    );
    let (mut path_commands, mut path_vertices, mut path_indices) = (0usize, 0usize, 0usize);
    let (mut rgba_bytes, mut png_bytes, mut asset_bytes) = (0usize, 0usize, 0usize);
    let mut unique_images = HashSet::new();
    let mut assets: HashMap<String, AssetRef> = HashMap::new();
    let mut rendered = 0usize;
    let mut extras = Vec::with_capacity(nodes.len());
    for (index, node) in nodes.iter().enumerate() {
        let extra = parse_extra(&node.kind, &values[index])
            .map_err(|error| anyhow::anyhow!("node {}: {error:#}", node.key))?;
        if let Extra::Shader(spec) = &extra {
            for name in &spec.images {
                if assets.contains_key(name) {
                    continue;
                }
                let asset = roots
                    .ok_or_else(|| anyhow::anyhow!("no asset root is configured"))
                    .and_then(|roots| roots.resolve(name))
                    .map_err(|error| anyhow::anyhow!("shader node {}: {error:#}", node.key))?;
                asset_bytes += asset.rgba_bytes();
                assets.insert(name.clone(), asset);
            }
        }
        extras.push(extra);
        ensure!(
            matches!(node.kind, Kind::Rect)
                || (node.radius == 0.0 && node.border.is_none() && node.gradient.is_none()),
            "node {}: radius, border and gradient need a rect",
            node.key
        );
        ensure!(
            node.radius.is_finite() && (0.0..=8192.0).contains(&node.radius),
            "node {}: invalid radius",
            node.key
        );
        if let Some(border) = &node.border {
            border.validate()?;
        }
        if let Some(gradient) = &node.gradient {
            gradient.validate()?;
        }
        ensure!(
            node.capture_keys.is_empty()
                || (node.input.activates()
                    && node.capture_keys.len() <= 2
                    && node
                        .capture_keys
                        .iter()
                        .all(|key| matches!(key.as_str(), "Tab" | "Escape"))),
            "node {}: capture_keys takes Tab and Escape on an input node",
            node.key
        );
        ensure!(
            !matches!(node.kind, Kind::Graph | Kind::Shader | Kind::Blob)
                || node.layout.is_some()
                || (node.bounds[2] > 0.0 && node.bounds[3] > 0.0),
            "node {}: bounds must be positive",
            node.key
        );
        ensure!(
            !node.autofocus || node.input.activates(),
            "Autofocus requires an input node"
        );
        ensure!(
            node.clipboard_text
                .as_ref()
                .is_none_or(|text| node.input.activates()
                    && text.len() <= crate::clipboard::MAX_PASTE_BYTES),
            "Clipboard text requires an input node and must fit the clipboard limit"
        );
        // Interactive groups are flattened by scene(); a path emits Group, Clip and Path.
        rendered += match node.kind {
            Kind::Group | Kind::GraphModel => 0,
            Kind::Path => PATH_SCENE_NODES,
            _ => 1,
        };
        if rendered > MAX_SCENE_NODES {
            let message = format!(
                "scene exceeds {MAX_SCENE_NODES} rendered nodes (a path counts {PATH_SCENE_NODES})"
            );
            anyhow::bail!(
                "{}",
                if node.kind == Kind::Path {
                    format!("path node {}: {message}", node.key)
                } else {
                    message
                }
            );
        }
        if node.kind == Kind::Image {
            let keyed =
                |error: anyhow::Error| anyhow::anyhow!("image node {}: {error:#}", node.key);
            let image = node
                .image
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("image node {} requires image data", node.key))?;
            let bytes = if let ImageSource::Asset(name) = image.source().map_err(keyed)? {
                ensure!(
                    image.width == 0 && image.height == 0,
                    "image node {}: an asset image takes its size from the file",
                    node.key
                );
                let roots = roots.ok_or_else(|| {
                    anyhow::anyhow!("image node {}: no asset root is configured", node.key)
                })?;
                if !assets.contains_key(name) {
                    assets.insert(
                        name.to_owned(),
                        roots.resolve(name).map_err(|error| {
                            anyhow::anyhow!("image node {}: {error:#}", node.key)
                        })?,
                    );
                }
                assets[name].rgba_bytes()
            } else {
                image.validate().map_err(keyed)?
            };
            if let Some(source) = node.source {
                let size = image_size(image, &assets).unwrap_or_default();
                ensure!(
                    valid_source(source, size),
                    "image node {}: source rectangle must lie within the {}x{} image",
                    node.key,
                    size.0,
                    size.1
                );
            }
            ensure!(
                node.layout.is_some() || (node.bounds[2] > 0.0 && node.bounds[3] > 0.0),
                "image node {}: display bounds must be positive",
                node.key
            );
            let first = unique_images.insert(image);
            ensure!(
                unique_images.len() <= 128,
                "Interactive scene exceeds 128 unique images"
            );
            // Raw RGBA and PNG zones have separate budgets: the PNG one matches the host's.
            if image.asset.is_some() {
                if first {
                    asset_bytes += bytes;
                    ensure!(
                        asset_bytes + png_bytes + rgba_bytes <= MAX_CHANNEL_BYTES,
                        "image node {}: images exceed the {MAX_CHANNEL_BYTES} byte decoded channel budget",
                        node.key
                    );
                }
            } else if image.png.is_none() {
                rgba_bytes += bytes;
                ensure!(
                    rgba_bytes <= 1024 * 1024,
                    "Interactive images exceed 1 MiB decoded budget"
                );
            } else if first {
                png_bytes += bytes;
                ensure!(
                    png_bytes <= image_data::MAX_PNG_SCENE_RGBA,
                    "image node {}: PNG images exceed the {} byte decoded scene budget",
                    node.key,
                    image_data::MAX_PNG_SCENE_RGBA
                );
            }
        } else {
            ensure!(
                values[index].get("image").is_none(),
                "Image field requires image kind"
            );
            ensure!(node.source.is_none(), "Source field requires image kind");
        }
        if node.kind == Kind::Path {
            let keyed = |message: String| anyhow::anyhow!("path node {}: {message}", node.key);
            let shape = node
                .path
                .as_ref()
                .ok_or_else(|| keyed("requires path data".into()))?;
            ensure!(
                node.input == InputMode::Auto || node.input == InputMode::None,
                "{}",
                keyed("cannot take input".into())
            );
            ensure!(
                node.bounds[2] > 0.0 && node.bounds[3] > 0.0,
                "{}",
                keyed("bounds must have positive size".into())
            );
            path_commands += shape.commands.len();
            ensure!(
                path_commands <= MAX_SCENE_PATH_COMMANDS,
                "{}",
                keyed(format!(
                    "scene exceeds {MAX_SCENE_PATH_COMMANDS} path commands"
                ))
            );
            ensure!(
                valid_color(&node.color),
                "{}",
                keyed("invalid color".into())
            );
            let (vertices, indices) =
                mesh_stats(shape).map_err(|error| keyed(format!("{error:#}")))?;
            path_vertices += vertices;
            path_indices += indices;
            ensure!(
                path_vertices <= MAX_PATH_VERTICES && path_indices <= MAX_PATH_INDICES,
                "{}",
                keyed(format!(
                    "scene exceeds the path mesh budget ({path_vertices} vertices, {path_indices} indices at their worst supported scale; limits {MAX_PATH_VERTICES} and {MAX_PATH_INDICES})"
                ))
            );
        } else {
            ensure!(
                values[index].get("path").is_none(),
                "Path field requires path kind"
            );
        }
        ensure!(
            !node.key.is_empty() && node.key.len() <= 128,
            "Invalid node key"
        );
        ensure!(
            node.parent
                .as_ref()
                .is_none_or(|parent| !parent.is_empty() && parent.len() <= 128),
            "Invalid parent key"
        );
        ensure!(
            keys.insert(node.key.as_str(), index).is_none(),
            "Duplicate node key"
        );
        ensure!(
            bounded(&node.bounds)
                && node.bounds[2] >= 0.0
                && node.bounds[3] >= 0.0
                && bounded(&node.offset),
            "Invalid node geometry"
        );
        ensure!(valid_color(&node.color), "Invalid node color");
        if let Some(style) = &node.layout {
            style
                .validate()
                .map_err(|error| anyhow::anyhow!("node {}: {error:#}", node.key))?;
        }
        if let Some(hint) = &node.scroll {
            ensure!(
                scrolls(node),
                "node {}: scroll hint needs a scrolling layout group",
                node.key
            );
            ensure!(
                !matches!(hint.target, ScrollTarget::Offset { pixels } if !bounded(&[pixels])),
                "node {}: scroll offset must be finite",
                node.key
            );
        }
        ensure!(
            node.text.len() <= 4096
                && node.font_size.is_finite()
                && node.font_size > 0.0
                && node.font_size <= 512.0,
            "Invalid text or font size"
        );
        ensure!(
            node.font_family
                .as_ref()
                .is_none_or(|family| !family.is_empty() && family.len() <= 256)
                && node
                    .font_weight
                    .is_none_or(|weight| (1..=1000).contains(&weight)),
            "node {}: font family must be 1..256 bytes and weight 1..1000",
            node.key
        );
        ensure!(
            crate::text::valid_letter_spacing(node.letter_spacing),
            "node {}: letter spacing must be -100..100",
            node.key
        );
        ensure!(
            node.state.len() <= 128 && node.states.len() <= 32,
            "Too many or oversized node states"
        );
        ensure!(
            [
                node.transition_ms,
                node.transitions.color.unwrap_or(0),
                node.transitions.offset.unwrap_or(0)
            ]
            .iter()
            .all(|ms| *ms <= 10000),
            "Transition exceeds 10000 ms"
        );
        for (name, style) in &node.states {
            ensure!(!name.is_empty() && name.len() <= 128, "Invalid state name");
            ensure!(
                style.color.as_ref().is_none_or(valid_color)
                    && style.offset.as_ref().is_none_or(|offset| bounded(offset)),
                "Invalid state style"
            );
            if let Some(border) = &style.border {
                ensure!(
                    matches!(node.kind, Kind::Rect),
                    "node {}: a state border needs a rect",
                    node.key
                );
                border.validate()?;
            }
        }
    }
    ensure!(
        asset_bytes + png_bytes + rgba_bytes <= MAX_CHANNEL_BYTES,
        "images exceed the {MAX_CHANNEL_BYTES} byte decoded channel budget"
    );
    // Budgets are settled before any decode; decoding here makes a channel ack mean "decoded".
    for node in &nodes {
        if let Some(image) = node.image.as_ref().filter(|i| i.png.is_some()) {
            image
                .decode()
                .map_err(|error| anyhow::anyhow!("image node {}: {error:#}", node.key))?;
        }
    }
    for node in &nodes {
        let mut cursor = node;
        let mut depth = 0;
        while let Some(parent) = &cursor.parent {
            depth += 1;
            ensure!(depth <= 64, "Cyclic hierarchy or depth exceeds 64");
            let index = keys
                .get(parent.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing parent {parent}"))?;
            cursor = &nodes[*index];
            ensure!(cursor.kind == Kind::Group, "Node parent must be a group");
            ensure!(cursor.key != node.key, "Cyclic hierarchy");
        }
    }
    validate_children(&nodes, &keys)?;
    for index in 0..nodes.len() {
        check_extra(&nodes, &extras, &keys, index)
            .map_err(|error| anyhow::anyhow!("node {}: {error:#}", nodes[index].key))?;
    }
    Ok(Parsed {
        definitions: nodes,
        extras,
        assets,
    })
}

/// A parsed scene and the asset files its image nodes name, opened and header-checked.
struct Parsed {
    definitions: Vec<Definition>,
    extras: Vec<Extra>,
    assets: HashMap<String, AssetRef>,
}

/// Whether a validated scene can be applied yet.
pub enum Validated {
    /// Every referenced asset is decoded; the handles keep them cached while the channel
    /// state that references them lives.
    Ready(Vec<ImageAsset>),
    /// Valid, but an asset is still decoding. The waker fires when it finishes.
    Held,
}

/// The image's pixel size: the node's declared size, or the header size of its asset.
fn image_size(image: &ImageDefinition, assets: &HashMap<String, AssetRef>) -> Option<(u32, u32)> {
    match &image.asset {
        Some(name) => assets
            .get(name)
            .map(|asset| (asset.width(), asset.height())),
        None => Some((image.width, image.height)),
    }
}

fn valid_source(source: [f32; 4], (width, height): (u32, u32)) -> bool {
    let [x, y, w, h] = source;
    bounded(&source)
        && x >= 0.0
        && y >= 0.0
        && w > 0.0
        && h > 0.0
        && x + w <= width as f32
        && y + h <= height as f32
}

/// Absolute and unstyled children sit outside the flow, so panels can add backgrounds and
/// frames without resending their parent.
fn flows(node: &Definition) -> bool {
    node.layout
        .as_ref()
        .is_some_and(|style| style.position == layout::Placement::Flow)
}

fn flow_children<D: Borrow<Definition>>(nodes: &[D]) -> HashMap<&str, Vec<usize>> {
    let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        let node = node.borrow();
        if let Some(parent) = node.parent.as_deref().filter(|_| flows(node)) {
            children.entry(parent).or_default().push(index);
        }
    }
    children
}

/// A `children` list must name each flow child of its group exactly once, so flow order
/// never depends on the order patches arrived in.
fn validate_children(nodes: &[Definition], keys: &HashMap<&str, usize>) -> Result<()> {
    if nodes.iter().all(|node| node.children.is_none()) {
        return Ok(());
    }
    let actual = flow_children(nodes);
    for node in nodes {
        let Some(listed) = &node.children else {
            continue;
        };
        ensure!(
            node.kind == Kind::Group && node.layout.is_some(),
            "node {}: children needs a laid-out group",
            node.key
        );
        let expected = actual.get(node.key.as_str()).map_or(0, Vec::len);
        let mut seen = HashSet::with_capacity(listed.len());
        for key in listed {
            let child = keys.get(key.as_str()).map(|index| &nodes[*index]);
            ensure!(
                child.is_some_and(
                    |child| flows(child) && child.parent.as_deref() == Some(node.key.as_str())
                ),
                "node {}: children lists {key}, which is not one of its flow children",
                node.key
            );
            ensure!(
                seen.insert(key.as_str()),
                "node {}: children lists {key} twice",
                node.key
            );
        }
        ensure!(
            listed.len() == expected,
            "node {}: children lists {} of its {expected} flow children",
            node.key,
            listed.len()
        );
    }
    Ok(())
}

/// Node indices in layout flow order: each group's flow children take the array slots
/// they already occupy, reordered to match its `children` list.
fn flow_order<D: Borrow<Definition>>(nodes: &[D]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..nodes.len()).collect();
    if nodes.iter().all(|node| node.borrow().children.is_none()) {
        return order;
    }
    let index_of: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.borrow().key.as_str(), index))
        .collect();
    let slots = flow_children(nodes);
    for node in nodes {
        let node = node.borrow();
        let (Some(listed), Some(slots)) = (&node.children, slots.get(node.key.as_str())) else {
            continue;
        };
        for (slot, key) in slots.iter().zip(listed) {
            if let Some(index) = index_of.get(key.as_str()) {
                order[*slot] = *index;
            }
        }
    }
    order
}
/// Validates a scene that cannot reference asset roots.
pub fn validate_nodes(nodes: &[Value]) -> Result<()> {
    parse(nodes, None).map(|_| ())
}

/// Validates a scene against `roots` and starts decoding its assets. Nothing here waits for
/// a decode: a scene whose assets are not ready is [`Validated::Held`] until `waker` fires.
pub fn validate_nodes_with(
    nodes: &[Value],
    roots: Option<&AssetRoots>,
    waker: &Waker,
) -> Result<Validated> {
    let parsed = parse(nodes, roots)?;
    let Some(roots) = roots else {
        return Ok(Validated::Ready(Vec::new()));
    };
    let mut ready = Vec::with_capacity(parsed.assets.len());
    let mut pending = false;
    for asset in parsed.assets.values() {
        match roots.request(asset, waker)? {
            Some(image) => ready.push(image),
            None => pending = true,
        }
    }
    Ok(if pending {
        Validated::Held
    } else {
        Validated::Ready(ready)
    })
}

#[derive(Clone)]
struct Retained {
    definition: Definition,
    image: Option<ImageAsset>,
    extra: Extra,
    /// A shader node's textures.
    textures: Vec<ImageAsset>,
    mesh: PathCache,
    color: Prop<Rgba>,
    x: Prop<f64>,
    y: Prop<f64>,
    /// Switches with the state; borders do not tween.
    border: Option<graph::Line>,
    /// Rects Rust adds to a blob's declared ones; they survive patches.
    blob_rects: Vec<BlobRect>,
}
impl Borrow<Definition> for Retained {
    fn borrow(&self) -> &Definition {
        &self.definition
    }
}
impl Retained {
    fn new(definition: Definition, image: Option<ImageAsset>) -> Result<Self> {
        let (color, offset) = style(&definition, false, false, false);
        let border = state_border(&definition, false, false, false);
        Ok(Self {
            definition,
            border,
            blob_rects: Vec::new(),
            image,
            extra: Extra::None,
            textures: Vec::new(),
            mesh: PathCache::default(),
            color: Prop::new(Rgba(color.map(f64::from)))?,
            x: Prop::new(f64::from(offset[0]))?,
            y: Prop::new(f64::from(offset[1]))?,
        })
    }
    fn retarget(&mut self, hover: bool, pressed: bool, focus: bool) -> Result<()> {
        let (color, offset) = style(&self.definition, hover, pressed, focus);
        self.border = state_border(&self.definition, hover, pressed, focus);
        let transition = |ms, easing| -> Result<Transition> {
            Ok(Transition::Tween {
                duration: Seconds::new(f64::from(ms) / 1000.0)?,
                easing,
            })
        };
        let target = Rgba(color.map(f64::from));
        if self.color.target() != target {
            self.color.transition_to(
                target,
                transition(
                    self.definition
                        .transitions
                        .color
                        .unwrap_or(self.definition.transition_ms),
                    Easing::EaseInOut,
                )?,
            )?;
        }
        let transition = transition(
            self.definition
                .transitions
                .offset
                .unwrap_or(self.definition.transition_ms),
            match self.definition.transitions.easing {
                None => Easing::EaseInOut,
                Some(graph::Curve::Linear) => Easing::Linear,
                Some(graph::Curve::InCubic) => Easing::InCubic,
                Some(graph::Curve::OutCubic) => Easing::OutCubic,
                Some(graph::Curve::InOutCubic) => Easing::InOutCubic,
            },
        )?;
        if self.x.target() != f64::from(offset[0]) {
            self.x.transition_to(f64::from(offset[0]), transition)?;
        }
        if self.y.target() != f64::from(offset[1]) {
            self.y.transition_to(f64::from(offset[1]), transition)?;
        }
        Ok(())
    }
    fn active(&self) -> bool {
        self.color.is_active() || self.x.is_active() || self.y.is_active()
    }
}
fn text_overflow(overflow: TextOverflow) -> Overflow {
    match overflow {
        TextOverflow::Clip => Overflow::Clip,
        TextOverflow::Wrap => Overflow::Wrap,
        TextOverflow::Ellipsis => Overflow::Ellipsis,
    }
}
/// The styles in effect, later ones overriding earlier ones.
fn active_styles(
    node: &Definition,
    hover: bool,
    pressed: bool,
    focus: bool,
) -> impl DoubleEndedIterator<Item = &Style> {
    [
        Some(node.state.as_str()),
        focus.then_some("focus"),
        hover.then_some("hover"),
        pressed.then_some("pressed"),
    ]
    .into_iter()
    .flatten()
    .filter_map(|name| node.states.get(name))
}

fn state_border(node: &Definition, hover: bool, pressed: bool, focus: bool) -> Option<graph::Line> {
    active_styles(node, hover, pressed, focus)
        .filter_map(|style| style.border)
        .next_back()
        .or(node.border)
}

fn style(node: &Definition, hover: bool, pressed: bool, focus: bool) -> ([f32; 4], [f32; 2]) {
    let mut color = node.color;
    let mut offset = node.offset;
    for style in active_styles(node, hover, pressed, focus) {
        if let Some(value) = style.color {
            color = value;
        }
        if let Some(value) = style.offset {
            offset = value;
        }
    }
    (color, offset)
}
/// Logical pixels one wheel notch scrolls.
pub const SCROLL_STEP: f32 = 48.0;
/// Vertical scroll in logical pixels for a wheel event: wheel steps when the device has
/// them, else its pixel delta.
pub fn wheel_pixels(steps: f64, delta: f64) -> f32 {
    if steps != 0.0 {
        steps as f32 * SCROLL_STEP
    } else {
        delta as f32
    }
}
const UNCLIPPED: [f32; 4] = [-1e9, -1e9, 2e9, 2e9];
fn scrolls(definition: &Definition) -> bool {
    definition.kind == Kind::Group
        && definition
            .layout
            .as_ref()
            .is_some_and(|style| style.overflow == layout::Spill::Scroll)
}
fn contains([x, y, w, h]: [f32; 4], [px, py]: [f32; 2]) -> bool {
    px >= x && px < x + w && py >= y && py < y + h
}
fn intersect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let (x, y) = (a[0].max(b[0]), a[1].max(b[1]));
    let right = (a[0] + a[2]).min(b[0] + b[2]);
    let bottom = (a[1] + a[3]).min(b[1] + b[3]);
    [x, y, (right - x).max(0.0), (bottom - y).max(0.0)]
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerKind {
    Move,
    Press,
    Release,
    Leave,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct InputEvent {
    pub key: String,
    pub event: String,
}
#[derive(Default)]
pub struct InteractiveScene {
    nodes: Vec<Retained>,
    /// Layout-resolved bounds per node, parallel to `nodes`; `None` keeps the node's own.
    resolved: Vec<Option<[f32; 4]>>,
    /// How far each node's content extends past its bottom edge, parallel to `nodes`;
    /// nonzero only for scrolling containers.
    scroll_max: Vec<f32>,
    /// Scroll offsets by node key; Rust owns them so they survive patches and Scheme never
    /// sends them per frame.
    scrolled: HashMap<String, f32>,
    tree: HashMap<String, Vec<usize>>,
    hover: Option<String>,
    pressed: Option<String>,
    focus: Option<String>,
    focus_enabled: bool,
    scale: f32,
    dirty: bool,
    assets: Option<Arc<AssetRoots>>,
    graphs: BTreeMap<String, Graph>,
    programs: BTreeMap<String, Program>,
    clock: f32,
    /// Moves everything painted; nonzero only while an offset scene is collected.
    shift: [f32; 2],
    /// The graph under the pointer, and the one holding a press.
    graph_over: Option<String>,
    graph_held: Option<String>,
}

/// When a shader node appeared and where its progress is.
#[derive(Clone, Debug)]
struct Program {
    born: f32,
    wanted: Option<graph::Fade>,
    progress: graph::Tween,
}

/// The frame interval while only idle sway or a shader clock is running.
const IDLE_FPS: f32 = 30.0;
impl InteractiveScene {
    pub fn new() -> Self {
        Self::default()
    }
    /// A scene whose image nodes may name files in `assets`. With `None`, asset images
    /// are rejected and every other node behaves as in [`Self::new`].
    pub fn with_assets(assets: Option<Arc<AssetRoots>>) -> Self {
        Self {
            assets,
            ..Self::default()
        }
    }
    pub fn apply(&mut self, nodes: &[Value]) -> Result<bool> {
        let Parsed {
            definitions,
            extras,
            assets,
        } = parse(nodes, self.assets.as_deref())?;
        let interactive = |key: &String| {
            definitions
                .iter()
                .any(|n| n.key == *key && n.input.activates())
        };
        let hover = self.hover.as_ref().filter(|key| interactive(key)).cloned();
        let pressed = self
            .pressed
            .as_ref()
            .filter(|key| interactive(key))
            .cloned();
        let previous: HashMap<_, _> = self
            .nodes
            .iter()
            .map(|n| (n.definition.key.as_str(), n))
            .collect();
        let previous_images: HashMap<_, _> = self
            .nodes
            .iter()
            .filter_map(|node| node.definition.image.as_ref().zip(node.image.as_ref()))
            .collect();
        let mut images: HashMap<ImageDefinition, ImageAsset> = HashMap::new();
        let mut changed = self.nodes.len() != definitions.len();
        let mut retained = Vec::with_capacity(definitions.len());
        for (index, (definition, extra)) in definitions.into_iter().zip(extras).enumerate() {
            let mut textures = Vec::new();
            if let Extra::Shader(spec) = &extra {
                for name in &spec.images {
                    let (Some(file), Some(roots)) = (assets.get(name), &self.assets) else {
                        anyhow::bail!("shader node {}: {name:?} unresolved", definition.key);
                    };
                    let ignore: Waker = Arc::new(|| {});
                    match roots.request(file, &ignore)? {
                        Some(image) => textures.push(image),
                        None => anyhow::bail!(
                            "shader node {}: asset {name:?} is still decoding",
                            definition.key
                        ),
                    }
                }
            }
            let image = if let Some(data) = &definition.image {
                if let Some(image) = images.get(data) {
                    Some(image.clone())
                } else {
                    let keyed = |error: anyhow::Error| {
                        anyhow::anyhow!("image node {}: {error:#}", definition.key)
                    };
                    let image = if let Some(name) = &data.asset {
                        let (Some(file), Some(roots)) = (assets.get(name), &self.assets) else {
                            anyhow::bail!(
                                "image node {}: asset {name:?} unresolved",
                                definition.key
                            );
                        };
                        // Never decode here: a file changed since validation decodes on the
                        // worker while the last image stays up, and a later commit swaps it.
                        let ignore: Waker = Arc::new(|| {});
                        match roots.request(file, &ignore).map_err(keyed)? {
                            Some(image) => image,
                            None => match previous_images.get(data) {
                                Some(old) => (*old).clone(),
                                None => anyhow::bail!(
                                    "image node {}: asset {name:?} is still decoding",
                                    definition.key
                                ),
                            },
                        }
                    } else if let Some(old) = previous_images.get(data) {
                        (*old).clone()
                    } else {
                        data.decode().map_err(keyed)?
                    };
                    images.insert(data.clone(), image.clone());
                    Some(image)
                }
            } else {
                None
            };
            // Validation checked `source` against the file's current header; a previous
            // image kept up while that file decodes may be smaller, and scene() would fail.
            if let (Some(image), Some(source)) = (&image, definition.source) {
                ensure!(
                    valid_source(source, (image.width(), image.height())),
                    "image node {}: source rectangle exceeds the image shown while its file decodes",
                    definition.key
                );
            }
            changed |= self
                .nodes
                .get(index)
                .is_none_or(|n| n.definition != definition || n.image != image || n.extra != extra);
            let mut node = if let Some(old) = previous.get(definition.key.as_str()) {
                let mut node = (*old).clone();
                node.definition = definition;
                node.image = image;
                node
            } else {
                Retained::new(definition, image)?
            };
            node.extra = extra;
            node.textures = textures;
            retained.push(node);
        }
        let flow = flow_order(&retained);
        let mut tree: HashMap<String, Vec<usize>> = HashMap::new();
        for index in flow.iter().copied() {
            tree.entry(
                retained[index]
                    .definition
                    .parent
                    .clone()
                    .unwrap_or_default(),
            )
            .or_default()
            .push(index);
        }
        for children in tree.values_mut() {
            children.sort_by_key(|index| retained[*index].definition.order);
        }
        let (resolved, scroll_max) = {
            let mut slot_of = vec![0; flow.len()];
            for (slot, index) in flow.iter().enumerate() {
                slot_of[*index] = slot;
            }
            let index_of: HashMap<&str, usize> = retained
                .iter()
                .enumerate()
                .map(|(index, node)| (node.definition.key.as_str(), slot_of[index]))
                .collect();
            let items: Vec<layout::Item> = flow
                .iter()
                .map(|index| {
                    let d = &retained[*index].definition;
                    layout::Item {
                        parent: d.parent.as_deref().and_then(|p| index_of.get(p).copied()),
                        group: d.kind == Kind::Group,
                        bounds: d.bounds,
                        style: d.layout.as_ref(),
                        text: (d.kind == Kind::Text).then(|| layout::Text {
                            text: &d.text,
                            font_size: d.font_size,
                            font: d.font(),
                            overflow: text_overflow(d.overflow),
                        }),
                        image: d.image.as_ref().map(|_| {
                            let natural =
                                retained[*index].image.as_ref().map_or([0.0; 2], |image| {
                                    [image.width() as f32, image.height() as f32]
                                });
                            d.source.map_or(natural, |source| [source[2], source[3]])
                        }),
                    }
                })
                .collect();
            let (by_slot, extent) = layout::resolve_scrolling(&items)?;
            let resolved: layout::Resolved = slot_of.iter().map(|slot| by_slot[*slot]).collect();
            let extent: Vec<f32> = slot_of.iter().map(|slot| extent[*slot]).collect();
            (resolved, extent)
        };
        changed |= resolved != self.resolved;
        let scrolled: HashMap<String, f32> = retained
            .iter()
            .zip(&scroll_max)
            .zip(&resolved)
            .filter(|((node, _), _)| scrolls(&node.definition))
            .map(|((node, max), bounds)| {
                let key = &node.definition.key;
                let mut offset = self.scrolled.get(key).copied().unwrap_or(0.0);
                let hint = node.definition.scroll;
                let fresh = hint.filter(|hint| {
                    previous
                        .get(key.as_str())
                        .is_none_or(|old| old.definition.scroll != Some(*hint))
                });
                if let Some(hint) = fresh {
                    let viewport = bounds.map_or(0.0, |b| b[3]);
                    offset = hint.resolve(offset, viewport);
                }
                (key.clone(), offset.clamp(0.0, *max))
            })
            .collect();
        changed |= scrolled != self.scrolled;
        let autofocus = retained
            .iter()
            .find(|node| {
                node.definition.autofocus
                    && previous
                        .get(node.definition.key.as_str())
                        .is_none_or(|old| !old.definition.autofocus)
            })
            .map(|node| node.definition.key.clone());
        self.tree = tree;
        self.nodes = retained;
        self.resolved = resolved;
        self.scroll_max = scroll_max;
        self.scrolled = scrolled;
        changed |= self.sync_graphs();
        self.sync_programs();
        self.hover = hover;
        self.pressed = pressed;
        self.focus = self.focus.take().filter(|key| {
            self.nodes
                .iter()
                .any(|node| node.definition.key == *key && node.definition.input.activates())
        });
        if self.focus_enabled && self.focus.is_none() {
            self.focus = autofocus;
        }
        self.retarget_states()?;
        self.dirty |= changed;
        Ok(changed)
    }
    fn sync_graphs(&mut self) -> bool {
        let mut old = std::mem::take(&mut self.graphs);
        let mut changed = false;
        for index in 0..self.nodes.len() {
            let Extra::Graph(spec) = &self.nodes[index].extra else {
                continue;
            };
            let model = self.nodes.iter().find_map(|node| match &node.extra {
                Extra::Model(model) if node.definition.key == spec.model => Some(model.0.clone()),
                _ => None,
            });
            let Some(model) = model else {
                continue;
            };
            let [_, _, width, height] = self.geometry(index);
            let size = [width, height];
            let key = self.nodes[index].definition.key.clone();
            let graph = match old.remove(&key) {
                Some(mut graph) => {
                    changed |= graph.update(model, (**spec).clone(), size);
                    graph
                }
                None => {
                    changed = true;
                    Graph::new(model, (**spec).clone(), size)
                }
            };
            self.graphs.insert(key, graph);
        }
        for held in [&mut self.graph_over, &mut self.graph_held] {
            if held
                .as_ref()
                .is_some_and(|key| !self.graphs.contains_key(key))
            {
                *held = None;
            }
        }
        changed || !old.is_empty()
    }

    fn sync_programs(&mut self) {
        let mut old = std::mem::take(&mut self.programs);
        let now = self.clock;
        for node in &self.nodes {
            let Extra::Shader(spec) = &node.extra else {
                continue;
            };
            let mut program = old.remove(&node.definition.key).unwrap_or(Program {
                born: now,
                wanted: None,
                progress: graph::Tween::fixed(1.0),
            });
            if program.wanted != spec.progress {
                program.wanted.clone_from(&spec.progress);
                program.progress = spec.progress.as_ref().map_or_else(
                    || graph::Tween::fixed(1.0),
                    |p| graph::Tween::new(p.from, p.to, now, p.ms / 1000.0, p.easing),
                );
            }
            self.programs.insert(node.definition.key.clone(), program);
        }
    }

    fn shader_fps(&self) -> f32 {
        self.nodes
            .iter()
            .filter_map(|node| match &node.extra {
                Extra::Shader(spec) => Some(spec.fps),
                _ => None,
            })
            .fold(0.0, f32::max)
    }

    /// Whether something needs frames at display rate.
    fn busy(&self) -> bool {
        self.nodes.iter().any(Retained::active)
            || self.graphs.values().any(Graph::busy)
            || self
                .programs
                .values()
                .any(|p| p.progress.active(self.clock))
    }

    /// When only the idle sway or a shader clock is running, the interval to draw at.
    pub fn idle_interval(&self) -> Option<std::time::Duration> {
        if self.busy() {
            return None;
        }
        let fps = if self.graphs.values().any(Graph::idling) {
            IDLE_FPS
        } else {
            self.shader_fps().min(IDLE_FPS)
        };
        (fps > 0.0).then(|| std::time::Duration::from_secs_f32(1.0 / fps.max(1.0)))
    }

    /// Reports since the last call, by graph node key.
    pub fn take_graph_events(&mut self) -> Vec<(String, GraphEvent)> {
        self.graphs
            .iter_mut()
            .flat_map(|(key, graph)| {
                graph
                    .take_events()
                    .into_iter()
                    .map(|event| (key.clone(), event))
            })
            .collect()
    }

    pub fn graph(&self, key: &str) -> Option<&Graph> {
        self.graphs.get(key)
    }

    /// The cursor the graph under the pointer wants; `None` when no graph is.
    pub fn graph_cursor(&self) -> Option<graph::Cursor> {
        let key = self.graph_held.as_ref().or(self.graph_over.as_ref())?;
        self.graphs.get(key).map(Graph::cursor)
    }

    /// Zooms the graph under the point, if one is topmost there.
    pub fn graph_wheel(&mut self, x: f32, y: f32, steps: f32) -> bool {
        let Some(key) = self.wheel_at(x, y) else {
            return false;
        };
        let Some(origin) = self.graph_origin(&key) else {
            return false;
        };
        let Some(graph) = self.graphs.get_mut(&key) else {
            return false;
        };
        graph.wheel([x - origin[0], y - origin[1]], steps);
        self.dirty = true;
        true
    }

    /// Whether the focused node asked for this key.
    pub fn captures_key(&self, name: &str) -> bool {
        self.focused().is_some_and(|focused| {
            self.nodes.iter().any(|node| {
                node.definition.key == focused
                    && node.definition.capture_keys.iter().any(|k| k == name)
            })
        })
    }

    /// Finishes graph layout, art and transitions at once, for offline rendering.
    pub fn settle(&mut self) {
        for graph in self.graphs.values_mut() {
            graph.settle(self.assets.as_deref());
        }
        self.clock += 60.0;
        self.dirty = true;
    }

    /// Top-left corner of a node's geometry in surface pixels.
    fn absolute(&self, index: usize) -> [f32; 2] {
        let mut chain = vec![index];
        while let Some(parent) = self.nodes[chain[chain.len() - 1]]
            .definition
            .parent
            .as_deref()
            && chain.len() <= 64
        {
            match self.nodes.iter().position(|n| n.definition.key == parent) {
                Some(at) => chain.push(at),
                None => break,
            }
        }
        let mut offset = self.shift;
        for &at in chain.iter().skip(1).rev() {
            let node = &self.nodes[at];
            let [ox, oy] = self.origin(at);
            offset[0] += node.x.value() as f32 + ox;
            offset[1] += node.y.value() as f32 + oy;
            if scrolls(&node.definition) {
                offset[1] -= self.scroll_offset(at);
            }
        }
        let node = &self.nodes[index];
        let [x, y, _, _] = self.geometry(index);
        [
            offset[0] + node.x.value() as f32 + x,
            offset[1] + node.y.value() as f32 + y,
        ]
    }

    /// A surface position as fractions of a node's width and height, outside
    /// `0..=1` once a drag leaves it.
    pub fn within(&self, key: &str, position: (f64, f64)) -> Option<[f64; 2]> {
        let [x, y, width, height] = self.node_rect(key)?.map(f64::from);
        (width > 0.0 && height > 0.0).then(|| [(position.0 - x) / width, (position.1 - y) / height])
    }

    /// Where a node is painted now, in logical surface pixels and not cut to scroll clips.
    /// `None` when `key` is absent or its group is hidden with the graph node it is pinned to.
    pub fn node_rect(&self, key: &str) -> Option<[f32; 4]> {
        let find = |key: &str| self.nodes.iter().position(|n| n.definition.key == key);
        let target = find(key)?;
        let mut chain = vec![target];
        let mut parent = self.nodes[target].definition.parent.as_deref();
        while let Some(key) = parent {
            let index = find(key)?;
            chain.push(index);
            parent = self.nodes[index].definition.parent.as_deref();
        }
        let mut offset = [0.0f32; 2];
        for &index in chain.iter().rev() {
            let node = &self.nodes[index];
            let moved = [
                offset[0] + node.x.value() as f32,
                offset[1] + node.y.value() as f32,
            ];
            let moved = self.placed(index, moved)?;
            if index == target {
                let [x, y, width, height] = self.geometry(index);
                return Some([moved[0] + x, moved[1] + y, width, height]);
            }
            let [x, y] = self.origin(index);
            offset = [moved[0] + x, moved[1] + y];
            if scrolls(&node.definition) {
                offset[1] -= self.scroll_offset(index);
            }
        }
        None
    }

    /// Replaces the rects given to the last call; the ones the node declares stay. Each is
    /// `([x, y, w, h], radius)` in the coordinates of the blob's `bounds`. Invalid rects and
    /// those past [`MAX_BLOB_RECTS`] are left out. Returns false, changing nothing, when `key`
    /// names no blob.
    pub fn set_blob_rects(&mut self, key: &str, rects: &[([f32; 4], f32)]) -> bool {
        let Some(node) = self
            .nodes
            .iter_mut()
            .find(|node| node.definition.key == key && node.definition.kind == Kind::Blob)
        else {
            return false;
        };
        let rects: Vec<BlobRect> = rects
            .iter()
            .map(|&(bounds, radius)| BlobRect { bounds, radius })
            .filter(BlobRect::valid)
            .take(MAX_BLOB_RECTS)
            .collect();
        if node.blob_rects != rects {
            node.blob_rects = rects;
            self.dirty = true;
        }
        true
    }

    /// The logical corner a node draws at, given its animated offset from its parent.
    fn definition_origin(&self, index: usize, offset: [f32; 2]) -> [f32; 2] {
        let [x, y, _, _] = self.geometry(index);
        [offset[0] + x, offset[1] + y]
    }

    fn graph_origin(&self, key: &str) -> Option<[f32; 2]> {
        let index = self.nodes.iter().position(|n| n.definition.key == key)?;
        Some(self.absolute(index))
    }

    /// The offset a node's contents start from: `offset`, unless the node is anchored to a
    /// graph node. `None` hides an anchored group whose node is absent.
    fn placed(&self, index: usize, offset: [f32; 2]) -> Option<[f32; 2]> {
        let Extra::Anchor(anchor) = &self.nodes[index].extra else {
            return Some(offset);
        };
        let (at, radius) = self.graphs.get(&anchor.graph)?.node_screen(&anchor.node)?;
        let origin = self.graph_origin(&anchor.graph)?;
        let shift = match anchor.edge {
            AnchorEdge::Center => [0.0, 0.0],
            AnchorEdge::Left => [-radius, 0.0],
            AnchorEdge::Right => [radius, 0.0],
            AnchorEdge::Top => [0.0, -radius],
            AnchorEdge::Bottom => [0.0, radius],
        };
        let [ox, oy] = self.origin(index);
        let node = &self.nodes[index];
        Some([
            origin[0] + at[0] + shift[0] - ox + node.x.value() as f32,
            origin[1] + at[1] + shift[1] - oy + node.y.value() as f32,
        ])
    }

    /// Turns on keyboard focus: presses focus input nodes and Tab cycles them.
    pub fn enable_focus(&mut self) {
        self.focus_enabled = true;
    }
    pub fn focused(&self) -> Option<&str> {
        self.focus.as_deref()
    }
    pub fn focused_role(&self) -> InputRole {
        self.nodes
            .iter()
            .find(|node| Some(node.definition.key.as_str()) == self.focused())
            .map_or(InputRole::Generic, |node| node.definition.input_role)
    }
    /// Integer buffer scale; `scene` emits physical-pixel geometry, hit testing stays logical.
    pub fn set_scale(&mut self, scale: u32) {
        let scale = scale.clamp(1, 8) as f32;
        if scale != self.scale() {
            self.scale = scale;
            self.dirty = true;
        }
    }
    pub fn scale(&self) -> f32 {
        if self.scale >= 1.0 { self.scale } else { 1.0 }
    }
    fn input_keys(&self) -> Vec<String> {
        fn visit(scene: &InteractiveScene, parent: Option<&str>, keys: &mut Vec<String>) {
            for &index in scene.children(parent) {
                let definition = &scene.nodes[index].definition;
                if definition.input.activates() && definition.kind != Kind::Graph {
                    keys.push(definition.key.clone());
                }
                if definition.kind == Kind::Group {
                    visit(scene, Some(&definition.key), keys);
                }
            }
        }
        let mut keys = Vec::new();
        visit(self, None, &mut keys);
        keys
    }
    fn move_focus(&mut self, next: Option<String>) -> Vec<InputEvent> {
        if self.focus == next {
            return Vec::new();
        }
        let mut events = Vec::new();
        if let Some(key) = self.focus.take() {
            events.push(InputEvent {
                key,
                event: "blur".into(),
            });
        }
        if let Some(key) = next {
            events.push(InputEvent {
                key: key.clone(),
                event: "focus".into(),
            });
            self.focus = Some(key);
        }
        let result = self.retarget_states();
        debug_assert!(result.is_ok());
        self.dirty = true;
        events
    }
    /// Moves focus to the next (or previous) input node in paint order, wrapping.
    pub fn focus_cycle(&mut self, reverse: bool) -> Vec<InputEvent> {
        let keys = self.input_keys();
        if keys.is_empty() {
            return self.move_focus(None);
        }
        let current = self
            .focus
            .as_ref()
            .and_then(|key| keys.iter().position(|k| k == key));
        let next = match (current, reverse) {
            (None, false) => 0,
            (None, true) => keys.len() - 1,
            (Some(i), false) => (i + 1) % keys.len(),
            (Some(i), true) => (i + keys.len() - 1) % keys.len(),
        };
        let key = keys[next].clone();
        let events = self.move_focus(Some(key.clone()));
        self.reveal(&key);
        events
    }
    /// Scrolls every scrolling ancestor of `key` by the least distance that brings the node
    /// fully inside its viewport; a node taller than the viewport aligns its top.
    fn reveal(&mut self, key: &str) {
        let Some(node) = self.nodes.iter().position(|n| n.definition.key == key) else {
            return;
        };
        let mut path = vec![node];
        while let Some(parent) = self.nodes[path[path.len() - 1]]
            .definition
            .parent
            .as_deref()
        {
            match self.nodes.iter().position(|n| n.definition.key == parent) {
                Some(index) => path.push(index),
                None => break,
            }
        }
        path.reverse();
        let Some((&target, ancestors)) = path.split_last() else {
            return;
        };
        // Innermost first, so each outer container sees where the inner ones moved the node.
        for (depth, &container) in ancestors.iter().enumerate().rev() {
            if !scrolls(&self.nodes[container].definition) {
                continue;
            }
            // The node's top edge in the container's content space, which the container's
            // own offset does not move.
            let mut top = self.nodes[target].y.value() as f32 + self.geometry(target)[1];
            for &between in &ancestors[depth + 1..] {
                top += self.nodes[between].y.value() as f32 + self.origin(between)[1]
                    - self.scroll_offset(between);
            }
            let height = self.geometry(target)[3];
            let viewport = self.geometry(container)[3];
            let current = self.scroll_offset(container);
            let wanted = if top < current || height >= viewport {
                top
            } else if top + height > current + viewport {
                top + height - viewport
            } else {
                current
            };
            let next = wanted.clamp(0.0, self.scroll_max[container]);
            if next != current {
                self.scrolled
                    .insert(self.nodes[container].definition.key.clone(), next);
                self.dirty = true;
            }
        }
    }
    pub fn blur(&mut self) -> Vec<InputEvent> {
        self.move_focus(None)
    }
    pub fn advance(&mut self, delta: Seconds) -> FrameChange {
        let mut changed = false;
        for node in &mut self.nodes {
            changed |= node.color.advance(delta).changed;
            changed |= node.x.advance(delta).changed;
            changed |= node.y.advance(delta).changed;
        }
        let step = delta.get() as f32;
        self.clock += step;
        for graph in self.graphs.values_mut() {
            let moving = graph.busy() || graph.idling();
            graph.advance(step, self.assets.as_deref());
            changed |= moving;
        }
        changed |= !self.programs.is_empty() && self.shader_fps() > 0.0;
        self.dirty |= changed;
        FrameChange {
            changed,
            active: self.is_active(),
        }
    }
    pub fn is_active(&self) -> bool {
        self.busy() || self.idle_interval().is_some()
    }
    pub fn take_damage(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }
    fn children(&self, parent: Option<&str>) -> &[usize] {
        self.tree
            .get(parent.unwrap_or_default())
            .map_or(&[], Vec::as_slice)
    }
    /// Bounds a node is drawn and hit-tested at, before its ancestors' offsets.
    fn geometry(&self, index: usize) -> [f32; 4] {
        self.resolved
            .get(index)
            .copied()
            .flatten()
            .unwrap_or(self.nodes[index].definition.bounds)
    }
    /// Where a group's children are measured from: its resolved corner when laid out.
    fn origin(&self, index: usize) -> [f32; 2] {
        self.resolved
            .get(index)
            .copied()
            .flatten()
            .map_or([0.0; 2], |[x, y, _, _]| [x, y])
    }
    fn scroll_offset(&self, index: usize) -> f32 {
        self.scrolled
            .get(&self.nodes[index].definition.key)
            .copied()
            .unwrap_or(0.0)
    }
    /// Scrolls the innermost scrolling container under the point that can still move in
    /// the wheel's direction by `delta` logical pixels (positive reveals later content).
    /// Returns whether anything moved, so unconsumed wheel events can go to the producer.
    pub fn scroll(&mut self, x: f32, y: f32, delta: f32) -> bool {
        if !(x.is_finite() && y.is_finite() && delta.is_finite()) {
            return false;
        }
        let mut chain = Vec::new();
        self.walk_clips(None, [0.0; 2], UNCLIPPED, [x, y], &mut chain);
        for index in chain.into_iter().rev() {
            let current = self.scroll_offset(index);
            let next = (current + delta).clamp(0.0, self.scroll_max[index]);
            if next != current {
                self.scrolled
                    .insert(self.nodes[index].definition.key.clone(), next);
                self.dirty = true;
                return true;
            }
        }
        false
    }
    /// Sets a scroll container's offset, clamped to its content; false when `key` names no
    /// scrolling container or `pixels` is not finite.
    pub fn scroll_to(&mut self, key: &str, pixels: f32) -> bool {
        let Some(index) = self
            .nodes
            .iter()
            .position(|node| node.definition.key == key && scrolls(&node.definition))
        else {
            return false;
        };
        if !pixels.is_finite() {
            return false;
        }
        let next = pixels.clamp(0.0, self.scroll_max[index]);
        if next != self.scroll_offset(index) {
            self.scrolled.insert(key.to_owned(), next);
            self.dirty = true;
        }
        true
    }
    /// Collects, outermost first, the scrolling containers whose visible area holds `point`.
    fn walk_clips(
        &self,
        parent: Option<&str>,
        offset: [f32; 2],
        clip: [f32; 4],
        point: [f32; 2],
        found: &mut Vec<usize>,
    ) {
        for &index in self.children(parent) {
            let node = &self.nodes[index];
            if node.definition.kind != Kind::Group {
                continue;
            }
            let offset = [
                offset[0] + node.x.value() as f32,
                offset[1] + node.y.value() as f32,
            ];
            let Some(offset) = self.placed(index, offset) else {
                continue;
            };
            let [x, y, w, h] = self.geometry(index);
            let [ox, oy] = self.origin(index);
            let mut inner = [offset[0] + ox, offset[1] + oy];
            let mut clip = clip;
            if scrolls(&node.definition) {
                clip = intersect(clip, [offset[0] + x, offset[1] + y, w, h]);
                if !contains(clip, point) {
                    continue;
                }
                if node.definition.input != InputMode::None {
                    found.push(index);
                }
                inner[1] -= self.scroll_offset(index);
            }
            self.walk_clips(Some(&node.definition.key), inner, clip, point, found);
        }
    }
    /// Rectangles `[x, y, w, h]` in surface pixels where this scene takes pointer input:
    /// activating and blocking nodes plus scrolling groups, each cut to its scroll clips.
    pub fn input_rects(&self) -> Vec<[f32; 4]> {
        fn visit(
            scene: &InteractiveScene,
            parent: Option<&str>,
            offset: [f32; 2],
            clip: [f32; 4],
            rects: &mut Vec<[f32; 4]>,
        ) {
            for &index in scene.children(parent) {
                let node = &scene.nodes[index];
                let d = &node.definition;
                let offset = [
                    offset[0] + node.x.value() as f32,
                    offset[1] + node.y.value() as f32,
                ];
                let Some(offset) = scene.placed(index, offset) else {
                    continue;
                };
                let [x, y, w, h] = scene.geometry(index);
                let bounds = [offset[0] + x, offset[1] + y, w, h];
                let takes = match d.input {
                    InputMode::Activate | InputMode::Block | InputMode::Wheel => true,
                    InputMode::Auto => scrolls(d),
                    InputMode::None => false,
                };
                if takes {
                    let rect = intersect(clip, bounds);
                    if rect[2] > 0.0 && rect[3] > 0.0 {
                        rects.push(rect);
                    }
                }
                if d.kind == Kind::Group {
                    let [ox, oy] = scene.origin(index);
                    let mut inner = [offset[0] + ox, offset[1] + oy];
                    let mut clip = clip;
                    if scrolls(d) {
                        clip = intersect(clip, bounds);
                        inner[1] -= scene.scroll_offset(index);
                    }
                    visit(scene, Some(&d.key), inner, clip, rects);
                }
            }
        }
        let mut rects = Vec::new();
        visit(self, None, [0.0; 2], UNCLIPPED, &mut rects);
        rects
    }
    pub fn scene(&self) -> Result<Scene> {
        Scene::new(self.painted()?)
    }

    /// The scene moved by `offset`, cut to `clip` and faded as one group, for sliding a whole
    /// panel out of an edge. Both are in logical surface pixels, and `clip` does not move with
    /// `offset`. The offset is rounded to whole physical pixels so text, icons and boxes move
    /// together. An `opacity` below 1 costs an offscreen target; pass a tight `clip` with it.
    pub fn scene_offset_clip(
        &mut self,
        offset: [f32; 2],
        clip: Option<Bounds>,
        opacity: f32,
    ) -> Result<Scene> {
        ensure!(
            bounded(&offset) && opacity.is_finite(),
            "Invalid scene offset or opacity"
        );
        let scale = self.scale();
        self.shift = offset.map(|v| (v * scale).round() / scale);
        let painted = self.painted();
        self.shift = [0.0; 2];
        let mut nodes = painted?;
        if opacity < 1.0 {
            nodes = vec![Node::Fade {
                opacity: opacity.max(0.0),
                children: nodes,
            }];
        }
        if let Some(clip) = clip {
            nodes = vec![Node::Clip {
                bounds: Bounds::new(
                    clip.x * scale,
                    clip.y * scale,
                    clip.width.max(0.0) * scale,
                    clip.height.max(0.0) * scale,
                ),
                children: nodes,
            }];
        }
        Scene::new(nodes)
    }

    fn painted(&self) -> Result<Vec<Node>> {
        // `moving` marks nodes whose position changes from frame to frame.
        fn collect(
            scene: &InteractiveScene,
            parent: Option<&str>,
            offset: [f32; 2],
            moving: bool,
            output: &mut Vec<Node>,
        ) -> Result<()> {
            for &index in scene.children(parent) {
                let node = &scene.nodes[index];
                let definition = &node.definition;
                let moving = moving
                    || node.x.is_active()
                    || node.y.is_active()
                    || matches!(node.extra, Extra::Anchor(_));
                let offset = [
                    offset[0] + node.x.value() as f32,
                    offset[1] + node.y.value() as f32,
                ];
                let Some(offset) = scene.placed(index, offset) else {
                    continue;
                };
                let [x, y, width, height] = scene.geometry(index);
                let color = node.color.value().0.map(|v| v as f32);
                let s = scene.scale();
                let (x, y, width, height) = (
                    (x + offset[0]) * s,
                    (y + offset[1]) * s,
                    width * s,
                    height * s,
                );
                match definition.kind {
                    Kind::Rect
                        if definition.radius > 0.0
                            || definition.border.is_some()
                            || node.border.is_some()
                            || definition.gradient.is_some() =>
                    {
                        output.push(Node::Shapes(Arc::from([Shape::Rect {
                            bounds: Bounds::new(x, y, width, height),
                            radius: definition.radius * s,
                            fill: color,
                            border: node.border.map(|line| graph::Line {
                                width: line.width * s,
                                ..line
                            }),
                            gradient: definition.gradient.clone(),
                        }])))
                    }
                    Kind::Rect => output.push(Node::Rect {
                        bounds: Bounds::new(x, y, width, height),
                        color,
                    }),
                    Kind::GraphModel => {}
                    Kind::Graph => {
                        if let Some(graph) = scene.graphs.get(&definition.key) {
                            let at = scene.definition_origin(index, offset);
                            let skip: Vec<String> = scene
                                .nodes
                                .iter()
                                .filter_map(|n| match &n.extra {
                                    Extra::GraphNode(spec) if spec.graph == definition.key => {
                                        Some(spec.node.clone())
                                    }
                                    _ => None,
                                })
                                .collect();
                            output.push(Node::Graph(Arc::new(graph.frame(at, s, None, &skip))));
                        }
                    }
                    Kind::GraphNode => {
                        if let Extra::GraphNode(spec) = &node.extra
                            && let Some(graph) = scene.graphs.get(&spec.graph)
                            && let Some(at) = scene.graph_origin(&spec.graph)
                        {
                            let only = Some((spec.node.as_str(), spec.ring.as_ref()));
                            output.push(Node::Graph(Arc::new(graph.frame(at, s, only, &[]))));
                        }
                    }
                    Kind::Curves => {
                        if let Extra::Curves(curves) = &node.extra {
                            let at = scene.definition_origin(index, offset);
                            let shapes: Vec<Shape> = curves
                                .iter()
                                .map(|curve| Shape::Cubic(*curve).placed(at, s))
                                .collect();
                            output.push(Node::Shapes(shapes.into()));
                        }
                    }
                    Kind::Blob => {
                        if let Extra::Blob(spec) = &node.extra {
                            let mut spec = (**spec).clone();
                            spec.rects.extend(&node.blob_rects);
                            let [left, top, w, h] = scene.geometry(index);
                            let blob = Blob {
                                bounds: Bounds::new(left, top, w, h),
                                color,
                                spec,
                            };
                            output.push(Node::Blob(Arc::new(blob.placed(offset, s))));
                        }
                    }
                    Kind::Shader => {
                        if let Extra::Shader(spec) = &node.extra {
                            let program = scene.programs.get(&definition.key);
                            let camera = spec
                                .camera_of
                                .as_ref()
                                .and_then(|key| scene.graphs.get(key))
                                .map_or([0.0, 0.0, 1.0], Graph::camera);
                            let mut params = [0.0; MAX_PARAMS];
                            for (slot, value) in params.iter_mut().zip(&spec.params) {
                                *slot = *value;
                            }
                            output.push(Node::Program(Arc::new(ShaderFrame {
                                bounds: Bounds::new(x, y, width, height),
                                name: spec.name.clone(),
                                images: node.textures.clone(),
                                params,
                                scale: s,
                                time: scene.clock,
                                age: program.map_or(0.0, |p| scene.clock - p.born),
                                progress: program.map_or(1.0, |p| p.progress.value(scene.clock)),
                                camera: [camera[0], camera[1], camera[2], 0.0],
                            })));
                        }
                    }
                    Kind::Text => {
                        let mut label = Label::new(
                            &definition.text,
                            [x, y, width, height],
                            definition.font_size * s,
                            graph::srgb_bytes(color),
                        )
                        .with_family(definition.font().family);
                        label.weight = definition.font().weight;
                        label.letter_spacing = definition.letter_spacing * s;
                        label.overflow = text_overflow(definition.overflow);
                        output.push(Node::Text(label));
                    }
                    Kind::Group => {
                        let [ox, oy] = scene.origin(index);
                        if scrolls(definition) {
                            let mut children = Vec::new();
                            collect(
                                scene,
                                Some(&definition.key),
                                [offset[0] + ox, offset[1] + oy - scene.scroll_offset(index)],
                                moving,
                                &mut children,
                            )?;
                            output.push(Node::Clip {
                                bounds: Bounds::new(x, y, width, height),
                                children,
                            });
                        } else {
                            collect(
                                scene,
                                Some(&definition.key),
                                [offset[0] + ox, offset[1] + oy],
                                moving,
                                output,
                            )?
                        }
                    }
                    Kind::Path => {
                        let shape = definition
                            .path
                            .as_ref()
                            .ok_or_else(|| anyhow::anyhow!("Missing retained path"))?;
                        let path = node.mesh.get(shape, s, color).map_err(|error| {
                            anyhow::anyhow!("path node {}: {error:#}", definition.key)
                        })?;
                        // An icon at rest between pixels would blur the edges drawn on its grid.
                        let at = if moving {
                            [x, y]
                        } else {
                            [x.round(), y.round()]
                        };
                        // Group moves the cached mesh without re-tessellating; Clip confines strokes.
                        output.push(Node::Group {
                            offset: at,
                            children: vec![Node::Clip {
                                bounds: Bounds::new(0.0, 0.0, width, height),
                                children: vec![Node::Path(path)],
                            }],
                        });
                    }
                    Kind::Image => {
                        let image = node
                            .image
                            .as_ref()
                            .ok_or_else(|| anyhow::anyhow!("Missing retained image"))?;
                        output.push(Node::Image {
                            bounds: Bounds::new(x, y, width, height),
                            image: image.clone(),
                            source: definition.source.map_or_else(
                                || {
                                    Bounds::new(
                                        0.0,
                                        0.0,
                                        image.width() as f32,
                                        image.height() as f32,
                                    )
                                },
                                |[x, y, w, h]| Bounds::new(x, y, w, h),
                            ),
                            opacity: color[3],
                        });
                    }
                }
            }
            Ok(())
        }
        let mut output = Vec::new();
        collect(self, None, self.shift, false, &mut output)?;
        Ok(output)
    }
    pub fn input_at(&self, x: f32, y: f32) -> Option<String> {
        self.topmost(x, y, InputMode::activates)
    }
    /// The node a wheel event at the point is reported to.
    pub fn wheel_at(&self, x: f32, y: f32) -> Option<String> {
        self.topmost(x, y, InputMode::takes_wheel)
    }
    fn topmost(&self, x: f32, y: f32, accepts: fn(InputMode) -> bool) -> Option<String> {
        fn visit(
            scene: &InteractiveScene,
            parent: Option<&str>,
            offset: [f32; 2],
            clip: [f32; 4],
            point: [f32; 2],
            accepts: fn(InputMode) -> bool,
            hit: &mut Option<String>,
        ) {
            for &index in scene.children(parent) {
                let node = &scene.nodes[index];
                let d = &node.definition;
                let offset = [
                    offset[0] + node.x.value() as f32,
                    offset[1] + node.y.value() as f32,
                ];
                let Some(offset) = scene.placed(index, offset) else {
                    continue;
                };
                let [x, y, w, h] = scene.geometry(index);
                if accepts(d.input)
                    && contains(clip, point)
                    && contains([offset[0] + x, offset[1] + y, w, h], point)
                {
                    *hit = Some(d.key.clone());
                }
                // A node lifted above other chrome still belongs to its graph.
                if let Extra::GraphNode(spec) = &node.extra
                    && contains(clip, point)
                    && let Some(graph) = scene.graphs.get(&spec.graph)
                    && let Some((at, radius)) = graph.node_screen(&spec.node)
                    && let Some(origin) = scene.graph_origin(&spec.graph)
                    && (point[0] - origin[0] - at[0]).hypot(point[1] - origin[1] - at[1]) <= radius
                {
                    *hit = Some(spec.graph.clone());
                }
                if d.kind == Kind::Group {
                    let [ox, oy] = scene.origin(index);
                    let mut inner = [offset[0] + ox, offset[1] + oy];
                    let mut clip = clip;
                    if scrolls(d) {
                        clip = intersect(clip, [offset[0] + x, offset[1] + y, w, h]);
                        inner[1] -= scene.scroll_offset(index);
                    }
                    visit(scene, Some(&d.key), inner, clip, point, accepts, hit);
                }
            }
        }
        let mut hit = None;
        if x.is_finite() && y.is_finite() {
            visit(self, None, [0.0; 2], UNCLIPPED, [x, y], accepts, &mut hit);
        }
        hit
    }
    pub fn pointer(&mut self, kind: PointerKind, x: f32, y: f32) -> Vec<InputEvent> {
        let hit = if kind == PointerKind::Leave {
            None
        } else {
            self.input_at(x, y)
        };
        if let Some(events) = self.graph_pointer(kind, [x, y], hit.as_deref()) {
            return events;
        }
        let mut events = Vec::new();
        let mut focus_target: Option<Option<String>> = None;
        let mut emit = |key: String, event: &str| {
            events.push(InputEvent {
                key,
                event: event.into(),
            })
        };
        if self.hover != hit {
            if let Some(key) = self.hover.take() {
                emit(key, "hover_leave");
            }
            if let Some(key) = hit.clone() {
                emit(key, "hover_enter");
            }
            self.hover = hit.clone();
        }
        match kind {
            PointerKind::Press => {
                if self.pressed.is_none() {
                    self.pressed = hit.clone();
                    if self.focus_enabled && self.focus != hit {
                        focus_target = Some(hit.clone());
                    }
                    if let Some(key) = hit {
                        emit(key, "press");
                    }
                }
            }
            PointerKind::Release => {
                if let Some(key) = self.pressed.take() {
                    emit(key.clone(), "release");
                    if hit.as_ref() == Some(&key) {
                        emit(key, "activate");
                    }
                }
            }
            PointerKind::Leave => {
                if let Some(key) = self.pressed.take() {
                    emit(key, "cancel");
                }
            }
            PointerKind::Move => {
                if let Some(key) = self.pressed.clone() {
                    emit(key, "drag");
                }
            }
        }
        if let Some(target) = focus_target {
            events.extend(self.move_focus(target));
        }
        let result = self.retarget_states();
        debug_assert!(result.is_ok());
        events
    }

    /// Routes a pointer event to a graph. `Some` means the graph consumed it, which never
    /// moves keyboard focus.
    fn graph_pointer(
        &mut self,
        kind: PointerKind,
        point: [f32; 2],
        hit: Option<&str>,
    ) -> Option<Vec<InputEvent>> {
        // A press that began on another node stays with that node.
        let target = self.graph_held.clone().or_else(|| {
            hit.filter(|key| self.pressed.is_none() && self.graphs.contains_key(*key))
                .map(str::to_owned)
        });
        let target = target.filter(|_| kind != PointerKind::Leave);
        if let Some(over) = self.graph_over.take()
            && target.as_ref() != Some(&over)
        {
            if let Some(graph) = self.graphs.get_mut(&over) {
                graph.leave();
                self.dirty = true;
            }
            self.graph_held = None;
        }
        let key = target?;
        let origin = self.graph_origin(&key)?;
        let at = [point[0] - origin[0], point[1] - origin[1]];
        let graph = self.graphs.get_mut(&key)?;
        match kind {
            PointerKind::Move => graph.motion(at),
            PointerKind::Press => graph.press(at),
            PointerKind::Release => graph.release(at),
            PointerKind::Leave => graph.leave(),
        }
        self.graph_held = graph.pressed().then(|| key.clone());
        self.graph_over = Some(key);
        self.dirty = true;
        let mut events = Vec::new();
        if let Some(previous) = self.hover.take() {
            events.push(InputEvent {
                key: previous,
                event: "hover_leave".into(),
            });
            let result = self.retarget_states();
            debug_assert!(result.is_ok());
        }
        Some(events)
    }

    fn retarget_states(&mut self) -> Result<()> {
        let focused = self
            .nodes
            .iter()
            .position(|node| self.focus.as_deref() == Some(node.definition.key.as_str()));
        let mut focus = vec![false; self.nodes.len()];
        let mut pending: Vec<_> = focused.into_iter().collect();
        while let Some(index) = pending.pop() {
            let node = &self.nodes[index].definition;
            if Some(index) != focused && node.input.activates() {
                continue;
            }
            focus[index] = true;
            if let Some(children) = self.tree.get(&node.key) {
                pending.extend(children);
            }
        }
        for (index, node) in self.nodes.iter_mut().enumerate() {
            let before = (
                node.color.value(),
                node.x.value(),
                node.y.value(),
                node.border,
            );
            node.retarget(
                self.hover.as_deref() == Some(&node.definition.key),
                self.pressed.as_deref() == Some(&node.definition.key),
                focus[index],
            )?;
            self.dirty |= before
                != (
                    node.color.value(),
                    node.x.value(),
                    node.y.value(),
                    node.border,
                );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_hover_state_switches_the_border() -> Result<()> {
        let line = |v: f32| json!({"width":1,"color":[v,v,v,1]});
        let mut scene = InteractiveScene::new();
        scene.apply(&[
            json!({"key":"r","kind":"rect","bounds":[0,0,20,20],"input":true,
            "border":line(0.2),"states":{"hover":{"border":line(0.8)}}}),
        ])?;
        let red = |scene: &InteractiveScene| scene.nodes[0].border.map(|line| line.color[0]);
        assert_eq!(red(&scene), Some(0.2));
        scene.pointer(PointerKind::Move, 5.0, 5.0);
        assert_eq!(red(&scene), Some(0.8));
        scene.pointer(PointerKind::Move, 50.0, 50.0);
        assert_eq!(red(&scene), Some(0.2));
        assert!(
            InteractiveScene::new()
                .apply(&[json!({"key":"g","kind":"group","states":{"hover":{"border":line(0.8)}}})])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn text_nodes_name_their_font() -> Result<()> {
        let text = |family: &str, weight: u32| {
            vec![
                serde_json::json!({"key":"t","kind":"text","bounds":[0,0,50,20],"text":"x",
                "font_family":family,"font_weight":weight}),
            ]
        };
        let named: Definition = serde_json::from_value(text("Burl Sans", 700).remove(0))?;
        assert_eq!(
            named.font(),
            Font {
                family: "Burl Sans",
                weight: 700,
                ..Font::default()
            }
        );
        let plain: Definition =
            serde_json::from_value(serde_json::json!({"key":"t","kind":"text","text":"x"}))?;
        assert_eq!(plain.font(), Font::default());
        validate_nodes(&text("Burl Sans", 700))?;
        assert!(validate_nodes(&text("", 400)).is_err());
        assert!(validate_nodes(&text(&"x".repeat(257), 400)).is_err());
        assert!(validate_nodes(&text("x", 0)).is_err());
        assert!(validate_nodes(&text("x", 1001)).is_err());
        Ok(())
    }

    #[test]
    fn rendered_node_budget_counts_paths_as_three_and_groups_as_zero() -> Result<()> {
        let short = |i: usize| {
            path_node(
                &format!("p{i}"),
                serde_json::json!({"commands":[["M",0,0],["L",9,9]],"stroke":{}}),
            )
        };
        let rect =
            |i: usize| serde_json::json!({"key":format!("r{i}"),"kind":"rect","bounds":[0,0,5,5]});
        let group = |i: usize| serde_json::json!({"key":format!("g{i}"),"kind":"group"});
        // 1365 paths + 1 rect is exactly 4096 rendered nodes.
        let mut full: Vec<Value> = (0..1365).map(short).collect();
        full.push(rect(0));
        full.extend((0..100).map(group));
        validate_nodes(&full)?;
        let mut scene = InteractiveScene::new();
        scene.apply(&full)?;
        scene.scene()?;
        let mut over = full.clone();
        over.push(rect(1));
        assert!(reason(&over).starts_with("scene exceeds 4096 rendered nodes"));
        let mut over = full.clone();
        over.push(short(1365));
        let message = reason(&over);
        assert!(
            message.starts_with("path node p1365: scene exceeds 4096 rendered nodes"),
            "{message}"
        );
        // 1366 paths pass the input-node and command limits yet exceed the scene.
        let many: Vec<Value> = (0..1366).map(short).collect();
        assert!(many.len() <= 4096 && 1366 * 2 <= MAX_SCENE_PATH_COMMANDS);
        assert!(reason(&many).starts_with("path node p1365:"));
        assert!(scene.apply(&many).is_err());
        assert!(!scene.apply(&full)?, "the 4096-node scene was kept");
        scene.scene()?;
        // Mixed: 1000 paths + 1096 chrome nodes is also exactly 4096.
        let mut mixed: Vec<Value> = (0..1000).map(short).collect();
        mixed.extend((0..548).map(rect));
        mixed.extend((0..548).map(|i| {
            serde_json::json!({"key":format!("t{i}"),"kind":"text","bounds":[0,0,5,5],"text":"x"})
        }));
        validate_nodes(&mixed)?;
        InteractiveScene::new().apply(&mixed)?;
        mixed.push(rect(9999));
        assert!(reason(&mixed).starts_with("scene exceeds 4096 rendered nodes"));
        Ok(())
    }

    #[test]
    fn interactive_hierarchy_adds_no_scene_depth_to_paths() -> Result<()> {
        let mut nodes = vec![serde_json::json!({"key":"g0","kind":"group"})];
        for i in 1..64 {
            nodes.push(serde_json::json!({"key":format!("g{i}"),"kind":"group","parent":format!("g{}", i - 1)}));
        }
        let mut leaf = path_node("leaf", unique_line(7100));
        leaf["parent"] = serde_json::json!("g63");
        nodes.push(leaf);
        validate_nodes(&nodes)?;
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        scene.scene()?;
        Ok(())
    }

    fn builds() -> u64 {
        super::BUILDS.with(std::cell::Cell::get)
    }
    /// A path no other test uses, so the shared stats memo starts cold for it.
    fn unique_line(seed: i32) -> Value {
        serde_json::json!({"commands":[["M",0,seed],["L",100,50+seed]],"stroke":{"width":2}})
    }
    fn giant(i: usize) -> Value {
        path_node(
            &format!("g{i}"),
            serde_json::json!({"commands":[["M",-1000000,-1000000],
                ["C",1000000,-1000000,-1000000,1000000,1000000,1000000]],"stroke":{"width":16}}),
        )
    }

    #[test]
    fn aggregate_mesh_budget_is_enforced_before_apply_and_keeps_the_old_scene() -> Result<()> {
        // Each widest curve is valid alone; 51 pass the
        // command budget easily but exceed the scene's 1,048,576-vertex mesh budget.
        let ok: Vec<Value> = (0..50).map(giant).collect();
        validate_nodes(&ok)?;
        let mut scene = InteractiveScene::new();
        scene.apply(&ok)?;
        scene.set_scale(8);
        scene.scene()?;
        let mut over = ok.clone();
        over.push(giant(50));
        let message = reason(&over);
        assert!(
            message.starts_with("path node g50:") && message.contains("path mesh budget"),
            "{message}"
        );
        assert!(scene.apply(&over).is_err());
        assert!(!scene.apply(&ok)?, "the previous 50 nodes were kept");
        assert_eq!(scene.nodes.len(), 50);
        scene.scene()?;
        Ok(())
    }

    #[test]
    fn unchanged_paths_are_not_retessellated_by_validation_apply_or_draw() -> Result<()> {
        let scales = SCALES.count() as u64;
        let mut nodes = vec![
            serde_json::json!({"key":"bg","kind":"rect","bounds":[0,0,50,50]}),
            path_node("a", unique_line(7001)),
        ];
        let start = builds();
        validate_nodes(&nodes)?;
        assert_eq!(builds() - start, scales, "first sight: one build per scale");
        validate_nodes(&nodes)?;
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        assert_eq!(
            builds() - start,
            scales,
            "revalidation and apply reuse the counts"
        );
        scene.scene()?;
        scene.scene()?;
        assert_eq!(builds() - start, scales + 1, "one draw mesh, then reused");

        nodes[0]["color"] = serde_json::json!([0.3, 0.3, 0.3, 1]);
        nodes[1]["bounds"] = serde_json::json!([5, 5, 60, 60]);
        validate_nodes(&nodes)?;
        scene.apply(&nodes)?;
        scene.scene()?;
        assert_eq!(
            builds() - start,
            scales + 1,
            "unrelated and geometry-neutral patches"
        );

        nodes[1]["path"] = unique_line(7002);
        validate_nodes(&nodes)?;
        scene.apply(&nodes)?;
        assert_eq!(
            builds() - start,
            2 * scales + 1,
            "a changed shape is validated once"
        );
        scene.scene()?;
        assert_eq!(builds() - start, 2 * scales + 2);
        Ok(())
    }

    // Lyon emits more vertices for this curve at scale 5 than at scale 8.
    fn nonmonotone() -> Value {
        serde_json::json!({"commands":[["M",2.25,1.25],["L",1.25,2.25],["Q",1.375,0.625,0.625,1.875],
            ["C",1.875,1.875,0.125,1.875,1.25,2.375],["L",0.25,0.0]],
            "fill":false,"stroke":{"width":9.333977}})
    }

    #[test]
    fn mesh_counts_take_the_maximum_over_every_supported_scale() -> Result<()> {
        let shape: PathShape = serde_json::from_value(nonmonotone())?;
        let count = |scale: u32| {
            let path = shape.build(scale as f32, [1.0; 4]).expect("builds");
            (path.vertices().len(), path.indices().len())
        };
        let top = count(*SCALES.end());
        assert!(
            SCALES.clone().any(|s| count(s).0 > top.0),
            "fixture must be non-monotonic: {:?}",
            SCALES.map(count).collect::<Vec<_>>()
        );
        let expected = SCALES.fold((0, 0), |m, s| (m.0.max(count(s).0), m.1.max(count(s).1)));
        assert_eq!(mesh_stats(&shape)?, expected);
        assert!(expected.0 > top.0 && expected.1 > top.1);
        Ok(())
    }

    #[test]
    fn set_scale_only_selects_integer_scales_in_the_validated_range() {
        let mut scene = InteractiveScene::new();
        for (asked, expected) in [
            (0, 1.0),
            (1, 1.0),
            (5, 5.0),
            (8, 8.0),
            (9, 8.0),
            (u32::MAX, 8.0),
        ] {
            scene.set_scale(asked);
            assert_eq!(scene.scale(), expected, "asked {asked}");
            assert!(SCALES.contains(&(scene.scale() as u32)));
        }
    }

    #[test]
    fn the_worst_scale_memo_is_bounded() -> Result<()> {
        for seed in 0..(super::STATS_CACHE_ENTRIES as i32 + 64) {
            validate_nodes(&[path_node("m", unique_line(10_000 + seed))])?;
            assert!(super::stats_entries() <= super::STATS_CACHE_ENTRIES);
        }
        Ok(())
    }

    fn path_node(key: &str, path: Value) -> Value {
        serde_json::json!({"key":key,"kind":"path","bounds":[10,20,200,100],
            "color":[1,0.5,0,1],"path":path})
    }
    fn line() -> Value {
        serde_json::json!({"commands":[["M",0,0],["L",100,50]],"stroke":{"width":2}})
    }
    fn reason(nodes: &[Value]) -> String {
        format!("{:#}", validate_nodes(nodes).expect_err("must be refused"))
    }
    fn mesh(scene: &InteractiveScene, key: &str) -> crate::path::PathData {
        let node = scene
            .nodes
            .iter()
            .find(|n| n.definition.key == key)
            .expect("node");
        let shape = node.definition.path.as_ref().expect("path");
        let color = node.color.value().0.map(|v| v as f32);
        node.mesh.get(shape, scene.scale(), color).expect("mesh")
    }

    #[test]
    fn malformed_paths_are_refused_naming_the_node() {
        let c = |commands: Value| serde_json::json!({"commands":commands,"stroke":{}});
        for (path, why) in [
            (c(serde_json::json!([])), "needs 1..=64 commands"),
            (c(serde_json::json!([["L", 1, 1]])), "begin with M"),
            (c(serde_json::json!([["Z"]])), "Z needs a drawn subpath"),
            (
                c(serde_json::json!([["M", 0, 0], ["Z"]])),
                "Z needs a drawn subpath",
            ),
            (
                c(serde_json::json!([["M", 0, 0], ["L", 1, 1], ["Z"], ["Z"]])),
                "Z needs a drawn subpath",
            ),
            (
                c(serde_json::json!([
                    ["M", 0, 0],
                    ["L", 1, 1],
                    ["Z"],
                    ["L", 2, 2]
                ])),
                "open subpath",
            ),
            (
                c(serde_json::json!([["M", 0, 0], ["M", 1, 1], ["L", 2, 2]])),
                "empty subpath",
            ),
            (
                c(serde_json::json!([["M", 0, 0], ["L", 1, 1], ["M", 2, 2]])),
                "draws nothing",
            ),
            (c(serde_json::json!([["M", 0]])), "needs 2 numbers, has 1"),
            (
                c(serde_json::json!([["M", 0, 0], ["L", 1, 1, 2]])),
                "needs 2 numbers, has 3",
            ),
            (
                c(serde_json::json!([["M", 0, 0], ["Q", 1, 1, 2]])),
                "needs 4 numbers",
            ),
            (
                c(serde_json::json!([["M", 0, 0], ["C", 1, 1, 2, 2, 3]])),
                "needs 6 numbers",
            ),
            (
                c(serde_json::json!([["M", 0, 0], ["Z", 1]])),
                "needs 0 numbers",
            ),
            (
                c(serde_json::json!([["M", 0, 0], ["X", 1, 1]])),
                "unknown tag",
            ),
            (c(serde_json::json!([[1, 0, 0]])), "string tag"),
            (c(serde_json::json!([[]])), "string tag"),
            (
                c(serde_json::json!([["M", "0", 0], ["L", 1, 1]])),
                "finite numbers",
            ),
            (
                c(serde_json::json!([["M", null, 0], ["L", 1, 1]])),
                "finite numbers",
            ),
            (
                c(serde_json::json!([["M", 0, 0], ["L", 1000001, 1]])),
                "within +/-1e6",
            ),
            (
                c(serde_json::json!([["M", 0, 0], ["L", -1000001, 1]])),
                "within +/-1e6",
            ),
            (
                serde_json::json!({"commands":[["M",0,0],["L",1,1]]}),
                "needs fill or stroke",
            ),
            (
                serde_json::json!({"commands":[["M",0,0],["L",1,1]],"stroke":{"width":0.4}}),
                "0.5..16",
            ),
            (
                serde_json::json!({"commands":[["M",0,0],["L",1,1]],"stroke":{"width":16.5}}),
                "0.5..16",
            ),
            (
                serde_json::json!({"commands":[["M",0,0],["L",1,1]],"stroke":{"colour":1}}),
                "unknown field",
            ),
            (
                serde_json::json!({"commands":[["M",0,0],["L",1,1]],"stroke":{},"dash":[1]}),
                "unknown field",
            ),
            (serde_json::json!({"fill":true}), "commands"),
        ] {
            let message = reason(&[path_node("edge-1", path)]);
            assert!(
                message.starts_with("path node edge-1:") && message.contains(why),
                "{why}: {message}"
            );
        }
        let mut node = path_node("e", line());
        node["color"] = serde_json::json!([2, 0, 0, 1]);
        let message = reason(&[node]);
        assert!(
            message.starts_with("path node e:") && message.contains("color"),
            "{message}"
        );
        let mut node = path_node("e", line());
        node["bounds"] = serde_json::json!([0, 0, 0, 10]);
        assert!(reason(&[node]).starts_with("path node e: bounds"));
        let mut node = path_node("e", line());
        node["bounds"] = serde_json::json!([0, 0, 10, 1e9]);
        assert!(reason(&[node]).contains("Invalid node geometry"));
        let mut node = path_node("e", line());
        node["input"] = serde_json::json!(true);
        assert!(reason(&[node]).starts_with("path node e: cannot take input"));
        let mut node = path_node("e", line());
        node["image"] = serde_json::json!({"width":1,"height":1,"rgba":[0,0,0,0]});
        assert!(reason(&[node]).contains("Image field requires image kind"));
        let no_path = serde_json::json!({"key":"p","kind":"path","bounds":[0,0,5,5]});
        assert!(reason(&[no_path]).starts_with("path node p: requires path data"));
        let rect = serde_json::json!({"key":"r","kind":"rect","path":line()});
        assert!(reason(&[rect]).contains("Path field requires path kind"));
        let mut image = png_node("i", 1, 0);
        image["path"] = line();
        assert!(reason(&[image]).contains("Path field requires path kind"));
    }

    #[test]
    fn command_and_scene_budgets_are_exact() -> Result<()> {
        let long = |n: usize| {
            let mut commands = vec![serde_json::json!(["M", 0, 0])];
            commands.extend((1..n).map(|i| serde_json::json!(["L", i, i % 7])));
            serde_json::json!({"commands":commands,"stroke":{"width":0.5}})
        };
        validate_nodes(&[path_node("a", long(64))])?;
        let message = reason(&[path_node("a", long(65))]);
        assert!(
            message.starts_with("path node a:") && message.contains("has 65"),
            "{message}"
        );
        let full: Vec<Value> = (0..64)
            .map(|i| path_node(&format!("p{i}"), long(64)))
            .collect();
        validate_nodes(&full)?;
        let mut over = full.clone();
        over.push(path_node(
            "p64",
            serde_json::json!({"commands":[["M",0,0],["L",1,1]],"stroke":{}}),
        ));
        let message = reason(&over);
        assert!(
            message.starts_with("path node p64:") && message.contains("4096 path commands"),
            "{message}"
        );
        for width in [0.5, 16.0] {
            validate_nodes(&[path_node(
                "w",
                serde_json::json!({
                "commands":[["M",-1000000,1000000],["L",1000000,-1000000]],"stroke":{"width":width}}),
            )])?;
        }
        validate_nodes(&[path_node(
            "c",
            serde_json::json!({
            "commands":[["M",0,0],["Q",5,0,5,5],["C",5,9,0,9,0,5],["Z"],["M",20,20],["L",30,30],["Z"]],
            "fill":true,"stroke":{}}),
        )])?;
        // The widest legal curve tessellates at every scale.
        validate_nodes(&[path_node(
            "huge",
            serde_json::json!({
            "commands":[["M",-1000000,-1000000],["C",1000000,-1000000,-1000000,1000000,1000000,1000000]],
            "stroke":{"width":16}}),
        )])?;
        Ok(())
    }

    #[test]
    fn a_refused_scene_leaves_the_previous_one_in_place() -> Result<()> {
        let good = vec![path_node("a", line())];
        let mut scene = InteractiveScene::new();
        scene.apply(&good)?;
        let before = mesh(&scene, "a");
        let mut bad = good.clone();
        bad.push(path_node(
            "b",
            serde_json::json!({"commands":[["L",1,1]],"stroke":{}}),
        ));
        assert!(scene.apply(&bad).is_err());
        assert!(!scene.apply(&good)?, "previous nodes were kept");
        assert!(mesh(&scene, "a").same_mesh(&before));
        assert_eq!(scene.nodes.len(), 1);
        scene.scene()?;
        Ok(())
    }

    #[test]
    fn unchanged_paths_keep_their_tessellation_across_patches_and_motion() -> Result<()> {
        let mut nodes = vec![
            serde_json::json!({"key":"bg","kind":"rect","bounds":[0,0,50,50]}),
            path_node("a", line()),
        ];
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        let first = mesh(&scene, "a");
        assert!(
            mesh(&scene, "a").same_mesh(&first),
            "repeated draws reuse it"
        );
        nodes[0]["color"] = serde_json::json!([0.2, 0.2, 0.2, 1]);
        scene.apply(&nodes)?;
        assert!(mesh(&scene, "a").same_mesh(&first), "unrelated patch");
        nodes[1]["bounds"] = serde_json::json!([40, 30, 200, 100]);
        nodes[1]["offset"] = serde_json::json!([5, 5]);
        scene.apply(&nodes)?;
        assert!(
            mesh(&scene, "a").same_mesh(&first),
            "moving the node moves a group, not the mesh"
        );
        scene.set_scale(2);
        let scaled = mesh(&scene, "a");
        assert!(!scaled.same_mesh(&first), "scale changes the mesh");
        assert!(mesh(&scene, "a").same_mesh(&scaled));
        nodes[1]["color"] = serde_json::json!([0, 1, 0, 1]);
        scene.apply(&nodes)?;
        scene.advance(Seconds::new(1.0)?);
        let green = mesh(&scene, "a");
        assert!(
            green.same_mesh(&scaled) && green != scaled,
            "recolouring keeps the mesh"
        );
        nodes[1]["path"] = serde_json::json!({"commands":[["M",0,0],["L",9,9]],"stroke":{}});
        let before = mesh(&scene, "a");
        scene.apply(&nodes)?;
        assert!(!mesh(&scene, "a").same_mesh(&before), "changed commands");
        Ok(())
    }

    use crate::image_data::{base64_encode, decode_count};

    fn png_node(key: &str, side: u32, shade: u8) -> Value {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, side, side);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let data = vec![shade; (side * side * 3) as usize];
        encoder
            .write_header()
            .and_then(|mut w| w.write_image_data(&data))
            .expect("encode");
        serde_json::json!({"key":key,"kind":"image","bounds":[0,0,8,8],
            "image":{"width":side,"height":side,"png":base64_encode(&png)}})
    }

    // The only lib test that decodes through the shared cache, so its counter is exact.
    #[test]
    fn png_nodes_decode_once_across_ack_apply_and_patches() -> Result<()> {
        let before = decode_count();
        let mut nodes = vec![
            serde_json::json!({"key":"bg","kind":"rect","bounds":[0,0,8,8]}),
            png_node("photo", 3, 7),
            png_node("again", 3, 7),
        ];
        let mut scene = InteractiveScene::new();
        validate_nodes(&nodes)?;
        scene.apply(&nodes)?;
        nodes[0]["color"] = serde_json::json!([0.5, 0.5, 0.5, 1]);
        validate_nodes(&nodes)?;
        scene.apply(&nodes)?;
        assert_eq!(decode_count() - before, 1);
        let full: Vec<Value> = (0..3)
            .map(|i| png_node(&format!("f{i}"), 1024, i))
            .collect();
        validate_nodes(&full[..2])?;
        let decoded = decode_count();
        let refused = validate_nodes(&full).expect_err("over 8 MiB");
        assert!(format!("{refused:#}").starts_with("image node f2:"));
        assert_eq!(decode_count(), decoded, "budget refusal precedes decoding");
        Ok(())
    }

    use super::*;
    use serde_json::json;
    fn button() -> Vec<Value> {
        vec![
            json!({"key":"button","kind":"rect","bounds":[0,0,100,40],"input":true,"color":[0.1,0.2,0.3,1],"state":"off","transition_ms":100,"states":{"on":{"color":[0.3,0.6,0.9,1]},"hover":{"offset":[0,2]},"pressed":{"offset":[0,4]}}}),
        ]
    }
    fn first(scene: &InteractiveScene) -> crate::scene::Quad {
        scene
            .scene()
            .expect("valid scene")
            .quads(Bounds::new(-100.0, -100.0, 1000.0, 1000.0))[0]
    }
    #[test]
    fn local_press_animates_without_producer_and_release_activates() -> Result<()> {
        let mut scene = InteractiveScene::new();
        scene.apply(&button())?;
        scene.take_damage();
        assert!(
            scene
                .pointer(PointerKind::Press, 20.0, 20.0)
                .iter()
                .any(|e| e.event == "press")
        );
        assert!(scene.is_active());
        assert_eq!(first(&scene).bounds.y, 0.0);
        scene.advance(Seconds::new(0.05)?);
        assert_eq!(first(&scene).bounds.y, 2.0);
        assert!(scene.take_damage());
        scene.advance(Seconds::new(0.05)?);
        assert_eq!(first(&scene).bounds.y, 4.0);
        assert!(
            scene
                .pointer(PointerKind::Release, 20.0, 20.0)
                .iter()
                .any(|e| e.event == "activate")
        );
        scene.advance(Seconds::new(0.1)?);
        assert_eq!(first(&scene).bounds.y, 2.0);
        Ok(())
    }
    #[test]
    fn laid_out_nodes_draw_and_hit_test_at_resolved_bounds() -> Result<()> {
        let mut scene = InteractiveScene::new();
        scene.apply(&[
            json!({"key":"panel","kind":"group","bounds":[100,50,200,0],
                   "layout":{"padding":10,"gap":4}}),
            json!({"key":"a","kind":"rect","parent":"panel","layout":{"height":20}}),
            json!({"key":"b","kind":"rect","parent":"panel","input":true,"layout":{"height":30}}),
        ])?;
        let quads = scene.scene()?.quads(Bounds::new(0.0, 0.0, 1000.0, 1000.0));
        let at = |q: &crate::scene::Quad| [q.bounds.x, q.bounds.y, q.bounds.width, q.bounds.height];
        assert_eq!(at(&quads[0]), [110.0, 60.0, 180.0, 20.0]);
        assert_eq!(at(&quads[1]), [110.0, 84.0, 180.0, 30.0]);
        assert_eq!(scene.input_at(115.0, 90.0).as_deref(), Some("b"));
        assert_eq!(scene.input_at(115.0, 70.0), None);
        let bad = json!({"key":"x","kind":"rect","layout":{"gap":-3}});
        assert!(scene.apply(&[bad]).is_err());
        assert_eq!(
            scene.input_at(115.0, 90.0).as_deref(),
            Some("b"),
            "rejected patch keeps the tree"
        );
        Ok(())
    }
    #[test]
    fn decoded_png_memo_is_bounded_and_content_hash_sees_every_byte() -> Result<()> {
        let asset = ImageAsset::from_rgba(1, 1, vec![0; 4])?;
        let mut memo = DecodedPngs::default();
        for i in 0..DecodedPngs::MAX_ENTRIES + 10 {
            memo.insert(i as u64, "abcd", (1, 1), &asset);
        }
        assert_eq!(memo.entries.len(), DecodedPngs::MAX_ENTRIES);
        assert_eq!(memo.bytes, 4 * DecodedPngs::MAX_ENTRIES);
        let big = "x".repeat(DecodedPngs::MAX_BYTES / 2 + 1);
        memo.insert(u64::MAX, &big, (1, 1), &asset);
        memo.insert(u64::MAX - 1, &big, (1, 1), &asset);
        assert!(memo.bytes <= DecodedPngs::MAX_BYTES);
        assert!(memo.entries.contains_key(&(u64::MAX - 1)));
        let mut memo = DecodedPngs::default();
        let large = ImageAsset::from_rgba(1024, 1024, vec![0; 1024 * 1024 * 4])?;
        for i in 0..8 {
            memo.insert(i, "tiny", (1024, 1024), &large);
        }
        assert!(memo.rgba <= DecodedPngs::MAX_RGBA, "{}", memo.rgba);
        assert!(memo.entries.contains_key(&7));
        let hashes: HashSet<u64> = ["", "a", "abcdefgh", "abcdefgi", "abcdefgh1", "1abcdefgh"]
            .iter()
            .map(|text| content_hash(text))
            .collect();
        assert_eq!(hashes.len(), 6);
        Ok(())
    }
    fn flow_list(keys: &[&str]) -> Vec<Value> {
        let mut nodes = vec![
            json!({"key":"panel","kind":"group","bounds":[0,0,100,0],"layout":{"gap":2},
                   "children":keys}),
            json!({"key":"bg","kind":"rect","parent":"panel","order":-1,
                   "layout":{"position":"absolute","left":0,"top":0,"right":0,"bottom":0}}),
        ];
        nodes.extend(keys.iter().map(|key| {
            json!({"key":key,"kind":"rect","parent":"panel","input":true,"layout":{"height":10}})
        }));
        nodes
    }
    fn row_tops(scene: &InteractiveScene, keys: &[&str]) -> Vec<f32> {
        keys.iter()
            .map(|key| {
                let index = scene.nodes.iter().position(|n| n.definition.key == *key);
                index.map_or(f32::NAN, |index| scene.geometry(index)[1])
            })
            .collect()
    }
    #[test]
    fn children_list_sets_flow_order_for_inserts_and_resorts() -> Result<()> {
        let mut scene = InteractiveScene::new();
        scene.apply(&flow_list(&["a", "b", "c"]))?;
        assert_eq!(row_tops(&scene, &["a", "b", "c"]), [0.0, 12.0, 24.0]);
        // Appended to the array, listed second: it flows second.
        let mut inserted = flow_list(&["a", "b", "c"]);
        inserted[0]["children"] = json!(["a", "new", "b", "c"]);
        inserted.push(
            json!({"key":"new","kind":"rect","parent":"panel","input":true,
                             "layout":{"height":10}}),
        );
        scene.apply(&inserted)?;
        assert_eq!(
            row_tops(&scene, &["a", "new", "b", "c"]),
            [0.0, 12.0, 24.0, 36.0]
        );
        // Same array, reversed list: rows re-sort without touching the leaves.
        inserted[0]["children"] = json!(["c", "b", "new", "a"]);
        scene.apply(&inserted)?;
        assert_eq!(
            row_tops(&scene, &["c", "b", "new", "a"]),
            [0.0, 12.0, 24.0, 36.0]
        );
        assert_eq!(
            scene.input_keys(),
            ["c", "b", "new", "a"],
            "Tab follows flow order"
        );
        Ok(())
    }
    #[test]
    fn children_list_must_match_the_flow_children_exactly() {
        let mut scene = InteractiveScene::new();
        let reject = |scene: &mut InteractiveScene, nodes: Vec<Value>, needle: &str| {
            let error = scene.apply(&nodes).expect_err("rejected").to_string();
            assert!(error.contains(needle), "{error}");
        };
        let mut missing = flow_list(&["a", "b"]);
        missing[0]["children"] = json!(["a"]);
        reject(&mut scene, missing, "lists 1 of its 2");
        let mut extra = flow_list(&["a", "b"]);
        extra[0]["children"] = json!(["a", "b", "ghost"]);
        reject(&mut scene, extra, "not one of its flow children");
        let mut twice = flow_list(&["a", "b"]);
        twice[0]["children"] = json!(["a", "a"]);
        reject(&mut scene, twice, "twice");
        let mut background = flow_list(&["a"]);
        background[0]["children"] = json!(["a", "bg"]);
        reject(&mut scene, background, "not one of its flow children");
        let mut grown = flow_list(&["a", "b"]);
        grown.push(json!({"key":"c","kind":"rect","parent":"panel","layout":{"height":10}}));
        reject(&mut scene, grown, "lists 2 of its 3");
        let mut stranger = flow_list(&["a"]);
        stranger.push(json!({"key":"x","kind":"rect","bounds":[0,0,5,5]}));
        stranger[0]["children"] = json!(["a", "x"]);
        reject(&mut scene, stranger, "not one of its flow children");
        let mut unstyled = flow_list(&[]);
        unstyled[0]["layout"] = Value::Null;
        reject(&mut scene, unstyled, "needs a laid-out group");
        assert!(
            scene.apply(&flow_list(&["a", "b"])).is_ok(),
            "absolute backgrounds stay out of the list"
        );
    }
    fn scroll_panel(rows: usize, hint: Option<Value>) -> Vec<Value> {
        let mut list = json!({"key":"list","kind":"group","parent":"panel",
                              "layout":{"overflow":"scroll","grow":1}});
        if let Some(hint) = hint {
            list["scroll"] = hint;
        }
        let mut nodes = vec![
            json!({"key":"panel","kind":"group","bounds":[0,0,100,100],"layout":{}}),
            list,
        ];
        nodes.extend((0..rows).map(|i| {
            json!({"key":format!("r{i}"),"kind":"rect","parent":"list","input":true,
                   "layout":{"height":30}})
        }));
        nodes
    }
    #[test]
    fn laid_out_images_size_from_layout_without_bounds() -> Result<()> {
        let pixel = |key: &str, layout: Value| {
            json!({"key":key,"kind":"image","parent":"row","layout":layout,
                   "image":{"width":2,"height":1,"rgba":[0,0,0,255,255,255,255,255]}})
        };
        let mut scene = InteractiveScene::new();
        scene.apply(&[
            json!({"key":"row","kind":"group","layout":{"direction":"row","gap":4}}),
            pixel("natural", json!({})),
            pixel("wide", json!({"width":40})),
            pixel("short", json!({"height":10})),
            pixel("both", json!({"width":30,"height":30})),
        ])?;
        let size = |index: usize| {
            let [_, _, w, h] = scene.geometry(index);
            (w, h)
        };
        assert_eq!(size(1), (2.0, 1.0));
        assert_eq!(size(2), (40.0, 20.0));
        assert_eq!(size(3), (20.0, 10.0));
        assert_eq!(size(4), (30.0, 30.0));
        assert!(
            InteractiveScene::new()
                .apply(&[json!({"key":"i","kind":"image",
                    "image":{"width":1,"height":1,"rgba":[0,0,0,255]}})])
                .is_err(),
            "an image outside layout still needs bounds"
        );
        Ok(())
    }
    #[test]
    fn tab_scrolls_the_focused_row_into_view() -> Result<()> {
        let mut scene = InteractiveScene::new();
        scene.enable_focus();
        scene.apply(&scroll_panel(6, None))?;
        for _ in 0..3 {
            scene.focus_cycle(false);
        }
        assert_eq!(scene.focused(), Some("r2"));
        assert_eq!(scene.scroll_offset(1), 0.0, "r2 ends at 90 inside 100");
        scene.focus_cycle(false);
        assert_eq!(
            scene.scroll_offset(1),
            20.0,
            "r3 ends at 120, bottom-aligned"
        );
        scene.focus_cycle(false);
        scene.focus_cycle(false);
        assert_eq!(scene.focused(), Some("r5"));
        assert_eq!(scene.scroll_offset(1), 80.0);
        scene.focus_cycle(true);
        scene.focus_cycle(true);
        scene.focus_cycle(true);
        assert_eq!(scene.focused(), Some("r2"));
        assert_eq!(scene.scroll_offset(1), 60.0, "top-aligned going back");
        Ok(())
    }
    #[test]
    fn tab_reveals_through_nested_scroll_containers() -> Result<()> {
        let mut nodes = vec![
            json!({"key":"panel","kind":"group","bounds":[0,0,100,100],"layout":{}}),
            json!({"key":"outer","kind":"group","parent":"panel",
                   "layout":{"overflow":"scroll","grow":1}}),
            json!({"key":"header","kind":"rect","parent":"outer","layout":{"height":30}}),
            json!({"key":"inner","kind":"group","parent":"outer",
                   "layout":{"overflow":"scroll","height":60}}),
            json!({"key":"footer","kind":"rect","parent":"outer","layout":{"height":100}}),
        ];
        nodes.extend((0..6).map(|i| {
            json!({"key":format!("r{i}"),"kind":"rect","parent":"inner","input":true,
                   "layout":{"height":30}})
        }));
        let mut scene = InteractiveScene::new();
        scene.enable_focus();
        scene.apply(&nodes)?;
        for _ in 0..3 {
            scene.focus_cycle(false);
        }
        assert_eq!(scene.focused(), Some("r2"));
        assert_eq!(scene.scroll_offset(3), 30.0);
        assert_eq!(
            scene.scroll_offset(1),
            0.0,
            "r2 sits at 30 + 60 - 30 in the outer list, already visible"
        );
        for _ in 0..3 {
            scene.focus_cycle(false);
        }
        assert_eq!(scene.focused(), Some("r5"));
        assert_eq!(scene.scroll_offset(3), 120.0);
        assert_eq!(scene.scroll_offset(1), 0.0);
        Ok(())
    }
    #[test]
    fn scroll_hints_apply_once_per_change() -> Result<()> {
        let hint = |to: Value, id: u64| scroll_panel(6, Some(json!({"to":to,"id":id})));
        let mut scene = InteractiveScene::new();
        scene.apply(&hint(json!("bottom"), 1))?;
        assert_eq!(scene.scroll_offset(1), 80.0);
        assert!(scene.scroll_to("list", 30.0));
        scene.apply(&hint(json!("bottom"), 1))?;
        assert_eq!(
            scene.scroll_offset(1),
            30.0,
            "an unchanged hint is not reapplied"
        );
        scene.apply(&hint(json!("page_down"), 2))?;
        assert_eq!(scene.scroll_offset(1), 80.0, "30 + 52 clamps to 80");
        scene.apply(&hint(json!("page_up"), 3))?;
        assert_eq!(scene.scroll_offset(1), 28.0);
        scene.apply(&hint(json!("top"), 4))?;
        assert_eq!(scene.scroll_offset(1), 0.0);
        scene.apply(&scroll_panel(
            6,
            Some(json!({"to":"offset","pixels":45,"id":0})),
        ))?;
        assert_eq!(scene.scroll_offset(1), 45.0);
        scene.apply(&scroll_panel(6, None))?;
        assert_eq!(
            scene.scroll_offset(1),
            45.0,
            "dropping the hint keeps the offset"
        );
        let mut fresh = InteractiveScene::new();
        fresh.apply(&scroll_panel(6, Some(json!({"to":"bottom"}))))?;
        assert_eq!(
            fresh.scroll_offset(1),
            80.0,
            "a new container takes its hint"
        );
        Ok(())
    }
    #[test]
    fn scroll_hints_and_offsets_reject_bad_targets() -> Result<()> {
        let mut scene = InteractiveScene::new();
        let mut nodes = scroll_panel(2, None);
        nodes[0]["scroll"] = json!({"to":"top"});
        assert!(
            scene.apply(&nodes).is_err(),
            "only scrolling groups take a hint"
        );
        assert!(
            scene
                .apply(&scroll_panel(2, Some(json!({"to":"sideways"}))))
                .is_err()
        );
        scene.apply(&scroll_panel(6, None))?;
        assert!(!scene.scroll_to("panel", 10.0));
        assert!(!scene.scroll_to("missing", 10.0));
        assert!(!scene.scroll_to("list", f32::NAN));
        Ok(())
    }
    #[test]
    fn scrolling_container_clips_shifts_and_hit_tests_its_rows() -> Result<()> {
        let nodes = |rows: usize| {
            let mut nodes = vec![
                json!({"key":"panel","kind":"group","bounds":[0,0,100,100],"layout":{}}),
                json!({"key":"list","kind":"group","parent":"panel",
                       "layout":{"overflow":"scroll","grow":1}}),
            ];
            nodes.extend((0..rows).map(|i| {
                json!({"key":format!("r{i}"),"kind":"rect","parent":"list","input":true,
                       "layout":{"height":30}})
            }));
            nodes
        };
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes(6))?;
        let first_quad_y = |scene: &InteractiveScene| -> Result<f32> {
            let quads = scene
                .scene()?
                .quads(Bounds::new(0.0, -500.0, 1000.0, 2000.0));
            Ok(quads.first().map_or(f32::NAN, |q| q.bounds.y))
        };
        assert_eq!(scene.input_at(10.0, 10.0).as_deref(), Some("r0"));
        assert!(scene.scroll(10.0, 10.0, 30.0));
        assert_eq!(scene.input_at(10.0, 10.0).as_deref(), Some("r1"));
        assert_eq!(first_quad_y(&scene)?, 0.0, "row 0 is clipped away");
        assert_eq!(scene.input_at(10.0, 150.0), None, "below the viewport");
        assert!(scene.scroll(10.0, 10.0, 1000.0));
        assert_eq!(
            scene.scroll_offset(1),
            80.0,
            "clamped to content minus viewport"
        );
        assert!(!scene.scroll(10.0, 10.0, 5.0), "already at the end");
        assert!(scene.scroll(10.0, 10.0, -1000.0));
        assert_eq!(scene.scroll_offset(1), 0.0);
        assert!(!scene.scroll(10.0, 150.0, 10.0), "outside the container");
        scene.scroll(10.0, 10.0, 80.0);
        scene.apply(&nodes(4))?;
        assert_eq!(
            scene.scroll_offset(1),
            20.0,
            "patch clamps to the shorter content"
        );
        scene.apply(&nodes(2))?;
        assert_eq!(
            scene.scroll_offset(1),
            0.0,
            "content that fits does not scroll"
        );
        Ok(())
    }
    #[test]
    fn nested_scroll_hands_the_wheel_outward_and_intersects_clips() -> Result<()> {
        let row = |key: &str, parent: &str| {
            json!({"key":key,"kind":"rect","parent":parent,"input":true,
                   "color":[1,1,1,1],"layout":{"height":30}})
        };
        let mut nodes = vec![
            json!({"key":"outer","kind":"group","bounds":[0,0,100,100],
                   "layout":{"overflow":"scroll"}}),
            json!({"key":"inner","kind":"group","parent":"outer","order":0,
                   "layout":{"overflow":"scroll","height":60}}),
        ];
        nodes.extend((0..4).map(|i| row(&format!("i{i}"), "inner")));
        nodes.extend((0..3).map(|i| {
            let mut node = row(&format!("o{i}"), "outer");
            node["order"] = json!(i + 1);
            node
        }));
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        assert!(scene.scroll(10.0, 10.0, 100.0));
        assert_eq!(
            scene.scroll_offset(1),
            60.0,
            "the inner container moves first"
        );
        assert_eq!(scene.scroll_offset(0), 0.0);
        assert_eq!(scene.input_at(10.0, 10.0).as_deref(), Some("i2"));
        assert!(scene.scroll(10.0, 10.0, 10.0));
        assert_eq!(
            scene.scroll_offset(0),
            10.0,
            "an exhausted inner hands over"
        );
        assert_eq!(scene.input_at(10.0, 5.0).as_deref(), Some("i2"));
        assert_eq!(scene.input_at(10.0, 55.0).as_deref(), Some("o0"));
        assert!(scene.scroll(10.0, 55.0, 1000.0));
        assert_eq!(scene.scroll_offset(0), 50.0);
        assert_eq!(scene.input_at(10.0, 5.0).as_deref(), Some("i3"));
        assert_eq!(scene.input_at(10.0, 15.0).as_deref(), Some("o0"));
        let quads = scene
            .scene()?
            .quads(Bounds::new(-500.0, -500.0, 1000.0, 1000.0));
        assert!(
            quads
                .iter()
                .all(|q| q.bounds.y >= 0.0 && q.bounds.y + q.bounds.height <= 100.0),
            "inner rows stay inside the outer viewport"
        );
        Ok(())
    }
    #[test]
    fn text_overflow_reaches_the_label() -> Result<()> {
        let overflow_of = |value: Value| -> Result<Overflow> {
            let mut scene = InteractiveScene::new();
            let mut node = json!({"key":"t","kind":"text","bounds":[0,0,40,20],"text":"long"});
            if !value.is_null() {
                node["overflow"] = value;
            }
            scene.apply(&[node])?;
            let ops = scene
                .scene()?
                .paint_ops(Bounds::new(0.0, 0.0, 100.0, 100.0));
            match ops.as_slice() {
                [crate::scene::PaintOp::Text(label)] => Ok(label.overflow),
                other => anyhow::bail!("expected one text op, got {other:?}"),
            }
        };
        assert_eq!(overflow_of(Value::Null)?, Overflow::Clip);
        assert_eq!(overflow_of(json!("wrap"))?, Overflow::Wrap);
        assert_eq!(overflow_of(json!("ellipsis"))?, Overflow::Ellipsis);
        assert!(overflow_of(json!("fade")).is_err());
        Ok(())
    }
    #[test]
    fn equal_targets_and_label_only_changes_preserve_progress() -> Result<()> {
        let mut scene = InteractiveScene::new();
        let mut nodes = button();
        nodes.push(json!({"key":"label","kind":"text","bounds":[8,8,80,24],"text":"Off"}));
        scene.apply(&nodes)?;
        nodes[0]["state"] = json!("on");
        scene.apply(&nodes)?;
        scene.advance(Seconds::new(0.05)?);
        let middle = first(&scene).color;
        nodes[1]["text"] = json!("On");
        scene.apply(&nodes)?;
        assert_eq!(first(&scene).color, middle);
        scene.advance(Seconds::new(0.05)?);
        assert!(!scene.is_active());
        assert_eq!(first(&scene).color, [0.3, 0.6, 0.9, 1.0]);
        Ok(())
    }
    #[test]
    fn hit_testing_uses_animated_ancestors_and_painter_order() -> Result<()> {
        let mut nodes = button();
        nodes[0]["parent"] = json!("outer");
        nodes.push(json!({"key":"outer","kind":"group","offset":[50,60]}));
        nodes.push(
            json!({"key":"front","kind":"rect","bounds":[60,70,20,20],"input":true,"order":1}),
        );
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        assert_eq!(scene.input_at(55.0, 65.0).as_deref(), Some("button"));
        assert_eq!(scene.input_at(65.0, 75.0).as_deref(), Some("front"));
        assert_eq!(scene.input_at(5.0, 5.0), None);
        nodes[1]["offset"] = json!([150, 60]);
        nodes[1]["transition_ms"] = json!(100);
        scene.apply(&nodes)?;
        scene.advance(Seconds::new(0.05)?);
        assert_eq!(scene.input_at(105.0, 65.0).as_deref(), Some("button"));
        assert_eq!(scene.input_at(55.0, 65.0), None);
        Ok(())
    }
    #[test]
    fn pointer_drag_keeps_its_pressed_target_outside_the_hit_box() -> Result<()> {
        let mut scene = InteractiveScene::new();
        scene.apply(&button())?;
        scene.pointer(PointerKind::Press, 20.0, 20.0);
        let events = scene.pointer(PointerKind::Move, 200.0, 200.0);
        assert!(
            events
                .iter()
                .any(|event| event.key == "button" && event.event == "drag")
        );
        let events = scene.pointer(PointerKind::Release, 200.0, 200.0);
        assert!(events.iter().any(|event| event.event == "release"));
        assert!(!events.iter().any(|event| event.event == "activate"));
        assert!(
            !scene
                .pointer(PointerKind::Move, 10.0, 10.0)
                .iter()
                .any(|event| event.event == "drag")
        );
        Ok(())
    }

    #[test]
    fn clipboard_selection_requires_a_bounded_input_node() -> Result<()> {
        let mut nodes = button();
        nodes[0]["clipboard_text"] = json!("selected λ");
        validate_nodes(&nodes)?;
        nodes[0]["input"] = json!(false);
        assert!(validate_nodes(&nodes).is_err());
        nodes[0]["input"] = json!(true);
        nodes[0]["clipboard_text"] = json!("x".repeat(crate::clipboard::MAX_PASTE_BYTES + 1));
        assert!(validate_nodes(&nodes).is_err());
        Ok(())
    }

    #[test]
    fn removed_target_and_pointer_leave_cancel_activation() -> Result<()> {
        let mut scene = InteractiveScene::new();
        scene.apply(&button())?;
        scene.pointer(PointerKind::Press, 20.0, 20.0);
        scene.apply(&[])?;
        scene.apply(&button())?;
        assert!(
            !scene
                .pointer(PointerKind::Release, 20.0, 20.0)
                .iter()
                .any(|e| e.event == "activate")
        );
        scene.pointer(PointerKind::Press, 20.0, 20.0);
        assert!(
            scene
                .pointer(PointerKind::Leave, 0.0, 0.0)
                .iter()
                .any(|e| e.event == "cancel")
        );
        assert!(
            !scene
                .pointer(PointerKind::Release, 20.0, 20.0)
                .iter()
                .any(|e| e.event == "activate")
        );
        Ok(())
    }
    #[test]
    fn hierarchy_validation_is_atomic_and_optional_extensions_are_ignored() -> Result<()> {
        let mut scene = InteractiveScene::new();
        let nodes = button();
        scene.apply(&nodes)?;
        scene.take_damage();
        let before = first(&scene);
        let mut bad = nodes.clone();
        bad.push(bad[0].clone());
        assert!(scene.apply(&bad).is_err());
        bad = nodes.clone();
        bad[0]["parent"] = json!("missing");
        assert!(scene.apply(&bad).is_err());
        bad = vec![
            json!({"key":"a","kind":"group","parent":"b"}),
            json!({"key":"b","kind":"group","parent":"a"}),
        ];
        assert!(scene.apply(&bad).is_err());
        bad = nodes.clone();
        bad[0]["bounds"] = json!([0, 0, -1, 2]);
        assert!(scene.apply(&bad).is_err());
        assert_eq!(first(&scene), before);
        assert!(!scene.take_damage());
        bad = nodes;
        bad[0]["future_hint"] = json!(true);
        assert!(!scene.apply(&bad)?);
        Ok(())
    }
    #[test]
    fn property_durations_are_independent() -> Result<()> {
        let mut nodes = button();
        nodes[0]["transitions"] = json!({"color":200,"offset":50});
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        nodes[0]["state"] = json!("on");
        scene.apply(&nodes)?;
        scene.pointer(PointerKind::Press, 20.0, 20.0);
        scene.advance(Seconds::new(0.05)?);
        assert_eq!(first(&scene).bounds.y, 4.0);
        assert_ne!(first(&scene).color, [0.3, 0.6, 0.9, 1.0]);
        assert!(scene.is_active());
        scene.advance(Seconds::new(0.15)?);
        assert!(!scene.is_active());
        Ok(())
    }
    fn image_node() -> Value {
        json!({"key":"icon","kind":"image","bounds":[0,0,16,16],"image":{"width":1,"height":1,"rgba":[255,0,0,128]}})
    }
    #[test]
    fn images_validate_atomically_and_reuse_native_assets() -> Result<()> {
        let mut scene = InteractiveScene::new();
        let mut node = image_node();
        scene.apply(&[node.clone()])?;
        scene.take_damage();
        let original = scene.nodes[0].image.as_ref().expect("image").id();
        assert!(!scene.apply(&[node.clone()])?);
        node["offset"] = json!([4, 8]);
        scene.apply(&[node.clone()])?;
        assert_eq!(original, scene.nodes[0].image.as_ref().expect("image").id());
        let mut other = node.clone();
        other["key"] = json!("copy");
        scene.apply(&[node.clone(), other])?;
        assert_eq!(original, scene.nodes[1].image.as_ref().expect("image").id());
        scene.take_damage();
        for (field, value) in [
            ("width", json!(0)),
            ("width", json!(257)),
            ("width", json!(u32::MAX)),
            ("rgba", json!([255, 0, 0])),
            ("rgba", json!([256, 0, 0, 255])),
        ] {
            let mut bad = node.clone();
            bad["image"][field] = value;
            assert!(scene.apply(&[bad]).is_err());
            assert_eq!(scene.nodes.len(), 2);
            assert_eq!(original, scene.nodes[0].image.as_ref().expect("image").id());
            assert!(!scene.take_damage());
        }
        for bad in [
            json!({"key":"x","kind":"image","bounds":[0,0,2,2]}),
            json!({"key":"x","kind":"rect","image":null}),
            json!({"key":"x","kind":"text","image":{"width":1,"height":1,"rgba":[0,0,0,0]}}),
        ] {
            assert!(scene.apply(&[bad]).is_err());
        }
        node["image"]["future"] = json!(true);
        validate_nodes(&[node])?;
        Ok(())
    }
    #[test]
    fn decoded_images_have_an_aggregate_budget() {
        let pixels = vec![0u8; 256 * 256 * 4];
        let nodes:Vec<_>=(0..5).map(|i|json!({"key":format!("image-{i}"),"kind":"image","bounds":[0,0,1,1],"image":{"width":256,"height":256,"rgba":pixels}})).collect();
        assert!(validate_nodes(&nodes[..4]).is_ok());
        assert!(validate_nodes(&nodes).is_err());
    }
    #[test]
    fn unique_image_limit_matches_native_scene_budget() -> Result<()> {
        let mut nodes:Vec<_>=(0..129).map(|i|json!({"key":format!("icon-{i}"),"kind":"image","bounds":[0,0,1,1],"image":{"width":1,"height":1,"rgba":[i,0,0,255]}})).collect();
        assert!(validate_nodes(&nodes).is_err());
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes[..128])?;
        scene.scene()?;
        assert!(scene.apply(&nodes).is_err());
        assert_eq!(scene.nodes.len(), 128);
        for node in &mut nodes {
            node["image"]["rgba"] = json!([0, 0, 0, 255]);
        }
        scene.apply(&nodes)?;
        scene.scene()?;
        assert_eq!(scene.nodes.len(), 129);
        Ok(())
    }
    fn region_scene(extra: Vec<Value>) -> Result<InteractiveScene> {
        let mut nodes = vec![
            json!({"key":"a","kind":"rect","bounds":[10,10,40,20],"input":true}),
            json!({"key":"b","kind":"rect","bounds":[60,10,30,20],"input":true}),
            json!({"key":"decor","kind":"rect","bounds":[0,0,200,40]}),
        ];
        nodes.extend(extra);
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        Ok(scene)
    }
    #[test]
    fn input_rects_cover_input_nodes_and_not_decoration() -> Result<()> {
        let scene = region_scene(Vec::new())?;
        assert_eq!(
            scene.input_rects(),
            vec![[10.0, 10.0, 40.0, 20.0], [60.0, 10.0, 30.0, 20.0]]
        );
        Ok(())
    }
    #[test]
    fn block_adds_a_rect_and_none_removes_the_node() -> Result<()> {
        let scene = region_scene(vec![
            json!({"key":"shield","kind":"rect","bounds":[100,0,20,40],"input":"block"}),
            json!({"key":"ghost","kind":"rect","bounds":[130,0,20,40],"input":"none"}),
            json!({"key":"plain","kind":"rect","bounds":[160,0,20,40],"input":"auto"}),
            json!({"key":"off","kind":"rect","bounds":[180,0,20,40],"input":false}),
        ])?;
        let rects = scene.input_rects();
        assert!(rects.contains(&[100.0, 0.0, 20.0, 40.0]));
        assert_eq!(rects.len(), 3);
        assert_eq!(scene.input_at(105.0, 5.0), None, "block reports no node");
        Ok(())
    }
    #[test]
    fn text_colours_are_encoded_from_linear_with_alpha_unchanged() -> Result<()> {
        let mut scene = InteractiveScene::new();
        scene.apply(&[
            json!({"key":"t","kind":"text","bounds":[0,0,90,20],"text":"x",
            "color":[0.5, 0, 1, 0.5]}),
        ])?;
        let operations = scene
            .scene()?
            .paint_ops(Bounds::new(0.0, 0.0, 100.0, 100.0));
        let [crate::scene::PaintOp::Text(label)] = operations.as_slice() else {
            panic!("expected one label")
        };
        assert_eq!(label.color, [188, 0, 255, 128]);
        Ok(())
    }
    fn blob_of(scene: &Scene) -> Option<Arc<Blob>> {
        let view = Bounds::new(0.0, 0.0, 1000.0, 1000.0);
        scene.paint_ops(view).into_iter().find_map(|op| match op {
            crate::scene::PaintOp::Blob { blob, .. } => Some(blob),
            _ => None,
        })
    }
    #[test]
    fn blob_rects_from_rust_join_the_declared_ones_and_survive_patches() -> Result<()> {
        let mut nodes = vec![
            json!({"key":"frame","kind":"blob","bounds":[0,0,400,300],"color":[1,0,0,1],
                "smoothing":20,"frame":{"inner":[8,8,384,284],"radius":17},
                "rects":[{"bounds":[10,10,20,20],"radius":4}]}),
            json!({"key":"box","kind":"rect","bounds":[0,0,5,5]}),
        ];
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        scene.take_damage();
        let popup = ([100.0, 0.0, 50.0, 60.0], 12.0);
        assert!(!scene.set_blob_rects("absent", &[popup]));
        assert!(!scene.set_blob_rects("box", &[popup]));
        assert!(!scene.take_damage());
        assert!(scene.set_blob_rects("frame", &[popup, ([f32::NAN; 4], 0.0)]));
        assert!(scene.take_damage());
        assert!(scene.set_blob_rects("frame", &[popup]));
        assert!(!scene.take_damage(), "the same rects change nothing");
        nodes[0]["smoothing"] = json!(10);
        scene.apply(&nodes)?;
        scene.set_scale(2);
        let blob = blob_of(&scene.scene()?).expect("blob");
        assert_eq!(blob.spec.smoothing, 20.0);
        let rects: Vec<_> = blob.spec.rects.iter().map(|rect| rect.bounds).collect();
        assert_eq!(
            rects,
            [[20.0, 20.0, 40.0, 40.0], [200.0, 0.0, 100.0, 120.0]]
        );
        assert!(scene.set_blob_rects("frame", &[]));
        let blob = blob_of(&scene.scene()?).expect("blob");
        assert_eq!(blob.spec.rects.len(), 1, "the declared rect stays");
        assert!(scene.set_blob_rects("frame", &[popup; MAX_BLOB_RECTS + 4]));
        let blob = blob_of(&scene.scene()?).expect("blob");
        assert_eq!(blob.spec.rects.len(), 1 + MAX_BLOB_RECTS);
        nodes[0]["rects"] = json!([{"bounds":[0,0,-1,0]}]);
        assert!(reason(&nodes).contains("node frame: invalid blob rect"));
        nodes[0]["rects"] = json!([]);
        nodes[0]["bounds"] = json!([0, 0, 0, 0]);
        assert!(reason(&nodes).contains("bounds must be positive"));
        Ok(())
    }
    #[test]
    fn radial_gradients_parse_beside_linear_ones() -> Result<()> {
        use crate::shape_render::GradientKind;
        let rect = |gradient: Value| -> Result<Option<Gradient>> {
            let mut scene = InteractiveScene::new();
            scene.apply(&[
                json!({"key":"r","kind":"rect","bounds":[0,0,40,20],"gradient":gradient}),
            ])?;
            Ok(scene.nodes[0].definition.gradient.clone())
        };
        let stops = json!([[0, [1, 1, 1, 1]], [1, [1, 1, 1, 0]]]);
        let kind = |gradient: Option<Gradient>| gradient.map(|g| g.kind);
        assert_eq!(
            kind(rect(json!({"kind":"radial","stops":stops}))?),
            Some(GradientKind::Radial)
        );
        assert_eq!(
            kind(rect(json!({"angle":90,"stops":stops}))?),
            Some(GradientKind::Linear)
        );
        assert!(rect(json!({"kind":"conic","stops":stops})).is_err());
        assert!(rect(json!({"kind":"radial","stops":[]})).is_err());
        Ok(())
    }
    #[test]
    fn an_offset_follows_its_named_curve() -> Result<()> {
        for (easing, halfway) in [("linear", 50.0), ("out_cubic", 87.5), ("in_cubic", 12.5)] {
            let node = |x: f32| {
                vec![
                    json!({"key":"a","kind":"rect","bounds":[0,0,10,10],"offset":[x,0],
                    "transitions":{"offset":100,"easing":easing}}),
                ]
            };
            let mut scene = InteractiveScene::new();
            scene.apply(&node(0.0))?;
            scene.apply(&node(100.0))?;
            scene.advance(Seconds::new(0.05)?);
            assert_eq!(scene.node_rect("a"), Some([halfway, 0.0, 10.0, 10.0]));
            assert_eq!(
                scene.within("a", (f64::from(halfway) + 5.0, 20.0)),
                Some([0.5, 2.0])
            );
        }
        Ok(())
    }
    #[test]
    fn node_rect_follows_layout_offsets_and_scroll() -> Result<()> {
        let mut nodes = vec![
            json!({"key":"outer","kind":"group","offset":[5,7]}),
            json!({"key":"list","kind":"group","parent":"outer","bounds":[20,30,100,50],
                "layout":{"direction":"column","overflow":"scroll"}}),
        ];
        for i in 0..4 {
            nodes.push(json!({"key":format!("r{i}"),"kind":"rect","parent":"list",
                "layout":{"height":30}}));
        }
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        assert_eq!(scene.node_rect("list"), Some([25.0, 37.0, 100.0, 50.0]));
        assert_eq!(scene.node_rect("r1"), Some([25.0, 67.0, 100.0, 30.0]));
        assert!(scene.scroll_to("list", 10.0));
        assert_eq!(scene.node_rect("r1"), Some([25.0, 57.0, 100.0, 30.0]));
        assert_eq!(scene.node_rect("absent"), None);
        Ok(())
    }
    #[test]
    fn an_offset_scene_moves_under_a_fixed_clip_and_fades_as_one() -> Result<()> {
        use crate::scene::PaintOp;
        let mut scene = InteractiveScene::new();
        scene.apply(&[
            json!({"key":"a","kind":"rect","bounds":[0,0,40,40]}),
            json!({"key":"b","kind":"rect","bounds":[20,20,40,40]}),
        ])?;
        let view = Bounds::new(0.0, 0.0, 200.0, 200.0);
        let clip = Bounds::new(0.0, 0.0, 50.0, 50.0);
        let moved = scene.scene_offset_clip([10.4, 0.0], Some(clip), 1.0)?;
        let quads: Vec<_> = moved.quads(view).iter().map(|quad| quad.bounds).collect();
        assert_eq!(
            quads,
            [
                Bounds::new(10.0, 0.0, 40.0, 40.0),
                Bounds::new(30.0, 20.0, 20.0, 30.0)
            ]
        );
        let faded = scene.scene_offset_clip([0.0; 2], Some(clip), 0.5)?;
        let operations = faded.paint_ops(view);
        assert!(matches!(
            operations.as_slice(),
            [PaintOp::Fade { operations, .. }] if operations.len() == 2
        ));
        let hidden = scene.scene_offset_clip([0.0; 2], None, -1.0)?;
        assert!(hidden.paint_ops(view).is_empty());
        assert!(scene.scene_offset_clip([f32::NAN, 0.0], None, 1.0).is_err());
        assert_eq!(
            scene.scene()?.quads(view)[0].bounds.x,
            0.0,
            "nothing stays moved"
        );
        Ok(())
    }
    #[test]
    fn paths_rest_on_whole_pixels_and_move_between_them() -> Result<()> {
        use crate::scene::PaintOp;
        let offset = |scene: &InteractiveScene| -> Result<[f32; 2]> {
            let operations = scene
                .scene()?
                .paint_ops(Bounds::new(0.0, 0.0, 500.0, 500.0));
            match operations.as_slice() {
                [PaintOp::Path { offset, .. }] => Ok(*offset),
                _ => anyhow::bail!("expected one path"),
            }
        };
        let mut node = path_node("icon", line());
        node["bounds"] = json!([10.3, 20.6, 200, 100]);
        node["transition_ms"] = json!(100);
        let mut scene = InteractiveScene::new();
        scene.apply(std::slice::from_ref(&node))?;
        assert_eq!(offset(&scene)?, [10.0, 21.0]);
        node["offset"] = json!([10, 0]);
        scene.apply(&[node])?;
        scene.advance(Seconds::new(0.05)?);
        let halfway = offset(&scene)?;
        assert!((halfway[0] - 15.3).abs() < 0.01, "{halfway:?}");
        scene.advance(Seconds::new(0.05)?);
        assert_eq!(offset(&scene)?, [20.0, 21.0]);
        Ok(())
    }
    #[test]
    fn wheel_nodes_report_only_the_wheel() -> Result<()> {
        let mut scene = InteractiveScene::new();
        scene.apply(&[
            json!({"key":"back","kind":"rect","bounds":[0,0,100,100],"input":"wheel"}),
            json!({"key":"button","kind":"rect","bounds":[0,0,20,20],"input":true}),
        ])?;
        assert_eq!(scene.wheel_at(10.0, 10.0).as_deref(), Some("button"));
        assert_eq!(scene.wheel_at(50.0, 50.0).as_deref(), Some("back"));
        assert_eq!(scene.input_at(50.0, 50.0), None);
        assert!(scene.pointer(PointerKind::Move, 50.0, 50.0).is_empty());
        assert!(scene.input_rects().contains(&[0.0, 0.0, 100.0, 100.0]));
        Ok(())
    }
    #[test]
    fn input_modes_reject_unknown_names_and_block_on_paths() {
        assert!(validate_nodes(&[json!({"key":"a","kind":"rect","input":"maybe"})]).is_err());
        assert!(validate_nodes(&[json!({"key":"a","kind":"rect","input":"block"})]).is_ok());
        let path = path_node("p", json!({"commands":[["M",0,0],["L",9,9]],"stroke":{}}));
        let mut blocked = path.clone();
        blocked["input"] = json!("block");
        assert!(validate_nodes(&[blocked]).is_err());
        let mut none = path;
        none["input"] = json!("none");
        assert!(validate_nodes(&[none]).is_ok());
    }
    #[test]
    fn input_rects_follow_layout_offsets_and_scroll_clips() -> Result<()> {
        let mut nodes = vec![json!({"key":"list","kind":"group","bounds":[20,30,100,50],
                "layout":{"direction":"column","overflow":"scroll"}})];
        for i in 0..4 {
            nodes.push(json!({"key":format!("r{i}"),"kind":"rect","parent":"list",
                "input":true,"layout":{"height":30}}));
        }
        let mut scene = InteractiveScene::new();
        scene.apply(&nodes)?;
        let rects = scene.input_rects();
        assert_eq!(
            rects[0],
            [20.0, 30.0, 100.0, 50.0],
            "the scroller takes the wheel"
        );
        assert_eq!(rects[1], [20.0, 30.0, 100.0, 30.0]);
        assert_eq!(
            rects[2],
            [20.0, 60.0, 100.0, 20.0],
            "cut to the scroll clip"
        );
        assert_eq!(rects.len(), 3, "rows past the clip are outside the region");
        Ok(())
    }
}
