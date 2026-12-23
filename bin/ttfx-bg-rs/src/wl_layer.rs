//! Background layer drawn directly on Wayland, without GTK.
//!
//! GTK reports the whole window as damaged on every frame (both its Vulkan and
//! GL renderers on mbp-intel), so Hyprland recomposites the full screen 30
//! times a second even when less than 1% of the cells change. This layer owns
//! its wl_surface: it redraws the frame with the GPU pipeline and reports only
//! the changed rectangles through eglSwapBuffersWithDamage. The surface is also
//! marked opaque so the compositor can skip what lies beneath it.
//!
//! With the `omarchy-hyprland-ambient` plugin, the parts of the output opaque
//! windows hide are neither drawn nor reported: every clip and damage
//! rectangle is intersected with the opaque-visible region, a fully covered
//! output skips drawing and presenting altogether, and whenever that region
//! changes (a window moves away) the whole visible region is repainted on
//! every back buffer, so nothing stale or black is ever revealed.
use std::ffi::{c_char, c_void, CString};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_callback::{self, WlCallback},
    wl_compositor::WlCompositor,
    wl_output::{self, WlOutput},
    wl_region::WlRegion,
    wl_registry::WlRegistry,
    wl_surface::WlSurface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::asm_direct_bridge::DirectCell;
use crate::frame_handoff;
use crate::presentation_probe::Probe;
use serde_json::json;
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::{self, WpPresentationFeedback},
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use crate::frame_wakeup::FrameWakeup;
use crate::gpu_grid::{GpuGrid, GpuPipeline};

// --- Minimal EGL / wayland-egl bindings --------------------------------------

type EglDisplay = *mut c_void;
type EglConfig = *mut c_void;
type EglContext = *mut c_void;
type EglSurface = *mut c_void;

const EGL_PLATFORM_WAYLAND_KHR: u32 = 0x31D8;
const EGL_OPENGL_ES_API: u32 = 0x30A0;
const EGL_NONE: i32 = 0x3038;
const EGL_SURFACE_TYPE: i32 = 0x3033;
const EGL_WINDOW_BIT: i32 = 0x0004;
const EGL_RENDERABLE_TYPE: i32 = 0x3040;
const EGL_OPENGL_ES3_BIT: i32 = 0x0040;
const EGL_RED_SIZE: i32 = 0x3024;
const EGL_GREEN_SIZE: i32 = 0x3023;
const EGL_BLUE_SIZE: i32 = 0x3022;
const EGL_ALPHA_SIZE: i32 = 0x3021;
const EGL_CONTEXT_MAJOR_VERSION: i32 = 0x3098;
const EGL_BUFFER_AGE_EXT: i32 = 0x313D;

#[link(name = "EGL")]
extern "C" {
    fn eglGetPlatformDisplay(platform: u32, native: *mut c_void, attribs: *const isize) -> EglDisplay;
    fn eglInitialize(display: EglDisplay, major: *mut i32, minor: *mut i32) -> u32;
    fn eglBindAPI(api: u32) -> u32;
    fn eglChooseConfig(display: EglDisplay, attribs: *const i32, configs: *mut EglConfig, size: i32, count: *mut i32) -> u32;
    fn eglCreateContext(display: EglDisplay, config: EglConfig, share: EglContext, attribs: *const i32) -> EglContext;
    fn eglCreateWindowSurface(display: EglDisplay, config: EglConfig, window: *mut c_void, attribs: *const i32) -> EglSurface;
    fn eglMakeCurrent(display: EglDisplay, draw: EglSurface, read: EglSurface, context: EglContext) -> u32;
    fn eglSwapInterval(display: EglDisplay, interval: i32) -> u32;
    fn eglSwapBuffers(display: EglDisplay, surface: EglSurface) -> u32;
    fn eglDestroySurface(display: EglDisplay, surface: EglSurface) -> u32;
    fn eglDestroyContext(display: EglDisplay, context: EglContext) -> u32;
    fn eglGetError() -> i32;
    fn eglTerminate(display: EglDisplay) -> u32;
    fn eglReleaseThread() -> u32;
    fn eglQuerySurface(display: EglDisplay, surface: EglSurface, attribute: i32, value: *mut i32) -> u32;
    fn eglGetProcAddress(name: *const c_char) -> *const c_void;
}

#[link(name = "wayland-egl")]
extern "C" {
    fn wl_egl_window_create(surface: *mut c_void, width: i32, height: i32) -> *mut c_void;
    fn wl_egl_window_resize(window: *mut c_void, width: i32, height: i32, dx: i32, dy: i32);
    fn wl_egl_window_destroy(window: *mut c_void);
}

type SwapWithDamage = unsafe extern "C" fn(EglDisplay, EglSurface, *const i32, i32) -> u32;

struct Egl {
    display: EglDisplay,
    config: EglConfig,
    context: EglContext,
    surface: EglSurface,
    window: *mut c_void,
    swap_with_damage: Option<SwapWithDamage>,
}

impl Egl {
    unsafe fn new(conn: &Connection, opaque: bool) -> Result<Self> {
        let native = conn.backend().display_ptr() as *mut c_void;
        let display = eglGetPlatformDisplay(EGL_PLATFORM_WAYLAND_KHR, native, std::ptr::null());
        if display.is_null() || eglInitialize(display, std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
            bail!("EGL initialize failed: {:#x}", eglGetError());
        }
        match Self::with_display(display, opaque) {
            Ok(egl) => Ok(egl),
            Err(error) => {
                eglTerminate(display);
                Err(error)
            }
        }
    }

    unsafe fn with_display(display: EglDisplay, opaque: bool) -> Result<Self> {
        if eglBindAPI(EGL_OPENGL_ES_API) == 0 {
            bail!("EGL GLES API unavailable");
        }
        // No alpha channel when opaque: the compositor then knows every pixel
        // covers what is below.
        let attribs = [
            EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
            EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT,
            EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8,
            EGL_ALPHA_SIZE, if opaque { 0 } else { 8 },
            EGL_NONE,
        ];
        let mut config = std::ptr::null_mut();
        let mut count = 0;
        if eglChooseConfig(display, attribs.as_ptr(), &mut config, 1, &mut count) == 0 || count < 1 {
            bail!("no EGL config: {:#x}", eglGetError());
        }
        let context_attribs = [EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE];
        let context = eglCreateContext(display, config, std::ptr::null_mut(), context_attribs.as_ptr());
        if context.is_null() {
            bail!("EGL context failed: {:#x}", eglGetError());
        }
        let swap_with_damage = ["eglSwapBuffersWithDamageKHR", "eglSwapBuffersWithDamageEXT"]
            .iter()
            .find_map(|name| {
                let name = CString::new(*name).unwrap();
                let f = eglGetProcAddress(name.as_ptr());
                (!f.is_null()).then(|| std::mem::transmute::<*const c_void, SwapWithDamage>(f))
            });
        Ok(Self {
            display,
            config,
            context,
            surface: std::ptr::null_mut(),
            window: std::ptr::null_mut(),
            swap_with_damage,
        })
    }

    /// Frames since this back buffer was last shown; `Some(0)` means a freshly
    /// allocated back buffer with uninitialized contents, `None` means
    /// `EGL_EXT_buffer_age` is unsupported by this driver.
    unsafe fn buffer_age(&self) -> Option<usize> {
        let mut age = 0;
        if eglQuerySurface(self.display, self.surface, EGL_BUFFER_AGE_EXT, &mut age) == 0 {
            eglGetError();
            return None;
        }
        Some(age.max(0) as usize)
    }

    unsafe fn ensure_surface(&mut self, wl_surface: &WlSurface, width: i32, height: i32) -> Result<()> {
        if !self.window.is_null() {
            wl_egl_window_resize(self.window, width, height, 0, 0);
            return Ok(());
        }
        self.window = wl_egl_window_create(wl_surface.id().as_ptr() as *mut c_void, width, height);
        if self.window.is_null() {
            bail!("wl_egl_window_create failed");
        }
        self.surface = eglCreateWindowSurface(self.display, self.config, self.window, [EGL_NONE].as_ptr());
        if self.surface.is_null() {
            bail!("EGL window surface failed: {:#x}", eglGetError());
        }
        if eglMakeCurrent(self.display, self.surface, self.surface, self.context) == 0 {
            bail!("eglMakeCurrent failed: {:#x}", eglGetError());
        }
        // Pacing comes from our own frame callbacks, never from EGL blocking.
        eglSwapInterval(self.display, 0);
        Ok(())
    }

    /// `rects` are top-left based buffer pixels; `None` damages everything.
    unsafe fn swap(&self, rects: Option<&[[i32; 4]]>, height: i32, flat: &mut Vec<i32>) -> bool {
        match (rects, self.swap_with_damage) {
            (Some(rects), Some(swap)) if !rects.is_empty() => {
                // EGL damage rectangles have a bottom-left origin.
                flat.clear();
                flat.reserve(rects.len() * 4);
                for r in rects {
                    flat.extend_from_slice(&[r[0], height - r[1] - r[3], r[2], r[3]]);
                }
                swap(self.display, self.surface, flat.as_ptr(), rects.len() as i32) != 0
            }
            _ => eglSwapBuffers(self.display, self.surface) != 0,
        }
    }
}

