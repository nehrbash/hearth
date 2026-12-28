//! Markdown and Org documents: parsed once, laid out for a width and painted as one node.

mod parse;

use std::ops::Range;
use std::sync::{Arc, LazyLock, Mutex};

use serde::Deserialize;

use parse::{Block, Kind, Run, Style, parse};
pub use parse::{Document, Format};

use crate::graph::srgb_bytes;
use crate::scene::Bounds;
use crate::shape_render::Shape;
use crate::text::{Label, Span, with_shaped};

pub const MAX_MARKUP: usize = 64 * 1024;
/// Widest line a document asks for when nothing limits it, in ems.
const MEASURE: f32 = 45.0;
/// Narrowest useful column, in ems; a real minimum would need a pass at one pixel.
const NARROWEST: f32 = 8.0;
const LINE: f32 = 1.35;
const INLINE_CODE: f32 = 0.92;
const SMALL: f32 = 0.7;
const WORD_JOINER: char = '\u{2060}';
/// Slanted glyphs lean out of their line.
const BLEED: f32 = 0.35;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Palette {
    pub muted: Option<[f32; 4]>,
    pub link: Option<[f32; 4]>,
    pub accent: Option<[f32; 4]>,
    pub code: Option<[f32; 4]>,
    pub rule: Option<[f32; 4]>,
    pub surface: Option<[f32; 4]>,
}

impl Palette {
    pub(crate) fn colors(&self) -> impl Iterator<Item = &[f32; 4]> {
        [
            &self.muted,
            &self.link,
            &self.accent,
            &self.code,
            &self.rule,
            &self.surface,
        ]
        .into_iter()
        .flatten()
    }
}

/// A document laid out for one width, in logical pixels from its top-left corner.
#[derive(Debug, Default, PartialEq)]
pub struct Page {
    pub size: [f32; 2],
    lines: Vec<Line>,
    marks: Vec<Mark>,
    /// Where each link is drawn, one rectangle per line it spans.
    pub links: Vec<Vec<[f32; 4]>>,
}

#[derive(Debug, PartialEq)]
struct Line {
    bounds: [f32; 4],
    font_size: f32,
    bold: bool,
    text: String,
    spans: Vec<Piece>,
}

#[derive(Debug, PartialEq)]
struct Piece {
    range: Range<usize>,
    style: Style,
    size: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ink {
    Surface,
    Rule,
    Underline(Style),
    Strike(Style),
    /// Shown while the link is hovered or focused.
    Link(u16),
}

#[derive(Debug, PartialEq)]
struct Mark {
    bounds: [f32; 4],
    radius: f32,
    ink: Ink,
}

/// Recently used values, bounded by count and by the source bytes behind them.
struct Recent<K, V> {
    entries: Vec<(K, Arc<V>, usize, u64)>,
    tick: u64,
}

impl<K, V> Default for Recent<K, V> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            tick: 0,
        }
    }
}

impl<K, V> Recent<K, V> {
    const MAX_ENTRIES: usize = 128;
    const MAX_BYTES: usize = 1024 * 1024;
    fn get(&mut self, matches: impl Fn(&K) -> bool) -> Option<Arc<V>> {
        self.tick += 1;
        let tick = self.tick;
        self.entries
            .iter_mut()
            .find(|entry| matches(&entry.0))
            .map(|entry| {
                entry.3 = tick;
                entry.1.clone()
            })
    }
    fn insert(&mut self, key: K, value: Arc<V>, bytes: usize) {
        self.tick += 1;
        self.entries.push((key, value, bytes, self.tick));
        while self.entries.len() > 1
            && (self.entries.len() > Self::MAX_ENTRIES
                || self.entries.iter().map(|entry| entry.2).sum::<usize>() > Self::MAX_BYTES)
        {
            let oldest = (0..self.entries.len()).min_by_key(|at| self.entries[*at].3);
            self.entries.swap_remove(oldest.unwrap_or(0));
        }
    }
}

