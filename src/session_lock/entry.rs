//! The moving parts of the password field: a shape for each character and the spinner shown
//! while PAM checks. It is told how many characters were typed, never which.

use super::{
    rounded,
    stage::{EFFECTS, FAST_SPATIAL, SPATIAL, ease},
};
use serde_json::{Value, json};
use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_4, PI, TAU},
    time::{Duration, Instant},
};

/// A character's slot and its circle once settled.
pub(super) const DOT: f32 = 14.0;
const GAP: f32 = 4.0;
/// When a new shape starts turning into the circle, and how long that takes.
const MORPH_AT: f32 = 530.0;
const MORPH_MS: f32 = 350.0;
const SETTLED_MS: f32 = MORPH_AT + MORPH_MS;
const APPEAR_MS: f32 = 200.0;
const GROW_MS: f32 = 350.0;
const LEAVE_MS: f32 = 200.0;
const SHRINK_MS: f32 = 500.0;
/// Removed characters still drawn; clearing a long entry must stay within the path budget.
const GHOSTS: usize = 24;
/// Outline points of a shape; a path takes at most 64 commands.
const SAMPLES: usize = 48;
const SPINNER_SIDE: f32 = 24.0;
const STEP_MS: f32 = 650.0;
const TURN_MS: f32 = 4666.0;
const STEP_TURN: f32 = PI / 3.0;
const BUMP: f32 = 0.14;
const STIFFNESS: f32 = 180.0;
const DAMPING: f32 = 0.6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shape {
    Circle,
    Slanted,
    Arch,
    Fan,
    Arrow,
    SemiCircle,
    Triangle,
    Diamond,
    ClamShell,
    Pentagon,
    Gem,
    Sunny,
    VerySunny,
    Cookie4,
    Cookie9,
    Ghostish,
    SoftBurst,
    Pill,
    Oval,
}

const TYPED: [Shape; 15] = [
    Shape::Slanted,
    Shape::Arch,
    Shape::Fan,
    Shape::Arrow,
    Shape::SemiCircle,
    Shape::Triangle,
    Shape::Diamond,
    Shape::ClamShell,
    Shape::Pentagon,
    Shape::Gem,
    Shape::Sunny,
    Shape::VerySunny,
    Shape::Cookie4,
    Shape::Ghostish,
    Shape::SoftBurst,
];

const LOADING: [Shape; 7] = [
    Shape::SoftBurst,
    Shape::Cookie9,
    Shape::Pentagon,
    Shape::Pill,
    Shape::Sunny,
    Shape::Cookie4,
    Shape::Oval,
];

/// The distance from the middle to the edge of a polygon around it, along `angle`.
fn polygon(points: &[[f32; 2]], angle: f32) -> f32 {
    let (sin, cos) = angle.sin_cos();
    let cross = |a: [f32; 2], b: [f32; 2]| a[0] * b[1] - a[1] * b[0];
    points
        .iter()
        .zip(points.iter().cycle().skip(1))
        .filter_map(|(a, b)| {
            let edge = [b[0] - a[0], b[1] - a[1]];
            let denominator = cross([cos, sin], edge);
            if denominator.abs() < 1e-6 {
                return None;
            }
            let along = cross(*a, [cos, sin]) / denominator;
            let distance = cross(*a, edge) / denominator;
            ((-1e-4..=1.0001).contains(&along) && distance > 0.0).then_some(distance)
        })
        .fold(0.0, f32::max)
}

