//! GPU presentation for the direct renderer.
//!
//! The CPU path rasterizes every changed frame into a full-surface BGRA buffer
//! and hands it to GSK as a new texture. This path keeps glyph masks resident
//! in a GL atlas and uploads only two `cols x rows` RGBA cell textures per
//! frame (a few hundred KB instead of the whole surface). One full-screen
//! fragment shader resolves cell -> glyph mask -> color.
//!
//! Cell texture layout (RGBA8, one texel per grid cell):
//!   fg = (r, g, b, slot & 0xff)
//!   bg = (r, g, b, flags) where flags bit 0 = has background,
//!        bits 1..7 = slot >> 8. Slot 0 means "no glyph".
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};

use anyhow::{anyhow, Result};
use gtk4::cairo::{Context, Format, ImageSurface};
use gtk4::pango;

use crate::DirectCell;
use crate::render_profile::RenderProfile;

const STYLE_BITS: u64 = 1 | 2 | 4 | 64;
const HIDDEN: u64 = 32;
const MAX_ATLAS_PX: i32 = 4096;
const MAX_ATLAS_COLS: i32 = 64;
const TILE_W: usize = 8;
const TILE_H: usize = 4;

#[link(name = "EGL")]
extern "C" {
    fn eglGetProcAddress(name: *const c_char) -> *const c_void;
    fn eglGetCurrentContext() -> *mut c_void;
}

pub(crate) unsafe fn egl_timer_proc(name:*const c_char)->*const c_void{eglGetProcAddress(name)}

pub fn load_gl() {
    gl::load_with(|name| {
        let name = CString::new(name).unwrap();
        unsafe { eglGetProcAddress(name.as_ptr()) }
    });
}

/// CPU-side grid state. Lives on the render thread next to the GL context.
pub struct GpuGrid {
    cols: usize,
    rows: usize,
    width: i32,
    height: i32,
    font_size: f64,
    device_font: f64,
    cell_w: i32,
    cell_h: i32,
    atlas_cols: i32,
    atlas_rows: i32,
    slots: HashMap<(char, u64), u16>,
    pending_masks: Vec<(u16, Vec<u8>)>,
    atlas_reset: bool,
    fg: Vec<u8>,
    bg: Vec<u8>,
    prev_fg: Vec<u8>,
    prev_bg: Vec<u8>,
    /// Each cell a plane pair may hold nonzero bytes in, with its damage
    /// tile: everything else is zero. A frame writes a fraction of the grid,
    /// so the diff visits only these instead of the whole grid.
    written: Vec<(u32, u32)>,
    prev_written: Vec<(u32, u32)>,
    /// Dense frames are cheaper to compare as streaming rows than to list
    /// and revisit their cells twice. Their damage and uploads stay exact.
    dense: bool,
    prev_dense: bool,
    #[cfg(test)]
    listed_only: bool,
    /// The last damage made `prev` equal to the current planes, but the
    /// swap that makes it so waits for the next fill instead of a copy.
    prev_pending: bool,
    force_full: bool,
    /// Rows of the fg and bg planes changed since the cell textures were last
    /// uploaded, as `[first, end)` spans; `None` uploads both planes whole.
    upload_rows: Option<[(usize, usize); 2]>,
    /// A fill that `damage_tiles` has not compared yet: its changed rows are
    /// unknown, so the next upload sends everything.
    unsynced: bool,
    slot_cache: Option<crate::glyph_slot_cache::SlotCache>,
    /// Whether `bg` (and `prev_bg`) may hold a nonzero byte. Most scenes draw
    /// no cell backgrounds and fewer than 256 glyphs: their bg plane stays
    /// zero, so it is neither cleared, compared nor uploaded again.
    bg_used: bool,
    prev_bg_used: bool,
    /// Scratch of `tiles_to_rects`, kept so merging allocates nothing.
    rect_scratch: std::cell::RefCell<RectScratch>,
    /// Cell rows `[first, end)` the next draw must keep exact; rows outside
    /// (hidden under opaque windows) may stay stale until `mark_upload_full`.
    upload_row_limit: Option<(usize, usize)>,
    /// Rows of each plane the textures may hold stale, kept back by a limit.
    stale_rows: [Vec<bool>; 2],
    stale_any: [bool; 2],
    /// Keep the ten Event Horizon ramp glyphs in the atlas.
    ramp_wanted: bool,
    ramp: Option<[u16; 10]>,
}

/// Runs of `tiles_to_rects`: (start, end, first_row, last_row).
#[derive(Default)]
struct RectScratch {
    open: Vec<(usize, usize, usize, usize)>,
    next: Vec<(usize, usize, usize, usize)>,
    runs: Vec<(usize, usize)>,
    done: Vec<(usize, usize, usize, usize)>,
}


/// Merge rectangles until at most `max` remain, each step joining the pair
/// whose bounding box adds the least area. Hyprland unions the damage of its
/// last frames and, past 8 rectangles, repaints their bounding box instead;
/// a few larger rectangles keep its partial repaint working.
pub fn coalesce_rects(rects: &mut Vec<[i32; 4]>, max: usize) {
    let max = max.max(1);
    // The pairwise search is cubic: hundreds of damaged tiles (a dense scene
    // on a large grid) would cost tens of milliseconds per frame. Fold them
    // first into the cells of a coarse grid over their bounding box; the
    // result still covers every damaged pixel.
    if rects.len() > COALESCE_EXACT_LIMIT && max < COALESCE_BUCKETS * COALESCE_BUCKETS {
        let bounds = rects.iter().copied().reduce(rect_union).unwrap();
        let cell = |origin: i32, size: i32, at: i32| {
            (((at - origin) as i64 * COALESCE_BUCKETS as i64) / (size.max(1) as i64)).clamp(0, COALESCE_BUCKETS as i64 - 1) as usize
        };
        let mut buckets = [None::<[i32; 4]>; COALESCE_BUCKETS * COALESCE_BUCKETS];
        for r in rects.iter().copied() {
            let index = cell(bounds[1], bounds[3], r[1] + r[3] / 2) * COALESCE_BUCKETS + cell(bounds[0], bounds[2], r[0] + r[2] / 2);
            buckets[index] = Some(buckets[index].map_or(r, |b| rect_union(b, r)));
        }
        rects.clear();
        rects.extend(buckets.into_iter().flatten());
    }
    while rects.len() > max {
        let mut best = (i64::MAX, 0, 1);
        for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                let added = rect_area(rect_union(rects[i], rects[j])) - rect_area(rects[i]) - rect_area(rects[j]);
                if added < best.0 {
                    best = (added, i, j);
                }
            }
        }
        let (_, i, j) = best;
        let merged = rect_union(rects[i], rects[j]);
        rects.swap_remove(j);
        rects[i] = merged;
    }
}

/// Up to this many rectangles are merged by the exact pairwise search.
const COALESCE_EXACT_LIMIT: usize = 32;
/// Larger sets are first folded into this many cells per axis.
const COALESCE_BUCKETS: usize = 4;

/// An empty `[first, end)` row span; `join_rows` with it is the identity.
const NO_ROWS: (usize, usize) = (usize::MAX, 0);

fn join_rows(a: (usize, usize), b: (usize, usize)) -> (usize, usize) {
    (a.0.min(b.0), a.1.max(b.1))
}

pub fn rect_area(r: [i32; 4]) -> i64 {
    r[2] as i64 * r[3] as i64
}

/// The four bytes of one cell in a plane, as one load.
fn word(plane: &[u8], i: usize) -> u32 {
    u32::from_ne_bytes(plane[i..i + 4].try_into().unwrap())
}

fn rect_union(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    let x0 = a[0].min(b[0]);
    let y0 = a[1].min(b[1]);
    let x1 = (a[0] + a[2]).max(b[0] + b[2]);
    let y1 = (a[1] + a[3]).max(b[1] + b[3]);
    [x0, y0, x1 - x0, y1 - y0]
}

impl GpuGrid {
    /// `font_size` is in logical pixels, like the CPU atlas.
    #[cfg(test)]
    pub fn new(cols: usize, rows: usize, font_size: f64) -> Self {
        Self::with_profile(cols, rows, font_size, RenderProfile::from_env())
    }

    pub fn with_profile(cols: usize, rows: usize, font_size: f64, profile: RenderProfile) -> Self {
        Self {
            cols: cols.max(1),
            rows: rows.max(1),
            width: 0,
            height: 0,
            font_size,
            device_font: font_size,
            cell_w: 1,
            cell_h: 1,
            atlas_cols: 1,
            atlas_rows: 1,
            slots: HashMap::new(),
            pending_masks: Vec::new(),
            atlas_reset: true,
            fg: vec![0; cols.max(1) * rows.max(1) * 4],
            bg: vec![0; cols.max(1) * rows.max(1) * 4],
            prev_fg: Vec::new(),
            prev_bg: Vec::new(),
            written: Vec::new(),
            prev_written: Vec::new(),
            dense: false,
            prev_dense: false,
            #[cfg(test)]
            listed_only: false,
            prev_pending: false,
            force_full: true,
            upload_rows: None,
            unsynced: true,
            slot_cache: profile.cached().then(crate::glyph_slot_cache::SlotCache::new),
            bg_used: false,
            prev_bg_used: false,
            rect_scratch: Default::default(),
            upload_row_limit: None,
            stale_rows: [vec![false; rows.max(1)], vec![false; rows.max(1)]],
            stale_any: [false; 2],
            ramp_wanted: false,
            ramp: None,
        }
    }

    /// Match the framebuffer size in device pixels. Glyph masks are cell-sized,
    /// so any change rebuilds the atlas.
    pub fn set_size(&mut self, width: i32, height: i32, scale: f64) {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == (self.width, self.height) {
            return;
        }
        self.width = width;
        self.height = height;
        self.cell_w = ((width as f64 / self.cols as f64).ceil() as i32).max(1);
        self.cell_h = ((height as f64 / self.rows as f64).ceil() as i32).max(1);
        self.atlas_cols = (MAX_ATLAS_PX / self.cell_w).clamp(1, MAX_ATLAS_COLS);
        self.atlas_rows = (MAX_ATLAS_PX / self.cell_h).clamp(1, MAX_ATLAS_COLS);
        self.font_size = self.font_size.max(1.0);
        self.device_font = self.font_size * scale.max(1.0);
        self.force_full = true;
        self.reset_atlas();
    }

    #[cfg(test)]
    /// Device-pixel rectangles that differ from the previous call. `None`
    /// means the whole surface.
    pub fn damage(&mut self) -> Option<Vec<[i32; 4]>> {
        self.damage_tiles().map(|tiles| self.tiles_to_rects(&tiles))
    }

    /// Foreground and background planes as the next upload would send them.
    #[cfg(test)]
    pub fn cell_planes(&self) -> (&[u8], &[u8]) {
        (&self.fg, &self.bg)
    }
    /// Changed tiles (TILE_W x TILE_H cells, row-major) since the previous
    /// call; `None` means the whole surface. Glyphs never leave their cell,
    /// so cell bounds are exact.
    pub fn glyph_slot_cache_status(&self)->Option<usize>{self.slot_cache.as_ref().map(|_|crate::glyph_slot_cache::SlotCache::payload_bytes())}

