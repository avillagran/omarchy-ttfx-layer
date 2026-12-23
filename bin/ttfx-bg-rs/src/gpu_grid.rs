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
use std::ffi::{c_char, c_void, CString};

use anyhow::{anyhow, Result};
use pangocairo::cairo::{Context, Format, ImageSurface};
use pangocairo::pango;

use crate::DirectCell;
use crate::glyph_slot_cache::{FxBuildHasher, FxHashMap};
use crate::render_profile::RenderProfile;

const STYLE_BITS: u64 = 1 | 2 | 4 | 64;
const HIDDEN: u64 = 32;
const MAX_ATLAS_PX: i32 = 4096;
const MAX_ATLAS_COLS: i32 = 64;
const INITIAL_ATLAS_ROWS: i32 = 4;
const MAX_UPLOAD_BANDS: usize = 8;
const BAND_GAP_MERGE: usize = 4;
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
    /// Rows currently allocated in the GPU glyph atlas (starts at 4, doubles
    /// on demand up to `atlas_rows`).
    atlas_alloc_rows: i32,
    slots: FxHashMap<(char, u64), u16>,
    /// Epoch and count of producer `GlyphTable` entries synced at identity slots
    /// `1..=plane_synced_glyphs` for the dense `CellPlane` handoff path.
    plane_glyph_epoch: Option<u64>,
    plane_synced_glyphs: usize,
    /// Number of dirty tiles observed in the most recent `damage_tiles_into` call.
    last_dirty_tiles: usize,
    /// All rasterized glyph masks indexed by `slot - 1`, retained so vertical
    /// atlas growth can re-upload existing glyphs cleanly.
    atlas_masks: Vec<Vec<u8>>,
    pending_masks: Vec<(u16, Vec<u8>)>,
    atlas_reset: bool,
    atlas_grow: bool,
    fg: Vec<u8>,
    bg: Vec<u8>,
    prev_fg: Vec<u8>,
    prev_bg: Vec<u8>,
    /// Per-row 64-bit digests for `fg` and `prev_fg` when populated via
    /// `fill_from_plane` without overlay mutation.
    row_digests: Vec<u64>,
    prev_row_digests: Vec<u64>,
    row_digests_valid: bool,
    prev_row_digests_valid: bool,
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
    /// Whether `dirty_rows` accurately reflects every row changed since the
    /// last upload; `false` uploads both planes whole.
    dirty_rows_valid: bool,
    /// Per-row dirty bitmap for fg (0) and bg (1), enabling sparse multi-band
    /// uploads when only distant rows (e.g. top + bottom) changed.
    dirty_rows: [Vec<bool>; 2],
    dirty_any: [bool; 2],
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
    /// Pass-1 GPU scene glyph table to keep seeded in the atlas (bold).
    glyphs_wanted: &'static [char],
    /// Atlas slots for `glyphs_wanted`, valid for the planes last filled.
    glyph_slots: Vec<u16>,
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
        // A bounding box can swallow other rectangles whole: drop them now,
        // so the result never repeats damage it already covers.
        let (mut k, mut keep) = (0, i);
        while k < rects.len() {
            if k != keep && rect_contains(merged, rects[k]) {
                rects.swap_remove(k);
                if keep == rects.len() {
                    keep = k;
                }
            } else {
                k += 1;
            }
        }
    }
}

/// Whether `outer` covers every pixel of `inner` (both `[x, y, w, h]`).
fn rect_contains(outer: [i32; 4], inner: [i32; 4]) -> bool {
    inner[0] >= outer[0]
        && inner[1] >= outer[1]
        && inner[0] + inner[2] <= outer[0] + outer[2]
        && inner[1] + inner[3] <= outer[1] + outer[3]
}

/// Up to this many rectangles get an exact union area.
const UNION_EXACT_LIMIT: usize = 16;

/// Pixels covered by the union of `[x, y, w, h]` rectangles, counting overlaps
/// once. Exact (coordinate compression on the stack) for up to 16 rectangles;
/// past that, the summed area capped at the bounding box, which is still never
/// more than the pixels a draw or a compositor repaint can touch.
pub fn rects_union_area(rects: &[[i32; 4]]) -> i64 {
    let mut n = 0;
    let mut live = [[0i32; 4]; UNION_EXACT_LIMIT];
    for r in rects.iter().filter(|r| r[2] > 0 && r[3] > 0) {
        if n == UNION_EXACT_LIMIT {
            let bounds = rects.iter().copied().filter(|r| r[2] > 0 && r[3] > 0).reduce(rect_union).unwrap();
            let sum: i64 = rects.iter().filter(|r| r[2] > 0 && r[3] > 0).copied().map(rect_area).sum();
            return sum.min(rect_area(bounds));
        }
        live[n] = *r;
        n += 1;
    }
    let live = &live[..n];
    let mut xs = [0i32; 2 * UNION_EXACT_LIMIT];
    for (k, r) in live.iter().enumerate() {
        xs[2 * k] = r[0];
        xs[2 * k + 1] = r[0] + r[2];
    }
    let xs = &mut xs[..2 * n];
    xs.sort_unstable();
    let mut area = 0i64;
    for x in xs.windows(2) {
        let (x0, x1) = (x[0], x[1]);
        if x0 == x1 {
            continue;
        }
        // Vertical spans of the rectangles crossing this column strip.
        let mut spans = [(0i32, 0i32); UNION_EXACT_LIMIT];
        let mut m = 0;
        for r in live.iter().filter(|r| r[0] <= x0 && r[0] + r[2] >= x1) {
            spans[m] = (r[1], r[1] + r[3]);
            m += 1;
        }
        let spans = &mut spans[..m];
        spans.sort_unstable();
        let (mut covered, mut end) = (0i64, i32::MIN);
        for &(y0, y1) in spans.iter() {
            let start = y0.max(end);
            if y1 > start {
                covered += (y1 - start) as i64;
            }
            end = end.max(y1);
        }
        area += covered * (x1 - x0) as i64;
    }
    area
}

/// Up to this many rectangles are merged by the exact pairwise search.
const COALESCE_EXACT_LIMIT: usize = 32;
/// Larger sets are first folded into this many cells per axis.
const COALESCE_BUCKETS: usize = 4;

/// The four bytes of one cell in a plane, as one load.
#[inline]
fn word(plane: &[u8], i: usize) -> u32 {
    u32::from_ne_bytes(plane[i..i + 4].try_into().unwrap())
}

/// Word load for a lazily allocated bg plane (empty means all zeros).
#[inline]
fn bg_word(plane: &[u8], i: usize) -> u32 {
    if plane.is_empty() { 0 } else { word(plane, i) }
}

/// Slice equality for lazily allocated bg planes (empty means all zeros).
#[inline]
fn bg_slice_eq(a: &[u8], b: &[u8], span: std::ops::Range<usize>) -> bool {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => true,
        (false, false) => a[span.clone()] == b[span],
        (false, true) => a[span].iter().all(|&x| x == 0),
        (true, false) => b[span].iter().all(|&x| x == 0),
    }
}

/// Compare one 32-byte (8-cell) tile span as 4 x `u64` XOR-OR (zero libc calls,
/// auto-vectorizes cleanly on both NEON and SSE2).
#[inline]
fn tile_diff_32(a: &[u8], b: &[u8]) -> bool {
    let a0 = u64::from_ne_bytes(a[0..8].try_into().unwrap());
    let b0 = u64::from_ne_bytes(b[0..8].try_into().unwrap());
    let a1 = u64::from_ne_bytes(a[8..16].try_into().unwrap());
    let b1 = u64::from_ne_bytes(b[8..16].try_into().unwrap());
    let a2 = u64::from_ne_bytes(a[16..24].try_into().unwrap());
    let b2 = u64::from_ne_bytes(b[16..24].try_into().unwrap());
    let a3 = u64::from_ne_bytes(a[24..32].try_into().unwrap());
    let b3 = u64::from_ne_bytes(b[24..32].try_into().unwrap());
    ((a0 ^ b0) | (a1 ^ b1) | (a2 ^ b2) | (a3 ^ b3)) != 0
}

/// True if any byte in one 32-byte (8-cell) tile span is non-zero.
#[inline]
fn tile_nonzero_32(a: &[u8]) -> bool {
    let a0 = u64::from_ne_bytes(a[0..8].try_into().unwrap());
    let a1 = u64::from_ne_bytes(a[8..16].try_into().unwrap());
    let a2 = u64::from_ne_bytes(a[16..24].try_into().unwrap());
    let a3 = u64::from_ne_bytes(a[24..32].try_into().unwrap());
    (a0 | a1 | a2 | a3) != 0
}

/// Merge adjacent dirty row bands when gaps are tiny or band count exceeds `MAX_UPLOAD_BANDS`.
fn coalesce_row_bands(bands: &mut Vec<(usize, usize)>) {
    if bands.len() <= 1 {
        return;
    }
    // First fold tiny gaps (<= BAND_GAP_MERGE rows) in one linear pass.
    let mut write = 0;
    for read in 1..bands.len() {
        if bands[read].0 <= bands[write].1 + BAND_GAP_MERGE {
            bands[write].1 = bands[read].1;
        } else {
            write += 1;
            bands[write] = bands[read];
        }
    }
    bands.truncate(write + 1);
    // Bound GL TexSubImage2D call count by merging the smallest remaining gap.
    while bands.len() > MAX_UPLOAD_BANDS {
        let mut best_idx = 0;
        let mut best_gap = usize::MAX;
        for i in 0..bands.len() - 1 {
            let gap = bands[i + 1].0 - bands[i].1;
            if gap < best_gap {
                best_gap = gap;
                best_idx = i;
            }
        }
        bands[best_idx].1 = bands[best_idx + 1].1;
        bands.remove(best_idx + 1);
    }
}

pub fn rect_area(r: [i32; 4]) -> i64 {
    r[2] as i64 * r[3] as i64
}

