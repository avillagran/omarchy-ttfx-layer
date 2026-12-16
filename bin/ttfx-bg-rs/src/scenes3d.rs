//! Solid 3D scenes on the cell raster: a perspective camera, a depth-tested
//! triangle and sphere rasterizer, and shading by glyph density.
//!
//! - `event-horizon`: a black hole whose accretion disk is bent over and under
//!   the shadow by a point-lens model, with jets, a lensed sky and stars torn
//!   apart into streams that join the disk.
//! - `supernova`: a star that pulses, collapses, explodes into a filamentary
//!   shell with a pulsar, and is reborn from the gas.
//! - `solar-system`: one planet per CPU core (speed, size and heat follow its
//!   load), an asteroid belt as dense as memory use and comets for swap.
//! - `abyss`: a lit sand floor with ripples and caustics, plankton, marine
//!   snow, kelp, boulders and a manta; the cursor is a lamp.
//! - `load-canyon`: CPU history as terrain flowing away from the camera, one
//!   ridge per core, flooded to the level of memory use.
//!
//! - `neon-avenue`, `packet-grid` and `silicon`: cyberpunk scenes, in `cyber`.
//!
//! All keep moving in silence; bass, treble, the cursor and, where named, the
//! machine's own load drive them.
use crate::{interactive_matrix::Sound, interactive_tunnel::Raster, neon_scenes::variant};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::f32::consts::{PI, TAU};

pub(crate) mod cyber;

type Color = (u8, u8, u8);
type V = [f32; 3];

// ---------------------------------------------------------------- vectors
fn add(a: V, b: V) -> V {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub(a: V, b: V) -> V {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn mul(a: V, k: f32) -> V {
    [a[0] * k, a[1] * k, a[2] * k]
}
fn dot(a: V, b: V) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V, b: V) -> V {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn len(a: V) -> f32 {
    dot(a, a).sqrt()
}
fn norm(a: V) -> V {
    let l = len(a);
    if l > 1e-9 {
        mul(a, 1. / l)
    } else {
        [0., 1., 0.]
    }
}
/// Rotation about the vertical axis.
fn yaw(p: V, a: f32) -> V {
    let (s, c) = a.sin_cos();
    [p[0] * c + p[2] * s, p[1], -p[0] * s + p[2] * c]
}
/// Rotation about the x axis.
fn tilt(p: V, a: f32) -> V {
    let (s, c) = a.sin_cos();
    [p[0], p[1] * c - p[2] * s, p[1] * s + p[2] * c]
}
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0., 1.);
    t * t * (3. - 2. * t)
}

// ----------------------------------------------------------------- colour
fn scale(c: Color, k: f32) -> Color {
    (
        (c.0 as f32 * k).clamp(0., 255.) as i32 as u8,
        (c.1 as f32 * k).clamp(0., 255.) as i32 as u8,
        (c.2 as f32 * k).clamp(0., 255.) as i32 as u8,
    )
}
#[inline]
fn mix(a: Color, b: Color, t: f32) -> Color {
    if t <= 0. {
        return a;
    }
    if t >= 1. {
        return b;
    }
    (
        (a.0 as f32 + (b.0 as f32 - a.0 as f32) * t) as i32 as u8,
        (a.1 as f32 + (b.1 as f32 - a.1 as f32) * t) as i32 as u8,
        (a.2 as f32 + (b.2 as f32 - a.2 as f32) * t) as i32 as u8,
    )
}
/// Piecewise-linear colour ramp over ascending stops.
fn grad(stops: &[(f32, Color)], t: f32) -> Color {
    if t <= stops[0].0 {
        return stops[0].1;
    }
    for w in stops.windows(2) {
        if t <= w[1].0 {
            return mix(w[0].1, w[1].1, (t - w[0].0) / (w[1].0 - w[0].0));
        }
    }
    stops[stops.len() - 1].1
}
/// Glyph density for a light level in [0, 1]. No ',' or ';': the preview
/// wire format reserves them.
fn ramp(l: f32) -> char {
    const R: [char; 10] = ['.', '·', ':', '-', '=', '+', '*', '#', '%', '@'];
    R[((l.clamp(0., 0.999)) * R.len() as f32) as usize]
}
/// Shade blocks for solid ground: smooth relief instead of letters.
fn block(l: f32) -> char {
    match l {
        l if l < 0.1 => '·',
        l if l < 0.2 => ':',
        l if l < 0.34 => '░',
        l if l < 0.55 => '▒',
        l if l < 0.8 => '▓',
        _ => '█',
    }
}
/// A point glyph that grows as it nears or brightens.
fn speck(l: f32) -> char {
    match l {
        l if l < 0.3 => '.',
        l if l < 0.55 => '·',
        l if l < 0.8 => '+',
        l if l < 1.05 => '*',
        _ => '✦',
    }
}

// ------------------------------------------------------------------ noise
fn hash3(x: i32, y: i32, z: i32) -> f32 {
    variant(
        (x as u32).wrapping_mul(73856093)
            ^ (y as u32).wrapping_mul(19349663)
            ^ (z as u32).wrapping_mul(83492791),
    )
}
/// `floor` without libm: on baseline x86-64 `f32::floor` is a function call,
/// and the rasterizer and the noise run it tens of thousands of times a frame.
fn flo(x: f32) -> f32 {
    let i = x as i32 as f32;
    if i > x {
        i - 1.
    } else {
        i
    }
}
/// `ceil` without libm, as `flo`.
fn cei(x: f32) -> f32 {
    let i = x as i32 as f32;
    if i < x {
        i + 1.
    } else {
        i
    }
}
fn s3(t: f32) -> f32 {
    t * t * (3. - 2. * t)
}
/// Trilinear value noise in [0, 1).
fn noise3(p: V) -> f32 {
    let (xi, yi, zi) = (flo(p[0]), flo(p[1]), flo(p[2]));
    let (fx, fy, fz) = (s3(p[0] - xi), s3(p[1] - yi), s3(p[2] - zi));
    let (x, y, z) = (xi as i32, yi as i32, zi as i32);
    let l = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let plane = |z: i32| {
        l(
            l(hash3(x, y, z), hash3(x + 1, y, z), fx),
            l(hash3(x, y + 1, z), hash3(x + 1, y + 1, z), fx),
            fy,
        )
    };
    l(plane(z), plane(z + 1), fz)
}
/// Value noise in [0, 1) whose lattice repeats every `period` cells in z.
fn noise2p(x: f32, z: f32, period: i32) -> f32 {
    let (xi, zi) = (flo(x), flo(z));
    let (fx, fz) = (s3(x - xi), s3(z - zi));
    let (x, z0) = (xi as i32, (zi as i32).rem_euclid(period));
    let z1 = (z0 + 1) % period;
    let h = |i: i32, j: i32| hash3(i, j, 7);
    let a = h(x, z0) + (h(x + 1, z0) - h(x, z0)) * fx;
    let b = h(x, z1) + (h(x + 1, z1) - h(x, z1)) * fx;
    a + (b - a) * fz
}

struct Rng(u32);
impl Rng {
    fn new() -> Self {
        Self(rand::random())
    }
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
        (self.0 >> 8) as f32 / 16777216.
    }
    fn signed(&mut self) -> f32 {
        self.next() * 2. - 1.
    }
    fn unit(&mut self) -> V {
        let z = self.signed();
        let a = self.next() * TAU;
        let r = (1. - z * z).max(0.).sqrt();
        [r * a.cos(), z, r * a.sin()]
    }
}

/// Rising edges of a smoothed level: a beat, not a loud passage.
#[derive(Default)]
struct Pulse {
    slow: f32,
    cool: f32,
}
impl Pulse {
    fn hit(&mut self, v: f32, dt: f32) -> Option<f32> {
        self.cool -= dt;
        let rise = v - self.slow;
        self.slow += (v - self.slow) * (1. - (-dt * 2.5).exp());
        (rise > 0.1 && v > 0.18 && self.cool <= 0.).then(|| {
            self.cool = 0.2;
            (rise * 2. + v * 0.4).min(1.5)
        })
    }
}

// ----------------------------------------------------------------- camera
const NEAR: f32 = 0.1;
#[derive(Clone, Copy)]
struct Cam {
    pos: V,
    right: V,
    up: V,
    fwd: V,
    /// Focal length in rows.
    f: f32,
    cx: f32,
    cy: f32,
    /// Cell height over cell width.
    aspect: f32,
}
impl Cam {
    fn look(pos: V, target: V, fov: f32, cols: usize, rows: usize, aspect: f32) -> Self {
        let fwd = norm(sub(target, pos));
        let right = norm(cross([0., 1., 0.], fwd));
        let up = cross(fwd, right);
        // Wide grids keep the vertical field; narrow ones keep the width.
        let wide = cols as f32 / (rows as f32 * aspect).max(1.);
        let f = rows as f32 * 0.5 / (fov * 0.5).tan() * (wide / 1.6).min(1.);
        Self {
            pos,
            right,
            up,
            fwd,
            f: f.max(1.),
            cx: cols as f32 * 0.5,
            cy: rows as f32 * 0.5,
            aspect,
        }
    }
    fn view(&self, p: V) -> V {
        let d = sub(p, self.pos);
        [dot(d, self.right), dot(d, self.up), dot(d, self.fwd)]
    }
    fn screen(&self, v: V) -> Option<(f32, f32, f32)> {
        (v[2] > NEAR).then(|| {
            (
                self.cx + v[0] / v[2] * self.f * self.aspect,
                self.cy - v[1] / v[2] * self.f,
                v[2],
            )
        })
    }
    fn project(&self, p: V) -> Option<(f32, f32, f32)> {
        self.screen(self.view(p))
    }
    /// Screen position of a direction at infinity.
    fn sky(&self, d: V) -> Option<(f32, f32)> {
        let v = [dot(d, self.right), dot(d, self.up), dot(d, self.fwd)];
        (v[2] > 0.02).then(|| {
            (
                self.cx + v[0] / v[2] * self.f * self.aspect,
                self.cy - v[1] / v[2] * self.f,
            )
        })
    }
    fn ray(&self, sx: f32, sy: f32) -> V {
        norm(add(
            self.fwd,
            add(
                mul(self.right, (sx - self.cx) / (self.f * self.aspect)),
                mul(self.up, (self.cy - sy) / self.f),
            ),
        ))
    }
}
/// A camera orbiting `target` at `dist`, `az` round and `el` above.
fn orbit(target: V, az: f32, el: f32, dist: f32) -> V {
    add(
        target,
        [dist * el.cos() * az.sin(), dist * el.sin(), -dist * el.cos() * az.cos()],
    )
}

/// A projected vertex: screen position, 1/depth and three attributes that are
/// interpolated across the triangle.
#[derive(Clone, Copy)]
struct Vx {
    x: f32,
    y: f32,
    w: f32,
    a: [f32; 3],
}

struct Canvas<'a> {
    r: &'a mut Raster,
    cols: usize,
    rows: usize,
    cam: Cam,
}
impl Canvas<'_> {
    fn dot(&mut self, x: f32, y: f32, z: f32, ch: char, c: Color) {
        if x >= 0. && y >= 0. && x < self.cols as f32 && y < self.rows as f32 {
            self.r.dot(x as i32, y as i32, z, ch, c);
        }
    }
    /// Whether `dot(x, y, z, ..)` would write the cell: on screen, nearer
    /// than what holds it and not under a window. Lets a caller skip the
    /// shading of a cell the dot would drop anyway.
    #[inline]
    fn shows(&self, x: f32, y: f32, z: f32) -> bool {
        x >= 0. && y >= 0. && x < self.cols as f32 && y < self.rows as f32 && !self.r.hidden(x as i32 as usize, y as i32 as usize, z)
    }
    fn point(&mut self, p: V, ch: char, c: Color) -> Option<(f32, f32, f32)> {
        let s = self.cam.project(p)?;
        self.dot(s.0, s.1, s.2, ch, c);
        Some(s)
    }
    /// A segment with one depth: keep segments short where depth matters.
    fn line(&mut self, a: V, b: V, ch: Option<char>, c: Color) {
        let (mut va, mut vb) = (self.cam.view(a), self.cam.view(b));
        if va[2] < NEAR && vb[2] < NEAR {
            return;
        }
        // Clip to the near plane.
        if va[2] < NEAR || vb[2] < NEAR {
            let t = (NEAR - va[2]) / (vb[2] - va[2]);
            let cut = add(va, mul(sub(vb, va), t));
            if va[2] < NEAR {
                va = cut;
            } else {
                vb = cut;
            }
            let push = |v: &mut V| v[2] = v[2].max(NEAR * 1.01);
            push(&mut va);
            push(&mut vb);
        }
        let (Some(sa), Some(sb)) = (self.cam.screen(va), self.cam.screen(vb)) else {
            return;
        };
        self.r.line_with_glyph(
            (sa.0 - 0.5, sa.1 - 0.5),
            (sb.0 - 0.5, sb.1 - 0.5),
            (sa.2 + sb.2) * 0.5,
            c,
            ch.is_none(),
            ch,
        );
    }
    fn vx(&self, p: V, a: [f32; 3]) -> Option<Vx> {
        let (x, y, z) = self.cam.project(p)?;
        Some(Vx { x, y, w: 1. / z, a })
    }
    /// Fills a triangle at cell centres. `paint` gets the interpolated
    /// attributes and the depth and returns the cell, or nothing to skip it.
    fn tri(&mut self, p: Vx, q: Vx, s: Vx, paint: &mut impl FnMut([f32; 3], f32) -> Option<(char, Color)>) {
        let area = (q.x - p.x) * (s.y - p.y) - (q.y - p.y) * (s.x - p.x);
        if !area.is_finite() || area.abs() < 1e-5 {
            return;
        }
        let inv = 1. / area;
        let lo_x = p.x.min(q.x).min(s.x).max(0.);
        let hi_x = p.x.max(q.x).max(s.x).min(self.cols as f32);
        let lo_y = p.y.min(q.y).min(s.y).max(0.);
        let hi_y = p.y.max(q.y).max(s.y).min(self.rows as f32);
        if lo_x >= hi_x || lo_y >= hi_y {
            return;
        }
        let (x0, x1) = (cei((lo_x - 0.5).max(0.)) as usize, (flo(hi_x - 0.5) as usize).min(self.cols - 1));
        let (y0, y1) = (cei((lo_y - 0.5).max(0.)) as usize, (flo(hi_y - 0.5) as usize).min(self.rows - 1));
        // Each weight is linear along a row, and so is everything blended
        // from them: per row, solve for the span where all three weights
        // are non-negative and set up depth and attributes as a + b·x, so a
        // cell costs a few multiply-adds and one division. A cell of slack
        // each side of the span leaves the exact test to decide.
        let (b0, b1) = ((q.y - s.y) * inv, (s.y - p.y) * inv);
        let b2 = -b0 - b1;
        // Precompute the 3 edge reciprocals once per triangle instead of
        // dividing 3 times per scanline.
        let inv_b0 = if b0.abs() >= 1e-12 { 1. / b0 } else { 0. };
        let inv_b1 = if b1.abs() >= 1e-12 { 1. / b1 } else { 0. };
        let inv_b2 = if b2.abs() >= 1e-12 { 1. / b2 } else { 0. };
        // 1/depth and the three attributes, blended by three weights.
        let attrs = |v: &Vx| [v.w, v.a[0], v.a[1], v.a[2]];
        let (ap, aq, as_) = (attrs(&p), attrs(&q), attrs(&s));
        let blend = |k0: f32, k1: f32, k2: f32| -> [f32; 4] { std::array::from_fn(|i| k0 * ap[i] + k1 * aq[i] + k2 * as_[i]) };
        let slope = blend(b0, b1, b2);
        for y in y0..=y1 {
            let py = y as f32 + 0.5;
            let a0 = (q.x * (s.y - py) - (q.y - py) * s.x) * inv;
            let a1 = (s.x * (p.y - py) - (s.y - py) * p.x) * inv;
            let a2 = 1. - a0 - a1;
            let (mut lo, mut hi) = (x0 as f32 + 0.5, x1 as f32 + 0.5);
            for (a, inv_b) in [(a0, inv_b0), (a1, inv_b1), (a2, inv_b2)] {
                if inv_b == 0. {
                    if a < -1e-4 {
                        hi = f32::MIN;
                    }
                } else if inv_b > 0. {
                    lo = lo.max((-1e-4 - a) * inv_b);
                } else {
                    hi = hi.min((-1e-4 - a) * inv_b);
                }
            }
            if !(lo <= hi) {
                continue;
            }
            // Tighten span slack to at most 1 cell each side while keeping the
            // exact per-cell edge test below authoritative (bit-exact).
            let xa = (flo(lo - 0.501) as i64).max(x0 as i64) as usize;
            let xb = (cei(hi - 0.499) as i64).min(x1 as i64);
            if xb < xa as i64 {
                continue;
            }
            let base = blend(a0, a1, a2);
            let row_off = self.r.row_offset(y);
            for x in xa..=xb as usize {
                let px = x as f32 + 0.5;
                let (w0, w1) = (a0 + b0 * px, a1 + b1 * px);
                if w0 < -1e-4 || w1 < -1e-4 || 1. - w0 - w1 < -1e-4 {
                    continue;
                }
                let w = base[0] + slope[0] * px;
                if w <= 0. {
                    continue;
                }
                let idx = row_off + x;
                // Skip the 1/w float division on clearly depth-rejected cells
                // while keeping the exact z < depth[idx] check authoritative.
                if w * self.r.depth_at(idx) <= 0.999999 {
                    continue;
                }
                let z = 1. / w;
                self.r.dot_if_visible(idx, z, || {
                    let at = [base[1] + slope[1] * px, base[2] + slope[2] * px, base[3] + slope[3] * px];
                    paint(at, z)
                });
            }
        }
    }
    /// Ray-traces a sphere over its screen bounds. `paint` gets the world hit
    /// point, the outward normal and the depth.
    fn sphere(&mut self, c: V, rad: f32, paint: &mut impl FnMut(V, V, f32) -> Option<(char, Color)>) {
        let v = self.cam.view(c);
        if v[2] <= rad + NEAR {
            return;
        }
        let Some((sx, sy, _)) = self.cam.screen(v) else {
            return;
        };
        // Off-axis spheres project to ellipses stretched outward: pad for it.
        let off = ((v[0] * v[0] + v[1] * v[1]).sqrt() / v[2]).min(2.);
        let sr = rad / (v[2] - rad).max(NEAR) * self.cam.f * (1.1 + off * 0.5) + 1.;
        let x0 = (sx - sr * self.cam.aspect).max(0.) as usize;
        let x1 = ((sx + sr * self.cam.aspect).max(0.) as usize).min(self.cols.saturating_sub(1));
        let y0 = (sy - sr).max(0.) as usize;
        let y1 = ((sy + sr).max(0.) as usize).min(self.rows.saturating_sub(1));
        if sx + sr * self.cam.aspect < 0. || sy + sr < 0. || x0 > x1 || y0 > y1 {
            return;
        }
        let oc = sub(self.cam.pos, c);
        let cc = dot(oc, oc) - rad * rad;
        for y in y0..=y1 {
            for x in x0..=x1 {
                if self.r.occluded(x, y) {
                    continue;
                }
                let d = self.cam.ray(x as f32 + 0.5, y as f32 + 0.5);
                let b = dot(oc, d);
                let h = b * b - cc;
                if h < 0. {
                    continue;
                }
                let t = -b - h.sqrt();
                if t < NEAR {
                    continue;
                }
                let hit = add(self.cam.pos, mul(d, t));
                let n = mul(sub(hit, c), 1. / rad);
                let depth = t * dot(d, self.cam.fwd);
                if let Some((ch, col)) = paint(hit, n, depth) {
                    self.r.dot(x as i32, y as i32, depth, ch, col);
                }
            }
        }
    }
    fn text(&mut self, x: i32, y: i32, z: f32, s: &str, c: Color) {
        for (i, ch) in s.chars().enumerate() {
            let ch = match ch {
                ',' => '·',
                ';' => ':',
                c => c,
            };
            if ch != ' ' {
                self.r.dot(x + i as i32, y, z, ch, c);
            }
        }
    }
    /// Text centred on a world point, in front of everything near it.
    fn label(&mut self, p: V, rise: f32, s: &str, c: Color) {
        if self.cols < 90 {
            return;
        }
        if let Some((x, y, z)) = self.cam.project(p) {
            let n = s.chars().count() as f32;
            self.text((x - n * 0.5) as i32, (y - rise) as i32, z - 0.5, s, c);
        }
    }
}

// ------------------------------------------------------------------- sky
struct Star {
    dir: V,
    mag: f32,
    phase: f32,
}
fn starfield(n: usize, rng: &mut Rng) -> Vec<Star> {
    (0..n)
        .map(|_| Star {
            dir: rng.unit(),
            mag: rng.next().powi(3),
            phase: rng.next() * TAU,
        })
        .collect()
}
fn draw_sky(cv: &mut Canvas, stars: &[Star], time: f32, treble: f32) {
    for s in stars {
        if let Some((x, y)) = cv.cam.sky(s.dir) {
            let tw = 0.65 + 0.35 * (time * (1.5 + s.mag * 3.) + s.phase).sin();
            let l = (0.25 + s.mag * 0.9) * tw + treble * s.mag * 0.6;
            cv.dot(x, y, 1e5, speck(l), scale((190, 205, 255), 0.35 + l * 0.7));
        }
    }
}
/// Radial streamers round a disc on screen, as round a star.
fn corona(cv: &mut Canvas, (cx, cy): (f32, f32), radius: f32, depth: f32, time: f32, color: Color, reach: f32, light: f32) {
    let aspect = cv.cam.aspect;
    let n = ((TAU * radius * aspect * 1.2) as usize + 24).min(3000);
    let steps = (radius * reach).ceil().max(2.) as usize * 2;
    for i in 0..n {
        let a = i as f32 / n as f32 * TAU;
        let streak = noise3([a.cos() * 2.5 + 9., a.sin() * 2.5, time * 0.3]) * 0.7 + noise3([a.cos() * 7., a.sin() * 7., time * 0.6]) * 0.3;
        let len = reach * (0.25 + streak * streak * 1.6);
        for k in 0..steps {
            let f = k as f32 / steps as f32;
            if f > len / reach {
                break;
            }
            let r = radius * (1.03 + f * reach);
            let l = light * (1. - f * reach / len).max(0.) * (0.5 + streak);
            if l < 0.06 {
                continue;
            }
            cv.dot(cx + a.cos() * r * aspect, cy + a.sin() * r, depth, if f < 0.08 { ramp(l) } else { speck(l * 0.8) }, scale(color, 0.25 + l * 0.8));
        }
    }
}
/// A ragged glow round a disc on screen: corona, photon ring.
fn halo(cv: &mut Canvas, (cx, cy): (f32, f32), radius: f32, depth: f32, time: f32, color: Color, layers: &[(f32, f32)], gate: f32) {
    if layers.is_empty() || cv.cols == 0 || cv.rows == 0 {
        return;
    }
    let aspect = cv.cam.aspect;
    let n = ((TAU * radius * aspect * 1.4) as usize + 24).min(4000);
    let mut sc = [(0f32, 0f32); 4000];
    for (i, slot) in sc[..n].iter_mut().enumerate() {
        let a = i as f32 / n as f32 * TAU;
        *slot = (a.sin(), a.cos());
    }
    let (cols_f, rows_f) = (cv.cols as f32, cv.rows as f32);
    for (li, &(reach, light)) in layers.iter().enumerate() {
        let z_noise = time * 0.35 + li as f32 * 1.7;
        if li == 0 {
            let r0 = radius * reach;
            let rx0 = r0 * aspect;
            for &(sa, ca) in &sc[..n] {
                let (px, py) = (cx + ca * rx0, cy + sa * r0);
                if !cv.shows(px, py, depth) {
                    continue;
                }
                let streak = noise3([ca * 3. + 9., sa * 3., z_noise]);
                if streak < gate {
                    continue;
                }
                let l = light * (0.6 + streak * 0.6);
                cv.r.dot(px as i32, py as i32, depth, ramp(l), scale(color, l));
            }
        } else {
            let li_scale = 0.25 * li as f32;
            let r_min = radius * reach;
            let r_max = radius * (reach + (1. - gate).max(0.) * li_scale);
            for &(sa, ca) in &sc[..n] {
                let (x_a, x_b) = (cx + ca * r_min * aspect, cx + ca * r_max * aspect);
                if x_a.max(x_b) < 0. || x_a.min(x_b) >= cols_f {
                    continue;
                }
                let (y_a, y_b) = (cy + sa * r_min, cy + sa * r_max);
                if y_a.max(y_b) < 0. || y_a.min(y_b) >= rows_f {
                    continue;
                }
                let streak = noise3([ca * 3. + 9., sa * 3., z_noise]);
                if streak < gate {
                    continue;
                }
                let r = radius * (reach + (streak - gate) * li_scale);
                let (px, py) = (cx + ca * r * aspect, cy + sa * r);
                if !cv.shows(px, py, depth) {
                    continue;
                }
                let l = light * (0.6 + streak * 0.6);
                cv.r.dot(px as i32, py as i32, depth, ramp(l), scale(color, l));
            }
        }
    }
}
#[cfg(test)]
fn halo_reference(cv: &mut Canvas, (cx, cy): (f32, f32), radius: f32, depth: f32, time: f32, color: Color, layers: &[(f32, f32)], gate: f32) {
    let aspect = cv.cam.aspect;
    let n = ((TAU * radius * aspect * 1.4) as usize + 24).min(4000);
    for (li, &(reach, light)) in layers.iter().enumerate() {
        for i in 0..n {
            let a = i as f32 / n as f32 * TAU;
            let streak = noise3([a.cos() * 3. + 9., a.sin() * 3., time * 0.35 + li as f32 * 1.7]);
            if streak < gate {
                continue;
            }
            let r = radius * (reach + (streak - gate) * 0.25 * li as f32);
            let l = light * (0.6 + streak * 0.6);
            cv.dot(cx + a.cos() * r * aspect, cy + a.sin() * r, depth, ramp(l), scale(color, l));
        }
    }
}