    pub fn damage_tiles(&mut self) -> Option<Vec<bool>> {
        let full = self.force_full || self.prev_fg.len() != self.fg.len();
        let (cols, rows) = (self.cols, self.rows);
        let (tx, ty) = (cols.div_ceil(TILE_W), rows.div_ceil(TILE_H));
        let mut tiles = vec![false; tx * ty];
        self.force_full = false;
        self.unsynced = false;
        if full {
            self.prev_fg.clone_from(&self.fg);
            self.prev_bg.clone_from(&self.bg);
            self.prev_bg_used = self.bg_used;
            self.prev_written.clone_from(&self.written);
            self.prev_dense = self.dense;
            self.prev_pending = false;
            self.upload_rows = None;
            return None;
        }
        if self.prev_pending {
            // No fill since the last damage: nothing changed.
            return Some(tiles);
        }
        let mut changed = [NO_ROWS; 2];
        // Two zero bg planes are equal: only fg can differ.
        let bg_any = self.bg_used || self.prev_bg_used;
        if self.dense || self.prev_dense {
            // Dense rows compare in contiguous loads. Rows not changed are
            // settled once; changed rows still damage only their changed tiles.
            let row_bytes = cols * 4;
            for y in 0..rows {
                let span = y * row_bytes..(y + 1) * row_bytes;
                let fg = self.fg[span.clone()] != self.prev_fg[span.clone()];
                let bg = bg_any && self.bg[span.clone()] != self.prev_bg[span.clone()];
                if !(fg || bg) { continue; }
                if fg { changed[0] = join_rows(changed[0], (y, y + 1)); }
                if bg { changed[1] = join_rows(changed[1], (y, y + 1)); }
                for x in 0..tx {
                    let tile = (y / TILE_H) * tx + x;
                    if tiles[tile] { continue; }
                    let a = span.start + x * TILE_W * 4;
                    let b = span.start + ((x + 1) * TILE_W).min(cols) * 4;
                    if (fg && self.fg[a..b] != self.prev_fg[a..b])
                        || (bg && self.bg[a..b] != self.prev_bg[a..b]) {
                        tiles[tile] = true;
                    }
                }
            }
        } else {
            // A cell zero in both frames is equal in both, so only cells
            // either sparse frame wrote can differ.
            for &(cell, tile) in self.written.iter().chain(&self.prev_written) {
                let (i, tile) = (cell as usize * 4, tile as usize);
                let fg = word(&self.fg, i) != word(&self.prev_fg, i);
                let bg = bg_any && word(&self.bg, i) != word(&self.prev_bg, i);
                if fg || bg {
                    tiles[tile] = true;
                    let row = cell as usize / cols;
                    if fg { changed[0] = join_rows(changed[0], (row, row + 1)); }
                    if bg { changed[1] = join_rows(changed[1], (row, row + 1)); }
                }
            }
        }
        // Rows not yet uploaded accumulate until the next draw sends them.
        self.upload_rows = self.upload_rows.map(|[fg, bg]| [join_rows(fg, changed[0]), join_rows(bg, changed[1])]);
        self.prev_pending = true;
        Some(tiles)
    }

    /// The whole-grid diff and copy the cell lists replace.
    #[cfg(test)]
    pub(crate) fn damage_tiles_reference(
        cols: usize,
        rows: usize,
        planes: (&[u8], &[u8]),
        prev: (&[u8], &[u8]),
    ) -> Vec<bool> {
        let (fg, bg) = planes;
        let (prev_fg, prev_bg) = prev;
        let (tx, ty) = (cols.div_ceil(TILE_W), rows.div_ceil(TILE_H));
        let mut tiles = vec![false; tx * ty];
        let row_bytes = cols * 4;
        for y in 0..rows {
            let span = y * row_bytes..(y + 1) * row_bytes;
            if fg[span.clone()] == prev_fg[span.clone()] && bg[span.clone()] == prev_bg[span.clone()] {
                continue;
            }
            for t in 0..tx {
                let a = span.start + t * TILE_W * 4;
                let b = span.start + ((t + 1) * TILE_W).min(cols) * 4;
                if fg[a..b] != prev_fg[a..b] || bg[a..b] != prev_bg[a..b] {
                    tiles[(y / TILE_H) * tx + t] = true;
                }
            }
        }
        tiles
    }

    /// Merge tiles into few rectangles: horizontal runs per tile row, then
    /// identical runs on consecutive tile rows become one taller rectangle.
    pub fn tiles_to_rects(&self, tiles: &[bool]) -> Vec<[i32; 4]> {
        let mut out = Vec::new();
        self.tiles_to_rects_into(tiles, &mut out);
        out
    }

    /// `tiles_to_rects` into `out` (cleared first), allocating nothing once
    /// the scratch runs have grown to the grid.
    pub fn tiles_to_rects_into(&self, tiles: &[bool], out: &mut Vec<[i32; 4]>) {
        out.clear();
        let tx = self.cols.div_ceil(TILE_W);
        let ty = self.rows.div_ceil(TILE_H);
        let mut scratch = self.rect_scratch.borrow_mut();
        let RectScratch { open, next, runs, done } = &mut *scratch;
        open.clear();
        done.clear();
        for row in 0..ty {
            runs.clear();
            let line = tiles.get(row * tx..((row + 1) * tx).min(tiles.len())).unwrap_or(&[]);
            let mut t = 0;
            while t < line.len() {
                if line[t] {
                    let start = t;
                    while t < line.len() && line[t] {
                        t += 1;
                    }
                    runs.push((start, t));
                } else {
                    t += 1;
                }
            }
            next.clear();
            for &(start, end) in runs.iter() {
                if let Some(i) = open.iter().position(|o| o.0 == start && o.1 == end && o.3 + 1 == row) {
                    let mut run = open.swap_remove(i);
                    run.3 = row;
                    next.push(run);
                } else {
                    next.push((start, end, row, row));
                }
            }
            done.append(open);
            std::mem::swap(open, next);
        }
        done.append(open);
        out.extend(done.iter().map(|&(s, e, r0, r1)| self.cell_rect(s * TILE_W, r0 * TILE_H, e * TILE_W, (r1 + 1) * TILE_H)));
    }

    /// Damage every tile holding a cell of `[x0, y0, x1, y1]` (inclusive).
    pub fn damage_cells(&self, tiles: &mut [bool], bounds: [i32; 4]) {
        let tx = self.cols.div_ceil(TILE_W);
        let [x0, y0, x1, y1] = bounds;
        if x1 < 0 || y1 < 0 || x1 < x0 || y1 < y0 {
            return;
        }
        let clamp = |v: i32, n: usize| (v.max(0) as usize).min(n - 1);
        let (cx0, cx1) = (clamp(x0, self.cols), clamp(x1, self.cols));
        let (cy0, cy1) = (clamp(y0, self.rows), clamp(y1, self.rows));
        if x0 as i64 >= self.cols as i64 || y0 as i64 >= self.rows as i64 {
            return;
        }
        for ty in cy0 / TILE_H..=cy1 / TILE_H {
            for t in cx0 / TILE_W..=cx1 / TILE_W {
                if let Some(tile) = tiles.get_mut(ty * tx + t) {
                    *tile = true;
                }
            }
        }
    }

    /// The cells `[x0, y0, x1, y1)` holding any pixel of `rect` (top-left
    /// based device pixels), with a cell of slack on each side; `None` when
    /// the rectangle is empty or the size unknown.
    pub fn cells_covering(&self, rect: [i32; 4]) -> Option<[usize; 4]> {
        if self.width <= 0 || self.height <= 0 || rect[2] <= 0 || rect[3] <= 0 {
            return None;
        }
        let span = |at: i32, len: i32, cells: usize, size: i32| {
            let (n, size) = (cells as i64, size as i64);
            let lo = (at as i64 * n).div_euclid(size) - 1;
            let hi = ((at as i64 + len as i64) * n).div_euclid(size) + 2;
            (lo.clamp(0, n) as usize, hi.clamp(0, n) as usize)
        };
        let (x0, x1) = span(rect[0], rect[2], self.cols, self.width);
        let (y0, y1) = span(rect[1], rect[3], self.rows, self.height);
        (x0 < x1 && y0 < y1).then_some([x0, y0, x1, y1])
    }

    /// The cell rows `[first, end)` holding any pixel of `rects`, as
    /// `cells_covering` widens them; `None` without rects.
    pub fn rows_covering(&self, rects: &[[i32; 4]]) -> Option<(usize, usize)> {
        rects.iter().filter_map(|r| self.cells_covering(*r)).map(|c| (c[1], c[3])).reduce(join_rows)
    }

    /// Whether a row limit left rows of the cell textures stale.
    pub fn has_stale_rows(&self) -> bool {
        self.stale_any.iter().any(|a| *a)
    }

    /// Which rows of plane `index` to send, given the rows changed since the
    /// last upload and the row limit. Changed rows outside the limit become
    /// stale; stale rows inside it are sent with the rest.
    fn plan_upload(&mut self, index: usize, span: (usize, usize)) -> (usize, usize) {
        let stale = &mut self.stale_rows[index];
        let Some((lo, hi)) = self.upload_row_limit else {
            if std::mem::take(&mut self.stale_any[index]) {
                let first = stale.iter().position(|s| *s).unwrap_or(usize::MAX);
                let end = stale.iter().rposition(|s| *s).map_or(0, |r| r + 1);
                stale.fill(false);
                return join_rows(span, (first, end));
            }
            return span;
        };
        let (lo, hi) = (lo.min(self.rows), hi.min(self.rows));
        let mut send = (span.0.max(lo), span.1.min(hi));
        if send.0 >= send.1 {
            send = NO_ROWS;
        }
        if self.stale_any[index] {
            for r in lo..hi {
                if stale[r] {
                    send = join_rows(send, (r, r + 1));
                }
            }
        }
        let held = (span.0..span.1.min(lo)).chain(span.0.max(hi)..span.1);
        for r in held {
            stale[r] = true;
            self.stale_any[index] = true;
        }
        if send.0 < send.1 {
            for s in &mut stale[send.0..send.1] {
                *s = false;
            }
        }
        send
    }

    /// The textures now hold both planes whole.
    fn clear_stale(&mut self) {
        for index in 0..2 {
            if std::mem::take(&mut self.stale_any[index]) {
                self.stale_rows[index].fill(false);
            }
        }
    }

    /// The next uploads keep only rows `[first, end)` exact (`None`: all of
    /// them). Rows left out must not be shown before `mark_upload_full`.
    pub fn set_upload_row_limit(&mut self, limit: Option<(usize, usize)>) {
        self.upload_row_limit = limit;
    }

    /// The next draw uploads both planes whole: rows a row limit kept back
    /// (now revealed) are never shown stale.
    pub fn mark_upload_full(&mut self) {
        self.upload_rows = None;
    }

    /// Keep the Event Horizon ramp glyphs in the atlas from the next fill on.
    pub fn want_ramp(&mut self, on: bool) {
        self.ramp_wanted = on;
    }

    /// Atlas slots of the ramp glyphs, valid for the planes last filled.
    #[cfg(test)]
    pub fn ramp_slots(&self) -> Option<[u16; 10]> {
        self.ramp
    }

    fn cell_rect(&self, c0: usize, r0: usize, c1: usize, r1: usize) -> [i32; 4] {
        let px = |c: usize| (c.min(self.cols) as f64 * self.width as f64 / self.cols as f64).floor() as i32;
        let py = |r: usize| (r.min(self.rows) as f64 * self.height as f64 / self.rows as f64).floor() as i32;
        let (x0, y0) = (px(c0), py(r0));
        let x1 = if c1 >= self.cols { self.width } else { px(c1) };
        let y1 = if r1 >= self.rows { self.height } else { py(r1) };
        [x0, y0, x1 - x0, y1 - y0]
    }

    fn reset_atlas(&mut self) {
        self.ramp = None;
        self.slots.clear();
        if let Some(cache)=self.slot_cache.as_mut(){cache.clear();}
        self.pending_masks.clear();
        self.atlas_reset = true;
    }

    fn capacity(&self) -> usize {
        // Slot 0 is reserved; bg flags hold 7 high bits.
        ((self.atlas_cols * self.atlas_rows) as usize - 1).min(128 * 256 - 1)
    }

