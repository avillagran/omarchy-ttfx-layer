//! Frame-rate ceiling, fixed or automatic.
//!
//! On Hyprland every commit of a layer surface repaints the whole output, so
//! the cost of an animated background is proportional to its frame rate on
//! any machine. `TTFX_BG_MAX_FPS=<n>` fixes the ceiling. `TTFX_BG_MAX_FPS=auto`
//! measures what one frame costs this process in CPU time and picks the
//! highest ceiling that keeps the process inside a CPU budget (default 25% of
//! one core, `TTFX_BG_CPU_BUDGET` as a fraction). Where the system exposes
//! how busy the GPU is (Intel RC6 residency, AMD `gpu_busy_percent`, Apple
//! Silicon `agx_stats` under Asahi, NVIDIA through NVML when its library is
//! installed), the ceiling must also keep the whole GPU under `TTFX_BG_GPU_BUDGET` (default
//! 30%): on old laptops compositing each frame costs more GPU than drawing it
//! costs CPU. A 2015 MacBook Pro lands around 24 fps; a current machine
//! climbs to the refresh rate of its display, and never past it: frames the
//! display cannot show are wasted. The ceiling a scene settled on is
//! remembered per scene, so the next start skips the climb: short runs such as
//! a screensaver look right from the first frame on any machine. A finer grid
//! the user asked for raises the CPU budget by as much as it raises the work,
//! up to `MAX_BUDGET`. On battery the ceiling drops to `BATTERY_FPS` (20 fps),
//! and it comes back when the charger does; `TTFX_BG_ON_BATTERY=full` keeps it.
//!
//! With the grid on `auto`, the governor also learns how fine a grid the
//! machine affords: a scene that holds the display's rate with room for more
//! cells is remembered one or two density steps finer, and one that cannot
//! hold it any more coarser. A finer grid is a luxury, so it may spend only
//! `DENSITY_SHARE` of the budget: a cheap scene on a fast machine stays cheap
//! instead of growing until it fills the budget. The grid is built when the
//! scene starts, so what was learned shows from the next start; changing it
//! live would make the picture jump.
//!
//! A background nobody is watching closely does not need the display's
//! rate: while windows cover it, while the cursor rests over an application
//! window (the user is typing, scrolling or dragging in it, and the
//! compositor and GPU should serve that app first), or after `REST_AFTER`
//! without the cursor moving or any sound, scenes drop to `REST_FPS`
//! (`TTFX_BG_REST_FPS`, 0 turns it off) and climb back to the full ceiling
//! as soon as the cursor moves over bare desktop or a note plays there.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Ceilings the governor moves between. It comes down one level at a time
/// (or straight to what it affords when that is under half the current
/// level) and climbs as far as the measured cost allows. 15 fps is the floor a
/// GPU-bound old iGPU (Ivy Bridge HD 4000) can still hold inside the budget.
pub const LEVELS: [f64; 9] = [15.0, 20.0, 24.0, 30.0, 40.0, 60.0, 90.0, 120.0, 144.0];
/// Ceiling on battery: a fixed contract, independent of the lowest level.
const BATTERY_FPS: f64 = 20.0;
pub const AUTO_START_FPS: f64 = 60.0;
/// The top level when the display's refresh rate is unknown.
const DEFAULT_TOP: f64 = 60.0;
const DEFAULT_BUDGET: f64 = 0.35;
const DEFAULT_GPU_BUDGET: f64 = 0.30;
/// Tighter GPU ceiling above 60 fps so high-refresh modes (90/120/144 Hz) only
/// unlock while the GPU stays in low-power clocks instead of bumping DVFS.
const HIGH_FPS_GPU_BUDGET: f64 = 0.20;
const HIGH_FPS_GPU_SCALE: f64 = HIGH_FPS_GPU_BUDGET / DEFAULT_GPU_BUDGET;
/// Maximum ambient GPU baseline subtracted on active-busy counters (Apple AGX,
/// AMD, NVML). Keeps startup frames from zeroing out the scene's own GPU cost.
const MAX_ACTIVE_GPU_BASELINE: f64 = 0.08;
/// Maximum ambient baseline on Intel RC6 (`IdleResidency`). Both Ivy Bridge
/// (0.3% idle) and Broadwell MacBook Pro (0.1% idle) stay near 0% at rest;
/// higher calibration readings are startup frames (measured 40–56% on
/// Broadwell), so capping at 8% prevents subtracting the scene's own GPU load
/// and causing 60 <-> 40 fps oscillation.
const MAX_IDLE_RESIDENCY_BASELINE: f64 = 0.08;
/// Share of the raw whole-GPU busy fraction always charged to the scene, so a
/// period below `GPU_BASELINE_SUBTRACT * baseline` never reads as free.
const MIN_ATTRIBUTED_GPU_SHARE: f64 = 0.20;
/// Sibling RC6 counter directories, in order of preference. Only the first one
/// with a readable counter is used: `power/` holds aliases of `gt/gt0/`.
const IDLE_RESIDENCY_DIRS: [&str; 3] = ["gt/gt0", "power", "device/tile0/gt0/gtidle"];
/// Idle-residency counters summed within one directory. Ivy Bridge keeps
/// `rc6_residency_ms` frozen and counts its idle time in `rc6p_residency_ms`.
/// `media_rc6_residency_ms` is the media engine, never the render GT.
const IDLE_RESIDENCY_FILES: [&str; 4] = ["rc6_residency_ms", "rc6p_residency_ms", "rc6pp_residency_ms", "idle_residency_ms"];
/// Periods of at least a second in which an idle counter that never advanced
/// stays frozen before the meter is retired (about 15 s).
const IDLE_STALL_PERIODS: u32 = 3;
const MAX_BUDGET: f64 = 1.00;
const POWER_SUPPLIES: &str = "/sys/class/power_supply";
/// Step up only when the next level would still sit comfortably inside the
/// budget, for `UP_PERIODS` periods in a row; step down as soon as the
/// current one clearly exceeds it. Matches `UP_MARGIN_GPU` for a clean 28%
/// hysteresis band with `DOWN_MARGIN = 0.9`.
const UP_MARGIN: f64 = 1.15;
const UP_MARGIN_GPU: f64 = 1.15;
const UP_PERIODS: u32 = 2;
const DOWN_MARGIN: f64 = 0.9;
const PERIOD: Duration = Duration::from_secs(5);
/// Fast first check on every AC start, even from a remembered ceiling: it can
/// only step down, so a stale cached 60 fps recovers in 2 s instead of 30 s.
const COLD_START_PERIOD: Duration = Duration::from_secs(2);
/// When the affordable rate falls under this share of the current level, the
/// governor drops straight to the highest level it affords.
const FAST_DOWN_SHARE: f64 = 0.5;
/// Presented (or deliberately skipped) frames under this share of the ceiling,
/// while the scene changes at the ceiling, mean the compositor or GPU cannot
/// keep up: frames are being coalesced behind pending frame callbacks.
const PRESENT_SATURATION: f64 = 0.85;
/// Periods in a row presentation must fall behind before stepping down.
const SATURATION_PERIODS: u32 = 2;
/// Periods after a saturation step-down during which the governor will not
/// climb back to the level that saturated (one minute).
const SATURATION_HOLD_PERIODS: u32 = 12;
/// Window used to sample system-wide GPU baseline before judging the scene.
const GPU_BASELINE_WINDOW: Duration = Duration::from_millis(250);
/// Fraction of the measured system-wide GPU baseline subtracted from samples.
const GPU_BASELINE_SUBTRACT: f64 = 0.85;
/// Periods ignored after start: they include loading, the intro and warm-up.
const WARMUP_PERIODS: u32 = 2;
const MIN_TICKS_PER_PERIOD: u64 = 40;
/// Weight of the newest period in the running cost estimate.
const EMA_ALPHA: f64 = 0.25;
/// What one density step multiplies the cost of a frame by. A step has 1.78
/// times the cells, so `1.7` keeps `auto` density from sacrificing 120 Hz FPS
/// for `auto+2` on full-screen scenes.
const DENSITY_COST: f64 = 1.7;
pub const MAX_LEARNED_DENSITY: i32 = 2;
/// The share of the CPU budget a learned grid may spend at the display's
/// rate. The rest of the budget is there to hold the frame rate, not to buy
/// cells: at a quarter of a core, a finer grid gets 7.5%.
const DENSITY_SHARE: f64 = 0.3;
/// The share of the GPU budget a learned grid may spend at the display's rate,
/// preventing low-CPU GPU-offloaded scenes from auto-inflating grid density
/// into high continuous GPU load.
const DENSITY_GPU_SHARE: f64 = 0.50;
/// A finer grid must leave this much room at the display's rate, so the
/// next start does not have to come down again.
const DENSITY_MARGIN: f64 = 1.15;
/// Periods in a row the same verdict must hold before it is remembered.
const DENSITY_PERIODS: u32 = 6;

/// The highest level a display with this refresh rate can show.
pub fn top_level(refresh: Option<f64>) -> f64 {
    match refresh.filter(|r| r.is_finite() && *r > 0.0) {
        Some(hz) => LEVELS.iter().copied().filter(|l| *l <= hz * 1.02).last().unwrap_or(LEVELS[0]),
        None => DEFAULT_TOP,
    }
}

/// Current ceiling in millihertz; 0 means no ceiling.
static CAP_MILLI: AtomicU32 = AtomicU32::new(0);
/// Producer ticks: one per animation frame computed, drawn or not. Counting
/// ticks rather than presented frames keeps the cost estimate stable when an
/// effect goes quiet and skips redraws.
static TICKS: AtomicU64 = AtomicU64::new(0);
/// Frames the Wayland layer actually swapped to the compositor.
static PRESENTS: AtomicU64 = AtomicU64::new(0);
/// Frames the Wayland layer consumed carrying a visible change: what the scene
/// asks to present. A settled scene (a sand clock at rest) asks for none.
static CHANGES: AtomicU64 = AtomicU64::new(0);
/// Times the Wayland layer settled pending changes, by a swap or by skipping
/// one because nothing that shows changed. Fewer than `CHANGES` means changes
/// were coalesced while a frame callback was pending.
static RESOLVED: AtomicU64 = AtomicU64::new(0);
/// Whether a producer is currently clamped below its governor ceiling by `Rest`.
static RESTING: AtomicBool = AtomicBool::new(false);
/// Latched whenever `note_resting(true)` is observed during a governor period,
/// so the governor skips EMA, cap, density, and disk-cache updates for that
/// period (preventing resting at 15/6 fps from poisoning learned FPS caches).
static RESTED_IN_PERIOD: AtomicBool = AtomicBool::new(false);
/// True while a GPU-offloaded scene (e.g. Event Horizon shader) is active.
/// When no GPU busy meter is available, caps `Auto` at 60 fps and `density = 0`
/// so unmetered GPUs cannot climb blindly to 144 Hz + `auto+2`.
static GPU_SCENE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Mark whether a GPU-offloaded scene is currently active.
pub fn set_gpu_scene_active(active: bool) {
    GPU_SCENE_ACTIVE.store(active, Ordering::Release);
}

/// Whether a GPU-offloaded scene is currently active.
pub fn gpu_scene_active() -> bool {
    GPU_SCENE_ACTIVE.load(Ordering::Acquire)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    /// No ceiling beyond the renderer's own 60 fps floor.
    Unlimited,
    Fixed(f64),
    Auto,
}

pub fn parse_mode(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        None | Some("") => Mode::Unlimited,
        Some(v) if v.eq_ignore_ascii_case("auto") => Mode::Auto,
        Some(v) => match v.parse::<f64>() {
            Ok(fps) if fps.is_finite() && fps >= 1.0 => Mode::Fixed(fps.min(240.0)),
            _ => Mode::Unlimited,
        },
    }
}

pub fn cap() -> Option<f64> {
    match CAP_MILLI.load(Ordering::Relaxed) {
        0 => None,
        m => Some(m as f64 / 1000.0),
    }
}

fn set_cap(fps: f64) {
    CAP_MILLI.store((fps * 1000.0).round() as u32, Ordering::Relaxed);
}

/// Called once per animation frame the producer computes.
pub fn note_tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}

/// Called right after each successful buffer swap of the Wayland layer.
pub fn note_present() {
    PRESENTS.fetch_add(1, Ordering::Relaxed);
}

/// Called when the Wayland layer consumes a frame that changes what it shows.
pub fn note_content_change() {
    CHANGES.fetch_add(1, Ordering::Relaxed);
}

/// Called when the Wayland layer settles its pending changes, with a swap or
/// by skipping one (covered output, nothing visible changed).
pub fn note_resolved() {
    RESOLVED.fetch_add(1, Ordering::Relaxed);
}

/// Producer and presentation counters at one instant.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct FrameCounts {
    ticks: u64,
    presents: u64,
    changes: u64,
    resolved: u64,
}

impl FrameCounts {
    fn now() -> Self {
        Self {
            ticks: TICKS.load(Ordering::Relaxed),
            presents: PRESENTS.load(Ordering::Relaxed),
            changes: CHANGES.load(Ordering::Relaxed),
            resolved: RESOLVED.load(Ordering::Relaxed),
        }
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            ticks: self.ticks.saturating_sub(earlier.ticks),
            presents: self.presents.saturating_sub(earlier.presents),
            changes: self.changes.saturating_sub(earlier.changes),
            resolved: self.resolved.saturating_sub(earlier.resolved),
        }
    }
}

/// Frames the GPU cost of a period is divided by: presented frames, which is
/// what the compositor and GPU work per, once there are enough of them to be
/// a rate; producer ticks otherwise (no Wayland layer, or a settled scene that
/// presents a handful of frames whose GPU cost does not scale with the cap).
fn gpu_frames(d: FrameCounts, min_frames: u64) -> u64 {
    if d.presents >= min_frames.max(1) {
        d.presents
    } else {
        d.ticks
    }
}

/// Whether presentation fell behind a scene that tried to run at `cap` for
/// `secs`. Only frames that carried a visible change count as demand, and
/// skipped swaps (nothing visible changed, covered output) count as served,
/// so a settled scene whose unchanged frames are never swapped is never
/// mistaken for a saturated GPU.
fn presentation_saturated(cap: f64, secs: f64, d: FrameCounts) -> bool {
    if d.presents == 0 || cap <= 0.0 || secs <= 0.0 {
        return false;
    }
    let need = cap * PRESENT_SATURATION * secs;
    d.ticks as f64 >= need && d.changes as f64 >= need && (d.resolved as f64) < need
}