// --------------------------------------------------------------- machine
/// CPU per core, memory and swap from /proc, a few times a second. Where
/// /proc cannot be read a believable idle wobble stands in.
pub(crate) struct SysLoad {
    /// Smoothed load per core, 0 to 1, for drawing.
    cores: Vec<f32>,
    /// Latest measured load per core.
    target: Vec<f32>,
    total: f32,
    mem: f32,
    mem_total_gib: f32,
    swap: f32,
    loadavg: [f32; 3],
    prev: Vec<(u64, u64)>,
    clock: f32,
    ticks: u32,
    time: f32,
}
impl SysLoad {
    fn new() -> Self {
        let mut s = Self {
            cores: vec![],
            target: vec![],
            total: 0.,
            mem: 0.4,
            mem_total_gib: 16.,
            swap: 0.,
            loadavg: [0.; 3],
            prev: vec![],
            clock: 0.,
            ticks: 0,
            time: 0.,
        };
        s.sample();
        s.cores = s.target.clone();
        s
    }
    fn step(&mut self, dt: f32) -> bool {
        self.time += dt;
        self.clock += dt;
        let fresh = self.clock >= 0.25;
        if fresh {
            self.clock = 0.;
            self.sample();
        }
        if self.cores.len() != self.target.len() {
            self.cores = self.target.clone();
        }
        let k = 1. - (-dt * 6.).exp();
        for (c, t) in self.cores.iter_mut().zip(&self.target) {
            *c += (t - *c) * k;
        }
        self.total = if self.cores.is_empty() {
            0.
        } else {
            self.cores.iter().sum::<f32>() / self.cores.len() as f32
        };
        fresh
    }
    fn sample(&mut self) {
        self.ticks = self.ticks.wrapping_add(1);
        let stat = std::fs::read_to_string("/proc/stat").ok();
        let mut now = vec![];
        for line in stat.iter().flat_map(|s| s.lines()) {
            let Some(rest) = line.strip_prefix("cpu") else { break };
            if !rest.starts_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            let f: Vec<u64> = rest.split_whitespace().skip(1).take(8).filter_map(|v| v.parse().ok()).collect();
            if f.len() >= 5 {
                let idle = f[3] + f[4];
                now.push((idle, f.iter().sum::<u64>()));
            }
        }
        if now.is_empty() {
            // No /proc: eight cores that wander.
            let t = self.time;
            self.target = (0..8).map(|i| (0.1 + 0.6 * noise3([t * 0.3, i as f32 * 3.7, 1.])).clamp(0., 1.)).collect();
        } else {
            if self.prev.len() == now.len() {
                self.target = now
                    .iter()
                    .zip(&self.prev)
                    .map(|(&(i1, t1), &(i0, t0))| {
                        let dt = t1.saturating_sub(t0);
                        if dt == 0 {
                            0.
                        } else {
                            1. - i1.saturating_sub(i0) as f32 / dt as f32
                        }
                    })
                    .map(|v| v.clamp(0., 1.))
                    .collect();
            } else if self.target.len() != now.len() {
                self.target = vec![0.05; now.len()];
            }
            self.prev = now;
        }
        // Memory changes slowly: once a second is plenty.
        if self.ticks % 4 == 1 {
            if let Ok(m) = std::fs::read_to_string("/proc/meminfo") {
                let get = |k: &str| {
                    m.lines()
                        .find(|l| l.starts_with(k))
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|v| v.parse::<f32>().ok())
                };
                if let (Some(t), Some(a)) = (get("MemTotal:"), get("MemAvailable:")) {
                    self.mem = (1. - a / t.max(1.)).clamp(0., 1.);
                    self.mem_total_gib = t / 1048576.;
                }
                if let (Some(t), Some(f)) = (get("SwapTotal:"), get("SwapFree:")) {
                    self.swap = if t > 0. { (1. - f / t).clamp(0., 1.) } else { 0. };
                }
            }
            if let Ok(l) = std::fs::read_to_string("/proc/loadavg") {
                for (slot, v) in self.loadavg.iter_mut().zip(l.split_whitespace()) {
                    *slot = v.parse().unwrap_or(0.);
                }
            }
        }
    }
    /// At most `n` values: cores averaged in equal runs when there are more.
    fn groups(values: &[f32], n: usize) -> Vec<(f32, String)> {
        if values.len() <= n {
            return values.iter().enumerate().map(|(i, &v)| (v, format!("cpu{i}"))).collect();
        }
        let run = values.len().div_ceil(n);
        values
            .chunks(run)
            .enumerate()
            .map(|(i, c)| {
                let first = i * run;
                (c.iter().sum::<f32>() / c.len() as f32, format!("cpu{}-{}", first, first + c.len() - 1))
            })
            .collect()
    }
    fn hud(&self) -> String {
        format!(
            "CPU {:>3.0}%   RAM {:.1}/{:.1} GiB   SWAP {:.0}%   LOAD {:.2} {:.2} {:.2}",
            self.total * 100.,
            self.mem * self.mem_total_gib,
            self.mem_total_gib,
            self.swap * 100.,
            self.loadavg[0],
            self.loadavg[1],
            self.loadavg[2]
        )
    }
}

/// A free particle.
struct Mote {
    p: V,
    v: V,
    life: f32,
}

// ======================================================== event horizon
/// A hot spot riding the disk: a beat, or a star that fell in.
struct Spot {
    r: f32,
    a: f32,
    heat: f32,
}
/// Rock or star dust thrown in where the cursor points; `size` 0 is dust.
struct Rock {
    p: V,
    v: V,
    size: f32,
}
pub(crate) struct Horizon {
    spots: Vec<Spot>,
    debris: Vec<Rock>,
    /// The world point under the cursor, found by the last draw.
    aim: std::cell::Cell<Option<V>>,
    spawn: f32,
    /// A flash of the photon ring each time the hole swallows something.
    gulp: f32,
    jets: Vec<Mote>,
    stream: Vec<Mote>,
    stars: Vec<Star>,
    time: f32,
    drift: f32,
    meal: f32,
    jet_budget: f32,
    glow: f32,
    pulse: Pulse,
    rng: Rng,
}
const GM: f32 = 9.;
/// Schwarzschild radius; the shadow is 2.6 of them across the axis.
const RS: f32 = 0.62;
const B_CRIT: f32 = 2.6 * RS;
const INNER: f32 = 1.9;
const OUTER: f32 = 7.4;
fn disk_color(t: f32) -> Color {
    grad(
        &[
            (0.0, (90, 20, 30)),
            (0.25, (200, 60, 30)),
            (0.45, (255, 140, 50)),
            (0.65, (255, 210, 130)),
            (0.85, (255, 245, 225)),
            (1.0, (200, 225, 255)),
        ],
        t,
    )
}
fn kepler(r: f32) -> f32 {
    (GM / (r * r * r)).sqrt() * 0.55
}
/// Steps of the disk temperature table over `INNER..OUTER`.
const TEMP_STEPS: usize = 1024;
/// `(INNER / r)^0.9`, the disk's temperature at radius `r`, from a table
/// with linear interpolation: within 3e-6 of `powf` (far below one level of
/// 255) for a fraction of its cost, on the hottest path of the scene.
fn disk_temp(r: f32) -> f32 {
    static TABLE: OnceLock<Box<[f32]>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        (0..=TEMP_STEPS + 1).map(|i| (INNER / (INNER + (OUTER - INNER) * i as f32 / TEMP_STEPS as f32)).powf(0.9)).collect()
    });
    let t = ((r - INNER) * (TEMP_STEPS as f32 / (OUTER - INNER))).clamp(0., TEMP_STEPS as f32);
    let i = t as usize;
    let f = t - i as f32;
    table[i] + (table[i + 1] - table[i]) * f
}
impl Horizon {
    fn new() -> Self {
        let mut rng = Rng::new();
        let stars = starfield(1100, &mut rng);
        Self {
            spots: vec![],
            debris: vec![],
            aim: std::cell::Cell::new(None),
            spawn: 0.,
            gulp: 0.,
            jets: vec![],
            stream: vec![],
            stars,
            time: rng.next() * 100.,
            drift: rng.next() * TAU,
            meal: 6.,
            jet_budget: 0.,
            glow: 0.,
            pulse: Pulse::default(),
            rng,
        }
    }
    fn step(&mut self, dt: f32, sound: &Sound, cursor: Option<(f32, f32)>) {
        // The disk texture shears with time; wrapping it now and then keeps
        // f32 precision, at the cost of one jump every few hours.
        self.time = (self.time + dt) % 20000.;
        self.drift += dt * 0.05;
        self.glow += (sound.bass - self.glow) * (1. - (-dt * 6.).exp());
        let feed = 0.05 + sound.bass * 0.35;
        for s in &mut self.spots {
            s.a = (s.a + kepler(s.r) * dt).rem_euclid(TAU);
            s.r -= dt * feed * (INNER * 1.5 / s.r);
            s.heat *= (-dt * 0.45).exp();
        }
        self.spots.retain(|s| s.r > INNER && s.heat > 0.05);
        // A beat ignites a hot spot that winds inward with the flow.
        let beat = self.pulse.hit(sound.bass, dt);
        if let Some(k) = beat {
            if self.spots.len() < 10 {
                self.spots.push(Spot { r: INNER + 0.6 + self.rng.next() * 3.5, a: self.rng.next() * TAU, heat: k * 1.4 });
            }
        }
        self.feed_debris(dt, sound, cursor.and(self.aim.get()), beat);
        // Treble drives the polar jets.
        self.jet_budget += dt * (30. + sound.treble * 650.);
        while self.jet_budget >= 1. {
            self.jet_budget -= 1.;
            if self.jets.len() >= 2600 {
                continue;
            }
            let side = if self.rng.next() < 0.5 { -1. } else { 1. };
            let (sx, sz) = (self.rng.signed() * 0.18, self.rng.signed() * 0.18);
            self.jets.push(Mote {
                // Born outside the shadow, so no beam runs across the hole.
                p: [sx * 0.6, side * B_CRIT * 1.15, sz * 0.6],
                v: [sx, side * (6. + self.rng.next() * 6. + sound.treble * 4.), sz],
                life: 1.,
            });
        }
        let swirl = dt * 1.8;
        for m in &mut self.jets {
            m.p = yaw(add(m.p, mul(m.v, dt)), swirl);
            m.life -= dt * 0.55;
        }
        self.jets.retain(|m| m.life > 0.);
        // Now and then a star wanders too close and is torn into a stream.
        self.meal -= dt * (1. + sound.bass * 2.);
        if self.meal <= 0. && self.stream.is_empty() {
            self.meal = 16. + self.rng.next() * 14.;
            let phi = self.rng.next() * TAU;
            let start = [phi.cos() * 11., self.rng.signed() * 1.2, phi.sin() * 11.];
            let along = [-phi.sin(), 0., phi.cos()];
            let speed = (GM / 11.).sqrt() * 0.42;
            for _ in 0..700 {
                let off = mul(self.rng.unit(), 0.55 * self.rng.next().cbrt());
                self.stream.push(Mote {
                    p: add(start, off),
                    v: mul(along, speed * (1. + self.rng.signed() * 0.14)),
                    life: 1.,
                });
            }
        }
        let h = dt / 3.;
        let drag = (-h * 0.12).exp();
        let mut fell = None;
        for m in &mut self.stream {
            for _ in 0..3 {
                let d = len(m.p).max(0.3);
                m.v = mul(add(m.v, mul(m.p, -GM / (d * d * d) * h)), drag);
                m.p = add(m.p, mul(m.v, h));
            }
            m.life -= dt * 0.025;
            let d = len(m.p);
            if d < INNER + 0.5 {
                fell = Some((d.max(INNER + 0.1), m.p[2].atan2(m.p[0]).rem_euclid(TAU)));
                m.life = 0.;
            } else if d > 18. {
                m.life = 0.;
            }
        }
        self.stream.retain(|m| m.life > 0.);
        // What falls in lights the disk where it lands.
        if let Some((r, a)) = fell {
            self.land(r, a, 0.02);
        }
    }
    /// Rocks and dust appear round the cursor, steadily while it is there and
    /// in a burst on each beat, then spiral in and are swallowed. Without a
    /// cursor a beat still throws a little dust in from the dark.
    fn feed_debris(&mut self, dt: f32, sound: &Sound, aim: Option<V>, beat: Option<f32>) {
        self.gulp *= (-dt * 3.).exp();
        let from = match aim {
            Some(a) => {
                self.spawn += dt * (16. + sound.bass * 90. + sound.treble * 40.) + beat.map_or(0., |k| 30. + k * 60.);
                Some(a)
            }
            None => beat.map(|k| {
                self.spawn += 12. + k * 30.;
                let phi = self.rng.next() * TAU;
                [phi.cos() * 10.5, self.rng.signed() * 2.5, phi.sin() * 10.5]
            }),
        };
        if let Some(at) = from {
            while self.spawn >= 1. {
                self.spawn -= 1.;
                if self.debris.len() >= 1600 {
                    continue;
                }
                let size = if self.rng.next() < 0.14 { 0.4 + self.rng.next() * 0.6 } else { 0. };
                let p = add(at, mul(self.rng.unit(), 0.25 + self.rng.next() * (0.5 + sound.bass * 0.6)));
                let r = len(p).max(1.);
                // Mostly round the hole, a little inward: a slow spiral in.
                let along = norm(cross([0., 1., 0.], p));
                let v = add(mul(along, (GM / r).sqrt() * (0.5 + self.rng.next() * 0.25)), add(mul(p, -0.06), mul(self.rng.unit(), 0.25)));
                self.debris.push(Rock { p, v, size });
            }
        }
        self.spawn = self.spawn.min(4.);
        let h = dt / 3.;
        let drag = (-h * 0.3).exp();
        let mut eaten = vec![];
        self.debris.retain_mut(|m| {
            for _ in 0..3 {
                let d = len(m.p).max(0.3);
                m.v = mul(add(m.v, mul(m.p, -GM / (d * d * d) * h)), drag);
                m.p = add(m.p, mul(m.v, h));
            }
            let d = len(m.p);
            let flat = (m.p[0] * m.p[0] + m.p[2] * m.p[2]).sqrt();
            if d < B_CRIT * 1.05 || (flat < INNER + 0.3 && m.p[1].abs() < 0.4) {
                eaten.push((flat.max(INNER + 0.1), m.p[2].atan2(m.p[0]).rem_euclid(TAU), m.size));
                return false;
            }
            d < 22.
        });
        for (r, a, size) in eaten {
            self.gulp = (self.gulp + 0.03 + size * 0.35).min(1.5);
            self.land(r, a, 0.01 + size * 0.3);
        }
    }
    fn land(&mut self, r: f32, a: f32, heat: f32) {
        {
            let full = self.spots.len() >= 14;
            match self.spots.iter_mut().find(|s| ((s.a - a + PI).rem_euclid(TAU) - PI).abs() < 0.4 && (s.r - r).abs() < 0.6) {
                Some(s) => s.heat = (s.heat + heat).min(2.),
                None if !full => self.spots.push(Spot { r, a, heat: 0.5 + heat }),
                None => {}
            }
        }
    }
    /// The disk, ray traced per cell over `x0..=x1` by `y0..=y1`: each ray
    /// runs straight to its closest approach, then leaves bent toward the
    /// hole, so the far side of the disk rises over the shadow and its
    /// underside shows beneath. `REFERENCE` keeps the original per-cell
    /// arithmetic (`Cam::ray`, `powf`, every cell) for equivalence tests.
    fn disk<const REFERENCE: bool>(&self, cv: &mut Canvas, sound: &Sound, (x0, x1): (usize, usize), (y0, y1): (usize, usize), hd: f32) {
        let cam = cv.cam;
        let c = cam.pos;
        let time = self.time;
        let glow = 0.8 + self.glow * 0.6 + self.gulp * 0.25;
        let bend_tail = PI - 2. * RS / B_CRIT;
        let no_spots = self.spots.is_empty();
        // A ray is fwd + right·a(x) + up·b(y), normalised: the two terms
        // are the same for a whole column and a whole row, computed once each
        // with the very operations `Cam::ray` uses, so rays stay bit-exact.
        let across: Vec<V> = if REFERENCE { Vec::new() } else {
            (x0..=x1).map(|x| mul(cam.right, (x as f32 + 0.5 - cam.cx) / (cam.f * cam.aspect))).collect()
        };
        let mask = if REFERENCE { None } else { cv.r.shared_mask() };
        let full = [(x0, x1 + 1)];
        for y in y0..=y1 {
            let down = mul(cam.up, (cam.cy - (y as f32 + 0.5)) / cam.f);
            // Only the cells opaque windows leave on show are traced.
            let spans: &[(usize, usize)] = match &mask {
                Some(m) => m.row_spans(y),
                None => &full,
            };
            for &(lo, hi) in spans {
                for x in lo.max(x0)..hi.min(x1 + 1) {
                    let d = if REFERENCE {
                        cam.ray(x as f32 + 0.5, y as f32 + 0.5)
                    } else {
                        norm(add(cam.fwd, add(across[x - x0], down)))
                    };
                    let tca = -dot(c, d);
                    let mut hit = None;
                    if d[1].abs() > 1e-5 {
                        let t = -c[1] / d[1];
                        if t > 0. && (tca <= 0. || t <= tca) {
                            let h = add(c, mul(d, t));
                            let r = (h[0] * h[0] + h[2] * h[2]).sqrt();
                            if (INNER..OUTER).contains(&r) {
                                hit = Some((h, d, t, r));
                            }
                        }
                    }
                    let mut ring = 0.;
                    if hit.is_none() && tca > 0. {
                        let p = add(c, mul(d, tca));
                        let b = len(p);
                        if b < B_CRIT {
                            cv.r.dot(x as i32, y as i32, tca * dot(d, cam.fwd), ' ', (0, 0, 0));
                            continue;
                        }
                        let alpha = 2. * RS / b + bend_tail * (B_CRIT / b).powi(10);
                        let d2 = norm(add(mul(d, alpha.cos()), mul(p, -alpha.sin() / b)));
                        if d2[1].abs() > 1e-5 {
                            let s = -p[1] / d2[1];
                            if s > 0. {
                                let h = add(p, mul(d2, s));
                                let r = (h[0] * h[0] + h[2] * h[2]).sqrt();
                                if (INNER..OUTER).contains(&r) {
                                    hit = Some((h, d2, tca + s, r));
                                }
                            }
                        }
                        ring = (1. - (b - B_CRIT) / (B_CRIT * 0.09)).max(0.);
                    }
                    if let Some((h, dir, path, r)) = hit {
                        // atan2 is within ±π: one add puts it in [0, τ) without fmod.
                        let a = h[2].atan2(h[0]);
                        let a = if a < 0. { a + TAU } else { a };
                        let temp = if REFERENCE { (INNER / r).powf(0.9) } else { disk_temp(r) };
                        // Beaming: the side coming toward us burns brighter. The
                        // angle's cosine and sine are the hit point over its radius.
                        let approach = -(dir[2] * (h[0] / r) - dir[0] * (h[2] / r));
                        let doppler = (1. + 0.45 * approach * temp.sqrt()).powi(3);
                        let u = (a - kepler(r) * time) / TAU * 18.;
                        let streak = noise2p(r * 2.4, u, 18);
                        let fine = noise2p(r * 7.5, u * 3., 54);
                        let tex = 0.35 + 0.8 * streak * streak + 0.35 * fine;
                        let mut spot = 0.;
                        for s in self.spots.iter().filter(|_| REFERENCE || !no_spots) {
                            // Past this radial reach a spot adds under 1e-5.
                            let radial = (r - s.r).powi(2) / 0.2;
                            if radial > 12. {
                                continue;
                            }
                            let da = (a - s.a + PI).rem_euclid(TAU) - PI;
                            spot += s.heat * (-(radial + (da * r).powi(2) / 0.6)).exp();
                        }
                        let edge = smoothstep(INNER, INNER + 0.2, r) * (1. - smoothstep(OUTER - 2.2, OUTER, r));
                        let l = ((0.18 + temp * 0.95) * tex * doppler * glow * edge + spot).min(1.8);
                        if l < 0.04 {
                            continue;
                        }
                        let color = disk_color((temp * 0.9 + spot * 0.3 + approach * 0.08).min(1.));
                        cv.r.dot(x as i32, y as i32, path * dot(d, cam.fwd), ramp(l * 0.72), scale(color, 0.3 + l * 0.75));
                    } else if ring > 0. {
                        let flicker = 0.75 + 0.25 * noise3([x as f32 * 0.3, y as f32 * 0.3, time * 2.]) + sound.treble * 0.3 + self.gulp * 0.6;
                        let l = ring * flicker;
                        cv.r.dot(x as i32, y as i32, hd, ramp(l * 0.8), scale((255, 215, 170), 0.3 + l * 0.8));
                    }
                }
            }
        }
    }
    /// The scene; the disk is ray traced here on the CPU unless a layer runs
    /// the Event Horizon shader for this thread (`horizon_gpu::gpu_active`).
    fn draw(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        self.draw_with::<false>(cv, sound, gaze, crate::horizon_gpu::gpu_active());
    }
    /// The scene less its disk, shadow and ring, which the GPU traces from
    /// the frame this stages; every sparse cell carries its depth.
    #[cfg(test)]
    fn draw_gpu(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        self.draw_with::<false>(cv, sound, gaze, true);
    }
    /// The draw as it was before the per-row rays, the temperature table and
    /// the visible spans: the oracle the optimised one is held to.
    #[cfg(test)]
    fn draw_reference(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        self.draw_with::<true>(cv, sound, gaze, false);
    }
    /// What the disk trace reads, for the GPU: the camera, glow, hot spots
    /// and the traced rectangle `x0..=x1` by `y0..=y1`.
    fn gpu_frame(&self, cam: &Cam, cols: usize, rows: usize, sound: &Sound, (x0, x1): (usize, usize), (y0, y1): (usize, usize), hd: f32) -> crate::horizon_gpu::HorizonGpuFrame {
        let mut spots = [[0.; 4]; crate::horizon_gpu::MAX_SPOTS];
        for (slot, s) in spots.iter_mut().zip(&self.spots) {
            *slot = [s.r, s.a, s.heat, 0.];
        }
        crate::horizon_gpu::HorizonGpuFrame {
            cols: cols as u32,
            rows: rows as u32,
            cam_pos: cam.pos,
            cam_right: cam.right,
            cam_up: cam.up,
            cam_fwd: cam.fwd,
            cam_f: cam.f,
            cam_cx: cam.cx,
            cam_cy: cam.cy,
            aspect: cam.aspect,
            hd,
            time: self.time,
            glow: 0.8 + self.glow * 0.6 + self.gulp * 0.25,
            treble: sound.treble,
            gulp: self.gulp,
            disk_bounds: [x0 as i32, y0 as i32, x1 as i32, y1 as i32],
            spot_count: self.spots.len().min(crate::horizon_gpu::MAX_SPOTS) as u32,
            spots,
        }
    }
    fn draw_with<const REFERENCE: bool>(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32), gpu: bool) {
        // Nearly edge on, so the far side of the disk rises over the shadow;
        // the cursor only adds a touch of parallax, so the camera neither
        // swings round with every move nor falls flat into the plane.
        let az = self.drift + gaze.0 * 0.3;
        let el = (0.14 - gaze.1 * 0.08).clamp(0.07, 0.24);
        let dist = 13.5 - self.glow * 0.8;
        cv.cam = Cam::look(orbit([0., 0., 0.], az, el, dist), [0., 0., 0.], 1.0, cv.cols, cv.rows, cv.cam.aspect);
        let cam = cv.cam;
        // Under the cursor, on the plane through the hole that faces us.
        let (ux, uy) = ((gaze.0 + 1.) * 0.5 * cv.cols as f32, (gaze.1 + 1.) * 0.5 * cv.rows as f32);
        let ray = cam.ray(ux, uy);
        let t = -dot(cam.pos, cam.fwd) / dot(ray, cam.fwd).max(0.05);
        let p = add(cam.pos, mul(ray, t));
        self.aim.set(Some(mul(p, (15. / len(p).max(1e-3)).min(1.))));
        let Some((hx, hy, hd)) = cam.project([0., 0., 0.]) else { return };
        let aspect = cam.aspect;
        let shadow = B_CRIT * cam.f / hd;
        let einstein = shadow * 1.2;
        // Point lens for what is not ray traced: stars, jets, the stream.
        let lens = |sx: f32, sy: f32, behind: f32| -> ((f32, f32), Option<((f32, f32), f32)>) {
            if behind <= 0. {
                return ((sx, sy), None);
            }
            let e = einstein * (behind / (behind + 2.)).sqrt();
            let (dx, dy) = ((sx - hx) / aspect, sy - hy);
            let d = (dx * dx + dy * dy).sqrt();
            let (ux, uy) = if d > 1e-3 { (dx / d, dy / d) } else { (0., -1.) };
            let root = (d * d + 4. * e * e).sqrt();
            let d1 = 0.5 * (d + root);
            let d2 = 0.5 * (d - root);
            let weak = (e * e / (d1 * d1).max(1e-3)).min(1.) * 0.7;
            (
                (hx + ux * d1 * aspect, hy + uy * d1),
                (d2.abs() > shadow).then(|| ((hx + ux * d2 * aspect, hy + uy * d2), weak)),
            )
        };
        for s in &self.stars {
            let Some((x, y)) = cam.sky(s.dir) else { continue };
            let ((x, y), _) = lens(x, y, 1e3);
            let tw = 0.65 + 0.35 * (self.time * (1.5 + s.mag * 3.) + s.phase).sin();
            let l = (0.25 + s.mag * 0.9) * tw + sound.treble * s.mag * 0.6;
            cv.dot(x, y, 1e5, speck(l), scale((190, 205, 255), 0.35 + l * 0.7));
        }
        // The disk, ray traced per cell: each ray runs straight to its
        // closest approach, then leaves bent toward the hole, so the far side
        // of the disk rises over the shadow and its underside shows beneath.
        let mut x0 = hx - shadow * aspect * 2.5;
        let mut x1 = hx + shadow * aspect * 2.5;
        let mut y0 = hy - shadow * 2.5;
        let mut y1 = hy + shadow * 2.5;
        for i in 0..24 {
            let a = i as f32 / 24. * TAU;
            if let Some((x, y, _)) = cam.project([OUTER * a.cos(), 0., OUTER * a.sin()]) {
                x0 = x0.min(x - 1.);
                x1 = x1.max(x + 1.);
                y0 = y0.min(y - 1.);
                y1 = y1.max(y + 1.);
            } else {
                (x0, x1, y0, y1) = (0., cv.cols as f32, 0., cv.rows as f32);
            }
        }
        let (x0, x1) = (x0.max(0.) as usize, (x1.max(0.) as usize).min(cv.cols - 1));
        let (y0, y1) = (y0.max(0.) as usize, (y1.max(0.) as usize).min(cv.rows - 1));
        if gpu && !REFERENCE {
            crate::horizon_gpu::stage(self.gpu_frame(&cam, cv.cols, cv.rows, sound, (x0, x1), (y0, y1), hd));
            cv.r.export_depth();
        } else {
            self.disk::<REFERENCE>(cv, sound, (x0, x1), (y0, y1), hd);
        }
        let put = |cv: &mut Canvas, p: V, l: f32, color: Color, ch: char| {
            let v = cam.view(p);
            let Some((sx, sy, z)) = cam.screen(v) else { return };
            let (primary, secondary) = lens(sx, sy, z - hd);
            cv.dot(primary.0, primary.1, z, ch, color);
            if let Some((p2, k)) = secondary {
                if l * k > 0.08 {
                    cv.dot(p2.0, p2.1, z, ramp(l * k), scale(color, k * 1.4));
                }
            }
        };
        for m in &self.jets {
            let l = m.life * (0.55 + sound.treble * 0.7);
            let color = scale(mix((150, 120, 255), (140, 220, 255), m.life), 0.4 + l * 0.8);
            put(cv, m.p, l, color, if m.life > 0.8 { '|' } else { speck(l) });
        }
        for m in &self.stream {
            let l = (0.6 + (len(m.v) * 0.25).min(0.6)) * m.life.min(0.3) / 0.3;
            put(cv, m.p, l, scale((255, 225, 170), l), speck(l));
        }
        // Debris heats as it nears the hole; rocks stretch out along their
        // fall, torn by the tide, before they vanish into it.
        for m in &self.debris {
            let d = len(m.p);
            let heat = (1. - (d - B_CRIT) / 7.).clamp(0., 1.);
            if m.size == 0. {
                let l = 0.45 + heat * 0.6 + sound.treble * 0.25;
                let color = mix((160, 190, 255), (255, 200, 120), heat);
                put(cv, m.p, l, scale(color, 0.4 + l * 0.6), speck(l));
            } else {
                let color = mix((150, 135, 125), disk_color(0.55 + heat * 0.4), heat.powf(0.7));
                let l = 0.6 + heat * 0.5;
                let back = mul(norm(m.v), -1.);
                let tail = ((4.5 - d) / 2.5).clamp(0., 1.) * 4.;
                for k in (1..=tail as usize).rev() {
                    let q = add(m.p, mul(back, k as f32 * 0.16 * (1. + m.size)));
                    put(cv, q, l * 0.7, scale(color, 0.8 - k as f32 * 0.12), if k < 2 { '•' } else { '·' });
                }
                put(cv, m.p, l, scale(color, 0.5 + l * 0.5), if m.size > 0.75 { '●' } else { '•' });
            }
        }
    }
}

