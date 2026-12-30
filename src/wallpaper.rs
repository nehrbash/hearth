//! Wallpaper selection and image preparation for `hearth-wallpaper`.

pub mod video;

use crate::{
    config::OverlayEdge,
    graph::{to_linear, to_srgb},
    scene::Tone,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

/// The weight at which a crossfade shows only the incoming image.
pub const FADE_STEPS: u32 = 256;
pub const DEFAULT_TRANSITION: Duration = Duration::from_millis(300);
pub const MAX_TRANSITION: Duration = Duration::from_secs(5);

fn bezier(s: f32, first: f32, second: f32) -> f32 {
    let rest = 1.0 - s;
    3.0 * rest * rest * s * first + 3.0 * rest * s * s * second + s * s * s
}

/// The cubic Bézier easing (0.34, 0.88, 0.34, 1) at time `t` in 0..=1.
pub fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..24 {
        let middle = (low + high) / 2.0;
        if bezier(middle, 0.34, 0.34) < t {
            low = middle;
        } else {
            high = middle;
        }
    }
    bezier((low + high) / 2.0, 0.88, 1.0)
}

/// How far a transition lasting `duration` has come after `elapsed`, in
/// 0..=[`FADE_STEPS`].
pub fn fade_weight(elapsed: Duration, duration: Duration) -> u32 {
    if elapsed >= duration {
        return FADE_STEPS;
    }
    let eased = ease(elapsed.as_secs_f32() / duration.as_secs_f32());
    ((eased * FADE_STEPS as f32).round() as u32).min(FADE_STEPS)
}

/// Mixes two images of one size into `out`: `from` at weight 0, `to` at
/// [`FADE_STEPS`].
pub fn crossfade(out: &mut [u8], from: &[u8], to: &[u8], weight: u32) {
    let weight = weight.min(FADE_STEPS);
    let keep = FADE_STEPS - weight;
    for ((out, from), to) in out.iter_mut().zip(from).zip(to) {
        *out = ((u32::from(*from) * keep + u32::from(*to) * weight + FADE_STEPS / 2) / FADE_STEPS)
            as u8;
    }
}

/// Shown where no wallpaper is selected or the image cannot be read; the
/// Nocturne background.
pub const FALLBACK_BGRA: [u8; 4] = [0x13, 0x0e, 0x0c, 0xff];

fn state_home() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
}

/// Where `hearth-wallpaper set` records the selection; `HEARTH_WALLPAPER_STATE`
/// overrides it.
pub fn selection_file() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("HEARTH_WALLPAPER_STATE") {
        return Ok(PathBuf::from(path));
    }
    Ok(state_home()
        .context("Neither XDG_STATE_HOME nor HOME is set")?
        .join("hearth/wallpaper/path.txt"))
}

/// The absolute path a selection file names, if it names one.
pub fn parse_selection(text: &str) -> Option<PathBuf> {
    let line = text.lines().next()?.trim();
    let path = Path::new(line);
    (path.is_absolute() && !line.contains('\0')).then(|| path.to_path_buf())
}

/// The selection in `file`; while Hearth has none of its own, the one in
/// `fallback` (another desktop's) so switching shells keeps the wallpaper.
pub fn current_selection(file: &Path, fallback: Option<&Path>) -> Option<PathBuf> {
    let read = |path: &Path| {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| parse_selection(&text))
    };
    if file.exists() {
        return read(file);
    }
    fallback.and_then(read)
}

pub fn write_selection(file: &Path, image: &Path) -> Result<()> {
    let image = image
        .canonicalize()
        .with_context(|| format!("Cannot find {}", image.display()))?;
    ensure!(image.is_file(), "{} is not a file", image.display());
    let text = image.to_str().context("Wallpaper path is not UTF-8")?;
    ensure!(!text.contains('\n'), "Wallpaper path contains a newline");
    let directory = file.parent().context("Selection file has no directory")?;
    fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(".path.txt.{}", std::process::id()));
    fs::write(&temporary, format!("{text}\n"))?;
    fs::rename(&temporary, file)?;
    Ok(())
}

