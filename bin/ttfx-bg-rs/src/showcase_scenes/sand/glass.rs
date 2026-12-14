//! Dusty glass: a pane in front of a neon city at night, the time up on a
//! billboard. Dust settles on the glass, faster with music, and the cursor
//! wipes it off like a cloth, leaving clumps at the edges of each stroke.
//! Frosted dust scatters light rather than hiding it, so the neon still
//! glows through a thick coat and the time stays readable; only the dark
//! city is lost. Bass shakes the pane and heavy dust runs down in streaks.
//! The billboard's digits are neon sand: wiped across, they blow off the sign
//! in front of the glass, drift, and pour back into place.
use super::super::{mix, scale, Color, Rng};
use super::excavation::Circling;
use super::{hash, stamp, Field, Kit, Play, SandText};
use crate::frame_handoff::{
    plane_print_from_row_digests, row_digest_cell, row_digest_finish, CellPlane, GlyphTable,
    ROW_DIGEST_SEED,
};
use crate::interactive_tunnel::Raster;
use std::cell::RefCell;
use std::f32::consts::TAU;
use std::sync::Arc;

const DUST: Color = (176, 160, 136);
const CYAN: Color = (80, 235, 255);
const PINK: Color = (255, 70, 200);
const AMBER: Color = (255, 185, 90);
const BODY: Color = (16, 15, 34);
/// An ordered dither: dust fills a cell at a time in a fixed pattern, so a
/// thickening coat reads as a smooth film instead of television static.
const BAYER: [f32; 16] = [0., 8., 2., 10., 12., 4., 14., 6., 3., 11., 1., 9., 15., 7., 13., 5.];

/// What a cell of the city shows. `glow` is how much light it sends
/// through dust: none for walls, all of it for neon.
#[derive(Clone, Copy)]
struct Px {
    ch: char,
    color: Color,
    glow: f32,
    kind: u8,
    id: u32,
}
const SKY: u8 = 0;
const WALL: u8 = 1;
const WINDOW: u8 = 2;
const NEON: u8 = 3;
const BEACON: u8 = 4;
const VOID: Px = Px { ch: '\0', color: (0, 0, 0), glow: 0., kind: SKY, id: 0 };
/// Upper bound on `grain[i]` for precomputed polished-glint candidates
/// (`0.003 + treble * 0.004 <= 0.01` for `treble <= 1.75`).
const GLINT_GRAIN_CAP: f32 = 0.01;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct BaseCell {
    ch: char,
    color: Color,
    /// 0 = empty (`f32::INFINITY`), 1 = depth `6.0`, 2 = depth `5.0` (frosted dust / glint).
    depth: u8,
}

#[inline]
fn base_depth_f32(depth: u8) -> f32 {
    match depth {
        0 => f32::INFINITY,
        1 => 6.0,
        _ => 5.0,
    }
}

#[derive(Default)]
struct DirtyBase {
    bits: Vec<u64>,
    full: bool,
}

impl DirtyBase {
    fn reset(&mut self, n: usize) {
        self.bits.clear();
        self.bits.resize(n.div_ceil(64), 0);
        self.full = true;
    }
    #[inline]
    fn mark(&mut self, i: usize) {
        if !self.full {
            self.bits[i >> 6] |= 1u64 << (i & 63);
        }
    }
    #[inline]
    fn mark_full(&mut self) {
        self.full = true;
    }
}

struct GlassCache {
    cols: usize,
    rows: usize,
    base: Vec<BaseCell>,
    fg: Vec<u8>,
    hi: Vec<u8>,
    has_hi: bool,
    fg_synced: bool,
    fg_full_dirty: bool,
    fg_dirty_bits: Vec<u64>,
    glyph_epoch: u64,
    row_digests: Vec<u64>,
    row_counts: Vec<u32>,
    dirty_rows: Vec<bool>,
    /// Per-cell overlay depth, always `f32::NEG_INFINITY` between frames.
    overlay_depth: Vec<f32>,
    prev_overlay: Vec<usize>,
    cur_overlay: Vec<usize>,
    last_jolt: i32,
    last_pulse: f32,
    last_treble: f32,
    last_flick: u32,
    last_window_turns: [u32; 64],
    last_beacon_off: Vec<bool>,
    last_mask: Option<Arc<crate::occlusion::VisibleMask>>,
}

impl Default for GlassCache {
    fn default() -> Self {
        Self {
            cols: 0,
            rows: 0,
            base: Vec::new(),
            fg: Vec::new(),
            hi: Vec::new(),
            has_hi: false,
            fg_synced: false,
            fg_full_dirty: true,
            fg_dirty_bits: Vec::new(),
            glyph_epoch: 0,
            row_digests: Vec::new(),
            row_counts: Vec::new(),
            dirty_rows: Vec::new(),
            overlay_depth: Vec::new(),
            prev_overlay: Vec::new(),
            cur_overlay: Vec::new(),
            last_jolt: 0,
            last_pulse: 0.,
            last_treble: 0.,
            last_flick: 0,
            last_window_turns: [0; 64],
            last_beacon_off: Vec::new(),
            last_mask: None,
        }
    }
}

#[inline]
fn write_fg_cell(
    fg: &mut [u8],
    hi: &mut Vec<u8>,
    has_hi: &mut bool,
    total: usize,
    i: usize,
    ch: char,
    color: Color,
    table: &mut GlyphTable,
) {
    let off = i * 4;
    if ch == '\0' || (ch == ' ' && color == (0, 0, 0)) {
        fg[off..off + 4].fill(0);
        if *has_hi {
            hi[i] = 0;
        }
        return;
    }
    let id = if ch == ' ' { 0u16 } else { table.intern(ch, 1) };
    fg[off..off + 4].copy_from_slice(&[color.0, color.1, color.2, (id & 0xff) as u8]);
    if id >= 256 {
        if !*has_hi {
            if hi.len() != total {
                hi.resize(total, 0);
            } else {
                hi.fill(0);
            }
            *has_hi = true;
        }
        hi[i] = ((id >> 8) as u8) << 1;
    } else if *has_hi {
        hi[i] = 0;
    }
}

fn paint_ring(
    kit: &Kit,
    c: (f32, f32),
    radius: f32,
    phase: f32,
    z: f32,
    ch: char,
    color: Color,
    dot: &mut impl FnMut(i32, i32, f32, char, Color),
) {
    if radius <= 0. || !radius.is_finite() {
        return;
    }
    let n = (radius * kit.aspect * TAU).ceil().clamp(6., 900.) as usize;
    for i in 0..n {
        let a = phase + i as f32 * TAU / n as f32;
        let x = c.0 + a.cos() * radius * kit.aspect;
        let y = c.1 + a.sin() * radius;
        dot(x.round() as i32, y.round() as i32, z, ch, color);
    }
}

struct Car {
    x: f32,
    y: f32,
    v: f32,
    color: Color,
}
struct Flake {
    x: f32,
    y: f32,
    vy: f32,
    life: f32,
}