/// Where a saturated presentation steps down to: the highest allowed level the
/// served rate reaches, and at least one level below the current one.
fn saturation_level(current: f64, served_fps: f64, top: f64) -> f64 {
    let index = LEVELS.iter().position(|l| *l >= current).unwrap_or(LEVELS.len() - 1);
    snap_level_for_top(served_fps, top).min(level_below(index, top))
}

/// Record whether the producer's `Rest` policy is clamping below its requested
/// governor ceiling. Any resting frame inside a governor period isolates that
/// period from EMA, cap, density, and disk-cache updates.
pub fn note_resting(resting: bool) {
    RESTING.store(resting, Ordering::Relaxed);
    if resting {
        RESTED_IN_PERIOD.store(true, Ordering::Relaxed);
    }
}

/// Consume whether any rest clamping occurred during the period that just ended.
fn take_rested_in_period() -> bool {
    let latched = RESTED_IN_PERIOD.swap(false, Ordering::Relaxed);
    latched || RESTING.load(Ordering::Relaxed)
}

/// Whether `level` is a clean divisor candidate for a display capped at `top`.
/// On 120 Hz displays, skip non-divisor 90 fps so steps stay 120 <-> 60 <-> 40
/// <-> 30 <-> 24 <-> 20 with zero 3:4 vsync judder. On 60 Hz displays, skip
/// non-divisor 40 fps (3:2 judder: frames alternate 1 and 2 refreshes), so
/// steps go 60 <-> 30 <-> 24 <-> 20 <-> 15. 24 stays: it is the cinema rate
/// old laptops hold, and it settles far below the GPU budget there.
fn level_allowed_for_top(level: f64, top: f64) -> bool {
    if level > top {
        return false;
    }
    if (top - 120.0).abs() < 1.5 && (level - 90.0).abs() < 0.5 {
        return false;
    }
    if (top - 60.0).abs() < 1.5 && (level - 40.0).abs() < 0.5 {
        return false;
    }
    true
}

/// The highest allowed level below `LEVELS[index]` for `top`, or the floor.
fn level_below(index: usize, top: f64) -> f64 {
    LEVELS[..index]
        .iter()
        .copied()
        .rev()
        .find(|l| level_allowed_for_top(*l, top))
        .unwrap_or(LEVELS[0])
}

/// Snap an arbitrary or recalled FPS ceiling to the highest allowed level at or
/// below it for `top`.
fn snap_level_for_top(fps: f64, top: f64) -> f64 {
    LEVELS
        .iter()
        .copied()
        .filter(|&l| l <= fps && level_allowed_for_top(l, top))
        .last()
        .unwrap_or(LEVELS[0])
}

/// The ceiling for the next period given the current one and what a frame
/// costs in process CPU time: one level up when the next level fits the
/// budget with margin, one level down when the current one exceeds it.
#[cfg(test)]
pub fn next_cap(current: f64, cost_us_per_frame: f64, budget: f64, top: f64) -> f64 {
    if cost_us_per_frame <= 0.0 {
        return current;
    }
    pick_level(current, affordable_fps(cost_us_per_frame, budget, None, 1.0), top)
}

/// Frame rates each budget allows; infinite when that resource is not measured.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affordable {
    pub cpu: f64,
    pub gpu: f64,
}

/// `gpu_per_fps` is the fraction of the GPU kept busy per frame per second.
pub fn affordable_fps(cpu_us_per_frame: f64, cpu_budget: f64, gpu_per_fps: Option<f64>, gpu_budget: f64) -> Affordable {
    Affordable {
        cpu: if cpu_us_per_frame > 0.0 { cpu_budget * 1_000_000.0 / cpu_us_per_frame } else { f64::INFINITY },
        gpu: match gpu_per_fps {
            Some(per_fps) if per_fps > 0.0 => gpu_budget / per_fps,
            _ => f64::INFINITY,
        },
    }
}

/// Effective GPU-affordable frame rate for `level`: levels `<= 60` use the full
/// GPU budget (preserving old-laptop 24/30/60 fps targets), while levels `> 60`
/// require the tighter `HIGH_FPS_GPU_BUDGET` ceiling so DVFS stays low-power.
#[inline]
fn gpu_affordable_for(level: f64, gpu: f64) -> f64 {
    if level > 60.0 {
        gpu * HIGH_FPS_GPU_SCALE
    } else {
        gpu
    }
}

/// Effective top FPS and whether density learning may auto-inflate when a
/// GPU-offloaded scene runs without a GPU busy meter.
#[inline]
fn unmetered_gpu_limits(top: f64, has_meter: bool, gpu_scene: bool) -> (f64, bool) {
    if !has_meter && gpu_scene {
        (top.min(60.0), true)
    } else {
        (top, false)
    }
}

/// Up to the highest level, no higher than `top`, that fits both budgets
/// with margin; one level down when the current one does not fit either, or
/// straight down to the highest level it affords when that is under half of
/// the current one (60 -> 15 in one period instead of five).
pub fn pick_level(current: f64, a: Affordable, top: f64) -> f64 {
    let index = LEVELS.iter().position(|l| *l >= current).unwrap_or(LEVELS.len() - 1);
    let level = LEVELS[index];
    if level > top {
        return top;
    }
    let afford = a.cpu.min(a.gpu);
    if index > 0 && afford < current * FAST_DOWN_SHARE {
        return LEVELS
            .iter()
            .copied()
            .filter(|l| *l <= afford && level_allowed_for_top(*l, top))
            .last()
            .unwrap_or(LEVELS[0]);
    }
    if !level_allowed_for_top(level, top) {
        if let Some(up) = LEVELS[index + 1..]
            .iter()
            .copied()
            .filter(|next| level_allowed_for_top(*next, top))
            .filter(|next| a.cpu >= next * UP_MARGIN && gpu_affordable_for(*next, a.gpu) >= next * UP_MARGIN_GPU)
            .last()
        {
            return up;
        }
        return level_below(index, top);
    }
    if index > 0 && a.cpu.min(gpu_affordable_for(level, a.gpu)) < level * DOWN_MARGIN {
        return level_below(index, top);
    }
    LEVELS[index + 1..]
        .iter()
        .copied()
        .filter(|next| level_allowed_for_top(*next, top))
        .filter(|next| a.cpu >= next * UP_MARGIN && gpu_affordable_for(*next, a.gpu) >= next * UP_MARGIN_GPU)
        .last()
        .unwrap_or(level)
}

/// The density this period argues for: finer by as many steps as the room
/// left at the display's rate pays for, coarser by as many as it lacks, and
/// one step coarser when the scene no longer holds that rate.
pub fn density_verdict(density: i32, cap: f64, top: f64, a: Affordable) -> i32 {
    if cap < top {
        return (density - 1).max(0);
    }
    let room = (a.cpu * DENSITY_SHARE).min(a.gpu * DENSITY_GPU_SHARE) / top / DENSITY_MARGIN;
    // Saturating: an unmeasured cost makes the room infinite.
    let steps = (room.ln() / DENSITY_COST.ln()).floor() as i32;
    density.saturating_add(steps).clamp(0, MAX_LEARNED_DENSITY)
}

/// Where the grid density a scene affords is kept between runs.
pub fn density_path(scene: &str) -> Option<PathBuf> {
    let name: String = scene.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    Some(cache_dir()?.join(format!("density-{name}")))
}

/// The density learned for a scene, 0 when nothing was. One learned under a
/// higher limit comes back at the limit.
pub fn recall_density(path: &Path) -> i32 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|d| *d >= 0)
        .map_or(0, |d| d.min(MAX_LEARNED_DENSITY))
}

/// How long the cursor must rest, with no sound, before a scene slows down.
pub const REST_AFTER: Duration = Duration::from_secs(8);
/// The ceiling of a scene at rest: slow drift stays gentle at 15 fps, cutting
/// compositor and GPU wakeups in half while still dividing 60 and 120 Hz evenly.
pub const REST_FPS: f64 = 15.0;
/// Rest ceiling when the cursor is over an app window and less than
/// `LOW_VIS_THRESHOLD` of the desktop shows (e.g., tiled desktop with small gaps).
pub const LOW_VIS_REST_FPS: f64 = 6.0;
pub const LOW_VIS_THRESHOLD: f64 = 0.20;
/// Ceiling under a `power-saver` / `low-power` platform power profile.
pub const POWER_SAVER_FPS: f64 = 15.0;
/// Ceiling when discharging with battery capacity below 20%.
pub const LOW_BATTERY_FPS: f64 = 12.0;
const LOW_BATTERY_PERCENT: f64 = 20.0;
const PROFILE_POLL: Duration = Duration::from_secs(30);
/// Sound below this level, on both bands, counts as silence.
const SILENCE: f32 = 0.03;

/// Slows a producer down while nothing it reacts to is happening.
pub struct Rest {
    fps: Option<f64>,
    low_vis_fps: Option<f64>,
    point: Option<(f32, f32)>,
    active: Instant,
    over_window: bool,
}
impl Rest {
    pub fn new() -> Self {
        let raw = std::env::var("TTFX_BG_REST_FPS")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("OMARCHY_AMBIENT_SETTING_REST_FPS")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        let (fps, low_vis_fps) = Self::parse_rest_fps(raw.as_deref());
        Self::with_low_vis(fps, low_vis_fps, Instant::now())
    }
    fn parse_rest_fps(raw: Option<&str>) -> (Option<f64>, Option<f64>) {
        match raw.map(str::trim) {
            Some("0" | "off") => (None, None),
            Some(v) => match v.parse::<f64>().ok().filter(|f| f.is_finite() && *f >= 1.0) {
                Some(custom) => (Some(custom), Some(custom)),
                None => (Some(REST_FPS), Some(LOW_VIS_REST_FPS)),
            },
            None => (Some(REST_FPS), Some(LOW_VIS_REST_FPS)),
        }
    }
    #[cfg(test)]
    fn with(fps: Option<f64>, now: Instant) -> Self {
        let low_vis = fps.map(|f| f.min(LOW_VIS_REST_FPS));
        Self::with_low_vis(fps, low_vis, now)
    }
    fn with_low_vis(fps: Option<f64>, low_vis_fps: Option<f64>, now: Instant) -> Self {
        Self { fps, low_vis_fps, point: None, active: now, over_window: false }
    }
    /// The ceiling for this frame: the rest rate while windows cover the
    /// background, while the cursor is over an application window (dropping
    /// further to `LOW_VIS_REST_FPS` when less than 20% of the background is
    /// unoccluded), or once the cursor and the sound have been still for
    /// `REST_AFTER`; `cap` otherwise. A fixed `cap` (a `fps=` setting) rests
    /// the same way.
    pub fn ceiling(
        &mut self,
        now: Instant,
        point: Option<(f32, f32)>,
        bass: f32,
        treble: f32,
        covered: bool,
        cursor_over_window: bool,
        cap: f64,
    ) -> f64 {
        let unoccluded = crate::occlusion::unoccluded_fraction();
        self.ceiling_with_visibility(now, point, bass, treble, covered, cursor_over_window, unoccluded, cap)
    }
    pub fn ceiling_with_visibility(
        &mut self,
        now: Instant,
        point: Option<(f32, f32)>,
        bass: f32,
        treble: f32,
        covered: bool,
        cursor_over_window: bool,
        unoccluded_fraction: f64,
        cap: f64,
    ) -> f64 {
        if point != self.point || bass > SILENCE || treble > SILENCE {
            self.point = point;
            // Moving inside an app window or music under it is the user's
            // work, not the desktop's: it does not wake the scene.
            if !cursor_over_window {
                self.active = now;
            }
        }
        if self.over_window && !cursor_over_window {
            // Back on the bare desktop: wake at once.
            self.active = now;
        }
        self.over_window = cursor_over_window;
        let effective = if cursor_over_window && unoccluded_fraction < LOW_VIS_THRESHOLD {
            match self.low_vis_fps {
                Some(low) => cap.min(low),
                None => cap,
            }
        } else {
            match self.fps {
                Some(rest) if covered || cursor_over_window || now.duration_since(self.active) >= REST_AFTER => cap.min(rest),
                _ => cap,
            }
        };
        note_resting(effective < cap);
        effective
    }
}

/// What the governor learns about the grid: where to keep it, and the
/// density the running scene was built with.
pub struct DensityLearning {
    pub path: PathBuf,
    pub density: i32,
}

/// How busy the GPU is, from the kernel or the vendor's library.
enum GpuMeter {
    /// Milliseconds the GPU spent idle (Intel RC6), summed over the sibling
    /// counters of one directory; busy = 1 - idle / elapsed.
    IdleResidency(Vec<PathBuf>),
    /// Instantaneous busy percentage (AMD), averaged over samples.
    BusyPercent(PathBuf),
    /// Monotonic nanoseconds the GPU spent busy (Apple AGX under Asahi,
    /// `busy_ns` in `agx_stats`); busy = delta / elapsed.
    BusyNs(PathBuf),
    /// NVIDIA utilisation from NVML, loaded at run time; averaged over samples.
    Nvml(nvml::Nvml),
}