/// ImageMagick arguments that cover-fit the first frame of `image` to
/// `width`×`height` and print raw 8-bit RGBA.
pub fn convert_args(image: &Path, width: u32, height: u32) -> Vec<String> {
    let size = format!("{width}x{height}");
    vec![
        format!("{}[0]", image.display()),
        "-auto-orient".into(),
        "-resize".into(),
        format!("{size}^"),
        "-gravity".into(),
        "center".into(),
        "-extent".into(),
        size,
        "-depth".into(),
        "8".into(),
        "rgba:-".into(),
    ]
}

/// wl_shm ARGB8888 is BGRA in memory; wallpapers are opaque.
pub fn rgba_to_bgra(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 0xff;
    }
}

pub fn fill(width: u32, height: u32) -> Vec<u8> {
    FALLBACK_BGRA.repeat(width as usize * height as usize)
}

/// `image` scaled to cover `width`×`height`, as BGRA.
pub fn render(image: &Path, width: u32, height: u32) -> Result<Vec<u8>> {
    let mut pixels = convert_rgba(image, convert_args(image, width, height), width, height)?;
    rgba_to_bgra(&mut pixels);
    Ok(pixels)
}

/// ImageMagick arguments that stretch the first frame of `image` to exactly
/// `width`×`height` and print raw straight-alpha RGBA.
pub fn overlay_args(image: &Path, width: u32, height: u32) -> Vec<String> {
    vec![
        // An SVG is otherwise drawn on white.
        "-background".into(),
        "none".into(),
        format!("{}[0]", image.display()),
        "-resize".into(),
        format!("{width}x{height}!"),
        "-depth".into(),
        "8".into(),
        "rgba:-".into(),
    ]
}

pub fn render_overlay(image: &Path, width: u32, height: u32) -> Result<Vec<u8>> {
    convert_rgba(image, overlay_args(image, width, height), width, height)
}

/// How an overlay is recoloured: by its brightness, or in one linear colour through its alpha.
#[derive(Clone, Copy, Debug, PartialEq, serde::Deserialize)]
#[serde(untagged)]
pub enum Ink {
    Flat { flat: [f32; 3] },
    Tone(Tone),
}

impl Ink {
    fn valid(&self) -> bool {
        match self {
            Self::Flat { flat } => flat.iter().all(|v| (0.0..=1.0).contains(v)),
            Self::Tone(tone) => tone.valid(),
        }
    }
}

/// The ink in `file`; none where it is missing, `null` or malformed.
pub fn read_ink(file: &Path) -> Option<Ink> {
    let text = fs::read(file).ok()?;
    serde_json::from_slice::<Option<Ink>>(&text)
        .ok()?
        .filter(Ink::valid)
}

/// Recolours straight-alpha RGBA `pixels`.
pub fn recolour(pixels: &mut [u8], ink: &Ink) {
    let linear: [f32; 256] = std::array::from_fn(|byte| to_linear(byte as u8));
    for pixel in pixels.as_chunks_mut::<4>().0 {
        if pixel[3] == 0 {
            continue;
        }
        let color = match ink {
            Ink::Flat { flat } => *flat,
            Ink::Tone(tone) => tone.apply(std::array::from_fn(|i| linear[usize::from(pixel[i])])),
        };
        for (channel, value) in pixel.iter_mut().zip(color) {
            *channel = to_srgb(value);
        }
    }
}

/// Device x of an overlay `width` pixels wide, `offset` pixels in from its edge.
pub fn overlay_x(edge: OverlayEdge, offset: i64, width: u32, output_width: u32) -> i64 {
    match edge {
        OverlayEdge::Left => offset,
        OverlayEdge::Right => i64::from(output_width) - i64::from(width) - offset,
    }
}

/// Blends straight-alpha RGBA rows `width` pixels wide over opaque BGRA rows
/// or premultiplied ones `target_width` pixels wide, starting at `x` and
/// clipped to the target.
pub fn blend_over(target: &mut [u8], target_width: u32, overlay: &[u8], width: u32, x: i64) {
    let (target_width, width) = (i64::from(target_width), i64::from(width));
    let (from, to) = (x.max(0), (x + width).min(target_width));
    if from >= to {
        return;
    }
    let rows = target
        .chunks_exact_mut(target_width as usize * 4)
        .zip(overlay.chunks_exact(width as usize * 4));
    for (below, above) in rows {
        let below = &mut below[from as usize * 4..to as usize * 4];
        let above = &above[(from - x) as usize * 4..(to - x) as usize * 4];
        for (below, above) in below
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(above.as_chunks::<4>().0)
        {
            let alpha = u32::from(above[3]);
            for (channel, source) in [(0, 2), (1, 1), (2, 0)] {
                let mixed =
                    u32::from(above[source]) * alpha + u32::from(below[channel]) * (255 - alpha);
                below[channel] = ((mixed + 127) / 255) as u8;
            }
            below[3] = (alpha + (u32::from(below[3]) * (255 - alpha) + 127) / 255) as u8;
        }
    }
}