// ============================================================ supernova
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Star,
    Collapse,
    Blast,
    Rebirth,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ejecta {
    Shell,
    Inner,
    Ring,
    Lobe,
}
struct Shard {
    dir: V,
    speed: f32,
    /// How much of a filament it sits on, 0 to 1.
    ridge: f32,
    oxygen: bool,
    kind: Ejecta,
}
pub(crate) struct Supernova {
    phase: Phase,
    t: f32,
    time: f32,
    spin: f32,
    radius: f32,
    zoom: f32,
    shards: Vec<Shard>,
    flares: Vec<Mote>,
    gas: Vec<Mote>,
    waves: Vec<f32>,
    pulsar: f32,
    stars: Vec<Star>,
    pulse: Pulse,
    rng: Rng,
}
const LIFE: f32 = 24.;
const COLLAPSE: f32 = 1.6;
const BLAST: f32 = 30.;
const REBIRTH: f32 = 8.;
const SHELL_TAU: f32 = 4.5;
impl Supernova {
    fn new() -> Self {
        let mut rng = Rng::new();
        let stars = starfield(800, &mut rng);
        let mut s = Self {
            phase: Phase::Star,
            t: 4.,
            time: 0.,
            spin: rng.next() * TAU,
            radius: 2.,
            zoom: 12.,
            shards: vec![],
            flares: vec![],
            gas: vec![],
            waves: vec![],
            pulsar: 0.,
            stars,
            pulse: Pulse::default(),
            rng,
        };
        s.radius = s.star_radius(&Sound::default());
        s
    }
    fn star_radius(&self, sound: &Sound) -> f32 {
        let grow = smoothstep(0., 4., self.t);
        let late = ((self.t - (LIFE - 6.)) / 6.).clamp(0., 1.);
        (0.35 + 1.85 * grow)
            * (1. + 0.05 * (self.time * 1.3).sin() + sound.bass * 0.14 + late * 0.12 * (self.time * (6. + late * 8.)).sin())
    }
    fn explode(&mut self) {
        self.shards.clear();
        let seed = self.rng.next() * 100.;
        let axis = norm([self.rng.signed() * 0.4, 1., self.rng.signed() * 0.4]);
        for i in 0..10000 {
            let (dir, speed, kind) = if i < 1100 {
                // An equatorial ring, as round some real remnants.
                let a = self.rng.next() * TAU;
                let flat = norm(cross(axis, [a.cos(), 0., a.sin()]));
                (flat, 0.78 + self.rng.next() * 0.04, Ejecta::Ring)
            } else if i < 1900 {
                // Two faint lobes along the axis.
                let side = if i % 2 == 0 { 1. } else { -1. };
                (norm(add(mul(axis, side), mul(self.rng.unit(), 0.38))), 1.1 + self.rng.next() * 0.3, Ejecta::Lobe)
            } else if i < 3000 {
                (self.rng.unit(), 0.25 + self.rng.next() * 0.6, Ejecta::Inner)
            } else {
                (self.rng.unit(), 1., Ejecta::Shell)
            };
            // Filaments: the crests of a noise field over direction. They
            // also stand a little proud of the shell.
            let n = noise3(add(mul(dir, 3.1), [seed, 0., 0.])) * 0.7 + noise3(add(mul(dir, 8.3), [0., seed, 0.])) * 0.3;
            let ridge = (1. - (n * 2. - 1.).abs()).powi(6);
            let speed = if kind == Ejecta::Shell { speed * (0.93 + ridge * 0.12) } else { speed };
            let oxygen = noise3(add(mul(dir, 1.4), [0., 0., seed])) > 0.52;
            self.shards.push(Shard { dir, speed: speed * 1.6, ridge, oxygen, kind });
        }
        self.waves.clear();
    }
    /// The radius of the outer shell `t` seconds after the blast.
    fn front(t: f32) -> f32 {
        1.6 * (SHELL_TAU * (1. - (-t / SHELL_TAU).exp()) + 0.05 * t)
    }
    fn step(&mut self, dt: f32, sound: &Sound) {
        self.time += dt;
        self.spin += dt * 0.12;
        let beat = self.pulse.hit(sound.bass, dt);
        match self.phase {
            Phase::Star => {
                // Strong music hastens the end.
                self.t += dt * (1. + sound.bass * 1.2);
                self.radius = self.star_radius(sound);
                let rate = 8. + sound.treble * 140. + beat.map_or(0., |k| k * 900.);
                let n = (rate * dt + self.rng.next()) as usize;
                for _ in 0..n.min(200) {
                    if self.flares.len() >= 1600 {
                        break;
                    }
                    let d = self.rng.unit();
                    let side = norm(cross(d, [0., 1., 0.]));
                    let kick = 0.9 + self.rng.next() * 1.6 + sound.bass;
                    self.flares.push(Mote {
                        p: mul(d, self.radius * 1.01),
                        v: add(mul(d, kick * self.radius * 0.6), mul(side, self.rng.signed() * 0.8)),
                        life: 1.,
                    });
                }
                if self.t >= LIFE {
                    self.phase = Phase::Collapse;
                    self.t = 0.;
                }
            }
            Phase::Collapse => {
                self.t += dt;
                let k = (self.t / COLLAPSE).min(1.);
                self.radius = (2.2 * (1. - k * k * k)).max(0.12);
                for m in &mut self.flares {
                    m.v = mul(m.p, -3.);
                }
                if self.t >= COLLAPSE {
                    self.phase = Phase::Blast;
                    self.t = 0.;
                    self.flares.clear();
                    self.explode();
                }
            }
            Phase::Blast => {
                self.t += dt * (1. + sound.bass * 0.35);
                self.pulsar += dt * (2.4 + sound.bass * 5.);
                if beat.is_some() && self.waves.len() < 6 {
                    self.waves.push(0.);
                }
                for w in &mut self.waves {
                    *w += dt * 7.;
                }
                let reach = Self::front(self.t);
                self.waves.retain(|&w| w < reach + 2.);
                if self.t >= BLAST {
                    self.phase = Phase::Rebirth;
                    self.t = 0.;
                    self.gas.clear();
                    for _ in 0..1800 {
                        let d = self.rng.unit();
                        let p = mul(d, 5. + self.rng.next() * 7.);
                        let swirl = mul(norm(cross([0., 1., 0.], p)), 1.2 + self.rng.next());
                        self.gas.push(Mote { p, v: swirl, life: 1. });
                    }
                }
            }
            Phase::Rebirth => {
                self.t += dt;
                self.pulsar += dt * 2.;
                for m in &mut self.gas {
                    let d = len(m.p).max(0.4);
                    let pull = mul(m.p, -14. / (d * d * d).max(4.));
                    let flatten = [0., -m.p[1] * 0.4, 0.];
                    m.v = mul(add(m.v, mul(add(pull, flatten), dt)), (-dt * 0.25).exp());
                    m.p = add(m.p, mul(m.v, dt));
                    if d < 0.5 {
                        m.life = 0.;
                    }
                }
                self.gas.retain(|m| m.life > 0.);
                if self.t >= REBIRTH {
                    self.phase = Phase::Star;
                    self.t = 0.;
                    self.shards.clear();
                    self.gas.clear();
                }
            }
        }
        for m in &mut self.flares {
            let d = len(m.p).max(0.2);
            m.v = add(m.v, mul(m.p, -6. * dt / (d * d * d)));
            m.p = add(m.p, mul(m.v, dt));
            m.life -= dt * 0.35;
            if len(m.p) < self.radius * 0.98 {
                m.life = 0.;
            }
        }
        self.flares.retain(|m| m.life > 0.);
        let target = match self.phase {
            Phase::Star | Phase::Collapse => self.radius * 3.4 + 4.,
            Phase::Blast => Self::front(self.t) * 2.6 + 4.,
            Phase::Rebirth => Self::front(BLAST) * 2.6 * (1. - self.t / REBIRTH * 0.6) + 4.,
        }
        .clamp(8., 34.);
        // The camera keeps ahead of a blast; it settles back slowly.
        let rate = if target > self.zoom { 2.5 } else { 0.6 };
        self.zoom += (target - self.zoom) * (1. - (-dt * rate).exp());
    }
    fn draw(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        let az = self.spin + gaze.0 * 0.35;
        let el = (0.32 - gaze.1 * 0.15).clamp(0.1, 0.6);
        let eye = orbit([0., 0., 0.], az, el, self.zoom);
        cv.cam = Cam::look(eye, [0., 0., 0.], 1.0, cv.cols, cv.rows, cv.cam.aspect);
        let cam = cv.cam;
        draw_sky(cv, &self.stars, self.time, sound.treble);
        let time = self.time;
        match self.phase {
            Phase::Star | Phase::Collapse => {
                let age = (self.t / LIFE).clamp(0., 1.);
                let collapse = if self.phase == Phase::Collapse { self.t / COLLAPSE } else { 0. };
                let hot = grad(&[(0., (255, 215, 140)), (0.4, (255, 160, 70)), (1., (255, 85, 40))], age);
                let hot = mix(hot, (215, 230, 255), collapse);
                let boil = 0.2 + age * 0.35;
                let punch = 1. + sound.bass * 0.35 + collapse * 0.8;
                cv.sphere([0., 0., 0.], self.radius, &mut |hit, n, _| {
                    let q = yaw(n, -time * 0.08);
                    let g = noise3(add(mul(q, 3.2), [0., time * boil, 0.])) * 0.6 + noise3(add(mul(q, 8.5), [time * 0.4, 0., 0.])) * 0.4;
                    let limb = dot(n, norm(sub(cam.pos, hit))).max(0.).powf(0.7);
                    let g = smoothstep(0.25, 0.8, g);
                    let l = (0.15 + limb * (0.45 + g * 0.75)) * punch;
                    let color = mix(scale(hot, 0.6), mix(hot, (255, 245, 220), 0.35), g);
                    Some((ramp(l * 0.95), scale(color, 0.55 + l * 0.7)))
                });
                if let Some((sx, sy, sz)) = cam.project([0., 0., 0.]) {
                    let sr = self.radius * cam.f / sz;
                    corona(cv, (sx, sy), sr, sz + self.radius * 0.9, time, hot, 0.9 + sound.bass * 0.5, 0.75 + sound.treble * 0.4);
                }
                for m in &self.flares {
                    let l = m.life * (0.7 + sound.treble * 0.5);
                    cv.point(m.p, speck(l), scale(mix((255, 120, 40), (255, 230, 150), m.life), 0.4 + l * 0.7));
                }
            }
            Phase::Blast | Phase::Rebirth => {
                let fade = if self.phase == Phase::Rebirth { 1. - self.t / REBIRTH } else { 1. };
                let t = if self.phase == Phase::Rebirth { BLAST } else { self.t };
                // The flash: a white disc that swells and dies in a second.
                if self.phase == Phase::Blast && self.t < 1.4 {
                    if let Some((sx, sy, sz)) = cam.project([0., 0., 0.]) {
                        let k = 1. - self.t / 1.4;
                        let rad = cv.rows as f32 * (0.15 + self.t * 0.5);
                        let aspect = cam.aspect;
                        let (x0, x1) = ((sx - rad * aspect).max(0.) as usize, ((sx + rad * aspect).max(0.) as usize).min(cv.cols - 1));
                        let (y0, y1) = ((sy - rad).max(0.) as usize, ((sy + rad).max(0.) as usize).min(cv.rows - 1));
                        for y in y0..=y1 {
                            for x in x0..=x1 {
                                let (dx, dy) = ((x as f32 + 0.5 - sx) / aspect, y as f32 + 0.5 - sy);
                                let d = (dx * dx + dy * dy).sqrt() / rad;
                                if d < 1. {
                                    let l = (1. - d).powi(2) * k * 1.3;
                                    if l > 0.05 {
                                        cv.r.dot(x as i32, y as i32, sz + 40., ramp(l), scale((235, 240, 255), l));
                                    }
                                }
                            }
                        }
                    }
                }
                // The pulsar's lighthouse: a lit beam flashes the nebula.
                let ob: f32 = 0.65;
                let m = norm(tilt([ob.sin() * self.pulsar.cos(), ob.cos(), ob.sin() * self.pulsar.sin()], 0.35));
                let facing = dot(m, norm(cam.pos)).abs();
                let flash = facing.powi(12) * 0.6;
                let front = Self::front(t);
                let shell_cells = |cv: &mut Canvas, s: &Shard| {
                    let r = s.speed / 1.6 * front;
                    let p = mul(s.dir, r);
                    let heat = (-t / (2.5 + s.speed)).exp();
                    let cool = match s.kind {
                        Ejecta::Ring => (170, 235, 255),
                        Ejecta::Lobe => (200, 120, 255),
                        _ if s.oxygen => (60, 215, 200),
                        _ => (255, 70, 100),
                    };
                    let color = grad(&[(0., cool), (0.35, (255, 130, 60)), (0.7, (255, 225, 140)), (1., (235, 240, 255))], heat);
                    let body = match s.kind {
                        Ejecta::Shell => 0.06 + s.ridge * 1.1,
                        Ejecta::Inner => 0.2 + s.ridge * 0.3,
                        Ejecta::Ring => 0.85,
                        Ejecta::Lobe => 0.3 + s.ridge * 0.4,
                    };
                    let mut l = (body + heat * 0.7 + flash * s.ridge) * fade * (0.85 + sound.bass * 0.35);
                    for w in &self.waves {
                        let near = 1. - (r - w).abs() / 0.8;
                        if near > 0. {
                            l += near * 0.9;
                        }
                    }
                    if l > 0.22 {
                        cv.point(p, ramp(l * 0.8), scale(color, 0.3 + l * 0.8));
                    }
                };
                for s in &self.shards {
                    shell_cells(cv, s);
                }
                cv.sphere([0., 0., 0.], 0.22, &mut |_, n, _| {
                    let l = 0.7 + n[1].abs() * 0.3 + flash;
                    Some(('@', scale((210, 230, 255), l)))
                });
                for side in [1., -1.] {
                    let dir = mul(m, side);
                    for k in 1..36 {
                        let reach = k as f32 * 0.22;
                        let l = (1. - k as f32 / 36.) * (0.5 + flash * 1.5 + sound.treble * 0.4) * fade.max(0.3);
                        let core = mul(dir, 0.25 + reach);
                        cv.point(core, ramp(l), scale((170, 200, 255), 0.3 + l));
                        if k % 3 == 0 {
                            let spread = norm(cross(dir, [0.3, 0.1, 0.9]));
                            let spread2 = cross(dir, spread);
                            let cone = reach * 0.12;
                            for (a, b) in [(1., 0.), (-1., 0.), (0., 1.), (0., -1.)] {
                                cv.point(add(core, add(mul(spread, a * cone), mul(spread2, b * cone))), '·', scale((140, 170, 255), l * 0.8));
                            }
                        }
                    }
                }
                for g in &self.gas {
                    let l = 0.35 + (1. - len(g.p) / 12.).max(0.) * 0.6;
                    cv.point(g.p, speck(l), scale(mix((90, 120, 220), (255, 170, 110), 1. - len(g.p) / 12.), 0.3 + l * 0.6));
                }
                if self.phase == Phase::Rebirth {
                    let k = self.t / REBIRTH;
                    cv.sphere([0., 0., 0.], 0.15 + k * 0.3, &mut |_, n, _| {
                        let l = 0.6 + n[2].abs() * 0.3;
                        Some((ramp(l), scale((255, 190, 120), l)))
                    });
                }
            }
        }
    }
}