type PageKey = (Arc<Document>, u32, String, u32);
static PARSED: LazyLock<Mutex<Recent<(Format, String), Document>>> = LazyLock::new(Mutex::default);
static PAGES: LazyLock<Mutex<Recent<PageKey, Page>>> = LazyLock::new(Mutex::default);

/// The parsed form of `markup`, shared between commits that repeat it.
pub fn parsed(format: Format, markup: &str) -> Arc<Document> {
    let hit = |key: &(Format, String)| key.0 == format && key.1 == markup;
    if let Some(found) = PARSED.lock().ok().and_then(|mut recent| recent.get(hit)) {
        return found;
    }
    let document = Arc::new(parse(format, markup));
    if let Ok(mut recent) = PARSED.lock() {
        recent.insert((format, markup.to_owned()), document.clone(), markup.len());
    }
    document
}

/// `document` laid out for `width` logical pixels.
pub fn page(document: &Arc<Document>, font_size: f32, family: &str, width: f32) -> Arc<Page> {
    let width = width.max(1.0);
    let hit = |key: &PageKey| {
        Arc::ptr_eq(&key.0, document)
            && key.1 == font_size.to_bits()
            && key.2 == family
            && key.3 == width.to_bits()
    };
    if let Some(found) = PAGES.lock().ok().and_then(|mut recent| recent.get(hit)) {
        return found;
    }
    let page = Arc::new(Setter::set(document, font_size, family, width));
    if let Ok(mut recent) = PAGES.lock() {
        let key = (
            document.clone(),
            font_size.to_bits(),
            family.to_owned(),
            width.to_bits(),
        );
        recent.insert(key, page.clone(), document.bytes);
    }
    page
}

/// The room a layout pass offers a document.
#[derive(Clone, Copy, Debug)]
pub enum Room {
    Exactly(f32),
    UpTo(f32),
    Unlimited,
    Least,
}

pub fn measure(document: &Arc<Document>, font_size: f32, family: &str, room: Room) -> [f32; 2] {
    let widest = match room {
        Room::Exactly(width) => return [width, page(document, font_size, family, width).size[1]],
        Room::UpTo(width) => width,
        Room::Unlimited => MEASURE * font_size,
        Room::Least => return [NARROWEST * font_size, LINE * font_size],
    };
    page(document, font_size, family, widest).size
}

/// Places blocks from the top down.
struct Setter<'a> {
    em: f32,
    family: &'a str,
    page: Page,
    code_block: bool,
}

