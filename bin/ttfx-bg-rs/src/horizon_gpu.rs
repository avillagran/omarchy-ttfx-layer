//! Event Horizon on the GPU: the accretion disk, the shadow and the photon
//! ring are ray traced per cell by a GLES 3.0 / GL 3.3 core shader instead of
//! on one CPU core.
//!
//! The split keeps the scene glyph-faithful:
//! - The producer still runs `Horizon::step` and draws the sparse elements
//!   (stars, jets, the torn star stream, debris) into its raster. It skips the
//!   per-cell ray trace and stages a compact [`HorizonGpuFrame`] instead: the
//!   camera, time, audio glow and hot spots, everything the trace reads.
//! - Each sparse cell carries its view depth (see [`depth_attrs`]), so the GPU
//!   decides per cell, exactly as the CPU depth test did, whether the disk,
//!   shadow or ring is nearer than the particle drawn there.
//! - The layer resolves the disk once per cell into a small `cols x rows`
//!   texture (pass 1) and composites it with the ordinary cell textures and
//!   the same monospace glyph atlas (pass 2): the ten ramp glyphs are seeded
//!   in the atlas so the shader can name their slots.
//!
//! The GPU route is taken only when a layer that compiled the shader is
//! running ([`HorizonLink::active`]) and `TTFX_BG_HORIZON_CPU=1` is not set.
//! Headless tests, `--render`, the preview daemon and every fallback keep the
//! CPU ray trace unchanged.
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Most hot spots the disk carries (`Horizon::land` caps them at 14).
pub const MAX_SPOTS: usize = 14;

/// The glyph density ramp of `scenes3d::ramp`, in order.
pub const RAMP: [char; 10] = ['.', '·', ':', '-', '=', '+', '*', '#', '%', '@'];
/// Style bits of every raster cell (`Raster::drain` hands them out bold).
pub const RAMP_STYLE: u64 = 1;

/// Everything the per-cell ray trace reads, for one frame.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct HorizonGpuFrame {
    pub cols: u32,
    pub rows: u32,
    pub cam_pos: [f32; 3],
    pub cam_right: [f32; 3],
    pub cam_up: [f32; 3],
    pub cam_fwd: [f32; 3],
    pub cam_f: f32,
    pub cam_cx: f32,
    pub cam_cy: f32,
    pub aspect: f32,
    /// View depth of the hole: the photon ring's depth.
    pub hd: f32,
    pub time: f32,
    /// The disk's brightness, `0.8 + glow * 0.6 + gulp * 0.25`.
    pub glow: f32,
    pub treble: f32,
    pub gulp: f32,
    /// Traced cells, inclusive: `[x0, y0, x1, y1]`.
    pub disk_bounds: [i32; 4],
    pub spot_count: u32,
    /// `[r, a, heat, 0]` of each hot spot.
    pub spots: [[f32; 4]; MAX_SPOTS],
}

