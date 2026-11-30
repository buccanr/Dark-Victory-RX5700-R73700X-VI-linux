//! Three default-off switches that cut the per-draw cost of the recording
//! threads, and their counters (logged once a second beside the fps line,
//! only for a switch that is on):
//!
//! - `VICTORY_FIND_QUICK_KNOWN=1`: `shadow::find_known` may use the
//!   per-thread answer cache.
//!   With it on, the line also counts every shadow lookup: quick-cache hits
//!   and misses, and walks that never asked the cache.
//! - (`VICTORY_KEEP_NOLOCK` was tried and removed: a check outside the slot's
//!   lock can race a writer replacing the slot, and the open world hung the
//!   GPU with it on; only ~20% of keeps were the same resource anyway.)
//! - `VICTORY_TABLE_MEMO=1`: `State::tables` reuses what it derives from a
//!   stage's used-resource list alone.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

fn flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v != "0")
}

pub(crate) fn find_quick_known() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| flag("VICTORY_FIND_QUICK_KNOWN"))
}

pub(crate) fn table_memo() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| flag("VICTORY_TABLE_MEMO"))
}

/// find_known quick cache: hits, misses.
pub(crate) static FIND: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
/// Every shadow lookup: quick-cache hits, misses (counted when FIND_QUICK_KNOWN is on).
pub(crate) static LOOKUP: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
/// Shadow lookups that did not ask the quick cache.
pub(crate) static UNQUICK: AtomicU64 = AtomicU64::new(0);
/// tables: plan memo hits, misses.
pub(crate) static TABLES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

pub(crate) fn count(c: &[AtomicU64; 2], hit: bool) {
    c[usize::from(!hit)].fetch_add(1, Relaxed);
}

/// The once-a-second line, for the switches that are on; `frames` is how
/// many frames the counters cover.
pub(crate) fn log(frames: f64) {
    let take = |c: &[AtomicU64; 2]| [c[0].swap(0, Relaxed) as f64 / frames, c[1].swap(0, Relaxed) as f64 / frames];
    let mut parts = Vec::new();
    if find_quick_known() {
        let [h, m] = take(&FIND);
        parts.push(format!("find_known quick cache {h:.0} hits {m:.0} misses/frame"));
        let [lh, lm] = take(&LOOKUP);
        let walks = UNQUICK.swap(0, Relaxed) as f64 / frames;
        parts.push(format!("all shadow lookups: quick cache {lh:.0} hits {lm:.0} misses, {walks:.0} without it/frame"));
    }
    if table_memo() {
        let [h, m] = take(&TABLES);
        parts.push(format!("table plan memo {h:.0} hits {m:.0} misses/frame"));
    }
    if !parts.is_empty() {
        tracing::info!("draw cost switches: {}", parts.join("; "));
    }
}
