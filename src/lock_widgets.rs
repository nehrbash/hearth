//! Lock screen widgets, chosen and styled by the config root's `lock.json`.
//! Nothing here can affect authentication: every input is bounded, every
//! failure drops only its own widget, and [`apply`] falls back to the core
//! scene.

use crate::{
    hub_client::HubStream,
    interactive::InteractiveScene,
    mpris::{Action, ActionRequest, Capabilities, Metadata, PlaybackStatus, Player},
    session_lock::{
        Backdrop, CoreLayout, centered, core_layout, linear, load_backdrop, load_thumbnail,
        parse_hex, read_bounded, role_colors, rounded, token_colors,
    },
    weather::WeatherState,
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const MAX_CONFIG: u64 = 64 * 1024;
const MAX_NOTIFICATIONS: u64 = 4 * 1024 * 1024;
const MAX_SOURCE_IMAGE: u64 = 16 * 1024 * 1024;
const MAX_TEXT: usize = 160;
const MAX_ENTRIES: usize = 6;
const MAX_GROUPS: usize = 4;
const MAX_WALLPAPER: u64 = 64 * 1024 * 1024;
const AVATAR_PIXELS: u32 = 96;
/// Clear pixels around a round picture: a mipmapped image is not sampled to its very edge,
/// which would flatten a circle that touches it.
const ROUND_MARGIN: f32 = 6.0;
const ART_PIXELS: u32 = 256;
/// A narrower centre area keeps only the centre column.
const SIDE_COLUMNS_ABOVE: f32 = 1100.0;
const GAP: f32 = 12.0;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub clock: Clock,
    /// Widget names, top to bottom: `weather`, `media`, `notifications`,
    /// `resources`, `fetch`.
    pub left: Vec<String>,
    pub right: Vec<String>,
    pub avatar: Option<Avatar>,
    pub session: Vec<Session>,
    pub media: Media,
    pub notifications: Notifications,
    pub resources: ResourceOptions,
    pub fetch: FetchOptions,
    pub style: Style,
    pub icon_font: Option<String>,
    /// Glyphs of `icon_font` by use: `lock`, `previous`, `play`, `pause`, `next` and the
    /// `weather-` names of [`weather_icon`].
    pub icons: BTreeMap<String, String>,
    pub palette: Option<PaletteFile>,
    pub backdrop: BackdropOptions,
    /// Whether the lock arrives, leaves and drifts with animations.
    pub motion: bool,
    pub fingerprint: Option<FingerprintOptions>,
    pub on_lock: Vec<String>,
    pub on_unlock: Vec<String>,
}