impl Setter<'_> {
    fn set(document: &Document, em: f32, family: &str, width: f32) -> Page {
        let mut setter = Setter {
            em,
            family,
            page: Page {
                links: vec![Vec::new(); document.links.len()],
                ..Page::default()
            },
            code_block: false,
        };
        let (columns, lists) = setter.marker_columns(&document.blocks);
        let mut top = 0.0;
        let mut widest: f32 = 0.0;
        // Where the bar of each open quote starts.
        let mut quotes: Vec<f32> = Vec::new();
        for (index, block) in document.blocks.iter().enumerate() {
            let bottom = top;
            if let Some(previous) = index.checked_sub(1).map(|at| &document.blocks[at]) {
                top += (gap(previous, block, document.format) * em).round();
            }
            setter.close_quotes(&mut quotes, usize::from(block.quote), bottom);
            quotes.resize(usize::from(block.quote), top);
            let quoted = f32::from(block.quote) * em;
            let indent: f32 = lists[index].iter().map(|list| columns[*list]).sum();
            let left = (quoted + indent).min(width - 3.0 * em).max(0.0);
            if let Some(marker) = &block.marker {
                let size = setter.natural(std::slice::from_ref(&muted(marker)), em, false);
                let at = [(left - 0.45 * em - size).max(0.0), top];
                setter.text(&[muted(marker)], at, size + 2.0, em, false);
            }
            let room = (width - left).max(1.0);
            let [w, h] = setter.block(block, document.format, [left, top], room);
            widest = widest.max(left + w);
            top += h;
        }
        setter.close_quotes(&mut quotes, 0, top);
        setter.page.size = [widest.ceil().min(width), top.ceil()];
        setter.page
    }

    fn close_quotes(&mut self, open: &mut Vec<f32>, keep: usize, bottom: f32) {
        while open.len() > keep {
            let Some(from) = open.pop() else { return };
            let x = open.len() as f32 * self.em;
            self.mark([x, from, 0.2 * self.em, bottom - from], 0.1, Ink::Rule);
        }
    }

    /// Radius is in ems.
    fn mark(&mut self, bounds: [f32; 4], radius: f32, ink: Ink) {
        self.page.marks.push(Mark {
            bounds,
            radius: radius * self.em,
            ink,
        });
    }

    /// The width of each list's marker column, and the lists around each block. Items of
    /// one list share a column, so "9." and "10." line up.
    fn marker_columns(&self, blocks: &[Block]) -> (Vec<f32>, Vec<Vec<usize>>) {
        let mut columns: Vec<f32> = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        let mut around = Vec::with_capacity(blocks.len());
        let mut known: std::collections::HashMap<&str, f32> = Default::default();
        for block in blocks {
            open.truncate(block.depth.into());
            while open.len() < block.depth.into() {
                open.push(columns.len());
                columns.push(1.4 * self.em);
            }
            if let (Some(marker), Some(list)) = (&block.marker, open.last()) {
                let width = *known
                    .entry(marker)
                    .or_insert_with(|| self.natural(&[muted(marker)], self.em, false));
                columns[*list] = columns[*list].max(width + 0.6 * self.em);
            }
            around.push(open.clone());
        }
        (columns, around)
    }

    fn block(&mut self, block: &Block, format: Format, at: [f32; 2], width: f32) -> [f32; 2] {
        let em = self.em;
        match &block.kind {
            Kind::Paragraph => self.text(&block.runs, at, width, em, false),
            Kind::Heading(level) => {
                let ratio = match (format, level) {
                    (Format::Notification, 1 | 2) => 1.1,
                    (Format::Notification, _) => 1.0,
                    (_, 1) => 1.6,
                    (_, 2) => 1.3,
                    (_, 3) => 1.12,
                    _ => 1.0,
                };
                self.text(&block.runs, at, width, em * ratio, true)
            }
            Kind::Code => {
                let pad = [0.8 * em, 0.55 * em];
                let slot = self.page.marks.len();
                self.mark([0.0; 4], 0.4, Ink::Surface);
                let room = (width - 2.0 * pad[0]).max(1.0);
                let inside = [at[0] + pad[0], at[1] + pad[1]];
                self.code_block = true;
                let [w, h] = self.text(&block.runs, inside, room, em * INLINE_CODE, false);
                self.code_block = false;
                let height = h + 2.0 * pad[1];
                self.page.marks[slot].bounds = [at[0], at[1], width, height];
                [w + 2.0 * pad[0], height]
            }
            Kind::Rule => {
                self.mark(
                    [at[0], at[1] + 0.4 * em, width, (0.06 * em).max(1.0)],
                    0.0,
                    Ink::Rule,
                );
                [0.0, 0.8 * em]
            }
            Kind::Table { rows, header } => self.table(rows, *header, at, width),
        }
    }

    fn table(
        &mut self,
        rows: &[Vec<Vec<Run>>],
        header: bool,
        at: [f32; 2],
        width: f32,
    ) -> [f32; 2] {
        let em = self.em;
        let pad = [0.6 * em, 0.3 * em];
        let mut columns = vec![0.0_f32; rows.iter().map(Vec::len).max().unwrap_or(0)];
        for (index, row) in rows.iter().enumerate() {
            for (column, cell) in columns.iter_mut().zip(row) {
                let natural = self.natural(cell, em, header && index == 0);
                *column = column.max(natural.ceil() + 1.0 + 2.0 * pad[0]);
            }
        }
        fit(&mut columns, width, 3.0 * em);
        let total = columns.iter().sum::<f32>().min(width);
        let mut top = at[1];
        for (index, row) in rows.iter().enumerate() {
            let head = header && index == 0;
            let mut left = at[0];
            let mut height = LINE * em;
            for (column, cell) in columns.iter().zip(row) {
                let inside = [left + pad[0], top + pad[1]];
                let [_, h] = self.text(cell, inside, column - 2.0 * pad[0], em, head);
                height = height.max(h);
                left += column;
            }
            top += height + 2.0 * pad[1];
            if index + 1 < rows.len() {
                let line = if head { 2.0 } else { 1.0 };
                self.mark([at[0], top, total, line], 0.0, Ink::Rule);
                top += line;
            }
        }
        [total, top - at[1]]
    }

    fn label(&self, runs: &[Run], width: f32, size: f32, bold: bool) -> Label {
        let mut text = String::with_capacity(runs.iter().map(|run| run.text.len()).sum());
        let mut spans = Vec::with_capacity(runs.len());
        // cosmic-text shapes an all-ASCII word in its first letter's style, so a joiner
        // marks a change inside one; the monospaced face has no glyph for it.
        let split = |left: &Run, right: &Run| {
            !left.text.ends_with(char::is_whitespace)
                && !right.text.starts_with(char::is_whitespace)
        };
        for (index, run) in runs.iter().enumerate() {
            let start = text.len();
            if index > 0 && runs[index - 1].style.code && split(&runs[index - 1], run) {
                text.push(WORD_JOINER);
            }
            text.push_str(&run.text);
            if !run.style.code && runs.get(index + 1).is_some_and(|next| split(run, next)) {
                text.push(WORD_JOINER);
            }
            spans.push(Span {
                range: start..text.len(),
                color: [0; 4],
                weight: if bold || run.style.bold { 700 } else { 400 },
                mono: run.style.code,
                italic: run.style.italic,
                size: if run.style.code && !self.code_block {
                    INLINE_CODE
                } else if run.style.small {
                    SMALL
                } else {
                    1.0
                },
            });
        }
        let mut label = Label::new(text, [0.0, 0.0, width, 0.0], size, [0; 4])
            .with_family(self.family)
            .wrap();
        label.spans = spans;
        label
    }

    /// Width of `runs` on one line.
    fn natural(&self, runs: &[Run], size: f32, bold: bool) -> f32 {
        if runs.is_empty() {
            return 0.0;
        }
        with_shaped(&self.label(runs, 1e6, size, bold), |buffer| {
            buffer
                .layout_runs()
                .map(|run| run.line_w)
                .fold(0.0, f32::max)
        })
        .unwrap_or(0.0)
    }

    /// Breaks `runs` into lines from `at` down, and returns the widest line and the height.
    fn text(&mut self, runs: &[Run], at: [f32; 2], width: f32, size: f32, bold: bool) -> [f32; 2] {
        let mut extent = [0.0, LINE * size];
        if runs.is_empty() {
            return extent;
        }
        let label = self.label(runs, width, size, bold);
        let block = self.code_block;
        let page = &mut self.page;
        with_shaped(&label, |buffer| {
            for line in buffer.layout_runs() {
                extent[1] = f32::max(extent[1], line.line_top + line.line_height);
                let blank = |range: Range<usize>| {
                    line.text
                        .get(range)
                        .is_none_or(|text| text.trim().is_empty())
                };
                let Some(last) = line.glyphs.iter().rposition(|g| !blank(g.start..g.end)) else {
                    continue;
                };
                let glyphs = &line.glyphs[..=last];
                extent[0] = f32::max(extent[0], glyphs[last].x + glyphs[last].w);
                let mut order: Vec<_> = glyphs.iter().collect();
                order.sort_by_key(|glyph| glyph.start);
                let start = order[0].start;
                let mut spans: Vec<Piece> = Vec::new();
                for glyph in order {
                    let range = glyph.start - start..glyph.end - start;
                    let style = runs[glyph.metadata].style;
                    match spans.last_mut() {
                        Some(last) if last.style == style || range.start < last.range.end => {
                            last.range.end = last.range.end.max(range.end);
                        }
                        _ => spans.push(Piece {
                            range,
                            style,
                            size: label.spans[glyph.metadata].size,
                        }),
                    }
                }
                let end = start + spans.last().map_or(0, |span| span.range.end);
                let baseline = at[1] + line.line_y;
                for group in glyphs.chunk_by(|a, b| a.metadata == b.metadata) {
                    let style = runs[group[0].metadata].style;
                    let x = at[0] + group[0].x;
                    let w = group[group.len() - 1].x + group[group.len() - 1].w - group[0].x;
                    let stroke = (0.07 * size).max(1.0);
                    let below = [x, baseline + 0.13 * size, w, stroke];
                    let mut mark = |bounds, radius, ink| {
                        page.marks.push(Mark {
                            bounds,
                            radius,
                            ink,
                        });
                    };
                    if style.code && !block {
                        let around = [
                            x - 0.1 * size,
                            baseline - 0.92 * size,
                            w + 0.2 * size,
                            1.2 * size,
                        ];
                        mark(around, 0.25 * size, Ink::Surface);
                    }
                    if style.underline {
                        mark(below, 0.0, Ink::Underline(style));
                    }
                    if style.strike {
                        let through = [x, baseline - 0.3 * size, w, stroke];
                        mark(through, 0.0, Ink::Strike(style));
                    }
                    if let Some(link) = style.link {
                        mark(below, 0.0, Ink::Link(link));
                        page.links[usize::from(link)].push([
                            x,
                            at[1] + line.line_top,
                            w,
                            line.line_height,
                        ]);
                    }
                }
                page.lines.push(Line {
                    bounds: [at[0], at[1] + line.line_top, width, line.line_height],
                    font_size: size,
                    bold,
                    text: line.text[start..end].to_owned(),
                    spans,
                });
            }
        });
        extent
    }
}