// ========================================================= solar system
struct Comet {
    a: f32,
    e: f32,
    node: f32,
    inc: f32,
    m: f32,
}
pub(crate) struct Solar {
    load: SysLoad,
    phases: Vec<f32>,
    time: f32,
    belt: Vec<(f32, f32, f32, f32)>,
    comets: Vec<Comet>,
    flares: Vec<Mote>,
    stars: Vec<Star>,
    sun: f32,
    pulse: Pulse,
    rng: Rng,
}
const PLANETS: usize = 12;
const PLANET_TINTS: [Color; 6] = [(120, 170, 255), (210, 180, 130), (110, 220, 200), (190, 140, 255), (230, 150, 110), (150, 210, 120)];
impl Solar {
    fn new() -> Self {
        let mut rng = Rng::new();
        let belt = (0..4200).map(|_| (rng.signed(), rng.next() * TAU, rng.signed() * 0.12, rng.next())).collect();
        let comets = (0..4)
            .map(|i| Comet { a: 9. + rng.next() * 5., e: 0.75 + rng.next() * 0.15, node: rng.next() * TAU, inc: rng.signed() * 0.6, m: i as f32 * 1.6 })
            .collect();
        let stars = starfield(700, &mut rng);
        Self { load: SysLoad::new(), phases: vec![], time: 0., belt, comets, flares: vec![], stars, sun: 1.4, pulse: Pulse::default(), rng }
    }
    fn layout(&self) -> (Vec<(f32, String)>, f32) {
        let groups = SysLoad::groups(&self.load.cores, PLANETS);
        let n = groups.len().max(1);
        let gap = (11. / (n.max(2) - 1) as f32).clamp(1.05, 2.4);
        (groups, gap)
    }
    fn orbit_radius(i: usize, gap: f32) -> f32 {
        3.9 + i as f32 * gap
    }
    fn planet_at(&self, i: usize, gap: f32) -> V {
        let a = Self::orbit_radius(i, gap);
        let e = 0.03 + 0.05 * variant(i as u32 * 7 + 1);
        let theta = self.phases.get(i).copied().unwrap_or(0.);
        Self::orbit_point(i, a, e, theta)
    }
    fn orbit_point(i: usize, a: f32, e: f32, theta: f32) -> V {
        let r = a * (1. - e * e) / (1. + e * theta.cos());
        let inc = (variant(i as u32 * 13 + 5) - 0.5) * 0.16;
        let node = variant(i as u32 * 31 + 2) * TAU;
        yaw(tilt([r * theta.cos(), 0., r * theta.sin()], inc), node)
    }
    fn step(&mut self, dt: f32, sound: &Sound) {
        self.time += dt;
        self.load.step(dt);
        let (groups, gap) = self.layout();
        self.phases.resize(groups.len(), 0.);
        for (i, ((load, _), ph)) in groups.iter().zip(&mut self.phases).enumerate() {
            let a = Self::orbit_radius(i, gap);
            // Busy cores race round; idle ones drift.
            *ph = (*ph + dt * (0.07 + load * 1.1 + sound.bass * 0.15) * (4. / a).sqrt()).rem_euclid(TAU);
        }
        let target = 1.7 + self.load.total * 1. + sound.bass * 0.22;
        self.sun += (target - self.sun) * (1. - (-dt * 5.).exp());
        for c in &mut self.comets {
            c.m = (c.m + dt * 0.28 * (6. / c.a).powf(1.5) * (1. + sound.treble * 1.5)).rem_euclid(TAU);
        }
        let beat = self.pulse.hit(sound.bass, dt);
        let n = ((4. + sound.treble * 40.) * dt + self.rng.next()) as usize + beat.map_or(0, |k| (k * 120.) as usize);
        for _ in 0..n {
            if self.flares.len() >= 1200 {
                break;
            }
            let d = self.rng.unit();
            let kick = 0.6 + self.rng.next() * 1.2 + sound.bass * 0.8;
            self.flares.push(Mote { p: mul(d, self.sun), v: add(mul(d, kick), mul(norm(cross(d, [0., 1., 0.])), self.rng.signed() * 0.5)), life: 1. });
        }
        for m in &mut self.flares {
            let d = len(m.p).max(0.3);
            m.v = add(m.v, mul(m.p, -2.2 * dt / (d * d * d)));
            m.p = add(m.p, mul(m.v, dt));
            m.life -= dt * 0.45;
            if len(m.p) < self.sun * 0.97 {
                m.life = 0.;
            }
        }
        self.flares.retain(|m| m.life > 0.);
    }
    fn draw(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        let (groups, gap) = self.layout();
        let outer = Self::orbit_radius(groups.len().saturating_sub(1), gap);
        let az = self.time * 0.03 + gaze.0 * 0.35;
        let el = (0.55 - gaze.1 * 0.15).clamp(0.3, 0.8);
        // Fit the outer orbit across the width and its tilt down the height.
        let fov: f32 = 0.95;
        let half = (fov * 0.5).tan();
        let wide = (cv.cols as f32 / (cv.rows as f32 * cv.cam.aspect).max(1.)).min(1.6) * half;
        let dist = ((outer + 1.) / wide).max((outer * el.sin() + 2.) / half) * 1.02 + 1.;
        cv.cam = Cam::look(orbit([0., 0., 0.], az, el, dist), [0., 0., 0.], fov, cv.cols, cv.rows, cv.cam.aspect);
        let cam = cv.cam;
        let time = self.time;
        draw_sky(cv, &self.stars, time, sound.treble);
        // The sun, hotter and larger with total CPU.
        let total = self.load.total;
        let core = mix((255, 190, 80), (255, 245, 210), total);
        cv.sphere([0., 0., 0.], self.sun, &mut |hit, n, _| {
            let q = yaw(n, -time * 0.05);
            let g = noise3(add(mul(q, 4.), [0., time * 0.3, 0.])) * 0.6 + noise3(add(mul(q, 11.), [time * 0.5, 0., 0.])) * 0.4;
            let limb = dot(n, norm(sub(cam.pos, hit))).max(0.).powf(0.4);
            let l = limb * (0.55 + g * 0.6) * (1. + sound.bass * 0.3);
            Some((ramp(l * 0.95), scale(mix((230, 100, 30), core, g * 1.3), 0.4 + l * 0.7)))
        });
        if let Some((sx, sy, sz)) = cam.project([0., 0., 0.]) {
            let sr = self.sun * cam.f / sz;
            corona(cv, (sx, sy), sr, sz + self.sun * 0.9, time, core, 0.7 + total * 0.6 + sound.bass * 0.4, 0.7 + sound.treble * 0.3);
        }
        for m in &self.flares {
            let l = m.life * (0.7 + sound.treble * 0.4);
            cv.point(m.p, speck(l), scale((255, 170, 70), 0.35 + l * 0.7));
        }
        // Memory: an asteroid belt between the inner third and the rest.
        let mem = self.load.mem;
        let k = groups.len() / 3;
        let belt_r = Self::orbit_radius(k, gap) + gap * 0.5;
        let belt_color = grad(&[(0., (110, 200, 130)), (0.6, (230, 190, 90)), (0.9, (255, 90, 70))], mem);
        let count = (300. + mem * 3900.) as usize;
        for &(u, a0, y, seed) in self.belt.iter().take(count) {
            let r = belt_r + u * gap * 0.32;
            let a = a0 + time * 0.25 * (5. / r).powf(1.5);
            let tw = 0.5 + 0.5 * (time * 2. + seed * 40.).sin() * sound.treble;
            cv.point([r * a.cos(), y, r * a.sin()], if seed < 0.08 { '•' } else { '.' }, scale(belt_color, 0.35 + seed * 0.4 + tw * 0.3));
        }
        for (i, (load, name)) in groups.iter().enumerate() {
            let a = Self::orbit_radius(i, gap);
            let e = 0.03 + 0.05 * variant(i as u32 * 7 + 1);
            let tint = PLANET_TINTS[i % PLANET_TINTS.len()];
            let color = mix(tint, (255, 80, 50), load.powf(1.4));
            // The orbit, dotted, and a bright wake that lengthens with speed.
            let theta = self.phases.get(i).copied().unwrap_or(0.);
            let steps = (a * 10.) as usize;
            for s in 0..steps {
                let th = s as f32 / steps as f32 * TAU;
                cv.point(Self::orbit_point(i, a, e, th), '·', (34, 40, 56));
            }
            let wake = 0.3 + load * 2.;
            let ws = (wake * a * 5.) as usize + 2;
            for s in 0..ws {
                let f = s as f32 / ws as f32;
                let p = Self::orbit_point(i, a, e, theta - f * wake);
                cv.point(p, if f < 0.3 { '•' } else { '·' }, scale(color, 0.9 - f * 0.75));
            }
            let c = self.planet_at(i, gap);
            let pr = (0.55 + load * 0.5 + 0.15 * variant(i as u32 * 3 + 11)) * (1. + sound.bass * 0.12);
            let banded = i % 3 == 0;
            cv.sphere(c, pr, &mut |hit, n, _| {
                let l_dir = norm(mul(hit, -1.));
                let diff = dot(n, l_dir).max(0.);
                let tex = if banded {
                    0.6 + 0.4 * (n[1] * 9. + noise3(add(mul(n, 2.), [i as f32, time * 0.2, 0.])) * 3.).sin()
                } else {
                    0.55 + noise3(add(mul(n, 3.5), [i as f32 * 5., 0., 0.])) * 0.6
                };
                let l = 0.07 + diff * tex * 1.05;
                Some((ramp(l), scale(color, 0.25 + l * 0.9)))
            });
            if let Some((_, _, z)) = cam.project(c) {
                let rise = pr * cam.f / z + 1.5;
                let tag = if cv.cols >= 170 { format!("{name} {:.0}%", load * 100.) } else { format!("{:.0}%", load * 100.) };
                cv.label(c, rise, &tag, scale(color, 0.85));
            }
        }
        // Swap: comets, more of them as swap fills; treble stretches tails.
        let shown = 1 + (self.load.swap * 4.).round() as usize;
        for c in self.comets.iter().take(shown.min(self.comets.len())) {
            let mut ecc = c.m;
            for _ in 0..5 {
                ecc = c.m + c.e * ecc.sin();
            }
            let x = c.a * (ecc.cos() - c.e);
            let z = c.a * (1. - c.e * c.e).sqrt() * ecc.sin();
            let p = yaw(tilt([x, 0., z], c.inc), c.node);
            let away = norm(p);
            let tail = 1. + sound.treble * 2.5 + self.load.swap * 3. + 4. / len(p).max(1.);
            for s in 0..18 {
                let f = s as f32 / 18.;
                cv.point(add(p, mul(away, f * tail)), if s == 0 { '✦' } else { speck(1. - f) }, scale((170, 230, 255), 1. - f * 0.8));
            }
        }
        let hud = self.load.hud();
        cv.text(2, cv.rows as i32 - 2, 0., &hud, (150, 170, 200));
    }
}

// ================================================================ abyss
const PERIOD: f32 = 1024.;
/// A wavenumber that repeats exactly over the world's period.
fn kz(n: f32) -> f32 {
    TAU * n / PERIOD
}
fn floor_h(x: f32, z: f32) -> f32 {
    let big = noise2p(x / 16., z / 16., (PERIOD / 16.) as i32);
    let mid = noise2p(x / 4., z / 4., (PERIOD / 4.) as i32);
    let ripple = (z * kz(640.) + x * 0.35 + mid * 4.).sin() * 0.035 * (0.4 + big);
    big * 2.2 + mid * 0.45 + ripple - 2.
}
/// Above every point of `floor_h`: `big` and `mid` stay below 1 and the
/// ripple below 0.035 * 1.4, so the floor stays below 2.2 + 0.45 + 0.049 - 2
/// = 0.699. A point higher than this needs no `floor_h` to know it is above.
const FLOOR_TOP: f32 = 0.7;
fn caustic(x: f32, z: f32, t: f32) -> f32 {
    caustic_with(x, z, t, caustic_row(z, t), caustic_column(x, t))
}
/// The parts of `caustic` that depend on one coordinate only, so a lattice
/// can work them out once per row and once per column.
fn caustic_row(z: f32, t: f32) -> f32 {
    (z * kz(114.) + t * 0.5).sin()
}
fn caustic_column(x: f32, t: f32) -> f32 {
    (x * 0.8 - t * 0.4).sin()
}
fn caustic_with(x: f32, z: f32, t: f32, row: f32, column: f32) -> f32 {
    let c = (x * 1.1 + t * 0.9 + row).sin() * (z * kz(212.) - t * 0.7 + column).sin();
    (1. - c.abs()).powi(7)
}
struct Kelp {
    root: V,
    tall: f32,
    phase: f32,
    glow: bool,
}
/// A fish of one of the abyss's shoals; `kind` picks the shoal.
struct Fish {
    p: V,
    v: V,
    phase: f32,
    kind: usize,
}
/// The shoals: silver fish, a few large golden ones and glowing lanternfish.
/// Precomputed `(-depth * 0.065).exp()` LUT (256 entries covering `0..64` at 0.25 step, linearly interpolated).
fn abyss_fog(depth: f32) -> f32 {
    static LUT: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    let lut = LUT.get_or_init(|| std::array::from_fn(|i| (-(i as f32 * 0.25) * 0.065).exp()));
    if depth <= 0. {
        return 1.;
    }
    let idx = depth * 4.;
    if idx >= 255. {
        return (-depth * 0.065).exp();
    }
    let i = idx as usize;
    let f = idx - i as f32;
    lut[i] + (lut[i + 1] - lut[i]) * f
}

#[derive(Default)]
struct AbyssScratch {
    row_prev: Vec<Option<Vx>>,
    row: Vec<Option<Vx>>,
    row_prev_idx: Vec<u32>,
    row_idx: Vec<u32>,
    columns: Vec<f32>,
    shafts: Shafts,
}

