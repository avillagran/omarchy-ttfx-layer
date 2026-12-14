//! Consume the latest publication without requesting a redundant raster/upload.
//!
//! The producer must write the slot and increment generation under the same
//! mutex. `consume_latest` compares cells exactly; `consume_latest_fingerprinted`
//! uses a producer-computed non-zero 64-bit fingerprint when provided (falling
//! back to exact slice comparison when absent or zero).
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

thread_local! {
    static CURRENT_FP: RefCell<Option<Arc<AtomicU64>>> = const { RefCell::new(None) };
    static CURRENT_PLANE_CHANNEL: RefCell<Option<Arc<CellPlaneChannel>>> = const { RefCell::new(None) };
}

/// Bind the calling producer thread to a shared frame-fingerprint atomic.
#[allow(dead_code)]
pub fn set_current_fingerprint(fp: Option<Arc<AtomicU64>>) {
    CURRENT_FP.with(|slot| *slot.borrow_mut() = fp);
}

/// Bind the calling producer thread to a shared dense `CellPlane` handoff channel.
#[allow(dead_code)]
pub fn set_current_plane_channel(ch: Option<Arc<CellPlaneChannel>>) {
    CURRENT_PLANE_CHANNEL.with(|slot| *slot.borrow_mut() = ch);
}

/// Clone the dense `CellPlane` channel bound to the calling producer thread, if any.
#[allow(dead_code)]
pub fn current_plane_channel() -> Option<Arc<CellPlaneChannel>> {
    CURRENT_PLANE_CHANNEL.with(|slot| slot.borrow().clone())
}

const PLANE_STYLE_MASK: u64 = 1 | 2 | 4 | 64;
const PLANE_ASCII_SLOTS: usize = 128 * 16;
const PLANE_LATIN1_SLOTS: usize = 128 * 2;
const PLANE_BOX_BLOCK_SLOTS: usize = 256 * 2;
const PLANE_BRAILLE_SLOTS: usize = 256 * 2;

#[derive(Clone, Copy, Default)]
struct PlaneFxBuildHasher;

struct PlaneFxHasher(u64);

impl std::hash::BuildHasher for PlaneFxBuildHasher {
    type Hasher = PlaneFxHasher;
    #[inline]
    fn build_hasher(&self) -> PlaneFxHasher {
        PlaneFxHasher(0)
    }
}

impl std::hash::Hasher for PlaneFxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ b as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

#[inline]
const fn pack_plane_style(style: u64) -> usize {
    ((style & 7) | ((style >> 3) & 8)) as usize
}

/// Producer-owned append-only glyph ID table (`1..=MAX_GLYPHS`), backed by
/// zero-collision L1 direct LUTs (ASCII x 16 styles, Latin-1, Box/Block/Geom,
/// Braille) plus an FxHash fallback for any other Unicode/style key.
#[allow(dead_code)]
pub struct GlyphTable {
    epoch: u64,
    entries: Vec<(char, u64)>,
    ascii: Box<[u16; PLANE_ASCII_SLOTS]>,
    latin1: Box<[u16; PLANE_LATIN1_SLOTS]>,
    box_block: Box<[u16; PLANE_BOX_BLOCK_SLOTS]>,
    braille: Box<[u16; PLANE_BRAILLE_SLOTS]>,
    fallback: std::collections::HashMap<u64, u16, PlaneFxBuildHasher>,
}

#[allow(dead_code)]
impl GlyphTable {
    pub const MAX_GLYPHS: usize = 128 * 256 - 1;

    pub fn new() -> Self {
        Self {
            epoch: 1,
            entries: Vec::with_capacity(64),
            ascii: Box::new([0; PLANE_ASCII_SLOTS]),
            latin1: Box::new([0; PLANE_LATIN1_SLOTS]),
            box_block: Box::new([0; PLANE_BOX_BLOCK_SLOTS]),
            braille: Box::new([0; PLANE_BRAILLE_SLOTS]),
            fallback: std::collections::HashMap::with_hasher(PlaneFxBuildHasher),
        }
    }

