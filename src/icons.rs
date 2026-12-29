use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Icon {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub fn resolve(name: &str, theme_path: Option<&str>) -> Result<Option<Icon>> {
    ensure!(
        name.len() <= 4096 && !name.contains('\0'),
        "Invalid icon name"
    );
    if name.is_empty() {
        return Ok(None);
    }
    if Path::new(name).is_absolute() {
        return load(Path::new(name)).map(Some);
    }
    ensure!(
        !name.contains('/') && name != "." && name != "..",
        "Invalid theme icon name"
    );
    if let Some(directory) = theme_path.filter(|s| !s.is_empty()) {
        ensure!(
            directory.len() <= 4096 && Path::new(directory).is_absolute(),
            "Invalid icon theme path"
        );
        for suffix in ["", ".png", ".svg"] {
            let path = Path::new(directory).join(format!("{name}{suffix}"));
            if path.is_file() {
                return load(&path).map(Some);
            }
        }
    }
    let theme = std::env::var("HEARTH_ICON_THEME").unwrap_or_else(|_| "hicolor".into());
    ensure!(
        theme.len() <= 256 && !theme.contains('/'),
        "Invalid icon theme"
    );
    freedesktop_icons::lookup(name)
        .with_size(64)
        .with_theme(&theme)
        .find()
        .map(|path| load(&path))
        .transpose()
}

pub fn load(path: &Path) -> Result<Icon> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "Icon must be a regular file");
    let mut bytes = Vec::new();
    file.take(256 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 256 * 1024, "Icon exceeds 256 KiB");
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png(&bytes)
    } else {
        svg(&bytes)
    }
}

/// `icon` with its longer side at most `side`, each pixel the average of the area it covers.
pub fn shrink(icon: Icon, side: u32) -> Icon {
    let longest = icon.width.max(icon.height);
    if longest <= side {
        return icon;
    }
    let scaled = |length: u32| {
        ((f64::from(length) * f64::from(side) / f64::from(longest)).round() as u32).max(1)
    };
    let (width, height) = (scaled(icon.width), scaled(icon.height));
    let columns = coverage(icon.width, width);
    let rows = coverage(icon.height, height);
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for row in &rows {
        for column in &columns {
            let (mut colour, mut alpha, mut area) = ([0.0; 3], 0.0, 0.0);
            for &(y, tall) in row {
                for &(x, wide) in column {
                    let at = (y * icon.width as usize + x) * 4;
                    let weight = tall * wide;
                    let opaque = weight * f64::from(icon.rgba[at + 3]);
                    for (sum, value) in colour.iter_mut().zip(&icon.rgba[at..at + 3]) {
                        *sum += opaque * f64::from(*value);
                    }
                    alpha += opaque;
                    area += weight;
                }
            }
            let shown = if alpha > 0.0 { alpha } else { 1.0 };
            rgba.extend(colour.map(|sum| (sum / shown).round() as u8));
            rgba.push((alpha / area).round() as u8);
        }
    }
    Icon {
        width,
        height,
        rgba,
    }
}

/// The source pixels under each of `to` pixels laid over `from`, with how much of each it covers.
fn coverage(from: u32, to: u32) -> Vec<Vec<(usize, f64)>> {
    let step = f64::from(from) / f64::from(to);
    (0..to)
        .map(|index| {
            let (start, end) = (f64::from(index) * step, f64::from(index + 1) * step);
            (start as u32..(end.ceil() as u32).min(from))
                .map(|pixel| {
                    let covered = end.min(f64::from(pixel + 1)) - start.max(f64::from(pixel));
                    (pixel as usize, covered.max(0.0))
                })
                .collect()
        })
        .collect()
}

pub fn decode_png(bytes: &[u8]) -> Result<Icon> {
    ensure!(bytes.len() <= 256 * 1024, "Icon exceeds 256 KiB");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let info = reader.info();
    ensure!(
        info.width > 0
            && info.height > 0
            && info.width <= 4096
            && info.height <= 4096
            && u64::from(info.width) * u64::from(info.height) <= 4 * 1024 * 1024,
        "Icon exceeds pixel budget"
    );
    let mut data = vec![0; reader.output_buffer_size().context("Invalid PNG size")?];
    let frame = reader.next_frame(&mut data)?;
    let mut rgba = Vec::with_capacity((frame.width * frame.height * 4) as usize);
    for pixel in data[..frame.buffer_size()].chunks(frame.color_type.samples()) {
        match frame.color_type {
            png::ColorType::Rgba => rgba.extend_from_slice(pixel),
            png::ColorType::Rgb => rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]),
            png::ColorType::Grayscale => {
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], 255])
            }
            png::ColorType::GrayscaleAlpha => {
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]])
            }
            png::ColorType::Indexed => anyhow::bail!("Unexpanded icon palette"),
        }
    }
    let (width, height) = (frame.width, frame.height);
    let icon = Icon {
        width,
        height,
        rgba,
    };
    Ok(shrink(icon, 64))
}

fn svg(bytes: &[u8]) -> Result<Icon> {
    let text = std::str::from_utf8(bytes)?;
    // Filters can allocate intermediate surfaces larger than the icon viewport.
    ensure!(
        !text.contains("<filter") && !text.contains(":filter"),
        "SVG icon filters are unsupported"
    );
    let options = resvg::usvg::Options {
        max_depth: 32,
        image_href_resolver: resvg::usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_data(bytes, &options)?;
    let size = tree.size();
    ensure!(
        size.width() <= 4096.0 && size.height() <= 4096.0,
        "SVG icon exceeds dimension budget"
    );
    let scale = 64.0 / size.width().max(size.height());
    let width = (size.width() * scale).round().max(1.0) as u32;
    let height = (size.height() * scale).round().max(1.0) as u32;
    let mut pixels =
        resvg::tiny_skia::Pixmap::new(width, height).context("Invalid SVG icon size")?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixels.as_mut(),
    );
    let mut rgba = pixels.data().to_vec();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        for channel in &mut pixel[..3] {
            *channel = (u32::from(*channel) * 255 + alpha / 2)
                .checked_div(alpha)
                .unwrap_or(0)
                .min(255) as u8;
        }
    }
    Ok(Icon {
        width,
        height,
        rgba,
    })
}
