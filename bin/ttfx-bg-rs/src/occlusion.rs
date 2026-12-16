//! Pause producers while their background cannot be seen.
//!
//! A background is hidden when the session is locked, its monitor is off, or
//! the monitor's active workspace shows a fullscreen window. Hyprland reports
//! fullscreen and workspace changes on its event socket; locking and DPMS send
//! no event, so the state is also rechecked every few seconds.
//!
//! A background is covered when tiled windows fill the monitor's workspace
//! (or a special workspace is open over it, or windows of any kind, floating
//! ones included, leave less than `COVERED_VISIBLE` of it on show): it only
//! shows in the gaps and through translucent windows, so scenes need not run
//! at full rate.
//!
//! With the `omarchy-hyprland-ambient` plugin loaded, Hyprland answers
//! `j/ambient` on its request socket and sends `ambient` and `ambient_rects`
//! events: per monitor, its state and the parts of the output no opaque
//! window covers (`opaque_visible_rects`, output-local logical pixels). Those
//! rectangles let producers skip shading cells nobody can see and let the GPU
//! layer skip drawing and reporting them. Without the plugin (an older
//! Hyprland, or the plugin not installed) the client list cannot tell an
//! opaque window from a translucent or blurred one, so the whole output is
//! treated as visible: nothing is ever culled under a window that may show
//! the background through it.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// Without the plugin, a monitor whose windows leave less than this share of
/// it on show counts as covered.
pub const COVERED_VISIBLE: f64 = 0.10;

/// Periodic recheck while connected to `.socket2.sock` (for DPMS/lock changes
/// that emit no socket event).
const RECHECK: Duration = Duration::from_secs(15);
/// Retry cadence while disconnected from `.socket2.sock`.
const RECONNECT_BACKOFF: Duration = Duration::from_secs(3);

fn hidden_set() -> &'static Mutex<HashSet<String>> {
    static HIDDEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    HIDDEN.get_or_init(|| Mutex::new(HashSet::new()))
}

fn hidden_cv() -> &'static Condvar {
    static CV: OnceLock<Condvar> = OnceLock::new();
    CV.get_or_init(Condvar::new)
}

type WakeupCallback = Arc<dyn Fn() + Send + Sync>;

struct WakeupRegistry {
    next_id: u64,
    callbacks: Vec<(u64, WakeupCallback)>,
}

fn wakeups() -> &'static Mutex<WakeupRegistry> {
    static WAKEUPS: OnceLock<Mutex<WakeupRegistry>> = OnceLock::new();
    WAKEUPS.get_or_init(|| Mutex::new(WakeupRegistry { next_id: 1, callbacks: Vec::new() }))
}

/// Unregisters a wakeup callback when dropped.
pub struct WakeupGuard(u64);

impl Drop for WakeupGuard {
    fn drop(&mut self) {
        if let Ok(mut reg) = wakeups().lock() {
            reg.callbacks.retain(|(id, _)| *id != self.0);
        }
    }
}

/// Register a callback invoked whenever visibility or `opaque_visible_rects`
/// (`rects_gen`) changes on any monitor.
pub fn register_wakeup(cb: WakeupCallback) -> WakeupGuard {
    let mut reg = wakeups().lock().unwrap_or_else(|e| e.into_inner());
    let id = reg.next_id;
    reg.next_id = reg.next_id.wrapping_add(1).max(1);
    reg.callbacks.push((id, cb));
    WakeupGuard(id)
}

fn notify_wakeups() {
    let list: Vec<WakeupCallback> = wakeups()
        .lock()
        .map(|reg| reg.callbacks.iter().map(|(_, cb)| cb.clone()).collect())
        .unwrap_or_default();
    for cb in list {
        cb();
    }
}

thread_local! {
    static MONITOR: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Bind the calling producer thread to a monitor connector (e.g. "eDP-1").
pub fn set_current(connector: Option<String>) {
    MONITOR.with(|m| *m.borrow_mut() = connector);
}

/// The monitor connector bound to the calling thread, if any.
pub fn current_monitor() -> Option<String> {
    MONITOR.with(|m| m.borrow().clone())
}

fn covered() -> &'static Mutex<HashSet<String>> {
    static COVERED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    COVERED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// What a monitor shows of its background beyond hidden/covered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MonitorView {
    /// Parts of the output no opaque window covers, normalised to the
    /// output (`[x, y, w, h]` in 0..1). `None` is the whole output: always so
    /// without the plugin. `Some(empty)` means nothing needs drawing.
    pub opaque_visible_rects: Option<Vec<[f32; 4]>>,
    /// Bumped whenever `opaque_visible_rects` changes.
    pub rects_gen: u64,
    /// The plugin's verdict on whether the cursor is over a window.
    pub cursor_over_window: Option<bool>,
    /// Without the plugin: mapped windows on the active (and special)
    /// workspace, normalised to the output, to test the pointer against.
    pub windows: Vec<[f32; 4]>,
}

fn views() -> &'static Mutex<HashMap<String, MonitorView>> {
    static VIEWS: OnceLock<Mutex<HashMap<String, MonitorView>>> = OnceLock::new();
    VIEWS.get_or_init(|| Mutex::new(HashMap::new()))
}

static RECTS_GEN: AtomicU64 = AtomicU64::new(0);
/// Monotonic counter bumped after `views()` updates visible rectangles or
/// the monitor set so `wl_layer` can skip locking `views()` when unchanged.
static VIEW_GEN: AtomicU64 = AtomicU64::new(0);

/// Generation counter bumped whenever any monitor's visible rectangles or
/// monitor membership changes.
#[allow(dead_code)]
pub fn view_generation() -> u64 {
    VIEW_GEN.load(Ordering::Acquire)
}

/// The view of a monitor by connector name, if Hyprland reported one.
pub fn view_of(connector: &str) -> Option<MonitorView> {
    views().lock().ok()?.get(connector).cloned()
}

/// The view of the calling producer's monitor.
pub fn current_view() -> Option<MonitorView> {
    MONITOR.with(|m| m.borrow().as_deref().and_then(view_of))
}

