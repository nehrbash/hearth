use anyhow::{Context, Result, ensure};
use glyphon::cosmic_text::{BufferRef, CacheKeyFlags};
use glyphon::{
    Attrs, Buffer, Cache, Color, Cursor, Edit, Editor, Family, FontSystem, Metrics, Resolution,
    Shaping, SwashCache, TextArea, TextAtlas, TextBounds, TextRenderer, Viewport, Weight, Wrap,
    fontdb,
};
use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;

use crate::gpu::Gpu;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Overflow {
    #[default]
    Clip,
    Wrap,
    Ellipsis,
}

const BUNDLED_FAMILIES: Families = Families {
    default: Cow::Borrowed("DejaVu Sans"),
    mono: Cow::Borrowed("DejaVu Sans Mono"),
};

/// `fonts/families.json` of a config root.
#[derive(serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Families {
    default: Cow<'static, str>,
    mono: Cow<'static, str>,
}

impl Default for Families {
    fn default() -> Self {
        BUNDLED_FAMILIES
    }
}

/// The family of text that names none.
pub fn default_family() -> &'static str {
    static BUNDLED: Families = BUNDLED_FAMILIES;
    &CONFIG_FONTS
        .get()
        .map_or(&BUNDLED, |fonts| &fonts.families)
        .default
}

/// The family of code in documents.
pub fn mono_family() -> &'static str {
    static BUNDLED: Families = BUNDLED_FAMILIES;
    &CONFIG_FONTS
        .get()
        .map_or(&BUNDLED, |fonts| &fonts.families)
        .mono
}

pub const MAX_LETTER_SPACING: f32 = 100.0;

#[derive(Clone, Copy, Debug)]
pub struct Font<'a> {
    pub family: &'a str,
    pub weight: u16,
    /// Extra logical pixels after each glyph.
    pub letter_spacing: f32,
}

impl PartialEq for Font<'_> {
    fn eq(&self, other: &Self) -> bool {
        // Bits keep `Eq` sound for the float.
        (self.family, self.weight, self.letter_spacing.to_bits())
            == (other.family, other.weight, other.letter_spacing.to_bits())
    }
}

impl Eq for Font<'_> {}

impl Default for Font<'_> {
    fn default() -> Self {
        Self {
            family: default_family(),
            weight: 400,
            letter_spacing: 0.0,
        }
    }
}

pub(crate) fn valid_letter_spacing(spacing: f32) -> bool {
    (-MAX_LETTER_SPACING..=MAX_LETTER_SPACING).contains(&spacing)
}

#[derive(Clone, Debug, PartialEq)]
/// How a byte range of a label's text differs from the label.
pub struct Span {
    pub range: std::ops::Range<usize>,
    pub color: [u8; 4],
    pub weight: u16,
    pub mono: bool,
    pub italic: bool,
    /// Font size as a fraction of the label's; the line height stays the label's.
    pub size: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Label {
    pub text: String,
    pub bounds: [f32; 4],
    pub font_size: f32,
    pub color: [u8; 4],
    pub family: String,
    pub weight: u16,
    /// Extra pixels after each glyph.
    pub letter_spacing: f32,
    pub overflow: Overflow,
    pub clip: Option<[f32; 4]>,
    /// Ordered and disjoint; text between spans keeps the label's own style.
    pub spans: Vec<Span>,
    /// How far glyphs may draw past the bounds' left and right edges.
    pub bleed: f32,
}

impl Label {
    pub fn new(text: impl Into<String>, bounds: [f32; 4], font_size: f32, color: [u8; 4]) -> Self {
        Self {
            text: text.into(),
            bounds,
            font_size,
            color,
            family: default_family().into(),
            weight: 400,
            letter_spacing: 0.0,
            overflow: Overflow::Clip,
            clip: None,
            spans: Vec::new(),
            bleed: 0.0,
        }
    }

    pub fn bold(mut self) -> Self {
        self.weight = 700;
        self
    }

    pub fn with_family(mut self, family: impl Into<String>) -> Self {
        self.family = family.into();
        self
    }

    pub fn wrap(mut self) -> Self {
        self.overflow = Overflow::Wrap;
        self
    }

    /// Show one line, marking any omitted content with an ellipsis.
    pub fn ellipsis(mut self) -> Self {
        self.overflow = Overflow::Ellipsis;
        self
    }

    pub fn with_clip(mut self, bounds: [f32; 4]) -> Self {
        self.clip = Some(bounds);
        self
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            valid_bounds(self.bounds),
            "Text bounds must be finite and nonnegative in size"
        );
        ensure!(
            self.clip.is_none_or(valid_bounds),
            "Text clipping bounds must be finite and nonnegative in size"
        );
        ensure!(
            self.font_size.is_finite()
                && self.font_size > 0.0
                && (self.font_size * 1.35).is_finite(),
            "Font size must be finite and positive"
        );
        ensure!(
            (1..=1000).contains(&self.weight),
            "Font weight must be between 1 and 1000"
        );
        // Unbounded by the node limit: spacing here is already scaled to surface pixels.
        ensure!(
            self.letter_spacing.is_finite(),
            "Letter spacing must be finite"
        );
        let mut end = 0;
        for span in &self.spans {
            ensure!(
                span.range.start >= end
                    && self.text.get(span.range.clone()).is_some()
                    && span.size.is_finite()
                    && span.size > 0.0,
                "Text spans must be ordered ranges of the text"
            );
            end = span.range.end;
        }
        ensure!(
            self.bleed.is_finite() && self.bleed >= 0.0,
            "Text bleed must be finite and nonnegative"
        );
        Ok(())
    }

    fn text_bounds(&self) -> TextBounds {
        let [x, y, width, height] = self.bounds;
        let mut edges = [x - self.bleed, y, x + width + self.bleed, y + height];
        if let Some([clip_x, clip_y, clip_width, clip_height]) = self.clip {
            edges[0] = edges[0].max(clip_x);
            edges[1] = edges[1].max(clip_y);
            edges[2] = edges[2].min(clip_x + clip_width).max(edges[0]);
            edges[3] = edges[3].min(clip_y + clip_height).max(edges[1]);
        }
        let left = edges[0].ceil() as i32;
        let top = edges[1].ceil() as i32;
        TextBounds {
            left,
            top,
            right: (edges[2].floor() as i32).max(left),
            bottom: (edges[3].floor() as i32).max(top),
        }
    }
}

