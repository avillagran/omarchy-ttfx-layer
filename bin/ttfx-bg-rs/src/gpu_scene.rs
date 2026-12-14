//! Generalized GPU Pass-1 scene engine (`event-horizon`, `load-canyon`,
//! `neon-avenue`, and future 3D scenes).
//!
//! Each scene splits its work cleanly:
//! - Sparse overlays (HUD, text/pixel-font signs, edges, particles, stars,
//!   rain, cars, holograms, water ripples) stay on the CPU `Raster`, tagged
//!   with their view depth using the scene's `depth_scale`.
//! - Heavy per-cell surfaces (Event Horizon's ray-traced disk, Load Canyon's
//!   terrain mesh, Neon Avenue's building facades and wet street) render into
//!   a shared `cols x rows` RGBA8 + depth FBO in Pass 1 using 100% portable
//!   GLES 3.0 / GL 3.3 Core shaders.
//! - Pass 2 composites the Pass-1 cell buffer with the sparse CPU cell planes
//!   and the monospace glyph atlas via a generalized `u_glyph_slots[32]` table.
use std::cell::RefCell;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::horizon_gpu::HorizonGpuFrame;

/// Maximum glyphs in a Pass-1 scene's glyph lookup table.
pub const MAX_GLYPH_SLOTS: usize = 32;

/// Per-scene depth quantization scales (units per world unit in 16-bit depth).
#[allow(dead_code)]
pub const DEPTH_SCALE_HORIZON: f32 = crate::horizon_gpu::DEPTH_SCALE;
pub const DEPTH_SCALE_CANYON: f32 = 256.0;
pub const DEPTH_SCALE_NEON: f32 = 200.0;
/// Covers foreground Abyss depths `0..163.8` at `0.0025`-unit precision while
/// keeping light shafts (`z = 9e3`) cleanly behind all foreground geometry.
pub const DEPTH_SCALE_ABYSS: f32 = 400.0;

/// Maximum concurrent beat waves in `neon-avenue`.
pub const MAX_NEON_WAVES: usize = 6;
/// Maximum concurrent bioluminescent waves in `abyss`.
pub const MAX_ABYSS_WAVES: usize = 5;

/// Load Canyon Pass-1 glyph table: `block()` (1..=6) + shore `'~'` (7).
pub const CANYON_GLYPHS: [char; 7] = ['·', ':', '░', '▒', '▓', '█', '~'];

/// Neon Avenue Pass-1 glyph table (1..=11); alpha 255 = opaque blank black cell.
pub const NEON_GLYPHS: [char; 11] = ['█', '▀', '▒', '░', '▪', '▬', '-', '_', '·', '≈', '~'];

/// Abyss Pass-1 glyph table: `block()` (1..=6) + light shaft `'\\'` (7).
pub const ABYSS_GLYPHS: [char; 7] = ['·', ':', '░', '▒', '▓', '█', '\\'];

/// Which GPU Pass-1 scene pipeline a frame targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SceneKind {
    Horizon,
    Canyon,
    NeonAvenue,
    Abyss,
}

impl SceneKind {
    pub const ALL: [SceneKind; 4] = [
        SceneKind::Horizon,
        SceneKind::Canyon,
        SceneKind::NeonAvenue,
        SceneKind::Abyss,
    ];

    #[inline]
    pub const fn bit(self) -> u8 {
        match self {
            SceneKind::Horizon => 1 << 0,
            SceneKind::Canyon => 1 << 1,
            SceneKind::NeonAvenue => 1 << 2,
            SceneKind::Abyss => 1 << 3,
        }
    }

    pub const fn glyphs(self) -> &'static [char] {
        match self {
            SceneKind::Horizon => &crate::horizon_gpu::RAMP,
            SceneKind::Canyon => &CANYON_GLYPHS,
            SceneKind::NeonAvenue => &NEON_GLYPHS,
            SceneKind::Abyss => &ABYSS_GLYPHS,
        }
    }

    /// True when camera motion invalidates the entire visible viewport every
    /// frame (allowing `wl_layer` to bypass tile-diff merging while keeping
    /// visible-region clipping intact).
    pub const fn is_full_motion(self) -> bool {
        match self {
            SceneKind::Horizon => false,
            SceneKind::Canyon | SceneKind::NeonAvenue | SceneKind::Abyss => true,
        }
    }
}

/// Pre-projected screen-space vertex (28 bytes) for Pass-1 cell-mesh draws.
///
/// Rendered with clip `w = 1.0` so hardware interpolates `w = 1/z` and
/// `(a0, a1, a2)` affinely in screen space on both GLES 3.0 and GL 3.3 Core
/// without needing `noperspective`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneVert {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub a0: f32,
    pub a1: f32,
    pub a2: f32,
    pub tag: u32,
}

/// Per-frame GPU Pass-1 payload for `load-canyon`.
#[derive(Clone, Debug, PartialEq)]
pub struct CanyonGpuFrame {
    pub cols: u32,
    pub rows: u32,
    pub water: f32,
    pub peak: f32,
    pub near: f32,
    pub depth_scale: f32,
    pub verts: Vec<SceneVert>,
    pub indices: Vec<u32>,
    pub print: u64,
}

/// Per-frame GPU Pass-1 payload for `neon-avenue`.
#[derive(Clone, Debug, PartialEq)]
pub struct NeonAvenueGpuFrame {
    pub cols: u32,
    pub rows: u32,
    pub near: f32,
    pub depth_scale: f32,
    pub time: f32,
    /// `[lit, pulse, bass, treble]`
    pub params0: [f32; 4],
    /// `[glitch, bolt, far_windows, glow]`
    pub params1: [f32; 4],
    /// Precomputed byte-range (0..255) colors.
    pub wall_tone: [f32; 3],
    pub wall_dim: [f32; 3],
    pub ground: [f32; 3],
    /// `[su, sv, scan_lot_idx as f32, 0.0]` (`scan_lot_idx = -1` when inactive).
    pub scan: [f32; 4],
    pub first_lot: i32,
    pub lot_count: u32,
    pub wave_count: u32,
    pub waves: [[f32; 2]; MAX_NEON_WAVES],
    /// `lot_count * 2` RGBA32F texels (row 0 = `(neon.r, neon.g, neon.b, h)`,
    /// row 1 = `(z0, seed, board_k, 0.0)`).
    pub lot_texels: Vec<f32>,
    pub verts: Vec<SceneVert>,
    pub indices: Vec<u32>,
    pub print: u64,
}