/// Whether a normalised point lies in any of `boxes` (`[x, y, w, h]`).
pub fn boxes_contain(boxes: &[[f32; 4]], x: f32, y: f32) -> bool {
    boxes.iter().any(|b| x >= b[0] && y >= b[1] && x < b[0] + b[2] && y < b[1] + b[3])
}

/// Whether a point, normalised to the calling producer's monitor, is over a
/// mapped window of its active or special workspace (the fallback test when
/// the plugin is absent).
pub fn point_over_window(x_norm: f32, y_norm: f32) -> bool {
    current_view().is_some_and(|v| boxes_contain(&v.windows, x_norm, y_norm))
}

/// Fraction of the output left unoccluded (`0.0..=1.0`) for `view`.
/// Uses `opaque_visible_rects` when the Hyprland plugin provides them, else
/// `1.0 - union_area(windows)` in the client-list fallback.
pub fn unoccluded_fraction_of(view: &MonitorView) -> f64 {
    let to_boxes = |rects: &[[f32; 4]]| -> Vec<[f64; 4]> {
        rects
            .iter()
            .filter(|r| r.iter().all(|v| v.is_finite()) && r[2] > 0. && r[3] > 0.)
            .map(|r| {
                let x0 = (r[0] as f64).clamp(0., 1.);
                let y0 = (r[1] as f64).clamp(0., 1.);
                let x1 = ((r[0] + r[2]) as f64).clamp(0., 1.);
                let y1 = ((r[1] + r[3]) as f64).clamp(0., 1.);
                [x0, y0, x1, y1]
            })
            .filter(|b| b[2] > b[0] && b[3] > b[1])
            .collect()
    };
    if let Some(rects) = view.opaque_visible_rects.as_ref() {
        if rects.is_empty() {
            return 0.0;
        }
        return union_area(&to_boxes(rects)).clamp(0.0, 1.0);
    }
    if view.windows.is_empty() {
        return 1.0;
    }
    (1.0 - union_area(&to_boxes(&view.windows))).clamp(0.0, 1.0)
}

/// Fraction of the calling producer's monitor left unoccluded (`0.0..=1.0`).
/// Returns `1.0` when unbound or without Hyprland state.
pub fn unoccluded_fraction() -> f64 {
    current_view().map_or(1.0, |v| unoccluded_fraction_of(&v))
}

/// Whether the user is working in an application window rather than on the
/// bare desktop: the plugin's verdict when it is loaded, else the pointer
/// (normalised to the producer's monitor) tested against the window boxes.
pub fn current_cursor_over_window(point: Option<(f32, f32)>) -> bool {
    let Some(view) = current_view() else { return false };
    match view.cursor_over_window {
        Some(over) => over,
        None => point.is_some_and(|(x, y)| point_over_window(x, y)),
    }
}

/// Which cells of a `cols x rows` grid the opaque-visible rectangles reach.
/// One bit per cell plus each row's visible spans; built once per change of
/// the rectangles, read per cell by producers.
#[derive(Clone, Debug, PartialEq)]
pub struct VisibleMask {
    cols: usize,
    rows: usize,
    bits: Vec<u64>,
    spans: Vec<Vec<(usize, usize)>>,
    visible: usize,
}

impl VisibleMask {
    /// Cells any rectangle touches, grown by `margin` cells on every side so
    /// a window moving a little never uncovers a cell that was not drawn.
    pub fn from_rects(cols: usize, rows: usize, rects: &[[f32; 4]], margin: usize) -> Self {
        let mut spans: Vec<Vec<(usize, usize)>> = vec![Vec::new(); rows];
        for r in rects {
            if !r.iter().all(|v| v.is_finite()) || r[2] <= 0. || r[3] <= 0. {
                continue;
            }
            let axis = |lo: f32, len: f32, n: usize| {
                let a = ((lo * n as f32).floor() as i64 - margin as i64).clamp(0, n as i64) as usize;
                let b = (((lo + len) * n as f32).ceil() as i64 + margin as i64).clamp(0, n as i64) as usize;
                (a, b)
            };
            let (x0, x1) = axis(r[0], r[2], cols);
            let (y0, y1) = axis(r[1], r[3], rows);
            if x0 >= x1 {
                continue;
            }
            for row in &mut spans[y0..y1] {
                row.push((x0, x1));
            }
        }
        let mut bits = vec![0u64; (cols * rows).div_ceil(64)];
        let mut visible = 0;
        for (y, row) in spans.iter_mut().enumerate() {
            row.sort_unstable();
            let mut merged: Vec<(usize, usize)> = Vec::with_capacity(row.len());
            for &(a, b) in row.iter() {
                match merged.last_mut() {
                    Some(last) if a <= last.1 => last.1 = last.1.max(b),
                    _ => merged.push((a, b)),
                }
            }
            for &(a, b) in &merged {
                visible += b - a;
                for x in a..b {
                    let i = y * cols + x;
                    bits[i / 64] |= 1 << (i % 64);
                }
            }
            *row = merged;
        }
        Self { cols, rows, bits, spans, visible }
    }
    pub fn dims(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }
    /// Whether row-major cell index `i` is visible.
    #[inline]
    pub fn index_visible(&self, i: usize) -> bool {
        (self.bits[i / 64] >> (i % 64)) & 1 != 0
    }
    #[inline]
    // The binary uses a subset of this API; the library exposes all of it.
    #[allow(dead_code)]
    pub fn visible(&self, x: usize, y: usize) -> bool {
        x < self.cols && y < self.rows && self.index_visible(y * self.cols + x)
    }
    /// The visible `[x0, x1)` spans of row `y`, ascending.
    pub fn row_spans(&self, y: usize) -> &[(usize, usize)] {
        self.spans.get(y).map_or(&[], Vec::as_slice)
    }
    #[allow(dead_code)]
    pub fn visible_cells(&self) -> usize {
        self.visible
    }
    pub fn all_visible(&self) -> bool {
        self.visible == self.cols * self.rows
    }
    #[allow(dead_code)]
    pub fn none_visible(&self) -> bool {
        self.visible == 0
    }
}