    /// Rebuild both cell textures from a sparse frame.
    pub fn fill(&mut self, cells: &[DirectCell]) -> Result<()> {
        if self.prev_pending {
            // The planes just diffed become the previous frame; the older
            // pair is cleared and rewritten.
            std::mem::swap(&mut self.fg, &mut self.prev_fg);
            std::mem::swap(&mut self.bg, &mut self.prev_bg);
            std::mem::swap(&mut self.bg_used, &mut self.prev_bg_used);
            std::mem::swap(&mut self.written, &mut self.prev_written);
            std::mem::swap(&mut self.dense, &mut self.prev_dense);
            self.prev_pending = false;
        }
        if self.fill_once(cells)? {
            return Ok(());
        }
        // Atlas overflowed: start over with only this frame's glyphs.
        self.reset_atlas();
        if self.fill_once(cells)? {
            Ok(())
        } else {
            Err(anyhow!("frame uses more distinct glyphs than the atlas holds"))
        }
    }

    fn fill_once(&mut self, cells: &[DirectCell]) -> Result<bool> {
        if self.ramp_wanted && self.ramp.is_none() {
            let mut slots = [0u16; 10];
            for (slot, ch) in slots.iter_mut().zip(crate::horizon_gpu::RAMP) {
                match self.slot_for(ch, crate::horizon_gpu::RAMP_STYLE)? {
                    Some(s) => *slot = s,
                    None => return Ok(false),
                }
            }
            self.ramp = Some(slots);
        }
        // Whether the planes about to be rewritten hold a listed sparse fill.
        let held_sparse = !self.dense;
        self.dense = cells.len() >= (self.cols * self.rows).div_ceil(4);
        #[cfg(test)]
        if self.listed_only { self.dense = false; }
        // Choose once per frame: sparse TTFx never checks dense/memo flags
        // per cell, and dense runs need not keep a redundant written list.
        if self.dense { self.fill_cells::<true>(cells, held_sparse) }
        else { self.fill_cells::<false>(cells, held_sparse) }
    }

    fn fill_cells<const DENSE: bool>(&mut self, cells: &[DirectCell], held_sparse: bool) -> Result<bool> {
        self.unsynced = true;
        // `written` and `dense` describe what these planes hold now: a sparse
        // fill's cells are the only nonzero bytes. A few of them are cleared
        // one by one; otherwise a full clear streams faster than visiting
        // them. A bg plane nothing wrote is already zero.
        if held_sparse && self.written.len() * 16 < self.cols * self.rows {
            for &(cell, _) in &self.written {
                let i = cell as usize * 4;
                self.fg[i..i + 4].fill(0);
                if self.bg_used {
                    self.bg[i..i + 4].fill(0);
                }
            }
        } else {
            self.fg.fill(0);
            if self.bg_used {
                self.bg.fill(0);
            }
        }
        // Until this fill completes, assume the plane holds something: a
        // retry or a failed fill then clears whatever was written.
        self.bg_used = true;
        let mut bg_used = false;
        self.written.clear();
        let tiles_wide = self.cols.div_ceil(TILE_W);
        // Adjacent cells often carry the same glyph and style (a wall, road
        // edge or beam), even when their colors differ. Avoid hashing those
        // runs. This memo lives only for this atlas fill/retry.
        let mut last_glyph = None::<(char, u64, u16)>;
        // Sparse frames pay no run-key work: their glyphs are often varied
        // grains or letters, for which the general slot cache already wins.

        for cell in cells {
            if cell.x >= self.cols || cell.y >= self.rows {
                continue;
            }
            let index = cell.y * self.cols + cell.x;
            let tile = (cell.y / TILE_H) * tiles_wide + cell.x / TILE_W;
            if !DENSE {
                self.written.push((index as u32, tile as u32));
            }
            let i = index * 4;
            let mut flags = 0u8;
            if let Some((r, g, b)) = cell.background {
                self.bg[i..i + 3].copy_from_slice(&[r, g, b]);
                flags |= 1;
                bg_used = true;
            } else if let Some([hi, lo]) = crate::horizon_gpu::depth_bytes(cell.attrs) {
                // A view depth for the Event Horizon shader, where a cell
                // without background leaves bg's color unused.
                self.bg[i..i + 2].copy_from_slice(&[hi, lo]);
                bg_used = true;
            }
            let blank = cell.ch == ' ' && cell.attrs & (4 | 64) == 0;
            let mut slot = 0u16;
            if !blank && cell.attrs & HIDDEN == 0 {
                let style = cell.attrs & STYLE_BITS;
                let known = if DENSE {
                    last_glyph.and_then(|(ch, attrs, cached)| (ch == cell.ch && attrs == style).then_some(cached))
                } else { None };
                slot = match known {
                    Some(s) => s,
                    None => match self.slot_for(cell.ch, style)? {
                        Some(s) => s,
                        None => return Ok(false),
                    }
                };
                if DENSE { last_glyph = Some((cell.ch, style, slot)); }
            }
            let (r, g, b) = cell.color;
            self.fg[i..i + 4].copy_from_slice(&[r, g, b, (slot & 0xff) as u8]);
            let high = flags | (((slot >> 8) as u8) << 1);
            // A zero byte in a zero plane needs no write; a plane written this
            // frame may hold an earlier cell at the same index.
            if high != 0 {
                bg_used = true;
                self.bg[i + 3] = high;
            } else if bg_used {
                self.bg[i + 3] = 0;
            }
        }
        self.bg_used = bg_used;
        Ok(true)
    }

    fn slot_for(&mut self, ch: char, style: u64) -> Result<Option<u16>> {
        if let Some(cache)=self.slot_cache.as_mut(){if let Some(slot)=cache.get(ch,style){return Ok(Some(slot));}}
        if let Some(&slot) = self.slots.get(&(ch, style)) {
            if let Some(cache)=self.slot_cache.as_mut(){cache.insert(ch,style,slot);}
            return Ok(Some(slot));
        }
        let slot = self.slots.len() + 1;
        if slot > self.capacity() {
            return Ok(None);
        }
        let slot = slot as u16;
        let mask = self.rasterize_mask(ch, style)?;
        self.slots.insert((ch, style), slot);
        if let Some(cache)=self.slot_cache.as_mut(){cache.insert(ch,style,slot);}
        self.pending_masks.push((slot, mask));
        Ok(Some(slot))
    }

    // Same glyph construction as the CPU atlas, at device resolution. Pango
    // does the font fallback: the cairo toy API draws one face only, which
    // turns katakana (matrix) into boxes on systems whose monospace font
    // lacks them.
    fn rasterize_mask(&self, ch: char, attrs: u64) -> Result<Vec<u8>> {
        let (cw, chh) = (self.cell_w, self.cell_h);
        let mut surface = ImageSurface::create(Format::A8, cw, chh)?;
        {
            let cr = Context::new(&surface)?;
            cr.set_source_rgb(1.0, 1.0, 1.0);
            if ch == '█' {
                cr.paint()?;
            } else {
                let font = self.device_font.min(chh as f64 * 0.95);
                let baseline = (chh as f64 - font) * 0.5 + font;
                let mut desc = pango::FontDescription::from_string("monospace");
                desc.set_absolute_size(font * pango::SCALE as f64);
                if attrs & 1 != 0 {
                    desc.set_weight(pango::Weight::Bold);
                }
                if attrs & 2 != 0 {
                    desc.set_style(pango::Style::Italic);
                }
                let layout = pangocairo::functions::create_layout(&cr);
                layout.set_font_description(Some(&desc));
                layout.set_text(&ch.to_string());
                let layout_baseline = layout.baseline() as f64 / pango::SCALE as f64;
                cr.move_to(0.0, baseline - layout_baseline);
                pangocairo::functions::show_layout(&cr, &layout);
                if attrs & (4 | 64) != 0 {
                    cr.set_line_width((font / 12.0).max(1.0));
                    if attrs & 4 != 0 {
                        let y = (baseline + (chh as f64 - baseline) * 0.45).min(chh as f64 - 0.5);
                        cr.move_to(0.0, y);
                        cr.line_to(cw as f64, y);
                        cr.stroke()?;
                    }
                    if attrs & 64 != 0 {
                        cr.move_to(0.0, baseline - font * 0.35);
                        cr.line_to(cw as f64, baseline - font * 0.35);
                        cr.stroke()?;
                    }
                }
            }
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data()?;
        let mut mask = Vec::with_capacity((cw * chh) as usize);
        for y in 0..chh as usize {
            mask.extend_from_slice(&data[y * stride..y * stride + cw as usize]);
        }
        Ok(mask)
    }
}

/// GL objects. Create and use only while their context is current.
pub struct GpuPipeline {
    owner_context: *mut c_void,
    profile: RenderProfile,
    backend: RenderProfile,
    initialization_fallback: Option<&'static str>,
    draw_fallback: Option<&'static str>,
    axis:Option<crate::gpu_axis_lookup::AxisLookup>,
    timer: Option<crate::gpu_timer::Timer>,
    timer_events: Vec<serde_json::Value>,
    program: u32,
    vao: u32,
    fg_tex: u32,
    bg_tex: u32,
    atlas_tex: u32,
    atlas_size: (i32, i32),
    grid: (i32, i32),
    u_size: i32,
    u_grid: i32,
    u_cell: i32,
    u_atlas_cols: i32,
    u_opaque: i32,
    cell_upload_cache: Option<crate::gpu_upload_cache::UploadCache>,
    last_cell_upload_bytes: [usize;2],
    instanced_cells: bool,
    u_cells_mode: i32,
    u_cell_range: i32,
    clipped_cells: bool,
    last_draw_totals: [u64;2],
    last_draw_work: [u64;3],
    /// A GLES context: `glInvalidateFramebuffer` takes `GL_COLOR` for the
    /// default framebuffer there (desktop GL contexts never invalidate).
    gles: bool,
    /// The bg texture holds only zeros, so a zero bg plane needs no upload.
    bg_tex_zero: bool,
    horizon: HorizonState,
    horizon_frame: Option<crate::horizon_gpu::HorizonGpuFrame>,
    /// Cells the last draw ray traced on the GPU.
    last_horizon_cells: u64,
}

enum HorizonState {
    Untried,
    Ready(HorizonGl),
    Failed,
}

/// The Event Horizon programs and the per-cell disk texture.
struct HorizonGl {
    disk_program: u32,
    composite_program: u32,
    fbo: u32,
    disk_tex: u32,
    disk_size: (i32, i32),
    d_cam_pos: i32,
    d_cam_right: i32,
    d_cam_up: i32,
    d_cam_fwd: i32,
    d_cam: i32,
    d_params: i32,
    d_spot_count: i32,
    d_spots: i32,
    c_size: i32,
    c_grid: i32,
    c_cell: i32,
    c_atlas_cols: i32,
    c_opaque: i32,
    c_hbounds: i32,
    c_ramp_slots: i32,
}


const VERTEX: &str = r#"
void main() {
    vec2 v = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(v * 2.0 - 1.0, 0.0, 1.0);
}
"#;

const FRAGMENT: &str = r#"
uniform sampler2D u_fg;
uniform sampler2D u_bg;
uniform sampler2D u_atlas;
uniform vec2 u_size;
uniform vec2 u_grid;
uniform vec2 u_cell;
uniform int u_atlas_cols;
uniform int u_opaque;
out vec4 frag;
void main() {
    // Cells are laid out from the top; GL window coordinates start at the bottom.
    vec2 p = vec2(gl_FragCoord.x, u_size.y - gl_FragCoord.y);
    // Cell k spans [floor(k*size/grid), floor((k+1)*size/grid)): the exact
    // boundaries the damage rectangles use, so partial redraws never leave a
    // one-pixel seam of a neighbouring cell behind.
    vec2 px = floor(p);
    vec2 cell = clamp(ceil((px + 1.0) * u_grid / u_size) - 1.0, vec2(0.0), u_grid - 1.0);
    cell -= step(px + 1.0, floor(cell * u_size / u_grid)) * step(0.5, cell);
    cell += step(floor((cell + 1.0) * u_size / u_grid), px) * step(cell, u_grid - 1.5);
    vec2 origin = floor(cell * u_size / u_grid);
    ivec2 local = ivec2(p - origin);
    ivec2 ic = ivec2(cell);
    vec4 fg = texelFetch(u_fg, ic, 0);
    vec4 bg = texelFetch(u_bg, ic, 0);
    int flags = int(bg.a * 255.0 + 0.5);
    int slot = int(fg.a * 255.0 + 0.5) + (flags >> 1) * 256;
    float base_a = ((flags & 1) != 0 || u_opaque != 0) ? 1.0 : 0.0;
    vec3 base = (flags & 1) != 0 ? bg.rgb : vec3(0.0);
    float a = 0.0;
    ivec2 cs = ivec2(u_cell);
    if (slot > 0 && local.x < cs.x && local.y < cs.y) {
        ivec2 s = ivec2(slot % u_atlas_cols, slot / u_atlas_cols);
        a = texelFetch(u_atlas, s * cs + local, 0).r;
    }
    frag = vec4(fg.rgb * a + base * base_a * (1.0 - a), a + base_a * (1.0 - a));
}
"#;

unsafe fn compile(kind: u32, header: &str, body: &str) -> Result<u32> {
    let shader = gl::CreateShader(kind);
    let source = CString::new(format!("{header}{body}"))?;
    gl::ShaderSource(shader, 1, &source.as_ptr(), std::ptr::null());
    gl::CompileShader(shader);
    let mut ok = 0;
    gl::GetShaderiv(shader, gl::COMPILE_STATUS, &mut ok);
    if ok == 0 {
        let mut log = vec![0u8; 4096];
        let mut len = 0;
        gl::GetShaderInfoLog(shader, log.len() as i32, &mut len, log.as_mut_ptr() as *mut c_char);
        gl::DeleteShader(shader);
        return Err(anyhow!("shader: {}", String::from_utf8_lossy(&log[..len.max(0) as usize])));
    }
    Ok(shader)
}

unsafe fn link(vs: u32, fs: u32) -> Result<u32> {
    let program = gl::CreateProgram();
    gl::AttachShader(program, vs);
    gl::AttachShader(program, fs);
    gl::LinkProgram(program);
    gl::DeleteShader(vs);
    gl::DeleteShader(fs);
    let mut ok = 0;
    gl::GetProgramiv(program, gl::LINK_STATUS, &mut ok);
    if ok == 0 {
        gl::DeleteProgram(program);
        return Err(anyhow!("shader program failed to link"));
    }
    Ok(program)
}

fn shader_header(gles: bool) -> &'static str {
    if gles {
        "#version 300 es\nprecision highp float;\nprecision highp int;\n"
    } else {
        "#version 330 core\n"
    }
}

