//! Digital archaeology: a desert floor over the buried relics of old
//! computing. The cursor is a brush that sweeps the sand aside into little
//! ridges; a relic laid mostly bare is framed and named, as Neon City frames
//! its towers. The time lies in an engraving on a stone tablet in the middle:
//! glowing amber grains that glow through the sand however deep the drift.
//! Brushed across, they scatter over the floor and pour back into the groove. Bass winds
//! bring the sand back; every beat pings a sonar ring out of the tablet that
//! shows, as it passes, what still lies buried.
use super::super::{mix, noise, scale, Color, Rng};
use super::text::round_i32;
use super::{hash, stamp, Field, Kit, Play, SandText};
use crate::frame_handoff::{
    plane_print_from_row_digests, row_digest_cell, row_digest_finish, CellPlane, GlyphTable,
    ROW_DIGEST_SEED,
};
use crate::interactive_tunnel::Raster;
use std::cell::RefCell;
use std::f32::consts::TAU;
use std::sync::Arc;

/// A relic as pixel art: one letter per pixel, '.' clear, and its inks.
struct Art {
    name: &'static str,
    px: &'static [&'static str],
    ink: &'static [(char, Color)],
}
const ARTS: [Art; 8] = [
    Art {
        name: "FLOPPY DISK",
        px: &[
            "BBBBBBBBBBBBBBB.",
            "BBBSSSSSSSSSBBBB",
            "BBBSSSKKSSSSBBBB",
            "BBBSSSKKSSSSBBBB",
            "BBBSSSSSSSSSBBBB",
            "BBBBBBBBBBBBBBBB",
            "BBWWWWWWWWWWWWBB",
            "BBWRRRRRRRRRRWBB",
            "BBWWWWWWWWWWWWBB",
            "BBWKKKKKKKKKWWBB",
            "BBWWWWWWWWWWWWBB",
            "BBWWWWWWWWWWWWBB",
        ],
        ink: &[('B', (45, 80, 175)), ('S', (175, 180, 190)), ('K', (30, 30, 42)), ('W', (230, 225, 210)), ('R', (225, 65, 65))],
    },
    Art {
        name: "CPU",
        px: &[
            ".G.G.G.G.G.G.G.",
            "GPPPPPPPPPPPPPG",
            ".PPPPPPPPPPPPP.",
            "GPPDDDDDDDDDPPG",
            ".PPDDDHHDDDDPP.",
            "GPPDDDDDDDDDPPG",
            ".PPDDDDDDDDDPP.",
            "GPPDDDDDDDDDPPG",
            ".PPPPPPPPPPPPP.",
            "GPLPPPPPPPPPPPG",
            ".G.G.G.G.G.G.G.",
        ],
        ink: &[('G', (230, 185, 70)), ('P', (62, 64, 74)), ('D', (150, 156, 172)), ('H', (215, 220, 235)), ('L', (230, 185, 70))],
    },
    Art {
        name: "CARTRIDGE",
        px: &[
            "..CCCCCCCCCCCC..",
            ".CCCCCCCCCCCCCC.",
            ".CCLLLLLLLLLLCC.",
            ".CCLYYYYYYYYLCC.",
            ".CCLLLLLLLLLLCC.",
            ".CCLYYYYYLLLLCC.",
            ".CCLLLLLLLLLLCC.",
            ".CCCCCCCCCCCCCC.",
            ".CCKCKCKCKCKCCC.",
            ".CCCCCCCCCCCCCC.",
            "..CC........CC..",
        ],
        ink: &[('C', (125, 125, 138)), ('L', (230, 70, 95)), ('Y', (250, 220, 95)), ('K', (40, 40, 48))],
    },
    Art {
        name: "ROBOT SKULL",
        px: &[
            "....MMMMMMMM....",
            "..MMMMMMMMMMMM..",
            ".MMMMMMMMMMMMMM.",
            ".MMDDDMMMMDDDMM.",
            ".MMDRDMMMMDRDMM.",
            ".MMDDDMMMMDDDMM.",
            ".MMMMMMDDMMMMMM.",
            "..MMMMMMMMMMMM..",
            "...MTDTDTDTDM...",
            "...MTDTDTDTDM...",
            "....MMMMMMMM....",
        ],
        ink: &[('M', (178, 184, 200)), ('D', (36, 36, 48)), ('R', (255, 55, 65)), ('T', (215, 215, 225))],
    },
    Art {
        name: "CRT MONITOR",
        px: &[
            "EEEEEEEEEEEEEEE",
            "EKKKKKKKKKKKKKE",
            "EKSSSSSSSSSSSKE",
            "EKSGGGSSSSSSSKE",
            "EKSSSSSSSSSSSKE",
            "EKSGGGGGSSSSSKE",
            "EKSSSSSSSSSSSKE",
            "EKKKKKKKKKKKKKE",
            "EEEEEEEEEEEEEEE",
            "....EEEEEEE....",
            "..EEEEEEEEEEE..",
        ],
        ink: &[('E', (195, 185, 155)), ('K', (40, 40, 40)), ('S', (25, 95, 60)), ('G', (90, 255, 150))],
    },
    Art {
        name: "KEYBOARD",
        px: &[
            "CCCCCCCCCCCCCCCC",
            "CKCKCKCKCKCKCKAC",
            "CCCCCCCCCCCCCCCC",
            "CKCKCKCKCKCKCKKC",
            "CCCCCCCCCCCCCCCC",
            "CAKCKCKCKCKCKCKC",
            "CCCCCCCCCCCCCCCC",
            "CKCKAAAAAAAKCKCC",
            "CCCCCCCCCCCCCCCC",
        ],
        ink: &[('C', (60, 60, 72)), ('K', (205, 205, 215)), ('A', (255, 145, 60))],
    },
    Art {
        name: "CASSETTE",
        px: &[
            "CCCCCCCCCCCCCCCC",
            "CLLLLLLLLLLLLLLC",
            "CLLWWWWWWWWWWLLC",
            "CLLWKKWWWWKKWLLC",
            "CLLWKKWWWWKKWLLC",
            "CLLWWWWWWWWWWLLC",
            "CLLLLLLLLLLLLLLC",
            "CCCCCCCCCCCCCCCC",
            "CCCKCCCCCCCCKCCC",
            "..CCCCCCCCCCCC..",
        ],
        ink: &[('C', (52, 52, 64)), ('L', (240, 200, 80)), ('W', (150, 160, 172)), ('K', (30, 30, 36))],
    },
    Art {
        name: "JOYSTICK",
        px: &[
            "......RRR......",
            ".....RRRRR.....",
            ".....RRRRR.....",
            "......RRR......",
            ".......S.......",
            ".......S.......",
            ".......S.......",
            "..KKKKKKKKKKK..",
            ".KKYKKKKKKKKKK.",
            ".KKKKKKKKKKKKK.",
            "..KKKKKKKKKKK..",
        ],
        ink: &[('K', (44, 44, 54)), ('S', (165, 165, 178)), ('R', (232, 45, 55)), ('Y', (250, 205, 45))],
    },
];

const SAND: Color = (198, 158, 98);
const SAND_DIM_40: Color = (79, 63, 39);
const SAND_DIM_55: Color = (108, 86, 53);
const RIDGE: Color = (245, 208, 145);
const BEDROCK: Color = (88, 64, 46);
const BEDROCK_PEBBLE: Color = (114, 83, 59);
const GLOW: Color = (255, 190, 85);
const GLOW_HOT: Color = (255, 238, 175);
const SONAR: Color = (70, 225, 255);
const ACCENT: Color = (120, 235, 255);

/// The kit's swirl, kept only while the cursor really goes round: a
/// back and forth brush stroke turns about its own middle too, but its
/// distance from that middle swings from nothing to the stroke's length.
#[derive(Default)]
pub(super) struct Circling {
    recent: std::collections::VecDeque<(f32, (f32, f32))>,
}
impl Circling {
    pub(super) fn read(&mut self, kit: &Kit) -> Option<((f32, f32), f32)> {
        match kit.cursor {
            Some(c) => self.recent.push_back((kit.time, c)),
            None => self.recent.clear(),
        }
        while self.recent.front().is_some_and(|&(t, _)| kit.time - t > 0.8) {
            self.recent.pop_front();
        }
        let (centre, rate) = kit.swirl?;
        let (mut lo, mut hi, mut sum) = (f32::MAX, 0f32, 0.);
        for &(_, p) in &self.recent {
            let d = kit.dist(p, centre);
            lo = lo.min(d);
            hi = hi.max(d);
            sum += d;
        }
        let mean = sum / self.recent.len().max(1) as f32;
        (lo > mean * 0.5 && hi < mean * 1.6).then_some((centre, rate))
    }
}

const NOBODY: u8 = 255;
const TABLET: u8 = 254;
const BED_CHARS: [char; 6] = ['\0', '█', '╱', '░', '▀', '▄'];

#[inline]
const fn encode_bed_glyph(ch: char) -> u8 {
    match ch {
        '█' => 1,
        '╱' => 2,
        '░' => 3,
        '▀' => 4,
        '▄' => 5,
        _ => 0,
    }
}