/// Each is (how many, how wide, how high, how deep the shoal spreads, top speed).
const SHOALS: [(usize, V, f32); 3] = [(150, [2.8, 1., 2.], 4.5), (22, [3.8, 1.3, 3.2], 3.), (60, [2.2, 1.5, 2.2], 3.6)];
pub(crate) struct Abyss {
    time: f32,
    z: f32,
    cam_y: f32,
    plankton: Vec<V>,
    snow: Vec<V>,
    waves: Vec<(V, f32)>,
    plume: Vec<Mote>,
    manta: f32,
    school: Vec<Fish>,
    lamp: Cell<Option<V>>,
    heights: Cell<Lattice>,
    scratch: std::cell::RefCell<AbyssScratch>,
    cursor: Option<(f32, f32)>,
    last_gaze: (f32, f32),
    pulse: Pulse,
    rng: Rng,
}
/// Values on a window of an integer lattice, kept from frame to frame.
#[derive(Default)]
struct Lattice {
    x0: i32,
    z0: i32,
    w: usize,
    h: usize,
    v: Vec<f32>,
}
impl Lattice {
    /// The window of `w` by `h` points from (`x0`, `z0`), row by row: points
    /// the last window held are copied, the rest come from `f`.
    fn refresh(&mut self, x0: i32, z0: i32, w: usize, h: usize, f: impl Fn(i32, i32) -> f32) -> &[f32] {
        if (x0, z0, w, h) == (self.x0, self.z0, self.w, self.h) && self.v.len() == w * h {
            return &self.v;
        }
        let old = std::mem::take(&mut self.v);
        let held = |x: i32, z: i32| {
            let (i, j) = (x - self.x0, z - self.z0);
            (i >= 0 && j >= 0 && (i as usize) < self.w && (j as usize) < self.h).then(|| old[j as usize * self.w + i as usize])
        };
        let mut v = Vec::with_capacity(w * h);
        for j in 0..h as i32 {
            for i in 0..w as i32 {
                let (x, z) = (x0 + i, z0 + j);
                v.push(held(x, z).unwrap_or_else(|| f(x, z)));
            }
        }
        *self = Self { x0, z0, w, h, v };
        &self.v
    }
}
impl Abyss {
    fn new() -> Self {
        let mut rng = Rng::new();
        let z = rng.next() * PERIOD;
        let cam_y = floor_h(0., z) + 2.4;
        let box_point = |rng: &mut Rng| [rng.signed() * 16., cam_y - 3. + rng.next() * 7., z - 1. + rng.next() * 31.];
        let plankton = (0..5200).map(|_| box_point(&mut rng)).collect();
        let snow = (0..900).map(|_| box_point(&mut rng)).collect();
        let school = SHOALS
            .iter()
            .enumerate()
            .flat_map(|(kind, &(n, _, _))| (0..n).map(move |_| kind))
            .map(|kind| Fish { p: box_point(&mut rng), v: [0., 0., 0.], phase: rng.next() * TAU, kind })
            .collect();
        Self { time: 0., z, cam_y, plankton, snow, waves: vec![], plume: vec![], manta: rng.next() * TAU, school, lamp: Cell::new(None), heights: Cell::default(), scratch: Default::default(), cursor: None, last_gaze: (0., 0.), pulse: Pulse::default(), rng }
    }
    fn eye(&self) -> V {
        [(self.time * 0.05).sin() * 4., self.cam_y, self.z]
    }
    fn step(&mut self, dt: f32, sound: &Sound, cursor: Option<(f32, f32)>, gaze: (f32, f32)) {
        self.time += dt;
        self.cursor = cursor;
        let speed = 0.7 + sound.bass * 0.5;
        self.z += dt * speed;
        if self.z >= PERIOD {
            // The world repeats exactly; carry everything back with it.
            self.z -= PERIOD;
            for p in self.plankton.iter_mut().chain(self.snow.iter_mut()) {
                p[2] -= PERIOD;
            }
            for (c, _) in &mut self.waves {
                c[2] -= PERIOD;
            }
            for m in &mut self.plume {
                m.p[2] -= PERIOD;
            }
            for f in &mut self.school {
                f.p[2] -= PERIOD;
            }
        }
        let eye = self.eye();
        let ground = (0..4).map(|i| floor_h(eye[0], self.z + i as f32 * 1.5)).fold(f32::MIN, f32::max);
        self.cam_y += (ground + 2.3 - self.cam_y) * (1. - (-dt * 1.2).exp());
        let lamp = cursor.and(self.lamp.get());
        let t = self.time;
        let (lo_y, hi_y) = (self.cam_y - 3.5, self.cam_y + 4.5);
        for (i, p) in self.plankton.iter_mut().enumerate() {
            let k = i as f32;
            let mut v = [
                (p[2] * 0.3 + t * 0.2 + k).sin() * 0.18,
                (p[0] * 0.4 + t * 0.3 + k * 0.7).sin() * 0.07 + 0.02,
                (p[1] * 0.5 + t * 0.25 + k * 1.3).cos() * 0.12 - 0.05,
            ];
            if let Some(l) = lamp {
                // Drawn to the light.
                let d = sub(l, *p);
                let dist = len(d);
                if dist < 4. && dist > 0.2 {
                    v = add(v, mul(d, (1. - dist / 4.) * 0.6 / dist));
                }
            }
            *p = add(*p, mul(v, dt));
            if p[2] < self.z - 1.5 {
                p[2] += 31.;
            } else if p[2] > self.z + 30. {
                p[2] -= 31.;
            }
            if p[0] < eye[0] - 16. {
                p[0] += 32.;
            } else if p[0] > eye[0] + 16. {
                p[0] -= 32.;
            }
            if p[1] < lo_y {
                p[1] += 8.;
            } else if p[1] > hi_y {
                p[1] -= 8.;
            }
        }
        for p in &mut self.snow {
            p[1] -= dt * 0.18;
            p[0] += (t * 0.4 + p[2]).sin() * dt * 0.05;
            if (p[1] < FLOOR_TOP && p[1] < floor_h(p[0], p[2])) || p[1] < lo_y {
                p[1] = hi_y;
            }
            if p[2] < self.z - 1.5 {
                p[2] += 31.;
            }
            if p[0] < eye[0] - 16. {
                p[0] += 32.;
            } else if p[0] > eye[0] + 16. {
                p[0] -= 32.;
            }
        }
        // A beat sends a bioluminescent ring through the water.
        if let Some(k) = self.pulse.hit(sound.bass, dt) {
            let at = lamp.unwrap_or_else(|| [eye[0] + self.rng.signed() * 8., self.cam_y - 1.5, self.z + 6. + self.rng.next() * 14.]);
            if self.waves.len() < 5 {
                self.waves.push((at, 0.));
            }
            if let Some(l) = lamp {
                for _ in 0..(k * 60.) as usize {
                    let v = [self.rng.signed() * 0.8, 0.8 + self.rng.next() * 1.4, self.rng.signed() * 0.8];
                    self.plume.push(Mote { p: l, v, life: 1. });
                }
            }
        }
        for (_, age) in &mut self.waves {
            *age += dt;
        }
        self.waves.retain(|(_, a)| *a < 4.5);
        // The lamp stirs the sand as it moves.
        let moved = ((gaze.0 - self.last_gaze.0).powi(2) + (gaze.1 - self.last_gaze.1).powi(2)).sqrt() / dt.max(1e-3);
        self.last_gaze = gaze;
        if let Some(l) = lamp {
            let n = (moved * 40. * dt + self.rng.next() * 0.6) as usize;
            for _ in 0..n.min(30) {
                let v = [self.rng.signed() * 0.6, 0.5 + self.rng.next(), self.rng.signed() * 0.6];
                self.plume.push(Mote { p: add(l, [self.rng.signed() * 0.4, 0.05, self.rng.signed() * 0.4]), v, life: 1. });
            }
        }
        for m in &mut self.plume {
            m.v = mul(add(m.v, [0., -0.6 * dt, 0.]), (-dt * 0.9).exp());
            m.p = add(m.p, mul(m.v, dt));
            m.life -= dt * 0.3;
            if m.p[1] < FLOOR_TOP {
                let floor = floor_h(m.p[0], m.p[2]);
                if m.p[1] < floor {
                    m.p[1] = floor;
                    m.v = [0., 0., 0.];
                }
            }
        }
        self.plume.retain(|m| m.life > 0.);
        if self.plume.len() > 1500 {
            let extra = self.plume.len() - 1500;
            self.plume.drain(..extra);
        }
        self.manta += dt * 0.11 * (1. + sound.bass * 0.4);
        // A school wheels round a wandering leader, darts on the beat and
        // scatters from the lamp.
        // Each shoal follows its own leader at its own height and distance.
        let leads = [
            [eye[0] + (t * 0.23).sin() * 6., self.cam_y - 0.3 + (t * 0.37).sin() * 1.2, self.z + 10. + (t * 0.19).sin() * 4.],
            [eye[0] + (t * 0.15 + 2.).sin() * 7., self.cam_y + 0.7 + (t * 0.21).sin() * 0.8, self.z + 15. + (t * 0.11).sin() * 5.],
            [eye[0] + (t * 0.31 + 4.).sin() * 5., self.cam_y - 1.4 + (t * 0.43).sin() * 0.7, self.z + 7. + (t * 0.27).sin() * 3.],
        ];
        let dash = 1. + sound.bass * 1.5;
        for (i, f) in self.school.iter_mut().enumerate() {
            let k = i as f32;
            let (_, spread, top) = SHOALS[f.kind];
            let lead = leads[f.kind];
            let off = yaw([(k * 0.71).sin() * spread[0], (k * 1.37).cos() * spread[1], (k * 0.53).cos() * spread[2]], t * 0.45 + f.phase);
            let goal = add(lead, off);
            let mut acc = mul(sub(goal, f.p), 1.6);
            if let Some(l) = lamp {
                let away = sub(f.p, l);
                let d = len(away);
                if d < 3.5 {
                    acc = add(acc, mul(away, (3.5 - d) * 6. / d.max(0.2)));
                }
            }
            f.v = mul(add(f.v, mul(acc, dt)), (-dt * 1.4).exp());
            let speed = len(f.v);
            let top = top * dash;
            if speed > top {
                f.v = mul(f.v, top / speed);
            }
            f.p = add(f.p, mul(f.v, dt));
        }
    }
    fn bio(&self, p: V) -> f32 {
        self.waves
            .iter()
            .map(|&(c, age)| {
                let near = 1. - (len(sub(p, c)) - age * 5.).abs() / 1.;
                near.max(0.) * (1. - age / 4.5)
            })
            .sum()
    }
    fn draw(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        self.draw_with(
            cv,
            sound,
            gaze,
            crate::gpu_scene::gpu_active(crate::gpu_scene::SceneKind::Abyss),
        );
    }
    #[cfg(test)]
    fn draw_reference(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        self.draw_with(cv, sound, gaze, false);
    }
    #[cfg(test)]
    fn draw_gpu(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        self.draw_with(cv, sound, gaze, true);
    }
    fn draw_with(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32), gpu: bool) {
        let cursor = self.cursor.map(|_| gaze);
        let eye = self.eye();
        let t = self.time;
        let target = [eye[0] + (t * 0.07).sin() * 2. + gaze.0 * 1.2, self.cam_y - 1.3 - gaze.1 * 0.6, self.z + 7.];
        cv.cam = Cam::look(eye, target, 1.1, cv.cols, cv.rows, cv.cam.aspect);
        let cam = cv.cam;
        if gpu {
            cv.r.export_depth_with_scale(crate::gpu_scene::DEPTH_SCALE_ABYSS);
        }
        // Where the lamp meets the floor: march the cursor's ray.
        let lamp = cursor.and_then(|(gx, gy)| {
            let d = cam.ray((gx + 1.) * 0.5 * cv.cols as f32, (gy + 1.) * 0.5 * cv.rows as f32);
            let mut s = 0.3;
            while s < 40. {
                let p = add(eye, mul(d, s));
                if p[1] <= floor_h(p[0], p[2]) {
                    return Some(p);
                }
                s += 0.25 + s * 0.04;
            }
            None
        });
        self.lamp.set(lamp);
        let fog_col: Color = (3, 20, 38);
        let fog = abyss_fog;
        let sun = norm([0.5, 0.8, 0.25]);
        let caustic_gain = 0.75 + sound.treble * 0.6;
        let light_with = |p: V, n: V, ca: f32| -> (f32, f32, f32) {
            let diff = dot(n, sun).max(0.);
            let ca = ca * caustic_gain;
            let lamp_k = lamp.map_or(0., |l| {
                let d2 = (p[0] - l[0]).powi(2) + (p[2] - l[2]).powi(2);
                (-d2 / 2.4).exp() * 1.3
            });
            let bio = self.bio(p);
            (0.08 + diff * 0.62 + ca + lamp_k + bio * 0.8, lamp_k, bio)
        };
        let light_at = |p: V, n: V| light_with(p, n, caustic(p[0], p[2], t));
        // The sand: a world-fixed grid, so it never swims.
        let step = 0.6;
        let x_lo = ((eye[0] - 22.) / step).floor() as i32;
        let z_lo = ((self.z - 0.5) / step).floor() as i32;
        let (nx, nz) = (74usize, 58usize);
        let mut scratch = self.scratch.borrow_mut();
        let AbyssScratch { row_prev, row, row_prev_idx, row_idx, columns, shafts } = &mut *scratch;
        let sand: Color = (196, 170, 120);
        // Heights once per vertex, with a one-vertex border for the normals.
        // The lattice is fixed in the world, so a frame reuses what the last
        // one computed and works out only the rows and columns it uncovers.
        let w = nx + 2;
        let mut cache = self.heights.take();
        let heights = cache.refresh(x_lo - 1, z_lo - 1, w, nz + 2, |i, j| floor_h(i as f32 * step, j as f32 * step));
        columns.clear();
        columns.extend((0..nx).map(|i| caustic_column((x_lo + i as i32) as f32 * step, t)));
        // Far off, the lattice is finer than the cells it lands on: from the
        // first row closer than `GAP` cells to the one before, every other
        // row and column is enough. On a 2015 MacBook Pro at 60 fps this
        // took a tenth off the scene's frame, with no change a cell shows.
        const GAP: f32 = 1.5;
        let gap = GAP;
        let mid = nx / 2;
        let screen_y = |j: usize| {
            let (x, z) = ((x_lo + mid as i32) as f32 * step, (z_lo + j as i32) as f32 * step);
            cam.project([x, heights[(j + 1) * w + mid + 1], z]).map(|s| s.1)
        };
        let mut far_from = nz;
        if gap > 0. {
            let mut last = screen_y(0);
            for j in 1..nz {
                let here = screen_y(j);
                if let (Some(a), Some(b)) = (last, here) {
                    if (a - b).abs() < gap {
                        far_from = (j + 1) & !1;
                        break;
                    }
                }
                last = here;
            }
        }
        let mut gpu_verts: Vec<crate::gpu_scene::SceneVert> = Vec::new();
        let mut gpu_indices: Vec<u32> = Vec::new();
        let mut gpu_rock_texels: Vec<f32> = Vec::new();
        let sand_index_count: u32;
        if gpu {
            gpu_verts.reserve(nx * nz + 64);
            gpu_indices.reserve((nx - 1) * (nz - 1) * 6 + 96);
            row_prev_idx.clear();
            row_prev_idx.resize(nx, u32::MAX);
            row_idx.clear();
            row_idx.resize(nx, u32::MAX);
            for j in 0..nz {
                let far = j >= far_from;
                if far && j % 2 == 1 {
                    continue;
                }
                let stride = if far { 2 } else { 1 };
                let z = (z_lo + j as i32) as f32 * step;
                let wave = caustic_row(z, t);
                row_idx.clear();
                for i in 0..nx {
                    if i % stride != 0 {
                        row_idx.push(u32::MAX);
                        continue;
                    }
                    let x = (x_lo + i as i32) as f32 * step;
                    let at = |di: usize, dj: usize| heights[(j + dj) * w + i + di];
                    let h = at(1, 1);
                    let n = norm([(at(0, 1) - at(2, 1)) * 1.1, 0.6, (at(1, 0) - at(1, 2)) * 1.1]);
                    let p = [x, h, z];
                    let (l, lk, bio) = light_with(p, n, caustic_with(x, z, t, wave, columns[i]));
                    if let Some(vx) = cv.vx(p, [l, lk, bio]) {
                        let idx = gpu_verts.len() as u32;
                        gpu_verts.push(crate::gpu_scene::SceneVert {
                            x: vx.x,
                            y: vx.y,
                            w: vx.w,
                            a0: vx.a[0],
                            a1: vx.a[1],
                            a2: vx.a[2],
                            tag: 0,
                        });
                        row_idx.push(idx);
                    } else {
                        row_idx.push(u32::MAX);
                    }
                }
                if j > 0 {
                    let mut i = 0;
                    while i + stride < nx {
                        let (a, b, c, d) = (row_prev_idx[i], row_prev_idx[i + stride], row_idx[i], row_idx[i + stride]);
                        if a != u32::MAX && b != u32::MAX && c != u32::MAX && d != u32::MAX {
                            gpu_indices.extend_from_slice(&[a, b, c, b, d, c]);
                        }
                        i += stride;
                    }
                }
                std::mem::swap(row_idx, row_prev_idx);
            }
            sand_index_count = gpu_indices.len() as u32;
        } else {
            row_prev.clear();
            row_prev.reserve(nx);
            row.clear();
            row.reserve(nx);
            let mut paint = |a: [f32; 3], depth: f32| {
                let f = fog(depth);
                let base = mix(mix(sand, (255, 215, 160), a[1].min(1.)), (90, 230, 255), a[2].min(1.));
                let l = a[0];
                Some((block(l * f), mix(fog_col, scale(base, 0.3 + l * 0.75), f)))
            };
            for j in 0..nz {
                let far = j >= far_from;
                if far && j % 2 == 1 {
                    continue;
                }
                let stride = if far { 2 } else { 1 };
                let z = (z_lo + j as i32) as f32 * step;
                let wave = caustic_row(z, t);
                row.clear();
                for i in 0..nx {
                    if i % stride != 0 {
                        row.push(None);
                        continue;
                    }
                    let x = (x_lo + i as i32) as f32 * step;
                    let at = |di: usize, dj: usize| heights[(j + dj) * w + i + di];
                    let h = at(1, 1);
                    // Relief exaggerated for the light, so dunes read at a glance.
                    let n = norm([(at(0, 1) - at(2, 1)) * 1.1, 0.6, (at(1, 0) - at(1, 2)) * 1.1]);
                    let p = [x, h, z];
                    let (l, lk, bio) = light_with(p, n, caustic_with(x, z, t, wave, columns[i]));
                    row.push(cv.vx(p, [l, lk, bio]));
                }
                if j > 0 {
                    let mut i = 0;
                    while i + stride < nx {
                        if let (Some(a), Some(b), Some(c), Some(d)) = (row_prev[i], row_prev[i + stride], row[i], row[i + stride]) {
                            cv.tri(a, b, c, &mut paint);
                            cv.tri(b, d, c, &mut paint);
                        }
                        i += stride;
                    }
                }
                std::mem::swap(row, row_prev);
            }
            sand_index_count = 0;
        }
        self.heights.set(cache);
        // Boulders, half sunk, on an 8-unit lattice.
        let tile = 8.;
        let per = (PERIOD / tile) as i32;
        for tz in ((self.z - 2.) / tile).floor() as i32..=((self.z + 34.) / tile).floor() as i32 {
            for tx in ((eye[0] - 22.) / tile).floor() as i32..=((eye[0] + 22.) / tile).floor() as i32 {
                let id = hash3(tx, tz.rem_euclid(per), 11);
                if id > 0.16 {
                    continue;
                }
                let x = (tx as f32 + 0.2 + hash3(tx, tz.rem_euclid(per), 12) * 0.6) * tile;
                let z = (tz as f32 + 0.2 + hash3(tx, tz.rem_euclid(per), 13) * 0.6) * tile;
                let rad = 0.6 + id * 6.;
                let c = [x, floor_h(x, z) + rad * 0.35, z];
                if gpu {
                    let v = cam.view(c);
                    if v[2] <= rad + NEAR {
                        continue;
                    }
                    let Some((sx, sy, _)) = cam.screen(v) else {
                        continue;
                    };
                    let off = ((v[0] * v[0] + v[1] * v[1]).sqrt() / v[2]).min(2.);
                    let sr = rad / (v[2] - rad).max(NEAR) * cam.f * (1.1 + off * 0.5) + 1.;
                    let x0 = (sx - sr * cam.aspect).max(0.) as usize;
                    let x1 = ((sx + sr * cam.aspect).max(0.) as usize).min(cv.cols.saturating_sub(1));
                    let y0 = (sy - sr).max(0.) as usize;
                    let y1 = ((sy + sr).max(0.) as usize).min(cv.rows.saturating_sub(1));
                    if sx + sr * cam.aspect < 0. || sy + sr < 0. || x0 > x1 || y0 > y1 {
                        continue;
                    }
                    let rock_idx = (gpu_rock_texels.len() / 4) as u32;
                    gpu_rock_texels.extend_from_slice(&[c[0], c[1], c[2], rad]);
                    let w_quad = 1. / (v[2] - rad).max(NEAR);
                    let (fx0, fx1, fy0, fy1) = (x0 as f32, (x1 + 1) as f32, y0 as f32, (y1 + 1) as f32);
                    let base = gpu_verts.len() as u32;
                    gpu_verts.extend_from_slice(&[
                        crate::gpu_scene::SceneVert { x: fx0, y: fy0, w: w_quad, a0: 0., a1: 0., a2: 0., tag: rock_idx },
                        crate::gpu_scene::SceneVert { x: fx1, y: fy0, w: w_quad, a0: 0., a1: 0., a2: 0., tag: rock_idx },
                        crate::gpu_scene::SceneVert { x: fx0, y: fy1, w: w_quad, a0: 0., a1: 0., a2: 0., tag: rock_idx },
                        crate::gpu_scene::SceneVert { x: fx1, y: fy1, w: w_quad, a0: 0., a1: 0., a2: 0., tag: rock_idx },
                    ]);
                    gpu_indices.extend_from_slice(&[base, base + 1, base + 2, base + 1, base + 3, base + 2]);
                } else {
                    cv.sphere(c, rad, &mut |hit, n, depth| {
                        let (l, lk, bio) = light_at(hit, n);
                        let moss = noise3(mul(hit, 1.7));
                        let base = mix(mix((88, 92, 98), (70, 110, 80), moss), (255, 215, 160), lk.min(1.));
                        let base = mix(base, (90, 230, 255), bio.min(1.));
                        let f = fog(depth);
                        Some((block(l * f), mix(fog_col, scale(base, 0.25 + l * 0.7), f)))
                    });
                }
            }
        }
        // Kelp on a 4-unit lattice, swaying more with the bass.
        let tile = 4.;
        let per = (PERIOD / tile) as i32;
        for tz in ((self.z - 1.) / tile).floor() as i32..=((self.z + 30.) / tile).floor() as i32 {
            for tx in ((eye[0] - 18.) / tile).floor() as i32..=((eye[0] + 18.) / tile).floor() as i32 {
                let tzw = tz.rem_euclid(per);
                let id = hash3(tx, tzw, 21);
                if id > 0.2 {
                    continue;
                }
                let x = (tx as f32 + hash3(tx, tzw, 22)) * tile;
                let z = (tz as f32 + hash3(tx, tzw, 23)) * tile;
                let k = Kelp { root: [x, floor_h(x, z), z], tall: 1.4 + id * 12., phase: id * 40., glow: id < 0.05 };
                let segs = 9;
                let mut prev = k.root;
                for s in 1..=segs {
                    let f = s as f32 / segs as f32;
                    let sway = (t * 0.8 + k.phase + f * 2.2).sin() * 0.35 * f * (1. + sound.bass * 1.2);
                    let p = [k.root[0] + sway, k.root[1] + f * k.tall, k.root[2] + (t * 0.5 + k.phase).cos() * 0.15 * f];
                    let depth = cam.view(p)[2];
                    let fade = fog(depth);
                    let lk = lamp.map_or(0., |l| (-(len(sub(p, l)).powi(2)) / 3.).exp());
                    let color = mix(fog_col, scale(mix((95, 175, 80), (255, 220, 150), lk), 0.6 + lk * 0.5), fade.max(0.15));
                    let ch = if sway > 0.12 { ')' } else if sway < -0.12 { '(' } else { '|' };
                    cv.line(prev, p, Some(ch), color);
                    cv.line(add(prev, [0.14, 0., 0.]), add(p, [0.14, 0., 0.]), Some(ch), scale(color, 0.7));
                    prev = p;
                }
                if k.glow {
                    let l = 0.6 + sound.treble * 0.8 + (t * 2. + k.phase).sin() * 0.2;
                    cv.point(prev, speck(l), scale((120, 255, 220), l));
                }
            }
        }
        // The manta, gliding ahead and banking through its turns.
        let m = self.manta;
        let at = |m: f32| [eye[0] + m.sin() * 6., self.cam_y + 0.3 + (m * 2.3).sin() * 0.6, self.z + 13. + (m * 0.7).cos() * 3.];
        let (here, next) = (at(m), at(m + 0.01));
        let heading = norm(sub(next, here));
        let bank = (heading[0] * 1.2).clamp(-0.6, 0.6);
        let flap = (t * 1.7 * (1. + sound.bass * 0.8)).sin() * 0.55;
        let yaw_a = heading[0].atan2(heading[2]);
        let place = |p: V| add(here, yaw(rot_z(p, -bank), yaw_a));
        let pts = [
            [0., 0.05, 1.1],
            [0., 0., -0.9],
            [-0.4, 0.12, 0.15],
            [0.4, 0.12, 0.15],
            [-0.95, flap * 0.45, -0.05],
            [0.95, flap * 0.45, -0.05],
            [-1.8, flap, -0.35],
            [1.8, flap, -0.35],
        ]
        .map(|p| place(mul(p, 0.95)));
        let tris = [(0, 2, 3), (2, 1, 3), (0, 4, 2), (2, 4, 1), (0, 6, 4), (4, 6, 1), (0, 3, 5), (3, 1, 5), (0, 5, 7), (5, 1, 7)];
        for (a, b, c) in tris {
            let n = norm(cross(sub(pts[b], pts[a]), sub(pts[c], pts[a])));
            let l = 0.3 + dot(n, sun).abs() * 0.7 + self.bio(pts[a]) * 0.5;
            let (Some(va), Some(vb), Some(vc)) = (cv.vx(pts[a], [l, 0., 0.]), cv.vx(pts[b], [l, 0., 0.]), cv.vx(pts[c], [l, 0., 0.])) else { continue };
            cv.tri(va, vb, vc, &mut |a, depth| {
                let f = (-depth * 0.03).exp();
                Some((ramp(a[0] * f * 0.9), mix(fog_col, scale((115, 145, 180), 0.35 + a[0] * 0.8), f)))
            });
        }
        cv.line(pts[1], place([0., 0., -2.2]), Some('·'), (60, 80, 100));
        // Water: plankton, glowing where a ring passes or near the lamp.
        for (i, p) in self.plankton.iter().enumerate() {
            let Some((x, y, z)) = cam.project(*p) else { continue };
            // What `dot` would drop (off screen, behind something nearer or
            // under a window) is not shaded at all.
            if !cv.shows(x, y, z) {
                continue;
            }
            let f = fog(z);
            let tw = 0.5 + 0.5 * (t * 2.2 + i as f32).sin();
            let bio = self.bio(*p);
            let lk = lamp.map_or(0., |l| (1. - len(sub(*p, l)) / 4.).max(0.));
            let l = (0.25 + tw * 0.25 + sound.treble * 0.35 * tw + bio * 1.2 + lk) * (0.35 + 0.65 * f);
            let near = 1. / z.max(0.5);
            let ch = if near > 0.5 { 'o' } else if near > 0.2 { '°' } else { speck(l) };
            let color = mix((40, 120, 140), (120, 255, 240), (bio + lk).min(1.));
            cv.dot(x, y, z, ch, mix(fog_col, scale(color, 0.4 + l), f.max(0.3)));
        }
        for f in &self.school {
            let Some((x, y, z)) = cam.project(f.p) else { continue };
            let ahead = cam.project(add(f.p, mul(f.v, 0.1))).map_or(0., |a| a.0 - x);
            let fade = fog(z);
            let glint = 0.55 + 0.45 * (t * 3. + f.phase * 5.).sin().max(0.) * (0.4 + sound.bass);
            let right = ahead >= 0.;
            let dir = if right { 1. } else { -1. };
            match f.kind {
                0 => {
                    cv.dot(x, y, z, if right { '>' } else { '<' }, mix(fog_col, scale((175, 200, 220), glint), fade.max(0.25)));
                    if z < 6. {
                        // Near fish get a tail.
                        cv.dot(x - dir, y, z, '=', mix(fog_col, scale((140, 165, 190), glint), fade));
                    }
                }
                1 => {
                    // Large golden fish: a whole fish when near, a fleck far off.
                    let gold = mix(fog_col, scale((255, 175, 70), 0.5 + glint * 0.6), fade.max(0.3));
                    if z < 14. {
                        let body = if right { ['>', '<', '>'] } else { ['<', '>', '<'] };
                        for (j, ch) in body.into_iter().enumerate() {
                            cv.dot(x + j as f32 - 1., y, z, ch, gold);
                        }
                        if z < 7. {
                            cv.dot(x - dir * 2., y, z, if (t * 6. + f.phase).sin() > 0. { '/' } else { '\\' }, scale(gold, 0.8));
                        }
                    } else {
                        cv.dot(x, y, z, if right { '>' } else { '<' }, gold);
                    }
                }
                _ => {
                    // Lanternfish: a dim body behind a light that pulses
                    // with the treble and flares when a ring passes.
                    let lure = (0.5 + sound.treble * 0.8 + self.bio(f.p) * 1.5 + (t * 2.5 + f.phase).sin() * 0.2).min(1.6);
                    cv.dot(x, y, z, '·', mix(fog_col, (70, 95, 130), fade.max(0.25)));
                    cv.dot(x + dir, y, z - 0.01, speck(lure), mix(fog_col, scale((110, 255, 225), 0.4 + lure * 0.5), fade.max(0.5)));
                }
            }
        }
        for p in &self.snow {
            if let Some((x, y, z)) = cam.project(*p).filter(|&(x, y, z)| cv.shows(x, y, z)) {
                let f = fog(z);
                cv.dot(x, y, z, '.', mix(fog_col, (190, 200, 210), f * 0.8));
            }
        }
        for m in &self.plume {
            if let Some((x, y, z)) = cam.project(m.p).filter(|&(x, y, z)| cv.shows(x, y, z)) {
                let f = fog(z);
                cv.dot(x, y, z, if m.life > 0.7 { ':' } else { '·' }, mix(fog_col, scale(sand, 0.4 + m.life * 0.6), f));
            }
        }
        // Shafts of light from the surface, behind everything else. The
        // noise runs along one diagonal, so a frame samples its lattice once
        // per column of it rather than once per cell.
        let top = (cv.rows as f32 * 0.7) as usize;
        let aspect = cam.aspect;
        shafts.refresh(t * 0.08, gaze.0 * 0.4, (cv.cols as f32 / aspect + top as f32 * 0.55) * 0.22);
        let tick = (t * 4.) as i32;
        let treble_boost = 0.7 + sound.treble * 0.4;
        let x_step = 0.22 / aspect;
        if gpu {
            let lamp_u = lamp.map_or([0.0, 0.0, 0.0, 0.0], |l| [l[0], l[1], l[2], 1.0]);
            let mut waves_u = [[0.0f32; 4]; crate::gpu_scene::MAX_ABYSS_WAVES];
            let wave_count = self.waves.len().min(crate::gpu_scene::MAX_ABYSS_WAVES);
            for (dst, &(c, age)) in waves_u.iter_mut().zip(&self.waves[..wave_count]) {
                *dst = [c[0], c[1], c[2], age];
            }
            let gaze_x_off = gaze.0 * 0.4;
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            let mut mix_u32 = |v: u32| {
                h ^= v as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            };
            mix_u32(cv.cols as u32);
            mix_u32(cv.rows as u32);
            for v in [cam.pos, cam.fwd, cam.right, cam.up].iter().flatten() {
                mix_u32(v.to_bits());
            }
            for v in [cam.f, cam.cx, cam.cy, cam.aspect, t, caustic_gain, treble_boost, gaze_x_off] {
                mix_u32(v.to_bits());
            }
            for v in lamp_u {
                mix_u32(v.to_bits());
            }
            mix_u32(wave_count as u32);
            for wv in &waves_u[..wave_count] {
                for v in wv {
                    mix_u32(v.to_bits());
                }
            }
            mix_u32(tick as u32);
            mix_u32(shafts.base as u32);
            mix_u32(shafts.columns.len() as u32);
            mix_u32(gpu_verts.len() as u32);
            mix_u32(gpu_indices.len() as u32);
            mix_u32(sand_index_count);
            mix_u32(gpu_rock_texels.len() as u32);
            crate::gpu_scene::stage(crate::gpu_scene::GpuSceneFrame::Abyss(
                crate::gpu_scene::AbyssGpuFrame {
                    cols: cv.cols as u32,
                    rows: cv.rows as u32,
                    near: NEAR,
                    depth_scale: crate::gpu_scene::DEPTH_SCALE_ABYSS,
                    time: t,
                    caustic_gain,
                    cam_pos: cam.pos,
                    cam_right: cam.right,
                    cam_up: cam.up,
                    cam_fwd: cam.fwd,
                    cam: [cam.f, cam.cx, cam.cy, cam.aspect],
                    lamp: lamp_u,
                    wave_count: wave_count as u32,
                    waves: waves_u,
                    shaft_top: top as u32,
                    shaft_tick: tick,
                    shaft_base: shafts.base,
                    shaft_x_step: x_step,
                    shaft_gaze_x_off: gaze_x_off,
                    shaft_treble_boost: treble_boost,
                    shaft_columns: shafts.columns.clone(),
                    verts: gpu_verts,
                    indices: gpu_indices,
                    sand_index_count,
                    rock_texels: gpu_rock_texels,
                    print: h.max(1),
                },
            ));
            return;
        }
        let mask = cv.r.shared_mask();
        let full = [(0, cv.cols)];
        let inv_x_step = 1. / x_step;
        let max_k = shafts.columns.len() - 2;
        for y in 0..top {
            let spans = mask.as_deref().map_or(full.as_slice(), |m| m.row_spans(y));
            if spans.is_empty() {
                continue;
            }
            let fall = (1. - y as f32 / top as f32) * treble_boost;
            let y_off = y as f32 * 0.55 * 0.22 + gaze.0 * 0.4;
            let row_off = cv.r.row_offset(y);
            for &(x0, x1) in spans {
                let mut x = x0;
                while x < x1 {
                    let s0 = x as f32 * x_step + y_off;
                    let i = flo(s0);
                    let raw_k = i as i32 - shafts.base;
                    let k = (raw_k.max(0) as usize).min(max_k);
                    let (a, b) = (shafts.columns[k], shafts.columns[k + 1]);
                    // Because s3(t) in [0, 1], a + (b - a) * s3(t) <= max(a, b):
                    // skip the entire dark shaft lattice column without touching
                    // depth or hash3.
                    if a <= 0.64 && b <= 0.64 {
                        if raw_k >= max_k as i32 {
                            break;
                        }
                        let mut next_x = flo((i + 1. - y_off) * inv_x_step).max(0.) as usize;
                        while next_x > x + 1 && flo((next_x - 1) as f32 * x_step + y_off) > i {
                            next_x -= 1;
                        }
                        x = next_x.max(x + 1);
                        continue;
                    }
                    let next_i = i + 1.;
                    while x < x1 {
                        let s = x as f32 * x_step + y_off;
                        if s >= next_i {
                            break;
                        }
                        let n = a + (b - a) * s3(s - i);
                        if n > 0.64 {
                            let l = (n - 0.64) / 0.36 * fall;
                            // Dithered, so a shaft is a haze rather than a slab.
                            if l > 0.08 {
                                cv.r.dot_if_visible(row_off + x, 9e3, || {
                                    (hash3(x as i32, y as i32, tick) < l * 1.6)
                                        .then(|| (if l > 0.4 { '\\' } else { '·' }, scale((70, 140, 170), 0.25 + l * 0.6)))
                                });
                            }
                        }
                        x += 1;
                    }
                }
            }
        }
    }
}
/// `noise3([s, 0.5, z])` for every `s` of a frame: with y and z fixed the
/// noise is a smooth blend between one value per lattice column.
#[derive(Default)]
struct Shafts {
    base: i32,
    columns: Vec<f32>,
}
impl Shafts {
    #[cfg(test)]
    fn new(z: f32, from: f32, span: f32) -> Self {
        let mut s = Self::default();
        s.refresh(z, from, span);
        s
    }
    fn refresh(&mut self, z: f32, from: f32, span: f32) {
        let (zi, fz) = (z.floor() as i32, s3(z - z.floor()));
        let base = from.floor() as i32;
        self.base = base;
        self.columns.clear();
        self.columns.extend((0..span.max(0.) as i32 + 3).map(|k| {
            let at = |z: i32| (hash3(base + k, 0, z) + hash3(base + k, 1, z)) * 0.5;
            at(zi) + (at(zi + 1) - at(zi)) * fz
        }));
    }
    #[cfg(test)]
    fn at(&self, s: f32) -> f32 {
        let i = flo(s);
        let k = ((i as i32 - self.base).max(0) as usize).min(self.columns.len() - 2);
        let (a, b) = (self.columns[k], self.columns[k + 1]);
        a + (b - a) * s3(s - i)
    }
}
/// Rotation about the z axis.
fn rot_z(p: V, a: f32) -> V {
    let (s, c) = a.sin_cos();
    [p[0] * c - p[1] * s, p[0] * s + p[1] * c, p[2]]
}

