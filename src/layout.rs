//! Resolves producer-declared flex layout into node bounds. Taffy stays private to this
//! module so the wire format never depends on it.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer, de};
use taffy::{
    AlignContent, AlignItems, AvailableSpace, Dimension, Display, FlexDirection, FlexWrap,
    LengthPercentage, LengthPercentageAuto, NodeId, Point, Position, Rect, Size, TaffyTree,
};

use crate::text::{Font, Overflow, measure};

const LIMIT: f32 = 1_000_000.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Length {
    #[default]
    Auto,
    Px(f32),
    Percent(f32),
}

impl<'de> Deserialize<'de> for Length {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(f32),
            Text(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Number(value) => Ok(Self::Px(value)),
            Raw::Text(text) if text == "auto" => Ok(Self::Auto),
            Raw::Text(text) => text
                .strip_suffix('%')
                .and_then(|n| n.parse::<f32>().ok())
                .map(Self::Percent)
                .ok_or_else(|| de::Error::custom("length must be a number, \"auto\" or \"N%\"")),
        }
    }
}

impl Length {
    fn valid(self) -> bool {
        match self {
            Self::Auto => true,
            Self::Px(v) => v.is_finite() && (0.0..=LIMIT).contains(&v),
            Self::Percent(v) => v.is_finite() && (0.0..=1000.0).contains(&v),
        }
    }
    fn dimension(self) -> Dimension {
        match self {
            Self::Auto => Dimension::auto(),
            Self::Px(v) => Dimension::length(v),
            Self::Percent(v) => Dimension::percent(v / 100.0),
        }
    }
    fn limit(self) -> LengthPercentageAuto {
        match self {
            Self::Auto => LengthPercentageAuto::auto(),
            Self::Px(v) => LengthPercentageAuto::length(v),
            Self::Percent(v) => LengthPercentageAuto::percent(v / 100.0),
        }
    }
}

/// Padding as one value for every edge or `[top, right, bottom, left]`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Edges([f32; 4]);