impl GpuMeter {
    fn find(drm: &Path) -> Option<Self> {
        let mut cards: Vec<PathBuf> = std::fs::read_dir(drm)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("card") && !n.contains('-')))
            .collect();
        cards.sort();
        for card in cards {
            if let Some(files) = idle_residency_files(&card) {
                return Some(GpuMeter::IdleResidency(files));
            }
            let busy = card.join("device/gpu_busy_percent");
            if read_number(&busy).is_some() {
                return Some(GpuMeter::BusyPercent(busy));
            }
            let agx = card.join("device/agx_stats");
            if read_busy_ns(&agx).is_some() {
                return Some(GpuMeter::BusyNs(agx));
            }
        }
        None
    }

    /// Whether probing NVML is safe when no kernel DRM meter was found.
    /// Reading `device/uevent` never wakes a D3cold PCI GPU. On hybrid Optimus
    /// systems where an Intel/AMD iGPU card already exists, avoid probing NVML
    /// (which would wake the secondary dGPU) unless `TTFX_BG_ALLOW_NVML=1`.
    fn should_probe_nvml(drm: &Path, allow_env: bool) -> bool {
        if allow_env {
            return true;
        }
        let Ok(entries) = std::fs::read_dir(drm) else {
            return false;
        };
        let mut has_nvidia = false;
        let mut has_igpu = false;
        for entry in entries.flatten() {
            let path = entry.path();
            let is_card = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("card") && !n.contains('-'));
            if !is_card {
                continue;
            }
            let Ok(uevent) = std::fs::read_to_string(path.join("device/uevent")) else {
                continue;
            };
            for line in uevent.lines() {
                if let Some(driver) = line.trim().strip_prefix("DRIVER=") {
                    if driver == "nvidia" || driver.starts_with("nvidia") {
                        has_nvidia = true;
                    } else if matches!(driver, "i915" | "xe" | "amdgpu" | "radeon") {
                        has_igpu = true;
                    }
                }
            }
        }
        has_nvidia && !has_igpu
    }

    /// The kernel's meter when there is one, else NVML only when NVIDIA is the
    /// primary active GPU (never waking a D3cold secondary dGPU) or forced via
    /// `TTFX_BG_ALLOW_NVML=1`.
    fn find_any(drm: &Path) -> Option<Self> {
        Self::find(drm).or_else(|| {
            let allow_env = std::env::var("TTFX_BG_ALLOW_NVML").ok().as_deref() == Some("1");
            Self::should_probe_nvml(drm, allow_env)
                .then(nvml::Nvml::open)
                .flatten()
                .map(GpuMeter::Nvml)
        })
    }

    fn max_baseline(&self) -> f64 {
        match self {
            GpuMeter::IdleResidency(_) => MAX_IDLE_RESIDENCY_BASELINE,
            GpuMeter::BusyNs(_) | GpuMeter::BusyPercent(_) | GpuMeter::Nvml(_) => MAX_ACTIVE_GPU_BASELINE,
        }
    }

    fn describe(&self) -> String {
        match self {
            GpuMeter::IdleResidency(files) => describe_files(files),
            GpuMeter::BusyPercent(p) | GpuMeter::BusyNs(p) => p.display().to_string(),
            GpuMeter::Nvml(_) => "NVML".to_string(),
        }
    }
}

/// The idle-residency counters of a card: every readable one among
/// `IDLE_RESIDENCY_FILES` in the first of `IDLE_RESIDENCY_DIRS` that has any.
/// Directories are never mixed: `power/` repeats `gt/gt0/` and would count
/// the same idle time twice.
fn idle_residency_files(card: &Path) -> Option<Vec<PathBuf>> {
    IDLE_RESIDENCY_DIRS.iter().find_map(|dir| {
        let dir = card.join(dir);
        let files: Vec<PathBuf> = IDLE_RESIDENCY_FILES
            .iter()
            .map(|name| dir.join(name))
            .filter(|path| read_number(path).is_some())
            .collect();
        (!files.is_empty()).then_some(files)
    })
}

/// Total idle milliseconds over all counters; `None` if any one is unreadable,
/// so a partial sum never reads as a sudden burst of busy time.
fn read_idle_sum(files: &[PathBuf]) -> Option<f64> {
    files.iter().map(|path| read_number(path)).sum()
}

/// `dir/name` for one counter, `dir/{a,b}` for several in one directory.
fn describe_files(files: &[PathBuf]) -> String {
    match files {
        [] => String::new(),
        [one] => one.display().to_string(),
        [first, ..] => {
            let names: Vec<String> = files
                .iter()
                .map(|p| p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned()))
                .collect();
            match first.parent() {
                Some(dir) => format!("{}/{{{}}}", dir.display(), names.join(",")),
                None => names.join(","),
            }
        }
    }
}

/// `busy_ns` from an `agx_stats` file: `busy_ns <n>` (also `busy_ns: <n>` or
/// `busy_ns=<n>`) on its own line among other counters.
fn parse_busy_ns(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("busy_ns")?;
        let rest = rest.trim_start_matches(|c: char| c == ':' || c == '=' || c.is_whitespace());
        rest.split_whitespace().next()?.parse().ok()
    })
}

fn read_busy_ns(path: &Path) -> Option<u64> {
    parse_busy_ns(&std::fs::read_to_string(path).ok()?)
}

/// Busy fraction from two monotonic busy-nanosecond counters `elapsed_ns` apart.
fn busy_fraction_ns(start: u64, now: u64, elapsed_ns: f64) -> f64 {
    (now.saturating_sub(start) as f64 / elapsed_ns.max(1.0)).clamp(0.0, 1.0)
}

/// NVIDIA's management library, opened with `dlopen` so the binary never
/// links it: a machine without it (or without an NVIDIA GPU) just has no meter.
mod nvml {
    use std::ffi::{c_int, c_uint, c_void, CStr};

    #[repr(C)]
    struct Utilization {
        gpu: c_uint,
        memory: c_uint,
    }
    type Init = unsafe extern "C" fn() -> c_int;
    type HandleByIndex = unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_int;
    type GetUtilization = unsafe extern "C" fn(*mut c_void, *mut Utilization) -> c_int;
    type Shutdown = unsafe extern "C" fn() -> c_int;

    pub struct Nvml {
        library: *mut c_void,
        device: *mut c_void,
        utilization: GetUtilization,
        shutdown: Shutdown,
    }
    // NVML is thread-safe; the handle moves once, to the governor thread.
    unsafe impl Send for Nvml {}

    unsafe fn symbol<T: Copy>(library: *mut c_void, name: &CStr) -> Option<T> {
        let pointer = libc::dlsym(library, name.as_ptr());
        // SAFETY: T is a function pointer type of the same size as a pointer.
        (!pointer.is_null()).then(|| std::mem::transmute_copy::<*mut c_void, T>(&pointer))
    }

    impl Nvml {
        pub fn open() -> Option<Self> {
            unsafe {
                let library = libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
                if library.is_null() {
                    return None;
                }
                let loaded = (|| {
                    let init: Init = symbol(library, c"nvmlInit_v2")?;
                    let by_index: HandleByIndex = symbol(library, c"nvmlDeviceGetHandleByIndex_v2")?;
                    let utilization: GetUtilization = symbol(library, c"nvmlDeviceGetUtilizationRates")?;
                    let shutdown: Shutdown = symbol(library, c"nvmlShutdown")?;
                    if init() != 0 {
                        return None;
                    }
                    let mut device = std::ptr::null_mut();
                    if by_index(0, &mut device) != 0 || device.is_null() {
                        shutdown();
                        return None;
                    }
                    Some(Self { library, device, utilization, shutdown })
                })();
                if loaded.is_none() {
                    libc::dlclose(library);
                }
                loaded
            }
        }

        /// GPU utilisation over the driver's last sample period, 0..1.
        pub fn busy(&self) -> Option<f64> {
            let mut u = Utilization { gpu: 0, memory: 0 };
            let status = unsafe { (self.utilization)(self.device, &mut u) };
            (status == 0).then(|| (u.gpu.min(100) as f64) / 100.0)
        }
    }

    impl Drop for Nvml {
        fn drop(&mut self) {
            unsafe {
                (self.shutdown)();
                libc::dlclose(self.library);
            }
        }
    }
}

fn read_number(path: &Path) -> Option<f64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Subtract `baseline * GPU_BASELINE_SUBTRACT` from a whole-GPU busy fraction
/// so ambient desktop/compositor GPU load is not charged against the scene,
/// while always charging at least `MIN_ATTRIBUTED_GPU_SHARE` of the raw
/// fraction: a period that reads below the baseline is not a free scene, and
/// must not let the governor climb blindly to the top level.
fn subtract_gpu_baseline(raw_busy: f64, baseline: f64) -> f64 {
    (raw_busy - baseline * GPU_BASELINE_SUBTRACT)
        .max(raw_busy * MIN_ATTRIBUTED_GPU_SHARE)
        .clamp(0.0, 1.0)
}

/// What baseline calibration measured and kept.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Calibration {
    /// Raw busy fraction over the window; `None` when the meter gave no
    /// reading (an idle counter that has not advanced yet).
    raw: Option<f64>,
    /// Baseline kept: the raw fraction clamped to the meter's maximum.
    baseline: f64,
}

/// Busy fraction of the GPU over a period, sampled once a second.
struct GpuSampler {
    meter: GpuMeter,
    idle_start: f64,
    busy_ns_start: u64,
    since: Instant,
    busy_sum: f64,
    samples: u32,
    baseline: f64,
    /// Whether the idle counter has ever moved forward. Until it has, its
    /// readings prove nothing: a frozen counter would read as 100% busy.
    ever_advanced: bool,
    /// Periods of at least a second in a row the idle counter stood still.
    stalled: u32,
}

impl GpuSampler {
    fn new(meter: GpuMeter) -> Self {
        let idle_start = match &meter {
            GpuMeter::IdleResidency(files) => read_idle_sum(files).unwrap_or(0.0),
            _ => 0.0,
        };
        let busy_ns_start = match &meter {
            GpuMeter::BusyNs(p) => read_busy_ns(p).unwrap_or(0),
            _ => 0,
        };
        Self {
            meter,
            idle_start,
            busy_ns_start,
            since: Instant::now(),
            busy_sum: 0.0,
            samples: 0,
            baseline: 0.0,
            ever_advanced: false,
            stalled: 0,
        }
    }

    /// An idle counter that stood still for `IDLE_STALL_PERIODS` periods and
    /// never moved: no meter at all, rather than a GPU forever 100% busy.
    fn unproven(&self) -> bool {
        self.stalled >= IDLE_STALL_PERIODS && !self.ever_advanced
    }

    /// Measure the ambient system-wide GPU busy fraction over `window` before
    /// steady-state judging begins. The window is far shorter than a second,
    /// so an idle counter that does not move during it is not counted as
    /// stalled: it gets real periods to prove itself.
    fn calibrate_baseline(&mut self, window: Duration) -> Calibration {
        let _ = self.raw_take();
        if self.needs_periodic_sample() {
            let step = (window / 5).max(Duration::from_millis(20));
            for _ in 0..5 {
                std::thread::sleep(step);
                self.sample();
            }
        } else {
            std::thread::sleep(window);
        }
        let raw = self.raw_take();
        let baseline = raw.unwrap_or(0.0).clamp(0.0, self.meter.max_baseline());
        self.baseline = baseline;
        Calibration { raw, baseline }
    }

    /// Busy fraction from an idle-residency total `idle` read `elapsed_ms`
    /// after the previous one, rebasing on every read. A counter that went
    /// backwards (reset, wrap) or has never advanced gives no reading.
    fn idle_busy(&mut self, idle: f64, elapsed_ms: f64) -> Option<f64> {
        let delta = idle - self.idle_start;
        self.idle_start = idle;
        if delta < 0.0 {
            return None;
        }
        if delta > 0.0 {
            self.ever_advanced = true;
            self.stalled = 0;
        } else if elapsed_ms >= 1000.0 {
            self.stalled = self.stalled.saturating_add(1);
        }
        if !self.ever_advanced {
            return None;
        }
        Some((1.0 - delta / elapsed_ms.max(1.0)).clamp(0.0, 1.0))
    }

    fn needs_periodic_sample(&self) -> bool {
        matches!(self.meter, GpuMeter::BusyPercent(_) | GpuMeter::Nvml(_))
    }

    fn sample(&mut self) {
        let busy = match &self.meter {
            GpuMeter::BusyPercent(p) => read_number(p).map(|v| v / 100.0),
            GpuMeter::Nvml(n) => n.busy(),
            _ => None,
        };
        if let Some(v) = busy {
            self.busy_sum += v;
            self.samples += 1;
        }
    }

    /// Raw busy fraction since the last call, restarting the period.
    fn raw_take(&mut self) -> Option<f64> {
        let busy = match &self.meter {
            GpuMeter::IdleResidency(files) => {
                let idle = read_idle_sum(files)?;
                let elapsed_ms = self.since.elapsed().as_secs_f64() * 1000.0;
                self.idle_busy(idle, elapsed_ms)
            }
            GpuMeter::BusyNs(p) => {
                let busy_ns = read_busy_ns(p)?;
                let elapsed_ns = self.since.elapsed().as_secs_f64() * 1e9;
                let busy = busy_fraction_ns(self.busy_ns_start, busy_ns, elapsed_ns);
                self.busy_ns_start = busy_ns;
                Some(busy)
            }
            GpuMeter::BusyPercent(_) | GpuMeter::Nvml(_) => (self.samples > 0).then(|| self.busy_sum / self.samples as f64),
        };
        self.since = Instant::now();
        self.busy_sum = 0.0;
        self.samples = 0;
        busy
    }

    /// Busy fraction attributed to the scene (baseline-subtracted) since the
    /// last call, restarting the period.
    fn take(&mut self) -> Option<f64> {
        self.raw_take().map(|raw| subtract_gpu_baseline(raw, self.baseline))
    }
}

fn budget_from_env(key: &str, default: f64) -> f64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|b| b.is_finite() && *b > 0.0 && *b <= 1.0)
        .unwrap_or(default)
}

fn process_cpu_us() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}

fn cache_dir() -> Option<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(cache.join("omarchy-ttfx-layer"))
}

/// While this file exists, running scenes draw their frame rate.
pub fn counter_flag() -> Option<PathBuf> {
    Some(cache_dir()?.join("show-fps"))
}

/// True when the machine has a mains supply and none of them is online. A
/// desktop has none, so it never counts as on battery.
fn on_battery(supplies: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(supplies) else {
        return false;
    };
    let mut mains = false;
    for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
        if std::fs::read_to_string(path.join("type")).is_ok_and(|t| t.trim() == "Mains") {
            if read_number(&path.join("online")) == Some(1.0) {
                return false;
            }
            mains = true;
        }
    }
    mains
}

/// True when any battery is discharging below `LOW_BATTERY_PERCENT`%.
fn low_battery(supplies: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(supplies) else {
        return false;
    };
    for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
        let is_bat = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("BAT"))
            || std::fs::read_to_string(path.join("type")).is_ok_and(|t| t.trim() == "Battery");
        if !is_bat {
            continue;
        }
        let discharging = std::fs::read_to_string(path.join("status"))
            .is_ok_and(|s| s.trim().eq_ignore_ascii_case("Discharging"));
        if discharging && read_number(&path.join("capacity")).is_some_and(|c| c < LOW_BATTERY_PERCENT) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PowerProfile {
    PowerSaver,
    Normal,
}

