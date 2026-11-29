//! Three default-off switches that cut the per-draw cost of the recording
//! threads, and their counters (logged once a second beside the fps line,
//! only for a switch that is on):
//!
//! - `VICTORY_FIND_QUICK_KNOWN=1`: `shadow::find_known` may use the
//!   per-thread answer cache.
//! - `VICTORY_KEEP_NOLOCK=1`: `HostHeap::keep` checks an atomic copy of the
//!   slot's raw pointer before it takes the slot's lock, and hot callers
//!   check before they clone the resource.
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

pub(crate) fn keep_nolock() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| flag("VICTORY_KEEP_NOLOCK"))
}

pub(crate) fn table_memo() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| flag("VICTORY_TABLE_MEMO"))
}

/// find_known quick cache: hits, misses.
pub(crate) static FIND: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
/// keep: same pointer (no lock, or nothing to retire), changed.
pub(crate) static KEEP: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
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
    }
    if keep_nolock() {
        let [s, c] = take(&KEEP);
        parts.push(format!("slot keep {s:.0} same {c:.0} changed/frame"));
    }
    if table_memo() {
        let [h, m] = take(&TABLES);
        parts.push(format!("table plan memo {h:.0} hits {m:.0} misses/frame"));
    }
    if !parts.is_empty() {
        tracing::info!("draw cost switches: {}", parts.join("; "));
    }
}