// ========================================================== load canyon
pub(crate) fn canyon_ramp() -> &'static [Color; 256] {
    static RAMP: std::sync::OnceLock<[Color; 256]> = std::sync::OnceLock::new();
    RAMP.get_or_init(|| {
        std::array::from_fn(|k| {
            grad(
                &[
                    (0., (45, 30, 100)),
                    (0.25, (40, 160, 190)),
                    (0.55, (225, 60, 170)),
                    (0.8, (255, 150, 50)),
                    (1., (255, 245, 210)),
                ],
                k as f32 / 255.,
            )
        })
    })
}

/// Precomputed `(-depth * 0.02).exp()` LUT (256 entries covering `0..128` at 0.5 step, linearly interpolated).
#[inline]
fn canyon_fade(depth: f32) -> f32 {
    static LUT: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    let lut = LUT.get_or_init(|| std::array::from_fn(|i| (-(i as f32 * 0.5) * 0.02).exp()));
    if depth <= 0. {
        return 1.;
    }
    let idx = depth * 2.;
    if idx >= 255. {
        return (-depth * 0.02).exp();
    }
    let i = idx as usize;
    let f = idx - i as f32;
    lut[i] + (lut[i + 1] - lut[i]) * f
}

struct CanyonScratch {
    pushed: u64,
    nx: usize,
    sub_n: usize,
    rows: usize,
    valid: bool,
    qs: Vec<f32>,
    ridge: Vec<f32>,
    fade_k: Vec<f32>,
    base_v: Vec<f32>,
    grain: Vec<f32>,
    static_ceiling: f32,
    static_h: Vec<f32>,
    swell: Vec<f32>,
    heights: Vec<f32>,
    prev: Vec<Option<Vx>>,
    cur: Vec<Option<Vx>>,
    prev_idx: Vec<u32>,
    cur_idx: Vec<u32>,
}

impl Default for CanyonScratch {
    fn default() -> Self {
        Self {
            pushed: 0,
            nx: 0,
            sub_n: 0,
            rows: 0,
            valid: false,
            qs: Vec::new(),
            ridge: Vec::new(),
            fade_k: Vec::new(),
            base_v: Vec::new(),
            grain: Vec::new(),
            static_ceiling: f32::NAN,
            static_h: Vec::new(),
            swell: Vec::new(),
            heights: Vec::new(),
            prev: Vec::new(),
            cur: Vec::new(),
            prev_idx: Vec::new(),
            cur_idx: Vec::new(),
        }
    }
}

pub(crate) struct Canyon {
    load: SysLoad,
    hist: VecDeque<Vec<f32>>,
    pushed: u64,
    clock: f32,
    time: f32,
    ceiling: f32,
    sparks: Vec<Mote>,
    /// Dust and embers drifting over the whole canyon, carried back with it.
    drift: Vec<V>,
    scratch: std::cell::RefCell<CanyonScratch>,
    pulse: Pulse,
    rng: Rng,
}
const HISTORY: usize = 96;
const DRIFT: usize = 1400;
const TICK: f32 = 0.25;
const LANES: usize = 24;
const LANE_W: f32 = 1.3;
const ROW_D: f32 = 0.42;
const PEAK: f32 = 4.2;
impl Canyon {
    fn new() -> Self {
        let load = SysLoad::new();
        let first: Vec<f32> = SysLoad::groups(&load.target, LANES).into_iter().map(|(v, _)| v).collect();
        let hist = (0..HISTORY).map(|_| first.clone()).collect();
        let mut rng = Rng::new();
        let width = first.len().max(1) as f32 * LANE_W;
        let drift = (0..DRIFT).map(|_| [rng.next() * width, rng.next() * (PEAK + 3.), rng.next() * HISTORY as f32 * ROW_D]).collect();
        Self { load, hist, pushed: 0, clock: 0., time: 0., ceiling: 0.25, sparks: vec![], drift, scratch: Default::default(), pulse: Pulse::default(), rng }
    }
    fn step(&mut self, dt: f32, sound: &Sound) {
        self.time += dt;
        self.load.step(dt);
        self.clock += dt;
        while self.clock >= TICK {
            self.clock -= TICK;
            let row: Vec<f32> = SysLoad::groups(&self.load.cores, LANES).into_iter().map(|(v, _)| v).collect();
            if self.hist.front().is_some_and(|f| f.len() != row.len()) {
                self.hist.clear();
            }
            self.hist.push_front(row);
            self.hist.truncate(HISTORY);
            self.pushed += 1;
        }
        // Small loads still make relief: the scale follows the recent peak.
        let peak = self.hist.iter().flatten().fold(0f32, |m, &v| m.max(v));
        let target = peak.max(0.1);
        self.ceiling += (target - self.ceiling) * (1. - (-dt * 0.8).exp());
        let beat = self.pulse.hit(sound.bass, dt);
        if let Some(front) = self.hist.front() {
            for (i, &v) in front.iter().enumerate() {
                let rate = (0.6 + (v / self.ceiling).powi(2) * 30.) * (1. + sound.bass * 2.5) + beat.map_or(0., |k| k * 70.);
                let count = (rate * dt + self.rng.next()) as usize;
                for _ in 0..count.min(40) {
                    if self.sparks.len() >= 5000 {
                        break;
                    }
                    let x = (i as f32 + 0.5) * LANE_W;
                    let h = PEAK * v / self.ceiling;
                    self.sparks.push(Mote {
                        p: [x + self.rng.signed() * 0.2, h, 0.1],
                        v: [self.rng.signed() * 0.6, 2. + self.rng.next() * 3. + sound.bass * 3., 0.4 + self.rng.next() * 0.8],
                        life: 1.,
                    });
                }
            }
        }
        for m in &mut self.sparks {
            m.v[1] -= 4. * dt;
            m.p = add(m.p, mul(m.v, dt));
            m.life -= dt * 0.7;
        }
        self.sparks.retain(|m| m.life > 0. && m.p[1] > -0.5);
        // The dust rides back with the history and lifts on the bass.
        let width = self.hist.front().map_or(1, |f| f.len().max(1)) as f32 * LANE_W;
        let length = HISTORY as f32 * ROW_D;
        let (t, flow) = (self.time, ROW_D / TICK);
        for (i, p) in self.drift.iter_mut().enumerate() {
            let k = i as f32;
            p[0] += (p[2] * 0.4 + t * 0.3 + k).sin() * dt * (0.3 + sound.bass * 1.2);
            p[1] += ((p[0] * 0.5 + t * 0.4 + k * 0.7).sin() * 0.25 + sound.bass * 0.6 - 0.05) * dt;
            p[2] += flow * dt;
            if p[2] > length {
                p[2] -= length;
            }
            p[0] = p[0].rem_euclid(width);
            if p[1] > PEAK + 3. || p[1] < 0. {
                p[1] = p[1].rem_euclid(PEAK + 3.);
            }
        }
    }
    fn height(&self, k: usize, q: f32, sound: &Sound) -> f32 {
        let row = &self.hist[k.min(self.hist.len() - 1)];
        let n = row.len().max(1);
        let f = (q - 0.5).clamp(0., n as f32 - 1.);
        let i0 = flo(f) as usize;
        let i1 = (i0 + 1).min(n - 1);
        let s = s3(f - i0 as f32);
        let v = row.get(i0).copied().unwrap_or(0.) * (1. - s) + row.get(i1).copied().unwrap_or(0.) * s;
        let ridge = 0.55 + 0.45 * (TAU * (q - 0.5)).cos();
        let live = sound.bass * 0.4 * (q * 2.7 + self.time * 6.).sin() * (-(k as f32) * 0.25).exp();
        // Square root: an idle core still shows relief beside a busy one.
        let grain = noise2p(q * 1.7, (self.pushed as f32 - k as f32) * 0.35, 1 << 20) * 0.18;
        PEAK * (v / self.ceiling).clamp(0., 1.).sqrt() * ridge + 0.05 + grain + live
    }
    /// Refresh the cached lattice in `scratch`: base `v` and `noise2p` grain
    /// only recompute when `hist` advances (`self.pushed` changes) or lattice
    /// dimensions change (~93% of frames reuse them directly!).
    fn refresh_heights(&self, scratch: &mut CanyonScratch, nx: usize, sub: usize, sound: &Sound) {
        let rows = self.hist.len();
        if !scratch.valid || scratch.pushed != self.pushed || scratch.nx != nx || scratch.sub_n != sub || scratch.rows != rows {
            scratch.pushed = self.pushed;
            scratch.nx = nx;
            scratch.sub_n = sub;
            scratch.rows = rows;
            scratch.valid = true;
            scratch.static_ceiling = f32::NAN;
            scratch.qs.clear();
            scratch.qs.extend((0..nx).map(|i| i as f32 / sub as f32));
            scratch.ridge.clear();
            scratch.ridge.extend(scratch.qs.iter().map(|q| 0.55 + 0.45 * (TAU * (q - 0.5)).cos()));
            scratch.fade_k.clear();
            scratch.fade_k.extend((0..rows).map(|k| (-(k as f32) * 0.25).exp()));
            scratch.base_v.clear();
            scratch.base_v.reserve(nx * rows);
            scratch.grain.clear();
            scratch.grain.reserve(nx * rows);
            for (k, row) in self.hist.iter().enumerate() {
                let n = row.len().max(1);
                let zg = (self.pushed as f32 - k as f32) * 0.35;
                for &q in &scratch.qs {
                    let f = (q - 0.5).clamp(0., n as f32 - 1.);
                    let i0 = flo(f) as usize;
                    let i1 = (i0 + 1).min(n - 1);
                    let s = s3(f - i0 as f32);
                    let v = row.get(i0).copied().unwrap_or(0.) * (1. - s) + row.get(i1).copied().unwrap_or(0.) * s;
                    scratch.base_v.push(v);
                    scratch.grain.push(0.05 + noise2p(q * 1.7, zg, 1 << 20) * 0.18);
                }
            }
        }
        if (self.ceiling - scratch.static_ceiling).abs() > 1e-6 || scratch.static_ceiling.is_nan() {
            scratch.static_ceiling = self.ceiling;
            let inv_ceil = 1. / self.ceiling;
            scratch.static_h.clear();
            scratch.static_h.reserve(nx * rows);
            for k in 0..rows {
                let off = k * nx;
                for i in 0..nx {
                    let v = scratch.base_v[off + i];
                    scratch.static_h.push(PEAK * (v * inv_ceil).clamp(0., 1.).sqrt() * scratch.ridge[i] + scratch.grain[off + i]);
                }
            }
        }
        if sound.bass > 0. {
            scratch.swell.clear();
            scratch.swell.extend(scratch.qs.iter().map(|q| sound.bass * 0.4 * (q * 2.7 + self.time * 6.).sin()));
            scratch.heights.clear();
            scratch.heights.reserve(nx * rows);
            for k in 0..rows {
                let off = k * nx;
                let fade = scratch.fade_k[k];
                for i in 0..nx {
                    scratch.heights.push(scratch.static_h[off + i] + scratch.swell[i] * fade);
                }
            }
        }
    }
    /// `height` over the whole lattice, `sub` vertices to a lane.
    #[cfg(test)]
    fn heights(&self, nx: usize, sub: usize, sound: &Sound) -> Vec<f32> {
        let mut scratch = self.scratch.borrow_mut();
        self.refresh_heights(&mut scratch, nx, sub, sound);
        if sound.bass > 0. {
            scratch.heights.clone()
        } else {
            scratch.static_h.clone()
        }
    }
    fn draw(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        self.draw_with(
            cv,
            sound,
            gaze,
            crate::gpu_scene::gpu_active(crate::gpu_scene::SceneKind::Canyon),
        );
    }
    #[cfg(test)]
    fn draw_reference(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        self.draw_with(cv, sound, gaze, false);
    }
    #[cfg(test)]
    fn draw_gpu(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32)) {
        self.draw_with(cv, sound, gaze, true);
    }
    fn draw_with(&self, cv: &mut Canvas, sound: &Sound, gaze: (f32, f32), gpu: bool) {
        let Some(front) = self.hist.front() else { return };
        let n = front.len().max(1);
        let width = n as f32 * LANE_W;
        // The whole canyon is the stage: the cursor swings the camera nearly
        // all the way round and from low over the ridges to high above, so
        // the newest relief can be watched from afar and from behind.
        let length = self.hist.len() as f32 * ROW_D;
        let target = [width * 0.5, 1.2, length * 0.42];
        let az = gaze.0 * 2.9 + (self.time * 0.04).sin() * 0.35;
        let el = (0.35 - gaze.1 * 0.4).clamp(0.14, 1.2);
        let dist = width.max(length) * 0.62 + 4.;
        cv.cam = Cam::look(orbit(target, az, el, dist), target, 1.1, cv.cols, cv.rows, cv.cam.aspect);
        let cam = cv.cam;
        // Cells across one lane on screen. Each lane's ridge is a tent, so
        // two triangles across it draw the same shape as four: four only
        // pay where a lane is wide enough for the curve between lanes to show.
        let spacing = cam.project([LANE_W, 0., 0.]).zip(cam.project([0., 0., 0.])).map_or(0., |(a, b)| (a.0 - b.0).abs());
        let sub_n = if spacing < 14. { 2usize } else { 4 };
        let nx = n * sub_n + 1;
        let scroll = self.clock / TICK;
        let water = self.load.mem * PEAK;
        let light = norm([-0.45, 0.85, -0.4]);
        let rows = self.hist.len();
        let mut scratch = self.scratch.borrow_mut();
        self.refresh_heights(&mut scratch, nx, sub_n, sound);
        let hx = LANE_W / sub_n as f32;
        let ceiling = self.ceiling;
        if gpu {
            cv.r.export_depth_with_scale(crate::gpu_scene::DEPTH_SCALE_CANYON);
            let CanyonScratch { static_h, heights: dyn_h, prev_idx, cur_idx, .. } = &mut *scratch;
            let heights: &[f32] = if sound.bass > 0. { dyn_h } else { static_h };
            let mut verts = Vec::with_capacity(rows * nx);
            let mut indices = Vec::with_capacity(rows.saturating_sub(1) * nx.saturating_sub(1) * 6);
            prev_idx.clear();
            prev_idx.resize(nx, u32::MAX);
            cur_idx.clear();
            cur_idx.resize(nx, u32::MAX);
            for k in 0..rows {
                let z = (k as f32 + scroll) * ROW_D;
                let stamp = (self.pushed as i64 - k as i64).rem_euclid(16) == 0;
                let stamp_a = if stamp { 0.6 } else { 0. };
                for i in 0..nx {
                    let h = heights[k * nx + i];
                    let left = heights[k * nx + i.saturating_sub(1)];
                    let right = heights[k * nx + (i + 1).min(nx - 1)];
                    let near = heights[k.saturating_sub(1) * nx + i];
                    let far = heights[(k + 1).min(rows - 1) * nx + i];
                    let nrm = norm([left - right, 2. * hx, near - far]);
                    let l = 0.22 + dot(nrm, light).max(0.) * 0.85;
                    if let Some(vx) = cv.vx([i as f32 * hx, h, z], [l, h, stamp_a]) {
                        let idx = verts.len() as u32;
                        verts.push(crate::gpu_scene::SceneVert {
                            x: vx.x,
                            y: vx.y,
                            w: vx.w,
                            a0: vx.a[0],
                            a1: vx.a[1],
                            a2: vx.a[2],
                            tag: 0,
                        });
                        cur_idx[i] = idx;
                    } else {
                        cur_idx[i] = u32::MAX;
                    }
                }
                if k > 0 {
                    for i in 0..nx - 1 {
                        let (a, b, c, d) = (prev_idx[i], prev_idx[i + 1], cur_idx[i], cur_idx[i + 1]);
                        if a != u32::MAX && b != u32::MAX && c != u32::MAX && d != u32::MAX {
                            indices.extend_from_slice(&[a, b, c, b, d, c]);
                        }
                    }
                }
                std::mem::swap(prev_idx, cur_idx);
                if stamp && k > 0 {
                    let secs = k as f32 * TICK;
                    cv.label([-0.6, 0., z], 0., &format!("-{secs:.0}s"), (110, 120, 150));
                }
            }
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            let mut mix_u32 = |v: u32| {
                h ^= v as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            };
            mix_u32(cv.cols as u32);
            mix_u32(cv.rows as u32);
            for v in [cam.pos, cam.fwd, cam.right, cam.up].iter().flatten() {
                mix_u32(v.to_bits());
            }
            for v in [water, ceiling, scroll, self.time, sound.bass, cam.f, cam.aspect] {
                mix_u32(v.to_bits());
            }
            mix_u32(self.pushed as u32);
            mix_u32((self.pushed >> 32) as u32);
            mix_u32(verts.len() as u32);
            mix_u32(indices.len() as u32);
            crate::gpu_scene::stage(crate::gpu_scene::GpuSceneFrame::Canyon(
                crate::gpu_scene::CanyonGpuFrame {
                    cols: cv.cols as u32,
                    rows: cv.rows as u32,
                    water,
                    peak: PEAK,
                    near: NEAR,
                    depth_scale: crate::gpu_scene::DEPTH_SCALE_CANYON,
                    verts,
                    indices,
                    print: h.max(1),
                },
            ));
        } else {
            // The height ramp, hoisted to a static OnceLock table.
            let ramp = canyon_ramp();
            let mut paint = |a: [f32; 3], depth: f32| {
                let h = a[1];
                let v = (h / PEAK).clamp(0., 1.);
                let base = ramp[(v * 255. + 0.5) as usize];
                let mut color = scale(base, 0.3 + a[0] * 0.85 + a[2] * 0.5);
                // The shore: where memory's level meets the terrain.
                let shore = 1. - (h - water).abs() / 0.12;
                if shore > 0. {
                    return Some(('~', mix(color, (140, 220, 255), 0.5 + shore * 0.5)));
                }
                if h < water {
                    color = mix(color, (30, 80, 170), ((water - h) / 2.).min(0.4));
                }
                let f = canyon_fade(depth);
                Some((block((a[0] * 0.8 + a[2] * 0.3) * (0.4 + 0.6 * f)), scale(color, 0.35 + 0.65 * f)))
            };
            let CanyonScratch { static_h, heights: dyn_h, prev, cur, .. } = &mut *scratch;
            let heights: &[f32] = if sound.bass > 0. { dyn_h } else { static_h };
            prev.clear();
            prev.resize(nx, None);
            cur.clear();
            cur.resize(nx, None);
            for k in 0..rows {
                let z = (k as f32 + scroll) * ROW_D;
                let stamp = (self.pushed as i64 - k as i64).rem_euclid(16) == 0;
                for i in 0..nx {
                    let h = heights[k * nx + i];
                    let left = heights[k * nx + i.saturating_sub(1)];
                    let right = heights[k * nx + (i + 1).min(nx - 1)];
                    let near = heights[k.saturating_sub(1) * nx + i];
                    let far = heights[(k + 1).min(rows - 1) * nx + i];
                    let nrm = norm([left - right, 2. * hx, near - far]);
                    let l = 0.22 + dot(nrm, light).max(0.) * 0.85;
                    cur[i] = cv.vx([i as f32 * hx, h, z], [l, h, if stamp { 0.6 } else { 0. }]);
                }
                if k > 0 {
                    for i in 0..nx - 1 {
                        if let (Some(a), Some(b), Some(c), Some(d)) = (prev[i], prev[i + 1], cur[i], cur[i + 1]) {
                            cv.tri(a, b, c, &mut paint);
                            cv.tri(b, d, c, &mut paint);
                        }
                    }
                }
                std::mem::swap(prev, cur);
                if stamp && k > 0 {
                    let secs = k as f32 * TICK;
                    cv.label([-0.6, 0., z], 0., &format!("-{secs:.0}s"), (110, 120, 150));
                }
            }
        }
        drop(scratch);
        // Memory floods the canyon; bass ripples the surface.
        let mut wz = 0.;
        while wz < rows as f32 * ROW_D {
            let mut wx = 0.;
            while wx <= width {
                let wave = (wx * 1.3 + self.time * 2.) .sin() * (wz * 0.9 - self.time * 1.4).cos();
                let y = water + wave * (0.05 + sound.bass * 0.25);
                let tw = 0.5 + 0.5 * (wx * 7.1 + wz * 3.3 + self.time * 3.).sin();
                let l = 0.35 + tw * sound.treble * 0.7;
                if wave > 0.2 {
                    cv.point([wx, y, wz], '~', scale((80, 150, 240), l));
                }
                wx += 0.9;
            }
            wz += 1.7;
        }
        for m in &self.sparks {
            let l = m.life * (0.8 + sound.treble * 0.5);
            cv.point(m.p, speck(l), scale((255, 220, 150), 0.4 + l * 0.7));
        }
        for (i, p) in self.drift.iter().enumerate() {
            let tw = 0.5 + 0.5 * (self.time * 2.5 + i as f32 * 1.7).sin();
            let l = 0.3 + tw * (0.3 + sound.treble * 0.5);
            let color = grad(&[(0., (90, 140, 220)), (0.5, (220, 110, 200)), (1., (255, 200, 120))], p[1] / (PEAK + 3.));
            cv.point(*p, if tw > 0.9 { '+' } else { speck(l) }, scale(color, 0.3 + l * 0.6));
        }
        let groups = SysLoad::groups(&self.load.cores, LANES);
        for (i, (v, name)) in groups.iter().enumerate() {
            let x = (i as f32 + 0.5) * LANE_W;
            let h = self.height(0, i as f32 + 0.5, sound);
            if spacing >= 5. {
                cv.label([x, h, 0.], 1.5, &format!("{:.0}%", v * 100.), (235, 235, 245));
            }
            if spacing >= 7. {
                cv.label([x, 0., -0.8], 0., name, (130, 140, 170));
            }
        }
        let hud = self.load.hud();
        cv.text(2, cv.rows as i32 - 2, 0., &hud, (150, 170, 200));
        cv.text(2, 1, 0., &format!("scale {:.0}%   water = RAM {:.0}%", ceiling * 100., self.load.mem * 100.), (110, 120, 150));
    }
}