fn convert_rgba(image: &Path, args: Vec<String>, width: u32, height: u32) -> Result<Vec<u8>> {
    let expected = width as usize * height as usize * 4;
    let program = std::env::var_os("HEARTH_CONVERT").unwrap_or_else(|| "convert".into());
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Cannot run ImageMagick convert")?;
    let mut pixels = Vec::with_capacity(expected);
    child
        .stdout
        .take()
        .context("convert has no output")?
        .take(expected as u64 + 1)
        .read_to_end(&mut pixels)?;
    let status = child.wait()?;
    ensure!(status.success(), "convert failed for {}", image.display());
    ensure!(
        pixels.len() == expected,
        "convert returned {} bytes for a {width}x{height} image",
        pixels.len()
    );
    Ok(pixels)
}

pub const THUMB_SIZE: (u32, u32) = (192, 108);
/// Images the picker lists, in name order.
pub const MAX_LISTED: usize = 48;
const IMAGE_EXTENSIONS: [&str; 8] = ["png", "jpg", "jpeg", "webp", "svg", "bmp", "gif", "avif"];

/// The directory the picker lists: `HEARTH_WALLPAPER_DIR`, else
/// `$XDG_DATA_HOME/wallpaper`.
pub fn wallpaper_directory() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("HEARTH_WALLPAPER_DIR") {
        return Ok(PathBuf::from(path));
    }
    std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|data| data.join("wallpaper"))
        .context("Neither XDG_DATA_HOME nor HOME is set")
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            IMAGE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        })
}

/// Images directly in `directory`, sorted, and whether more than
/// [`MAX_LISTED`] were found.
pub fn list_images(directory: &Path) -> (Vec<PathBuf>, bool) {
    let mut images: Vec<PathBuf> = fs::read_dir(directory)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| is_image(path) && path.is_file())
                .collect()
        })
        .unwrap_or_default();
    images.sort();
    let truncated = images.len() > MAX_LISTED;
    images.truncate(MAX_LISTED);
    (images, truncated)
}

fn thumb_cache_file(cache: &Path, image: &Path) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let modified = fs::metadata(image).ok()?.modified().ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (image, modified, THUMB_SIZE).hash(&mut hasher);
    Some(cache.join(format!("{:016x}.png", hasher.finish())))
}

