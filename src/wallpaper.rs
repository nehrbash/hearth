//! Wallpaper selection and image preparation for `hearth-wallpaper`.

use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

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

/// Burl's selection, read while Hearth has none of its own so switching
/// shells keeps the current wallpaper.
pub fn burl_selection_file() -> Option<PathBuf> {
    state_home().map(|state| state.join("burl/wallpaper/path.txt"))
}

/// The absolute path a selection file names, if it names one.
pub fn parse_selection(text: &str) -> Option<PathBuf> {
    let line = text.lines().next()?.trim();
    let path = Path::new(line);
    (path.is_absolute() && !line.contains('\0')).then(|| path.to_path_buf())
}

pub fn current_selection(file: &Path) -> Option<PathBuf> {
    let read = |path: &Path| {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| parse_selection(&text))
    };
    if file.exists() {
        return read(file);
    }
    burl_selection_file().and_then(|burl| read(&burl))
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
    let expected = width as usize * height as usize * 4;
    let program = std::env::var_os("HEARTH_CONVERT").unwrap_or_else(|| "convert".into());
    let mut child = Command::new(program)
        .args(convert_args(image, width, height))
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
        "convert returned {} bytes for a {width}x{height} wallpaper",
        pixels.len()
    );
    rgba_to_bgra(&mut pixels);
    Ok(pixels)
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
    fn converts_cover_fit_raw_rgba() {
        let args = convert_args(Path::new("/w/a.jpg"), 2560, 1440);
        assert_eq!(args[0], "/w/a.jpg[0]");
        assert!(args.contains(&"2560x1440^".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("rgba:-"));
    }

    #[test]
    fn swaps_to_opaque_bgra() {
        let mut pixels = vec![1, 2, 3, 4, 5, 6, 7, 8];
        rgba_to_bgra(&mut pixels);
        assert_eq!(pixels, vec![3, 2, 1, 0xff, 7, 6, 5, 0xff]);
        assert_eq!(fill(2, 1).len(), 8);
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
        assert_eq!(current_selection(&file), Some(image.canonicalize()?));
        assert!(write_selection(&file, &directory.join("missing.png")).is_err());
        fs::remove_dir_all(&directory)?;
        Ok(())
    }
}