    #[inline]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn entries(&self) -> &[(char, u64)] {
        &self.entries
    }

    #[inline]
    fn lut_get(&self, ch: char, style: u64) -> u16 {
        let cp = ch as u32;
        if cp < 128 {
            self.ascii[(cp as usize) * 16 + pack_plane_style(style)]
        } else if style <= 1 {
            let st = style as usize;
            if cp < 256 {
                self.latin1[((cp - 128) as usize) * 2 + st]
            } else if (0x2500..=0x25FF).contains(&cp) {
                self.box_block[((cp - 0x2500) as usize) * 2 + st]
            } else if (0x2800..=0x28FF).contains(&cp) {
                self.braille[((cp - 0x2800) as usize) * 2 + st]
            } else {
                self.fallback.get(&(((cp as u64) << 8) | style)).copied().unwrap_or(0)
            }
        } else {
            self.fallback.get(&(((cp as u64) << 8) | style)).copied().unwrap_or(0)
        }
    }

    #[inline]
    fn lut_insert(&mut self, ch: char, style: u64, id: u16) {
        let cp = ch as u32;
        if cp < 128 {
            self.ascii[(cp as usize) * 16 + pack_plane_style(style)] = id;
        } else if style <= 1 {
            let st = style as usize;
            if cp < 256 {
                self.latin1[((cp - 128) as usize) * 2 + st] = id;
            } else if (0x2500..=0x25FF).contains(&cp) {
                self.box_block[((cp - 0x2500) as usize) * 2 + st] = id;
            } else if (0x2800..=0x28FF).contains(&cp) {
                self.braille[((cp - 0x2800) as usize) * 2 + st] = id;
            } else {
                self.fallback.insert(((cp as u64) << 8) | style, id);
            }
        } else {
            self.fallback.insert(((cp as u64) << 8) | style, id);
        }
    }

    fn reset(&mut self) {
        self.entries.clear();
        self.ascii.fill(0);
        self.latin1.fill(0);
        self.box_block.fill(0);
        self.braille.fill(0);
        self.fallback.clear();
        self.epoch = self.epoch.wrapping_add(1).max(1);
    }

    /// Intern `(ch, style)` to a monotonic 1-based glyph ID matching `GpuGrid`
    /// identity atlas slots. Plain spaces without underline/strikethrough map
    /// to slot 0 (no glyph mask), identical to `GpuGrid::fill_cells`.
    #[inline]
    pub fn intern(&mut self, ch: char, style: u64) -> u16 {
        let style = style & PLANE_STYLE_MASK;
        if ch == ' ' && style & (4 | 64) == 0 {
            return 0;
        }
        let existing = self.lut_get(ch, style);
        if existing != 0 {
            return existing;
        }
        if self.entries.len() >= Self::MAX_GLYPHS {
            self.reset();
        }
        let id = (self.entries.len() + 1) as u16;
        self.entries.push((ch, style));
        self.lut_insert(ch, style, id);
        id
    }
}

/// Seed for per-row 64-bit `CellPlane` digests.
#[allow(dead_code)]
pub const ROW_DIGEST_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// Fold one non-empty cell `(x, r, g, b, id)` into a row's 64-bit digest.
#[allow(dead_code)]
#[inline]
pub fn row_digest_cell(h: u64, x: usize, r: u8, g: u8, b: u8, id: u16) -> u64 {
    let w = ((x as u64) << 40)
        | ((id as u64) << 24)
        | ((r as u64) << 16)
        | ((g as u64) << 8)
        | (b as u64);
    (h ^ w).wrapping_mul(0xBF58_476D_1CE4_E5B9).rotate_left(27)
}