fn muted(text: &str) -> Run {
    Run {
        text: text.to_owned(),
        style: Style {
            muted: true,
            ..Style::default()
        },
    }
}

/// Space between two blocks, in ems.
fn gap(above: &Block, below: &Block, format: Format) -> f32 {
    match (&above.kind, &below.kind) {
        // A numbered list right after a bulleted one is another list.
        _ if below.marker.is_some() && above.depth > 0 => {
            let numbered = |block: &Block| {
                block
                    .marker
                    .as_ref()
                    .map(|marker| marker.starts_with(|c: char| c.is_ascii_digit()))
            };
            let apart = above.depth == below.depth
                && above.marker.is_some()
                && numbered(above) != numbered(below);
            if apart { 0.6 } else { 0.2 }
        }
        _ if format == Format::Notification => 0.4,
        (Kind::Heading(_), _) => 0.35,
        (_, Kind::Heading(_)) => 1.0,
        _ => 0.6,
    }
}

/// Narrows the widest columns until all fit `width`; none goes below `least`.
fn fit(columns: &mut [f32], width: f32, least: f32) {
    let mut left = width;
    let mut order: Vec<usize> = (0..columns.len()).collect();
    order.sort_by(|a, b| columns[*a].total_cmp(&columns[*b]));
    for (done, &index) in order.iter().enumerate() {
        let share = left / (order.len() - done) as f32;
        columns[index] = columns[index].min(share.max(least).floor());
        left -= columns[index];
    }
}