impl Drop for Egl {
    fn drop(&mut self) {
        unsafe {
            eglMakeCurrent(self.display, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
            if !self.surface.is_null() {
                eglDestroySurface(self.display, self.surface);
            }
            if !self.window.is_null() {
                wl_egl_window_destroy(self.window);
            }
            eglDestroyContext(self.display, self.context);
            // Mesa keys EGL displays by the wl_display address. Each layer has
            // its own connection, so a display left initialized would leak its
            // shader threads and could be handed back, stale, to a later
            // connection that reuses the address.
            eglTerminate(self.display);
            eglReleaseThread();
        }
    }
}

// --- Wayland state ------------------------------------------------------------

#[derive(Default)]
struct OutputInfo {
    name: Option<String>,
    scale: i32,
}

#[derive(Default)]
struct State {
    outputs: Vec<(WlOutput, OutputInfo)>,
    size: Option<(u32, u32)>,
    configured: bool,
    closed: bool,
    frame_pending: bool,
    probe: Option<Probe>,
    /// The compositor's `wp_fractional_scale_v1.preferred_scale`, in 120ths.
    preferred_scale_120: Option<u32>,
    /// `preferred_scale_120` changed since the frame loop last sized the buffer.
    scale_changed: bool,
}

// El timestamp viene del compositor; no se confunde con callback ni swap.
impl Dispatch<WpPresentation, ()> for State {
    fn event(state: &mut Self, _: &WpPresentation, event: wp_presentation::Event,
             _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            if let Some(p) = state.probe.as_mut() { p.record(json!({"event":"clock", "clock_id":clk_id})); }
        }
    }
}
impl Dispatch<WpPresentationFeedback, u64> for State {
    fn event(state: &mut Self, _: &WpPresentationFeedback, event: wp_presentation_feedback::Event,
             id: &u64, _: &Connection, _: &QueueHandle<Self>) {
        let Some(p) = state.probe.as_mut() else { return };
        match event {
            wp_presentation_feedback::Event::Presented { tv_sec_hi, tv_sec_lo, tv_nsec, refresh,
                                                       seq_hi, seq_lo, flags } => {
                p.pending = p.pending.saturating_sub(1);
                let timestamp = (((tv_sec_hi as u64) << 32) | tv_sec_lo as u64) as u128 * 1_000_000_000 + tv_nsec as u128;
                p.record(json!({"event":"presented", "id":id, "timestamp_ns":timestamp as u64,
                    "refresh_ns":refresh, "sequence":((seq_hi as u64)<<32)|seq_lo as u64,
                    "flags":format!("{flags:?}")}));
            }
            wp_presentation_feedback::Event::Discarded => {
                p.pending = p.pending.saturating_sub(1);
                p.record(json!({"event":"discarded", "id":id}));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: wayland_client::protocol::wl_registry::Event,
             _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlOutput, usize> for State {
    fn event(state: &mut Self, _: &WlOutput, event: wl_output::Event, index: &usize,
             _: &Connection, _: &QueueHandle<Self>) {
        let Some((_, info)) = state.outputs.get_mut(*index) else { return };
        match event {
            wl_output::Event::Name { name } => info.name = Some(name),
            wl_output::Event::Scale { factor } => info.scale = factor,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(state: &mut Self, surface: &ZwlrLayerSurfaceV1, event: zwlr_layer_surface_v1::Event,
             _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                surface.ack_configure(serial);
                state.size = Some((width, height));
                state.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(state: &mut Self, _: &WlCallback, event: wl_callback::Event, _: &(),
             _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_pending = false;
            if let Some(p) = state.probe.as_mut() { p.record(json!({"event":"callback"})); }
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for State {
    fn event(state: &mut Self, _: &WpFractionalScaleV1, event: wp_fractional_scale_v1::Event,
             _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if scale > 0 && state.preferred_scale_120 != Some(scale) {
                state.preferred_scale_120 = Some(scale);
                state.scale_changed = true;
            }
        }
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore WpViewport);
delegate_noop!(State: ignore WpFractionalScaleManagerV1);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore ZwlrLayerShellV1);

/// Whether this session can run the GPU layer (EGL with GLES 3 on Wayland).
/// Probed once per process; callers fall back to the direct renderer.
pub fn available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| match Connection::connect_to_env() {
        Ok(conn) => match unsafe { Egl::new(&conn, true) } {
            Ok(_) => true,
            Err(error) => {
                eprintln!("gpu layer unavailable: {error:#}");
                false
            }
        },
        Err(error) => {
            eprintln!("gpu layer unavailable: {error}");
            false
        }
    })
}

pub struct LayerSpec {
    pub output: Option<String>,
    pub namespace: String,
    /// Overlay (screensaver) instead of bottom (background).
    pub overlay: bool,
    /// Take the keyboard so keys never reach the window underneath.
    pub keyboard_exclusive: bool,
    pub cols: usize,
    pub rows: usize,
    pub cell_px: f64,
    pub opaque: bool,
    pub show_fps: bool,
    /// Draw the cells' colors as the Omarchy theme's, following it live.
    pub theme_colors: bool,
    /// The producer's GPU Pass-1 scene link (`event-horizon`, `load-canyon`, `neon-avenue`).
    pub gpu_scene: Option<Arc<crate::gpu_scene::SceneLink>>,
    /// Optional non-zero 64-bit frame fingerprint written by the producer under
    /// the snapshot lock for O(1) handoff equality.
    pub fingerprint: Option<Arc<AtomicU64>>,
    /// Optional dense `CellPlane` handoff channel (O(1) swap into `GpuGrid::fg`
    /// for dense scenes, falling back automatically to `DirectCell` for sparse).
    pub plane_channel: Option<Arc<frame_handoff::CellPlaneChannel>>,
}

/// Below this height in logical pixels a cell cannot carry a legible character.
const COUNTER_MIN_CELL: f64 = 10.0;
/// Side of one dot of the drawn counter in logical pixels, whatever the grid.
const COUNTER_DOT: f64 = 3.0;
const COUNTER_GLYPH_ROWS: usize = 5;

/// Five rows of three dots each.
fn counter_glyph(ch: char) -> [u8; COUNTER_GLYPH_ROWS] {
    match ch {
        '0' => [7, 5, 5, 5, 7],
        '1' => [2, 6, 2, 2, 7],
        '2' => [7, 1, 7, 4, 7],
        '3' => [7, 1, 3, 1, 7],
        '4' => [5, 5, 7, 1, 1],
        '5' => [7, 4, 7, 1, 7],
        '6' => [7, 4, 7, 5, 7],
        '7' => [7, 1, 1, 2, 2],
        '8' => [7, 5, 7, 5, 7],
        '9' => [7, 5, 7, 1, 7],
        'F' => [7, 4, 6, 4, 4],
        'P' => [7, 5, 7, 4, 4],
        'S' => [7, 4, 7, 1, 7],
        '-' => [0, 0, 7, 0, 0],
        _ => [0; COUNTER_GLYPH_ROWS],
    }
}

/// Cells per dot of the counter, or None where plain characters read fine.
fn counter_dot_cells(buffer: (i32, i32), cols: usize, rows: usize, scale: f64) -> Option<(usize, usize)> {
    let cell = (buffer.0 as f64 / cols.max(1) as f64, buffer.1 as f64 / rows.max(1) as f64);
    (cell.1 / scale < COUNTER_MIN_CELL).then(|| {
        let dot = COUNTER_DOT * scale;
        (((dot / cell.0).round() as usize).max(1), ((dot / cell.1).round() as usize).max(1))
    })
}

/// "FPS nn" in the bottom-left corner, sized for the screen rather than the
/// grid. Returns the cells and the columns and rows they cover.
fn counter_cells(text: &str, rows: usize, dot: Option<(usize, usize)>) -> (Vec<DirectCell>, usize, usize) {
    let cell = |x, y, lit: Option<char>| {
        DirectCell::new(x, y, lit.unwrap_or(' '), (0xee, 0xee, 0xee), Some((0, 0, 0)), 0)
    };
    let bottom = rows.saturating_sub(1);
    let Some((dot_cols, dot_rows)) = dot else {
        let cells = text.chars().enumerate().map(|(x, ch)| cell(x, bottom, Some(ch))).collect();
        return (cells, text.chars().count(), 1);
    };
    let glyphs: Vec<_> = text.chars().map(counter_glyph).collect();
    let width = (glyphs.len() * 4 + 1) * dot_cols;
    let height = (COUNTER_GLYPH_ROWS + 2) * dot_rows;
    let top = rows.saturating_sub(height);
    let mut cells = Vec::with_capacity(width * height);
    for y in 0..height.min(rows) {
        for x in 0..width {
            let (dot_x, dot_y) = (x / dot_cols, y / dot_rows);
            let lit = dot_x >= 1 && (dot_x - 1) % 4 < 3 && (1..=COUNTER_GLYPH_ROWS).contains(&dot_y)
                && glyphs.get((dot_x - 1) / 4).is_some_and(|g| g[dot_y - 1] >> (2 - (dot_x - 1) % 4) & 1 == 1);
            cells.push(cell(x, top + y, lit.then_some('█')));
        }
    }
    (cells, width, height.min(rows))
}

/// How the surface maps logical (surface-local) pixels to buffer pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurfaceScale {
    /// `wl_surface.set_buffer_scale(n)`: the buffer is `n` times the surface.
    Integer(i32),
    /// `wp_fractional_scale_v1` + `wp_viewport`: buffer scale stays 1, the
    /// viewport maps the buffer onto the logical size, and the buffer is the
    /// logical size times `scale_120 / 120`, rounded half away from zero as the
    /// protocol asks. At 1.25 this draws 1.5625x the logical pixels instead of
    /// the 4x of the integer scale 2 a compositor rounds 1.25 up to.
    Fractional(u32),
}

impl SurfaceScale {
    /// The scale in effect: the integer output scale until the compositor
    /// sends a preferred fractional scale, which then wins.
    fn current(fractional: bool, output_scale: i32, preferred_scale_120: Option<u32>) -> Self {
        let output_scale = output_scale.max(1);
        if fractional {
            Self::Fractional(preferred_scale_120.filter(|&s| s > 0).unwrap_or(output_scale as u32 * 120))
        } else {
            Self::Integer(output_scale)
        }
    }

    /// Buffer pixels of a surface `logical` pixels in size.
    fn buffer_size(self, logical: (u32, u32)) -> (i32, i32) {
        let (w, h) = (logical.0.max(1), logical.1.max(1));
        match self {
            Self::Integer(scale) => {
                let scale = scale.max(1) as i64;
                ((w as i64 * scale).min(i32::MAX as i64) as i32, (h as i64 * scale).min(i32::MAX as i64) as i32)
            }
            Self::Fractional(scale_120) => (fractional_px(w, scale_120), fractional_px(h, scale_120)),
        }
    }

    /// Device pixels per logical pixel, for cell and glyph sizing.
    fn factor(self) -> f64 {
        match self {
            Self::Integer(scale) => scale.max(1) as f64,
            Self::Fractional(scale_120) => scale_120.max(1) as f64 / 120.0,
        }
    }
}

/// `logical * scale_120 / 120`, rounded half away from zero, at least 1.
fn fractional_px(logical: u32, scale_120: u32) -> i32 {
    let px = (logical as u64 * scale_120.max(1) as u64 + 60) / 120;
    px.clamp(1, i32::MAX as u64) as i32
}

/// Whether the DRM connector behind an output reports DPMS off. While a
/// screen is off nothing consumes its buffers, and Mesa's swap blocks in poll
/// until it returns, stalling this whole loop; the frame is skipped instead.
///
/// The `dpms` attribute is read on every check, never cached. Only the list of
/// matching connector directories is kept, and rescanned when a read fails or
/// every few seconds otherwise (a monitor can be plugged into another port of
/// the same name on another GPU). Anything uncertain counts as on: a missing or
/// unreadable file, an unknown value, or no connector of that name.
struct DpmsGuard {
    root: std::path::PathBuf,
    name: Option<String>,
    /// `<root>/card<N>-<name>` directories whose `status` read `connected`.
    connectors: Vec<std::path::PathBuf>,
    scanned: Option<std::time::Instant>,
}

/// How long a connector scan stays valid.
const DPMS_RESCAN: std::time::Duration = std::time::Duration::from_secs(5);

impl DpmsGuard {
    fn new(root: impl Into<std::path::PathBuf>, name: Option<String>) -> Self {
        Self { root: root.into(), name: name.filter(|n| !n.is_empty() && !n.contains('/')), connectors: Vec::new(), scanned: None }
    }

    /// True only when every connected connector of this name reads exactly `Off`.
    fn output_off(&mut self) -> bool {
        if self.name.is_none() {
            return false;
        }
        if self.scanned.is_none_or(|t| t.elapsed() >= DPMS_RESCAN) {
            self.rescan();
        }
        match self.read_off() {
            Some(off) => off,
            None => {
                // A connector went away or changed: look again, once.
                self.rescan();
                self.read_off().unwrap_or(false)
            }
        }
    }

    /// `Some(off)` from the current connectors, `None` when one cannot be read.
    fn read_off(&self) -> Option<bool> {
        if self.connectors.is_empty() {
            return Some(false);
        }
        let mut off = true;
        for dir in &self.connectors {
            let dpms = std::fs::read_to_string(dir.join("dpms")).ok()?;
            off &= dpms_reads_off(&dpms);
        }
        Some(off)
    }

    fn rescan(&mut self) {
        self.scanned = Some(std::time::Instant::now());
        self.connectors.clear();
        let Some(name) = self.name.as_deref() else { return };
        let Ok(entries) = std::fs::read_dir(&self.root) else { return };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else { continue };
            if !connector_matches(file_name, name) {
                continue;
            }
            let dir = entry.path();
            let connected = std::fs::read_to_string(dir.join("status")).is_ok_and(|s| s.trim() == "connected");
            if connected {
                self.connectors.push(dir);
            }
        }
    }
}

/// `card<digits>-<name>`, as `/sys/class/drm` names a connector.
fn connector_matches(entry: &str, name: &str) -> bool {
    entry
        .strip_prefix("card")
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(card, connector)| !card.is_empty() && card.bytes().all(|b| b.is_ascii_digit()) && connector == name)
}

/// Explicit blank states (`Off`, `Standby`, `Suspend`) block swaps so atomic
/// KMS drivers do not stall inside Mesa while the monitor is asleep.
fn dpms_reads_off(value: &str) -> bool {
    matches!(value.trim(), "Off" | "Standby" | "Suspend")
}

/// Runs until `stop` is set or the compositor closes the layer.
pub fn run(
    spec: LayerSpec,
    snapshot: Arc<Mutex<Vec<DirectCell>>>,
    generation: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    wakeup: Arc<FrameWakeup>,
) -> Result<()> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let mut state = State { probe: Probe::open()?, ..State::default() };
    let presentation: Option<WpPresentation> = if state.probe.is_some() {
        let manager = globals.bind(&qh, 1..=1, ()).ok();
        if let Some(p) = state.probe.as_mut() { p.record(json!({"event":"capability", "presentation":manager.is_some()})); }
        manager
    } else { None };
    let compositor: WlCompositor = globals.bind(&qh, 4..=6, ())?;
    let layer_shell: ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ())?;
    // Fractional scaling needs both globals: the preferred scale says what to
    // render at, the viewport maps that buffer back onto the logical size.
    let offers = |interface: &str| globals.contents().with_list(|list| list.iter().any(|g| g.interface == interface));
    let fractional_globals: Option<(WpFractionalScaleManagerV1, WpViewporter)> =
        if offers(WpFractionalScaleManagerV1::interface().name) && offers(WpViewporter::interface().name) {
            match (globals.bind(&qh, 1..=1, ()), globals.bind(&qh, 1..=1, ())) {
                (Ok(manager), Ok(viewporter)) => Some((manager, viewporter)),
                (manager, viewporter) => {
                    if let Ok(manager) = manager { WpFractionalScaleManagerV1::destroy(&manager); }
                    if let Ok(viewporter) = viewporter { WpViewporter::destroy(&viewporter); }
                    None
                }
            }
        } else {
            None
        };
    let registry = globals.registry();
    globals.contents().with_list(|list| {
        for global in list.iter().filter(|g| g.interface == "wl_output") {
            let index = state.outputs.len();
            let output: WlOutput = registry.bind(global.name, global.version.min(4), &qh, index);
            state.outputs.push((output, OutputInfo { name: None, scale: 1 }));
        }
    });
    queue.roundtrip(&mut state)?;

    let output_index = state.outputs.iter().position(|(_, info)| info.name == spec.output);
    let scale = output_index.map(|i| state.outputs[i].1.scale.max(1)).unwrap_or(1);
    let output = output_index.map(|i| state.outputs[i].0.clone());
    if spec.output.is_some() && output.is_none() {
        bail!("output {:?} not found", spec.output);
    }

    // Which output's opaque-visible region culls this layer: the one asked
    // for, or the only one there is. Overlay layers (screensavers) sit above
    // every window, so windows never occlude them.
    let connector = (!spec.overlay).then(|| {
        spec.output.clone().or_else(|| match state.outputs.as_slice() {
            [(_, info)] => info.name.clone(),
            _ => None,
        })
    }).flatten();
    if connector.is_some() {
        crate::occlusion::start();
    }
    let _occlusion_wakeup = connector.as_ref().map(|_| {
        let w = wakeup.clone();
        crate::occlusion::register_wakeup(Arc::new(move || {
            let _ = w.notify();
        }))
    });
    let mut cull = Cull::default();
    let mut cached_view_gen: Option<u64> = None;
    let mut cached_view: Option<crate::occlusion::MonitorView> = None;
    let mut cached_shown_key: Option<(Option<u64>, (i32, i32))> = None;
    let mut cached_has_shown = false;

    let surface = compositor.create_surface(&qh, ());
    let fractional_surface: Option<(WpFractionalScaleV1, WpViewport)> = fractional_globals
        .as_ref()
        .map(|(manager, viewporter)| (manager.get_fractional_scale(&surface, &qh, ()), viewporter.get_viewport(&surface, &qh, ())));
    let fractional = fractional_surface.is_some();
    let dpms_name = spec.output.clone().or_else(|| match state.outputs.as_slice() {
        [(_, info)] => info.name.clone(),
        _ => None,
    });
    let mut dpms = DpmsGuard::new("/sys/class/drm", dpms_name);
    let layer = layer_shell.get_layer_surface(
        &surface,
        output.as_ref(),
        if spec.overlay { zwlr_layer_shell_v1::Layer::Overlay } else { zwlr_layer_shell_v1::Layer::Bottom },
        spec.namespace.clone(),
        &qh,
        (),
    );
    layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(if spec.keyboard_exclusive {
        KeyboardInteractivity::Exclusive
    } else {
        KeyboardInteractivity::None
    });
    // A background takes no pointer input.
    let empty = compositor.create_region(&qh, ());
    surface.set_input_region(Some(&empty));
    empty.destroy();
    // With a viewport the buffer scale stays 1: the viewport destination maps
    // the (fractionally sized) buffer onto the logical surface.
    surface.set_buffer_scale(if fractional { 1 } else { scale });
    surface.commit();

    while !state.configured && !state.closed && !stop.load(Ordering::Relaxed) {
        queue.blocking_dispatch(&mut state)?;
    }

    let mut egl = unsafe { Egl::new(&conn, spec.opaque)? };
    let profile = crate::render_profile::RenderProfile::from_env();
    let mut grid = GpuGrid::with_profile(spec.cols, spec.rows, spec.cell_px, profile);
    let mut pipeline: Option<GpuPipeline> = None;
    let mut visible = Vec::<DirectCell>::new();
    let mut visible_plane = frame_handoff::CellPlane::default();
    let mut consumer_epoch = 0u64;
    let mut consumer_glyphs: Vec<(char, u64)> = Vec::new();
    let mut plane_active = false;
    let mut plane_loaded = false;
    let mut overlay_changed = false;
    let mut visible_fp = 0u64;
    let consumed = std::cell::Cell::new(0u64);
    let mut dirty = true;
    let mut warmup_draws = 0u8;
    // `gpu_grid::shader_compiles()` when the compiler was last released.
    let mut released_compiles = 0u64;
    let mut buffer = (0, 0);
    let mut logical: Option<(u32, u32)> = None;
    let mut surface_scale = SurfaceScale::current(fractional, scale, state.preferred_scale_120);
    let mut full_init_frames: u8 = 4;
    let mut fps_text = String::from("FPS --");
    let mut fps_meter = (std::time::Instant::now(), 0u32);
    let counter_flag = crate::fps_governor::counter_flag();
    let mut show_fps = spec.show_fps;
    let mut counter_checked = std::time::Instant::now();
    let mut theme_grade = spec.theme_colors.then(crate::theme_grade::ThemeGrade::new);
    let mut counter_buf: Vec<DirectCell> = Vec::new();
    let mut counter_key: Option<(String, (i32, i32), SurfaceScale)> = None;
    // The Pass-1 GPU scene of the frame consumed, and of the frame drawn.
    let mut gpu_scene: Option<Arc<crate::gpu_scene::GpuSceneFrame>> = None;
    let mut gpu_scene_drawn: Option<Arc<crate::gpu_scene::GpuSceneFrame>> = None;
    // Damage of recent frames, newest first; None = the whole surface.
    // Popped Vec<bool> buffers are recycled through `tile_pool` to avoid
    // per-frame heap allocations.
    const AGE_HISTORY: usize = 4;
    let mut history: std::collections::VecDeque<Option<Vec<bool>>> = std::collections::VecDeque::with_capacity(AGE_HISTORY + 1);
    let mut tile_pool: Vec<Vec<bool>> = Vec::with_capacity(AGE_HISTORY + 1);
    let mut tiles_buf: Vec<bool> = Vec::new();
    let mut union_buf: Vec<bool> = Vec::new();
    let mut shown_buf: Vec<[i32; 4]> = Vec::new();
    let mut damage_buf: Vec<[i32; 4]> = Vec::new();
    let mut report_buf: Vec<[i32; 4]> = Vec::new();
    let mut clip_buf: Vec<[i32; 4]> = Vec::new();
    let mut tmp_rects: Vec<[i32; 4]> = Vec::new();
    let mut flat_buf: Vec<i32> = Vec::with_capacity(32);
    let policy = damage_policy();
    // TTFX_BG_WL_STATS=1 logs per-stage frame timings every 5 seconds.
    let mut stats = (std::env::var("TTFX_BG_WL_STATS").ok().as_deref() == Some("1")).then(Stats::default);
    // All profiles keep the original draw, clip and handoff semantics.
    // Historical WL_DRAW/WL_CLIP/DEFER_CONSUME trials are ignored.
    let bench_draw = true; // Historical rendering trials cannot override a product profile.
    let bench_full_clip = false;
    let defer_consume = false;
    if let Some(p) = state.probe.as_mut() { p.record(json!({"event":"candidate", "defer_consume":defer_consume, "render_profile_requested":profile.name()})); }
    let wl_fd = conn.backend().poll_fd().as_raw_fd();

    let result = {
        let mut frame_loop = || -> Result<()> {
            while !stop.load(Ordering::Relaxed) && !state.closed {
                if let Some(s) = stats.as_mut() {
                    s.iterations += 1;
                }
                queue.dispatch_pending(&mut state)?;
                let configured_size = state.size.take();
                let rescaled = std::mem::take(&mut state.scale_changed);
                if let Some((w, h)) = configured_size {
                    logical = Some((w.max(1), h.max(1)));
                }
                if let Some((w, h)) = logical.filter(|_| configured_size.is_some() || rescaled) {
                    surface_scale = SurfaceScale::current(fractional, scale, state.preferred_scale_120);
                    let size = surface_scale.buffer_size((w, h));
                    if let Some((_, viewport)) = fractional_surface.as_ref() {
                        // Applied by the commit of the next swap, together with
                        // the buffer of the new size.
                        viewport.set_destination(w.min(i32::MAX as u32) as i32, h.min(i32::MAX as u32) as i32);
                    }
                    if let Some(p) = state.probe.as_mut() {
                        p.record(json!({"event":"scale", "fractional":fractional, "scale":surface_scale.factor(),
                            "logical":[w, h], "buffer":[size.0, size.1]}));
                    }
                    if size != buffer {
                        buffer = size;
                        full_init_frames = 4;
                        unsafe { egl.ensure_surface(&surface, size.0, size.1)? };
                        if pipeline.is_none() {
                            crate::gpu_grid::load_gl();
                            crate::mem_report::log("egl-surface");
                            pipeline = Some(unsafe { GpuPipeline::with_profile(true, profile)? });
                            crate::mem_report::log("pipeline-compiled");
                            if state.probe.is_some() && std::env::var("TTFX_BG_GPU_TIMING").as_deref()==Ok("1"){unsafe{pipeline.as_mut().unwrap().enable_timing();}}
                        }
                        if spec.opaque {
                            let region = compositor.create_region(&qh, ());
                            region.add(0, 0, w as i32, h as i32);
                            surface.set_opaque_region(Some(&region));
                            region.destroy();
                        }
                        dirty = true;
                    }
                }

                if (!defer_consume || !state.frame_pending) && generation.load(Ordering::Acquire) != consumed.get() {
                    let tc = std::time::Instant::now();
                    let mut incoming = None;
                    let update = match frame_handoff::consume_latest_plane_or_cells(
                        &snapshot,
                        &generation,
                        &consumed,
                        &mut visible,
                        spec.plane_channel.as_deref(),
                        &mut visible_plane,
                        &mut consumer_epoch,
                        &mut consumer_glyphs,
                        false,
                        spec.fingerprint.as_deref(),
                        &mut visible_fp,
                        || {
                            incoming = spec.gpu_scene.as_ref().and_then(|link| link.take_published());
                        },
                    ) {
                        frame_handoff::ConsumedFrame::Unchanged { redraw } => {
                            frame_handoff::FrameUpdate { new_frame: false, redraw }
                        }
                        frame_handoff::ConsumedFrame::Plane(u) => {
                            plane_active = true;
                            if u.redraw {
                                plane_loaded = false;
                            }
                            u
                        }
                        frame_handoff::ConsumedFrame::Cells(u) => {
                            plane_active = false;
                            plane_loaded = false;
                            u
                        }
                    };
                    let scene_changed = match (&incoming, &gpu_scene) {
                        (None, None) => false,
                        (Some(a), Some(b)) => !Arc::ptr_eq(a, b) && a.print() != b.print(),
                        _ => true,
                    };
                    if update.new_frame && scene_changed {
                        // The Pass-1 scene moved even if no sparse cell did.
                        gpu_scene = incoming;
                        dirty = true;
                    }
                    // Demand for the fps governor's presentation check: only
                    // frames that change what shows. A settled scene (a sand
                    // clock at rest) publishes unchanged frames that are never
                    // swapped, and must not read as a saturated GPU.
                    if update.redraw || (update.new_frame && scene_changed) {
                        crate::fps_governor::note_content_change();
                    }
                    if let Some(s) = stats.as_mut() {
                        s.consume_us += tc.elapsed().as_micros();
                    }
                    if let Some(p) = state.probe.as_mut() {
                        p.record(json!({"event":"consume", "generation":consumed.get(), "redraw":update.redraw,
                            "duration_us":tc.elapsed().as_micros() as u64}));
                    }
                    dirty |= update.redraw;
                    if counter_checked.elapsed() >= std::time::Duration::from_millis(500) {
                        counter_checked = std::time::Instant::now();
                        let wanted = spec.show_fps || counter_flag.as_deref().is_some_and(|flag| flag.exists());
                        dirty |= wanted != show_fps;
                        show_fps = wanted;
                    }
                    if show_fps && update.new_frame {
                        fps_meter.1 += 1;
                        let elapsed = fps_meter.0.elapsed();
                        if elapsed >= std::time::Duration::from_millis(900) {
                            fps_text = format!("FPS {:.0}", fps_meter.1 as f64 / elapsed.as_secs_f64());
                            fps_meter = (std::time::Instant::now(), 0);
                            dirty = true;
                        }
                    }
                }

                // Compile any newly requested Pass-1 GPU scene shader once, and
                // let the producer switch to the GPU route only if that worked.
                if let (Some(link), Some(pipeline)) = (spec.gpu_scene.as_ref(), pipeline.as_mut()) {
                    let pending = link.pending_compile_mask();
                    if pending != 0 {
                        let mut compiled_any = false;
                        for kind in crate::gpu_scene::SceneKind::ALL {
                            if pending & kind.bit() != 0 && !crate::gpu_scene::cpu_forced(kind) {
                                let ok = unsafe { pipeline.ensure_scene(kind) };
                                link.set_compiled(kind, ok);
                                compiled_any = true;
                            }
                        }
                        if compiled_any {
                            released_compiles = release_compiler_and_trim();
                        }
                    }
                }

                // A new theme recolors every cell, drawn again or not.
                if let (Some(grade), Some(pipeline)) = (theme_grade.as_mut(), pipeline.as_mut()) {
                    if !state.frame_pending {
                        if let Some(table) = grade.update(std::time::Instant::now()) {
                            unsafe { pipeline.set_grade(table) };
                            cull.reveal = true;
                            for old in history.drain(..).flatten() {
                                tile_pool.push(old);
                            }
                            dirty = true;
                        }
                    }
                }

                // What opaque windows leave on show; a new region repaints all of it.
                // Check the lock-free `view_generation()` first so idle/pending
                // iterations never take the occlusion mutex or clone `MonitorView`.
                if let Some(conn_name) = connector.as_deref() {
                    let vg = crate::occlusion::view_generation();
                    if cached_view_gen != Some(vg) {
                        cached_view_gen = Some(vg);
                        cached_view = crate::occlusion::view_of(conn_name);
                        cached_shown_key = None;
                        if cull.observe(cached_view.as_ref().map(|v| v.rects_gen)) {
                            for old in history.drain(..).flatten() {
                                tile_pool.push(old);
                            }
                            dirty = true;
                        }
                    }
                }
                if dirty && !state.frame_pending {
                    let shown_key = (cached_view_gen, buffer);
                    if cached_shown_key != Some(shown_key) {
                        cached_shown_key = Some(shown_key);
                        cached_has_shown = if let Some(rects) = cached_view.as_ref().and_then(|v| v.opaque_visible_rects.as_ref()) {
                            // The producers' margin, in this buffer's pixels.
                            let cells = crate::occlusion::MASK_MARGIN as i32;
                            let pad = (
                                cells * (buffer.0 + spec.cols as i32 - 1) / spec.cols.max(1) as i32,
                                cells * (buffer.1 + spec.rows as i32 - 1) / spec.rows.max(1) as i32,
                            );
                            visible_px_into(rects, buffer, pad, &mut shown_buf);
                            true
                        } else {
                            false
                        };
                    }
                    let shown: Option<&[[i32; 4]]> = cached_has_shown.then_some(shown_buf.as_slice());
                    if shown.is_some_and(<[[i32; 4]]>::is_empty) {
                        // Opaque windows cover the whole output: nothing to draw
                        // or present until some of it shows again.
                        dirty = false;
                        crate::fps_governor::note_resolved();
                        if let Some(s) = stats.as_mut() {
                            s.culled += 1;
                        }
                    } else if pipeline.is_some() && dpms.output_off() {
                        // The screen is off: no draw and no swap, which would
                        // block in Mesa until it returns. `dirty` stays set, so
                        // the first wakeup after it comes back repaints; the
                        // back buffers and their history are untouched.
                        crate::fps_governor::note_resolved();
                        if let Some(s) = stats.as_mut() {
                            s.culled += 1;
                        }
                        if let Some(p) = state.probe.as_mut() {
                            p.record(json!({"event":"dpms_off_skip"}));
                        }
                    } else if let Some(pipeline) = pipeline.as_mut() {
                        dirty = false;
                        // Settled here, by a swap or by skipping one when
                        // nothing that shows changed.
                        crate::fps_governor::note_resolved();
                        grid.set_size(buffer.0, buffer.1, surface_scale.factor());
                        if show_fps {
                            let need_rebuild = counter_key
                                .as_ref()
                                .is_none_or(|(t, b, sc)| *t != fps_text || *b != buffer || *sc != surface_scale);
                            if need_rebuild {
                                let dot = counter_dot_cells(buffer, spec.cols, spec.rows, surface_scale.factor());
                                let (counter, _, _) = counter_cells(&fps_text, spec.rows, dot);
                                counter_buf = counter;
                                counter_key = Some((fps_text.clone(), buffer, surface_scale));
                                overlay_changed = true;
                            }
                        }
                        let overlay: &[DirectCell] = if show_fps { &counter_buf } else { &[] };
                        let t0 = std::time::Instant::now();
                        // Pass-1 GPU scenes address their glyph table by atlas slot.
                        grid.want_glyphs(gpu_scene.as_ref().map_or(&[], |s| s.glyphs()));
                        if plane_active {
                            if !plane_loaded {
                                if let Err(error) = grid.fill_from_plane(&mut visible_plane, &consumer_glyphs, overlay) {
                                    eprintln!("wayland layer: {error:?}");
                                } else {
                                    plane_loaded = true;
                                    overlay_changed = false;
                                }
                            } else {
                                if let Err(error) = grid.sync_plane_glyphs(consumer_epoch, &consumer_glyphs) {
                                    eprintln!("wayland layer: {error:?}");
                                }
                                if overlay_changed && show_fps {
                                    if let Err(error) = grid.repatch_loaded_overlay(overlay) {
                                        eprintln!("wayland layer: {error:?}");
                                    }
                                    overlay_changed = false;
                                }
                            }
                        } else if let Err(error) = grid.fill_with_overlay(&visible, overlay) {
                            eprintln!("wayland layer: {error:?}");
                        }
                        let t1 = std::time::Instant::now();
                        let full_motion_gpu = gpu_scene.as_ref().is_some_and(|s| s.is_full_motion())
                            || gpu_scene_drawn.as_ref().is_some_and(|s| s.is_full_motion());
                        let has_tiles = if full_motion_gpu {
                            grid.skip_damage_full_motion();
                            false
                        } else {
                            grid.damage_tiles_into_coarse(&mut tiles_buf)
                        };
                        // P4 — Dense & full-motion GPU mesh short-circuit: skip
                        // tiles_to_rects, history union, and coalesce_rects;
                        // report full surface damage (still restricted to `shown`).
                        let use_tiles = has_tiles && !grid.is_damage_dense() && !full_motion_gpu;
                        // Event Horizon moves every cell of its disk rectangle;
                        // keep exact disk_bounds partial damage unchanged.
                        let scene_diff = match (&gpu_scene, &gpu_scene_drawn) {
                            (None, None) => false,
                            (Some(a), Some(b)) => !Arc::ptr_eq(a, b) && a.print() != b.print(),
                            _ => true,
                        };
                        if use_tiles && scene_diff {
                            for f in [&gpu_scene, &gpu_scene_drawn].into_iter().flatten() {
                                if let crate::gpu_scene::GpuSceneFrame::Horizon(hf) = f.as_ref() {
                                    if hf.has_disk() {
                                        grid.damage_cells(&mut tiles_buf, hf.disk_bounds);
                                    }
                                }
                            }
                        }
                        if use_tiles {
                            grid.tiles_to_rects_into(&tiles_buf, &mut damage_buf);
                        }
                        let t2 = std::time::Instant::now();
                        let reveal = cull.reveal;
                        if reveal || !use_tiles || !damage_buf.is_empty() {
                            // What the compositor is told to repaint; None = everything.
                            let mut has_report = false;
                            match (policy, use_tiles) {
                                _ if reveal => {}
                                (DamagePolicy::Full, _) | (_, false) => {}
                                (DamagePolicy::Min, true) => {
                                    report_buf.clear();
                                    report_buf.push([0, 0, 1, 1]);
                                    has_report = true;
                                }
                                (DamagePolicy::Rects(max), true) => {
                                    report_buf.clear();
                                    report_buf.extend_from_slice(&damage_buf);
                                    crate::gpu_grid::coalesce_rects(&mut report_buf, max);
                                    has_report = true;
                                }
                            }
                            // Hidden pixels are not news to the compositor. When
                            // opaque windows punch a hole in the middle, the
                            // visible border splits into up to 4 strips; allow
                            // enough rects (up to Hyprland's 8-rect damage limit)
                            // so coalescing never bridges back across the hole.
                            let max_report = shown.map_or(0, <[[i32; 4]]>::len).clamp(0, 8);
                            has_report = restrict_into(has_report, &mut report_buf, shown, &mut tmp_rects);
                            if has_report {
                                if let DamagePolicy::Rects(max) = policy {
                                    crate::gpu_grid::coalesce_rects(&mut report_buf, max.max(max_report));
                                }
                            }
                            // Unrestricted rectangles that cover nearly all of the
                            // surface save the compositor nothing: report it whole.
                            if has_report && shown.is_none() && covers_nearly_all(&report_buf, buffer) {
                                has_report = false;
                            }
                            // Nothing that shows changed: no draw, no swap. The
                            // back buffers stay as they were, and the history
                            // with them; revealing what changed meanwhile bumps
                            // the generation and repaints all that shows.
                            if has_report && report_buf.is_empty() {
                                if let Some(s) = stats.as_mut() {
                                    s.culled += 1;
                                }
                                continue;
                            }
                            let report: Option<&[[i32; 4]]> = has_report.then_some(report_buf.as_slice());
                            surface.frame(&qh, ());
                            state.frame_pending = true;
                            unsafe {
                                gl::BindFramebuffer(gl::FRAMEBUFFER, 0);
                                gl::Viewport(0, 0, buffer.0, buffer.1);
                                pipeline.set_target_state(Some((0, [0, 0, buffer.0, buffer.1])));
                                // The back buffer is `age` frames old: repaint what changed
                                // in the frames it missed plus this frame's damage.
                                // A freshly allocated swapchain buffer (`age == Some(0)` or
                                // initial frames after creation/resize) holds uninitialized
                                // GPU memory (e.g. bright magenta on Apple AGX), so paint it
                                // whole before scissor-culling takes over on subsequent frames.
                                const MAX_CLIP_RECTS: usize = 8;
                                let age_opt = egl.buffer_age();
                                let fresh_backbuffer = full_init_frames > 0 || age_opt == Some(0);
                                let age = age_opt.unwrap_or(0);
                                let mut has_clip = false;
                                if !bench_full_clip && !reveal && !fresh_backbuffer && use_tiles && age >= 1 && age - 1 <= history.len() {
                                    let any_full = history.iter().take(age - 1).any(Option::is_none);
                                    if !any_full {
                                        union_buf.clear();
                                        union_buf.extend_from_slice(&tiles_buf);
                                        for old in history.iter().take(age - 1).flatten() {
                                            for (u, o) in union_buf.iter_mut().zip(old) {
                                                *u |= *o;
                                            }
                                        }
                                        grid.tiles_to_rects_into(&union_buf, &mut clip_buf);
                                        // Every clip rectangle is its own draw call. Once there
                                        // are many scattered tiles (e.g. twinkling stars across a
                                        // dense grid) or they cover most of the surface, one full
                                        // 3-vertex draw is far cheaper than dozens of scissor
                                        // calls, especially on TBDR GPUs like Apple AGX.
                                        let covered: i64 = clip_buf.iter().map(|r| r[2] as i64 * r[3] as i64).sum();
                                        if clip_buf.len() <= MAX_CLIP_RECTS && covered * 2 < buffer.0 as i64 * buffer.1 as i64 {
                                            has_clip = true;
                                        }
                                    }
                                }
                                // Only what opaque windows leave on show (except on freshly
                                // allocated swapchain buffers, which must be initialized whole).
                                if !fresh_backbuffer {
                                    has_clip = restrict_into(has_clip, &mut clip_buf, shown, &mut tmp_rects);
                                    if has_clip {
                                        cap_clip_rects(&mut clip_buf, shown, MAX_CLIP_RECTS);
                                    }
                                }
                                let clip: Option<&[[i32; 4]]> = has_clip.then_some(clip_buf.as_slice());
                                // Cell rows under opaque windows are not uploaded;
                                // they are sent once they show again.
                                if (reveal || fresh_backbuffer) && grid.has_stale_rows() {
                                    grid.mark_upload_full();
                                }
                                grid.set_upload_row_limit(if reveal || fresh_backbuffer { None } else { shown.and_then(|s| grid.rows_covering(s)) });
                                if full_init_frames > 0 {
                                    full_init_frames -= 1;
                                }
                                pipeline.set_scene_frame(gpu_scene.clone());
                                if bench_draw && clip.is_none_or(|rects| !rects.is_empty()) {
                                    pipeline.draw(&mut grid, true, spec.opaque, clip);
                                }
                                let runtime_failed = pipeline.take_runtime_failure_mask();
                                if runtime_failed != 0 {
                                    if let Some(link) = spec.gpu_scene.as_ref() {
                                        for kind in crate::gpu_scene::SceneKind::ALL {
                                            if runtime_failed & kind.bit() != 0 {
                                                link.mark_failed(kind);
                                            }
                                        }
                                    }
                                }
                                gpu_scene_drawn = gpu_scene.clone();
                                let t3 = std::time::Instant::now();
                                let clip_rects = clip.map_or(1, <[[i32; 4]]>::len);
                                // After a reveal the other back buffers are stale
                                // wherever the region grew: they repaint it whole.
                                if reveal || !use_tiles {
                                    history.push_front(None);
                                } else {
                                    let mut saved = tile_pool.pop().unwrap_or_default();
                                    saved.clear();
                                    saved.extend_from_slice(&tiles_buf);
                                    history.push_front(Some(saved));
                                }
                                cull.reveal = false;
                                while history.len() > AGE_HISTORY {
                                    if let Some(Some(evicted)) = history.pop_back() {
                                        tile_pool.push(evicted);
                                    }
                                }
                                if let Some(p) = state.probe.as_mut() {
                                    p.submitted += 1;
                                    if let Some(manager) = presentation.as_ref() {
                                        if p.pending < 128 {
                                            manager.feedback(&surface, &qh, p.submitted);
                                            p.pending += 1;
                                        } else { p.record(json!({"event":"feedback_limit", "id":p.submitted})); }
                                    }
                                }
                                if !egl.swap(report, buffer.1, &mut flat_buf) {
                                    bail!("eglSwapBuffers failed: {:#x}", eglGetError());
                                }
                                crate::fps_governor::note_present();
                                if warmup_draws < 2 {
                                    warmup_draws += 1;
                                    if warmup_draws == 2 {
                                        released_compiles = release_compiler_and_trim();
                                    }
                                } else if crate::gpu_grid::shader_compiles() != released_compiles {
                                    // A later compile (scene switch, atlas or
                                    // backend rebuild) brought the compiler back.
                                    released_compiles = release_compiler_and_trim();
                                }
                                if let Some(p) = state.probe.as_mut() {
                                    let t4 = std::time::Instant::now();
                                    for event in pipeline.take_timing_events(){p.record(event);}
                                    p.record(json!({"event":"submit", "id":p.submitted, "generation":consumed.get(),
                                        "gpu_timing_frame":pipeline.timing_frame(),"axis_lookup":pipeline.axis_status(),
                                        "glyph_slot_cache_payload_bytes":grid.glyph_slot_cache_status(),
                                        "render_profile":pipeline.profile_status(&grid),
                                        "cell_upload_bytes":if bench_draw {Some(pipeline.last_cell_upload_bytes())}else{None},
                                        "draw_work":if bench_draw && !pipeline.clipped_cells() {Some(pipeline.last_draw_work())}else{None},
                                        "draw_totals":if bench_draw {Some(pipeline.last_draw_totals())}else{None},
                                        "horizon_gpu_cells":pipeline.last_horizon_cells(),
                                        "fill_us":(t1-t0).as_micros() as u64, "damage_us":(t2-t1).as_micros() as u64,
                                        "draw_submit_us":(t3-t2).as_micros() as u64, "swap_us":(t4-t3).as_micros() as u64}));
                                }
                                if let Some(s) = stats.as_mut() {
                                    let t4 = std::time::Instant::now();
                                    for (sum, d) in s.sums.iter_mut().zip([t1 - t0, t2 - t1, t3 - t2, t4 - t3]) {
                                        *sum += d.as_micros();
                                    }
                                    let surface_area = buffer.0 as i64 * buffer.1 as i64;
                                    // Overlapping rectangles count once, so `area` never passes 100%.
                                    let (sent, area) = report.map_or((1, surface_area), |r| {
                                        (r.len(), crate::gpu_grid::rects_union_area(r).min(surface_area))
                                    });
                                    s.frames += 1;
                                    s.clip_rects += clip_rects;
                                    s.sent_rects += sent;
                                    s.sent_area += area;
                                    if s.since.elapsed() >= std::time::Duration::from_secs(5) {
                                        let n = s.frames.max(1);
                                        let cpu_now = thread_cpu_us();
                                        eprintln!(
                                            "wl-stats frames={} culled={} fill={}us damage={}us draw={}us swap={}us clip_rects={} sent_rects={} area={:.1}% thread_cpu={}us/frame consume={}us iters/frame={:.1}",
                                            s.frames,
                                            s.culled,
                                            s.sums[0] / n as u128,
                                            s.sums[1] / n as u128,
                                            s.sums[2] / n as u128,
                                            s.sums[3] / n as u128,
                                            s.clip_rects / n as usize,
                                            s.sent_rects / n as usize,
                                            100.0 * s.sent_area as f64 / (n as f64 * surface_area as f64),
                                            (cpu_now - s.thread_cpu_start) / n as u128,
                                            s.consume_us / n as u128,
                                            s.iterations as f64 / n as f64
                                        );
                                        *s = Stats::default();
                                        s.thread_cpu_start = cpu_now;
                                    }
                                }
                            }
                        }
                    }
                }

                conn.flush()?;
                let Some(guard) = queue.prepare_read() else { continue };
                let mut fds = [
                    libc::pollfd { fd: wl_fd, events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: wakeup.fd(), events: libc::POLLIN, revents: 0 },
                ];
                // Event-driven wakeup: producer frames, Wayland events,
                // occlusion visibility/rect callbacks, and shutdown all wake
                // `wl_fd` or `wakeup.fd()` directly — zero idle polling.
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if ready > 0 && fds[0].revents & libc::POLLIN != 0 {
                    guard.read()?;
                } else {
                    drop(guard);
                }
                if fds[1].revents & libc::POLLIN != 0 {
                    let _ = wakeup.drain();
                }
            }
            Ok(())
        };
        frame_loop()
    };

    // Frames after this layer fall back to the CPU again.
    if let Some(link) = spec.gpu_scene.as_ref() { link.deactivate(); }
    if let Some(pipeline)=pipeline.as_mut(){let events=unsafe{pipeline.finish_timing()};if let Some(p)=state.probe.as_mut(){for e in events{p.record(e);}}}

    // Unmap, then destroy, and let the compositor handle each step while this
    // client still exists. Dropping the connection with the layer mapped left
    // Hyprland showing a layer that no client owned.
    surface.attach(None, 0, 0);
    surface.commit();
    let _ = queue.roundtrip(&mut state);
    drop(pipeline.take()); // Release GL objects while their owner context is current.
    drop(egl);
    if let Some((fractional_scale, viewport)) = fractional_surface {
        fractional_scale.destroy();
        viewport.destroy();
    }
    if let Some((manager, viewporter)) = fractional_globals {
        manager.destroy();
        viewporter.destroy();
    }
    layer.destroy();
    surface.destroy();
    let _ = queue.roundtrip(&mut state);
    result
}

/// Tracks the generation of the opaque-visible region already drawn.
#[derive(Default)]
struct Cull {
    /// `None` until the first frame; the generation last seen after.
    seen: Option<Option<u64>>,
    /// The region changed since the last presented frame: repaint all of it
    /// and mark every other back buffer stale.
    reveal: bool,
}

impl Cull {
    /// Note the current generation (`None` without a region); true when it
    /// changed, which also arms `reveal`.
    fn observe(&mut self, gen: Option<u64>) -> bool {
        if self.seen == Some(gen) {
            return false;
        }
        let first = self.seen.is_none();
        self.seen = Some(gen);
        // The first frame is a full draw anyway.
        if !first {
            self.reveal = true;
        }
        !first
    }
}

/// Most rectangles the visible region is drawn and reported with.
const MAX_VISIBLE_RECTS: usize = 8;

/// Normalised opaque-visible rectangles as top-left based buffer pixels,
/// grown by `pad` and clipped to the buffer, merged to a few (reusing `out`).
fn visible_px_into(rects: &[[f32; 4]], buffer: (i32, i32), pad: (i32, i32), out: &mut Vec<[i32; 4]>) {
    out.clear();
    let (w, h) = (buffer.0.max(0), buffer.1.max(0));
    for r in rects {
        if !r.iter().all(|v| v.is_finite()) || r[2] <= 0. || r[3] <= 0. {
            continue;
        }
        let x0 = ((r[0] as f64 * w as f64).floor() as i64 - pad.0 as i64).clamp(0, w as i64) as i32;
        let y0 = ((r[1] as f64 * h as f64).floor() as i64 - pad.1 as i64).clamp(0, h as i64) as i32;
        let x1 = (((r[0] + r[2]) as f64 * w as f64).ceil() as i64 + pad.0 as i64).clamp(0, w as i64) as i32;
        let y1 = (((r[1] + r[3]) as f64 * h as f64).ceil() as i64 + pad.1 as i64).clamp(0, h as i64) as i32;
        if x1 > x0 && y1 > y0 {
            out.push([x0, y0, x1 - x0, y1 - y0]);
        }
    }
    crate::gpu_grid::coalesce_rects(out, MAX_VISIBLE_RECTS);
}

#[cfg(test)]
fn visible_px(rects: &[[f32; 4]], buffer: (i32, i32), pad: (i32, i32)) -> Vec<[i32; 4]> {
    let mut out = Vec::new();
    visible_px_into(rects, buffer, pad, &mut out);
    out
}

/// Pairwise intersections of two rectangle lists (`[x, y, w, h]`), reusing `out`.
fn intersect_rects_into(a: &[[i32; 4]], b: &[[i32; 4]], out: &mut Vec<[i32; 4]>) {
    out.clear();
    for p in a {
        for q in b {
            let (x0, y0) = (p[0].max(q[0]), p[1].max(q[1]));
            let x1 = (p[0] as i64 + p[2] as i64).min(q[0] as i64 + q[2] as i64);
            let y1 = (p[1] as i64 + p[3] as i64).min(q[1] as i64 + q[3] as i64);
            if x1 > x0 as i64 && y1 > y0 as i64 {
                out.push([x0, y0, (x1 - x0 as i64) as i32, (y1 - y0 as i64) as i32]);
            }
        }
    }
}

#[cfg(test)]
fn intersect_rects(a: &[[i32; 4]], b: &[[i32; 4]]) -> Vec<[i32; 4]> {
    let mut out = Vec::new();
    intersect_rects_into(a, b, &mut out);
    out
}

/// Restrict `rects` (active iff `has_rects`; otherwise whole surface) to
/// `visible` (`None` = whole surface) in place, reusing `tmp` without allocating.
fn restrict_into(
    has_rects: bool,
    rects: &mut Vec<[i32; 4]>,
    visible: Option<&[[i32; 4]]>,
    tmp: &mut Vec<[i32; 4]>,
) -> bool {
    match (has_rects, visible) {
        (has, None) => has,
        (false, Some(v)) => {
            rects.clear();
            rects.extend_from_slice(v);
            true
        }
        (true, Some(v)) => {
            intersect_rects_into(rects, v, tmp);
            std::mem::swap(rects, tmp);
            true
        }
    }
}

/// Whether `rects` cover at least 90% of a `surface`-sized buffer, counting
/// overlaps once: past that, partial damage only costs the compositor work.
fn covers_nearly_all(rects: &[[i32; 4]], surface: (i32, i32)) -> bool {
    let area = surface.0.max(0) as i64 * surface.1.max(0) as i64;
    !rects.is_empty() && crate::gpu_grid::rects_union_area(rects) * 10 >= area * 9
}

/// Intersecting up to 8 damage rectangles with up to 8 visible rectangles can
/// emit up to 64 fragments. Coalesce back to `max_rects` so a frame never fans
/// out into dozens of scissored draw calls; if the visible region itself has
/// `<= max_rects` rectangles and smaller pixel area, prefer it.
fn cap_clip_rects(clip_buf: &mut Vec<[i32; 4]>, shown: Option<&[[i32; 4]]>, max_rects: usize) {
    if clip_buf.len() <= max_rects {
        return;
    }
    crate::gpu_grid::coalesce_rects(clip_buf, max_rects);
    if let Some(vis) = shown {
        if vis.len() <= max_rects {
            let clip_area = crate::gpu_grid::rects_union_area(clip_buf);
            let vis_area = crate::gpu_grid::rects_union_area(vis);
            if vis_area < clip_area {
                clip_buf.clear();
                clip_buf.extend_from_slice(vis);
            }
        }
    }
}

/// Release the driver's shader-compiler state, then return the freed heap
/// pages to the kernel. Returns the compile count it covered. Call only with
/// the layer's GL context current.
fn release_compiler_and_trim() -> u64 {
    let compiles = crate::gpu_grid::shader_compiles();
    // SAFETY: called on the layer thread after `GpuPipeline` creation, while
    // the EGL context made current by `Egl::ensure_surface` is still current.
    unsafe { crate::gpu_grid::release_shader_compiler() };
    trim_glibc_heap();
    crate::mem_report::log("compiler-released");
    compiles
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_glibc_heap() {
    extern "C" {
        fn malloc_trim(pad: libc::size_t) -> libc::c_int;
    }
    // SAFETY: `malloc_trim(0)` is thread-safe in glibc and releases unused
    // heap pages after initial shader/pipeline/atlas warm-up.
    unsafe {
        malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim_glibc_heap() {}

/// Rectangles (`None` = the whole surface) limited to the visible region
/// (`None` = all of it shows).
#[cfg(test)]
fn restrict(rects: Option<Vec<[i32; 4]>>, visible: Option<&[[i32; 4]]>) -> Option<Vec<[i32; 4]>> {
    match (rects, visible) {
        (rects, None) => rects,
        (None, Some(v)) => Some(v.to_vec()),
        (Some(r), Some(v)) => Some(intersect_rects(&r, v)),
    }
}

/// What the compositor is told to repaint. Hyprland unions the damage of its
/// last frames and, past 8 rectangles, repaints their bounding box instead;
/// a couple of merged rectangles per frame keep its partial repaint working.
/// Product profiles fix this to the original rectangle budget; the historical
/// `TTFX_BG_WL_DAMAGE` trial variable is ignored. Old parser accepts
/// `min` reports a single pixel and exists only to measure the compositor's
/// fixed per-frame cost (the screen does not refresh properly with it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DamagePolicy {
    Full,
    Min,
    Rects(usize),
}

const DEFAULT_MAX_DAMAGE_RECTS: usize = 2;

/// CPU time consumed by the calling thread, in microseconds.
fn thread_cpu_us() -> u128 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u128 * 1_000_000 + ts.tv_nsec as u128 / 1000
}

fn damage_policy() -> DamagePolicy {
    parse_damage_policy(None) // Keep the original damage contract for every profile.
}

fn parse_damage_policy(value: Option<&str>) -> DamagePolicy {
    match value.map(str::trim) {
        Some("full") => DamagePolicy::Full,
        Some("min") => DamagePolicy::Min,
        Some("bbox") => DamagePolicy::Rects(1),
        Some("all") => DamagePolicy::Rects(usize::MAX),
        Some(n) => n
            .parse::<usize>()
            .map_or(DamagePolicy::Rects(DEFAULT_MAX_DAMAGE_RECTS), |n| DamagePolicy::Rects(n.max(1))),
        None => DamagePolicy::Rects(DEFAULT_MAX_DAMAGE_RECTS),
    }
}

/// Per-stage timings and damage sizes, reset every report.
struct Stats {
    /// Thread CPU time at the start of the window, iterations and snapshot-consume time.
    thread_cpu_start: u128,
    iterations: u64,
    consume_us: u128,
    since: std::time::Instant,
    frames: u32,
    sums: [u128; 4],
    clip_rects: usize,
    sent_rects: usize,
    sent_area: i64,
    /// Frames skipped because nothing that shows changed.
    culled: u32,
}

impl Default for Stats {
    fn default() -> Self {
        Self { since: std::time::Instant::now(), frames: 0, sums: [0; 4], clip_rects: 0, sent_rects: 0, sent_area: 0, culled: 0, thread_cpu_start: thread_cpu_us(), iterations: 0, consume_us: 0 }
    }
}

#[cfg(test)]
mod damage_policy_tests {
    use super::*;

    #[test]
    fn damage_policy_parses_names_and_counts() {
        assert_eq!(parse_damage_policy(None), DamagePolicy::Rects(DEFAULT_MAX_DAMAGE_RECTS));
        assert_eq!(parse_damage_policy(Some("full")), DamagePolicy::Full);
        assert_eq!(parse_damage_policy(Some("bbox")), DamagePolicy::Rects(1));
        assert_eq!(parse_damage_policy(Some(" 4 ")), DamagePolicy::Rects(4));
        assert_eq!(parse_damage_policy(Some("0")), DamagePolicy::Rects(1));
        assert_eq!(parse_damage_policy(Some("nonsense")), DamagePolicy::Rects(DEFAULT_MAX_DAMAGE_RECTS));
    }
}

#[cfg(test)]
mod cull_tests {
    use super::*;

    #[test]
    fn the_visible_region_becomes_padded_buffer_rectangles() {
        let buffer = (3456, 2234);
        // The plugin's eDP-1 example: everything below the bar, left of nothing.
        let v = visible_px(&[[0., 26. / 1117., 1., 888. / 1117.]], buffer, (4, 8));
        assert_eq!(v, vec![[0, 44, 3456, 1792]]);
        assert!(visible_px(&[], buffer, (4, 8)).is_empty(), "covered: nothing to draw");
        assert!(visible_px(&[[0.5, 0.5, 0., 0.2], [f32::NAN, 0., 1., 1.]], buffer, (4, 8)).is_empty());
        // Padding never leaves the buffer; many rectangles merge to a few.
        let many: Vec<[f32; 4]> = (0..40).map(|i| [i as f32 / 40., (i % 5) as f32 / 5., 0.01, 0.1]).collect();
        let v = visible_px(&many, buffer, (4, 8));
        assert!(v.len() <= MAX_VISIBLE_RECTS);
        assert!(v.iter().all(|r| r[0] >= 0 && r[1] >= 0 && r[0] + r[2] <= buffer.0 && r[1] + r[3] <= buffer.1));
        for r in &many {
            let px = visible_px(&[*r], buffer, (4, 8))[0];
            assert!(v.iter().any(|o| o[0] <= px[0] && o[1] <= px[1] && o[0] + o[2] >= px[0] + px[2] && o[1] + o[3] >= px[1] + px[3]), "{px:?} lost");
        }
    }

    #[test]
    fn clips_and_damage_keep_only_what_shows() {
        let visible = vec![[0, 0, 100, 50], [200, 0, 100, 100]];
        assert_eq!(restrict(None, None), None, "no plugin: the whole surface");
        assert_eq!(restrict(Some(vec![[1, 2, 3, 4]]), None), Some(vec![[1, 2, 3, 4]]));
        assert_eq!(restrict(None, Some(&visible)), Some(visible.clone()), "a full redraw is the visible region");
        assert_eq!(restrict(Some(vec![[50, 40, 200, 20]]), Some(&visible)), Some(vec![[50, 40, 50, 10], [200, 40, 50, 20]]));
        assert_eq!(restrict(Some(vec![[100, 60, 50, 50]]), Some(&visible)), Some(vec![]), "hidden damage is dropped");
        assert_eq!(restrict(Some(vec![[0, 0, 10, 10]]), Some(&[])), Some(vec![]));
        assert_eq!(intersect_rects(&[[i32::MAX - 5, 0, 10, 10]], &[[0, 0, i32::MAX, 5]]), vec![[i32::MAX - 5, 0, 5, 5]]);
    }

    #[test]
    fn a_new_region_reveals_once_and_not_on_the_first_frame() {
        let mut cull = Cull::default();
        assert!(!cull.observe(None), "the first frame is a full draw anyway");
        assert!(!cull.reveal);
        assert!(!cull.observe(None));
        assert!(cull.observe(Some(3)), "the plugin's region appears");
        assert!(cull.reveal);
        cull.reveal = false;
        assert!(!cull.observe(Some(3)));
        assert!(!cull.reveal);
        assert!(cull.observe(Some(4)), "a window moved");
        assert!(cull.reveal);
        assert!(cull.observe(None), "the plugin went away: everything shows");
        let mut late = Cull::default();
        assert!(!late.observe(Some(9)));
    }

    #[test]
    fn clip_rect_intersection_is_capped_at_max_scissor_draws() {
        // 8 horizontal damage stripes x 8 vertical visible strips = 64 fragments.
        let mut damage: Vec<[i32; 4]> = (0..8).map(|i| [0, i * 100, 1000, 10]).collect();
        let shown: Vec<[i32; 4]> = (0..8).map(|i| [i * 100, 0, 10, 1000]).collect();
        let mut tmp = Vec::new();
        let has_clip = restrict_into(true, &mut damage, Some(&shown), &mut tmp);
        assert!(has_clip);
        assert_eq!(damage.len(), 64);
        cap_clip_rects(&mut damage, Some(&shown), 8);
        assert!(damage.len() <= 8, "capped at 8 draws, got {}", damage.len());
    }

    #[test]
    fn nearly_full_damage_counts_overlaps_once() {
        let surface = (1000, 500);
        assert!(!covers_nearly_all(&[], surface));
        assert!(covers_nearly_all(&[[0, 0, 1000, 500]], surface));
        assert!(covers_nearly_all(&[[0, 0, 1000, 250], [0, 200, 1000, 250]], surface), "exactly 90%");
        // Summed, these pass the surface (120%); their union is only 60%.
        let overlapping = [[0, 0, 600, 500], [0, 0, 600, 500]];
        assert!(!covers_nearly_all(&overlapping, surface));
        assert!(!covers_nearly_all(&[[0, 0, 1000, 449]], surface));
    }
}

#[cfg(test)]
mod counter_tests {
    use super::*;

    #[test]
    fn the_counter_keeps_its_size_on_screen_at_any_grid() {
        // 3456x2234 at scale 2: the auto grid reads as text.
        assert_eq!(counter_dot_cells((3456, 2234), 320, 100, 2.0), None);
        let (cols, rows) = counter_dot_cells((3456, 2234), 960, 280, 2.0).unwrap();
        assert_eq!((cols, rows), (2, 1));
        let (fine_cols, fine_rows) = counter_dot_cells((3456, 2234), 2400, 800, 2.0).unwrap();
        assert!(fine_cols > cols && fine_rows > rows);
    }

    #[test]
    fn the_drawn_counter_sits_in_the_corner_and_lights_its_digits() {
        let (cells, width, height) = counter_cells("FPS 1", 100, Some((2, 3)));
        assert_eq!((width, height), (42, 21));
        assert_eq!(cells.len(), 42 * 21);
        assert!(cells.iter().all(|c| c.y >= 79 && c.y < 100 && c.x < 42));
        let lit = cells.iter().filter(|c| c.ch == '█').count();
        assert!(lit > 0 && lit % 6 == 0);
    }

    #[test]
    fn plain_counter_stays_one_row() {
        let (cells, width, height) = counter_cells("FPS 60", 100, None);
        assert_eq!((cells.len(), width, height), (6, 6, 1));
        assert_eq!(cells[0].y, 99);
    }
}

#[cfg(test)]
mod fractional_scale_tests {
    use super::*;

    #[test]
    fn scale_120_rounds_half_away_from_zero() {
        // 1.25: a 2560x1600 output is 2048x1280 logical, and back to 2560x1600.
        assert_eq!(SurfaceScale::Fractional(150).buffer_size((2048, 1280)), (2560, 1600));
        // 1.5 at an odd size: 1001 * 1.5 = 1501.5 rounds up, never truncates.
        assert_eq!(fractional_px(1001, 180), 1502);
        // 1.6 (192/120) on 1707 logical px: 2731.2 rounds down.
        assert_eq!(fractional_px(1707, 192), 2731);
        // Exactly x.5 below 1: 1 * 61/120 = 0.508 rounds to 1; 1 * 59/120 rounds to 0, kept at 1.
        assert_eq!(fractional_px(1, 61), 1);
        assert_eq!(fractional_px(1, 59), 1);
        // Integer scales through the fractional path match set_buffer_scale.
        assert_eq!(SurfaceScale::Fractional(240).buffer_size((1728, 1117)), (3456, 2234));
        assert_eq!(SurfaceScale::Fractional(120).buffer_size((1920, 1080)), (1920, 1080));
        // Huge sizes saturate instead of overflowing.
        assert_eq!(fractional_px(u32::MAX, 360), i32::MAX);
    }

    #[test]
    fn a_zero_size_or_scale_never_yields_an_empty_buffer() {
        assert_eq!(SurfaceScale::Fractional(150).buffer_size((0, 0)), (1, 1));
        assert_eq!(fractional_px(800, 0), 7, "a zero scale is read as 1/120, not as nothing");
        assert_eq!(SurfaceScale::Integer(0).buffer_size((0, 10)), (1, 10));
    }

    #[test]
    fn fractional_scale_draws_far_fewer_pixels_than_the_rounded_up_integer() {
        let logical = (2048, 1280);
        let integer = SurfaceScale::Integer(2).buffer_size(logical);
        let fractional = SurfaceScale::Fractional(150).buffer_size(logical);
        let ratio = (integer.0 as f64 * integer.1 as f64) / (fractional.0 as f64 * fractional.1 as f64);
        assert!((ratio - 2.56).abs() < 1e-9, "integer 2 draws {ratio}x the pixels of 1.25");
    }

    #[test]
    fn the_preferred_scale_wins_only_with_both_protocols() {
        assert_eq!(SurfaceScale::current(false, 2, Some(150)), SurfaceScale::Integer(2));
        assert_eq!(SurfaceScale::current(false, 0, None), SurfaceScale::Integer(1));
        // Before preferred_scale arrives, the output's integer scale in 120ths.
        assert_eq!(SurfaceScale::current(true, 2, None), SurfaceScale::Fractional(240));
        assert_eq!(SurfaceScale::current(true, 2, Some(150)), SurfaceScale::Fractional(150));
        assert_eq!(SurfaceScale::current(true, 1, Some(0)), SurfaceScale::Fractional(120));
    }

    #[test]
    fn the_effective_factor_sizes_cells_and_glyphs() {
        assert_eq!(SurfaceScale::Fractional(150).factor(), 1.25);
        assert_eq!(SurfaceScale::Fractional(180).factor(), 1.5);
        assert_eq!(SurfaceScale::Fractional(120).factor(), 1.0);
        assert_eq!(SurfaceScale::Integer(2).factor(), 2.0);
        assert_eq!(SurfaceScale::Integer(0).factor(), 1.0);
        // The counter keeps its on-screen size at 1.25 on a 2560x1600 buffer.
        let buffer = SurfaceScale::Fractional(150).buffer_size((2048, 1280));
        assert!(counter_dot_cells(buffer, 960, 280, SurfaceScale::Fractional(150).factor()).is_some());
    }
}

#[cfg(test)]
mod dpms_tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;

    /// A fake `/sys/class/drm` under the system temp dir. Cleanup removes only
    /// the files and directories it created, one by one: no recursive delete,
    /// no symlinks.
    struct FakeDrm {
        root: PathBuf,
        files: Vec<PathBuf>,
        dirs: Vec<PathBuf>,
    }

    impl FakeDrm {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "ttfx-dpms-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&root).expect("fresh fake drm root");
            Self { dirs: vec![root.clone()], root, files: Vec::new() }
        }

        fn connector(&mut self, entry: &str, status: Option<&str>, dpms: Option<&str>) -> PathBuf {
            let dir = self.root.join(entry);
            if !self.dirs.contains(&dir) {
                std::fs::create_dir(&dir).unwrap();
                self.dirs.push(dir.clone());
            }
            for (name, value) in [("status", status), ("dpms", dpms)] {
                if let Some(value) = value {
                    self.write(&dir.join(name), value);
                }
            }
            dir
        }

        fn write(&mut self, path: &Path, value: &str) {
            std::fs::write(path, format!("{value}\n")).unwrap();
            if !self.files.iter().any(|f| f == path) {
                self.files.push(path.to_path_buf());
            }
        }

        fn remove(&mut self, path: &Path) {
            std::fs::remove_file(path).unwrap();
            self.files.retain(|f| f != path);
        }

        fn guard(&self, name: &str) -> DpmsGuard {
            DpmsGuard::new(&self.root, Some(name.to_string()))
        }
    }

