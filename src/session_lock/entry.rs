//! The moving parts of the password field: a shape for each character and the spinner shown
//! while PAM checks. It is told how many characters were typed, never which.

use super::{
    rounded,
    stage::{EFFECTS, FAST_SPATIAL, SPATIAL, ease},
};
use serde_json::{Value, json};
use std::{
    f32::consts::{PI, TAU},
    sync::LazyLock,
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
const SPINNER_SIDE: f32 = 24.0;
const STEP_MS: f32 = 650.0;
const TURN_MS: f32 = 4666.0;
const STEP_TURN: f32 = PI / 3.0;
const BUMP: f32 = 0.14;
const STIFFNESS: f32 = 180.0;
const DAMPING: f32 = 0.6;

/// Morphs of the table that turn a typed shape into the circle; the rest are the spinner's
/// steps in order.
const TYPED: usize = 15;

/// One shape turning into another, as matched curves in a unit box.
struct Morph {
    start: [[f32; 2]; 2],
    /// Two controls and the end point, in both shapes.
    curves: Vec<[[[f32; 2]; 3]; 2]>,
}

static MORPHS: LazyLock<Vec<Morph>> = LazyLock::new(|| parse_morphs(include_str!("morphs.txt")));

fn parse_morphs(table: &str) -> Vec<Morph> {
    let mut morphs: Vec<Morph> = Vec::new();
    for line in table.lines().filter(|line| !line.starts_with('#')) {
        let values: Vec<f32> = line
            .split_whitespace()
            .filter_map(|value| value.parse::<f32>().ok())
            .map(|value| value / 1000.0)
            .collect();
        if values.is_empty() {
            morphs.push(Morph {
                start: [[0.5; 2]; 2],
                curves: Vec::new(),
            });
        } else if let (Some(morph), &[a, b, c, d, e, f, g, h, i, j, k, l]) =
            (morphs.last_mut(), &values[..])
        {
            let curve = [[[a, b], [c, d], [e, f]], [[g, h], [i, j], [k, l]]];
            // The outline is closed: it starts where its last curve ends.
            morph.start = curve.map(|points| points[2]);
            morph.curves.push(curve);
        }
    }
    morphs
}

/// Path commands for `morph` at `mix` of the way, around `[half, half]`.
fn outline(morph: usize, mix: f32, half: f32, turn: f32) -> Vec<Value> {
    let Some(morph) = MORPHS.get(morph) else {
        return Vec::new();
    };
    let (sin, cos) = turn.sin_cos();
    let place = |from: [f32; 2], to: [f32; 2]| {
        let [x, y] = [0, 1].map(|axis| {
            let at = from[axis] + (to[axis] - from[axis]) * mix;
            (at - 0.5) * 2.0 * half
        });
        [half + cos * x - sin * y, half + sin * x + cos * y]
    };
    let [x, y] = place(morph.start[0], morph.start[1]);
    let mut commands = vec![json!(["M", x, y])];
    commands.extend(morph.curves.iter().map(|[from, to]| {
        let [a, b, c] = [0, 1, 2].map(|point| place(from[point], to[point]));
        json!(["C", a[0], a[1], b[0], b[1], c[0], c[1]])
    }));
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
    morph: usize,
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
    let steps = MORPHS.len().saturating_sub(TYPED).max(1);
    Spin {
        morph: TYPED + step as usize % steps,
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
    shapes: [usize; TYPED],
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
        let mut shapes = std::array::from_fn(|index| index);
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
                outline(spin.morph, spin.mix, half, spin.turn),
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
                    outline(shape, pose.morph, half, 0.0),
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
    fn every_morph_is_closed_and_fits_a_path() {
        assert_eq!(MORPHS.len(), TYPED + 7);
        for (index, morph) in MORPHS.iter().enumerate() {
            assert!(morph.curves.len() > 8, "morph {index} is cut short");
            for mix in [0.0, 0.5, 1.0] {
                assert!(outline(index, mix, 10.0, 0.3).len() <= 64);
            }
            let mut points = morph.curves.iter().flatten().flatten().flatten();
            assert!(
                points.all(|at| (-0.2..=1.2).contains(at)),
                "morph {index} leaves its box"
            );
        }
    }
}