/// A JSON file whose colours replace those of `tokens.json`.
#[derive(Clone, Debug, Deserialize)]
pub struct PaletteFile {
    /// May start with `~/` or `$XDG_STATE_HOME/`.
    pub file: String,
    /// The member that holds the colours.
    pub object: String,
    /// The file's colour name for each token name.
    pub colors: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct BackdropOptions {
    /// Shows the selected wallpaper, blurred.
    pub wallpaper: bool,
    /// A shader of the config root drawn over it.
    pub shader: Option<String>,
    pub images: Vec<String>,
    pub params: Vec<f32>,
    pub fps: f32,
    /// How long the shader's `progress` takes from 0 to 1.
    pub arrival_ms: f32,
}

impl Default for BackdropOptions {
    fn default() -> Self {
        Self {
            wallpaper: false,
            shader: None,
            images: Vec::new(),
            params: Vec::new(),
            fps: 30.0,
            arrival_ms: 2200.0,
        }
    }
}

impl BackdropOptions {
    /// The `shader` member of the backdrop's shader node.
    pub fn shader_node(&self, motion: bool) -> Option<Value> {
        let name = self.shader.as_ref()?;
        let fps = if motion {
            self.fps.clamp(0.0, 60.0)
        } else {
            0.0
        };
        let mut node = json!({"name":name,"images":self.images,"params":self.params,"fps":fps});
        if motion {
            node["progress"] = json!({"from":0,"to":1,"easing":"out_cubic",
                "ms":self.arrival_ms.clamp(0.0, 10_000.0)});
        }
        Some(node)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Clock {
    pub twelve_hour: bool,
    /// Marks a twelve-hour clock `AM` or `PM`.
    pub meridiem: bool,
    pub font_family: Option<String>,
    pub letter_spacing: f32,
    /// Token names or `#rrggbb`.
    pub color: Option<String>,
    pub date_color: Option<String>,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            twelve_hour: false,
            meridiem: true,
            font_family: None,
            letter_spacing: 0.0,
            color: None,
            date_color: None,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Avatar {
    pub path: String,
    /// An asset of the config root drawn over the picture.
    pub frame: Option<String>,
    /// Draws a ringed seal around the picture.
    pub seal: bool,
    /// Turns a non-PNG picture into a PNG; `{input}` and `{output}` are
    /// replaced.
    pub converter: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Session {
    pub label: String,
    pub icon: Option<String>,
    pub command: Vec<String>,
    pub danger: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Media {
    /// The player shown when several run.
    pub player: Option<String>,
    pub art: bool,
}

/// How much of a notification the locked screen shows.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Show {
    #[default]
    Count,
    Apps,
    Summaries,
    Bodies,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Notifications {
    pub show: Show,
    /// The `--state` file of `hearth-notifications`.
    pub state: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ResourceOptions {
    pub disk: Option<String>,
    pub fahrenheit: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct FetchOptions {
    pub title: Option<String>,
    /// Token names drawn as colour boxes.
    pub swatches: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Style {
    pub panel: String,
    pub border: Option<String>,
    /// The token of an ornamental frame inside each card.
    pub frame: Option<String>,
    pub radius: f32,
    /// Differences by widget name.
    pub cards: BTreeMap<String, Card>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Card {
    pub radius: Option<f32>,
    pub frame: Option<bool>,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            panel: "surface".into(),
            border: None,
            frame: None,
            radius: 12.0,
            cards: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct FingerprintOptions {
    /// The PAM policy that runs `pam_fprintd`.
    pub service: String,
    #[serde(default = "default_tries")]
    pub max_tries: u32,
    /// Succeeds when a finger is enrolled; `{user}` is replaced. Empty means
    /// always try.
    #[serde(default)]
    pub available: Vec<String>,
}

fn default_tries() -> u32 {
    3
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let mut config: Self = serde_json::from_str(text).context("lock.json is malformed")?;
        config.left.truncate(MAX_ENTRIES);
        config.right.truncate(MAX_ENTRIES);
        config.session.truncate(MAX_ENTRIES);
        Ok(config)
    }

    /// `<root>/lock.json`, or no widgets at all on any problem.
    pub fn load(root: Option<&Path>) -> Self {
        let Some(root) = root else {
            return Self::default();
        };
        match read_bounded(&root.join("lock.json"), MAX_CONFIG) {
            Ok(Some(text)) => Self::parse(&text).unwrap_or_else(|error| {
                eprintln!("hearth-lock: {error:#}; no widgets");
                Self::default()
            }),
            Ok(None) => Self::default(),
            Err(error) => {
                eprintln!("hearth-lock: lock.json: {error:#}; no widgets");
                Self::default()
            }
        }
    }

    fn wants(&self, name: &str) -> bool {
        self.left.iter().chain(&self.right).any(|n| n == name)
    }
}

/// The colours of `<root>/tokens.json` under those of the configured palette file, sRGB by
/// token name. A palette file that cannot be used leaves the tokens.
pub fn colors(config: &Config, root: Option<&Path>) -> BTreeMap<String, [f32; 4]> {
    let mut colors = token_colors(root);
    if let Some(palette) = &config.palette {
        let theirs = expand(&palette.file)
            .context("HOME is unset")
            .and_then(|file| role_colors(&file, &palette.object, &palette.colors));
        match theirs {
            Ok(theirs) => colors.extend(theirs),
            Err(error) => eprintln!("hearth-lock: palette {}: {error:#}", palette.file),
        }
    }
    colors
}

/// Linear colours by token name.
#[derive(Clone, Debug, Default)]
pub struct Theme(BTreeMap<String, [f32; 4]>);

impl Theme {
    /// `colors` are sRGB, as [`crate::session_lock::token_colors`] returns.
    pub fn new(colors: BTreeMap<String, [f32; 4]>) -> Self {
        Self(colors.into_iter().map(|(k, v)| (k, linear(v))).collect())
    }

    fn get(&self, name: &str, fallback: [f32; 4]) -> [f32; 4] {
        self.0
            .get(name)
            .copied()
            .unwrap_or_else(|| linear(fallback))
    }

    /// The linear colour a config value names: a token or `#rrggbb[aa]`.
    pub fn color(&self, spec: &str) -> Option<[f32; 4]> {
        self.0
            .get(spec)
            .copied()
            .or_else(|| parse_hex(spec).map(linear))
    }

    fn surface(&self) -> [f32; 4] {
        self.get("surface", [0.106, 0.118, 0.149, 0.92])
    }
    fn raised(&self) -> [f32; 4] {
        self.get("surface-raised", [0.145, 0.161, 0.2, 1.0])
    }
    fn primary(&self) -> [f32; 4] {
        self.get("primary", [0.78, 0.682, 0.482, 1.0])
    }
    fn on_primary(&self) -> [f32; 4] {
        self.get("on-primary", [0.145, 0.118, 0.063, 1.0])
    }
    fn text(&self) -> [f32; 4] {
        self.get("text", [0.93, 0.89, 0.8, 1.0])
    }
    fn muted(&self) -> [f32; 4] {
        self.get("text-muted", [0.78, 0.765, 0.725, 1.0])
    }
    fn danger(&self) -> [f32; 4] {
        self.get("danger", [1.0, 0.706, 0.671, 1.0])
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Notes {
    pub count: usize,
    pub groups: Vec<Group>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Group {
    pub app: String,
    pub count: usize,
    pub lines: Vec<String>,
}

fn clip(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .take(MAX_TEXT)
        .collect()
}

fn strip_markup(text: &str) -> String {
    let mut inside = false;
    let plain: String = text
        .chars()
        .filter(|c| match c {
            '<' => {
                inside = true;
                false
            }
            '>' if inside => {
                inside = false;
                false
            }
            _ => !inside,
        })
        .collect();
    plain
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Reads a notification history, keeping no more text than `show` allows.
pub fn parse_notifications(text: &str, show: Show) -> Result<Notes> {
    #[derive(Deserialize)]
    struct Record {
        app_name: String,
        summary: String,
        body: String,
        closed_reason: Option<u32>,
        #[serde(default)]
        transient: bool,
    }
    #[derive(Deserialize)]
    struct Disk {
        records: Vec<Record>,
    }
    let disk: Disk = serde_json::from_str(text).context("Notification history is malformed")?;
    let mut notes = Notes::default();
    for record in disk.records {
        // Expired ones stay listed until dismissed.
        if record.transient || record.closed_reason.is_some_and(|reason| reason != 1) {
            continue;
        }
        notes.count += 1;
        if show == Show::Count {
            continue;
        }
        let app = clip(&record.app_name);
        let index = match notes.groups.iter().position(|g| g.app == app) {
            Some(index) => index,
            None if notes.groups.len() < MAX_GROUPS => {
                notes.groups.push(Group {
                    app,
                    ..Group::default()
                });
                notes.groups.len() - 1
            }
            None => continue,
        };
        let group = &mut notes.groups[index];
        group.count += 1;
        if group.lines.len() >= 3 {
            continue;
        }
        match show {
            Show::Summaries => group.lines.push(clip(&record.summary)),
            Show::Bodies => group.lines.push(clip(&format!(
                "{} {}",
                record.summary,
                strip_markup(&record.body)
            ))),
            Show::Count | Show::Apps => {}
        }
    }
    Ok(notes)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Resources {
    pub cpu: u8,
    pub temperature: Option<i32>,
    pub memory: u8,
    pub disk: u8,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Fetch {
    pub os: String,
    pub wm: String,
    pub user: String,
    pub uptime: String,
    pub battery: Option<String>,
}

/// Busy and total jiffies from `/proc/stat`.
pub fn parse_cpu(stat: &str) -> Option<(u64, u64)> {
    let mut fields = stat.lines().next()?.split_ascii_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let values: Vec<u64> = fields.take(8).filter_map(|f| f.parse().ok()).collect();
    if values.len() < 4 {
        return None;
    }
    let total = values.iter().fold(0u64, |a, b| a.saturating_add(*b));
    let idle = values[3].saturating_add(values.get(4).copied().unwrap_or(0));
    Some((total.saturating_sub(idle), total))
}

pub fn parse_memory(meminfo: &str) -> Option<u8> {
    let value = |name: &str| -> Option<u64> {
        meminfo
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?
            .split_ascii_whitespace()
            .next()?
            .parse()
            .ok()
    };
    let total = value("MemTotal")?;
    let available = value("MemAvailable")?;
    percent(total.saturating_sub(available), total)
}

fn percent(part: u64, whole: u64) -> Option<u8> {
    (whole > 0).then(|| (part.saturating_mul(100) / whole).min(100) as u8)
}

pub fn format_uptime(seconds: u64) -> String {
    let (days, hours, minutes) = (seconds / 86400, seconds / 3600 % 24, seconds / 60 % 60);
    match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, _) => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {hours}h {minutes}m"),
    }
}

pub fn parse_os_release(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .map(|name| clip(name.trim_matches('"')))
}

/// The preferred player, else the one playing, else the first.
pub fn choose_player<'a>(players: &'a [Player], preferred: Option<&str>) -> Option<&'a Player> {
    preferred
        .and_then(|wanted| {
            players
                .iter()
                .find(|p| p.identity.eq_ignore_ascii_case(wanted))
        })
        .or_else(|| {
            players
                .iter()
                .find(|p| p.playback_status == PlaybackStatus::Playing)
        })
        .or_else(|| players.first())
}

/// The radius of the circle [`round`] leaves in a picture `width` pixels wide.
fn round_radius(width: u32) -> f32 {
    let width = width as f32;
    width / 2.0 - ROUND_MARGIN.min(width / 8.0)
}

/// Clears the corners so a square picture reads as a circle.
fn round(mut pixels: Backdrop) -> Backdrop {
    let (w, h) = (pixels.width as f32, pixels.height as f32);
    let radius = round_radius(pixels.width.min(pixels.height));
    for (index, pixel) in pixels.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = (index as u32 % pixels.width) as f32 + 0.5 - w / 2.0;
        let y = (index as u32 / pixels.width) as f32 + 0.5 - h / 2.0;
        let coverage = (radius + 0.5 - (x * x + y * y).sqrt()).clamp(0.0, 1.0);
        pixel[3] = (f32::from(pixel[3]) * coverage) as u8;
    }
    pixels
}

/// The middle of `art` cut to a card of `width` x `height` with rounded corners.
fn card_art(art: &Backdrop, width: f32, height: f32, radius: f32) -> Backdrop {
    let columns = art.width.max(1);
    let scale = columns as f32 / width.max(1.0);
    let rows = ((height * scale) as u32).clamp(1, art.height.max(1));
    let skipped = (art.height.saturating_sub(rows) / 2) as usize * columns as usize * 4;
    let mut rgba: Vec<u8> = art
        .rgba
        .iter()
        .skip(skipped)
        .take(rows as usize * columns as usize * 4)
        .copied()
        .collect();
    let (w, h, r) = (columns as f32, rows as f32, radius * scale);
    for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = (index as u32 % columns) as f32 + 0.5 - w / 2.0;
        let y = (index as u32 / columns) as f32 + 0.5 - h / 2.0;
        let (dx, dy) = (x.abs() - (w / 2.0 - r), y.abs() - (h / 2.0 - r));
        if dx > 0.0 && dy > 0.0 {
            let coverage = (r + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0);
            pixel[3] = (f32::from(pixel[3]) * coverage) as u8;
        }
    }
    Backdrop {
        width: columns,
        height: rows,
        rgba,
    }
}

#[derive(Default)]
pub struct Data {
    pub weather: Option<WeatherState>,
    pub players: Vec<Player>,
    pub notes: Option<Notes>,
    pub resources: Option<Resources>,
    pub fetch: Option<Fetch>,
    pub avatar: Option<Backdrop>,
    pub art: Option<(String, Backdrop)>,
    /// Set once the avatar frame asset is decoded.
    pub frame: Option<String>,
}

pub enum Update {
    Weather(Option<WeatherState>),
    Players(Vec<Player>),
    Notes(Option<Notes>),
    Resources(Resources),
    Fetch(Fetch),
    Avatar(Backdrop),
    Art(String, Backdrop),
}

/// What of a player is drawn; its position moves constantly.
fn shown(p: &Player) -> (&str, &str, &Metadata, PlaybackStatus, &Capabilities) {
    (
        &p.name,
        &p.owner,
        &p.metadata,
        p.playback_status,
        &p.capabilities,
    )
}

fn replace<T: PartialEq>(slot: &mut T, value: T) -> bool {
    let changed = *slot != value;
    *slot = value;
    changed
}

impl Data {
    /// Stores an update, reporting whether anything drawn changed.
    pub fn apply(&mut self, update: Update) -> bool {
        match update {
            Update::Weather(weather) => replace(&mut self.weather, weather),
            Update::Players(players) => {
                let changed = !self.players.iter().map(shown).eq(players.iter().map(shown));
                self.players = players;
                changed
            }
            Update::Notes(notes) => replace(&mut self.notes, notes),
            Update::Resources(resources) => replace(&mut self.resources, Some(resources)),
            Update::Fetch(fetch) => replace(&mut self.fetch, Some(fetch)),
            Update::Avatar(pixels) => {
                self.avatar = Some(pixels);
                true
            }
            Update::Art(url, pixels) => {
                self.art = Some((url, pixels));
                true
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Click {
    Submit,
    Session(usize),
    Previous,
    PlayPause,
    Next,
}

pub fn click(key: &str) -> Option<Click> {
    match key {
        "submit" => Some(Click::Submit),
        "w-media-previous" => Some(Click::Previous),
        "w-media-play" => Some(Click::PlayPause),
        "w-media-next" => Some(Click::Next),
        _ => key
            .strip_prefix("w-session-")?
            .parse()
            .ok()
            .map(Click::Session),
    }
}

/// The request a media button sends to the shown player.
pub fn media_request(config: &Config, data: &Data, click: &Click) -> Option<ActionRequest> {
    let player = choose_player(&data.players, config.media.player.as_deref())?;
    let action = match click {
        Click::Previous => Action::Previous,
        Click::PlayPause => Action::PlayPause,
        Click::Next => Action::Next,
        Click::Submit | Click::Session(_) => return None,
    };
    Some(ActionRequest {
        name: player.name.clone(),
        owner: player.owner.clone(),
        action,
    })
}

struct Look<'a> {
    config: &'a Config,
    data: &'a Data,
    theme: &'a Theme,
    core: CoreLayout,
}

impl Look<'_> {
    /// The icon font and its glyph for a use, when the config gives both.
    fn icon(&self, name: &str) -> Option<(&str, &str)> {
        self.config
            .icon_font
            .as_deref()
            .zip(self.config.icons.get(name).map(String::as_str))
    }

    fn radius(&self, name: &str) -> f32 {
        let style = &self.config.style;
        let radius = style.cards.get(name).and_then(|card| card.radius);
        radius.unwrap_or(style.radius)
    }
}

fn faded(color: [f32; 4], alpha: f32) -> [f32; 4] {
    [color[0], color[1], color[2], color[3] * alpha]
}

fn mixed(mut color: [f32; 4], to: [f32; 4], amount: f32) -> [f32; 4] {
    for (slot, to) in color.iter_mut().zip(to).take(3) {
        *slot += (to - *slot) * amount;
    }
    color
}

fn text(
    key: String,
    parent: &str,
    bounds: [f32; 4],
    content: &str,
    size: f32,
    color: [f32; 4],
) -> Value {
    json!({"key":key,"kind":"text","parent":parent,"order":3,"bounds":bounds,
        "text":content,"font_size":size,"color":color,"overflow":"ellipsis"})
}

/// Pieces of text side by side in the middle of `bounds`: key suffix, content, size, colour
/// and font.
type Piece<'a> = (&'a str, &'a str, f32, [f32; 4], Option<&'a str>);

fn row(
    key: &str,
    parent: &str,
    order: i32,
    bounds: [f32; 4],
    gap: f32,
    pieces: &[Piece],
) -> Vec<Value> {
    let mut nodes = vec![
        json!({"key":key,"kind":"group","parent":parent,"order":order,"bounds":bounds,
            "layout":{"direction":"row","justify":"center","align":"center","gap":gap}}),
    ];
    for (suffix, content, size, color, family) in pieces {
        let mut node = json!({"key":format!("{key}-{suffix}"),"kind":"text","parent":key,
            "text":content,"font_size":size,"color":color,"layout":{}});
        if let Some(family) = family {
            node["font_family"] = json!(family);
        }
        nodes.push(node);
    }
    nodes
}

struct Button<'a> {
    key: &'a str,
    parent: &'a str,
    bounds: [f32; 4],
    face: [f32; 4],
    ink: [f32; 4],
    enabled: bool,
    /// The icon font and a glyph.
    icon: Option<(&'a str, &'a str)>,
    label: &'a str,
}

fn button(button: &Button) -> Vec<Value> {
    let [x, y, w, h] = button.bounds;
    let (face, ink) = if button.enabled {
        (button.face, button.ink)
    } else {
        (faded(button.face, 0.5), faded(button.ink, 0.38))
    };
    let mut plate = rounded(
        button.key,
        Some(button.parent),
        4,
        button.bounds,
        h / 2.0,
        face,
    );
    plate["input"] = json!(button.enabled);
    plate["states"] = json!({"hover":{"color":mixed(face, ink, 0.1)},
        "pressed":{"color":mixed(face, ink, 0.2)}});
    let mut pieces: Vec<Piece> = Vec::new();
    if let Some((font, glyph)) = button.icon {
        pieces.push(("icon", glyph, 18.0, ink, Some(font)));
    }
    if !button.label.is_empty() {
        pieces.push(("label", button.label, 13.0, ink, None));
    }
    let mut nodes = vec![plate];
    nodes.extend(row(
        &format!("{}-content", button.key),
        button.parent,
        5,
        [x, y, w, h],
        6.0,
        &pieces,
    ));
    nodes
}

/// The face of a card, with its border when the style has one.
fn plate(look: &Look, key: &str, part: &str, order: i32, size: [f32; 2], color: [f32; 4]) -> Value {
    let name = key.strip_prefix("w-").unwrap_or(key);
    let mut node = rounded(
        &format!("{key}-{part}"),
        Some(key),
        order,
        [0.0, 0.0, size[0], size[1]],
        look.radius(name),
        color,
    );
    if let Some(border) = &look.config.style.border {
        node["border"] = json!([1, look.theme.get(border, [0.78, 0.682, 0.482, 0.6])]);
    }
    node
}

fn panel(look: &Look, key: &str, width: f32, height: f32) -> Vec<Value> {
    let style = &look.config.style;
    let color = look.theme.get(&style.panel, [0.106, 0.118, 0.149, 0.92]);
    let mut nodes = vec![plate(look, key, "panel", 0, [width, height], color)];
    let name = key.strip_prefix("w-").unwrap_or(key);
    let framed = style.cards.get(name).and_then(|card| card.frame);
    let Some(token) = style.frame.as_ref().filter(|_| framed.unwrap_or(true)) else {
        return nodes;
    };
    let ink = look.theme.get(token, [0.78, 0.682, 0.482, 1.0]);
    let radius = look.radius(name);
    for (part, inset, alpha) in [("outer", 0.0, 0.27), ("inner", 6.0, 0.084)] {
        let mut line = rounded(
            &format!("{key}-frame-{part}"),
            Some(key),
            2,
            [
                inset,
                inset,
                (width - 2.0 * inset).max(1.0),
                (height - 2.0 * inset).max(1.0),
            ],
            radius - inset,
            [0.0; 4],
        );
        line["border"] = json!([1, faded(ink, alpha)]);
        nodes.push(line);
    }
    for (index, (x, y)) in [
        (18.0, 18.0),
        (width - 18.0, 18.0),
        (18.0, height - 18.0),
        (width - 18.0, height - 18.0),
    ]
    .into_iter()
    .enumerate()
    {
        nodes.push(rounded(
            &format!("{key}-frame-dot-{index}"),
            Some(key),
            2,
            [x - 1.5, y - 1.5, 3.0, 3.0],
            1.5,
            faded(ink, 0.45),
        ));
    }
    nodes
}

/// Three rings with twelve ticks and a tilted square, `[x, y, side]`.
fn seal(key: &str, parent: Option<&str>, order: i32, area: [f32; 3], ink: [f32; 4]) -> Vec<Value> {
    let [x, y, side] = area;
    let mut nodes = Vec::new();
    for (index, share) in [0.98, 0.88, 0.65].into_iter().enumerate() {
        let ring = side * share;
        let inset = (side - ring) / 2.0;
        let mut node = rounded(
            &format!("{key}-ring-{index}"),
            parent,
            order,
            [x + inset, y + inset, ring, ring],
            ring / 2.0,
            [0.0; 4],
        );
        node["border"] = json!([1, faded(ink, 0.55)]);
        nodes.push(node);
    }
    let middle = side / 2.0;
    let line = |from: [f32; 2], to: [f32; 2]| {
        let between = |t: f32| {
            [
                from[0] + (to[0] - from[0]) * t,
                from[1] + (to[1] - from[1]) * t,
            ]
        };
        let [near, far] = [between(1.0 / 3.0), between(2.0 / 3.0)];
        json!({"points":[from[0], from[1], near[0], near[1], far[0], far[1], to[0], to[1]],
            "width":[1, 1],"color":faded(ink, 0.5)})
    };
    let at =
        |angle: f32, radius: f32| [middle + angle.cos() * radius, middle + angle.sin() * radius];
    let mut curves: Vec<Value> = (0..12)
        .map(|tick| {
            let angle = std::f32::consts::TAU * tick as f32 / 12.0;
            line(at(angle, side * 0.445), at(angle, side * 0.485))
        })
        .collect();
    // The corners of a square whose sides are 48 % of the seal, standing on one of them.
    let corner = |index: usize| {
        at(
            std::f32::consts::FRAC_PI_2 * index as f32,
            side * 0.24 * std::f32::consts::SQRT_2,
        )
    };
    curves.extend((0..4).map(|index| line(corner(index), corner(index + 1))));
    nodes.push(
        json!({"key":format!("{key}-lines"),"kind":"curves","parent":parent,"order":order,
        "bounds":[x, y, side, side],"curves":curves}),
    );
    nodes
}

/// The name in `icons` for a WMO weather code.
pub fn weather_icon(code: u8) -> &'static str {
    match code {
        0 | 1 => "weather-clear",
        2 => "weather-partly-cloudy",
        3 => "weather-cloudy",
        45 | 48 => "weather-fog",
        51..=67 | 80..=82 => "weather-rain",
        71 | 73 | 77 | 85 => "weather-snow",
        75 | 86 => "weather-heavy-snow",
        95 | 96 | 99 => "weather-thunder",
        _ => "weather-other",
    }
}

fn weather(look: &Look, key: &str, width: f32) -> (f32, Vec<Value>) {
    let theme = look.theme;
    let height = 140.0;
    let mut nodes = panel(look, key, width, height);
    let mut line = |name: &str, y: f32, content: &str, size: f32| {
        nodes.extend(centered(
            &format!("{key}-{name}"),
            Some(key),
            3,
            [24.0, y, width - 48.0, size * 1.4],
            content,
            size,
            theme.muted(),
        ));
    };
    let Some(state) = &look.data.weather else {
        line("empty", height / 2.0 - 10.0, "Weather unavailable", 13.0);
        return (height, nodes);
    };
    line("description", 26.0, &clip(&state.current.description), 16.0);
    let unit: String = clip(&state.unit).chars().take(1).collect();
    let temperature = format!("{:.0}°{unit}", state.current.temperature);
    let mut pieces: Vec<Piece> = vec![("degrees", &temperature, 44.0, theme.primary(), None)];
    if let Some((font, glyph)) = look.icon(weather_icon(state.current.code)) {
        pieces.push(("icon", glyph, 48.0, theme.primary(), Some(font)));
    }
    nodes.extend(row(
        &format!("{key}-temperature"),
        key,
        3,
        [8.0, 52.0, width - 16.0, 62.0],
        12.0,
        &pieces,
    ));
    (height, nodes)
}

fn media(look: &Look, key: &str, width: f32) -> (f32, Vec<Value>) {
    let theme = look.theme;
    let height = 154.0;
    let mut nodes = panel(look, key, width, height);
    let player = choose_player(&look.data.players, look.config.media.player.as_deref());
    let art = player
        .and_then(|p| p.metadata.art_url.as_deref())
        .zip(look.data.art.as_ref())
        .filter(|(url, (loaded, _))| url == loaded)
        .map(|(_, (_, pixels))| pixels);
    if let Some(art) = art {
        let art = card_art(art, width, height, look.radius("media"));
        nodes.push(
            json!({"key":format!("{key}-art"),"kind":"image","parent":key,"order":1,
            "bounds":[0, 0, width, height],
            "image":{"width":art.width,"height":art.height,"rgba":art.rgba}}),
        );
        let mut scrim = theme.surface();
        scrim[3] = 0.7;
        nodes.push(plate(look, key, "scrim", 2, [width, height], scrim));
    }
    let title = player.map_or_else(
        || "Nothing playing".into(),
        |p| clip(p.metadata.title.as_deref().unwrap_or("Unknown track")),
    );
    let artist = player.map_or_else(
        || "Try playing some music!".into(),
        |p| {
            if p.metadata.artist.is_empty() {
                "Unknown artist".into()
            } else {
                clip(&p.metadata.artist.join(", "))
            }
        },
    );
    for (name, y, content, size, color) in [
        ("title", 28.0, title, 16.0, theme.primary()),
        ("artist", 52.0, artist, 12.0, theme.muted()),
    ] {
        nodes.extend(centered(
            &format!("{key}-{name}"),
            Some(key),
            3,
            [28.0, y, width - 56.0, size * 1.4],
            &content,
            size,
            color,
        ));
    }
    let playing = player.is_some_and(|p| p.playback_status == PlaybackStatus::Playing);
    let caps = player.map(|p| &p.capabilities);
    let middle = width / 2.0;
    for (name, x, w, icon, label, able) in [
        (
            "previous",
            middle - 88.0,
            40.0,
            "previous",
            "«",
            caps.is_some_and(|c| c.previous),
        ),
        (
            "play",
            middle - 44.0,
            88.0,
            if playing { "pause" } else { "play" },
            if playing { "❚❚" } else { "▶" },
            caps.is_some_and(|c| c.play || c.pause),
        ),
        (
            "next",
            middle + 48.0,
            40.0,
            "next",
            "»",
            caps.is_some_and(|c| c.next),
        ),
    ] {
        let (face, ink) = if name == "play" && playing {
            (theme.primary(), theme.on_primary())
        } else {
            (theme.raised(), theme.text())
        };
        let icon = look.icon(icon);
        nodes.extend(button(&Button {
            key: &format!("w-media-{name}"),
            parent: key,
            bounds: [x, 86.0, w, 40.0],
            face,
            ink,
            enabled: able,
            icon,
            label: if icon.is_some() { "" } else { label },
        }));
    }
    (height, nodes)
}

fn notifications(look: &Look, key: &str, width: f32) -> (f32, Vec<Value>) {
    let theme = look.theme;
    let height = (look.core.frame[3] * 0.32).clamp(120.0, 280.0);
    let mut nodes = panel(look, key, width, height);
    let notes = look.data.notes.as_ref();
    let count = notes.map_or(0, |n| n.count);
    let heading = match count {
        0 => "Notifications".to_owned(),
        1 => "1 notification".to_owned(),
        n => format!("{n} notifications"),
    };
    nodes.push(text(
        format!("{key}-heading"),
        key,
        [16.0, 14.0, width - 32.0, 20.0],
        &heading,
        13.0,
        theme.primary(),
    ));
    let placeholder = match notes {
        None => Some("Notifications unavailable"),
        Some(n) if n.count == 0 => Some("No notifications"),
        Some(_) if look.config.notifications.show == Show::Count => {
            Some("Unlock for notifications")
        }
        Some(_) => None,
    };
    if let Some(placeholder) = placeholder {
        let side = 64.0;
        let ink = faded(theme.primary(), 0.5);
        let top = 24.0 + (height - 24.0 - side - 34.0) / 2.0;
        nodes.extend(seal(
            &format!("{key}-seal"),
            Some(key),
            3,
            [(width - side) / 2.0, top, side],
            ink,
        ));
        nodes.extend(centered(
            &format!("{key}-placeholder"),
            Some(key),
            3,
            [16.0, top + side + 12.0, width - 32.0, 20.0],
            placeholder,
            13.0,
            theme.muted(),
        ));
        return (height, nodes);
    }
    let mut y = 42.0;
    for (g, group) in notes.into_iter().flat_map(|n| &n.groups).enumerate() {
        if y + 18.0 > height - 8.0 {
            break;
        }
        nodes.push(text(
            format!("{key}-app-{g}"),
            key,
            [16.0, y, width - 32.0, 18.0],
            &format!("{} ({})", group.app, group.count),
            12.0,
            theme.text(),
        ));
        y += 18.0;
        for (l, content) in group.lines.iter().enumerate() {
            if y + 16.0 > height - 8.0 {
                break;
            }
            nodes.push(text(
                format!("{key}-line-{g}-{l}"),
                key,
                [22.0, y, width - 36.0, 16.0],
                content,
                11.0,
                theme.muted(),
            ));
            y += 16.0;
        }
        y += 6.0;
    }
    (height, nodes)
}

fn resources(look: &Look, key: &str, width: f32) -> (f32, Vec<Value>) {
    let height = 72.0;
    let mut nodes = panel(look, key, width, height);
    let state = look.data.resources.as_ref();
    let temperature = state.and_then(|s| s.temperature).map(|celsius| {
        if look.config.resources.fahrenheit {
            celsius * 9 / 5 + 32
        } else {
            celsius
        }
    });
    let cpu = temperature.map_or_else(|| "CPU".into(), |t| format!("CPU {t}°"));
    let column = (width - 24.0) / 3.0;
    for (index, (label, value)) in [
        (cpu, state.map(|s| s.cpu)),
        ("RAM".into(), state.map(|s| s.memory)),
        ("DISK".into(), state.map(|s| s.disk)),
    ]
    .into_iter()
    .enumerate()
    {
        let x = 12.0 + column * index as f32;
        let value = value.map_or_else(|| "–".into(), |v| format!("{v}%"));
        for (name, y, h, content, size, color) in [
            ("label", 14.0, 16.0, label, 10.0, look.theme.primary()),
            ("value", 32.0, 28.0, value, 20.0, look.theme.text()),
        ] {
            let mut line = centered(
                &format!("{key}-{name}-{index}"),
                Some(key),
                3,
                [x, y, column, h],
                &content,
                size,
                color,
            );
            if name == "label" {
                line[1]["letter_spacing"] = json!(1.5);
            } else if let Some(family) = &look.config.clock.font_family {
                line[1]["font_family"] = json!(family);
            }
            nodes.extend(line);
        }
    }
    (height, nodes)
}

fn fetch(look: &Look, key: &str, width: f32) -> (f32, Vec<Value>) {
    let theme = look.theme;
    let title = look.config.fetch.title.as_deref().unwrap_or("fetch");
    let rows: Vec<String> = look.data.fetch.as_ref().map_or_else(Vec::new, |f| {
        let mut rows = vec![
            format!("OS  : {}", f.os),
            format!("WM  : {}", f.wm),
            format!("USER: {}", f.user),
            format!("UP  : {}", f.uptime),
        ];
        rows.extend(f.battery.as_ref().map(|b| format!("BATT: {b}")));
        rows
    });
    let swatches = &look.config.fetch.swatches;
    let boxes = swatches.len().min(8);
    let height = 44.0 + 18.0 * rows.len() as f32 + if boxes > 0 { 32.0 } else { 8.0 };
    let mut nodes = panel(look, key, width, height);
    nodes.push(text(
        format!("{key}-title"),
        key,
        [14.0, 12.0, width - 28.0, 20.0],
        &format!("> {}", clip(title)),
        13.0,
        theme.primary(),
    ));
    for (index, row) in rows.iter().enumerate() {
        nodes.push(text(
            format!("{key}-row-{index}"),
            key,
            [14.0, 40.0 + 18.0 * index as f32, width - 28.0, 18.0],
            row,
            12.0,
            theme.text(),
        ));
    }
    for (index, name) in swatches.iter().take(boxes).enumerate() {
        nodes.push(rounded(
            &format!("{key}-swatch-{index}"),
            Some(key),
            3,
            [14.0 + 26.0 * index as f32, height - 30.0, 18.0, 18.0],
            5.0,
            theme.get(name, [0.5, 0.5, 0.5, 1.0]),
        ));
    }
    (height, nodes)
}

fn widget(look: &Look, name: &str, key: &str, width: f32) -> Option<(f32, Vec<Value>)> {
    let build = match name {
        "weather" => weather,
        "media" => media,
        "notifications" => notifications,
        "resources" => resources,
        "fetch" => fetch,
        _ => return None,
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build(look, key, width))).ok()
}

fn centre(look: &Look) -> Vec<Value> {
    let core = look.core;
    let mut nodes = Vec::new();
    let [x, y, w, h] = core.avatar;
    let sealed = look.config.avatar.as_ref().is_some_and(|a| a.seal);
    if sealed {
        nodes.extend(seal("w-seal", None, 6, [x, y, w], look.theme.primary()));
    }
    if let Some(avatar) = &look.data.avatar {
        let share = if sealed { 0.6 } else { 0.8 };
        let side = w * share * avatar.width as f32 / (2.0 * round_radius(avatar.width));
        nodes.push(json!({"key":"w-avatar","kind":"image","order":6,
            "bounds":[x + (w - side) / 2.0, y + (h - side) / 2.0, side, side],
            "image":{"width":avatar.width,"height":avatar.height,"rgba":avatar.rgba}}));
    }
    if let Some(frame) = &look.data.frame {
        nodes.push(
            json!({"key":"w-avatar-frame","kind":"image","order":7,"bounds":core.avatar,
            "image":{"asset":frame}}),
        );
    }
    let buttons = &look.config.session;
    if !buttons.is_empty() {
        let [x, y, w, h] = core.session;
        let each = (w - 8.0 * (buttons.len() - 1) as f32) / buttons.len() as f32;
        nodes.push(json!({"key":"w-session","kind":"group","order":6,"offset":[x, y]}));
        for (index, session) in buttons.iter().enumerate() {
            let (face, ink) = if session.danger {
                match look
                    .theme
                    .color("danger-soft")
                    .zip(look.theme.color("on-danger-soft"))
                {
                    Some(pair) => pair,
                    None => (look.theme.raised(), look.theme.danger()),
                }
            } else {
                (look.theme.raised(), look.theme.text())
            };
            let font = look.config.icon_font.as_deref();
            nodes.extend(button(&Button {
                key: &format!("w-session-{index}"),
                parent: "w-session",
                bounds: [(each + 8.0) * index as f32, 0.0, each, h],
                face,
                ink,
                enabled: true,
                icon: font.zip(session.icon.as_deref()),
                label: &clip(&session.label),
            }));
        }
    }
    nodes
}

/// Widget nodes for one output.
pub fn scene(config: &Config, data: &Data, theme: &Theme, width: f32, height: f32) -> Vec<Value> {
    let look = Look {
        config,
        data,
        theme,
        core: core_layout(width, height),
    };
    let mut nodes = centre(&look);
    let [left, top, frame_width, frame_height] = look.core.frame;
    if frame_width <= SIDE_COLUMNS_ABOVE {
        return nodes;
    }
    let side = (frame_width * 0.21).min(280.0);
    let mut placed = HashSet::new();
    for (column, x, names) in [
        ("left", left, &config.left),
        ("right", left + frame_width - side, &config.right),
    ] {
        let parent = format!("w-{column}");
        nodes.push(json!({"key":parent,"kind":"group","order":5,
            "offset":[x, 0]}));
        let mut bottom = top + frame_height;
        for name in names.iter().rev() {
            if !placed.insert(name.as_str()) {
                continue;
            }
            let key = format!("w-{name}");
            let Some((h, mut children)) = widget(&look, name, &key, side) else {
                continue;
            };
            if bottom - h < top {
                continue;
            }
            bottom -= h;
            nodes.push(json!({"key":key,"kind":"group","parent":parent,"offset":[0, bottom]}));
            nodes.append(&mut children);
            bottom -= GAP;
        }
    }
    nodes
}

/// Shows the core and widgets, or the core alone if the widgets are refused.
pub fn apply(scene: &mut InteractiveScene, core: Vec<Value>, widgets: Vec<Value>) -> Result<()> {
    let mut all = core.clone();
    all.extend(widgets);
    let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scene.apply(&all).and_then(|_| scene.scene().map(|_| ()))
    }));
    match applied {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(error)) => eprintln!("hearth-lock: widgets refused: {error:#}"),
        Err(_) => eprintln!("hearth-lock: widgets panicked"),
    }
    scene.apply(&core).map(|_| ())
}

fn expand(path: &str) -> Option<PathBuf> {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    if let Some(rest) = path.strip_prefix("$XDG_STATE_HOME/") {
        return Some(state_home()?.join(rest));
    }
    match path.strip_prefix("~/") {
        Some(rest) => Some(home()?.join(rest)),
        None => Some(path.into()),
    }
}

fn state_home() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/state")))
}

/// Runs a child to completion within `limit`, returning its first 4 KiB of
/// output when it succeeds.
pub fn run_bounded(argv: &[String], limit: Duration) -> Result<String> {
    let (program, args) = argv.split_first().context("Empty command")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Cannot start {program}"))?;
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("{program} timed out");
        }
        thread::sleep(Duration::from_millis(20));
    };
    ensure!(status.success(), "{program} failed");
    let mut output = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout.take(4096).read_to_end(&mut output)?;
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

fn temporary(suffix: &str) -> Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is unset")?;
    Ok(PathBuf::from(runtime).join(format!("hearth-lock-{}-{suffix}", std::process::id())))
}

fn is_png(path: &Path) -> Result<bool> {
    let mut magic = [0; 8];
    std::fs::File::open(path)?.read_exact(&mut magic)?;
    Ok(magic == *b"\x89PNG\r\n\x1a\n")
}

/// The blurred backdrop of any wallpaper. Formats other than PNG are decoded by a child.
pub fn load_wallpaper(path: &Path) -> Result<Backdrop> {
    let metadata = std::fs::metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_WALLPAPER,
        "Wallpaper must be a regular file of at most 64 MiB"
    );
    if is_png(path)? {
        return load_backdrop(path);
    }
    let output = temporary("wallpaper.png")?;
    let program = std::env::var("HEARTH_CONVERT").unwrap_or_else(|_| "convert".into());
    let argv = [
        program,
        format!(
            "{}[0]",
            path.to_str().context("Wallpaper path is not UTF-8")?
        ),
        "-auto-orient".into(),
        "-resize".into(),
        "640x640".into(),
        format!(
            "PNG:{}",
            output.to_str().context("Runtime path is not UTF-8")?
        ),
    ];
    let result = run_bounded(&argv, Duration::from_secs(20)).and_then(|_| load_backdrop(&output));
    let _ = std::fs::remove_file(&output);
    result
}

