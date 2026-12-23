//! Force-directed layout over opaque nodes. World coordinates have their origin at the
//! viewport centre. Pure and deterministic: no clock, no randomness, no hashing order.

const GOLDEN_ANGLE: f32 = 2.399_963_1;
/// Extra personal space around an isolated node, as a multiple of its radius.
const ISOLATED_SPACE: f32 = 1.7;
const MAX_GRID_SIDE: usize = 128;
/// Directional search ignores candidates further off axis than this cosine.
const MIN_ALIGNMENT: f32 = 0.35;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Physics {
    pub cell: f32,
    pub repulsion: f32,
    pub spring_length: f32,
    pub spring_k: f32,
    pub collide_padding: f32,
    pub damping: f32,
    pub max_speed: f32,
    pub alpha_decay: f32,
    pub alpha_min: f32,
    pub ticks: u32,
    pub radius_lerp: f32,
}

impl Default for Physics {
    fn default() -> Self {
        Self {
            cell: 220.0,
            repulsion: 2000.0,
            spring_length: 130.0,
            spring_k: 0.20,
            collide_padding: 12.0,
            damping: 0.40,
            max_speed: 30.0,
            alpha_decay: 0.022,
            alpha_min: 0.001,
            ticks: 600,
            radius_lerp: 0.09,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Body {
    pub pos: [f32; 2],
    pub vel: [f32; 2],
    pub radius: f32,
    pub target_radius: f32,
    pub target: [f32; 2],
    pub attract: f32,
    /// Bodies repel and collide only within their own pickable group.
    pub pickable: bool,
    /// Feels no repulsion, is left out of the centroid, and springs do not move it.
    pub isolated: bool,
    /// Held at this position, by a drag.
    pub pin: Option<[f32; 2]>,
}

impl Default for Body {
    fn default() -> Self {
        Self {
            pos: [0.0; 2],
            vel: [0.0; 2],
            radius: 5.0,
            target_radius: 5.0,
            target: [0.0; 2],
            attract: 0.0,
            pickable: true,
            isolated: false,
            pin: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Sim {
    pub bodies: Vec<Body>,
    edges: Vec<[u32; 2]>,
    degree: Vec<u32>,
    pub physics: Physics,
    size: [f32; 2],
    alpha: f32,
    ticks_left: u32,
    grid: Vec<Vec<u32>>,
    force: Vec<[f32; 2]>,
}

/// Where the `index`th of `count` bodies starts: a golden-angle spiral whose radius grows
/// with the node count so the starting density stays constant.
pub fn seed(index: usize, count: usize, size: [f32; 2]) -> [f32; 2] {
    let count = count.max(1) as f32;
    let k = index as f32 + 1.0;
    let radius = size[0].min(size[1]) * 0.45 * (count / 120.0).sqrt().max(1.0) * (k / count).sqrt();
    let angle = k * GOLDEN_ANGLE;
    [radius * angle.cos(), radius * angle.sin()]
}

impl Sim {
    /// Edges naming a missing body or looping on one are dropped.
    pub fn new(bodies: Vec<Body>, edges: &[[u32; 2]], physics: Physics, size: [f32; 2]) -> Self {
        let count = bodies.len();
        let edges: Vec<[u32; 2]> = edges
            .iter()
            .copied()
            .filter(|[a, b]| a != b && (*a as usize) < count && (*b as usize) < count)
            .collect();
        let mut degree = vec![0u32; count];
        for [a, b] in &edges {
            degree[*a as usize] += 1;
            degree[*b as usize] += 1;
        }
        Self {
            bodies,
            edges,
            degree,
            physics,
            size,
            alpha: 1.0,
            ticks_left: physics.ticks,
            grid: Vec::new(),
            force: Vec::new(),
        }
    }

    pub fn alpha(&self) -> f32 {
        self.alpha
    }

    pub fn set_size(&mut self, size: [f32; 2]) {
        self.size = size;
    }

    pub fn running(&self) -> bool {
        !self.bodies.is_empty() && self.ticks_left > 0 && self.alpha >= self.physics.alpha_min
    }

    pub fn heat(&mut self, alpha: f32) {
        self.alpha = alpha.max(self.physics.alpha_min);
        self.ticks_left = self.physics.ticks;
    }

    /// Whether any body's radius is still visibly short of its target.
    pub fn radii_moving(&self) -> bool {
        self.bodies
            .iter()
            .any(|body| (body.target_radius - body.radius).abs() > 0.05)
    }

    pub fn ease_radii(&mut self) {
        let lerp = self.physics.radius_lerp;
        for body in &mut self.bodies {
            body.radius += (body.target_radius - body.radius) * lerp;
        }
    }

    pub fn step(&mut self) {
        if !self.running() {
            return;
        }
        let p = self.physics;
        let alpha = self.alpha;
        let count = self.bodies.len();
        let half = [self.size[0] * 0.5, self.size[1] * 0.5];
        let side = |extent: f32| ((extent / p.cell).ceil() as usize).clamp(1, MAX_GRID_SIDE);
        let (cols, rows) = (side(self.size[0]), side(self.size[1]));
        self.grid.resize(cols * rows, Vec::new());
        self.grid.iter_mut().for_each(Vec::clear);
        let cell_of = |pos: [f32; 2]| {
            let axis = |v: f32, n: usize| ((v / p.cell).floor().max(0.0) as usize).min(n - 1);
            (axis(pos[0] + half[0], cols), axis(pos[1] + half[1], rows))
        };
        for (index, body) in self.bodies.iter().enumerate() {
            let (x, y) = cell_of(body.pos);
            self.grid[y * cols + x].push(index as u32);
        }
        self.force.clear();
        self.force.resize(count, [0.0; 2]);
        for i in 0..count {
            let body = self.bodies[i];
            let mut force = [0.0f32; 2];
            if !body.isolated {
                let (gx, gy) = cell_of(body.pos);
                for y in gy.saturating_sub(1)..=(gy + 1).min(rows - 1) {
                    for x in gx.saturating_sub(1)..=(gx + 1).min(cols - 1) {
                        for &j in &self.grid[y * cols + x] {
                            let j = j as usize;
                            let other = &self.bodies[j];
                            if i == j || other.pickable != body.pickable {
                                continue;
                            }
                            let mut dx = body.pos[0] - other.pos[0];
                            let mut dy = body.pos[1] - other.pos[1];
                            let mut d2 = dx * dx + dy * dy;
                            if d2 > p.cell * p.cell {
                                continue;
                            }
                            if d2 < 1.0 {
                                dx = i as f32 - j as f32;
                                dy = 1.0;
                                d2 = dx * dx + 1.0;
                            }
                            let distance = d2.sqrt();
                            let mut push = p.repulsion / d2 * alpha;
                            let reach = if other.isolated {
                                other.radius * ISOLATED_SPACE
                            } else {
                                other.radius
                            };
                            let minimum = body.radius + reach + p.collide_padding;
                            if distance < minimum {
                                push += (minimum - distance) * 0.5;
                            }
                            force[0] += dx / distance * push;
                            force[1] += dy / distance * push;
                        }
                    }
                }
            }
            if body.attract > 0.0 {
                let k = body.attract * alpha;
                force[0] += (body.target[0] - body.pos[0]) * k;
                force[1] += (body.target[1] - body.pos[1]) * k;
            }
            self.force[i] = force;
        }
        let space = |body: &Body| {
            if body.isolated {
                body.radius * ISOLATED_SPACE
            } else {
                body.radius
            }
        };
        for &[a, b] in &self.edges {
            let (i, j) = (a as usize, b as usize);
            let (from, to) = (self.bodies[i], self.bodies[j]);
            let dx = to.pos[0] - from.pos[0];
            let dy = to.pos[1] - from.pos[1];
            let distance = (dx * dx + dy * dy).sqrt().max(0.001);
            let rest = p
                .spring_length
                .max(space(&from) + space(&to) + p.collide_padding);
            let pull = (distance - rest) * p.spring_k * alpha;
            let unit = [dx / distance, dy / distance];
            // Scaling by 1/sqrt(degree) keeps a hub from being yanked by all its spokes at once.
            if !from.isolated {
                let k = pull / (self.degree[i].max(1) as f32).sqrt();
                self.force[i][0] += unit[0] * k;
                self.force[i][1] += unit[1] * k;
            }
            if !to.isolated {
                let k = pull / (self.degree[j].max(1) as f32).sqrt();
                self.force[j][0] -= unit[0] * k;
                self.force[j][1] -= unit[1] * k;
            }
        }
        let keep = 1.0 - p.damping;
        for (body, force) in self.bodies.iter_mut().zip(&self.force) {
            if body.pin.is_some() {
                body.vel = [0.0; 2];
                continue;
            }
            body.vel = [
                (body.vel[0] + force[0]) * keep,
                (body.vel[1] + force[1]) * keep,
            ];
            let speed = body.vel[0].hypot(body.vel[1]);
            if speed > p.max_speed {
                let scale = p.max_speed / speed;
                body.vel = [body.vel[0] * scale, body.vel[1] * scale];
            }
            body.pos[0] += body.vel[0];
            body.pos[1] += body.vel[1];
        }
        self.recentre();
        for body in &mut self.bodies {
            if let Some(pin) = body.pin {
                body.pos = pin;
            }
        }
        self.ease_radii();
        self.alpha -= self.alpha * p.alpha_decay;
        self.ticks_left -= 1;
    }

    fn recentre(&mut self) {
        let counted = |body: &&mut Body| body.pickable && !body.isolated;
        let mut sum = [0.0f32; 2];
        let mut n = 0u32;
        for body in self.bodies.iter_mut().filter(counted) {
            sum = [sum[0] + body.pos[0], sum[1] + body.pos[1]];
            n += 1;
        }
        if n == 0 {
            return;
        }
        let mean = [sum[0] / n as f32, sum[1] / n as f32];
        for body in self.bodies.iter_mut().filter(counted) {
            body.pos = [body.pos[0] - mean[0], body.pos[1] - mean[1]];
        }
    }
}

/// The idle sway of the body at `index`, `seconds` into the animation.
pub fn orbit(seconds: f32, index: usize) -> [f32; 2] {
    let layer = (index % 17) as f32;
    let phase = layer * GOLDEN_ANGLE;
    let sign = if !(index % 17).is_multiple_of(2) {
        -1.0
    } else {
        1.0
    };
    let rate = sign * (0.09 + (index % 17 % 7) as f32 * 0.008);
    let radius = 1.8 + (index % 17 % 5) as f32 * 0.2;
    let angle = seconds * rate + phase;
    [radius * angle.cos(), radius * 0.7 * angle.sin()]
}

/// The candidate best reached from `from` heading `direction`: near and on axis.
pub fn directional(
    candidates: impl IntoIterator<Item = (usize, [f32; 2])>,
    from: [f32; 2],
    direction: [f32; 2],
) -> Option<usize> {
    let length = direction[0].hypot(direction[1]);
    if length.is_nan() || length <= 0.0 {
        return None;
    }
    let mut best: Option<(usize, f32)> = None;
    for (index, pos) in candidates {
        let (dx, dy) = (pos[0] - from[0], pos[1] - from[1]);
        let distance = dx.hypot(dy);
        if distance < 1.0 {
            continue;
        }
        let alignment = (dx * direction[0] + dy * direction[1]) / (distance * length);
        if alignment < MIN_ALIGNMENT {
            continue;
        }
        let cost = distance / (alignment * alignment);
        if best.is_none_or(|(_, lowest)| cost < lowest) {
            best = Some((index, cost));
        }
    }
    best.map(|(index, _)| index)
}

/// The disc under `point`: a preferred one wins, else the one with the nearest centre.
pub fn hit(
    discs: impl IntoIterator<Item = (usize, [f32; 2], f32)>,
    point: [f32; 2],
    slop: f32,
    preferred: &[usize],
) -> Option<usize> {
    let mut best: Option<(usize, f32)> = None;
    for (index, centre, radius) in discs {
        let (dx, dy) = (point[0] - centre[0], point[1] - centre[1]);
        let distance = dx * dx + dy * dy;
        let reach = radius + slop;
        if distance > reach * reach {
            continue;
        }
        if preferred.contains(&index) {
            return Some(index);
        }
        if best.is_none_or(|(_, nearest)| distance < nearest) {
            best = Some((index, distance));
        }
    }
    best.map(|(index, _)| index)
}