unsafe fn uniform(program: u32, name: &str) -> i32 {
    let name = CString::new(name).unwrap();
    gl::GetUniformLocation(program, name.as_ptr())
}

#[cfg(test)]
thread_local! { static FORCE_HORIZON_SHADER_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

impl HorizonGl {
    unsafe fn new(gles: bool) -> Result<Self> {
        let header = shader_header(gles);
        let composite = crate::horizon_gpu::composite_fragment(FRAGMENT).ok_or_else(|| anyhow!("composite mark missing"))?;
        #[cfg(test)]
        let composite = if FORCE_HORIZON_SHADER_FAILURE.with(|f| f.get()) { "deliberately invalid GLSL".to_string() } else { composite };
        let program = |fragment: &str| -> Result<u32> {
            let vs = compile(gl::VERTEX_SHADER, header, VERTEX)?;
            let fs = match compile(gl::FRAGMENT_SHADER, header, fragment) {
                Ok(fs) => fs,
                Err(error) => { gl::DeleteShader(vs); return Err(error); }
            };
            link(vs, fs)
        };
        let disk_program = program(crate::horizon_gpu::DISK_FRAGMENT)?;
        let composite_program = match program(&composite) {
            Ok(p) => p,
            Err(error) => { gl::DeleteProgram(disk_program); return Err(error); }
        };
        gl::UseProgram(disk_program);
        gl::Uniform1i(uniform(disk_program, "u_fg"), 0);
        gl::Uniform1i(uniform(disk_program, "u_bg"), 1);
        gl::UseProgram(composite_program);
        gl::Uniform1i(uniform(composite_program, "u_fg"), 0);
        gl::Uniform1i(uniform(composite_program, "u_bg"), 1);
        gl::Uniform1i(uniform(composite_program, "u_atlas"), 2);
        gl::Uniform1i(uniform(composite_program, "u_disk"), 3);
        let mut fbo = 0;
        gl::GenFramebuffers(1, &mut fbo);
        let u = |p, n| uniform(p, n);
        Ok(Self {
            disk_program,
            composite_program,
            fbo,
            disk_tex: new_texture(),
            disk_size: (0, 0),
            d_cam_pos: u(disk_program, "u_cam_pos"),
            d_cam_right: u(disk_program, "u_cam_right"),
            d_cam_up: u(disk_program, "u_cam_up"),
            d_cam_fwd: u(disk_program, "u_cam_fwd"),
            d_cam: u(disk_program, "u_cam"),
            d_params: u(disk_program, "u_params"),
            d_spot_count: u(disk_program, "u_spot_count"),
            d_spots: u(disk_program, "u_spots"),
            c_size: u(composite_program, "u_size"),
            c_grid: u(composite_program, "u_grid"),
            c_cell: u(composite_program, "u_cell"),
            c_atlas_cols: u(composite_program, "u_atlas_cols"),
            c_opaque: u(composite_program, "u_opaque"),
            c_hbounds: u(composite_program, "u_hbounds"),
            c_ramp_slots: u(composite_program, "u_ramp_slots"),
        })
    }

    /// Size the disk texture to the grid and attach it to the pass-1 target.
    unsafe fn ensure_target(&mut self, cols: i32, rows: i32) -> bool {
        if self.disk_size != (cols, rows) {
            gl::BindTexture(gl::TEXTURE_2D, self.disk_tex);
            gl::TexImage2D(gl::TEXTURE_2D, 0, gl::RGBA8 as i32, cols, rows, 0, gl::RGBA, gl::UNSIGNED_BYTE, std::ptr::null());
            gl::BindFramebuffer(gl::FRAMEBUFFER, self.fbo);
            gl::FramebufferTexture2D(gl::FRAMEBUFFER, gl::COLOR_ATTACHMENT0, gl::TEXTURE_2D, self.disk_tex, 0);
            if gl::CheckFramebufferStatus(gl::FRAMEBUFFER) != gl::FRAMEBUFFER_COMPLETE {
                return false;
            }
            self.disk_size = (cols, rows);
        }
        true
    }

    unsafe fn release(&mut self) {
        gl::DeleteFramebuffers(1, &self.fbo);
        gl::DeleteTextures(1, &self.disk_tex);
        gl::DeleteProgram(self.disk_program);
        gl::DeleteProgram(self.composite_program);
    }
}

/// Discard the color of the bound draw framebuffer before every pixel of it
/// is redrawn: tile-based GPUs (Apple AGX, Mali, Adreno, PowerVR) then skip
/// loading the old frame into tile memory. GLES 3.0 core only.
unsafe fn invalidate_color(gles: bool) {
    if !gles || !gl::InvalidateFramebuffer::is_loaded() {
        return;
    }
    let mut fb = 0;
    gl::GetIntegerv(gl::DRAW_FRAMEBUFFER_BINDING, &mut fb);
    let attachment = if fb == 0 { gl::COLOR } else { gl::COLOR_ATTACHMENT0 };
    gl::InvalidateFramebuffer(gl::DRAW_FRAMEBUFFER, 1, &attachment);
}

/// Whether the viewport is the whole `width x height` surface.
unsafe fn viewport_is(width: i32, height: i32) -> bool {
    let mut v = [0i32; 4];
    gl::GetIntegerv(gl::VIEWPORT, v.as_mut_ptr());
    v == [0, 0, width, height]
}

unsafe fn new_texture() -> u32 {
    let mut tex = 0;
    gl::GenTextures(1, &mut tex);
    gl::BindTexture(gl::TEXTURE_2D, tex);
    gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as i32);
    gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::NEAREST as i32);
    gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as i32);
    gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE as i32);
    tex
}