/// A thumbnail of any picture. Other formats are decoded by a child, so a
/// decoder crash cannot take the lock with it.
fn picture(path: &Path, converter: &[String], side: u32, name: &str) -> Result<Backdrop> {
    let metadata = std::fs::metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_SOURCE_IMAGE,
        "Picture must be a regular file of at most 16 MiB"
    );
    if is_png(path)? {
        return load_thumbnail(path, side);
    }
    let output = temporary(&format!("{name}.png"))?;
    let template: Vec<String> = if converter.is_empty() {
        ["gdk-pixbuf-thumbnailer", "-s", "256", "{input}", "{output}"]
            .map(str::to_owned)
            .to_vec()
    } else {
        converter.to_vec()
    };
    let input = path.to_str().context("Picture path is not UTF-8")?;
    let target = output.to_str().context("Runtime path is not UTF-8")?;
    let argv: Vec<String> = template
        .iter()
        .map(|a| a.replace("{input}", input).replace("{output}", target))
        .collect();
    let result =
        run_bounded(&argv, Duration::from_secs(5)).and_then(|_| load_thumbnail(&output, side));
    let _ = std::fs::remove_file(&output);
    result
}

fn art(url: &str, converter: &[String]) -> Result<Backdrop> {
    ensure!(url.len() <= 2048, "Art URL is too long");
    let parsed = url::Url::parse(url)?;
    match parsed.scheme() {
        "file" => {
            let path = parsed
                .to_file_path()
                .map_err(|()| anyhow::anyhow!("Art URL is not a local file"))?;
            picture(&path, converter, ART_PIXELS, "art")
        }
        "https" => {
            let download = temporary("art.download")?;
            let target = download.to_str().context("Runtime path is not UTF-8")?;
            let argv: Vec<String> = [
                "curl",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--max-time",
                "8",
                "--max-filesize",
                "8388608",
                "--silent",
                "--fail",
                "--location",
                "--output",
                target,
                "--",
                parsed.as_str(),
            ]
            .map(str::to_owned)
            .to_vec();
            let result = run_bounded(&argv, Duration::from_secs(10))
                .and_then(|_| picture(&download, converter, ART_PIXELS, "art"));
            let _ = std::fs::remove_file(&download);
            result
        }
        other => anyhow::bail!("Art scheme {other} is not fetched"),
    }
}