impl<'de> Deserialize<'de> for Edges {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            All(f32),
            Each([f32; 4]),
        }
        Ok(match Raw::deserialize(deserializer)? {
            Raw::All(v) => Self([v; 4]),
            Raw::Each(edges) => Self(edges),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Row,
    #[default]
    Column,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    Start,
    Center,
    End,
    Stretch,
}

impl Align {
    fn items(self) -> AlignItems {
        match self {
            Self::Start => AlignItems::START,
            Self::Center => AlignItems::CENTER,
            Self::End => AlignItems::END,
            Self::Stretch => AlignItems::STRETCH,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Justify {
    #[default]
    Start,
    Center,
    End,
    Between,
    Around,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    #[default]
    Flow,
    Absolute,
}

/// What a container does with children taller than itself.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Spill {
    #[default]
    Visible,
    /// Children keep their intrinsic height and the container scrolls them vertically.
    Scroll,
}

/// A node's `layout` field. A group with one is a flex container; any node with one is a
/// flex item of a laid-out parent, or the root of a laid-out subtree.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Style {
    pub direction: Direction,
    pub wrap: bool,
    pub gap: f32,
    pub padding: Edges,
    pub align: Option<Align>,
    #[serde(rename = "self")]
    pub align_self: Option<Align>,
    pub justify: Justify,
    pub grow: f32,
    pub shrink: Option<f32>,
    pub basis: Length,
    pub width: Length,
    pub height: Length,
    pub min_width: Option<Length>,
    pub min_height: Option<Length>,
    pub max_width: Option<Length>,
    pub max_height: Option<Length>,
    pub position: Placement,
    pub left: Option<f32>,
    pub top: Option<f32>,
    pub right: Option<f32>,
    pub bottom: Option<f32>,
    pub anchor: Option<Anchor>,
    pub overflow: Spill,
}

/// Places a layout root by its resolved size: the root's point at fraction `align` of
/// its size lands on `point`, then the root is moved inside `within` as far as it fits.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    pub point: [f32; 2],
    #[serde(default)]
    pub align: [f32; 2],
    pub within: [f32; 4],
}

impl Anchor {
    fn place(self, size: [f32; 2]) -> [f32; 2] {
        let axis = |i: usize| {
            let start = self.within[i];
            let end = start + self.within[i + 2] - size[i];
            // A centred odd size would land on a half pixel and blur the frame's edges.
            (self.point[i] - self.align[i] * size[i])
                .round()
                .min(end)
                .max(start)
        };
        [axis(0), axis(1)]
    }
}

impl Style {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.overflow == Spill::Visible || self.direction == Direction::Column,
            "Scrolling layout containers must be columns"
        );
        let amount = |v: f32| v.is_finite() && (0.0..=LIMIT).contains(&v);
        let inset = |v: Option<f32>| v.is_none_or(|v| v.is_finite() && v.abs() <= LIMIT);
        ensure!(
            amount(self.gap) && self.padding.0.iter().all(|v| amount(*v)),
            "Layout gap and padding must be finite, nonnegative pixels"
        );
        ensure!(
            amount(self.grow) && self.shrink.is_none_or(amount),
            "Layout grow and shrink must be finite and nonnegative"
        );
        ensure!(
            [self.basis, self.width, self.height]
                .into_iter()
                .chain(
                    [
                        self.min_width,
                        self.min_height,
                        self.max_width,
                        self.max_height
                    ]
                    .into_iter()
                    .flatten()
                )
                .all(Length::valid),
            "Layout lengths must be auto, 0..1000000 pixels or 0..1000%"
        );
        ensure!(
            [self.left, self.top, self.right, self.bottom]
                .into_iter()
                .all(inset),
            "Layout insets must be finite pixels"
        );
        ensure!(
            self.anchor.is_none_or(|a| {
                a.point
                    .iter()
                    .chain(&a.within)
                    .all(|v| v.is_finite() && v.abs() <= LIMIT)
                    && a.align.iter().all(|v| (0.0..=1.0).contains(v))
                    && a.within[2] >= 0.0
                    && a.within[3] >= 0.0
            }),
            "Layout anchor needs finite point and area and alignment fractions 0..1"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Text<'a> {
    pub text: &'a str,
    pub font_size: f32,
    pub font: Font<'a>,
    pub overflow: Overflow,
}

/// One retained node as layout sees it. Siblings flow in slice order; `order` stays a
/// paint concern, so a label painted above its background still follows it in flow.
#[derive(Clone, Copy, Debug)]
pub struct Item<'a> {
    pub parent: Option<usize>,
    pub group: bool,
    pub bounds: [f32; 4],
    pub style: Option<&'a Style>,
    pub text: Option<Text<'a>>,
    /// Pixel size of an image leaf; a laid-out image takes its size from this and `style`.
    pub image: Option<[f32; 2]>,
}

/// What a leaf measures itself from.
#[derive(Clone, Copy)]
enum Content<'a> {
    Text(Text<'a>),
    Image([f32; 2]),
}

/// Size of an image whose axes may be fixed: one fixed axis scales the other by the aspect
/// ratio, none yields the intrinsic size.
fn image_size([w, h]: [f32; 2], known: Size<Option<f32>>) -> Size<f32> {
    match (known.width, known.height) {
        (Some(width), Some(height)) => Size { width, height },
        (Some(width), None) => Size {
            width,
            height: width * h / w,
        },
        (None, Some(height)) => Size {
            width: height * w / h,
            height,
        },
        (None, None) => Size {
            width: w,
            height: h,
        },
    }
}

/// Resolved `[x, y, width, height]` per item, relative to the parent group's origin;
/// `None` keeps the item's own bounds. [`resolve_scrolling`] adds scroll extents.
///
/// A layout root sits at its bounds' origin; a positive bounds width or height is the
/// space it fills, zero sizes that axis to content. A child without a style inside a
/// laid-out group keeps its bounds, measured from the group's padding corner.
pub fn resolve(items: &[Item]) -> Result<Vec<Option<[f32; 4]>>> {
    Ok(resolve_scrolling(items)?.0)
}