pub(super) struct Glass {
    rng: Rng,
    cols: usize,
    rows: usize,
    city: Vec<Px>,
    /// Billboard cells holding a digit grain at home, lit as neon.
    bill: Vec<char>,
    bill_cells: Vec<usize>,
    bill_scratch: Vec<usize>,
    digits: SandText,
    placed: bool,
    board: (i32, i32, i32, i32),
    dust: Field,
    grain: Vec<f32>,
    /// Precomputed static per-cell Bayer + grain dither threshold.
    dither: Vec<f32>,
    /// Precomputed per-window-bucket cell indices (64 buckets) for incremental updates.
    window_buckets: Vec<Vec<usize>>,
    /// Neon sign cells (`kind == NEON && id != 0`).
    neon_sign_cells: Vec<usize>,
    /// Pulsing neon sign cells (`kind == NEON && id != 0 && id % 5 == 0`).
    neon_pulse_cells: Vec<usize>,
    /// Billboard frame neon cells (`kind == NEON && id == 0`).
    neon_frame_cells: Vec<usize>,
    /// Beacon cells (`kind == BEACON`).
    beacon_cells: Vec<usize>,
    /// Cells whose `grain[i] < GLINT_GRAIN_CAP` (can catch polished glints).
    glint_candidates: Vec<usize>,
    /// Dirty bitmap for base cells mutated since the last cache sync.
    dirty_base: RefCell<DirtyBase>,
    /// Retained base & dense `CellPlane` cache.
    cache: RefCell<GlassCache>,
    /// Columns where heavy dust runs down when the pane shakes.
    drips: Vec<bool>,
    cars: Vec<Car>,
    flakes: Vec<Flake>,
    /// Rings of shine where a polished spot was left.
    shines: Vec<(f32, f32, f32, f32)>,
    moves: Vec<(usize, usize, f32)>,
    circling: Circling,
    pulse: f32,
    tremor: f32,
    jolt: i32,
    phase: usize,
    time: f32,
}