/// Safety margin, in cells, around the opaque-visible rectangles: a window
/// moving between two updates, or the rounded corners of one the plugin
/// counts as opaque, never uncover a cell that was not drawn. The GPU layer
/// pads its rectangles by the same number of cells.
pub const MASK_MARGIN: usize = 2;

thread_local! {
    static MASK: RefCell<Option<(u64, usize, usize, Option<Arc<VisibleMask>>)>> = const { RefCell::new(None) };
}

/// The visible mask of the calling producer's monitor for a `cols x rows`
/// grid, rebuilt only when the rectangles or the grid change. `None` means
/// every cell is visible (no plugin, nothing covered, or an unbound thread),
/// at no cost per cell.
pub fn current_mask(cols: usize, rows: usize) -> Option<Arc<VisibleMask>> {
    let view = current_view()?;
    let rects = view.opaque_visible_rects.as_ref()?;
    MASK.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((gen, c, r, mask)) = cache.as_ref() {
            if *gen == view.rects_gen && *c == cols && *r == rows {
                return mask.clone();
            }
        }
        let mask = VisibleMask::from_rects(cols, rows, rects, MASK_MARGIN);
        let mask = (!mask.all_visible()).then(|| Arc::new(mask));
        *cache = Some((view.rects_gen, cols, rows, mask.clone()));
        mask
    })
}

fn current_in(set: &Mutex<HashSet<String>>) -> bool {
    MONITOR.with(|m| m.borrow().as_ref().is_some_and(|name| set.lock().map(|h| h.contains(name)).unwrap_or(false)))
}

fn current_hidden() -> bool {
    current_in(hidden_set())
}

/// True while the calling thread's bound monitor is hidden. Unbound threads
/// are never hidden.
pub fn hidden() -> bool {
    current_hidden()
}

/// True while a specific monitor connector is hidden.
pub fn monitor_hidden(connector: &str) -> bool {
    hidden_set().lock().map(|h| h.contains(connector)).unwrap_or(false)
}

/// True while windows cover the calling producer's monitor. Unbound threads,
/// and any without Hyprland, are never covered.
pub fn current_covered() -> bool {
    current_in(covered())
}

/// Wake all threads currently blocked in `wait_while_hidden` (e.g. after
/// setting a `stop` flag to true). Acquires the hidden mutex so no wakeup can
/// be lost between a waiter checking `stop` and entering `Condvar::wait`.
pub fn notify_stop() {
    let _guard = hidden_set().lock();
    hidden_cv().notify_all();
}

/// Return free malloc pages to the kernel, e.g. after a producer drops its
/// per-cell buffers for the time its output is hidden.
pub fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        // SAFETY: `malloc_trim` is thread-safe in glibc.
        unsafe {
            malloc_trim(0);
        }
    }
}