/// Per-frame GPU Pass-1 payload for `abyss` (light shafts, sand lattice,
/// and ray-traced boulder impostors).
#[derive(Clone, Debug, PartialEq)]
pub struct AbyssGpuFrame {
    pub cols: u32,
    pub rows: u32,
    pub near: f32,
    pub depth_scale: f32,
    pub time: f32,
    pub caustic_gain: f32,
    pub cam_pos: [f32; 3],
    pub cam_right: [f32; 3],
    pub cam_up: [f32; 3],
    pub cam_fwd: [f32; 3],
    /// `[cam.f, cam.cx, cam.cy, cam.aspect]`
    pub cam: [f32; 4],
    /// `[lx, ly, lz, active]` (`active = 1.0` when lamp meets the floor).
    pub lamp: [f32; 4],
    pub wave_count: u32,
    /// `[cx, cy, cz, age]` per active bioluminescent wave.
    pub waves: [[f32; 4]; MAX_ABYSS_WAVES],
    // Pass 1a — Light shafts
    pub shaft_top: u32,
    pub shaft_tick: i32,
    pub shaft_base: i32,
    pub shaft_x_step: f32,
    pub shaft_gaze_x_off: f32,
    pub shaft_treble_boost: f32,
    pub shaft_columns: Vec<f32>,
    // Pass 1b (sand indices `[0..sand_index_count]`) + Pass 1c (boulder quad
    // indices `[sand_index_count..indices.len()]`) in one shared mesh upload.
    pub verts: Vec<SceneVert>,
    pub indices: Vec<u32>,
    pub sand_index_count: u32,
    /// `rock_count * 4` floats: `(cx, cy, cz, rad)` per visible boulder.
    pub rock_texels: Vec<f32>,
    pub print: u64,
}

/// Unified Pass-1 scene frame handed from producer to Wayland layer.
#[derive(Clone, Debug, PartialEq)]
pub enum GpuSceneFrame {
    Horizon(HorizonGpuFrame),
    Canyon(CanyonGpuFrame),
    NeonAvenue(NeonAvenueGpuFrame),
    Abyss(AbyssGpuFrame),
}

impl GpuSceneFrame {
    pub fn kind(&self) -> SceneKind {
        match self {
            Self::Horizon(_) => SceneKind::Horizon,
            Self::Canyon(_) => SceneKind::Canyon,
            Self::NeonAvenue(_) => SceneKind::NeonAvenue,
            Self::Abyss(_) => SceneKind::Abyss,
        }
    }

    pub fn cols(&self) -> u32 {
        match self {
            Self::Horizon(f) => f.cols,
            Self::Canyon(f) => f.cols,
            Self::NeonAvenue(f) => f.cols,
            Self::Abyss(f) => f.cols,
        }
    }

    pub fn rows(&self) -> u32 {
        match self {
            Self::Horizon(f) => f.rows,
            Self::Canyon(f) => f.rows,
            Self::NeonAvenue(f) => f.rows,
            Self::Abyss(f) => f.rows,
        }
    }

    pub fn glyphs(&self) -> &'static [char] {
        self.kind().glyphs()
    }

    pub fn is_full_motion(&self) -> bool {
        self.kind().is_full_motion()
    }

    pub fn print(&self) -> u64 {
        match self {
            Self::Horizon(f) => f.print(),
            Self::Canyon(f) => f.print,
            Self::NeonAvenue(f) => f.print,
            Self::Abyss(f) => f.print,
        }
    }

    pub fn has_pass1(&self) -> bool {
        match self {
            Self::Horizon(f) => f.has_disk(),
            Self::Canyon(f) => !f.verts.is_empty() && (!f.indices.is_empty() || f.verts.len() >= 3),
            Self::NeonAvenue(f) => !f.verts.is_empty() && (!f.indices.is_empty() || f.verts.len() >= 3),
            Self::Abyss(f) => {
                (f.shaft_top > 0 && f.shaft_columns.len() >= 2)
                    || (f.sand_index_count >= 3 && !f.verts.is_empty())
                    || (!f.rock_texels.is_empty() && f.indices.len() > f.sand_index_count as usize)
            }
        }
    }
}

// ---------------------------------------------------------------- the link

/// Shared coordination link between producer thread and Wayland GL layer for
/// all Pass-1 GPU scenes.
#[derive(Default)]
pub struct SceneLink {
    wanted: AtomicU8,
    active: AtomicU8,
    failed: AtomicU8,
    published: Mutex<Option<Arc<GpuSceneFrame>>>,
}

impl SceneLink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    #[allow(dead_code)]
    pub fn wanted(&self, kind: SceneKind) -> bool {
        self.wanted.load(Ordering::Acquire) & kind.bit() != 0
    }

    pub fn active(&self, kind: SceneKind) -> bool {
        self.active.load(Ordering::Acquire) & kind.bit() != 0
    }

    #[allow(dead_code)]
    pub fn failed(&self, kind: SceneKind) -> bool {
        self.failed.load(Ordering::Acquire) & kind.bit() != 0
    }

    /// Bitmask of scene kinds that have been requested and have neither
    /// compiled nor permanently failed.
    pub fn pending_compile_mask(&self) -> u8 {
        let w = self.wanted.load(Ordering::Acquire);
        let a = self.active.load(Ordering::Acquire);
        let f = self.failed.load(Ordering::Acquire);
        w & !a & !f
    }

    /// Record the layer's shader compilation result for `kind`.
    pub fn set_compiled(&self, kind: SceneKind, ok: bool) {
        let bit = kind.bit();
        if ok {
            let new_active = self.active.fetch_or(bit, Ordering::AcqRel) | bit;
            crate::fps_governor::set_gpu_scene_active(new_active != 0);
        } else {
            self.mark_failed(kind);
        }
    }

    /// Permanently mark `kind` failed (e.g. FBO incomplete or compile error)
    /// so the producer immediately reverts to CPU rendering.
    pub fn mark_failed(&self, kind: SceneKind) {
        let bit = kind.bit();
        let new_active = self.active.fetch_and(!bit, Ordering::AcqRel) & !bit;
        self.failed.fetch_or(bit, Ordering::Release);
        crate::fps_governor::set_gpu_scene_active(new_active != 0);
    }

    /// The layer went away: revert all scenes to CPU.
    pub fn deactivate(&self) {
        self.active.store(0, Ordering::Release);
        crate::fps_governor::set_gpu_scene_active(false);
    }

    /// Producer, holding the snapshot lock: publish the frame for these cells.
    pub fn publish(&self, frame: Option<Arc<GpuSceneFrame>>) {
        if let Ok(mut slot) = self.published.lock() {
            *slot = frame;
        }
    }

    /// Layer, holding the snapshot lock: read the published frame.
    pub fn take_published(&self) -> Option<Arc<GpuSceneFrame>> {
        self.published.lock().ok().and_then(|slot| slot.clone())
    }
}

