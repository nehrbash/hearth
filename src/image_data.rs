//! Bounded PNG decoding, decode cache and crop encoding for stage image nodes.

use crate::scene::ImageAsset;
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// Weft's per-image cap; must match the host's image zone validation.
pub const MAX_PNG_BYTES: usize = 94208;
pub const MAX_PNG_BASE64: usize = MAX_PNG_BYTES.div_ceil(3) * 4;
pub const MAX_PNG_SIDE: u32 = 1024;
/// Decoded RGBA across the distinct PNG images of one scene; matches the host's stage budget.
pub const MAX_PNG_SCENE_RGBA: usize = 8 * 1024 * 1024;
pub const MAX_CROP_PNG: usize = 128 * 1024;
/// Cache bounds hold two scenes, so a replacement can decode while the shown one is retained.
const CACHE_LIMITS: Limits = Limits {
    rgba: 2 * MAX_PNG_SCENE_RGBA,
    encoded: 2 * 1024 * 1024,
    entries: 256,
};

const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// RFC 4648 base64 with padding; rejects whitespace, other alphabets and non-zero trailing bits.
pub fn base64_decode(text: &str) -> Result<Vec<u8>> {
    let bytes = text.as_bytes();
    ensure!(
        bytes.len().is_multiple_of(4),
        "base64 length is not a multiple of 4"
    );
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let last = index + 1 == bytes.len() / 4;
        let padding = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        ensure!(
            padding <= 2 && (padding == 0 || last),
            "base64 padding is misplaced"
        );
        let mut n = 0u32;
        for &byte in &chunk[..4 - padding] {
            let value = TABLE
                .iter()
                .position(|&t| t == byte)
                .context("base64 contains a character outside the standard alphabet")?;
            n = n << 6 | value as u32;
        }
        n <<= 6 * padding as u32;
        let decoded = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        let kept = 3 - padding;
        ensure!(
            decoded[kept..].iter().all(|&b| b == 0),
            "base64 has non-zero trailing bits"
        );
        out.extend_from_slice(&decoded[..kept]);
    }
    Ok(out)
}

/// Width and height from the IHDR chunk, read without decoding.
pub fn png_dimensions(bytes: &[u8]) -> Result<(u32, u32)> {
    ensure!(
        bytes.len() >= 33 && bytes.starts_with(PNG_MAGIC),
        "not a PNG: missing signature"
    );
    ensure!(
        bytes[8..12] == [0, 0, 0, 13] && &bytes[12..16] == b"IHDR",
        "not a PNG: first chunk is not IHDR"
    );
    let word =
        |at: usize| u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    Ok((word(16), word(20)))
}

/// Decodes one PNG to RGBA8. Size, dimensions and declared dimensions are
/// checked before any pixel buffer is allocated; checksums are verified.
pub fn decode_png(bytes: &[u8], width: u32, height: u32) -> Result<ImageAsset> {
    ImageAsset::from_rgba(width, height, decode_png_rgba(bytes, width, height)?)
}

/// [`decode_png`] without wrapping: straight-alpha RGBA8 rows.
pub fn decode_png_rgba(bytes: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    ensure!(
        bytes.len() <= MAX_PNG_BYTES,
        "PNG is {} bytes; limit is {MAX_PNG_BYTES}",
        bytes.len()
    );
    let (w, h) = png_dimensions(bytes)?;
    ensure!(
        (1..=MAX_PNG_SIDE).contains(&w) && (1..=MAX_PNG_SIDE).contains(&h),
        "PNG is {w}x{h}; each side must be 1..{MAX_PNG_SIDE}"
    );
    ensure!(
        (w, h) == (width, height),
        "PNG is {w}x{h} but the node declares {width}x{height}"
    );
    decode_checked(bytes, w, h, 2 * 1024 * 1024)
}

pub const MAX_ASSET_SIDE: u32 = 4096;
pub const MAX_ASSET_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Decoder-internal allocation bound for asset files; the RGBA output is bounded separately.
const ASSET_DECODER_BYTES: usize = 64 * 1024 * 1024;