fn parse_power_profile(text: &str) -> PowerProfile {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("low-power") || trimmed.eq_ignore_ascii_case("power-saver") {
        PowerProfile::PowerSaver
    } else {
        PowerProfile::Normal
    }
}

/// `busctl get-property` prints a string property as `s "power-saver"`.
fn parse_busctl_profile(text: &str) -> Option<PowerProfile> {
    let value = text.trim().strip_prefix("s ")?.trim().strip_prefix('"')?.strip_suffix('"')?;
    Some(parse_power_profile(value))
}

/// Reads the system power profile with zero forks via ACPI `platform_profile`,
/// falling back at most once every `PROFILE_POLL` to the daemon's D-Bus
/// property through `busctl` (a few milliseconds), and to `powerprofilesctl
/// get` (a Python start, ~0.2 s of CPU on an Ivy Bridge) only without it.
struct PowerProfileReader {
    last_cmd: Option<Instant>,
    cached: PowerProfile,
    cmd_missing: bool,
    busctl_missing: bool,
}

impl PowerProfileReader {
    fn new() -> Self {
        Self { last_cmd: None, cached: PowerProfile::Normal, cmd_missing: false, busctl_missing: false }
    }

    fn read(&mut self) -> PowerProfile {
        if let Ok(text) = std::fs::read_to_string("/sys/firmware/acpi/platform_profile") {
            let profile = parse_power_profile(&text);
            self.cached = profile;
            return profile;
        }
        if self.cmd_missing {
            return PowerProfile::Normal;
        }
        if self.last_cmd.is_some_and(|t| t.elapsed() < PROFILE_POLL) {
            return self.cached;
        }
        self.last_cmd = Some(Instant::now());
        if !self.busctl_missing {
            match std::process::Command::new("busctl")
                .args([
                    "--system",
                    "get-property",
                    "net.hadess.PowerProfiles",
                    "/net/hadess/PowerProfiles",
                    "net.hadess.PowerProfiles",
                    "ActiveProfile",
                ])
                .stderr(std::process::Stdio::null())
                .output()
            {
                Ok(out) if out.status.success() => {
                    if let Some(profile) = parse_busctl_profile(&String::from_utf8_lossy(&out.stdout)) {
                        self.cached = profile;
                        return profile;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.busctl_missing = true,
                _ => {}
            }
        }
        match std::process::Command::new("powerprofilesctl")
            .arg("get")
            .stderr(std::process::Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => {
                self.cached = parse_power_profile(&String::from_utf8_lossy(&out.stdout));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.cmd_missing = true;
                self.cached = PowerProfile::Normal;
            }
            _ => {
                self.cached = PowerProfile::Normal;
            }
        }
        self.cached
    }
}

/// Power-driven FPS ceiling, if battery or power-saver mode restricts it.
fn power_ceiling(supplies: &Path, profile: PowerProfile, hold_battery: bool) -> Option<(f64, &'static str)> {
    if hold_battery && low_battery(supplies) {
        return Some((LOW_BATTERY_FPS, "low battery"));
    }
    if profile == PowerProfile::PowerSaver {
        return Some((POWER_SAVER_FPS, "power-saver"));
    }
    if hold_battery && on_battery(supplies) {
        return Some((BATTERY_FPS, "battery"));
    }
    None
}

/// Whether the battery holds the scene at the lowest level: always on battery,
/// unless the user chose to keep the charger's pace (`TTFX_BG_ON_BATTERY=full`).
fn battery_holds_env() -> bool {
    battery_holds(std::env::var("TTFX_BG_ON_BATTERY").ok().as_deref())
}

fn battery_holds(choice: Option<&str>) -> bool {
    choice.map(str::trim) != Some("full")
}

/// A chosen limit gives way to the power ceiling while on battery or power-saver.
fn hold_battery_floor(fps: f64, monitor: Option<String>) {
    std::thread::Builder::new()
        .name("ttfx-fps-power".into())
        .spawn(move || {
            crate::occlusion::set_current(monitor);
            let never_stop = std::sync::atomic::AtomicBool::new(false);
            let mut profiles = PowerProfileReader::new();
            loop {
                if crate::occlusion::hidden() {
                    crate::occlusion::wait_while_hidden(&never_stop);
                }
                let profile = profiles.read();
                let limit = power_ceiling(Path::new(POWER_SUPPLIES), profile, battery_holds_env());
                set_cap(limit.map_or(fps, |(l, _)| fps.min(l)));
                std::thread::sleep(PERIOD);
            }
        })
        .expect("spawn fps power watch");
}

/// Where the ceiling of a scene is kept between runs.
pub fn memory_path(scene: &str) -> Option<PathBuf> {
    let name: String = scene.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    Some(cache_dir()?.join(format!("fps-{name}")))
}

/// A remembered ceiling, ignoring anything that is not one of the levels.
fn recall(path: &Path) -> Option<f64> {
    read_number(path).filter(|fps| LEVELS.contains(fps))
}

fn remember(path: &Path, fps: f64) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, format!("{fps:.0}\n"));
}

/// Apply the mode; in `Auto` this spawns the measuring thread. `log` receives
/// one line per ceiling change.
pub fn start(mode: Mode, log: impl Fn(String) + Send + 'static) {
    start_remembering(mode, None, 1.0, DEFAULT_TOP, None, log)
}

