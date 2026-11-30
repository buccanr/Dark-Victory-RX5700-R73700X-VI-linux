//! What the write watch is asked about, by kind of memory, and two ways to
//! ask it less (ported from VIctory-Drumroll, GPL-3.0-or-later, commits
//! e102656 and 5033598 by liam-mcelhaney122):
//!
//! - `VICTORY_MEMORY_ANNOUNCED` (off by default): the memory of ours that
//!   [`crate::memory`] keeps (the directory of title memory by address and
//!   its arenas, both copies on the card through `shadow::by_address`) is
//!   written by nobody but `memory.rs` (`fill`/`close`, the zeroing in
//!   `gone`, `bring`'s merge, `take`). Every one of those writers calls
//!   [`announce`]; an asking wholly inside that memory is answered from the
//!   announcements. `1`: the memory is allocated without the write watch and
//!   the kernel is never asked about it; `check`: it stays watched, the
//!   kernel is asked as before (allocation by allocation) and its answer is
//!   compared with the announcements; a 4 KiB part the kernel found and no
//!   announcement (nor a landing of the card's results) covers is a miss.
//!   The answer given in `check` is the kernel's joined with the
//!   announcements.
//! - `VICTORY_UNWATCHED_CPU` (off by default): title memory XMem allocates
//!   as processor only (flags' low bits `XMEM_CPU`, no GPU protection bit) is
//!   allocated without the write watch (`1`). An asking of it is counted,
//!   named in the log, and answered "every page written" (refused if it
//!   crosses into other memory, as the kernel would): never less than the
//!   kernel would say. `check`: watched as before; askings of it are counted
//!   as those `1` would answer whole.
//!
//! Under Proton every kernel asking is `NtGetWriteWatch` emulated with
//! userfaultfd and `PAGEMAP_SCAN`, so each one avoided costs more than on
//! Windows.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, RwLock};

/// The unit the journal tracks (as `watch::PAGE`).
const PAGE: usize = 64 << 10;
/// The kernel's page.
const KERNEL_PAGE: usize = 4096;
/// All parts of a page.
const WHOLE: u16 = u16::MAX;

/// Title memory XMem allocated as graphics memory (write-watched).
pub(crate) const TITLE_GPU: u8 = 0;
/// Title memory XMem allocated as processor only.
pub(crate) const TITLE_CPU: u8 = 1;
/// `memory.rs`'s directory and arenas.
pub(crate) const OURS: u8 = 2;
/// `upload.rs`'s arenas (the title's CPU writes them).
pub(crate) const UPLOAD: u8 = 3;
/// Anything else (views, the title's other memory, tests).
pub(crate) const OTHER: u8 = 4;
const CLASSES: usize = 5;
const NAMES: [&str; CLASSES] = ["title GPU", "title CPU-only", "ours (memory.rs)", "upload arenas", "other"];

#[derive(Clone, Copy, Debug, PartialEq)]
struct Region {
    end: usize,
    class: u8,
    /// Allocated without the write watch: the kernel would refuse.
    unwatched: bool,
}

/// Regions by start, not overlapping.
#[derive(Default)]
struct Regions(BTreeMap<usize, Region>);

impl Regions {
    fn note(&mut self, at: usize, len: usize, class: u8, unwatched: bool) {
        let end = at.saturating_add(len);
        if len == 0 {
            return;
        }
        // Whatever was noted there before is gone (memory given back and
        // taken again).
        let stale: Vec<usize> = self.0.range(..end).rev().take_while(|(_, r)| r.end > at).map(|(&s, _)| s).collect();
        for s in stale {
            let r = self.0.remove(&s).expect("listed");
            if s < at {
                self.0.insert(s, Region { end: at, ..r });
            }
            if r.end > end {
                self.0.insert(end, r);
            }
        }
        self.0.insert(at, Region { end, class, unwatched });
    }

    fn forget(&mut self, at: usize) {
        self.0.remove(&at);
    }

    fn find(&self, address: usize) -> Option<(usize, Region)> {
        self.0.range(..=address).next_back().filter(|(_, r)| address < r.end).map(|(&s, &r)| (s, r))
    }

    /// Whether regions of `class` side by side hold all of `[start, end)`.
    fn covers(&self, start: usize, end: usize, class: u8) -> bool {
        let mut at = start;
        while at < end {
            match self.find(at) {
                Some((_, r)) if r.class == class => at = r.end,
                _ => return false,
            }
        }
        true
    }