/// Resolved bounds per item; see [`resolve`].
pub type Resolved = Vec<Option<[f32; 4]>>;

/// [`resolve`] plus, per item, how far a scrolling container's content extends past its
/// bottom edge; zero for every other item.
pub fn resolve_scrolling(items: &[Item]) -> Result<(Resolved, Vec<f32>)> {
    let mut resolved = vec![None; items.len()];
    let mut scrolls = vec![0.0; items.len()];
    if items.iter().all(|item| item.style.is_none()) {
        return Ok((resolved, scrolls));
    }
    let scrolls_content = |i: usize| items[i].style.is_some_and(|s| s.overflow == Spill::Scroll);
    let laid_out = |index: Option<usize>| index.is_some_and(|i| items[i].style.is_some());
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        if let Some(parent) = item.parent.filter(|p| laid_out(Some(*p))) {
            children.entry(parent).or_default().push(index);
        }
    }
    let mut tree: TaffyTree<Content> = TaffyTree::new();
    let mut ids: HashMap<usize, NodeId> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        if item.style.is_none() || laid_out(item.parent) {
            continue;
        }
        let root = build(&mut tree, &mut ids, items, &children, index, None)?;
        let [x, y, width, height] = item.bounds;
        // An auto-sized root fills the space its bounds give it rather than shrinking to content.
        let mut fill = tree.style(root)?.clone();
        let declared = item.style.map(|s| (s.width, s.height)).unwrap_or_default();
        if width > 0.0 && declared.0 == Length::Auto {
            fill.size.width = Dimension::length(width);
        }
        if height > 0.0 && declared.1 == Length::Auto {
            fill.size.height = Dimension::length(height);
        }
        tree.set_style(root, fill)?;
        let space = |v: f32| {
            if v > 0.0 {
                AvailableSpace::Definite(v)
            } else {
                AvailableSpace::MaxContent
            }
        };
        tree.compute_layout_with_measure(
            root,
            Size {
                width: space(width),
                height: space(height),
            },
            |input, _, context, style| {
                taffy::compute_leaf_layout(
                    input,
                    style,
                    |_, _| 0.0,
                    |known, available| {
                        let text = match context {
                            Some(Content::Text(text)) => text,
                            Some(Content::Image(size)) => return image_size(*size, known),
                            None => return Size::ZERO,
                        };
                        let room = match available.width {
                            AvailableSpace::Definite(v) => Some(v),
                            AvailableSpace::MinContent => Some(0.0),
                            AvailableSpace::MaxContent => None,
                        };
                        let width = known.width.or(room);
                        let [mut w, h] =
                            measure(text.text, text.font_size, text.font, text.overflow, width);
                        // An ellipsis line fits any width, so it never forces its
                        // ancestors wider than the space they were offered.
                        if text.overflow == Overflow::Ellipsis {
                            w = room.map_or(w, |room| w.min(room));
                        }
                        Size {
                            width: known.width.unwrap_or(w),
                            height: known.height.unwrap_or(h),
                        }
                    },
                )
            },
        )
        .context("Layout failed")?;
        let size = tree.layout(root).context("Layout result missing")?.size;
        let [x, y] = item
            .style
            .and_then(|s| s.anchor)
            .map_or([x, y], |anchor| anchor.place([size.width, size.height]));
        resolved[index] = Some([x, y, size.width, size.height]);
        if scrolls_content(index) {
            scrolls[index] = tree
                .layout(root)
                .context("Layout result missing")?
                .scroll_height();
        }
        let mut pending: Vec<usize> = children.get(&index).cloned().unwrap_or_default();
        while let Some(child) = pending.pop() {
            let layout = tree.layout(ids[&child]).context("Layout result missing")?;
            resolved[child] = Some([
                layout.location.x,
                layout.location.y,
                layout.size.width,
                layout.size.height,
            ]);
            if scrolls_content(child) {
                scrolls[child] = layout.scroll_height();
            }
            pending.extend(children.get(&child).into_iter().flatten());
        }
    }
    Ok((resolved, scrolls))
}