fn valid_bounds([x, y, width, height]: [f32; 4]) -> bool {
    [x, y, width, height, x + width, y + height]
        .iter()
        .all(|value| value.is_finite())
        && width >= 0.0
        && height >= 0.0
}

const MAX_FONT_FILES: usize = 64;
const MAX_FONT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_FAMILIES_BYTES: u64 = 4096;

struct ConfigFonts {
    files: Vec<Vec<u8>>,
    families: Families,
}
static CONFIG_FONTS: std::sync::OnceLock<ConfigFonts> = std::sync::OnceLock::new();

/// Loads the config root's fonts for this process. Call it before any text is shaped:
/// measuring and drawing must agree on the font set, so a second call is refused.
pub fn load_config_fonts(directory: &std::path::Path) -> Result<()> {
    let mut paths: Vec<_> = std::fs::read_dir(directory)
        .with_context(|| format!("Cannot read fonts in {}", directory.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()?;
    paths.retain(|path| {
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| matches!(extension, "ttf" | "otf"))
    });
    paths.sort();
    ensure!(
        paths.len() <= MAX_FONT_FILES,
        "{} holds more than {MAX_FONT_FILES} fonts",
        directory.display()
    );
    let mut fonts = Vec::with_capacity(paths.len());
    for path in paths {
        let metadata = std::fs::metadata(&path)?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_FONT_BYTES,
            "Font {} must be a regular file of at most 32 MiB",
            path.display()
        );
        let bytes = std::fs::read(&path)?;
        let mut probe = fontdb::Database::new();
        probe.load_font_data(bytes.clone());
        ensure!(!probe.is_empty(), "{} is not a font", path.display());
        fonts.push(bytes);
    }
    let path = directory.join("families.json");
    let families = if path.exists() {
        ensure!(
            std::fs::metadata(&path)?.len() <= MAX_FAMILIES_BYTES,
            "{} exceeds {MAX_FAMILIES_BYTES} bytes",
            path.display()
        );
        serde_json::from_slice(&std::fs::read(&path)?)
            .with_context(|| format!("{} is malformed", path.display()))?
    } else {
        Families::default()
    };
    CONFIG_FONTS
        .set(ConfigFonts {
            files: fonts,
            families,
        })
        .map_err(|_| anyhow::anyhow!("Config fonts are already loaded"))
}

fn font_system(include_system_fonts: bool) -> FontSystem {
    let mut database = fontdb::Database::new();
    if include_system_fonts {
        database.load_system_fonts();
    }
    for bytes in CONFIG_FONTS
        .get()
        .into_iter()
        .flat_map(|fonts| &fonts.files)
    {
        database.load_font_data(bytes.clone());
    }
    for bytes in [
        include_bytes!("../assets/fonts/DejaVuSans.ttf").as_slice(),
        include_bytes!("../assets/fonts/DejaVuSans-Bold.ttf").as_slice(),
        include_bytes!("../assets/fonts/DejaVuSansMono.ttf").as_slice(),
        include_bytes!("../assets/fonts/DejaVuSansMono-Bold.ttf").as_slice(),
        include_bytes!("../assets/fonts/DejaVuSerif.ttf").as_slice(),
        include_bytes!("../assets/fonts/NotoColorEmoji.ttf").as_slice(),
    ] {
        database.load_font_data(bytes.to_vec());
    }
    database.set_sans_serif_family("DejaVu Sans");
    database.set_serif_family("DejaVu Serif");
    FontSystem::new_with_locale_and_db("en-US".into(), database)
}

/// The weight FAMILY has nearest to WEIGHT. Without an exact face cosmic-text leaves the
/// family for any other font.
fn nearest_weight(font_system: &FontSystem, family: &str, weight: u16) -> Weight {
    font_system
        .db()
        .faces()
        .filter(|face| face.style == fontdb::Style::Normal)
        .filter(|face| face.families.iter().any(|(name, _)| name == family))
        .map(|face| face.weight)
        .min_by_key(|own| own.0.abs_diff(weight))
        .unwrap_or(Weight(weight))
}

fn shape(font_system: &mut FontSystem, label: &Label) -> Buffer {
    if label.overflow == Overflow::Ellipsis {
        shape_ellipsis(font_system, label)
    } else {
        shape_with_height(font_system, label, Some(label.bounds[3]))
    }
}

fn shape_with_height(font_system: &mut FontSystem, label: &Label, height: Option<f32>) -> Buffer {
    let mut buffer = Buffer::new(
        font_system,
        Metrics::new(label.font_size, label.font_size * 1.35),
    );
    buffer.set_size(font_system, Some(label.bounds[2]), height);
    buffer.set_wrap(
        font_system,
        match label.overflow {
            Overflow::Clip | Overflow::Ellipsis => Wrap::None,
            Overflow::Wrap => Wrap::WordOrGlyph,
        },
    );
    let mut attrs = Attrs::new()
        .family(Family::Name(&label.family))
        .weight(nearest_weight(font_system, &label.family, label.weight));
    if label.letter_spacing != 0.0 {
        // cosmic-text tracks in em.
        attrs = attrs.letter_spacing(label.letter_spacing / label.font_size);
    }
    if label.spans.is_empty() {
        buffer.set_text(font_system, &label.text, &attrs, Shaping::Advanced, None);
    } else {
        let mut pieces = Vec::with_capacity(label.spans.len() * 2 + 1);
        let mut at = 0;
        for (index, span) in label.spans.iter().enumerate() {
            if span.range.start > at {
                pieces.push((&label.text[at..span.range.start], attrs.clone()));
            }
            at = span.range.end;
            let [r, g, b, a] = span.color;
            let family = if span.mono {
                mono_family()
            } else {
                &label.family
            };
            let mut own = attrs
                .clone()
                .family(Family::Name(family))
                .color(Color::rgba(r, g, b, a))
                .weight(nearest_weight(font_system, family, span.weight))
                .metadata(index);
            if span.italic {
                own = own.cache_key_flags(CacheKeyFlags::FAKE_ITALIC);
            }
            if span.size != 1.0 {
                own = own.metrics(Metrics::new(
                    label.font_size * span.size,
                    label.font_size * 1.35,
                ));
            }
            pieces.push((&label.text[span.range.clone()], own));
        }
        if at < label.text.len() {
            pieces.push((&label.text[at..], attrs.clone()));
        }
        buffer.set_rich_text(font_system, pieces, &attrs, Shaping::Advanced, None);
    }
    buffer.shape_until_scroll(font_system, false);
    buffer
}

