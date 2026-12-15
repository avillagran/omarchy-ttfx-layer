//! Projected wireframe tunnel: geometry, depth-tested ASCII and spectral light.
use crate::{
    asm_direct_bridge::DirectCell,
    frame_wakeup::FrameWakeup,
    interactive_matrix::{PointerState, Sound},
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const TRAIL_PIECE: f32 = 0.5;
const BIKES: u32 = 3;
/// Cruising speed of each bike, away from the camera. Being different, they
/// catch up with each other's trails.
const BIKE_SPEED: [f32; 3] = [3.8, 4.9, 3.0];
const BIKE_RUN: f32 = 12.;
const BIKE_ALIVE: f32 = 9.5;
const TRAIL_LENGTH: f32 = 14.;
/// Closer than this across the tunnel and a bike has hit a trail.
const TRAIL_TOUCH: f32 = 0.34;
/// A new bike cannot crash yet: it would blow up in the camera's face.
const BIKE_SAFE_AGE: f32 = 1.2;
const CRASH_TIME: f32 = 1.5;
const ROUTE_LANES: [f32; 4] = [-2.2, -1.1, 1.1, 2.2];
/// Distance a bike holds its lane or moves to the next one.
const ROUTE_LEG: f32 = 11.;
const ROUTE_HOLD: f32 = 0.6;
/// Where a bike is across the tunnel at `distance` along it. The route belongs
/// to the tunnel, not to the camera: a piece of trail never moves once laid,
/// and it only bends where the bike changed lane.
fn bike_route(seed: u32, distance: f32) -> f32 {
    let lane = |leg: i32| {
        let h = (leg as u32).wrapping_mul(2654435761) ^ seed.wrapping_mul(40503);
        ROUTE_LANES[(h.wrapping_mul(2654435761) >> 30) as usize]
    };
    let leg = (distance / ROUTE_LEG).floor();
    let t = ((distance / ROUTE_LEG - leg - ROUTE_HOLD) / (1. - ROUTE_HOLD)).clamp(0., 1.);
    let (from, to) = (lane(leg as i32), lane(leg as i32 + 1));
    from + (to - from) * t * t * (3. - 2. * t)
}
fn bike_color(bike: u32) -> (u8, u8, u8) {
    if bike == 1 {
        (255, 150, 25)
    } else {
        (65, 245, 255)
    }
}
#[derive(Clone, Copy)]
struct Rider {
    seed: u32,
    run: u32,
    age: f32,
    z: f32,
}
/// A derezzed bike: where along the tunnel it blew up and what it had laid.
#[derive(Clone, Copy)]
struct Crash {
    run: u32,
    seed: u32,
    at: f32,
    head: f32,
    tail: f32,
    x: f32,
}
pub(crate) struct Tunnel {
    crashes: [Option<Crash>; BIKES as usize],
    raster: std::cell::RefCell<Option<Raster>>,
    time: f32,
    travel: f32,
    gaze: (f32, f32),
    sound: Sound,
    sparks: Vec<(f32, f32, f32)>,
    spawn: f32,
    serial: u32,
}
impl Tunnel {
    pub(crate) fn new() -> Self {
        Self {
            crashes: [None; BIKES as usize],
            raster: Default::default(),
            time: 0.,
            travel: 0.,
            gaze: (0., 0.),
            sound: Sound::default(),
            sparks: vec![],
            spawn: 0.,
            serial: rand::random(),
        }
    }
    pub(crate) fn step(&mut self, dt: f32, pointer: Option<(f32, f32)>, sound: Sound) {
        let dt = dt.clamp(0., 0.1);
        self.time = (self.time + dt) % 628.;
        self.sound.follow(sound, dt);
        self.travel = (self.travel + dt * 3.8) % 1000.;
        for p in &mut self.sparks {
            p.2 -= dt * 9.;
        }
        self.sparks.retain(|p| p.2 > 0.8);
        let drive = 1. - (-3. * (self.sound.bass + self.sound.treble)).exp();
        self.spawn += dt * drive * 7.;
        while self.spawn >= 1. {
            self.spawn -= 1.;
            if self.sparks.len() < 40 {
                let h = self.serial.wrapping_mul(747796405).wrapping_add(2891336453);
                self.sparks.push((
                    if h & 1 == 0 { -3.12 } else { 3.12 },
                    ((h >> 8) & 65535) as f32 / 65535. * 3.4 - 1.7,
                    64. + ((h >> 24) & 255) as f32 / 255. * 8.,
                ));
            }
            self.serial = self.serial.wrapping_add(1);
        }
        self.collide();
        let target = pointer
            .map(|(x, y)| ((x - 0.5) * 2., (y - 0.5) * 2.))
            .unwrap_or((0., 0.));
        let k = 1. - (-dt * 5.).exp();
        self.gaze.0 += (target.0.clamp(-1., 1.) - self.gaze.0) * k;
        self.gaze.1 += (target.1.clamp(-1., 1.) - self.gaze.1) * k;
    }
    fn project(&self, x: f32, y: f32, z: f32, cols: usize, rows: usize, aspect: f32) -> (f32, f32) {
        let bend_x = (z * 0.075 + self.time * 0.23).sin() * z * 0.12;
        let bend_y = (z * 0.052 + self.time * 0.17).cos() * z * 0.055;
        let roll = (z * 0.027 + self.time * 0.13).sin() * 0.24 + self.gaze.0 * 0.08;
        let (s, c) = roll.sin_cos();
        let xx = x * c - y * s;
        let yy = x * s + y * c;
        let f = rows as f32 * 0.88;
        (
            cols as f32 * 0.5 + (xx + bend_x - self.gaze.0 * 0.75) * f * aspect / z,
            rows as f32 * 0.5 + (yy + bend_y - self.gaze.1 * 0.45) * f / z,
        )
    }
    /// A bike on the track right now, if it is riding and has not crashed.
    fn rider(&self, bike: u32) -> Option<Rider> {
        let clock = self.time + bike as f32 * 3.6;
        let age = clock % BIKE_RUN;
        let run = (clock / BIKE_RUN) as u32;
        let crashed = self.crashes[bike as usize].is_some_and(|c| c.run == run);
        (age <= BIKE_ALIVE && !crashed).then(|| Rider {
            seed: run.wrapping_mul(3).wrapping_add(bike),
            run,
            age,
            z: 0.7 + age * BIKE_SPEED[bike as usize],
        })
    }
    /// The first thing a bike touches is another bike's trail: it derezzes.
    fn collide(&mut self) {
        for bike in 0..BIKES {
            let Some(r) = self.rider(bike) else { continue };
            if r.age < BIKE_SAFE_AGE {
                continue;
            }
            let at = self.travel + r.z;
            let x = bike_route(r.seed, at);
            let hit = (0..BIKES).filter(|&o| o != bike).filter_map(|o| self.rider(o)).any(|o| {
                let inside = r.z <= o.z && r.z >= (o.z - TRAIL_LENGTH).max(0.65);
                inside && (x - bike_route(o.seed, at)).abs() < TRAIL_TOUCH
            });
            if hit {
                self.crashes[bike as usize] = Some(Crash {
                    run: r.run,
                    seed: r.seed,
                    at: self.time,
                    head: at,
                    tail: self.travel + (r.z - TRAIL_LENGTH).max(0.65),
                    x,
                });
            }
        }
    }
    /// A bike's trail: its route between two depths, as screen points close
    /// enough to show every turn it took.
    #[allow(clippy::too_many_arguments)]
    fn trail(&self, seed: u32, y: f32, from: f32, to: f32, cols: usize, rows: usize, aspect: f32) -> Vec<(f32, f32)> {
        let pieces = ((to - from) / TRAIL_PIECE).ceil().max(1.) as usize;
        (0..=pieces)
            .map(|i| {
                let z = (from + i as f32 * TRAIL_PIECE).min(to);
                self.project(bike_route(seed, self.travel + z), y, z, cols, rows, aspect)
            })
            .collect()
    }
    pub(crate) fn draw(&self, cols: usize, rows: usize, aspect: f32, cells: &mut Vec<DirectCell>) {
        cells.clear();
        if cols == 0 || rows == 0 {
            return;
        }
        let mut slot = self.raster.borrow_mut();
        let mut raster = match slot.take() {
            Some(r) if r.fits(cols, rows) => r,
            _ => Raster::new(cols, rows),
        };
        raster.set_mask(crate::occlusion::current_mask(cols, rows));
        let spacing = 1.8;
        let phase = self.travel % spacing;
        // More than 20 true perspective cross-sections, connected by longitudinal rails.
        for n in (0..24).rev() {
            let z = 0.65 + n as f32 * spacing - phase;
            if z < 0.65 {
                continue;
            }
            let next = z + spacing;
            let pulse = (1. - ((z - (self.time * 12.) % 42.).abs() / 3.).min(1.)).max(0.)
                * self.sound.treble;
            for side in 0..4 {
                let edge = |t: f32| match side {
                    0 => (-3.2 + 6.4 * t, -2.2),
                    1 => (3.2, -2.2 + 4.4 * t),
                    2 => (3.2 - 6.4 * t, 2.2),
                    _ => (-3.2, 2.2 - 4.4 * t),
                };
                let color = if side == 0 || side == 2 {
                    (30., 210., 255.)
                } else {
                    (185., 55., 255.)
                };
                let intensity = (0.18 + 0.82 / (1. + z * 0.065) + pulse * 0.65).min(1.4);
                let rgb = |gain: f32| {
                    (
                        (color.0 * gain).min(255.) as u8,
                        (color.1 * gain).min(255.) as u8,
                        (color.2 * gain).min(255.) as u8,
                    )
                };
                let (a, b) = (edge(0.), edge(1.));
                raster.line(
                    self.project(a.0, a.1, z, cols, rows, aspect),
                    self.project(b.0, b.1, z, cols, rows, aspect),
                    z,
                    rgb(intensity),
                    true,
                );
                for lane in 0..=4 {
                    let p = edge(lane as f32 / 4.);
                    let gain = if lane == 0 || lane == 4 {
                        intensity
                    } else {
                        intensity * 0.32
                    };
                    raster.line(
                        self.project(p.0, p.1, z, cols, rows, aspect),
                        self.project(p.0, p.1, next, cols, rows, aspect),
                        z,
                        rgb(gain),
                        false,
                    );
                }
            }
        }
        // Ceiling light strips along the bore blink in step with the bass.
        for n in 0..12 {
            let z = 1. + (n as f32 * 3.6 - self.travel).rem_euclid(43.);
            let on =
                0.35 + self.sound.bass * 0.65 * (0.5 + 0.5 * (self.time * 6. + n as f32).sin());
            let project = |x, y, z| self.project(x, y, z, cols, rows, aspect);
            raster.line_with_glyph(
                project(-0.6, -2.15, z),
                project(0.6, -2.15, z),
                z - 0.01,
                ((255. * on) as u8, (240. * on) as u8, (200. * on) as u8),
                true,
                Some('▬'),
            );
        }
        // Dust streaks past the camera give the bore a sense of speed.
        for i in 0..28 {
            let h = (i as u32).wrapping_mul(2654435761);
            let x = ((h >> 4) & 1023) as f32 / 1023. * 5.6 - 2.8;
            let y = ((h >> 14) & 1023) as f32 / 1023. * 3.6 - 1.8;
            let z =
                0.9 + (((h >> 24) & 255) as f32 / 255. * 30. - self.travel * 2.2).rem_euclid(30.);
            let project = |x, y, z| self.project(x, y, z, cols, rows, aspect);
            raster.line_with_glyph(
                project(x, y, z),
                project(x, y, z + 0.6),
                z,
                (70, 80, 110),
                false,
                Some('.'),
            );
        }
        // Fast amber couriers: moving depth, no screen-space confetti.
        for i in 0..6 {
            let z = 0.8 + (i as f32 * 2.31 - self.travel * 1.7).rem_euclid(40.);
            let x = if i % 2 == 0 { -3.17 } else { 3.17 };
            let y = (i % 5) as f32 * 0.9 - 1.8;
            raster.line(
                self.project(x, y, z, cols, rows, aspect),
                self.project(x, y, z + 0.7, cols, rows, aspect),
                z,
                (255, 145 + (self.sound.treble * 100.) as u8, 45),
                false,
            );
        }
        // Musical packets are born far away and persist through an approach.
        for &(x, y, z) in &self.sparks {
            let fade = crate::neon_scenes::arrival_visibility(z, 42., 28.);
            if fade == 0. {
                continue;
            }
            let light = |c: (u8, u8, u8)| {
                (
                    (c.0 as f32 * fade) as u8,
                    (c.1 as f32 * fade) as u8,
                    (c.2 as f32 * fade) as u8,
                )
            };
            let project = |x, y, z| self.project(x, y, z, cols, rows, aspect);
            for dy in [-0.12, 0.12] {
                raster.line_with_glyph(
                    project(x, y + dy, z),
                    project(x, y + dy, z + 1.3),
                    z,
                    light((255, 200, 80)),
                    true,
                    Some('▬'),
                );
            }
            raster.line(
                project(x, y - 0.12, z),
                project(x, y + 0.12, z),
                z - 0.01,
                light((245, 250, 255)),
                true,
            );
        }
        // Amber navigation chevrons on the floor give a second, grounded speed cue.
        for n in 0..10 {
            let z = 1.2 + (n as f32 * 4.2 - self.travel).rem_euclid(42.);
            let project = |x, y, z| self.project(x, y, z, cols, rows, aspect);
            for sign in [-1., 1.] {
                raster.line(
                    project(sign * 0.55, 2.17, z + 0.9),
                    project(0., 2.17, z),
                    z,
                    (255, 175, 50),
                    true,
                );
            }
        }
        // Light bikes overtake the camera: their depth INCREASES, unlike scenery.
        for bike in 0..BIKES {
            let Some(Rider { seed, z, .. }) = self.rider(bike) else {
                continue;
            };
            let color = bike_color(bike);
            let lane_at = |depth: f32| bike_route(seed, self.travel + depth);
            let project = |x, y, z| self.project(x, y, z, cols, rows, aspect);
            // Rear-facing hoop wheels, front/back separation and a low chassis.
            for wheel_z in [z, z + 1.15] {
                let lane = lane_at(wheel_z);
                for segment in 0..16 {
                    let a = segment as f32 * std::f32::consts::TAU / 16.;
                    let b = (segment + 1) as f32 * std::f32::consts::TAU / 16.;
                    raster.line(
                        project(lane + a.cos() * 0.25, 1.83 + a.sin() * 0.34, wheel_z),
                        project(lane + b.cos() * 0.25, 1.83 + b.sin() * 0.34, wheel_z),
                        wheel_z - 0.02,
                        color,
                        true,
                    );
                }
            }
            for side in [-0.26, 0.26] {
                let (rear, front) = (lane_at(z), lane_at(z + 1.2));
                raster.line_with_glyph(
                    project(rear + side, 1.65, z),
                    project(front + side, 1.44, z + 1.2),
                    z - 0.04,
                    color,
                    true,
                    Some('▬'),
                );
                raster.line(
                    project(front + side, 1.44, z + 1.2),
                    project(lane_at(z + 0.55), 1.28, z + 0.55),
                    z - 0.05,
                    color,
                    true,
                );
            }
            // Trail remains behind the bike, clipped at the camera near plane.
            // It is many short pieces so it follows the bends of the tunnel.
            let tail = (z - TRAIL_LENGTH).max(0.65);
            for (y, glyph, tint, solid) in [
                (2.12, None, (color.0 / 2, color.1 / 2, color.2 / 2), true),
                (1.95, Some('▌'), color, false),
            ] {
                let points = self.trail(seed, y, tail, z, cols, rows, aspect);
                for (i, piece) in points.windows(2).enumerate() {
                    let near = tail + i as f32 * TRAIL_PIECE;
                    raster.line_with_glyph(piece[0], piece[1], near, tint, solid, glyph);
                }
            }
        }
        for bike in 0..BIKES {
            if let Some(crash) = self.crashes[bike as usize] {
                self.draw_crash(&mut raster, crash, bike_color(bike), cols, rows, aspect);
            }
        }
        raster.recycle(cells);
        *slot = Some(raster);
    }
    /// The bike bursts into shards where it hit, and what it laid falls apart.
    fn draw_crash(&self, raster: &mut Raster, crash: Crash, color: (u8, u8, u8), cols: usize, rows: usize, aspect: f32) {
        let t = self.time - crash.at;
        if !(0. ..CRASH_TIME).contains(&t) {
            return;
        }
        let life = 1. - t / CRASH_TIME;
        let shade = |c: (u8, u8, u8), k: f32| {
            (
                (c.0 as f32 * k).min(255.) as u8,
                (c.1 as f32 * k).min(255.) as u8,
                (c.2 as f32 * k).min(255.) as u8,
            )
        };
        let project = |x, y, z| self.project(x, y, z, cols, rows, aspect);
        let pieces = ((crash.head - crash.tail) / TRAIL_PIECE) as u32;
        for i in 0..pieces {
            let z = crash.tail + i as f32 * TRAIL_PIECE - self.travel;
            let gone = (i.wrapping_mul(2654435761) >> 22) as f32 / 1024.;
            if z < 0.65 || gone < t * 1.4 {
                continue;
            }
            let (a, b) = (bike_route(crash.seed, z + self.travel), bike_route(crash.seed, z + self.travel + TRAIL_PIECE));
            raster.line_with_glyph(project(a, 1.95, z), project(b, 1.95, z + TRAIL_PIECE), z, shade(color, life), false, Some('▌'));
        }
        let depth = crash.head - self.travel;
        for i in 0..80u32 {
            let h = i.wrapping_mul(2654435761);
            let share = |shift: u32| ((h >> shift) & 255) as f32 / 255. * 2. - 1.;
            let fly = t * (1.4 + ((h >> 26) & 63) as f32 / 12.);
            let x = (crash.x + share(2) * fly).clamp(-3.15, 3.15);
            let y = (1.7 + share(10) * fly - fly * fly * 0.12).clamp(-2.15, 2.15);
            let z = depth + share(18) * fly * 1.6;
            if z < 0.7 {
                continue;
            }
            let (px, py) = project(x, y, z);
            let tint = if i % 3 == 0 { (255, 250, 235) } else { color };
            let glyph = if t < 0.5 { '#' } else if i % 2 == 0 { '*' } else { '+' };
            // Shards keep their size on screen at any grid, and loom up close.
            let size = (rows as f32 / 130. * (6. / z).clamp(0.5, 1.8)) as i32;
            let wide = (size as f32 * aspect) as i32;
            for dy in 0..=size {
                for dx in 0..=wide {
                    raster.dot(px as i32 + dx - wide / 2, py as i32 + dy - size / 2, z - 0.1, glyph, shade(tint, life * 1.3));
                }
            }
        }
        if t < 0.35 && depth > 0.7 {
            let reach = t * 4.5 + 0.2;
            for segment in 0..24 {
                let (a, b) = (segment as f32 * 0.2618, (segment + 1) as f32 * 0.2618);
                raster.line(
                    project(crash.x + a.cos() * reach, 1.7 + a.sin() * reach * 0.8, depth),
                    project(crash.x + b.cos() * reach, 1.7 + b.sin() * reach * 0.8, depth),
                    depth - 0.2,
                    (255, 250, 235),
                    true,
                );
            }
        }
    }
}
/// The part of a segment from `a` along `d` inside `[0, right] x [0, bottom]`,
/// as fractions of it; empty when `lo > hi`. A segment already inside, as most
/// are, needs none of the four divisions: the general case gives 0 and 1 too.
fn clip_span(a: (f32, f32), d: (f32, f32), right: f32, bottom: f32) -> (f32, f32) {
    let side = |x: f32, y: f32| {
        u8::from(x < 0.) | (u8::from(x > right) << 1)
            | (u8::from(y < 0.) << 2) | (u8::from(y > bottom) << 3)
    };
    let end = (a.0 + d.0, a.1 + d.1);
    let inside = |x: f32, y: f32| x >= 0. && y >= 0. && x <= right && y <= bottom;
    // Preserve the original hot path before testing outside half-planes.
    if inside(a.0, a.1) && inside(end.0, end.1) {
        return (0., 1.);
    }
    // The caller rejects non-finite endpoints, but subtracting finite extreme
    // endpoints may overflow. Keep the previous arithmetic for that case too.
    if ![a.0, a.1, end.0, end.1].iter().all(|v| v.is_finite()) {
        return clip_span_general(a, d, right, bottom);
    }
    let first = side(a.0, a.1);
    let last = side(end.0, end.1);
    // A convex viewport cannot meet a segment wholly beyond one of its sides.
    if first & last != 0 {
        return (1., 0.);
    }
    clip_span_general(a, d, right, bottom)
}
fn clip_span_general(a: (f32, f32), d: (f32, f32), right: f32, bottom: f32) -> (f32, f32) {
    let (mut lo, mut hi) = (0f32, 1f32);
    for (p, q) in [(-d.0, a.0), (d.0, right - a.0), (-d.1, a.1), (d.1, bottom - a.1)] {
        if p == 0. {
            if q < 0. {
                return (1., 0.);
            }
        } else {
            let t = q / p;
            if p < 0. {
                lo = lo.max(t);
            } else {
                hi = hi.min(t);
            }
        }
    }
    (lo, hi)
}

/// `v.round()` for what a clipped line walks: nothing below zero. Generic
/// x86-64 has no rounding instruction, so `round` is a call per cell.
#[inline]
fn nearest(v: f32) -> usize {
    let whole = v as usize;
    whole + usize::from(v - whole as f32 >= 0.5)
}
/// `v.ceil() as usize` for finite `v >= 0.` without a `libm` `ceilf` call.
#[inline]
fn cei_nonneg(v: f32) -> usize {
    let whole = v as usize;
    whole + usize::from((whole as f32) < v)
}
#[derive(Clone, Copy, Default)]
struct Mark {
    ch: char,
    color: (u8, u8, u8),
}
/// Initial seed for frame fingerprints so streaming (`Raster::drain`) and
/// slice (`frame_print`) paths always agree.
pub(crate) const FRAME_PRINT_SEED: u64 = 0xCBF2_9CE4_8422_2325;

/// One cell of the scene fingerprint, shared with the complete-frame oracle.
/// Mixes two non-overlapping 64-bit words covering `(x, y, ch)` and
/// `(color, background, has_bg, attrs/depth)`.
#[inline]
pub(crate) fn frame_print_cell(print: u64, c: &DirectCell) -> u64 {
    let (w0, w1) = c.fingerprint_words();
    let h = (print ^ w0).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
    (h ^ w1).wrapping_mul(0xBF58_476D_1CE4_E5B9).rotate_left(31)
}

/// Finalize a frame fingerprint with the emitted cell count, guaranteeing a
/// non-zero signature.
#[inline]
pub(crate) fn frame_print_finish(print: u64, len: usize) -> u64 {
    let h = (print ^ (len as u64)).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
    if h == 0 { 1 } else { h }
}
pub(crate) struct Raster {
    cols: usize,
    rows: usize,
    depth: Vec<f32>,
    /// Only what a cell adds to its position: at a few frames a second this
    /// buffer is cold, and every byte per cell shows up as a cache miss.
    marks: Vec<Mark>,
    /// One bit per cell drawn this frame. A frame touches a fraction of the
    /// grid, and only that fraction is read back and cleared.
    drawn: Vec<u64>,
    /// Cells opaque windows hide (see `occlusion::VisibleMask`): writes to
    /// them are dropped and shaders may skip them. `None` = all visible.
    mask: Option<std::sync::Arc<crate::occlusion::VisibleMask>>,
    /// The next hand-over tags each cell with its depth (`horizon_gpu` / `gpu_scene`)
    /// using this depth scale (units per world unit).
    export_depth_scale: Option<f32>,
}
impl Raster {
    pub(crate) fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols,
            rows,
            depth: vec![f32::INFINITY; cols * rows],
            marks: vec![Mark::default(); cols * rows],
            drawn: vec![0; (cols * rows).div_ceil(64)],
            mask: None,
            export_depth_scale: None,
        }
    }
    /// Tag the cells of the frame being drawn with their view depth, for a
    /// GPU stage that depth tests them against what it draws itself.
    pub(crate) fn export_depth(&mut self) {
        self.export_depth_scale = Some(crate::horizon_gpu::DEPTH_SCALE);
    }
    /// Tag the cells of the frame being drawn with their view depth using a
    /// scene-specific depth scale (units per world unit).
    pub(crate) fn export_depth_with_scale(&mut self, scale: f32) {
        self.export_depth_scale = Some(scale);
    }
    /// Cull the next frames to `mask`'s visible cells; `None`, or a mask for
    /// another grid, draws everything.
    pub(crate) fn set_mask(&mut self, mask: Option<std::sync::Arc<crate::occlusion::VisibleMask>>) {
        self.mask = mask.filter(|m| m.dims() == (self.cols, self.rows));
    }
    #[cfg(test)]
    pub(crate) fn mask(&self) -> Option<&crate::occlusion::VisibleMask> {
        self.mask.as_deref()
    }
    pub(crate) fn shared_mask(&self) -> Option<std::sync::Arc<crate::occlusion::VisibleMask>> {
        self.mask.clone()
    }
    #[inline]
    fn occluded_index(&self, i: usize) -> bool {
        self.mask.as_ref().is_some_and(|m| !m.index_visible(i))
    }
    /// Whether opaque windows hide the cell, so shading it is wasted. The
    /// cell must be in range.
    #[inline]
    pub(crate) fn occluded(&self, x: usize, y: usize) -> bool {
        self.occluded_index(y * self.cols + x)
    }
    pub(crate) fn fits(&self, cols: usize, rows: usize) -> bool {
        self.cols == cols && self.rows == rows
    }
    /// Precompute the row base offset `y * self.cols`.
    #[inline]
    pub(crate) fn row_offset(&self, y: usize) -> usize {
        y * self.cols
    }
    /// Current depth stored at flat cell index `i`.
    #[inline]
    pub(crate) fn depth_at(&self, i: usize) -> f32 {
        self.depth[i]
    }
    /// Whether something nearer than `z` already holds the cell: lets a
    /// costly shader skip what would be thrown away. The cell must be in range.
    pub(crate) fn hidden(&self, x: usize, y: usize, z: f32) -> bool {
        let i = y * self.cols + x;
        self.depth[i] <= z || self.occluded_index(i)
    }
    /// Single-pass depth + occlusion check by flat cell index `i`: calls `paint`
    /// only when visible and writes directly without recomputing `i` or re-checking
    /// bounds, occlusion, or depth.
    #[inline]
    pub(crate) fn dot_if_visible(
        &mut self,
        i: usize,
        z: f32,
        paint: impl FnOnce() -> Option<(char, (u8, u8, u8))>,
    ) {
        if z < self.depth[i] && !self.occluded_index(i) {
            if let Some((ch, color)) = paint() {
                self.depth[i] = z;
                self.drawn[i / 64] |= 1 << (i % 64);
                self.marks[i] = Mark { ch, color };
            }
        }
    }
    /// Write a cell already known to be inside `0..self.cols` by `0..self.rows`.
    #[inline]
    pub(crate) fn put_in_bounds(&mut self, i: usize, z: f32, ch: char, color: (u8, u8, u8)) {
        if z < self.depth[i] && !self.occluded_index(i) {
            self.depth[i] = z;
            self.drawn[i >> 6] |= 1 << (i & 63);
            self.marks[i] = Mark { ch, color };
        }
    }
    #[inline]
    pub(crate) fn has_mask(&self) -> bool {
        self.mask.is_some()
    }
    #[inline]
    pub(crate) fn put_unmasked(&mut self, i: usize, z: f32, ch: char, color: (u8, u8, u8)) {
        if z < self.depth[i] {
            self.depth[i] = z;
            self.drawn[i >> 6] |= 1 << (i & 63);
            self.marks[i] = Mark { ch, color };
        }
    }
    #[inline]
    pub(crate) fn all_occluded_by_depth_4(&self, i: usize, inv_zs: [f32; 4]) -> bool {
        let d = &self.depth[i..i + 4];
        (inv_zs[0] > 0. && inv_zs[0] * d[0] <= 0.999999)
            && (inv_zs[1] > 0. && inv_zs[1] * d[1] <= 0.999999)
            && (inv_zs[2] > 0. && inv_zs[2] * d[2] <= 0.999999)
            && (inv_zs[3] > 0. && inv_zs[3] * d[3] <= 0.999999)
    }
    #[inline]
    pub(crate) fn put_unmasked_4(
        &mut self,
        i: usize,
        zs: [f32; 4],
        ch: char,
        color: (u8, u8, u8),
    ) {
        let mark = Mark { ch, color };
        let d = &mut self.depth[i..i + 4];
        let m = &mut self.marks[i..i + 4];
        for k in 0..4 {
            if zs[k] < d[k] {
                d[k] = zs[k];
                let idx = i + k;
                self.drawn[idx >> 6] |= 1 << (idx & 63);
                m[k] = mark;
            }
        }
    }
    /// Fill an in-bounds constant-depth screen rectangle `xs × ys`, clipping
    /// against `VisibleMask` row spans when an occlusion mask is active.
    pub(crate) fn fill_rect(
        &mut self,
        xs: std::ops::Range<usize>,
        ys: std::ops::Range<usize>,
        z: f32,
        ch: char,
        color: (u8, u8, u8),
    ) {
        if xs.start >= xs.end || ys.start >= ys.end {
            return;
        }
        let mark = Mark { ch, color };
        if let Some(mask) = self.mask.clone() {
            for y in ys {
                let row = y * self.cols;
                for &(sx0, sx1) in mask.row_spans(y) {
                    let a = sx0.max(xs.start);
                    let b = sx1.min(xs.end);
                    if a < b {
                        for i in (row + a)..(row + b) {
                            if z < self.depth[i] {
                                self.depth[i] = z;
                                self.drawn[i >> 6] |= 1 << (i & 63);
                                self.marks[i] = mark;
                            }
                        }
                    }
                }
            }
        } else {
            for y in ys {
                let row = y * self.cols;
                for i in (row + xs.start)..(row + xs.end) {
                    if z < self.depth[i] {
                        self.depth[i] = z;
                        self.drawn[i >> 6] |= 1 << (i & 63);
                        self.marks[i] = mark;
                    }
                }
            }
        }
    }
    /// True when this frame is dense enough (>= 6.25% of grid cells drawn,
    /// matching `GpuGrid`'s dense-diff threshold, and no per-cell Event Horizon
    /// depth export) to benefit from zero-scatter `CellPlane` handoff instead
    /// of materializing a `Vec<DirectCell>`.
    pub(crate) fn is_dense_for_plane(&self) -> bool {
        if self.export_depth_scale.is_some() {
            return false;
        }
        let total = self.cols * self.rows;
        if total == 0 {
            return false;
        }
        let drawn_count: usize = self.drawn.iter().map(|w| w.count_ones() as usize).sum();
        drawn_count >= total / 16
    }
    /// Hand over the frame and leave the buffers ready for the next one.
    pub(crate) fn recycle(&mut self, out: &mut Vec<DirectCell>) {
        self.drain::<false, false>(out);
    }
    /// As `recycle`, less blank black cells: those only hid what was behind
    /// them and are the same pixels as no cell at all.
    pub(crate) fn recycle_visible(&mut self, out: &mut Vec<DirectCell>) {
        self.drain::<false, true>(out);
    }
    /// Hand over cells and fingerprint them while they are already in hand.
    /// The ordinary preview draw does not pay for this producer-only pass.
    pub(crate) fn recycle_with_print(&mut self, out: &mut Vec<DirectCell>) -> u64 {
        self.drain::<true, false>(out)
    }
    /// As `recycle_visible`, computing the frame fingerprint in the same pass.
    pub(crate) fn recycle_visible_with_print(&mut self, out: &mut Vec<DirectCell>) -> u64 {
        self.drain::<true, true>(out)
    }
    /// Drain directly into a packed `CellPlane` (`[r, g, b, glyph_lo]`) and
    /// compute its fingerprint in one pass, leaving the raster ready for the
    /// next frame.
    pub(crate) fn recycle_to_plane_with_print(
        &mut self,
        plane: &mut crate::frame_handoff::CellPlane,
        table: &mut crate::frame_handoff::GlyphTable,
    ) -> u64 {
        self.drain_to_plane::<true, false>(plane, table)
    }
    /// As `recycle_to_plane_with_print`, skipping blank black cells.
    pub(crate) fn recycle_visible_to_plane_with_print(
        &mut self,
        plane: &mut crate::frame_handoff::CellPlane,
        table: &mut crate::frame_handoff::GlyphTable,
    ) -> u64 {
        self.drain_to_plane::<true, true>(plane, table)
    }
    #[cfg(test)]
    pub(crate) fn recycle_visible_to_plane(
        &mut self,
        plane: &mut crate::frame_handoff::CellPlane,
        table: &mut crate::frame_handoff::GlyphTable,
    ) {
        self.drain_to_plane::<false, true>(plane, table);
    }
    fn drain_to_plane<const PRINT: bool, const SKIP_BLANK: bool>(
        &mut self,
        plane: &mut crate::frame_handoff::CellPlane,
        table: &mut crate::frame_handoff::GlyphTable,
    ) -> u64 {
        use crate::frame_handoff::{
            plane_print_from_row_digests, row_digest_cell, row_digest_finish, ROW_DIGEST_SEED,
        };
        let (cols, rows) = (self.cols, self.rows);
        let total = cols * rows;
        let need_fg = total * 4;
        plane.cols = cols;
        plane.rows = rows;
        plane.has_hi = false;
        if plane.fg.len() != need_fg {
            plane.fg.resize(need_fg, 0);
        }
        if plane.row_digests.len() != rows {
            plane.row_digests.resize(rows, 0);
        }
        let _ = self.export_depth_scale.take();
        let mut emitted = 0usize;
        // Neighbouring cells mostly share a glyph: the id of the last one
        // interned spares the table lookup. Only `intern` can renumber the
        // table, and it refreshes this pair whenever it is called.
        let (mut last_ch, mut last_id) = (' ', 0u16);
        for y in 0..rows {
            let row_start = y * cols;
            let row_end = row_start + cols;
            let mut row_h = ROW_DIGEST_SEED;
            let mut row_count = 0usize;
            let mut i = row_start;
            while i < row_end {
                let w_idx = i >> 6;
                let bit_lo = i & 63;
                let take_bits = (64 - bit_lo).min(row_end - i);
                let mask: u64 = if take_bits == 64 {
                    u64::MAX
                } else {
                    ((1u64 << take_bits) - 1) << bit_lo
                };
                let mut chunk = self.drawn[w_idx] & mask;
                self.drawn[w_idx] &= !mask;
                if chunk == 0 {
                    plane.fg[i * 4..(i + take_bits) * 4].fill(0);
                } else if chunk == mask {
                    // Dense fast path: all cells in this chunk are drawn — straight
                    // loop with sequential writes and zero trailing_zeros() overhead.
                    for k in 0..take_bits {
                        let cell_i = i + k;
                        self.depth[cell_i] = f32::INFINITY;
                        let Mark { ch, color } = self.marks[cell_i];
                        let off = cell_i * 4;
                        if SKIP_BLANK && ch == ' ' && color == (0, 0, 0) {
                            plane.fg[off..off + 4].fill(0);
                            continue;
                        }
                        let id = if ch == last_ch {
                            last_id
                        } else {
                            last_id = if ch == ' ' { 0u16 } else { table.intern(ch, 1) };
                            last_ch = ch;
                            last_id
                        };
                        plane.fg[off..off + 4].copy_from_slice(&[color.0, color.1, color.2, (id & 0xff) as u8]);
                        if id >= 256 {
                            if !plane.has_hi {
                                if plane.hi.len() != total {
                                    plane.hi.resize(total, 0);
                                } else {
                                    plane.hi.fill(0);
                                }
                                plane.has_hi = true;
                            }
                            plane.hi[cell_i] = ((id >> 8) as u8) << 1;
                        }
                        if id != 0 || color != (0, 0, 0) {
                            row_h = row_digest_cell(row_h, cell_i - row_start, color.0, color.1, color.2, id);
                            row_count += 1;
                        }
                    }
                } else {
                    plane.fg[i * 4..(i + take_bits) * 4].fill(0);
                    let word_base = w_idx << 6;
                    while chunk != 0 {
                        let cell_i = word_base + chunk.trailing_zeros() as usize;
                        chunk &= chunk - 1;
                        self.depth[cell_i] = f32::INFINITY;
                        let Mark { ch, color } = self.marks[cell_i];
                        if SKIP_BLANK && ch == ' ' && color == (0, 0, 0) {
                            continue;
                        }
                        let id = if ch == last_ch {
                            last_id
                        } else {
                            last_id = if ch == ' ' { 0u16 } else { table.intern(ch, 1) };
                            last_ch = ch;
                            last_id
                        };
                        let off = cell_i * 4;
                        plane.fg[off..off + 4].copy_from_slice(&[color.0, color.1, color.2, (id & 0xff) as u8]);
                        if id >= 256 {
                            if !plane.has_hi {
                                if plane.hi.len() != total {
                                    plane.hi.resize(total, 0);
                                } else {
                                    plane.hi.fill(0);
                                }
                                plane.has_hi = true;
                            }
                            plane.hi[cell_i] = ((id >> 8) as u8) << 1;
                        }
                        if id != 0 || color != (0, 0, 0) {
                            row_h = row_digest_cell(row_h, cell_i - row_start, color.0, color.1, color.2, id);
                            row_count += 1;
                        }
                    }
                }
                i += take_bits;
            }
            plane.row_digests[y] = row_digest_finish(row_h, row_count);
            emitted += row_count;
        }
        plane.glyph_epoch = table.epoch();
        plane.glyph_count = table.len();
        if PRINT {
            plane_print_from_row_digests(&plane.row_digests, emitted, table.epoch())
        } else {
            0
        }
    }
    fn drain<const PRINT: bool, const SKIP_BLANK: bool>(&mut self, out: &mut Vec<DirectCell>) -> u64 {
        out.clear();
        let mut print = if PRINT { FRAME_PRINT_SEED } else { 0 };
        // Cells come out in order, so the row only ever moves forward: no
        // division per cell.
        let cols = self.cols.max(1);
        let total = self.cols * self.rows;
        let (mut y, mut row) = (0usize, 0usize);
        let depth_scale = self.export_depth_scale.take();
        for (word, bits) in self.drawn.iter_mut().enumerate() {
            let mut left = std::mem::take(bits);
            if left == 0 {
                continue;
            }
            let base = word * 64;
            if left == u64::MAX && base + 64 <= total {
                // Dense fast path: all 64 cells drawn — straight loop without
                // trailing_zeros() bit-clearing overhead.
                for bit in 0..64 {
                    let i = base + bit;
                    let z = std::mem::replace(&mut self.depth[i], f32::INFINITY);
                    let Mark { ch, color } = self.marks[i];
                    if SKIP_BLANK && ch == ' ' && color == (0, 0, 0) {
                        continue;
                    }
                    if i - row >= cols {
                        y = i / cols;
                        row = y * cols;
                    }
                    let cell = if let Some(scale) = depth_scale {
                        DirectCell::new(i - row, y, ch, color, None, 1 | crate::horizon_gpu::depth_attrs_with_scale(z, scale))
                    } else {
                        DirectCell::styled(i - row, y, ch, color, 1)
                    };
                    if PRINT { print = frame_print_cell(print, &cell); }
                    out.push(cell);
                }
                continue;
            }
            while left != 0 {
                let i = base + left.trailing_zeros() as usize;
                left &= left - 1;
                let z = std::mem::replace(&mut self.depth[i], f32::INFINITY);
                let Mark { ch, color } = self.marks[i];
                if SKIP_BLANK && ch == ' ' && color == (0, 0, 0) {
                    continue;
                }
                if i - row >= cols {
                    y = i / cols;
                    row = y * cols;
                }
                let cell = if let Some(scale) = depth_scale {
                    DirectCell::new(i - row, y, ch, color, None, 1 | crate::horizon_gpu::depth_attrs_with_scale(z, scale))
                } else {
                    DirectCell::styled(i - row, y, ch, color, 1)
                };
                if PRINT { print = frame_print_cell(print, &cell); }
                out.push(cell);
            }
        }
        if PRINT { frame_print_finish(print, out.len()) } else { 0 }
    }
    #[cfg(test)]
    pub(crate) fn finish(mut self, out: &mut Vec<DirectCell>) {
        self.recycle(out);
    }
    /// Light thrown on what is already drawn in `x0..x1` by `y0..y1`: each
    /// cell brightens by `k(x, y)` (0 leaves it, 1 makes it glow), keeping
    /// its hue. Empty and blank cells stay dark.
    pub(crate) fn lift(&mut self, (x0, x1): (usize, usize), (y0, y1): (usize, usize), mut k: impl FnMut(usize, usize) -> f32) {
        for y in y0..y1.min(self.rows) {
            for x in x0..x1.min(self.cols) {
                let i = y * self.cols + x;
                if (self.drawn[i / 64] >> (i % 64)) & 1 == 0 {
                    continue;
                }
                let m = &mut self.marks[i];
                if m.ch == ' ' {
                    continue;
                }
                let a = k(x, y).min(1.);
                if a <= 0.01 {
                    continue;
                }
                // Dim cells gain most, so a faint fill shows its colour too.
                let peak = m.color.0.max(m.color.1).max(m.color.2).max(1) as f32;
                let gain = (1. + a * 4.).max(a * 170. / peak);
                let up = |v: u8| {
                    let v = (v as f32 * gain).min(255.);
                    (v + (255. - v) * a * 0.45) as u8
                };
                m.color = (up(m.color.0), up(m.color.1), up(m.color.2));
            }
        }
    }
    pub(crate) fn dot(&mut self, x: i32, y: i32, z: f32, ch: char, color: (u8, u8, u8)) {
        if x < 0 || y < 0 || x as usize >= self.cols || y as usize >= self.rows {
            return;
        }
        let i = y as usize * self.cols + x as usize;
        if z < self.depth[i] && !self.occluded_index(i) {
            self.depth[i] = z;
            self.drawn[i / 64] |= 1 << (i % 64);
            self.marks[i] = Mark { ch, color };
        }
    }

    pub(crate) fn line(
        &mut self,
        a: (f32, f32),
        b: (f32, f32),
        z: f32,
        color: (u8, u8, u8),
        ring: bool,
    ) {
        self.line_with_glyph(a, b, z, color, ring, None);
    }
    pub(crate) fn line_with_glyph(
        &mut self,
        a: (f32, f32),
        b: (f32, f32),
        z: f32,
        color: (u8, u8, u8),
        ring: bool,
        glyph: Option<char>,
    ) {
        if self.cols == 0 || self.rows == 0 || ![a.0, a.1, b.0, b.1].iter().all(|v| v.is_finite()) {
            return;
        }
        // Clip before walking: near geometry can project far beyond the viewport.
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let (lo, hi) = clip_span(a, (dx, dy), self.cols as f32 - 1., self.rows as f32 - 1.);
        if lo > hi {
            return;
        }
        let start = (a.0 + dx * lo, a.1 + dy * lo);
        let end = (a.0 + dx * hi, a.1 + dy * hi);
        let (cdx, cdy) = (end.0 - start.0, end.1 - start.1);
        let steps = cei_nonneg(cdx.abs().max(cdy.abs())).max(1);
        let ch = match glyph {
            Some(ch) => ch,
            None if ring => {
                if dy.abs() < dx.abs() * 0.35 {
                    '='
                } else if dx.abs() < dy.abs() * 0.35 {
                    '|'
                } else if dx * dy > 0. {
                    '\\'
                } else {
                    '/'
                }
            }
            None => '.',
        };
        let mark = Mark { ch, color };
        let x0 = nearest(start.0).min(self.cols - 1);
        let y0 = nearest(start.1).min(self.rows - 1);
        let x1 = nearest(start.0 + cdx).min(self.cols - 1);
        let y1 = nearest(start.1 + cdy).min(self.rows - 1);
        // Fast path 1: single-cell or 1-step segment (zero divisions, zero loop).
        if (x0 == x1 && y0 == y1) || steps == 1 {
            let idx0 = y0 * self.cols + x0;
            if z < self.depth[idx0] && !self.occluded_index(idx0) {
                self.depth[idx0] = z;
                self.drawn[idx0 >> 6] |= 1 << (idx0 & 63);
                self.marks[idx0] = mark;
            }
            if (x1, y1) != (x0, y0) {
                let idx1 = y1 * self.cols + x1;
                if z < self.depth[idx1] && !self.occluded_index(idx1) {
                    self.depth[idx1] = z;
                    self.drawn[idx1 >> 6] |= 1 << (idx1 & 63);
                    self.marks[idx1] = mark;
                }
            }
            return;
        }
        // Fast path 2: horizontal span on one row where step size is strictly < 1 cell.
        if y0 == y1 && steps <= 4096 && (steps as f32 - cdx.abs()) > 0.01 {
            let (xa, xb) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
            let row = y0 * self.cols;
            if self.mask.is_none() {
                for index in (row + xa)..=(row + xb) {
                    if z < self.depth[index] {
                        self.depth[index] = z;
                        self.drawn[index >> 6] |= 1 << (index & 63);
                        self.marks[index] = mark;
                    }
                }
            } else {
                for index in (row + xa)..=(row + xb) {
                    if z < self.depth[index] && !self.occluded_index(index) {
                        self.depth[index] = z;
                        self.drawn[index >> 6] |= 1 << (index & 63);
                        self.marks[index] = mark;
                    }
                }
            }
            return;
        }
        // Fast path 3: vertical span in one column where step size is strictly < 1 cell.
        if x0 == x1 && steps <= 4096 && (steps as f32 - cdy.abs()) > 0.01 {
            let (ya, yb) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
            let mut index = ya * self.cols + x0;
            if self.mask.is_none() {
                for _ in ya..=yb {
                    if z < self.depth[index] {
                        self.depth[index] = z;
                        self.drawn[index >> 6] |= 1 << (index & 63);
                        self.marks[index] = mark;
                    }
                    index += self.cols;
                }
            } else {
                for _ in ya..=yb {
                    if z < self.depth[index] && !self.occluded_index(index) {
                        self.depth[index] = z;
                        self.drawn[index >> 6] |= 1 << (index & 63);
                        self.marks[index] = mark;
                    }
                    index += self.cols;
                }
            }
            return;
        }
        if self.mask.is_none() {
            for i in 0..=steps {
                let t = i as f32 / steps as f32;
                let x = nearest(start.0 + cdx * t).min(self.cols - 1);
                let y = nearest(start.1 + cdy * t).min(self.rows - 1);
                let index = y * self.cols + x;
                if z < self.depth[index] {
                    self.depth[index] = z;
                    self.drawn[index >> 6] |= 1 << (index & 63);
                    self.marks[index] = mark;
                }
            }
        } else {
            for i in 0..=steps {
                let t = i as f32 / steps as f32;
                let x = nearest(start.0 + cdx * t).min(self.cols - 1);
                let y = nearest(start.1 + cdy * t).min(self.rows - 1);
                let index = y * self.cols + x;
                if z < self.depth[index] && !self.occluded_index(index) {
                    self.depth[index] = z;
                    self.drawn[index >> 6] |= 1 << (index & 63);
                    self.marks[index] = mark;
                }
            }
        }
    }
    #[cfg(test)]
    pub(crate) fn line_with_glyph_reference(
        &mut self,
        a: (f32, f32),
        b: (f32, f32),
        z: f32,
        color: (u8, u8, u8),
        ring: bool,
        glyph: Option<char>,
    ) {
        if ![a.0, a.1, b.0, b.1].iter().all(|v| v.is_finite()) {
            return;
        }
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let (lo, hi) = clip_span(a, (dx, dy), self.cols as f32 - 1., self.rows as f32 - 1.);
        if lo > hi {
            return;
        }
        let start = (a.0 + dx * lo, a.1 + dy * lo);
        let end = (a.0 + dx * hi, a.1 + dy * hi);
        let steps = ((end.0 - start.0).abs().max((end.1 - start.1).abs()).ceil() as usize).max(1);
        let ch = if ring {
            if dy.abs() < dx.abs() * 0.35 {
                '='
            } else if dx.abs() < dy.abs() * 0.35 {
                '|'
            } else if dx * dy > 0. {
                '\\'
            } else {
                '/'
            }
        } else {
            '.'
        };
        let ch = glyph.unwrap_or(ch);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let x = nearest(start.0 + (end.0 - start.0) * t).min(self.cols - 1);
            let y = nearest(start.1 + (end.1 - start.1) * t).min(self.rows - 1);
            let index = y * self.cols + x;
            if z < self.depth[index] && !self.occluded_index(index) {
                self.depth[index] = z;
                self.drawn[index / 64] |= 1 << (index % 64);
                self.marks[index] = Mark { ch, color };
            }
        }
    }
}
pub fn run(
    cols: usize,
    rows: usize,
    aspect: f32,
    pointer: Arc<PointerState>,
    snapshot: Arc<Mutex<Vec<DirectCell>>>,
    generation: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    wakeup: Arc<FrameWakeup>,
) -> anyhow::Result<()> {
    let sound = crate::AudioState::start(true);
    let mut tunnel = Tunnel::new();
    let mut cells = vec![];
    let mut last = Instant::now();
    let mut seen = false;
    let mut rest = crate::fps_governor::Rest::new();
    while !stop.load(Ordering::Acquire) {
        if crate::occlusion::hidden() {
            crate::occlusion::wait_while_hidden(&stop);
            if stop.load(Ordering::Acquire) {
                break;
            }
            last = Instant::now();
        }
        let begin = Instant::now();
        let dt = (begin - last).as_secs_f32();
        last = begin;
        crate::fps_governor::note_tick();
        let input = Sound::sample(&sound);
        if !seen && (input.bass > 0.03 || input.treble > 0.03) {
            eprintln!("ASCII tunnel: spectral audio received");
            seen = true;
        }
        let point = pointer.sample();
        tunnel.step(dt, point, input);
        tunnel.draw(cols, rows, aspect, &mut cells);
        {
            let mut slot = snapshot.lock().unwrap();
            if stop.load(Ordering::Acquire) {
                break;
            }
            std::mem::swap(&mut *slot, &mut cells);
            generation.fetch_add(1, Ordering::Release);
            wakeup.notify()?;
        }
        let cap = crate::max_fps().unwrap_or(60.).clamp(1., 240.);
        let over = crate::occlusion::current_cursor_over_window(point);
        let period = Duration::from_secs_f64(1. / rest.ceiling(begin, point, input.bass, input.treble, crate::occlusion::current_covered(), over, cap));
        if let Some(left) = period.checked_sub(begin.elapsed()) {
            std::thread::sleep(left);
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_unique_ascii_geometry_and_motion() {
        for (cols, rows) in [(1, 1), (17, 13), (174, 50), (310, 96)] {
            let mut t = Tunnel::new();
            let (mut a, mut b) = (vec![], vec![]);
            t.draw(cols, rows, 1.75, &mut a);
            for _ in 0..40 {
                t.step(0.016, Some((1., 0.)), Sound::default());
            }
            t.draw(cols, rows, 1.75, &mut b);
            assert!(b.iter().all(|c| c.x_usize() < cols
                && c.y_usize() < rows
                && (c.ch.is_ascii() || matches!(c.ch, '▬' | '▌'))
                && c.background().is_none()));
            let mut keys = b.iter().map(|c| (c.x, c.y)).collect::<Vec<_>>();
            keys.sort();
            keys.dedup();
            assert_eq!(keys.len(), b.len());
            if cols > 17 {
                assert_ne!(a, b);
                assert!(b.len() > 100);
            }
        }
    }
    #[test]
    fn audio_populates_without_speed_changes_and_returns() {
        let (mut a, mut b) = (Tunnel::new(), Tunnel::new());
        for _ in 0..30 {
            a.step(0.02, None, Sound::default());
            b.step(
                0.02,
                None,
                Sound {
                    bass: 1.,
                    treble: 1.,
                },
            );
        }
        assert_eq!(a.travel, b.travel);
        assert!(a.sparks.is_empty() && !b.sparks.is_empty());
        assert!(b.sound.treble > 0.9);
        for _ in 0..100 {
            b.step(0.05, None, Sound::default());
        }
        assert!(b.sound.bass < 0.001);
    }
    #[test]
    fn a_bike_that_touches_a_trail_derezzes_and_none_ride_through_one() {
        let mut tunnel = Tunnel::new();
        let mut crashes = 0;
        let mut seen = [(0.0_f32, 0_u32); BIKES as usize];
        let frames = 30 * 600;
        for _ in 0..frames {
            tunnel.step(1. / 30., None, Sound::default());
            for bike in 0..BIKES as usize {
                if let Some(c) = tunnel.crashes[bike] {
                    if (c.at, c.run) != seen[bike] {
                        seen[bike] = (c.at, c.run);
                        crashes += 1;
                    }
                }
            }
            for bike in 0..BIKES {
                let Some(r) = tunnel.rider(bike) else { continue };
                if r.age < BIKE_SAFE_AGE {
                    continue;
                }
                let at = tunnel.travel + r.z;
                for other in (0..BIKES).filter(|&o| o != bike) {
                    let Some(o) = tunnel.rider(other) else { continue };
                    if r.z <= o.z && r.z >= (o.z - TRAIL_LENGTH).max(0.65) {
                        let gap = (bike_route(r.seed, at) - bike_route(o.seed, at)).abs();
                        assert!(gap >= TRAIL_TOUCH, "bike {bike} rode through a trail");
                    }
                }
            }
        }
        eprintln!("CRASHES {crashes} in 10 minutes");
        assert!((10..=150).contains(&crashes), "{crashes}");
    }

    #[test]
    fn a_crash_bursts_and_clears() {
        let mut tunnel = Tunnel::new();
        tunnel.crashes[0] = Some(Crash { run: 0, seed: 1, at: 2., head: 12., tail: 2., x: 1.1 });
        let shards = |tunnel: &Tunnel| {
            let mut cells = vec![];
            tunnel.draw(300, 90, 1.75, &mut cells);
            cells.iter().filter(|c| matches!(c.ch, '#' | '*' | '+')).count()
        };
        tunnel.time = 2.2;
        assert!(shards(&tunnel) > 10);
        assert!(tunnel.rider(0).is_none(), "the crashed bike must be gone");
        tunnel.time = 2.1 + CRASH_TIME;
        assert_eq!(shards(&tunnel), 0);
    }

    #[test]
    fn the_visible_hand_over_only_leaves_out_black_blanks() {
        let mut seed = 7u32;
        let mut next = move |n: u32| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) % n
        };
        for (cols, rows) in [(1, 9), (7, 5), (63, 4), (64, 3), (65, 7), (936, 279)] {
            let (mut a, mut b, mut c) = (Raster::new(cols, rows), Raster::new(cols, rows), Raster::new(cols, rows));
            let (mut fast, mut slow, mut visible) = (vec![], vec![], vec![]);
            for _ in 0..20 {
                for _ in 0..next((cols * rows) as u32 / 2 + 2) {
                    let (x, y) = (next(cols as u32 + 2) as i32 - 1, next(rows as u32 + 2) as i32 - 1);
                    let (z, ch) = (next(9) as f32, [' ', 'a', '█'][next(3) as usize]);
                    let color = [(0, 0, 0), (1, 2, 3)][next(2) as usize];
                    for r in [&mut a, &mut b, &mut c] {
                        r.dot(x, y, z, ch, color);
                    }
                }
                a.recycle(&mut fast);
                b.recycle(&mut slow);
                c.recycle_visible(&mut visible);
                assert_eq!(fast, slow);
                slow.retain(|cell| !(cell.ch == ' ' && cell.color == (0, 0, 0)));
                assert_eq!(visible, slow);
            }
        }
    }

    #[test]
    fn trivial_accept_and_reject_clip_like_the_general_case() {
        let mut seed = 99u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) as f32 / 16777216.
        };
        for i in 0..2_000_000 {
            let extent = [1., 10., 100., 1000.][i & 3];
            let a = ((next() * 320. - 10.) * extent, (next() * 110. - 10.) * extent);
            let b = ((next() * 320. - 10.) * extent, (next() * 110. - 10.) * extent);
            let d = (b.0 - a.0, b.1 - a.1);
            let general = clip_span_general(a, d, 299., 89.);
            let fast = clip_span(a, d, 299., 89.);
            assert!(fast == general || (fast.0 > fast.1 && general.0 > general.1), "{a:?} {b:?} {fast:?} {general:?}");
        }
    }

    #[test]
    fn nonfinite_or_overflowing_segments_keep_the_general_arithmetic() {
        let values = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX, -f32::MAX, 0., 1.];
        for x in values {
            for y in values {
                for (a, b) in [((x, y), (1., 2.)), ((1., 2.), (x, y)), ((x, -y), (-x, y))] {
                    let d = (b.0 - a.0, b.1 - a.1);
                    let fast = clip_span(a, d, 299., 89.);
                    let general = clip_span_general(a, d, 299., 89.);
                    assert!(fast == general || (fast.0 > fast.1 && general.0 > general.1), "{a:?} {b:?}: {fast:?} {general:?}");
                }
            }
        }
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut r = Raster::new(8, 8);
            for (a, b) in [((bad, 0.), (1., 1.)), ((1., 1.), (0., bad))] {
                r.line_with_glyph(a, b, 1., (1, 2, 3), false, None);
            }
            let mut out = vec![];
            r.recycle(&mut out);
            assert!(out.is_empty());
        }
    }

    #[test]
    fn a_masked_raster_keeps_exactly_the_visible_cells() {
        let mut seed = 11u32;
        let mut next = move |n: u32| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) % n
        };
        let (cols, rows) = (97, 41);
        let mask = std::sync::Arc::new(crate::occlusion::VisibleMask::from_rects(cols, rows, &[[0.1, 0.0, 0.3, 0.6], [0.6, 0.5, 0.4, 0.5]], 1));
        let (mut plain, mut culled) = (Raster::new(cols, rows), Raster::new(cols, rows));
        culled.set_mask(Some(mask.clone()));
        assert!(culled.mask().is_some());
        for frame in 0..10 {
            for _ in 0..3000 {
                let (x, y) = (next(cols as u32 + 4) as i32 - 2, next(rows as u32 + 4) as i32 - 2);
                let (z, ch) = (next(50) as f32, char::from(33 + next(90) as u8));
                plain.dot(x, y, z, ch, (1, 2, 3));
                culled.dot(x, y, z, ch, (1, 2, 3));
                if next(10) == 0 {
                    let (a, b) = ((next(120) as f32 - 10., next(50) as f32 - 5.), (next(120) as f32 - 10., next(50) as f32 - 5.));
                    plain.line(a, b, z, (4, 5, 6), true);
                    culled.line(a, b, z, (4, 5, 6), true);
                }
            }
            for y in 0..rows {
                for x in 0..cols {
                    assert_eq!(culled.hidden(x, y, f32::INFINITY), !mask.visible(x, y) || plain.hidden(x, y, f32::INFINITY));
                }
            }
            let (mut a, mut b) = (vec![], vec![]);
            plain.recycle(&mut a);
            culled.recycle(&mut b);
            a.retain(|c| mask.visible(c.x_usize(), c.y_usize()));
            assert_eq!(a, b, "frame {frame}");
        }
        // A mask for another grid is ignored rather than misread.
        culled.set_mask(Some(std::sync::Arc::new(crate::occlusion::VisibleMask::from_rects(10, 10, &[], 0))));
        assert!(culled.mask().is_none());
    }

    #[test]
    fn nearest_rounds_like_round() {
        for i in 0..2_000_000u32 {
            let v = i as f32 * 0.00131;
            assert_eq!(nearest(v), v.round() as usize, "{v}");
        }
        for v in [-0.0, -0.3, 0.5, 0.49999997, 1.5, 2.5, 4095.5] {
            assert_eq!(nearest(v), v.round().max(0.) as usize, "{v}");
        }
    }

    #[test]
    fn a_reused_raster_matches_a_fresh_one_cell_for_cell() {
        let mut reused = Raster::new(97, 41);
        let mut seed = 7u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 8
        };
        for frame in 0..50 {
            let mut fresh = Raster::new(97, 41);
            for _ in 0..600 + frame * 40 {
                let (x, y) = ((next() % 110) as i32 - 6, (next() % 50) as i32 - 4);
                let (z, ch) = ((next() % 100) as f32, char::from(33 + (next() % 90) as u8));
                reused.dot(x, y, z, ch, (1, 2, 3));
                fresh.dot(x, y, z, ch, (1, 2, 3));
            }
            let (mut a, mut b) = (vec![], vec![]);
            reused.recycle(&mut a);
            fresh.finish(&mut b);
            assert_eq!(a, b, "frame {frame}");
            assert!(a.windows(2).all(|p| (p[0].y, p[0].x) < (p[1].y, p[1].x)));
        }
        assert!(reused.drawn.iter().all(|w| *w == 0));
    }

    #[test]
    fn a_route_holds_its_lane_and_turns_smoothly() {
        for seed in 0..20 {
            let mut held = 0;
            let mut last = bike_route(seed, 0.);
            for i in 1..4000 {
                let x = bike_route(seed, i as f32 * 0.05);
                assert!((x - last).abs() < 0.12, "seed {seed} at {i}");
                assert!(x.abs() <= 2.2);
                held += (x == last) as usize;
                last = x;
            }
            assert!(held > 1800, "seed {seed}: {held}");
        }
    }

    #[test]
    fn a_laid_trail_stays_where_the_bike_passed() {
        let mut tunnel = Tunnel::new();
        tunnel.travel = 40.;
        let points = tunnel.trail(7, 1.95, 3., 15., 300, 90, 1.75);
        assert_eq!(points.len(), 25);
        // The same stretch of tunnel, a little further along the ride: only
        // the depth changed, the route under it did not.
        for z in [3., 8., 14.] {
            let before = bike_route(7, tunnel.travel + z);
            tunnel.travel += 2.;
            assert_eq!(before, bike_route(7, tunnel.travel + z - 2.));
            tunnel.travel -= 2.;
        }
        let expected = tunnel.project(bike_route(7, 43.), 1.95, 3., 300, 90, 1.75);
        assert_eq!(points[0], expected);
    }

    #[test]
    fn perspective_and_clipping_are_finite() {
        let t = Tunnel::new();
        let near = t.project(3.2, 0., 2., 174, 50, 1.75);
        let far = t.project(3.2, 0., 30., 174, 50, 1.75);
        assert!((near.0 - 87.).abs() > (far.0 - 87.).abs());
        let mut r = Raster::new(10, 10);
        r.line((-1e9, 5.), (1e9, 5.), 1., (1, 2, 3), true);
        assert!(r.drawn.iter().map(|w| w.count_ones()).sum::<u32>() <= 10);
    }

    #[test]
    fn line_fast_paths_paint_the_exact_same_cells_and_depths() {
        let (cols, rows) = (173, 59);
        let mask = std::sync::Arc::new(crate::occlusion::VisibleMask::from_rects(
            cols,
            rows,
            &[[0.15, 0.2, 0.3, 0.5]],
            1,
        ));
        for masked in [false, true] {
            let mut fast = Raster::new(cols, rows);
            let mut slow = Raster::new(cols, rows);
            if masked {
                fast.set_mask(Some(mask.clone()));
                slow.set_mask(Some(mask.clone()));
            }
            let mut s = 0x1234_5678u32;
            let mut next = || {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                (s >> 8) as f32 / 16777216.
            };
            for k in 0..1500 {
                let (a, b) = match k % 5 {
                    // Single-cell / tiny window segments.
                    0 => {
                        let x = next() * 190. - 10.;
                        let y = next() * 75. - 8.;
                        ((x, y), (x + (next() - 0.5) * 0.8, y + (next() - 0.5) * 0.4))
                    }
                    // Horizontal spans (including exact-integer lengths and off-screen clips).
                    1 => {
                        let y = next() * 70. - 5.;
                        let x0 = next() * 210. - 20.;
                        let x1 = if k % 15 == 1 { x0 + 7. } else { next() * 210. - 20. };
                        ((x0, y), (x1, y + (next() - 0.5) * 0.08))
                    }
                    // Vertical spans.
                    2 => {
                        let x = next() * 200. - 15.;
                        let y0 = next() * 80. - 10.;
                        let y1 = if k % 15 == 2 { y0 + 9. } else { next() * 80. - 10. };
                        ((x, y0), (x + (next() - 0.5) * 0.08, y1))
                    }
                    // Zero-length points.
                    3 => {
                        let p = (next() * 173., next() * 59.);
                        (p, p)
                    }
                    // General diagonal segments.
                    _ => (
                        (next() * 220. - 25., next() * 90. - 15.),
                        (next() * 220. - 25., next() * 90. - 15.),
                    ),
                };
                let z = 0.5 + next() * 40.;
                let color = ((k * 37) as u8, (k * 91) as u8, (k * 17) as u8);
                let ring = k % 2 == 0;
                let glyph = [None, Some('▬'), Some('▌')][k % 3];
                fast.line_with_glyph(a, b, z, color, ring, glyph);
                slow.line_with_glyph_reference(a, b, z, color, ring, glyph);
            }
            assert_eq!(fast.depth, slow.depth, "masked={masked} depth");
            let (mut a, mut b) = (vec![], vec![]);
            fast.recycle(&mut a);
            slow.recycle(&mut b);
            assert_eq!(a, b, "masked={masked} cells");
        }
    }
}
