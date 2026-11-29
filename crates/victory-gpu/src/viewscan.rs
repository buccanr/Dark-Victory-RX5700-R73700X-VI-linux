//! `VICTORY_VIEW_SCAN=1` (Wine only; off by default): shadow of a write
//! watch for the title's views. The guards (`watch`) stay in charge. Beside
//! them, every view is registered with userfaultfd async write-protect in a
//! Wine unixlib (`native/victory_uffd`, `victory_uffd.so` next to the exe),
//! and where the guards answer "which blocks were written since the last
//! asking" (`watch::writes_after`) the kernel is asked too (PAGEMAP_SCAN,
//! with reset) and the two answers are compared. Nothing here changes what
//! the guards or the copies do.
//!
//! The kernel keeps the bit per mapping, and the title writes a page through
//! one view while another is read. So the scan covers every view of the
//! asked pages, and a block written at any is pending at all of them
//! (as the guards open all of them). Pending blocks are consumed by the
//! asking of that block's range, as the guards' answer is by theirs.
//!
//! Limits: the guards' answer holds blocks "not clean" for want of proof
//! (never guarded, a hole filled, a view that could not be covered), which
//! the scan cannot know; those are counted apart. A write between the scan
//! and the guards' look is told at once by the guards and a time later by
//! the scan (a second scan after the look finds it: "raced", and "late" at
//! the next asking). Only askings that reach the guards are compared; the
//! quick paths (bits, ahead) are not.
//!
//! Call through `__wine_unix_call_dispatcher` (ntdll export, a variable
//! holding the function), the library loaded by name through
//! `NtQueryVirtualMemory(MemoryWineLoadUnixLibByName = 1002)`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

const BLOCK: usize = 64 << 10;
/// `MemoryWineLoadUnixLibByName` (include/winternl.h).
const LOAD_BY_NAME: i32 = 1002;
const CALL_INIT: u32 = 0;
const CALL_REGISTER: u32 = 1;
const CALL_UNREGISTER: u32 = 2;
const CALL_SCAN: u32 = 3;
const CALL_SELF_TEST: u32 = 4;
/// Regions one call returns at most.
const CAP: usize = 4096;
/// The checks `self_test` passes when all is well (bits 0-9).
const SELF_TEST_ALL: u64 = 0x3ff;

#[repr(C)]
#[derive(Default)]
struct InitArgs {
    features: u64,
    err: i32,
    pad: i32,
}
#[repr(C)]
#[derive(Default)]
struct RegArgs {
    base: u64,
    len: u64,
    total_bytes: u64,
    ns: u64,
    bad: u64,
    err: i32,
    pad: i32,
}
#[repr(C)]
#[derive(Default)]
struct ScanArgs {
    base: u64,
    len: u64,
    out: u64,
    cap: u64,
    reset: u64,
    regions: u64,
    resume: u64,
    scanned: u64,
    ns: u64,
    lost: u64,
    err: i32,
    pad: i32,
}
#[repr(C)]
#[derive(Default)]
struct TestArgs {
    passed: u64,
    failed: u64,
    features: u64,
    err: i32,
    step: i32,
}
/// The kernel's `struct page_region`.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Region {
    start: u64,
    end: u64,
    categories: u64,
}

type Dispatch = unsafe extern "system" fn(u64, u32, *mut c_void) -> i32;

struct Lib {
    dispatch: Dispatch,
    handle: u64,
}

impl Lib {
    fn call<T>(&self, code: u32, args: &mut T) -> i32 {
        // SAFETY: the unixlib's entry takes the args struct of its code.
        unsafe { (self.dispatch)(self.handle, code, std::ptr::from_mut(args).cast()) }
    }
}

fn wine() -> bool {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    // SAFETY: plain lookups in ntdll, always loaded.
    unsafe {
        let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
    }
}

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VIEW_SCAN").is_some_and(|v| v == "1") && wine())
}