// ============================================================== dispatch
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Which {
    Horizon,
    Supernova,
    Solar,
    Abyss,
    Canyon,
    City,
    Grid,
    Silicon,
}
pub(crate) enum Deep {
    Horizon(Horizon),
    Supernova(Supernova),
    Solar(Solar),
    Abyss(Abyss),
    Canyon(Canyon),
    City(cyber::NeonCity),
    Grid(cyber::PacketGrid),
    Silicon(cyber::Silicon),
}
impl Deep {
    pub(crate) fn new(which: Which) -> Self {
        match which {
            Which::Horizon => Self::Horizon(Horizon::new()),
            Which::Supernova => Self::Supernova(Supernova::new()),
            Which::Solar => Self::Solar(Solar::new()),
            Which::Abyss => Self::Abyss(Abyss::new()),
            Which::Canyon => Self::Canyon(Canyon::new()),
            Which::City => Self::City(cyber::NeonCity::new()),
            Which::Grid => Self::Grid(cyber::PacketGrid::new()),
            Which::Silicon => Self::Silicon(cyber::Silicon::new()),
        }
    }
    /// `cursor` is the smoothed pointer in -1..1 when there is one.
    pub(crate) fn step(&mut self, dt: f32, sound: &Sound, cursor: Option<(f32, f32)>, gaze: (f32, f32)) {
        match self {
            Self::Horizon(s) => s.step(dt, sound, cursor),
            Self::Supernova(s) => s.step(dt, sound),
            Self::Solar(s) => s.step(dt, sound),
            Self::Abyss(s) => s.step(dt, sound, cursor, gaze),
            Self::Canyon(s) => s.step(dt, sound),
            Self::City(s) => s.tick(dt, sound, cursor, gaze),
            Self::Grid(s) => s.tick(dt, sound, cursor, gaze),
            Self::Silicon(s) => s.tick(dt, sound, cursor, gaze),
        }
    }
    pub(crate) fn draw(&self, r: &mut Raster, cols: usize, rows: usize, aspect: f32, sound: &Sound, gaze: (f32, f32)) {
        if cols < 2 || rows < 2 {
            return;
        }
        let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, aspect);
        let mut cv = Canvas { r, cols, rows, cam };
        match self {
            Self::Horizon(s) => s.draw(&mut cv, sound, gaze),
            Self::Supernova(s) => s.draw(&mut cv, sound, gaze),
            Self::Solar(s) => s.draw(&mut cv, sound, gaze),
            Self::Abyss(s) => s.draw(&mut cv, sound, gaze),
            Self::Canyon(s) => s.draw(&mut cv, sound, gaze),
            Self::City(s) => s.paint(&mut cv, sound),
            Self::Grid(s) => s.paint(&mut cv, sound),
            Self::Silicon(s) => s.paint(&mut cv, sound),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn frame(scene: &Deep, cols: usize, rows: usize) -> Vec<crate::asm_direct_bridge::DirectCell> {
        frame_at(scene, cols, rows, (0.2, -0.1))
    }
    fn frame_at(scene: &Deep, cols: usize, rows: usize, gaze: (f32, f32)) -> Vec<crate::asm_direct_bridge::DirectCell> {
        let mut r = Raster::new(cols, rows);
        scene.draw(&mut r, cols, rows, 2.0, &Sound::default(), gaze);
        let mut out = vec![];
        r.recycle_visible(&mut out);
        out
    }

    #[test]
    fn the_abyss_floor_stays_under_its_bound() {
        let mut top = f32::MIN;
        for i in 0..400 {
            for j in 0..4096 {
                top = top.max(floor_h(i as f32 * 0.37 - 70., j as f32 * 0.25 + 0.013 * i as f32));
            }
        }
        assert!(top < FLOOR_TOP, "{top}");
    }

    #[test]
    fn the_canyon_lattice_matches_its_heights_one_by_one() {
        let mut c = Canyon::new();
        let loud = Sound { bass: 0.7, treble: 0.3 };
        for _ in 0..30 {
            c.step(0.1, &loud);
        }
        let n = c.hist.front().unwrap().len().max(1);
        for sub in [2, 4] {
            let nx = n * sub + 1;
            let all = c.heights(nx, sub, &loud);
            for k in 0..c.hist.len() {
                for i in 0..nx {
                    let one = c.height(k, i as f32 / sub as f32, &loud);
                    assert!((all[k * nx + i] - one).abs() < 1e-4, "row {k} column {i}: {} vs {one}", all[k * nx + i]);
                }
            }
        }
    }
    // cargo test --release horizon_draw_cost -- --ignored --nocapture
    #[test]
    #[ignore = "manual cost report"]
    fn horizon_draw_cost() {
        let (cols, rows) = (936, 279);
        let mut h = Horizon::new();
        let loud = Sound { bass: 0.8, treble: 0.4 };
        let quiet = Sound::default();
        for i in 0..240 {
            h.step(1. / 60., if i % 7 < 3 { &loud } else { &quiet }, Some((0.1, 0.2)));
        }
        let scene = Deep::Horizon(h);
        let mut r = Raster::new(cols, rows);
        let mut out = vec![];
        for _ in 0..5 {
            scene.draw(&mut r, cols, rows, 2.17, &loud, (0.2, -0.1));
            r.recycle_visible(&mut out);
        }
        let n = 60;
        let Deep::Horizon(h) = &scene else { unreachable!() };
        let time = |r: &mut Raster, out: &mut Vec<_>, reference: bool| {
            let t = std::time::Instant::now();
            for _ in 0..n {
                let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
                let mut cv = Canvas { r: &mut *r, cols, rows, cam };
                if reference {
                    h.draw_reference(&mut cv, &loud, (0.2, -0.1));
                } else {
                    h.draw(&mut cv, &loud, (0.2, -0.1));
                }
                r.recycle_visible(out);
            }
            t.elapsed().as_secs_f64() * 1e3 / n as f64
        };
        let before = time(&mut r, &mut out, true);
        let cells_before = out.len();
        let full = time(&mut r, &mut out, false);
        let cells_full = out.len();
        // 70% of the output under opaque windows: one window over the left
        // 70%, the right 30% on show.
        r.set_mask(Some(std::sync::Arc::new(crate::occlusion::VisibleMask::from_rects(cols, rows, &[[0.7, 0., 0.3, 1.]], crate::occlusion::MASK_MARGIN))));
        let right = time(&mut r, &mut out, false);
        let cells_right = out.len();
        // The same share, the window over the centre of the disk.
        r.set_mask(Some(std::sync::Arc::new(crate::occlusion::VisibleMask::from_rects(cols, rows, &[[0., 0., 0.15, 1.], [0.85, 0., 0.15, 1.]], crate::occlusion::MASK_MARGIN))));
        let centre = time(&mut r, &mut out, false);
        let cells_centre = out.len();
        r.set_mask(Some(std::sync::Arc::new(crate::occlusion::VisibleMask::from_rects(cols, rows, &[], 1))));
        let covered = time(&mut r, &mut out, false);
        eprintln!("HORIZON {cols}x{rows} before (reference): {before:.3} ms/frame, {cells_before} cells");
        eprintln!("HORIZON {cols}x{rows} after, full:          {full:.3} ms/frame, {cells_full} cells");
        eprintln!("HORIZON {cols}x{rows} after, 70% occluded (window left):   {right:.3} ms/frame, {cells_right} cells");
        eprintln!("HORIZON {cols}x{rows} after, 70% occluded (window centre): {centre:.3} ms/frame, {cells_centre} cells");
        eprintln!("HORIZON {cols}x{rows} after, fully covered: {covered:.3} ms/frame");
    }

    fn horizon_with_spots(spots: bool) -> Horizon {
        let mut h = Horizon::new();
        h.rng = Rng(12345);
        h.time = 1234.5;
        h.drift = 0.7;
        let loud = Sound { bass: 0.8, treble: 0.4 };
        let quiet = Sound::default();
        for i in 0..240 {
            h.step(1. / 60., if spots && i % 7 < 3 { &loud } else { &quiet }, Some((0.1, 0.2)));
        }
        if !spots {
            h.spots.clear();
        } else {
            assert!(!h.spots.is_empty());
        }
        h
    }

    /// A hole with everything in flight: hot spots, jets, a torn star and
    /// rocks thrown in at the cursor (the cursor aim comes from a draw).
    pub(crate) fn busy_horizon(cols: usize, rows: usize) -> Horizon {
        let mut h = Horizon::new();
        h.rng = Rng(777);
        h.time = 812.25;
        h.drift = 0.4;
        h.meal = 0.;
        let loud = Sound { bass: 0.8, treble: 0.5 };
        let quiet = Sound { bass: 0.05, treble: 0.1 };
        let mut r = Raster::new(cols, rows);
        let mut out = vec![];
        for i in 0..420 {
            if i % 10 == 0 {
                let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
                h.draw_with::<false>(&mut Canvas { r: &mut r, cols, rows, cam }, &loud, (0.35, -0.2), false);
                r.recycle(&mut out);
            }
            h.step(1. / 60., if i % 9 < 4 { &loud } else { &quiet }, Some((0.35, -0.2)));
        }
        h
    }

    /// The frame of `h` traced on the CPU, and the same frame as the GPU
    /// route hands it over: sparse cells with depths and the staged disk.
    pub(crate) fn horizon_both_ways(h: &Horizon, cols: usize, rows: usize, sound: &Sound, gaze: (f32, f32)) -> (Vec<crate::asm_direct_bridge::DirectCell>, Vec<crate::asm_direct_bridge::DirectCell>, crate::horizon_gpu::HorizonGpuFrame) {
        let mut r = Raster::new(cols, rows);
        let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
        let (mut cpu, mut gpu) = (vec![], vec![]);
        h.draw_with::<false>(&mut Canvas { r: &mut r, cols, rows, cam }, sound, gaze, false);
        r.recycle_visible(&mut cpu);
        assert!(crate::horizon_gpu::take_staged().is_none(), "the CPU draw stages nothing");
        h.draw_gpu(&mut Canvas { r: &mut r, cols, rows, cam }, sound, gaze);
        r.recycle_visible(&mut gpu);
        let frame = crate::horizon_gpu::take_staged().expect("the GPU draw stages its disk");
        (cpu, gpu, frame)
    }

    /// Times `h`'s CPU draw and its GPU-route draw (no disk trace), in ms.
    pub(crate) fn horizon_draw_ms(h: &Horizon, cols: usize, rows: usize, sound: &Sound, frames: usize) -> (f64, f64) {
        let mut r = Raster::new(cols, rows);
        let mut out = vec![];
        let mut time = |gpu: bool| {
            let start = std::time::Instant::now();
            for _ in 0..frames {
                let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
                h.draw_with::<false>(&mut Canvas { r: &mut r, cols, rows, cam }, sound, (0.35, -0.2), gpu);
                r.recycle_visible(&mut out);
                crate::horizon_gpu::take_staged();
            }
            start.elapsed().as_secs_f64() * 1e3 / frames as f64
        };
        let _ = (time(false), time(true));
        (time(false), time(true))
    }

    pub(crate) fn busy_canyon() -> Canyon {
        let mut c = Canyon::new();
        c.rng = Rng(2026);
        c.time = 19.75;
        c.load.mem = 0.42;
        c.load.total = 0.58;
        let loud = Sound { bass: 0.65, treble: 0.45 };
        for i in 0..60 {
            // Deterministic varied core loads across lanes for rich terrain relief.
            c.load.cores = (0..LANES)
                .map(|k| 0.12 + 0.78 * (0.5 + 0.5 * (k as f32 * 0.7 + i as f32 * 0.25).sin()))
                .collect();
            c.step(1. / 30., &loud);
        }
        c.load.mem = 0.42;
        c
    }

    pub(crate) fn canyon_both_ways(
        c: &Canyon,
        cols: usize,
        rows: usize,
        sound: &Sound,
        gaze: (f32, f32),
    ) -> (
        Vec<crate::asm_direct_bridge::DirectCell>,
        Vec<crate::asm_direct_bridge::DirectCell>,
        std::sync::Arc<crate::gpu_scene::GpuSceneFrame>,
    ) {
        let mut r = Raster::new(cols, rows);
        let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
        let (mut cpu, mut gpu) = (vec![], vec![]);
        c.draw_reference(&mut Canvas { r: &mut r, cols, rows, cam }, sound, gaze);
        r.recycle_visible(&mut cpu);
        assert!(crate::gpu_scene::take_staged().is_none(), "CPU Canyon draw stages nothing");
        c.draw_gpu(&mut Canvas { r: &mut r, cols, rows, cam }, sound, gaze);
        r.recycle_visible(&mut gpu);
        let frame = crate::gpu_scene::take_staged().expect("GPU Canyon draw stages mesh frame");
        (cpu, gpu, frame)
    }

    pub(crate) fn canyon_draw_ms(c: &Canyon, cols: usize, rows: usize, sound: &Sound, frames: usize) -> (f64, f64) {
        let mut r = Raster::new(cols, rows);
        let mut out = vec![];
        let mut time = |gpu: bool| {
            let start = std::time::Instant::now();
            for _ in 0..frames {
                let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
                c.draw_with(&mut Canvas { r: &mut r, cols, rows, cam }, sound, (0.25, -0.15), gpu);
                r.recycle_visible(&mut out);
                let _ = crate::gpu_scene::take_staged();
            }
            start.elapsed().as_secs_f64() * 1e3 / frames as f64
        };
        let _ = (time(false), time(true));
        (time(false), time(true))
    }

    pub(crate) fn busy_neon_avenue() -> cyber::NeonCity {
        cyber::NeonCity::busy_for_test()
    }

    pub(crate) fn neon_avenue_both_ways(
        city: &cyber::NeonCity,
        cols: usize,
        rows: usize,
        sound: &Sound,
    ) -> (
        Vec<crate::asm_direct_bridge::DirectCell>,
        Vec<crate::asm_direct_bridge::DirectCell>,
        std::sync::Arc<crate::gpu_scene::GpuSceneFrame>,
    ) {
        let mut r = Raster::new(cols, rows);
        let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
        let (mut cpu, mut gpu) = (vec![], vec![]);
        city.draw_reference(&mut Canvas { r: &mut r, cols, rows, cam }, sound);
        r.recycle_visible(&mut cpu);
        assert!(crate::gpu_scene::take_staged().is_none(), "CPU NeonAvenue draw stages nothing");
        city.draw_gpu(&mut Canvas { r: &mut r, cols, rows, cam }, sound);
        r.recycle_visible(&mut gpu);
        let frame = crate::gpu_scene::take_staged().expect("GPU NeonAvenue draw stages mesh frame");
        (cpu, gpu, frame)
    }

    pub(crate) fn neon_avenue_draw_ms(city: &cyber::NeonCity, cols: usize, rows: usize, sound: &Sound, frames: usize) -> (f64, f64) {
        let mut r = Raster::new(cols, rows);
        let mut out = vec![];
        let mut time = |gpu: bool| {
            let start = std::time::Instant::now();
            for _ in 0..frames {
                let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
                if gpu {
                    city.draw_gpu(&mut Canvas { r: &mut r, cols, rows, cam }, sound);
                } else {
                    city.draw_reference(&mut Canvas { r: &mut r, cols, rows, cam }, sound);
                }
                r.recycle_visible(&mut out);
                let _ = crate::gpu_scene::take_staged();
            }
            start.elapsed().as_secs_f64() * 1e3 / frames as f64
        };
        let _ = (time(false), time(true));
        (time(false), time(true))
    }

    pub(crate) fn busy_abyss() -> Abyss {
        let mut a = Abyss::new();
        a.rng = Rng(2026);
        a.z = 12.0;
        a.time = 11.4;
        a.cam_y = floor_h(0., a.z) + 2.4;
        let box_point = |rng: &mut Rng, cam_y: f32, z: f32| {
            [rng.signed() * 16., cam_y - 3. + rng.next() * 7., z - 1. + rng.next() * 31.]
        };
        a.plankton = (0..5200).map(|_| box_point(&mut a.rng, a.cam_y, a.z)).collect();
        a.snow = (0..900).map(|_| box_point(&mut a.rng, a.cam_y, a.z)).collect();
        a.school = SHOALS
            .iter()
            .enumerate()
            .flat_map(|(kind, &(n, _, _))| (0..n).map(move |_| kind))
            .map(|kind| Fish {
                p: box_point(&mut a.rng, a.cam_y, a.z),
                v: [0., 0., 0.],
                phase: a.rng.next() * TAU,
                kind,
            })
            .collect();
        a.manta = 0.85;
        let loud = Sound { bass: 0.7, treble: 0.55 };
        let quiet = Sound { bass: 0.05, treble: 0.2 };
        let mut r = Raster::new(240, 68);
        let mut out = vec![];
        for i in 0..45 {
            let gx = (i as f32 * 0.07).sin() * 0.25;
            let gy = 0.42 + (i as f32 * 0.05).cos() * 0.08;
            let snd = if i % 10 < 2 { &loud } else { &quiet };
            a.step(1. / 30., snd, Some((gx, gy)), (gx, gy));
            if i % 15 == 0 {
                let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., 240, 68, 2.17);
                a.draw_reference(&mut Canvas { r: &mut r, cols: 240, rows: 68, cam }, snd, (gx, gy));
                r.recycle_visible(&mut out);
            }
        }
        // Guarantee at least one active bioluminescent wave near the camera view.
        if a.waves.is_empty() {
            let eye = a.eye();
            a.waves.push(([eye[0] + 1.5, a.cam_y - 1.4, a.z + 11.0], 1.1));
        }
        a
    }

    pub(crate) fn abyss_both_ways(
        a: &Abyss,
        cols: usize,
        rows: usize,
        sound: &Sound,
        gaze: (f32, f32),
    ) -> (
        Vec<crate::asm_direct_bridge::DirectCell>,
        Vec<crate::asm_direct_bridge::DirectCell>,
        std::sync::Arc<crate::gpu_scene::GpuSceneFrame>,
    ) {
        let mut r = Raster::new(cols, rows);
        let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
        let (mut cpu, mut gpu) = (vec![], vec![]);
        a.draw_reference(&mut Canvas { r: &mut r, cols, rows, cam }, sound, gaze);
        r.recycle_visible(&mut cpu);
        assert!(crate::gpu_scene::take_staged().is_none(), "CPU Abyss draw stages nothing");
        a.draw_gpu(&mut Canvas { r: &mut r, cols, rows, cam }, sound, gaze);
        r.recycle_visible(&mut gpu);
        let frame = crate::gpu_scene::take_staged().expect("GPU Abyss draw stages Pass-1 frame");
        (cpu, gpu, frame)
    }

    pub(crate) fn abyss_draw_ms(a: &Abyss, cols: usize, rows: usize, sound: &Sound, frames: usize) -> (f64, f64) {
        let mut r = Raster::new(cols, rows);
        let mut out = vec![];
        let mut time = |gpu: bool| {
            let start = std::time::Instant::now();
            for _ in 0..frames {
                let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
                a.draw_with(&mut Canvas { r: &mut r, cols, rows, cam }, sound, (0.15, 0.42), gpu);
                r.recycle_visible(&mut out);
                let _ = crate::gpu_scene::take_staged();
            }
            start.elapsed().as_secs_f64() * 1e3 / frames as f64
        };
        let _ = (time(false), time(true));
        (time(false), time(true))
    }

    #[test]
    fn canyon_neon_and_abyss_gpu_routes_stage_meshes_and_keep_sparse_depths() {
        let c = busy_canyon();
        let sound = Sound { bass: 0.5, treble: 0.4 };
        let (cpu_c, gpu_c, frame_c) = canyon_both_ways(&c, 240, 68, &sound, (0.25, -0.15));
        assert!(gpu_c.len() < cpu_c.len() / 2, "terrain moved off CPU: {} vs {}", gpu_c.len(), cpu_c.len());
        assert!(gpu_c.iter().any(|cell| cell.attrs() & crate::horizon_gpu::ATTR_DEPTH != 0));
        assert!(frame_c.has_pass1());

        let city = busy_neon_avenue();
        let (cpu_n, gpu_n, frame_n) = neon_avenue_both_ways(&city, 240, 68, &sound);
        assert!(gpu_n.len() < cpu_n.len() / 2, "facades + street moved off CPU: {} vs {}", gpu_n.len(), cpu_n.len());
        assert!(gpu_n.iter().any(|cell| cell.attrs() & crate::horizon_gpu::ATTR_DEPTH != 0));
        assert!(frame_n.has_pass1());

        let abyss = busy_abyss();
        let (cpu_a, gpu_a, frame_a) = abyss_both_ways(&abyss, 240, 68, &sound, (0.15, 0.42));
        assert!(gpu_a.len() < cpu_a.len() / 2, "sand + boulders + shafts moved off CPU: {} vs {}", gpu_a.len(), cpu_a.len());
        assert!(gpu_a.iter().any(|cell| cell.attrs() & crate::horizon_gpu::ATTR_DEPTH != 0));
        assert!(frame_a.has_pass1());
        let crate::gpu_scene::GpuSceneFrame::Abyss(af) = frame_a.as_ref() else { panic!("expected Abyss frame") };
        assert!(af.sand_index_count > 0 && !af.rock_texels.is_empty() && af.shaft_columns.len() >= 2);

        // Without an active layer, draw() uses CPU; with test_active, draw() stages GPU frames.
        for (kind, scene) in [
            (crate::gpu_scene::SceneKind::Canyon, Deep::Canyon(busy_canyon())),
            (crate::gpu_scene::SceneKind::NeonAvenue, Deep::City(busy_neon_avenue())),
            (crate::gpu_scene::SceneKind::Abyss, Deep::Abyss(busy_abyss())),
        ] {
            let mut r = Raster::new(120, 40);
            let mut cpu_out = vec![];
            scene.draw(&mut r, 120, 40, 2.0, &sound, (0.2, -0.1));
            r.recycle_visible(&mut cpu_out);
            assert!(crate::gpu_scene::take_staged().is_none());

            crate::gpu_scene::set_test_active(kind, true);
            let mut gpu_out = vec![];
            scene.draw(&mut r, 120, 40, 2.0, &sound, (0.2, -0.1));
            r.recycle_visible(&mut gpu_out);
            crate::gpu_scene::set_test_active(kind, false);
            assert!(crate::gpu_scene::take_staged().is_some(), "{kind:?} should stage GPU frame when active");
            assert!(gpu_out.len() < cpu_out.len(), "{kind:?} sparse GPU route should emit fewer CPU cells");
        }
    }