fn build<'a>(
    tree: &mut TaffyTree<Content<'a>>,
    ids: &mut HashMap<usize, NodeId>,
    items: &[Item<'a>],
    children: &HashMap<usize, Vec<usize>>,
    index: usize,
    parent: Option<Parent>,
) -> Result<NodeId> {
    let item = items[index];
    let style = item.style.map_or_else(
        || {
            // An unstyled child stays where its bounds put it inside the content box.
            let [top, _, _, left] = parent.map(|p| p.padding).unwrap_or_default();
            let [x, y, width, height] = item.bounds;
            taffy::Style {
                position: Position::Absolute,
                inset: Rect {
                    left: LengthPercentageAuto::length(left + x),
                    top: LengthPercentageAuto::length(top + y),
                    right: LengthPercentageAuto::auto(),
                    bottom: LengthPercentageAuto::auto(),
                },
                size: Size {
                    width: Dimension::length(width),
                    height: Dimension::length(height),
                },
                ..Default::default()
            }
        },
        |style| taffy_style(style, item, parent),
    );
    let id = if item.group && item.style.is_some() {
        let this = item.style.map(|s| Parent {
            padding: s.padding.0,
            scrolls: s.overflow == Spill::Scroll,
            stretches: s.align.is_none_or(|a| a == Align::Stretch),
        });
        let mut nodes = Vec::new();
        for child in children.get(&index).into_iter().flatten() {
            nodes.push(build(tree, ids, items, children, *child, this)?);
        }
        tree.new_with_children(style, &nodes)?
    } else if let Some(text) = item.text.filter(|_| item.style.is_some()) {
        tree.new_leaf_with_context(style, Content::Text(text))?
    } else if let Some(size) = item.image.filter(|_| item.style.is_some()) {
        tree.new_leaf_with_context(style, Content::Image(size))?
    } else {
        tree.new_leaf(style)?
    };
    ids.insert(index, id);
    Ok(id)
}

#[derive(Clone, Copy)]
struct Parent {
    padding: [f32; 4],
    scrolls: bool,
    stretches: bool,
}