impl HorizonGpuFrame {
    /// A fingerprint of the frame, mixed into the producer's frame print so a
    /// frame whose sparse cells did not change is still sent when the disk moved.
    pub fn print(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut mix = |v: u32| {
            h ^= v as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        mix(self.cols);
        mix(self.rows);
        for v in [self.cam_pos, self.cam_right, self.cam_up, self.cam_fwd].iter().flatten() {
            mix(v.to_bits());
        }
        for v in [self.cam_f, self.cam_cx, self.cam_cy, self.aspect, self.hd, self.time, self.glow, self.treble, self.gulp] {
            mix(v.to_bits());
        }
        for v in self.disk_bounds {
            mix(v as u32);
        }
        mix(self.spot_count);
        for v in self.spots.iter().flatten() {
            mix(v.to_bits());
        }
        h
    }

    /// Whether the traced rectangle holds any cell of the grid.
    pub fn has_disk(&self) -> bool {
        let [x0, y0, x1, y1] = self.disk_bounds;
        x1 >= x0 && y1 >= y0 && x1 >= 0 && y1 >= 0 && (x0 as i64) < self.cols as i64 && (y0 as i64) < self.rows as i64
    }
}

// ------------------------------------------------------------ depth in attrs
/// Set on a cell whose `attrs` carries a view depth for the GPU depth test.
pub const ATTR_DEPTH: u64 = 1 << 48;
const ATTR_DEPTH_SHIFT: u32 = 32;
/// Depth units per world unit: 16 bits cover `0..64`, a thousandth apart.
pub const DEPTH_SCALE: f32 = 1024.;
const DEPTH_MAX_CODE: u32 = 65534;

/// The bits a raster cell at view depth `z` adds to its `attrs` using a custom
/// `scale` (units per world unit): nothing for infinity or depths beyond
/// `DEPTH_MAX_CODE / scale`.
pub fn depth_attrs_with_scale(z: f32, scale: f32) -> u64 {
    if !(scale > 0. && z >= 0. && z < DEPTH_MAX_CODE as f32 / scale) {
        return 0;
    }
    let code = ((z * scale) as u32).min(DEPTH_MAX_CODE);
    ATTR_DEPTH | (code as u64) << ATTR_DEPTH_SHIFT
}

/// The bits a raster cell at view depth `z` adds to its `attrs`: nothing for
/// what lies at infinity (stars) or beyond 64 units, which every disk, shadow
/// and ring cell is nearer than anyway.
#[allow(dead_code)]
pub fn depth_attrs(z: f32) -> u64 {
    depth_attrs_with_scale(z, DEPTH_SCALE)
}

/// The two bytes a cell's depth takes in the `bg` plane's otherwise unused
/// red and green (cells without a background): `0xffff - code`, so an empty
/// cell (zero bytes) is infinitely far.
pub fn depth_bytes(attrs: u64) -> Option<[u8; 2]> {
    (attrs & ATTR_DEPTH != 0).then(|| {
        let code = ((attrs >> ATTR_DEPTH_SHIFT) & 0xffff) as u32;
        let inv = 0xffff - code.min(DEPTH_MAX_CODE);
        [(inv >> 8) as u8, inv as u8]
    })
}

/// The depth the shader decodes from `depth_bytes` with `scale`; `INFINITY` for none.
#[cfg(test)]
pub fn decode_depth_with_scale(bytes: [u8; 2], scale: f32) -> f32 {
    let inv = (bytes[0] as u32) << 8 | bytes[1] as u32;
    if inv == 0 { f32::INFINITY } else { (0xffff - inv) as f32 / scale }
}

/// The depth the shader decodes from `depth_bytes`; `INFINITY` for none.
#[cfg(test)]
pub fn decode_depth(bytes: [u8; 2]) -> f32 {
    decode_depth_with_scale(bytes, DEPTH_SCALE)
}

// ---------------------------------------------------------------- the link
/// Shared by the producer thread and the layer that presents its frames.
#[allow(dead_code)]
#[derive(Default)]
pub struct HorizonLink {
    /// The producer drew an Event Horizon frame and would trace it on the GPU.
    wanted: AtomicBool,
    /// The layer compiled the shader: frames may skip the CPU trace.
    active: AtomicBool,
    /// The layer tried and failed: never ask again.
    failed: AtomicBool,
    /// The frame published with the current cell snapshot. Written and read
    /// under the snapshot mutex, so cells and frame always match.
    published: Mutex<Option<HorizonGpuFrame>>,
}

#[allow(dead_code)]
impl HorizonLink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub fn wanted(&self) -> bool {
        self.wanted.load(Ordering::Acquire)
    }
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
    /// The layer's verdict once it tried to compile the shader.
    pub fn set_compiled(&self, ok: bool) {
        if ok {
            self.active.store(true, Ordering::Release);
            crate::fps_governor::set_gpu_scene_active(true);
        } else {
            self.active.store(false, Ordering::Release);
            self.failed.store(true, Ordering::Release);
            crate::fps_governor::set_gpu_scene_active(false);
        }
    }
    /// The layer went away: later frames trace on the CPU again.
    pub fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
        crate::fps_governor::set_gpu_scene_active(false);
    }
    /// Producer, holding the snapshot lock: the frame that goes with the cells.
    pub fn publish(&self, frame: Option<HorizonGpuFrame>) {
        if let Ok(mut slot) = self.published.lock() {
            *slot = frame;
        }
    }
    /// Layer, holding the snapshot lock: the frame of the cells just taken.
    pub fn take_published(&self) -> Option<HorizonGpuFrame> {
        self.published.lock().ok().and_then(|slot| *slot)
    }
}

