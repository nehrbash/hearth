//! Antialiased coverage masks of paths, and the bounded cache that keeps them.

use super::{Command, FillRule, LineCap, LineJoin, Mesh};
use crate::scene::Bounds;
use resvg::tiny_skia;
use std::collections::{BTreeSet, HashMap};

/// Larger masks cost more to rasterise and hold than their smooth edges are worth.
const MAX_PIXELS: u64 = 2 * 1024 * 1024;
/// The texture limit every adapter grants.
const MAX_SIDE: u32 = 8192;
const MAX_BYTES: usize = 32 * 1024 * 1024;
/// Frames an absent path keeps its masks, as one renderer may draw several outputs in turn.
const LINGER: u64 = 8;
/// Subpixel positions per axis.
const PHASES: i32 = 4;

/// What one mask covers; a fill and stroke of one colour share a mask so they never blend twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Part {
    Fill,
    Stroke,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub id: u64,
    pub part: Part,
    /// Quarter pixels right and down of a whole pixel.
    pub phase: [u8; 2],
}

/// Splits a translation into whole pixels and the nearest quarter-pixel phase.
pub(crate) fn split(offset: [f32; 2]) -> ([i32; 2], [u8; 2]) {
    let quarters = offset.map(|v| (v * PHASES as f32).round() as i32);
    (
        quarters.map(|q| q.div_euclid(PHASES)),
        quarters.map(|q| q.rem_euclid(PHASES) as u8),
    )
}

/// The pixels a mask spans, relative to the whole-pixel position of its path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Extent {
    pub origin: [i32; 2],
    pub size: [u32; 2],
}

impl Extent {
    /// `None` when the mask would be too large to keep.
    pub(crate) fn of(bounds: Bounds, phase: [u8; 2]) -> Option<Self> {
        let shift = phase.map(|p| f32::from(p) / PHASES as f32);
        // The margin absorbs the tolerance of the tessellated bounds.
        let low = [bounds.x + shift[0], bounds.y + shift[1]].map(|v| v.floor() as i32 - 1);
        let high = [
            bounds.x + bounds.width + shift[0],
            bounds.y + bounds.height + shift[1],
        ]
        .map(|v| v.ceil() as i32 + 1);
        let size = [0, 1].map(|axis| (high[axis] - low[axis]).max(1) as u32);
        let fits = size.iter().all(|side| *side <= MAX_SIDE)
            && u64::from(size[0]) * u64::from(size[1]) <= MAX_PIXELS;
        fits.then_some(Self { origin: low, size })
    }
    pub(crate) fn bytes(&self) -> usize {
        self.size[0] as usize * self.size[1] as usize
    }
}

fn outline(commands: &[Command]) -> Option<tiny_skia::Path> {
    let mut path = tiny_skia::PathBuilder::new();
    for command in commands {
        match *command {
            Command::Move([x, y]) => path.move_to(x, y),
            Command::Line([x, y]) => path.line_to(x, y),
            Command::Quad(a, b) => path.quad_to(a[0], a[1], b[0], b[1]),
            Command::Cubic(a, b, c) => path.cubic_to(a[0], a[1], b[0], b[1], c[0], c[1]),
            Command::Close => path.close(),
        }
    }
    path.finish()
}

/// Coverage of `part`, one byte per pixel of `extent`.
pub(super) fn rasterise(
    mesh: &Mesh,
    part: Part,
    phase: [u8; 2],
    extent: Extent,
) -> Option<Vec<u8>> {
    let mut mask = tiny_skia::Mask::new(extent.size[0], extent.size[1])?;
    let place = tiny_skia::Transform::from_translate(
        f32::from(phase[0]) / PHASES as f32 - extent.origin[0] as f32,
        f32::from(phase[1]) / PHASES as f32 - extent.origin[1] as f32,
    );
    let path = outline(&mesh.commands)?;
    if part != Part::Stroke
        && let Some(rule) = mesh.fill
    {
        let rule = match rule {
            FillRule::EvenOdd => tiny_skia::FillRule::EvenOdd,
            FillRule::NonZero => tiny_skia::FillRule::Winding,
        };
        mask.fill_path(&path, rule, true, place);
    }
    if part != Part::Fill
        && let Some(pen) = mesh.stroke
    {
        let stroke = tiny_skia::Stroke {
            width: pen.width,
            line_cap: match pen.cap {
                LineCap::Butt => tiny_skia::LineCap::Butt,
                LineCap::Round => tiny_skia::LineCap::Round,
                LineCap::Square => tiny_skia::LineCap::Square,
            },
            line_join: match pen.join {
                LineJoin::Miter => tiny_skia::LineJoin::Miter,
                LineJoin::MiterClip => tiny_skia::LineJoin::MiterClip,
                LineJoin::Round => tiny_skia::LineJoin::Round,
                LineJoin::Bevel => tiny_skia::LineJoin::Bevel,
            },
            ..Default::default()
        };
        let path = path.stroke(&stroke, 1.0)?;
        mask.fill_path(&path, tiny_skia::FillRule::Winding, true, place);
    }
    Some(mask.take())
}

