//! `VICTORY_FETCH_STAT=1` (off by default; one load when off): how much of
//! what is landed into title memory after a flight is read afterwards by the
//! host's own steps, to decide whether landing on touch is worth building.
//!
//! Landings (`shadow::put_changed`, `land::piece_at`) note the 4 KiB pages
//! they wrote per 64 KiB block, for the frame; reads of title memory that
//! feed GPU-bound data (`host::read_into`, `read_there`, `copy_mapped`,
//! `copy_mapped_stable`; the class is the caller's file) count the bytes of
//! them that lie on pages landed in the last [`WITHIN`] frames, and a page
//! counts once, at its first read. Title threads' reads cannot be seen
//! without guards: `VICTORY_FETCH_STAT=2` (sampled NOACCESS blocks) is not
//! built, it was judged unsafe next to the guards, the safecopy fallbacks and
//! the kernel's writes into title memory; `=2` behaves as `=1`.
//!
//! Pages are the unit: a landing notes the pages of the stretch it wrote
//! (first to last changed byte), a read the bytes it has on noted pages.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

const BLOCK: usize = 64 << 10;
const PAGE: usize = 4096;
/// Frames a landed page is looked for after.
const WITHIN: u64 = 2;
const CLASSES: [&str; 7] = ["refresh", "texture", "step", "cmd", "desc", "mem", "other"];

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = std::env::var("VICTORY_FETCH_STAT").ok();
        let v = v.as_deref().map(str::trim);
        if v == Some("2") {
            tracing::warn!("VICTORY_FETCH_STAT=2: sampled guards are not built; counting as 1");
        }
        matches!(v, Some("1" | "2"))
    })
}

#[derive(Default, Clone, Copy)]
struct Entry {
    /// (frame, pages) of the latest landing, and of the one before.
    cur: (u64, u16),
    prev: (u64, u16),
}

static FRAME: AtomicU64 = AtomicU64::new(0);
static MAP: Mutex<Option<HashMap<usize, Entry>>> = Mutex::new(None);
/// Bytes put, pages newly noted, pages first read, since the last line.
static PUT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static READ_BYTES: [AtomicU64; CLASSES.len()] = [const { AtomicU64::new(0) }; CLASSES.len()];
static READ_PAGES: [AtomicU64; CLASSES.len()] = [const { AtomicU64::new(0) }; CLASSES.len()];
/// Pages first read 0, 1, 2 frames after landing.
static AGE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static ALL_READ: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static QUIET: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Reads on this thread while it lives are the landing's own.
pub(crate) struct Quiet(bool);

pub(crate) fn quiet() -> Quiet {
    let q = on();
    if q {
        QUIET.with(|c| c.set(c.get() + 1));
    }
    Quiet(q)
}

impl Drop for Quiet {
    fn drop(&mut self) {
        if self.0 {
            QUIET.with(|c| c.set(c.get() - 1));
        }
    }
}

/// A frame was presented.
pub(crate) fn frame() {
    if on() {
        FRAME.fetch_add(1, Relaxed);
    }
}

/// `f(block, page in block, bytes of the stretch on it)` for each page.
fn pages(at: usize, len: usize, mut f: impl FnMut(usize, usize, usize)) {
    let end = at.saturating_add(len);
    let mut p = at / PAGE;
    while p * PAGE < end {
        f(p * PAGE / BLOCK, p % (BLOCK / PAGE), end.min((p + 1) * PAGE) - at.max(p * PAGE));
        p += 1;
    }
}

/// `put` bytes of the stretch `[at, at + len)` of title memory were written.
pub(crate) fn landed(at: usize, len: usize, put: usize) {
    if !on() {
        return;
    }
    PUT[0].fetch_add(put as u64, Relaxed);
    if len == 0 {
        return;
    }
    let now = FRAME.load(Relaxed);
    let mut new = 0u64;
    let mut map = MAP.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(Default::default);
    pages(at, len, |block, page, _| {
        let e = map.entry(block).or_default();
        if e.cur.0 != now || e.cur.1 == 0 {
            e.prev = e.cur;
            e.cur = (now, 0);
        }
        new += u64::from(e.cur.1 >> page & 1 == 0);
        e.cur.1 |= 1 << page;
    });
    PUT[1].fetch_add(new, Relaxed);
}