/// Static per-cell excavation attributes packed into one 16-byte record
/// (`grain`, `radial`, `bed`, and `etched`).
#[derive(Clone, Copy)]
struct SiteCell {
    grain: f32,
    radial: f32,
    bed_color: Color,
    bed_owner: u8,
    bed_glyph: u8,
    etched: bool,
}

impl SiteCell {
    #[inline]
    fn clear_bed(&mut self) {
        self.bed_color = (0, 0, 0);
        self.bed_owner = NOBODY;
        self.bed_glyph = 0;
    }
    #[inline]
    fn set_bed(&mut self, ch: char, color: Color, owner: u8) {
        self.bed_color = color;
        self.bed_owner = owner;
        self.bed_glyph = encode_bed_glyph(ch);
    }
}

/// Reusable sparse-overlay depth stamp and per-row digest state for `draw_plane`.
#[derive(Default)]
struct OverlayScratch {
    depth: Vec<f32>,
    touched: Vec<usize>,
    row_counts: Vec<u32>,
    dirty_rows: Vec<bool>,
}

struct GlyphIds {
    dark: u16,
    med: u16,
    light: u16,
    bullet: u16,
    dot_sm: u16,
    dot_mid: u16,
    full: u16,
    top_half: u16,
    bot_half: u16,
    dash: u16,
    tl: u16,
    tr: u16,
    bl: u16,
    br: u16,
    circle: u16,
    lparen: u16,
    rparen: u16,
    bed: [u16; 6],
    max_id: u16,
}

impl GlyphIds {
    fn intern(table: &mut GlyphTable) -> Self {
        for _ in 0..2 {
            let e0 = table.epoch();
            let dark = table.intern('▓', 1);
            let med = table.intern('▒', 1);
            let light = table.intern('░', 1);
            let bullet = table.intern('•', 1);
            let dot_sm = table.intern('∙', 1);
            let dot_mid = table.intern('·', 1);
            let full = table.intern('█', 1);
            let slash = table.intern('╱', 1);
            let top_half = table.intern('▀', 1);
            let bot_half = table.intern('▄', 1);
            let dash = table.intern('-', 1);
            let tl = table.intern('┌', 1);
            let tr = table.intern('┐', 1);
            let bl = table.intern('└', 1);
            let br = table.intern('┘', 1);
            let circle = table.intern('●', 1);
            let lparen = table.intern('(', 1);
            let rparen = table.intern(')', 1);
            if table.epoch() == e0 {
                let all = [
                    dark, med, light, bullet, dot_sm, dot_mid, full, slash, top_half, bot_half,
                    dash, tl, tr, bl, br, circle, lparen, rparen,
                ];
                let max_id = all.into_iter().max().unwrap_or(0);
                return Self {
                    dark,
                    med,
                    light,
                    bullet,
                    dot_sm,
                    dot_mid,
                    full,
                    top_half,
                    bot_half,
                    dash,
                    tl,
                    tr,
                    bl,
                    br,
                    circle,
                    lparen,
                    rparen,
                    bed: [0, full, slash, light, top_half, bot_half],
                    max_id,
                };
            }
        }
        unreachable!("GlyphTable epoch stabilized on retry")
    }
}

struct Relic {
    art: usize,
    /// Top left cell and size, in cells.
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    /// Share of its cells laid bare, surveyed a few times a second.
    bare: f32,
    found: bool,
    /// The focus fades in and out with what is visible.
    lit: f32,
}
/// A grain in the air: wind, or a puff from the brush.
struct Mote {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    life: f32,
    span: f32,
}

pub(super) struct Excavation {
    rng: Rng,
    cols: usize,
    rows: usize,
    /// Sand depth: 1 is a full cover, more is a ridge.
    cover: Field,
    /// Packed static per-cell attributes (`grain`, `radial`, `bed`, `etched`).
    site: Vec<SiteCell>,
    ripple: Vec<f32>,
    etched_cells: Vec<usize>,
    overlay: RefCell<OverlayScratch>,
    digits: SandText,
    placed: bool,
    tablet: (i32, i32, i32, i32),
    relics: Vec<Relic>,
    motes: Vec<Mote>,
    /// Birth times of the sonar rings.
    pings: Vec<f32>,
    moves: Vec<(usize, usize, f32)>,
    scratch: Vec<f32>,
    circling: Circling,
    gust: f32,
    boost: f32,
    /// Seconds left of a drop's full sonar sweep.
    reveal: f32,
    /// Seconds left of the storm that buries a new dig site.
    storm: f32,
    cleared: f32,
    survey: f32,
    drift: f32,
    spawn: f32,
    phase: usize,
    time: f32,
}