/// `TTFX_BG_SCENE_CPU=1` forces CPU fallback for every Pass-1 GPU scene.
pub fn scene_cpu_forced() -> bool {
    static FORCED: OnceLock<bool> = OnceLock::new();
    *FORCED.get_or_init(|| std::env::var("TTFX_BG_SCENE_CPU").ok().as_deref() == Some("1"))
}

/// Whether CPU fallback is forced via env for `kind`.
pub fn cpu_forced(kind: SceneKind) -> bool {
    if scene_cpu_forced() {
        return true;
    }
    match kind {
        SceneKind::Horizon => crate::horizon_gpu::cpu_forced(),
        SceneKind::Canyon | SceneKind::NeonAvenue | SceneKind::Abyss => false,
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<SceneLink>>> = const { RefCell::new(None) };
    static STAGED: RefCell<Option<Arc<GpuSceneFrame>>> = const { RefCell::new(None) };
    #[cfg(test)]
    static TEST_ACTIVE_MASK: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

pub fn set_current(link: Option<Arc<SceneLink>>) {
    CURRENT.with(|c| *c.borrow_mut() = link);
    STAGED.with(|s| *s.borrow_mut() = None);
}

pub fn current() -> Option<Arc<SceneLink>> {
    CURRENT.with(|c| c.borrow().clone())
}

/// Whether this thread may stage a GPU Pass-1 frame for `kind`.
/// Signals the layer to lazily compile `kind`'s shader on first request.
pub fn gpu_active(kind: SceneKind) -> bool {
    #[cfg(test)]
    if TEST_ACTIVE_MASK.with(|m| m.get() & kind.bit() != 0) {
        return true;
    }
    if cpu_forced(kind) {
        return false;
    }
    CURRENT.with(|c| match c.borrow().as_ref() {
        Some(link) => {
            let bit = kind.bit();
            if link.wanted.load(Ordering::Relaxed) & bit == 0 {
                link.wanted.fetch_or(bit, Ordering::Release);
                crate::frame_wakeup::notify_current();
            }
            link.active(kind)
        }
        None => false,
    })
}

#[cfg(test)]
pub fn set_test_active(kind: SceneKind, on: bool) {
    TEST_ACTIVE_MASK.with(|m| {
        let cur = m.get();
        m.set(if on { cur | kind.bit() } else { cur & !kind.bit() });
    });
}

pub fn stage(frame: GpuSceneFrame) {
    STAGED.with(|s| *s.borrow_mut() = Some(Arc::new(frame)));
}

pub fn take_staged() -> Option<Arc<GpuSceneFrame>> {
    STAGED.with(|s| s.borrow_mut().take())
}

// ----------------------------------------------------------------- shaders

/// Pass-2 composite uniforms and insertion for all Pass-1 GPU scenes.
///
/// Alpha encoding of `u_disk` (Pass-1 RGBA8 output):
/// - `0`: transparent (sparse CPU cell shows through)
/// - `1..=u_glyph_count`: atlas slot `u_glyph_slots[kind - 1]` with `dk.rgb`
/// - `> u_glyph_count` (e.g. `11` for Horizon shadow, `255` for fogged blank):
///   opaque blank black cell (`slot = 0`, `flags = 0`) hiding background/stars
///
/// Cells with `flags & 1 != 0` (such as the `show_fps` overlay) always stay
/// on top of Pass 1.
pub const COMPOSITE_UNIFORMS: &str = "uniform sampler2D u_disk;\nuniform ivec4 u_hbounds;\nuniform int u_glyph_count;\nuniform int u_glyph_slots[32];\n";
pub const COMPOSITE_INSERT: &str = r#"    if ((flags & 1) == 0 && all(greaterThanEqual(ic, u_hbounds.xy)) && all(lessThanEqual(ic, u_hbounds.zw))) {
        vec4 dk = texelFetch(u_disk, ic, 0);
        int kind = int(dk.a * 255.0 + 0.5);
        if (kind > 0) {
            fg = vec4(dk.rgb, 1.0);
            slot = (kind <= u_glyph_count) ? u_glyph_slots[kind - 1] : 0;
            flags = 0;
        }
    }
"#;

/// Wrap the base cell fragment shader with unified Pass-1 compositing.
pub fn composite_fragment(base: &str) -> Option<String> {
    let mark = crate::horizon_gpu::COMPOSITE_MARK;
    base.contains(mark).then(|| {
        format!("{COMPOSITE_UNIFORMS}{}", base.replacen(mark, &format!("{mark}{COMPOSITE_INSERT}"), 1))
    })
}

/// Shared Pass-1 vertex shader for pre-projected screen-space cell meshes.
/// Uses `clip.w = 1.0` (affine interpolation, 100% portable GLES 3.0 & GL 3.3 Core).
pub const MESH_VERTEX: &str = r#"
layout(location = 0) in vec3 in_pos;
layout(location = 1) in vec3 in_attr;
layout(location = 2) in uint in_tag;
uniform float u_cols;
uniform float u_rows;
uniform float u_near;
out float v_w;
out vec3 v_attr;
flat out uint v_tag;
void main() {
    float nx = (in_pos.x / u_cols) * 2.0 - 1.0;
    float ny = (in_pos.y / u_rows) * 2.0 - 1.0;
    float nz = clamp(1.0 - 2.0 * in_pos.z * u_near, -0.999999, 0.999999);
    gl_Position = vec4(nx, ny, nz, 1.0);
    v_w = in_pos.z;
    v_attr = in_attr;
    v_tag = in_tag;
}
"#;

/// Pass-1 fragment shader for `load-canyon` terrain.
///
/// Attributes: `v_attr.x = shade l`, `v_attr.y = height h`, `v_attr.z = stamp`.
/// Glyph indices (1-based in alpha): 1..=6 = `block()`, 7 = `'~'` (shore).
pub const CANYON_FRAGMENT: &str = r#"
uniform sampler2D u_bg;
uniform sampler2D u_ramp;
uniform int u_bg_used;
uniform float u_depth_scale;
uniform float u_water;
uniform float u_peak;
in float v_w;
in vec3 v_attr;
flat in uint v_tag;
out vec4 frag;

vec3 scale_bytes(vec3 c, float k) {
    return floor(clamp(c * k, 0.0, 255.0));
}

vec3 mix_bytes(vec3 a, vec3 b, float t) {
    if (t <= 0.0) return a;
    if (t >= 1.0) return b;
    return floor(a + (b - a) * t);
}

void main() {
    // Touch v_tag trivially so linkers never warn/strip across stages.
    if (v_w <= 0.0 || v_tag == 0xffffffffu) discard;
    ivec2 ic = ivec2(gl_FragCoord.xy);
    vec4 bg = u_bg_used != 0 ? texelFetch(u_bg, ic, 0) : vec4(0.0);
    int flags = int(bg.a * 255.0 + 0.5);
    if ((flags & 1) != 0) discard;
    int inv = int(bg.r * 255.0 + 0.5) * 256 + int(bg.g * 255.0 + 0.5);
    float cell_z = inv == 0 ? 3.0e38 : float(65535 - inv) / u_depth_scale;
    float depth = 1.0 / v_w;
    if (depth >= cell_z) discard;

    float h = v_attr.y;
    float v = clamp(h / u_peak, 0.0, 1.0);
    int idx = clamp(int(v * 255.0 + 0.5), 0, 255);
    vec3 base = floor(texelFetch(u_ramp, ivec2(idx, 0), 0).rgb * 255.0 + 0.5);
    vec3 color = scale_bytes(base, 0.3 + v_attr.x * 0.85 + v_attr.z * 0.5);

    float shore = 1.0 - abs(h - u_water) / 0.12;
    if (shore > 0.0) {
        vec3 sc = mix_bytes(color, vec3(140.0, 220.0, 255.0), 0.5 + shore * 0.5);
        frag = vec4(sc / 255.0, 7.0 / 255.0);
        return;
    }
    if (h < u_water) {
        color = mix_bytes(color, vec3(30.0, 80.0, 170.0), min((u_water - h) * 0.5, 0.4));
    }
    float f = exp(-depth * 0.02);
    float l = (v_attr.x * 0.8 + v_attr.z * 0.3) * (0.4 + 0.6 * f);
    int kind = l < 0.1 ? 1 : (l < 0.2 ? 2 : (l < 0.34 ? 3 : (l < 0.55 ? 4 : (l < 0.8 ? 5 : 6))));
    vec3 out_c = scale_bytes(color, 0.35 + 0.65 * f);
    frag = vec4(out_c / 255.0, float(kind) / 255.0);
}
"#;

/// Pass-1 fragment shader for `neon-avenue` building facades and wet street.
///
/// Tag encoding:
/// - `v_tag & 1u == 0u`: street (`MATERIAL_NEON_STREET`)
/// - `v_tag & 1u == 1u`: building facade (`MATERIAL_NEON_FACADE`)
///   - `v_tag & 2u == 0u`: front face along street
///   - `v_tag & 2u != 0u`: end face facing flight
///   - `v_tag >> 2u`: lot index into `u_lots`
///
/// Glyph table (`NEON_GLYPHS`, 1-based alpha):
/// 1='█', 2='▀', 3='▒', 4='░', 5='▪', 6='▬', 7='-', 8='_', 9='·', 10='≈', 11='~',
/// 255 = opaque blank black cell (occludes stars/lightning behind fogged geometry).
pub const NEON_AVENUE_FRAGMENT: &str = r#"
uniform sampler2D u_bg;
uniform sampler2D u_lots;
uniform int u_bg_used;
uniform float u_depth_scale;
uniform float u_time;
uniform vec4 u_params0;   // lit, pulse, bass, treble
uniform vec4 u_params1;   // glitch, bolt, far_windows, glow
uniform vec3 u_wall_tone;
uniform vec3 u_wall_dim;
uniform vec3 u_ground;
uniform vec4 u_scan;      // su, sv, scan_lot_idx, 0
uniform ivec2 u_lot_info; // first_lot, lot_count
uniform int u_wave_count;
uniform vec2 u_waves[6];  // (front_z, k)
in float v_w;
in vec3 v_attr;
flat in uint v_tag;
out vec4 frag;

const float STREET = 6.0;
const float LOT = 7.0;
const float BLOCK = 35.0;
const vec3 HACK = vec3(80.0, 240.0, 255.0);

float variant(uint n) {
    n ^= n >> 16u;
    n *= 0x7feb352du;
    n ^= n >> 15u;
    n *= 0x846ca68bu;
    n ^= n >> 16u;
    return float(n >> 8u) / 16777216.0;
}

float hash3(int x, int y, int z) {
    return variant((uint(x) * 73856093u) ^ (uint(y) * 19349663u) ^ (uint(z) * 83492791u));
}

float s3(float t) { return t * t * (3.0 - 2.0 * t); }

float noise2(float x, float y) {
    float xi = floor(x);
    float yi = floor(y);
    float fx = s3(x - xi);
    float fy = s3(y - yi);
    int i = int(xi);
    int j = int(yi);
    float a = mix(hash3(i, j, 3), hash3(i + 1, j, 3), fx);
    float b = mix(hash3(i, j + 1, 3), hash3(i + 1, j + 1, 3), fx);
    return a + (b - a) * fy;
}

float noise3(vec3 p) {
    vec3 i = floor(p);
    vec3 f = vec3(s3(p.x - i.x), s3(p.y - i.y), s3(p.z - i.z));
    int x = int(i.x);
    int y = int(i.y);
    int z = int(i.z);
    float a0 = mix(mix(hash3(x, y, z), hash3(x + 1, y, z), f.x), mix(hash3(x, y + 1, z), hash3(x + 1, y + 1, z), f.x), f.y);
    float a1 = mix(mix(hash3(x, y, z + 1), hash3(x + 1, y, z + 1), f.x), mix(hash3(x, y + 1, z + 1), hash3(x + 1, y + 1, z + 1), f.x), f.y);
    return a0 + (a1 - a0) * f.z;
}

vec3 scale_bytes(vec3 c, float k) {
    return floor(clamp(c * k, 0.0, 255.0));
}

vec3 mix_bytes(vec3 a, vec3 b, float t) {
    if (t <= 0.0) return a;
    if (t >= 1.0) return b;
    return floor(a + (b - a) * t);
}

vec3 neon_color(int k) {
    if (k == 0) return vec3(255.0, 60.0, 200.0);
    if (k == 1) return vec3(60.0, 230.0, 255.0);
    if (k == 2) return vec3(255.0, 170.0, 60.0);
    if (k == 3) return vec3(160.0, 100.0, 255.0);
    return vec3(80.0, 255.0, 170.0);
}

vec3 window_color(int k) {
    if (k == 0) return vec3(255.0, 190.0, 100.0);
    if (k == 1) return vec3(110.0, 220.0, 255.0);
    if (k == 2) return vec3(255.0, 110.0, 210.0);
    return vec3(220.0, 230.0, 255.0);
}

vec4 emit(int kind, vec3 c) {
    return vec4(c / 255.0, float(kind) / 255.0);
}

vec4 shade_street(float x, float z, float d) {
    float fog = exp(-d * (1.0 / 70.0));
    if (fog < 0.03) {
        return vec4(0.0, 0.0, 0.0, 1.0);
    }
    float ax = abs(x);
    float zb = fract(z * (1.0 / BLOCK)) * BLOCK;
    if (zb > 28.6 && zb < 30.4 && ax < STREET && fract(x * (1.0 / 0.9)) < 0.5) {
        return emit(6, scale_bytes(vec3(170.0, 170.0, 190.0), 0.45 * fog));
    }
    if (ax < 0.1 && fract(z * 0.25) < 0.45) {
        return emit(7, scale_bytes(vec3(255.0, 190.0, 80.0), 0.7 * fog));
    }
    if (abs(ax - (STREET - 1.4)) < 0.07) {
        return emit(8, scale_bytes(vec3(100.0, 100.0, 150.0), 0.6 * fog));
    }
    vec4 dry = emit(9, scale_bytes(u_ground, fog));
    float e = min(ax / STREET, 1.0);
    float edge = e * e * e * 0.5;
    float gain = fog * u_params1.w;
    if ((1.4 + edge) * gain < 0.07) {
        return dry;
    }
    float puddle = smoothstep(0.42, 0.7, noise2(x * 0.25 + 7.0, z * 0.12));
    gain = (puddle * 1.4 + edge) * gain;
    if (gain < 0.07) {
        return dry;
    }
    float n2 = noise2(x * 0.9 + u_time * 0.35, z * 0.3 - u_time * 0.25);
    float refl = n2 * n2 * gain;
    if (refl > 0.07) {
        int block_idx = int(floor(z * (1.0 / BLOCK)));
        int j = min(int(floor((z - float(block_idx) * BLOCK) * (1.0 / LOT))), 3);
        int lot_i = block_idx * 4 + j;
        int k = (lot_i - u_lot_info.x) * 2 + (x > 0.0 ? 1 : 0);
        vec3 neon = (k >= 0 && k < u_lot_info.y)
            ? texelFetch(u_lots, ivec2(k, 0), 0).rgb
            : vec3(255.0, 60.0, 200.0);
        int kind = refl > 0.5 ? 10 : (refl > 0.25 ? 11 : 7);
        return emit(kind, scale_bytes(neon, min(refl, 1.0)));
    }
    return dry;
}

vec4 shade_facade(float u, float v, float d, int lot_idx, bool is_front) {
    float fog = exp(-d * (1.0 / 80.0));
    if (fog < 0.03) {
        return vec4(0.0, 0.0, 0.0, 1.0);
    }
    vec4 row0 = texelFetch(u_lots, ivec2(lot_idx, 0), 0);
    vec4 row1 = texelFetch(u_lots, ivec2(lot_idx, 1), 0);
    vec3 neon = row0.rgb;
    float h = row0.a;
    float z0 = row1.x;
    int seed = int(floor(row1.y + 0.5));
    int board_k = int(floor(row1.z + 0.5));

    float lit = u_params0.x;
    float pulse = u_params0.y;
    float bass = u_params0.z;
    float treble = u_params0.w;
    float glitch = u_params1.x;
    float far_windows = u_params1.z;

    vec4 wall = emit(1, fog <= 0.5 ? u_wall_dim : scale_bytes(u_wall_tone, fog));

    if (v >= 2.3 && v < 2.7) {
        return emit(2, scale_bytes(neon, (0.45 + 0.55 * pulse) * max(fog, 0.2)));
    }
    if (v < 2.3) {
        bool glass = fract(u * 1.3) < 0.85 && v > 0.3;
        if (glass) {
            return emit(3, scale_bytes(mix_bytes(neon, vec3(255.0, 230.0, 200.0), 0.5), (0.3 + bass * 0.3) * fog));
        }
        return wall;
    }

    int scan_lot = int(floor(u_scan.z + 0.5));
    bool has_scan = false;
    float scan_r = 0.0;
    if (is_front && lot_idx == scan_lot) {
        float du = u - u_scan.x;
        float dv = (v - u_scan.y) * 0.8;
        float r = sqrt(du * du + dv * dv);
        if (r < 7.0) {
            has_scan = true;
            scan_r = r;
        }
    }

    if (board_k >= 0 && is_front) {
        float u0 = 1.0;
        float u1 = LOT - 1.7;
        float v0 = h - 9.0;
        float v1 = h - 4.0;
        if (u >= u0 && u < u1 && v >= v0 && v < v1) {
            float fu = (u - u0) / (u1 - u0);
            float fv = (v - v0) / (v1 - v0);
            if (fu < 0.04 || fu > 0.96 || fv < 0.06 || fv > 0.94) {
                return emit(1, scale_bytes(neon, (0.5 + 0.5 * pulse) * max(fog, 0.3)));
            }
            float bar = floor(fu * 14.0);
            float level = ((board_k & 1) == 0)
                ? (noise3(vec3(bar * 0.7, u_time * 2.5, float(board_k))) * (0.35 + bass * 0.9) + treble * 0.2)
                : (0.5 + 0.5 * sin(bar * 0.5 - u_time * 3.0));
            vec3 tint = neon_color((board_k + 1) - ((board_k + 1) / 5) * 5);
            if (fv < min(level, 1.0) * 0.62) {
                return emit(1, scale_bytes(mix_bytes(tint, vec3(255.0), fv * 0.5), (0.4 + 0.5 * fv) * max(fog, 0.3)));
            }
            return emit(4, scale_bytes(tint, 0.18 * max(fog, 0.3)));
        }
    }

    float cu = u * (1.0 / 1.1);
    float cw = v * (1.0 / 1.45);
    int col = int(floor(cu));
    int row = int(floor(cw));
    bool is_far = d > far_windows;
    float fu = cu - float(col);
    float fv = cw - float(row);
    bool pane = fu >= 0.2 && fu < 0.8 && fv >= 0.22 && fv < 0.78;
    if (!is_far && !pane && !has_scan) {
        return wall;
    }

    float hsh = hash3(col, row, seed);
    float wz = is_front ? (z0 + u) : z0;
    float wave = 0.0;
    for (int i = 0; i < 6; i++) {
        if (i >= u_wave_count) break;
        vec2 wv = u_waves[i];
        wave = max(wave, max(1.0 - abs(wz - wv.x) / 3.0, 0.0) * wv.y);
    }

    bool on = wave > 0.2 || has_scan;
    if (!on) {
        int epoch = int(floor(u_time * 0.08 + hsh * 13.0));
        on = hash3(col, row + epoch * 977, seed + 5) < lit;
    }

    vec3 base = window_color(int(hsh * 4.0) & 3);
    vec3 tint = has_scan
        ? mix_bytes(HACK, vec3(255.0, 80.0, 220.0), scan_r * (1.0 / 7.0))
        : (wave > 0.0 ? mix_bytes(base, vec3(255.0), wave * 0.5) : base);

    if (has_scan) {
        if (fract((scan_r - u_time * 9.0) * (1.0 / 3.0)) < 0.35 / 3.0) {
            return emit(4, scale_bytes(HACK, 0.8 * (1.0 - scan_r / 7.0) + 0.2));
        }
    }
    if (is_far) {
        if (on && hsh < 0.75) {
            return emit(5, scale_bytes(tint, (0.18 + hsh * 0.4 + wave * 0.5) * fog));
        }
        return wall;
    }
    if (!pane) {
        return wall;
    }
    if (on) {
        float bright = min(0.2 + 0.25 * hsh + wave * 0.6 + (has_scan ? 0.5 * (1.0 - scan_r / 7.0) : 0.0), 1.0);
        float flick = (glitch > 0.3 && hsh > 0.9) ? 0.3 : 1.0;
        return emit(1, scale_bytes(tint, bright * fog * flick));
    }
    return emit(3, scale_bytes(vec3(24.0, 20.0, 44.0), fog));
}

void main() {
    if (v_w <= 0.0) discard;
    ivec2 ic = ivec2(gl_FragCoord.xy);
    vec4 bg = u_bg_used != 0 ? texelFetch(u_bg, ic, 0) : vec4(0.0);
    int flags = int(bg.a * 255.0 + 0.5);
    if ((flags & 1) != 0) discard;
    int inv = int(bg.r * 255.0 + 0.5) * 256 + int(bg.g * 255.0 + 0.5);
    float cell_z = inv == 0 ? 3.0e38 : float(65535 - inv) / u_depth_scale;
    float d = 1.0 / v_w;
    if (d >= cell_z) discard;

    float u = v_attr.x * d;
    float v = v_attr.y * d;
    if ((v_tag & 1u) == 0u) {
        frag = shade_street(u, v, d);
    } else {
        int lot_idx = int(v_tag >> 2u);
        bool is_front = (v_tag & 2u) == 0u;
        frag = shade_facade(u, v, d, lot_idx, is_front);
    }
}
"#;

/// Pass 1a fragment shader for `abyss` surface light shafts (drawn first at
/// far depth `z = 9e3` with depth writes disabled).
///
/// Glyph indices (1-based in `ABYSS_GLYPHS`): 1 = `'·'`, 7 = `'\\'`.
pub const ABYSS_SHAFT_FRAGMENT: &str = r#"
uniform sampler2D u_bg;
uniform sampler2D u_shafts;
uniform int u_bg_used;
uniform float u_depth_scale;
uniform int u_top;
uniform int u_tick;
uniform int u_shaft_base;
uniform int u_shaft_max_k;
uniform float u_x_step;
uniform float u_gaze_x_off;
uniform float u_treble_boost;
out vec4 frag;

float variant(uint n) {
    n ^= n >> 16u;
    n *= 0x7feb352du;
    n ^= n >> 15u;
    n *= 0x846ca68bu;
    n ^= n >> 16u;
    return float(n >> 8u) / 16777216.0;
}

float hash3(int x, int y, int z) {
    return variant((uint(x) * 73856093u) ^ (uint(y) * 19349663u) ^ (uint(z) * 83492791u));
}

float s3(float t) { return t * t * (3.0 - 2.0 * t); }

vec3 scale_bytes(vec3 c, float k) {
    return floor(clamp(c * k, 0.0, 255.0));
}

void main() {
    ivec2 ic = ivec2(gl_FragCoord.xy);
    if (ic.y >= u_top) discard;
    vec4 bg = u_bg_used != 0 ? texelFetch(u_bg, ic, 0) : vec4(0.0);
    int flags = int(bg.a * 255.0 + 0.5);
    if ((flags & 1) != 0) discard;
    int inv = int(bg.r * 255.0 + 0.5) * 256 + int(bg.g * 255.0 + 0.5);
    if (inv != 0) {
        float cell_z = float(65535 - inv) / u_depth_scale;
        if (9000.0 >= cell_z) discard;
    }

    float y_f = float(ic.y);
    float y_off = y_f * 0.55 * 0.22 + u_gaze_x_off;
    float s = float(ic.x) * u_x_step + y_off;
    float i_f = floor(s);
    int k = clamp(int(i_f) - u_shaft_base, 0, u_shaft_max_k);
    float a = texelFetch(u_shafts, ivec2(k, 0), 0).r;
    float b = texelFetch(u_shafts, ivec2(k + 1, 0), 0).r;
    float n = a + (b - a) * s3(s - i_f);
    if (n <= 0.64) discard;
    float fall = (1.0 - y_f / float(u_top)) * u_treble_boost;
    float l = (n - 0.64) / 0.36 * fall;
    if (l <= 0.08) discard;
    if (hash3(ic.x, ic.y, u_tick) >= l * 1.6) discard;
    int kind = l > 0.4 ? 7 : 1;
    vec3 col = scale_bytes(vec3(70.0, 140.0, 170.0), 0.25 + l * 0.6);
    frag = vec4(col / 255.0, float(kind) / 255.0);
}
"#;

/// Pass 1b fragment shader for `abyss` Gouraud-lit sand floor lattice.
///
/// Attributes: `v_attr.x = l`, `v_attr.y = lamp_k`, `v_attr.z = bio`.
/// Glyph indices (1-based in `ABYSS_GLYPHS`): 1..=6 = `block()`.
pub const ABYSS_SAND_FRAGMENT: &str = r#"
uniform sampler2D u_bg;
uniform int u_bg_used;
uniform float u_depth_scale;
in float v_w;
in vec3 v_attr;
flat in uint v_tag;
out vec4 frag;

vec3 scale_bytes(vec3 c, float k) {
    return floor(clamp(c * k, 0.0, 255.0));
}

vec3 mix_bytes(vec3 a, vec3 b, float t) {
    if (t <= 0.0) return a;
    if (t >= 1.0) return b;
    return floor(a + (b - a) * t);
}

int block_kind(float l) {
    return l < 0.1 ? 1 : (l < 0.2 ? 2 : (l < 0.34 ? 3 : (l < 0.55 ? 4 : (l < 0.8 ? 5 : 6))));
}

void main() {
    if (v_w <= 0.0 || v_tag == 0xffffffffu) discard;
    ivec2 ic = ivec2(gl_FragCoord.xy);
    vec4 bg = u_bg_used != 0 ? texelFetch(u_bg, ic, 0) : vec4(0.0);
    int flags = int(bg.a * 255.0 + 0.5);
    if ((flags & 1) != 0) discard;
    int inv = int(bg.r * 255.0 + 0.5) * 256 + int(bg.g * 255.0 + 0.5);
    float cell_z = inv == 0 ? 3.0e38 : float(65535 - inv) / u_depth_scale;
    float depth = 1.0 / v_w;
    if (depth >= cell_z) discard;

    float f = exp(-depth * 0.065);
    vec3 base = mix_bytes(vec3(196.0, 170.0, 120.0), vec3(255.0, 215.0, 160.0), min(v_attr.y, 1.0));
    base = mix_bytes(base, vec3(90.0, 230.0, 255.0), min(v_attr.z, 1.0));
    float l = v_attr.x;
    int kind = block_kind(l * f);
    vec3 col = mix_bytes(vec3(3.0, 20.0, 38.0), scale_bytes(base, 0.3 + l * 0.75), f);
    frag = vec4(col / 255.0, float(kind) / 255.0);
}
"#;

/// Pass 1c fragment shader for `abyss` ray-traced boulder sphere impostors.
///
/// Each boulder emits a screen-space bounding quad (`v_tag = rock_idx`) via
/// `MESH_VERTEX`. The fragment shader casts the exact camera ray for cell
/// center `gl_FragCoord.xy`, intersects sphere `(c, rad)` from `u_rocks`,
/// writes `gl_FragDepth` using the exact `MESH_VERTEX` clip->window mapping
/// `0.5 * clamp(1 - 2 * (1/depth) * u_near, -0.999999, 0.999999) + 0.5` so
/// half-sunk boulders depth-test cleanly against both sand and each other.
pub const ABYSS_ROCK_FRAGMENT: &str = r#"
uniform sampler2D u_bg;
uniform sampler2D u_rocks;
uniform int u_bg_used;
uniform float u_depth_scale;
uniform float u_near;
uniform float u_time;
uniform float u_caustic_gain;
uniform vec3 u_cam_pos;
uniform vec3 u_cam_right;
uniform vec3 u_cam_up;
uniform vec3 u_cam_fwd;
uniform vec4 u_cam;       // f, cx, cy, aspect
uniform vec4 u_lamp;      // lx, ly, lz, active
uniform int u_wave_count;
uniform vec4 u_waves[5];  // cx, cy, cz, age
in float v_w;
in vec3 v_attr;
flat in uint v_tag;
out vec4 frag;

const float TAU = 6.283185307179586;
const float KZ_114 = TAU * 114.0 / 1024.0;
const float KZ_212 = TAU * 212.0 / 1024.0;

float variant(uint n) {
    n ^= n >> 16u;
    n *= 0x7feb352du;
    n ^= n >> 15u;
    n *= 0x846ca68bu;
    n ^= n >> 16u;
    return float(n >> 8u) / 16777216.0;
}

float hash3(int x, int y, int z) {
    return variant((uint(x) * 73856093u) ^ (uint(y) * 19349663u) ^ (uint(z) * 83492791u));
}

float s3(float t) { return t * t * (3.0 - 2.0 * t); }

float noise3(vec3 p) {
    vec3 i = floor(p);
    vec3 f = vec3(s3(p.x - i.x), s3(p.y - i.y), s3(p.z - i.z));
    int x = int(i.x);
    int y = int(i.y);
    int z = int(i.z);
    float a0 = mix(mix(hash3(x, y, z), hash3(x + 1, y, z), f.x), mix(hash3(x, y + 1, z), hash3(x + 1, y + 1, z), f.x), f.y);
    float a1 = mix(mix(hash3(x, y, z + 1), hash3(x + 1, y, z + 1), f.x), mix(hash3(x, y + 1, z + 1), hash3(x + 1, y + 1, z + 1), f.x), f.y);
    return a0 + (a1 - a0) * f.z;
}

float caustic(float x, float z, float t) {
    float row = sin(z * KZ_114 + t * 0.5);
    float col = sin(x * 0.8 - t * 0.4);
    float c = sin(x * 1.1 + t * 0.9 + row) * sin(z * KZ_212 - t * 0.7 + col);
    float u = 1.0 - abs(c);
    float u2 = u * u;
    return u2 * u2 * u2 * u;
}

vec3 scale_bytes(vec3 c, float k) {
    return floor(clamp(c * k, 0.0, 255.0));
}

vec3 mix_bytes(vec3 a, vec3 b, float t) {
    if (t <= 0.0) return a;
    if (t >= 1.0) return b;
    return floor(a + (b - a) * t);
}

int block_kind(float l) {
    return l < 0.1 ? 1 : (l < 0.2 ? 2 : (l < 0.34 ? 3 : (l < 0.55 ? 4 : (l < 0.8 ? 5 : 6))));
}

void main() {
    if (v_w <= 0.0 || v_attr.x < -1.0e30) discard;
    ivec2 ic = ivec2(gl_FragCoord.xy);
    vec4 bg = u_bg_used != 0 ? texelFetch(u_bg, ic, 0) : vec4(0.0);
    int flags = int(bg.a * 255.0 + 0.5);
    if ((flags & 1) != 0) discard;
    int inv = int(bg.r * 255.0 + 0.5) * 256 + int(bg.g * 255.0 + 0.5);
    float cell_z = inv == 0 ? 3.0e38 : float(65535 - inv) / u_depth_scale;

    vec4 rock = texelFetch(u_rocks, ivec2(int(v_tag), 0), 0);
    vec3 c = rock.xyz;
    float rad = rock.w;
    vec3 d = normalize(
        u_cam_fwd
        + u_cam_right * ((gl_FragCoord.x - u_cam.y) / (u_cam.x * u_cam.w))
        + u_cam_up * ((u_cam.z - gl_FragCoord.y) / u_cam.x)
    );
    vec3 oc = u_cam_pos - c;
    float cc = dot(oc, oc) - rad * rad;
    float b = dot(oc, d);
    float h = b * b - cc;
    if (h < 0.0) discard;
    float t_hit = -b - sqrt(h);
    if (t_hit < u_near) discard;
    float depth = t_hit * dot(d, u_cam_fwd);
    if (depth <= 0.0 || depth >= cell_z) discard;

    float ndc_z = clamp(1.0 - 2.0 * (1.0 / depth) * u_near, -0.999999, 0.999999);
    gl_FragDepth = 0.5 * ndc_z + 0.5;

    vec3 hit = u_cam_pos + d * t_hit;
    vec3 n = (hit - c) / rad;
    vec3 sun = normalize(vec3(0.5, 0.8, 0.25));
    float diff = max(dot(n, sun), 0.0);
    float ca = caustic(hit.x, hit.z, u_time) * u_caustic_gain;
    float lamp_k = 0.0;
    if (u_lamp.w > 0.5) {
        float dx = hit.x - u_lamp.x;
        float dz = hit.z - u_lamp.z;
        lamp_k = exp(-(dx * dx + dz * dz) / 2.4) * 1.3;
    }
    float bio = 0.0;
    for (int i = 0; i < 5; i++) {
        if (i >= u_wave_count) break;
        vec4 wv = u_waves[i];
        float near_w = 1.0 - abs(length(hit - wv.xyz) - wv.w * 5.0);
        bio += max(near_w, 0.0) * (1.0 - wv.w / 4.5);
    }
    float l = 0.08 + diff * 0.62 + ca + lamp_k + bio * 0.8;
    float moss = noise3(hit * 1.7);
    vec3 base = mix_bytes(vec3(88.0, 92.0, 98.0), vec3(70.0, 110.0, 80.0), moss);
    base = mix_bytes(base, vec3(255.0, 215.0, 160.0), min(lamp_k, 1.0));
    base = mix_bytes(base, vec3(90.0, 230.0, 255.0), min(bio, 1.0));
    float f = exp(-depth * 0.065);
    int kind = block_kind(l * f);
    vec3 col = mix_bytes(vec3(3.0, 20.0, 38.0), scale_bytes(base, 0.25 + l * 0.7), f);
    frag = vec4(col / 255.0, float(kind) / 255.0);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::horizon_gpu::{decode_depth_with_scale, depth_attrs_with_scale, depth_bytes};

    #[test]
    fn scene_vert_layout_is_28_bytes() {
        assert_eq!(std::mem::size_of::<SceneVert>(), 28);
    }

    #[test]
    fn per_scene_depth_scales_cover_canyon_neon_and_abyss_ranges() {
        for (scale, samples) in [
            (DEPTH_SCALE_CANYON, &[0.0f32, 0.5, 12.3, 64.0, 120.5, 250.0][..]),
            (DEPTH_SCALE_NEON, &[0.0f32, 0.01, 0.2, 15.0, 100.0, 195.0, 320.0][..]),
            (DEPTH_SCALE_ABYSS, &[0.0f32, 0.01, 0.1, 15.0, 60.0, 120.0, 150.0][..]),
        ] {
            for &z in samples {
                let attrs = depth_attrs_with_scale(z, scale) | 1;
                assert_eq!(attrs & 0xffff_ffff, 1);
                let back = decode_depth_with_scale(depth_bytes(attrs).unwrap(), scale);
                assert!(back <= z && z - back < 1.0 / scale + 1e-5, "scale={scale} z={z} -> {back}");
            }
            assert_eq!(depth_attrs_with_scale(1e5, scale), 0, "stars stay at infinity");
        }
        assert_eq!(
            depth_attrs_with_scale(9e3, DEPTH_SCALE_ABYSS),
            0,
            "abyss light shafts at far depth stay behind all foreground geometry"
        );
    }

    #[test]
    fn unified_composite_shader_wraps_cell_shader_with_32_slots() {
        let base = "uniform int a;\nvoid main() {\n    int flags = 0;\n    int slot = int(fg.a * 255.0 + 0.5) + (flags >> 1) * 256;\n    x;\n}\n";
        let out = composite_fragment(base).unwrap();
        assert!(out.starts_with(COMPOSITE_UNIFORMS));
        assert_eq!(out.matches("u_glyph_slots[kind - 1]").count(), 1);
        assert!(out.contains("(flags & 1) == 0"));
        assert!(composite_fragment("void main() {}").is_none());
    }

    #[test]
    fn scene_link_tracks_per_kind_state_and_governor() {
        let link = SceneLink::new();
        assert_eq!(link.pending_compile_mask(), 0);
        set_current(Some(link.clone()));
        assert!(!gpu_active(SceneKind::Canyon) || cpu_forced(SceneKind::Canyon));
        if !cpu_forced(SceneKind::Canyon) {
            assert!(link.wanted(SceneKind::Canyon));
            assert!(!link.wanted(SceneKind::NeonAvenue));
            assert_eq!(link.pending_compile_mask(), SceneKind::Canyon.bit());
            link.set_compiled(SceneKind::Canyon, true);
            assert!(gpu_active(SceneKind::Canyon));
            assert!(crate::fps_governor::gpu_scene_active());
            link.mark_failed(SceneKind::Canyon);
            assert!(link.failed(SceneKind::Canyon));
            assert!(!gpu_active(SceneKind::Canyon));
            assert!(!crate::fps_governor::gpu_scene_active());
        }
        link.deactivate();
        assert!(!crate::fps_governor::gpu_scene_active());
        set_current(None);
    }
}