fn class_of(file: &str) -> usize {
    let name = file.rsplit(['/', '\\']).next().unwrap_or(file);
    match name {
        "shadow.rs" => 0,
        "texture.rs" | "texback.rs" => 1,
        "host.rs" | "place.rs" | "card_steps.rs" | "upcheck.rs" => 2,
        "list.rs" | "draw.rs" | "queue.rs" | "indirect.rs" | "book.rs" | "device.rs" | "resource.rs" => 3,
        n if n.starts_with("descriptor") => 4,
        "memory.rs" | "inplace.rs" => 5,
        _ => 6,
    }
}

/// Title memory `[at, at + len)` is read for the host's steps, by `file`.
pub(crate) fn read(at: usize, len: usize, file: &str) {
    if !on() || len == 0 || QUIET.with(|c| c.get()) != 0 {
        return;
    }
    let now = FRAME.load(Relaxed);
    let class = class_of(file);
    let (mut bytes, mut pages_hit) = (0u64, 0u64);
    let mut map = MAP.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = map.as_mut() else {
        return;
    };
    pages(at, len, |block, page, n| {
        let Some(e) = map.get_mut(&block) else {
            return;
        };
        let mut hit = false;
        for slot in [&mut e.cur, &mut e.prev] {
            let age = now.saturating_sub(slot.0);
            if slot.1 >> page & 1 != 0 && age <= WITHIN {
                AGE[age as usize].fetch_add(1, Relaxed);
                slot.1 &= !(1 << page);
                hit = true;
            }
        }
        if hit {
            pages_hit += 1;
            bytes += n as u64;
        }
    });
    READ_BYTES[class].fetch_add(bytes, Relaxed);
    READ_PAGES[class].fetch_add(pages_hit, Relaxed);
    ALL_READ.fetch_add(pages_hit, Relaxed);
}

/// The frame-rate line's: one line, `frames` since the last.
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let now = FRAME.load(Relaxed);
    let live = {
        let mut map = MAP.lock().unwrap_or_else(|e| e.into_inner());
        map.as_mut().map_or(0, |m| {
            m.retain(|_, e| now.saturating_sub(e.cur.0) <= WITHIN + 1);
            m.len()
        })
    };
    let [put, landed] = [0, 1].map(|i| PUT[i].swap(0, Relaxed) as f64);
    let read = ALL_READ.swap(0, Relaxed) as f64;
    let age = AGE.each_ref().map(|a| a.swap(0, Relaxed));
    let by: Vec<String> = (0..CLASSES.len())
        .map(|i| {
            let b = READ_BYTES[i].swap(0, Relaxed) as f64 / 1e6 / frames;
            let p = READ_PAGES[i].swap(0, Relaxed) as f64 * PAGE as f64 / 1e6 / frames;
            format!("{} {b:.2}/{p:.2}", CLASSES[i])
        })
        .collect();
    let landed_mb = landed * PAGE as f64 / 1e6 / frames;
    let read_mb = read * PAGE as f64 / 1e6 / frames;
    let never = if landed > 0.0 { (100.0 * (1.0 - read / landed)).max(0.0) } else { 0.0 };
    tracing::info!(
        "VICTORY_FETCH_STAT: landed {:.1} MB/frame written ({landed_mb:.1} MB of 4 KiB pages noted); pages first read by host steps within {WITHIN} frames \
         {read_mb:.2} MB/frame (at 0/1/2 frames: {}/{}/{} pages), by class MB of the read's bytes / MB of pages: {}; \
         never read by host steps {never:.0}% of landed pages (the last {WITHIN} frames of the period not yet expired); title threads: not sampled (mode 2 not built); {live} blocks live",
        put / 1e6 / frames,
        age[0],
        age[1],
        age[2],
        by.join(", ")
    );
}