/// Block the producer while its monitor is hidden. Returns at once when
/// visible or when `stop` is set.
pub fn wait_while_hidden(stop: &AtomicBool) {
    let Some(name) = current_monitor() else { return };
    let mut guard = match hidden_set().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut logged = false;
    while !stop.load(Ordering::Acquire) && guard.contains(&name) {
        if !logged {
            logged = true;
            eprintln!("paused on {name}");
        }
        guard = match hidden_cv().wait(guard) {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
    }
    if logged {
        eprintln!("resumed on {name}");
    }
}

fn hypr_dir() -> Option<PathBuf> {
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
    let uid = unsafe { libc::getuid() };
    let bases = [
        std::env::var("XDG_RUNTIME_DIR").ok().map(|d| PathBuf::from(d).join("hypr")),
        Some(PathBuf::from(format!("/run/user/{uid}/hypr"))),
    ];
    for base in bases.into_iter().flatten() {
        if let Some(sig) = &signature {
            let dir = base.join(sig);
            if dir.join(".socket2.sock").exists() {
                return Some(dir);
            }
        }
        // No signature in the environment: newest running instance.
        let Ok(entries) = std::fs::read_dir(&base) else { continue };
        let newest = entries.flatten()
            .filter(|e| e.path().join(".socket2.sock").exists())
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
        if let Some(entry) = newest {
            return Some(entry.path());
        }
    }
    None
}

fn request(dir: &std::path::Path, command: &str) -> Option<serde_json::Value> {
    let mut stream = UnixStream::connect(dir.join(".socket.sock")).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.write_all(command.as_bytes()).ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    serde_json::from_str(&reply).ok()
}

/// Everything one refresh learns.
#[derive(Debug, Default, PartialEq)]
struct Snapshot {
    /// Monitors nothing can see.
    hidden: HashSet<String>,
    /// Monitors windows cover.
    covered: HashSet<String>,
    views: HashMap<String, MonitorView>,
    /// Whether the plugin answered.
    plugin: bool,
}

/// The plugin's answer when it is loaded, else the client-list fallback.
fn monitor_states(dir: &std::path::Path) -> Option<Snapshot> {
    if let Some(snapshot) = request(dir, "j/ambient").as_ref().and_then(classify_ambient) {
        return Some(snapshot);
    }
    let monitors = request(dir, "j/monitors")?;
    let workspaces = request(dir, "j/workspaces")?;
    let clients = request(dir, "j/clients").unwrap_or_default();
    Some(classify_full(&monitors, &workspaces, &clients))
}

/// `[x, y, w, h]` from a JSON array of four numbers.
fn rect4(v: &serde_json::Value) -> Option<[f64; 4]> {
    let a = v.as_array()?;
    if a.len() != 4 {
        return None;
    }
    let mut r = [0.; 4];
    for (out, n) in r.iter_mut().zip(a) {
        *out = n.as_f64().filter(|n| n.is_finite())?;
    }
    Some(r)
}

/// Output-local logical rectangles normalised to an output `w x h`, clipped to it.
fn normalise(rects: &[serde_json::Value], w: f64, h: f64) -> Vec<[f32; 4]> {
    rects.iter().filter_map(rect4).filter_map(|r| {
        let x0 = (r[0] / w).clamp(0., 1.);
        let y0 = (r[1] / h).clamp(0., 1.);
        let x1 = ((r[0] + r[2]) / w).clamp(0., 1.);
        let y1 = ((r[1] + r[3]) / h).clamp(0., 1.);
        (x1 > x0 && y1 > y0).then(|| [x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32])
    }).collect()
}

/// The plugin's `j/ambient` reply: a non-empty array of monitor objects, each
/// with a name and a state. Anything else (an unknown request answered in
/// text, an empty list) means the plugin is not there.
fn classify_ambient(reply: &serde_json::Value) -> Option<Snapshot> {
    let monitors = reply.as_array().filter(|a| !a.is_empty())?;
    let mut snapshot = Snapshot { plugin: true, ..Snapshot::default() };
    for m in monitors {
        let name = m["name"].as_str()?.to_string();
        let state = m["state"].as_str()?;
        let hidden = matches!(state, "off" | "locked" | "fullscreen");
        if hidden {
            snapshot.hidden.insert(name.clone());
        }
        if state == "covered" {
            snapshot.covered.insert(name.clone());
        }
        let size = rect4(&m["output_box"]).filter(|b| b[2] > 0. && b[3] > 0.);
        let opaque_visible_rects = if hidden {
            // Nothing of the background shows; revealing it bumps the generation.
            Some(Vec::new())
        } else {
            match (m["opaque_visible_rects"].as_array(), size) {
                (Some(rects), Some(b)) => Some(normalise(rects, b[2], b[3])),
                // Without the output's size the rectangles cannot be placed.
                (Some(rects), None) if rects.is_empty() => Some(Vec::new()),
                _ => None,
            }
        };
        snapshot.views.insert(name, MonitorView {
            opaque_visible_rects,
            rects_gen: 0,
            cursor_over_window: m["cursor_over_window"].as_bool(),
            windows: Vec::new(),
        });
    }
    Some(snapshot)
}

/// A monitor's logical box in global layout coordinates.
fn logical_box(m: &serde_json::Value) -> Option<[f64; 4]> {
    let scale = m["scale"].as_f64().filter(|s| s.is_finite() && *s > 0.)?;
    let (mut w, mut h) = (m["width"].as_f64()? / scale, m["height"].as_f64()? / scale);
    if m["transform"].as_u64().unwrap_or(0) % 2 == 1 {
        std::mem::swap(&mut w, &mut h);
    }
    (w > 0. && h > 0.).then(|| [m["x"].as_f64().unwrap_or(0.), m["y"].as_f64().unwrap_or(0.), w, h])
}

/// Area of the union of axis-aligned rectangles `[x0, y0, x1, y1]`.
fn union_area(rects: &[[f64; 4]]) -> f64 {
    let mut xs: Vec<f64> = rects.iter().flat_map(|r| [r[0], r[2]]).collect();
    xs.sort_by(f64::total_cmp);
    xs.dedup();
    let mut area = 0.;
    for pair in xs.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let mut ys: Vec<(f64, f64)> = rects.iter().filter(|r| r[0] <= a && r[2] >= b).map(|r| (r[1], r[3])).collect();
        ys.sort_by(|p, q| p.0.total_cmp(&q.0));
        let (mut covered, mut end) = (0., f64::NEG_INFINITY);
        for (lo, hi) in ys {
            let lo = lo.max(end);
            if hi > lo {
                covered += hi - lo;
                end = hi;
            }
        }
        area += covered * (b - a);
    }
    area
}

/// Share of a monitor box `[x, y, w, h]` that windows `[x, y, w, h]` (global
/// logical coordinates) leave on show.
pub fn visible_fraction(monitor: [f64; 4], windows: &[[f64; 4]]) -> f64 {
    let [mx, my, mw, mh] = monitor;
    if mw <= 0. || mh <= 0. {
        return 1.;
    }
    let clipped: Vec<[f64; 4]> = windows.iter().filter_map(|w| {
        let (x0, y0) = (w[0].max(mx), w[1].max(my));
        let (x1, y1) = ((w[0] + w[2]).min(mx + mw), (w[1] + w[3]).min(my + mh));
        (x1 > x0 && y1 > y0).then_some([x0, y0, x1, y1])
    }).collect();
    (1. - union_area(&clipped) / (mw * mh)).clamp(0., 1.)
}

/// The fallback without the plugin: hidden and covered monitors from the
/// monitor, workspace and client lists, and each monitor's window boxes for
/// the pointer test. Every output stays wholly visible for culling.
fn classify_full(monitors: &serde_json::Value, workspaces: &serde_json::Value, clients: &serde_json::Value) -> Snapshot {
    let (hidden, mut covered) = classify(monitors, workspaces, clients);
    let none = Vec::new();
    let mut views = HashMap::new();
    for m in monitors.as_array().unwrap_or(&none) {
        let Some(name) = m["name"].as_str() else { continue };
        let Some(bx) = logical_box(m) else { continue };
        let active = m["activeWorkspace"]["id"].as_i64();
        let special = m["specialWorkspace"]["id"].as_i64().filter(|id| *id != 0);
        let monitor_id = m["id"].as_i64();
        let shown: Vec<[f64; 4]> = clients.as_array().unwrap_or(&none).iter()
            .filter(|c| c["hidden"].as_bool() != Some(true) && c["mapped"].as_bool() != Some(false))
            .filter(|c| {
                let ws = c["workspace"]["id"].as_i64();
                (ws.is_some() && (ws == active || ws == special))
                    || (c["pinned"].as_bool() == Some(true) && monitor_id.is_some() && c["monitor"].as_i64() == monitor_id)
            })
            .filter_map(|c| {
                let at = c["at"].as_array()?;
                let size = c["size"].as_array()?;
                let r = [at.first()?.as_f64()?, at.get(1)?.as_f64()?, size.first()?.as_f64()?, size.get(1)?.as_f64()?];
                (r.iter().all(|v| v.is_finite()) && r[2] > 0. && r[3] > 0.).then_some(r)
            })
            .collect();
        // Floating windows count too: a big one hides the background as well
        // as a tiled one does.
        if visible_fraction(bx, &shown) < COVERED_VISIBLE {
            covered.insert(name.to_string());
        }
        let windows = shown.iter().filter_map(|w| {
            let x0 = ((w[0] - bx[0]) / bx[2]).clamp(0., 1.);
            let y0 = ((w[1] - bx[1]) / bx[3]).clamp(0., 1.);
            let x1 = ((w[0] + w[2] - bx[0]) / bx[2]).clamp(0., 1.);
            let y1 = ((w[1] + w[3] - bx[1]) / bx[3]).clamp(0., 1.);
            (x1 > x0 && y1 > y0).then(|| [x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32])
        }).collect();
        views.insert(name.to_string(), MonitorView { opaque_visible_rects: None, rects_gen: 0, cursor_over_window: None, windows });
    }
    Snapshot { hidden, covered, views, plugin: false }
}

