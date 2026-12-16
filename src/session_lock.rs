//! Session-lock entry state. It only ever reports `Unlocked` for an
//! `authenticated` result of the attempt it started itself.

use crate::pam::Input;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{fs::File, io::BufReader, path::Path};
use zeroize::Zeroizing;

const ENTRY_LIMIT: usize = 4096;
/// Backdrop width in pixels. Bilinear upscaling alone shows a grid from much
/// smaller images, so the backdrop is also box-blurred on the CPU.
const BACKDROP_WIDTH: u32 = 160;
const BACKDROP_BLUR_RADIUS: usize = 3;
const BACKDROP_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

/// The clock and date with their measured advances, for centring.
pub struct Face {
    pub clock: String,
    pub clock_width: f32,
    pub date: String,
    pub date_width: f32,
}

pub struct Backdrop {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decodes a PNG wallpaper and box-averages it down to a small backdrop.
pub fn load_backdrop(path: &Path) -> Result<Backdrop> {
    let file = File::open(path).with_context(|| format!("Could not open {}", path.display()))?;
    ensure!(
        file.metadata()?.len() <= BACKDROP_SOURCE_BYTES,
        "Wallpaper exceeds 64 MiB"
    );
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
    ensure!(w > 0 && h > 0, "Wallpaper is empty");
    let mut backdrop = downscale(&data[..frame.buffer_size()], w, h, channels);
    // Three box passes approximate a Gaussian.
    for _ in 0..3 {
        box_blur(&mut backdrop, BACKDROP_BLUR_RADIUS);
    }
    Ok(backdrop)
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

fn downscale(data: &[u8], w: u32, h: u32, channels: usize) -> Backdrop {
    let bw = BACKDROP_WIDTH.min(w);
    let bh =
        ((u64::from(h) * u64::from(bw)).div_ceil(u64::from(w)) as u32).clamp(1, BACKDROP_WIDTH);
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

pub struct LockModel {
    session: String,
    entry: Zeroizing<String>,
    pending: Option<Zeroizing<String>>,
    attempt: Option<String>,
    prompt: Option<String>,
    requests: u64,
    pub phase: Phase,
    pub message: String,
}

impl LockModel {
    pub fn new(session: String) -> Self {
        Self {
            session,
            entry: empty_entry(),
            pending: None,
            attempt: None,
            prompt: None,
            requests: 0,
            phase: Phase::Entry,
            message: String::new(),
        }
    }

    /// Characters entered, for the masked display only.
    pub fn entered(&self) -> usize {
        self.entry.chars().count()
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
                self.message = "Checking…".into();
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
                if field("status") == Some("authenticated") {
                    self.phase = Phase::Unlocked;
                    self.message.clear();
                } else {
                    self.phase = Phase::Entry;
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

    fn take_entry(&mut self) -> Zeroizing<String> {
        std::mem::replace(&mut self.entry, empty_entry())
    }

    fn current(&self, attempt: Option<&str>) -> bool {
        attempt.is_some() && self.attempt.as_deref() == attempt
    }

    /// Scene nodes for one output of logical `width` x `height`.
    pub fn scene(
        &self,
        width: f32,
        height: f32,
        face: &Face,
        backdrop: Option<&Backdrop>,
    ) -> Vec<Value> {
        let lin = |c: [f32; 4]| [c[0].powf(2.2), c[1].powf(2.2), c[2].powf(2.2), c[3]];
        let bg = lin([0.047, 0.055, 0.075, 1.0]);
        let field = lin([0.145, 0.161, 0.2, 0.88]);
        let primary = lin([0.78, 0.682, 0.482, 1.0]);
        let ink = lin([0.93, 0.89, 0.80, 1.0]);
        let muted = lin([0.78, 0.765, 0.725, 1.0]);
        let (cx, cy) = (width / 2.0, height / 2.0);
        let field_w = 420.0f32.min(width - 40.0).max(80.0);
        let dots: String = "•".repeat(self.entered().min(32));
        let shown = match self.phase {
            Phase::Authenticating if self.prompt.is_none() => "Checking…".to_owned(),
            _ if dots.is_empty() => "Type your password".to_owned(),
            _ => dots,
        };
        let accent = if self.entered() > 0 { primary } else { muted };
        let mut nodes = vec![
            json!({"key":"bg","kind":"rect","order":0,"bounds":[0, 0, width, height],"color":bg}),
        ];
        if let Some(b) = backdrop {
            // Cover the output, centred, keeping the wallpaper's aspect.
            let scale = (width / b.width as f32).max(height / b.height as f32);
            let (w, h) = (b.width as f32 * scale, b.height as f32 * scale);
            nodes.push(json!({"key":"backdrop","kind":"image","order":1,
                "bounds":[(width - w) / 2.0, (height - h) / 2.0, w, h],
                "image":{"width":b.width,"height":b.height,"rgba":b.rgba}}));
            nodes.push(json!({"key":"scrim","kind":"rect","order":2,"bounds":[0, 0, width, height],"color":[0, 0, 0, 0.55]}));
        }
        nodes.extend([
            json!({"key":"clock","kind":"text","order":3,"bounds":[cx - face.clock_width / 2.0, cy - 230.0, face.clock_width + 8.0, 130],"text":face.clock,"font_size":96,"color":ink}),
            json!({"key":"date","kind":"text","order":3,"bounds":[cx - face.date_width / 2.0, cy - 96.0, face.date_width + 8.0, 28],"text":face.date,"font_size":18,"color":ink}),
            json!({"key":"field","kind":"rect","order":3,"bounds":[cx - field_w / 2.0, cy - 24.0, field_w, 48],"color":field}),
            json!({"key":"underline","kind":"rect","order":4,"bounds":[cx - field_w / 2.0, cy + 22.0, field_w, 2],"color":accent}),
            json!({"key":"entry","kind":"text","order":4,"bounds":[cx - field_w / 2.0 + 16.0, cy - 12.0, field_w - 32.0, 28],"text":shown,"font_size":18,"color":ink}),
            json!({"key":"message","kind":"text","order":3,"bounds":[cx - field_w / 2.0, cy + 40.0, field_w, 24],"text":self.message,"font_size":14,"color":muted}),
        ]);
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
    fn the_scene_never_contains_the_secret() {
        let mut model = LockModel::new("s".into());
        typed(&mut model, "s3cret");
        let text =
            serde_json::to_string(&model.scene(1920.0, 1080.0, &face(), None)).unwrap_or_default();
        assert!(!text.contains("s3cret"));
        assert!(text.contains("••••••"));
    }

    fn face() -> Face {
        Face {
            clock: "12:00".into(),
            clock_width: 200.0,
            date: "MONDAY • 15 DEC".into(),
            date_width: 160.0,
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
        let small = downscale(&data, 4, 2, 4);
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
        let backdrop = downscale(&wide, 256, 2, 4);
        assert_eq!((backdrop.width, backdrop.height), (160, 2));
        assert_eq!(&backdrop.rgba[..4], &[0, 0, 0, 255]);
        assert_eq!(
            &backdrop.rgba[backdrop.rgba.len() - 4..],
            &[200, 200, 200, 255]
        );

        let nodes = LockModel::new("s".into()).scene(1920.0, 1080.0, &face(), Some(&backdrop));
        let image = nodes.iter().find(|n| n["key"] == "backdrop");
        let bounds = image.map(|n| n["bounds"].clone());
        assert_eq!(
            bounds.and_then(|b| b[3].as_f64()).map(|h| h >= 1080.0),
            Some(true),
            "the backdrop covers the output height"
        );
        let clock = nodes.iter().find(|n| n["key"] == "clock");
        assert_eq!(
            clock.and_then(|n| n["bounds"][0].as_f64()),
            Some(860.0),
            "the clock is centred on its measured width"
        );
    }

    #[test]
    fn a_missing_wallpaper_is_an_error() {
        assert!(load_backdrop(Path::new("/nonexistent/wallpaper.png")).is_err());
    }
}