    impl Drop for FakeDrm {
        fn drop(&mut self) {
            for file in &self.files {
                let _ = std::fs::remove_file(file);
            }
            for dir in self.dirs.iter().rev() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }

    #[test]
    fn only_an_explicit_off_blocks_the_swap() {
        let mut drm = FakeDrm::new();
        let dir = drm.connector("card1-HDMI-A-3", Some("connected"), Some("On"));
        let mut guard = drm.guard("HDMI-A-3");
        assert!(!guard.output_off(), "On");
        drm.write(&dir.join("dpms"), "Off");
        assert!(guard.output_off(), "Off is read on every check, never cached");
        drm.write(&dir.join("dpms"), "Standby");
        assert!(guard.output_off(), "Standby turns atomic KMS panels off too");
        drm.write(&dir.join("dpms"), "Suspend");
        assert!(guard.output_off());
        drm.write(&dir.join("dpms"), "garbage");
        assert!(!guard.output_off());
        drm.write(&dir.join("dpms"), "Off");
        assert!(guard.output_off());
        drm.write(&dir.join("dpms"), "On");
        assert!(!guard.output_off(), "the screen came back");
    }

    #[test]
    fn missing_or_unreadable_state_never_blocks() {
        let mut drm = FakeDrm::new();
        // No connector of that name at all.
        drm.connector("card0-DP-1", Some("connected"), Some("Off"));
        assert!(!drm.guard("eDP-1").output_off());
        // A connector without a dpms file.
        drm.connector("card0-eDP-1", Some("connected"), None);
        assert!(!drm.guard("eDP-1").output_off());
        // The dpms file disappears after the scan.
        let dir = drm.connector("card0-DP-2", Some("connected"), Some("Off"));
        let mut guard = drm.guard("DP-2");
        assert!(guard.output_off());
        drm.remove(&dir.join("dpms"));
        assert!(!guard.output_off(), "a vanished file reads as on");
        // No root, no name, or a name that tries to leave the root.
        assert!(!DpmsGuard::new(drm.root.join("absent"), Some("DP-1".into())).output_off());
        assert!(!DpmsGuard::new(&drm.root, None).output_off());
        assert!(!DpmsGuard::new(&drm.root, Some("../card0-DP-1".into())).output_off());
    }