fn load() -> Result<Lib, String> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    let exe = std::env::current_exe().map_err(|e| format!("no exe path: {e}"))?;
    let path = exe.with_file_name("victory_uffd.so").to_string_lossy().into_owned();
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
    let nt: Vec<u16> = format!(r"\??\{path}").encode_utf16().collect();
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum: u16,
        buffer: *const u16,
    }
    let name = UnicodeString { length: (nt.len() * 2) as u16, maximum: (nt.len() * 2) as u16, buffer: nt.as_ptr() };
    type Query = unsafe extern "system" fn(isize, *const c_void, i32, *mut c_void, usize, *mut usize) -> i32;
    // SAFETY: lookups in ntdll; the query writes two words (the .so handle,
    // the call table); the dispatcher is a variable holding a function.
    unsafe {
        let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        let query = GetProcAddress(ntdll, c"NtQueryVirtualMemory".as_ptr().cast()).ok_or("no NtQueryVirtualMemory")?;
        let query: Query = std::mem::transmute(query);
        let mut out = [0u64; 2];
        let status = query(-1, std::ptr::from_ref(&name).cast(), LOAD_BY_NAME, out.as_mut_ptr().cast(), 16, std::ptr::null_mut());
        if status != 0 {
            return Err(format!("loading {path}: status {status:#x}"));
        }
        let var = GetProcAddress(ntdll, c"__wine_unix_call_dispatcher".as_ptr().cast()).ok_or("no __wine_unix_call_dispatcher")?;
        let dispatch = *(var as *const Option<Dispatch>);
        let dispatch = dispatch.ok_or("the dispatcher is not set")?;
        Ok(Lib { dispatch, handle: out[1] })
    }
}

fn lib() -> Option<&'static Lib> {
    static LIB: OnceLock<Option<Lib>> = OnceLock::new();
    if !on() {
        return None;
    }
    LIB.get_or_init(|| {
        let ready = load().and_then(|lib| {
            let mut init = InitArgs::default();
            if lib.call(CALL_INIT, &mut init) != 0 {
                return Err(format!("userfaultfd/pagemap: errno {}", -init.err));
            }
            let mut test = TestArgs::default();
            let status = lib.call(CALL_SELF_TEST, &mut test);
            tracing::info!(
                "VICTORY_VIEW_SCAN: unixlib loaded (shadow mode: the guards stay in charge); uffd features {:#x}; self test status {status:#x}, passed {:#x} of {SELF_TEST_ALL:#x}, failed {:#x}, errno {} at step {}",
                init.features, test.passed, test.failed, -test.err, test.step
            );
            if status != 0 || test.passed != SELF_TEST_ALL {
                return Err("the self test failed".into());
            }
            Ok(lib)
        });
        match ready {
            Ok(lib) => Some(lib),
            Err(why) => {
                tracing::warn!("VICTORY_VIEW_SCAN: disabled: {why}");
                None
            }
        }
    })
    .as_ref()
}

#[derive(Default)]
struct State {
    /// Registered ranges, start to end.
    registered: BTreeMap<usize, usize>,
    /// Blocks written (by the scan) at some view and not yet told to an asking of theirs.
    pending: BTreeSet<usize>,
    /// Blocks the guards told written that a scan after their look found written: the scan tells them at the next asking.
    owed: BTreeSet<usize>,
    /// Blocks we wrote ourselves (`writing`, `wrote`) since their asking.
    ours: BTreeSet<usize>,
    /// Blocks a fault opened since their asking.
    faulted: BTreeSet<usize>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    f(STATE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default))
}

impl State {
    fn overlaps(&self, a: usize, b: usize) -> bool {
        self.registered.range(..b).next_back().is_some_and(|(_, &end)| end > a)
    }

    fn cut(&mut self, a: usize, b: usize) {
        let hit: Vec<(usize, usize)> = self.registered.range(..b).rev().take_while(|&(_, &e)| e > a).map(|(&s, &e)| (s, e)).collect();
        for (s, e) in hit {
            self.registered.remove(&s);
            if s < a {
                self.registered.insert(s, a);
            }
            if e > b {
                self.registered.insert(b, e);
            }
        }
    }
}