impl Excavation {
    pub(super) fn new() -> Self {
        Self {
            rng: Rng(rand::random()),
            cols: 0,
            rows: 0,
            cover: Field::default(),
            site: vec![],
            ripple: vec![],
            etched_cells: vec![],
            overlay: RefCell::new(OverlayScratch::default()),
            digits: SandText::new(true, true),
            placed: false,
            tablet: (0, 0, 0, 0),
            relics: vec![],
            motes: vec![],
            pings: vec![],
            moves: vec![],
            scratch: vec![],
            circling: Circling::default(),
            gust: 0.,
            boost: 0.,
            reveal: 0.,
            storm: 0.,
            cleared: 0.,
            survey: 0.,
            drift: 0.,
            spawn: 0.,
            phase: 0,
            time: 0.,
        }
    }
    /// Pixel art is drawn in half blocks: a pixel is `k` columns by `k` half rows.
    fn pixel(&self) -> i32 {
        ((self.rows as f32 / 40.).round() as i32).max(1)
    }
    fn art_size(&self, art: &Art) -> (i32, i32) {
        let k = self.pixel();
        let w = art.px.iter().map(|r| r.len()).max().unwrap_or(0) as i32;
        let h = art.px.len() as i32;
        (w * k, (h * k + 1) / 2)
    }
    /// Clear the bed, lay the tablet and bury a new set at random places.
    fn bury(&mut self, kit: &Kit) {
        let (cols, rows) = (self.cols as i32, self.rows as i32);
        for sc in &mut self.site {
            sc.clear_bed();
        }
        let (tx, ty, tw, th) = self.tablet;
        for y in ty.max(0)..(ty + th).min(rows) {
            for x in tx.max(0)..(tx + tw).min(cols) {
                let edge = x == tx || x == tx + tw - 1 || y == ty || y == ty + th - 1;
                let g = hash((x * 7919 + y * 104729) as u32);
                let (ch, color) = if edge {
                    ('█', scale((132, 126, 116), 0.8 + g * 0.3))
                } else if g < 0.06 {
                    ('╱', (64, 60, 56))
                } else {
                    ('░', scale((96, 92, 86), 0.75 + g * 0.4))
                };
                self.site[(y * cols + x) as usize].set_bed(ch, color, TABLET);
            }
        }
        self.relics.clear();
        let mut order: Vec<usize> = (0..ARTS.len()).collect();
        for i in (1..order.len()).rev() {
            let j = (self.rng.next() * (i + 1) as f32) as usize;
            order.swap(i, j.min(i));
        }
        let want = 6;
        let (gx, gy) = ((3. * kit.aspect) as i32, 3);
        for &art in &order {
            if self.relics.len() >= want {
                break;
            }
            let (w, h) = self.art_size(&ARTS[art]);
            if w + 4 >= cols || h + 4 >= rows {
                continue;
            }
            for _ in 0..80 {
                let x = 2 + (self.rng.next() * (cols - w - 4) as f32) as i32;
                let y = 2 + (self.rng.next() * (rows - h - 4) as f32) as i32;
                let clear = |ax: i32, ay: i32, aw: i32, ah: i32| x + w + gx <= ax || ax + aw + gx <= x || y + h + gy <= ay || ay + ah + gy <= y;
                if !clear(tx, ty, tw, th) || !self.relics.iter().all(|r| clear(r.x, r.y, r.w, r.h)) {
                    continue;
                }
                self.relics.push(Relic { art, x, y, w, h, bare: 0., found: false, lit: 0. });
                break;
            }
        }
        let k = self.pixel();
        for (id, relic) in self.relics.iter().enumerate() {
            let art = &ARTS[relic.art];
            let ink = |c: u8| art.ink.iter().find(|i| i.0 as u8 == c).map(|i| i.1);
            let px = |row: i32, col: i32| -> Option<Color> {
                let line = art.px.get(row as usize)?.as_bytes();
                ink(*line.get(col as usize)?)
            };
            for cy in 0..relic.h {
                for cx in 0..relic.w {
                    let (x, y) = (relic.x + cx, relic.y + cy);
                    if x < 0 || y < 0 || x >= cols || y >= rows {
                        continue;
                    }
                    let col = cx / k;
                    let (top, bottom) = (px(cy * 2 / k, col), px((cy * 2 + 1) / k, col));
                    let (ch, color) = match (top, bottom) {
                        (Some(t), Some(_)) => ('█', t),
                        (Some(t), None) => ('▀', t),
                        (None, Some(b)) => ('▄', b),
                        _ => continue,
                    };
                    self.site[(y * cols + x) as usize].set_bed(ch, color, id as u8);
                }
            }
        }
        for (v, sc) in self.cover.v.iter_mut().zip(self.site.iter()) {
            let tablet = sc.bed_owner == TABLET;
            *v = if tablet { 0.3 } else { 0.92 + sc.grain * 0.16 };
        }
        self.cleared = 0.;
    }
    /// Cut the groove where the digit grains belong.
    fn etch(&mut self) {
        for &i in &self.etched_cells {
            self.site[i].etched = false;
        }
        self.etched_cells.clear();
        for g in &self.digits.grains {
            let (x, y) = (round_i32(g.home.0), round_i32(g.home.1));
            if x >= 0 && y >= 0 && (x as usize) < self.cols && (y as usize) < self.rows {
                let i = y as usize * self.cols + x as usize;
                if !self.site[i].etched {
                    self.site[i].etched = true;
                    self.etched_cells.push(i);
                }
            }
        }
    }
    /// Sand pushed off `from` lands `push` rows further along `n`, past the rim.
    fn landing(&self, kit: &Kit, x: usize, y: usize, n: (f32, f32), push: f32) -> usize {
        let tx = round_i32(x as f32 + n.0 * kit.aspect * push);
        let ty = round_i32(y as f32 + n.1 * push);
        if tx < 0 || ty < 0 || tx as usize >= self.cols || ty as usize >= self.rows {
            usize::MAX
        } else {
            ty as usize * self.cols + tx as usize
        }
    }
    fn apply_moves(&mut self) {
        for &(from, to, take) in &self.moves {
            self.cover.v[from] -= take;
            if to != usize::MAX {
                self.cover.v[to] = (self.cover.v[to] + take).min(2.4);
            }
        }
    }
    /// The brush: sand along the cursor's path is swept to both sides.
    fn brush(&mut self, kit: &Kit) {
        let Some(c) = kit.cursor else { return };
        let reach = kit.reach.max(0.8);
        let radius = (2. + kit.charge * 2.5) * reach;
        // A cell stays under the brush for about its width of travel: taking
        // in step with the distance moved clears the same per pass at any
        // speed. Resting digs on, harder when charged.
        let moved = kit.last.map_or(0., |l| kit.dist(l, c));
        let pass = (moved / radius).min(1.) * 0.6;
        let rate = (1.1 + kit.charge * 3.5) * kit.dt;
        let mut moves = std::mem::take(&mut self.moves);
        moves.clear();
        kit.sweep(radius, |x, y, w, n| {
            let i = y * self.cols + x;
            let d = self.cover.v[i];
            if d <= 0.01 {
                return;
            }
            let take = (w.sqrt() * pass + w * rate).min(d);
            let push = radius * w + 0.4 + self.site[i].grain * 0.7;
            moves.push((i, self.landing(kit, x, y, n, push), take));
        });
        self.moves = moves;
        self.apply_moves();
        let (lo, hi) = match kit.last {
            Some(l) => ((l.0.min(c.0), l.1.min(c.1)), (l.0.max(c.0), l.1.max(c.1))),
            None => (c, c),
        };
        let pad = radius * 2.2;
        self.soften((lo.0 - pad * kit.aspect, lo.1 - pad), (hi.0 + pad * kit.aspect, hi.1 + pad), 0.22);
    }
    /// Scoop a crater: sand inside `radius` rows of `c` lands round its rim.
    fn scoop(&mut self, kit: &Kit, c: (f32, f32), radius: f32, strength: f32) {
        let mut moves = std::mem::take(&mut self.moves);
        moves.clear();
        let rx = radius * kit.aspect;
        let (x0, x1) = ((c.0 - rx).max(0.) as usize, ((c.0 + rx).max(0.) as usize).min(self.cols.saturating_sub(1)));
        let (y0, y1) = ((c.1 - radius).max(0.) as usize, ((c.1 + radius).max(0.) as usize).min(self.rows.saturating_sub(1)));
        for y in y0..=y1 {
            for x in x0..=x1 {
                let (dx, dy) = ((x as f32 - c.0) / kit.aspect, y as f32 - c.1);
                let d = (dx * dx + dy * dy).sqrt();
                if d >= radius {
                    continue;
                }
                let i = y * self.cols + x;
                let take = (self.cover.v[i] * strength * (0.4 + 0.6 * (1. - d / radius))).max(0.);
                if take <= 0.001 {
                    continue;
                }
                let n = if d > 0.01 { (dx / d, dy / d) } else { (0., -1.) };
                let push = radius - d + 0.3 + self.site[i].grain * 0.8;
                moves.push((i, self.landing(kit, x, y, n, push), take));
            }
        }
        self.moves = moves;
        self.apply_moves();
        let pad = radius + 2.;
        self.soften((c.0 - pad * kit.aspect, c.1 - pad), (c.0 + pad * kit.aspect, c.1 + pad), 0.2);
    }
    /// Fresh ridges slump into soft banks: peaks ease towards their
    /// neighbours, troughs are left alone so the brushed track stays open.
    fn soften(&mut self, lo: (f32, f32), hi: (f32, f32), k: f32) {
        let (w, h) = (self.cols, self.rows);
        if w < 3 || h < 3 {
            return;
        }
        let x0 = (lo.0.max(1.) as usize).min(w - 2);
        let x1 = (hi.0.max(1.) as usize).min(w - 2);
        let y0 = (lo.1.max(1.) as usize).min(h - 2);
        let y1 = (hi.1.max(1.) as usize).min(h - 2);
        if x0 > x1 || y0 > y1 {
            return;
        }
        let bw = x1 - x0 + 3;
        self.scratch.clear();
        for y in y0 - 1..=y1 + 1 {
            self.scratch.extend_from_slice(&self.cover.v[y * w + x0 - 1..y * w + x1 + 2]);
        }
        let s = &self.scratch;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let (bx, by) = (x - x0 + 1, y - y0 + 1);
                let at = |dx: isize, dy: isize| s[(by as isize + dy) as usize * bw + (bx as isize + dx) as usize];
                let mean = (at(-1, 0) + at(1, 0) + at(0, -1) + at(0, 1)) * 0.25;
                let v = at(0, 0);
                if mean < v {
                    self.cover.v[y * w + x] = v + (mean - v) * k;
                }
            }
        }
    }
}

impl Play for Excavation {
    fn resize(&mut self, kit: &Kit) {
        let (cols, rows) = (kit.cols, kit.rows);
        self.cols = cols;
        self.rows = rows;
        let n = cols * rows;
        self.cover = Field::new(cols, rows, 1.);
        let tw = ((cols as f32 * 0.58) as i32).max(1);
        let th = ((rows as f32 * 0.32) as i32).max(1);
        self.tablet = ((cols as i32 - tw) / 2, (rows as i32 - th) / 2, tw, th);
        let (cx, cy) = (cols as f32 * 0.5, rows as f32 * 0.5);
        self.site.clear();
        self.site.reserve(n);
        self.ripple.clear();
        self.ripple.reserve(n);
        for y in 0..rows {
            for x in 0..cols {
                let i = y * cols + x;
                let u = x as f32 / kit.aspect;
                let (dx, dy) = (u - cx / kit.aspect, y as f32 - cy);
                self.site.push(SiteCell {
                    grain: hash(i as u32 ^ 0x9e37_79b9),
                    radial: (dx * dx + dy * dy).sqrt(),
                    bed_color: (0, 0, 0),
                    bed_owner: NOBODY,
                    bed_glyph: 0,
                    etched: false,
                });
                // Wind ripples: long wavering crests a few rows apart, wide
                // enough apart that the grid cannot alias them into a check.
                let bend = noise(u * 0.05, y as f32 * 0.08) * 6.;
                let w = ((u * 0.3 + y as f32 * 0.95) * TAU / 4.2 + bend).sin();
                self.ripple.push(w * 0.5 + 0.5);
            }
        }
        self.etched_cells.clear();
        {
            let mut ov = self.overlay.borrow_mut();
            ov.depth.clear();
            ov.depth.resize(n, f32::NEG_INFINITY);
            ov.touched.clear();
            ov.row_counts.resize(rows, 0);
            ov.dirty_rows.resize(rows, false);
        }
        let (tx, ty, tw, th) = self.tablet;
        let (mx, my) = ((tw as f32 * 0.06) as i32 + 1, (th as f32 * 0.14) as i32 + 1);
        self.placed = cols >= 8 && rows >= 4;
        self.digits = SandText::new(true, true);
        if self.placed {
            self.digits.place(kit, (tx + mx, ty + my, (tw - 2 * mx).max(1) as usize, (th - 2 * my).max(1) as usize));
        }
        self.etch();
        self.motes.clear();
        self.bury(kit);
    }