    #[test]
    fn only_connected_connectors_of_exactly_that_name_count() {
        let mut drm = FakeDrm::new();
        // A disconnected port of the same name on another GPU reads Off.
        drm.connector("card0-DP-1", Some("disconnected"), Some("Off"));
        let dir = drm.connector("card1-DP-1", Some("connected"), Some("On"));
        // Neither a longer name sharing the suffix nor a non-card entry match.
        drm.connector("card1-eDP-1", Some("connected"), Some("Off"));
        drm.connector("renderD128-DP-1", Some("connected"), Some("Off"));
        let mut guard = drm.guard("DP-1");
        assert!(!guard.output_off());
        drm.write(&dir.join("dpms"), "Off");
        assert!(guard.output_off());
        // Two connected connectors of one name: off only when both are.
        drm.write(&drm.root.join("card0-DP-1").join("status"), "connected");
        drm.write(&drm.root.join("card0-DP-1").join("dpms"), "On");
        let mut both = drm.guard("DP-1");
        assert!(!both.output_off());
        drm.write(&drm.root.join("card0-DP-1").join("dpms"), "Off");
        assert!(both.output_off());
    }

    #[test]
    fn connector_names_match_card_prefixed_entries_only() {
        assert!(connector_matches("card0-eDP-1", "eDP-1"));
        assert!(connector_matches("card12-HDMI-A-3", "HDMI-A-3"));
        assert!(!connector_matches("card0-eDP-1", "DP-1"));
        assert!(!connector_matches("card-DP-1", "DP-1"));
        assert!(!connector_matches("cardX-DP-1", "DP-1"));
        assert!(!connector_matches("renderD128", "DP-1"));
        assert!(!connector_matches("card0", "DP-1"));
        assert!(dpms_reads_off("Off\n"));
        assert!(!dpms_reads_off("off"));
        assert!(!dpms_reads_off("On\n"));
        assert!(dpms_reads_off("Standby\n"));
        assert!(dpms_reads_off("Suspend\n"));
        assert!(!dpms_reads_off(""));
    }
}