impl Glass {
    pub(super) fn new() -> Self {
        Self {
            rng: Rng(rand::random()),
            cols: 0,
            rows: 0,
            city: vec![],
            bill: vec![],
            bill_cells: vec![],
            bill_scratch: vec![],
            digits: SandText::new(true, true),
            placed: false,
            board: (0, 0, 0, 0),
            dust: Field::default(),
            grain: vec![],
            dither: vec![],
            window_buckets: vec![],
            neon_sign_cells: vec![],
            neon_pulse_cells: vec![],
            neon_frame_cells: vec![],
            beacon_cells: vec![],
            glint_candidates: vec![],
            dirty_base: RefCell::new(DirtyBase::default()),
            cache: RefCell::new(GlassCache::default()),
            drips: vec![],
            cars: vec![],
            flakes: vec![],
            shines: vec![],
            moves: vec![],
            circling: Circling::default(),
            pulse: 0.,
            tremor: 0.,
            jolt: 0,
            phase: 0,
            time: 0.,
        }
    }
    fn put(&mut self, x: i32, y: i32, px: Px) {
        if x >= 0 && y >= 0 && (x as usize) < self.cols && (y as usize) < self.rows {
            self.city[y as usize * self.cols + x as usize] = px;
        }
    }
    /// The skyline, once per grid: haze, far towers, near towers with their
    /// windows, neon signs, and the billboard tower in the middle.
    fn build(&mut self, kit: &Kit) {
        let (cols, rows) = (self.cols as i32, self.rows as i32);
        let s = (self.rows as f32 / 68.).max(0.4);
        let mut scratch = Raster::new(self.cols, self.rows);
        let mut letters = Vec::new();
        self.city.clear();
        self.city.resize(self.cols * self.rows, VOID);
        for y in 0..rows {
            let t = y as f32 / rows.max(1) as f32;
            for x in 0..cols {
                let g = hash((y * 9973 + x * 31) as u32);
                let px = if t < 0.45 && g < 0.012 {
                    Px { ch: '·', color: scale((200, 200, 255), 0.4 + g * 30.), glow: 0.2, kind: SKY, id: 0 }
                } else if g < t * t * 0.9 {
                    // Haze thickening towards the street glow.
                    Px { ch: '░', color: mix((30, 12, 52), (120, 30, 95), t * t), glow: 0.15, kind: SKY, id: 0 }
                } else {
                    VOID
                };
                self.city[(y * cols + x) as usize] = px;
            }
        }
        let bw = ((cols as f32 * 0.5) as i32).max(3);
        let bh = ((rows as f32 * 0.3) as i32).max(3);
        self.board = ((cols - bw) / 2, ((rows as f32 * 0.08) as i32).max(0), bw, bh);
        let mut id = 1u32;
        // Far towers, then near ones over them.
        for layer in 0..2 {
            let mut x = -(self.rng.next() * 6.) as i32;
            while x < cols {
                let w = ((5. + self.rng.next() * 12.) * s * kit.aspect * 0.5).max(3.) as i32;
                let top = if layer == 0 {
                    rows as f32 * (0.3 + self.rng.next() * 0.3)
                } else {
                    rows as f32 * (0.45 + self.rng.next() * 0.35)
                } as i32;
                let lit = 0.35 + self.rng.next() * 0.4;
                let tint = [AMBER, CYAN, PINK, (255, 230, 170)][(self.rng.next() * 4.) as usize % 4];
                let (sx, sy) = ((2. * s).round().max(2.) as i32, (2. * s).round().max(2.) as i32);
                for y in top..rows {
                    for xx in x..x + w {
                        let edge = xx == x || xx == x + w - 1;
                        let window = !edge && (xx - x) % sx == 1 && (y - top) % sy == 1 && y < rows - 1;
                        let px = if window {
                            id += 1;
                            let on = hash(id) < lit;
                            let c = if layer == 0 { scale(tint, 0.45) } else { tint };
                            Px { ch: if layer == 0 { '▪' } else { '▮' }, color: c, glow: if on { 0.5 } else { 0. }, kind: WINDOW, id: id ^ ((!on as u32) << 31) }
                        } else {
                            Px { ch: '█', color: if layer == 0 { (20, 18, 38) } else { BODY }, glow: 0., kind: WALL, id: 0 }
                        };
                        self.put(xx, y, px);
                    }
                }
                if layer == 1 && self.rng.next() < 0.45 {
                    let c = if self.rng.next() < 0.5 { CYAN } else { PINK };
                    for xx in x..x + w {
                        self.put(xx, top, Px { ch: '▀', color: c, glow: 0.9, kind: NEON, id });
                    }
                    id += 1;
                }
                if self.rng.next() < 0.35 {
                    let ax = x + w / 2;
                    let tall = (2. + self.rng.next() * 3. * s) as i32;
                    for y in top - tall..top {
                        self.put(ax, y, Px { ch: '│', color: (70, 70, 90), glow: 0., kind: WALL, id: 0 });
                    }
                    self.put(ax, top - tall - 1, Px { ch: '•', color: (255, 50, 60), glow: 0.8, kind: BEACON, id });
                    id += 1;
                }
                x += w + (self.rng.next() * 3. * s) as i32;
            }
        }
        // Vertical neon signs on the near towers, in the pixel font.
        let words = ["BAR", "HOTEL", "RAMEN", "24H", "CYBER", "ARCADE", "NOODLE", "OMARCHY"];
        let k = ((self.rows as f32 / 90.).round() as usize).max(1);
        let (_, lh) = crate::scenes3d::cyber::type_size("A", k);
        let lw = 3 * k as i32;
        let (bx, by, bw, bh) = self.board;
        let mut placed: Vec<i32> = vec![];
        for _ in 0..(cols / 25).clamp(1, 9) {
            let word = words[(self.rng.next() * words.len() as f32) as usize % words.len()];
            let tall = word.len() as i32 * (lh as i32 + 1);
            let x = 2 + (self.rng.next() * (cols - lw - 4).max(1) as f32) as i32;
            let y = (rows as f32 * (0.4 + self.rng.next() * 0.2)) as i32;
            let over_board = x + lw >= bx - 2 && x <= bx + bw + 2 && y <= by + bh + 2;
            if y + tall >= rows - 1 || over_board || placed.iter().any(|&p| (p - x).abs() < lw + 6) {
                continue;
            }
            placed.push(x);
            let c = [PINK, CYAN, AMBER, (150, 255, 120)][(self.rng.next() * 4.) as usize % 4];
            let cells = {
                let mut all = vec![];
                for (i, ch) in word.chars().enumerate() {
                    let s = ch.to_string();
                    stamp(&mut scratch, kit, &s, k, (x as f32 + lw as f32 / 2., y + i as i32 * (lh as i32 + 1), 1.), (255, 255, 255));
                    scratch.recycle(&mut letters);
                    all.extend(letters.iter().map(|c| (c.x, c.y, c.ch)));
                }
                all
            };
            for (cx, cy, ch) in cells {
                self.put(cx as i32, cy as i32, Px { ch, color: c, glow: 1., kind: NEON, id });
            }
            // A dark backing plate so the letters read against the haze.
            for yy in y - 1..y + tall {
                for xx in [x - 1, x + lw] {
                    self.put(xx, yy, Px { ch: '│', color: scale(c, 0.35), glow: 0.3, kind: NEON, id });
                }
            }
            id += 1;
        }
        // The billboard: a tower, a framed board.
        let (tx0, tx1) = (bx + bw / 2 - (bw / 6).max(1), bx + bw / 2 + (bw / 6).max(1));
        for y in by + bh..rows {
            for x in tx0..=tx1 {
                let px = if (x - tx0) % 3 == 1 && (y - by) % 2 == 0 && x < tx1 {
                    id += 1;
                    Px { ch: '▪', color: CYAN, glow: 0.5, kind: WINDOW, id }
                } else {
                    Px { ch: '█', color: BODY, glow: 0., kind: WALL, id: 0 }
                };
                self.put(x, y, px);
            }
        }
        for y in by..by + bh {
            for x in bx..bx + bw {
                let (l, r, t, b) = (x == bx, x == bx + bw - 1, y == by, y == by + bh - 1);
                let ch = match (l, r, t, b) {
                    (true, _, true, _) => '╔',
                    (_, true, true, _) => '╗',
                    (true, _, _, true) => '╚',
                    (_, true, _, true) => '╝',
                    (_, _, true, _) | (_, _, _, true) => '═',
                    (true, _, _, _) | (_, true, _, _) => '║',
                    _ => ' ',
                };
                let px = if ch == ' ' {
                    Px { ch: '█', color: (9, 6, 20), glow: 0., kind: WALL, id: 0 }
                } else {
                    Px { ch, color: PINK, glow: 0.9, kind: NEON, id: 0 }
                };
                self.put(x, y, px);
            }
        }
        // Index dynamic city cells once per build so incremental draws only
        // re-shade cells whose window bucket, neon flicker/pulse, or beacon flipped.
        self.window_buckets = vec![Vec::new(); 64];
        self.neon_sign_cells.clear();
        self.neon_pulse_cells.clear();
        self.neon_frame_cells.clear();
        self.beacon_cells.clear();
        for (i, px) in self.city.iter().enumerate() {
            match px.kind {
                WINDOW => self.window_buckets[(px.id & 63) as usize].push(i),
                NEON if px.id != 0 => {
                    self.neon_sign_cells.push(i);
                    if px.id % 5 == 0 {
                        self.neon_pulse_cells.push(i);
                    }
                }
                NEON => self.neon_frame_cells.push(i),
                BEACON => self.beacon_cells.push(i),
                _ => {}
            }
        }
    }
    /// Light the board where digit grains sit at home; the ones blown off
    /// are drawn loose, in front of the glass.
    fn seat(&mut self) {
        let mut prev = std::mem::take(&mut self.bill_cells);
        for &i in &prev {
            self.bill[i] = 'o';
        }
        let mut next = std::mem::take(&mut self.bill_scratch);
        next.clear();
        let dirty = self.dirty_base.get_mut();
        for g in &self.digits.grains {
            if g.away() >= 0.6 {
                continue;
            }
            let (x, y) = g.cell();
            if x >= 0 && y >= 0 && (x as usize) < self.cols && (y as usize) < self.rows {
                let i = y as usize * self.cols + x as usize;
                match self.bill[i] {
                    'o' => {
                        self.bill[i] = '█';
                        next.push(i);
                    }
                    '\0' => {
                        self.bill[i] = '█';
                        next.push(i);
                        dirty.mark(i);
                    }
                    _ => {}
                }
            }
        }
        for &i in &prev {
            if self.bill[i] == 'o' {
                self.bill[i] = '\0';
                dirty.mark(i);
            }
        }
        prev.clear();
        self.bill_scratch = prev;
        self.bill_cells = next;
    }
    fn landing(&self, kit: &Kit, x: usize, y: usize, n: (f32, f32), push: f32) -> usize {
        let tx = (x as f32 + n.0 * kit.aspect * push).round();
        let ty = (y as f32 + n.1 * push).round();
        if tx < 0. || ty < 0. || tx >= self.cols as f32 || ty >= self.rows as f32 {
            usize::MAX
        } else {
            ty as usize * self.cols + tx as usize
        }
    }
    fn apply_moves(&mut self) {
        let dirty = self.dirty_base.get_mut();
        for &(from, to, take) in &self.moves {
            if take == 0. {
                continue;
            }
            let prev_from = self.dust.v[from];
            let next_from = prev_from - take;
            if next_from != prev_from {
                self.dust.v[from] = next_from;
                dirty.mark(from);
            }
            if to != usize::MAX {
                let prev_to = self.dust.v[to];
                let next_to = (prev_to + take).min(1.8);
                if next_to != prev_to {
                    self.dust.v[to] = next_to;
                    dirty.mark(to);
                }
            }
        }
    }
    /// The cloth: dust along the stroke is pushed out to both edges.
    fn wipe(&mut self, kit: &Kit) {
        let Some(c) = kit.cursor else { return };
        let reach = kit.reach.max(0.8);
        let radius = (2.4 + kit.charge * 2.) * reach;
        let moved = kit.last.map_or(0., |l| kit.dist(l, c));
        let pass = (moved / radius).min(1.) * 0.9;
        // Resting polishes: past clean, to a shine that takes a while to dull.
        let polish = kit.dt * (0.6 + kit.charge * 2.5);
        let mut moves = std::mem::take(&mut self.moves);
        moves.clear();
        kit.sweep(radius, |x, y, w, n| {
            let i = y * self.cols + x;
            let d = self.dust.v[i];
            let lift = w.sqrt() * pass + w * polish;
            if d > 0. {
                let take = lift.min(d);
                let push = radius * w + 0.3 + self.grain[i] * 0.6;
                moves.push((i, self.landing(kit, x, y, n, push), take));
            } else if pass == 0. {
                moves.push((i, usize::MAX, (lift * 0.5).min(d + 0.6).max(0.)));
            }
        });
        self.moves = moves;
        self.apply_moves();
    }
}