/// Shapes a label with the measuring fonts at any height, and hands the lines to `read`.
/// `None` when the shaper is unusable.
pub(crate) fn with_shaped<R>(label: &Label, read: impl FnOnce(&Buffer) -> R) -> Option<R> {
    let mut guard = MEASURER.lock().ok()?;
    Some(read(&shape_with_height(&mut guard.0, label, None)))
}

fn shape_ellipsis(font_system: &mut FontSystem, label: &Label) -> Buffer {
    let mut candidate = label.clone();
    candidate.overflow = Overflow::Clip;
    if label.bounds[3] < label.font_size * 1.35 {
        candidate.text.clear();
        return shape_with_height(font_system, &candidate, Some(label.bounds[3]));
    }
    let first_line = label.text.split(['\r', '\n']).next().unwrap_or_default();
    candidate.text = first_line.to_owned();
    let original = shape_with_height(font_system, &candidate, Some(label.bounds[3]));
    if first_line.len() == label.text.len() && fits_width(&original, label.bounds[2]) {
        return original;
    }
    candidate.text = "…".into();
    let mut best = shape_with_height(font_system, &candidate, Some(label.bounds[3]));
    if !fits_width(&best, label.bounds[2]) {
        candidate.text.clear();
        return shape_with_height(font_system, &candidate, Some(label.bounds[3]));
    }
    let boundaries: Vec<_> = std::iter::once(0)
        .chain(
            first_line
                .grapheme_indices(true)
                .map(|(index, grapheme)| index + grapheme.len()),
        )
        .collect();
    let mut low = 0;
    let mut high = boundaries.len();
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        candidate.text = format!("{}…", &first_line[..boundaries[middle]]);
        let buffer = shape_with_height(font_system, &candidate, Some(label.bounds[3]));
        if fits_width(&buffer, label.bounds[2]) {
            low = middle;
            best = buffer;
        } else {
            high = middle;
        }
    }
    best
}

type Shape = (u32, bool, Option<u32>, u16, u32);
type FamilySizes = std::collections::HashMap<Shape, std::collections::HashMap<String, [f32; 2]>>;

/// Text is the inner key so a hit borrows `&str` instead of allocating a key.
#[derive(Default)]
struct MeasureCache {
    sizes: std::collections::HashMap<String, FamilySizes>,
    len: usize,
}
impl MeasureCache {
    const LIMIT: usize = 4096;
    fn get(&self, text: &str, family: &str, shape: Shape) -> Option<[f32; 2]> {
        self.sizes.get(family)?.get(&shape)?.get(text).copied()
    }
    fn insert(&mut self, text: &str, family: &str, shape: Shape, size: [f32; 2]) {
        if self.len >= Self::LIMIT {
            self.sizes.clear();
            self.len = 0;
        }
        if self
            .sizes
            .entry(family.to_owned())
            .or_default()
            .entry(shape)
            .or_default()
            .insert(text.to_owned(), size)
            .is_none()
        {
            self.len += 1;
        }
    }
}

/// Measuring at commit time must not reload fonts; the cache spares re-shaping when layout
/// asks for the same leaf under the same width several times in one pass.
type Measurer = (FontSystem, MeasureCache);
static MEASURER: std::sync::LazyLock<std::sync::Mutex<Measurer>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new((font_system(false), Default::default())));

/// Straight-alpha sRGB pixels of one ellipsised line centred in the label's bounds.
pub(crate) fn raster_line(label: &Label) -> Result<Vec<u8>> {
    let [_, _, width, height] = label.bounds.map(f32::ceil);
    ensure!(
        (1.0..=4096.0).contains(&width) && (1.0..=512.0).contains(&height),
        "Invalid raster size"
    );
    let (width, height) = (width as usize, height as usize);
    let mut label = label.clone();
    label.overflow = Overflow::Ellipsis;
    label.bounds = [0.0, 0.0, width as f32, label.font_size * 1.35];
    let mut guard = MEASURER
        .lock()
        .map_err(|_| anyhow::anyhow!("Text shaper is unusable"))?;
    let fonts = &mut guard.0;
    let buffer = shape(fonts, &label);
    let line_width = buffer
        .layout_runs()
        .fold(0.0_f32, |w, run| w.max(run.line_w));
    let left = ((width as f32 - line_width) / 2.0).round() as i32;
    let top = ((height as f32 - label.font_size * 1.35) / 2.0).round() as i32;
    let [r, g, b, a] = label.color;
    let mut pixels = vec![0u8; width * height * 4];
    buffer.draw(
        fonts,
        &mut SwashCache::new(),
        Color::rgba(r, g, b, a),
        |x, y, w, h, color| {
            let [sr, sg, sb, sa] = color.as_rgba();
            if sa == 0 {
                return;
            }
            for dy in 0..h as i32 {
                for dx in 0..w as i32 {
                    let (px, py) = (x + left + dx, y + top + dy);
                    if px < 0 || py < 0 || px >= width as i32 || py >= height as i32 {
                        continue;
                    }
                    let at = (py as usize * width + px as usize) * 4;
                    let under = u32::from(pixels[at + 3]) * (255 - u32::from(sa)) / 255;
                    let out = u32::from(sa) + under;
                    for (channel, source) in [sr, sg, sb].into_iter().enumerate() {
                        let kept = u32::from(pixels[at + channel]) * under;
                        pixels[at + channel] =
                            ((u32::from(source) * u32::from(sa) + kept) / out) as u8;
                    }
                    pixels[at + 3] = out as u8;
                }
            }
        },
    );
    Ok(pixels)
}

/// Blending in linear light thins dark glyphs and thickens light ones, so opaque dark
/// text takes a heavier face to look as bold as light text of the same weight.
pub fn optical_weight([r, g, b, a]: [f32; 4], weight: u16) -> u16 {
    let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if a == 1.0 && luminance < 0.1 {
        weight.max((weight + 200).min(700))
    } else {
        weight
    }
}