#[cfg(test)]
thread_local! { static FORCE_BACKEND_SHADER_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

impl GpuPipeline {
    /// # Safety
    /// The context must be current and `load_gl` must have run.
    #[cfg(test)]
    pub unsafe fn new(gles: bool) -> Result<Self> {
        Self::with_profile(gles, RenderProfile::from_env())
    }

    pub unsafe fn with_profile(gles: bool, profile: RenderProfile) -> Result<Self> {
        match Self::build(gles, profile) {
            Ok(pipeline) => Ok(pipeline),
            Err(error) if profile != RenderProfile::Reference => {
                eprintln!("render profile {}: backend unavailable ({error}); using reference GPU mapping", profile.name());
                let mut pipeline = Self::build(gles, RenderProfile::Reference)?;
                pipeline.profile = profile;
                pipeline.initialization_fallback = Some("backend_initialization_failed");
                Ok(pipeline)
            }
            Err(error) => Err(error),
        }
    }

    unsafe fn build(gles: bool, profile: RenderProfile) -> Result<Self> {
        let header = if gles {
            "#version 300 es\nprecision highp float;\nprecision highp int;\n"
        } else {
            "#version 330 core\n"
        };
        let clipped_cells = profile == RenderProfile::Clipped;
        let instanced_cells = clipped_cells;
        let axis_requested = profile == RenderProfile::Axis;
        let fragment=if instanced_cells{Some(crate::gpu_cell_quads::fragment(FRAGMENT))}else{axis_requested.then(||crate::gpu_axis_lookup::fragment(FRAGMENT))};
        #[cfg(test)]
        let fragment=if FORCE_BACKEND_SHADER_FAILURE.with(|fail|fail.get()) && profile!=RenderProfile::Reference {Some("deliberately invalid GLSL for fallback gate".to_string())}else{fragment};
        let vs = compile(gl::VERTEX_SHADER, header, if instanced_cells{crate::gpu_cell_quads::VERTEX}else{VERTEX})?;
        let fs = match compile(gl::FRAGMENT_SHADER, header, fragment.as_deref().unwrap_or(FRAGMENT)) {
            Ok(fs) => fs, Err(error) => { gl::DeleteShader(vs); return Err(error); }
        };
        let program = gl::CreateProgram();
        gl::AttachShader(program, vs);
        gl::AttachShader(program, fs);
        gl::LinkProgram(program);
        gl::DeleteShader(vs);
        gl::DeleteShader(fs);
        let mut ok = 0;
        gl::GetProgramiv(program, gl::LINK_STATUS, &mut ok);
        if ok == 0 {
            gl::DeleteProgram(program);
            return Err(anyhow!("shader program failed to link"));
        }
        let loc = |name: &str| {
            let name = CString::new(name).unwrap();
            gl::GetUniformLocation(program, name.as_ptr())
        };
        gl::UseProgram(program);
        gl::Uniform1i(loc("u_fg"), 0);
        gl::Uniform1i(loc("u_bg"), 1);
        gl::Uniform1i(loc("u_atlas"), 2);
        let mut vao = 0;
        gl::GenVertexArrays(1, &mut vao);
        let axis = if axis_requested {
            match crate::gpu_axis_lookup::AxisLookup::new(program) {
                Ok(axis) => Some(axis),
                Err(error) => { gl::DeleteVertexArrays(1, &vao); gl::DeleteProgram(program); return Err(anyhow!(error)); }
            }
        } else { None };
        Ok(Self {
            owner_context: eglGetCurrentContext(),
            profile, backend: profile, initialization_fallback: None, draw_fallback: None,
            axis,
            timer:None, timer_events:vec![],
            program,
            vao,
            fg_tex: new_texture(),
            bg_tex: new_texture(),
            atlas_tex: new_texture(),
            atlas_size: (0, 0),
            grid: (0, 0),
            u_size: loc("u_size"),
            u_grid: loc("u_grid"),
            u_cell: loc("u_cell"),
            u_atlas_cols: loc("u_atlas_cols"),
            u_opaque: loc("u_opaque"),
            cell_upload_cache: None,
            last_cell_upload_bytes: [0;2],
            instanced_cells,
            u_cells_mode: loc("u_cells_mode"),
            u_cell_range: loc("u_cell_range"),
            clipped_cells,
            last_draw_totals: [0;2],
            last_draw_work: [0;3],
            gles,
            bg_tex_zero: false,
            horizon: HorizonState::Untried,
            horizon_frame: None,
            last_horizon_cells: 0,
        })
    }

    /// Compile the Event Horizon programs on first use; true once they run.
    /// A failure is final: the scene keeps its CPU ray trace.
    ///
    /// # Safety
    /// The pipeline's context must be current.
    pub unsafe fn ensure_horizon(&mut self) -> bool {
        if let HorizonState::Untried = self.horizon {
            self.horizon = match HorizonGl::new(self.gles) {
                Ok(h) => HorizonState::Ready(h),
                Err(error) => {
                    eprintln!("event horizon shader unavailable ({error}); tracing on the CPU");
                    while gl::GetError() != gl::NO_ERROR {}
                    HorizonState::Failed
                }
            };
        }
        matches!(self.horizon, HorizonState::Ready(_))
    }

    pub fn horizon_ready(&self) -> bool {
        matches!(self.horizon, HorizonState::Ready(_))
    }

    /// The disk the next draws trace and composite; `None` for none.
    pub fn set_horizon_frame(&mut self, frame: Option<crate::horizon_gpu::HorizonGpuFrame>) {
        self.horizon_frame = frame;
    }

    pub fn last_horizon_cells(&self) -> u64 {
        self.last_horizon_cells
    }

    pub fn profile_status(&self, grid: &GpuGrid) -> serde_json::Value {
        let fallback = self.initialization_fallback.or(self.draw_fallback);
        serde_json::json!({
            "profile": self.profile.name(),
            "cache": if grid.slot_cache.is_some() { "glyph-slot-256" } else { "none" },
            "cache_payload_bytes": grid.glyph_slot_cache_status().unwrap_or(0),
            "backend": if fallback.is_some() { "reference" } else { self.backend.name() },
            "fallback": fallback,
        })
    }
    pub fn axis_status(&self)->Option<serde_json::Value>{self.axis.as_ref().map(|a|serde_json::json!({"active":a.active,"uploaded_bytes":a.upload_bytes,"rebuild_axes":a.rebuilds,"payload_bytes":a.payload_bytes(),"resize_cpu_ns":a.resize_cpu_ns,"resize_wall_ns":a.resize_wall_ns}))}
    pub unsafe fn enable_timing(&mut self){
        match crate::gpu_timer::Timer::new(){Ok(timer)=>self.timer=Some(timer),Err(reason)=>self.timer_events.push(serde_json::json!({"event":"gpu_timer_unavailable","reason":reason}))}
    }
    pub fn timing_frame(&self)->Option<u64>{self.timer.as_ref().and_then(|t|t.frame())}
    pub fn take_timing_events(&mut self)->Vec<serde_json::Value>{let mut events=std::mem::take(&mut self.timer_events);if let Some(t)=self.timer.as_mut(){events.extend(t.take_events())}events}
    pub unsafe fn finish_timing(&mut self)->Vec<serde_json::Value>{if let Some(t)=self.timer.take(){self.timer_events.extend(t.finish())}self.take_timing_events()}

    pub fn last_cell_upload_bytes(&self)->[usize;2] {self.last_cell_upload_bytes}
    // vertices por instancia, instancias por draw, llamadas realmente emitidas.
    pub fn last_draw_work(&self)->[u64;3] {self.last_draw_work}
    pub fn clipped_cells(&self)->bool {self.clipped_cells}
    pub fn last_draw_totals(&self)->[u64;2] {self.last_draw_totals}
    unsafe fn draw_cells(&mut self,instances:Option<i32>) {
        if instances==Some(0) {return;}
        if let Some(count)=instances {gl::DrawArraysInstanced(gl::TRIANGLES,0,6,count);}
        else {gl::DrawArrays(gl::TRIANGLES,0,3);}
        self.last_draw_work=instances.map(|n|[6,n as u64,self.last_draw_work[2]]).unwrap_or([3,1,self.last_draw_work[2]]);
        self.last_draw_work[2]+=1;
        self.last_draw_totals[0]+=1;
        self.last_draw_totals[1]+=instances.map(|n|6*n as u64).unwrap_or(3);
    }
    /// Select per-cell quads or the fullscreen triangle for the next draw,
    /// touching the uniform only when the mode changes.
    unsafe fn set_cells_mode(&mut self,mode:&mut Option<bool>,quads:bool) {
        if *mode!=Some(quads) {
            gl::Uniform1i(self.u_cells_mode,quads as i32);
            *mode=Some(quads);
        }
    }

    /// Upload changed state and shade `clip` (top-left based framebuffer
    /// pixels), or everything when `None`; the rest keeps its previous content.
    ///
    /// # Safety
    /// The pipeline's context must be current.
    pub unsafe fn draw(&mut self, grid: &mut GpuGrid, upload_cells: bool, opaque: bool, clip: Option<&[[i32; 4]]>) {
        if let Some(timer)=self.timer.as_mut(){timer.begin();}
        self.last_cell_upload_bytes=[0;2];
        let atlas_was_reset=grid.atlas_reset;
        gl::PixelStorei(gl::UNPACK_ALIGNMENT, 1);
        let (cols, rows) = (grid.cols as i32, grid.rows as i32);
        if grid.atlas_reset {
            grid.atlas_reset = false;
            let size = (grid.atlas_cols * grid.cell_w, grid.atlas_rows * grid.cell_h);
            gl::BindTexture(gl::TEXTURE_2D, self.atlas_tex);
            gl::TexImage2D(gl::TEXTURE_2D, 0, gl::R8 as i32, size.0, size.1, 0,
                gl::RED, gl::UNSIGNED_BYTE, std::ptr::null());
            self.atlas_size = size;
        }
        if !grid.pending_masks.is_empty() {
            gl::BindTexture(gl::TEXTURE_2D, self.atlas_tex);
            for (slot, mask) in grid.pending_masks.drain(..) {
                let slot = slot as i32;
                let x = (slot % grid.atlas_cols) * grid.cell_w;
                let y = (slot / grid.atlas_cols) * grid.cell_h;
                gl::TexSubImage2D(gl::TEXTURE_2D, 0, x, y, grid.cell_w, grid.cell_h,
                    gl::RED, gl::UNSIGNED_BYTE, mask.as_ptr() as *const c_void);
            }
        }
        let resized = self.grid != (cols, rows);
        if resized || upload_cells {
            let sent=self.cell_upload_cache.as_ref()
                .map(|cache|cache.plan((cols,rows),&grid.fg,&grid.bg,resized||atlas_was_reset))
                .unwrap_or([true,true]);
            // Only the rows that changed since the last upload: the texture
            // already holds every other row (an effect without backgrounds
            // never sends its bg plane again).
            let incremental = grid.upload_rows.is_some() && !resized && !grid.unsynced && self.cell_upload_cache.is_none();
            let spans = match grid.upload_rows {
                Some(spans) if incremental => spans,
                _ => [(0, rows as usize); 2],
            };
            let row_bytes = cols as usize * 4;
            for index in 0..2 {
                if !sent[index] {continue;}
                // Rows hidden under opaque windows wait until they show.
                let (first, end) = if incremental { grid.plan_upload(index, spans[index]) } else { spans[index] };
                if first >= end {continue;}
                let whole = (first, end) == (0, rows as usize);
                if index == 1 && !resized && !grid.bg_used && self.bg_tex_zero {
                    // A zero plane over a zero texture: nothing to send.
                    continue;
                }
                let (tex, data) = if index == 0 { (self.fg_tex, &grid.fg) } else { (self.bg_tex, &grid.bg) };
                let bytes = &data[first * row_bytes..end * row_bytes];
                self.last_cell_upload_bytes[index]=bytes.len();
                gl::BindTexture(gl::TEXTURE_2D, tex);
                if resized {
                    gl::TexImage2D(gl::TEXTURE_2D, 0, gl::RGBA8 as i32, cols, rows, 0,
                        gl::RGBA, gl::UNSIGNED_BYTE, bytes.as_ptr() as *const c_void);
                } else {
                    gl::TexSubImage2D(gl::TEXTURE_2D, 0, 0, first as i32, cols, (end - first) as i32,
                        gl::RGBA, gl::UNSIGNED_BYTE, bytes.as_ptr() as *const c_void);
                }
                if index == 1 {
                    self.bg_tex_zero = !grid.bg_used && (whole || self.bg_tex_zero);
                }
            }
            if !incremental && sent == [true, true] {
                grid.clear_stale();
            }
            if let Some(cache)=self.cell_upload_cache.as_mut() {
                cache.commit((cols,rows),&grid.fg,&grid.bg,sent);
            }
            // The textures now hold this fill. If damage_tiles has not seen it,
            // its snapshot is older than the textures: send everything next time.
            grid.upload_rows = (!grid.unsynced).then_some([NO_ROWS; 2]);
            self.grid = (cols, rows);
        }
        if let Some(axis)=self.axis.as_mut(){axis.ensure(grid.width,grid.height,cols,rows);}
        if let Some(timer)=self.timer.as_mut(){timer.after_upload();}
        gl::Disable(gl::BLEND);
        self.last_horizon_cells = 0;
        let horizon = self.horizon_frame.filter(|f| {
            f.has_disk() && (f.cols as i32, f.rows as i32) == (cols, rows) && grid.ramp.is_some()
        });
        if let (Some(frame), true) = (horizon, self.horizon_ready()) {
            self.draw_horizon(grid, opaque, clip, &frame);
            if let Some(timer)=self.timer.as_mut(){timer.end();}
            return;
        }
        gl::UseProgram(self.program);
        gl::Uniform2f(self.u_size, grid.width as f32, grid.height as f32);
        gl::Uniform2f(self.u_grid, cols as f32, rows as f32);
        gl::Uniform2f(self.u_cell, grid.cell_w as f32, grid.cell_h as f32);
        gl::Uniform1i(self.u_atlas_cols, grid.atlas_cols);
        gl::Uniform1i(self.u_opaque, opaque as i32);
        self.draw_fallback = None;
        let instances=if self.instanced_cells {
            let count=crate::gpu_cell_quads::instance_count(cols,rows,grid.width,grid.height);
            if count.is_none() { self.draw_fallback = Some("unsafe_cell_geometry"); }
            count
        } else {None};
        // u_cells_mode as last set in this draw; None = not yet.
        let mut mode=None;
        self.last_draw_totals=[0;2];
        self.last_draw_work=[3,1,0];
        for (unit, tex) in [(0, self.fg_tex), (1, self.bg_tex), (2, self.atlas_tex)] {
            gl::ActiveTexture(gl::TEXTURE0 + unit);
            gl::BindTexture(gl::TEXTURE_2D, tex);
        }
        if let Some(axis)=self.axis.as_ref(){axis.bind();if !axis.active {self.draw_fallback=Some(axis.fallback_reason().unwrap_or("axis_limits"));}}
        gl::BindVertexArray(self.vao);
        match clip {
            Some(rects) => {
                gl::Enable(gl::SCISSOR_TEST);
                for r in rects {
                    // Scissor boxes have a bottom-left origin.
                    gl::Scissor(r[0], grid.height - r[1] - r[3], r[2], r[3]);
                    let count=if self.clipped_cells && instances.is_some() {
                        let range=crate::gpu_cell_quads::clipped_range(cols,rows,grid.width,grid.height,*r).unwrap();
                        let count=range[2]*range[3];
                        if count==0 {continue;}
                        // A large clip draws its pixels from the fullscreen
                        // triangle under this scissor: the same reference
                        // mapping, without one quad per cell.
                        if crate::gpu_cell_quads::use_instances(Some(count)) {
                            gl::Uniform4i(self.u_cell_range,range[0],range[1],range[2],range[3]);
                            Some(count)
                        } else {None}
                    } else {instances.filter(|n|crate::gpu_cell_quads::use_instances(Some(*n)))};
                    if self.instanced_cells {self.set_cells_mode(&mut mode,count.is_some());}
                    self.draw_cells(count);
                }
                gl::Disable(gl::SCISSOR_TEST);
            }
            // A whole-surface draw is a dense redraw: always the triangle.
            None => {
                if self.instanced_cells {self.set_cells_mode(&mut mode,false);}
                if opaque && viewport_is(grid.width, grid.height) {invalidate_color(self.gles);}
                self.draw_cells(None);
            }
        }
        gl::BindVertexArray(0);
        gl::ActiveTexture(gl::TEXTURE0);
        if let Some(timer)=self.timer.as_mut(){timer.end();}
    }
}

impl GpuPipeline {
    /// Pass 1 ray traces the disk once per visible cell of its rectangle into
    /// the disk texture; pass 2 shades `clip` (or everything) from the cell
    /// textures with the resolved disk cells composited over them.
    unsafe fn draw_horizon(&mut self, grid: &mut GpuGrid, opaque: bool, clip: Option<&[[i32; 4]]>, frame: &crate::horizon_gpu::HorizonGpuFrame) {
        let (cols, rows) = (grid.cols as i32, grid.rows as i32);
        let Some(slots) = grid.ramp else { return };
        let HorizonState::Ready(h) = &mut self.horizon else { return };
        let [bx0, by0, bx1, by1] = frame.disk_bounds;
        let bounds = [bx0.max(0) as usize, by0.max(0) as usize, (bx1.max(-1) + 1).min(cols) as usize, (by1.max(-1) + 1).min(rows) as usize];
        // Pass-1 cells: the disk rectangle, limited to what this draw shows.
        let mut regions = [[0usize; 4]; 16];
        let mut count = 0;
        let mut add = |c: [usize; 4]| {
            let r = [c[0].max(bounds[0]), c[1].max(bounds[1]), c[2].min(bounds[2]), c[3].min(bounds[3])];
            if r[0] < r[2] && r[1] < r[3] && count < regions.len() {
                regions[count] = r;
                count += 1;
            }
        };
        match clip {
            None => add([0, 0, cols as usize, rows as usize]),
            Some(rects) if rects.len() <= 16 => for r in rects { if let Some(c) = grid.cells_covering(*r) { add(c); } },
            Some(rects) => {
                if let Some(c) = rects.iter().filter_map(|r| grid.cells_covering(*r)).reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]) { add(c); }
            }
        }
        for unit_tex in [(0, self.fg_tex), (1, self.bg_tex), (2, self.atlas_tex), (3, h.disk_tex)] {
            gl::ActiveTexture(gl::TEXTURE0 + unit_tex.0);
            gl::BindTexture(gl::TEXTURE_2D, unit_tex.1);
        }
        gl::BindVertexArray(self.vao);
        if count > 0 {
            let mut prev_fb = 0;
            gl::GetIntegerv(gl::DRAW_FRAMEBUFFER_BINDING, &mut prev_fb);
            let mut viewport = [0i32; 4];
            gl::GetIntegerv(gl::VIEWPORT, viewport.as_mut_ptr());
            gl::ActiveTexture(gl::TEXTURE3);
            let target = h.ensure_target(cols, rows);
            gl::BindTexture(gl::TEXTURE_2D, 0);
            gl::BindFramebuffer(gl::FRAMEBUFFER, h.fbo);
            if target {
                // Every disk cell pass 2 reads is written below: the old
                // contents never need to reach tile memory.
                invalidate_color(self.gles);
                gl::Viewport(0, 0, cols, rows);
                gl::UseProgram(h.disk_program);
                let v3 = |loc, v: [f32; 3]| gl::Uniform3f(loc, v[0], v[1], v[2]);
                v3(h.d_cam_pos, frame.cam_pos);
                v3(h.d_cam_right, frame.cam_right);
                v3(h.d_cam_up, frame.cam_up);
                v3(h.d_cam_fwd, frame.cam_fwd);
                gl::Uniform4f(h.d_cam, frame.cam_f, frame.cam_cx, frame.cam_cy, frame.aspect);
                gl::Uniform4f(h.d_params, frame.hd, frame.time, frame.glow, frame.treble * 0.3 + frame.gulp * 0.6);
                let spots = (frame.spot_count as usize).min(crate::horizon_gpu::MAX_SPOTS);
                gl::Uniform1i(h.d_spot_count, spots as i32);
                if spots > 0 {
                    gl::Uniform4fv(h.d_spots, spots as i32, frame.spots.as_ptr() as *const f32);
                }
                gl::Enable(gl::SCISSOR_TEST);
                for r in &regions[..count] {
                    // Texel row y is cell row y: no flip in this target.
                    gl::Scissor(r[0] as i32, r[1] as i32, (r[2] - r[0]) as i32, (r[3] - r[1]) as i32);
                    gl::DrawArrays(gl::TRIANGLES, 0, 3);
                    self.last_horizon_cells += ((r[2] - r[0]) * (r[3] - r[1])) as u64;
                }
                gl::Disable(gl::SCISSOR_TEST);
            }
            gl::BindFramebuffer(gl::FRAMEBUFFER, prev_fb as u32);
            gl::Viewport(viewport[0], viewport[1], viewport[2], viewport[3]);
            gl::ActiveTexture(gl::TEXTURE3);
            gl::BindTexture(gl::TEXTURE_2D, h.disk_tex);
            if !target {
                // No target: pass 2 shows the sparse cells alone.
                count = 0;
            }
        }
        gl::UseProgram(h.composite_program);
        gl::Uniform2f(h.c_size, grid.width as f32, grid.height as f32);
        gl::Uniform2f(h.c_grid, cols as f32, rows as f32);
        gl::Uniform2f(h.c_cell, grid.cell_w as f32, grid.cell_h as f32);
        gl::Uniform1i(h.c_atlas_cols, grid.atlas_cols);
        gl::Uniform1i(h.c_opaque, opaque as i32);
        // No traced cell: an empty rectangle the shader never matches.
        let hb = if count > 0 { [bounds[0] as i32, bounds[1] as i32, bounds[2] as i32 - 1, bounds[3] as i32 - 1] } else { [1, 1, 0, 0] };
        gl::Uniform4i(h.c_hbounds, hb[0], hb[1], hb[2], hb[3]);
        let slots = slots.map(|s| s as i32);
        gl::Uniform1iv(h.c_ramp_slots, 10, slots.as_ptr());
        self.last_draw_totals = [0; 2];
        self.last_draw_work = [3, 1, 0];
        match clip {
            Some(rects) => {
                gl::Enable(gl::SCISSOR_TEST);
                for r in rects {
                    gl::Scissor(r[0], grid.height - r[1] - r[3], r[2], r[3]);
                    gl::DrawArrays(gl::TRIANGLES, 0, 3);
                    self.last_draw_work[2] += 1;
                    self.last_draw_totals[0] += 1;
                    self.last_draw_totals[1] += 3;
                }
                gl::Disable(gl::SCISSOR_TEST);
            }
            None => {
                if opaque && viewport_is(grid.width, grid.height) { invalidate_color(self.gles); }
                gl::DrawArrays(gl::TRIANGLES, 0, 3);
                    self.last_draw_work[2] += 1;
                    self.last_draw_totals[0] += 1;
                    self.last_draw_totals[1] += 3;
            }
        }
        gl::BindVertexArray(0);
        gl::ActiveTexture(gl::TEXTURE0);
    }
}