fn read(path: &str) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(64 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

fn cpu_temperature() -> Option<i32> {
    let sensor = std::fs::read_dir("/sys/class/hwmon")
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.to_str()
                .and_then(|p| read(&format!("{p}/name")))
                .is_some_and(|name| {
                    matches!(
                        name.trim(),
                        "k10temp" | "coretemp" | "zenpower" | "cpu_thermal"
                    )
                })
        })?;
    let millidegrees: i32 = read(&format!("{}/temp1_input", sensor.to_str()?))?
        .trim()
        .parse()
        .ok()?;
    Some(millidegrees / 1000)
}

fn disk_usage(path: &str) -> Option<u8> {
    let path = std::ffi::CString::new(path).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // statvfs fills the caller-owned struct.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    let used = stat.f_blocks.saturating_sub(stat.f_bfree);
    percent(used, used.saturating_add(stat.f_bavail))
}

fn battery() -> Option<String> {
    for entry in std::fs::read_dir("/sys/class/power_supply").ok()?.flatten() {
        let path = entry.path();
        let path = path.to_str()?;
        if read(&format!("{path}/type")).is_some_and(|t| t.trim() == "Battery")
            && read(&format!("{path}/scope")).is_none_or(|s| s.trim() != "Device")
        {
            let capacity = read(&format!("{path}/capacity"))?;
            let charging = read(&format!("{path}/status"))
                .is_some_and(|s| matches!(s.trim(), "Charging" | "Full"));
            let mark = if charging { "(+) " } else { "" };
            return Some(format!("{mark}{}%", clip(capacity.trim())));
        }
    }
    None
}