/// `start`, beginning from the ceiling kept in `memory` and updating it.
/// `work` is how many times more cells than usual each frame carries; `top`
/// is the highest level, from the display's refresh rate. With `density`,
/// the governor also learns the grid the scene affords.
pub fn start_remembering(
    mode: Mode,
    memory: Option<PathBuf>,
    work: f64,
    top: f64,
    density: Option<DensityLearning>,
    log: impl Fn(String) + Send + 'static,
) {
    let monitor = crate::occlusion::current_monitor();
    match mode {
        Mode::Unlimited => CAP_MILLI.store(0, Ordering::Relaxed),
        Mode::Fixed(fps) => {
            set_cap(fps);
            if fps > LOW_BATTERY_FPS {
                hold_battery_floor(fps, monitor);
            }
        }
        Mode::Auto => {
            let supplies = Path::new(POWER_SUPPLIES);
            let mut profiles = PowerProfileReader::new();
            let mut power_limit = power_ceiling(supplies, profiles.read(), battery_holds_env());
            let had_memory = memory.as_deref().and_then(recall).is_some();
            let budget = budget_from_env("TTFX_BG_CPU_BUDGET", (DEFAULT_BUDGET * work.max(1.0)).min(MAX_BUDGET));
            let gpu_budget = budget_from_env("TTFX_BG_GPU_BUDGET", DEFAULT_GPU_BUDGET);
            let meter = GpuMeter::find_any(Path::new("/sys/class/drm"));
            let (initial_top, _) = unmetered_gpu_limits(top, meter.is_some(), gpu_scene_active());
            let remembered = move |memory: &Option<PathBuf>, cap_top: f64| {
                snap_level_for_top(memory.as_deref().and_then(recall).unwrap_or(AUTO_START_FPS).min(cap_top), cap_top)
            };
            let first = match power_limit {
                Some((limit, _)) => limit.min(initial_top),
                None => remembered(&memory, initial_top),
            };
            set_cap(first);
            log(format!(
                "fps governor: auto up to {top} fps, budget {:.1}% of one core{}, starting at {first} fps{}",
                budget * 100.0,
                meter.as_ref().map_or(String::new(), |m| format!(" and {:.0}% of the GPU ({})", gpu_budget * 100.0, m.describe())),
                density.as_ref().map_or(String::new(), |d| format!(", grid auto{:+}", d.density)),
            ));
            std::thread::Builder::new()
                .name("ttfx-fps-gov".into())
                .spawn(move || {
                    crate::occlusion::set_current(monitor);
                    let never_stop = std::sync::atomic::AtomicBool::new(false);
                    let mut gpu = meter.map(GpuSampler::new);
                    if let Some(g) = gpu.as_mut() {
                        let cal = g.calibrate_baseline(GPU_BASELINE_WINDOW);
                        match cal.raw {
                            None => log(format!(
                                "fps governor: no GPU baseline reading ({} has not advanced yet), baseline 0%",
                                g.meter.describe()
                            )),
                            Some(raw) if raw > cal.baseline + 1e-9 => log(format!(
                                "fps governor: calibration read {:.1}% GPU busy, above the {:.0}% ambient cap (start-up or outgoing scene); baseline {:.1}% (subtracting {:.1}%)",
                                raw * 100.0,
                                g.meter.max_baseline() * 100.0,
                                cal.baseline * 100.0,
                                cal.baseline * GPU_BASELINE_SUBTRACT * 100.0
                            )),
                            Some(_) if cal.baseline >= 0.01 => log(format!(
                                "fps governor: calibrated GPU baseline {:.1}% (subtracting {:.1}%)",
                                cal.baseline * 100.0,
                                cal.baseline * GPU_BASELINE_SUBTRACT * 100.0
                            )),
                            Some(_) => {}
                        }
                    }
                    let _ = take_rested_in_period();
                    let mut last_cpu = process_cpu_us();
                    let mut last_frames = FrameCounts::now();
                    let mut periods = 0u32;
                    // Every start on mains gets the fast check; it only ever
                    // steps down, so a remembered ceiling loses nothing by it.
                    let mut cold_start_pending = power_limit.is_none();
                    // A remembered ceiling the fast check had to lower is stale:
                    // the first steady period that holds writes the new one.
                    let mut memory_stale = false;
                    let mut cpu_ema: Option<f64> = None;
                    let mut gpu_ema: Option<f64> = None;
                    let mut up_streak = 0u32;
                    // Periods in a row presentation fell behind, and the level
                    // it saturated at with the periods its hold has left.
                    let mut saturated_streak = 0u32;
                    let mut saturation_hold: Option<(f64, u32)> = None;
                    // Each period's density verdict, while they all point the same way.
                    let mut verdicts: Vec<i32> = Vec::new();
                    let mut learned = false;
                    let ema = |prev: Option<f64>, sample: f64| prev.map_or(sample, |p| p + EMA_ALPHA * (sample - p));
                    loop {
                        if crate::occlusion::hidden() {
                            crate::occlusion::wait_while_hidden(&never_stop);
                            let _ = take_rested_in_period();
                            last_cpu = process_cpu_us();
                            last_frames = FrameCounts::now();
                            saturated_streak = 0;
                            if let Some(g) = gpu.as_mut() {
                                let _ = g.take();
                            }
                            continue;
                        }
                        let sleep_period = if cold_start_pending { COLD_START_PERIOD } else { PERIOD };
                        if gpu.as_ref().is_some_and(GpuSampler::needs_periodic_sample) {
                            for _ in 0..sleep_period.as_secs().max(1) {
                                std::thread::sleep(Duration::from_secs(1));
                                if crate::occlusion::hidden() {
                                    break;
                                }
                                if let Some(g) = gpu.as_mut() {
                                    g.sample();
                                }
                            }
                            if crate::occlusion::hidden() {
                                continue;
                            }
                        } else {
                            std::thread::sleep(sleep_period);
                            if crate::occlusion::hidden() {
                                continue;
                            }
                        }
                        let cpu = process_cpu_us();
                        let now_frames = FrameCounts::now();
                        let frames = now_frames.since(last_frames);
                        let (d_cpu, d_ticks) = (cpu.saturating_sub(last_cpu), frames.ticks);
                        last_cpu = cpu;
                        last_frames = now_frames;
                        let gpu_busy = gpu.as_mut().and_then(GpuSampler::take);
                        if let Some(g) = gpu.as_ref().filter(|g| g.unproven()) {
                            // Frozen since start: no meter, so the unmetered
                            // limits apply instead of a GPU forever 100% busy.
                            log(format!(
                                "fps governor: {} never advanced in {IDLE_STALL_PERIODS} periods, dropping the GPU meter",
                                g.meter.describe()
                            ));
                            gpu = None;
                            gpu_ema = None;
                        }
                        let rested = take_rested_in_period();
                        let next_power = power_ceiling(supplies, profiles.read(), battery_holds_env());
                        let (effective_top, lock_density_zero) = unmetered_gpu_limits(top, gpu.is_some(), gpu_scene_active());
                        if next_power != power_limit {
                            power_limit = next_power;
                            cold_start_pending = false;
                            let (cap, label) = match power_limit {
                                Some((limit, reason)) => (limit.min(effective_top), reason),
                                None => (remembered(&memory, effective_top), "mains"),
                            };
                            up_streak = 0;
                            saturated_streak = 0;
                            set_cap(cap);
                            log(format!("fps governor: {label} power, {cap} fps"));
                        }
                        if power_limit.is_some() {
                            continue;
                        }
                        // Producer rested below its governor ceiling during this
                        // period: discard measurements so resting at 15/6 fps
                        // never poisons EMAs, cap, density, or disk caches.
                        if rested {
                            up_streak = 0;
                            saturated_streak = 0;
                            continue;
                        }
                        let secs = sleep_period.as_secs_f64();
                        if cold_start_pending {
                            cold_start_pending = false;
                            periods = WARMUP_PERIODS;
                            let min_ticks = (MIN_TICKS_PER_PERIOD * sleep_period.as_secs() / PERIOD.as_secs()).max(12);
                            if d_ticks < min_ticks {
                                continue;
                            }
                            let gpu_fps = gpu_frames(frames, min_ticks) as f64 / secs;
                            let raw_cpu = d_cpu as f64 / d_ticks as f64;
                            let raw_gpu = gpu_busy.map(|b| b / gpu_fps);
                            let affordable = affordable_fps(raw_cpu, budget, raw_gpu, gpu_budget);
                            let current = cap().unwrap_or(AUTO_START_FPS.min(effective_top));
                            let next = pick_level(current, affordable, effective_top);
                            if next < current {
                                up_streak = 0;
                                memory_stale = had_memory;
                                set_cap(next);
                                log(format!(
                                    "fps governor: cold-start {current:.0} -> {next:.0} fps ({raw_cpu:.0} us/frame, {:.1}% cpu{} over {d_ticks} frames; affordable cpu {:.0} gpu {:.0})",
                                    d_cpu as f64 / sleep_period.as_micros() as f64 * 100.0,
                                    gpu_busy.map_or(String::new(), |b| format!(", gpu {:.0}% busy", b * 100.0)),
                                    affordable.cpu,
                                    affordable.gpu,
                                ));
                            } else if next > current && !had_memory {
                                // A cold start with no memory may begin its climb;
                                // a remembered ceiling is never raised early.
                                up_streak = 1;
                            }
                            continue;
                        }
                        periods += 1;
                        // Paused (covered, locked, screen off) or still warming up: no data.
                        if periods <= WARMUP_PERIODS || d_ticks < MIN_TICKS_PER_PERIOD {
                            saturated_streak = 0;
                            continue;
                        }
                        let gpu_fps = gpu_frames(frames, MIN_TICKS_PER_PERIOD) as f64 / secs;
                        let cpu_cost = ema(cpu_ema, d_cpu as f64 / d_ticks as f64);
                        cpu_ema = Some(cpu_cost);
                        if let Some(busy) = gpu_busy {
                            gpu_ema = Some(ema(gpu_ema, busy / gpu_fps));
                        }
                        let affordable = affordable_fps(cpu_cost, budget, gpu_ema, gpu_budget);
                        let current = cap().unwrap_or(AUTO_START_FPS.min(effective_top));
                        let mut next = pick_level(current, affordable, effective_top);
                        // Presentation: a scene changing at the ceiling whose
                        // frames the compositor cannot take as fast.
                        let served_fps = frames.resolved as f64 / secs;
                        let saturated = presentation_saturated(current, secs, frames);
                        saturated_streak = if saturated { saturated_streak + 1 } else { 0 };
                        saturation_hold = saturation_hold.and_then(|(level, left)| (left > 1).then(|| (level, left - 1)));
                        let mut saturation_note = String::new();
                        if saturated_streak >= SATURATION_PERIODS {
                            saturated_streak = 0;
                            let target = saturation_level(current, served_fps, effective_top);
                            if target < next {
                                next = target;
                            }
                            saturation_hold = Some((current, SATURATION_HOLD_PERIODS));
                            saturation_note = format!(
                                ", presentation saturated: {:.0} presented / {:.0} changed fps",
                                frames.presents as f64 / secs,
                                frames.changes as f64 / secs,
                            );
                        }
                        let climb_blocked = saturated || saturation_hold.is_some_and(|(level, _)| next >= level);
                        if next > current {
                            up_streak += 1;
                            if climb_blocked {
                                up_streak = 0;
                                next = current;
                            } else if up_streak < UP_PERIODS {
                                next = current;
                            }
                        } else {
                            up_streak = 0;
                        }
                        if (next - current).abs() >= 0.5 {
                            up_streak = 0;
                            memory_stale = false;
                            set_cap(next);
                            if let Some(path) = memory.as_deref() {
                                remember(path, next);
                            }
                            log(format!(
                                "fps governor: {current:.0} -> {next:.0} fps ({cpu_cost:.0} us/frame, {:.1}% cpu{} over {d_ticks} frames; affordable cpu {:.0} gpu {:.0}{saturation_note})",
                                d_cpu as f64 / sleep_period.as_micros() as f64 * 100.0,
                                gpu_busy.map_or(String::new(), |b| format!(", gpu {:.0}% busy", b * 100.0)),
                                affordable.cpu,
                                affordable.gpu,
                            ));
                        } else if std::mem::take(&mut memory_stale) {
                            if let Some(path) = memory.as_deref() {
                                remember(path, current);
                            }
                        }
                        // Once per run: a scene on its way up or down has not settled yet.
                        if let Some(d) = density.as_ref().filter(|_| !learned) {
                            let verdict = if lock_density_zero {
                                0
                            } else {
                                density_verdict(d.density, next, effective_top, affordable)
                            };
                            if verdict == d.density || verdicts.last().is_some_and(|v| (*v > d.density) != (verdict > d.density)) {
                                verdicts.clear();
                            }
                            if verdict != d.density {
                                verdicts.push(verdict);
                            }
                            if verdicts.len() as u32 >= DENSITY_PERIODS {
                                // The most cautious of the verdicts.
                                let target = if verdict > d.density {
                                    *verdicts.iter().min().unwrap()
                                } else {
                                    *verdicts.iter().max().unwrap()
                                };
                                learned = true;
                                if let Some(dir) = d.path.parent() {
                                    let _ = std::fs::create_dir_all(dir);
                                }
                                let _ = std::fs::write(&d.path, format!("{target}\n"));
                                log(format!(
                                    "fps governor: grid auto{:+} -> auto{target:+} from the next start (affordable cpu {:.0} gpu {:.0} at {next:.0} fps)",
                                    d.density, affordable.cpu, affordable.gpu,
                                ));
                            }
                        }
                    }
                })
                .expect("spawn fps governor");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_parse() {
        assert_eq!(parse_mode(None), Mode::Unlimited);
        assert_eq!(parse_mode(Some("auto")), Mode::Auto);
        assert_eq!(parse_mode(Some(" AUTO ")), Mode::Auto);
        assert_eq!(parse_mode(Some("24")), Mode::Fixed(24.0));
        assert_eq!(parse_mode(Some("0")), Mode::Unlimited);
        assert_eq!(parse_mode(Some("nope")), Mode::Unlimited);
        assert_eq!(parse_mode(Some("1000")), Mode::Fixed(240.0));
    }

    #[test]
    fn only_an_offline_charger_means_battery() {
        let dir = std::env::temp_dir().join(format!("ttfx-power-{}", std::process::id()));
        let supply = |name: &str, kind: &str, online: &str| {
            let path = dir.join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("type"), kind).unwrap();
            std::fs::write(path.join("online"), online).unwrap();
        };
        assert!(!on_battery(&dir), "no supplies directory");
        supply("usb", "USB", "1");
        std::fs::create_dir_all(dir.join("bat")).unwrap();
        std::fs::write(dir.join("bat/type"), "Battery\n").unwrap();
        assert!(!on_battery(&dir), "a desktop has no mains supply");
        supply("ac", "Mains", "0\n");
        assert!(on_battery(&dir));
        supply("ac", "Mains", "1\n");
        assert!(!on_battery(&dir));
        for name in ["usb", "bat", "ac"] {
            let _ = std::fs::remove_file(dir.join(name).join("type"));
            let _ = std::fs::remove_file(dir.join(name).join("online"));
            std::fs::remove_dir(dir.join(name)).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn only_full_keeps_the_pace_on_battery() {
        assert!(battery_holds(None));
        assert!(battery_holds(Some("20fps")));
        assert!(battery_holds(Some("off")));
        assert!(!battery_holds(Some("full")));
        assert!(!battery_holds(Some("full\n")));
    }

    #[test]
    fn a_ceiling_survives_between_runs_only_when_it_is_a_level() {
        let dir = std::env::temp_dir().join(format!("ttfx-fps-memory-{}", std::process::id()));
        let path = dir.join("nested").join("fps-neon-city");
        assert_eq!(recall(&path), None);
        remember(&path, 60.0);
        assert_eq!(recall(&path), Some(60.0));
        remember(&path, 15.0);
        assert_eq!(recall(&path), Some(15.0), "the 15 fps floor is a level");
        std::fs::write(&path, "57\n").unwrap();
        assert_eq!(recall(&path), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_old_machine_holds_24() {
        // mbp-intel: 2.4 to 3.3 ms of process CPU per frame with the 8% budget
        // sits between 24 * 0.9 = 21.6 fps and 30 * 1.15 = 34.5 fps.
        for cost in [2400.0, 2700.0, 3000.0, 3300.0] {
            assert_eq!(next_cap(24.0, cost, 0.08, 60.0), 24.0, "{cost}");
        }
    }

    #[test]
    fn a_heavy_effect_steps_down_one_level() {
        assert_eq!(next_cap(24.0, 4000.0, 0.08, 60.0), 20.0);
        // 5 fps affordable is under half of 20: straight to the 15 fps floor, and no lower.
        assert_eq!(next_cap(20.0, 10_000.0, 0.05, 60.0), 15.0);
        assert_eq!(next_cap(15.0, 10_000.0, 0.05, 60.0), 15.0);
    }

    #[test]
    fn a_fast_machine_climbs_to_the_display_rate_and_no_further() {
        // 400 us per frame within 5% affords 125 fps: 90 fits with 1.15 margin on 144 Hz, 120 does not.
        assert_eq!(next_cap(24.0, 400.0, 0.05, 60.0), 60.0);
        assert_eq!(next_cap(24.0, 400.0, 0.05, 144.0), 90.0);
        // On 120 Hz, 90 is skipped (not a clean divisor of 120), so 125 affordable holds 60 until 138.
        assert_eq!(next_cap(24.0, 400.0, 0.05, 120.0), 60.0);
        assert_eq!(next_cap(AUTO_START_FPS, 100.0, 0.35, 120.0), 120.0);
        assert_eq!(next_cap(AUTO_START_FPS, 100.0, 0.35, 144.0), 144.0);
        // A ceiling above the display comes down to it.
        assert_eq!(next_cap(120.0, 100.0, 0.35, 60.0), 60.0);
    }

    #[test]
    fn divisor_levels_skip_90_on_120hz_displays() {
        let a_mid = Affordable { cpu: 115.0, gpu: f64::INFINITY };
        // Climbing from 60 on 120 Hz skips 90 (needs 120 * 1.15 = 138 to reach 120).
        assert_eq!(pick_level(60.0, a_mid, 120.0), 60.0);
        assert_eq!(pick_level(60.0, Affordable { cpu: 140.0, gpu: f64::INFINITY }, 120.0), 120.0);
        // Stepping down from 120 on 120 Hz lands directly on 60 (never 90).
        assert_eq!(pick_level(120.0, Affordable { cpu: 100.0, gpu: f64::INFINITY }, 120.0), 60.0);
        // A legacy cached 90 on 120 Hz snaps cleanly to 60 (or climbs to 120).
        assert_eq!(snap_level_for_top(90.0, 120.0), 60.0);
        assert_eq!(pick_level(90.0, a_mid, 120.0), 60.0);
        assert_eq!(pick_level(90.0, Affordable { cpu: 140.0, gpu: f64::INFINITY }, 120.0), 120.0);
        // 144 Hz still allows 90.
        assert_eq!(pick_level(60.0, a_mid, 144.0), 90.0);
    }

    #[test]
    fn the_top_level_follows_the_refresh_rate() {
        assert_eq!(top_level(None), 60.0);
        assert_eq!(top_level(Some(59.972)), 60.0);
        assert_eq!(top_level(Some(60.0)), 60.0);
        assert_eq!(top_level(Some(75.0)), 60.0);
        assert_eq!(top_level(Some(120.0)), 120.0);
        assert_eq!(top_level(Some(143.9)), 144.0);
        assert_eq!(top_level(Some(240.0)), 144.0);
        assert_eq!(top_level(Some(0.0)), 60.0);
    }

    #[test]
    fn the_balanced_budget_still_holds_an_old_laptop_near_24() {
        // mbp-intel: ~2 ms CPU per frame, ~0.96% GPU busy per fps. The GPU decides.
        let a = affordable_fps(2000.0, DEFAULT_BUDGET, Some(0.0096), DEFAULT_GPU_BUDGET);
        assert_eq!(pick_level(24.0, a, 60.0), 24.0);
        assert_eq!(density_verdict(0, 24.0, 60.0, a), 0);
    }

    #[test]
    fn room_at_the_display_rate_buys_finer_grids() {
        let cpu = |fps: f64| Affordable { cpu: fps, gpu: f64::INFINITY };
        // A grid gets 0.3 of the budget: at 60 fps with DENSITY_COST = 1.7,
        // one step needs 60 x 1.15 x 1.7 / 0.3 = 391 affordable, two need 665.
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(380.0)), 0);
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(400.0)), 1);
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(670.0)), 2);
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(100_000.0)), MAX_LEARNED_DENSITY);
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(f64::INFINITY)), MAX_LEARNED_DENSITY);
        assert_eq!(density_verdict(1, 60.0, 60.0, cpu(400.0)), 2, "counts from the grid it runs");
        // A grid that costs more than its share comes back down, even at the display's rate.
        assert_eq!(density_verdict(2, 60.0, 60.0, cpu(200.0)), 1);
        assert_eq!(density_verdict(2, 60.0, 60.0, cpu(100.0)), 0);
        assert_eq!(density_verdict(1, 60.0, 60.0, cpu(300.0)), 1, "holds between the two thresholds");
        // At 120 Hz, 202 affordable fps does not sacrifice 120 Hz for a finer grid.
        assert_eq!(density_verdict(0, 120.0, 120.0, cpu(202.0)), 0);
        // Below the display's rate the grid gives way first, down to auto.
        assert_eq!(density_verdict(2, 40.0, 60.0, cpu(50.0)), 1);
        assert_eq!(density_verdict(0, 40.0, 60.0, cpu(50.0)), 0);
        // A GPU without room holds the grid.
        assert_eq!(density_verdict(0, 60.0, 60.0, Affordable { cpu: 1000.0, gpu: 70.0 }), 0);
    }

    #[test]
    fn a_learned_density_survives_between_runs_only_in_range() {
        let dir = std::env::temp_dir().join(format!("ttfx-density-memory-{}", std::process::id()));
        let path = dir.join("density-neon-city");
        assert_eq!(recall_density(&path), 0);
        std::fs::create_dir_all(&dir).unwrap();
        for (text, want) in [("2\n", 2), ("1", 1), ("4", 2), ("-1", 0), ("x", 0)] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(recall_density(&path), want, "{text:?}");
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_scene_at_rest_slows_down_and_wakes_on_the_cursor_or_a_note() {
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        let mut rest = Rest::with(Some(30.0), t0);
        let here = Some((0.5, 0.5));
        assert_eq!(rest.ceiling(at(0.0), here, 0.0, 0.0, false, false, 60.0), 60.0);
        assert_eq!(rest.ceiling(at(7.9), here, 0.0, 0.0, false, false, 60.0), 60.0);
        assert_eq!(rest.ceiling(at(8.1), here, 0.0, 0.0, false, false, 60.0), 30.0);
        assert_eq!(rest.ceiling(at(8.2), here, 0.0, 0.0, false, false, 24.0), 24.0, "never above the governor");
        assert_eq!(rest.ceiling(at(9.0), Some((0.6, 0.5)), 0.0, 0.0, false, false, 60.0), 60.0, "the cursor wakes it");
        assert_eq!(rest.ceiling(at(17.5), Some((0.6, 0.5)), 0.0, 0.0, false, false, 60.0), 30.0);
        assert_eq!(rest.ceiling(at(18.0), Some((0.6, 0.5)), 0.2, 0.0, false, false, 60.0), 60.0, "music wakes it");
        assert_eq!(rest.ceiling(at(25.0), Some((0.6, 0.5)), 0.01, 0.02, false, false, 60.0), 60.0);
        assert_eq!(rest.ceiling(at(26.5), Some((0.6, 0.5)), 0.01, 0.02, false, false, 60.0), 30.0, "hiss is silence");
        assert_eq!(rest.ceiling(at(27.0), None, 0.0, 0.0, false, false, 60.0), 60.0, "leaving the screen is a move");
        assert_eq!(rest.ceiling(at(27.1), Some((0.2, 0.2)), 0.5, 0.0, true, false, 60.0), 30.0, "windows cover it, cursor or not");
        assert_eq!(rest.ceiling(at(27.2), Some((0.3, 0.2)), 0.0, 0.0, false, false, 60.0), 60.0, "the desktop shows again");
        let mut off = Rest::with(None, t0);
        assert_eq!(off.ceiling(at(100.0), here, 0.0, 0.0, false, false, 60.0), 60.0);
        assert_eq!(off.ceiling(at(100.1), here, 0.0, 0.0, true, true, 60.0), 60.0, "TTFX_BG_REST_FPS=0 never rests");
    }

    #[test]
    fn working_inside_a_window_rests_and_the_bare_desktop_wakes_at_once() {
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        let mut rest = Rest::with(Some(REST_FPS), t0);
        // Typing, scrolling or dragging in an app: the cursor moves over a
        // window and music plays, yet the scene rests, even under fps=120.
        assert_eq!(rest.ceiling(at(0.0), Some((0.5, 0.5)), 0.0, 0.0, false, true, 120.0), REST_FPS);
        assert_eq!(rest.ceiling(at(0.1), Some((0.55, 0.5)), 0.0, 0.0, false, true, 120.0), REST_FPS);
        assert_eq!(rest.ceiling(at(0.2), Some((0.6, 0.52)), 0.6, 0.4, false, true, 120.0), REST_FPS);
        assert_eq!(rest.ceiling(at(20.0), Some((0.6, 0.52)), 0.0, 0.0, false, true, 120.0), REST_FPS);
        // The cursor reaches bare desktop: the full cap at once, even after a long rest.
        assert_eq!(rest.ceiling(at(20.1), Some((0.9, 0.1)), 0.0, 0.0, false, false, 120.0), 120.0);
        assert_eq!(rest.ceiling(at(27.0), Some((0.9, 0.1)), 0.0, 0.0, false, false, 120.0), 120.0);
        assert_eq!(rest.ceiling(at(28.2), Some((0.9, 0.1)), 0.0, 0.0, false, false, 120.0), REST_FPS, "still desktop rests again");
        assert_eq!(rest.ceiling(at(28.3), Some((0.9, 0.1)), 0.3, 0.0, false, false, 120.0), 120.0, "music on the desktop wakes it");
        assert_eq!(rest.ceiling(at(28.4), Some((0.5, 0.5)), 0.3, 0.0, false, true, 60.0), REST_FPS);
        // Never above a cap below the rest rate.
        assert_eq!(rest.ceiling(at(28.5), Some((0.5, 0.5)), 0.0, 0.0, false, true, 10.0), 10.0);
        assert_eq!(REST_FPS, 15.0);
    }

    #[test]
    fn low_visibility_over_window_drops_rest_to_6fps_while_respecting_env_override() {
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        let mut rest = Rest::with_low_vis(Some(REST_FPS), Some(LOW_VIS_REST_FPS), t0);
        // Mostly occluded tiled desktop (< 20% visible) with cursor over window -> 6 fps.
        assert_eq!(rest.ceiling_with_visibility(at(0.0), Some((0.5, 0.5)), 0.0, 0.0, false, true, 0.10, 60.0), LOW_VIS_REST_FPS);
        // >= 20% visible with cursor over window -> normal 15 fps rest.
        assert_eq!(rest.ceiling_with_visibility(at(0.1), Some((0.5, 0.5)), 0.0, 0.0, false, true, 0.25, 60.0), REST_FPS);
        // Cursor moves onto a visible desktop gap -> wakes to full cap immediately.
        assert_eq!(rest.ceiling_with_visibility(at(0.2), Some((0.01, 0.01)), 0.0, 0.0, false, false, 0.10, 60.0), 60.0);
        // Never exceeds a cap lower than 6 fps.
        assert_eq!(rest.ceiling_with_visibility(at(0.3), Some((0.5, 0.5)), 0.0, 0.0, false, true, 0.05, 4.0), 4.0);
        // Custom TTFX_BG_REST_FPS override applies to low-vis too.
        let mut custom = Rest::with_low_vis(Some(20.0), Some(20.0), t0);
        assert_eq!(custom.ceiling_with_visibility(at(0.0), Some((0.5, 0.5)), 0.0, 0.0, false, true, 0.05, 60.0), 20.0);
        // TTFX_BG_REST_FPS=0 disables low-vis rest too.
        let mut off = Rest::with_low_vis(None, None, t0);
        assert_eq!(off.ceiling_with_visibility(at(0.0), Some((0.5, 0.5)), 0.0, 0.0, true, true, 0.01, 60.0), 60.0);
        assert_eq!(LOW_VIS_REST_FPS, 6.0);
    }

    #[test]
    fn power_profile_and_low_battery_cap_fps() {
        assert_eq!(parse_power_profile("low-power\n"), PowerProfile::PowerSaver);
        assert_eq!(parse_power_profile("power-saver\n"), PowerProfile::PowerSaver);
        assert_eq!(parse_power_profile("balanced\n"), PowerProfile::Normal);
        assert_eq!(parse_power_profile("performance\n"), PowerProfile::Normal);
        assert_eq!(parse_busctl_profile("s \"power-saver\"\n"), Some(PowerProfile::PowerSaver));
        assert_eq!(parse_busctl_profile("s \"balanced\"\n"), Some(PowerProfile::Normal));
        assert_eq!(parse_busctl_profile(""), None);
        assert_eq!(parse_busctl_profile("Failed to get property"), None);

        let dir = std::env::temp_dir().join(format!("ttfx-lowbat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("AC")).unwrap();
        std::fs::write(dir.join("AC/type"), "Mains\n").unwrap();
        std::fs::write(dir.join("AC/online"), "1\n").unwrap();
        std::fs::create_dir_all(dir.join("BAT0")).unwrap();
        std::fs::write(dir.join("BAT0/type"), "Battery\n").unwrap();
        std::fs::write(dir.join("BAT0/status"), "Charging\n").unwrap();
        std::fs::write(dir.join("BAT0/capacity"), "10\n").unwrap();
        assert!(!low_battery(&dir), "charging battery is not low-battery throttled");
        assert_eq!(power_ceiling(&dir, PowerProfile::Normal, true), None);
        assert_eq!(power_ceiling(&dir, PowerProfile::PowerSaver, true), Some((POWER_SAVER_FPS, "power-saver")));

        std::fs::write(dir.join("AC/online"), "0\n").unwrap();
        std::fs::write(dir.join("BAT0/status"), "Discharging\n").unwrap();
        std::fs::write(dir.join("BAT0/capacity"), "50\n").unwrap();
        assert!(!low_battery(&dir));
        assert_eq!(power_ceiling(&dir, PowerProfile::Normal, true), Some((BATTERY_FPS, "battery")));
        assert_eq!(power_ceiling(&dir, PowerProfile::PowerSaver, true), Some((POWER_SAVER_FPS, "power-saver")));

        std::fs::write(dir.join("BAT0/capacity"), "19\n").unwrap();
        assert!(low_battery(&dir));
        assert_eq!(power_ceiling(&dir, PowerProfile::Normal, true), Some((LOW_BATTERY_FPS, "low battery")));
        assert_eq!(power_ceiling(&dir, PowerProfile::PowerSaver, true), Some((LOW_BATTERY_FPS, "low battery")));
        assert_eq!(power_ceiling(&dir, PowerProfile::Normal, false), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stepping_up_needs_margin_and_stepping_down_needs_excess() {
        // On 120 Hz, where 40 divides the refresh: 1.0 ms affords 50 fps,
        // below 1.15 x 60 = 69, so 40 holds; 30 needs 1.15 x 40 = 46 to step up.
        assert_eq!(next_cap(40.0, 1000.0, 0.05, 120.0), 40.0);
        assert_eq!(next_cap(30.0, 1150.0, 0.05, 120.0), 30.0);
        assert_eq!(next_cap(30.0, 1000.0, 0.05, 120.0), 40.0);
        // 1.3 ms affords 38 fps: below 0.9 x 40 only once under 36.
        assert_eq!(next_cap(40.0, 1300.0, 0.05, 120.0), 40.0);
        assert_eq!(next_cap(40.0, 1400.0, 0.05, 120.0), 30.0);
        // On 60 Hz 40 judders (3:2), so the same 50 fps holds 30 and 60
        // steps straight down to it.
        assert_eq!(next_cap(30.0, 1000.0, 0.05, 60.0), 30.0);
        assert_eq!(next_cap(60.0, 1000.0, 0.05, 60.0), 30.0);
        // 60 still needs 1.15 x 60 = 69 from 30: 0.7 ms affords 71.
        assert_eq!(next_cap(30.0, 700.0, 0.05, 60.0), 60.0);
    }

    #[test]
    fn sixty_hertz_never_settles_on_a_judder_rate() {
        let cpu = |fps: f64| Affordable { cpu: fps, gpu: f64::INFINITY };
        for afford in [15.0, 20.0, 24.0, 30.0, 35.0, 40.0, 45.0, 50.0, 55.0, 60.0, 69.0, 80.0] {
            for current in LEVELS {
                let level = pick_level(current, cpu(afford), 60.0);
                assert!(60.0 % level == 0.0 || level == 24.0, "{current} -> {level} at {afford} fps affordable");
            }
        }
        // A 40 recalled from a 120 Hz run snaps to 30 on 60 Hz.
        assert_eq!(snap_level_for_top(40.0, 60.0), 30.0);
        assert_eq!(snap_level_for_top(40.0, 120.0), 40.0);
        // The mbp-intel case: 35.6% busy at 40 fps less the 6.8% baseline is
        // 0.72% per fps; at 60 that is 43% > 30%, so 60 steps to 30, not 40.
        let a = affordable_fps(500.0, 0.35, Some((0.356 - 0.068) / 40.0), 0.30);
        assert_eq!(pick_level(60.0, a, 60.0), 30.0);
        assert_eq!(pick_level(30.0, a, 60.0), 30.0);
    }

    #[test]
    fn rest_isolation_latches_period_until_governor_consumes_it() {
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        let mut rest = Rest::with_low_vis(Some(REST_FPS), Some(LOW_VIS_REST_FPS), t0);
        // Start clean.
        note_resting(false);
        let _ = take_rested_in_period();
        // Active bare desktop -> not resting.
        assert_eq!(rest.ceiling_with_visibility(at(0.0), Some((0.5, 0.5)), 0.0, 0.0, false, false, 1.0, 60.0), 60.0);
        assert!(!take_rested_in_period());
        // Cursor over window clamps below cap -> latches RESTED_IN_PERIOD.
        assert_eq!(rest.ceiling_with_visibility(at(1.0), Some((0.5, 0.5)), 0.0, 0.0, false, true, 0.5, 60.0), REST_FPS);
        // Even if the producer wakes before the 5 s governor period ends, the
        // period still reports rested=true so it cannot poison the EMA/cache.
        assert_eq!(rest.ceiling_with_visibility(at(2.0), Some((0.2, 0.2)), 0.0, 0.0, false, false, 1.0, 60.0), 60.0);
        assert!(take_rested_in_period());
        // The following full active period is clean.
        assert!(!take_rested_in_period());
    }

    #[test]
    fn gpu_baseline_subtraction_unlocks_high_ambient_igpu() {
        // A capped Intel RC6 ambient of 8%; the scene brings the total to 55%.
        // Subtracting 0.08 * 0.85 = 0.068 leaves 0.482 attributed to the scene.
        let attributed = subtract_gpu_baseline(0.55, MAX_IDLE_RESIDENCY_BASELINE);
        assert!((attributed - 0.482).abs() < 1e-9, "{attributed}");
        assert_eq!(subtract_gpu_baseline(0.50, 0.0), 0.50, "zero baseline leaves sample intact");
        assert_eq!(subtract_gpu_baseline(1.5, 0.0), 1.0, "clamps at the whole GPU");
    }

    #[test]
    fn a_period_below_the_baseline_still_charges_a_fifth_of_the_raw_busy() {
        // 10% raw against a 25% baseline would read 0% (free) and climb to the
        // top level blindly; the floor keeps 20% of the raw fraction charged.
        let floor = subtract_gpu_baseline(0.10, 0.25);
        assert!((floor - 0.02).abs() < 1e-12, "{floor}");
        // Exactly at 0.85 x baseline the subtraction gives 0: the floor decides.
        let at = subtract_gpu_baseline(0.2125, 0.25);
        assert!((at - 0.0425).abs() < 1e-12, "{at}");
        // Above it, the subtraction wins once it exceeds the floor.
        let above = subtract_gpu_baseline(0.40, 0.25);
        assert!((above - 0.1875).abs() < 1e-12, "{above}");
        assert_eq!(subtract_gpu_baseline(0.0, 0.25), 0.0, "an idle GPU stays idle");
        // A scene costing 10% raw at 60 fps never looks free to the governor.
        let per_fps = subtract_gpu_baseline(0.10, 0.25) / 60.0;
        let a = affordable_fps(100.0, DEFAULT_BUDGET, Some(per_fps), DEFAULT_GPU_BUDGET);
        assert!(a.gpu.is_finite(), "{a:?}");
    }

    #[test]
    fn the_gpu_budget_holds_an_old_laptop_at_24() {
        // mbp-intel: ~2 ms CPU per frame, ~0.96% GPU busy per fps.
        let a = affordable_fps(2000.0, 0.08, Some(0.0096), 0.30);
        assert!((a.gpu - 31.25).abs() < 0.1, "{a:?}");
        assert_eq!(pick_level(20.0, a, 60.0), 24.0, "recovers from a slow start");
        assert_eq!(pick_level(24.0, a, 60.0), 24.0, "does not climb to 30");
        assert_eq!(pick_level(30.0, a, 60.0), 30.0, "30 fps is still inside the budget");
        assert_eq!(pick_level(30.0, affordable_fps(2000.0, 0.08, Some(0.012), 0.30), 60.0), 24.0, "over it, comes down");
        // A start-up period that looks expensive drops one level only.
        assert_eq!(pick_level(24.0, affordable_fps(2400.0, 0.08, Some(0.015), 0.30), 60.0), 20.0);
    }

    #[test]
    fn without_a_gpu_meter_only_the_cpu_counts() {
        // 1800 us at 8% affords 44.4 fps (< 40 * 1.15 = 46), so 30 holds; 1600 us affords 50 -> 40
        // on 120 Hz, and 30 holds on 60 Hz, where 40 would judder.
        assert_eq!(pick_level(30.0, affordable_fps(1800.0, 0.08, None, 0.30), 120.0), 30.0);
        assert_eq!(pick_level(30.0, affordable_fps(1600.0, 0.08, None, 0.30), 120.0), 40.0);
        assert_eq!(pick_level(30.0, affordable_fps(1600.0, 0.08, None, 0.30), 60.0), 30.0);
    }

    #[test]
    fn gpu_meters_are_found_in_sysfs() {
        let root = std::env::temp_dir().join(format!("ttfx-gov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("card1-eDP-1")).unwrap();
        assert!(GpuMeter::find(&root).is_none());
        std::fs::create_dir_all(root.join("card1/device")).unwrap();
        std::fs::write(root.join("card1/device/gpu_busy_percent"), "17\n").unwrap();
        assert!(matches!(GpuMeter::find(&root), Some(GpuMeter::BusyPercent(_))));
        std::fs::create_dir_all(root.join("card0/power")).unwrap();
        std::fs::write(root.join("card0/power/rc6_residency_ms"), "123456\n").unwrap();
        assert!(matches!(GpuMeter::find(&root), Some(GpuMeter::IdleResidency(_))));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn agx_stats_are_parsed_and_found_on_apple_silicon() {
        assert_eq!(parse_busy_ns("busy_ns 123456789\n"), Some(123_456_789));
        assert_eq!(parse_busy_ns("active_ns 5\nbusy_ns 18446744073709551615\ncycles 9\n"), Some(u64::MAX));
        assert_eq!(parse_busy_ns("busy_ns: 42"), Some(42));
        assert_eq!(parse_busy_ns("busy_ns=7 extra"), Some(7));
        assert_eq!(parse_busy_ns("busy_nsx 7"), None);
        assert_eq!(parse_busy_ns("idle_ns 7\n"), None);
        assert_eq!(parse_busy_ns("busy_ns nope"), None);
        // Half the period busy; a counter that went backwards reads idle.
        assert_eq!(busy_fraction_ns(1_000, 501_000, 1e6), 0.5);
        assert_eq!(busy_fraction_ns(1_000, 9_000_000, 1e6), 1.0);
        assert_eq!(busy_fraction_ns(5_000, 1_000, 1e6), 0.0);
        // A temp sysfs fixture: individual files only, removed one by one.
        let root = std::env::temp_dir().join(format!("ttfx-gov-agx-{}", std::process::id()));
        let device = root.join("card0/device");
        std::fs::create_dir_all(&device).unwrap();
        let stats = device.join("agx_stats");
        std::fs::write(&stats, "busy_ns 1000\n").unwrap();
        let meter = GpuMeter::find(&root);
        assert!(matches!(meter, Some(GpuMeter::BusyNs(ref p)) if *p == stats));
        let mut sampler = GpuSampler::new(meter.unwrap());
        assert_eq!(sampler.busy_ns_start, 1000);
        std::fs::write(&stats, format!("busy_ns {}\n", 1000 + 3_000_000_000u64)).unwrap();
        // Busier than the real time elapsed: clamped to the whole GPU.
        assert_eq!(sampler.take(), Some(1.0));
        assert_eq!(sampler.busy_ns_start, 3_000_001_000);
        std::fs::write(&stats, "garbage\n").unwrap();
        assert!(GpuMeter::find(&root).is_none(), "an unreadable counter is no meter");
        std::fs::remove_file(&stats).unwrap();
        std::fs::remove_dir(&device).unwrap();
        std::fs::remove_dir(root.join("card0")).unwrap();
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn a_missing_nvml_library_is_simply_no_meter() {
        // On machines without the NVIDIA driver this is None; with it, a
        // working handle must report a fraction.
        if let Some(n) = nvml::Nvml::open() {
            let busy = n.busy();
            eprintln!("NVML busy {busy:?}");
            assert!(busy.is_none_or(|b| (0.0..=1.0).contains(&b)));
            // Opening, reading and closing again must not leak or fail.
            drop(n);
            assert!(nvml::Nvml::open().is_some());
        }
        if let Some(meter) = GpuMeter::find_any(Path::new("/sys/class/drm")) {
            eprintln!("GPU meter on this machine: {}", meter.describe());
        }
    }

    #[test]
    fn no_frames_means_no_change() {
        assert_eq!(next_cap(30.0, 0.0, 0.05, 60.0), 30.0);
    }

    #[test]
    fn density_gpu_share_prevents_low_cpu_gpu_scene_inflation() {
        // Low-CPU GPU-offloaded scene: plenty of CPU room (1000 fps) and 150 fps
        // GPU affordable at 30% budget (~12% GPU busy at 60 fps).
        // With DENSITY_GPU_SHARE = 0.50, 150 * 0.50 / 60 / 1.15 = 1.087 (< 1.7),
        // so density stays at 0 instead of inflating into ~28% GPU busy.
        assert_eq!(density_verdict(0, 60.0, 60.0, Affordable { cpu: 1000.0, gpu: 150.0 }), 0);
        // Once GPU has >= 2x headroom (e.g. 260 affordable -> 130 / 60 / 1.15 = 1.88 >= 1.7), +1 unlocks.
        assert_eq!(density_verdict(0, 60.0, 60.0, Affordable { cpu: 1000.0, gpu: 260.0 }), 1);
    }

    #[test]
    fn busy_ns_baseline_clamps_to_8pct_and_idle_residency_to_25pct() {
        let root = std::env::temp_dir().join(format!("ttfx-gov-base-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let agx_dir = root.join("agx");
        let rc6_dir = root.join("rc6");
        std::fs::create_dir_all(&agx_dir).unwrap();
        std::fs::create_dir_all(&rc6_dir).unwrap();
        let agx_path = agx_dir.join("agx_stats");
        let rc6_path = rc6_dir.join("rc6_residency_ms");

        // BusyNs (Apple AGX): even if startup frames saturate 100% of the
        // calibration window, baseline clamps to <= 0.08 so the scene's own
        // GPU load is never subtracted away.
        std::fs::write(&agx_path, "busy_ns 0\n").unwrap();
        let mut agx = GpuSampler::new(GpuMeter::BusyNs(agx_path.clone()));
        let agx_writer = agx_path.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            std::fs::write(&agx_writer, "busy_ns 500000000\n").unwrap();
        });
        let agx_base = agx.calibrate_baseline(Duration::from_millis(40)).baseline;
        handle.join().unwrap();
        assert!(agx_base <= MAX_ACTIVE_GPU_BASELINE + 1e-9, "agx baseline {agx_base} exceeded 0.08");
        assert!((agx_base - MAX_ACTIVE_GPU_BASELINE).abs() < 1e-6, "expected clamp to 0.08, got {agx_base}");
        // Subsequent 20% busy period keeps >= 13% attributed to the scene.
        let attributed = subtract_gpu_baseline(0.20, agx.baseline);
        assert!(attributed > 0.12, "scene cost should remain visible: {attributed}");

        // IdleResidency (Intel RC6): a desktop at rest is ~0.1-0.3% busy, so
        // ~50% busy during calibration is start-up work and clamps to 8%.
        std::fs::write(&rc6_path, "1000\n").unwrap();
        let mut rc6 = GpuSampler::new(GpuMeter::IdleResidency(vec![rc6_path.clone()]));
        // +20 ms idle over a window of at least 80 ms reads >= 75% busy.
        let rc6_writer = rc6_path.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            std::fs::write(&rc6_writer, "1020\n").unwrap();
        });
        let cal = rc6.calibrate_baseline(Duration::from_millis(80));
        handle.join().unwrap();
        assert!(cal.raw.is_some_and(|raw| raw > MAX_IDLE_RESIDENCY_BASELINE), "{cal:?}");
        assert_eq!(cal.baseline, MAX_IDLE_RESIDENCY_BASELINE, "Intel RC6 ambient baseline caps at 8%");
        assert_eq!(rc6.baseline, MAX_IDLE_RESIDENCY_BASELINE);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn high_refresh_above_60_requires_tighter_gpu_ceiling() {
        // 120 fps at 25% GPU busy => gpu_per_fps = 0.25 / 120 = 0.002083.
        // At 30% default budget, a.gpu = 144 fps (would pass 120 * 1.15 = 138 without guard!).
        // With HIGH_FPS_GPU_BUDGET = 0.20 guard, effective GPU affordable for 120 is 144 * 2/3 = 96.
        let busy_25pct = affordable_fps(500.0, DEFAULT_BUDGET, Some(0.25 / 120.0), DEFAULT_GPU_BUDGET);
        assert_eq!(pick_level(60.0, busy_25pct, 120.0), 60.0, "25% GPU busy at 120 Hz must not unlock 120");
        assert_eq!(pick_level(120.0, busy_25pct, 120.0), 60.0, "25% GPU busy at 120 Hz steps down to 60");
        // 120 fps at 15% GPU busy => effective GPU affordable for 120 is 240 * 2/3 = 160 >= 138 -> unlocks 120!
        let busy_15pct = affordable_fps(500.0, DEFAULT_BUDGET, Some(0.15 / 120.0), DEFAULT_GPU_BUDGET);
        assert_eq!(pick_level(60.0, busy_15pct, 120.0), 120.0, "15% GPU busy unlocks 120 Hz");
        assert_eq!(pick_level(120.0, busy_15pct, 120.0), 120.0, "holds 120 Hz comfortably");
        // Levels <= 60 still use the full 30% GPU budget.
        let busy_24pct_at_60 = affordable_fps(500.0, DEFAULT_BUDGET, Some(0.24 / 60.0), DEFAULT_GPU_BUDGET);
        assert_eq!(pick_level(40.0, busy_24pct_at_60, 60.0), 60.0, "60 fps uses full 30% GPU budget");
    }

    #[test]
    fn unmetered_gpu_scene_caps_at_60_and_zero_density() {
        assert_eq!(unmetered_gpu_limits(144.0, false, true), (60.0, true));
        assert_eq!(unmetered_gpu_limits(120.0, false, true), (60.0, true));
        assert_eq!(unmetered_gpu_limits(60.0, false, true), (60.0, true));
        assert_eq!(unmetered_gpu_limits(144.0, true, true), (144.0, false));
        assert_eq!(unmetered_gpu_limits(144.0, false, false), (144.0, false));
        // Atomic flag defaults to false and round-trips cleanly.
        set_gpu_scene_active(true);
        assert!(gpu_scene_active());
        set_gpu_scene_active(false);
        assert!(!gpu_scene_active());
    }

    #[test]
    fn optimus_nvml_guard_avoids_waking_secondary_dgpu() {
        let root = std::env::temp_dir().join(format!("ttfx-gov-nvml-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        // Pure NVIDIA desktop: safe to probe NVML.
        let nv_only = root.join("nv_only");
        std::fs::create_dir_all(nv_only.join("card0/device")).unwrap();
        std::fs::write(nv_only.join("card0/device/uevent"), "DRIVER=nvidia\n").unwrap();
        assert!(GpuMeter::should_probe_nvml(&nv_only, false));

        // Optimus (Intel iGPU + NVIDIA dGPU): must NOT probe NVML unless forced.
        let optimus = root.join("optimus");
        std::fs::create_dir_all(optimus.join("card0/device")).unwrap();
        std::fs::create_dir_all(optimus.join("card1/device")).unwrap();
        std::fs::write(optimus.join("card0/device/uevent"), "DRIVER=i915\n").unwrap();
        std::fs::write(optimus.join("card1/device/uevent"), "DRIVER=nvidia\n").unwrap();
        assert!(!GpuMeter::should_probe_nvml(&optimus, false));
        assert!(GpuMeter::should_probe_nvml(&optimus, true));

        // AMD iGPU + NVIDIA dGPU: also must NOT probe NVML unless forced.
        let amd_nv = root.join("amd_nv");
        std::fs::create_dir_all(amd_nv.join("card0/device")).unwrap();
        std::fs::create_dir_all(amd_nv.join("card1/device")).unwrap();
        std::fs::write(amd_nv.join("card0/device/uevent"), "DRIVER=nvidia\n").unwrap();
        std::fs::write(amd_nv.join("card1/device/uevent"), "DRIVER=amdgpu\n").unwrap();
        assert!(!GpuMeter::should_probe_nvml(&amd_nv, false));
        assert!(GpuMeter::should_probe_nvml(&amd_nv, true));

        // Non-NVIDIA system (e.g. Apple/VM): never probe NVML unless forced.
        let apple = root.join("apple");
        std::fs::create_dir_all(apple.join("card0/device")).unwrap();
        std::fs::write(apple.join("card0/device/uevent"), "DRIVER=apple\n").unwrap();
        assert!(!GpuMeter::should_probe_nvml(&apple, false));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A temporary sysfs-like tree of plain files (no links), removed file by
    /// file and then directory by directory, deepest first.
    struct SysfsFixture {
        root: PathBuf,
        files: Vec<PathBuf>,
        dirs: Vec<PathBuf>,
    }

    impl SysfsFixture {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("ttfx-gov-{tag}-{}", std::process::id()));
            Self { root, files: Vec::new(), dirs: Vec::new() }
        }

        fn write(&mut self, rel: &str, text: &str) -> PathBuf {
            let path = self.root.join(rel);
            let mut dir = path.parent().map(Path::to_path_buf);
            while let Some(d) = dir {
                if !d.starts_with(&self.root) {
                    break;
                }
                if !self.dirs.contains(&d) {
                    self.dirs.push(d.clone());
                }
                dir = d.parent().map(Path::to_path_buf);
            }
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            if !self.files.contains(&path) {
                self.files.push(path.clone());
            }
            path
        }
    }

    impl Drop for SysfsFixture {
        fn drop(&mut self) {
            for file in &self.files {
                let _ = std::fs::remove_file(file);
            }
            self.dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
            for dir in &self.dirs {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }

    fn idle_files(meter: &GpuMeter) -> &[PathBuf] {
        match meter {
            GpuMeter::IdleResidency(files) => files,
            _ => panic!("not an idle-residency meter"),
        }
    }

    #[test]
    fn ivy_bridge_sums_a_frozen_rc6_with_an_advancing_rc6p() {
        // mini (HD 4000): rc6 frozen at 1387, rc6p advancing ~1011 ms/s, rc6pp 0,
        // with exact aliases in power/ and a media counter that must not count.
        let mut fx = SysfsFixture::new("ivb");
        let rc6 = fx.write("card0/gt/gt0/rc6_residency_ms", "1387\n");
        let rc6p = fx.write("card0/gt/gt0/rc6p_residency_ms", "8007739\n");
        let rc6pp = fx.write("card0/gt/gt0/rc6pp_residency_ms", "0\n");
        fx.write("card0/gt/gt0/media_rc6_residency_ms", "999999\n");
        fx.write("card0/power/rc6_residency_ms", "1387\n");
        fx.write("card0/power/rc6p_residency_ms", "8007739\n");
        fx.write("card0/power/rc6pp_residency_ms", "0\n");
        let meter = GpuMeter::find(&fx.root).expect("an idle-residency meter");
        assert_eq!(idle_files(&meter), [rc6.clone(), rc6p.clone(), rc6pp.clone()].as_slice());
        assert_eq!(read_idle_sum(idle_files(&meter)), Some(1387.0 + 8_007_739.0), "gt/gt0 only, never doubled by power/");
        let described = meter.describe();
        assert!(described.ends_with("card0/gt/gt0/{rc6_residency_ms,rc6p_residency_ms,rc6pp_residency_ms}"), "{described}");

        let mut sampler = GpuSampler::new(meter);
        assert_eq!(sampler.idle_start, 8_009_126.0);
        // One second later rc6p gained 900 ms of idle: 10% busy, the frozen
        // rc6 contributing nothing and taking nothing away.
        std::fs::write(&rc6p, "8008639\n").unwrap();
        let idle = read_idle_sum(idle_files(&sampler.meter)).unwrap();
        let busy = sampler.idle_busy(idle, 1000.0).expect("an advancing sum is a reading");
        assert!((busy - 0.1).abs() < 1e-9, "{busy}");
        assert!(sampler.ever_advanced);
        // Through raw_take: +1011 ms in far less real time reads fully idle.
        std::fs::write(&rc6p, "8009650\n").unwrap();
        assert_eq!(sampler.raw_take(), Some(0.0));
        // All or nothing: one unreadable sibling gives no reading at all.
        std::fs::write(&rc6pp, "garbage\n").unwrap();
        assert_eq!(read_idle_sum(idle_files(&sampler.meter)), None);
        assert_eq!(sampler.raw_take(), None);
    }

    #[test]
    fn idle_counters_come_from_one_directory_only() {
        let mut fx = SysfsFixture::new("idle-dirs");
        // Only power/ (older kernels): used.
        let power_only = fx.write("a/power/rc6_residency_ms", "10\n");
        assert_eq!(idle_residency_files(&fx.root.join("a")), Some(vec![power_only]));
        // gt/gt0 present but unreadable: falls through to power/.
        fx.write("b/gt/gt0/rc6_residency_ms", "nope\n");
        let b_power = fx.write("b/power/rc6_residency_ms", "20\n");
        assert_eq!(idle_residency_files(&fx.root.join("b")), Some(vec![b_power]));
        // gt/gt0 readable: power/ is never added, even for a file gt/gt0 lacks.
        let c_gt = fx.write("c/gt/gt0/rc6_residency_ms", "30\n");
        fx.write("c/power/rc6p_residency_ms", "40\n");
        assert_eq!(idle_residency_files(&fx.root.join("c")), Some(vec![c_gt]));
        // Xe: gtidle idle_residency_ms.
        let xe = fx.write("d/device/tile0/gt0/gtidle/idle_residency_ms", "50\n");
        assert_eq!(idle_residency_files(&fx.root.join("d")), Some(vec![xe.clone()]));
        assert_eq!(describe_files(std::slice::from_ref(&xe)), xe.display().to_string());
        // The media engine alone is no meter.
        fx.write("e/gt/gt0/media_rc6_residency_ms", "60\n");
        assert_eq!(idle_residency_files(&fx.root.join("e")), None);
    }

    #[test]
    fn a_frozen_idle_counter_never_reads_busy_and_retires_after_three_stalls() {
        let mut fx = SysfsFixture::new("frozen");
        let rc6 = fx.write("card0/gt/gt0/rc6_residency_ms", "1387\n");
        let mut sampler = GpuSampler::new(GpuMeter::IdleResidency(vec![rc6]));
        // Calibration over a frozen counter: no reading and no baseline. The
        // old code read 100% busy here, kept it as the baseline and then
        // charged every period a fake 1.0 - 0.85 = 15%.
        let cal = sampler.calibrate_baseline(Duration::from_millis(20));
        assert_eq!(cal, Calibration { raw: None, baseline: 0.0 });
        assert_eq!(sampler.stalled, 0, "a 20 ms window is no stalled period");
        assert_eq!(sampler.take(), None, "never a fake 15%");
        // Short reads do not count as stalls; periods of a second or more do.
        assert_eq!(sampler.idle_busy(1387.0, 999.0), None);
        assert_eq!(sampler.stalled, 0);
        for stall in 1..=IDLE_STALL_PERIODS {
            assert!(!sampler.unproven());
            assert_eq!(sampler.idle_busy(1387.0, 5000.0), None, "stall {stall}");
            assert_eq!(sampler.stalled, stall);
        }
        assert!(sampler.unproven(), "retired after {IDLE_STALL_PERIODS} stalled periods");

        // A counter that has advanced once is proven: standing still then
        // means a GPU that really never idled, and it never retires.
        let mut busy = GpuSampler::new(GpuMeter::IdleResidency(Vec::new()));
        assert_eq!(busy.idle_busy(500.0, 1000.0), Some(0.5));
        for _ in 0..5 {
            assert_eq!(busy.idle_busy(500.0, 5000.0), Some(1.0));
        }
        assert!(!busy.unproven());
        // Advancing clears a stall streak.
        let mut late = GpuSampler::new(GpuMeter::IdleResidency(Vec::new()));
        assert_eq!(late.idle_busy(0.0, 5000.0), None);
        assert_eq!(late.idle_busy(0.0, 5000.0), None);
        assert_eq!(late.stalled, 2);
        assert_eq!(late.idle_busy(2500.0, 5000.0), Some(0.5));
        assert_eq!(late.stalled, 0);
        assert!(!late.unproven());
    }

    #[test]
    fn a_backwards_idle_counter_rebases_instead_of_reading_busy() {
        let mut sampler = GpuSampler::new(GpuMeter::IdleResidency(Vec::new()));
        sampler.idle_start = 1000.0;
        // Backwards before it ever advanced: no reading, no stall.
        assert_eq!(sampler.idle_busy(400.0, 5000.0), None);
        assert_eq!(sampler.idle_start, 400.0);
        assert_eq!(sampler.stalled, 0);
        assert_eq!(sampler.idle_busy(900.0, 1000.0), Some(0.5));
        // A reset or wrap after it was proven: rebased, no reading (it would
        // otherwise read as more than 100% busy).
        assert_eq!(sampler.idle_busy(200.0, 1000.0), None);
        assert_eq!(sampler.idle_start, 200.0);
        assert!(sampler.ever_advanced);
        assert_eq!(sampler.idle_busy(700.0, 1000.0), Some(0.5), "readings resume from the new base");
    }

    #[test]
    fn an_ivy_bridge_hd4000_holds_the_15_fps_floor() {
        // HD 4000: ~2.05% of the GPU per fps; a 30% budget affords 14.6 fps.
        let a = affordable_fps(3000.0, DEFAULT_BUDGET, Some(0.0205), DEFAULT_GPU_BUDGET);
        assert!((a.gpu - 14.634).abs() < 0.01, "{a:?}");
        assert_eq!(pick_level(60.0, a, 60.0), 15.0, "a stale 60 drops straight to the floor");
        assert_eq!(pick_level(24.0, a, 60.0), 20.0, "within half: one level at a time");
        assert_eq!(pick_level(20.0, a, 60.0), 15.0);
        assert_eq!(pick_level(15.0, a, 60.0), 15.0, "holds, and 20 would need 23 affordable");
        assert_eq!(LEVELS[0], 15.0);
        assert_eq!(snap_level_for_top(10.0, 60.0), 15.0);
        // The old floor still holds an old laptop that affords ~21 fps.
        let mbp = affordable_fps(2000.0, 0.08, Some(0.014), 0.30);
        assert_eq!(pick_level(20.0, mbp, 60.0), 20.0);
    }

    #[test]
    fn battery_keeps_its_20_fps_contract_above_the_new_floor() {
        assert_eq!(BATTERY_FPS, 20.0);
        assert!(LEVELS.contains(&BATTERY_FPS));
        assert!(BATTERY_FPS > LEVELS[0]);
    }

    #[test]
    fn far_over_budget_drops_straight_to_what_it_affords() {
        let cpu = |fps: f64| Affordable { cpu: fps, gpu: f64::INFINITY };
        assert_eq!(pick_level(60.0, cpu(25.0), 60.0), 24.0);
        assert_eq!(pick_level(60.0, cpu(29.9), 60.0), 24.0);
        assert_eq!(pick_level(60.0, cpu(30.0), 60.0), 30.0, "half or more: one level, past 40 on 60 Hz");
        assert_eq!(pick_level(60.0, cpu(30.0), 120.0), 40.0, "half or more: one level");
        assert_eq!(pick_level(144.0, cpu(50.0), 144.0), 40.0);
        // On 120 Hz the jump never lands on 90.
        assert_eq!(pick_level(120.0, cpu(59.0), 120.0), 40.0);
        assert_eq!(pick_level(120.0, Affordable { cpu: f64::INFINITY, gpu: 45.0 }, 120.0), 40.0, "the GPU counts too");
        assert_eq!(pick_level(40.0, cpu(1.0), 60.0), 15.0, "never below the floor");
        assert_eq!(pick_level(15.0, cpu(1.0), 60.0), 15.0);
    }

    fn counts(ticks: u64, presents: u64, changes: u64, resolved: u64) -> FrameCounts {
        FrameCounts { ticks, presents, changes, resolved }
    }

    #[test]
    fn presentation_falling_behind_an_animated_scene_is_saturation() {
        // 60 fps over 5 s: 85% is 255 frames.
        assert!(presentation_saturated(60.0, 5.0, counts(300, 200, 298, 200)));
        assert!(!presentation_saturated(60.0, 5.0, counts(300, 290, 298, 290)), "keeping up");
        // A settled sand clock: the producer ticks at the cap, but its frames
        // do not change and are never swapped.
        assert!(!presentation_saturated(60.0, 5.0, counts(300, 3, 0, 3)));
        assert!(!presentation_saturated(60.0, 5.0, counts(300, 3, 3, 3)));
        // Changes under opaque windows are skipped, not fallen behind.
        assert!(!presentation_saturated(60.0, 5.0, counts(300, 40, 298, 290)));
        // A producer below the cap is the CPU budget's business.
        assert!(!presentation_saturated(60.0, 5.0, counts(200, 150, 200, 150)));
        // No Wayland layer: nothing presented, nothing judged.
        assert!(!presentation_saturated(60.0, 5.0, counts(300, 0, 0, 0)));
        assert!(!presentation_saturated(60.0, 0.0, counts(300, 200, 298, 200)));
        // Where it steps to: what was served, and at least one level down.
        assert_eq!(saturation_level(60.0, 45.0, 60.0), 30.0, "no 40 on 60 Hz");
        assert_eq!(saturation_level(60.0, 55.0, 60.0), 30.0);
        assert_eq!(saturation_level(60.0, 45.0, 120.0), 40.0);
        assert_eq!(saturation_level(60.0, 55.0, 120.0), 40.0);
        assert_eq!(saturation_level(60.0, 22.0, 60.0), 20.0);
        assert_eq!(saturation_level(24.0, 10.0, 60.0), 15.0);
        assert_eq!(saturation_level(120.0, 100.0, 120.0), 60.0, "never 90 on 120 Hz");
        assert_eq!(saturation_level(15.0, 5.0, 60.0), 15.0, "the floor");
    }

    #[test]
    fn gpu_cost_is_divided_by_presented_frames_when_there_are_enough() {
        assert_eq!(gpu_frames(counts(300, 150, 150, 150), 40), 150);
        assert_eq!(gpu_frames(counts(300, 5, 5, 5), 40), 300, "a settled scene falls back to ticks");
        assert_eq!(gpu_frames(counts(300, 0, 0, 0), 40), 300, "no Wayland layer");
        assert_eq!(gpu_frames(counts(0, 0, 0, 0), 0), 0);
        // Counters that went backwards read as no frames.
        assert_eq!(counts(10, 10, 10, 10).since(counts(20, 5, 30, 1)), counts(0, 5, 0, 9));
        // The Wayland layer's hooks feed the snapshot.
        let before = FrameCounts::now();
        note_present();
        note_content_change();
        note_resolved();
        let d = FrameCounts::now().since(before);
        assert!(d.presents >= 1 && d.changes >= 1 && d.resolved >= 1, "{d:?}");
    }

    #[test]
    fn rest_fps_parses_off_custom_and_default_values() {
        assert_eq!(Rest::parse_rest_fps(None), (Some(REST_FPS), Some(LOW_VIS_REST_FPS)));
        assert_eq!(Rest::parse_rest_fps(Some("0")), (None, None));
        assert_eq!(Rest::parse_rest_fps(Some(" off ")), (None, None));
        assert_eq!(Rest::parse_rest_fps(Some("24")), (Some(24.0), Some(24.0)));
        assert_eq!(Rest::parse_rest_fps(Some("bogus")), (Some(REST_FPS), Some(LOW_VIS_REST_FPS)));
    }
}