    /// The parts of `[start, end)` in each region it touches, in order.
    fn pieces(&self, start: usize, end: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut at = start;
        while at < end {
            let Some((_, r)) = self.find(at) else { break };
            out.push((at, r.end.min(end)));
            at = r.end;
        }
        out
    }
}

static REGIONS: RwLock<Regions> = RwLock::new(Regions(BTreeMap::new()));

fn regions() -> std::sync::RwLockReadGuard<'static, Regions> {
    REGIONS.read().unwrap_or_else(|e| e.into_inner())
}

/// Memory `[at, at + len)` is of `class`; `unwatched`: allocated without
/// the write watch.
pub(crate) fn note(at: usize, len: usize, class: u8, unwatched: bool) {
    REGIONS.write().unwrap_or_else(|e| e.into_inner()).note(at, len, class, unwatched);
}

/// The title released the allocation at `at`.
pub fn title_memory_released(at: usize) {
    let mut r = REGIONS.write().unwrap_or_else(|e| e.into_inner());
    if r.0.get(&at).is_some_and(|r| matches!(r.class, TITLE_GPU | TITLE_CPU)) {
        r.forget(at);
    }
}

/// XMem allocated title memory `[at, at + len)`: processor only or graphics
/// memory; `unwatched`: without the write watch ([`unwatched_cpu_mode`] 1).
pub fn title_memory_class(at: usize, len: usize, processor_only: bool, unwatched: bool) {
    note(at, len, if processor_only { TITLE_CPU } else { TITLE_GPU }, unwatched);
}

fn mode_of(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("1") => 1,
        Some("check") => 2,
        _ => 0,
    }
}

/// `VICTORY_MEMORY_ANNOUNCED`: 0 off, 1 announced and unwatched, 2 (`check`).
pub(crate) fn announced_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| mode_of(std::env::var("VICTORY_MEMORY_ANNOUNCED").ok().as_deref()))
}

/// `VICTORY_UNWATCHED_CPU`: 0 off, 1 processor-only memory unwatched, 2
/// (`check`).
pub fn unwatched_cpu_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| mode_of(std::env::var("VICTORY_UNWATCHED_CPU").ok().as_deref()))
}

/// Per class: kernel askings, KiB they walked, nanoseconds, 4 KiB pages
/// found written, askings refused; askings answered without the kernel and
/// their KiB; askings `1` would answer without the kernel (in `check`) and
/// their KiB.
static ASKS: [[AtomicU64; 9]; CLASSES] = [const { [const { AtomicU64::new(0) }; 9] }; CLASSES];

/// Announced writes, partial askings (crossing announced memory and other),
/// checks, missed 4 KiB parts, announced pages the kernel did not find,
/// pieces the kernel refused in a check; processor-only askings answered
/// whole (`1`) or that would be (`check`), and their KiB.
static CHECK: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
const C_WRITES: usize = 0;
const C_PARTIAL: usize = 1;
const C_CHECKS: usize = 2;
const C_MISSES: usize = 3;
const C_EXTRA: usize = 4;
const C_REFUSED: usize = 5;
const C_CPU: usize = 6;
const C_CPU_KIB: usize = 7;
const C_CPU_CROSS: usize = 8;
/// Since the start: misses, partial askings, processor-only askings.
static TOTAL: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn class_at(address: usize) -> u8 {
    regions().find(address).map_or(OTHER, |(_, r)| r.class)
}

/// A kernel asking of `[start, end)` took `ns`, found `found` 4 KiB pages
/// written, or was refused. Booked whole to its first page's class.
pub(crate) fn asked(start: usize, end: usize, ns: u64, found: usize, refused: bool) {
    let c = &ASKS[class_at(start) as usize];
    c[0].fetch_add(1, Relaxed);
    c[1].fetch_add(((end - start) >> 10) as u64, Relaxed);
    c[2].fetch_add(ns, Relaxed);
    c[3].fetch_add(found as u64, Relaxed);
    c[4].fetch_add(u64::from(refused), Relaxed);
}

fn avoided(class: u8, start: usize, end: usize, would: bool) {
    let c = &ASKS[class as usize];
    let i = if would { 7 } else { 5 };
    c[i].fetch_add(1, Relaxed);
    c[i + 1].fetch_add(((end - start) >> 10) as u64, Relaxed);
}