/// `[width, height]` of `text` as an unclipped `Label` would draw it, in `font_size` units.
/// `Wrap` breaks lines at `width`; other overflows measure their first line, unbroken.
pub fn measure(
    text: &str,
    font_size: f32,
    font: Font,
    overflow: Overflow,
    width: Option<f32>,
) -> [f32; 2] {
    let line = (font_size * 1.35).ceil();
    let wrap = overflow == Overflow::Wrap;
    let text = if wrap {
        text
    } else {
        text.split(['\r', '\n']).next().unwrap_or_default()
    };
    if text.is_empty()
        || !font_size.is_finite()
        || font_size <= 0.0
        || !valid_letter_spacing(font.letter_spacing)
    {
        return [0.0, line.max(0.0)];
    }
    let width = width.filter(|w| wrap && w.is_finite()).map(|w| w.max(1.0));
    let shape = (
        font_size.to_bits(),
        wrap,
        width.map(f32::to_bits),
        font.weight,
        font.letter_spacing.to_bits(),
    );
    let Ok(mut guard) = MEASURER.lock() else {
        return [0.0, line];
    };
    let (fonts, cache) = &mut *guard;
    if let Some(size) = cache.get(text, font.family, shape) {
        return size;
    }
    let mut label = Label::new(
        text,
        [0.0, 0.0, width.unwrap_or(1e6), 1e6],
        font_size,
        [0; 4],
    )
    .with_family(font.family);
    label.weight = font.weight;
    label.letter_spacing = font.letter_spacing;
    if width.is_some() {
        label.overflow = Overflow::Wrap;
    }
    let buffer = shape_with_height(fonts, &label, None);
    let (widest, lines) = buffer
        .layout_runs()
        .fold((0.0_f32, 0_u32), |(w, n), run| (w.max(run.line_w), n + 1));
    let size = [widest.ceil(), line * lines.max(1) as f32];
    cache.insert(text, font.family, shape, size);
    size
}

fn fits_width(buffer: &Buffer, width: f32) -> bool {
    buffer
        .layout_runs()
        .all(|run| run.line_w.is_finite() && run.line_w <= width)
}

/// Check full fixture-font content against its layout and clipping bounds.
pub fn fully_visible(label: &Label) -> Result<bool> {
    fully_visible_with(&mut font_system(false), &mut SwashCache::new(), label)
}