// Counters since the last line.
static REG_CALLS: AtomicU64 = AtomicU64::new(0);
static REG_NS: AtomicU64 = AtomicU64::new(0);
static REG_BAD: AtomicU64 = AtomicU64::new(0);
static REG_TOTAL_NS: AtomicU64 = AtomicU64::new(0);
static REGISTERED: AtomicU64 = AtomicU64::new(0);
static UNREG_CALLS: AtomicU64 = AtomicU64::new(0);
static LOST: AtomicU64 = AtomicU64::new(0);
const ASKS: usize = 0;
const BOTH: usize = 1;
const MISSED: usize = 2;
const UNREGISTERED: usize = 3;
const NOT_CLEAN: usize = 4;
const RACED: usize = 5;
const OURS: usize = 6;
const LATE: usize = 7;
const UNEXPLAINED: usize = 8;
const SCAN_NS: usize = 9;
const REGIONS: usize = 10;
const SCANS: usize = 11;
const SCANNED: usize = 12;
const GUARD_NONE: usize = 13;
static COUNT: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];
/// Since the start: missed, unexplained.
static TOTAL: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn count(i: usize, n: u64) {
    COUNT[i].fetch_add(n, Relaxed);
}

/// A view `[at, at + len)` was mapped (writable): register it.
pub(crate) fn register(at: usize, len: usize) {
    if len == 0 || !on() {
        return;
    }
    let Some(lib) = lib() else {
        return;
    };
    let mut a = RegArgs { base: at as u64, len: len as u64, ..Default::default() };
    lib.call(CALL_REGISTER, &mut a);
    REG_CALLS.fetch_add(1, Relaxed);
    REG_NS.fetch_add(a.ns, Relaxed);
    REG_TOTAL_NS.fetch_add(a.ns, Relaxed);
    REG_BAD.fetch_add(a.bad, Relaxed);
    REGISTERED.store(a.total_bytes, Relaxed);
    if a.err != 0 && REG_BAD.load(Relaxed) == a.bad {
        tracing::warn!("VICTORY_VIEW_SCAN: registering {at:#x} + {len:#x}: errno {}, {:#x} bytes not registered (more such are counted)", -a.err, a.bad);
    }
    state(|s| {
        s.cut(at, at + len);
        // (A range that failed whole was registered by blocks: what it could.)
        if a.bad < len as u64 {
            s.registered.insert(at, at + len);
        }
    });
}

/// Title memory `[at, at + len)` is unmapped or its mapping replaced: its
/// registration goes with it.
pub(crate) fn unregister(at: usize, len: usize) {
    if len == 0 || !on() {
        return;
    }
    let end = at.saturating_add(len);
    if !state(|s| s.overlaps(at, end)) {
        return;
    }
    let Some(lib) = lib() else {
        return;
    };
    let mut a = RegArgs { base: at as u64, len: (end - at) as u64, ..Default::default() };
    lib.call(CALL_UNREGISTER, &mut a);
    UNREG_CALLS.fetch_add(1, Relaxed);
    REGISTERED.store(a.total_bytes, Relaxed);
    state(|s| s.cut(at, end));
}

/// We write title memory `[at, at + len)`: what the scan finds there is ours.
pub(crate) fn ours(at: usize, len: usize) {
    if len == 0 || !on() {
        return;
    }
    state(|s| {
        if s.ours.len() > 1 << 20 {
            s.ours.clear();
        }
        s.ours.extend(at / BLOCK..at.saturating_add(len).div_ceil(BLOCK));
    });
}

/// A fault of the title opened `block`.
pub(crate) fn faulted(block: usize) {
    if !on() {
        return;
    }
    state(|s| {
        if s.faulted.len() > 1 << 20 {
            s.faulted.clear();
        }
        s.faulted.insert(block);
    });
}

thread_local! {
    static OUT: std::cell::RefCell<Vec<Region>> = std::cell::RefCell::new(vec![Region::default(); CAP]);
}