fn join_rows(a: (usize, usize), b: (usize, usize)) -> (usize, usize) {
    (a.0.min(b.0), a.1.max(b.1))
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
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            width: 0,
            height: 0,
            font_size,
            device_font: font_size,
            cell_w: 1,
            cell_h: 1,
            atlas_cols: 1,
            atlas_rows: 1,
            atlas_alloc_rows: 1,
            slots: FxHashMap::with_hasher(FxBuildHasher),
            plane_glyph_epoch: None,
            plane_synced_glyphs: 0,
            last_dirty_tiles: 0,
            atlas_masks: Vec::new(),
            pending_masks: Vec::new(),
            atlas_reset: true,
            atlas_grow: false,
            fg: vec![0; cols * rows * 4],
            bg: Vec::new(),
            prev_fg: Vec::new(),
            prev_bg: Vec::new(),
            row_digests: Vec::new(),
            prev_row_digests: Vec::new(),
            row_digests_valid: false,
            prev_row_digests_valid: false,
            written: Vec::new(),
            prev_written: Vec::new(),
            dense: false,
            prev_dense: false,
            #[cfg(test)]
            listed_only: false,
            prev_pending: false,
            force_full: true,
            dirty_rows_valid: false,
            dirty_rows: [vec![false; rows], vec![false; rows]],
            dirty_any: [false; 2],
            unsynced: true,
            slot_cache: profile.cached().then(crate::glyph_slot_cache::SlotCache::new),
            bg_used: false,
            prev_bg_used: false,
            rect_scratch: Default::default(),
            upload_row_limit: None,
            stale_rows: [vec![false; rows], vec![false; rows]],
            stale_any: [false; 2],
            glyphs_wanted: &[],
            glyph_slots: Vec::new(),
        }
    }

    #[inline]
    fn ensure_bg(&mut self) {
        let need = self.cols * self.rows * 4;
        if self.bg.len() != need {
            self.bg.resize(need, 0);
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
        // A power of two, so the cell shader finds a slot's tile with a shift
        // and a mask instead of an integer divide on every glyph pixel.
        let fit = (MAX_ATLAS_PX / self.cell_w).clamp(1, MAX_ATLAS_COLS);
        self.atlas_cols = 1 << (i32::BITS - 1 - fit.leading_zeros());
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

    /// log2 of `atlas_cols`, which `set_size` keeps a power of two.
    fn atlas_shift(&self) -> i32 {
        debug_assert!(self.atlas_cols > 0 && self.atlas_cols & (self.atlas_cols - 1) == 0, "atlas columns {}", self.atlas_cols);
        self.atlas_cols.trailing_zeros() as i32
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

    /// The rows the next upload sends, per plane, and whether they are tracked.
    #[cfg(test)]
    pub(crate) fn dirty_rows_state(&self) -> (&[Vec<bool>; 2], bool) {
        (&self.dirty_rows, self.dirty_rows_valid)
    }
    /// What an upload leaves: no dirty rows, and the next ones tracked.
    #[cfg(test)]
    pub(crate) fn uploaded_for_test(&mut self) {
        self.clear_stale();
        self.dirty_rows_valid = true;
    }

    #[allow(dead_code)]
    pub fn damage_tiles(&mut self) -> Option<Vec<bool>> {
        let mut tiles = Vec::new();
        self.damage_tiles_into(&mut tiles).then_some(tiles)
    }

    /// True when more than 50% of grid tiles were marked dirty in the last
    /// `damage_tiles_into` call (enables dense short-circuit in `wl_layer`).
    pub fn is_damage_dense(&self) -> bool {
        let total = self.cols.div_ceil(TILE_W) * self.rows.div_ceil(TILE_H);
        total > 0 && self.last_dirty_tiles * 2 > total
    }

    /// Fast path for full-motion GPU Pass-1 scenes (`load-canyon`, `neon-avenue`,
    /// `abyss`) whose camera moves every frame so full-surface damage (still
    /// clipped to `shown`) is always reported. Avoids reading 2–4 MB of `fg`/`bg`
    /// planes in `damage_tiles_into`, while still keeping sparse `dirty_rows`
    /// accurate for `upload()` and preserving exact `prev_*` swap state.
    pub fn skip_damage_full_motion(&mut self) {
        let (cols, rows) = (self.cols, self.rows);
        let (tx, ty) = (cols.div_ceil(TILE_W), rows.div_ceil(TILE_H));
        self.last_dirty_tiles = tx * ty;
        if self.prev_pending && !self.force_full && self.prev_fg.len() == self.fg.len() {
            return;
        }
        let full = self.force_full || self.prev_fg.len() != self.fg.len();
        self.force_full = false;
        self.unsynced = false;
        if full {
            self.prev_fg.resize(self.fg.len(), 0);
            self.dirty_rows_valid = false;
            self.prev_pending = true;
            return;
        }
        if self.dense || self.prev_dense {
            self.dirty_rows_valid = false;
            self.prev_pending = true;
            return;
        }
        if self.dirty_rows_valid && cols > 0 {
            let bg_any = self.bg_used || self.prev_bg_used;
            for &(cell, _) in self.written.iter().chain(&self.prev_written) {
                let y = cell as usize / cols;
                if y < rows {
                    self.dirty_rows[0][y] = true;
                    self.dirty_any[0] = true;
                    if bg_any {
                        self.dirty_rows[1][y] = true;
                        self.dirty_any[1] = true;
                    }
                }
            }
        }
        self.prev_pending = true;
    }

    /// Populate `tiles` with changed tiles (`TILE_W x TILE_H` cells, row-major)
    /// since the previous call, returning `false` when the whole surface is
    /// damaged (equivalent to `damage_tiles() == None`). Reuses `tiles`'s
    /// allocation across frames.
    pub fn damage_tiles_into(&mut self, tiles: &mut Vec<bool>) -> bool {
        self.damage_tiles_impl::<false>(tiles)
    }

    /// As `damage_tiles_into`, for a caller that reports the whole surface
    /// once `is_damage_dense` holds (the Wayland layer). On a dense frame,
    /// once more than half the tiles are dirty the remaining rows are told
    /// apart by their row digests alone, without reading either plane, and
    /// every tile of a changed row counts as dirty: `tiles` may then be a
    /// superset, while `is_damage_dense` and the dirty rows the next upload
    /// sends are exactly what `damage_tiles_into` gives (a row digest covers
    /// every byte a row of a dense plane without high glyph bytes holds, so
    /// digests that differ mean bytes that differ). A camera that moves
    /// every frame (silicon's orbit) saturates within the first rows, so most
    /// of the 2 x 4 bytes per cell are never read.
    pub fn damage_tiles_into_coarse(&mut self, tiles: &mut Vec<bool>) -> bool {
        self.damage_tiles_impl::<true>(tiles)
    }

    fn damage_tiles_impl<const COARSE: bool>(&mut self, tiles: &mut Vec<bool>) -> bool {
        let full = self.force_full || self.prev_fg.len() != self.fg.len();
        let (cols, rows) = (self.cols, self.rows);
        let (tx, ty) = (cols.div_ceil(TILE_W), rows.div_ceil(TILE_H));
        self.force_full = false;
        self.unsynced = false;
        if full {
            self.prev_fg.clone_from(&self.fg);
            if self.bg_used && !self.bg.is_empty() {
                self.prev_bg.clone_from(&self.bg);
            } else {
                self.prev_bg.clear();
            }
            self.prev_bg_used = self.bg_used;
            self.prev_written.clone_from(&self.written);
            self.prev_dense = self.dense;
            self.prev_row_digests.clone_from(&self.row_digests);
            self.prev_row_digests_valid = self.row_digests_valid;
            self.prev_pending = false;
            self.dirty_rows_valid = false;
            self.last_dirty_tiles = tx * ty;
            return false;
        }
        tiles.clear();
        tiles.resize(tx * ty, false);
        if self.prev_pending {
            // No fill since the last damage: nothing changed.
            self.last_dirty_tiles = 0;
            return true;
        }
        // Two zero bg planes are equal: only fg can differ.
        let bg_any = self.bg_used || self.prev_bg_used;
        let track_dirty = self.dirty_rows_valid;
        let mut dirty_tiles = 0usize;
        if self.dense || self.prev_dense {
            // Fused single-pass 4 x u64 chunk-OR tile diff: sets tiles[t],
            // dirty_rows[y], and dirty_tiles in one read pass with zero libc calls.
            let row_bytes = cols * 4;
            let full_tiles = cols / TILE_W;
            let has_tail = cols % TILE_W != 0;
            let fg = self.fg.as_slice();
            let prev_fg = self.prev_fg.as_slice();
            if !bg_any {
                let use_digests = self.row_digests_valid
                    && self.prev_row_digests_valid
                    && self.row_digests.len() == rows
                    && self.prev_row_digests.len() == rows;
                let row_digests = self.row_digests.as_slice();
                let prev_row_digests = self.prev_row_digests.as_slice();
                let half = tx * ty / 2;
                for y in 0..rows {
                    if use_digests && row_digests[y] == prev_row_digests[y] {
                        continue;
                    }
                    if COARSE && use_digests && dirty_tiles > half {
                        // Dense already: the digests differ, so the row does.
                        if track_dirty {
                            self.dirty_rows[0][y] = true;
                            self.dirty_any[0] = true;
                        }
                        let tile_row = (y / TILE_H) * tx;
                        for t in &mut tiles[tile_row..tile_row + tx] {
                            dirty_tiles += !*t as usize;
                            *t = true;
                        }
                        continue;
                    }
                    let row_off = y * row_bytes;
                    let row_end = row_off + row_bytes;
                    // SIMD whole-row early-out: skips all 117 tile branches on
                    // clean/occluded rows and exits on the first differing word
                    // of dirty rows.
                    if fg[row_off..row_end] == prev_fg[row_off..row_end] {
                        continue;
                    }
                    if track_dirty {
                        self.dirty_rows[0][y] = true;
                        self.dirty_any[0] = true;
                    }
                    let tile_row = (y / TILE_H) * tx;
                    for x in 0..full_tiles {
                        let t = tile_row + x;
                        if tiles[t] {
                            continue;
                        }
                        let off = row_off + x * 32;
                        if tile_diff_32(&fg[off..off + 32], &prev_fg[off..off + 32]) {
                            tiles[t] = true;
                            dirty_tiles += 1;
                        }
                    }
                    if has_tail {
                        let t = tile_row + full_tiles;
                        if !tiles[t] {
                            let a = row_off + full_tiles * 32;
                            if fg[a..row_end] != prev_fg[a..row_end] {
                                tiles[t] = true;
                                dirty_tiles += 1;
                            }
                        }
                    }
                }
            } else {
                let bg = self.bg.as_slice();
                let prev_bg = self.prev_bg.as_slice();
                let bg_empty = bg.is_empty();
                let prev_bg_empty = prev_bg.is_empty();
                for y in 0..rows {
                    let row_off = y * row_bytes;
                    let row_end = row_off + row_bytes;
                    let row_fg_dirty = fg[row_off..row_end] != prev_fg[row_off..row_end];
                    let row_bg_dirty = !bg_slice_eq(bg, prev_bg, row_off..row_end);
                    if !row_fg_dirty && !row_bg_dirty {
                        continue;
                    }
                    if track_dirty {
                        if row_fg_dirty {
                            self.dirty_rows[0][y] = true;
                            self.dirty_any[0] = true;
                        }
                        if row_bg_dirty {
                            self.dirty_rows[1][y] = true;
                            self.dirty_any[1] = true;
                        }
                    }
                    let tile_row = (y / TILE_H) * tx;
                    for x in 0..full_tiles {
                        let t = tile_row + x;
                        if tiles[t] {
                            continue;
                        }
                        let off = row_off + x * 32;
                        let fg_hit = row_fg_dirty && tile_diff_32(&fg[off..off + 32], &prev_fg[off..off + 32]);
                        let bg_hit = !fg_hit && row_bg_dirty && match (bg_empty, prev_bg_empty) {
                            (true, true) => false,
                            (false, false) => tile_diff_32(&bg[off..off + 32], &prev_bg[off..off + 32]),
                            (false, true) => tile_nonzero_32(&bg[off..off + 32]),
                            (true, false) => tile_nonzero_32(&prev_bg[off..off + 32]),
                        };
                        if fg_hit || bg_hit {
                            tiles[t] = true;
                            dirty_tiles += 1;
                        }
                    }
                    if has_tail {
                        let t = tile_row + full_tiles;
                        if !tiles[t] {
                            let a = row_off + full_tiles * 32;
                            let fg_hit = row_fg_dirty && fg[a..row_end] != prev_fg[a..row_end];
                            let bg_hit = !fg_hit && row_bg_dirty && !bg_slice_eq(bg, prev_bg, a..row_end);
                            if fg_hit || bg_hit {
                                tiles[t] = true;
                                dirty_tiles += 1;
                            }
                        }
                    }
                }
            }
        } else {
            // A cell zero in both frames is equal in both, so only cells
            // either sparse frame wrote can differ.
            for &(cell, tile) in self.written.iter().chain(&self.prev_written) {
                let (i, tile) = (cell as usize * 4, tile as usize);
                let fg = word(&self.fg, i) != word(&self.prev_fg, i);
                let bg = bg_any && bg_word(&self.bg, i) != bg_word(&self.prev_bg, i);
                if fg || bg {
                    if !tiles[tile] {
                        tiles[tile] = true;
                        dirty_tiles += 1;
                    }
                    if track_dirty {
                        let row = cell as usize / cols;
                        if fg { self.dirty_rows[0][row] = true; self.dirty_any[0] = true; }
                        if bg { self.dirty_rows[1][row] = true; self.dirty_any[1] = true; }
                    }
                }
            }
        }
        self.last_dirty_tiles = dirty_tiles;
        self.prev_pending = true;
        true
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
            if fg[span.clone()] == prev_fg[span.clone()] && bg_slice_eq(bg, prev_bg, span.clone()) {
                continue;
            }
            for t in 0..tx {
                let a = span.start + t * TILE_W * 4;
                let b = span.start + ((t + 1) * TILE_W).min(cols) * 4;
                if fg[a..b] != prev_fg[a..b] || !bg_slice_eq(bg, prev_bg, a..b) {
                    tiles[(y / TILE_H) * tx + t] = true;
                }
            }
        }
        tiles
    }

    /// Merge tiles into few rectangles: horizontal runs per tile row, then
    /// identical runs on consecutive tile rows become one taller rectangle.
    #[allow(dead_code)]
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

    /// Compute coalesced `[first, end)` row bands of plane `index` to upload,
    /// respecting `upload_row_limit`. Changed rows outside the limit become
    /// stale; stale rows inside it are included and cleared.
    fn plan_upload_bands(&mut self, index: usize, out: &mut Vec<(usize, usize)>) {
        out.clear();
        if !self.dirty_any[index] && !self.stale_any[index] {
            return;
        }
        let rows = self.rows;
        let dirty = &mut self.dirty_rows[index];
        let stale = &mut self.stale_rows[index];
        let (lo, hi) = match self.upload_row_limit {
            Some((a, b)) => (a.min(rows), b.min(rows)),
            None => (0, rows),
        };
        if self.dirty_any[index] {
            for r in (0..lo).chain(hi..rows) {
                if dirty[r] {
                    dirty[r] = false;
                    stale[r] = true;
                    self.stale_any[index] = true;
                }
            }
        }
        let mut r = lo;
        while r < hi {
            if dirty[r] || stale[r] {
                let start = r;
                while r < hi && (dirty[r] || stale[r]) {
                    dirty[r] = false;
                    stale[r] = false;
                    r += 1;
                }
                out.push((start, r));
            } else {
                r += 1;
            }
        }
        self.dirty_any[index] = false;
        if lo == 0 && hi == rows {
            self.stale_any[index] = false;
        } else if self.stale_any[index] {
            self.stale_any[index] = stale.iter().any(|s| *s);
        }
        coalesce_row_bands(out);
    }

    fn clear_plane_dirty_and_stale(&mut self, index: usize) {
        if std::mem::take(&mut self.dirty_any[index]) {
            self.dirty_rows[index].fill(false);
        }
        if std::mem::take(&mut self.stale_any[index]) {
            self.stale_rows[index].fill(false);
        }
    }

    /// The textures now hold both planes whole.
    fn clear_stale(&mut self) {
        for index in 0..2 {
            self.clear_plane_dirty_and_stale(index);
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
        self.dirty_rows_valid = false;
    }

    /// Keep a Pass-1 GPU scene's glyph table (at most 32 chars) seeded in the
    /// atlas from the next fill on.
    pub fn want_glyphs(&mut self, glyphs: &'static [char]) {
        let same = self.glyphs_wanted.len() == glyphs.len()
            && self.glyphs_wanted.as_ptr() == glyphs.as_ptr();
        if !same {
            self.glyphs_wanted = glyphs;
            self.glyph_slots.clear();
        }
    }

    /// Keep the Event Horizon ramp glyphs in the atlas from the next fill on.
    #[allow(dead_code)]
    pub fn want_ramp(&mut self, on: bool) {
        self.want_glyphs(if on { &crate::horizon_gpu::RAMP } else { &[] });
    }

    /// Atlas slots of the wanted Pass-1 glyphs, valid for the planes last filled.
    #[cfg(test)]
    pub fn glyph_slots(&self) -> &[u16] {
        &self.glyph_slots
    }

    /// Atlas slots of the Event Horizon ramp glyphs, valid for the planes last filled.
    #[cfg(test)]
    pub fn ramp_slots(&self) -> Option<[u16; 10]> {
        if self.glyph_slots.len() == 10 && self.glyphs_wanted == crate::horizon_gpu::RAMP {
            Some(self.glyph_slots.as_slice().try_into().unwrap())
        } else {
            None
        }
    }

    fn seed_wanted_glyphs(&mut self) -> Result<bool> {
        if !self.glyphs_wanted.is_empty() && self.glyph_slots.len() != self.glyphs_wanted.len() {
            let count = self.glyphs_wanted.len().min(crate::gpu_scene::MAX_GLYPH_SLOTS);
            self.glyph_slots.clear();
            self.glyph_slots.reserve(count);
            for &ch in &self.glyphs_wanted[..count] {
                match self.slot_for(ch, crate::horizon_gpu::RAMP_STYLE)? {
                    Some(s) => self.glyph_slots.push(s),
                    None => {
                        self.glyph_slots.clear();
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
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
        self.glyph_slots.clear();
        self.slots.clear();
        self.plane_glyph_epoch = None;
        self.plane_synced_glyphs = 0;
        self.row_digests_valid = false;
        self.prev_row_digests_valid = false;
        self.atlas_masks.clear();
        if let Some(cache)=self.slot_cache.as_mut(){cache.clear();}
        self.pending_masks.clear();
        self.atlas_alloc_rows = INITIAL_ATLAS_ROWS.min(self.atlas_rows).max(1);
        self.atlas_reset = true;
        self.atlas_grow = false;
    }

    fn capacity(&self) -> usize {
        // Slot 0 is reserved; bg flags hold 7 high bits.
        ((self.atlas_cols * self.atlas_rows) as usize - 1).min(128 * 256 - 1)
    }

    /// Sync producer `GlyphTable` entries into the atlas at identity slots
    /// `1..=glyphs.len()` for the dense `CellPlane` handoff path.
    pub fn sync_plane_glyphs(&mut self, epoch: u64, glyphs: &[(char, u64)]) -> Result<()> {
        if self.plane_glyph_epoch != Some(epoch) {
            self.reset_atlas();
            self.plane_glyph_epoch = Some(epoch);
            self.plane_synced_glyphs = 0;
        }
        if self.plane_synced_glyphs >= glyphs.len() {
            return Ok(());
        }
        // If an overlay or prior sparse frame claimed slots beyond the last
        // synced plane glyph, reset cleanly so identity slots 1..=N hold.
        if self.slots.len() != self.plane_synced_glyphs {
            self.reset_atlas();
            self.plane_glyph_epoch = Some(epoch);
            self.plane_synced_glyphs = 0;
        }
        for &(ch, style) in &glyphs[self.plane_synced_glyphs..] {
            let slot_idx = self.plane_synced_glyphs + 1;
            if slot_idx > self.capacity() {
                return Err(anyhow!("dense plane glyph table exceeds atlas capacity"));
            }
            let needed_rows = (slot_idx as i32 / self.atlas_cols) + 1;
            if needed_rows > self.atlas_alloc_rows {
                let mut next = self.atlas_alloc_rows.max(1);
                while next < needed_rows {
                    next = (next * 2).min(self.atlas_rows);
                }
                self.atlas_alloc_rows = next;
                self.atlas_grow = true;
            }
            let slot = slot_idx as u16;
            let mask = self.rasterize_mask(ch, style)?;
            self.slots.insert((ch, style), slot);
            if let Some(cache) = self.slot_cache.as_mut() {
                cache.insert(ch, style, slot);
            }
            self.atlas_masks.push(mask.clone());
            self.pending_masks.push((slot, mask));
            self.plane_synced_glyphs = slot_idx;
        }
        Ok(())
    }

    /// Patch `overlay` cells (e.g. `show_fps` counter) in place on top of the
    /// current `fg`/`bg` planes without touching any other cells.
    pub fn patch_overlay(&mut self, overlay: &[DirectCell]) -> Result<()> {
        if overlay.is_empty() {
            return Ok(());
        }
        let mut bg_used = self.bg_used;
        for cell in overlay {
            let cx = cell.x_usize();
            let cy = cell.y_usize();
            if cx >= self.cols || cy >= self.rows {
                continue;
            }
            let i = (cy * self.cols + cx) * 4;
            let mut flags = 0u8;
            let attrs = cell.attrs();
            if let Some((r, g, b)) = cell.background() {
                self.ensure_bg();
                self.bg[i..i + 3].copy_from_slice(&[r, g, b]);
                flags |= 1;
                bg_used = true;
            } else if let Some([hi, lo]) = crate::horizon_gpu::depth_bytes(attrs) {
                self.ensure_bg();
                self.bg[i..i + 2].copy_from_slice(&[hi, lo]);
                bg_used = true;
            }
            let blank = cell.ch == ' ' && attrs & (4 | 64) == 0;
            let mut slot = 0u16;
            if !blank && attrs & HIDDEN == 0 {
                let style = attrs & STYLE_BITS;
                slot = match self.slot_for(cell.ch, style)? {
                    Some(s) => s,
                    None => return Err(anyhow!("overlay exceeds atlas capacity")),
                };
            }
            let (r, g, b) = cell.color;
            self.fg[i..i + 4].copy_from_slice(&[r, g, b, (slot & 0xff) as u8]);
            let high = flags | (((slot >> 8) as u8) << 1);
            if high != 0 {
                self.ensure_bg();
                bg_used = true;
                self.bg[i + 3] = high;
            } else if bg_used {
                self.bg[i + 3] = 0;
            }
        }
        self.bg_used = bg_used;
        self.row_digests_valid = false;
        Ok(())
    }

    /// Patch `overlay` on an already-loaded `CellPlane` frame (e.g. a 1 Hz FPS
    /// counter tick while the scene itself is frozen), preserving `prev_fg` so
    /// `damage_tiles_into` still detects the overlay diff cleanly.
    pub fn repatch_loaded_overlay(&mut self, overlay: &[DirectCell]) -> Result<()> {
        if overlay.is_empty() {
            return Ok(());
        }
        if self.prev_pending {
            self.prev_fg.clone_from(&self.fg);
            if self.bg_used && !self.bg.is_empty() {
                self.prev_bg.clone_from(&self.bg);
            } else {
                self.prev_bg.clear();
            }
            self.prev_bg_used = self.bg_used;
            self.prev_dense = self.dense;
            self.prev_row_digests.clone_from(&self.row_digests);
            self.prev_row_digests_valid = self.row_digests_valid;
            self.prev_pending = false;
        }
        self.unsynced = true;
        self.patch_overlay(overlay)
    }

    /// Swap a pre-packed dense `CellPlane` straight into `GpuGrid::fg` in O(1)
    /// (zero `fill_cells` scatter loop!), sync any newly registered glyphs at
    /// identity atlas slots, apply high-slot bytes if present, and patch any
    /// `overlay` (e.g. `show_fps`) in place. The old `fg` buffer is swapped
    /// back into `plane.fg` for zero-allocation reuse by the producer.
    pub fn fill_from_plane(
        &mut self,
        plane: &mut crate::frame_handoff::CellPlane,
        glyphs: &[(char, u64)],
        overlay: &[DirectCell],
    ) -> Result<()> {
        let need = self.cols * self.rows * 4;
        if plane.cols != self.cols || plane.rows != self.rows || plane.fg.len() != need {
            return Err(anyhow!("dense plane size mismatch"));
        }
        if self.prev_pending {
            std::mem::swap(&mut self.fg, &mut self.prev_fg);
            std::mem::swap(&mut self.bg, &mut self.prev_bg);
            std::mem::swap(&mut self.bg_used, &mut self.prev_bg_used);
            std::mem::swap(&mut self.written, &mut self.prev_written);
            std::mem::swap(&mut self.dense, &mut self.prev_dense);
            std::mem::swap(&mut self.row_digests, &mut self.prev_row_digests);
            std::mem::swap(&mut self.row_digests_valid, &mut self.prev_row_digests_valid);
            self.prev_pending = false;
        }
        let count = plane.glyph_count.min(glyphs.len());
        self.sync_plane_glyphs(plane.glyph_epoch, &glyphs[..count])?;
        if !self.seed_wanted_glyphs()? {
            return Err(anyhow!("gpu scene glyphs exceed atlas capacity"));
        }
        std::mem::swap(&mut self.fg, &mut plane.fg);
        std::mem::swap(&mut self.row_digests, &mut plane.row_digests);
        self.row_digests_valid = self.row_digests.len() == self.rows;
        if plane.has_hi {
            self.ensure_bg();
            self.bg.fill(0);
            for (idx, &hi_byte) in plane.hi.iter().enumerate().take(self.cols * self.rows) {
                if hi_byte != 0 {
                    self.bg[idx * 4 + 3] = hi_byte;
                }
            }
            self.bg_used = true;
        } else {
            if self.bg_used && !self.bg.is_empty() {
                self.bg.fill(0);
            }
            self.bg_used = false;
        }
        self.dense = true;
        self.written.clear();
        self.unsynced = true;
        if !overlay.is_empty() {
            self.patch_overlay(overlay)?;
        }
        Ok(())
    }

    /// Rebuild both cell textures from a sparse frame.
    #[allow(dead_code)]
    pub fn fill(&mut self, cells: &[DirectCell]) -> Result<()> {
        self.fill_with_overlay(cells, &[])
    }

    /// Rebuild both cell textures from `cells` with `overlay` cells patched
    /// directly on top (e.g. FPS counter), avoiding cloning the base cell list.
    pub fn fill_with_overlay(&mut self, cells: &[DirectCell], overlay: &[DirectCell]) -> Result<()> {
        if self.prev_pending {
            // The planes just diffed become the previous frame; the older
            // pair is cleared and rewritten.
            std::mem::swap(&mut self.fg, &mut self.prev_fg);
            std::mem::swap(&mut self.bg, &mut self.prev_bg);
            std::mem::swap(&mut self.bg_used, &mut self.prev_bg_used);
            std::mem::swap(&mut self.written, &mut self.prev_written);
            std::mem::swap(&mut self.dense, &mut self.prev_dense);
            std::mem::swap(&mut self.row_digests, &mut self.prev_row_digests);
            std::mem::swap(&mut self.row_digests_valid, &mut self.prev_row_digests_valid);
            self.prev_pending = false;
        }
        if self.fill_once(cells, overlay)? {
            return Ok(());
        }
        // Atlas overflowed: start over with only this frame's glyphs.
        self.reset_atlas();
        if self.fill_once(cells, overlay)? {
            Ok(())
        } else {
            Err(anyhow!("frame uses more distinct glyphs than the atlas holds"))
        }
    }

    fn fill_once(&mut self, cells: &[DirectCell], overlay: &[DirectCell]) -> Result<bool> {
        if !self.seed_wanted_glyphs()? {
            return Ok(false);
        }
        // Whether the planes about to be rewritten hold a listed sparse fill.
        let held_sparse = !self.dense;
        self.dense = (cells.len() + overlay.len()) >= (self.cols * self.rows).div_ceil(4);
        #[cfg(test)]
        if self.listed_only { self.dense = false; }
        // Choose once per frame: sparse TTFx never checks dense/memo flags
        // per cell, and dense runs need not keep a redundant written list.
        if self.dense { self.fill_cells::<true>(cells, overlay, held_sparse) }
        else { self.fill_cells::<false>(cells, overlay, held_sparse) }
    }

    fn fill_cells<const DENSE: bool>(&mut self, cells: &[DirectCell], overlay: &[DirectCell], held_sparse: bool) -> Result<bool> {
        self.unsynced = true;
        self.row_digests_valid = false;
        // `written` and `dense` describe what these planes hold now: a sparse
        // fill's cells are the only nonzero bytes. A few of them are cleared
        // one by one; otherwise a full clear streams faster than visiting
        // them. A bg plane nothing wrote is already zero (or not yet allocated).
        if held_sparse && self.written.len() * 16 < self.cols * self.rows {
            for &(cell, _) in &self.written {
                let i = cell as usize * 4;
                self.fg[i..i + 4].fill(0);
                if self.bg_used && !self.bg.is_empty() {
                    self.bg[i..i + 4].fill(0);
                }
            }
        } else {
            self.fg.fill(0);
            if self.bg_used && !self.bg.is_empty() {
                self.bg.fill(0);
            }
        }
        // Until this fill completes, assume an allocated bg plane holds
        // something so a retry or failed fill clears whatever was written.
        self.bg_used = !self.bg.is_empty();
        let mut bg_used = false;
        self.written.clear();
        let tiles_wide = self.cols.div_ceil(TILE_W);
        // Adjacent cells often carry the same glyph and style (a wall, road
        // edge or beam), even when their colors differ. Avoid hashing those
        // runs. This memo lives only for this atlas fill/retry. Sparse frames
        // use it too: one compare is cheaper than the slot cache's lookup even
        // when it misses, and the sparse 3D scenes (abyss, neon-avenue) list
        // their cells in rows of shared glyphs.
        let mut last_glyph = None::<(char, u64, u16)>;

        for cell in cells.iter().chain(overlay.iter()) {
            let cx = cell.x_usize();
            let cy = cell.y_usize();
            if cx >= self.cols || cy >= self.rows {
                continue;
            }
            let index = cy * self.cols + cx;
            let tile = (cy / TILE_H) * tiles_wide + cx / TILE_W;
            if !DENSE {
                self.written.push((index as u32, tile as u32));
            }
            let i = index * 4;
            let mut flags = 0u8;
            let attrs = cell.attrs();
            if let Some((r, g, b)) = cell.background() {
                self.ensure_bg();
                self.bg[i..i + 3].copy_from_slice(&[r, g, b]);
                flags |= 1;
                bg_used = true;
            } else if let Some([hi, lo]) = crate::horizon_gpu::depth_bytes(attrs) {
                // A view depth for the Event Horizon shader, where a cell
                // without background leaves bg's color unused.
                self.ensure_bg();
                self.bg[i..i + 2].copy_from_slice(&[hi, lo]);
                bg_used = true;
            }
            let blank = cell.ch == ' ' && attrs & (4 | 64) == 0;
            let mut slot = 0u16;
            if !blank && attrs & HIDDEN == 0 {
                let style = attrs & STYLE_BITS;
                let known = last_glyph.and_then(|(ch, attrs, cached)| (ch == cell.ch && attrs == style).then_some(cached));
                slot = match known {
                    Some(s) => s,
                    None => match self.slot_for(cell.ch, style)? {
                        Some(s) => s,
                        None => return Ok(false),
                    }
                };
                last_glyph = Some((cell.ch, style, slot));
            }
            let (r, g, b) = cell.color;
            self.fg[i..i + 4].copy_from_slice(&[r, g, b, (slot & 0xff) as u8]);
            let high = flags | (((slot >> 8) as u8) << 1);
            // A zero byte in a zero plane needs no write; a plane written this
            // frame may hold an earlier cell at the same index.
            if high != 0 {
                self.ensure_bg();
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
        let needed_rows = (slot as i32 / self.atlas_cols) + 1;
        if needed_rows > self.atlas_alloc_rows {
            let mut next = self.atlas_alloc_rows.max(1);
            while next < needed_rows {
                next = (next * 2).min(self.atlas_rows);
            }
            self.atlas_alloc_rows = next;
            self.atlas_grow = true;
        }
        let slot = slot as u16;
        let mask = self.rasterize_mask(ch, style)?;
        self.slots.insert((ch, style), slot);
        if let Some(cache)=self.slot_cache.as_mut(){cache.insert(ch,style,slot);}
        self.atlas_masks.push(mask.clone());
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
    /// The theme's color table and what black becomes in it, once there is one.
    grade: Option<(u32, [f32; 3])>,
    /// The programs already told about the current table.
    grade_sent: Vec<u32>,
    vao: u32,
    fg_tex: u32,
    bg_tex: u32,
    atlas_tex: u32,
    atlas_size: (i32, i32),
    grid: (i32, i32),
    /// Current allocated dimensions of `bg_tex` (`(1, 1)` dummy until first bg use).
    bg_tex_size: (i32, i32),
    u_size: i32,
    u_grid: i32,
    u_cell: i32,
    u_atlas_shift: i32,
    u_opaque: i32,
    u_bg_used: i32,
    /// Cached uniform values for `self.program` to skip redundant `glUniform*` calls.
    cached_uniforms: Option<((i32, i32), (i32, i32), (i32, i32), i32, bool, bool)>,
    /// Reusable buffer for dirty row bands during `glTexSubImage2D`.
    upload_bands: Vec<(usize, usize)>,
    /// Caller-provided `(fbo, viewport)` when known (e.g. `wl_layer`), avoiding
    /// per-frame `glGetIntegerv` driver stalls while staying safe on external FBOs.
    known_target: Option<(u32, [i32; 4])>,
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
    /// Shared Pass-1 FBO (color + depth renderbuffer) and Pass-2 composite shader.
    pass1: ProgState<Pass1Target>,
    /// Shared VAO/VBO/EBO for Pass-1 pre-projected cell-mesh draws.
    mesh: Option<MeshGl>,
    horizon_prog: ProgState<HorizonProg>,
    canyon_prog: ProgState<CanyonProg>,
    neon_prog: ProgState<NeonAvenueProg>,
    abyss_prog: ProgState<AbyssProg>,
    scene_frame: Option<std::sync::Arc<crate::gpu_scene::GpuSceneFrame>>,
    /// Bitmask of scene kinds that failed at runtime (e.g. FBO incomplete).
    runtime_failed_mask: u8,
    /// Cells the last Pass-1 GPU draw shaded.
    last_horizon_cells: u64,
}

enum ProgState<T> {
    Untried,
    Ready(T),
    Failed,
}

impl<T> ProgState<T> {
    fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }
}

/// Shared Pass-1 `cols x rows` RGBA8 + depth FBO and Pass-2 composite program.
struct Pass1Target {
    composite_program: u32,
    fbo: u32,
    color_tex: u32,
    depth_rbo: u32,
    size: (i32, i32),
    has_depth: bool,
    c_size: i32,
    c_grid: i32,
    c_cell: i32,
    c_atlas_shift: i32,
    c_opaque: i32,
    c_bg_used: i32,
    c_hbounds: i32,
    c_glyph_count: i32,
    c_glyph_slots: i32,
    c_cached: Option<((i32, i32), (i32, i32), (i32, i32), i32, bool, bool)>,
}

/// Shared dynamic mesh buffers for Pass-1 cell-mesh scenes.
struct MeshGl {
    vao: u32,
    vbo: u32,
    ebo: u32,
}

/// Event Horizon Pass-1 disk ray-trace program.
struct HorizonProg {
    program: u32,
    d_bg_used: i32,
    d_cam_pos: i32,
    d_cam_right: i32,
    d_cam_up: i32,
    d_cam_fwd: i32,
    d_cam: i32,
    d_params: i32,
    d_spot_count: i32,
    d_spots: i32,
}

/// Load Canyon Pass-1 terrain mesh program and 256x1 color ramp texture.
struct CanyonProg {
    program: u32,
    ramp_tex: u32,
    u_cols: i32,
    u_rows: i32,
    u_near: i32,
    u_bg_used: i32,
    u_depth_scale: i32,
    u_water: i32,
    u_peak: i32,
}

/// Neon Avenue Pass-1 facade + street mesh program and RGBA32F per-lot texture.
struct NeonAvenueProg {
    program: u32,
    lots_tex: u32,
    /// Allocated `lots_tex` storage; frames upload into it with `TexSubImage2D`.
    lots_cap: (i32, i32),
    u_cols: i32,
    u_rows: i32,
    u_near: i32,
    u_bg_used: i32,
    u_depth_scale: i32,
    u_time: i32,
    u_params0: i32,
    u_params1: i32,
    u_wall_tone: i32,
    u_wall_dim: i32,
    u_ground: i32,
    u_scan: i32,
    u_lot_info: i32,
    u_wave_count: i32,
    u_waves: i32,
}

/// Abyss Pass-1 three-subpass program set (light shafts, sand lattice, ray-traced boulders).
struct AbyssProg {
    shaft_program: u32,
    sand_program: u32,
    rock_program: u32,
    shafts_tex: u32,
    rocks_tex: u32,
    /// Allocated `shafts_tex` / `rocks_tex` storage (grown, never per frame).
    shafts_cap: (i32, i32),
    rocks_cap: (i32, i32),
    sh_bg_used: i32,
    sh_depth_scale: i32,
    sh_top: i32,
    sh_tick: i32,
    sh_base: i32,
    sh_max_k: i32,
    sh_x_step: i32,
    sh_gaze_x_off: i32,
    sh_treble_boost: i32,
    sa_cols: i32,
    sa_rows: i32,
    sa_near: i32,
    sa_bg_used: i32,
    sa_depth_scale: i32,
    rk_cols: i32,
    rk_rows: i32,
    rk_near: i32,
    rk_bg_used: i32,
    rk_depth_scale: i32,
    rk_time: i32,
    rk_caustic_gain: i32,
    rk_cam_pos: i32,
    rk_cam_right: i32,
    rk_cam_up: i32,
    rk_cam_fwd: i32,
    rk_cam: i32,
    rk_lamp: i32,
    rk_wave_count: i32,
    rk_waves: i32,
}


const VERTEX: &str = r#"
void main() {
    vec2 v = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(v * 2.0 - 1.0, 0.0, 1.0);
}
"#;

/// The texture unit of the theme's color table; the others hold cells, atlas,
/// Pass 1 and the axis lookup.
const GRADE_UNIT: i32 = 5;

const FRAGMENT: &str = r#"
uniform sampler2D u_fg;
uniform sampler2D u_bg;
uniform sampler2D u_atlas;
uniform vec2 u_size;
uniform vec2 u_grid;
uniform vec2 u_cell;
uniform int u_atlas_shift;
uniform int u_opaque;
uniform int u_bg_used;
// The theme's colors (see theme_grade.rs): off, or a table to look cells up in.
uniform int u_grade_on;
uniform vec3 u_paper;
uniform highp sampler3D u_grade;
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
    vec4 bg = u_bg_used != 0 ? texelFetch(u_bg, ic, 0) : vec4(0.0);
    int flags = int(bg.a * 255.0 + 0.5);
    int slot = int(fg.a * 255.0 + 0.5) + (flags >> 1) * 256;
    float base_a = ((flags & 1) != 0 || u_opaque != 0) ? 1.0 : 0.0;
    vec3 base = (flags & 1) != 0 ? bg.rgb : vec3(0.0);
    float a = 0.0;
    ivec2 cs = ivec2(u_cell);
    if (slot > 0 && local.x < cs.x && local.y < cs.y) {
        // `u_atlas_shift` is log2 of the power-of-two atlas column count.
        ivec2 s = ivec2(slot & ((1 << u_atlas_shift) - 1), slot >> u_atlas_shift);
        a = texelFetch(u_atlas, s * cs + local, 0).r;
    }
    vec3 ink = fg.rgb;
    if (u_grade_on != 0) {
        // Texel centers of a 32-wide table.
        if (a > 0.0) ink = textureLod(u_grade, ink * 0.96875 + 0.015625, 0.0).rgb;
        base = (flags & 1) != 0 ? textureLod(u_grade, base * 0.96875 + 0.015625, 0.0).rgb : u_paper;
    }
    frag = vec4(ink * a + base * base_a * (1.0 - a), a + base_a * (1.0 - a));
}
"#;

/// GLSL compiles run so far on this process's GL thread(s). The layer
/// compares it with the count at its last [`release_shader_compiler`] to
/// release Mesa's compiler state once after each burst of compiles.
static SHADER_COMPILES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many shaders have been compiled so far.
pub fn shader_compiles() -> u64 {
    SHADER_COMPILES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Tell the driver no more shaders are expected for now. On Mesa this drops
/// the context's reference to the GLSL built-in function library and type
/// singleton (`_mesa_glsl_builtin_functions_decref`), a large ralloc'd IR
/// tree that otherwise stays resident for the life of the process; the next
/// compile rebuilds it on demand, so this only costs time on a later compile.
/// A no-op on drivers without the entry point. The context must be current.
pub unsafe fn release_shader_compiler() {
    if gl::ReleaseShaderCompiler::is_loaded() {
        gl::ReleaseShaderCompiler();
    }
}

unsafe fn compile(kind: u32, header: &str, body: &str) -> Result<u32> {
    SHADER_COMPILES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
    detach_and_delete(program, vs, fs);
    let mut ok = 0;
    gl::GetProgramiv(program, gl::LINK_STATUS, &mut ok);
    if ok == 0 {
        gl::DeleteProgram(program);
        return Err(anyhow!("shader program failed to link"));
    }
    Ok(program)
}

/// After `glLinkProgram` the program owns its linked code. Detaching lets the
/// already-deleted shader objects actually be freed (Mesa keeps a deleted but
/// attached `gl_shader`, with its source and compiled IR, until the program
/// is deleted); a linked program never needs its shader objects again.
unsafe fn detach_and_delete(program: u32, vs: u32, fs: u32) {
    gl::DetachShader(program, vs);
    gl::DetachShader(program, fs);
    gl::DeleteShader(vs);
    gl::DeleteShader(fs);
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
thread_local! {
    static FORCE_HORIZON_SHADER_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FORCE_SCENE_SHADER_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

unsafe fn build_program(gles: bool, vertex: &str, fragment: &str) -> Result<u32> {
    let header = shader_header(gles);
    let vs = compile(gl::VERTEX_SHADER, header, vertex)?;
    let fs = match compile(gl::FRAGMENT_SHADER, header, fragment) {
        Ok(fs) => fs,
        Err(error) => {
            gl::DeleteShader(vs);
            return Err(error);
        }
    };
    link(vs, fs)
}

impl Pass1Target {
    unsafe fn new(gles: bool) -> Result<Self> {
        let composite = crate::gpu_scene::composite_fragment(FRAGMENT)
            .ok_or_else(|| anyhow!("composite mark missing"))?;
        #[cfg(test)]
        let composite = if FORCE_HORIZON_SHADER_FAILURE.with(|f| f.get()) {
            "deliberately invalid GLSL".to_string()
        } else {
            composite
        };
        let composite_program = build_program(gles, VERTEX, &composite)?;
        gl::UseProgram(composite_program);
        gl::Uniform1i(uniform(composite_program, "u_fg"), 0);
        gl::Uniform1i(uniform(composite_program, "u_bg"), 1);
        gl::Uniform1i(uniform(composite_program, "u_atlas"), 2);
        gl::Uniform1i(uniform(composite_program, "u_disk"), 3);
        gl::Uniform1i(uniform(composite_program, "u_grade"), GRADE_UNIT);
        let mut fbo = 0;
        gl::GenFramebuffers(1, &mut fbo);
        let mut depth_rbo = 0;
        gl::GenRenderbuffers(1, &mut depth_rbo);
        let u = |n| uniform(composite_program, n);
        Ok(Self {
            composite_program,
            fbo,
            color_tex: new_texture(),
            depth_rbo,
            size: (0, 0),
            has_depth: false,
            c_size: u("u_size"),
            c_grid: u("u_grid"),
            c_cell: u("u_cell"),
            c_atlas_shift: u("u_atlas_shift"),
            c_opaque: u("u_opaque"),
            c_bg_used: u("u_bg_used"),
            c_hbounds: u("u_hbounds"),
            c_glyph_count: u("u_glyph_count"),
            c_glyph_slots: u("u_glyph_slots"),
            c_cached: None,
        })
    }

    /// Size the Pass-1 color texture (and depth renderbuffer when `need_depth`)
    /// to `(cols, rows)` and verify FBO completeness, falling back from
    /// `DEPTH_COMPONENT24` to `DEPTH_COMPONENT16` if needed.
    unsafe fn ensure_target(&mut self, cols: i32, rows: i32, need_depth: bool) -> bool {
        if self.size != (cols, rows) || (need_depth && !self.has_depth) {
            gl::BindTexture(gl::TEXTURE_2D, self.color_tex);
            gl::TexImage2D(
                gl::TEXTURE_2D,
                0,
                gl::RGBA8 as i32,
                cols,
                rows,
                0,
                gl::RGBA,
                gl::UNSIGNED_BYTE,
                std::ptr::null(),
            );
            gl::BindFramebuffer(gl::FRAMEBUFFER, self.fbo);
            gl::FramebufferTexture2D(
                gl::FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                self.color_tex,
                0,
            );
            if need_depth || self.has_depth {
                gl::BindRenderbuffer(gl::RENDERBUFFER, self.depth_rbo);
                gl::RenderbufferStorage(gl::RENDERBUFFER, gl::DEPTH_COMPONENT24, cols, rows);
                gl::FramebufferRenderbuffer(
                    gl::FRAMEBUFFER,
                    gl::DEPTH_ATTACHMENT,
                    gl::RENDERBUFFER,
                    self.depth_rbo,
                );
                if gl::CheckFramebufferStatus(gl::FRAMEBUFFER) != gl::FRAMEBUFFER_COMPLETE {
                    gl::RenderbufferStorage(gl::RENDERBUFFER, gl::DEPTH_COMPONENT16, cols, rows);
                    gl::FramebufferRenderbuffer(
                        gl::FRAMEBUFFER,
                        gl::DEPTH_ATTACHMENT,
                        gl::RENDERBUFFER,
                        self.depth_rbo,
                    );
                    if gl::CheckFramebufferStatus(gl::FRAMEBUFFER) != gl::FRAMEBUFFER_COMPLETE {
                        gl::BindRenderbuffer(gl::RENDERBUFFER, 0);
                        return false;
                    }
                }
                gl::BindRenderbuffer(gl::RENDERBUFFER, 0);
                self.has_depth = true;
            } else if gl::CheckFramebufferStatus(gl::FRAMEBUFFER) != gl::FRAMEBUFFER_COMPLETE {
                return false;
            }
            self.size = (cols, rows);
        }
        true
    }

    unsafe fn release(&mut self) {
        gl::DeleteFramebuffers(1, &self.fbo);
        gl::DeleteRenderbuffers(1, &self.depth_rbo);
        gl::DeleteTextures(1, &self.color_tex);
        gl::DeleteProgram(self.composite_program);
    }
}

impl MeshGl {
    unsafe fn new() -> Self {
        let (mut vao, mut vbo, mut ebo) = (0, 0, 0);
        gl::GenVertexArrays(1, &mut vao);
        gl::GenBuffers(1, &mut vbo);
        gl::GenBuffers(1, &mut ebo);
        let stride = std::mem::size_of::<crate::gpu_scene::SceneVert>() as i32;
        gl::BindVertexArray(vao);
        gl::BindBuffer(gl::ARRAY_BUFFER, vbo);
        gl::EnableVertexAttribArray(0);
        gl::VertexAttribPointer(0, 3, gl::FLOAT, gl::FALSE, stride, std::ptr::null());
        gl::EnableVertexAttribArray(1);
        gl::VertexAttribPointer(1, 3, gl::FLOAT, gl::FALSE, stride, 12 as *const c_void);
        gl::EnableVertexAttribArray(2);
        gl::VertexAttribIPointer(2, 1, gl::UNSIGNED_INT, stride, 24 as *const c_void);
        gl::BindBuffer(gl::ELEMENT_ARRAY_BUFFER, ebo);
        gl::BindVertexArray(0);
        gl::BindBuffer(gl::ARRAY_BUFFER, 0);
        Self { vao, vbo, ebo }
    }

    /// Orphan and upload vertex (and optional index) buffers once per frame.
    unsafe fn upload(&self, verts: &[crate::gpu_scene::SceneVert], indices: &[u32]) {
        gl::BindVertexArray(self.vao);
        let vbytes = std::mem::size_of_val(verts) as isize;
        gl::BindBuffer(gl::ARRAY_BUFFER, self.vbo);
        gl::BufferData(gl::ARRAY_BUFFER, vbytes, std::ptr::null(), gl::STREAM_DRAW);
        if vbytes > 0 {
            gl::BufferSubData(gl::ARRAY_BUFFER, 0, vbytes, verts.as_ptr() as *const c_void);
        }
        if !indices.is_empty() {
            let ibytes = std::mem::size_of_val(indices) as isize;
            gl::BindBuffer(gl::ELEMENT_ARRAY_BUFFER, self.ebo);
            gl::BufferData(gl::ELEMENT_ARRAY_BUFFER, ibytes, std::ptr::null(), gl::STREAM_DRAW);
            gl::BufferSubData(gl::ELEMENT_ARRAY_BUFFER, 0, ibytes, indices.as_ptr() as *const c_void);
        }
    }

    unsafe fn draw_bound(&self, verts_len: usize, indices_len: usize) {
        if indices_len > 0 {
            gl::DrawElements(gl::TRIANGLES, indices_len as i32, gl::UNSIGNED_INT, std::ptr::null());
        } else if verts_len >= 3 {
            gl::DrawArrays(gl::TRIANGLES, 0, verts_len as i32);
        }
    }

    unsafe fn release(&mut self) {
        gl::DeleteVertexArrays(1, &self.vao);
        gl::DeleteBuffers(1, &self.vbo);
        gl::DeleteBuffers(1, &self.ebo);
    }
}

impl HorizonProg {
    unsafe fn new(gles: bool) -> Result<Self> {
        #[cfg(test)]
        let frag = if FORCE_HORIZON_SHADER_FAILURE.with(|f| f.get()) {
            "deliberately invalid GLSL"
        } else {
            crate::horizon_gpu::DISK_FRAGMENT
        };
        #[cfg(not(test))]
        let frag = crate::horizon_gpu::DISK_FRAGMENT;
        let program = build_program(gles, VERTEX, frag)?;
        gl::UseProgram(program);
        gl::Uniform1i(uniform(program, "u_fg"), 0);
        gl::Uniform1i(uniform(program, "u_bg"), 1);
        let u = |n| uniform(program, n);
        Ok(Self {
            program,
            d_bg_used: u("u_bg_used"),
            d_cam_pos: u("u_cam_pos"),
            d_cam_right: u("u_cam_right"),
            d_cam_up: u("u_cam_up"),
            d_cam_fwd: u("u_cam_fwd"),
            d_cam: u("u_cam"),
            d_params: u("u_params"),
            d_spot_count: u("u_spot_count"),
            d_spots: u("u_spots"),
        })
    }

    unsafe fn release(&mut self) {
        gl::DeleteProgram(self.program);
    }
}

impl CanyonProg {
    unsafe fn new(gles: bool) -> Result<Self> {
        #[cfg(test)]
        let frag = if FORCE_SCENE_SHADER_FAILURE.with(|f| f.get()) {
            "deliberately invalid GLSL"
        } else {
            crate::gpu_scene::CANYON_FRAGMENT
        };
        #[cfg(not(test))]
        let frag = crate::gpu_scene::CANYON_FRAGMENT;
        let program = build_program(gles, crate::gpu_scene::MESH_VERTEX, frag)?;
        gl::UseProgram(program);
        gl::Uniform1i(uniform(program, "u_bg"), 1);
        gl::Uniform1i(uniform(program, "u_ramp"), 4);
        let ramp_tex = new_texture();
        let ramp = crate::scenes3d::canyon_ramp();
        let mut rgba = [0u8; 256 * 4];
        for (i, &(r, g, b)) in ramp.iter().enumerate() {
            rgba[i * 4] = r;
            rgba[i * 4 + 1] = g;
            rgba[i * 4 + 2] = b;
            rgba[i * 4 + 3] = 255;
        }
        gl::PixelStorei(gl::UNPACK_ALIGNMENT, 1);
        gl::BindTexture(gl::TEXTURE_2D, ramp_tex);
        gl::TexImage2D(
            gl::TEXTURE_2D,
            0,
            gl::RGBA8 as i32,
            256,
            1,
            0,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            rgba.as_ptr() as *const c_void,
        );
        let u = |n| uniform(program, n);
        Ok(Self {
            program,
            ramp_tex,
            u_cols: u("u_cols"),
            u_rows: u("u_rows"),
            u_near: u("u_near"),
            u_bg_used: u("u_bg_used"),
            u_depth_scale: u("u_depth_scale"),
            u_water: u("u_water"),
            u_peak: u("u_peak"),
        })
    }

    unsafe fn release(&mut self) {
        gl::DeleteTextures(1, &self.ramp_tex);
        gl::DeleteProgram(self.program);
    }
}

impl NeonAvenueProg {
    unsafe fn new(gles: bool) -> Result<Self> {
        #[cfg(test)]
        let frag = if FORCE_SCENE_SHADER_FAILURE.with(|f| f.get()) {
            "deliberately invalid GLSL"
        } else {
            crate::gpu_scene::NEON_AVENUE_FRAGMENT
        };
        #[cfg(not(test))]
        let frag = crate::gpu_scene::NEON_AVENUE_FRAGMENT;
        let program = build_program(gles, crate::gpu_scene::MESH_VERTEX, frag)?;
        gl::UseProgram(program);
        gl::Uniform1i(uniform(program, "u_bg"), 1);
        gl::Uniform1i(uniform(program, "u_lots"), 4);
        let lots_tex = new_texture();
        let u = |n| uniform(program, n);
        Ok(Self {
            program,
            lots_tex,
            lots_cap: (0, 0),
            u_cols: u("u_cols"),
            u_rows: u("u_rows"),
            u_near: u("u_near"),
            u_bg_used: u("u_bg_used"),
            u_depth_scale: u("u_depth_scale"),
            u_time: u("u_time"),
            u_params0: u("u_params0"),
            u_params1: u("u_params1"),
            u_wall_tone: u("u_wall_tone"),
            u_wall_dim: u("u_wall_dim"),
            u_ground: u("u_ground"),
            u_scan: u("u_scan"),
            u_lot_info: u("u_lot_info"),
            u_wave_count: u("u_wave_count"),
            u_waves: u("u_waves"),
        })
    }

    unsafe fn release(&mut self) {
        gl::DeleteTextures(1, &self.lots_tex);
        gl::DeleteProgram(self.program);
    }
}

impl AbyssProg {
    unsafe fn new(gles: bool) -> Result<Self> {
        #[cfg(test)]
        let shaft_frag = if FORCE_SCENE_SHADER_FAILURE.with(|f| f.get()) {
            "deliberately invalid GLSL"
        } else {
            crate::gpu_scene::ABYSS_SHAFT_FRAGMENT
        };
        #[cfg(not(test))]
        let shaft_frag = crate::gpu_scene::ABYSS_SHAFT_FRAGMENT;
        let shaft_program = build_program(gles, VERTEX, shaft_frag)?;
        let sand_program = match build_program(gles, crate::gpu_scene::MESH_VERTEX, crate::gpu_scene::ABYSS_SAND_FRAGMENT) {
            Ok(p) => p,
            Err(error) => {
                gl::DeleteProgram(shaft_program);
                return Err(error);
            }
        };
        let rock_program = match build_program(gles, crate::gpu_scene::MESH_VERTEX, crate::gpu_scene::ABYSS_ROCK_FRAGMENT) {
            Ok(p) => p,
            Err(error) => {
                gl::DeleteProgram(shaft_program);
                gl::DeleteProgram(sand_program);
                return Err(error);
            }
        };
        gl::UseProgram(shaft_program);
        gl::Uniform1i(uniform(shaft_program, "u_bg"), 1);
        gl::Uniform1i(uniform(shaft_program, "u_shafts"), 4);
        gl::UseProgram(sand_program);
        gl::Uniform1i(uniform(sand_program, "u_bg"), 1);
        gl::UseProgram(rock_program);
        gl::Uniform1i(uniform(rock_program, "u_bg"), 1);
        gl::Uniform1i(uniform(rock_program, "u_rocks"), 5);
        let shafts_tex = new_texture();
        let rocks_tex = new_texture();
        let ush = |n| uniform(shaft_program, n);
        let usa = |n| uniform(sand_program, n);
        let urk = |n| uniform(rock_program, n);
        Ok(Self {
            shaft_program,
            sand_program,
            rock_program,
            shafts_tex,
            rocks_tex,
            shafts_cap: (0, 0),
            rocks_cap: (0, 0),
            sh_bg_used: ush("u_bg_used"),
            sh_depth_scale: ush("u_depth_scale"),
            sh_top: ush("u_top"),
            sh_tick: ush("u_tick"),
            sh_base: ush("u_shaft_base"),
            sh_max_k: ush("u_shaft_max_k"),
            sh_x_step: ush("u_x_step"),
            sh_gaze_x_off: ush("u_gaze_x_off"),
            sh_treble_boost: ush("u_treble_boost"),
            sa_cols: usa("u_cols"),
            sa_rows: usa("u_rows"),
            sa_near: usa("u_near"),
            sa_bg_used: usa("u_bg_used"),
            sa_depth_scale: usa("u_depth_scale"),
            rk_cols: urk("u_cols"),
            rk_rows: urk("u_rows"),
            rk_near: urk("u_near"),
            rk_bg_used: urk("u_bg_used"),
            rk_depth_scale: urk("u_depth_scale"),
            rk_time: urk("u_time"),
            rk_caustic_gain: urk("u_caustic_gain"),
            rk_cam_pos: urk("u_cam_pos"),
            rk_cam_right: urk("u_cam_right"),
            rk_cam_up: urk("u_cam_up"),
            rk_cam_fwd: urk("u_cam_fwd"),
            rk_cam: urk("u_cam"),
            rk_lamp: urk("u_lamp"),
            rk_wave_count: urk("u_wave_count"),
            rk_waves: urk("u_waves"),
        })
    }

    unsafe fn release(&mut self) {
        gl::DeleteTextures(2, [self.shafts_tex, self.rocks_tex].as_ptr());
        gl::DeleteProgram(self.shaft_program);
        gl::DeleteProgram(self.sand_program);
        gl::DeleteProgram(self.rock_program);
    }
}

/// Portable depth clear value (GLES 3.0 only has `ClearDepthf`; strict GL 3.3
/// Core only has `ClearDepth`).
unsafe fn clear_depth_one(gles: bool) {
    if gles || gl::ClearDepthf::is_loaded() {
        gl::ClearDepthf(1.0);
    } else {
        gl::ClearDepth(1.0);
    }
}

/// Discard the Pass-1 depth attachment on tile-based GPUs (Apple AGX, Mali,
/// Adreno) after drawing so depth never flushes to RAM.
unsafe fn invalidate_depth_fb(gles: bool) {
    if !gles || !gl::InvalidateFramebuffer::is_loaded() {
        return;
    }
    let attachment = gl::DEPTH_ATTACHMENT;
    gl::InvalidateFramebuffer(gl::FRAMEBUFFER, 1, &attachment);
}

/// Discard the color of a known draw framebuffer before every pixel of it is
/// redrawn: tile-based GPUs (Apple AGX, Mali, Adreno, PowerVR) then skip
/// loading the old frame into tile memory. GLES 3.0 core only.
unsafe fn invalidate_color_fb(gles: bool, fb: u32) {
    if !gles || !gl::InvalidateFramebuffer::is_loaded() {
        return;
    }
    let attachment = if fb == 0 { gl::COLOR } else { gl::COLOR_ATTACHMENT0 };
    gl::InvalidateFramebuffer(gl::DRAW_FRAMEBUFFER, 1, &attachment);
}

unsafe fn invalidate_color(gles: bool, known_fb: Option<u32>) {
    if !gles || !gl::InvalidateFramebuffer::is_loaded() {
        return;
    }
    let fb = match known_fb {
        Some(fb) => fb,
        None => {
            let mut fb = 0;
            gl::GetIntegerv(gl::DRAW_FRAMEBUFFER_BINDING, &mut fb);
            fb as u32
        }
    };
    invalidate_color_fb(gles, fb);
}

/// Whether the viewport is the whole `width x height` surface.
unsafe fn viewport_is(width: i32, height: i32, known_vp: Option<[i32; 4]>) -> bool {
    let v = match known_vp {
        Some(vp) => vp,
        None => {
            let mut v = [0i32; 4];
            gl::GetIntegerv(gl::VIEWPORT, v.as_mut_ptr());
            v
        }
    };
    v == [0, 0, width, height]
}

/// Upload `w x h` texels of `format`/`FLOAT` to the bound 2D texture, keeping
/// its storage: `TexImage2D` runs only when the frame outgrows `cap` (Mesa
/// crocus and AGX otherwise reallocate a buffer object on every frame). Widths
/// grow to a power of two up to 2048, the GLES 3.0 minimum texture size, and
/// exactly past it. Every shader reads these with `texelFetch` at indices
/// inside the uploaded `w x h`, so texels past it are never sampled.
unsafe fn upload_float_texels(cap: &mut (i32, i32), internal: u32, format: u32, w: i32, h: i32, data: *const c_void) {
    if w > cap.0 || h > cap.1 {
        let grow = |need: i32, have: i32| {
            let need = need.max(have).max(1);
            if need <= 2048 { (need as u32).next_power_of_two() as i32 } else { need }
        };
        *cap = (grow(w, cap.0), grow(h, cap.1));
        gl::TexImage2D(gl::TEXTURE_2D, 0, internal as i32, cap.0, cap.1, 0, format, gl::FLOAT, std::ptr::null());
    }
    gl::TexSubImage2D(gl::TEXTURE_2D, 0, 0, 0, w, h, format, gl::FLOAT, data);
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
        detach_and_delete(program, vs, fs);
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
        gl::Uniform1i(loc("u_grade"), GRADE_UNIT);
        let mut vao = 0;
        gl::GenVertexArrays(1, &mut vao);
        let axis = if axis_requested {
            match crate::gpu_axis_lookup::AxisLookup::new(program) {
                Ok(axis) => Some(axis),
                Err(error) => { gl::DeleteVertexArrays(1, &vao); gl::DeleteProgram(program); return Err(anyhow!(error)); }
            }
        } else { None };
        let fg_tex = new_texture();
        let bg_tex = new_texture();
        let dummy_bg = [0u8; 4];
        gl::TexImage2D(gl::TEXTURE_2D, 0, gl::RGBA8 as i32, 1, 1, 0, gl::RGBA, gl::UNSIGNED_BYTE, dummy_bg.as_ptr() as *const c_void);
        let atlas_tex = new_texture();
        Ok(Self {
            owner_context: eglGetCurrentContext(),
            profile, backend: profile, initialization_fallback: None, draw_fallback: None,
            axis,
            timer:None, timer_events:vec![],
            program,
            grade: None,
            grade_sent: Vec::new(),
            vao,
            fg_tex,
            bg_tex,
            atlas_tex,
            atlas_size: (0, 0),
            grid: (0, 0),
            bg_tex_size: (1, 1),
            u_size: loc("u_size"),
            u_grid: loc("u_grid"),
            u_cell: loc("u_cell"),
            u_atlas_shift: loc("u_atlas_shift"),
            u_opaque: loc("u_opaque"),
            u_bg_used: loc("u_bg_used"),
            cached_uniforms: None,
            upload_bands: Vec::with_capacity(MAX_UPLOAD_BANDS),
            known_target: None,
            cell_upload_cache: None,
            last_cell_upload_bytes: [0;2],
            instanced_cells,
            u_cells_mode: loc("u_cells_mode"),
            u_cell_range: loc("u_cell_range"),
            clipped_cells,
            last_draw_totals: [0;2],
            last_draw_work: [0;3],
            gles,
            bg_tex_zero: true,
            pass1: ProgState::Untried,
            mesh: None,
            horizon_prog: ProgState::Untried,
            canyon_prog: ProgState::Untried,
            neon_prog: ProgState::Untried,
            abyss_prog: ProgState::Untried,
            scene_frame: None,
            runtime_failed_mask: 0,
            last_horizon_cells: 0,
        })
    }

    /// Compile the Pass-1 + Pass-2 shaders for `kind` on first use; true once
    /// they are ready. A failure is final: the scene stays on CPU.
    ///
    /// # Safety
    /// The pipeline's context must be current.
    pub unsafe fn ensure_scene(&mut self, kind: crate::gpu_scene::SceneKind) -> bool {
        if let ProgState::Untried = self.pass1 {
            self.pass1 = match Pass1Target::new(self.gles) {
                Ok(t) => ProgState::Ready(t),
                Err(error) => {
                    eprintln!("pass-1 composite shader unavailable ({error}); using CPU");
                    while gl::GetError() != gl::NO_ERROR {}
                    ProgState::Failed
                }
            };
        }
        if !self.pass1.is_ready() {
            return false;
        }
        match kind {
            crate::gpu_scene::SceneKind::Horizon => {
                if let ProgState::Untried = self.horizon_prog {
                    self.horizon_prog = match HorizonProg::new(self.gles) {
                        Ok(p) => ProgState::Ready(p),
                        Err(error) => {
                            eprintln!("event horizon shader unavailable ({error}); tracing on the CPU");
                            while gl::GetError() != gl::NO_ERROR {}
                            ProgState::Failed
                        }
                    };
                }
                self.horizon_prog.is_ready()
            }
            crate::gpu_scene::SceneKind::Canyon => {
                if let ProgState::Untried = self.canyon_prog {
                    if self.mesh.is_none() {
                        self.mesh = Some(MeshGl::new());
                    }
                    self.canyon_prog = match CanyonProg::new(self.gles) {
                        Ok(p) => ProgState::Ready(p),
                        Err(error) => {
                            eprintln!("load-canyon shader unavailable ({error}); rasterizing on the CPU");
                            while gl::GetError() != gl::NO_ERROR {}
                            ProgState::Failed
                        }
                    };
                }
                self.canyon_prog.is_ready()
            }
            crate::gpu_scene::SceneKind::NeonAvenue => {
                if let ProgState::Untried = self.neon_prog {
                    if self.mesh.is_none() {
                        self.mesh = Some(MeshGl::new());
                    }
                    self.neon_prog = match NeonAvenueProg::new(self.gles) {
                        Ok(p) => ProgState::Ready(p),
                        Err(error) => {
                            eprintln!("neon-avenue shader unavailable ({error}); rasterizing on the CPU");
                            while gl::GetError() != gl::NO_ERROR {}
                            ProgState::Failed
                        }
                    };
                }
                self.neon_prog.is_ready()
            }
            crate::gpu_scene::SceneKind::Abyss => {
                if let ProgState::Untried = self.abyss_prog {
                    if self.mesh.is_none() {
                        self.mesh = Some(MeshGl::new());
                    }
                    self.abyss_prog = match AbyssProg::new(self.gles) {
                        Ok(p) => ProgState::Ready(p),
                        Err(error) => {
                            eprintln!("abyss shader unavailable ({error}); rasterizing on the CPU");
                            while gl::GetError() != gl::NO_ERROR {}
                            ProgState::Failed
                        }
                    };
                }
                self.abyss_prog.is_ready()
            }
        }
    }

    pub fn scene_ready(&self, kind: crate::gpu_scene::SceneKind) -> bool {
        if !self.pass1.is_ready() {
            return false;
        }
        match kind {
            crate::gpu_scene::SceneKind::Horizon => self.horizon_prog.is_ready(),
            crate::gpu_scene::SceneKind::Canyon => self.canyon_prog.is_ready() && self.mesh.is_some(),
            crate::gpu_scene::SceneKind::NeonAvenue => self.neon_prog.is_ready() && self.mesh.is_some(),
            crate::gpu_scene::SceneKind::Abyss => self.abyss_prog.is_ready() && self.mesh.is_some(),
        }
    }

    /// Consume any scene-kind failure bits recorded at runtime (e.g. FBO incomplete).
    pub fn take_runtime_failure_mask(&mut self) -> u8 {
        std::mem::take(&mut self.runtime_failed_mask)
    }

    /// Set the Pass-1 scene frame to composite on the next draws.
    pub fn set_scene_frame(&mut self, frame: Option<std::sync::Arc<crate::gpu_scene::GpuSceneFrame>>) {
        self.scene_frame = frame;
    }

    /// Compile the Event Horizon programs on first use; true once they run.
    /// A failure is final: the scene keeps its CPU ray trace.
    ///
    /// # Safety
    /// The pipeline's context must be current.
    #[allow(dead_code)]
    pub unsafe fn ensure_horizon(&mut self) -> bool {
        self.ensure_scene(crate::gpu_scene::SceneKind::Horizon)
    }

    #[allow(dead_code)]
    pub fn horizon_ready(&self) -> bool {
        self.scene_ready(crate::gpu_scene::SceneKind::Horizon)
    }

    /// The disk the next draws trace and composite; `None` for none.
    #[allow(dead_code)]
    pub fn set_horizon_frame(&mut self, frame: Option<crate::horizon_gpu::HorizonGpuFrame>) {
        self.scene_frame = frame.map(|f| std::sync::Arc::new(crate::gpu_scene::GpuSceneFrame::Horizon(f)));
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

    /// Draw every cell's color as `table` maps it (see `theme_grade`).
    ///
    /// # Safety
    /// The pipeline's context must be current.
    pub unsafe fn set_grade(&mut self, table: &[u8]) {
        let n = crate::theme_grade::SIZE as i32;
        assert_eq!(table.len(), (n * n * n * 4) as usize);
        let paper = [table[0], table[1], table[2]].map(|v| v as f32 / 255.);
        let known = self.grade.map(|(tex, _)| tex);
        let tex = known.unwrap_or_else(|| {
            let mut tex = 0;
            gl::GenTextures(1, &mut tex);
            tex
        });
        gl::ActiveTexture(gl::TEXTURE0 + GRADE_UNIT as u32);
        gl::BindTexture(gl::TEXTURE_3D, tex);
        gl::PixelStorei(gl::UNPACK_ALIGNMENT, 1);
        if known.is_none() {
            for (key, value) in [(gl::TEXTURE_MIN_FILTER, gl::LINEAR), (gl::TEXTURE_MAG_FILTER, gl::LINEAR),
                (gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE), (gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE), (gl::TEXTURE_WRAP_R, gl::CLAMP_TO_EDGE)] {
                gl::TexParameteri(gl::TEXTURE_3D, key, value as i32);
            }
            gl::TexParameteri(gl::TEXTURE_3D, gl::TEXTURE_MAX_LEVEL, 0);
            gl::TexImage3D(gl::TEXTURE_3D, 0, gl::RGBA8 as i32, n, n, n, 0, gl::RGBA, gl::UNSIGNED_BYTE, table.as_ptr() as *const c_void);
        } else {
            gl::TexSubImage3D(gl::TEXTURE_3D, 0, 0, 0, 0, n, n, n, gl::RGBA, gl::UNSIGNED_BYTE, table.as_ptr() as *const c_void);
        }
        gl::ActiveTexture(gl::TEXTURE0);
        self.grade = Some((tex, paper));
        self.grade_sent.clear();
    }

    /// Point `program`, which must be in use, at the theme's table. It stays
    /// bound to its own unit from `set_grade` on.
    unsafe fn send_grade(grade: Option<(u32, [f32; 3])>, sent: &mut Vec<u32>, program: u32) {
        if let Some((_, paper)) = grade.filter(|_| !sent.contains(&program)) {
            gl::Uniform1i(uniform(program, "u_grade_on"), 1);
            gl::Uniform3f(uniform(program, "u_paper"), paper[0], paper[1], paper[2]);
            sent.push(program);
        }
    }

    /// Record the currently bound framebuffer and viewport when the caller
    /// controls them directly (e.g. `wl_layer`), eliminating per-frame
    /// `glGetIntegerv` driver stalls. Pass `None` when drawing into an external
    /// FBO (GTK GLArea / tests).
    pub fn set_target_state(&mut self, target: Option<(u32, [i32; 4])>) {
        self.known_target = target;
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
        let alloc_rows = grid.atlas_alloc_rows.min(grid.atlas_rows).max(1);
        let target_atlas = (grid.atlas_cols * grid.cell_w, alloc_rows * grid.cell_h);
        if grid.atlas_reset {
            grid.atlas_reset = false;
            grid.atlas_grow = false;
            gl::BindTexture(gl::TEXTURE_2D, self.atlas_tex);
            gl::TexImage2D(gl::TEXTURE_2D, 0, gl::R8 as i32, target_atlas.0, target_atlas.1, 0,
                gl::RED, gl::UNSIGNED_BYTE, std::ptr::null());
            self.atlas_size = target_atlas;
        } else if grid.atlas_grow || self.atlas_size != target_atlas {
            grid.atlas_grow = false;
            gl::BindTexture(gl::TEXTURE_2D, self.atlas_tex);
            gl::TexImage2D(gl::TEXTURE_2D, 0, gl::R8 as i32, target_atlas.0, target_atlas.1, 0,
                gl::RED, gl::UNSIGNED_BYTE, std::ptr::null());
            self.atlas_size = target_atlas;
            for (idx, mask) in grid.atlas_masks.iter().enumerate() {
                let slot = (idx + 1) as i32;
                let x = (slot % grid.atlas_cols) * grid.cell_w;
                let y = (slot / grid.atlas_cols) * grid.cell_h;
                gl::TexSubImage2D(gl::TEXTURE_2D, 0, x, y, grid.cell_w, grid.cell_h,
                    gl::RED, gl::UNSIGNED_BYTE, mask.as_ptr() as *const c_void);
            }
            grid.pending_masks.clear();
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
            // never allocates or sends its bg plane).
            let incremental = grid.dirty_rows_valid && !resized && !grid.unsynced && self.cell_upload_cache.is_none();
            let row_bytes = cols as usize * 4;
            // Plane 0: foreground
            if sent[0] {
                if resized {
                    gl::BindTexture(gl::TEXTURE_2D, self.fg_tex);
                    gl::TexImage2D(gl::TEXTURE_2D, 0, gl::RGBA8 as i32, cols, rows, 0,
                        gl::RGBA, gl::UNSIGNED_BYTE, grid.fg.as_ptr() as *const c_void);
                    self.last_cell_upload_bytes[0] = grid.fg.len();
                    grid.clear_plane_dirty_and_stale(0);
                } else if incremental {
                    grid.plan_upload_bands(0, &mut self.upload_bands);
                    if !self.upload_bands.is_empty() {
                        gl::BindTexture(gl::TEXTURE_2D, self.fg_tex);
                        for &(first, end) in &self.upload_bands {
                            let bytes = &grid.fg[first * row_bytes..end * row_bytes];
                            self.last_cell_upload_bytes[0] += bytes.len();
                            gl::TexSubImage2D(gl::TEXTURE_2D, 0, 0, first as i32, cols, (end - first) as i32,
                                gl::RGBA, gl::UNSIGNED_BYTE, bytes.as_ptr() as *const c_void);
                        }
                    }
                } else {
                    gl::BindTexture(gl::TEXTURE_2D, self.fg_tex);
                    gl::TexSubImage2D(gl::TEXTURE_2D, 0, 0, 0, cols, rows,
                        gl::RGBA, gl::UNSIGNED_BYTE, grid.fg.as_ptr() as *const c_void);
                    self.last_cell_upload_bytes[0] = grid.fg.len();
                    grid.clear_plane_dirty_and_stale(0);
                }
            }
            // Plane 1: background (lazily allocated; stays 1x1 dummy until first bg cell)
            if sent[1] {
                if !grid.bg_used && self.bg_tex_zero && (!resized || self.bg_tex_size == (1, 1)) {
                    // Zero plane over a zero (or 1x1 dummy) texture: nothing to send.
                    grid.clear_plane_dirty_and_stale(1);
                } else if grid.bg.is_empty() || (!grid.bg_used && resized) {
                    // Previously allocated bg texture is no longer needed; shrink to 1x1 dummy.
                    let dummy = [0u8; 4];
                    gl::BindTexture(gl::TEXTURE_2D, self.bg_tex);
                    gl::TexImage2D(gl::TEXTURE_2D, 0, gl::RGBA8 as i32, 1, 1, 0,
                        gl::RGBA, gl::UNSIGNED_BYTE, dummy.as_ptr() as *const c_void);
                    self.bg_tex_size = (1, 1);
                    self.bg_tex_zero = true;
                    grid.clear_plane_dirty_and_stale(1);
                } else if self.bg_tex_size != (cols, rows) {
                    gl::BindTexture(gl::TEXTURE_2D, self.bg_tex);
                    gl::TexImage2D(gl::TEXTURE_2D, 0, gl::RGBA8 as i32, cols, rows, 0,
                        gl::RGBA, gl::UNSIGNED_BYTE, grid.bg.as_ptr() as *const c_void);
                    self.bg_tex_size = (cols, rows);
                    self.bg_tex_zero = !grid.bg_used;
                    self.last_cell_upload_bytes[1] = grid.bg.len();
                    grid.clear_plane_dirty_and_stale(1);
                } else if incremental {
                    grid.plan_upload_bands(1, &mut self.upload_bands);
                    if !self.upload_bands.is_empty() {
                        gl::BindTexture(gl::TEXTURE_2D, self.bg_tex);
                        for &(first, end) in &self.upload_bands {
                            let bytes = &grid.bg[first * row_bytes..end * row_bytes];
                            self.last_cell_upload_bytes[1] += bytes.len();
                            gl::TexSubImage2D(gl::TEXTURE_2D, 0, 0, first as i32, cols, (end - first) as i32,
                                gl::RGBA, gl::UNSIGNED_BYTE, bytes.as_ptr() as *const c_void);
                        }
                    }
                    if !grid.bg_used && !grid.stale_any[1] {
                        self.bg_tex_zero = true;
                    } else if grid.bg_used {
                        self.bg_tex_zero = false;
                    }
                } else {
                    gl::BindTexture(gl::TEXTURE_2D, self.bg_tex);
                    gl::TexSubImage2D(gl::TEXTURE_2D, 0, 0, 0, cols, rows,
                        gl::RGBA, gl::UNSIGNED_BYTE, grid.bg.as_ptr() as *const c_void);
                    self.bg_tex_zero = !grid.bg_used;
                    self.last_cell_upload_bytes[1] = grid.bg.len();
                    grid.clear_plane_dirty_and_stale(1);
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
            grid.dirty_rows_valid = !grid.unsynced;
            self.grid = (cols, rows);
        }
        if let Some(axis)=self.axis.as_mut(){axis.ensure(grid.width,grid.height,cols,rows);}
        if let Some(timer)=self.timer.as_mut(){timer.after_upload();}
        gl::Disable(gl::BLEND);
        self.last_horizon_cells = 0;
        let bg_active = grid.bg_used && self.bg_tex_size == (cols, rows);
        let active_scene = self.scene_frame.as_ref().and_then(|f| {
            let ok = f.has_pass1()
                && (f.cols() as i32, f.rows() as i32) == (cols, rows)
                && grid.glyph_slots.len() == f.glyphs().len()
                && self.scene_ready(f.kind());
            ok.then(|| std::sync::Arc::clone(f))
        });
        if let Some(frame) = active_scene {
            self.draw_scene(grid, opaque, bg_active, clip, &frame);
            if let Some(timer)=self.timer.as_mut(){timer.end();}
            return;
        }
        gl::UseProgram(self.program);
        Self::send_grade(self.grade, &mut self.grade_sent, self.program);
        let want_uniforms = ((grid.width, grid.height), (cols, rows), (grid.cell_w, grid.cell_h), grid.atlas_cols, opaque, bg_active);
        match self.cached_uniforms {
            Some(prev) if prev == want_uniforms => {}
            prev => {
                if prev.is_none_or(|p| p.0 != want_uniforms.0) {
                    gl::Uniform2f(self.u_size, grid.width as f32, grid.height as f32);
                }
                if prev.is_none_or(|p| p.1 != want_uniforms.1) {
                    gl::Uniform2f(self.u_grid, cols as f32, rows as f32);
                }
                if prev.is_none_or(|p| p.2 != want_uniforms.2) {
                    gl::Uniform2f(self.u_cell, grid.cell_w as f32, grid.cell_h as f32);
                }
                if prev.is_none_or(|p| p.3 != want_uniforms.3) {
                    gl::Uniform1i(self.u_atlas_shift, grid.atlas_shift());
                }
                if prev.is_none_or(|p| p.4 != want_uniforms.4) {
                    gl::Uniform1i(self.u_opaque, opaque as i32);
                }
                if prev.is_none_or(|p| p.5 != want_uniforms.5) {
                    gl::Uniform1i(self.u_bg_used, bg_active as i32);
                }
                self.cached_uniforms = Some(want_uniforms);
            }
        }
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
                let (known_fb, known_vp) = match self.known_target {
                    Some((fb, vp)) => (Some(fb), Some(vp)),
                    None => (None, None),
                };
                if opaque && viewport_is(grid.width, grid.height, known_vp) {invalidate_color(self.gles, known_fb);}
                self.draw_cells(None);
            }
        }
        gl::BindVertexArray(0);
        gl::ActiveTexture(gl::TEXTURE0);
        if let Some(timer)=self.timer.as_mut(){timer.end();}
    }
}

impl GpuPipeline {
    /// Pass 1 renders the GPU scene (Event Horizon ray-traced disk or
    /// pre-projected cell mesh for Load Canyon / Neon Avenue) into the shared
    /// `cols x rows` FBO, scissored to visible cells; Pass 2 composites it with
    /// the sparse CPU cell textures and glyph atlas.
    unsafe fn draw_scene(
        &mut self,
        grid: &mut GpuGrid,
        opaque: bool,
        bg_active: bool,
        clip: Option<&[[i32; 4]]>,
        frame: &crate::gpu_scene::GpuSceneFrame,
    ) {
        use crate::gpu_scene::GpuSceneFrame;
        let (cols, rows) = (grid.cols as i32, grid.rows as i32);
        let glyph_count = grid.glyph_slots.len().min(crate::gpu_scene::MAX_GLYPH_SLOTS);
        if glyph_count == 0 {
            return;
        }
        let mut glyph_slots_i32 = [0i32; crate::gpu_scene::MAX_GLYPH_SLOTS];
        for (dst, &src) in glyph_slots_i32.iter_mut().zip(&grid.glyph_slots[..glyph_count]) {
            *dst = src as i32;
        }
        let bounds = match frame {
            GpuSceneFrame::Horizon(f) => {
                let [bx0, by0, bx1, by1] = f.disk_bounds;
                [
                    bx0.max(0) as usize,
                    by0.max(0) as usize,
                    (bx1.max(-1) + 1).min(cols) as usize,
                    (by1.max(-1) + 1).min(rows) as usize,
                ]
            }
            GpuSceneFrame::Canyon(_) | GpuSceneFrame::NeonAvenue(_) | GpuSceneFrame::Abyss(_) => {
                [0, 0, cols as usize, rows as usize]
            }
        };
        // Pass-1 cell regions: scene bounds intersected with what this draw shows.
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
            Some(rects) if rects.len() <= 16 => {
                for r in rects {
                    if let Some(c) = grid.cells_covering(*r) {
                        add(c);
                    }
                }
            }
            Some(rects) => {
                if let Some(c) = rects
                    .iter()
                    .filter_map(|r| grid.cells_covering(*r))
                    .reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
                {
                    add(c);
                }
            }
        }
        // One scissor box around every region: cell meshes are drawn once
        // under it instead of once per region (the clear and depth test give
        // each shown cell the same result either way; cells between regions
        // are shaded but never composited, since Pass 2 keeps to `clip`).
        let union = regions[..count].iter().copied().reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]);
        let union_cells = union.map_or(0, |u| ((u[2] - u[0]) * (u[3] - u[1])) as u64);
        let scissor_union = || {
            if let Some(u) = union {
                gl::Scissor(u[0] as i32, u[1] as i32, (u[2] - u[0]) as i32, (u[3] - u[1]) as i32);
            }
        };
        let ProgState::Ready(pass1) = &mut self.pass1 else { return };
        let need_depth = !matches!(frame, GpuSceneFrame::Horizon(_));
        if count > 0 {
            let (prev_fb, viewport) = match self.known_target {
                Some((fb, vp)) => (fb, vp),
                None => {
                    let mut fb = 0;
                    gl::GetIntegerv(gl::DRAW_FRAMEBUFFER_BINDING, &mut fb);
                    let mut vp = [0i32; 4];
                    gl::GetIntegerv(gl::VIEWPORT, vp.as_mut_ptr());
                    (fb as u32, vp)
                }
            };
            // Unbind color_tex from unit 3 before attaching/rendering to avoid feedback loops.
            gl::ActiveTexture(gl::TEXTURE3);
            gl::BindTexture(gl::TEXTURE_2D, 0);
            let target = pass1.ensure_target(cols, rows, need_depth);
            if !target {
                eprintln!("pass-1 FBO incomplete for {:?}; falling back to CPU", frame.kind());
                while gl::GetError() != gl::NO_ERROR {}
                self.runtime_failed_mask |= frame.kind().bit();
                gl::Disable(gl::DEPTH_TEST);
                gl::BindFramebuffer(gl::FRAMEBUFFER, prev_fb);
                gl::Viewport(viewport[0], viewport[1], viewport[2], viewport[3]);
                count = 0;
            } else {
                gl::BindFramebuffer(gl::FRAMEBUFFER, pass1.fbo);
                gl::Viewport(0, 0, cols, rows);
                gl::ActiveTexture(gl::TEXTURE0);
                gl::BindTexture(gl::TEXTURE_2D, self.fg_tex);
                gl::ActiveTexture(gl::TEXTURE1);
                gl::BindTexture(gl::TEXTURE_2D, self.bg_tex);
                match frame {
                    GpuSceneFrame::Horizon(hf) => {
                        if let ProgState::Ready(hp) = &self.horizon_prog {
                            invalidate_color_fb(self.gles, pass1.fbo);
                            gl::Disable(gl::DEPTH_TEST);
                            gl::DepthMask(gl::FALSE);
                            gl::BindVertexArray(self.vao);
                            gl::UseProgram(hp.program);
                            gl::Uniform1i(hp.d_bg_used, bg_active as i32);
                            let v3 = |loc, v: [f32; 3]| gl::Uniform3f(loc, v[0], v[1], v[2]);
                            v3(hp.d_cam_pos, hf.cam_pos);
                            v3(hp.d_cam_right, hf.cam_right);
                            v3(hp.d_cam_up, hf.cam_up);
                            v3(hp.d_cam_fwd, hf.cam_fwd);
                            gl::Uniform4f(hp.d_cam, hf.cam_f, hf.cam_cx, hf.cam_cy, hf.aspect);
                            gl::Uniform4f(hp.d_params, hf.hd, hf.time, hf.glow, hf.treble * 0.3 + hf.gulp * 0.6);
                            let spots = (hf.spot_count as usize).min(crate::horizon_gpu::MAX_SPOTS);
                            gl::Uniform1i(hp.d_spot_count, spots as i32);
                            if spots > 0 {
                                gl::Uniform4fv(hp.d_spots, spots as i32, hf.spots.as_ptr() as *const f32);
                            }
                            gl::Enable(gl::SCISSOR_TEST);
                            for r in &regions[..count] {
                                gl::Scissor(r[0] as i32, r[1] as i32, (r[2] - r[0]) as i32, (r[3] - r[1]) as i32);
                                gl::DrawArrays(gl::TRIANGLES, 0, 3);
                                self.last_horizon_cells += ((r[2] - r[0]) * (r[3] - r[1])) as u64;
                            }
                            gl::Disable(gl::SCISSOR_TEST);
                            gl::DepthMask(gl::TRUE);
                        }
                    }
                    GpuSceneFrame::Canyon(cf) => {
                        if let (ProgState::Ready(cp), Some(mesh)) = (&self.canyon_prog, self.mesh.as_ref()) {
                            gl::Enable(gl::DEPTH_TEST);
                            gl::DepthFunc(gl::LESS);
                            gl::DepthMask(gl::TRUE);
                            gl::Disable(gl::CULL_FACE);
                            gl::Disable(gl::BLEND);
                            gl::ClearColor(0.0, 0.0, 0.0, 0.0);
                            clear_depth_one(self.gles);
                            gl::ActiveTexture(gl::TEXTURE4);
                            gl::BindTexture(gl::TEXTURE_2D, cp.ramp_tex);
                            gl::UseProgram(cp.program);
                            gl::Uniform1f(cp.u_cols, cols as f32);
                            gl::Uniform1f(cp.u_rows, rows as f32);
                            gl::Uniform1f(cp.u_near, cf.near);
                            gl::Uniform1i(cp.u_bg_used, bg_active as i32);
                            gl::Uniform1f(cp.u_depth_scale, cf.depth_scale);
                            gl::Uniform1f(cp.u_water, cf.water);
                            gl::Uniform1f(cp.u_peak, cf.peak);
                            mesh.upload(&cf.verts, &cf.indices);
                            if clip.is_none() {
                                gl::Clear(gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT);
                                mesh.draw_bound(cf.verts.len(), cf.indices.len());
                                self.last_horizon_cells = (cols * rows) as u64;
                            } else {
                                gl::Enable(gl::SCISSOR_TEST);
                                scissor_union();
                                gl::Clear(gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT);
                                mesh.draw_bound(cf.verts.len(), cf.indices.len());
                                self.last_horizon_cells = union_cells;
                                gl::Disable(gl::SCISSOR_TEST);
                            }
                            invalidate_depth_fb(self.gles);
                            gl::Disable(gl::DEPTH_TEST);
                        }
                    }
                    GpuSceneFrame::NeonAvenue(nf) => {
                        if let (ProgState::Ready(np), Some(mesh)) = (&mut self.neon_prog, self.mesh.as_ref()) {
                            gl::Enable(gl::DEPTH_TEST);
                            gl::DepthFunc(gl::LESS);
                            gl::DepthMask(gl::TRUE);
                            gl::Disable(gl::CULL_FACE);
                            gl::Disable(gl::BLEND);
                            gl::ClearColor(0.0, 0.0, 0.0, 0.0);
                            clear_depth_one(self.gles);
                            gl::ActiveTexture(gl::TEXTURE4);
                            gl::BindTexture(gl::TEXTURE_2D, np.lots_tex);
                            let dummy_lots = [0.0f32; 8];
                            // The 1x2 zero block stands in when no (or a short) lot table came:
                            // never read `lot_count` texels out of an 8-float buffer.
                            let (lot_w, lot_ptr) = if nf.lot_count > 0 && nf.lot_texels.len() >= nf.lot_count as usize * 8 {
                                (nf.lot_count as i32, nf.lot_texels.as_ptr())
                            } else {
                                (1, dummy_lots.as_ptr())
                            };
                            // Row 0 then row 1, each `lot_w` texels: a tightly packed `lot_w x 2` block.
                            upload_float_texels(&mut np.lots_cap, gl::RGBA32F, gl::RGBA, lot_w, 2, lot_ptr as *const c_void);
                            gl::UseProgram(np.program);
                            gl::Uniform1f(np.u_cols, cols as f32);
                            gl::Uniform1f(np.u_rows, rows as f32);
                            gl::Uniform1f(np.u_near, nf.near);
                            gl::Uniform1i(np.u_bg_used, bg_active as i32);
                            gl::Uniform1f(np.u_depth_scale, nf.depth_scale);
                            gl::Uniform1f(np.u_time, nf.time);
                            gl::Uniform4f(np.u_params0, nf.params0[0], nf.params0[1], nf.params0[2], nf.params0[3]);
                            gl::Uniform4f(np.u_params1, nf.params1[0], nf.params1[1], nf.params1[2], nf.params1[3]);
                            gl::Uniform3f(np.u_wall_tone, nf.wall_tone[0], nf.wall_tone[1], nf.wall_tone[2]);
                            gl::Uniform3f(np.u_wall_dim, nf.wall_dim[0], nf.wall_dim[1], nf.wall_dim[2]);
                            gl::Uniform3f(np.u_ground, nf.ground[0], nf.ground[1], nf.ground[2]);
                            gl::Uniform4f(np.u_scan, nf.scan[0], nf.scan[1], nf.scan[2], nf.scan[3]);
                            gl::Uniform2i(np.u_lot_info, nf.first_lot, nf.lot_count as i32);
                            let wc = (nf.wave_count as usize).min(crate::gpu_scene::MAX_NEON_WAVES);
                            gl::Uniform1i(np.u_wave_count, wc as i32);
                            if wc > 0 {
                                gl::Uniform2fv(np.u_waves, wc as i32, nf.waves.as_ptr() as *const f32);
                            }
                            mesh.upload(&nf.verts, &nf.indices);
                            if clip.is_none() {
                                gl::Clear(gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT);
                                mesh.draw_bound(nf.verts.len(), nf.indices.len());
                                self.last_horizon_cells = (cols * rows) as u64;
                            } else {
                                gl::Enable(gl::SCISSOR_TEST);
                                scissor_union();
                                gl::Clear(gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT);
                                mesh.draw_bound(nf.verts.len(), nf.indices.len());
                                self.last_horizon_cells = union_cells;
                                gl::Disable(gl::SCISSOR_TEST);
                            }
                            invalidate_depth_fb(self.gles);
                            gl::Disable(gl::DEPTH_TEST);
                        }
                    }
                    GpuSceneFrame::Abyss(af) => {
                        if let (ProgState::Ready(ap), Some(mesh)) = (&mut self.abyss_prog, self.mesh.as_ref()) {
                            gl::DepthMask(gl::TRUE);
                            gl::Disable(gl::CULL_FACE);
                            gl::Disable(gl::BLEND);
                            gl::ClearColor(0.0, 0.0, 0.0, 0.0);
                            clear_depth_one(self.gles);
                            if clip.is_none() {
                                gl::Clear(gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT);
                                self.last_horizon_cells = (cols * rows) as u64;
                            } else {
                                // Clear, sand and rocks share one union scissor, so
                                // colour and depth stay consistent across regions.
                                gl::Enable(gl::SCISSOR_TEST);
                                scissor_union();
                                gl::Clear(gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT);
                                self.last_horizon_cells = union_cells;
                            }

                            let has_shafts = af.shaft_top > 0 && af.shaft_columns.len() >= 2;
                            let has_sand = af.sand_index_count >= 3 && !af.verts.is_empty();
                            let rock_index_count = af.indices.len().saturating_sub(af.sand_index_count as usize);
                            let rock_count = af.rock_texels.len() / 4;
                            let has_rocks = rock_count > 0 && rock_index_count >= 3 && !af.verts.is_empty();

                            // Pass 1a — Light shafts (far depth 9e3, depth test/writes disabled).
                            if has_shafts {
                                gl::Disable(gl::DEPTH_TEST);
                                gl::DepthMask(gl::FALSE);
                                gl::ActiveTexture(gl::TEXTURE4);
                                gl::BindTexture(gl::TEXTURE_2D, ap.shafts_tex);
                                upload_float_texels(
                                    &mut ap.shafts_cap,
                                    gl::R32F,
                                    gl::RED,
                                    af.shaft_columns.len() as i32,
                                    1,
                                    af.shaft_columns.as_ptr() as *const c_void,
                                );
                                gl::BindVertexArray(self.vao);
                                gl::UseProgram(ap.shaft_program);
                                gl::Uniform1i(ap.sh_bg_used, bg_active as i32);
                                gl::Uniform1f(ap.sh_depth_scale, af.depth_scale);
                                gl::Uniform1i(ap.sh_top, af.shaft_top as i32);
                                gl::Uniform1i(ap.sh_tick, af.shaft_tick);
                                gl::Uniform1i(ap.sh_base, af.shaft_base);
                                gl::Uniform1i(ap.sh_max_k, (af.shaft_columns.len() - 2) as i32);
                                gl::Uniform1f(ap.sh_x_step, af.shaft_x_step);
                                gl::Uniform1f(ap.sh_gaze_x_off, af.shaft_gaze_x_off);
                                gl::Uniform1f(ap.sh_treble_boost, af.shaft_treble_boost);
                                if clip.is_none() {
                                    gl::Enable(gl::SCISSOR_TEST);
                                    gl::Scissor(0, 0, cols, (af.shaft_top as i32).min(rows));
                                    gl::DrawArrays(gl::TRIANGLES, 0, 3);
                                    gl::Disable(gl::SCISSOR_TEST);
                                } else {
                                    // Shafts stay per region: a costly fragment on a
                                    // 3-vertex triangle, so only shown cells pay it.
                                    let top_u = (af.shaft_top as usize).min(rows as usize);
                                    for r in &regions[..count] {
                                        let y1 = r[3].min(top_u);
                                        if r[1] < y1 {
                                            gl::Scissor(r[0] as i32, r[1] as i32, (r[2] - r[0]) as i32, (y1 - r[1]) as i32);
                                            gl::DrawArrays(gl::TRIANGLES, 0, 3);
                                        }
                                    }
                                    scissor_union();
                                }
                            }

                            // Shared mesh upload for Pass 1b (sand) + Pass 1c (boulder quads).
                            if has_sand || has_rocks {
                                mesh.upload(&af.verts, &af.indices);
                                gl::Enable(gl::DEPTH_TEST);
                                gl::DepthFunc(gl::LESS);
                                gl::DepthMask(gl::TRUE);
                            }

                            // Pass 1b — Sand floor lattice.
                            if has_sand {
                                gl::UseProgram(ap.sand_program);
                                gl::Uniform1f(ap.sa_cols, cols as f32);
                                gl::Uniform1f(ap.sa_rows, rows as f32);
                                gl::Uniform1f(ap.sa_near, af.near);
                                gl::Uniform1i(ap.sa_bg_used, bg_active as i32);
                                gl::Uniform1f(ap.sa_depth_scale, af.depth_scale);
                                gl::DrawElements(gl::TRIANGLES, af.sand_index_count as i32, gl::UNSIGNED_INT, std::ptr::null());
                            }

                            // Pass 1c — Ray-traced boulder sphere impostors (writes gl_FragDepth).
                            if has_rocks {
                                gl::ActiveTexture(gl::TEXTURE5);
                                gl::BindTexture(gl::TEXTURE_2D, ap.rocks_tex);
                                upload_float_texels(
                                    &mut ap.rocks_cap,
                                    gl::RGBA32F,
                                    gl::RGBA,
                                    rock_count as i32,
                                    1,
                                    af.rock_texels.as_ptr() as *const c_void,
                                );
                                gl::UseProgram(ap.rock_program);
                                gl::Uniform1f(ap.rk_cols, cols as f32);
                                gl::Uniform1f(ap.rk_rows, rows as f32);
                                gl::Uniform1f(ap.rk_near, af.near);
                                gl::Uniform1i(ap.rk_bg_used, bg_active as i32);
                                gl::Uniform1f(ap.rk_depth_scale, af.depth_scale);
                                gl::Uniform1f(ap.rk_time, af.time);
                                gl::Uniform1f(ap.rk_caustic_gain, af.caustic_gain);
                                gl::Uniform3f(ap.rk_cam_pos, af.cam_pos[0], af.cam_pos[1], af.cam_pos[2]);
                                gl::Uniform3f(ap.rk_cam_right, af.cam_right[0], af.cam_right[1], af.cam_right[2]);
                                gl::Uniform3f(ap.rk_cam_up, af.cam_up[0], af.cam_up[1], af.cam_up[2]);
                                gl::Uniform3f(ap.rk_cam_fwd, af.cam_fwd[0], af.cam_fwd[1], af.cam_fwd[2]);
                                gl::Uniform4f(ap.rk_cam, af.cam[0], af.cam[1], af.cam[2], af.cam[3]);
                                gl::Uniform4f(ap.rk_lamp, af.lamp[0], af.lamp[1], af.lamp[2], af.lamp[3]);
                                let wc = (af.wave_count as usize).min(crate::gpu_scene::MAX_ABYSS_WAVES);
                                gl::Uniform1i(ap.rk_wave_count, wc as i32);
                                if wc > 0 {
                                    gl::Uniform4fv(ap.rk_waves, wc as i32, af.waves.as_ptr() as *const f32);
                                }
                                let rock_offset = (af.sand_index_count as usize * std::mem::size_of::<u32>()) as *const c_void;
                                gl::DrawElements(gl::TRIANGLES, rock_index_count as i32, gl::UNSIGNED_INT, rock_offset);
                            }

                            if clip.is_some() {
                                gl::Disable(gl::SCISSOR_TEST);
                            }
                            gl::DepthMask(gl::TRUE);
                            invalidate_depth_fb(self.gles);
                            gl::Disable(gl::DEPTH_TEST);
                        }
                    }
                }
                gl::BindFramebuffer(gl::FRAMEBUFFER, prev_fb);
                gl::Viewport(viewport[0], viewport[1], viewport[2], viewport[3]);
            }
        }
        // Pass 2: composite Pass-1 output over sparse CPU cell textures.
        for unit_tex in [
            (0, self.fg_tex),
            (1, self.bg_tex),
            (2, self.atlas_tex),
            (3, pass1.color_tex),
        ] {
            gl::ActiveTexture(gl::TEXTURE0 + unit_tex.0);
            gl::BindTexture(gl::TEXTURE_2D, unit_tex.1);
        }
        gl::BindVertexArray(self.vao);
        gl::UseProgram(pass1.composite_program);
        Self::send_grade(self.grade, &mut self.grade_sent, pass1.composite_program);
        let want_c = ((grid.width, grid.height), (cols, rows), (grid.cell_w, grid.cell_h), grid.atlas_cols, opaque, bg_active);
        match pass1.c_cached {
            Some(prev) if prev == want_c => {}
            prev => {
                if prev.is_none_or(|p| p.0 != want_c.0) {
                    gl::Uniform2f(pass1.c_size, grid.width as f32, grid.height as f32);
                }
                if prev.is_none_or(|p| p.1 != want_c.1) {
                    gl::Uniform2f(pass1.c_grid, cols as f32, rows as f32);
                }
                if prev.is_none_or(|p| p.2 != want_c.2) {
                    gl::Uniform2f(pass1.c_cell, grid.cell_w as f32, grid.cell_h as f32);
                }
                if prev.is_none_or(|p| p.3 != want_c.3) {
                    gl::Uniform1i(pass1.c_atlas_shift, grid.atlas_shift());
                }
                if prev.is_none_or(|p| p.4 != want_c.4) {
                    gl::Uniform1i(pass1.c_opaque, opaque as i32);
                }
                if prev.is_none_or(|p| p.5 != want_c.5) {
                    gl::Uniform1i(pass1.c_bg_used, bg_active as i32);
                }
                pass1.c_cached = Some(want_c);
            }
        }
        let hb = if count > 0 {
            [bounds[0] as i32, bounds[1] as i32, bounds[2] as i32 - 1, bounds[3] as i32 - 1]
        } else {
            [1, 1, 0, 0]
        };
        gl::Uniform4i(pass1.c_hbounds, hb[0], hb[1], hb[2], hb[3]);
        gl::Uniform1i(pass1.c_glyph_count, glyph_count as i32);
        gl::Uniform1iv(pass1.c_glyph_slots, glyph_count as i32, glyph_slots_i32.as_ptr());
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
                let (known_fb, known_vp) = match self.known_target {
                    Some((fb, vp)) => (Some(fb), Some(vp)),
                    None => (None, None),
                };
                if opaque && viewport_is(grid.width, grid.height, known_vp) {
                    invalidate_color(self.gles, known_fb);
                }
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
        let mut current = 0;
        gl::GetIntegerv(gl::CURRENT_PROGRAM, &mut current);
        let cur = current as u32;
        let owns_current = cur == self.program
            || matches!(&self.pass1, ProgState::Ready(p) if cur == p.composite_program)
            || matches!(&self.horizon_prog, ProgState::Ready(h) if cur == h.program)
            || matches!(&self.canyon_prog, ProgState::Ready(c) if cur == c.program)
            || matches!(&self.neon_prog, ProgState::Ready(n) if cur == n.program)
            || matches!(&self.abyss_prog, ProgState::Ready(a) if cur == a.shaft_program || cur == a.sand_program || cur == a.rock_program);
        if owns_current {
            gl::UseProgram(0);
        }
        if let Some(axis) = self.axis.as_mut() { axis.release_current(); }
        if let Some((tex, _)) = self.grade { gl::DeleteTextures(1, &tex); }
        if let ProgState::Ready(p) = &mut self.pass1 { p.release(); }
        if let Some(m) = self.mesh.as_mut() { m.release(); }
        if let ProgState::Ready(h) = &mut self.horizon_prog { h.release(); }
        if let ProgState::Ready(c) = &mut self.canyon_prog { c.release(); }
        if let ProgState::Ready(n) = &mut self.neon_prog { n.release(); }
        if let ProgState::Ready(a) = &mut self.abyss_prog { a.release(); }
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
                    .map(|_| {
                        DirectCell::new(
                            next(cols as u32 + 2) as usize,
                            next(rows as u32 + 1) as usize,
                            [' ', ' ', 'A', '·', '█'][next(5) as usize],
                            (next(3) as u8 * 100, next(2) as u8, 7),
                            (next(4) == 0).then_some((1, next(2) as u8, 3)),
                            [0, 0, 1, 4][next(4) as usize],
                        )
                    })
                    .collect();
                a.fill(&cells).unwrap();
                // A grid that never swaps in its older planes.
                b.prev_pending = false;
                b.fill(&cells).unwrap();
                assert!(a.fg == b.fg && bg_slice_eq(&a.bg, &b.bg, 0..cols * rows * 4), "step {step}");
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
            let cells: Vec<_> = (0..count).map(|i| DirectCell::new(
                (i * 7 + frame) % cols, (i * 3 + frame) % rows,
                ' ', ((i + frame) as u8, 0, 0),
                (i % 3 == 0).then_some((0, frame as u8, 7)), 0,
            )).collect();
            for g in [&mut adaptive, &mut listed] {
                // Simulate the previous upload, then sometimes accumulate
                // several fills/damage reports before the next one.
                if frame % 4 == 0 { g.clear_stale(); g.dirty_rows_valid = true; }
                g.fill(&cells).unwrap();
            }
            assert_eq!(adaptive.fg, listed.fg);
            assert!(bg_slice_eq(&adaptive.bg, &listed.bg, 0..cols * rows * 4));
            assert_eq!(adaptive.damage_tiles(), listed.damage_tiles(), "frame {frame}");
            assert_eq!(adaptive.dirty_rows_valid, listed.dirty_rows_valid, "frame {frame}");
            assert_eq!(adaptive.dirty_rows, listed.dirty_rows, "frame {frame}");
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
                let mut cells: Vec<_> = (0..count).map(|i| DirectCell::styled(
                    i % cols, i / cols, ' ', (1, 2, 3), 0,
                )).collect();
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
                    assert_eq!(grids[0].dirty_rows, grids[1].dirty_rows, "{name} frame{frame}");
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
        for cell in cells.iter().filter(|c| c.x_usize() < cols && c.y_usize() < rows) {
            let i = (cell.y_usize() * cols + cell.x_usize()) * 4;
            let mut flags = 0u8;
            let attrs = cell.attrs();
            if let Some((r, g, b)) = cell.background() {
                bg[i..i + 3].copy_from_slice(&[r, g, b]);
                flags |= 1;
            } else if let Some([hi, lo]) = crate::horizon_gpu::depth_bytes(attrs) {
                bg[i..i + 2].copy_from_slice(&[hi, lo]);
            }
            let blank = cell.ch == ' ' && attrs & (4 | 64) == 0;
            let slot = if !blank && attrs & HIDDEN == 0 { grid.slots[&(cell.ch, attrs & STYLE_BITS)] } else { 0 };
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
            let cells: Vec<DirectCell> = (0..count).map(|_| DirectCell::new(
                next(cols as u64 + 1) as usize, next(rows as u64) as usize,
                [' ', 'A', '·', '█'][next(4) as usize],
                (next(256) as u8, 1, 2),
                (with_bg && next(3) == 0).then_some((next(256) as u8, 0, 9)),
                [0, 1, HIDDEN, 4, 1 | crate::horizon_gpu::depth_attrs(next(70) as f32 * 0.9)][next(5) as usize],
            )).collect();
            let was_used = grid.bg_used;
            grid.fill(&cells).unwrap();
            if was_used && !grid.bg_used { used_then_unused += 1; }
            let want = reference_planes(&mut grid, &cells);
            assert!(grid.fg == want.0 && bg_slice_eq(&grid.bg, &want.1, 0..cols * rows * 4), "step {step}");
            assert_eq!(grid.bg_used, grid.bg.iter().any(|b| *b != 0) || grid.bg_used && cells.iter().any(|c| c.background().is_some()), "step {step}");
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
            let cells: Vec<DirectCell> = (0..[0, 2, 6, 200][next(4) as usize]).map(|_| DirectCell::new(
                next(cols as u64) as usize, next(rows as u64) as usize, ' ',
                (next(256) as u8, 3, 4), (next(4) == 0).then_some((1, 2, 3)), 0,
            )).collect();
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
            let incremental = grid.dirty_rows_valid && tex.is_some() && !grid.unsynced;
            let t = tex.get_or_insert_with(|| [vec![0; cols * rows * 4], vec![0; cols * rows * 4]]);
            let mut bands = Vec::new();
            for index in 0..2 {
                if incremental {
                    grid.plan_upload_bands(index, &mut bands);
                } else {
                    bands.clear();
                    bands.push((0, rows));
                    grid.clear_plane_dirty_and_stale(index);
                }
                let plane = if index == 0 { &grid.fg } else { &grid.bg };
                for &(first, end) in &bands {
                    if plane.is_empty() {
                        t[index][first * row..end * row].fill(0);
                    } else {
                        t[index][first * row..end * row].copy_from_slice(&plane[first * row..end * row]);
                    }
                    sent_rows += end - first;
                }
                full_rows += rows;
            }
            if !incremental { grid.clear_stale(); }
            grid.dirty_rows_valid = !grid.unsynced;
            if grid.unsynced { continue; }
            let (lo, hi) = limit.unwrap_or((0, rows));
            for index in 0..2 {
                let plane = if index == 0 { &grid.fg } else { &grid.bg };
                for y in lo..hi {
                    assert!(bg_slice_eq(&t[index], plane, y * row..(y + 1) * row), "step {step} plane {index} row {y} limit {limit:?}");
                }
                if limit.is_none() { assert!(bg_slice_eq(&t[index], plane, 0..cols * rows * 4), "step {step}: no limit, all exact"); }
            }
            if grid.has_stale_rows() { held += 1; }
        }
        assert!(held > 100, "rows were held back {held} times");
        assert!(sent_rows * 10 < full_rows * 9, "{sent_rows} rows sent, {full_rows} without the limit");
    }

    #[test]
    fn lazy_bg_stays_unallocated_until_needed_and_sparse_bands_skip_middle_rows() {
        let (cols, rows) = (40, 100);
        let mut grid = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Reference);
        grid.set_size(400, 800, 1.);
        assert!(grid.bg.is_empty() && grid.prev_bg.is_empty());
        let base = vec![
            DirectCell::styled(1, 1, 'A', (10, 20, 30), 0),
            DirectCell::styled(1, 98, 'B', (40, 50, 60), 0),
        ];
        grid.fill(&base).unwrap();
        assert!(grid.bg.is_empty(), "no bg cells -> 0 bytes allocated for bg");
        assert!(!grid.bg_used);
        let _ = grid.damage_tiles();
        grid.dirty_rows_valid = true;

        // Change only row 1 and row 98: should emit two 1-row bands, not 98 rows.
        let moved = vec![
            DirectCell::styled(1, 1, 'A', (99, 20, 30), 0),
            DirectCell::styled(1, 98, 'B', (40, 50, 99), 0),
        ];
        grid.fill(&moved).unwrap();
        let _ = grid.damage_tiles();
        let mut bands = Vec::new();
        grid.plan_upload_bands(0, &mut bands);
        assert_eq!(bands, vec![(1, 2), (98, 99)]);

        // First cell with background allocates bg lazily and fill_with_overlay matches manual merge.
        let overlay = vec![
            DirectCell::new(0, 99, '█', (238, 238, 238), Some((0, 0, 0)), 0),
        ];
        grid.fill_with_overlay(&moved, &overlay).unwrap();
        assert_eq!(grid.bg.len(), cols * rows * 4);
        assert!(grid.bg_used);
        assert_eq!(grid.atlas_alloc_rows, INITIAL_ATLAS_ROWS.min(grid.atlas_rows));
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
            (0..120).map(|i| DirectCell::new(
                (i * 13 + k * 7) % 40, (i * 5 + k) % 20, ' ',
                ((i * k) as u8, 2, 3),
                if (i + k) % 3 == 0 { Some((k as u8, 9, 9)) } else { None },
                if i % 4 == 0 { HIDDEN } else { 0 },
            )).collect()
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
                        if fg[i * 4..i * 4 + 4] != grid.fg[i * 4..i * 4 + 4] || !bg_slice_eq(&bg, &grid.bg, i * 4..i * 4 + 4) {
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
    fn a_merge_absorbs_rectangles_its_bounding_box_covers() {
        // Two bands and a block straddling both: joining the bands is the
        // cheapest step, and their box already holds the block.
        let mut rects = vec![[0, 0, 100, 10], [0, 20, 100, 10], [40, 5, 20, 20]];
        coalesce_rects(&mut rects, 2);
        assert_eq!(rects, vec![[0, 0, 100, 30]]);
        // Whatever the input, no result rectangle lies inside another.
        for n in [5usize, 12, 40, 300] {
            let mut rects: Vec<[i32; 4]> =
                (0..n as i32).map(|i| [(i * 97) % 900, (i * 61) % 700, 10 + (i * 13) % 90, 10 + (i * 29) % 70]).collect();
            coalesce_rects(&mut rects, 4);
            for (i, a) in rects.iter().enumerate() {
                for (j, b) in rects.iter().enumerate() {
                    assert!(i == j || !contains(*a, *b), "{b:?} inside {a:?} (n={n})");
                }
            }
        }
    }

    /// Union area by painting a pixel grid (every test rectangle fits in 500 x 400).
    fn painted_area(rects: &[[i32; 4]]) -> i64 {
        let mut px = vec![false; 500 * 400];
        for r in rects {
            for y in r[1].max(0)..(r[1] + r[3]).min(400) {
                for x in r[0].max(0)..(r[0] + r[2]).min(500) {
                    px[(y * 500 + x) as usize] = true;
                }
            }
        }
        px.iter().filter(|&&p| p).count() as i64
    }

    #[test]
    fn union_area_counts_overlaps_once() {
        assert_eq!(rects_union_area(&[]), 0);
        assert_eq!(rects_union_area(&[[3, 4, 0, 9], [1, 1, 5, -2]]), 0, "empty rectangles cover nothing");
        assert_eq!(rects_union_area(&[[0, 0, 10, 10]]), 100);
        assert_eq!(rects_union_area(&[[0, 0, 10, 10], [0, 0, 10, 10]]), 100);
        assert_eq!(rects_union_area(&[[0, 0, 10, 10], [5, 5, 10, 10]]), 175);
        assert_eq!(rects_union_area(&[[0, 0, 100, 100], [10, 10, 5, 5]]), 10_000);
        let mut seed = 0x2545_f491u32;
        let mut next = |m: i32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed % m as u32) as i32
        };
        for n in 1..=16 {
            for _ in 0..40 {
                let rects: Vec<[i32; 4]> = (0..n).map(|_| [next(360), next(260), next(80), next(60)]).collect();
                assert_eq!(rects_union_area(&rects), painted_area(&rects), "{rects:?}");
            }
        }
        // Past the exact limit: never more than the summed area or the bounding box.
        let many: Vec<[i32; 4]> = (0..40).map(|i| [i * 5, 0, 20, 20]).collect();
        let union = rects_union_area(&many);
        assert!(union >= painted_area(&many) && union <= 215 * 20, "{union}");
    }

    #[test]
    fn atlas_columns_are_a_power_of_two_that_fits_the_atlas() {
        let mut grid = GpuGrid::new(10, 5, 12.);
        for width in [1, 9, 320, 1300, 2560, 4000, 6400, 9000] {
            grid.set_size(width, 400, 1.);
            let cols = grid.atlas_cols;
            assert!(cols >= 1 && cols & (cols - 1) == 0, "{cols} columns at width {width}");
            assert!(cols * grid.cell_w <= MAX_ATLAS_PX.max(grid.cell_w), "{cols} x {} px", grid.cell_w);
            assert!(cols * 2 * grid.cell_w > MAX_ATLAS_PX || cols == MAX_ATLAS_COLS, "largest power of two that fits");
            assert_eq!(1 << grid.atlas_shift(), cols);
        }
    }

    #[test]
    fn a_single_bounding_box_is_the_floor() {
        let mut rects = vec![[0, 0, 1, 1], [99, 99, 1, 1]];
        coalesce_rects(&mut rects, 0);
        assert_eq!(rects, vec![[0, 0, 100, 100]]);
    }

    #[test]
    fn plane_row_digests_match_reference_damage_across_sparse_and_overlay_updates() {
        use crate::frame_handoff::{CellPlane, GlyphTable};
        use crate::interactive_tunnel::Raster;
        for (cols, rows) in [(1, 9), (63, 7), (64, 5), (65, 8), (137, 41)] {
            let mut grid = GpuGrid::new(cols, rows, 8.0);
            grid.set_size(cols as i32 * 8, rows as i32 * 16, 1.0);
            let mut r = Raster::new(cols, rows);
            let mut plane = CellPlane::default();
            let mut table = GlyphTable::new();
            let mut tiles = Vec::new();

            // Frame 0: dense full grid -> full damage.
            for y in 0..rows {
                for x in 0..cols {
                    r.dot(x as i32, y as i32, 5.0, if (x + y) % 2 == 0 { '█' } else { '░' }, ((x & 255) as u8, (y & 255) as u8, 120));
                }
            }
            let p0 = r.recycle_visible_to_plane_with_print(&mut plane, &mut table);
            assert_ne!(p0, 0);
            assert_eq!(plane.row_digests.len(), rows);
            grid.fill_from_plane(&mut plane, table.entries(), &[]).unwrap();
            assert!(!grid.damage_tiles_into(&mut tiles), "first frame is full");
            assert!(grid.row_digests_valid && grid.prev_row_digests_valid);

            // Frame 1: change a single cell in one row; verify exact tile diff via digests.
            for y in 0..rows {
                for x in 0..cols {
                    let color = if x == cols / 2 && y == rows / 2 {
                        (255, 10, 20)
                    } else {
                        ((x & 255) as u8, (y & 255) as u8, 120)
                    };
                    r.dot(x as i32, y as i32, 5.0, if (x + y) % 2 == 0 { '█' } else { '░' }, color);
                }
            }
            let p1 = r.recycle_visible_to_plane_with_print(&mut plane, &mut table);
            assert_ne!(p1, p0);
            let prev_fg = grid.fg.clone();
            let prev_bg = grid.bg.clone();
            grid.fill_from_plane(&mut plane, table.entries(), &[]).unwrap();
            assert!(grid.row_digests_valid && grid.prev_row_digests_valid);
            assert!(grid.damage_tiles_into(&mut tiles));
            let expected = GpuGrid::damage_tiles_reference(cols, rows, (&grid.fg, &grid.bg), (&prev_fg, &prev_bg));
            assert_eq!(tiles, expected, "{cols}x{rows} single-cell diff");

            // Frame 2: identical frame -> zero dirty tiles.
            for y in 0..rows {
                for x in 0..cols {
                    let color = if x == cols / 2 && y == rows / 2 {
                        (255, 10, 20)
                    } else {
                        ((x & 255) as u8, (y & 255) as u8, 120)
                    };
                    r.dot(x as i32, y as i32, 5.0, if (x + y) % 2 == 0 { '█' } else { '░' }, color);
                }
            }
            let p2 = r.recycle_visible_to_plane_with_print(&mut plane, &mut table);
            assert_eq!(p2, p1);
            grid.fill_from_plane(&mut plane, table.entries(), &[]).unwrap();
            assert!(grid.damage_tiles_into(&mut tiles));
            assert!(tiles.iter().all(|t| !*t), "{cols}x{rows} identical frame must have 0 dirty tiles");

            // Frame 3: overlay invalidates row_digests_valid and still diffs accurately.
            let overlay = [DirectCell::new(0, 0, 'X', (255, 255, 255), Some((0, 0, 0)), 0)];
            let prev_fg = grid.fg.clone();
            let prev_bg = grid.bg.clone();
            grid.repatch_loaded_overlay(&overlay).unwrap();
            assert!(!grid.row_digests_valid);
            assert!(grid.damage_tiles_into(&mut tiles));
            let expected = GpuGrid::damage_tiles_reference(cols, rows, (&grid.fg, &grid.bg), (&prev_fg, &prev_bg));
            assert_eq!(tiles, expected, "{cols}x{rows} overlay repatch diff");
        }
    }
}

#[cfg(test)]
#[path="gpu_equivalence_test.rs"]
mod equivalence_test;

#[cfg(test)]
#[path="glyph_slot_cache_probe.rs"]
mod glyph_slot_cache_probe;