/// `TTFX_BG_HORIZON_CPU=1` or `TTFX_BG_SCENE_CPU=1` keeps the CPU ray trace everywhere.
pub fn cpu_forced() -> bool {
    static FORCED: OnceLock<bool> = OnceLock::new();
    *FORCED.get_or_init(|| {
        std::env::var("TTFX_BG_HORIZON_CPU").ok().as_deref() == Some("1")
            || std::env::var("TTFX_BG_SCENE_CPU").ok().as_deref() == Some("1")
    })
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<HorizonLink>>> = const { RefCell::new(None) };
    static STAGED: RefCell<Option<HorizonGpuFrame>> = const { RefCell::new(None) };
    #[cfg(test)]
    static TEST_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The link of the producer running on this thread, if a layer presents it.
#[allow(dead_code)]
pub fn set_current(link: Option<Arc<HorizonLink>>) {
    CURRENT.with(|c| *c.borrow_mut() = link);
    STAGED.with(|s| *s.borrow_mut() = None);
}

#[allow(dead_code)]
pub fn current() -> Option<Arc<HorizonLink>> {
    CURRENT.with(|c| c.borrow().clone())
}

/// Whether this thread's Event Horizon draw may leave the disk to the GPU.
/// Also tells the layer the shader is wanted, so it compiles it once.
pub fn gpu_active() -> bool {
    #[cfg(test)]
    if TEST_ACTIVE.with(|t| t.get()) {
        return true;
    }
    if cpu_forced() {
        return false;
    }
    let via_horizon = CURRENT.with(|c| match c.borrow().as_ref() {
        Some(link) => {
            if !link.wanted.load(Ordering::Relaxed) {
                link.wanted.store(true, Ordering::Release);
                crate::frame_wakeup::notify_current();
            }
            Some(link.active())
        }
        None => None,
    });
    match via_horizon {
        Some(active) => active,
        None => crate::gpu_scene::gpu_active(crate::gpu_scene::SceneKind::Horizon),
    }
}

/// Pretend, on this test thread, that a layer runs the shader.
#[cfg(test)]
pub fn set_test_active(on: bool) {
    TEST_ACTIVE.with(|t| t.set(on));
}

/// The draw left the disk to the GPU: this is what it would have traced.
pub fn stage(frame: HorizonGpuFrame) {
    STAGED.with(|s| *s.borrow_mut() = Some(frame));
}

/// The frame staged by the last draw on this thread, consumed.
pub fn take_staged() -> Option<HorizonGpuFrame> {
    STAGED.with(|s| s.borrow_mut().take())
}

// ----------------------------------------------------------------- shaders
/// Pass 1: one fragment per cell of the traced rectangle, drawn into a
/// `cols x rows` RGBA8 texture whose texel `(x, y)` is cell `(x, y)`.
/// Output: the disk, shadow or ring color, and in alpha what wins the cell:
/// 0 = the sparse cell underneath, 1..=10 = ramp glyph `kind - 1`, 11 = the
/// shadow (an empty black cell). The arithmetic is `Horizon::disk`, step by
/// step, including the byte truncations of its color ramp.
pub const DISK_FRAGMENT: &str = r#"
uniform sampler2D u_fg;
uniform sampler2D u_bg;
uniform int u_bg_used;
uniform vec3 u_cam_pos;
uniform vec3 u_cam_right;
uniform vec3 u_cam_up;
uniform vec3 u_cam_fwd;
uniform vec4 u_cam;      // f, cx, cy, aspect
uniform vec4 u_params;   // hd, time, glow, ring flicker boost
uniform int u_spot_count;
uniform vec4 u_spots[14];
out vec4 frag;

const float PI = 3.14159265358979;
const float TAU = 6.28318530717959;
const float GM = 9.0;
const float RS = 0.62;
const float B_CRIT = 1.612;
const float INNER = 1.9;
const float OUTER = 7.4;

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
// The remainder in [0, p): GLSL leaves % of negative ints undefined.
int rem_euclid(int a, int p) {
    int q = int(floor(float(a) / float(p)));
    int m = a - q * p;
    if (m < 0) m += p;
    if (m >= p) m -= p;
    return m;
}
float noise3(vec3 p) {
    vec3 i = floor(p);
    vec3 f = vec3(s3(p.x - i.x), s3(p.y - i.y), s3(p.z - i.z));
    int x = int(i.x); int y = int(i.y); int z = int(i.z);
    float a0 = mix(mix(hash3(x, y, z), hash3(x + 1, y, z), f.x), mix(hash3(x, y + 1, z), hash3(x + 1, y + 1, z), f.x), f.y);
    float a1 = mix(mix(hash3(x, y, z + 1), hash3(x + 1, y, z + 1), f.x), mix(hash3(x, y + 1, z + 1), hash3(x + 1, y + 1, z + 1), f.x), f.y);
    return a0 + (a1 - a0) * f.z;
}
float noise2p(float x, float z, int period) {
    float xi = floor(x);
    float zi = floor(z);
    float fx = s3(x - xi);
    float fz = s3(z - zi);
    int ix = int(xi);
    int z0 = rem_euclid(int(zi), period);
    int z1 = z0 + 1 == period ? 0 : z0 + 1;
    float h00 = hash3(ix, z0, 7); float h10 = hash3(ix + 1, z0, 7);
    float h01 = hash3(ix, z1, 7); float h11 = hash3(ix + 1, z1, 7);
    float a = h00 + (h10 - h00) * fx;
    float b = h01 + (h11 - h01) * fx;
    return a + (b - a) * fz;
}
float kepler(float r) { return sqrt(GM / (r * r * r)) * 0.55; }
// Rust's `(a + (b - a) * t) as i32 as u8` on byte channels.
vec3 mix_bytes(vec3 a, vec3 b, float t) {
    return floor(a + (b - a) * clamp(t, 0.0, 1.0));
}
vec3 disk_color(float t) {
    if (t <= 0.0) return vec3(90.0, 20.0, 30.0);
    if (t <= 0.25) return mix_bytes(vec3(90.0, 20.0, 30.0), vec3(200.0, 60.0, 30.0), t / 0.25);
    if (t <= 0.45) return mix_bytes(vec3(200.0, 60.0, 30.0), vec3(255.0, 140.0, 50.0), (t - 0.25) / 0.2);
    if (t <= 0.65) return mix_bytes(vec3(255.0, 140.0, 50.0), vec3(255.0, 210.0, 130.0), (t - 0.45) / 0.2);
    if (t <= 0.85) return mix_bytes(vec3(255.0, 210.0, 130.0), vec3(255.0, 245.0, 225.0), (t - 0.65) / 0.2);
    if (t <= 1.0) return mix_bytes(vec3(255.0, 245.0, 225.0), vec3(200.0, 225.0, 255.0), (t - 0.85) / 0.15);
    return vec3(200.0, 225.0, 255.0);
}
// Rust's `scale`: clamp then truncate each channel.
vec3 scale_bytes(vec3 c, float k) { return floor(clamp(c * k, 0.0, 255.0)); }
int ramp_kind(float l) { return int(clamp(l, 0.0, 0.999) * 10.0) + 1; }

void main() {
    ivec2 ic = ivec2(gl_FragCoord.xy);
    vec4 bg = u_bg_used != 0 ? texelFetch(u_bg, ic, 0) : vec4(0.0);
    int flags = int(bg.a * 255.0 + 0.5);
    // A cell with its own background (the FPS counter) always stays on top.
    if ((flags & 1) != 0) { frag = vec4(0.0); return; }
    int inv = int(bg.r * 255.0 + 0.5) * 256 + int(bg.g * 255.0 + 0.5);
    float cell_z = inv == 0 ? 3.0e38 : float(65535 - inv) / 1024.0;

    float f = u_cam.x; float cx = u_cam.y; float cy = u_cam.z; float aspect = u_cam.w;
    float hd = u_params.x; float time = u_params.y; float glow = u_params.z;
    vec3 c = u_cam_pos;
    float x = float(ic.x); float y = float(ic.y);
    vec3 across = u_cam_right * ((x + 0.5 - cx) / (f * aspect));
    vec3 down = u_cam_up * ((cy - (y + 0.5)) / f);
    vec3 d = normalize(u_cam_fwd + (across + down));
    float tca = -dot(c, d);
    bool hit = false;
    vec3 h = vec3(0.0); vec3 dir = d; float path = 0.0; float r = 0.0;
    if (abs(d.y) > 1e-5) {
        float t = -c.y / d.y;
        if (t > 0.0 && (tca <= 0.0 || t <= tca)) {
            vec3 hh = c + d * t;
            float rr = sqrt(hh.x * hh.x + hh.z * hh.z);
            if (rr >= INNER && rr < OUTER) { hit = true; h = hh; path = t; r = rr; }
        }
    }
    float ring = 0.0;
    if (!hit && tca > 0.0) {
        vec3 p = c + d * tca;
        float b = length(p);
        if (b < B_CRIT) {
            float z = tca * dot(d, u_cam_fwd);
            frag = z <= cell_z ? vec4(0.0, 0.0, 0.0, 11.0 / 255.0) : vec4(0.0);
            return;
        }
        float bend_tail = PI - 2.0 * RS / B_CRIT;
        float q = B_CRIT / b; float q2 = q * q; float q4 = q2 * q2; float q8 = q4 * q4;
        float alpha = 2.0 * RS / b + bend_tail * (q8 * q2);
        vec3 d2 = normalize(d * cos(alpha) + p * (-sin(alpha) / b));
        if (abs(d2.y) > 1e-5) {
            float s = -p.y / d2.y;
            if (s > 0.0) {
                vec3 hh = p + d2 * s;
                float rr = sqrt(hh.x * hh.x + hh.z * hh.z);
                if (rr >= INNER && rr < OUTER) { hit = true; h = hh; dir = d2; path = tca + s; r = rr; }
            }
        }
        ring = max(1.0 - (b - B_CRIT) / (B_CRIT * 0.09), 0.0);
    }
    if (hit) {
        float a = atan(h.z, h.x);
        if (a < 0.0) a += TAU;
        float temp = pow(INNER / r, 0.9);
        float approach = -(dir.z * (h.x / r) - dir.x * (h.z / r));
        float dop = 1.0 + 0.45 * approach * sqrt(temp);
        float doppler = dop * dop * dop;
        float u = (a - kepler(r) * time) / TAU * 18.0;
        float streak = noise2p(r * 2.4, u, 18);
        float fine = noise2p(r * 7.5, u * 3.0, 54);
        float tex = 0.35 + 0.8 * streak * streak + 0.35 * fine;
        float spot = 0.0;
        for (int i = 0; i < 14; i++) {
            if (i >= u_spot_count) break;
            vec4 sp = u_spots[i];
            float dr = r - sp.x;
            float radial = dr * dr / 0.2;
            if (radial > 12.0) continue;
            float da = mod(a - sp.y + PI, TAU) - PI;
            float dar = da * r;
            spot += sp.z * exp(-(radial + dar * dar / 0.6));
        }
        float edge = smoothstep(INNER, INNER + 0.2, r) * (1.0 - smoothstep(OUTER - 2.2, OUTER, r));
        float l = min((0.18 + temp * 0.95) * tex * doppler * glow * edge + spot, 1.8);
        if (l < 0.04) { frag = vec4(0.0); return; }
        float z = path * dot(d, u_cam_fwd);
        if (z > cell_z) { frag = vec4(0.0); return; }
        vec3 color = scale_bytes(disk_color(min(temp * 0.9 + spot * 0.3 + approach * 0.08, 1.0)), 0.3 + l * 0.75);
        frag = vec4(color / 255.0, float(ramp_kind(l * 0.72)) / 255.0);
    } else if (ring > 0.0) {
        if (hd > cell_z) { frag = vec4(0.0); return; }
        float flicker = 0.75 + 0.25 * noise3(vec3(x * 0.3, y * 0.3, time * 2.0)) + u_params.w;
        float l = ring * flicker;
        vec3 color = scale_bytes(vec3(255.0, 215.0, 170.0), 0.3 + l * 0.8);
        frag = vec4(color / 255.0, float(ramp_kind(l * 0.8)) / 255.0);
    } else {
        frag = vec4(0.0);
    }
}
"#;

/// Lines of the cell fragment shader after which pass 2 lets a resolved disk
/// cell replace the sparse one.
pub const COMPOSITE_MARK: &str = "    int slot = int(fg.a * 255.0 + 0.5) + (flags >> 1) * 256;\n";
#[allow(dead_code)]
pub const COMPOSITE_INSERT: &str = r#"    if (all(greaterThanEqual(ic, u_hbounds.xy)) && all(lessThanEqual(ic, u_hbounds.zw))) {
        vec4 dk = texelFetch(u_disk, ic, 0);
        int kind = int(dk.a * 255.0 + 0.5);
        if (kind > 0) {
            fg = vec4(dk.rgb, 1.0);
            slot = kind <= 10 ? u_ramp_slots[kind - 1] : 0;
            flags = 0;
        }
    }
