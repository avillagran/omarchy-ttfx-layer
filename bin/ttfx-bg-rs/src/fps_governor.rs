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
//! up to `MAX_BUDGET`. On battery the ceiling drops to the lowest level, and it
//! comes back when the charger does; `TTFX_BG_ON_BATTERY=full` keeps it.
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
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Ceilings the governor moves between. It comes down one level at a time
/// and climbs as far as the measured cost allows.
pub const LEVELS: [f64; 8] = [20.0, 24.0, 30.0, 40.0, 60.0, 90.0, 120.0, 144.0];
pub const AUTO_START_FPS: f64 = 24.0;
/// The top level when the display's refresh rate is unknown.
const DEFAULT_TOP: f64 = 60.0;
const DEFAULT_BUDGET: f64 = 0.25;
const DEFAULT_GPU_BUDGET: f64 = 0.30;
const MAX_BUDGET: f64 = 0.80;
const POWER_SUPPLIES: &str = "/sys/class/power_supply";
/// Step up only when the next level would still sit comfortably inside the
/// budget, for `UP_PERIODS` periods in a row; step down as soon as the
/// current one clearly exceeds it. Process CPU time per frame is noisier than
/// whole-GPU busy time, so it needs the wider margin.
const UP_MARGIN: f64 = 1.6;
const UP_MARGIN_GPU: f64 = 1.15;
const UP_PERIODS: u32 = 2;
const DOWN_MARGIN: f64 = 0.9;
const PERIOD: Duration = Duration::from_secs(5);
/// Periods ignored after start: they include loading, the intro and warm-up.
const WARMUP_PERIODS: u32 = 2;
const MIN_TICKS_PER_PERIOD: u64 = 40;
/// Weight of the newest period in the running cost estimate.
const EMA_ALPHA: f64 = 0.25;
/// What one density step multiplies the cost of a frame by. A step has 1.78
/// times the cells, but much of a frame does not grow with them: on the M2,
/// four steps cost 2.7 times the CPU per frame; on a Ryzen 5900X two steps
/// cost 2.1 times. A guess that is off corrects itself: a grid too costly
/// comes back down on the next start.
const DENSITY_COST: f64 = 1.4;
pub const MAX_LEARNED_DENSITY: i32 = 2;
/// The share of the CPU budget a learned grid may spend at the display's
/// rate. The rest of the budget is there to hold the frame rate, not to buy
/// cells: at a quarter of a core, a finer grid gets 7.5%.
const DENSITY_SHARE: f64 = 0.3;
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