impl Play for Glass {
    fn resize(&mut self, kit: &Kit) {
        self.cols = kit.cols;
        self.rows = kit.rows;
        let n = kit.cols * kit.rows;
        self.grain = (0..n).map(|i| hash(i as u32 ^ 0x51ed_270b)).collect();
        self.glint_candidates = self
            .grain
            .iter()
            .enumerate()
            .filter_map(|(i, &g)| (g < GLINT_GRAIN_CAP).then_some(i))
            .collect();
        self.dither = (0..n)
            .map(|i| {
                let x = i % kit.cols;
                let y = i / kit.cols;
                (BAYER[(y & 3) * 4 + (x & 3)] + 0.5) / 16. * 0.85 + self.grain[i] * 0.15
            })
            .collect();
        self.drips = (0..kit.cols).map(|x| hash(x as u32 ^ 0x2545_f491) < 0.3).collect();
        self.dust = Field::new(kit.cols, kit.rows, 0.);
        for (i, v) in self.dust.v.iter_mut().enumerate() {
            let (x, y) = ((i % kit.cols) as f32, (i / kit.cols) as f32);
            *v = 0.3 + super::super::noise(x * 0.04, y * 0.09) * 0.45 + self.grain[i] * 0.08;
        }
        #[cfg(test)]
        if std::env::var("GLASS_CLEAN").is_ok() {
            self.dust.v.fill(-0.6);
        }
        self.bill = vec!['\0'; n];
        self.bill_cells.clear();
        self.bill_scratch.clear();
        self.dirty_base.get_mut().reset(n);
        self.build(kit);
        let (bx, by, bw, bh) = self.board;
        self.placed = kit.cols >= 8 && kit.rows >= 4;
        self.digits = SandText::new(true, true);
        if self.placed {
            let (mx, my) = ((bw / 14).max(1) + 1, (bh / 6).max(1));
            self.digits.place(kit, (bx + mx, by + my, (bw - 2 * mx).max(1) as usize, (bh - 2 * my).max(1) as usize));
        }
        self.seat();
        self.flakes.clear();
        self.cars.clear();
        let lanes = (kit.rows / 14).clamp(1, 8);
        for i in 0..lanes {
            let y = kit.rows as f32 * (0.06 + 0.4 * self.rng.next());
            let v = (6. + self.rng.next() * 18.) * if i % 2 == 0 { 1. } else { -1. } * kit.reach.max(0.8);
            let color = if v > 0. { (255, 80, 70) } else { (230, 240, 255) };
            self.cars.push(Car { x: self.rng.next() * kit.cols as f32, y, v, color });
        }
    }

    fn step(&mut self, kit: &Kit) {
        if self.dust.v.len() != kit.cols * kit.rows {
            return;
        }
        let (dt, reach, s) = (kit.dt, kit.reach.max(0.8), kit.sound);
        self.time = kit.time;
        if self.placed {
            self.digits.step(kit);
            self.seat();
        }
        self.pulse = (self.pulse - dt * 4.).max(0.);
        if let Some(b) = kit.beat {
            self.pulse = self.pulse.max(b.min(1.));
            // The pane jumps a cell on a hard beat.
            if b > 0.6 {
                self.jolt = if self.rng.next() < 0.5 { 1 } else { -1 };
            }
        } else if self.rng.next() < dt * 12. {
            self.jolt = 0;
        }
        self.tremor = (self.tremor - dt).max(0.);
        if kit.drop {
            self.tremor = 1.4;
            self.pulse = 1.;
        }
        if self.tremor > 0. {
            self.jolt = ((self.rng.next() - 0.5) * 5. * self.tremor.min(1.)).round() as i32;
        }

        self.wipe(kit);
        self.shines.retain(|s| kit.time - s.2 < 1.);
        if let (Some((c, rate)), Some(at)) = (self.circling.read(kit), kit.cursor) {
            // Round and round: a clean ring where the cloth goes.
            let radius = kit.dist(c, at).clamp(2., self.rows as f32 * 0.45);
            let band = 1.8 * reach;
            let fade = (dt * (4. + rate.abs() * 2.)).min(1.);
            let rx = (radius + band) * kit.aspect;
            let (x0, x1) = ((c.0 - rx).max(0.) as usize, ((c.0 + rx).max(0.) as usize).min(self.cols - 1));
            let (y0, y1) = ((c.1 - radius - band).max(0.) as usize, ((c.1 + radius + band).max(0.) as usize).min(self.rows - 1));
            let dirty = self.dirty_base.get_mut();
            for y in y0..=y1 {
                for x in x0..=x1 {
                    let d = kit.dist((x as f32, y as f32), c);
                    if d < radius + band {
                        let i = y * self.cols + x;
                        let old = self.dust.v[i];
                        let next = old - old.max(0.) * fade * if d > radius - band { 1. } else { 0.4 };
                        if next != old {
                            self.dust.v[i] = next;
                            dirty.mark(i);
                        }
                    }
                }
            }
        }
        if kit.shake {
            // Shaken off: most of the coat falls away in flakes.
            for i in 0..self.dust.v.len() {
                let v = &mut self.dust.v[i];
                if *v > 0.3 && self.grain[i] < 0.02 && self.flakes.len() < 4000 {
                    self.flakes.push(Flake { x: (i % self.cols) as f32, y: (i / self.cols) as f32, vy: 0., life: 1.5 });
                }
                if *v > 0. {
                    *v *= 0.3;
                }
            }
            self.dirty_base.get_mut().mark_full();
        }

        // Dust settles, a quarter of the rows a frame; heavy dust runs down
        // when the bass shakes the pane.
        let settle = (1. / 120. + (s.bass + s.treble) / 45.) * dt * 4.;
        let shake = if self.tremor > 0. { 1.5 } else { ((s.bass - 0.45) / 0.55).max(0.) };
        let run = shake * dt * 4. * 1.5;
        let phase = self.phase % 4;
        self.phase += 1;
        let (w, h) = (self.cols, self.rows);
        // Bottom up, so a streak moves one row a pass rather than all the way.
        let count = if h > phase { (h - phase).div_ceil(4) } else { 0 };
        let dirty = self.dirty_base.get_mut();
        for k in (0..count).rev() {
            let y = phase + k * 4;
            for x in 0..w {
                let i = y * w + x;
                let g = self.grain[i];
                let v = self.dust.v[i];
                if v < 1. {
                    let next = (v + settle * (0.4 + g * 1.2)).min(1.);
                    if next != v {
                        self.dust.v[i] = next;
                        dirty.mark(i);
                    }
                }
                // Only some columns run, so the dust leaves streaks, not a curtain.
                if run > 0. && v > 0.85 && y + 1 < h && self.drips[x] {
                    let m = ((v - 0.65) * run * (0.5 + g)).min(v - 0.65);
                    if m != 0. {
                        let below = i + w + if g < 0.15 && x + 1 < w { 1 } else { 0 };
                        self.dust.v[i] -= m;
                        dirty.mark(i);
                        let prev_below = self.dust.v[below];
                        let next_below = (prev_below + m).min(1.8);
                        if next_below != prev_below {
                            self.dust.v[below] = next_below;
                            dirty.mark(below);
                        }
                    }
                }
            }
        }
        for f in &mut self.flakes {
            f.vy += 40. * reach * dt;
            f.y += f.vy * dt;
            f.life -= dt;
        }
        let rows = self.rows as f32;
        self.flakes.retain(|f| f.life > 0. && f.y < rows);
        let cols = self.cols as f32;
        for c in &mut self.cars {
            c.x += c.v * dt * (1. + s.bass * 0.8);
            if c.x > cols + 4. {
                c.x = -4.;
            } else if c.x < -4. {
                c.x = cols + 4.;
            }
        }
    }

    fn draw(&self, r: &mut Raster, kit: &Kit) {
        let (cols, rows) = (self.cols, self.rows);
        if cols == 0 || self.city.len() != cols * rows || kit.cols != cols || kit.rows != rows {
            return;
        }
        let mut cache = self.cache.borrow_mut();
        self.update_base_cache(kit, &mut cache);
        let mask = r.shared_mask();
        let full = [(0, cols)];
        for y in 0..rows {
            let spans = mask.as_deref().map_or(full.as_slice(), |m| m.row_spans(y));
            if spans.is_empty() {
                continue;
            }
            let row = y * cols;
            for &(x0, x1) in spans {
                for x in x0..x1 {
                    let cell = cache.base[row + x];
                    if cell.depth != 0 {
                        r.dot(x as i32, y as i32, base_depth_f32(cell.depth), cell.ch, cell.color);
                    }
                }
            }
        }
        drop(cache);
        self.paint_overlays(kit, |x, y, z, ch, color| r.dot(x, y, z, ch, color));
    }