fn classify(monitors: &serde_json::Value, workspaces: &serde_json::Value, clients: &serde_json::Value) -> (HashSet<String>, HashSet<String>) {
    let none = Vec::new();
    let monitors = monitors.as_array().unwrap_or(&none);
    let fullscreen: HashSet<i64> = workspaces.as_array().unwrap_or(&none).iter()
        .filter(|w| w["hasfullscreen"].as_bool() == Some(true))
        .filter_map(|w| w["id"].as_i64())
        .collect();
    // A tiled window fills its workspace but for the gaps; a floating one
    // may be small, so it leaves the background on show.
    let tiled: HashSet<i64> = clients.as_array().unwrap_or(&none).iter()
        .filter(|c| c["floating"].as_bool() == Some(false) && c["hidden"].as_bool() != Some(true) && c["mapped"].as_bool() != Some(false))
        .filter_map(|c| c["workspace"]["id"].as_i64())
        .collect();
    let locked = monitors.iter().any(|m| {
        m["solitaryBlockedBy"].as_array()
            .is_some_and(|reasons| reasons.iter().any(|r| r.as_str() == Some("LOCK")))
    });
    let name = |m: &serde_json::Value| m["name"].as_str().map(str::to_string);
    let hidden = monitors.iter()
        .filter(|m| {
            locked
                || m["dpmsStatus"].as_bool() == Some(false)
                || m["activeWorkspace"]["id"].as_i64().is_some_and(|id| fullscreen.contains(&id))
        })
        .filter_map(name)
        .collect();
    let covered = monitors.iter()
        .filter(|m| {
            m["activeWorkspace"]["id"].as_i64().is_some_and(|id| tiled.contains(&id))
                || m["specialWorkspace"]["id"].as_i64().is_some_and(|id| id != 0)
        })
        .filter_map(name)
        .collect();
    (hidden, covered)
}

/// Store a snapshot: each monitor whose rectangles changed gets a new
/// generation, so consumers know to rebuild masks and repaint what shows.
fn apply(snapshot: Snapshot) {
    let Snapshot { hidden: next, covered: under, views: mut fresh, plugin } = snapshot;
    static PLUGIN: OnceLock<Mutex<Option<bool>>> = OnceLock::new();
    if let Ok(mut last) = PLUGIN.get_or_init(|| Mutex::new(None)).lock() {
        if *last != Some(plugin) {
            *last = Some(plugin);
            eprintln!("occlusion: {}", if plugin {
                "omarchy-hyprland-ambient plugin found; culling under opaque windows"
            } else {
                "no ambient plugin; whole outputs stay visible"
            });
        }
    }
    let mut rects_changed = false;
    if let Ok(mut current) = views().lock() {
        rects_changed = assign_gens(&current, &mut fresh);
        *current = fresh;
    }
    if rects_changed {
        VIEW_GEN.fetch_add(1, Ordering::Release);
    }
    let mut hidden_changed = false;
    if let Ok(mut current) = hidden_set().lock() {
        if *current != next {
            *current = next;
            hidden_changed = true;
        }
    }
    if let Ok(mut current) = covered().lock() {
        *current = under;
    }
    if hidden_changed {
        hidden_cv().notify_all();
    }
    if hidden_changed || rects_changed {
        notify_wakeups();
    }
}

/// Keep each monitor's generation while its rectangles stay the same; give
/// it a new, larger one (process-wide monotonic) when they change.
/// Returns true if any monitor's visible rectangles changed or monitors were
/// added/removed.
fn assign_gens(current: &HashMap<String, MonitorView>, fresh: &mut HashMap<String, MonitorView>) -> bool {
    let mut changed = current.len() != fresh.len();
    for (name, view) in fresh.iter_mut() {
        view.rects_gen = match current.get(name) {
            Some(old) if old.opaque_visible_rects == view.opaque_visible_rects => old.rects_gen,
            _ => {
                changed = true;
                RECTS_GEN.fetch_add(1, Ordering::Relaxed) + 1
            }
        };
    }
    changed
}

fn refresh(dir: &std::path::Path) {
    if let Some(snapshot) = monitor_states(dir) {
        apply(snapshot);
    }
}

fn relevant(event: &str) -> bool {
    let name = event.split(">>").next().unwrap_or("");
    matches!(name, "fullscreen" | "workspace" | "workspacev2" | "focusedmon" | "focusedmonv2"
        | "activespecial" | "activespecialv2" | "monitoradded" | "monitoraddedv2"
        | "monitorremoved" | "monitorremovedv2" | "closewindow" | "movewindow" | "movewindowv2"
        | "openwindow" | "changefloatingmode" | "pin" | "ambient" | "ambient_rects")
}