fn system_fetch() -> Fetch {
    Fetch {
        os: read("/etc/os-release")
            .and_then(|text| parse_os_release(&text))
            .unwrap_or_default(),
        wm: clip(&std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()),
        user: clip(&std::env::var("USER").unwrap_or_default()),
        uptime: read("/proc/uptime")
            .and_then(|text| text.split('.').next()?.parse().ok())
            .map(format_uptime)
            .unwrap_or_default(),
        battery: battery(),
    }
}

fn notification_state(config: &Config) -> Option<PathBuf> {
    if let Some(path) = &config.notifications.state {
        return expand(path);
    }
    Some(state_home()?.join("hearth/notifications.json"))
}

/// Local readings, sampled until the lock ends.
fn sample(config: Config, sender: mpsc::SyncSender<Update>) {
    let history = notification_state(&config);
    let disk = config.resources.disk.clone().unwrap_or_else(|| "/".into());
    let mut previous = read("/proc/stat").and_then(|s| parse_cpu(&s));
    thread::sleep(Duration::from_millis(200));
    loop {
        let mut updates = Vec::new();
        if config.wants("notifications") {
            let notes =
                history
                    .as_deref()
                    .and_then(|path| match read_bounded(path, MAX_NOTIFICATIONS) {
                        Ok(Some(text)) => {
                            parse_notifications(&text, config.notifications.show).ok()
                        }
                        _ => None,
                    });
            updates.push(Update::Notes(notes));
        }
        if config.wants("resources") {
            let now = read("/proc/stat").and_then(|s| parse_cpu(&s));
            let cpu = previous
                .zip(now)
                .and_then(|((b0, t0), (b1, t1))| {
                    percent(b1.saturating_sub(b0), t1.saturating_sub(t0))
                })
                .unwrap_or(0);
            previous = now;
            updates.push(Update::Resources(Resources {
                cpu,
                temperature: cpu_temperature(),
                memory: read("/proc/meminfo")
                    .and_then(|s| parse_memory(&s))
                    .unwrap_or(0),
                disk: disk_usage(&disk).unwrap_or(0),
            }));
        }
        if config.wants("fetch") {
            updates.push(Update::Fetch(system_fetch()));
        }
        for update in updates {
            if sender.send(update).is_err() {
                return;
            }
        }
        thread::sleep(Duration::from_secs(2));
    }
}

