//! Session-lock entry state. It only ever reports `Unlocked` for an
//! `authenticated` result of an attempt it started itself.

use crate::pam::Input;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::File,
    io::BufReader,
    path::Path,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

mod entry;
pub mod stage;

const ENTRY_LIMIT: usize = 4096;
/// Backdrop width in pixels. Bilinear upscaling alone shows a grid from much
/// smaller images, so the backdrop is also box-blurred on the CPU.
const BACKDROP_WIDTH: u32 = 160;
const BACKDROP_BLUR_RADIUS: usize = 3;
const IMAGE_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
/// Consecutive failures that are not a rejected finger before the reader is
/// given up on, so an absent device cannot spawn attempts forever.
const FINGER_ERRORS: u32 = 5;
const FINGER_RETRY: Duration = Duration::from_millis(800);
const FINGER_MESSAGE: Duration = Duration::from_secs(4);
/// How long a failed password is explained.
const FAILURE_MESSAGE: Duration = Duration::from_secs(4);
/// One step of a notice: it appears, then blinks twice.
const FLASH_STEP: Duration = Duration::from_millis(200);
const FLASH_STEPS: u8 = 4;
const AVATAR_SIDE: f32 = 63.0;
/// Characters of a keyboard layout's name that are shown.
const LAYOUT_NAME: usize = 40;

/// The clock and date as drawn, with the clock's font.
#[derive(Clone, Debug, Default)]
pub struct Face {
    pub hours: String,
    pub minutes: String,
    /// `AM` or `PM` on a twelve-hour clock.
    pub meridiem: Option<String>,
    pub date: String,
    pub font_family: Option<String>,
    pub letter_spacing: f32,
    /// Linear; the palette's when absent.
    pub clock_color: Option<[f32; 4]>,
    pub date_color: Option<[f32; 4]>,
    pub icon_font: Option<String>,
    /// A glyph of `icon_font`.
    pub lock_icon: Option<String>,
}

pub struct Backdrop {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Where the core of the lock sits, as `[x, y, width, height]`. Widgets take
/// their places from this so they cannot cover the password field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CoreLayout {
    /// The centred area everything sits in.
    pub frame: [f32; 4],
    pub avatar: [f32; 4],
    pub field: [f32; 4],
    pub message: [f32; 4],
    pub session: [f32; 4],
}

impl CoreLayout {
    /// The submit button inside the field.
    pub fn submit_area(&self) -> [f32; 4] {
        let [x, y, w, _] = self.field;
        [x + w - 40.0, y + 8.0, 32.0, 32.0]
    }
}

pub fn core_layout(width: f32, height: f32) -> CoreLayout {
    let frame_h = (height * 0.7 - 32.0).max(420.0).min(height - 32.0).max(1.0);
    let frame_w = (height * 0.7 * 16.0 / 9.0 - 32.0)
        .max(480.0)
        .min(width - 40.0)
        .max(80.0);
    let frame = [
        (width - frame_w) / 2.0,
        (height - frame_h) / 2.0,
        frame_w,
        frame_h,
    ];
    let w = (frame_w * 0.45)
        .clamp(320.0, 430.0)
        .min(width - 40.0)
        .max(80.0);
    let x = (width - w) / 2.0;
    let session = [x, frame[1] + frame_h - 40.0, w, 40.0];
    let message = [x, session[1] - 32.0, w, 24.0];
    let field = [x, message[1] - 56.0, w, 48.0];
    let avatar = [
        (width - AVATAR_SIDE) / 2.0,
        field[1] - AVATAR_SIDE - 12.0,
        AVATAR_SIDE,
        AVATAR_SIDE,
    ];
    CoreLayout {
        frame,
        avatar,
        field,
        message,
        session,
    }
}

/// sRGB to the linear values scene nodes take.
pub fn linear(c: [f32; 4]) -> [f32; 4] {
    let channel = |v: f32| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    [channel(c[0]), channel(c[1]), channel(c[2]), c[3]]
}

/// A filled rounded rectangle.
pub fn rounded(
    key: &str,
    parent: Option<&str>,
    order: i32,
    [x, y, w, h]: [f32; 4],
    radius: f32,
    color: [f32; 4],
) -> Value {
    let r = radius.clamp(0.0, (w.min(h) / 2.0).max(0.0));
    json!({"key":key,"kind":"rect","parent":parent,"order":order,"bounds":[x, y, w, h],
        "color":color,"radius":r})
}

/// One line of text centred in a box, as the two nodes that do it.
pub fn centered(
    key: &str,
    parent: Option<&str>,
    order: i32,
    bounds: [f32; 4],
    text: &str,
    size: f32,
    color: [f32; 4],
) -> [Value; 2] {
    let group = format!("{key}-box");
    [
        json!({"key":group,"kind":"group","parent":parent,"order":order,"bounds":bounds,
            "layout":{"align":"center"}}),
        json!({"key":key,"kind":"text","parent":group,"text":text,"font_size":size,"color":color,
            "overflow":"ellipsis","layout":{"max_width":"100%"}}),
    ]
}

/// Decodes a PNG to RGBA or grey-alpha pixels, with its size and channel count.
fn decode_png(path: &Path) -> Result<(Vec<u8>, u32, u32, usize)> {
    use std::os::unix::fs::OpenOptionsExt;
    let file: File = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("Could not open {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Image is not a regular file");
    ensure!(metadata.len() <= IMAGE_SOURCE_BYTES, "Image exceeds 64 MiB");
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_limits(png::Limits {
        bytes: 256 * 1024 * 1024,
    });
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::ALPHA | png::Transformations::STRIP_16,
    );
    let mut reader = decoder
        .read_info()
        .map_err(|e| anyhow::anyhow!("PNG header: {e}"))?;
    let size = reader
        .output_buffer_size()
        .context("PNG output size overflows")?;
    ensure!(size <= 256 * 1024 * 1024, "PNG is too large");
    let mut data = vec![0; size];
    let frame = reader
        .next_frame(&mut data)
        .map_err(|e| anyhow::anyhow!("PNG image data: {e}"))?;
    let (w, h) = (frame.width, frame.height);
    let channels = match frame.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::GrayscaleAlpha => 2,
        other => bail!("PNG expanded to unexpected {other:?}"),
    };
    ensure!(w > 0 && h > 0, "Image is empty");
    data.truncate(frame.buffer_size());
    Ok((data, w, h, channels))
}

/// Decodes a PNG wallpaper and box-averages it down to a small backdrop.
pub fn load_backdrop(path: &Path) -> Result<Backdrop> {
    let (data, w, h, channels) = decode_png(path)?;
    let mut backdrop = downscale(&data, w, h, channels, BACKDROP_WIDTH);
    // Three box passes approximate a Gaussian.
    for _ in 0..3 {
        box_blur(&mut backdrop, BACKDROP_BLUR_RADIUS);
    }
    Ok(backdrop)
}

/// The centre square of a PNG, at most `side` pixels wide.
pub fn load_thumbnail(path: &Path, side: u32) -> Result<Backdrop> {
    let (data, w, h, channels) = decode_png(path)?;
    let square = w.min(h);
    let (left, top) = ((w - square) / 2, (h - square) / 2);
    let row = square as usize * channels;
    let mut cropped = Vec::with_capacity(row * square as usize);
    for y in 0..square {
        let at = ((top + y) as usize * w as usize + left as usize) * channels;
        cropped.extend_from_slice(&data[at..at + row]);
    }
    Ok(downscale(&cropped, square, square, channels, side.max(1)))
}