struct Entry<T> {
    value: T,
    bytes: usize,
    used: u64,
}

/// Masks by path and phase, never holding more than its byte limit.
pub(crate) struct Cache<T> {
    entries: HashMap<Key, Entry<T>>,
    bytes: usize,
    limit: usize,
    frame: u64,
}

impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self::with_limit(MAX_BYTES)
    }
}

impl<T> Cache<T> {
    fn with_limit(limit: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            limit,
            frame: 0,
        }
    }

    /// Starts a frame, dropping unused masks of paths that are not in `live`.
    pub(crate) fn begin(&mut self, live: &BTreeSet<u64>) {
        self.frame += 1;
        let frame = self.frame;
        self.entries
            .retain(|key, entry| live.contains(&key.id) || frame - entry.used <= LINGER);
        self.bytes = self.entries.values().map(|entry| entry.bytes).sum();
    }

    /// The mask for `key`, made on a miss. `None` when it cannot be made, or when this
    /// frame's masks already fill the cache.
    pub(crate) fn get(
        &mut self,
        key: Key,
        bytes: usize,
        make: impl FnOnce() -> Option<T>,
    ) -> Option<&T> {
        if !self.entries.contains_key(&key) {
            while self.bytes + bytes > self.limit {
                let oldest = self
                    .entries
                    .iter()
                    .filter(|(_, entry)| entry.used != self.frame)
                    .min_by_key(|(_, entry)| entry.used)
                    .map(|(key, _)| *key)?;
                if let Some(old) = self.entries.remove(&oldest) {
                    self.bytes -= old.bytes;
                }
            }
            let value = make()?;
            self.bytes += bytes;
            self.entries.insert(
                key,
                Entry {
                    value,
                    bytes,
                    used: self.frame,
                },
            );
        }
        let entry = self.entries.get_mut(&key)?;
        entry.used = self.frame;
        Some(&entry.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::{Fill, PathData, Stroke};
    use anyhow::{Context, Result};

    const RED: [f32; 4] = [1.0, 0.0, 0.0, 0.5];

    fn square(fill: bool, stroke: bool) -> Result<PathData> {
        PathData::new(
            &[
                Command::Move([0.0, 0.0]),
                Command::Line([10.0, 0.0]),
                Command::Line([10.0, 10.0]),
                Command::Line([0.0, 10.0]),
                Command::Close,
            ],
            fill.then_some(Fill {
                color: RED,
                rule: FillRule::NonZero,
            }),
            stroke.then_some(Stroke {
                color: RED,
                width: 2.0,
                cap: LineCap::Round,
                join: LineJoin::Round,
            }),
        )
    }

    fn sample(path: &PathData, part: Part, phase: [u8; 2], at: [i32; 2]) -> Result<u8> {
        let extent = Extent::of(path.bounds(), phase).context("extent")?;
        let data = path.mask(part, phase, extent).context("mask")?;
        assert_eq!(data.len(), extent.bytes());
        let [x, y] = [0, 1].map(|axis| (at[axis] - extent.origin[axis]) as usize);
        Ok(data[y * extent.size[0] as usize + x])
    }

    #[test]
    fn whole_pixel_edges_stay_crisp_and_phases_share_coverage() -> Result<()> {
        let path = square(true, false)?;
        assert_eq!(sample(&path, Part::Fill, [0, 0], [-1, 5])?, 0);
        assert_eq!(sample(&path, Part::Fill, [0, 0], [0, 5])?, 255);
        assert_eq!(sample(&path, Part::Fill, [0, 0], [9, 5])?, 255);
        assert_eq!(sample(&path, Part::Fill, [0, 0], [10, 5])?, 0);
        let left = sample(&path, Part::Fill, [2, 0], [0, 5])?;
        let right = sample(&path, Part::Fill, [2, 0], [10, 5])?;
        assert!((112..=144).contains(&left), "{left}");
        assert!((112..=144).contains(&right), "{right}");
        Ok(())
    }

    #[test]
    fn a_fill_and_stroke_of_one_colour_are_one_layer() -> Result<()> {
        let path = square(true, true)?;
        assert_eq!(path.layers(), vec![(Part::Both, RED)]);
        assert_eq!(sample(&path, Part::Both, [0, 0], [0, 5])?, 255);
        assert_eq!(sample(&path, Part::Both, [0, 0], [5, 5])?, 255);
        let mixed = path.with_colors(RED, [0.0, 1.0, 0.0, 1.0])?;
        assert_eq!(
            mixed.layers(),
            vec![(Part::Fill, RED), (Part::Stroke, [0.0, 1.0, 0.0, 1.0])]
        );
        assert_eq!(mixed.id(), path.id(), "a recoloured path keeps its masks");
        assert_eq!(square(false, true)?.layers(), vec![(Part::Stroke, RED)]);
        Ok(())
    }

    #[test]
    fn offsets_split_into_pixels_and_quarters() {
        assert_eq!(split([3.0, -2.0]), ([3, -2], [0, 0]));
        assert_eq!(split([3.24, -0.25]), ([3, -1], [1, 3]));
        assert_eq!(split([2.99, 7.0001]), ([3, 7], [0, 0]));
    }

    #[test]
    fn oversized_masks_are_refused() {
        let extent = |w, h| Extent::of(Bounds::new(0.0, 0.0, w, h), [0, 0]);
        assert!(extent(1000.0, 1000.0).is_some());
        assert!(extent(2000.0, 2000.0).is_none());
        assert!(extent(9000.0, 1.0).is_none());
    }

    fn key(id: u64) -> Key {
        Key {
            id,
            part: Part::Fill,
            phase: [0, 0],
        }
    }

    #[test]
    fn masks_are_reused_until_their_path_leaves_the_scene() {
        let mut cache = Cache::with_limit(100);
        let mut made = 0;
        let mut draw = |cache: &mut Cache<u64>, live: &[u64], ids: &[u64]| {
            cache.begin(&live.iter().copied().collect());
            for id in ids {
                cache.get(key(*id), 10, || {
                    made += 1;
                    Some(*id)
                });
            }
            made
        };
        assert_eq!(draw(&mut cache, &[1, 2], &[1, 2]), 2);
        assert_eq!(draw(&mut cache, &[1, 2], &[1, 2]), 2, "reused");
        assert_eq!(draw(&mut cache, &[1, 2], &[1]), 2);
        assert_eq!(cache.bytes, 20, "a hidden path keeps its mask");
        assert_eq!(draw(&mut cache, &[1], &[1]), 2);
        assert_eq!(cache.bytes, 20, "another output may still show it");
        for _ in 0..LINGER {
            draw(&mut cache, &[1], &[1]);
        }
        assert_eq!((cache.bytes, cache.entries.len()), (10, 1));
    }

    #[test]
    fn the_cache_evicts_the_oldest_mask_and_never_exceeds_its_limit() {
        let mut cache = Cache::with_limit(30);
        let live: BTreeSet<u64> = (0..10).collect();
        for id in 0..3 {
            cache.begin(&live);
            assert!(cache.get(key(id), 10, || Some(id)).is_some());
        }
        cache.begin(&live);
        assert!(cache.get(key(0), 10, || None).is_some());
        assert!(cache.get(key(3), 10, || Some(3)).is_some());
        assert!(!cache.entries.contains_key(&key(1)), "1 was the oldest");
        assert!(cache.entries.contains_key(&key(2)));
        assert!(cache.get(key(4), 10, || Some(4)).is_some());
        assert!(
            cache.get(key(5), 10, || Some(5)).is_none(),
            "every mask is in use this frame"
        );
        assert_eq!(cache.bytes, 30);
    }
}