impl Drop for GpuPipeline {
    fn drop(&mut self) { unsafe {
        // GL identifiers belong to the captured context. If it is no longer
        // current, its destruction owns reclamation; never delete in a stranger.
        if self.owner_context.is_null() || eglGetCurrentContext() != self.owner_context { return; }
        if let Some(timer) = self.timer.take() { let _ = timer.finish(); }
        let mut current = 0; gl::GetIntegerv(gl::CURRENT_PROGRAM, &mut current);
        if current as u32 == self.program { gl::UseProgram(0); }
        if let Some(axis) = self.axis.as_mut() { axis.release_current(); }
        if let HorizonState::Ready(h) = &mut self.horizon {
            let mut current = 0; gl::GetIntegerv(gl::CURRENT_PROGRAM, &mut current);
            if current as u32 == h.disk_program || current as u32 == h.composite_program { gl::UseProgram(0); }
            h.release();
        }
        gl::DeleteTextures(3, [self.fg_tex, self.bg_tex, self.atlas_tex].as_ptr());
        gl::DeleteVertexArrays(1, &self.vao);
        gl::DeleteProgram(self.program);
    }}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid_with(cells: &[(usize, usize)]) -> GpuGrid {
        let mut grid = GpuGrid::new(40, 20, 8.0);
        grid.width = 400;
        grid.height = 200;
        grid.force_full = false;
        grid.prev_fg = vec![0; 40 * 20 * 4];
        grid.prev_bg = vec![0; 40 * 20 * 4];
        for &(x, y) in cells {
            grid.fg[(y * 40 + x) * 4] = 255;
            grid.written.push(((y * 40 + x) as u32, ((y / TILE_H) * 5 + x / TILE_W) as u32));
        }
        grid
    }