    fn step(&mut self, kit: &Kit) {
        if self.cover.v.len() != kit.cols * kit.rows {
            return;
        }
        let (dt, reach) = (kit.dt, kit.reach.max(0.8));
        self.time = kit.time;
        if self.placed {
            self.digits.step(kit);
            if kit.second {
                self.etch();
            }
        }
        let s = kit.sound;
        self.gust += (s.bass - self.gust) * (1. - (-dt * 3.).exp());
        self.boost = (self.boost - dt * 0.6).max(0.);
        self.reveal = (self.reveal - dt).max(0.);
        self.drift += dt * (0.25 + self.gust * 5. + self.boost * 4.);
        if kit.shake {
            self.boost = 1.4;
        }
        // A ring on every beat would keep the whole site lit: one at most
        // every bar or so, so the buried stays a glimpse.
        if kit.beat.is_some() && self.pings.last().map_or(true, |&t| kit.time - t > 1.7) {
            self.pings.push(kit.time);
        }
        if kit.drop {
            self.reveal = 2.8;
            self.pings.push(kit.time);
        }
        let life = 2.4;
        self.pings.retain(|&t| kit.time - t < life);

        self.brush(kit);
        let swirl = self.circling.read(kit);
        if let (Some((c, rate)), Some(at)) = (swirl, kit.cursor) {
            let radius = kit.dist(c, at).clamp(2., self.rows as f32 * 0.4);
            self.scoop(kit, c, radius, (dt * (2. + rate.abs())).min(0.5));
            if self.rng.next() < 0.6 {
                let a = self.rng.next() * TAU;
                let (x, y) = (c.0 + a.cos() * radius * kit.aspect, c.1 + a.sin() * radius);
                let spin = rate.signum() * 20. * reach;
                self.motes.push(Mote { x, y, vx: -a.sin() * spin * kit.aspect, vy: a.cos() * spin, life: 0.8, span: 0.8 });
            }
        }

        // The wind brings the sand back, a quarter of the rows a frame.
        // Split tablet rows by `self.tablet` X-bounds so `step()` never loads `bed_owner`.
        let storm = (self.storm > 0.) as u8 as f32;
        let base = 0.011 + self.gust * 0.09 + self.boost * 0.06 + storm * 0.9;
        let span = dt * 4.;
        let phase = self.phase % 4;
        self.phase += 1;
        let (tx, ty, tw, th) = self.tablet;
        let tx0 = tx.clamp(0, self.cols as i32) as usize;
        let tx1 = (tx + tw).clamp(0, self.cols as i32) as usize;
        let ty0 = ty.clamp(0, self.rows as i32) as usize;
        let ty1 = (ty + th).clamp(0, self.rows as i32) as usize;
        let recover = |cover: &mut [f32], site: &[SiteCell], target: f32| {
            for (v, sc) in cover.iter_mut().zip(site.iter()) {
                let k = (base * (0.3 + 1.4 * sc.grain) * span).min(1.);
                *v += (target - *v) * k;
            }
        };
        for y in (phase..self.rows).step_by(4) {
            let row = y * self.cols;
            let end = row + self.cols;
            if y >= ty0 && y < ty1 && tx0 < tx1 {
                recover(&mut self.cover.v[row..row + tx0], &self.site[row..row + tx0], 1.);
                recover(&mut self.cover.v[row + tx0..row + tx1], &self.site[row + tx0..row + tx1], 0.3);
                recover(&mut self.cover.v[row + tx1..end], &self.site[row + tx1..end], 1.);
            } else {
                recover(&mut self.cover.v[row..end], &self.site[row..end], 1.);
            }
        }

        // Grains in the air.
        let wind = (7. + self.gust * 55. + self.boost * 45. + storm * 90.) * reach;
        let want = (self.cols * self.rows) as f32 / 110. * (0.2 + self.gust * 1.6 + self.boost + storm * 3.);
        self.spawn += want * dt / 2.5;
        while self.spawn >= 1. {
            self.spawn -= 1.;
            if self.motes.len() > 6000 {
                self.spawn = 0.;
                break;
            }
            let span = 1.5 + self.rng.next() * 2.5;
            let (x, y) = (self.rng.next() * self.cols as f32, self.rng.next() * self.rows as f32);
            self.motes.push(Mote { x, y, vx: wind, vy: 0., life: span, span });
        }
        let pull = 1. - (-dt * 1.8).exp();
        let (w, h) = (self.cols as f32, self.rows as f32);
        let time = kit.time;
        for m in &mut self.motes {
            let sway = ((m.y * 0.3 + time * 1.3).sin() + (m.x * 0.05).cos() * 0.5) * 3. * reach;
            m.vx += (wind * (0.7 + (m.span - 1.5) * 0.15) - m.vx) * pull;
            m.vy += (sway - m.vy) * pull;
            m.x += m.vx * dt;
            m.y += m.vy * dt;
            m.life -= dt;
            if m.x >= w {
                m.x -= w;
            }
        }
        self.motes.retain(|m| m.life > 0. && m.x >= 0. && m.y >= 0. && m.y < h);

        // Survey what is bare, and bury a new site once everything is found.
        self.survey -= dt;
        if self.survey <= 0. {
            self.survey = 0.25;
            let cols = self.cols as i32;
            for (id, relic) in self.relics.iter_mut().enumerate() {
                let (mut all, mut bare) = (0, 0);
                for y in relic.y..relic.y + relic.h {
                    for x in relic.x..relic.x + relic.w {
                        let i = (y * cols + x) as usize;
                        if self.site[i].bed_owner as usize == id {
                            all += 1;
                            bare += (self.cover.v[i] < 0.35) as usize;
                        }
                    }
                }
                relic.bare = bare as f32 / all.max(1) as f32;
                relic.found |= relic.bare > 0.55;
            }
            if !self.relics.is_empty() && self.relics.iter().all(|r| r.found) && self.storm <= 0. {
                self.cleared += 0.25;
                if self.cleared > 14. {
                    self.storm = 4.;
                }
            }
        }
        for relic in &mut self.relics {
            let goal = (relic.bare > 0.4) as u8 as f32;
            relic.lit += (goal - relic.lit) * (1. - (-dt * 4.).exp());
        }
        if self.storm > 0. {
            self.storm -= dt;
            if self.storm <= 0. {
                self.storm = 0.;
                self.bury(kit);
            }
        }
    }