/// The radius of `shape` along `angle`, clockwise from the right, in half sides.
fn radius(shape: Shape, angle: f32) -> f32 {
    let lobes = |count: f32, depth: f32, turn: f32| {
        1.0 - depth * (1.0 - (count * (angle - turn)).cos()) / 2.0
    };
    // Tilted by an eighth turn.
    let ellipse = |minor: f32| {
        let (sin, cos) = (angle + FRAC_PI_4).sin_cos();
        minor / (minor * cos).hypot(sin)
    };
    match shape {
        Shape::Circle => 1.0,
        Shape::Slanted => polygon(
            &[[-0.45, -0.7], [0.85, -0.7], [0.45, 0.7], [-0.85, 0.7]],
            angle,
        ),
        Shape::Arch => polygon(
            &[
                [-0.75, 0.75],
                [-0.75, -0.2],
                [-0.53, -0.65],
                [0.0, -0.9],
                [0.53, -0.65],
                [0.75, -0.2],
                [0.75, 0.75],
            ],
            angle,
        ),
        Shape::Fan => polygon(
            &[
                [-0.75, 0.75],
                [-0.75, -0.75],
                [-0.2, -0.68],
                [0.3, -0.4],
                [0.65, 0.1],
                [0.75, 0.75],
            ],
            angle,
        ),
        Shape::Arrow => polygon(
            &[[0.0, -0.95], [0.95, 0.8], [0.0, 0.35], [-0.95, 0.8]],
            angle,
        ),
        Shape::SemiCircle => polygon(
            &[
                [-0.95, 0.4],
                [-0.82, -0.1],
                [-0.48, -0.45],
                [0.0, -0.58],
                [0.48, -0.45],
                [0.82, -0.1],
                [0.95, 0.4],
            ],
            angle,
        ),
        Shape::Triangle => polygon(&[[0.0, -1.0], [0.87, 0.7], [-0.87, 0.7]], angle),
        Shape::Diamond => polygon(&[[0.0, -1.0], [0.75, 0.0], [0.0, 1.0], [-0.75, 0.0]], angle),
        Shape::ClamShell => polygon(
            &[
                [-0.6, 0.7],
                [-0.95, 0.0],
                [-0.6, -0.7],
                [0.6, -0.7],
                [0.95, 0.0],
                [0.6, 0.7],
            ],
            angle,
        ),
        Shape::Pentagon => {
            let side = TAU / 5.0;
            (side / 2.0).cos() / ((angle + FRAC_PI_2).rem_euclid(side) - side / 2.0).cos()
        }
        Shape::Gem => polygon(
            &[
                [0.0, -1.0],
                [0.85, -0.45],
                [0.7, 0.65],
                [0.0, 1.0],
                [-0.7, 0.65],
                [-0.85, -0.45],
            ],
            angle,
        ),
        Shape::Ghostish => polygon(
            &[
                [-0.75, 0.9],
                [-0.75, -0.2],
                [-0.5, -0.75],
                [0.0, -0.95],
                [0.5, -0.75],
                [0.75, -0.2],
                [0.75, 0.9],
                [0.38, 0.65],
                [0.0, 0.9],
                [-0.38, 0.65],
            ],
            angle,
        ),
        Shape::Sunny => lobes(8.0, 0.2, 0.0),
        Shape::VerySunny => lobes(8.0, 0.35, 0.0),
        Shape::Cookie4 => lobes(4.0, 0.25, FRAC_PI_4),
        Shape::Cookie9 => lobes(9.0, 0.15, -FRAC_PI_2),
        Shape::SoftBurst => lobes(10.0, 0.25, 0.0),
        Shape::Pill => ellipse(0.6),
        Shape::Oval => ellipse(0.75),
    }
}

/// Path commands for `from` turned `mix` of the way into `to`, around `[half, half]`.
fn outline(from: Shape, to: Shape, mix: f32, half: f32, turn: f32) -> Vec<Value> {
    let step = TAU / SAMPLES as f32;
    let edge = |angle: f32| {
        let a = radius(from, angle);
        a + (radius(to, angle) - a) * mix
    };
    let mut commands: Vec<Value> = (0..SAMPLES)
        .map(|index| {
            let angle = step * index as f32;
            // Averaging with the neighbours rounds the corners.
            let r = (edge(angle - step) + 2.0 * edge(angle) + edge(angle + step)) / 4.0 * half;
            let (sin, cos) = (angle + turn).sin_cos();
            let tag = if index == 0 { "M" } else { "L" };
            json!([tag, half + cos * r, half + sin * r])
        })
        .collect();
    commands.push(json!(["Z"]));
    commands
}