/// One separable box-blur pass with clamped edges.
fn box_blur(backdrop: &mut Backdrop, radius: usize) {
    let (w, h) = (backdrop.width as usize, backdrop.height as usize);
    let pass = |src: &[u8], horizontal: bool| -> Vec<u8> {
        let mut out = src.to_vec();
        for y in 0..h {
            for x in 0..w {
                let mut sum = [0u32; 3];
                for d in 0..=2 * radius {
                    let (sx, sy) = if horizontal {
                        ((x + d).saturating_sub(radius).min(w - 1), y)
                    } else {
                        (x, (y + d).saturating_sub(radius).min(h - 1))
                    };
                    let at = (sy * w + sx) * 4;
                    for (total, value) in sum.iter_mut().zip(&src[at..at + 3]) {
                        *total += u32::from(*value);
                    }
                }
                let at = (y * w + x) * 4;
                for (value, total) in out[at..at + 3].iter_mut().zip(sum) {
                    *value = (total / (2 * radius as u32 + 1)) as u8;
                }
            }
        }
        out
    };
    let horizontal = pass(&backdrop.rgba, true);
    backdrop.rgba = pass(&horizontal, false);
}

fn downscale(data: &[u8], w: u32, h: u32, channels: usize, max_width: u32) -> Backdrop {
    let bw = max_width.min(w);
    let bh = ((u64::from(h) * u64::from(bw)).div_ceil(u64::from(w)) as u32).clamp(1, max_width);
    let mut rgba = Vec::with_capacity((bw * bh * 4) as usize);
    for by in 0..bh {
        let (y0, y1) = (by * h / bh, ((by + 1) * h / bh).max(by * h / bh + 1));
        for bx in 0..bw {
            let (x0, x1) = (bx * w / bw, ((bx + 1) * w / bw).max(bx * w / bw + 1));
            let mut sum = [0u64; 3];
            for y in y0..y1 {
                for x in x0..x1 {
                    let at = (y as usize * w as usize + x as usize) * channels;
                    let pixel = &data[at..at + channels];
                    let (r, g, b) = if channels == 4 {
                        (pixel[0], pixel[1], pixel[2])
                    } else {
                        (pixel[0], pixel[0], pixel[0])
                    };
                    sum[0] += u64::from(r);
                    sum[1] += u64::from(g);
                    sum[2] += u64::from(b);
                }
            }
            let count = u64::from((y1 - y0) * (x1 - x0));
            rgba.extend(sum.map(|s| (s / count) as u8));
            rgba.push(255);
        }
    }
    Backdrop {
        width: bw,
        height: bh,
        rgba,
    }
}

// Full capacity up front: growing would free an unzeroized copy of the secret.
fn empty_entry() -> Zeroizing<String> {
    Zeroizing::new(String::with_capacity(ENTRY_LIMIT))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Key {
    Text(String),
    Backspace,
    Clear,
    Submit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Entry,
    Authenticating,
    Unlocked,
}

/// What the fingerprint reader is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finger {
    Off,
    Waiting,
    Scanning,
    Exhausted,
}

struct Fingerprint {
    session: String,
    max_tries: u32,
    tries: u32,
    errors: u32,
    requests: u64,
    attempt: Option<String>,
    in_flight: bool,
    /// Whether the module has sent a message in this attempt.
    spoke: bool,
    /// Whether it has in any attempt, which takes a reader that works.
    heard: bool,
    retry_at: Instant,
}

/// The layout names of an XKB keymap in its text form, by group.
pub fn layout_names(keymap: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in keymap.lines() {
        // `name[1]="English (US)";`, older libxkbcommon writes `name[group1]`.
        let Some((group, rest)) = line
            .trim_start()
            .strip_prefix("name[")
            .and_then(|rest| rest.split_once(']'))
        else {
            continue;
        };
        let group: String = group.chars().filter(char::is_ascii_digit).collect();
        let (Ok(group @ 1..=32), Some(name)) = (group.parse::<usize>(), rest.split('"').nth(1))
        else {
            continue;
        };
        if names.len() < group {
            names.resize(group, String::new());
        }
        names[group - 1] = name.chars().take(LAYOUT_NAME).collect();
    }
    names
}

/// The notice about the keyboard's state. `layout` names the active layout when it is not
/// the first one.
pub fn keyboard_notice(caps: bool, num: bool, layout: Option<&str>) -> String {
    let locks = match (caps, num) {
        (true, true) => "Caps lock and Num lock are ON.",
        (true, false) => "Caps lock is ON.",
        (false, true) => "Num lock is ON.",
        (false, false) => "",
    };
    match layout {
        None => locks.into(),
        Some(layout) if locks.is_empty() => format!("Keyboard layout: {layout}"),
        Some(layout) if caps && num => format!("{locks} Keyboard layout: {layout}"),
        Some(layout) => format!("{locks} Kb layout: {layout}"),
    }
}

/// The colours the lock draws with, as sRGB `[r, g, b, a]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LockPalette {
    pub bg: [f32; 4],
    pub field: [f32; 4],
    pub raised: [f32; 4],
    pub primary: [f32; 4],
    pub on_primary: [f32; 4],
    pub ink: [f32; 4],
    pub muted: [f32; 4],
    pub danger: [f32; 4],
}

const MAX_TOKENS_FILE: u64 = 64 * 1024;

/// Reads at most `limit` bytes from a regular file, `None` when absent. The
/// lock reads files on its own thread, so a FIFO or an endless file must not
/// block it.
pub fn read_bounded(file: &Path, limit: u64) -> Result<Option<String>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let handle = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(file)
    {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(handle.metadata()?.is_file(), "not a regular file");
    let mut text = String::new();
    handle.take(limit + 1).read_to_string(&mut text)?;
    ensure!(text.len() as u64 <= limit, "larger than {limit} bytes");
    Ok(Some(text))
}

impl Default for LockPalette {
    fn default() -> Self {
        Self {
            bg: [0.047, 0.055, 0.075, 1.0],
            field: [0.106, 0.118, 0.149, 1.0],
            raised: [0.145, 0.161, 0.2, 1.0],
            primary: [0.78, 0.682, 0.482, 1.0],
            on_primary: [0.145, 0.118, 0.063, 1.0],
            ink: [0.93, 0.89, 0.80, 1.0],
            muted: [0.78, 0.765, 0.725, 1.0],
            danger: [1.0, 0.706, 0.671, 1.0],
        }
    }
}

#[derive(serde::Deserialize)]
struct TokenFile {
    colors: std::collections::HashMap<String, String>,
}

pub(crate) fn parse_hex(text: &str) -> Option<[f32; 4]> {
    let digits = text.strip_prefix('#')?;
    if !matches!(digits.len(), 6 | 8) || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |index: usize| {
        digits
            .get(index * 2..index * 2 + 2)
            .and_then(|pair| u8::from_str_radix(pair, 16).ok())
            .map(|value| f32::from(value) / 255.0)
    };
    let alpha = if digits.len() == 8 { channel(3)? } else { 1.0 };
    Some([channel(0)?, channel(1)?, channel(2)?, alpha])
}