fn fully_visible_with(
    fonts: &mut FontSystem,
    swash: &mut SwashCache,
    label: &Label,
) -> Result<bool> {
    label.validate()?;
    if label.text.len() > 4096
        || (label.overflow == Overflow::Ellipsis && label.text.contains(['\r', '\n']))
        || label.font_size > 512.0
        || label.color[3] == 0
        || label.bounds[2] == 0.0
        || label.bounds[3] == 0.0
    {
        return Ok(false);
    }
    // A bounded buffer exposes only visible runs and would hide overflowing lines.
    let buffer = shape_with_height(fonts, label, None);
    let clip = label.text_bounds();
    let [x, y, _, _] = label.bounds;
    for run in buffer.layout_runs() {
        if ![run.line_top, run.line_height, run.line_w]
            .iter()
            .all(|value| value.is_finite())
            || x < clip.left as f32
            || x + run.line_w > clip.right as f32
            || y + run.line_top < clip.top as f32
            || y + run.line_top + run.line_height > clip.bottom as f32
            || run.glyphs.iter().any(|glyph| glyph.glyph_id == 0)
        {
            return Ok(false);
        }
    }
    for run in buffer.layout_runs() {
        for glyph in run.glyphs {
            if x + glyph.x < clip.left as f32 || x + glyph.x + glyph.w > clip.right as f32 {
                return Ok(false);
            }
            let physical = glyph.physical((x, y), 1.0);
            let Some(image) = swash.get_image(fonts, physical.cache_key) else {
                if run
                    .text
                    .get(glyph.start..glyph.end)
                    .is_none_or(|text| !text.chars().all(char::is_whitespace))
                {
                    return Ok(false);
                }
                continue;
            };
            if image.placement.width == 0 || image.placement.height == 0 {
                continue;
            }
            let left = i64::from(physical.x) + i64::from(image.placement.left);
            let top =
                i64::from(physical.y) + run.line_y.round() as i64 - i64::from(image.placement.top);
            if left < i64::from(clip.left)
                || top < i64::from(clip.top)
                || left + i64::from(image.placement.width) > i64::from(clip.right)
                || top + i64::from(image.placement.height) > i64::from(clip.bottom)
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Ink box `[left, top, right, bottom]` in pixels of a single-line label drawn at the
/// origin, rasterised exactly as the renderer does; `None` for whitespace-only text.
/// `U+65E5 U+0301`: error text must stay legible when the glyph itself is missing.
fn codepoints(cluster: &str) -> String {
    cluster
        .chars()
        .map(|c| format!("U+{:04X}", u32::from(c)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn painted_edges(
    fonts: &mut FontSystem,
    swash: &mut SwashCache,
    label: &Label,
) -> std::result::Result<Option<[i64; 4]>, LayoutError> {
    let buffer = shape_with_height(fonts, label, None);
    let mut edges: Option<[i64; 4]> = None;
    for run in buffer.layout_runs() {
        for glyph in run.glyphs {
            let cluster = run.text.get(glyph.start..glyph.end).unwrap_or_default();
            if glyph.glyph_id == 0 && !cluster.chars().all(char::is_whitespace) {
                return Err((
                    "missing-glyph",
                    format!("No bundled glyph for {}", codepoints(cluster)),
                ));
            }
            let physical = glyph.physical((0.0, 0.0), 1.0);
            let Some(image) = swash.get_image(fonts, physical.cache_key) else {
                if cluster.chars().all(char::is_whitespace) {
                    continue;
                }
                return Err((
                    "missing-glyph",
                    format!("Cannot rasterise {}", codepoints(cluster)),
                ));
            };
            if image.placement.width == 0 || image.placement.height == 0 {
                continue;
            }
            let left = i64::from(physical.x) + i64::from(image.placement.left);
            let top =
                i64::from(physical.y) + run.line_y.round() as i64 - i64::from(image.placement.top);
            let glyph_edges = [
                left,
                top,
                left + i64::from(image.placement.width),
                top + i64::from(image.placement.height),
            ];
            edges = Some(edges.map_or(glyph_edges, |e| {
                [
                    e[0].min(glyph_edges[0]),
                    e[1].min(glyph_edges[1]),
                    e[2].max(glyph_edges[2]),
                    e[3].max(glyph_edges[3]),
                ]
            }));
        }
    }
    Ok(edges)
}

const MAX_LAYOUT_REQUEST: usize = 1024 * 1024;
const MAX_LAYOUT_ITEMS: usize = 512;
const MAX_LAYOUT_TEXT: usize = 256 * 1024;

/// Lays out a `hearth text-layout` request with the renderer's fonts and shaping.
/// Returns the reply and whether the request itself was well formed.
pub fn layout_json(input: &[u8]) -> (serde_json::Value, bool) {
    use serde_json::json;
    match parse_layout_request(input) {
        Ok(items) => {
            let mut fonts = font_system(false);
            let mut swash = SwashCache::new();
            let items: Vec<_> = items
                .iter()
                .map(|(text, width, size, carets)| {
                    match layout_item(&mut fonts, &mut swash, text, *width, *size, *carets) {
                        Ok((lines, inset, inset_width)) => {
                            let mut item = json!({
                                "ok": true,
                                "lines": lines.iter().map(|l| &l.text).collect::<Vec<_>>(),
                                "widths": lines.iter().map(|l| l.advance).collect::<Vec<_>>(),
                                "ink": lines.iter().map(|l| l.ink).collect::<Vec<_>>(),
                                "fully_visible": lines.iter().all(|l| l.fully_visible || l.ink.is_none()),
                                "left_overhang": lines.iter().filter_map(|l| l.ink).map(|e| (-e[0]).max(0)).max().unwrap_or(0),
                                "inset": inset,
                                "inset_width": inset_width,
                                "line_height": f64::from(*size) * 1.35,
                                "node_height": (size * 1.35).ceil(),
                                "height": lines.len() as f64 * f64::from(*size) * 1.35,
                            });
                            if *carets {
                                item["carets"] = json!(lines.iter().map(|line| json!({
                                    "start": line.start,
                                    "end": line.end,
                                    "points": line.carets.iter().map(|(index, x)| json!([index, x])).collect::<Vec<_>>(),
                                })).collect::<Vec<_>>());
                            }
                            item
                        }
                        Err((code, message)) => {
                            json!({"ok": false, "error": code, "message": message})
                        }
                    }
                })
                .collect();
            (json!({"ok": true, "items": items}), true)
        }
        Err(error) => (
            json!({"ok": false, "error": "bad-request", "message": format!("{error:#}")}),
            false,
        ),
    }
}

fn parse_layout_request(input: &[u8]) -> Result<Vec<(String, f32, f32, bool)>> {
    ensure!(input.len() <= MAX_LAYOUT_REQUEST, "Request exceeds 1 MiB");
    let value: serde_json::Value = serde_json::from_slice(input)?;
    let items = value
        .get("items")
        .and_then(serde_json::Value::as_array)
        .context("Request requires an items array")?;
    ensure!(
        (1..=MAX_LAYOUT_ITEMS).contains(&items.len()),
        "items must hold 1..{MAX_LAYOUT_ITEMS} entries"
    );
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let text = item
                .get("text")
                .and_then(serde_json::Value::as_str)
                .with_context(|| format!("items[{index}].text must be a string"))?;
            ensure!(
                text.len() <= MAX_LAYOUT_TEXT,
                "items[{index}].text exceeds {MAX_LAYOUT_TEXT} bytes"
            );
            ensure!(
                !text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
                "items[{index}].text contains control characters"
            );
            let number = |key: &str, range: std::ops::RangeInclusive<f64>| {
                item.get(key)
                    .and_then(serde_json::Value::as_f64)
                    .filter(|v| v.is_finite() && range.contains(v))
                    .map(|v| v as f32)
                    .with_context(|| format!("items[{index}].{key} must be a number in {range:?}"))
            };
            let carets = item
                .get("carets")
                .map(|value| value.as_bool().context("carets must be a boolean"))
                .transpose()?
                .unwrap_or(false);
            Ok((
                text.to_owned(),
                number("width", 1.0..=8192.0)?,
                number("font_size", 1.0..=512.0)?,
                carets,
            ))
        })
        .collect()
}

type LayoutError = (&'static str, String);

struct WrapOptions<'a> {
    inset: &'a str,
    inset_width: f32,
    include_carets: bool,
    source_offsets: Option<&'a [(usize, usize)]>,
}

struct SourceSpan {
    start: usize,
    end: usize,
    inset_bytes: usize,
}

/// Longest slice handed to the wrapping shaper at once; shaping a whole 200 KB
/// paragraph is superlinear, and greedy wrapping only needs the next window.
const WRAP_WINDOW: usize = 4096;

/// Lays out one item so every painted line is fully inside its native label.
/// Glyphs such as `T`, `Y` or `j` ink left of the pen origin, which the native
/// clip cuts, so every non-empty line then starts with the same measured run of
/// spaces; the returned text includes it.
fn layout_item(
    fonts: &mut FontSystem,
    swash: &mut SwashCache,
    text: &str,
    width: f32,
    font_size: f32,
    include_carets: bool,
) -> std::result::Result<(Vec<LaidOut>, usize, f32), LayoutError> {
    let node_height = (font_size * 1.35).ceil();
    let mut overhang = 0;
    let mut seen = std::collections::HashSet::new();
    for grapheme in text.graphemes(true) {
        if grapheme.chars().all(char::is_whitespace) || !seen.insert(grapheme) {
            continue;
        }
        let label = Label::new(
            grapheme,
            [0.0, 0.0, 8192.0, node_height],
            font_size,
            [255; 4],
        );
        if let Some([left, ..]) = painted_edges(fonts, swash, &label)? {
            overhang = overhang.max(-left);
        }
    }
    let advance = |fonts: &mut FontSystem, s: &str| {
        let label = Label::new(s, [0.0, 0.0, 8192.0, node_height], font_size, [255; 4]);
        shape_with_height(fonts, &label, None)
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0, f32::max)
    };
    let inset_width = |fonts: &mut FontSystem, spaces: usize| {
        advance(fonts, &format!("{}x", " ".repeat(spaces))) - advance(fonts, "x")
    };
    let mut spaces = 0;
    while overhang > 0 && (inset_width(fonts, spaces) as i64) < overhang && spaces < 8 {
        spaces += 1;
    }
    let source_offsets = include_carets.then(|| {
        text.char_indices()
            .enumerate()
            .map(|(index, (byte, _))| (byte, index))
            .chain([(text.len(), text.chars().count())])
            .collect::<Vec<_>>()
    });
    // Context such as kerning can shift the first glyph, so the render check decides.
    for spaces in spaces..spaces + 3 {
        let inset = " ".repeat(spaces);
        let inset_w = inset_width(fonts, spaces);
        let lines = layout(
            fonts,
            swash,
            text,
            width,
            font_size,
            WrapOptions {
                inset: &inset,
                inset_width: inset_w,
                include_carets,
                source_offsets: source_offsets.as_deref(),
            },
        )?;
        if lines
            .iter()
            .all(|line| line.fully_visible || line.ink.is_none())
        {
            return Ok((lines, spaces, inset_w));
        }
    }
    Err((
        "clipped",
        format!("Lines still clip at {font_size}px after a {spaces}-space inset"),
    ))
}

/// Wraps `text` with the renderer's shaper, then proves each line paints inside
/// `width` when reshaped alone as a single-line label at the same size.
fn layout(
    fonts: &mut FontSystem,
    swash: &mut SwashCache,
    text: &str,
    width: f32,
    font_size: f32,
    options: WrapOptions<'_>,
) -> std::result::Result<Vec<LaidOut>, LayoutError> {
    let mut lines = Vec::new();
    let mut hard_offset = 0;
    for original_hard in text.split('\n') {
        let hard = original_hard.strip_suffix('\r').unwrap_or(original_hard);
        let mut pending = vec![(0, hard.len(), (width - options.inset_width).max(1.0))];
        let mut first = true;
        while let Some((start, end, wrap_width)) = pending.pop() {
            let segment = &hard[start..end];
            let window = if segment.len() > WRAP_WINDOW {
                segment
                    .grapheme_indices(true)
                    .map(|(index, g)| index + g.len())
                    .take_while(|&index| index <= WRAP_WINDOW)
                    .last()
                    .unwrap_or_else(|| segment.graphemes(true).next().map_or(0, str::len))
            } else {
                segment.len()
            };
            let mut cuts = breaks(fonts, &segment[..window], wrap_width, font_size);
            if window < segment.len() {
                // The window's last line may continue past it; rewrap it with the rest.
                if cuts.len() > 2 {
                    cuts.pop();
                }
                pending.push((start + cuts[cuts.len() - 1], end, wrap_width));
            }
            if cuts.len() > 2 || window < segment.len() {
                // Process pieces in order; the stack pops the last pushed first.
                for pair in cuts.windows(2).rev() {
                    pending.push((start + pair[0], start + pair[1], wrap_width));
                }
                continue;
            }
            // Indentation is content at a hard line start; whitespace at a wrap point is not.
            let leading = if first || options.include_carets {
                0
            } else {
                segment.len() - segment.trim_start().len()
            };
            let line = if options.include_carets {
                &segment[leading..]
            } else {
                segment[leading..].trim_end()
            };
            let (source_start, source_end) = options
                .source_offsets
                .map(|offsets| {
                    let start_byte = hard_offset + start + leading;
                    let end_byte = start_byte + line.len();
                    (
                        char_offset(offsets, start_byte),
                        char_offset(offsets, end_byte),
                    )
                })
                .unwrap_or_default();
            let inset_line = if line.is_empty() {
                String::new()
            } else {
                format!("{}{line}", options.inset)
            };
            let span = SourceSpan {
                start: source_start,
                end: source_end,
                inset_bytes: if line.is_empty() {
                    0
                } else {
                    options.inset.len()
                },
            };
            match fit(
                fonts,
                swash,
                &inset_line,
                width,
                font_size,
                span,
                options.include_carets,
            )? {
                Some(laid_out) => lines.push(laid_out),
                None if segment.graphemes(true).count() > 1 && wrap_width > 1.0 => {
                    pending.push((start, end, (wrap_width * 0.85).max(1.0)));
                    continue;
                }
                None => {
                    return Err((
                        "cannot-fit",
                        format!("{line:?} paints outside {width}px at {font_size}px"),
                    ));
                }
            }
            first = false;
        }
        hard_offset += original_hard.len() + 1;
    }
    // Lines partition the text; only whitespace may disappear at wrap points.
    let visible = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let laid_out: String = lines.iter().map(|line| visible(&line.text)).collect();
    if laid_out != visible(text) {
        return Err((
            "layout-failed",
            "Layout did not preserve every visible character".into(),
        ));
    }
    Ok(lines)
}

fn char_offset(offsets: &[(usize, usize)], byte: usize) -> usize {
    let index = offsets
        .binary_search_by_key(&byte, |(offset, _)| *offset)
        .expect("source spans end on UTF-8 boundaries");
    offsets[index].1
}

/// Byte offsets (including 0 and `line.len()`) where the shaper wraps `line`,
/// moved onto grapheme boundaries so no cluster is ever split.
fn breaks(fonts: &mut FontSystem, line: &str, width: f32, font_size: f32) -> Vec<usize> {
    let label = Label::new(line, [0.0, 0.0, width, 0.0], font_size, [255; 4]).wrap();
    let boundaries: Vec<usize> = line
        .grapheme_indices(true)
        .map(|(index, _)| index)
        .chain([line.len()])
        .collect();
    let mut cuts = vec![0];
    for run in shape_with_height(fonts, &label, None).layout_runs().skip(1) {
        let Some(start) = run.glyphs.iter().map(|g| g.start).min() else {
            continue;
        };
        let previous = cuts.last().copied().unwrap_or(0);
        let snapped = boundaries
            .iter()
            .rev()
            .find(|&&b| b <= start && b > previous)
            .or_else(|| boundaries.iter().find(|&&b| b > previous && b < line.len()));
        if let Some(&cut) = snapped {
            cuts.push(cut);
        }
    }
    cuts.push(line.len());
    cuts.dedup();
    cuts
}

/// Reshapes one line alone; `None` when its advance or ink leaves the box.
fn fit(
    fonts: &mut FontSystem,
    swash: &mut SwashCache,
    text: &str,
    width: f32,
    font_size: f32,
    span: SourceSpan,
    include_carets: bool,
) -> std::result::Result<Option<LaidOut>, LayoutError> {
    // Each line must stay renderable as one native Label.
    if text.len() > crate::scene_data::MAX_TEXT_BYTES {
        return Ok(None);
    }
    let node_height = (font_size * 1.35).ceil();
    let label = Label::new(text, [0.0, 0.0, width, node_height], font_size, [255; 4]);
    let advance = shape_with_height(fonts, &label, None)
        .layout_runs()
        .map(|run| run.line_w)
        .fold(0.0, f32::max);
    let ink = painted_edges(fonts, swash, &label)?;
    let inside = ink.is_none_or(|[_, top, right, bottom]| {
        right <= width.floor() as i64 && top >= 0 && bottom <= node_height as i64
    });
    if !inside || advance > width + 0.01 {
        return Ok(None);
    }
    let fully_visible = fully_visible_with(fonts, swash, &label)
        .map_err(|error| ("layout-failed", format!("{text:?}: {error:#}")))?;
    let carets = if include_carets {
        let mut buffer = shape_with_height(fonts, &label, None);
        let source_text = &text[span.inset_bytes..];
        let mut scalar_offset = 0;
        let mut boundaries: Vec<_> = source_text
            .grapheme_indices(true)
            .map(|(byte, grapheme)| {
                let boundary = (byte, scalar_offset);
                scalar_offset += grapheme.chars().count();
                boundary
            })
            .collect();
        boundaries.push((source_text.len(), scalar_offset));
        let mut editor = Editor::new(BufferRef::Borrowed(&mut buffer));
        let mut points: Vec<_> = boundaries
            .iter()
            .filter_map(|&(byte, scalar_index)| {
                editor.set_cursor(Cursor::new(0, span.inset_bytes + byte));
                editor
                    .cursor_position()
                    .map(|(x, _)| (span.start + scalar_index, x as f32))
            })
            .collect();
        if points.is_empty() {
            points.push((span.start, 0.0));
        }
        points
    } else {
        Vec::new()
    };
    Ok(Some(LaidOut {
        text: text.to_owned(),
        advance,
        ink,
        fully_visible,
        start: span.start,
        end: span.end,
        carets,
    }))
}

struct LaidOut {
    text: String,
    advance: f32,
    ink: Option<[i64; 4]>,
    fully_visible: bool,
    start: usize,
    end: usize,
    carets: Vec<(usize, f32)>,
}

pub struct TextSystem {
    font_system: FontSystem,
    swash: SwashCache,
    atlas: TextAtlas,
    viewport: Viewport,
    renderer: TextRenderer,
    shaped: std::collections::HashMap<ShapeKey, Shaped>,
    tick: u64,
}

struct Shaped {
    buffer: Buffer,
    used: u64,
}

/// Everything about a label that shaping reads. Position, clip and plain colour are left
/// out, so moving or fading text costs no shaping.
#[derive(PartialEq, Eq, Hash)]
struct ShapeKey {
    text: String,
    family: String,
    weight: u16,
    overflow: Overflow,
    /// Width, height, font size and letter spacing.
    metrics: [u32; 4],
    spans: Vec<SpanKey>,
}

type SpanKey = (std::ops::Range<usize>, [u8; 4], u16, bool, bool, u32);

impl ShapeKey {
    fn new(label: &Label) -> Self {
        Self {
            text: label.text.clone(),
            family: label.family.clone(),
            weight: label.weight,
            overflow: label.overflow,
            metrics: [
                label.bounds[2],
                label.bounds[3],
                label.font_size,
                label.letter_spacing,
            ]
            .map(f32::to_bits),
            spans: label
                .spans
                .iter()
                .map(|s| {
                    (
                        s.range.clone(),
                        s.color,
                        s.weight,
                        s.mono,
                        s.italic,
                        s.size.to_bits(),
                    )
                })
                .collect(),
        }
    }
}

const MAX_SHAPED: usize = 1024;

impl TextSystem {
    pub fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        Self::build(gpu, format, false)
    }

    pub fn with_system_fonts(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        Self::build(gpu, format, true)
    }

    fn build(gpu: &Gpu, format: wgpu::TextureFormat, include_system_fonts: bool) -> Self {
        let cache = Cache::new(&gpu.device);
        let viewport = Viewport::new(&gpu.device, &cache);
        let mut atlas = TextAtlas::new(&gpu.device, &gpu.queue, &cache, format);
        let renderer = TextRenderer::new(
            &mut atlas,
            &gpu.device,
            wgpu::MultisampleState::default(),
            None,
        );
        Self {
            font_system: font_system(include_system_fonts),
            swash: SwashCache::new(),
            atlas,
            viewport,
            renderer,
            shaped: Default::default(),
            tick: 0,
        }
    }

    pub fn prepare(&mut self, gpu: &Gpu, size: [u32; 2], labels: &[Label]) -> Result<()> {
        ensure!(size[0] > 0 && size[1] > 0, "Text viewport cannot be empty");
        for label in labels {
            label.validate()?;
        }
        self.tick += 1;
        let keys: Vec<ShapeKey> = labels.iter().map(ShapeKey::new).collect();
        for (key, label) in keys.iter().zip(labels) {
            if let Some(shaped) = self.shaped.get_mut(key) {
                shaped.used = self.tick;
            } else {
                let buffer = shape(&mut self.font_system, label);
                let used = self.tick;
                self.shaped
                    .insert(ShapeKey::new(label), Shaped { buffer, used });
            }
        }
        if self.shaped.len() > MAX_SHAPED {
            let mut used: Vec<u64> = self.shaped.values().map(|shaped| shaped.used).collect();
            used.sort_unstable();
            let median = used[used.len() / 2];
            let tick = self.tick;
            self.shaped
                .retain(|_, shaped| shaped.used > median || shaped.used == tick);
        }
        self.viewport.update(
            &gpu.queue,
            Resolution {
                width: size[0],
                height: size[1],
            },
        );
        self.atlas.trim();
        self.renderer
            .prepare(
                &gpu.device,
                &gpu.queue,
                &mut self.font_system,
                &mut self.atlas,
                &self.viewport,
                labels
                    .iter()
                    .zip(&keys)
                    .filter_map(|(label, key)| Some((label, self.shaped.get(key)?)))
                    .map(|(label, shaped)| TextArea {
                        buffer: &shaped.buffer,
                        left: label.bounds[0],
                        top: label.bounds[1],
                        scale: 1.0,
                        bounds: label.text_bounds(),
                        default_color: Color::rgba(
                            label.color[0],
                            label.color[1],
                            label.color[2],
                            label.color[3],
                        ),
                        custom_glyphs: &[],
                    }),
                &mut self.swash,
            )
            .context("Cannot prepare text atlas")
    }

    pub fn render(&self, pass: &mut wgpu::RenderPass<'_>) -> Result<()> {
        self.renderer
            .render(&self.atlas, &self.viewport, pass)
            .context("Cannot render prepared text")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ellipsis_preserves_fitting_text_and_bounds_long_text() {
        let mut fonts = font_system(false);
        let mut label = Label::new("Hearth", [0.0, 0.0, 100.0, 40.0], 20.0, [255; 4]).ellipsis();
        let buffer = shape(&mut fonts, &label);
        assert_eq!(buffer.lines[0].text(), "Hearth");
        label.text = "Hearth workspaces with long names".into();
        let buffer = shape(&mut fonts, &label);
        assert!(buffer.lines[0].text().ends_with('…'));
        assert!(fits_width(&buffer, label.bounds[2]));
        label.bounds[2] = 1.0;
        assert!(shape(&mut fonts, &label).lines[0].text().is_empty());
    }

    #[test]
    fn a_missing_weight_keeps_the_family() {
        let mut fonts = font_system(false);
        let mut label =
            Label::new("29", [0.0, 0.0, 100.0, 40.0], 20.0, [255; 4]).with_family("DejaVu Serif");
        label.weight = 600;
        let buffer = shape(&mut fonts, &label);
        for glyph in buffer.layout_runs().flat_map(|run| run.glyphs) {
            let family = fonts
                .db()
                .face(glyph.font_id)
                .map(|face| &face.families[0].0);
            assert_eq!(family.map(String::as_str), Some("DejaVu Serif"));
        }
    }

    #[test]
    fn ellipsis_keeps_grapheme_clusters_and_mixed_scripts() {
        let mut fonts = font_system(false);
        let label = Label::new(
            "e\u{301}".repeat(30),
            [0.0, 0.0, 85.0, 40.0],
            20.0,
            [255; 4],
        )
        .ellipsis();
        let buffer = shape(&mut fonts, &label);
        let text = buffer.lines[0].text();
        assert!(text.ends_with("\u{301}…"));
        assert!(fits_width(&buffer, label.bounds[2]));
        for text in [
            "العربية עברית Hearth Ελληνικά",
            "עברית العربية Hearth Ελληνικά",
        ] {
            let label = Label::new(text, [0.0, 0.0, 140.0, 40.0], 20.0, [255; 4]).ellipsis();
            let buffer = shape(&mut fonts, &label);
            assert!(buffer.lines[0].text().ends_with('…'));
            assert!(fits_width(&buffer, label.bounds[2]));
            assert!(
                buffer
                    .layout_runs()
                    .flat_map(|run| run.glyphs)
                    .all(|glyph| glyph.glyph_id != 0)
            );
        }
    }

    #[test]
    fn ellipsis_marks_omitted_lines_and_visibility_checks_original() -> Result<()> {
        let mut fonts = font_system(false);
        let mut label =
            Label::new("first\nsecond", [0.0, 0.0, 200.0, 100.0], 20.0, [255; 4]).ellipsis();
        assert_eq!(shape(&mut fonts, &label).lines[0].text(), "first…");
        assert!(!fully_visible(&label)?);
        assert_eq!(
            shape(&mut fonts, &label.clone().wrap())
                .layout_runs()
                .count(),
            2
        );
        label.text = "first\n".into();
        assert_eq!(shape(&mut fonts, &label).lines[0].text(), "first…");
        assert!(!fully_visible(&label)?);
        label.text = "first".into();
        assert!(fully_visible(&label)?);
        label.text = "first ".repeat(20);
        assert!(!fully_visible(&label)?);
        Ok(())
    }

    #[test]
    fn invalid_metrics_are_rejected_before_shaping() {
        let mut label = Label::new("bad", [0.0, 0.0, 100.0, 40.0], 0.0, [255; 4]);
        assert!(label.validate().is_err());
        label.font_size = 20.0;
        label.bounds[2] = -1.0;
        assert!(label.validate().is_err());
        label.bounds[2] = 100.0;
        label.clip = Some([0.0, f32::NAN, 20.0, 20.0]);
        assert!(label.validate().is_err());
    }

    #[test]
    fn full_visibility_accepts_short_text_and_rejects_horizontal_overflow() -> Result<()> {
        let mut label = Label::new("Approve", [10.0, 10.0, 200.0, 40.0], 20.0, [255; 4]);
        assert!(fully_visible(&label)?);
        label.bounds[2] = 20.0;
        assert!(!fully_visible(&label)?);
        Ok(())
    }

    #[test]
    fn full_visibility_measures_lines_beyond_the_visible_buffer() -> Result<()> {
        let mut label = Label::new(
            "first\nsecond\nthird",
            [0.0, 0.0, 200.0, 40.0],
            20.0,
            [255; 4],
        );
        assert!(!fully_visible(&label)?);
        label.bounds[3] = 81.0;
        assert!(fully_visible(&label)?);
        label.text = "a long label that wraps to several lines".into();
        label.bounds[2] = 70.0;
        label.overflow = Overflow::Wrap;
        assert!(!fully_visible(&label)?);
        label.bounds[3] = 400.0;
        assert!(fully_visible(&label)?);
        Ok(())
    }

    #[test]
    fn full_visibility_counts_trailing_empty_lines_and_crlf() -> Result<()> {
        let mut label = Label::new("line\n", [0.0, 0.0, 200.0, 27.0], 20.0, [255; 4]);
        assert!(!fully_visible(&label)?);
        label.bounds[3] = 54.0;
        assert!(fully_visible(&label)?);
        label.text = "line\r\n".into();
        assert!(fully_visible(&label)?);
        label.text = "line\n\n".into();
        assert!(!fully_visible(&label)?);
        label.bounds[3] = 81.0;
        assert!(fully_visible(&label)?);
        Ok(())
    }

    #[test]
    fn full_visibility_requires_unclipped_glyphs_and_known_fonts() -> Result<()> {
        let label = Label::new("Approve", [10.0, 10.0, 200.0, 40.0], 20.0, [255; 4]);
        assert!(!fully_visible(
            &label.clone().with_clip([20.0, 10.0, 200.0, 40.0])
        )?);
        assert!(!fully_visible(
            &label.clone().with_clip([10.0, 10.0, 200.0, 10.0])
        )?);
        let mut missing = label.clone();
        missing.text = "\u{10FFFF}".into();
        assert!(!fully_visible(&missing)?);
        let mut oversized = label;
        oversized.text = "a".repeat(4097);
        assert!(!fully_visible(&oversized)?);
        Ok(())
    }
}