/// Start the watcher once per process. Without Hyprland nothing is ever hidden.
pub fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let Some(dir) = hypr_dir() else {
            eprintln!("occlusion: Hyprland socket not found; never pausing");
            return;
        };
        let spawned = std::thread::Builder::new().name("ttfx-occlusion".into()).spawn(move || loop {
            refresh(&dir);
            let Ok(stream) = UnixStream::connect(dir.join(".socket2.sock")) else {
                std::thread::sleep(RECONNECT_BACKOFF);
                continue;
            };
            let _ = stream.set_read_timeout(Some(RECHECK));
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if relevant(line.trim_end()) {
                            refresh(&dir);
                        }
                    }
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                        refresh(&dir);
                    }
                    Err(_) => break,
                }
            }
        });
        if let Err(error) = spawned {
            eprintln!("occlusion: watcher unavailable: {error}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_visibility_events_trigger_a_refresh() {
        assert!(relevant("fullscreen>>1"));
        assert!(relevant("workspacev2>>2,2"));
        assert!(relevant("ambient>>eDP-1"));
        assert!(relevant("ambient_rects>>eDP-1"));
        assert!(!relevant("activewindow>>foot,title"));
        assert!(!relevant("openlayer>>ttfx-bg-direct"));
    }

    #[test]
    fn tiled_windows_cover_a_monitor_and_floating_ones_do_not() {
        let monitors = serde_json::json!([
            {"name": "A", "activeWorkspace": {"id": 1}, "specialWorkspace": {"id": 0}, "dpmsStatus": true},
            {"name": "B", "activeWorkspace": {"id": 2}, "specialWorkspace": {"id": 0}, "dpmsStatus": true},
            {"name": "C", "activeWorkspace": {"id": 3}, "specialWorkspace": {"id": -98}, "dpmsStatus": true},
            {"name": "D", "activeWorkspace": {"id": 4}, "specialWorkspace": {"id": 0}, "dpmsStatus": true},
        ]);
        let workspaces = serde_json::json!([{"id": 4, "hasfullscreen": true}]);
        let clients = serde_json::json!([
            {"workspace": {"id": 1}, "floating": false, "hidden": false, "mapped": true},
            {"workspace": {"id": 2}, "floating": true, "hidden": false, "mapped": true},
            {"workspace": {"id": 4}, "floating": false, "hidden": false, "mapped": true},
        ]);
        let (hidden, covered) = classify(&monitors, &workspaces, &clients);
        assert_eq!(hidden, HashSet::from(["D".to_string()]));
        assert_eq!(covered, HashSet::from(["A".to_string(), "C".to_string(), "D".to_string()]));
        // Without the client list nothing is covered.
        let (_, covered) = classify(&monitors, &workspaces, &serde_json::Value::Null);
        assert_eq!(covered, HashSet::from(["C".to_string()]));
    }

    #[test]
    fn the_plugin_reply_carries_states_rects_and_the_cursor() {
        let reply = serde_json::json!([
            {"name": "eDP-1", "state": "visible", "visible": 37.50, "ambient": true,
             "output_box": [3648, 4, 1728, 1117],
             "visible_rects": [[0, 26, 35, 888]],
             "opaque_visible_rects": [[0, 26, 1728, 888]],
             "cursor_over_window": true},
            {"name": "DP-2", "state": "covered", "output_box": [0, 0, 1920, 1080],
             "opaque_visible_rects": [], "cursor_over_window": false},
            {"name": "DP-3", "state": "off", "output_box": [0, 0, 100, 100], "opaque_visible_rects": [[0, 0, 100, 100]]},
            {"name": "DP-4", "state": "locked", "output_box": [0, 0, 100, 100]},
            {"name": "DP-5", "state": "visible", "output_box": [0, 0, 200, 100],
             "opaque_visible_rects": [[-10, 50, 60, 80], [190, 0, 50, 10], [10, 10, 0, 5]]},
            {"name": "DP-6", "state": "visible", "output_box": [0, 0, 200, 100]},
        ]);
        let s = classify_ambient(&reply).unwrap();
        assert!(s.plugin);
        assert_eq!(s.hidden, HashSet::from(["DP-3".to_string(), "DP-4".to_string()]));
        assert_eq!(s.covered, HashSet::from(["DP-2".to_string()]));
        let edp = &s.views["eDP-1"];
        assert_eq!(edp.cursor_over_window, Some(true));
        let r = edp.opaque_visible_rects.as_ref().unwrap();
        assert_eq!(r.len(), 1);
        let want = [0., 26. / 1117., 1., 888. / 1117.];
        for (a, b) in r[0].iter().zip(want) {
            assert!((a - b).abs() < 1e-6, "{r:?}");
        }
        assert_eq!(s.views["DP-2"].opaque_visible_rects, Some(vec![]), "covered by opaque windows: nothing to draw");
        assert_eq!(s.views["DP-2"].cursor_over_window, Some(false));
        assert_eq!(s.views["DP-3"].opaque_visible_rects, Some(vec![]), "off shows nothing");
        assert_eq!(s.views["DP-4"].opaque_visible_rects, Some(vec![]));
        // Clipped to the output; empty rectangles dropped.
        assert_eq!(s.views["DP-5"].opaque_visible_rects, Some(vec![[0., 0.5, 0.25, 0.5], [0.95, 0., 0.05, 0.1]]));
        assert_eq!(s.views["DP-6"].opaque_visible_rects, None, "no rectangles: the whole output");
        assert_eq!(s.views["DP-6"].cursor_over_window, None);
    }

    #[test]
    fn anything_but_a_monitor_list_means_no_plugin() {
        for reply in [
            serde_json::json!([]),
            serde_json::json!({"error": "unknown request"}),
            serde_json::json!("unknown request"),
            serde_json::json!([{"state": "visible"}]),
            serde_json::json!([{"name": "A"}]),
            serde_json::Value::Null,
        ] {
            assert!(classify_ambient(&reply).is_none(), "{reply}");
        }
    }

    fn fallback_fixture(clients: serde_json::Value) -> Snapshot {
        let monitors = serde_json::json!([
            {"id": 0, "name": "A", "x": 0, "y": 0, "width": 3456, "height": 2234, "scale": 2.0, "transform": 0,
             "activeWorkspace": {"id": 1}, "specialWorkspace": {"id": 0}, "dpmsStatus": true},
            {"id": 1, "name": "B", "x": 1728, "y": 0, "width": 1920, "height": 1080, "scale": 1.0, "transform": 0,
             "activeWorkspace": {"id": 2}, "specialWorkspace": {"id": 0}, "dpmsStatus": true},
        ]);
        classify_full(&monitors, &serde_json::json!([]), &clients)
    }

    #[test]
    fn without_the_plugin_big_floating_windows_cover_and_nothing_is_culled() {
        // A1728x1117 logical. One floating window over 95% of A; B has a small one.
        let s = fallback_fixture(serde_json::json!([
            {"workspace": {"id": 1}, "floating": true, "hidden": false, "mapped": true, "at": [0, 0], "size": [1728, 1062]},
            {"workspace": {"id": 2}, "floating": true, "hidden": false, "mapped": true, "at": [1828, 100], "size": [400, 300]},
            {"workspace": {"id": 2}, "floating": true, "hidden": true, "mapped": true, "at": [1728, 0], "size": [1920, 1080]},
            {"workspace": {"id": 9}, "floating": true, "hidden": false, "mapped": true, "at": [1728, 0], "size": [1920, 1080]},
        ]));
        assert!(!s.plugin);
        assert_eq!(s.covered, HashSet::from(["A".to_string()]));
        assert_eq!(s.views["A"].opaque_visible_rects, None, "never culled under possibly translucent windows");
        assert_eq!(s.views["B"].opaque_visible_rects, None);
        assert_eq!(s.views["A"].cursor_over_window, None);
        // Window boxes, normalised to each output, for the pointer.
        let b = &s.views["B"].windows;
        assert_eq!(b.len(), 1, "hidden windows and other workspaces do not count");
        assert!(boxes_contain(b, 0.1, 0.2) && !boxes_contain(b, 0.5, 0.5) && !boxes_contain(b, 0.01, 0.01));
        assert!(boxes_contain(&s.views["A"].windows, 0.5, 0.5));
        assert!(!boxes_contain(&s.views["A"].windows, 0.5, 0.99), "the strip under the window is desktop");
        // Several floating windows that together leave under 10% on show.
        let s = fallback_fixture(serde_json::json!([
            {"workspace": {"id": 2}, "floating": true, "mapped": true, "at": [1728, 0], "size": [1000, 1080]},
            {"workspace": {"id": 2}, "floating": true, "mapped": true, "at": [2628, 0], "size": [1000, 1040]},
        ]));
        assert_eq!(s.covered, HashSet::from(["B".to_string()]));
        // Two leaving more than 10% do not cover.
        let s = fallback_fixture(serde_json::json!([
            {"workspace": {"id": 2}, "floating": true, "mapped": true, "at": [1728, 0], "size": [800, 1080]},
            {"workspace": {"id": 2}, "floating": true, "mapped": true, "at": [2728, 0], "size": [800, 1080]},
        ]));
        assert!(s.covered.is_empty(), "{:?}", s.covered);
    }

    #[test]
    fn visible_fraction_counts_overlaps_once() {
        let m = [0., 0., 100., 100.];
        assert_eq!(visible_fraction(m, &[]), 1.);
        assert_eq!(visible_fraction(m, &[[0., 0., 50., 100.], [25., 0., 50., 100.]]), 0.25);
        assert_eq!(visible_fraction(m, &[[-50., -50., 300., 300.]]), 0.);
        assert_eq!(visible_fraction([100., 0., 100., 100.], &[[0., 0., 100., 100.]]), 1., "another monitor's window");
        assert!((visible_fraction(m, &[[10., 10., 20., 20.], [20., 20., 20., 20.]]) - (1. - 0.07)).abs() < 1e-9);
    }

    #[test]
    fn a_generation_changes_only_with_the_rectangles() {
        let view = |rects: Option<Vec<[f32; 4]>>| MonitorView { opaque_visible_rects: rects, ..MonitorView::default() };
        let mut current = HashMap::new();
        let mut fresh = HashMap::from([("M".to_string(), view(Some(vec![[0., 0., 1., 0.5]])))]);
        assign_gens(&current, &mut fresh);
        let first = fresh["M"].rects_gen;
        assert!(first > 0);
        current = fresh;
        let mut same = HashMap::from([("M".to_string(), MonitorView { cursor_over_window: Some(true), ..view(Some(vec![[0., 0., 1., 0.5]])) })]);
        assign_gens(&current, &mut same);
        assert_eq!(same["M"].rects_gen, first, "the cursor alone keeps the generation");
        let mut moved = HashMap::from([("M".to_string(), view(Some(vec![[0., 0., 1., 0.6]])))]);
        assign_gens(&current, &mut moved);
        assert!(moved["M"].rects_gen > first);
        let mut full = HashMap::from([("M".to_string(), view(None))]);
        assign_gens(&current, &mut full);
        assert!(full["M"].rects_gen > moved["M"].rects_gen);
    }

    #[test]
    fn a_visible_mask_covers_the_rectangles_with_a_margin() {
        let m = VisibleMask::from_rects(10, 4, &[[0.25, 0.25, 0.3, 0.25]], 0);
        // Columns 2..6 (0.25*10 = 2.5 floors to 2, 5.5 ceils to 6), row 1.
        assert_eq!(m.row_spans(0), &[] as &[(usize, usize)]);
        assert_eq!(m.row_spans(1), &[(2, 6)]);
        assert_eq!(m.visible_cells(), 4);
        assert!(m.visible(2, 1) && m.visible(5, 1) && !m.visible(6, 1) && !m.visible(1, 1) && !m.visible(2, 0));
        let m = VisibleMask::from_rects(10, 4, &[[0.25, 0.25, 0.3, 0.25]], 1);
        assert_eq!(m.row_spans(0), &[(1, 7)]);
        assert_eq!(m.row_spans(2), &[(1, 7)]);
        assert_eq!(m.row_spans(3), &[] as &[(usize, usize)]);
        // Overlapping and touching rectangles merge per row.
        let m = VisibleMask::from_rects(8, 2, &[[0., 0., 0.25, 1.], [0.125, 0., 0.25, 0.5], [0.375, 0., 0.125, 0.5], [0.75, 0., 0.25, 1.]], 0);
        assert_eq!(m.row_spans(0), &[(0, 4), (6, 8)]);
        assert_eq!(m.row_spans(1), &[(0, 2), (6, 8)]);
        for y in 0..2 {
            for x in 0..8 {
                let in_span = m.row_spans(y).iter().any(|&(a, b)| x >= a && x < b);
                assert_eq!(m.visible(x, y), in_span, "{x},{y}");
            }
        }
        assert!(VisibleMask::from_rects(7, 3, &[], 1).none_visible());
        assert!(VisibleMask::from_rects(7, 3, &[[0., 0., 1., 1.]], 0).all_visible());
        assert!(VisibleMask::from_rects(7, 3, &[[f32::NAN, 0., 1., 1.], [0., 0., -1., 1.]], 1).none_visible());
        assert!(!m.visible(8, 0) && !m.visible(0, 2), "outside the grid is never visible");
    }

    #[test]
    fn the_producer_mask_follows_its_monitor_and_is_free_when_all_shows() {
        set_current(Some("TEST-MASK".into()));
        assert!(current_mask(40, 20).is_none(), "no view: everything visible");
        let put = |rects: Option<Vec<[f32; 4]>>, gen: u64, cursor: Option<bool>| {
            views().lock().unwrap().insert("TEST-MASK".into(), MonitorView {
                opaque_visible_rects: rects, rects_gen: gen, cursor_over_window: cursor,
                windows: vec![[0.5, 0.5, 0.5, 0.5]],
            });
        };
        put(None, 1, None);
        assert!(current_mask(40, 20).is_none(), "no plugin: whole output");
        assert!(current_cursor_over_window(Some((0.7, 0.7))) && point_over_window(0.7, 0.7));
        assert!(!current_cursor_over_window(Some((0.2, 0.7))) && !current_cursor_over_window(None));
        put(Some(vec![[0., 0., 1., 1.]]), 2, Some(false));
        assert!(current_mask(40, 20).is_none(), "all visible costs nothing per cell");
        assert!(!current_cursor_over_window(Some((0.7, 0.7))), "the plugin's verdict wins");
        put(Some(vec![[0., 0., 0.25, 1.]]), 3, Some(true));
        let a = current_mask(40, 20).unwrap();
        assert_eq!(a.row_spans(5), &[(0, 10 + MASK_MARGIN)]);
        assert!(Arc::ptr_eq(&a, &current_mask(40, 20).unwrap()), "cached while the generation holds");
        assert_eq!(current_mask(80, 20).unwrap().dims(), (80, 20), "rebuilt for another grid");
        put(Some(vec![]), 4, Some(true));
        assert!(current_mask(40, 20).unwrap().none_visible());
        assert!(current_cursor_over_window(None));
        views().lock().unwrap().remove("TEST-MASK");
        set_current(None);
    }

    #[test]
    fn unbound_threads_never_wait() {
        set_current(None);
        let stop = AtomicBool::new(false);
        wait_while_hidden(&stop);
    }

    #[test]
    fn hidden_monitor_blocks_until_stop() {
        hidden_set().lock().unwrap().insert("TEST-1".into());
        set_current(Some("TEST-1".into()));
        let stop = AtomicBool::new(true);
        wait_while_hidden(&stop);
        set_current(None);
        hidden_set().lock().unwrap().remove("TEST-1");
    }

    #[test]
    fn notify_stop_wakes_condvar_immediately() {
        hidden_set().lock().unwrap().insert("TEST-CV".into());
        let stop = Arc::new(AtomicBool::new(false));
        let waiter_stop = stop.clone();
        let waiter = std::thread::spawn(move || {
            set_current(Some("TEST-CV".into()));
            wait_while_hidden(&waiter_stop);
            set_current(None);
        });
        std::thread::sleep(Duration::from_millis(15));
        let t0 = std::time::Instant::now();
        stop.store(true, Ordering::Release);
        notify_stop();
        waiter.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(100), "condvar wake should be immediate");
        hidden_set().lock().unwrap().remove("TEST-CV");
    }

    #[test]
    fn wakeup_callback_fires_on_visibility_or_rect_change() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = count.clone();
        let _guard = register_wakeup(Arc::new(move || {
            c.fetch_add(1, Ordering::Relaxed);
        }));
        let snap = Snapshot {
            hidden: HashSet::from(["WAKE-TEST".to_string()]),
            covered: HashSet::new(),
            views: HashMap::new(),
            plugin: false,
        };
        apply(snap);
        assert!(count.load(Ordering::Relaxed) >= 1);
        apply(Snapshot::default());
    }

    #[test]
    fn unoccluded_fraction_computes_visible_area_from_plugin_rects_and_fallback_windows() {
        // Plugin mode: 4 border strips around a 90% tiled window -> ~10% visible.
        let tiled = MonitorView {
            opaque_visible_rects: Some(vec![
                [0.0, 0.0, 1.0, 0.02],
                [0.0, 0.98, 1.0, 0.02],
                [0.0, 0.02, 0.03, 0.96],
                [0.97, 0.02, 0.03, 0.96],
            ]),
            ..MonitorView::default()
        };
        let frac = unoccluded_fraction_of(&tiled);
        assert!((frac - 0.0976).abs() < 1e-4, "expected ~0.0976, got {frac}");

        // Plugin mode: fully hidden.
        let hidden = MonitorView {
            opaque_visible_rects: Some(vec![]),
            ..MonitorView::default()
        };
        assert_eq!(unoccluded_fraction_of(&hidden), 0.0);

        // Fallback mode: overlapping windows covering 85% -> 15% visible.
        let fallback = MonitorView {
            opaque_visible_rects: None,
            windows: vec![[0.0, 0.0, 0.5, 1.0], [0.4, 0.0, 0.45, 1.0]],
            ..MonitorView::default()
        };
        let fb = unoccluded_fraction_of(&fallback);
        assert!((fb - 0.15).abs() < 1e-4, "expected 0.15, got {fb}");

        // Empty fallback -> fully visible.
        assert_eq!(unoccluded_fraction_of(&MonitorView::default()), 1.0);
    }
}