/// Finalize a row's 64-bit digest with its non-empty cell count using a
/// SplitMix64 avalanche so collisions are negligible (< 2^-64).
#[allow(dead_code)]
#[inline]
pub fn row_digest_finish(h: u64, count: usize) -> u64 {
    let mut z = h ^ (count as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Derive a non-zero 64-bit frame fingerprint from per-row digests, total
/// non-empty cell count, and glyph table epoch.
#[allow(dead_code)]
#[inline]
pub fn plane_print_from_row_digests(row_digests: &[u64], emitted: usize, epoch: u64) -> u64 {
    let mut print = 0xCBF2_9CE4_8422_2325u64 ^ 0x504C_414E_455F_5631u64;
    for (y, &d) in row_digests.iter().enumerate() {
        print = (print ^ d ^ ((y as u64) << 48))
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(29);
    }
    let h = ((print ^ epoch) ^ (emitted as u64))
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .rotate_left(29);
    if h == 0 { 1 } else { h }
}

/// Pre-packed dense cell plane produced directly by `Raster::drain_to_plane`
/// so `ttfx-wayland` swaps `fg` into `GpuGrid::fg` in O(1) with zero
/// `Vec<DirectCell>` materialization and zero `fill_cells` scatter loop.
#[derive(Default)]
#[allow(dead_code)]
pub struct CellPlane {
    pub cols: usize,
    pub rows: usize,
    /// Packed RGBA8 foreground plane: `[r, g, b, glyph_id & 0xff]` per cell.
    pub fg: Vec<u8>,
    /// Optional high-slot byte per cell: `((glyph_id >> 8) as u8) << 1`,
    /// populated only when `has_hi` is true (any glyph_id >= 256).
    pub hi: Vec<u8>,
    pub has_hi: bool,
    /// Per-row 64-bit digests (length `rows`, or empty if unused) so
    /// `GpuGrid::damage_tiles_into` skips unchanged rows in O(1) without
    /// scanning the 1 MB `fg`/`prev_fg` planes.
    pub row_digests: Vec<u64>,
    pub glyph_epoch: u64,
    pub glyph_count: usize,
}

#[derive(Default)]
struct CellPlaneSlot {
    active: bool,
    plane: CellPlane,
    glyph_epoch: u64,
    glyphs: Vec<(char, u64)>,
}

/// Reusable double-buffered dense-plane handoff channel synchronized under the
/// publication snapshot lock.
#[allow(dead_code)]
pub struct CellPlaneChannel {
    slot: Mutex<CellPlaneSlot>,
}

#[allow(dead_code)]
impl CellPlaneChannel {
    pub fn new() -> Self {
        Self {
            slot: Mutex::new(CellPlaneSlot::default()),
        }
    }

    /// Publish `plane` in O(1) by swapping its buffers with the channel slot,
    /// syncing any newly interned glyphs from `table`. Call under the snapshot
    /// publication lock.
    pub fn publish_plane(&self, plane: &mut CellPlane, table: &GlyphTable) {
        let mut slot = self.slot.lock().unwrap();
        if slot.glyph_epoch != table.epoch() {
            slot.glyph_epoch = table.epoch();
            slot.glyphs.clear();
            slot.glyphs.extend_from_slice(table.entries());
        } else if slot.glyphs.len() < table.len() {
            let have = slot.glyphs.len();
            slot.glyphs.extend_from_slice(&table.entries()[have..]);
        }
        plane.glyph_epoch = table.epoch();
        plane.glyph_count = table.len();
        std::mem::swap(&mut slot.plane, plane);
        slot.active = true;
    }

    /// Mark the latest publication as a sparse `Vec<DirectCell>` frame. Call
    /// under the snapshot publication lock.
    pub fn publish_sparse(&self) {
        let mut slot = self.slot.lock().unwrap();
        slot.active = false;
    }

    /// Take the latest published `CellPlane` by O(1) swap if the latest
    /// publication is dense, syncing any new glyphs into `consumer_glyphs`.
    fn take_plane_if_active(
        &self,
        dst: &mut CellPlane,
        consumer_epoch: &mut u64,
        consumer_glyphs: &mut Vec<(char, u64)>,
        do_swap: bool,
    ) -> bool {
        let mut slot = self.slot.lock().unwrap();
        if !slot.active {
            return false;
        }
        if do_swap {
            if *consumer_epoch != slot.glyph_epoch {
                *consumer_epoch = slot.glyph_epoch;
                consumer_glyphs.clear();
                consumer_glyphs.extend_from_slice(&slot.glyphs);
            } else if consumer_glyphs.len() < slot.glyphs.len() {
                consumer_glyphs.extend_from_slice(&slot.glyphs[consumer_glyphs.len()..]);
            }
            std::mem::swap(dst, &mut slot.plane);
        }
        true
    }
}

/// Result of consuming the latest publication when a dense `CellPlaneChannel`
/// may be active alongside the sparse `Vec<DirectCell>` snapshot.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ConsumedFrame {
    /// No new publication was available.
    Unchanged { redraw: bool },
    /// A sparse `Vec<DirectCell>` frame was consumed into `visible`.
    Cells(FrameUpdate),
    /// A dense `CellPlane` frame was consumed into `visible_plane`.
    Plane(FrameUpdate),
}

/// Consume either a dense `CellPlane` or a sparse `Vec<T>` under the single
/// publication lock, keeping `generation`, `fingerprint`, and `with_frame`
/// strictly atomic.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn consume_latest_plane_or_cells<T: PartialEq>(
    snapshot: &Mutex<Vec<T>>,
    generation: &AtomicU64,
    consumed: &Cell<u64>,
    visible: &mut Vec<T>,
    plane_channel: Option<&CellPlaneChannel>,
    visible_plane: &mut CellPlane,
    consumer_epoch: &mut u64,
    consumer_glyphs: &mut Vec<(char, u64)>,
    force_redraw: bool,
    fingerprint: Option<&AtomicU64>,
    visible_fp: &mut u64,
    with_frame: impl FnOnce(),
) -> ConsumedFrame {
    let Ok(mut frame) = snapshot.lock() else {
        return ConsumedFrame::Unchanged { redraw: false };
    };
    let next = generation.load(Ordering::Acquire);
    if next == consumed.get() {
        return ConsumedFrame::Unchanged { redraw: force_redraw };
    }
    consumed.set(next);
    with_frame();
    let incoming_fp = fingerprint.map_or(0, |f| f.load(Ordering::Acquire));
    if let Some(ch) = plane_channel {
        let same_fp = incoming_fp != 0 && *visible_fp != 0 && incoming_fp == *visible_fp;
        if ch.take_plane_if_active(visible_plane, consumer_epoch, consumer_glyphs, !same_fp) {
            if !same_fp {
                *visible_fp = incoming_fp;
            }
            return ConsumedFrame::Plane(FrameUpdate {
                new_frame: true,
                redraw: force_redraw || !same_fp,
            });
        }
    }
    let changed = if incoming_fp != 0 && *visible_fp != 0 {
        if incoming_fp == *visible_fp {
            false
        } else {
            *visible_fp = incoming_fp;
            true
        }
    } else {
        let eq = frame.len() == visible.len()
            && frame.last() == visible.last()
            && frame.as_slice() == visible.as_slice();
        *visible_fp = incoming_fp;
        !eq
    };
    if changed {
        std::mem::swap(visible, &mut *frame);
    }
    ConsumedFrame::Cells(FrameUpdate {
        new_frame: true,
        redraw: force_redraw || changed,
    })
}

