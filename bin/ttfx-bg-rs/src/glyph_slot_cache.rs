//! Zero-collision fast glyph-slot lookup: L1-resident direct LUTs for ASCII
//! (all 16 styles), Latin-1, Box Drawing, Block Elements, Geometric Shapes, and
//! Braille, with an FxHash `HashMap` fallback for any other Unicode/style key.
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};

pub const STYLE_MASK: u64 = 1 | 2 | 4 | 64;

const ASCII_SLOTS: usize = 128 * 16;
const LATIN1_SLOTS: usize = 128 * 2;
const BOX_BLOCK_SLOTS: usize = 256 * 2;
const BRAILLE_SLOTS: usize = 256 * 2;

/// Fast non-cryptographic hasher (FxHash mix) with zero external dependencies.
#[derive(Clone, Copy, Default)]
pub struct FxBuildHasher;

pub struct FxHasher(u64);

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;
    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher(0)
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ b as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ i as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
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

pub type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;

#[inline]
const fn pack_style(style: u64) -> usize {
    // STYLE_MASK = 1 | 2 | 4 | 64 -> pack bits {0,1,2,6} tightly into 0..16.
    ((style & 7) | ((style >> 3) & 8)) as usize
}

pub struct SlotCache {
    /// Direct 4 KB LUT for all 128 ASCII chars x 16 style combinations.
    ascii: Box<[u16; ASCII_SLOTS]>,
    /// Direct LUT for Latin-1 Supplement (U+0080..=U+00FF, e.g. '·') for style 0/1.
    latin1: Box<[u16; LATIN1_SLOTS]>,
    /// Direct LUT for Box Drawing (U+2500..=U+257F), Block Elements (U+2580..=U+259F),
    /// and Geometric Shapes (U+25A0..=U+25FF) for style 0/1.
    box_block: Box<[u16; BOX_BLOCK_SLOTS]>,
    /// Direct LUT for Braille Patterns (U+2800..=U+28FF) for style 0/1.
    braille: Box<[u16; BRAILLE_SLOTS]>,
    /// Fast FxHash fallback for any other valid (char, style) combination.
    fallback: FxHashMap<u64, u16>,
    #[cfg(test)]
    pub hits: u64,
    #[cfg(test)]
    pub misses: u64,
}

impl SlotCache {
    pub fn new() -> Self {
        Self {
            ascii: Box::new([0; ASCII_SLOTS]),
            latin1: Box::new([0; LATIN1_SLOTS]),
            box_block: Box::new([0; BOX_BLOCK_SLOTS]),
            braille: Box::new([0; BRAILLE_SLOTS]),
            fallback: HashMap::with_hasher(FxBuildHasher),
            #[cfg(test)]
            hits: 0,
            #[cfg(test)]
            misses: 0,
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub fn key(ch: char, style: u64) -> Option<u64> {
        (style & !STYLE_MASK == 0).then_some(((ch as u64) << 8) | style)
    }

    #[allow(dead_code)]
    #[inline]
    pub fn index(key: u64) -> usize {
        ((key ^ (key >> 8) ^ (key >> 16)).wrapping_mul(0x9e3779b97f4a7c15) >> 56) as usize
    }

    #[inline]
    pub fn get(&mut self, ch: char, style: u64) -> Option<u16> {
        let found = if style & !STYLE_MASK != 0 {
            None
        } else {
            let cp = ch as u32;
            let raw = if cp < 128 {
                self.ascii[(cp as usize) * 16 + pack_style(style)]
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
            };
            (raw != 0).then_some(raw)
        };
        #[cfg(test)]
        {
            if found.is_some() {
                self.hits += 1;
            } else {
                self.misses += 1;
            }
        }
        found
    }

    #[inline]
    pub fn insert(&mut self, ch: char, style: u64, slot: u16) {
        if slot == 0 || style & !STYLE_MASK != 0 {
            return;
        }
        let cp = ch as u32;
        if cp < 128 {
            self.ascii[(cp as usize) * 16 + pack_style(style)] = slot;
        } else if style <= 1 {
            let st = style as usize;
            if cp < 256 {
                self.latin1[((cp - 128) as usize) * 2 + st] = slot;
            } else if (0x2500..=0x25FF).contains(&cp) {
                self.box_block[((cp - 0x2500) as usize) * 2 + st] = slot;
            } else if (0x2800..=0x28FF).contains(&cp) {
                self.braille[((cp - 0x2800) as usize) * 2 + st] = slot;
            } else {
                self.fallback.insert(((cp as u64) << 8) | style, slot);
            }
        } else {
            self.fallback.insert(((cp as u64) << 8) | style, slot);
        }
    }

    pub fn clear(&mut self) {
        self.ascii.fill(0);
        self.latin1.fill(0);
        self.box_block.fill(0);
        self.braille.fill(0);
        self.fallback.clear();
    }

    pub fn payload_bytes() -> usize {
        (ASCII_SLOTS + LATIN1_SLOTS + BOX_BLOCK_SLOTS + BRAILLE_SLOTS) * std::mem::size_of::<u16>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_key_and_style_guards_prevent_aliases() {
        let mut c = SlotCache::new();
        for style in 0..128 {
            if style & !STYLE_MASK == 0 {
                let k = SlotCache::key(char::MAX, style).unwrap();
                assert_ne!(k, u64::MAX);
                c.insert(char::MAX, style, 513);
                assert_eq!(c.get(char::MAX, style), Some(513));
                c.insert('A', style, (10 + pack_style(style)) as u16);
                assert_eq!(c.get('A', style), Some((10 + pack_style(style)) as u16));
            } else {
                c.insert('a', style, 9);
                assert_eq!(c.get('a', style), None);
            }
        }
        // Direct LUT coverage for Latin-1, Box Drawing, Block Elements, Geometric, and Braille.
        for (i, ch) in ['·', '─', '█', '▓', '▬', '⠀', '⣿'].into_iter().enumerate() {
            for style in [0u64, 1u64] {
                let slot = (100 + i * 2 + style as usize) as u16;
                c.insert(ch, style, slot);
                assert_eq!(c.get(ch, style), Some(slot));
            }
        }
        assert_eq!(SlotCache::payload_bytes(), 6656);
        assert_eq!(SlotCache::key('a', 256), None);
    }

    #[test]
    fn zero_collisions_and_reset_never_replay_old_slot() {
        let mut c = SlotCache::new();
        let first = 'A';
        let bucket = SlotCache::index(SlotCache::key(first, 0).unwrap());
        let other = (1..=0x10ffff)
            .filter_map(char::from_u32)
            .find(|ch| *ch != first && SlotCache::index(SlotCache::key(*ch, 0).unwrap()) == bucket)
            .unwrap();
        c.insert(first, 0, 300);
        c.insert(other, 0, 511);
        assert_eq!(c.get(first, 0), Some(300));
        assert_eq!(c.get(other, 0), Some(511));
        c.clear();
        assert_eq!(c.get(first, 0), None);
        assert_eq!(c.get(other, 0), None);
        c.insert(first, 0, 1);
        assert_eq!(c.get(first, 0), Some(1));
        assert_eq!(c.get(other, 0), None);
    }
}