fn shape_node(
    key: String,
    [x, y]: [f32; 2],
    half: f32,
    color: [f32; 4],
    commands: Vec<Value>,
) -> Value {
    json!({"key":key,"kind":"path","order":21,"bounds":[x - half, y - half, half * 2.0, half * 2.0],
        "color":color,"transition_ms":0,"path":{"commands":commands,"fill":true}})
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pose {
    width: f32,
    side: f32,
    opacity: f32,
    morph: f32,
}

/// A typed character `age` milliseconds after it appeared.
fn appearing(age: f32) -> Pose {
    let wide = if age < MORPH_AT {
        ease(EFFECTS, age / APPEAR_MS)
    } else {
        1.0 - ease(EFFECTS, (age - MORPH_AT) / APPEAR_MS)
    };
    let scale = if age < MORPH_AT {
        ease(FAST_SPATIAL, age / GROW_MS)
    } else {
        1.0 - ease(FAST_SPATIAL, (age - MORPH_AT) / MORPH_MS) / 3.0
    };
    Pose {
        width: DOT * (1.0 + 0.3 * wide),
        side: DOT * 1.5 * scale.max(0.0),
        opacity: ease(EFFECTS, age / APPEAR_MS).clamp(0.0, 1.0),
        morph: ease(SPATIAL, (age - MORPH_AT) / MORPH_MS),
    }
}

/// A character removed `gone` milliseconds ago at the age of `age`.
fn leaving(age: f32, gone: f32) -> Pose {
    let at = appearing(age);
    Pose {
        side: at.side * (1.0 - 0.5 * ease(SPATIAL, gone / SHRINK_MS)).max(0.0),
        opacity: at.opacity * (1.0 - ease(EFFECTS, gone / LEAVE_MS)).clamp(0.0, 1.0),
        ..at
    }
}

#[derive(Debug, PartialEq)]
struct Spin {
    from: Shape,
    to: Shape,
    mix: f32,
    turn: f32,
    scale: f32,
}

/// The spinner `elapsed` into a check: each step springs into the next shape while the whole
/// keeps turning.
fn spin(elapsed: Duration) -> Spin {
    let ms = elapsed.as_secs_f32() * 1000.0;
    let step = (ms / STEP_MS).floor();
    let t = (ms - step * STEP_MS).max(0.0) / 1000.0;
    let natural = STIFFNESS.sqrt();
    let decay = DAMPING * natural;
    let damped = natural * (1.0 - DAMPING * DAMPING).sqrt();
    let settle = (0.075 * (1.0 - DAMPING * DAMPING).sqrt()).ln() / -decay;
    let fastest = natural * (-DAMPING * DAMPING.acos() / (1.0 - DAMPING * DAMPING).sqrt()).exp();
    let (position, velocity) = if t >= settle {
        (1.0, 0.0)
    } else {
        let fade = (-decay * t).exp();
        let (sin, cos) = (damped * t).sin_cos();
        (
            1.0 - fade * (cos + decay / damped * sin),
            fade * natural * natural / damped * sin,
        )
    };
    let at = step as usize % LOADING.len();
    Spin {
        from: LOADING[at],
        to: LOADING[(at + 1) % LOADING.len()],
        mix: position.min(1.0),
        turn: (TAU * ms / TURN_MS + STEP_TURN * (step + position)) % TAU,
        scale: 1.0 + velocity * BUMP / fastest,
    }
}

struct Ghost {
    index: usize,
    born: Instant,
    died: Instant,
}

/// When each character appeared and left.
pub(super) struct Motion {
    born: Vec<Instant>,
    ghosts: Vec<Ghost>,
    checking: Option<Instant>,
    moving: bool,
    shapes: [Shape; 15],
}

fn since(then: Instant, now: Instant) -> f32 {
    now.saturating_duration_since(then).as_secs_f32() * 1000.0
}

impl Motion {
    /// `seed` orders the shapes, which go by position alone.
    pub(super) fn new(seed: &str) -> Self {
        let mut state = seed.bytes().fold(0x9e37_79b9_u32, |state, byte| {
            (state ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
        let mut shapes = TYPED;
        for index in (1..shapes.len()).rev() {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            shapes.swap(index, state as usize % (index + 1));
        }
        Self {
            born: Vec::new(),
            ghosts: Vec::new(),
            checking: None,
            moving: false,
            shapes,
        }
    }

    /// Takes the current length of the entry, reporting whether the nodes changed. Without
    /// `motion` only a new length or check does that.
    pub(super) fn advance(
        &mut self,
        count: usize,
        checking: bool,
        motion: bool,
        now: Instant,
    ) -> bool {
        let mut changed = count != self.born.len() || checking != self.checking.is_some();
        if count < self.born.len() {
            for (offset, born) in self.born.drain(count..).enumerate() {
                self.ghosts.push(Ghost {
                    index: count + offset,
                    born,
                    died: now,
                });
            }
        } else {
            self.born.resize(count, now);
        }
        let before = self.ghosts.len();
        self.ghosts
            .retain(|g| motion && g.index >= count && since(g.died, now) < LEAVE_MS);
        self.ghosts.sort_by_key(|g| g.index);
        let extra = self.ghosts.len().saturating_sub(GHOSTS);
        self.ghosts.drain(..extra);
        changed |= self.ghosts.len() != before;
        match (checking, self.checking) {
            (true, None) => self.checking = Some(now),
            (false, Some(_)) => self.checking = None,
            _ => {}
        }
        let moving = motion
            && (self.checking.is_some()
                || !self.ghosts.is_empty()
                || self
                    .born
                    .last()
                    .is_some_and(|b| since(*b, now) < SETTLED_MS));
        // One more frame after the last moving one draws the rest pose.
        let was = std::mem::replace(&mut self.moving, moving);
        changed || moving || was
    }

    /// The nodes inside `field`.
    pub(super) fn nodes(
        &self,
        field: [f32; 4],
        ink: [f32; 4],
        accent: [f32; 4],
        motion: bool,
        now: Instant,
    ) -> Vec<Value> {
        let [fx, fy, fw, fh] = field;
        let mut nodes = Vec::new();
        if let Some(began) = self.checking {
            let elapsed = if motion {
                now.saturating_duration_since(began)
            } else {
                Duration::ZERO
            };
            let spin = spin(elapsed);
            let half = SPINNER_SIDE / 2.0 * spin.scale;
            nodes.push(shape_node(
                "spinner".into(),
                [fx + 24.0, fy + fh / 2.0],
                half,
                accent,
                outline(spin.from, spin.to, spin.mix, half, spin.turn),
            ));
        }
        // What does not fit stays out; the newest characters are the ones shown.
        let fits = ((fw - 96.0 + GAP) / (DOT + GAP)).max(1.0) as usize;
        let count = self.born.len();
        let ghosts = if motion { &self.ghosts[..] } else { &[] };
        let mut slots: Vec<(String, usize, Pose, f32)> = self
            .born
            .iter()
            .enumerate()
            .skip(count.saturating_sub(fits))
            .map(|(index, born)| {
                let age = if motion {
                    since(*born, now)
                } else {
                    SETTLED_MS
                };
                (format!("dot-{index}"), index, appearing(age), 1.0)
            })
            .collect();
        let room = fits.saturating_sub(slots.len());
        let newest = ghosts.len().saturating_sub(room);
        slots.extend(ghosts.iter().skip(newest).enumerate().map(|(n, ghost)| {
            let gone = since(ghost.died, now);
            let age = since(ghost.born, ghost.died);
            // An emptied field lets its characters fade where they were.
            let keep = if count == 0 {
                1.0
            } else {
                (1.0 - ease(EFFECTS, gone / LEAVE_MS)).clamp(0.0, 1.0)
            };
            let mut pose = leaving(age, gone);
            pose.width *= keep;
            (format!("ghost-{n}"), ghost.index, pose, keep)
        }));
        let total: f32 = slots
            .iter()
            .map(|(_, _, pose, keep)| pose.width + GAP * keep)
            .sum();
        let mut x = fx + (fw - (total - GAP)) / 2.0;
        let y = fy + fh / 2.0;
        for (key, index, pose, keep) in slots {
            let middle = x + pose.width / 2.0;
            x += pose.width + GAP * keep;
            let half = pose.side / 2.0;
            if half < 0.25 || pose.opacity <= 0.0 {
                continue;
            }
            let color = [ink[0], ink[1], ink[2], ink[3] * pose.opacity];
            if pose.morph >= 1.0 {
                let mut node = rounded(
                    &key,
                    None,
                    21,
                    [middle - half, y - half, pose.side, pose.side],
                    half,
                    color,
                );
                node["transition_ms"] = json!(0);
                nodes.push(node);
            } else {
                let shape = self.shapes[index % self.shapes.len()];
                nodes.push(shape_node(
                    key,
                    [middle, y],
                    half,
                    color,
                    outline(shape, Shape::Circle, pose.morph, half, 0.0),
                ));
            }
        }
        nodes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }
    fn keys(motion: &Motion, moving: bool, now: Instant) -> Vec<String> {
        motion
            .nodes([0.0, 0.0, 430.0, 48.0], [1.0; 4], [1.0; 4], moving, now)
            .iter()
            .filter_map(|n| n["key"].as_str().map(str::to_owned))
            .collect()
    }

    #[test]
    fn a_character_grows_in_and_settles_as_a_dot() {
        assert_eq!(appearing(0.0).opacity, 0.0);
        assert_eq!(appearing(0.0).side, 0.0);
        let shown = appearing(400.0);
        assert_eq!((shown.opacity, shown.morph), (1.0, 0.0));
        assert!((shown.width - DOT * 1.3).abs() < 1e-3);
        let rest = appearing(SETTLED_MS);
        assert_eq!((rest.morph, rest.opacity, rest.width), (1.0, 1.0, DOT));
        assert!((rest.side - DOT).abs() < 1e-3);
        assert_eq!(leaving(SETTLED_MS, LEAVE_MS).opacity, 0.0);
    }

    #[test]
    fn removed_characters_fade_and_then_the_frames_stop() {
        let now = Instant::now();
        let mut motion = Motion::new("seed");
        assert!(!motion.advance(0, false, true, now));
        assert!(motion.advance(3, false, true, now));
        assert!(
            motion.advance(3, false, true, now + ms(1000)),
            "the rest pose"
        );
        assert!(!motion.advance(3, false, true, now + ms(1100)));
        assert!(motion.advance(1, false, true, now + ms(1200)));
        assert_eq!(
            keys(&motion, true, now + ms(1250)),
            ["dot-0", "ghost-0", "ghost-1"]
        );
        assert!(motion.advance(1, false, true, now + ms(1500)));
        assert_eq!(keys(&motion, true, now + ms(1500)), ["dot-0"]);
        assert!(!motion.advance(1, false, true, now + ms(1520)));
    }

    #[test]
    fn a_long_entry_stays_within_the_budgets() {
        let now = Instant::now();
        let mut motion = Motion::new("seed");
        motion.advance(4096, false, true, now);
        assert!(keys(&motion, true, now + ms(300)).len() <= 18);
        motion.advance(0, false, true, now + ms(400));
        assert!(keys(&motion, true, now + ms(410)).len() <= 18);
    }

    #[test]
    fn without_motion_dots_are_still_and_nothing_ticks() {
        let now = Instant::now();
        let mut motion = Motion::new("seed");
        assert!(motion.advance(2, true, false, now));
        assert!(!motion.advance(2, true, false, now + ms(10)));
        assert_eq!(keys(&motion, false, now), ["spinner", "dot-0", "dot-1"]);
        assert!(motion.advance(0, false, false, now + ms(20)));
        assert!(keys(&motion, false, now + ms(20)).is_empty());
    }

    #[test]
    fn the_spinner_steps_through_its_shapes() {
        let first = spin(ms(0));
        assert_eq!((first.from, first.to), (LOADING[0], LOADING[1]));
        assert_eq!((first.mix, first.scale), (0.0, 1.0));
        let settled = spin(ms(500));
        assert_eq!((settled.mix, settled.scale), (1.0, 1.0));
        assert_eq!(spin(ms(660)).from, LOADING[1]);
        assert_eq!(spin(ms(650 * 7 + 10)).from, LOADING[0]);
        for at in 0..6000 {
            let s = spin(ms(at));
            assert!((0.0..=1.0).contains(&s.mix) && (0.8..1.2).contains(&s.scale));
        }
    }

    #[test]
    fn every_shape_has_an_edge_all_round_and_fits_a_path() {
        for shape in TYPED.into_iter().chain(LOADING).chain([Shape::Circle]) {
            for step in 0..360 {
                let r = radius(shape, (step as f32).to_radians());
                assert!(r > 0.2 && r < 1.3, "{shape:?} at {step}: {r}");
            }
            assert!(outline(shape, Shape::Circle, 0.5, 10.0, 0.3).len() <= 64);
        }
    }

    #[test]
    fn the_shapes_are_each_used_once() {
        for seed in ["", "a", "0123456789abcdef"] {
            let motion = Motion::new(seed);
            for shape in TYPED {
                assert_eq!(motion.shapes.iter().filter(|s| **s == shape).count(), 1);
            }
        }
    }
}
