//! The label an input node shows once the pointer rests on it or Tab reaches it.

use std::sync::Arc;

use anyhow::{Result, ensure};
use serde::Deserialize;

use crate::{
    graph::{Line, srgb_bytes},
    scene::{Bounds, Node},
    shape_render::Shape,
    text::{Font, Label, Overflow, measure, optical_weight},
};

/// How long the pointer rests before the label shows, in seconds.
const DELAY: f32 = 0.5;
const FADE: f32 = 0.12;
/// How long after a label went the next one shows without the delay.
pub const WARM: f32 = 0.3;
const MAX_WIDTH: f32 = 320.0;
const PADDING: [f32; 2] = [10.0, 5.0];
/// Between the node and its label, and between the label and the surface's edge.
const GAP: f32 = 6.0;
const MARGIN: f32 = 4.0;
/// What a shown label adds to the rendered scene.
pub const SCENE_NODES: usize = 2;

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tooltip {
    text: String,
    #[serde(default = "ink")]
    color: [f32; 4],
    #[serde(default = "paper")]
    background: [f32; 4],
    #[serde(default)]
    border: Option<Line>,
    #[serde(default = "radius")]
    radius: f32,
    #[serde(default = "font_size")]
    font_size: f32,
    #[serde(default)]
    font_family: Option<String>,
}

fn ink() -> [f32; 4] {
    [1.0; 4]
}
fn paper() -> [f32; 4] {
    [0.01, 0.01, 0.01, 1.0]
}
fn radius() -> f32 {
    6.0
}
fn font_size() -> f32 {
    13.0
}

impl Tooltip {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.text.trim().is_empty() && self.text.len() <= 512,
            "tooltip text must be 1..512 bytes"
        );
        ensure!(
            [self.color, self.background]
                .iter()
                .flatten()
                .all(|v| (0.0..=1.0).contains(v)),
            "tooltip colours must be within 0..1"
        );
        ensure!(
            (0.0..=64.0).contains(&self.radius) && (1.0..=64.0).contains(&self.font_size),
            "invalid tooltip radius or font size"
        );
        self.border.as_ref().map_or(Ok(()), Line::validate)
    }

    fn font(&self) -> Font<'_> {
        let default = Font::default();
        Font {
            family: self.font_family.as_deref().unwrap_or(default.family),
            weight: optical_weight(self.color, default.weight),
            ..default
        }
    }

    /// The label for a node at `anchor`, both in logical pixels, drawn at `scale`.
    pub fn paint(
        &self,
        anchor: [f32; 4],
        room: Option<[f32; 2]>,
        scale: f32,
        opacity: f32,
    ) -> [Node; SCENE_NODES] {
        let font = self.font();
        let [width, height] = measure(
            &self.text,
            self.font_size,
            font,
            Overflow::Wrap,
            Some(MAX_WIDTH),
        );
        // Glyphs shaped at another scale may come out a little wider than measured.
        let text = [width.ceil() + 1.0, height.ceil()];
        let size = [text[0] + 2.0 * PADDING[0], text[1] + 2.0 * PADDING[1]];
        let [x, y] = place(anchor, size, room).map(|v| (v * scale).round());
        let faded = |[r, g, b, a]: [f32; 4]| [r, g, b, a * opacity];
        let mut label = Label::new(
            &self.text,
            [
                x + PADDING[0] * scale,
                y + PADDING[1] * scale,
                text[0] * scale,
                text[1] * scale,
            ],
            self.font_size * scale,
            srgb_bytes(faded(self.color)),
        )
        .with_family(font.family);
        label.weight = font.weight;
        label.overflow = Overflow::Wrap;
        [
            Node::Shapes(Arc::from([Shape::Rect {
                bounds: Bounds::new(x, y, size[0] * scale, size[1] * scale),
                radius: self.radius * scale,
                fill: faded(self.background),
                border: self.border.map(|line| Line {
                    width: line.width * scale,
                    color: faded(line.color),
                }),
                gradient: None,
            }])),
            Node::Text(label),
        ]
    }
}

/// Centred under `anchor`, or above it when there is no room below, and inside `room`.
fn place([left, top, width, height]: [f32; 4], size: [f32; 2], room: Option<[f32; 2]>) -> [f32; 2] {
    let x = left + (width - size[0]) / 2.0;
    let below = top + height + GAP;
    let Some(room) = room else {
        return [x, below];
    };
    let y = if below + size[1] + MARGIN <= room[1] {
        below
    } else {
        (top - GAP - size[1]).max(MARGIN)
    };
    [x.min(room[0] - size[0] - MARGIN).max(MARGIN), y]
}

/// The node whose label is due or showing.
pub struct Shown {
    pub key: String,
    /// Seconds since it appeared, negative while it waits.
    age: f32,
}

impl Shown {
    pub fn new(key: String, warm: bool) -> Self {
        let age = if warm { 0.0 } else { -DELAY };
        Self { key, age }
    }
    pub fn settled(key: String) -> Self {
        Self { key, age: FADE }
    }
    pub fn waiting(&self) -> Option<f32> {
        (self.age < 0.0).then_some(-self.age)
    }
    pub fn fading(&self) -> bool {
        (0.0..FADE).contains(&self.age)
    }
    pub fn opacity(&self) -> f32 {
        (self.age / FADE).clamp(0.0, 1.0)
    }
    /// Whether the label looks different `step` seconds on.
    pub fn advance(&mut self, step: f32) -> bool {
        let settled = self.age >= FADE;
        self.age += step;
        !settled && self.age >= 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_stay_on_the_surface() {
        let room = Some([400.0, 300.0]);
        let size = [100.0, 24.0];
        for (anchor, at) in [
            ([100.0, 100.0, 30.0, 30.0], [65.0, 136.0]),
            ([0.0, 100.0, 30.0, 30.0], [4.0, 136.0]),
            ([370.0, 270.0, 30.0, 30.0], [296.0, 240.0]),
        ] {
            assert_eq!(place(anchor, size, room), at);
        }
    }
}