/// The blocks written in `ranges` (addresses, in order), the kernel's written bits reset.
fn scan(lib: &Lib, ranges: &[(usize, usize)]) -> Vec<usize> {
    let mut blocks: Vec<usize> = Vec::new();
    OUT.with(|out| {
        let mut out = out.borrow_mut();
        for &(from, to) in ranges {
            let mut base = from;
            while base < to {
                let mut a = ScanArgs {
                    base: base as u64,
                    len: (to - base) as u64,
                    out: out.as_mut_ptr() as u64,
                    cap: CAP as u64,
                    reset: 1,
                    ..Default::default()
                };
                lib.call(CALL_SCAN, &mut a);
                count(SCAN_NS, a.ns);
                count(SCANS, 1);
                count(SCANNED, a.scanned);
                count(REGIONS, a.regions);
                LOST.fetch_add(a.lost, Relaxed);
                for r in &out[..a.regions as usize] {
                    for block in r.start as usize / BLOCK..=(r.end as usize - 1) / BLOCK {
                        if blocks.last() != Some(&block) {
                            blocks.push(block);
                        }
                    }
                }
                if a.err != 0 || a.resume as usize <= base {
                    break;
                }
                base = a.resume as usize;
            }
        }
    });
    blocks
}

/// A scan made ahead of the guards' look at blocks `[first, last)`.
pub(crate) struct Before {
    first: usize,
    last: usize,
    ranges: Vec<(usize, usize)>,
    /// Block to the blocks that show the same page (itself among them).
    groups: HashMap<usize, Vec<usize>>,
    /// The blocks of the range the scan says were written.
    consumed: Vec<usize>,
}

fn expand(groups: &HashMap<usize, Vec<usize>>, written: &[usize], into: &mut BTreeSet<usize>) {
    for &w in written {
        match groups.get(&w) {
            Some(members) => into.extend(members.iter().copied()),
            None => {
                into.insert(w);
            }
        }
    }
}

/// Scans (with reset) every view of the pages of blocks `[first, last)`, ahead of the guards' look.
pub(crate) fn before(first: usize, last: usize) -> Option<Before> {
    if !on() || first >= last {
        return None;
    }
    let lib = lib()?;
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut others: BTreeSet<usize> = BTreeSet::new();
    for (page, rest) in crate::inplace::shown_elsewhere(first * BLOCK, last * BLOCK) {
        let mut members = vec![page / BLOCK];
        members.extend(rest.iter().map(|&at| at / BLOCK));
        for &m in &members {
            if !(first..last).contains(&m) {
                others.insert(m);
            }
            groups.insert(m, members.clone());
        }
    }
    let mut ranges = vec![(first * BLOCK, last * BLOCK)];
    let mut sorted: Vec<usize> = others.into_iter().collect();
    sorted.sort_unstable();
    for block in sorted {
        let joined = ranges.len() > 1 && ranges.last().is_some_and(|r| r.1 == block * BLOCK);
        if joined {
            ranges.last_mut().unwrap().1 += BLOCK;
        } else {
            ranges.push((block * BLOCK, (block + 1) * BLOCK));
        }
    }
    let written = scan(lib, &ranges);
    let consumed = state(|s| {
        expand(&groups, &written, &mut s.pending);
        let hit: Vec<usize> = s.pending.range(first..last).copied().collect();
        for b in &hit {
            s.pending.remove(b);
        }
        hit
    });
    Some(Before { first, last, ranges, groups, consumed })
}