    fn draw(&self, r: &mut Raster, kit: &Kit) {
        let (cols, rows) = (self.cols, self.rows);
        if cols == 0 || self.cover.v.len() != cols * rows || kit.cols != cols || kit.rows != rows {
            return;
        }
        let s = kit.sound;
        let reach = kit.reach.max(0.8);
        let speed = rows as f32 * 0.55;
        let width = 1.4 * reach;
        let trail = rows as f32 * 0.12;
        let inv_width = 1. / width;
        let inv_trail = 1. / trail;
        let mut rings = [(0f32, 0f32); 16];
        let mut n_rings = 0usize;
        for &t in self.pings.iter().take(rings.len()) {
            let age = kit.time - t;
            rings[n_rings] = (age * speed, (1. - age / 2.4).max(0.));
            n_rings += 1;
        }
        let rings = &rings[..n_rings];
        let (cy, max_dx) = (rows as f32 * 0.5, cols as f32 * 0.5 / kit.aspect);
        let everything = (self.reveal / 1.2).min(1.);
        let glow_beat = 0.88 + (kit.time * 1.7).sin() * 0.12 + s.treble * 0.25;
        let shift = self.drift as usize;
        let v = &self.cover.v;
        let mask = r.shared_mask();
        let full = [(0, cols)];
        for y in 0..rows {
            let spans = mask.as_deref().map_or(full.as_slice(), |m| m.row_spans(y));
            if spans.is_empty() {
                continue;
            }
            let mut row_rings = [(0f32, 0f32); 16];
            let mut n_row_rings = 0usize;
            if !rings.is_empty() {
                let dy = (y as f32 - cy).abs();
                let r_min = (dy - 0.01).max(0.);
                let r_max = (max_dx * max_dx + dy * dy).sqrt() + 0.01;
                for &(rr, st) in rings {
                    if rr + width > r_min && rr - trail < r_max {
                        row_rings[n_row_rings] = (rr, st);
                        n_row_rings += 1;
                    }
                }
            }
            let row_rings = &row_rings[..n_row_rings];
            let row = y * cols;
            for &(x0, x1) in spans {
                // The ripples drift with the wind: a running index, no division per cell.
                let mut rx = (shift + x0) % cols;
                for x in x0..x1 {
                    let i = row + x;
                    let rip = self.ripple[row + rx];
                    rx += 1;
                    if rx == cols {
                        rx = 0;
                    }
                    let sc = self.site[i];
                    let d = v[i];
                    let mut sonar = 0.;
                    if !row_rings.is_empty() {
                        let dist = sc.radial;
                        for &(rr, st) in row_rings {
                            let e = rr - dist;
                            if e > -width && e < trail {
                                sonar += st * if e < 0. { 1. + e * inv_width } else { 1. - e * inv_trail };
                            }
                        }
                    }
                    let sonar = sonar.min(1.);
                    let g = sc.grain;
                    if sc.etched {
                        // The groove a grain left: a dark cut in the stone, or
                        // a dip in the sand over it. The grains at home cover it.
                        let t = (1. - d).clamp(0., 1.);
                        let ch = if d < 0.5 { '▓' } else { '▒' };
                        r.put_in_bounds(i, 4., ch, mix(SAND_DIM_40, (40, 34, 28), t));
                        continue;
                    }
                    if sc.bed_glyph != 0 {
                        // The tablet's stone shows through more sand than a relic does.
                        let edge = if sc.bed_owner == TABLET { 0.75 } else { 0.6 };
                        let vis = ((edge - d) / 0.4).clamp(0., 1.);
                        if vis > 0. && g < vis * 1.3 {
                            r.put_in_bounds(
                                i,
                                5.,
                                BED_CHARS[sc.bed_glyph as usize],
                                scale(sc.bed_color, (0.3 + 0.7 * vis) * (1. + sonar * 0.3)),
                            );
                            continue;
                        }
                        let seen = if sc.bed_owner == TABLET { 0. } else { (sonar + everything).min(1.) };
                        if seen > 0.05 {
                            r.put_in_bounds(i, 5., '▒', scale(SONAR, 0.15 + seen * 0.6));
                            continue;
                        }
                    }
                    if d < 0.45 {
                        // Bare ground, or a last few grains on it.
                        if d >= 0.12 && g < d * 1.5 {
                            let ch = if g < d * 0.5 { '∙' } else { '·' };
                            r.put_in_bounds(i, 5., ch, mix(scale(SAND, 0.4 + d), SONAR, sonar * 0.5));
                        } else if g < 0.5 {
                            // Packed earth, with a pebble here and there.
                            r.put_in_bounds(i, 5., '░', mix(scale(BEDROCK, 0.5 + g * 0.6), SONAR, sonar * 0.5));
                        } else if g < 0.56 {
                            r.put_in_bounds(i, 5., '•', mix(BEDROCK_PEBBLE, SONAR, sonar * 0.5));
                        }
                        continue;
                    }
                    let (sx, sy) = if x > 0 && y > 0 && x + 1 < cols && y + 1 < rows {
                        ((v[i + 1] - v[i - 1]) * 0.5, (v[i + cols] - v[i - cols]) * 0.5)
                    } else {
                        (0., 0.)
                    };
                    // Lit from the upper left: banks facing it shine, the far side
                    // falls dark. Shaded blocks read as a surface where dots read
                    // as lines of text.
                    let shade = (0.75 - sx * 2.4 - sy * 3.).clamp(0.25, 1.45);
                    let heap = (d - 1.).max(0.);
                    // Ripple troughs fall into shadow: gaps that draw the crests out.
                    if rip < 0.25 && g > 0.6 && heap < 0.1 && sonar < 0.05 {
                        continue;
                    }
                    let ch = if heap > 0.5 {
                        '▓'
                    } else if heap > 0.15 || rip > 0.9 {
                        '▒'
                    } else if g < 0.03 {
                        '•'
                    } else {
                        '░'
                    };
                    let glint = if g < 0.03 { 0.5 + (kit.time * 2.5 + g * 900.).sin() * 0.5 } else { 0. };
                    // The sand tone and its light in one pass: this runs for most
                    // of the screen, every frame.
                    let t = (heap * 1.4 + rip * 0.2 + glint * 0.5).min(1.);
                    let light = shade * (0.42 + rip * 0.32 + g * 0.16 + glint * 0.4) * (0.55 + 0.45 * d.min(1.));
                    let lit = |a: u8, b: u8| ((a as f32 + (b as f32 - a as f32) * t) * light).min(255.) as i32 as u8;
                    let tone = (lit(SAND.0, RIDGE.0), lit(SAND.1, RIDGE.1), lit(SAND.2, RIDGE.2));
                    let color = if sonar > 0. { mix(tone, SONAR, sonar * 0.55) } else { tone };
                    r.put_in_bounds(i, 5., ch, color);
                }
            }
        }
        for m in &self.motes {
            let fade = (m.life / m.span).min(1.) * ((m.span - m.life) * 4.).min(1.);
            let fast = m.vx.abs() > 45. * reach;
            r.dot(m.x as i32, m.y as i32, 2., if fast { '-' } else { '·' }, scale(RIDGE, 0.35 + fade * 0.6));
        }
        // Relics laid bare: lit, framed by breathing brackets, and named.
        for relic in &self.relics {
            if relic.lit < 0.05 {
                continue;
            }
            let (x0, y0) = (relic.x as f32, relic.y as f32);
            let (x1, y1) = ((relic.x + relic.w - 1) as f32, (relic.y + relic.h - 1) as f32);
            let glow = (0.3 + s.bass * 0.3) * relic.lit;
            r.lift((relic.x.max(0) as usize, (relic.x + relic.w).max(0) as usize), (relic.y.max(0) as usize, (relic.y + relic.h).max(0) as usize), |_, _| glow);
            let accent = scale(ACCENT, 0.4 + relic.lit * 0.6);
            let breathe = 1. + (kit.time * 4.).sin().abs() * 0.6 + s.bass;
            let (bx, by) = (breathe * kit.aspect, breathe * 0.5);
            for (x, y, ch) in [(x0 - bx, y0 - by, '┌'), (x1 + bx, y0 - by, '┐'), (x0 - bx, y1 + by, '└'), (x1 + bx, y1 + by, '┘')] {
                r.dot(round_i32(x), round_i32(y), 0.5, ch, accent);
            }
            let name = ARTS[relic.art].name;
            let room = ((x1 - x0) * 1.6).max(cols as f32 * 0.12);
            let most = (rows / 40).max(1);
            let k = (1..=most).rev().find(|&k| crate::scenes3d::cyber::type_size(name, k).0 as f32 <= room).unwrap_or(1);
            let (_, h) = crate::scenes3d::cyber::type_size(name, k);
            let over = y0 - by - h as f32 - 1.;
            let y = if over >= 0. { over } else { (y1 + by + 1.).min(rows as f32 - h as f32) };
            stamp(r, kit, name, k, ((x0 + x1) * 0.5, round_i32(y), 0.6), scale(accent, 0.9 + s.treble * 0.2));
        }
        // The digit grains: at home they glow through the sand over them;
        // brushed loose they lie on top of it, a scatter of sparks.
        let hot = mix(GLOW, GLOW_HOT, s.bass * 0.3 + everything * 0.4);
        self.digits.for_each_cell(|g, x, y| {
            let d = if x >= 0 && y >= 0 && (x as usize) < cols && (y as usize) < rows { v[y as usize * cols + x as usize] } else { 0. };
            let (ch, color) = if g.away() < 0.6 {
                let t = (1.15 - d).clamp(0.32, 1.);
                let ch = if d < 0.35 { '█' } else if d < 0.8 { '▓' } else { '▒' };
                (ch, scale(mix(SAND_DIM_55, hot, t), glow_beat * (0.92 + g.shade * 0.12)))
            } else {
                // Loose on warm sand they must out-shine it: hot and sparkling.
                let glint = (kit.time * 5. + g.phase).sin().max(0.).powi(4);
                let ch = if glint > 0.5 { '●' } else { '•' };
                (ch, scale(mix(GLOW, GLOW_HOT, 0.4 + glint * 0.6), 1. + glint * 0.25 + s.treble * 0.1))
            };
            r.dot(x, y, 3.5, ch, color);
        });
        if let Some(c) = kit.cursor {
            // The brush head: four bristle tufts round the cursor.
            let rad = (2. + kit.charge * 2.5) * reach;
            let tone = scale(RIDGE, 0.55);
            for (dx, dy, ch) in [(-1., 0., '('), (1., 0., ')')] {
                r.dot(round_i32(c.0 + dx * rad * kit.aspect), round_i32(c.1 + dy), 0.4, ch, tone);
            }
        }
        if !self.relics.is_empty() && rows >= 24 && cols >= 48 {
            let found = self.relics.iter().filter(|r| r.found).count();
            let label = if self.storm > 0. {
                "SANDSTORM".to_string()
            } else if found == self.relics.len() {
                "SITE CLEARED".to_string()
            } else {
                format!("RELICS {found}/{}", self.relics.len())
            };
            let k = (rows / 70).max(1);
            let (w, _) = crate::scenes3d::cyber::type_size(&label, k);
            stamp(r, kit, &label, k, (2. + w as f32 / 2., 1, 0.2), scale(ACCENT, 0.55 + everything * 0.4));
        }
    }