/// Every well-formed colour of `<config>/tokens.json`, empty on any problem.
pub fn token_colors(config: Option<&Path>) -> BTreeMap<String, [f32; 4]> {
    config
        .and_then(|root| {
            read_bounded(&root.join("tokens.json"), MAX_TOKENS_FILE)
                .ok()
                .flatten()
        })
        .and_then(|text| parse_tokens(&text).ok())
        .unwrap_or_default()
}

fn parse_tokens(text: &str) -> Result<BTreeMap<String, [f32; 4]>> {
    let file: TokenFile = serde_json::from_str(text).context("tokens.json is malformed")?;
    Ok(file
        .colors
        .into_iter()
        .filter_map(|(name, value)| Some((name, parse_hex(&value)?)))
        .collect())
}

/// Colours of another JSON file by role: `roles` maps each role to a member of the file's
/// `object`, whose values are `rrggbb[aa]` with or without a `#`. One missing or malformed
/// colour fails them all, so the lock never mixes two themes.
pub fn role_colors(
    file: &Path,
    object: &str,
    roles: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, [f32; 4]>> {
    let text = read_bounded(file, MAX_TOKENS_FILE)?.context("no such file")?;
    let value: Value = serde_json::from_str(&text).context("malformed JSON")?;
    let colors = value
        .get(object)
        .with_context(|| format!("{object:?} is missing"))?;
    roles
        .iter()
        .map(|(role, name)| {
            let color = colors
                .get(name)
                .and_then(Value::as_str)
                .and_then(|text| parse_hex(&format!("#{}", text.trim_start_matches('#'))))
                .with_context(|| format!("colour {name:?} is missing or malformed"))?;
            Ok((role.clone(), color))
        })
        .collect()
}

impl LockPalette {
    /// Maps the core tokens of a `tokens.json` onto the lock's roles. A missing
    /// or malformed token fails the whole palette so the colours never mix two
    /// themes.
    pub fn from_tokens(text: &str) -> Result<Self> {
        Self::from_colors(&parse_tokens(text)?)
    }

    /// The palette of sRGB `colors` by token name.
    pub fn from_colors(colors: &BTreeMap<String, [f32; 4]>) -> Result<Self> {
        let token = |name: &str| -> Result<[f32; 4]> {
            colors
                .get(name)
                .copied()
                .with_context(|| format!("token {name:?} is missing or not #rrggbb[aa]"))
        };
        // Without a wallpaper a translucent background would show whatever the
        // compositor draws beneath the lock surface.
        let mut bg = token("background")?;
        bg[3] = 1.0;
        Ok(Self {
            bg,
            field: token("surface")?,
            raised: token("surface-raised")?,
            primary: token("primary")?,
            on_primary: token("on-primary")?,
            ink: token("text")?,
            muted: token("text-muted")?,
            danger: token("danger")?,
        })
    }

    /// The palette for `<config>/tokens.json`. It never fails: an exiting lock
    /// client leaves the session locked with no password field, so every
    /// problem is logged and the default is used.
    pub fn load(config: Option<&Path>) -> Self {
        let Some(config) = config else {
            return Self::default();
        };
        let file = config.join("tokens.json");
        let text = match read_bounded(&file, MAX_TOKENS_FILE) {
            Ok(Some(text)) => text,
            Ok(None) => return Self::default(),
            Err(error) => {
                eprintln!(
                    "hearth-lock: cannot read {}: {error:#}; using default colours",
                    file.display()
                );
                return Self::default();
            }
        };
        Self::from_tokens(&text).unwrap_or_else(|error| {
            eprintln!(
                "hearth-lock: {}: {error:#}; using default colours",
                file.display()
            );
            Self::default()
        })
    }
}

pub struct LockModel {
    palette: LockPalette,
    session: String,
    entry: Zeroizing<String>,
    pending: Option<Zeroizing<String>>,
    attempt: Option<String>,
    prompt: Option<String>,
    requests: u64,
    finger: Option<Fingerprint>,
    finger_message: Option<(Instant, String)>,
    account_lock: String,
    caps_lock: bool,
    num_lock: bool,
    layout: Option<String>,
    typed: entry::Motion,
    /// When the notice on show began blinking.
    flash: Option<Instant>,
    flash_step: u8,
    /// When the message about a failed password goes.
    failure_until: Option<Instant>,
    pub phase: Phase,
    pub message: String,
}

impl LockModel {
    pub fn new(session: String) -> Self {
        Self {
            palette: LockPalette::default(),
            typed: entry::Motion::new(&session),
            layout: None,
            session,
            entry: empty_entry(),
            pending: None,
            attempt: None,
            prompt: None,
            requests: 0,
            finger: None,
            finger_message: None,
            account_lock: String::new(),
            caps_lock: false,
            num_lock: false,
            flash: None,
            flash_step: FLASH_STEPS,
            failure_until: None,
            phase: Phase::Entry,
            message: String::new(),
        }
    }

    pub fn with_palette(mut self, palette: LockPalette) -> Self {
        self.set_palette(palette);
        self
    }

    pub fn set_palette(&mut self, palette: LockPalette) {
        self.palette = palette;
    }

    pub fn palette(&self) -> &LockPalette {
        &self.palette
    }

    fn start_flash(&mut self, now: Instant) {
        self.flash = Some(now);
        self.flash_step = 0;
    }

    /// Whether a notice is blinking and wants [`Self::expire`] called often.
    pub fn flashing(&self) -> bool {
        self.flash.is_some()
    }

    /// Characters entered, for the masked display only.
    pub fn entered(&self) -> usize {
        self.entry.chars().count()
    }

    pub fn set_locks(&mut self, caps: bool, num: bool) {
        self.caps_lock = caps;
        self.num_lock = num;
    }

    /// The name of the active keyboard layout when it is not the first one.
    pub fn set_layout(&mut self, layout: Option<String>) {
        self.layout = layout;
    }

    /// Whether PAM is checking and waits for nothing from the user.
    fn checking(&self) -> bool {
        self.phase == Phase::Authenticating && self.prompt.is_none()
    }

    /// Moves the password field's animations to `now`, reporting whether
    /// [`Self::entry_nodes`] changed. Without `motion` nothing moves by itself.
    pub fn animate(&mut self, now: Instant, motion: bool) -> bool {
        let count = self.entered();
        let checking = self.checking();
        self.typed.advance(count, checking, motion, now)
    }

    /// The shapes standing for the typed characters, and the spinner. They change with
    /// [`Self::animate`] and are drawn over [`Self::scene`].
    pub fn entry_nodes(&self, width: f32, height: f32, now: Instant, motion: bool) -> Vec<Value> {
        self.typed.nodes(
            core_layout(width, height).field,
            linear(self.palette.ink),
            linear(self.palette.primary),
            motion,
            now,
        )
    }

    pub fn key(&mut self, key: Key) -> Option<Input> {
        if self.phase == Phase::Unlocked {
            return None;
        }
        match key {
            Key::Text(text) => {
                let text = Zeroizing::new(text);
                if !text.chars().any(char::is_control)
                    && self.entry.len() + text.len() <= ENTRY_LIMIT
                {
                    self.entry.push_str(&text);
                }
                None
            }
            Key::Backspace => {
                self.entry.pop();
                None
            }
            Key::Clear => {
                self.entry = empty_entry();
                None
            }
            Key::Submit => self.submit(),
        }
    }

    fn submit(&mut self) -> Option<Input> {
        // Until the attempt answers, a second request would only be refused as busy.
        if self.phase == Phase::Authenticating && self.prompt.is_none() {
            return None;
        }
        match (self.attempt.clone(), self.prompt.take()) {
            (Some(attempt), Some(prompt_id)) => Some(Input::Reply {
                session: self.session.clone(),
                attempt,
                prompt_id,
                value: self.take_entry().to_string(),
            }),
            (Some(_), None) => None,
            (None, _) if self.entry.is_empty() => None,
            (None, _) => {
                self.requests += 1;
                self.pending = Some(self.take_entry());
                self.phase = Phase::Authenticating;
                self.message.clear();
                self.failure_until = None;
                self.account_lock.clear();
                Some(Input::Authenticate {
                    session: self.session.clone(),
                    request_id: format!("lock-{}", self.requests),
                })
            }
        }
    }

    pub fn event(&mut self, event: &Value) -> Option<Input> {
        let field = |name: &str| event.get(name).and_then(Value::as_str);
        if field("session").is_some_and(|s| s != self.session) {
            return None;
        }
        match field("type") {
            Some("started") if field("request_id") == Some(&format!("lock-{}", self.requests)) => {
                self.attempt = field("attempt").map(str::to_owned);
                None
            }
            Some("prompt") if self.current(field("attempt")) => {
                let text = field("text").unwrap_or_default();
                if event.get("response_required") != Some(&Value::Bool(true)) {
                    self.message = text.chars().take(200).collect();
                    // pam_faillock explains a locked account across two messages.
                    if text.starts_with("The account is locked") {
                        self.account_lock = self.message.clone();
                    } else if !self.account_lock.is_empty() && text.ends_with(" left to unlock)") {
                        self.account_lock.push(' ');
                        self.account_lock.extend(text.chars().take(200));
                    }
                    return None;
                }
                let prompt = field("prompt_id")?.to_owned();
                match self.pending.take() {
                    Some(secret) => Some(Input::Reply {
                        session: self.session.clone(),
                        attempt: self.attempt.clone()?,
                        prompt_id: prompt,
                        value: secret.to_string(),
                    }),
                    None => {
                        self.prompt = Some(prompt);
                        self.message = text.chars().take(200).collect();
                        None
                    }
                }
            }
            Some("result") if self.current(field("attempt")) => {
                self.attempt = None;
                self.prompt = None;
                self.pending = None;
                self.finger_message = None;
                if field("status") == Some("authenticated") {
                    self.unlock();
                } else {
                    self.phase = Phase::Entry;
                    let now = Instant::now();
                    self.failure_until = Some(now + FAILURE_MESSAGE);
                    self.start_flash(now);
                    self.message = match field("status") {
                        Some("denied") => "Wrong password".into(),
                        Some("account_denied") => "Account not permitted".into(),
                        Some("timeout") => "Timed out; try again".into(),
                        _ => "Authentication failed".into(),
                    };
                }
                None
            }
            Some("command_rejected")
                if self.phase == Phase::Authenticating && self.attempt.is_none() =>
            {
                self.pending = None;
                self.phase = Phase::Entry;
                self.message = "Authentication busy; try again".into();
                None
            }
            _ => None,
        }
    }

    fn unlock(&mut self) {
        self.phase = Phase::Unlocked;
        self.entry = empty_entry();
        self.pending = None;
        self.message.clear();
        self.failure_until = None;
        self.flash = None;
    }

    /// Abandons the password attempt of a failed supervisor for a new one.
    pub fn reset_password(&mut self, session: String) {
        if self.phase == Phase::Unlocked {
            return;
        }
        self.session = session;
        self.attempt = None;
        self.prompt = None;
        self.pending = None;
        self.phase = Phase::Entry;
        self.message = "Authentication failed".into();
        let now = Instant::now();
        self.failure_until = Some(now + FAILURE_MESSAGE);
        self.start_flash(now);
    }

    pub fn arm_fingerprint(&mut self, session: String, max_tries: u32, now: Instant) {
        self.finger = Some(Fingerprint {
            session,
            max_tries,
            tries: 0,
            errors: 0,
            requests: 0,
            attempt: None,
            in_flight: false,
            spoke: false,
            heard: false,
            retry_at: now,
        });
    }

    pub fn disarm_fingerprint(&mut self) {
        self.finger = None;
    }

    pub fn fingerprint(&self) -> Finger {
        match &self.finger {
            None => Finger::Off,
            Some(f) if f.tries >= f.max_tries => Finger::Exhausted,
            Some(f) if f.errors >= FINGER_ERRORS => Finger::Off,
            Some(f) if f.in_flight => Finger::Scanning,
            Some(_) => Finger::Waiting,
        }
    }

    /// Whether to offer the reader: it has answered, and still takes fingers.
    fn reader_ready(&self) -> bool {
        self.finger.as_ref().is_some_and(|f| f.heard)
            && matches!(self.fingerprint(), Finger::Waiting | Finger::Scanning)
    }

    /// The next fingerprint attempt, when one is due.
    pub fn start_fingerprint(&mut self, now: Instant) -> Option<Input> {
        if self.phase == Phase::Unlocked || self.fingerprint() != Finger::Waiting {
            return None;
        }
        let finger = self.finger.as_mut()?;
        if now < finger.retry_at {
            return None;
        }
        finger.requests += 1;
        finger.in_flight = true;
        finger.spoke = false;
        Some(Input::Authenticate {
            session: finger.session.clone(),
            request_id: format!("finger-{}", finger.requests),
        })
    }

    /// Events of the fingerprint supervisor. It is never sent the password: an
    /// attempt that asks for input is cancelled.
    pub fn fingerprint_event(&mut self, event: &Value, now: Instant) -> Option<Input> {
        if self.phase == Phase::Unlocked {
            return None;
        }
        let finger = self.finger.as_mut()?;
        let field = |name: &str| event.get(name).and_then(Value::as_str);
        if field("session") != Some(finger.session.as_str()) {
            if field("type") == Some("command_rejected")
                && finger.in_flight
                && finger.attempt.is_none()
            {
                finger.in_flight = false;
                finger.errors += 1;
                finger.retry_at = now + FINGER_RETRY;
            }
            return None;
        }
        let current = field("attempt").is_some() && field("attempt") == finger.attempt.as_deref();
        match field("type") {
            Some("started")
                if finger.in_flight
                    && field("request_id") == Some(&format!("finger-{}", finger.requests)) =>
            {
                finger.attempt = field("attempt").map(str::to_owned);
                None
            }
            Some("prompt") if current => {
                if event.get("response_required") == Some(&Value::Bool(false)) {
                    finger.spoke = true;
                    finger.heard = true;
                    return None;
                }
                Some(Input::Cancel {
                    session: finger.session.clone(),
                    attempt: finger.attempt.clone()?,
                })
            }
            Some("result") if current => {
                finger.attempt = None;
                finger.in_flight = false;
                finger.retry_at = now + FINGER_RETRY;
                let message = match field("status") {
                    // A policy that succeeds without ever addressing the user
                    // checked no finger.
                    Some("authenticated") if finger.spoke => {
                        self.attempt = None;
                        self.prompt = None;
                        self.unlock();
                        return None;
                    }
                    Some("denied") if finger.spoke => {
                        finger.tries += 1;
                        finger.errors = 0;
                        format!(
                            "Fingerprint not recognized ({}/{})",
                            finger.tries, finger.max_tries
                        )
                    }
                    // The deadline passed with no finger on the reader.
                    Some("timeout") => {
                        finger.errors = 0;
                        finger.retry_at = now;
                        return None;
                    }
                    _ => {
                        finger.errors += 1;
                        // A reader that never answered is not worth a notice.
                        if finger.errors < FINGER_ERRORS || !finger.heard {
                            return None;
                        }
                        "Fingerprint unavailable".into()
                    }
                };
                self.finger_message = Some((now + FINGER_MESSAGE, message));
                self.start_flash(now);
                None
            }
            _ => None,
        }
    }

    /// The fingerprint supervisor failed and was replaced by one for `session`.
    pub fn fingerprint_failed(&mut self, session: String, now: Instant) {
        if let Some(finger) = &mut self.finger {
            finger.session = session;
            finger.attempt = None;
            finger.in_flight = false;
            finger.errors += 1;
            finger.retry_at = now + FINGER_RETRY;
        }
    }

    /// Readers error around a suspend; give it another run of attempts.
    pub fn fingerprint_resume(&mut self, now: Instant) {
        if let Some(finger) = &mut self.finger {
            finger.errors = 0;
            finger.retry_at = now;
        }
    }

    /// Drops an expired notice, reporting whether the scene changed.
    pub fn expire(&mut self, now: Instant) -> bool {
        let expired = self
            .finger_message
            .as_ref()
            .is_some_and(|(at, _)| now >= *at);
        if expired {
            self.finger_message = None;
        }
        let mut changed = expired;
        if let Some(began) = self.flash {
            let steps = now.saturating_duration_since(began).as_millis() / FLASH_STEP.as_millis();
            let step = steps.min(u128::from(FLASH_STEPS)) as u8;
            changed |= step != self.flash_step;
            self.flash_step = step;
            if step >= FLASH_STEPS {
                self.flash = None;
            }
        }
        if self.failure_until.is_some_and(|at| now >= at) {
            self.failure_until = None;
            self.message.clear();
            changed = true;
        }
        changed
    }

    /// The line under the field: the most pressing thing to know.
    pub fn status(&self) -> String {
        if let Some((_, message)) = &self.finger_message {
            return message.clone();
        }
        if !self.account_lock.is_empty() {
            return self.account_lock.clone();
        }
        if !self.message.is_empty() {
            return if self.message == "Wrong password" && self.reader_ready() {
                "Wrong password; try again or use fingerprint".into()
            } else {
                self.message.clone()
            };
        }
        if self.fingerprint() == Finger::Exhausted {
            return "Maximum fingerprint attempts reached; use password".into();
        }
        keyboard_notice(self.caps_lock, self.num_lock, self.layout.as_deref())
    }

    fn take_entry(&mut self) -> Zeroizing<String> {
        std::mem::replace(&mut self.entry, empty_entry())
    }

    fn current(&self, attempt: Option<&str>) -> bool {
        attempt.is_some() && self.attempt.as_deref() == attempt
    }

    /// Whether the line under the field reports a failure.
    fn failing(&self) -> bool {
        self.finger_message.is_some()
            || !self.account_lock.is_empty()
            || self.failure_until.is_some()
    }

    /// What lies under everything on one output. `shader` is the `shader` member of a
    /// shader node drawn over the picture.
    pub fn backdrop(
        &self,
        width: f32,
        height: f32,
        picture: Option<&Backdrop>,
        shader: Option<&Value>,
    ) -> Vec<Value> {
        let bg = linear(self.palette.bg);
        let mut nodes = vec![
            json!({"key":"bg","kind":"rect","order":0,"bounds":[0, 0, width, height],"color":bg}),
        ];
        if let Some(b) = picture {
            // Cover the output, centred, keeping the wallpaper's aspect.
            let scale = (width / b.width as f32).max(height / b.height as f32);
            let (w, h) = (b.width as f32 * scale, b.height as f32 * scale);
            nodes.push(json!({"key":"backdrop","kind":"image","order":1,
                "bounds":[(width - w) / 2.0, (height - h) / 2.0, w, h],
                "image":{"width":b.width,"height":b.height,"rgba":b.rgba}}));
            if shader.is_none() {
                nodes.push(json!({"key":"scrim","kind":"rect","order":2,"bounds":[0, 0, width, height],"color":[0, 0, 0, 0.55]}));
            }
        }
        if let Some(shader) = shader {
            nodes.push(json!({"key":"backdrop-shader","kind":"shader","order":3,
                "bounds":[0, 0, width, height],"shader":shader}));
        }
        nodes
    }

    /// The padlock shown while the lock arrives and leaves, when there is a glyph for it.
    pub fn seal(&self, width: f32, height: f32, face: &Face) -> Option<Vec<Value>> {
        let (font, glyph) = face.icon_font.as_ref().zip(face.lock_icon.as_ref())?;
        let size = 144.0;
        let mut nodes = centered(
            "seal",
            None,
            0,
            [0.0, (height - size * 1.4) / 2.0, width, size * 1.4],
            glyph,
            size,
            linear(self.palette.ink),
        );
        nodes[1]["font_family"] = json!(font);
        Some(nodes.into())
    }

    /// Core nodes for one output of logical `width` x `height`. Their orders sit
    /// above the widgets'.
    pub fn scene(&self, width: f32, height: f32, face: &Face) -> Vec<Value> {
        let field = linear(self.palette.field);
        let raised = linear(self.palette.raised);
        let primary = linear(self.palette.primary);
        let ink = linear(self.palette.ink);
        let muted = linear(self.palette.muted);
        let core = core_layout(width, height);
        let [fx, fy, fw, fh] = core.field;
        let checking = self.checking();
        let mut nodes = Vec::new();
        let top = core.frame[1];
        let size = (core.frame[3] * 0.13).clamp(32.0, 96.0);
        nodes.push(json!({"key":"clock-box","kind":"group","order":20,
            "bounds":[0.0, top, width, size * 1.4],
            "layout":{"direction":"row","justify":"center","align":"end","gap":12}}));
        let digits = |key: &str, text: &str, size: f32, color: [f32; 4]| {
            let mut node = json!({"key":key,"kind":"text","parent":"clock-box","text":text,
                "font_size":size,"color":color,"letter_spacing":face.letter_spacing,"layout":{}});
            if let Some(family) = &face.font_family {
                node["font_family"] = json!(family);
            }
            node
        };
        nodes.push(digits(
            "clock",
            &format!("{}:{}", face.hours, face.minutes),
            size,
            face.clock_color.unwrap_or(ink),
        ));
        if let Some(meridiem) = &face.meridiem {
            nodes.push(digits("clock-meridiem", meridiem, size * 0.28, muted));
        }
        let mut date = centered(
            "date",
            None,
            20,
            [0.0, top + size * 1.4 + 4.0, width, 24.0],
            &face.date,
            13.0,
            face.date_color.unwrap_or(muted),
        );
        date[1]["letter_spacing"] = json!(face.letter_spacing / 2.0);
        nodes.extend(date);
        let mut frame = rounded("field", None, 20, core.field, 10.0, field);
        frame["border"] = json!([1, primary]);
        nodes.push(frame);
        // The spinner takes the icon's place.
        if let Some((font, glyph)) = face
            .icon_font
            .as_ref()
            .zip(face.lock_icon.as_ref())
            .filter(|_| !checking)
        {
            let mut icon = centered(
                "field-icon",
                None,
                21,
                [fx + 8.0, fy + (fh - 24.0) / 2.0, 32.0, 24.0],
                glyph,
                18.0,
                muted,
            );
            icon[1]["font_family"] = json!(font);
            nodes.extend(icon);
        }
        if checking || self.entry.is_empty() {
            let shown = if checking {
                "Loading…"
            } else if self.reader_ready() {
                "Type your password or touch the sensor"
            } else {
                "Type your password"
            };
            nodes.extend(centered(
                "entry",
                None,
                21,
                [fx + 44.0, fy + 13.0, fw - 88.0, 24.0],
                shown,
                14.0,
                if checking { primary } else { muted },
            ));
        }
        let (face_color, arrow) = if self.entered() > 0 {
            (primary, linear(self.palette.on_primary))
        } else {
            (raised, muted)
        };
        let submit = core.submit_area();
        let mut button = rounded("submit", None, 22, submit, submit[3] / 2.0, face_color);
        button["input"] = json!(true);
        let lit = |amount: f32| {
            let mut color = face_color;
            for (slot, to) in color.iter_mut().zip(ink) {
                *slot += (to - *slot) * amount;
            }
            color
        };
        button["states"] = json!({"hover":{"color":lit(0.12)},"pressed":{"color":lit(0.24)}});
        nodes.push(button);
        nodes.extend(centered(
            "submit-arrow",
            None,
            23,
            [submit[0], submit[1] + 3.0, submit[2], 26.0],
            "→",
            18.0,
            arrow,
        ));
        let status = self.status();
        let tone = if self.failing() {
            linear(self.palette.danger)
        } else {
            muted
        };
        let faint = |alpha: f32| [tone[0], tone[1], tone[2], tone[3] * alpha];
        let mut message = centered("message", None, 20, core.message, &status, 13.0, tone);
        message[1]["state"] = json!(if status.is_empty() {
            "gone"
        } else if self.flash_step % 2 == 1 {
            "dim"
        } else {
            ""
        });
        message[1]["states"] = json!({"gone":{"color":faint(0.0)},"dim":{"color":faint(0.3)}});
        message[1]["transition_ms"] = json!(FLASH_STEP.as_millis() as u64);
        nodes.extend(message);
        nodes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(model: &mut LockModel, text: &str) {
        assert!(model.key(Key::Text(text.into())).is_none());
    }
    fn started(model: &mut LockModel) {
        model.event(&json!({"type":"started","session":"s","attempt":"a1","request_id":"lock-1"}));
    }
    fn node<'a>(nodes: &'a [Value], key: &str) -> Option<&'a Value> {
        nodes.iter().find(|n| n["key"] == key)
    }

    fn armed(now: Instant) -> LockModel {
        let mut model = LockModel::new("s".into());
        model.arm_fingerprint("f".into(), 2, now);
        model
    }

    /// Runs one fingerprint attempt to `status`, with or without a module message.
    fn scan(model: &mut LockModel, now: Instant, attempt: &str, spoke: bool, status: &str) {
        let Some(Input::Authenticate { ref request_id, .. }) = model.start_fingerprint(now) else {
            panic!("no attempt was due");
        };
        model.fingerprint_event(
            &json!({"type":"started","session":"f","attempt":attempt,"request_id":request_id}),
            now,
        );
        if spoke {
            model.fingerprint_event(
                &json!({"type":"prompt","session":"f","attempt":attempt,"prompt_id":"p","text":"Place your finger","response_required":false}),
                now,
            );
        }
        model.fingerprint_event(
            &json!({"type":"result","session":"f","attempt":attempt,"status":status}),
            now,
        );
    }

    #[test]
    fn only_its_own_authenticated_attempt_unlocks() {
        let mut model = LockModel::new("s".into());
        model
            .event(&json!({"type":"result","session":"s","attempt":"a1","status":"authenticated"}));
        assert_eq!(
            model.phase,
            Phase::Entry,
            "a result before any attempt is ignored"
        );
        typed(&mut model, "hunter2");
        assert!(matches!(
            model.key(Key::Submit),
            Some(Input::Authenticate { .. })
        ));
        started(&mut model);
        model.event(
            &json!({"type":"result","session":"other","attempt":"a1","status":"authenticated"}),
        );
        model
            .event(&json!({"type":"result","session":"s","attempt":"a2","status":"authenticated"}));
        assert_eq!(
            model.phase,
            Phase::Authenticating,
            "foreign sessions and attempts are ignored"
        );
        model
            .event(&json!({"type":"result","session":"s","attempt":"a1","status":"authenticated"}));
        assert_eq!(model.phase, Phase::Unlocked);
    }

    #[test]
    fn a_finger_unlocks_only_after_the_module_addressed_the_user() {
        let now = Instant::now();
        let mut model = armed(now);
        scan(&mut model, now, "a1", false, "authenticated");
        assert_eq!(model.phase, Phase::Entry, "a silent success is refused");
        let later = now + FINGER_RETRY;
        scan(&mut model, later, "a2", true, "authenticated");
        assert_eq!(model.phase, Phase::Unlocked);
    }

    #[test]
    fn a_foreign_fingerprint_result_is_ignored() {
        let now = Instant::now();
        let mut model = armed(now);
        model.start_fingerprint(now);
        for (session, attempt) in [("f", "forged"), ("other", "a1"), ("s", "a1")] {
            model.fingerprint_event(
                &json!({"type":"result","session":session,"attempt":attempt,"status":"authenticated"}),
                now,
            );
        }
        model
            .event(&json!({"type":"result","session":"f","attempt":"a1","status":"authenticated"}));
        assert_eq!(model.phase, Phase::Entry);
    }

    #[test]
    fn rejected_fingers_are_counted_and_end_the_reader() {
        let now = Instant::now();
        let mut model = armed(now);
        scan(&mut model, now, "a1", true, "denied");
        assert_eq!(model.status(), "Fingerprint not recognized (1/2)");
        assert!(model.expire(now + FINGER_MESSAGE));
        scan(&mut model, now + FINGER_RETRY, "a2", true, "denied");
        assert_eq!(model.fingerprint(), Finger::Exhausted);
        assert!(
            model
                .start_fingerprint(now + Duration::from_secs(60))
                .is_none()
        );
        model.expire(now + Duration::from_secs(60));
        assert!(model.status().contains("use password"));
    }

    #[test]
    fn timeouts_are_free_and_errors_give_up_until_a_resume() {
        let mut now = Instant::now();
        let mut model = armed(now);
        for index in 0..10 {
            scan(&mut model, now, &format!("t{index}"), true, "timeout");
        }
        assert_eq!(model.fingerprint(), Finger::Waiting);
        for index in 0..FINGER_ERRORS {
            scan(&mut model, now, &format!("e{index}"), false, "denied");
            now += FINGER_RETRY;
        }
        assert_eq!(model.fingerprint(), Finger::Off);
        model.fingerprint_resume(now);
        assert_eq!(model.fingerprint(), Finger::Waiting);
    }

    #[test]
    fn a_fingerprint_policy_that_asks_for_input_is_cancelled() {
        let now = Instant::now();
        let mut model = armed(now);
        typed(&mut model, "secret");
        model.start_fingerprint(now);
        model.fingerprint_event(
            &json!({"type":"started","session":"f","attempt":"a1","request_id":"finger-1"}),
            now,
        );
        let answer = model.fingerprint_event(
            &json!({"type":"prompt","session":"f","attempt":"a1","prompt_id":"p","text":"Password:","response_required":true}),
            now,
        );
        assert!(matches!(answer, Some(Input::Cancel { .. })));
        assert_eq!(model.entered(), 6);
    }

    #[test]
    fn the_typed_secret_answers_the_first_prompt_once() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "pw");
        model.key(Key::Submit);
        assert_eq!(model.entered(), 0, "submitting clears the field");
        started(&mut model);
        let reply = model.event(&json!({"type":"prompt","session":"s","attempt":"a1","prompt_id":"p1","style":"echo_off","text":"Password:","response_required":true}));
        assert!(
            matches!(&reply, Some(Input::Reply { value, prompt_id, .. }) if value == "pw" && prompt_id == "p1")
        );
        let again = model.event(&json!({"type":"prompt","session":"s","attempt":"a1","prompt_id":"p2","style":"echo_off","text":"Token:","response_required":true}));
        assert!(again.is_none(), "a second prompt waits for new entry");
        assert_eq!(model.message, "Token:");
        typed(&mut model, "123");
        assert!(
            matches!(&model.key(Key::Submit), Some(Input::Reply { value, prompt_id, .. }) if value == "123" && prompt_id == "p2")
        );
    }

    #[test]
    fn a_second_submit_waits_for_the_running_attempt() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "one");
        assert!(model.key(Key::Submit).is_some());
        typed(&mut model, "two");
        assert!(model.key(Key::Submit).is_none());
        assert_eq!(model.entered(), 3, "the waiting entry is kept");
        started(&mut model);
        let reply = model.event(&json!({"type":"prompt","session":"s","attempt":"a1","prompt_id":"p1","style":"echo_off","text":"Password:","response_required":true}));
        assert!(matches!(&reply, Some(Input::Reply { value, .. }) if value == "one"));
    }

    #[test]
    fn failure_returns_to_entry_and_says_why() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "bad");
        model.key(Key::Submit);
        started(&mut model);
        model.event(&json!({"type":"result","session":"s","attempt":"a1","status":"denied"}));
        assert_eq!(model.phase, Phase::Entry);
        assert_eq!(model.message, "Wrong password");
        let nodes = model.scene(1920.0, 1080.0, &Face::default());
        assert_eq!(
            node(&nodes, "message").map(|n| n["text"].clone()),
            Some(json!("Wrong password"))
        );
        let failed = Instant::now();
        assert!(model.flashing());
        model.expire(failed + FLASH_STEP * u32::from(FLASH_STEPS));
        assert!(!model.flashing() && !model.message.is_empty());
        assert!(model.expire(failed + FAILURE_MESSAGE));
        assert!(model.status().is_empty(), "the notice goes by itself");
        assert!(
            model.key(Key::Submit).is_none(),
            "an empty field submits nothing"
        );
    }

    #[test]
    fn entry_is_bounded_and_rejects_control_text() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "a\u{7}");
        assert_eq!(model.entered(), 0);
        typed(&mut model, &"x".repeat(ENTRY_LIMIT));
        typed(&mut model, "y");
        assert_eq!(model.entered(), ENTRY_LIMIT);
        model.key(Key::Clear);
        assert_eq!(model.entered(), 0);
    }

    #[test]
    fn a_reader_that_never_answers_is_never_offered() {
        let mut now = Instant::now();
        let mut model = armed(now);
        let offered = |model: &LockModel| {
            serde_json::to_string(&model.scene(1920.0, 1080.0, &Face::default()))
                .unwrap_or_default()
                .contains("sensor")
        };
        assert!(!offered(&model), "no attempt has been answered yet");
        for index in 0..FINGER_ERRORS {
            scan(&mut model, now, &format!("e{index}"), false, "denied");
            now += FINGER_RETRY;
        }
        assert_eq!(model.fingerprint(), Finger::Off);
        assert!(model.status().is_empty() && !offered(&model));
        model.fingerprint_resume(now);
        scan(&mut model, now, "a", true, "timeout");
        assert!(offered(&model));
    }

    #[test]
    fn the_scene_never_contains_the_secret() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "s3cret");
        let now = Instant::now();
        model.animate(now, true);
        let settled = now + Duration::from_secs(2);
        for at in [now + Duration::from_millis(100), settled] {
            let mut nodes = model.scene(1920.0, 1080.0, &face());
            nodes.extend(model.entry_nodes(1920.0, 1080.0, at, true));
            let text = serde_json::to_string(&nodes).unwrap_or_default();
            assert!(!text.contains("s3cret"));
        }
        let nodes = model.entry_nodes(1920.0, 1080.0, settled, true);
        assert!(node(&nodes, "dot-5").is_some() && node(&nodes, "dot-6").is_none());
        typed(&mut model, &"x".repeat(500));
        model.animate(now, false);
        let [x, _, w, _] = core_layout(1920.0, 1080.0).field;
        let nodes = model.entry_nodes(1920.0, 1080.0, now, false);
        assert!(node(&nodes, "dot-505").is_some(), "the newest are shown");
        for dot in &nodes {
            let at = dot["bounds"][0].as_f64().unwrap_or_default() as f32;
            assert!(at > x + 40.0 && at + entry::DOT < x + w - 40.0);
        }
    }

    #[test]
    fn the_spinner_runs_only_while_pam_checks() {
        let now = Instant::now();
        let spinning = |model: &LockModel| {
            node(&model.entry_nodes(1920.0, 1080.0, now, true), "spinner").is_some()
        };
        let mut model = LockModel::new("s".into());
        typed(&mut model, "pw");
        model.animate(now, true);
        assert!(!spinning(&model));
        model.key(Key::Submit);
        assert!(model.animate(now, true) && spinning(&model));
        started(&mut model);
        model.event(&json!({"type":"result","session":"s","attempt":"a1","status":"denied"}));
        assert!(model.animate(now, true) && !spinning(&model));
    }

    #[test]
    fn the_keyboard_notice_names_locks_and_a_second_layout() {
        assert_eq!(keyboard_notice(false, false, None), "");
        assert_eq!(keyboard_notice(true, false, None), "Caps lock is ON.");
        assert_eq!(
            keyboard_notice(true, true, None),
            "Caps lock and Num lock are ON."
        );
        assert_eq!(
            keyboard_notice(false, false, Some("German")),
            "Keyboard layout: German"
        );
        assert_eq!(
            keyboard_notice(false, true, Some("German")),
            "Num lock is ON. Kb layout: German"
        );
        assert_eq!(
            keyboard_notice(true, true, Some("German")),
            "Caps lock and Num lock are ON. Keyboard layout: German"
        );
        let mut model = LockModel::new("s".into());
        model.set_layout(Some("German".into()));
        assert_eq!(model.status(), "Keyboard layout: German");
    }

    #[test]
    fn layout_names_come_from_the_keymap_by_group() {
        let keymap = "xkb_types {\n level_name[1]= \"Base\";\n};\nxkb_symbols {\n \
            name[1]=\"English (US)\";\n\tname[group2]=\"German\";\n key <AE01> { };\n};";
        assert_eq!(layout_names(keymap), ["English (US)", "German"]);
        assert!(layout_names("name[99999]=\"x\";\nname[0]=\"y\";").is_empty());
    }

    fn face() -> Face {
        Face {
            hours: "12".into(),
            minutes: "00".into(),
            date: "MONDAY • 15 DECEMBER".into(),
            ..Face::default()
        }
    }

    #[test]
    fn the_core_stacks_without_overlap_above_the_bottom_edge() {
        for (w, h) in [(1920.0, 1080.0), (800.0, 600.0), (3840.0, 2160.0)] {
            let core = core_layout(w, h);
            let clock = (core.frame[3] * 0.13).clamp(32.0, 96.0) * 1.4 + 28.0;
            assert!(core.frame[1] + clock <= core.avatar[1]);
            assert!(core.avatar[1] + core.avatar[3] <= core.field[1]);
            assert!(core.field[1] + core.field[3] <= core.message[1]);
            assert!(core.message[1] + core.message[3] <= core.session[1]);
            assert!(core.session[1] + core.session[3] <= h);
        }
    }

    #[test]
    fn the_backdrop_averages_and_covers_the_output() {
        // A 4x2 image: left half black, right half white.
        let data: Vec<u8> = (0..8)
            .flat_map(|i| {
                let v = if i % 4 < 2 { 0 } else { 255 };
                [v, v, v, 255]
            })
            .collect();
        let small = downscale(&data, 4, 2, 4, BACKDROP_WIDTH);
        assert_eq!(
            (small.width, small.height),
            (4, 2),
            "small images keep their size"
        );
        let wide: Vec<u8> = (0..256 * 2)
            .flat_map(|i| {
                let v = if i % 256 < 128 { 0 } else { 200 };
                [v, v, v, 255]
            })
            .collect();
        let backdrop = downscale(&wide, 256, 2, 4, BACKDROP_WIDTH);
        assert_eq!((backdrop.width, backdrop.height), (160, 2));
        assert_eq!(&backdrop.rgba[..4], &[0, 0, 0, 255]);
        assert_eq!(
            &backdrop.rgba[backdrop.rgba.len() - 4..],
            &[200, 200, 200, 255]
        );

        let model = LockModel::new("s".into());
        let nodes = model.backdrop(1920.0, 1080.0, Some(&backdrop), None);
        let bounds = node(&nodes, "backdrop").map(|n| n["bounds"].clone());
        assert_eq!(
            bounds.and_then(|b| b[3].as_f64()).map(|h| h >= 1080.0),
            Some(true),
            "the backdrop covers the output height"
        );
        assert!(node(&nodes, "scrim").is_some());
        let shader = json!({"name":"dream.wgsl"});
        let nodes = model.backdrop(1920.0, 1080.0, None, Some(&shader));
        assert_eq!(
            node(&nodes, "backdrop-shader").map(|n| n["shader"].clone()),
            Some(shader)
        );
    }

    const TOKENS: &str = r##"{"colors":{"background":"#102030","surface":"#405060","surface-raised":"#506070","primary":"#ff0000","on-primary":"#000000","text":"#00ff00","text-muted":"#0000ff80","danger":"#ff00ff","extra":"#ffffff"}}"##;

    #[test]
    fn tokens_map_onto_the_roles() {
        let palette = LockPalette::from_tokens(TOKENS).expect("valid tokens");
        assert_eq!(palette.primary, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(palette.ink, [0.0, 1.0, 0.0, 1.0]);
        assert!((palette.field[0] - 64.0 / 255.0).abs() < 1e-6);
        assert!((palette.bg[2] - 48.0 / 255.0).abs() < 1e-6);
        assert!((palette.muted[3] - 128.0 / 255.0).abs() < 1e-6);
        let clear = TOKENS.replace("#102030", "#10203000");
        let palette = LockPalette::from_tokens(&clear).expect("translucent background");
        assert_eq!(palette.bg[3], 1.0, "the background stays opaque");
    }

    #[test]
    fn a_bad_or_incomplete_token_file_is_an_error() {
        for text in [
            "not json",
            r#"{"colors":{}}"#,
            &TOKENS.replace("#ff0000", "red"),
            &TOKENS.replace("#102030", "#10203"),
        ] {
            assert!(LockPalette::from_tokens(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_lock_never_fails_over_its_theme() {
        let root = std::env::temp_dir().join(format!("hearth-lock-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create root");
        assert_eq!(LockPalette::load(None), LockPalette::default());
        assert_eq!(LockPalette::load(Some(&root)), LockPalette::default());
        assert_eq!(
            LockPalette::load(Some(&root.join("absent"))),
            LockPalette::default()
        );
        std::fs::write(root.join("tokens.json"), "{").expect("write");
        assert_eq!(LockPalette::load(Some(&root)), LockPalette::default());
        std::fs::write(root.join("tokens.json"), r##"{"colors":{"text":"#fff"}}"##).expect("write");
        assert_eq!(LockPalette::load(Some(&root)), LockPalette::default());
        std::fs::remove_file(root.join("tokens.json")).expect("remove");
        std::fs::create_dir(root.join("tokens.json")).expect("directory in place of file");
        assert_eq!(LockPalette::load(Some(&root)), LockPalette::default());
        std::fs::remove_dir(root.join("tokens.json")).expect("remove dir");
        let fifo = std::ffi::CString::new(root.join("tokens.json").as_os_str().as_encoded_bytes())
            .expect("path");
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(
            LockPalette::load(Some(&root)),
            LockPalette::default(),
            "a FIFO with no writer must not block the lock"
        );
        std::fs::remove_file(root.join("tokens.json")).expect("remove fifo");
        let padded = format!("{TOKENS}{}", " ".repeat(MAX_TOKENS_FILE as usize));
        std::fs::write(root.join("tokens.json"), padded).expect("write");
        assert_eq!(LockPalette::load(Some(&root)), LockPalette::default());
        std::fs::write(root.join("tokens.json"), TOKENS).expect("write");
        assert_ne!(LockPalette::load(Some(&root)), LockPalette::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn role_colours_come_whole_or_not_at_all() {
        let file = std::env::temp_dir().join(format!("hearth-lock-roles-{}", std::process::id()));
        let roles = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(role, name)| ((*role).to_owned(), (*name).to_owned()))
                .collect()
        };
        std::fs::write(
            &file,
            r##"{"colours":{"a":"ff0000","b":"#00ff00","c":"nope"}}"##,
        )
        .expect("write");
        let both = roles(&[("primary", "a"), ("text", "b")]);
        let colors = role_colors(&file, "colours", &both).expect("colours");
        assert_eq!(colors["primary"], [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(colors["text"], [0.0, 1.0, 0.0, 1.0]);
        assert!(role_colors(&file, "absent", &both).is_err());
        for bad in ["c", "missing"] {
            let mixed = roles(&[("primary", "a"), ("text", bad)]);
            assert!(role_colors(&file, "colours", &mixed).is_err(), "{bad}");
        }
        std::fs::remove_file(&file).expect("remove");
        assert!(role_colors(&file, "colours", &both).is_err());
    }

    #[test]
    fn the_scene_uses_the_palette() {
        let palette = LockPalette::from_tokens(TOKENS).expect("valid tokens");
        let nodes = LockModel::new("s".into())
            .with_palette(palette)
            .backdrop(800.0, 600.0, None, None);
        let expected = f64::from(linear([16.0 / 255.0, 0.0, 0.0, 1.0])[0]);
        assert_eq!(
            node(&nodes, "bg")
                .and_then(|n| n["color"][0].as_f64())
                .map(|v| (v - expected).abs() < 1e-5),
            Some(true)
        );
    }

    #[test]
    fn a_missing_wallpaper_is_an_error() {
        assert!(load_backdrop(Path::new("/nonexistent/wallpaper.png")).is_err());
    }
}