/// A cover-fit PNG thumbnail of `image`, cached in `cache` until the image
/// changes.
pub fn thumbnail(image: &Path, cache: &Path) -> Result<Vec<u8>> {
    let cached = thumb_cache_file(cache, image);
    if let Some(bytes) = cached.as_deref().and_then(|file| fs::read(file).ok()) {
        return Ok(bytes);
    }
    let (width, height) = THUMB_SIZE;
    let size = format!("{width}x{height}");
    let program = std::env::var_os("HEARTH_CONVERT").unwrap_or_else(|| "convert".into());
    let output = Command::new(program)
        .arg(format!("{}[0]", image.display()))
        .args(["-auto-orient", "-thumbnail"])
        .arg(format!("{size}^"))
        .args(["-gravity", "center", "-extent"])
        .arg(&size)
        .args(["-colors", "256", "png8:-"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("Cannot run ImageMagick convert")?;
    ensure!(
        output.status.success() && !output.stdout.is_empty(),
        "Cannot thumbnail {}",
        image.display()
    );
    if let Some(file) = cached {
        let _ = fs::create_dir_all(cache).and_then(|()| fs::write(file, &output.stdout));
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selections_name_one_absolute_path() {
        assert_eq!(
            parse_selection("/walls/a.png\n"),
            Some(PathBuf::from("/walls/a.png"))
        );
        assert_eq!(
            parse_selection("  /walls/b c.jpg  "),
            Some(PathBuf::from("/walls/b c.jpg"))
        );
        assert_eq!(parse_selection("walls/a.png"), None);
        assert_eq!(parse_selection(""), None);
    }

    #[test]
    fn blends_straight_alpha_over_bgra() {
        let base = [10, 20, 30, 0xff].repeat(3);
        let overlay = [200, 100, 50, 0xff, 200, 100, 50, 0];
        let mut target = base.clone();
        blend_over(&mut target, 3, &overlay, 2, 1);
        assert_eq!(target[..4], base[..4]);
        assert_eq!(target[4..8], [50, 100, 200, 0xff]);
        assert_eq!(target[8..], base[8..]);
        let mut half = vec![0, 0, 0, 0xff];
        blend_over(&mut half, 1, &[255, 255, 255, 128], 1, 0);
        assert_eq!(half, [128, 128, 128, 0xff]);
        let mut clear = vec![0; 4];
        blend_over(&mut clear, 1, &[255, 255, 255, 128], 1, 0);
        assert_eq!(clear, [128; 4]);
    }

    #[test]
    fn recolours_bark_at_its_own_brightness() {
        let mut tone = Tone {
            shade: [0.0, 0.0, 1.0],
            light: [1.0, 0.0, 0.0],
            strength: 1.0,
        };
        let mut pixels = [40, 40, 40, 128, 90, 60, 30, 0];
        recolour(&mut pixels, &Ink::Tone(tone));
        assert!(pixels[2] > 100 && pixels[0] < 40 && pixels[3] == 128);
        assert_eq!(pixels[4..], [90, 60, 30, 0]);
        tone.strength = 0.0;
        let mut same = [90, 60, 30, 255];
        recolour(&mut same, &Ink::Tone(tone));
        assert_eq!(same, [90, 60, 30, 255]);
        let flat = serde_json::from_str(r#"{"flat":[1,0,0]}"#).expect("flat ink");
        recolour(&mut same, &flat);
        assert_eq!(same, [255, 0, 0, 255]);
    }

    #[test]
    fn clips_overlays_at_both_edges() {
        // Red channel numbers the source column.
        let overlay = [1, 0, 0, 0xff, 2, 0, 0, 0xff, 3, 0, 0, 0xff].repeat(2);
        let reds = |x| {
            let mut target = [0, 0, 0, 0xff].repeat(4);
            blend_over(&mut target, 2, &overlay, 3, x);
            target
                .iter()
                .skip(2)
                .step_by(4)
                .copied()
                .collect::<Vec<_>>()
        };
        assert_eq!(reds(-2), [3, 0, 3, 0]);
        assert_eq!(reds(1), [0, 1, 0, 1]);
        assert_eq!(reds(-3), [0; 4]);
        assert_eq!(reds(2), [0; 4]);
    }

    #[test]
    fn lists_images_only_in_name_order() -> Result<()> {
        let directory =
            std::env::temp_dir().join(format!("hearth-wallpaper-list-{}", std::process::id()));
        fs::create_dir_all(directory.join("sub.png"))?;
        for name in ["b.JPG", "a.png", "notes.txt", "c.svg"] {
            fs::write(directory.join(name), b"x")?;
        }
        let (images, truncated) = list_images(&directory);
        let names: Vec<_> = images
            .iter()
            .filter_map(|path| path.file_name()?.to_str())
            .collect();
        assert_eq!(names, ["a.png", "b.JPG", "c.svg"]);
        assert!(!truncated);
        fs::remove_dir_all(&directory)?;
        Ok(())
    }

    #[test]
    fn writes_the_canonical_selection() -> Result<()> {
        let directory =
            std::env::temp_dir().join(format!("hearth-wallpaper-{}", std::process::id()));
        fs::create_dir_all(&directory)?;
        let image = directory.join("a.png");
        fs::write(&image, b"x")?;
        let file = directory.join("state/path.txt");
        write_selection(&file, &image)?;
        assert_eq!(current_selection(&file, None), Some(image.canonicalize()?));
        let other = directory.join("other.txt");
        fs::write(&other, format!("{}\n", image.display()))?;
        let unset = directory.join("unset/path.txt");
        assert_eq!(current_selection(&unset, Some(&other)), Some(image.clone()));
        assert_eq!(current_selection(&unset, None), None);
        assert!(write_selection(&file, &directory.join("missing.png")).is_err());
        fs::remove_dir_all(&directory)?;
        Ok(())
    }
}