fn taffy_style(style: &Style, item: Item, parent: Option<Parent>) -> taffy::Style {
    let in_scroll = parent.is_some_and(|p| p.scrolls);
    let px = LengthPercentage::length;
    let [top, right, bottom, left] = style.padding.0;
    let inset =
        |v: Option<f32>| v.map_or(LengthPercentageAuto::auto(), LengthPercentageAuto::length);
    // Ellipsized text may shrink below its content; clipped text keeps its width so short
    // labels beside it are never cut.
    let shrinkable_text = item
        .text
        .is_some_and(|text| text.overflow == Overflow::Ellipsis);
    let min_width = style
        .min_width
        .map(Length::limit)
        .unwrap_or(if shrinkable_text {
            LengthPercentageAuto::length(0.0)
        } else {
            LengthPercentageAuto::auto()
        });
    taffy::Style {
        display: Display::Flex,
        flex_direction: match style.direction {
            Direction::Row => FlexDirection::Row,
            Direction::Column => FlexDirection::Column,
        },
        flex_wrap: if style.wrap {
            FlexWrap::Wrap
        } else {
            FlexWrap::NoWrap
        },
        gap: Size {
            width: px(style.gap),
            height: px(style.gap),
        },
        padding: Rect {
            left: px(left),
            right: px(right),
            top: px(top),
            bottom: px(bottom),
        },
        align_items: style.align.map_or(AlignItems::STRETCH, Align::items),
        // Stretching an image across a row or column would distort it; a parent's explicit
        // start, center or end still applies.
        align_self: style.align_self.map(Align::items).or(item
            .image
            .filter(|_| parent.is_some_and(|p| p.stretches))
            .map(|_| AlignItems::START)),
        justify_content: match style.justify {
            Justify::Start => AlignContent::START,
            Justify::Center => AlignContent::CENTER,
            Justify::End => AlignContent::END,
            Justify::Between => AlignContent::SPACE_BETWEEN,
            Justify::Around => AlignContent::SPACE_AROUND,
        },
        flex_grow: style.grow,
        // A scrolled child keeps its intrinsic height instead of squeezing into the viewport.
        flex_shrink: if in_scroll {
            0.0
        } else {
            style.shrink.unwrap_or(1.0)
        },
        flex_basis: style.basis.dimension(),
        size: Size {
            width: style.width.dimension(),
            height: style.height.dimension(),
        },
        min_size: Size {
            width: min_width,
            height: style
                .min_height
                .map_or(LengthPercentageAuto::auto(), Length::limit),
        },
        max_size: Size {
            width: style
                .max_width
                .map_or(LengthPercentageAuto::auto(), Length::limit),
            height: style
                .max_height
                .map_or(LengthPercentageAuto::auto(), Length::limit),
        },
        // Lets min_/max_ clamps on one axis carry the other along instead of distorting.
        aspect_ratio: item
            .image
            .filter(|[w, h]| *w > 0.0 && *h > 0.0)
            .map(|[w, h]| w / h),
        position: match style.position {
            Placement::Flow => Position::Relative,
            Placement::Absolute => Position::Absolute,
        },
        inset: Rect {
            left: inset(style.left),
            top: inset(style.top),
            right: inset(style.right),
            bottom: inset(style.bottom),
        },
        overflow: Point {
            x: taffy::Overflow::Visible,
            y: match style.overflow {
                Spill::Visible => taffy::Overflow::Visible,
                Spill::Scroll => taffy::Overflow::Scroll,
            },
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style(json: serde_json::Value) -> Style {
        serde_json::from_value(json).expect("valid style")
    }
    fn item(parent: Option<usize>, style: Option<&Style>) -> Item<'_> {
        Item {
            parent,
            group: false,
            bounds: [0.0; 4],
            style,
            text: None,
            image: None,
        }
    }

    #[test]
    fn column_stacks_children_with_gap_and_padding() -> Result<()> {
        let root = style(serde_json::json!({"gap": 8, "padding": 10}));
        let child = style(serde_json::json!({"height": 20}));
        let items = [
            Item {
                group: true,
                bounds: [5.0, 7.0, 200.0, 0.0],
                ..item(None, Some(&root))
            },
            item(Some(0), Some(&child)),
            item(Some(0), Some(&child)),
        ];
        let out = resolve(&items)?;
        assert_eq!(out[0], Some([5.0, 7.0, 200.0, 68.0]));
        assert_eq!(out[1], Some([10.0, 10.0, 180.0, 20.0]));
        assert_eq!(out[2], Some([10.0, 38.0, 180.0, 20.0]));
        Ok(())
    }

    #[test]
    fn row_grows_and_centres() -> Result<()> {
        let root = style(serde_json::json!({"direction": "row", "align": "center"}));
        let fixed = style(serde_json::json!({"width": 40, "height": 10}));
        let grow = style(serde_json::json!({"grow": 1, "height": 30}));
        let items = [
            Item {
                group: true,
                bounds: [0.0, 0.0, 100.0, 0.0],
                ..item(None, Some(&root))
            },
            item(Some(0), Some(&fixed)),
            item(Some(0), Some(&grow)),
        ];
        let out = resolve(&items)?;
        assert_eq!(out[1], Some([0.0, 10.0, 40.0, 10.0]));
        assert_eq!(out[2], Some([40.0, 0.0, 60.0, 30.0]));
        Ok(())
    }

    #[test]
    fn content_sized_root_follows_measured_text() -> Result<()> {
        let root = style(serde_json::json!({}));
        let leaf = style(serde_json::json!({}));
        let short = Text {
            text: "Hi",
            font_size: 16.0,
            font: Font::default(),
            overflow: Overflow::Clip,
        };
        let long = Text {
            text: "Hello there, world",
            ..short
        };
        let size = |text| -> Result<[f32; 4]> {
            let items = [
                Item {
                    group: true,
                    ..item(None, Some(&root))
                },
                Item {
                    text: Some(text),
                    ..item(Some(0), Some(&leaf))
                },
            ];
            resolve(&items)?[0].context("root resolved")
        };
        let (a, b) = (size(short)?, size(long)?);
        assert!(a[2] > 0.0 && b[2] > a[2], "width follows text: {a:?} {b:?}");
        assert_eq!(a[3], (16.0_f32 * 1.35).ceil());
        Ok(())
    }

    #[test]
    fn wrapped_text_grows_taller_in_a_narrow_column() -> Result<()> {
        let root = style(serde_json::json!({}));
        let leaf = style(serde_json::json!({}));
        let text = Text {
            text: "several words that cannot fit on one narrow line",
            font_size: 16.0,
            font: Font::default(),
            overflow: Overflow::Wrap,
        };
        let items = [
            Item {
                group: true,
                bounds: [0.0, 0.0, 80.0, 0.0],
                ..item(None, Some(&root))
            },
            Item {
                text: Some(text),
                ..item(Some(0), Some(&leaf))
            },
        ];
        let out = resolve(&items)?;
        let height = out[1].context("text resolved")?[3];
        assert!(height >= 3.0 * (16.0_f32 * 1.35).ceil(), "height {height}");
        Ok(())
    }

    #[test]
    fn ellipsized_text_shrinks_to_its_column() -> Result<()> {
        let root = style(serde_json::json!({"direction": "row"}));
        let leaf = style(serde_json::json!({}));
        let items = [
            Item {
                group: true,
                bounds: [0.0, 0.0, 60.0, 0.0],
                ..item(None, Some(&root))
            },
            Item {
                text: Some(Text {
                    text: "a-very-long-hostname-that-overflows",
                    font_size: 16.0,
                    font: Font::default(),
                    overflow: Overflow::Ellipsis,
                }),
                ..item(Some(0), Some(&leaf))
            },
        ];
        assert_eq!(resolve(&items)?[1].map(|b| b[2]), Some(60.0));
        Ok(())
    }

    #[test]
    fn unstyled_child_keeps_bounds_inside_the_content_box() -> Result<()> {
        let root = style(serde_json::json!({"padding": [4, 0, 0, 6], "height": 50}));
        let items = [
            Item {
                group: true,
                bounds: [0.0, 0.0, 100.0, 0.0],
                ..item(None, Some(&root))
            },
            Item {
                bounds: [3.0, 2.0, 10.0, 12.0],
                ..item(Some(0), None)
            },
        ];
        let out = resolve(&items)?;
        assert_eq!(out[1], Some([9.0, 6.0, 10.0, 12.0]));
        Ok(())
    }

    #[test]
    fn anchored_root_lands_by_its_size_and_stays_inside() -> Result<()> {
        let root = style(serde_json::json!({"width": 100, "height": 20,
            "anchor": {"point": [500, 10], "align": [1, 0.5], "within": [8, 8, 484, 300]}}));
        let items = [Item {
            group: true,
            ..item(None, Some(&root))
        }];
        assert_eq!(resolve(&items)?[0], Some([392.0, 8.0, 100.0, 20.0]));
        Ok(())
    }

    #[test]
    fn scenes_without_layout_resolve_nothing() -> Result<()> {
        assert_eq!(resolve(&[item(None, None)])?, vec![None]);
        Ok(())
    }

    #[test]
    fn styles_reject_bad_values() {
        for bad in [
            serde_json::json!({"gap": -1}),
            serde_json::json!({"width": "wide"}),
            serde_json::json!({"grow": 1e9}),
            serde_json::json!({"padding": [1, 2]}),
            serde_json::json!({"colour": 1}),
        ] {
            let parsed: Result<Style, _> = serde_json::from_value(bad.clone());
            assert!(
                parsed.map_or(true, |style| style.validate().is_err()),
                "accepted {bad}"
            );
        }
        assert!(
            style(serde_json::json!({"width": "50%", "max_width": 300}))
                .validate()
                .is_ok()
        );
    }

    /// Timing evidence for ADR-014: `cargo test --release --lib layout::tests::timing -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn timing() -> Result<()> {
        let root = style(serde_json::json!({"gap": 4, "padding": 12}));
        let row = style(serde_json::json!({"direction": "row", "gap": 8, "align": "center"}));
        let grow = style(serde_json::json!({"grow": 1}));
        let fixed = style(serde_json::json!({"width": 24, "height": 24}));
        let mut names: Vec<String> = (0..125)
            .map(|i| format!("peer number {i} on the tailnet"))
            .collect();
        fn scene<'a>(
            styles: [&'a Style; 4],
            names: &'a [String],
            wrapped: Option<&'a str>,
        ) -> Vec<Item<'a>> {
            let [root, row, grow, fixed] = styles;
            let mut items = vec![Item {
                group: true,
                bounds: [0.0, 0.0, 720.0, 0.0],
                ..item(None, Some(root))
            }];
            for (index, name) in names.iter().enumerate() {
                let parent = items.len();
                items.push(Item {
                    group: true,
                    ..item(Some(0), Some(row))
                });
                items.push(item(Some(parent), Some(fixed)));
                for overflow in [Overflow::Ellipsis, Overflow::Clip] {
                    let (name, overflow) = match wrapped {
                        Some(text) if index == 0 && overflow == Overflow::Clip => {
                            (text, Overflow::Wrap)
                        }
                        _ => (name.as_str(), overflow),
                    };
                    items.push(Item {
                        text: Some(Text {
                            text: name,
                            font_size: 16.0,
                            font: Font::default(),
                            overflow,
                        }),
                        ..item(Some(parent), Some(grow))
                    });
                }
            }
            items
        }
        let styles = [&root, &row, &grow, &fixed];
        let p99 = |mut samples: Vec<f64>| {
            samples.sort_by(f64::total_cmp);
            samples[samples.len() * 99 / 100]
        };
        let cold = std::time::Instant::now();
        resolve(&scene(styles, &names, None))?;
        let cold = cold.elapsed().as_secs_f64() * 1000.0;
        let mut full = Vec::new();
        let mut one_leaf = Vec::new();
        for i in 0..200 {
            let items = scene(styles, &names, None);
            let start = std::time::Instant::now();
            resolve(&items)?;
            full.push(start.elapsed().as_secs_f64() * 1000.0);
            names[0] = format!("changed {i}");
            let items = scene(styles, &names, None);
            let start = std::time::Instant::now();
            resolve(&items)?;
            one_leaf.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let mut grows = Vec::new();
        for i in 0..200 {
            let short = format!("short {i}");
            resolve(&scene(styles, &names, Some(&short)))?;
            let long = format!("{i} a longer name that wraps onto a second line");
            let items = scene(styles, &names, Some(&long));
            let start = std::time::Instant::now();
            resolve(&items)?;
            grows.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        println!(
            "nodes {} cold {cold:.3} ms; warm full p99 {:.3} ms; one changed leaf p99 {:.3} ms; \
             one leaf growing from one line to two p99 {:.3} ms",
            scene(styles, &names, None).len(),
            p99(full),
            p99(one_leaf),
            p99(grows)
        );
        Ok(())
    }

    #[test]
    fn scroll_container_keeps_intrinsic_content_height_and_reports_the_overflow() -> Result<()> {
        let root = style(serde_json::json!({"padding": 10, "gap": 4, "height": 100}));
        let scroll = style(serde_json::json!({"overflow": "scroll", "gap": 4, "padding": 6}));
        let row = style(serde_json::json!({"height": 30}));
        let mut items = vec![
            Item {
                group: true,
                bounds: [0.0, 0.0, 200.0, 0.0],
                ..item(None, Some(&root))
            },
            Item {
                group: true,
                ..item(Some(0), Some(&scroll))
            },
        ];
        let styles = [&row; 5];
        items.extend(styles.iter().map(|s| item(Some(1), Some(s))));
        let (bounds, scrolls) = resolve_scrolling(&items)?;
        let viewport = bounds[1].context("scroll container resolved")?;
        assert_eq!(
            viewport[3], 80.0,
            "viewport takes what the root's padding leaves"
        );
        assert_eq!(bounds[6].map(|b| b[3]), Some(30.0), "rows are not squeezed");
        // 6 + 5 * 30 + 4 * 4 + 6 content against the 80 px viewport.
        assert_eq!(scrolls[1], 178.0 - 80.0);
        assert!(scrolls.iter().enumerate().all(|(i, s)| i == 1 || *s == 0.0));
        Ok(())
    }

    #[test]
    fn images_keep_aspect_and_follow_an_explicit_parent_align() -> Result<()> {
        let stretch = style(serde_json::json!({}));
        let center = style(serde_json::json!({"align": "center"}));
        let thumb = style(serde_json::json!({"height": 10}));
        for (parent, x) in [(&stretch, 0.0), (&center, 40.0)] {
            let items = [
                Item {
                    group: true,
                    bounds: [0.0, 0.0, 100.0, 0.0],
                    ..item(None, Some(parent))
                },
                Item {
                    image: Some([4.0, 2.0]),
                    ..item(Some(0), Some(&thumb))
                },
            ];
            assert_eq!(resolve(&items)?[1], Some([x, 0.0, 20.0, 10.0]));
        }
        Ok(())
    }

    #[test]
    fn image_clamps_scale_both_axes() -> Result<()> {
        let root = style(serde_json::json!({"direction": "row"}));
        let cases = [
            (serde_json::json!({"max_width": 20}), [20.0, 10.0]),
            (serde_json::json!({"max_height": 5}), [10.0, 5.0]),
            (serde_json::json!({"min_width": 80}), [80.0, 40.0]),
            (serde_json::json!({"min_height": 60}), [120.0, 60.0]),
            (
                serde_json::json!({"width": 100, "max_width": 20}),
                [20.0, 10.0],
            ),
            (
                serde_json::json!({"height": 50, "max_width": 20}),
                [20.0, 10.0],
            ),
        ];
        for (limits, [w, h]) in cases {
            let thumb = style(limits.clone());
            let items = [
                Item {
                    group: true,
                    bounds: [0.0, 0.0, 400.0, 0.0],
                    ..item(None, Some(&root))
                },
                Item {
                    image: Some([40.0, 20.0]),
                    ..item(Some(0), Some(&thumb))
                },
            ];
            assert_eq!(resolve(&items)?[1], Some([0.0, 0.0, w, h]), "{limits}");
        }
        Ok(())
    }

    #[test]
    fn scroll_container_shorter_than_its_viewport_does_not_scroll() -> Result<()> {
        let scroll = style(serde_json::json!({"overflow": "scroll", "height": 200}));
        let row = style(serde_json::json!({"height": 30}));
        let items = [
            Item {
                group: true,
                bounds: [0.0, 0.0, 100.0, 0.0],
                ..item(None, Some(&scroll))
            },
            item(Some(0), Some(&row)),
        ];
        assert_eq!(resolve_scrolling(&items)?.1[0], 0.0);
        Ok(())
    }

    #[test]
    fn scrolling_rows_are_rejected() {
        let bad = style(serde_json::json!({"overflow": "scroll", "direction": "row"}));
        assert!(bad.validate().is_err());
    }
}
