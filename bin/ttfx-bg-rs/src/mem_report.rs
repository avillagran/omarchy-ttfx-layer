//! Opt-in memory attribution for the standalone layer: `TTFX_BG_MEM_REPORT=1`
//! logs, at a few milestones, where the process's anonymous memory sits.
//!
//! - `heap_used`: bytes glibc malloc has handed out (`uordblks + hblkhd`).
//! - `heap_free`: bytes free inside malloc's arenas but still resident or
//!   reserved (`fordblks`); `malloc_trim(0)` returns the whole free pages.
//! - `mmapped`: large chunks malloc mapped on their own (`hblkhd`).
//! - `rss_anon`: the kernel's view (`RssAnon` in `/proc/self/status`).
//!
//! `rss_anon - heap_used` is anonymous memory malloc does not account for:
//! thread stacks, driver mappings made with `mmap` directly, and free heap
//! pages that have not been trimmed yet. Off by default: nothing is read or
//! logged unless the variable is set.
use std::sync::OnceLock;

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("TTFX_BG_MEM_REPORT").ok().as_deref() == Some("1"))
}

/// Log one line tagged `stage` when `TTFX_BG_MEM_REPORT=1`.
pub fn log(stage: &str) {
    if enabled() {
        crate::log_dbg(&line(stage));
    }
}

fn status_kib(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix(field)?.strip_prefix(':'))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
}

fn line(stage: &str) -> String {
    let kib = |v: Option<u64>| v.map_or_else(|| "?".to_string(), |v| format!("{v}KiB"));
    let (rss_anon, threads) = (status_kib("RssAnon"), status_kib("Threads"));
    format!(
        "mem[{stage}]: rss_anon={} threads={} {}",
        kib(rss_anon),
        threads.map_or_else(|| "?".to_string(), |t| t.to_string()),
        malloc_summary()
    )
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn malloc_summary() -> String {
    // SAFETY: mallinfo2 only reads malloc's statistics.
    let info = unsafe { libc::mallinfo2() };
    let k = |b: usize| b / 1024;
    format!(
        "heap_used={}KiB heap_free={}KiB arena={}KiB mmapped={}KiB",
        k(info.uordblks + info.hblkhd),
        k(info.fordblks),
        k(info.arena),
        k(info.hblkhd)
    )
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn malloc_summary() -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    #[test]
    fn report_line_names_the_stage_and_reads_proc() {
        let line = super::line("unit");
        assert!(line.starts_with("mem[unit]: rss_anon="), "{line}");
        assert!(!line.contains("rss_anon=?"), "{line}");
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        assert!(line.contains("heap_used="), "{line}");
    }
}