/// Dimensions of an asset PNG from its first 33 bytes, within the asset side limit.
pub fn asset_dimensions(header: &[u8]) -> Result<(u32, u32)> {
    let (w, h) = png_dimensions(header)?;
    ensure!(
        (1..=MAX_ASSET_SIDE).contains(&w) && (1..=MAX_ASSET_SIDE).contains(&h),
        "PNG is {w}x{h}; each side must be 1..{MAX_ASSET_SIDE}"
    );
    Ok((w, h))
}

/// Decodes an asset-root PNG to RGBA8; `width` and `height` come from its already-checked IHDR.
pub fn decode_asset_png(bytes: &[u8], width: u32, height: u32) -> Result<ImageAsset> {
    ensure!(
        bytes.len() as u64 <= MAX_ASSET_FILE_BYTES,
        "PNG is {} bytes; limit is {MAX_ASSET_FILE_BYTES}",
        bytes.len()
    );
    ensure!(
        asset_dimensions(bytes)? == (width, height),
        "PNG changed size after validation"
    );
    ImageAsset::from_rgba(
        width,
        height,
        decode_checked(bytes, width, height, ASSET_DECODER_BYTES)?,
    )
}

fn decode_checked(bytes: &[u8], w: u32, h: u32, buffer_limit: usize) -> Result<Vec<u8>> {
    let mut options = png::DecodeOptions::default();
    options.set_ignore_crc(false);
    options.set_ignore_adler32(false);
    let mut decoder = png::Decoder::new_with_options(std::io::Cursor::new(bytes), options);
    decoder.set_limits(png::Limits {
        bytes: buffer_limit,
    });
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::ALPHA | png::Transformations::STRIP_16,
    );
    let mut reader = decoder
        .read_info()
        .map_err(|e| anyhow::anyhow!("PNG header: {e}"))?;
    ensure!(
        !reader.info().is_animated(),
        "animated PNG is not supported"
    );
    let size = reader
        .output_buffer_size()
        .filter(|&n| n <= w as usize * h as usize * 4)
        .context("PNG output exceeds its RGBA size")?;
    let mut data = vec![0; size];
    let frame = reader
        .next_frame(&mut data)
        .map_err(|e| anyhow::anyhow!("PNG image data: {e}"))?;
    reader
        .finish()
        .map_err(|e| anyhow::anyhow!("PNG trailer: {e}"))?;
    ensure!(
        frame.bit_depth == png::BitDepth::Eight,
        "PNG did not expand to 8-bit samples"
    );
    let data = &data[..frame.buffer_size()];
    let rgba = match frame.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::GrayscaleAlpha => data
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[g, a]| [g, g, g, a])
            .collect(),
        other => bail!("PNG expanded to unexpected {other:?}"),
    };
    Ok(rgba)
}

#[derive(Clone, Copy)]
struct Limits {
    rgba: usize,
    encoded: usize,
    entries: usize,
}

/// Least-recently-used decoded PNGs keyed by their base64 payload; the key
/// bytes, decoded RGBA and entry count are each bounded.
struct Cache {
    limits: Limits,
    entries: HashMap<String, (ImageAsset, u64)>,
    tick: u64,
    rgba: usize,
    encoded: usize,
    decodes: u64,
}

impl Cache {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            entries: HashMap::new(),
            tick: 0,
            rgba: 0,
            encoded: 0,
            decodes: 0,
        }
    }

    fn get(&mut self, key: &str, width: u32, height: u32) -> Option<Result<ImageAsset>> {
        self.tick += 1;
        let tick = self.tick;
        let (image, used) = self.entries.get_mut(key)?;
        *used = tick;
        Some(if (image.width(), image.height()) == (width, height) {
            Ok(image.clone())
        } else {
            Err(anyhow::anyhow!(
                "PNG is {}x{} but the node declares {width}x{height}",
                image.width(),
                image.height()
            ))
        })
    }

    fn insert(&mut self, key: &str, image: ImageAsset) {
        self.decodes += 1;
        self.tick += 1;
        if let Some((old, _)) = self
            .entries
            .insert(key.to_owned(), (image.clone(), self.tick))
        {
            self.rgba -= rgba_bytes(&old);
            self.encoded -= key.len();
        }
        self.rgba += rgba_bytes(&image);
        self.encoded += key.len();
        while self.rgba > self.limits.rgba
            || self.encoded > self.limits.encoded
            || self.entries.len() > self.limits.entries
        {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(other, _)| other.as_str() != key)
                .min_by_key(|(_, (_, used))| *used)
                .map(|(other, _)| other.clone())
            else {
                break;
            };
            if let Some((evicted, _)) = self.entries.remove(&oldest) {
                self.rgba -= rgba_bytes(&evicted);
                self.encoded -= oldest.len();
            }
        }
    }
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::new(CACHE_LIMITS)));