    fn draw_plane(
        &self,
        kit: &Kit,
        mask: Option<&Arc<crate::occlusion::VisibleMask>>,
        plane: &mut CellPlane,
        table: &mut GlyphTable,
    ) -> Option<u64> {
        let (cols, rows) = (self.cols, self.rows);
        if cols == 0 || rows == 0 || self.city.len() != cols * rows || kit.cols != cols || kit.rows != rows {
            return None;
        }
        let mut cache = self.cache.borrow_mut();
        self.update_base_cache(kit, &mut cache);
        Some(self.fill_retained_plane(kit, mask, &mut cache, plane, table))
    }
}

impl Glass {
    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn shade_base_cell(
        &self,
        i: usize,
        x: usize,
        row: usize,
        epoch: f32,
        flick: u32,
        treble: f32,
        time: f32,
        bright: f32,
        jolt: i32,
    ) -> BaseCell {
        let cols = self.cols;
        let (bx, _, bw, _) = self.board;
        let dx = if jolt == 0 {
            x
        } else {
            (x as i32 + jolt).clamp(0, cols as i32 - 1) as usize
        };
        let d = self.dust.v[row + dx];
        let mut px = self.city[i];
        let letter = self.bill[i];
        if letter != '\0' {
            let t = (x as f32 - bx as f32) / bw.max(1) as f32;
            px = Px { ch: letter, color: scale(mix(CYAN, PINK, t), bright), glow: 1., kind: NEON, id: 0 };
        } else {
            match px.kind {
                WINDOW => {
                    let off = px.id >> 31 == 1;
                    let id = px.id & 0x7fff_ffff;
                    let turn = (epoch + (id & 63) as f32 * 0.14) as u32;
                    let flip = hash(id.wrapping_mul(0x9e37_79b9) ^ turn.wrapping_mul(2_654_435_761)) < 0.25;
                    if off != flip {
                        px.color = (28, 28, 44);
                        px.glow = 0.;
                    }
                }
                NEON if px.id != 0 => {
                    if hash(px.id ^ flick.wrapping_mul(97)) < treble * 0.12 {
                        px.color = scale(px.color, 0.25);
                        px.glow = 0.2;
                    } else if px.id % 5 == 0 {
                        px.color = scale(px.color, bright.min(1.3));
                    }
                }
                NEON => px.color = scale(px.color, 0.8 + self.pulse * 0.5),
                BEACON => {
                    if (time * 2.2 + px.id as f32).sin() < 0.3 {
                        px.color = (60, 10, 14);
                        px.glow = 0.;
                    }
                }
                _ => {}
            }
        }
        if d <= 0.06 {
            let g = self.grain[i];
            if d < -0.05 && g < 0.003 + treble * 0.004 && (time * 5. + g * 900.).sin() > 0.5 {
                return BaseCell { ch: '+', color: (235, 245, 255), depth: 2 };
            }
            if px.ch != '\0' {
                let polished = (-d).clamp(0., 0.6);
                return BaseCell { ch: px.ch, color: scale(px.color, 1. + polished * 0.3), depth: 1 };
            }
            return BaseCell::default();
        }
        let dd = d.min(1.);
        let g = self.dither[i];
        if g < dd * 0.82 {
            let ch = if d > 1.15 {
                '▓'
            } else if d > 0.82 {
                '▒'
            } else if d > 0.38 {
                '░'
            } else {
                '·'
            };
            let film = scale(DUST, 0.2 + 0.2 * dd + (d - 1.).max(0.) * 0.45);
            let lit = if px.ch != '\0' { px.glow } else { 0. };
            let color = if lit == 0. {
                film
            } else {
                mix(film, scale(px.color, 0.9), lit * (0.85 - dd * 0.15))
            };
            BaseCell { ch, color, depth: 2 }
        } else if px.ch != '\0' {
            let keep = 1. - 0.8 * dd * (1. - px.glow * 0.5);
            BaseCell { ch: px.ch, color: scale(px.color, keep), depth: 1 }
        } else {
            BaseCell::default()
        }
    }

    fn update_base_cache(&self, kit: &Kit, cache: &mut GlassCache) {
        let (cols, rows) = (self.cols, self.rows);
        let total = cols * rows;
        let mut dirty = self.dirty_base.borrow_mut();
        let resized = cache.cols != cols || cache.rows != rows || cache.base.len() != total;
        if resized {
            cache.cols = cols;
            cache.rows = rows;
            cache.base.clear();
            cache.base.resize(total, BaseCell::default());
            cache.fg.clear();
            cache.hi.clear();
            cache.has_hi = false;
            cache.fg_synced = false;
            cache.fg_full_dirty = true;
            cache.fg_dirty_bits.clear();
            cache.fg_dirty_bits.resize(total.div_ceil(64), 0);
            cache.row_digests.clear();
            cache.row_counts.clear();
            cache.dirty_rows.clear();
            cache.overlay_depth.clear();
            cache.prev_overlay.clear();
            cache.cur_overlay.clear();
            cache.last_beacon_off.clear();
            cache.last_beacon_off.resize(self.beacon_cells.len(), false);
            cache.last_mask = None;
            dirty.full = true;
        }
        let s = kit.sound;
        let time = kit.time;
        let epoch = time * 0.12;
        let flick = (time * 23.) as u32;
        let bright = 1. + self.pulse * 0.6;
        let jolt = self.jolt;
        if jolt != 0 || cache.last_jolt != jolt || (0.003 + s.treble * 0.004) > GLINT_GRAIN_CAP {
            dirty.full = true;
        }
        if dirty.full {
            dirty.full = false;
            dirty.bits.fill(0);
            cache.last_jolt = jolt;
            cache.last_pulse = self.pulse;
            cache.last_treble = s.treble;
            cache.last_flick = flick;
            for b in 0..64 {
                cache.last_window_turns[b] = (epoch + b as f32 * 0.14) as u32;
            }
            for (k, &idx) in self.beacon_cells.iter().enumerate() {
                cache.last_beacon_off[k] = (time * 2.2 + self.city[idx].id as f32).sin() < 0.3;
            }
            if cache.fg_synced && !cache.fg_full_dirty {
                for y in 0..rows {
                    let row = y * cols;
                    for x in 0..cols {
                        let i = row + x;
                        let next = self.shade_base_cell(i, x, row, epoch, flick, s.treble, time, bright, jolt);
                        if cache.base[i] != next {
                            cache.base[i] = next;
                            cache.fg_dirty_bits[i >> 6] |= 1u64 << (i & 63);
                        }
                    }
                }
            } else {
                for y in 0..rows {
                    let row = y * cols;
                    for x in 0..cols {
                        let i = row + x;
                        cache.base[i] = self.shade_base_cell(i, x, row, epoch, flick, s.treble, time, bright, jolt);
                    }
                }
                cache.fg_full_dirty = true;
            }
            return;
        }
        // Incremental update: mark only cells whose temporal inputs changed.
        for b in 0..64 {
            let turn = (epoch + b as f32 * 0.14) as u32;
            if turn != cache.last_window_turns[b] {
                cache.last_window_turns[b] = turn;
                for &i in &self.window_buckets[b] {
                    dirty.bits[i >> 6] |= 1u64 << (i & 63);
                }
            }
        }
        if (s.treble > 0. || cache.last_treble > 0.) && (flick != cache.last_flick || s.treble != cache.last_treble) {
            for &i in &self.neon_sign_cells {
                dirty.bits[i >> 6] |= 1u64 << (i & 63);
            }
        }
        cache.last_flick = flick;
        cache.last_treble = s.treble;
        if self.pulse != cache.last_pulse {
            cache.last_pulse = self.pulse;
            for &i in &self.bill_cells {
                dirty.bits[i >> 6] |= 1u64 << (i & 63);
            }
            for &i in &self.neon_pulse_cells {
                dirty.bits[i >> 6] |= 1u64 << (i & 63);
            }
            for &i in &self.neon_frame_cells {
                dirty.bits[i >> 6] |= 1u64 << (i & 63);
            }
        }
        for (k, &i) in self.beacon_cells.iter().enumerate() {
            let off = (time * 2.2 + self.city[i].id as f32).sin() < 0.3;
            if off != cache.last_beacon_off[k] {
                cache.last_beacon_off[k] = off;
                dirty.bits[i >> 6] |= 1u64 << (i & 63);
            }
        }
        for &i in &self.glint_candidates {
            if self.dust.v[i] < -0.05 {
                dirty.bits[i >> 6] |= 1u64 << (i & 63);
            }
        }
        let track_fg = cache.fg_synced && !cache.fg_full_dirty;
        for (w_idx, bits) in dirty.bits.iter_mut().enumerate() {
            let mut left = std::mem::take(bits);
            if left == 0 {
                continue;
            }
            let base_i = w_idx << 6;
            while left != 0 {
                let i = base_i + left.trailing_zeros() as usize;
                left &= left - 1;
                if i >= total {
                    break;
                }
                let y = i / cols;
                let row = y * cols;
                let x = i - row;
                let next = self.shade_base_cell(i, x, row, epoch, flick, s.treble, time, bright, 0);
                if cache.base[i] != next {
                    cache.base[i] = next;
                    if track_fg {
                        cache.fg_dirty_bits[w_idx] |= 1u64 << (i & 63);
                    }
                }
            }
        }
    }