/// Publish a non-zero 64-bit fingerprint for the frame being committed under
/// the snapshot mutex. Zero disables the O(1) shortcut and falls back to exact
/// slice comparison.
#[allow(dead_code)]
#[inline]
pub fn publish_fingerprint(print: u64) {
    CURRENT_FP.with(|slot| {
        if let Some(atom) = slot.borrow().as_ref() {
            atom.store(print, Ordering::Release);
        }
    });
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct FrameUpdate {
    /// A publication was consumed, even if its cells matched the visible frame.
    pub new_frame: bool,
    /// The presentation needs new pixels (or the caller invalidated geometry).
    pub redraw: bool,
}

pub fn consume_latest<T: PartialEq>(
    snapshot: &Mutex<Vec<T>>,
    generation: &AtomicU64,
    consumed: &Cell<u64>,
    visible: &mut Vec<T>,
    force_redraw: bool,
) -> FrameUpdate {
    consume_latest_with(snapshot, generation, consumed, visible, force_redraw, || {})
}

/// `consume_latest`, running `with_frame` under the publication lock when a
/// new generation is taken: whatever the producer published next to the
/// cells under that lock is read with exactly those cells.
pub fn consume_latest_with<T: PartialEq>(
    snapshot: &Mutex<Vec<T>>,
    generation: &AtomicU64,
    consumed: &Cell<u64>,
    visible: &mut Vec<T>,
    force_redraw: bool,
    with_frame: impl FnOnce(),
) -> FrameUpdate {
    consume_latest_fingerprinted(snapshot, generation, consumed, visible, force_redraw, None, &mut 0, with_frame)
}

/// `consume_latest_with`, using an optional producer-computed non-zero `u64`
/// fingerprint (stored under the same publication lock) to decide frame
/// equality in O(1) instead of comparing `frame.as_slice() != visible.as_slice()`.
/// Falls back to exact comparison whenever the fingerprint is absent or 0.
pub fn consume_latest_fingerprinted<T: PartialEq>(
    snapshot: &Mutex<Vec<T>>,
    generation: &AtomicU64,
    consumed: &Cell<u64>,
    visible: &mut Vec<T>,
    force_redraw: bool,
    fingerprint: Option<&AtomicU64>,
    visible_fp: &mut u64,
    with_frame: impl FnOnce(),
) -> FrameUpdate {
    let Ok(mut frame) = snapshot.lock() else {
        return FrameUpdate {
            new_frame: false,
            redraw: false,
        };
    };
    // Recheck under the publication lock; an earlier tick check may be stale.
    let next = generation.load(Ordering::Acquire);
    if next == consumed.get() {
        return FrameUpdate {
            new_frame: false,
            redraw: force_redraw,
        };
    }
    consumed.set(next);
    with_frame();
    let incoming_fp = fingerprint.map_or(0, |f| f.load(Ordering::Acquire));
    let changed = if incoming_fp != 0 && *visible_fp != 0 {
        if incoming_fp == *visible_fp {
            false
        } else {
            *visible_fp = incoming_fp;
            true
        }
    } else {
        let eq = frame.len() == visible.len()
            && frame.last() == visible.last()
            && frame.as_slice() == visible.as_slice();
        *visible_fp = incoming_fp;
        !eq
    };
    if changed {
        std::mem::swap(visible, &mut *frame);
    }
    FrameUpdate {
        new_frame: true,
        redraw: force_redraw || changed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn publish<T: Clone>(slot: &Mutex<Vec<T>>, generation: &AtomicU64, cells: &[T]) {
        let mut frame = slot.lock().unwrap();
        frame.clear();
        frame.extend_from_slice(cells);
        generation.fetch_add(1, Ordering::Release);
    }

    #[test]
    fn identical_publication_advances_generation_without_swapping_buffers() {
        let slot = Mutex::new(vec![1, 2]);
        let generation = AtomicU64::new(1);
        let consumed = Cell::new(0);
        let mut visible = vec![1, 2];
        let visible_ptr = visible.as_ptr();
        let slot_ptr = slot.lock().unwrap().as_ptr();
        let update = consume_latest(&slot, &generation, &consumed, &mut visible, false);
        assert_eq!(
            update,
            FrameUpdate {
                new_frame: true,
                redraw: false
            }
        );
        assert_eq!(consumed.get(), 1);
        assert_eq!(visible.as_ptr(), visible_ptr);
        assert_eq!(slot.lock().unwrap().as_ptr(), slot_ptr);
    }

    #[test]
    fn changed_frame_swaps_without_copying_and_can_change_back() {
        let slot = Mutex::new(vec![2]);
        let generation = AtomicU64::new(1);
        let consumed = Cell::new(0);
        let mut visible = vec![1];
        let published_ptr = slot.lock().unwrap().as_ptr();
        assert!(consume_latest(&slot, &generation, &consumed, &mut visible, false).redraw);
        assert_eq!(visible, [2]);
        assert_eq!(visible.as_ptr(), published_ptr);
        publish(&slot, &generation, &[1]);
        assert!(consume_latest(&slot, &generation, &consumed, &mut visible, false).redraw);
        assert_eq!(visible, [1]);
    }

    #[test]
    fn latest_identical_frame_cancels_an_unpresented_intermediate_change() {
        let slot = Mutex::new(vec![1]);
        let generation = AtomicU64::new(0);
        let consumed = Cell::new(0);
        let mut visible = vec![1];
        publish(&slot, &generation, &[2]);
        publish(&slot, &generation, &[1]);
        let update = consume_latest(&slot, &generation, &consumed, &mut visible, false);
        assert!(update.new_frame);
        assert!(!update.redraw);
        assert_eq!(consumed.get(), 2);
        assert_eq!(visible, [1]);
    }

    #[test]
    fn matching_boundary_cells_never_hide_an_interior_change() {
        let slot = Mutex::new(vec![1, 9, 3]);
        let generation = AtomicU64::new(1);
        let consumed = Cell::new(0);
        let mut visible = vec![1, 2, 3];
        assert!(consume_latest(&slot, &generation, &consumed, &mut visible, false).redraw);
        assert_eq!(visible, [1, 9, 3]);
    }

    #[test]
    fn geometry_invalidation_redraws_without_a_new_publication() {
        let slot = Mutex::new(vec![99]); // This is the recycled older buffer.
        let generation = AtomicU64::new(3);
        let consumed = Cell::new(3);
        let mut visible = vec![1];
        let update = consume_latest(&slot, &generation, &consumed, &mut visible, true);
        assert_eq!(
            update,
            FrameUpdate {
                new_frame: false,
                redraw: true
            }
        );
        assert_eq!(visible, [1]); // Never replay the recycled slot.
    }

    #[test]
    fn geometry_invalidation_redraws_an_identical_new_publication() {
        let slot = Mutex::new(vec![1]);
        let generation = AtomicU64::new(2);
        let consumed = Cell::new(1);
        let mut visible = vec![1];
        assert_eq!(
            consume_latest(&slot, &generation, &consumed, &mut visible, true),
            FrameUpdate {
                new_frame: true,
                redraw: true
            }
        );
        assert_eq!(consumed.get(), 2);
    }

    #[test]
    fn a_publish_after_an_outside_generation_check_cannot_replay_a_stale_frame() {
        let slot = Mutex::new(vec![1]);
        let generation = AtomicU64::new(1);
        let consumed = Cell::new(0);
        let mut visible = vec![0];
        let outside_observation = generation.load(Ordering::Acquire);
        publish(&slot, &generation, &[2]);
        assert_eq!(outside_observation, 1);
        assert!(consume_latest(&slot, &generation, &consumed, &mut visible, false).redraw);
        assert_eq!(consumed.get(), 2);
        assert_eq!(visible, [2]);
        assert_eq!(
            consume_latest(&slot, &generation, &consumed, &mut visible, false),
            FrameUpdate {
                new_frame: false,
                redraw: false
            }
        );
        assert_eq!(visible, [2]);
    }

    #[test]
    fn empty_publication_clears_a_visible_frame_and_first_empty_frame_can_be_forced() {
        let slot = Mutex::new(Vec::<u8>::new());
        let generation = AtomicU64::new(1);
        let consumed = Cell::new(0);
        let mut visible = vec![1];
        assert!(consume_latest(&slot, &generation, &consumed, &mut visible, false).redraw);
        assert!(visible.is_empty());
        assert!(consume_latest(&slot, &generation, &consumed, &mut visible, true).redraw);
    }

    #[test]
    fn fingerprinted_handoff_skips_identical_and_swaps_changed_in_o1() {
        let slot = Mutex::new(vec![1u32, 2, 3]);
        let generation = AtomicU64::new(1);
        let fp = AtomicU64::new(0xdead_beef);
        let consumed = Cell::new(0);
        let mut visible = vec![0u32];
        let mut visible_fp = 0u64;
        // First frame (visible_fp == 0) compares and records fingerprint.
        let u1 = consume_latest_fingerprinted(&slot, &generation, &consumed, &mut visible, false, Some(&fp), &mut visible_fp, || {});
        assert_eq!(u1, FrameUpdate { new_frame: true, redraw: true });
        assert_eq!(visible_fp, 0xdead_beef);
        assert_eq!(visible, [1, 2, 3]);
        // Identical fingerprint skips swap without scanning.
        publish(&slot, &generation, &[1, 2, 3]);
        let u2 = consume_latest_fingerprinted(&slot, &generation, &consumed, &mut visible, false, Some(&fp), &mut visible_fp, || {});
        assert_eq!(u2, FrameUpdate { new_frame: true, redraw: false });
        // Different fingerprint swaps immediately in O(1).
        fp.store(0xcafe_babe, Ordering::Release);
        publish(&slot, &generation, &[1, 9, 3]);
        let u3 = consume_latest_fingerprinted(&slot, &generation, &consumed, &mut visible, false, Some(&fp), &mut visible_fp, || {});
        assert_eq!(u3, FrameUpdate { new_frame: true, redraw: true });
        assert_eq!(visible_fp, 0xcafe_babe);
        assert_eq!(visible, [1, 9, 3]);
    }
}