fn decode_base64_png(png_base64: &str, width: u32, height: u32) -> Result<ImageAsset> {
    ensure!(
        png_base64.len() <= MAX_PNG_BASE64,
        "PNG base64 is {} characters; limit is {MAX_PNG_BASE64}",
        png_base64.len()
    );
    decode_png(&base64_decode(png_base64)?, width, height)
}

/// Decodes base64 PNG once per distinct payload; channel validation and scene
/// application share the result, so an applied node never decodes twice.
pub fn decode_cached(png_base64: &str, width: u32, height: u32) -> Result<ImageAsset> {
    let lock = || {
        CACHE
            .lock()
            .map_err(|_| anyhow::anyhow!("PNG cache poisoned"))
    };
    if let Some(hit) = lock()?.get(png_base64, width, height) {
        return hit;
    }
    // Decode outside the lock so validation on the channel thread never blocks rendering.
    let image = decode_base64_png(png_base64, width, height)?;
    lock()?.insert(png_base64, image.clone());
    Ok(image)
}

#[cfg(test)]
pub(crate) fn decode_count() -> u64 {
    CACHE.lock().map(|c| c.decodes).unwrap_or_default()
}

fn rgba_bytes(image: &ImageAsset) -> usize {
    image.width() as usize * image.height() as usize * 4
}

pub struct Crop {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub divisor: u32,
}