/// Weather and players from the hub.
fn follow_hub(config: Config, sender: mpsc::SyncSender<Update>) {
    let connect = |wanted: bool, service: &str| -> Option<HubStream> {
        wanted
            .then(|| HubStream::spawn(service))?
            .map_err(|error| eprintln!("hearth-lock: {service}: {error:#}"))
            .ok()
    };
    let mut weather = connect(config.wants("weather"), "weather");
    let mut mpris = connect(config.wants("media"), "mpris");
    let mut art_url: Option<String> = None;
    loop {
        if let Some(stream) = &mut weather {
            let batch = stream.drain();
            if batch.observation_changed {
                let state = batch
                    .observation
                    .and_then(|e| e.state)
                    .and_then(|v| serde_json::from_value(v).ok());
                if sender.send(Update::Weather(state)).is_err() {
                    return;
                }
            }
        }
        if let Some(stream) = &mut mpris {
            let batch = stream.drain();
            if batch.observation_changed {
                let players: Vec<Player> = batch
                    .observation
                    .and_then(|e| e.state)
                    .and_then(|v| serde_json::from_value::<crate::mpris::MprisSnapshot>(v).ok())
                    .map(|s| s.players)
                    .unwrap_or_default();
                let url = choose_player(&players, config.media.player.as_deref())
                    .and_then(|p| p.metadata.art_url.clone());
                if sender.send(Update::Players(players)).is_err() {
                    return;
                }
                if config.media.art && url != art_url {
                    art_url = url.clone();
                    if let Some(url) = url {
                        let converter = config
                            .avatar
                            .as_ref()
                            .map(|a| a.converter.clone())
                            .unwrap_or_default();
                        match art(&url, &converter) {
                            Ok(pixels) => {
                                if sender.send(Update::Art(url, pixels)).is_err() {
                                    return;
                                }
                            }
                            Err(error) => eprintln!("hearth-lock: album art: {error:#}"),
                        }
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
}

/// Starts the threads that feed the configured widgets. The caller drains the
/// receiver without blocking.
pub fn collect(config: &Config) -> mpsc::Receiver<Update> {
    let (sender, receiver) = mpsc::sync_channel(32);
    if let Some(avatar) = config.avatar.clone().filter(|a| !a.path.is_empty()) {
        let sender = sender.clone();
        thread::spawn(move || {
            let loaded = expand(&avatar.path)
                .context("HOME is unset")
                .and_then(|path| picture(&path, &avatar.converter, AVATAR_PIXELS, "avatar"));
            match loaded {
                Ok(pixels) => {
                    let _ = sender.send(Update::Avatar(round(pixels)));
                }
                Err(error) => eprintln!("hearth-lock: avatar: {error:#}"),
            }
        });
    }
    if ["notifications", "resources", "fetch"]
        .iter()
        .any(|n| config.wants(n))
    {
        let (config, sender) = (config.clone(), sender.clone());
        thread::spawn(move || sample(config, sender));
    }
    if config.wants("weather") || config.wants("media") {
        let config = config.clone();
        thread::spawn(move || follow_hub(config, sender));
    }
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    fn white(width: u32, height: u32) -> Backdrop {
        Backdrop {
            width,
            height,
            rgba: vec![255; (width * height * 4) as usize],
        }
    }
    fn alpha(pixels: &Backdrop, x: u32, y: u32) -> u8 {
        pixels.rgba[((y * pixels.width + x) * 4 + 3) as usize]
    }

    #[test]
    fn a_round_picture_keeps_clear_of_its_edges() {
        for side in [7, 48, 96] {
            let picture = round(white(side, side));
            let clear = (ROUND_MARGIN.min(side as f32 / 8.0) - 0.5).max(0.0) as u32;
            for at in 0..side {
                for edge in 0..clear {
                    assert_eq!(alpha(&picture, at, edge), 0);
                    assert_eq!(alpha(&picture, edge, at), 0);
                }
            }
            assert_eq!(alpha(&picture, side / 2, side / 2), 255);
        }
    }

    #[test]
    fn card_art_takes_the_shape_of_the_card() {
        let art = card_art(&white(256, 256), 280.0, 154.0, 28.0);
        assert_eq!((art.width, art.height), (256, 140));
        assert_eq!(art.rgba.len(), 256 * 140 * 4);
        assert_eq!(alpha(&art, 0, 0), 0);
        assert_eq!(alpha(&art, 255, 139), 0);
        assert_eq!(alpha(&art, 128, 0), 255);
        assert_eq!(alpha(&art, 0, 70), 255);
        let strip = card_art(&white(10, 1), 280.0, 154.0, 28.0);
        assert_eq!((strip.height, strip.rgba.len()), (1, 40));
    }
}