/// Up to the highest level, no higher than `top`, that fits both budgets
/// with margin; one level down when the current one does not fit either.
pub fn pick_level(current: f64, a: Affordable, top: f64) -> f64 {
    let index = LEVELS.iter().position(|l| *l >= current).unwrap_or(LEVELS.len() - 1);
    let level = LEVELS[index];
    if level > top {
        return top;
    }
    if index > 0 && a.cpu.min(a.gpu) < level * DOWN_MARGIN {
        return LEVELS[index - 1];
    }
    LEVELS[index + 1..]
        .iter()
        .copied()
        .take_while(|next| *next <= top)
        .filter(|next| a.cpu >= next * UP_MARGIN && a.gpu >= next * UP_MARGIN_GPU)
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
    let room = (a.cpu * DENSITY_SHARE).min(a.gpu) / top / DENSITY_MARGIN;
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
/// The ceiling of a scene at rest: slow drift reads the same at 30 fps, and
/// it divides 60, 120 and 144 Hz displays evenly enough to stay smooth.
pub const REST_FPS: f64 = 30.0;
/// Sound below this level, on both bands, counts as silence.
const SILENCE: f32 = 0.03;

/// Slows a producer down while nothing it reacts to is happening.
pub struct Rest {
    fps: Option<f64>,
    point: Option<(f32, f32)>,
    active: Instant,
    over_window: bool,
}
impl Rest {
    pub fn new() -> Self {
        let fps = match std::env::var("TTFX_BG_REST_FPS").ok().as_deref().map(str::trim) {
            Some("0" | "off") => None,
            Some(v) => v.parse::<f64>().ok().filter(|f| f.is_finite() && *f >= 1.0).or(Some(REST_FPS)),
            None => Some(REST_FPS),
        };
        Self::with(fps, Instant::now())
    }
    fn with(fps: Option<f64>, now: Instant) -> Self {
        Self { fps, point: None, active: now, over_window: false }
    }
    /// The ceiling for this frame: the rest rate while windows cover the
    /// background, while the cursor is over an application window, or once
    /// the cursor and the sound have been still for `REST_AFTER`; `cap`
    /// otherwise. A fixed `cap` (a `fps=` setting) rests the same way.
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
        match self.fps {
            Some(rest) if covered || cursor_over_window || now.duration_since(self.active) >= REST_AFTER => cap.min(rest),
            _ => cap,
        }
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
    /// Milliseconds the GPU spent idle (Intel RC6); busy = 1 - idle / elapsed.
    IdleResidency(PathBuf),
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
            for idle in ["power/rc6_residency_ms", "gt/gt0/rc6_residency_ms", "device/tile0/gt0/gtidle/idle_residency_ms"] {
                let path = card.join(idle);
                if read_number(&path).is_some() {
                    return Some(GpuMeter::IdleResidency(path));
                }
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

    /// The kernel's meter when there is one, else NVML when its library loads.
    fn find_any(drm: &Path) -> Option<Self> {
        Self::find(drm).or_else(|| nvml::Nvml::open().map(GpuMeter::Nvml))
    }

    fn describe(&self) -> String {
        match self {
            GpuMeter::IdleResidency(p) | GpuMeter::BusyPercent(p) | GpuMeter::BusyNs(p) => p.display().to_string(),
            GpuMeter::Nvml(_) => "NVML".to_string(),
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

/// Busy fraction of the GPU over a period, sampled once a second.
struct GpuSampler {
    meter: GpuMeter,
    idle_start: f64,
    busy_ns_start: u64,
    since: Instant,
    busy_sum: f64,
    samples: u32,
}

impl GpuSampler {
    fn new(meter: GpuMeter) -> Self {
        let idle_start = match &meter {
            GpuMeter::IdleResidency(p) => read_number(p).unwrap_or(0.0),
            _ => 0.0,
        };
        let busy_ns_start = match &meter {
            GpuMeter::BusyNs(p) => read_busy_ns(p).unwrap_or(0),
            _ => 0,
        };
        Self { meter, idle_start, busy_ns_start, since: Instant::now(), busy_sum: 0.0, samples: 0 }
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

    /// Busy fraction since the last call, and restart the period.
    fn take(&mut self) -> Option<f64> {
        let busy = match &self.meter {
            GpuMeter::IdleResidency(p) => {
                let idle = read_number(p)?;
                let elapsed_ms = self.since.elapsed().as_secs_f64() * 1000.0;
                let busy = 1.0 - (idle - self.idle_start) / elapsed_ms.max(1.0);
                self.idle_start = idle;
                Some(busy.clamp(0.0, 1.0))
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

/// Whether the battery holds the scene at the lowest level: always on battery,
/// unless the user chose to keep the charger's pace (`TTFX_BG_ON_BATTERY=full`).
fn held_on_battery(supplies: &Path) -> bool {
    battery_holds(std::env::var("TTFX_BG_ON_BATTERY").ok().as_deref()) && on_battery(supplies)
}

fn battery_holds(choice: Option<&str>) -> bool {
    choice.map(str::trim) != Some("full")
}

/// A chosen limit gives way to the lowest level for as long as the charger is out.
fn hold_battery_floor(fps: f64) {
    std::thread::Builder::new()
        .name("ttfx-fps-power".into())
        .spawn(move || loop {
            set_cap(if held_on_battery(Path::new(POWER_SUPPLIES)) { LEVELS[0] } else { fps });
            std::thread::sleep(PERIOD);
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
    match mode {
        Mode::Unlimited => CAP_MILLI.store(0, Ordering::Relaxed),
        Mode::Fixed(fps) => {
            set_cap(fps);
            if fps > LEVELS[0] {
                hold_battery_floor(fps);
            }
        }
        Mode::Auto => {
            let supplies = Path::new(POWER_SUPPLIES);
            let mut battery = held_on_battery(supplies);
            let remembered =
                move |memory: &Option<PathBuf>| memory.as_deref().and_then(recall).unwrap_or(AUTO_START_FPS).min(top);
            let first = if battery { LEVELS[0] } else { remembered(&memory) };
            set_cap(first);
            let budget = budget_from_env("TTFX_BG_CPU_BUDGET", (DEFAULT_BUDGET * work.max(1.0)).min(MAX_BUDGET));
            let gpu_budget = budget_from_env("TTFX_BG_GPU_BUDGET", DEFAULT_GPU_BUDGET);
            let meter = GpuMeter::find_any(Path::new("/sys/class/drm"));
            log(format!(
                "fps governor: auto up to {top} fps, budget {:.1}% of one core{}, starting at {first} fps{}",
                budget * 100.0,
                meter.as_ref().map_or(String::new(), |m| format!(" and {:.0}% of the GPU ({})", gpu_budget * 100.0, m.describe())),
                density.as_ref().map_or(String::new(), |d| format!(", grid auto{:+}", d.density)),
            ));
            std::thread::Builder::new()
                .name("ttfx-fps-gov".into())
                .spawn(move || {
                    let mut gpu = meter.map(GpuSampler::new);
                    let mut last_cpu = process_cpu_us();
                    let mut last_ticks = TICKS.load(Ordering::Relaxed);
                    let mut periods = 0u32;
                    let mut cpu_ema: Option<f64> = None;
                    let mut gpu_ema: Option<f64> = None;
                    let mut up_streak = 0u32;
                    // Each period's density verdict, while they all point the same way.
                    let mut verdicts: Vec<i32> = Vec::new();
                    let mut learned = false;
                    let ema = |prev: Option<f64>, sample: f64| prev.map_or(sample, |p| p + EMA_ALPHA * (sample - p));
                    loop {
                        for _ in 0..PERIOD.as_secs() {
                            std::thread::sleep(Duration::from_secs(1));
                            if let Some(g) = gpu.as_mut() {
                                g.sample();
                            }
                        }
                        let cpu = process_cpu_us();
                        let ticks = TICKS.load(Ordering::Relaxed);
                        let (d_cpu, d_ticks) = (cpu - last_cpu, ticks - last_ticks);
                        last_cpu = cpu;
                        last_ticks = ticks;
                        let gpu_busy = gpu.as_mut().and_then(GpuSampler::take);
                        periods += 1;
                        let unplugged = held_on_battery(supplies);
                        if unplugged != battery {
                            battery = unplugged;
                            let cap = if battery { LEVELS[0] } else { remembered(&memory) };
                            up_streak = 0;
                            set_cap(cap);
                            log(format!("fps governor: {} power, {cap} fps", if battery { "battery" } else { "mains" }));
                        }
                        if battery {
                            continue;
                        }
                        // Paused (covered, locked, screen off) or still warming up: no data.
                        if periods <= WARMUP_PERIODS || d_ticks < MIN_TICKS_PER_PERIOD {
                            continue;
                        }
                        let fps_now = d_ticks as f64 / PERIOD.as_secs_f64();
                        let cpu_cost = ema(cpu_ema, d_cpu as f64 / d_ticks as f64);
                        cpu_ema = Some(cpu_cost);
                        if let Some(busy) = gpu_busy {
                            gpu_ema = Some(ema(gpu_ema, busy / fps_now));
                        }
                        let affordable = affordable_fps(cpu_cost, budget, gpu_ema, gpu_budget);
                        let current = cap().unwrap_or(AUTO_START_FPS);
                        let mut next = pick_level(current, affordable, top);
                        if next > current {
                            up_streak += 1;
                            if up_streak < UP_PERIODS {
                                next = current;
                            }
                        } else {
                            up_streak = 0;
                        }
                        if (next - current).abs() >= 0.5 {
                            up_streak = 0;
                            set_cap(next);
                            if let Some(path) = memory.as_deref() {
                                remember(path, next);
                            }
                            log(format!(
                                "fps governor: {current:.0} -> {next:.0} fps ({cpu_cost:.0} us/frame, {:.1}% cpu{} over {d_ticks} frames; affordable cpu {:.0} gpu {:.0})",
                                d_cpu as f64 / PERIOD.as_micros() as f64 * 100.0,
                                gpu_busy.map_or(String::new(), |b| format!(", gpu {:.0}% busy", b * 100.0)),
                                affordable.cpu,
                                affordable.gpu,
                            ));
                        }
                        // Once per run: a scene on its way up or down has not settled yet.
                        if let Some(d) = density.as_ref().filter(|_| !learned) {
                            let verdict = density_verdict(d.density, next, top, affordable);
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
        std::fs::write(&path, "57\n").unwrap();
        assert_eq!(recall(&path), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_old_machine_holds_24() {
        // mbp-intel: 1.3 to 2.5 ms of process CPU per frame with the 8% budget.
        for cost in [1700.0, 2100.0, 2500.0, 3300.0] {
            assert_eq!(next_cap(24.0, cost, 0.08, 60.0), 24.0, "{cost}");
        }
    }

    #[test]
    fn a_heavy_effect_steps_down_one_level() {
        assert_eq!(next_cap(24.0, 4000.0, 0.08, 60.0), 20.0);
        assert_eq!(next_cap(20.0, 10_000.0, 0.05, 60.0), 20.0);
    }

    #[test]
    fn a_fast_machine_climbs_to_the_display_rate_and_no_further() {
        // 300 us per frame within 5% affords 166 fps: 90 fits with margin, 120 does not.
        assert_eq!(next_cap(AUTO_START_FPS, 300.0, 0.05, 60.0), 60.0);
        assert_eq!(next_cap(AUTO_START_FPS, 300.0, 0.05, 144.0), 90.0);
        assert_eq!(next_cap(AUTO_START_FPS, 100.0, 0.25, 120.0), 120.0);
        assert_eq!(next_cap(AUTO_START_FPS, 100.0, 0.25, 144.0), 144.0);
        // A ceiling above the display comes down to it.
        assert_eq!(next_cap(120.0, 100.0, 0.25, 60.0), 60.0);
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
        assert_eq!(pick_level(AUTO_START_FPS, a, 60.0), 24.0);
        assert_eq!(density_verdict(0, 24.0, 60.0, a), 0);
    }

    #[test]
    fn room_at_the_display_rate_buys_finer_grids() {
        let cpu = |fps: f64| Affordable { cpu: fps, gpu: f64::INFINITY };
        // A grid gets 0.3 of the budget: at 60 fps a step needs
        // 60 x 1.15 x 1.4 / 0.3 = 322 affordable, two need 451.
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(300.0)), 0);
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(330.0)), 1);
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(460.0)), 2);
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(100_000.0)), MAX_LEARNED_DENSITY);
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(f64::INFINITY)), MAX_LEARNED_DENSITY);
        assert_eq!(density_verdict(1, 60.0, 60.0, cpu(330.0)), 2, "counts from the grid it runs");
        // A grid that costs more than its share comes back down, even at the display's rate.
        assert_eq!(density_verdict(2, 60.0, 60.0, cpu(200.0)), 1);
        assert_eq!(density_verdict(2, 60.0, 60.0, cpu(100.0)), 0);
        assert_eq!(density_verdict(1, 60.0, 60.0, cpu(250.0)), 1, "holds between the two thresholds");
        // The M2 at 120 Hz: 1.24 ms a frame within a quarter of a core affords 202 fps.
        assert_eq!(density_verdict(0, 120.0, 120.0, cpu(202.0)), 0);
        // Sand Clock Zen on a Ryzen 5900X: 0.67 ms a frame affords 373 fps, one step.
        assert_eq!(density_verdict(0, 60.0, 60.0, cpu(373.0)), 1);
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
        assert_eq!(rest.ceiling(at(28.5), Some((0.5, 0.5)), 0.0, 0.0, false, true, 20.0), 20.0);
    }

    #[test]
    fn stepping_up_needs_margin_and_stepping_down_needs_excess() {
        // 1.0 ms affords 50 fps: not 1.6 x 60, so 40 holds; 30 needs 64 to step up.
        assert_eq!(next_cap(40.0, 1000.0, 0.05, 60.0), 40.0);
        assert_eq!(next_cap(30.0, 1000.0, 0.05, 60.0), 30.0);
        assert_eq!(next_cap(30.0, 700.0, 0.05, 60.0), 40.0);
        // 1.3 ms affords 38 fps: below 0.9 x 40 only once under 36.
        assert_eq!(next_cap(40.0, 1300.0, 0.05, 60.0), 40.0);
        assert_eq!(next_cap(40.0, 1400.0, 0.05, 60.0), 30.0);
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
        assert_eq!(pick_level(30.0, affordable_fps(1600.0, 0.08, None, 0.30), 60.0), 30.0);
        assert_eq!(pick_level(30.0, affordable_fps(1000.0, 0.08, None, 0.30), 60.0), 40.0);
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
}