/// Cuts `rect` (physical `[x, y, w, h]`, inside the frame) out of RGBA `pixels`
/// and box-downscales by powers of two until the PNG fits [`MAX_CROP_PNG`].
pub fn crop_png(pixels: &[u8], frame: (u32, u32), rect: [u32; 4]) -> Result<Crop> {
    let max_bytes = MAX_CROP_PNG;
    let [x, y, w, h] = rect;
    ensure!(
        pixels.len() == frame.0 as usize * frame.1 as usize * 4
            && w > 0
            && h > 0
            && x.checked_add(w).is_some_and(|r| r <= frame.0)
            && y.checked_add(h).is_some_and(|b| b <= frame.1),
        "crop rectangle lies outside the frame"
    );
    // Opaque photographs compress about 2:1 at best; skip encodes that cannot fit.
    let mut divisor = 1u32;
    while (w.div_ceil(divisor) as usize * h.div_ceil(divisor) as usize * 4) > 8 * max_bytes {
        divisor *= 2;
    }
    loop {
        let (cw, ch) = (w.div_ceil(divisor), h.div_ceil(divisor));
        let mut out = Vec::with_capacity(cw as usize * ch as usize * 4);
        for oy in 0..ch {
            for ox in 0..cw {
                let (mut sum, mut alpha, mut count) = ([0u64; 3], 0u64, 0u64);
                for sy in y + oy * divisor..(y + (oy + 1) * divisor).min(y + h) {
                    for sx in x + ox * divisor..(x + (ox + 1) * divisor).min(x + w) {
                        let at = (sy as usize * frame.0 as usize + sx as usize) * 4;
                        let a = u64::from(pixels[at + 3]);
                        for (s, c) in sum.iter_mut().zip(&pixels[at..at + 3]) {
                            *s += u64::from(*c) * a;
                        }
                        alpha += a;
                        count += 1;
                    }
                }
                // Premultiplied averaging keeps transparent pixels from darkening edges.
                let channel = |s: u64| s.checked_div(alpha).unwrap_or(0) as u8;
                out.extend_from_slice(&[
                    channel(sum[0]),
                    channel(sum[1]),
                    channel(sum[2]),
                    (alpha / count) as u8,
                ]);
            }
        }
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, cw, ch);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::High);
        encoder.write_header()?.write_image_data(&out)?;
        if png.len() <= max_bytes {
            return Ok(Crop {
                png,
                width: cw,
                height: ch,
                divisor,
            });
        }
        ensure!(cw > 1 || ch > 1, "a 1x1 crop exceeds {max_bytes} bytes");
        divisor *= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Cache {
        fn decode(&mut self, png_base64: &str, width: u32, height: u32) -> Result<ImageAsset> {
            if let Some(hit) = self.get(png_base64, width, height) {
                return hit;
            }
            let image = decode_base64_png(png_base64, width, height)?;
            self.insert(png_base64, image.clone());
            Ok(image)
        }
    }

    /// A 1x1 PNG padded to `len` bytes with a private ancillary chunk, distinct per `seed`.
    fn padded_pixel(seed: u32, len: usize) -> String {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 1, 1);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header");
        let filler = len.saturating_sub(100);
        let mut data = seed.to_be_bytes().to_vec();
        data.resize(filler.max(4), 0);
        writer
            .write_chunk(png::chunk::ChunkType(*b"prVt"), &data)
            .expect("chunk");
        writer.write_image_data(&[1, 2, 3]).expect("data");
        writer.finish().expect("finish");
        base64_encode(&png)
    }

    #[test]
    fn tiny_pixel_large_payload_churn_stays_within_every_bound() {
        let limits = Limits {
            rgba: 1024,
            encoded: 512 * 1024,
            entries: 8,
        };
        for bound in [limits, CACHE_LIMITS] {
            let mut cache = Cache::new(bound);
            for seed in 0..40 {
                cache
                    .decode(&padded_pixel(seed, MAX_PNG_BYTES), 1, 1)
                    .expect("decodes");
                assert!(cache.encoded <= bound.encoded && cache.entries.len() <= bound.entries);
            }
        }
        let mut cache = Cache::new(limits);
        let mut peak = (0, 0, 0);
        for seed in 0..64 {
            let key = padded_pixel(seed, MAX_PNG_BYTES);
            assert!(key.len() > 120_000 && key.len() <= MAX_PNG_BASE64);
            cache.decode(&key, 1, 1).expect("decodes");
            peak = (
                peak.0.max(cache.entries.len()),
                peak.1.max(cache.encoded),
                peak.2.max(cache.rgba),
            );
            assert_eq!(
                cache.encoded,
                cache.entries.keys().map(String::len).sum::<usize>()
            );
        }
        assert!(peak.0 <= limits.entries, "{peak:?}");
        assert!(peak.1 <= limits.encoded, "{peak:?}");
        assert!(peak.2 <= limits.rgba, "{peak:?}");
        assert_eq!(
            cache.entries.len(),
            4,
            "encoded bytes, not pixels, bind here"
        );
        // Entry count binds when payloads are small.
        let mut cache = Cache::new(limits);
        for seed in 0..64 {
            cache.decode(&padded_pixel(seed, 0), 1, 1).expect("decodes");
        }
        assert_eq!(cache.entries.len(), limits.entries);
    }

    #[test]
    fn hits_reuse_the_decoded_asset_and_recency_decides_eviction() {
        let limits = Limits {
            rgba: 1024,
            encoded: 1024 * 1024,
            entries: 2,
        };
        let mut cache = Cache::new(limits);
        let (a, b, c) = (padded_pixel(1, 0), padded_pixel(2, 0), padded_pixel(3, 0));
        let first = cache.decode(&a, 1, 1).expect("a");
        cache.decode(&b, 1, 1).expect("b");
        assert_eq!(cache.decode(&a, 1, 1).expect("hit").id(), first.id());
        assert!(
            cache.decode(&a, 2, 1).is_err(),
            "declared size is checked on hits"
        );
        cache.decode(&c, 1, 1).expect("c");
        assert_eq!(cache.decodes, 3);
        assert!(cache.entries.contains_key(&a) && !cache.entries.contains_key(&b));
    }

    #[test]
    fn crops_always_terminate_within_the_fixed_budget() {
        let pixels = vec![200u8; 4];
        let crop = crop_png(&pixels, (1, 1), [0, 0, 1, 1]).expect("1x1");
        assert_eq!((crop.width, crop.height, crop.divisor), (1, 1, 1));
        assert!(crop_png(&pixels, (1, 1), [0, 0, 0, 1]).is_err());
        assert!(crop_png(&pixels, (1, 1), [1, 0, 1, 1]).is_err());
        assert!(crop_png(&pixels[..3], (1, 1), [0, 0, 1, 1]).is_err());
    }
}