    fn paint_overlays(&self, kit: &Kit, mut dot: impl FnMut(i32, i32, f32, char, Color)) {
        let (cols, rows) = (self.cols, self.rows);
        let time = kit.time;
        let (bx, _, bw, _) = self.board;
        let bright = 1. + self.pulse * 0.6;
        let v = &self.dust.v;
        for c in &self.cars {
            let (x, y) = (c.x.round() as i32, c.y.round() as i32);
            if x < 0 || y < 0 || x as usize >= cols || y as usize >= rows {
                continue;
            }
            let d = v[y as usize * cols + x as usize].clamp(0., 1.);
            let k = 1. - d * 0.7;
            dot(x, y, 5.5, '▬', scale((150, 150, 175), k));
            let back = if c.v > 0. { -1 } else { 1 };
            for t in 1..4 {
                dot(x + back * t, y, 5.6, '·', scale(c.color, k * (1. - t as f32 * 0.25)));
            }
        }
        for f in &self.flakes {
            dot(f.x as i32, f.y as i32, 2., '·', scale(DUST, 0.3 + f.life * 0.3));
        }
        for &(x, y, born, k) in &self.shines {
            let age = time - born;
            let light = (1. - age).max(0.);
            paint_ring(
                kit,
                (x, y),
                (2.5 + 4. * k) * kit.reach.max(0.8) * (0.6 + age),
                age * 3.,
                1.,
                '•',
                scale((215, 240, 255), light),
                &mut dot,
            );
        }
        // Neon sand blown off the sign rides in front of the dusty pane.
        let span = bw.max(1) as f32;
        for g in &self.digits.grains {
            if g.away() < 0.6 {
                continue;
            }
            let tone = mix(CYAN, PINK, (g.home.0 - bx as f32) / span);
            let glint = (time * 6. + g.phase).sin().max(0.).powi(4);
            let ch = if glint > 0.5 { '●' } else { '•' };
            let (gx, gy) = g.cell();
            dot(
                gx,
                gy,
                0.8,
                ch,
                scale(mix(tone, (255, 255, 255), glint * 0.45), (1. + glint * 0.3) * bright.min(1.3)),
            );
        }
        if let (Some(c), true) = (kit.cursor, kit.speed > 2.) {
            // The cloth: a soft pale edge round the stroke.
            let radius = (2.4 + kit.charge * 2.) * kit.reach.max(0.8);
            paint_ring(kit, c, radius, time, 1.5, '·', (95, 95, 115), &mut dot);
        }
    }