    #[test]
    fn the_gpu_route_hands_over_every_sparse_cell_with_its_depth_and_the_disk_it_skipped() {
        for (cols, rows, gaze) in [(240, 68, (0.35, -0.2)), (311, 97, (-0.5, 0.3)), (936, 279, (0.2, -0.1))] {
            let h = busy_horizon(cols, rows);
            assert!(!h.spots.is_empty() && !h.jets.is_empty() && !h.debris.is_empty(), "{} spots {} jets {} rocks", h.spots.len(), h.jets.len(), h.debris.len());
            let sound = Sound { bass: 0.4, treble: 0.5 };
            let (cpu, gpu, frame) = horizon_both_ways(&h, cols, rows, &sound, gaze);
            assert!(frame.has_disk() && frame.spot_count as usize == h.spots.len().min(14));
            assert_eq!((frame.cols, frame.rows), (cols as u32, rows as u32));
            // The disk the GPU traces, with its depths, from the CPU trace alone.
            let mut disk = Raster::new(cols, rows);
            let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
            let mut cv = Canvas { r: &mut disk, cols, rows, cam };
            h.draw_with::<false>(&mut cv, &sound, gaze, true);
            crate::horizon_gpu::take_staged();
            // The draw left its camera on the canvas.
            assert_eq!((cv.cam.pos, cv.cam.f), (frame.cam_pos, frame.cam_f));
            let mut scratch = vec![];
            cv.r.recycle(&mut scratch);
            let [x0, y0, x1, y1] = frame.disk_bounds;
            cv.r.export_depth();
            h.disk::<false>(&mut cv, &sound, (x0 as usize, x1 as usize), (y0 as usize, y1 as usize), frame.hd);
            let mut traced = vec![];
            cv.r.recycle(&mut traced);
            let depth = |c: &crate::asm_direct_bridge::DirectCell| crate::horizon_gpu::depth_bytes(c.attrs()).map_or(f32::INFINITY, crate::horizon_gpu::decode_depth);
            let mut grid: std::collections::HashMap<(u16, u16), crate::asm_direct_bridge::DirectCell> = gpu.iter().map(|c| ((c.x, c.y), *c)).collect();
            for d in &traced {
                assert!(d.x as i32 >= x0 && d.x as i32 <= x1 && d.y as i32 >= y0 && d.y as i32 <= y1);
                let near = grid.get(&(d.x, d.y)).is_none_or(|p| depth(d) <= depth(p));
                if near {
                    grid.insert((d.x, d.y), *d);
                }
            }
            let strip = |c: &crate::asm_direct_bridge::DirectCell| (c.x, c.y, c.ch, c.color);
            let mut composed: Vec<_> = grid.values().filter(|c| !(c.ch == ' ' && c.color == (0, 0, 0))).map(strip).collect();
            let mut want: Vec<_> = cpu.iter().map(strip).collect();
            composed.sort_unstable_by_key(|c| (c.1, c.0));
            want.sort_unstable_by_key(|c| (c.1, c.0));
            let differ = want.iter().filter(|c| composed.binary_search_by_key(&(c.1, c.0), |o| (o.1, o.0)).map_or(true, |i| composed[i] != **c)).count()
                + composed.len().abs_diff(want.len());
            // Depths are kept to a thousandth of a unit: a near tie may break
            // the other way, nothing more.
            assert!(differ * 2000 <= want.len().max(1), "{cols}x{rows}: {differ} of {} cells differ", want.len());
            assert!(gpu.len() < cpu.len(), "the disk left the CPU frame");
            assert!(gpu.iter().any(|c| c.attrs() & crate::horizon_gpu::ATTR_DEPTH != 0), "particles carry depth");
            assert!(gpu.iter().all(|c| c.attrs() & 0xffff_ffff == 1));
            assert!(cpu.iter().all(|c| c.attrs() == 1), "the CPU route is unchanged");
        }
    }

    #[test]
    fn without_a_layer_the_horizon_traces_on_the_cpu() {
        let h = horizon_with_spots(true);
        let (cols, rows) = (240, 68);
        let sound = Sound { bass: 0.3, treble: 0.6 };
        let draw = || {
            let mut r = Raster::new(cols, rows);
            let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
            h.draw(&mut Canvas { r: &mut r, cols, rows, cam }, &sound, (0.2, -0.1));
            let mut out = vec![];
            r.recycle_visible(&mut out);
            out
        };
        let cpu = draw();
        assert!(crate::horizon_gpu::take_staged().is_none());
        crate::horizon_gpu::set_test_active(true);
        let gpu = draw();
        crate::horizon_gpu::set_test_active(false);
        assert!(crate::horizon_gpu::take_staged().is_some());
        assert!(gpu.len() < cpu.len());
        assert_eq!(draw(), cpu);
    }

    #[test]
    #[ignore = "manual cost report: CPU ray trace versus the GPU route's CPU share"]
    fn horizon_gpu_route_cpu_cost() {
        use crate::gpu_grid::GpuGrid;
        use crate::render_profile::RenderProfile;
        for (cols, rows) in [(240, 68), (936, 279)] {
            let mut h = busy_horizon(cols, rows);
            let sound = Sound { bass: 0.4, treble: 0.5 };
            let (cpu, gpu) = horizon_draw_ms(&h, cols, rows, &sound, 60);
            eprintln!("HORIZON_CPU_SHARE {cols}x{rows} cpu_trace={cpu:.3}ms gpu_route={gpu:.3}ms ({:.1}x less)", cpu / gpu.max(1e-6));
            // The whole CPU frame: scene draw, then the layer's fill and damage.
            let mut grids = [GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped), GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped)];
            grids[1].want_ramp(true);
            for g in &mut grids { g.set_size(cols as i32 * 4, rows as i32 * 8, 1.); }
            let mut r = Raster::new(cols, rows);
            let mut out = vec![];
            let mut cost = [[0f64; 3]; 2];
            let mut count = [0usize; 2];
            let frames = 120;
            for i in 0..frames + 10 {
                h.step(1. / 60., &sound, Some((0.35, -0.2)));
                for (k, gpu) in [false, true].into_iter().enumerate() {
                    let t0 = std::time::Instant::now();
                    let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
                    h.draw_with::<false>(&mut Canvas { r: &mut r, cols, rows, cam }, &sound, (0.35, -0.2), gpu);
                    r.recycle_visible(&mut out);
                    crate::horizon_gpu::take_staged();
                    let t1 = std::time::Instant::now();
                    grids[k].fill(&out).unwrap();
                    let t2 = std::time::Instant::now();
                    std::hint::black_box(grids[k].damage_tiles());
                    let t3 = std::time::Instant::now();
                    if i >= 10 {
                        for (c, d) in cost[k].iter_mut().zip([t1 - t0, t2 - t1, t3 - t2]) { *c += d.as_secs_f64() * 1e3; }
                        count[k] += out.len();
                    }
                }
            }
            for (k, name) in ["cpu-trace", "gpu-route"].into_iter().enumerate() {
                let c = cost[k].map(|v| v / frames as f64);
                eprintln!("HORIZON_FRAME {cols}x{rows} {name}: cells={} draw={:.3}ms fill={:.3}ms damage={:.3}ms total={:.3}ms", count[k] / frames, c[0], c[1], c[2], c.iter().sum::<f64>());
            }
        }
    }

    #[test]
    fn the_optimised_horizon_draws_what_the_reference_draws() {
        for spots in [false, true] {
            let h = horizon_with_spots(spots);
            for (cols, rows, gaze) in [(936, 279, (0.2, -0.1)), (240, 68, (-0.6, 0.4)), (17, 13, (0., 0.)), (311, 97, (0.9, 0.9))] {
                let sound = Sound { bass: 0.3, treble: 0.6 };
                let draw = |reference: bool| {
                    let mut r = Raster::new(cols, rows);
                    let cam = Cam::look([0., 0., -10.], [0., 0., 0.], 1., cols, rows, 2.17);
                    let mut cv = Canvas { r: &mut r, cols, rows, cam };
                    if reference {
                        h.draw_reference(&mut cv, &sound, gaze);
                    } else {
                        h.draw(&mut cv, &sound, gaze);
                    }
                    let mut out = vec![];
                    r.recycle(&mut out);
                    out
                };
                let (want, got) = (draw(true), draw(false));
                // Rays are bit-exact; only the temperature table (within 3e-6)
                // may tip a cell over a glyph or colour step, very rarely.
                let at = |v: &[crate::asm_direct_bridge::DirectCell]| v.iter().map(|c| ((c.x, c.y), c.clone())).collect::<std::collections::HashMap<_, _>>();
                let (w, g) = (at(&want), at(&got));
                let mut differ = 0;
                for (k, a) in &w {
                    match g.get(k) {
                        Some(b) if a.ch == b.ch => {
                            let d = |p: u8, q: u8| (p as i32 - q as i32).abs();
                            let worst = d(a.color.0, b.color.0).max(d(a.color.1, b.color.1)).max(d(a.color.2, b.color.2));
                            assert!(worst <= 1, "{cols}x{rows} {k:?}: {:?} vs {:?}", a.color, b.color);
                            differ += (worst > 0) as usize;
                        }
                        _ => differ += 1,
                    }
                }
                differ += g.keys().filter(|k| !w.contains_key(k)).count();
                eprintln!("HORIZON_EQUIV {cols}x{rows} spots {spots}: {differ} of {} cells differ", want.len());
                assert!(differ * 500 <= want.len().max(1), "{cols}x{rows} spots {spots}: {differ} of {} cells differ", want.len());
                assert!(want.len() > cols * rows / 50, "{cols}x{rows}: the disk shows ({} cells)", want.len());
            }
        }
    }

    #[test]
    fn the_disk_temperature_table_follows_powf() {
        let mut worst = 0f32;
        for i in 0..=100_000 {
            let r = INNER + (OUTER - INNER) * i as f32 / 100_000.;
            worst = worst.max((disk_temp(r) - (INNER / r).powf(0.9)).abs());
        }
        assert!(worst < 3e-6, "{worst}");
        // Clamped at both ends rather than read out of bounds.
        assert_eq!(disk_temp(INNER - 1.), disk_temp(INNER));
        assert!(disk_temp(OUTER + 5.).is_finite());
    }

    #[test]
    fn every_scene_culled_by_a_mask_keeps_exactly_its_visible_cells() {
        use crate::occlusion::VisibleMask;
        let (cols, rows) = (240, 68);
        let masks = [
            VisibleMask::from_rects(cols, rows, &[[0.7, 0., 0.3, 1.]], 1),
            VisibleMask::from_rects(cols, rows, &[[0., 0., 0.15, 1.], [0.85, 0., 0.15, 1.], [0.3, 0.4, 0.2, 0.1]], 1),
            VisibleMask::from_rects(cols, rows, &[], 1),
        ];
        for which in [Which::Horizon, Which::Supernova, Which::Solar, Which::Abyss, Which::Canyon, Which::City, Which::Grid, Which::Silicon] {
            let mut scene = Deep::new(which);
            let loud = Sound { bass: 0.7, treble: 0.5 };
            for _ in 0..60 {
                scene.step(1. / 30., &loud, Some((0.3, -0.2)), (0.3, -0.2));
            }
            let draw = |mask: Option<&VisibleMask>| {
                let mut r = Raster::new(cols, rows);
                r.set_mask(mask.map(|m| std::sync::Arc::new(m.clone())));
                scene.draw(&mut r, cols, rows, 2.0, &loud, (0.3, -0.2));
                let mut out = vec![];
                r.recycle(&mut out);
                out
            };
            let plain = draw(None);
            assert_eq!(plain, draw(None), "{which:?} draws the same twice");
            for mask in &masks {
                let mut want = plain.clone();
                want.retain(|c| mask.visible(c.x_usize(), c.y_usize()));
                assert_eq!(draw(Some(mask)), want, "{which:?}");
            }
        }
    }
    #[test]
    fn light_shafts_sample_the_same_noise_as_before() {
        for (z, from) in [(0.3, -2.7), (17.9, 0.0), (123.45, 5.5)] {
            let shafts = Shafts::new(z, from, 60.);
            for k in 0..600 {
                let s = from + k as f32 * 0.1;
                let (fast, slow) = (shafts.at(s), noise3([s, 0.5, z]));
                assert!((fast - slow).abs() < 1e-5, "z {z} s {s}: {fast} vs {slow}");
            }
        }
    }
    #[test]
    fn triangles_tile_without_holes_or_overlap_gaps() {
        // Two triangles of a quad cover every cell centre inside it once.
        let mut r = Raster::new(40, 20);
        let cam = Cam::look([0., 0., -5.], [0., 0., 0.], 1., 40, 20, 2.);
        let mut cv = Canvas { r: &mut r, cols: 40, rows: 20, cam };
        let q = [[-1., -1., 0.], [1., -1., 0.], [-1., 1., 0.], [1., 1., 0.]];
        let v: Vec<Vx> = q.iter().map(|&p| cv.vx(p, [1., 0., 0.]).unwrap()).collect();
        let mut n = 0;
        let mut count = |_: [f32; 3], _: f32| {
            n += 1;
            Some(('#', (255, 255, 255)))
        };
        cv.tri(v[0], v[1], v[2], &mut count);
        cv.tri(v[1], v[3], v[2], &mut count);
        let mut out = vec![];
        r.recycle(&mut out);
        let (xs, ys): (Vec<_>, Vec<_>) = out.iter().map(|c| (c.x, c.y)).unzip();
        let (w, h) = (
            usize::from(xs.iter().max().unwrap() - xs.iter().min().unwrap() + 1),
            usize::from(ys.iter().max().unwrap() - ys.iter().min().unwrap() + 1),
        );
        assert_eq!(out.len(), w * h, "a filled rectangle");
        assert!(n >= out.len());
    }

    #[test]
    fn spheres_are_round_and_hide_what_is_behind() {
        let mut r = Raster::new(80, 40);
        let cam = Cam::look([0., 0., -6.], [0., 0., 0.], 1., 80, 40, 2.);
        let mut cv = Canvas { r: &mut r, cols: 80, rows: 40, cam };
        cv.point([0., 0., 3.], 'x', (255, 0, 0));
        cv.sphere([0., 0., 0.], 1., &mut |_, _, _| Some(('o', (0, 255, 0))));
        let mut out = vec![];
        r.recycle(&mut out);
        assert!(out.iter().all(|c| c.ch != 'x'), "the point behind is hidden");
        let width = out.iter().filter(|c| c.y == 20).count() as f32;
        let height = out.iter().filter(|c| c.x == 40).count() as f32;
        assert!((width / height - 2.).abs() < 0.35, "round on screen: {width} x {height}");
    }

    #[test]
    fn the_sand_repeats_exactly_over_the_period() {
        for i in 0..200 {
            let (x, z) = (i as f32 * 0.37 - 30., i as f32 * 1.91);
            assert!((floor_h(x, z) - floor_h(x, z + PERIOD)).abs() < 2e-3, "{x} {z}");
        }
    }

    #[test]
    fn machine_load_is_read_and_grouped() {
        let mut l = SysLoad::new();
        for _ in 0..8 {
            l.step(0.25);
        }
        assert!(!l.cores.is_empty());
        assert!(l.cores.iter().all(|v| (0. ..=1.).contains(v)));
        assert!((0. ..=1.).contains(&l.mem));
        let g = SysLoad::groups(&[0.; 40], 12);
        assert!(g.len() <= 12);
        assert_eq!(g[0].1, "cpu0-3");
    }

    #[test]
    fn supernova_runs_its_whole_cycle() {
        let mut s = Supernova::new();
        let mut seen = vec![s.phase];
        let quiet = Sound::default();
        for _ in 0..(80. / 0.05) as usize {
            s.step(0.05, &quiet);
            if seen.last() != Some(&s.phase) {
                seen.push(s.phase);
            }
        }
        assert_eq!(&seen[..4], &[Phase::Star, Phase::Collapse, Phase::Blast, Phase::Rebirth]);
        let deep = Deep::Supernova(s);
        assert!(frame(&deep, 120, 40).len() > 50);
    }

    #[test]
    fn a_star_torn_by_the_hole_feeds_the_disk() {
        let mut h = Horizon::new();
        h.meal = 0.;
        let quiet = Sound::default();
        h.step(0.05, &quiet, None);
        assert!(!h.stream.is_empty());
        h.meal = f32::MAX;
        let mut lit = false;
        for _ in 0..1400 {
            h.step(0.05, &quiet, None);
            lit |= !h.spots.is_empty();
        }
        assert!(h.stream.is_empty(), "the stream fell in, left or faded");
        assert!(lit, "what fell in lit the disk");
    }

    #[test]
    fn the_cursor_feeds_the_hole_rocks_and_dust() {
        let mut deep = Deep::Horizon(Horizon::new());
        let quiet = Sound::default();
        let gaze = (0.6, -0.3);
        frame_at(&deep, 160, 50, gaze);
        let Deep::Horizon(h) = &deep else { unreachable!() };
        let aim = h.aim.get().expect("the draw found the point under the cursor");
        let mut seen = 0;
        let mut eaten: f32 = 0.;
        // One piece in seven is a rock, drawn at random: over the whole run,
        // not in the first second, where a handful of pieces may hold none.
        let mut rocks = false;
        for i in 0..800 {
            deep.step(0.05, &quiet, Some(gaze), gaze);
            let Deep::Horizon(h) = &deep else { unreachable!() };
            if i == 20 {
                seen = h.debris.len();
                // Born where the cursor is, not somewhere else.
                let near = h.debris.iter().filter(|m| len(sub(m.p, aim)) < 2.5).count();
                assert!(near * 2 > seen, "{near} of {seen} near the cursor");
            }
            rocks |= h.debris.iter().any(|m| m.size > 0.);
            eaten = eaten.max(h.gulp);
        }
        assert!(rocks, "some are rocks");
        assert!(seen > 10, "the cursor threw debris in: {seen}");
        assert!(eaten > 0.02, "the hole swallowed some of it");
        let mut none = Horizon::new();
        for _ in 0..40 {
            none.step(0.05, &quiet, None);
        }
        assert!(none.debris.is_empty(), "no cursor, no music: nothing thrown in");
    }

    #[test]
    fn the_canyon_turns_round_and_fills_with_particles() {
        let mut c = Canyon::new();
        let quiet = Sound::default();
        for _ in 0..80 {
            c.step(0.05, &quiet);
        }
        assert!(!c.sparks.is_empty(), "the newest ridge throws sparks");
        let length = HISTORY as f32 * ROW_D;
        assert!(c.drift.iter().all(|p| (0. ..=length).contains(&p[2]) && (0. ..=PEAK + 3.).contains(&p[1])));
        let deep = Deep::Canyon(c);
        // From either side and from behind, the canyon is still in view.
        for gaze in [(0., 0.), (0.95, 0.), (-0.95, 0.), (0., -0.9), (0., 0.9)] {
            let n = frame_at(&deep, 160, 50, gaze).len();
            assert!(n > 1000, "{gaze:?}: {n} cells");
        }
    }

    #[test]
    fn the_abyss_has_its_shoals() {
        let mut a = Abyss::new();
        let quiet = Sound::default();
        for _ in 0..100 {
            a.step(0.05, &quiet, None, (0., 0.));
        }
        for kind in 0..SHOALS.len() {
            assert_eq!(a.school.iter().filter(|f| f.kind == kind).count(), SHOALS[kind].0);
        }
        assert!(a.plankton.len() >= 5000);
        let deep = Deep::Abyss(a);
        let cells = frame(&deep, 200, 60);
        let warm = cells.iter().filter(|c| matches!(c.ch, '>' | '<') && c.color.0 as i32 > c.color.2 as i32 + 30).count();
        assert!(warm > 0, "a golden fish shows");
    }

    #[test]
    fn the_abyss_lamp_finds_the_floor() {
        let mut a = Abyss::new();
        let quiet = Sound::default();
        for _ in 0..10 {
            a.step(0.05, &quiet, Some((0., 0.6)), (0., 0.6));
        }
        let deep = Deep::Abyss(a);
        frame(&deep, 160, 50);
        let Deep::Abyss(a) = &deep else { unreachable!() };
        assert!(a.lamp.get().is_some());
    }

    /// Renders scenes to PNG stills for review and for the selector posters:
    /// SCENES="event-horizon abyss" SNAPS="6,20" POSTER_DIR=/tmp/out \
    ///   cargo test --release --no-default-features --bin ttfx-bg-rs -- render_stills --ignored --nocapture
    #[test]
    #[ignore = "manual: writes PNG files"]
    fn render_stills() {
        use crate::neon_scenes::{Scene, Style};
        use pangocairo::cairo::{Context, Format, ImageSurface};
        let names = std::env::var("SCENES").unwrap_or_else(|_| "event-horizon supernova solar-system abyss load-canyon neon-avenue packet-grid silicon".into());
        let snaps: Vec<f32> = std::env::var("SNAPS").unwrap_or_else(|_| "8".into()).split(',').filter_map(|v| v.trim().parse().ok()).collect();
        let dir = std::path::PathBuf::from(std::env::var("POSTER_DIR").unwrap_or_else(|_| "stills".into()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cols, rows): (usize, usize) = std::env::var("GRID").ok().and_then(|g| {
            let (c, r) = g.split_once('x')?;
            Some((c.parse().ok()?, r.parse().ok()?))
        }).unwrap_or((240, 68));
        let (cw, ch) = (8., 17.);
        for name in names.split_whitespace() {
            let mut scene = Scene::new(Style::parse(name).unwrap());
            let mut cells = vec![];
            scene.draw(cols, rows, ch as f32 / cw as f32, &mut cells);
            let dt = 1. / 30.;
            let mut t = 0f32;
            for &snap in &snaps {
                while t < snap {
                    let beat = (t * TAU * 2.).sin().max(0.).powi(6);
                    // QUIET=1 renders silence.
                    let quiet = std::env::var("QUIET").is_ok_and(|v| v == "1");
                    let sound = if quiet { Sound::default() } else { Sound { bass: 0.25 + beat * 0.6, treble: 0.3 + 0.3 * (t * 7.).sin().abs() } };
                    // POINTER="x,y" (0..1) holds the cursor still.
                    let held = std::env::var("POINTER").ok().and_then(|p| {
                        let (x, y) = p.split_once(',')?;
                        Some((x.parse().ok()?, y.parse().ok()?))
                    });
                    let pointer = held.unwrap_or((0.5 + (t * 0.21).sin() * 0.25, 0.55 + (t * 0.17).cos() * 0.15));
                    scene.step(dt, Some(pointer), sound);
                    scene.draw(cols, rows, ch as f32 / cw as f32, &mut cells);
                    t += dt;
                }
                let surface = ImageSurface::create(Format::Rgb24, (cols as f64 * cw) as i32, (rows as f64 * ch) as i32).unwrap();
                let cr = Context::new(&surface).unwrap();
                cr.set_source_rgb(0., 0., 0.);
                cr.paint().unwrap();
                let layout = pangocairo::functions::create_layout(&cr);
                layout.set_font_description(Some(&pangocairo::pango::FontDescription::from_string("monospace 10")));
                for c in &cells {
                    let (r, g, b) = c.color;
                    cr.set_source_rgb(r as f64 / 255., g as f64 / 255., b as f64 / 255.);
                    cr.move_to(c.x as f64 * cw, c.y as f64 * ch);
                    layout.set_text(&c.ch.to_string());
                    pangocairo::functions::show_layout(&cr, &layout);
                }
                drop(cr);
                // Binary PPM: cairo here is built without PNG support.
                let (w, h) = (surface.width() as usize, surface.height() as usize);
                let stride = surface.stride() as usize;
                let mut surface = surface;
                let data = surface.data().unwrap();
                let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
                for y in 0..h {
                    for x in 0..w {
                        let px = &data[y * stride + x * 4..][..4];
                        ppm.extend_from_slice(&[px[2], px[1], px[0]]);
                    }
                }
                let path = dir.join(format!("{name}-{snap:04.1}s.ppm"));
                std::fs::write(&path, ppm).unwrap();
                println!("STILL {} cells {}", path.display(), cells.len());
            }
        }
    }
}