/// The 64 KiB pages `[at, at + len)` touches and the 4 KiB parts of each.
fn parts_of(at: usize, len: usize) -> Vec<(usize, u16)> {
    let mut out: Vec<(usize, u16)> = Vec::new();
    if len == 0 {
        return out;
    }
    for k in at / KERNEL_PAGE..=(at + len - 1) / KERNEL_PAGE {
        let (page, part) = (k * KERNEL_PAGE / PAGE, 1u16 << (k * KERNEL_PAGE % PAGE / KERNEL_PAGE));
        match out.last_mut() {
            Some((p, parts)) if *p == page => *parts |= part,
            _ => out.push((page, part)),
        }
    }
    out
}

type Parts = Mutex<BTreeMap<usize, u16>>;

/// Per 64 KiB page of announced memory, the 4 KiB parts announced written
/// since an asking took them.
static ANNOUNCED: Parts = Mutex::new(BTreeMap::new());
/// The same for landings of the card's results there (`check`: no miss).
static LANDED: Parts = Mutex::new(BTreeMap::new());

fn mark(map: &Parts, at: usize, len: usize) {
    let mut m = map.lock().unwrap_or_else(|e| e.into_inner());
    for (page, parts) in parts_of(at, len) {
        *m.entry(page).or_insert(0) |= parts;
    }
}

fn take_between(map: &Parts, first: usize, last: usize) -> Vec<(usize, u16)> {
    let mut m = map.lock().unwrap_or_else(|e| e.into_inner());
    let pages: Vec<usize> = m.range(first..last).map(|(&p, _)| p).collect();
    pages.into_iter().filter_map(|p| Some((p, m.remove(&p)?))).collect()
}

/// A writer of `memory.rs`'s memory wrote `[at, at + len)`: on the same
/// thread, right after the write, under `memory.rs`'s lock, so before the
/// refresh that sends it.
pub(crate) fn announce(at: usize, len: usize) {
    if announced_mode() == 0 || len == 0 || class_at(at) != OURS {
        return;
    }
    CHECK[C_WRITES].fetch_add(1, Relaxed);
    mark(&ANNOUNCED, at, len);
}

/// The card's results are about to land in `[at, at + len)`.
pub(crate) fn landing(at: usize, len: usize) {
    if announced_mode() == 2 && len != 0 && class_at(at) == OURS {
        mark(&LANDED, at, len);
    }
}

/// `a` and `b` (pages in order) as one, parts joined.
fn merge_parts(a: &[(usize, u16)], b: &[(usize, u16)]) -> Vec<(usize, u16)> {
    let mut m: BTreeMap<usize, u16> = a.iter().copied().collect();
    for &(p, parts) in b {
        *m.entry(p).or_insert(0) |= parts;
    }
    m.into_iter().collect()
}

/// What the kernel found that neither an announcement nor a landing covers,
/// and how many announced pages the kernel did not find (bytes announced
/// that did not change, or written again before: harmless).
fn compare(kernel: &[(usize, u16)], announced: &[(usize, u16)], landed: &[(usize, u16)]) -> (Vec<(usize, u16)>, usize) {
    let told: BTreeMap<usize, u16> = merge_parts(announced, landed).into_iter().collect();
    let found: BTreeMap<usize, u16> = kernel.iter().copied().collect();
    let misses = kernel
        .iter()
        .filter_map(|&(p, parts)| {
            let left = parts & !told.get(&p).copied().unwrap_or(0);
            (left != 0).then_some((p, left))
        })
        .collect();
    let extra = announced.iter().filter(|(p, _)| !found.contains_key(p)).count();
    (misses, extra)
}

/// Whether to say the `n`th of something.
fn say(n: u64) -> bool {
    n <= 16 || n.is_power_of_two()
}