    fn fill_retained_plane(
        &self,
        kit: &Kit,
        mask: Option<&Arc<crate::occlusion::VisibleMask>>,
        cache: &mut GlassCache,
        plane: &mut CellPlane,
        table: &mut GlyphTable,
    ) -> u64 {
        let (cols, rows) = (self.cols, self.rows);
        let total = cols * rows;
        let mask_same = match (&cache.last_mask, mask) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if !mask_same {
            cache.last_mask = mask.cloned();
            cache.fg_full_dirty = true;
        }
        let mask_ref = mask.map(Arc::as_ref);
        // Repeat once only if `GlyphTable` overflows and bumps its epoch mid-frame.
        for _attempt in 0..2 {
            if !cache.fg_synced || cache.glyph_epoch != table.epoch() {
                cache.fg.resize(total * 4, 0);
                cache.hi.clear();
                cache.has_hi = false;
                cache.row_digests.resize(rows, 0);
                cache.row_counts.resize(rows, 0);
                cache.dirty_rows.resize(rows, true);
                cache.overlay_depth.clear();
                cache.overlay_depth.resize(total, f32::NEG_INFINITY);
                cache.prev_overlay.clear();
                cache.cur_overlay.clear();
                cache.glyph_epoch = table.epoch();
                cache.fg_synced = true;
                cache.fg_full_dirty = true;
            }
            if cache.fg_full_dirty {
                cache.fg_full_dirty = false;
                cache.fg_dirty_bits.fill(0);
                cache.prev_overlay.clear();
                cache.has_hi = false;
                if let Some(m) = mask_ref {
                    for i in 0..total {
                        let cell = if m.index_visible(i) { cache.base[i] } else { BaseCell::default() };
                        if cell.depth == 0 {
                            cache.fg[i * 4..i * 4 + 4].fill(0);
                            if cache.has_hi {
                                cache.hi[i] = 0;
                            }
                        } else {
                            write_fg_cell(&mut cache.fg, &mut cache.hi, &mut cache.has_hi, total, i, cell.ch, cell.color, table);
                        }
                    }
                } else {
                    for i in 0..total {
                        let cell = cache.base[i];
                        if cell.depth == 0 {
                            cache.fg[i * 4..i * 4 + 4].fill(0);
                            if cache.has_hi {
                                cache.hi[i] = 0;
                            }
                        } else {
                            write_fg_cell(&mut cache.fg, &mut cache.hi, &mut cache.has_hi, total, i, cell.ch, cell.color, table);
                        }
                    }
                }
                cache.dirty_rows.fill(true);
            } else {
                // 1. Restore cells overwritten by previous frame's sparse overlays.
                for &i in &cache.prev_overlay {
                    let visible = mask_ref.is_none_or(|m| m.index_visible(i));
                    let cell = if visible { cache.base[i] } else { BaseCell::default() };
                    if cell.depth == 0 {
                        cache.fg[i * 4..i * 4 + 4].fill(0);
                        if cache.has_hi {
                            cache.hi[i] = 0;
                        }
                    } else {
                        write_fg_cell(&mut cache.fg, &mut cache.hi, &mut cache.has_hi, total, i, cell.ch, cell.color, table);
                    }
                    cache.dirty_rows[i / cols] = true;
                }
                cache.prev_overlay.clear();
                // 2. Patch only base cells whose shaded value changed.
                for (w_idx, bits) in cache.fg_dirty_bits.iter_mut().enumerate() {
                    let mut left = std::mem::take(bits);
                    if left == 0 {
                        continue;
                    }
                    let base_i = w_idx << 6;
                    while left != 0 {
                        let i = base_i + left.trailing_zeros() as usize;
                        left &= left - 1;
                        if i >= total {
                            break;
                        }
                        let visible = mask_ref.is_none_or(|m| m.index_visible(i));
                        let cell = if visible { cache.base[i] } else { BaseCell::default() };
                        if cell.depth == 0 {
                            cache.fg[i * 4..i * 4 + 4].fill(0);
                            if cache.has_hi {
                                cache.hi[i] = 0;
                            }
                        } else {
                            write_fg_cell(&mut cache.fg, &mut cache.hi, &mut cache.has_hi, total, i, cell.ch, cell.color, table);
                        }
                        cache.dirty_rows[i / cols] = true;
                    }
                }
            }
            // 3. Paint current frame's sparse overlays with exact depth testing.
            self.paint_overlays(kit, |x, y, z, ch, color| {
                if x < 0 || y < 0 || x as usize >= cols || y as usize >= rows {
                    return;
                }
                let i = y as usize * cols + x as usize;
                if mask_ref.is_some_and(|m| !m.index_visible(i)) {
                    return;
                }
                let prev_z = cache.overlay_depth[i];
                let cur_z = if prev_z == f32::NEG_INFINITY {
                    base_depth_f32(cache.base[i].depth)
                } else {
                    prev_z
                };
                if z < cur_z {
                    if prev_z == f32::NEG_INFINITY {
                        cache.cur_overlay.push(i);
                    }
                    cache.overlay_depth[i] = z;
                    write_fg_cell(&mut cache.fg, &mut cache.hi, &mut cache.has_hi, total, i, ch, color, table);
                    cache.dirty_rows[y as usize] = true;
                }
            });
            for &i in &cache.cur_overlay {
                cache.overlay_depth[i] = f32::NEG_INFINITY;
            }
            std::mem::swap(&mut cache.prev_overlay, &mut cache.cur_overlay);
            cache.cur_overlay.clear();
            if cache.glyph_epoch == table.epoch() {
                break;
            }
            cache.fg_synced = false;
        }
        // 4. Recompute per-row 64-bit digests ONLY for dirty rows.
        for y in 0..rows {
            if !cache.dirty_rows[y] {
                continue;
            }
            cache.dirty_rows[y] = false;
            let row_start = y * cols;
            let mut h = ROW_DIGEST_SEED;
            let mut count = 0u32;
            if !cache.has_hi {
                for x in 0..cols {
                    let off = (row_start + x) * 4;
                    let r = cache.fg[off];
                    let g = cache.fg[off + 1];
                    let b = cache.fg[off + 2];
                    let id = cache.fg[off + 3] as u16;
                    if (r | g | b) != 0 || id != 0 {
                        h = row_digest_cell(h, x, r, g, b, id);
                        count += 1;
                    }
                }
            } else {
                for x in 0..cols {
                    let cell_i = row_start + x;
                    let off = cell_i * 4;
                    let r = cache.fg[off];
                    let g = cache.fg[off + 1];
                    let b = cache.fg[off + 2];
                    let id = (cache.fg[off + 3] as u16) | (((cache.hi[cell_i] >> 1) as u16) << 8);
                    if (r | g | b) != 0 || id != 0 {
                        h = row_digest_cell(h, x, r, g, b, id);
                        count += 1;
                    }
                }
            }
            cache.row_digests[y] = row_digest_finish(h, count as usize);
            cache.row_counts[y] = count;
        }
        let emitted: usize = cache.row_counts.iter().map(|&c| c as usize).sum();
        let print = plane_print_from_row_digests(&cache.row_digests, emitted, table.epoch());
        // 5. Copy compact retained plane & row digests into the handoff `CellPlane`.
        plane.cols = cols;
        plane.rows = rows;
        if plane.fg.len() != cache.fg.len() {
            plane.fg.resize(cache.fg.len(), 0);
        }
        plane.fg.copy_from_slice(&cache.fg);
        plane.has_hi = cache.has_hi;
        if cache.has_hi {
            if plane.hi.len() != cache.hi.len() {
                plane.hi.resize(cache.hi.len(), 0);
            }
            plane.hi.copy_from_slice(&cache.hi);
        }
        if plane.row_digests.len() != rows {
            plane.row_digests.resize(rows, 0);
        }
        plane.row_digests.copy_from_slice(&cache.row_digests);
        plane.glyph_epoch = table.epoch();
        plane.glyph_count = table.len();
        print
    }