    #[test]
    fn swapped_planes_and_listed_cells_diff_like_the_whole_grid() {
        let (cols, rows) = (61, 23);
        let profile = crate::render_profile::RenderProfile::Reference;
        let (mut a, mut b) = (GpuGrid::with_profile(cols, rows, 8., profile), GpuGrid::with_profile(cols, rows, 8., profile));
        a.set_size(244, 184, 1.);
        b.set_size(244, 184, 1.);
        let mut seed = 0x1234_5678u32;
        let mut next = move |n: u32| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) % n
        };
        // What the planes were at the last damage, as the old copy kept them.
        let mut prev: Option<(Vec<u8>, Vec<u8>)> = None;
        for step in 0..3000 {
            if next(30) == 0 {
                // A resize damages everything.
                let size = [(244, 184), (250, 190)][next(2) as usize];
                a.set_size(size.0, size.1, 1.);
                b.set_size(size.0, size.1, 1.);
            }
            // Some steps skip the fill (damage twice in a row) or the
            // damage (fill twice in a row).
            if next(7) != 0 {
                let count = [0, 1, 5, 40, 300, cols * rows][next(6) as usize];
                let cells: Vec<DirectCell> = (0..count)
                    .map(|_| DirectCell {
                        x: next(cols as u32 + 2) as usize,
                        y: next(rows as u32 + 1) as usize,
                        ch: [' ', ' ', 'A', '·', '█'][next(5) as usize],
                        color: (next(3) as u8 * 100, next(2) as u8, 7),
                        background: (next(4) == 0).then_some((1, next(2) as u8, 3)),
                        attrs: [0, 0, 1, 4][next(4) as usize],
                    })
                    .collect();
                a.fill(&cells).unwrap();
                // A grid that never swaps in its older planes.
                b.prev_pending = false;
                b.fill(&cells).unwrap();
                assert!(a.fg == b.fg && a.bg == b.bg, "step {step}");
            }
            if next(4) != 0 {
                let full = a.force_full || prev.is_none();
                let want = if full {
                    None
                } else {
                    let (pf, pb) = prev.as_ref().unwrap();
                    Some(GpuGrid::damage_tiles_reference(cols, rows, (&a.fg, &a.bg), (pf, pb)))
                };
                assert_eq!(a.damage_tiles(), want, "step {step}");
                prev = Some((a.fg.clone(), a.bg.clone()));
            }
        }
    }

    #[test]
    fn sparse_and_dense_damage_and_uploads_match_listed_frames() {
        let (cols, rows) = (61, 23);
        let profile = RenderProfile::Reference;
        let mut adaptive = GpuGrid::with_profile(cols, rows, 8., profile);
        let mut listed = GpuGrid::with_profile(cols, rows, 8., profile);
        listed.listed_only = true;
        for g in [&mut adaptive, &mut listed] { g.set_size(244, 184, 1.); }
        for frame in 0..240usize {
            let count = [0, 4, 200, cols * rows / 4, cols * rows][frame % 5];
            let cells: Vec<_> = (0..count).map(|i| DirectCell {
                x: (i * 7 + frame) % cols, y: (i * 3 + frame) % rows,
                ch: ' ', color: ((i + frame) as u8, 0, 0),
                background: (i % 3 == 0).then_some((0, frame as u8, 7)), attrs: 0,
            }).collect();
            for g in [&mut adaptive, &mut listed] {
                // Simulate the previous upload, then sometimes accumulate
                // several fills/damage reports before the next one.
                if frame % 4 == 0 { g.upload_rows = Some([NO_ROWS; 2]); }
                g.fill(&cells).unwrap();
            }
            assert_eq!(adaptive.cell_planes(), listed.cell_planes());
            assert_eq!(adaptive.damage_tiles(), listed.damage_tiles(), "frame {frame}");
            assert_eq!(adaptive.upload_rows, listed.upload_rows, "frame {frame}");
            // Repeated damage must leave both kinds of history coherent.
            assert_eq!(adaptive.damage_tiles(), listed.damage_tiles());
        }
    }

    #[test]
    #[ignore = "deterministic dense versus listed CPU fill/damage cost; not a runtime power measurement"]
    fn adaptive_damage_cpu_cost() {
        use std::time::{Duration, Instant};
        for (cols, rows) in [(237, 61), (304, 72), (936, 279)] {
            for percent in [3, 10, 25, 50, 75, 100] {
                let count = cols * rows * percent / 100;
                let mut cells: Vec<_> = (0..count).map(|i| DirectCell {
                    x: i % cols, y: i / cols, ch: ' ', color: (1, 2, 3),
                    background: None, attrs: 0,
                }).collect();
                let mut grids = [GpuGrid::with_profile(cols, rows, 8., RenderProfile::Reference), GpuGrid::with_profile(cols, rows, 8., RenderProfile::Reference)];
                grids[0].listed_only = true;
                for g in &mut grids { g.set_size(cols as i32 * 4, rows as i32 * 8, 1.); g.fill(&cells).unwrap(); g.damage_tiles(); }
                let mut cost = [[Duration::ZERO; 2]; 2];
                for frame in 0..400usize {
                    // Half the rows keep their previous colors: exact damage
                    // must still distinguish static dense pixels from moving.
                    for cell in &mut cells {
                        if cell.y % 2 == 0 { cell.color.0 = (frame * 3) as u8; }
                    }
                    for j in [frame % 2, 1 - frame % 2] {
                        let start = Instant::now(); grids[j].fill(&cells).unwrap();
                        let fill = start.elapsed(); let start = Instant::now();
                        std::hint::black_box(grids[j].damage_tiles());
                        if frame > 20 { cost[j][0] += fill; cost[j][1] += start.elapsed(); }
                    }
                    assert_eq!(grids[0].cell_planes(), grids[1].cell_planes());
                }
                for (kind, c) in ["listed", "adaptive"].into_iter().zip(cost) {
                    eprintln!("ADAPTIVE {cols}x{rows} density={percent}% {kind} fill={:.2}us damage={:.2}us total={:.2}us", c[0].as_secs_f64()*1e6/379.,c[1].as_secs_f64()*1e6/379.,(c[0]+c[1]).as_secs_f64()*1e6/379.);
                }
            }
        }
    }

    #[test]
    #[ignore = "paired CPU grid costs of exact real scene frames; not a physical runtime measurement"]
    fn adaptive_scene_grid_cpu_cost() {
        use crate::neon_scenes::{Scene, Style};
        use crate::interactive_matrix::Sound;
        use std::time::{Duration, Instant};
        for (cols, rows) in [(304, 72), (936, 279)] {
            for name in ["neon-city", "circuit-run", "sand-clock-dunes", "sand-clock-galaxy"] {
                let mut scene = Scene::new(Style::parse(name).unwrap());
                let mut cells = vec![];
                let mut grids = [GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped), GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped)];
                grids[0].listed_only = true;
                for g in &mut grids { g.set_size(cols as i32 * 4, rows as i32 * 8, 1.); }
                let mut cost = [[Duration::ZERO; 2]; 2]; let mut count = 0usize;
                for frame in 0..180usize {
                    let level = if frame < 90 { 0. } else { 0.3 };
                    scene.step(0.05, Some((0.4, 0.5)), Sound { bass: level, treble: level * 0.7 });
                    scene.draw(cols, rows, 2.17, &mut cells);
                    let mut reports = [None, None];
                    for j in [frame % 2, 1 - frame % 2] {
                        let start = Instant::now(); grids[j].fill(&cells).unwrap();
                        let fill = start.elapsed(); let start = Instant::now();
                        reports[j] = grids[j].damage_tiles();
                        if frame >= 30 { cost[j][0] += fill; cost[j][1] += start.elapsed(); }
                    }
                    assert_eq!(grids[0].cell_planes(), grids[1].cell_planes(), "{name} frame{frame}");
                    assert_eq!(reports[0], reports[1], "{name} frame{frame}");
                    assert_eq!(grids[0].upload_rows, grids[1].upload_rows, "{name} frame{frame}");
                    if frame >= 30 { count += cells.len(); }
                }
                for (kind, c) in ["listed", "adaptive"].into_iter().zip(cost) {
                    eprintln!("SCENE_GRID {name} {cols}x{rows} cells={} {kind} fill={:.2}us damage={:.2}us total={:.2}us", count/150, c[0].as_secs_f64()*1e6/150.,c[1].as_secs_f64()*1e6/150.,(c[0]+c[1]).as_secs_f64()*1e6/150.);
                }
            }
        }
    }

    /// The planes as the fill was written before bg tracking: both cleared
    /// whole, every listed cell writing its bg flags byte.
    fn reference_planes(grid: &mut GpuGrid, cells: &[DirectCell]) -> (Vec<u8>, Vec<u8>) {
        let (cols, rows) = (grid.cols, grid.rows);
        let (mut fg, mut bg) = (vec![0u8; cols * rows * 4], vec![0u8; cols * rows * 4]);
        for cell in cells.iter().filter(|c| c.x < cols && c.y < rows) {
            let i = (cell.y * cols + cell.x) * 4;
            let mut flags = 0u8;
            if let Some((r, g, b)) = cell.background {
                bg[i..i + 3].copy_from_slice(&[r, g, b]);
                flags |= 1;
            } else if let Some([hi, lo]) = crate::horizon_gpu::depth_bytes(cell.attrs) {
                bg[i..i + 2].copy_from_slice(&[hi, lo]);
            }
            let blank = cell.ch == ' ' && cell.attrs & (4 | 64) == 0;
            let slot = if !blank && cell.attrs & HIDDEN == 0 { grid.slots[&(cell.ch, cell.attrs & STYLE_BITS)] } else { 0 };
            let (r, g, b) = cell.color;
            fg[i..i + 4].copy_from_slice(&[r, g, b, (slot & 0xff) as u8]);
            bg[i + 3] = flags | (((slot >> 8) as u8) << 1);
        }
        (fg, bg)
    }

    #[test]
    fn skipping_an_unused_bg_plane_matches_clearing_it_every_frame() {
        let (cols, rows) = (37, 19);
        let mut grid = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Reference);
        grid.set_size(296, 152, 1.);
        let mut prev: Option<(Vec<u8>, Vec<u8>)> = None;
        let mut seed = 0x77u64;
        let mut next = move |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
        let mut used_then_unused = 0;
        for step in 0..1500 {
            // Long stretches without backgrounds after frames with them, dense
            // and sparse, duplicates, depth-tagged cells and hidden glyphs.
            let with_bg = (step / 40) % 3 == 0;
            let count = [0, 3, 60, cols * rows / 3, cols * rows][next(5) as usize];
            let cells: Vec<DirectCell> = (0..count).map(|_| DirectCell {
                x: next(cols as u64 + 1) as usize, y: next(rows as u64) as usize,
                ch: [' ', 'A', '·', '█'][next(4) as usize],
                color: (next(256) as u8, 1, 2),
                background: (with_bg && next(3) == 0).then_some((next(256) as u8, 0, 9)),
                attrs: [0, 1, HIDDEN, 4, 1 | crate::horizon_gpu::depth_attrs(next(70) as f32 * 0.9)][next(5) as usize],
            }).collect();
            let was_used = grid.bg_used;
            grid.fill(&cells).unwrap();
            if was_used && !grid.bg_used { used_then_unused += 1; }
            let want = reference_planes(&mut grid, &cells);
            assert!(grid.fg == want.0 && grid.bg == want.1, "step {step}");
            assert_eq!(grid.bg_used, grid.bg.iter().any(|b| *b != 0) || grid.bg_used && cells.iter().any(|c| c.background.is_some()), "step {step}");
            if !grid.bg_used { assert!(grid.bg.iter().all(|b| *b == 0), "step {step}: unused means zero"); }
            if next(3) != 0 {
                let tiles = grid.damage_tiles();
                if let Some((pf, pb)) = &prev {
                    assert_eq!(tiles, Some(GpuGrid::damage_tiles_reference(cols, rows, (&grid.fg, &grid.bg), (pf, pb))), "step {step}");
                }
                prev = Some((grid.fg.clone(), grid.bg.clone()));
            }
        }
        assert!(used_then_unused > 5);
    }

    /// The merge as it was, a new vector per tile row.
    fn reference_rects(grid: &GpuGrid, tiles: &[bool]) -> Vec<[i32; 4]> {
        let tx = grid.cols.div_ceil(TILE_W);
        let ty = grid.rows.div_ceil(TILE_H);
        let mut open: Vec<(usize, usize, usize, usize)> = Vec::new();
        let mut done = Vec::new();
        for row in 0..ty {
            let mut runs = Vec::new();
            let mut t = 0;
            while t < tx {
                if tiles.get(row * tx + t).copied().unwrap_or(false) {
                    let start = t;
                    while t < tx && tiles[row * tx + t] { t += 1; }
                    runs.push((start, t));
                } else { t += 1; }
            }
            let mut next = Vec::new();
            for (start, end) in runs {
                if let Some(i) = open.iter().position(|o| o.0 == start && o.1 == end && o.3 + 1 == row) {
                    let mut run = open.swap_remove(i);
                    run.3 = row;
                    next.push(run);
                } else { next.push((start, end, row, row)); }
            }
            done.append(&mut open);
            open = next;
        }
        done.append(&mut open);
        done.into_iter().map(|(s, e, r0, r1)| grid.cell_rect(s * TILE_W, r0 * TILE_H, e * TILE_W, (r1 + 1) * TILE_H)).collect()
    }

    #[test]
    fn reused_scratch_merges_tiles_exactly_as_before() {
        let mut seed = 0x1234u64;
        let mut next = move |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
        let mut out = vec![];
        for (cols, rows) in [(40, 20), (61, 23), (936, 279), (1, 1), (9, 5)] {
            let mut grid = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Reference);
            grid.width = cols as i32 * 4;
            grid.height = rows as i32 * 8;
            let n = cols.div_ceil(TILE_W) * rows.div_ceil(TILE_H);
            for density in [0, 1, 5, 30, 70, 100] {
                for _ in 0..20 {
                    let tiles: Vec<bool> = (0..n).map(|_| next(100) < density).collect();
                    grid.tiles_to_rects_into(&tiles, &mut out);
                    assert_eq!(out, reference_rects(&grid, &tiles));
                    assert_eq!(grid.tiles_to_rects(&tiles), out);
                    // A short list is read as far as it goes, never past it.
                    let short = &tiles[..n / 2];
                    let rects = grid.tiles_to_rects(short);
                    assert!(rects.len() <= out.len() + rows.div_ceil(TILE_H));
                }
            }
        }
    }

    #[test]
    fn damaged_cells_mark_exactly_their_tiles() {
        let mut grid = grid_with(&[]);
        let mut tiles = vec![false; 25];
        grid.damage_cells(&mut tiles, [9, 5, 17, 5]);
        let set: Vec<_> = tiles.iter().enumerate().filter(|t| *t.1).map(|t| t.0).collect();
        assert_eq!(set, vec![6, 7]);
        grid.damage_cells(&mut tiles, [-5, -5, -1, 3]);
        grid.damage_cells(&mut tiles, [40, 0, 50, 3]);
        grid.damage_cells(&mut tiles, [3, 2, 1, 2]);
        assert_eq!(tiles.iter().filter(|t| **t).count(), 2, "nothing off the grid or inverted");
        grid.damage_cells(&mut tiles, [-3, -3, 100, 100]);
        assert!(tiles.iter().all(|t| *t));
        grid.force_full = false;
        let _ = &mut grid;
    }

    #[test]
    fn covering_cells_hold_every_pixel_of_a_rectangle() {
        // Cell k spans pixels [floor(k * size / n), floor((k + 1) * size / n)).
        let cell_of = |p: i32, n: usize, size: i32| (0..n).find(|&k| p < ((k + 1) as i64 * size as i64 / n as i64) as i32).unwrap();
        let mut seed = 0x99u64;
        let mut next = move |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
        for (cols, rows, w, h) in [(40, 20, 400, 200), (237, 61, 2560, 1600), (936, 279, 3456, 2234), (7, 5, 13, 11)] {
            let mut grid = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Reference);
            grid.width = w;
            grid.height = h;
            for _ in 0..300 {
                let (x, y) = (next(w as u64) as i32, next(h as u64) as i32);
                let r = [x, y, 1 + next((w - x) as u64) as i32, 1 + next((h - y) as u64) as i32];
                let c = grid.cells_covering(r).unwrap();
                for (px, py) in [(r[0], r[1]), (r[0] + r[2] - 1, r[1] + r[3] - 1), (r[0] + r[2] / 2, r[1])] {
                    let (cx, cy) = (cell_of(px, cols, w), cell_of(py, rows, h));
                    assert!(cx >= c[0] && cx < c[2] && cy >= c[1] && cy < c[3], "{r:?} pixel {px},{py} cell {cx},{cy} not in {c:?}");
                }
                let (lo, hi) = grid.rows_covering(&[r]).unwrap();
                assert_eq!((lo, hi), (c[1], c[3]));
            }
            assert_eq!(grid.cells_covering([0, 0, 0, 5]), None);
            assert_eq!(grid.rows_covering(&[]), None);
        }
    }

    #[test]
    fn row_limited_uploads_keep_every_shown_row_exact_and_send_held_rows_later() {
        // A CPU model of the cell textures under `draw`'s upload rules.
        let (cols, rows) = (30, 40);
        let mut grid = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Reference);
        grid.set_size(300, 400, 1.);
        let mut tex: Option<[Vec<u8>; 2]> = None;
        let mut seed = 0x5eedu64;
        let mut next = move |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
        let (mut held, mut sent_rows, mut full_rows) = (0usize, 0usize, 0usize);
        for step in 0..3000 {
            let cells: Vec<DirectCell> = (0..[0, 2, 6, 200][next(4) as usize]).map(|_| DirectCell {
                x: next(cols as u64) as usize, y: next(rows as u64) as usize, ch: ' ',
                color: (next(256) as u8, 3, 4), background: (next(4) == 0).then_some((1, 2, 3)), attrs: 0,
            }).collect();
            grid.fill(&cells).unwrap();
            if next(5) != 0 { let _ = grid.damage_tiles(); }
            let limit = match next(6) {
                0 => None,
                1 => Some((0, rows)),
                _ => { let a = next(rows as u64) as usize; Some((a, (a + 1 + next(rows as u64) as usize).min(rows))) }
            };
            grid.set_upload_row_limit(limit);
            // `draw`'s upload decisions, without GL.
            let row = cols * 4;
            let incremental = grid.upload_rows.is_some() && tex.is_some() && !grid.unsynced;
            let spans = match grid.upload_rows { Some(s) if incremental => s, _ => [(0, rows); 2] };
            let t = tex.get_or_insert_with(|| [vec![0; cols * rows * 4], vec![0; cols * rows * 4]]);
            for index in 0..2 {
                let (first, end) = if incremental { grid.plan_upload(index, spans[index]) } else { spans[index] };
                if first >= end { continue; }
                let plane = if index == 0 { &grid.fg } else { &grid.bg };
                t[index][first * row..end * row].copy_from_slice(&plane[first * row..end * row]);
                sent_rows += end - first;
            }
            // What the same uploads sent before the limit existed.
            full_rows += spans.iter().map(|s| s.1.saturating_sub(s.0)).sum::<usize>();
            if !incremental { grid.clear_stale(); }
            grid.upload_rows = (!grid.unsynced).then_some([NO_ROWS; 2]);
            if grid.unsynced { continue; }
            let (lo, hi) = limit.unwrap_or((0, rows));
            for index in 0..2 {
                let plane = if index == 0 { &grid.fg } else { &grid.bg };
                for y in lo..hi {
                    assert_eq!(t[index][y * row..(y + 1) * row], plane[y * row..(y + 1) * row], "step {step} plane {index} row {y} limit {limit:?}");
                }
                if limit.is_none() { assert_eq!(&t[index], plane, "step {step}: no limit, all exact"); }
            }
            if grid.has_stale_rows() { held += 1; }
        }
        assert!(held > 100, "rows were held back {held} times");
        assert!(sent_rows * 10 < full_rows * 9, "{sent_rows} rows sent, {full_rows} without the limit");
    }

    #[test]
    fn unchanged_frame_has_no_damage() {
        let mut grid = grid_with(&[]);
        assert_eq!(grid.damage(), Some(vec![]));
    }

    #[test]
    fn first_frame_and_resize_are_full() {
        let mut grid = grid_with(&[(1, 1)]);
        grid.force_full = true;
        assert_eq!(grid.damage(), None);
    }

    #[test]
    fn a_changed_cell_damages_its_tile_only() {
        let mut grid = grid_with(&[(9, 5)]);
        // Tile (1, 1): cells x 8..16, y 4..8 -> pixels 80..160, 40..80.
        assert_eq!(grid.damage(), Some(vec![[80, 40, 80, 40]]));
    }

    #[test]
    fn stacked_tiles_merge_into_one_rectangle() {
        let mut grid = grid_with(&[(0, 0), (9, 0), (0, 5), (9, 5)]);
        assert_eq!(grid.damage(), Some(vec![[0, 0, 160, 80]]));
    }

    #[test]
    fn damage_follows_every_fill_and_repeat_calls_without_copying_planes() {
        // Glyph-free cells (blank or hidden) so no font is needed.
        let frame = |k: usize| -> Vec<DirectCell> {
            (0..120).map(|i| DirectCell {
                x: (i * 13 + k * 7) % 40, y: (i * 5 + k) % 20, ch: ' ',
                color: ((i * k) as u8, 2, 3),
                background: if (i + k) % 3 == 0 { Some((k as u8, 9, 9)) } else { None },
                attrs: if i % 4 == 0 { HIDDEN } else { 0 },
            }).collect()
        };
        let mut grid = GpuGrid::new(40, 20, 8.0);
        grid.set_size(400, 200, 1.0);
        let mut snapshot: Option<(Vec<u8>, Vec<u8>)> = None;
        let mut seed = 0x51u64;
        for step in 0..400 {
            seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
            if seed % 3 != 0 {
                grid.fill(&frame((seed >> 8) as usize % 5)).unwrap();
                continue;
            }
            let tiles = grid.damage_tiles();
            match snapshot.replace((grid.fg.clone(), grid.bg.clone())) {
                None => assert_eq!(tiles, None, "step {step}"),
                Some((fg, bg)) => {
                    let mut want = vec![false; 5 * 5];
                    for i in 0..40 * 20 {
                        if fg[i * 4..i * 4 + 4] != grid.fg[i * 4..i * 4 + 4] || bg[i * 4..i * 4 + 4] != grid.bg[i * 4..i * 4 + 4] {
                            want[(i / 40 / TILE_H) * 5 + (i % 40) / TILE_W] = true;
                        }
                    }
                    assert_eq!(tiles, Some(want), "step {step}");
                }
            }
        }
    }

    #[test]
    fn merged_rectangles_cover_every_changed_tile_exactly() {
        let mut tiles = vec![false; 5 * 5];
        for i in [0, 1, 6, 7, 12, 18, 24] {
            tiles[i] = true;
        }
        let grid = grid_with(&[]);
        let rects = grid.tiles_to_rects(&tiles);
        let mut covered = vec![false; 25];
        for r in &rects {
            for ty in (r[1] / 40) as usize..((r[1] + r[3]) / 40) as usize {
                for tx in (r[0] / 80) as usize..((r[0] + r[2]) / 80) as usize {
                    assert!(!covered[ty * 5 + tx], "overlap");
                    covered[ty * 5 + tx] = true;
                }
            }
        }
        assert_eq!(covered, tiles);
    }
}