    fn draw_plane(
        &self,
        kit: &Kit,
        mask: Option<&Arc<crate::occlusion::VisibleMask>>,
        plane: &mut CellPlane,
        table: &mut GlyphTable,
    ) -> Option<u64> {
        let (cols, rows) = (self.cols, self.rows);
        let total = cols * rows;
        if cols == 0 || rows == 0 || self.cover.v.len() != total || kit.cols != cols || kit.rows != rows {
            return None;
        }
        let ids = GlyphIds::intern(table);
        let any_hi = ids.max_id >= 256;
        let need_fg = total * 4;
        plane.cols = cols;
        plane.rows = rows;
        plane.has_hi = any_hi;
        if plane.fg.len() != need_fg {
            plane.fg.resize(need_fg, 0);
        }
        if any_hi {
            if plane.hi.len() != total {
                plane.hi.resize(total, 0);
            } else {
                plane.hi.fill(0);
            }
        }
        if plane.row_digests.len() != rows {
            plane.row_digests.resize(rows, 0);
        }

        let mut scratch = self.overlay.borrow_mut();
        if scratch.depth.len() != total {
            scratch.depth.clear();
            scratch.depth.resize(total, f32::NEG_INFINITY);
        }
        if scratch.row_counts.len() != rows {
            scratch.row_counts.resize(rows, 0);
        }
        if scratch.dirty_rows.len() != rows {
            scratch.dirty_rows.resize(rows, false);
        }

        let s = kit.sound;
        let reach = kit.reach.max(0.8);
        let speed = rows as f32 * 0.55;
        let width = 1.4 * reach;
        let trail = rows as f32 * 0.12;
        let inv_width = 1. / width;
        let inv_trail = 1. / trail;
        let mut rings = [(0f32, 0f32); 16];
        let mut n_rings = 0usize;
        for &t in self.pings.iter().take(rings.len()) {
            let age = kit.time - t;
            rings[n_rings] = (age * speed, (1. - age / 2.4).max(0.));
            n_rings += 1;
        }
        let rings = &rings[..n_rings];
        let (cy, max_dx) = (rows as f32 * 0.5, cols as f32 * 0.5 / kit.aspect);
        let everything = (self.reveal / 1.2).min(1.);
        let glow_beat = 0.88 + (kit.time * 1.7).sin() * 0.12 + s.treble * 0.25;
        let shift = self.drift as usize;
        let v = &self.cover.v;
        let mask_ref = mask.map(Arc::as_ref);
        let full = [(0, cols)];

        for y in 0..rows {
            let spans = mask_ref.map_or(full.as_slice(), |m| m.row_spans(y));
            let row = y * cols;
            if spans.is_empty() {
                plane.fg[row * 4..(row + cols) * 4].fill(0);
                plane.row_digests[y] = row_digest_finish(ROW_DIGEST_SEED, 0);
                scratch.row_counts[y] = 0;
                scratch.dirty_rows[y] = false;
                continue;
            }
            let mut row_rings = [(0f32, 0f32); 16];
            let mut n_row_rings = 0usize;
            if !rings.is_empty() {
                let dy = (y as f32 - cy).abs();
                let r_min = (dy - 0.01).max(0.);
                let r_max = (max_dx * max_dx + dy * dy).sqrt() + 0.01;
                for &(rr, st) in rings {
                    if rr + width > r_min && rr - trail < r_max {
                        row_rings[n_row_rings] = (rr, st);
                        n_row_rings += 1;
                    }
                }
            }
            let row_rings = &row_rings[..n_row_rings];
            let has_rings = !row_rings.is_empty();
            let site_row = &self.site[row..row + cols];
            let rip_row = &self.ripple[row..row + cols];
            let v_row = &v[row..row + cols];
            let fg_row = &mut plane.fg[row * 4..(row + cols) * 4];
            let y_inner = y > 0 && y + 1 < rows;
            let mut row_h = ROW_DIGEST_SEED;
            let mut row_count = 0usize;
            let mut prev_x = 0usize;
            for &(x0, x1) in spans {
                if prev_x < x0 {
                    fg_row[prev_x * 4..x0 * 4].fill(0);
                }
                prev_x = x1;
                let mut rx = (shift + x0) % cols;
                for x in x0..x1 {
                    let i = row + x;
                    let off = x * 4;
                    let rip = rip_row[rx];
                    rx += 1;
                    if rx == cols {
                        rx = 0;
                    }
                    let sc = site_row[x];
                    let d = v_row[x];
                    let sonar = if has_rings {
                        let dist = sc.radial;
                        let mut acc = 0.;
                        for &(rr, st) in row_rings {
                            let e = rr - dist;
                            if e > -width && e < trail {
                                acc += st * if e < 0. { 1. + e * inv_width } else { 1. - e * inv_trail };
                            }
                        }
                        acc.min(1.)
                    } else {
                        0.
                    };
                    let g = sc.grain;
                    let cell: Option<(u16, Color)> = if sc.etched {
                        let t = (1. - d).clamp(0., 1.);
                        let id = if d < 0.5 { ids.dark } else { ids.med };
                        Some((id, mix(SAND_DIM_40, (40, 34, 28), t)))
                    } else {
                        let bed_hit = if sc.bed_glyph != 0 {
                            let edge = if sc.bed_owner == TABLET { 0.75 } else { 0.6 };
                            if d < edge {
                                let vis = ((edge - d) / 0.4).min(1.);
                                if g < vis * 1.3 {
                                    Some((
                                        ids.bed[sc.bed_glyph as usize],
                                        scale(sc.bed_color, (0.3 + 0.7 * vis) * (1. + sonar * 0.3)),
                                    ))
                                } else {
                                    let seen = if sc.bed_owner == TABLET { 0. } else { (sonar + everything).min(1.) };
                                    if seen > 0.05 {
                                        Some((ids.med, scale(SONAR, 0.15 + seen * 0.6)))
                                    } else {
                                        None
                                    }
                                }
                            } else if sc.bed_owner != TABLET && (sonar + everything) > 0.05 {
                                let seen = (sonar + everything).min(1.);
                                Some((ids.med, scale(SONAR, 0.15 + seen * 0.6)))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if bed_hit.is_some() {
                            bed_hit
                        } else if d < 0.45 {
                            if d >= 0.12 && g < d * 1.5 {
                                let id = if g < d * 0.5 { ids.dot_sm } else { ids.dot_mid };
                                Some((id, mix(scale(SAND, 0.4 + d), SONAR, sonar * 0.5)))
                            } else if g < 0.5 {
                                Some((ids.light, mix(scale(BEDROCK, 0.5 + g * 0.6), SONAR, sonar * 0.5)))
                            } else if g < 0.56 {
                                Some((ids.bullet, mix(BEDROCK_PEBBLE, SONAR, sonar * 0.5)))
                            } else {
                                None
                            }
                        } else {
                            let heap = (d - 1.).max(0.);
                            if rip < 0.25 && g > 0.6 && heap < 0.1 && sonar < 0.05 {
                                None
                            } else {
                                let (sx, sy) = if y_inner && x > 0 && x + 1 < cols {
                                    ((v_row[x + 1] - v_row[x - 1]) * 0.5, (v[i + cols] - v[i - cols]) * 0.5)
                                } else {
                                    (0., 0.)
                                };
                                let shade = (0.75 - sx * 2.4 - sy * 3.).clamp(0.25, 1.45);
                                let id = if heap > 0.5 {
                                    ids.dark
                                } else if heap > 0.15 || rip > 0.9 {
                                    ids.med
                                } else if g < 0.03 {
                                    ids.bullet
                                } else {
                                    ids.light
                                };
                                let glint = if g < 0.03 { 0.5 + (kit.time * 2.5 + g * 900.).sin() * 0.5 } else { 0. };
                                let t = (heap * 1.4 + rip * 0.2 + glint * 0.5).min(1.);
                                let light = shade * (0.42 + rip * 0.32 + g * 0.16 + glint * 0.4) * (0.55 + 0.45 * d.min(1.));
                                let lit = |a: u8, b: u8| ((a as f32 + (b as f32 - a as f32) * t) * light).min(255.) as i32 as u8;
                                let tone = (lit(SAND.0, RIDGE.0), lit(SAND.1, RIDGE.1), lit(SAND.2, RIDGE.2));
                                let color = if sonar > 0. { mix(tone, SONAR, sonar * 0.55) } else { tone };
                                Some((id, color))
                            }
                        }
                    };
                    let dst = &mut fg_row[off..off + 4];
                    if let Some((id, color)) = cell {
                        dst.copy_from_slice(&[color.0, color.1, color.2, (id & 0xff) as u8]);
                        if any_hi && id >= 256 {
                            plane.hi[i] = ((id >> 8) as u8) << 1;
                        }
                        row_h = row_digest_cell(row_h, x, color.0, color.1, color.2, id);
                        row_count += 1;
                    } else {
                        dst.fill(0);
                    }
                }
            }
            if prev_x < cols {
                fg_row[prev_x * 4..cols * 4].fill(0);
            }
            plane.row_digests[y] = row_digest_finish(row_h, row_count);
            scratch.row_counts[y] = row_count as u32;
            scratch.dirty_rows[y] = false;
        }

        // Sparse overlay helper matching `Raster::dot` strict `<` depth tie-breaking bit-exact.
        let mut dot = |x: i32, y: i32, z: f32, id: u16, color: Color, plane: &mut CellPlane, scratch: &mut OverlayScratch| {
            if x < 0 || y < 0 || x as usize >= cols || y as usize >= rows {
                return;
            }
            let (xu, yu) = (x as usize, y as usize);
            let i = yu * cols + xu;
            if mask_ref.is_some_and(|m| !m.index_visible(i)) {
                return;
            }
            let prev = scratch.depth[i];
            let cur_z = if prev != f32::NEG_INFINITY {
                prev
            } else {
                let drawn = plane.fg[i * 4 + 3] != 0 || (any_hi && plane.hi[i] != 0);
                if !drawn {
                    f32::INFINITY
                } else if self.site[i].etched {
                    4.
                } else {
                    5.
                }
            };
            if z < cur_z {
                if prev == f32::NEG_INFINITY {
                    scratch.touched.push(i);
                }
                scratch.depth[i] = z;
                let off = i * 4;
                plane.fg[off..off + 4].copy_from_slice(&[color.0, color.1, color.2, (id & 0xff) as u8]);
                if any_hi {
                    plane.hi[i] = if id >= 256 { ((id >> 8) as u8) << 1 } else { 0 };
                }
                scratch.dirty_rows[yu] = true;
            }
        };

        for m in &self.motes {
            let fade = (m.life / m.span).min(1.) * ((m.span - m.life) * 4.).min(1.);
            let fast = m.vx.abs() > 45. * reach;
            dot(
                m.x as i32,
                m.y as i32,
                2.,
                if fast { ids.dash } else { ids.dot_mid },
                scale(RIDGE, 0.35 + fade * 0.6),
                plane,
                &mut scratch,
            );
        }

        let stamp_plane = |s_txt: &str,
                           k: usize,
                           (cx, y_pos, z): (f32, i32, f32),
                           color: Color,
                           plane: &mut CellPlane,
                           scratch: &mut OverlayScratch,
                           dot: &mut dyn FnMut(i32, i32, f32, u16, Color, &mut CellPlane, &mut OverlayScratch)| {
            let (w, _) = crate::scenes3d::cyber::type_size(s_txt, k);
            let x_pos = round_i32(cx - w as f32 / 2.);
            crate::scenes3d::cyber::pixel_text_with((cols, rows), (x_pos, y_pos, z), s_txt, k.max(1), color, |x, y, z, ch, col| {
                let id = match ch {
                    '█' => ids.full,
                    '▀' => ids.top_half,
                    _ => ids.bot_half,
                };
                dot(x, y, z, id, col, plane, scratch);
            });
        };

        for relic in &self.relics {
            if relic.lit < 0.05 {
                continue;
            }
            let (x0, y0) = (relic.x as f32, relic.y as f32);
            let (x1, y1) = ((relic.x + relic.w - 1) as f32, (relic.y + relic.h - 1) as f32);
            let glow = (0.3 + s.bass * 0.3) * relic.lit;
            let a = glow.min(1.);
            if a > 0.01 {
                let lx0 = relic.x.max(0) as usize;
                let lx1 = ((relic.x + relic.w).max(0) as usize).min(cols);
                let ly0 = relic.y.max(0) as usize;
                let ly1 = ((relic.y + relic.h).max(0) as usize).min(rows);
                for yy in ly0..ly1 {
                    let mut touched_row = false;
                    for xx in lx0..lx1 {
                        let i = yy * cols + xx;
                        let off = i * 4;
                        let drawn = plane.fg[off + 3] != 0 || (any_hi && plane.hi[i] != 0);
                        if !drawn {
                            continue;
                        }
                        let (cr, cg, cb) = (plane.fg[off], plane.fg[off + 1], plane.fg[off + 2]);
                        let peak = cr.max(cg).max(cb).max(1) as f32;
                        let gain = (1. + a * 4.).max(a * 170. / peak);
                        let up = |val: u8| {
                            let val = (val as f32 * gain).min(255.);
                            (val + (255. - val) * a * 0.45) as u8
                        };
                        plane.fg[off] = up(cr);
                        plane.fg[off + 1] = up(cg);
                        plane.fg[off + 2] = up(cb);
                        touched_row = true;
                    }
                    if touched_row {
                        scratch.dirty_rows[yy] = true;
                    }
                }
            }
            let accent = scale(ACCENT, 0.4 + relic.lit * 0.6);
            let breathe = 1. + (kit.time * 4.).sin().abs() * 0.6 + s.bass;
            let (bx, by) = (breathe * kit.aspect, breathe * 0.5);
            for (x, y, id) in [
                (x0 - bx, y0 - by, ids.tl),
                (x1 + bx, y0 - by, ids.tr),
                (x0 - bx, y1 + by, ids.bl),
                (x1 + bx, y1 + by, ids.br),
            ] {
                dot(round_i32(x), round_i32(y), 0.5, id, accent, plane, &mut scratch);
            }
            let name = ARTS[relic.art].name;
            let room = ((x1 - x0) * 1.6).max(cols as f32 * 0.12);
            let most = (rows / 40).max(1);
            let k = (1..=most).rev().find(|&k| crate::scenes3d::cyber::type_size(name, k).0 as f32 <= room).unwrap_or(1);
            let (_, h) = crate::scenes3d::cyber::type_size(name, k);
            let over = y0 - by - h as f32 - 1.;
            let y = if over >= 0. { over } else { (y1 + by + 1.).min(rows as f32 - h as f32) };
            stamp_plane(
                name,
                k,
                ((x0 + x1) * 0.5, round_i32(y), 0.6),
                scale(accent, 0.9 + s.treble * 0.2),
                plane,
                &mut scratch,
                &mut dot,
            );
        }

        let hot = mix(GLOW, GLOW_HOT, s.bass * 0.3 + everything * 0.4);
        self.digits.for_each_cell(|g, x, y| {
            let d = if x >= 0 && y >= 0 && (x as usize) < cols && (y as usize) < rows { v[y as usize * cols + x as usize] } else { 0. };
            let (id, color) = if g.away() < 0.6 {
                let t = (1.15 - d).clamp(0.32, 1.);
                let id = if d < 0.35 { ids.full } else if d < 0.8 { ids.dark } else { ids.med };
                (id, scale(mix(SAND_DIM_55, hot, t), glow_beat * (0.92 + g.shade * 0.12)))
            } else {
                let glint = (kit.time * 5. + g.phase).sin().max(0.).powi(4);
                let id = if glint > 0.5 { ids.circle } else { ids.bullet };
                (id, scale(mix(GLOW, GLOW_HOT, 0.4 + glint * 0.6), 1. + glint * 0.25 + s.treble * 0.1))
            };
            dot(x, y, 3.5, id, color, plane, &mut scratch);
        });

        if let Some(c) = kit.cursor {
            let rad = (2. + kit.charge * 2.5) * reach;
            let tone = scale(RIDGE, 0.55);
            for (dx, dy, id) in [(-1., 0., ids.lparen), (1., 0., ids.rparen)] {
                dot(round_i32(c.0 + dx * rad * kit.aspect), round_i32(c.1 + dy), 0.4, id, tone, plane, &mut scratch);
            }
        }

        if !self.relics.is_empty() && rows >= 24 && cols >= 48 {
            let found = self.relics.iter().filter(|r| r.found).count();
            let label = if self.storm > 0. {
                "SANDSTORM".to_string()
            } else if found == self.relics.len() {
                "SITE CLEARED".to_string()
            } else {
                format!("RELICS {found}/{}", self.relics.len())
            };
            let k = (rows / 70).max(1);
            let (w, _) = crate::scenes3d::cyber::type_size(&label, k);
            stamp_plane(
                &label,
                k,
                (2. + w as f32 / 2., 1, 0.2),
                scale(ACCENT, 0.55 + everything * 0.4),
                plane,
                &mut scratch,
                &mut dot,
            );
        }

        {
            let OverlayScratch { depth, touched, .. } = &mut *scratch;
            for i in touched.drain(..) {
                depth[i] = f32::NEG_INFINITY;
            }
        }

        let mut emitted = 0usize;
        for y in 0..rows {
            if scratch.dirty_rows[y] {
                scratch.dirty_rows[y] = false;
                let row_start = y * cols;
                let mut h = ROW_DIGEST_SEED;
                let mut count = 0usize;
                if !any_hi {
                    for x in 0..cols {
                        let off = (row_start + x) * 4;
                        let id = plane.fg[off + 3] as u16;
                        let (cr, cg, cb) = (plane.fg[off], plane.fg[off + 1], plane.fg[off + 2]);
                        if id != 0 || (cr | cg | cb) != 0 {
                            h = row_digest_cell(h, x, cr, cg, cb, id);
                            count += 1;
                        }
                    }
                } else {
                    for x in 0..cols {
                        let cell_i = row_start + x;
                        let off = cell_i * 4;
                        let id = (plane.fg[off + 3] as u16) | (((plane.hi[cell_i] >> 1) as u16) << 8);
                        let (cr, cg, cb) = (plane.fg[off], plane.fg[off + 1], plane.fg[off + 2]);
                        if id != 0 || (cr | cg | cb) != 0 {
                            h = row_digest_cell(h, x, cr, cg, cb, id);
                            count += 1;
                        }
                    }
                }
                plane.row_digests[y] = row_digest_finish(h, count);
                emitted += count;
            } else {
                emitted += scratch.row_counts[y] as usize;
            }
        }
        plane.glyph_epoch = table.epoch();
        plane.glyph_count = table.len();
        Some(plane_print_from_row_digests(&plane.row_digests, emitted, table.epoch()))
    }
}

/// Stills along a scripted cursor path, for looking at strokes the stock
/// harness never makes:
///   TOY=sand-clock-excavation PATH_KIND=sweep SNAPS=3,8 POSTER_DIR=out \
///   cargo test --release --bin ttfx-bg-rs -- toy_stills --ignored --nocapture
#[cfg(test)]
pub(super) mod stills {
    use crate::interactive_matrix::Sound;
    use pangocairo::cairo::{Context, Format, ImageSurface};

    /// The cursor at time `t` for a named path, in 0..1 screen units.
    pub fn path(kind: &str, t: f32) -> Option<(f32, f32)> {
        match kind {
            // Long back and forth strokes across the lower half, then a rest.
            "sweep" => {
                if t > 7. {
                    return Some((0.22, 0.78));
                }
                let lane = (t / 1.6).floor();
                let u = (t / 1.6).fract();
                let x = if lane as i32 % 2 == 0 { 0.05 + u * 0.9 } else { 0.95 - u * 0.9 };
                Some((x, 0.62 + lane * 0.07 + (u * 9.).sin() * 0.02))
            }
            // "row0.5": one brisk wavy pass across that row, then a rest at its end.
            k if k.starts_with("row") => {
                let y: f32 = k[3..].parse().unwrap_or(0.5);
                let u = (t / 1.2).min(1.);
                Some((0.08 + u * 0.89, y + (u * 17.).sin() * 0.03))
            }
            // Brisk circles round the upper left.
            "circle" => Some((0.25 + (t * 5.).cos() * 0.1, 0.3 + (t * 5.).sin() * 0.14)),
            // A side to side shake mid screen at 2 s, otherwise still.
            "shake" => {
                if (2. ..2.6).contains(&t) {
                    Some((0.5 + if ((t * 20.) as i32) % 2 == 0 { 0.15 } else { -0.15 }, 0.5))
                } else {
                    Some((0.5, 0.5))
                }
            }
            "none" => None,
            _ => Some((0.5 + (t * 0.21).sin() * 0.25, 0.55 + (t * 0.17).cos() * 0.15)),
        }
    }

    #[test]
    #[ignore = "manual: writes image files"]
    fn toy_stills() {
        use crate::showcase_scenes::{Kind, Showcase};
        let toy = std::env::var("TOY").unwrap_or_else(|_| "sand-clock-excavation".into());
        let kind = std::env::var("PATH_KIND").unwrap_or_else(|_| "sweep".into());
        let quiet = std::env::var("QUIET").is_ok();
        let snaps: Vec<f32> = std::env::var("SNAPS").unwrap_or_else(|_| "8".into()).split(',').filter_map(|v| v.trim().parse().ok()).collect();
        let dir = std::path::PathBuf::from(std::env::var("POSTER_DIR").unwrap_or_else(|_| "stills".into()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cols, rows): (usize, usize) = std::env::var("GRID").ok().and_then(|g| {
            let (c, r) = g.split_once('x')?;
            Some((c.parse().ok()?, r.parse().ok()?))
        }).unwrap_or((240, 68));
        let (cw, ch) = (8., 17.);
        let mut scene = Showcase::new(Kind::parse(&toy).unwrap());
        let mut cells = vec![];
        scene.draw(cols, rows, ch as f32 / cw as f32, &mut cells);
        let dt = 1. / 30.;
        let mut t = 0f32;
        for &snap in &snaps {
            while t < snap {
                let beat = (t * std::f32::consts::TAU * 2.).sin().max(0.).powi(6);
                let sound = if quiet { Sound::default() } else { Sound { bass: 0.25 + beat * 0.6, treble: 0.3 + 0.3 * (t * 7.).sin().abs() } };
                scene.step(dt, path(&kind, t), sound);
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
            let path = dir.join(format!("{toy}-{kind}-{snap:04.1}s.ppm"));
            std::fs::write(&path, ppm).unwrap();
            println!("STILL {} cells {}", path.display(), cells.len());
        }
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use crate::interactive_matrix::Sound;

    #[test]
    fn excavation_direct_plane_is_bit_exact_with_raster_handoff() {
        assert_eq!(std::mem::size_of::<SiteCell>(), 16);
        assert_eq!(SAND_DIM_40, scale(SAND, 0.4));
        assert_eq!(SAND_DIM_55, scale(SAND, 0.55));
        assert_eq!(BEDROCK_PEBBLE, scale(BEDROCK, 1.3));
        for v in [-200.5f32, -2.5, -1.5, -0.5001, -0.5, -0.49999997, -0., 0., 0.49999997, 0.5, 0.5001, 1.5, 2.5, 935.5] {
            assert_eq!(round_i32(v), v.round() as i32, "round_i32({v})");
        }

        let (cols, rows) = (160, 48);
        let mut kit = Kit {
            cols,
            rows,
            aspect: 2.17,
            dt: 1. / 30.,
            reach: 1.1,
            hms: (12, 34, 56),
            ..Kit::default()
        };
        let mut ex = Excavation::new();
        ex.rng = Rng(0x5eed_c904);
        ex.resize(&kit);

        let mut same_ref_table = GlyphTable::new();
        let mut same_plane_table = GlyphTable::new();
        let _ = GlyphIds::intern(&mut same_ref_table);
        let _ = GlyphIds::intern(&mut same_plane_table);
        let mut fresh_table = GlyphTable::new();

        let mut ref_plane = CellPlane::default();
        let mut same_plane = CellPlane::default();
        let mut fresh_plane = CellPlane::default();
        let mut raster = Raster::new(cols, rows);

        let decode = |plane: &CellPlane, table: &GlyphTable| -> Vec<(u8, u8, u8, char)> {
            let n = plane.cols * plane.rows;
            let entries = table.entries();
            (0..n)
                .map(|i| {
                    let off = i * 4;
                    let lo = plane.fg[off + 3] as u16;
                    let hi = if plane.has_hi { ((plane.hi[i] >> 1) as u16) << 8 } else { 0 };
                    let id = lo | hi;
                    let ch = if id == 0 { '\0' } else { entries[(id - 1) as usize].0 };
                    (plane.fg[off], plane.fg[off + 1], plane.fg[off + 2], ch)
                })
                .collect()
        };

        let half_mask = Arc::new(crate::occlusion::VisibleMask::from_rects(
            cols,
            rows,
            &[[0.1, 0.15, 0.35, 0.6], [0.7, 0.0, 0.25, 0.5]],
            1,
        ));

        for frame in 0..45 {
            kit.time += kit.dt;
            kit.beat = None;
            kit.drop = false;
            kit.shake = false;
            kit.second = false;
            kit.last = kit.cursor;
            match frame {
                0..=7 => {
                    kit.cursor = None;
                    kit.sound = Sound { bass: 0.2, treble: 0.15 };
                }
                8..=19 => {
                    let u = (frame - 8) as f32 / 11.;
                    kit.cursor = Some((20. + u * 120., 22. + (u * 5.).sin() * 10.));
                    kit.velocity = (18., 4.);
                    kit.charge = 0.7;
                    kit.sound = Sound { bass: 0.55, treble: 0.45 };
                    if frame == 10 {
                        kit.beat = Some(1.1);
                    }
                }
                20..=29 => {
                    let a = (frame - 20) as f32 * 0.55;
                    kit.cursor = Some((45. + a.cos() * 14., 24. + a.sin() * 7.));
                    kit.swirl = Some(((45., 24.), 1.8));
                    if frame == 22 {
                        kit.drop = true;
                    }
                    if frame == 25 {
                        kit.hms = (12, 34, 57);
                        kit.second = true;
                    }
                }
                _ => {
                    kit.swirl = None;
                    kit.cursor = Some((80., 24.));
                    kit.sound = Sound { bass: 0.75, treble: 0.6 };
                    if frame == 35 {
                        ex.storm = 1.5;
                    }
                    if !ex.relics.is_empty() && frame >= 32 {
                        ex.relics[0].lit = 0.85;
                        ex.relics[0].found = true;
                    }
                }
            }
            ex.step(&kit);

            let mask = if (26..=33).contains(&frame) { Some(&half_mask) } else { None };
            raster.set_mask(mask.cloned());
            ex.draw(&mut raster, &kit);
            let ref_print = raster.recycle_visible_to_plane_with_print(&mut ref_plane, &mut same_ref_table);

            let same_print = ex.draw_plane(&kit, mask, &mut same_plane, &mut same_plane_table).unwrap();
            assert_eq!(same_plane.fg, ref_plane.fg, "raw fg mismatch frame {frame}");
            assert_eq!(same_plane.has_hi, ref_plane.has_hi, "has_hi mismatch frame {frame}");
            assert_eq!(same_plane.row_digests, ref_plane.row_digests, "row_digests mismatch frame {frame}");
            assert_eq!(same_print, ref_print, "print mismatch frame {frame}");

            let fresh_print = ex.draw_plane(&kit, mask, &mut fresh_plane, &mut fresh_table).unwrap();
            assert_ne!(fresh_print, 0);
            assert_eq!(
                decode(&fresh_plane, &fresh_table),
                decode(&ref_plane, &same_ref_table),
                "decoded mismatch frame {frame}"
            );
        }
    }
}