    #[cfg(test)]
    fn draw_reference(&self, r: &mut Raster, kit: &Kit) {
        let (cols, rows) = (self.cols, self.rows);
        if cols == 0 || self.city.len() != cols * rows || kit.cols != cols || kit.rows != rows {
            return;
        }
        let s = kit.sound;
        let time = kit.time;
        let epoch = time * 0.12;
        let flick = (time * 23.) as u32;
        let bright = 1. + self.pulse * 0.6;
        let jolt = self.jolt;
        let mask = r.shared_mask();
        let full = [(0, cols)];
        for y in 0..rows {
            let spans = mask.as_deref().map_or(full.as_slice(), |m| m.row_spans(y));
            if spans.is_empty() {
                continue;
            }
            let row = y * cols;
            for &(x0, x1) in spans {
                for x in x0..x1 {
                    let cell = self.shade_base_cell(row + x, x, row, epoch, flick, s.treble, time, bright, jolt);
                    if cell.depth != 0 {
                        r.dot(x as i32, y as i32, base_depth_f32(cell.depth), cell.ch, cell.color);
                    }
                }
            }
        }
        self.paint_overlays(kit, |x, y, z, ch, color| r.dot(x, y, z, ch, color));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive_matrix::Sound;

    #[test]
    fn incremental_plane_is_bit_identical_to_full_reference_over_60_frames() {
        let mut glass = Glass::new();
        glass.rng = Rng(0x5eed_cafe);
        let mut kit = Kit {
            cols: 160,
            rows: 48,
            aspect: 2.0,
            dt: 1. / 30.,
            reach: 1.0,
            hms: (12, 34, 0),
            ..Kit::default()
        };
        glass.resize(&kit);

        // Also run a second identical `Glass` sharing a pre-seeded GlyphTable so
        // both paths assign identical slot IDs from frame 0 and match raw bytes,
        // `row_digests`, and `print` bit-for-bit across all 60 frames!
        let mut ref_table = GlyphTable::new();
        let mut inc_table = GlyphTable::new();
        let mut same_table = GlyphTable::new();
        for ch in ['·', '░', '▒', '▓', '█', '▪', '▮', '▀', '│', '•', '●', '╔', '╗', '╚', '╝', '═', '║', '▬', '+'] {
            ref_table.intern(ch, 1);
            same_table.intern(ch, 1);
        }
        let mut ref_plane = CellPlane::default();
        let mut inc_plane = CellPlane::default();
        let mut same_plane = CellPlane::default();
        let mut raster = Raster::new(kit.cols, kit.rows);
        let mut same_glass = Glass::new();
        same_glass.rng = Rng(0x5eed_cafe);
        same_glass.resize(&kit);

        let decode = |plane: &CellPlane, table: &GlyphTable| -> Vec<(u8, u8, u8, char)> {
            let n = plane.cols * plane.rows;
            let entries = table.entries();
            (0..n)
                .map(|i| {
                    let off = i * 4;
                    let r = plane.fg[off];
                    let g = plane.fg[off + 1];
                    let b = plane.fg[off + 2];
                    let lo = plane.fg[off + 3] as u16;
                    let hi = if plane.has_hi { ((plane.hi[i] >> 1) as u16) << 8 } else { 0 };
                    let id = lo | hi;
                    let ch = if id == 0 { '\0' } else { entries[(id - 1) as usize].0 };
                    (r, g, b, ch)
                })
                .collect()
        };

        let half_mask = Arc::new(crate::occlusion::VisibleMask::from_rects(
            160,
            48,
            &[[0.0, 0.0, 0.4, 1.0], [0.65, 0.2, 0.35, 0.7]],
            1,
        ));

        for frame in 0..60 {
            kit.time += kit.dt;
            // Exercise idle, settling, window flips (jump time at frame 15),
            // cursor wipe & polish, music beat/treble/jolt, drop, shake,
            // minute change, occlusion mask, and resize!
            kit.beat = None;
            kit.drop = false;
            kit.shake = false;
            kit.sound = Sound::default();
            kit.last = kit.cursor;
            kit.cursor = None;
            kit.speed = 0.;
            kit.charge = 0.;

            match frame {
                0..=9 => {
                    // Pure idle + dust settling.
                }
                10..=19 => {
                    // Jump time forward to trigger window bucket flips & beacons.
                    kit.time += 1.2;
                }
                20..=27 => {
                    // Cursor wiping & polishing the glass (creates negative dust + glints).
                    let u = (frame - 20) as f32 / 7.0;
                    kit.cursor = Some((30. + u * 80., 16. + (u * 3.).sin() * 6.));
                    kit.speed = 12.;
                    kit.charge = 0.8;
                }
                28..=37 => {
                    // Loud music with treble flicker, hard beats (jolt != 0), and drop.
                    kit.sound = Sound { bass: 0.85, treble: 0.9 };
                    if frame == 30 {
                        kit.beat = Some(0.95);
                    }
                    if frame == 34 {
                        kit.drop = true;
                    }
                }
                38 => {
                    // Shake (flakes + dust falloff) + minute change on billboard.
                    kit.shake = true;
                    kit.hms = (12, 35, 0);
                }
                39..=47 => {
                    // Return to silence / settling after shake & jolt.
                    kit.hms = (12, 35, 0);
                }
                48 => {
                    // Resize mid-stream!
                    kit.cols = 120;
                    kit.rows = 36;
                    glass.resize(&kit);
                    same_glass.resize(&kit);
                    raster = Raster::new(kit.cols, kit.rows);
                }
                _ => {
                    // Post-resize idle + music.
                    kit.sound = Sound { bass: 0.2, treble: 0.4 };
                }
            }

            glass.step(&kit);
            same_glass.step(&kit);

            let mask = if (40..=45).contains(&frame) {
                Some(&half_mask)
            } else {
                None
            };

            // Full reference path: `draw_reference` -> `Raster::recycle_visible_to_plane_with_print`.
            raster.set_mask(mask.cloned());
            glass.draw_reference(&mut raster, &kit);
            let _ = raster.recycle_visible_to_plane_with_print(&mut ref_plane, &mut ref_table);

            // Incremental direct plane path (fresh GlyphTable, dynamic interning order).
            let inc_print = glass
                .draw_plane(&kit, mask, &mut inc_plane, &mut inc_table)
                .expect("draw_plane should succeed");

            // 1. Every cell's decoded `(r, g, b, ch)` must match 100% identically.
            assert_eq!(
                decode(&inc_plane, &inc_table),
                decode(&ref_plane, &ref_table),
                "decoded cell mismatch at frame {frame}"
            );
            assert_ne!(inc_print, 0);

            // 2. With identical GlyphTable slot assignments, raw `fg`, `has_hi`,
            // `row_digests`, and `print` must be 100% byte-identical on every frame!
            raster.set_mask(mask.cloned());
            same_glass.draw_reference(&mut raster, &kit);
            let same_ref_print = raster.recycle_visible_to_plane_with_print(&mut ref_plane, &mut ref_table);
            let same_print = same_glass
                .draw_plane(&kit, mask, &mut same_plane, &mut same_table)
                .unwrap();
            assert_eq!(same_plane.fg, ref_plane.fg, "raw fg mismatch at frame {frame}");
            assert_eq!(same_plane.has_hi, ref_plane.has_hi, "has_hi mismatch at frame {frame}");
            assert_eq!(same_plane.row_digests, ref_plane.row_digests, "row_digests mismatch at frame {frame}");
            assert_eq!(same_print, same_ref_print, "frame print mismatch at frame {frame}");
        }
    }

    #[test]
    #[ignore = "manual benchmark: idle vs active sand-clock-glass direct CellPlane cost"]
    fn glass_incremental_plane_cost() {
        use std::time::{Duration, Instant};
        let (cols, rows, aspect) = (936, 279, 1.75);
        let mut glass = Glass::new();
        let mut kit = Kit {
            cols,
            rows,
            aspect,
            dt: 1. / 60.,
            reach: 2.0,
            hms: (12, 34, 56),
            ..Kit::default()
        };
        glass.resize(&kit);
        let mut plane = CellPlane::default();
        let mut table = GlyphTable::new();
        let mut raster = Raster::new(cols, rows);
        let mut ref_plane = CellPlane::default();
        let mut ref_table = GlyphTable::new();

        // Warm up once, then measure active (settling + loud music) and settled idle.
        glass.step(&kit);
        glass.draw_plane(&kit, None, &mut plane, &mut table);

        let frames = 120;
        let loud = Sound { bass: 0.6, treble: 0.5 };
        let (mut active_inc, mut active_ref) = (Duration::ZERO, Duration::ZERO);
        for i in 0..frames {
            kit.time += kit.dt;
            kit.sound = loud;
            kit.last = kit.cursor;
            kit.cursor = Some((cols as f32 * (0.3 + (i as f32 * 0.03).sin() * 0.2), rows as f32 * 0.5));
            glass.step(&kit);
            let t = Instant::now();
            let _ = glass.draw_plane(&kit, None, &mut plane, &mut table);
            active_inc += t.elapsed();

            let t = Instant::now();
            glass.draw_reference(&mut raster, &kit);
            let _ = raster.recycle_visible_to_plane_with_print(&mut ref_plane, &mut ref_table);
            active_ref += t.elapsed();
        }

        // Settled idle: dust finished settling to 1.0, silence, no cursor.
        glass.dust.v.fill(1.0);
        glass.dirty_base.get_mut().mark_full();
        kit.sound = Sound::default();
        kit.cursor = None;
        kit.last = None;
        kit.speed = 0.;
        kit.charge = 0.;
        glass.pulse = 0.;
        glass.tremor = 0.;
        glass.jolt = 0;
        glass.step(&kit);
        let _ = glass.draw_plane(&kit, None, &mut plane, &mut table);

        let (mut idle_inc, mut idle_ref) = (Duration::ZERO, Duration::ZERO);
        for _ in 0..frames {
            kit.time += kit.dt;
            glass.step(&kit);
            let t = Instant::now();
            let _ = glass.draw_plane(&kit, None, &mut plane, &mut table);
            idle_inc += t.elapsed();

            let t = Instant::now();
            glass.draw_reference(&mut raster, &kit);
            let _ = raster.recycle_visible_to_plane_with_print(&mut ref_plane, &mut ref_table);
            idle_ref += t.elapsed();
        }

        let ms = |d: Duration| d.as_secs_f64() * 1000. / frames as f64;
        println!(
            "GLASS {cols}x{rows} ACTIVE: ref {:6.3} ms -> inc_plane {:6.3} ms ({:.1}x)",
            ms(active_ref),
            ms(active_inc),
            ms(active_ref) / ms(active_inc).max(1e-6),
        );
        println!(
            "GLASS {cols}x{rows} IDLE:   ref {:6.3} ms -> inc_plane {:6.3} ms ({:.1}x)",
            ms(idle_ref),
            ms(idle_inc),
            ms(idle_ref) / ms(idle_inc).max(1e-6),
        );
    }
}