/// Before the kernel is asked about the pages `[first, last)` (of
/// [`PAGE`]): `Some(answer)` if they are answered here (`None` inside:
/// refused), `None` to ask the kernel as before. `kernel` asks the kernel
/// about a range of pages (for `check`).
pub(crate) fn answer(
    first: usize,
    last: usize,
    kernel: impl Fn(usize, usize) -> Option<Vec<(usize, u16)>>,
) -> Option<Option<Vec<(usize, u16)>>> {
    let (start, end) = (first * PAGE, last * PAGE);
    let (announced, cpu) = (announced_mode(), unwatched_cpu_mode());
    if announced == 0 && cpu == 0 {
        return None;
    }
    let (found, covered) = {
        let r = regions();
        let found = r.find(start);
        let covered = found.is_some_and(|(_, reg)| reg.class == OURS) && r.covers(start, end, OURS);
        (found, covered)
    };
    let (_, region) = found?;
    match region.class {
        TITLE_CPU if cpu == 2 || cpu == 1 && region.unwatched => {
            // `1` answers the whole region written; refuses a crossing one.
            let whole = end <= region.end;
            CHECK[if whole { C_CPU } else { C_CPU_CROSS }].fetch_add(1, Relaxed);
            CHECK[C_CPU_KIB].fetch_add(((end - start) >> 10) as u64, Relaxed);
            let n = TOTAL[2].fetch_add(1, Relaxed) + 1;
            if say(n) {
                tracing::warn!(
                    asked = format_args!("{start:#x}+{:#x}", end - start),
                    region = format_args!("{:#x}", region.end),
                    whole,
                    n,
                    "processor-only title memory asked about (VICTORY_UNWATCHED_CPU{}): {}",
                    if cpu == 2 { "=check" } else { "=1" },
                    if cpu == 2 { "=1 would answer every page written" } else { "answered every page written" }
                );
            }
            if cpu == 1 {
                avoided(TITLE_CPU, start, end, false);
                return Some(whole.then(|| (first..last).map(|p| (p, WHOLE)).collect()));
            }
            avoided(TITLE_CPU, start, end, true);
            None
        }
        OURS if announced != 0 => {
            if !covered {
                CHECK[C_PARTIAL].fetch_add(1, Relaxed);
                let n = TOTAL[1].fetch_add(1, Relaxed) + 1;
                if say(n) {
                    tracing::warn!(
                        asked = format_args!("{start:#x}+{:#x}", end - start),
                        n,
                        "an asking crosses announced memory of ours and other memory: refused, as the kernel would (VICTORY_MEMORY_ANNOUNCED)"
                    );
                }
                return (announced == 1).then_some(None);
            }
            if announced == 1 {
                avoided(OURS, start, end, false);
                return Some(Some(take_between(&ANNOUNCED, first, last)));
            }
            // `check`: the kernel, region by region (one asking over two
            // allocations it refuses), against the announcements.
            avoided(OURS, start, end, true);
            let told = take_between(&ANNOUNCED, first, last);
            let landed = take_between(&LANDED, first, last);
            let mut walked = Vec::new();
            let pieces = regions().pieces(start, end);
            for (a, b) in pieces {
                match kernel(a / PAGE, b.div_ceil(PAGE)) {
                    Some(pages) => walked.extend(pages),
                    None => {
                        CHECK[C_REFUSED].fetch_add(1, Relaxed);
                        return Some(None);
                    }
                }
            }
            CHECK[C_CHECKS].fetch_add(1, Relaxed);
            let (misses, extra) = compare(&walked, &told, &landed);
            CHECK[C_EXTRA].fetch_add(extra as u64, Relaxed);
            if !misses.is_empty() {
                let parts: u64 = misses.iter().map(|m| u64::from(m.1.count_ones())).sum();
                CHECK[C_MISSES].fetch_add(parts, Relaxed);
                let n = TOTAL[0].fetch_add(parts, Relaxed) + parts;
                let at = misses[0].0 * PAGE;
                let (base, _) = regions().find(at).unwrap_or((at, region));
                tracing::warn!(
                    asked = format_args!("{start:#x}+{:#x}", end - start),
                    first_missed = format_args!("{at:#x} (offset {:#x} of the region at {base:#x}, parts {:#06x})", at - base, misses[0].1),
                    pages = misses.len(),
                    parts_4k = parts,
                    since_start = n,
                    "memory of ours written with no announcement (VICTORY_MEMORY_ANNOUNCED=check): a writer of crate::memory does not announce"
                );
            }
            Some(Some(merge_parts(&walked, &told)))
        }
        _ => None,
    }
}