/// The guards looked at the range and told `guard` (blocks written; `None`: not a view): compare.
pub(crate) fn after(before: Option<Before>, guard: Option<&[usize]>) {
    let Some(b) = before else {
        return;
    };
    let Some(lib) = lib() else {
        return;
    };
    // A second scan: writes between the first and the guards' look.
    let late_scan = scan(lib, &b.ranges);
    let mut again: BTreeSet<usize> = BTreeSet::new();
    expand(&b.groups, &late_scan, &mut again);
    let Some(guard) = guard else {
        count(GUARD_NONE, 1);
        // Not a view: nothing to compare; what the scan found stays pending.
        state(|s| {
            s.pending.extend(b.consumed.iter().copied());
            s.pending.extend(again);
        });
        return;
    };
    count(ASKS, 1);
    let mut n = [0u64; 9];
    state(|s| {
        let explained = |set: &BTreeSet<usize>, block: usize| match b.groups.get(&block) {
            Some(members) => members.iter().any(|m| set.contains(m)),
            None => set.contains(&block),
        };
        for &g in guard {
            if b.consumed.binary_search(&g).is_ok() {
                n[BOTH] += 1;
            } else if again.contains(&g) {
                s.owed.insert(g);
                n[RACED] += 1;
            } else if explained(&s.faulted, g) {
                n[MISSED] += 1;
            } else if !s.overlaps(g * BLOCK, (g + 1) * BLOCK) {
                n[UNREGISTERED] += 1;
            } else {
                n[NOT_CLEAN] += 1;
            }
        }
        for &c in &b.consumed {
            if guard.binary_search(&c).is_ok() {
                continue;
            }
            if s.owed.remove(&c) {
                n[LATE] += 1;
            } else if explained(&s.ours, c) {
                n[OURS] += 1;
            } else {
                n[UNEXPLAINED] += 1;
            }
        }
        s.pending.extend(again);
        for block in b.first..b.last {
            s.ours.remove(&block);
            s.faulted.remove(&block);
        }
    });
    for i in [BOTH, MISSED, UNREGISTERED, NOT_CLEAN, RACED, OURS, LATE, UNEXPLAINED] {
        count(i, n[i]);
    }
    TOTAL[0].fetch_add(n[MISSED], Relaxed);
    TOTAL[1].fetch_add(n[UNEXPLAINED], Relaxed);
}

/// The frame-rate line's: one line, `frames` since the last.
pub(crate) fn line(frames: f64) {
    if !on() || lib().is_none() {
        return;
    }
    let c: Vec<f64> = COUNT.iter().map(|n| n.swap(0, Relaxed) as f64).collect();
    let reg_ns = REG_NS.swap(0, Relaxed) as f64;
    let reg_calls = REG_CALLS.swap(0, Relaxed);
    let unreg = UNREG_CALLS.swap(0, Relaxed);
    let (pending, owed, ranges) = state(|s| (s.pending.len(), s.owed.len(), s.registered.len()));
    let f = |i: usize| c[i] / frames;
    tracing::info!(
        "VICTORY_VIEW_SCAN (shadow) per frame: {:.1} askings compared ({:.2} not views); blocks written in both {:.1}; guards only: {:.2} missed by the scan (a fault opened it; dangerous), \
         {:.1} not registered, {:.1} not clean for want of proof, {:.2} raced; scan only: {:.2} ours, {:.2} late, {:.2} unexplained (since start: {} missed, {} unexplained); \
         scan {:.2} ms in {:.1} calls, {:.1} regions, {:.1} MB walked; registered {:.1} MB in {ranges} ranges, {reg_calls} registrations {:.1} ms this period ({:.1} ms in all, {} bytes refused), {unreg} unregistrations, {} bytes lost to remaps; {pending} pending, {owed} owed",
        f(ASKS),
        f(GUARD_NONE),
        f(BOTH),
        f(MISSED),
        f(UNREGISTERED),
        f(NOT_CLEAN),
        f(RACED),
        f(OURS),
        f(LATE),
        f(UNEXPLAINED),
        TOTAL[0].load(Relaxed),
        TOTAL[1].load(Relaxed),
        c[SCAN_NS] / 1e6 / frames,
        f(SCANS),
        f(REGIONS),
        c[SCANNED] / 1e6 / frames,
        REGISTERED.load(Relaxed) as f64 / 1e6,
        reg_ns / 1e6,
        REG_TOTAL_NS.load(Relaxed) as f64 / 1e6,
        REG_BAD.load(Relaxed),
        LOST.load(Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_ranges_are_cut() {
        let mut s = State::default();
        s.registered.insert(0x10000, 0x40000);
        s.cut(0x20000, 0x30000);
        assert_eq!(s.registered.iter().map(|(&a, &b)| (a, b)).collect::<Vec<_>>(), vec![(0x10000, 0x20000), (0x30000, 0x40000)]);
        assert!(s.overlaps(0x1f000, 0x21000));
        assert!(!s.overlaps(0x20000, 0x30000));
        s.cut(0, usize::MAX);
        assert!(s.registered.is_empty());
    }
}