#[cfg(test)]
mod coalesce_tests {
    use super::*;

    fn contains(outer: [i32; 4], inner: [i32; 4]) -> bool {
        inner[0] >= outer[0]
            && inner[1] >= outer[1]
            && inner[0] + inner[2] <= outer[0] + outer[2]
            && inner[1] + inner[3] <= outer[1] + outer[3]
    }

    #[test]
    fn few_rectangles_are_left_alone() {
        let mut rects = vec![[0, 0, 10, 10], [50, 50, 10, 10]];
        coalesce_rects(&mut rects, 2);
        assert_eq!(rects, vec![[0, 0, 10, 10], [50, 50, 10, 10]]);
    }

    #[test]
    fn merged_rectangles_cover_every_original() {
        let original: Vec<[i32; 4]> = (0..30).map(|i| [(i * 37) % 500, (i * 53) % 300, 8, 6]).collect();
        let mut rects = original.clone();
        coalesce_rects(&mut rects, 3);
        assert_eq!(rects.len(), 3);
        for r in &original {
            assert!(rects.iter().any(|m| contains(*m, *r)), "{r:?} uncovered");
        }
    }

    #[test]
    fn hundreds_of_tiles_merge_quickly_and_stay_covered() {
        // A dense scene on a 936x279 grid damages about 500 tiles a frame.
        let original: Vec<[i32; 4]> = (0..600).map(|i| [(i * 97) % 3400, (i * 61) % 2200, 30, 32]).collect();
        let mut rects = original.clone();
        let start = std::time::Instant::now();
        coalesce_rects(&mut rects, 2);
        assert!(start.elapsed() < std::time::Duration::from_millis(5), "{:?}", start.elapsed());
        assert_eq!(rects.len(), 2);
        for r in &original {
            assert!(rects.iter().any(|m| contains(*m, *r)), "{r:?} uncovered");
        }
    }

    #[test]
    fn nearby_rectangles_merge_before_distant_ones() {
        let mut rects = vec![[0, 0, 10, 10], [12, 0, 10, 10], [500, 400, 10, 10], [514, 400, 10, 10]];
        coalesce_rects(&mut rects, 2);
        rects.sort();
        assert_eq!(rects, vec![[0, 0, 22, 10], [500, 400, 24, 10]]);
    }

    #[test]
    fn a_single_bounding_box_is_the_floor() {
        let mut rects = vec![[0, 0, 1, 1], [99, 99, 1, 1]];
        coalesce_rects(&mut rects, 0);
        assert_eq!(rects, vec![[0, 0, 100, 100]]);
    }
}

#[cfg(test)]
#[path="gpu_equivalence_test.rs"]
mod equivalence_test;

#[cfg(test)]
#[path="glyph_slot_cache_probe.rs"]
mod glyph_slot_cache_probe;