/// Once a second: the askings by class, per frame.
pub(crate) fn line(frames: f64) {
    let take = |a: &AtomicU64| a.swap(0, Relaxed) as f64 / frames;
    let mut text = String::new();
    for (k, c) in ASKS.iter().enumerate() {
        let v: Vec<f64> = c.iter().map(take).collect();
        if v.iter().all(|&x| x == 0.0) {
            continue;
        }
        use std::fmt::Write;
        let _ = write!(
            text,
            "{}: {:.1} askings {:.1} MiB {:.2} ms ({:.0} pages found, {:.1} refused; without the kernel {:.1} askings {:.1} MiB; =1 would skip {:.1} askings {:.1} MiB); ",
            NAMES[k],
            v[0],
            v[1] / 1024.0,
            v[2] / 1e6,
            v[3],
            v[4],
            v[5],
            v[6] / 1024.0,
            v[7],
            v[8] / 1024.0,
        );
    }
    let c: Vec<f64> = CHECK.iter().map(take).collect();
    let name = |m: u8| ["off", "1", "check"][m as usize];
    tracing::info!(
        "write-watch askings per frame by memory (VICTORY_MEMORY_ANNOUNCED={}, VICTORY_UNWATCHED_CPU={}): {}announced: {:.1} writes, \
         {:.1} checks, {:.1} 4 KiB parts missed (since start {}), {:.1} announced not found, {:.1} partial (since start {}), {:.1} \
         pieces refused in checks; processor-only askings: {:.1} whole, {:.1} crossing, {:.0} KiB (since start {})",
        name(announced_mode()),
        name(unwatched_cpu_mode()),
        text,
        c[C_WRITES],
        c[C_CHECKS],
        c[C_MISSES],
        TOTAL[0].load(Relaxed),
        c[C_EXTRA],
        c[C_PARTIAL],
        TOTAL[1].load(Relaxed),
        c[C_REFUSED],
        c[C_CPU],
        c[C_CPU_CROSS],
        c[C_CPU_KIB],
        TOTAL[2].load(Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_names_off_on_and_check() {
        assert_eq!(mode_of(None), 0);
        assert_eq!(mode_of(Some("1")), 1);
        assert_eq!(mode_of(Some(" check")), 2);
        assert_eq!(mode_of(Some("0")), 0);
    }

    #[test]
    fn regions_side_by_side_cover_and_split() {
        let mut r = Regions::default();
        r.note(0x10_0000, 0x10_0000, OURS, false);
        r.note(0x20_0000, 0x40_0000, OURS, false);
        r.note(0x60_0000, 0x10_0000, UPLOAD, false);
        assert!(r.covers(0x18_0000, 0x30_0000, OURS));
        assert!(!r.covers(0x18_0000, 0x61_0000, OURS));
        assert!(!r.covers(0x8_0000, 0x18_0000, OURS));
        assert_eq!(r.pieces(0x18_0000, 0x30_0000), [(0x18_0000, 0x20_0000), (0x20_0000, 0x30_0000)]);
        // Noted again over part of one: the old one is cut.
        r.note(0x30_0000, 0x10_0000, TITLE_CPU, true);
        assert_eq!(r.find(0x2f_ffff).map(|x| x.1.end), Some(0x30_0000));
        assert_eq!(r.find(0x30_0000).map(|x| x.1.class), Some(TITLE_CPU));
        assert_eq!(r.find(0x40_0000).map(|x| (x.0, x.1.class)), Some((0x40_0000, OURS)));
        assert!(r.find(0x70_0000).is_none());
    }

    #[test]
    fn a_write_is_booked_to_its_pages_and_4k_parts() {
        assert_eq!(parts_of(PAGE + 8, 8), [(1, 1)]);
        assert_eq!(parts_of(PAGE + KERNEL_PAGE - 4, 8), [(1, 0b11)]);
        assert_eq!(parts_of(2 * PAGE - KERNEL_PAGE, KERNEL_PAGE + 1), [(1, 0x8000), (2, 1)]);
        assert!(parts_of(PAGE, 0).is_empty());
    }

    #[test]
    fn a_page_the_kernel_found_and_nobody_announced_is_a_miss() {
        let kernel = [(1, 0b0111), (2, 0b1), (5, 0b10)];
        let announced = [(1, 0b0011), (3, 0b1)];
        let landed = [(5, 0b10)];
        let (misses, extra) = compare(&kernel, &announced, &landed);
        assert_eq!(misses, [(1, 0b0100), (2, 0b1)]);
        assert_eq!(extra, 1);
        assert_eq!(merge_parts(&kernel, &announced), [(1, 0b0111), (2, 1), (3, 1), (5, 0b10)]);
    }

    #[test]
    fn announcements_are_taken_once() {
        let m: Parts = Mutex::new(BTreeMap::new());
        mark(&m, 10 * PAGE + 4, 4);
        mark(&m, 10 * PAGE + KERNEL_PAGE, 4);
        mark(&m, 20 * PAGE, 4);
        assert_eq!(take_between(&m, 10, 11), [(10, 0b11)]);
        assert!(take_between(&m, 10, 11).is_empty());
        assert_eq!(take_between(&m, 0, 100), [(20, 1)]);
    }
}