/// What a page is painted with.
pub struct Paint<'a> {
    pub color: [f32; 4],
    pub palette: &'a Palette,
    pub family: &'a str,
    pub hovered: Option<usize>,
    pub focused: Option<usize>,
}

impl Paint<'_> {
    fn faded(&self, share: f32) -> [f32; 4] {
        let [r, g, b, a] = self.color;
        [r, g, b, a * share]
    }
    fn link(&self) -> [f32; 4] {
        self.palette.link.unwrap_or([0.25, 0.5, 1.0, self.color[3]])
    }
    fn text(&self, style: &Style) -> [f32; 4] {
        if style.link.is_some() {
            self.link()
        } else if style.accent {
            self.palette.accent.unwrap_or(self.link())
        } else if style.muted {
            self.palette.muted.unwrap_or(self.faded(0.65))
        } else if style.code {
            self.palette.code.unwrap_or(self.color)
        } else {
            self.color
        }
    }
}

/// The visible part of a page in physical pixels, bottom to top.
#[derive(Default)]
pub struct Painted {
    pub under: Vec<Shape>,
    pub lines: Vec<Label>,
    pub over: Vec<Shape>,
}

impl Page {
    /// Paints what `clip` shows with the page's corner at `at`. `clip` is in physical
    /// pixels, `at` in logical ones, and `scale` turns the second into the first.
    pub fn paint(&self, at: [f32; 2], scale: f32, clip: [f32; 4], paint: &Paint) -> Painted {
        let mut painted = Painted::default();
        let place = |[x, y, w, h]: [f32; 4]| {
            [
                (x + at[0]) * scale,
                (y + at[1]) * scale,
                w * scale,
                h * scale,
            ]
        };
        let seen = |[_, y, _, h]: [f32; 4]| y < clip[1] + clip[3] && y + h > clip[1];
        for mark in &self.marks {
            let [x, y, w, h] = place(mark.bounds);
            if !seen([x, y, w, h]) {
                continue;
            }
            let (color, over) = match mark.ink {
                Ink::Surface => (paint.palette.surface.unwrap_or(paint.faded(0.04)), false),
                Ink::Rule => (paint.palette.rule.unwrap_or(paint.faded(0.18)), false),
                Ink::Underline(style) => (paint.text(&style), false),
                Ink::Strike(style) => (paint.text(&style), true),
                Ink::Link(link) => {
                    let link = Some(usize::from(link));
                    if paint.hovered != link && paint.focused != link {
                        continue;
                    }
                    (paint.link(), false)
                }
            };
            // A thin line between pixels would blur over two.
            let bounds = if h < 4.0 * scale {
                Bounds::new(x, y.round(), w, h.round().max(1.0))
            } else {
                Bounds::new(x, y, w, h)
            };
            let shape = Shape::Rect {
                bounds,
                radius: mark.radius * scale,
                fill: color,
                border: None,
                gradient: None,
            };
            if over {
                painted.over.push(shape);
            } else {
                painted.under.push(shape);
            }
        }
        if let Some(rects) = paint.focused.and_then(|link| self.links.get(link)) {
            let [r, g, b, a] = paint.link();
            painted.under.extend(rects.iter().map(|rect| {
                let [x, y, w, h] = place(*rect);
                Shape::Rect {
                    bounds: Bounds::new(x - 3.0 * scale, y, w + 6.0 * scale, h),
                    radius: 4.0 * scale,
                    fill: [r, g, b, a * 0.2],
                    border: None,
                    gradient: None,
                }
            }));
        }
        let page = place([0.0, 0.0, self.size[0], self.size[1]]);
        for line in &self.lines {
            let bounds = place(line.bounds);
            if !seen(bounds) {
                continue;
            }
            let font_size = line.font_size * scale;
            let mut label = Label::new(
                line.text.clone(),
                bounds,
                font_size,
                srgb_bytes(paint.color),
            )
            .with_family(paint.family);
            label.bleed = BLEED * font_size;
            label.clip = Some([
                page[0] - label.bleed,
                page[1],
                page[2] + 2.0 * label.bleed,
                page[3],
            ]);
            label.spans = line
                .spans
                .iter()
                .map(|piece| Span {
                    range: piece.range.clone(),
                    color: srgb_bytes(if piece.style.code && piece.size == 1.0 {
                        paint.color
                    } else {
                        paint.text(&piece.style)
                    }),
                    weight: if line.bold || piece.style.bold {
                        700
                    } else {
                        400
                    },
                    mono: piece.style.code,
                    italic: piece.style.italic,
                    size: piece.size,
                })
                .collect();
            painted.lines.push(label);
        }
        painted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn laid(format: Format, markup: &str, width: f32) -> Arc<Page> {
        page(&parsed(format, markup), 16.0, "DejaVu Sans", width)
    }

    #[test]
    fn every_line_and_link_stays_within_the_width() {
        let markup = "- a [long link that has to wrap](https://a.b) and *some* `code` after it\n\n\
            | one column with words | another column with words | third |\n|---|---|---|\n| a | b | c |\n";
        let page = laid(Format::Markdown, markup, 160.0);
        assert!(page.links[0].len() > 1, "the link wraps");
        assert!(page.size[0] <= 160.0);
        for [x, _, w, _] in page.links[0].iter() {
            assert!(*x >= 0.0 && x + w <= 160.0);
        }
        let bottoms = page
            .lines
            .iter()
            .map(|line| line.bounds[1] + line.bounds[3]);
        assert!(bottoms.fold(0.0, f32::max) <= page.size[1]);
        // A page asked to be as wide as its widest line breaks nowhere new.
        let document = parsed(
            Format::Markdown,
            "Some words on a line\n\n    code\n\nand more",
        );
        let [width, height] = measure(&document, 16.0, "DejaVu Sans", Room::Unlimited);
        assert_eq!(
            measure(&document, 16.0, "DejaVu Sans", Room::Exactly(width)),
            [width, height]
        );
    }

    #[test]
    fn a_style_ends_inside_a_word() {
        let width = |markup: &str| {
            let document = parsed(Format::Markdown, markup);
            measure(&document, 16.0, "DejaVu Sans", Room::Unlimited)[0]
        };
        let apart = width("<b>(</b>") + width("mmmm");
        // Each width is rounded up; four bold letters would be 4 px wider.
        assert!((width("<b>(</b>mmmm") - apart).abs() < 2.0);
    }

    #[test]
    fn only_the_visible_part_is_painted() {
        let page = laid(Format::Markdown, &"words\n\n".repeat(500), 300.0);
        let paint = Paint {
            color: [1.0; 4],
            palette: &Palette::default(),
            family: "DejaVu Sans",
            hovered: None,
            focused: None,
        };
        let clip = [0.0, 0.0, 600.0, 400.0];
        let painted = page.paint([0.0, -1000.0], 2.0, clip, &paint);
        assert!((5..12).contains(&painted.lines.len()));
    }

    /// Run by hand with `--release --ignored --nocapture`; the budgets are in ADR-019.
    #[test]
    #[ignore = "a measurement"]
    fn budget() {
        let section = "## Heading\n\nSome **bold** words with `code` and a [link](https://a.b) that \
            run on for a while so the paragraph wraps over a few lines at this width.\n\n\
            - one\n- two\n\n| a | b |\n|---|---|\n| cell one | cell two |\n\n```\nlet x = 1;\n```\n\n";
        let mixed = section.repeat(MAX_MARKUP / section.len());
        let single = "word ".repeat(MAX_MARKUP / 5);
        for (name, markup) in [("mixed", mixed), ("one paragraph", single)] {
            let start = std::time::Instant::now();
            let document = parsed(Format::Markdown, &markup);
            let parsing = start.elapsed();
            let laid = page(&document, 15.0, "DejaVu Sans", 700.0);
            let cold = start.elapsed();
            let paint = Paint {
                color: [1.0; 4],
                palette: &Palette::default(),
                family: "DejaVu Sans",
                hovered: None,
                focused: None,
            };
            let gpu =
                pollster::block_on(crate::gpu::Gpu::request(&crate::gpu::Gpu::instance(), None))
                    .expect("a GPU");
            let mut text = crate::text::TextSystem::new(&gpu, wgpu::TextureFormat::Rgba8UnormSrgb);
            let mut frames: Vec<f64> = (0..400)
                .map(|step| {
                    let start = std::time::Instant::now();
                    let clip = [0.0, 0.0, 700.0, 900.0];
                    let painted = laid.paint([0.0, step as f32 * -48.0], 1.0, clip, &paint);
                    text.prepare(&gpu, [700, 900], &painted.lines)
                        .expect("prepared text");
                    start.elapsed().as_secs_f64() * 1000.0
                })
                .skip(5)
                .collect();
            frames.sort_by(f64::total_cmp);
            println!(
                "{name}: parse {parsing:?}, cold commit {cold:?}, height {}, scroll p50 {:.2} ms p99 {:.2} ms",
                laid.size[1],
                frames[frames.len() / 2],
                frames[frames.len() * 99 / 100]
            );
        }
    }
}