"#;
#[allow(dead_code)]
pub const COMPOSITE_UNIFORMS: &str = "uniform sampler2D u_disk;\nuniform ivec4 u_hbounds;\nuniform int u_ramp_slots[10];\n";

/// The cell fragment shader with the disk composited over it.
#[allow(dead_code)]
pub fn composite_fragment(base: &str) -> Option<String> {
    base.contains(COMPOSITE_MARK).then(|| {
        format!("{COMPOSITE_UNIFORMS}{}", base.replacen(COMPOSITE_MARK, &format!("{COMPOSITE_MARK}{COMPOSITE_INSERT}"), 1))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_round_trips_within_a_thousandth_and_empty_cells_are_infinitely_far() {
        assert_eq!(depth_attrs(f32::INFINITY), 0);
        assert_eq!(depth_attrs(1e5), 0, "stars stay behind everything");
        assert_eq!(depth_attrs(f32::NAN), 0);
        assert_eq!(depth_attrs(-1.), 0);
        assert_eq!(decode_depth([0, 0]), f32::INFINITY);
        for z in [0., 0.1, 1.234, 6.5, 13.5, 21.9, 35., 63.9] {
            let attrs = depth_attrs(z) | 1;
            assert_eq!(attrs & 0xffff_ffff, 1, "style bits untouched");
            let back = decode_depth(depth_bytes(attrs).unwrap());
            assert!(back <= z && z - back < 1. / 1024. + 1e-6, "{z} -> {back}");
        }
        assert!(depth_bytes(1).is_none());
        // Nearer particles never decode as farther ones.
        let mut last = -1.;
        for i in 0..6000 {
            let z = i as f32 * 0.01;
            let back = decode_depth(depth_bytes(depth_attrs(z)).unwrap());
            assert!(back >= last);
            last = back;
        }
    }

    #[test]
    fn the_composite_shader_wraps_the_cell_shader_once() {
        let base = "uniform int a;\nvoid main() {\n    int flags = 0;\n    int slot = int(fg.a * 255.0 + 0.5) + (flags >> 1) * 256;\n    x;\n}\n";
        let out = composite_fragment(base).unwrap();
        assert!(out.starts_with(COMPOSITE_UNIFORMS));
        assert_eq!(out.matches("u_ramp_slots[kind - 1]").count(), 1);
        assert!(composite_fragment("void main() {}").is_none());
    }

    #[test]
    fn a_frame_print_follows_every_field() {
        let a = HorizonGpuFrame { cols: 10, rows: 5, time: 1., disk_bounds: [1, 1, 8, 4], ..Default::default() };
        let mut b = a;
        assert_eq!(a.print(), b.print());
        b.time = 1.0001;
        assert_ne!(a.print(), b.print());
        b = a;
        b.spots[13][2] = 0.5;
        assert_ne!(a.print(), b.print());
        assert!(a.has_disk());
        assert!(!HorizonGpuFrame { cols: 10, rows: 5, disk_bounds: [3, 1, 2, 4], ..a }.has_disk());
    }

    #[test]
    fn a_layer_activates_only_after_it_compiled_and_never_after_a_failure() {
        let link = HorizonLink::new();
        assert!(!link.wanted() && !link.active());
        set_current(Some(link.clone()));
        assert!(!gpu_active() || cpu_forced());
        assert!(link.wanted() || cpu_forced(), "the draw asked for the shader");
        link.set_compiled(true);
        assert_eq!(gpu_active(), !cpu_forced());
        link.deactivate();
        assert!(!gpu_active());
        link.set_compiled(false);
        assert!(link.failed() && !gpu_active());
        stage(HorizonGpuFrame::default());
        assert!(take_staged().is_some());
        assert!(take_staged().is_none());
        link.publish(Some(HorizonGpuFrame { cols: 3, ..Default::default() }));
        assert_eq!(link.take_published().unwrap().cols, 3);
        set_current(None);
        assert!(!gpu_active());
    }
}
