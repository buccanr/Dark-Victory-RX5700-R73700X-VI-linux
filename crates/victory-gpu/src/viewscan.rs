//! `VICTORY_VIEW_SCAN=1` (Wine only; off by default): shadow of a write
//! watch for the title's views. The guards (`watch`) stay in charge. Beside
//! them, every view is registered with userfaultfd async write-protect in a
//! Wine unixlib (`native/victory_uffd`, `victory_uffd.so` next to the exe;
//! views are registered in batches), and one scan pass over all registered
//! ranges (PAGEMAP_SCAN with reset, `scan_many`, a few threads) is made where
//! a submission starts to ask (`pass`, throttled to a fraction of the time).
//! A pass fills a journal: block -> the pass that found it written. Where the
//! guards answer "which blocks were written since the last asking"
//! (`watch::writes_after`) the journal's blocks of that range are consumed
//! and the two answers compared (`compare`). Nothing here changes what the
//! guards or the copies do.
//!
//! The kernel keeps the bit per mapping, and the title writes a page through
//! one view while another is read. So a block found written at any view is
//! pending at all views of its page (as the guards open all of them).
//!
//! A write after the last pass and before the guards' look is told by the
//! guards and, a pass or two later, by the scan: a guards-only block waits
//! two passes for that ("raced"), and a block both told is owed once ("late"
//! when the scan tells a write the guards already did). Guards-only blocks
//! the scan never tells are sorted: before the first pass, near a mapping or
//! remap, aliased in more than `MANY_VIEWS` views, written by us, not
//! opened by any write ("not clean for want of proof"), or a miss (a title
//! write opened the guard and the scan has nothing). Only askings that reach
//! the guards are compared.
//!
//! The scan resets written bits, so it never uses `PM_SCAN_CHECK_WPASYNC`
//! (the first VMA not registered would fail the call after the earlier
//! VMAs' bits were reset and their results dropped: writes lost); the kernel
//! skips such VMAs instead. The parts of the ranges that are not WP-allowed
//! (a mapping replaced without our being told) are listed by a probe, and
//! `repair` registers the views among them again.
//!
//! Call through `__wine_unix_call_dispatcher` (ntdll export, a variable
//! holding the function), the library loaded by name through
//! `NtQueryVirtualMemory(MemoryWineLoadUnixLibByName = 1002)`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const BLOCK: usize = 64 << 10;
/// `MemoryWineLoadUnixLibByName` (include/winternl.h).
const LOAD_BY_NAME: i32 = 1002;
const CALL_INIT: u32 = 0;
const CALL_UNREGISTER: u32 = 2;
const CALL_SELF_TEST: u32 = 4;
const CALL_REGISTER_MANY: u32 = 5;
const CALL_SCAN_MANY: u32 = 6;
const CALL_STATS: u32 = 7;
/// Regions one call returns at most.
const CAP: usize = 16384;
/// The checks `self_test` passes when all is well (bits 0-15).
const SELF_TEST_ALL: u64 = 0xffff;
/// Invalid (not WP-allowed) ranges one scan call returns at most.
const GAPS_CAP: usize = 2048;
/// Passes of invalid ranges and re-registrations kept, for the examples.
const HISTORY: usize = 8;
const REREG_KEPT: usize = 4096;
/// Views queued before they are registered together.
const REG_BATCH: usize = 64;
/// A scan piece is at most this long (the threads share the work by pieces).
const PIECE: usize = 256 << 20;
/// Events (mappings, registrations, remaps) kept, for the time since one.
const EVENTS: usize = 1 << 16;
/// A guards-only block this near (ms) to an event of one of its views is put to it.
const NEAR_MS: u64 = 1000;
/// Guards-only blocks waiting for the scan, at most.
const UNRESOLVED: usize = 8192;
/// Examples logged per run, per kind.
const EXAMPLES: u64 = 20;
const EXAMPLES_OTHER: u64 = 5;
const EXAMPLES_GAPS: u64 = 10;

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
struct TestArgs {
    passed: u64,
    failed: u64,
    features: u64,
    err: i32,
    step: i32,
}
#[repr(C)]
#[derive(Default)]
struct ManyRegArgs {
    ranges: u64,
    n: u64,
    total_bytes: u64,
    ns: u64,
    bad: u64,
    merged: u64,
    ns_register: u64,
    ns_wp: u64,
    err: i32,
    pad: i32,
}
#[repr(C)]
#[derive(Default)]
struct ManyScanArgs {
    ranges: u64,
    n: u64,
    out: u64,
    cap: u64,
    reset: u64,
    probe: u64,
    regions: u64,
    resume: u64,
    scanned: u64,
    ns: u64,
    lost: u64,
    calls: u64,
    invalid: u64,
    gaps: u64,
    gaps_cap: u64,
    gaps_n: u64,
    ns_probe: u64,
    err: i32,
    pad: i32,
}
#[repr(C)]
#[derive(Default)]
struct StatsArgs {
    ranges: u64,
    bytes: u64,
    ns_register: u64,
    ns_wp: u64,
    n_register: u64,
    n_wp: u64,
    lost: u64,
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


/// A guards-only block waiting for the scan.
struct Unresolved {
    block: usize,
    at: Instant,
    frame: u64,
    /// Passes done when the guards told it.
    done: u64,
    /// Addresses of the page's views (empty: not a view).
    views: Vec<usize>,
    registered: bool,
    /// A write opened its guard: `Some(true)` from our own code.
    faulted: Option<bool>,
    ours: bool,
    range: (usize, usize),
}

#[derive(Default)]
struct State {
    /// Registered ranges, start to end.
    registered: BTreeMap<usize, usize>,
    /// `registered` with touching ranges joined (what a pass walks).
    merged: Option<Vec<(usize, usize)>>,
    /// Views mapped and not registered yet.
    queued: Vec<(usize, usize)>,
    /// Mappings, registrations and remaps, oldest first.
    events: VecDeque<(Instant, usize, usize, &'static str)>,
    /// Invalid ranges (not WP-allowed though registered) the last passes found, by pass.
    gap_hist: VecDeque<(u64, Vec<(usize, usize)>)>,
    /// Re-registrations and drops: range, pass, re-registered (else dropped).
    rereg: VecDeque<(usize, usize, u64, bool)>,
    /// Blocks the scan found written (at some view) and no asking has consumed, with the pass.
    pending: BTreeMap<usize, u64>,
    /// Blocks the guards told that the scan may tell again, with the pass count then.
    owed: HashMap<usize, u64>,
    unresolved: Vec<Unresolved>,
    /// Passes done.
    done: u64,
    /// Blocks we wrote ourselves (`writing`, `wrote`, `landed_beside`) since their asking.
    ours: BTreeSet<usize>,
    /// Blocks a fault opened since their asking (true: from our own code).
    faulted: BTreeMap<usize, bool>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Held by registrations and unregistrations, so a queue is registered in order with them.
static REG_LOCK: Mutex<()> = Mutex::new(());
static PASS_LOCK: Mutex<()> = Mutex::new(());

fn state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    f(STATE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default))
}

impl State {
    fn overlaps(&self, a: usize, b: usize) -> bool {
        self.registered.range(..b).next_back().is_some_and(|(_, &end)| end > a)
    }

    fn cut(&mut self, a: usize, b: usize) {
        self.merged = None;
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

    /// What a pass walks: the registered ranges that are known views
    /// (`inplace`), touching ones joined. Registered memory that is not a
    /// known view is dropped from the registry and not scanned: the address
    /// may be another's (Wine's own write watch) by now.
    fn merged(&mut self) -> &[(usize, usize)] {
        if self.merged.is_none() {
            self.merged_from(&crate::inplace::view_ranges());
        }
        self.merged.as_deref().unwrap_or_default()
    }

    fn merged_from(&mut self, views: &[(usize, usize)]) {
        let mut out: Vec<(usize, usize)> = Vec::new();
        let mut unknown: Vec<(usize, usize)> = Vec::new();
        let mut j = 0;
        for (&s, &e) in &self.registered {
            while j < views.len() && views[j].1 <= s {
                j += 1;
            }
            let mut at = s;
            let mut k = j;
            while at < e {
                match views.get(k) {
                    Some(&(vs, ve)) if vs < e => {
                        if vs > at {
                            unknown.push((at, vs.min(e)));
                        }
                        let (x, y) = (vs.max(at), ve.min(e));
                        if x < y {
                            match out.last_mut() {
                                Some(last) if last.1 == x => last.1 = y,
                                _ => out.push((x, y)),
                            }
                        }
                        at = y.max(at);
                        k += 1;
                    }
                    _ => {
                        unknown.push((at, e));
                        break;
                    }
                }
            }
        }
        if !unknown.is_empty() {
            count(SKIPPED, unknown.len() as u64);
            for (a, b) in unknown {
                self.cut(a, b);
            }
        }
        self.merged = Some(out);
    }

    fn event(&mut self, a: usize, b: usize, kind: &'static str) {
        if self.events.len() >= EVENTS {
            self.events.pop_front();
        }
        self.events.push_back((Instant::now(), a, b, kind));
    }

    /// Time before `at` and kind of the newest event touching one of `views` (blocks at those addresses); with `window`, none older. Repairs are not events of the title.
    fn since_event(&self, at: Instant, views: &[usize], window: Option<Duration>) -> Option<(Duration, &'static str)> {
        for &(t, a, b, kind) in self.events.iter().rev() {
            if kind == "rereg" || kind == "dropped" {
                continue;
            }
            let Some(age) = at.checked_duration_since(t) else {
                continue;
            };
            if window.is_some_and(|w| age > w) {
                return None;
            }
            if views.iter().any(|&v| v < b && v + BLOCK > a) {
                return Some((age, kind));
            }
        }
        None
    }
}

// Counters since the last line.
static REG_CALLS: AtomicU64 = AtomicU64::new(0);
static REG_NS: AtomicU64 = AtomicU64::new(0);
static REG_BAD: AtomicU64 = AtomicU64::new(0);
static REG_TOTAL_NS: AtomicU64 = AtomicU64::new(0);
static REG_VIEWS: AtomicU64 = AtomicU64::new(0);
static REG_MERGED: AtomicU64 = AtomicU64::new(0);
static REGISTERED: AtomicU64 = AtomicU64::new(0);
static UNREG_CALLS: AtomicU64 = AtomicU64::new(0);
static LOST: AtomicU64 = AtomicU64::new(0);
const ASKS: usize = 0;
const BOTH: usize = 1;
/// Guards-only, by what explains it (see the module doc).
const STARTUP: usize = 2;
const NEAR_MAP: usize = 3;
const MANY: usize = 4;
const OURS_GUARD: usize = 5;
const NOT_CLEAN: usize = 6;
const MISSED: usize = 7;
const RACED: usize = 8;
/// Scan-only.
const OURS: usize = 9;
const LATE: usize = 10;
const UNEXPLAINED: usize = 11;
const GUARD_NONE: usize = 12;
const PASS_NS: usize = 13;
const PASSES: usize = 14;
const CALLS: usize = 15;
const REGIONS: usize = 16;
const SCANNED: usize = 17;
const INVALID: usize = 18;
const THREADS: usize = 19;
const DROPPED: usize = 20;
const PROBE_NS: usize = 21;
const REREG: usize = 22;
const DROP_BYTES: usize = 23;
const GAPS: usize = 24;
const SKIPPED: usize = 25;
const N: usize = 26;
static COUNT: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
/// The same since the start.
static TOTAL: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
/// Examples logged: guards-only missed, guards-only otherwise, scan-only unexplained.
static LOGGED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn count(i: usize, n: u64) {
    COUNT[i].fetch_add(n, Relaxed);
    TOTAL[i].fetch_add(n, Relaxed);
}

fn start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Registers the queued views, in one call. The caller holds `REG_LOCK`.
fn flush_locked(lib: &Lib) {
    let queued = state(|s| std::mem::take(&mut s.queued));
    if queued.is_empty() {
        return;
    }
    let ranges: Vec<[u64; 2]> = queued.iter().map(|&(at, len)| [at as u64, len as u64]).collect();
    let mut a = ManyRegArgs { ranges: ranges.as_ptr() as u64, n: ranges.len() as u64, ..Default::default() };
    lib.call(CALL_REGISTER_MANY, &mut a);
    REG_CALLS.fetch_add(1, Relaxed);
    REG_VIEWS.fetch_add(queued.len() as u64, Relaxed);
    REG_MERGED.fetch_add(a.merged, Relaxed);
    REG_NS.fetch_add(a.ns, Relaxed);
    REG_TOTAL_NS.fetch_add(a.ns, Relaxed);
    REG_BAD.fetch_add(a.bad, Relaxed);
    REGISTERED.store(a.total_bytes, Relaxed);
    if a.err != 0 && a.bad != 0 && REG_BAD.load(Relaxed) == a.bad {
        tracing::warn!("VICTORY_VIEW_SCAN: registering {} views: errno {}, {:#x} bytes not registered (more such are counted)", queued.len(), -a.err, a.bad);
    }
    state(|s| {
        for &(at, len) in &queued {
            s.cut(at, at + len);
            s.registered.insert(at, at + len);
            s.event(at, at + len, "reg");
        }
    });
}

fn flush() {
    if let Some(lib) = lib() {
        let _g = REG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        flush_locked(lib);
    }
}

/// A view `[at, at + len)` was mapped (writable): it is registered with the
/// next batch (a pass, an unregistration, or `REG_BATCH` views).
pub(crate) fn register(at: usize, len: usize) {
    if len == 0 || !on() || lib().is_none() {
        return;
    }
    let full = state(|s| {
        s.event(at, at + len, "map");
        s.queued.push((at, len));
        s.queued.len() >= REG_BATCH
    });
    if full {
        flush();
    }
}

/// Title memory `[at, at + len)` is unmapped or its mapping replaced: its
/// registration goes with it.
pub(crate) fn unregister(at: usize, len: usize) {
    if len == 0 || !on() {
        return;
    }
    let Some(lib) = lib() else {
        return;
    };
    let _g = REG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    flush_locked(lib);
    let end = at.saturating_add(len);
    if !state(|s| s.overlaps(at, end)) {
        return;
    }
    let mut a = RegArgs { base: at as u64, len: (end - at) as u64, ..Default::default() };
    lib.call(CALL_UNREGISTER, &mut a);
    UNREG_CALLS.fetch_add(1, Relaxed);
    REGISTERED.store(a.total_bytes, Relaxed);
    state(|s| {
        s.cut(at, end);
        s.event(at, end, "unreg");
    });
}

/// The title frees (or decommits) `[at, at + len)` (0: the allocation at `at`):
/// no unregistration is told of that, `repair` finds what it did.
pub(crate) fn freed(at: usize, len: usize) {
    if !on() {
        return;
    }
    state(|s| {
        // Out of the registry at once (no scan of an address that may be another's): len 0 is the allocation, here the registered run from `at`.
        let mut end = at.saturating_add(len);
        if len == 0 {
            end = at;
            for (&a, &b) in s.registered.range(at..) {
                if a > end {
                    break;
                }
                end = b;
            }
            end = end.max(at + BLOCK);
        }
        s.event(at, end, "free");
        s.cut(at, end);
    });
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

/// The address range of our own image.
fn image() -> (usize, usize) {
    static IMAGE: OnceLock<(usize, usize)> = OnceLock::new();
    *IMAGE.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
        // SAFETY: our own loaded image: the DOS header, then the NT headers it points at.
        unsafe {
            let base = GetModuleHandleA(std::ptr::null()) as usize;
            if base == 0 {
                return (0, 0);
            }
            let nt = base + (base as *const u32).byte_add(0x3c).read_unaligned() as usize;
            let size = (nt as *const u32).byte_add(24 + 56).read_unaligned() as usize;
            (base, base + size)
        }
    })
}

/// A fault of the title at `ip` opened `block`.
pub(crate) fn faulted(block: usize, ip: usize) {
    if !on() {
        return;
    }
    let (a, b) = image();
    let own = (a..b).contains(&ip);
    state(|s| {
        if s.faulted.len() > 1 << 20 {
            s.faulted.clear();
        }
        let e = s.faulted.entry(block).or_insert(own);
        *e &= own;
    });
}

/// The blocks that show the same page as `block` (itself among them).
fn members(block: usize) -> Vec<usize> {
    let pages = crate::inplace::pages_of(block * BLOCK);
    if pages.is_empty() || pages.len() > crate::watch::MANY_VIEWS {
        return vec![block];
    }
    pages.into_iter().map(|p| p / BLOCK).collect()
}

#[derive(Default)]
struct Walk {
    blocks: Vec<usize>,
    ns: u64,
    calls: u64,
    regions: u64,
    scanned: u64,
    lost: u64,
    invalid: u64,
    probe_ns: u64,
    gaps: Vec<(usize, usize)>,
}

/// Walks `pieces` (registered ranges, touching ones joined), the kernel's written bits reset.
fn walk(lib: &Lib, pieces: &[(usize, usize)]) -> Walk {
    let mut w = Walk::default();
    let mut out = vec![Region::default(); CAP];
    let mut gaps = vec![Region::default(); GAPS_CAP];
    let mut probe = 1;
    let mut input: Vec<[u64; 2]> = pieces.iter().map(|&(a, b)| [a as u64, b as u64]).collect();
    let mut from = 0;
    while from < input.len() {
        let mut a = ManyScanArgs {
            ranges: input[from..].as_ptr() as u64,
            n: (input.len() - from) as u64,
            out: out.as_mut_ptr() as u64,
            cap: CAP as u64,
            reset: 1,
            probe,
            gaps: gaps.as_mut_ptr() as u64,
            gaps_cap: GAPS_CAP as u64,
            ..Default::default()
        };
        lib.call(CALL_SCAN_MANY, &mut a);
        w.ns += a.ns;
        w.calls += a.calls;
        w.regions += a.regions;
        w.scanned += a.scanned;
        w.lost += a.lost;
        w.invalid += a.invalid;
        w.probe_ns += a.ns_probe;
        w.gaps.extend(gaps[..a.gaps_n as usize].iter().map(|g| (g.start as usize, g.end as usize)));
        probe = 0;
        for r in &out[..a.regions as usize] {
            for block in r.start as usize / BLOCK..=(r.end as usize - 1) / BLOCK {
                if w.blocks.last() != Some(&block) {
                    w.blocks.push(block);
                }
            }
        }
        if a.err != 0 || a.resume == 0 {
            break;
        }
        let resume = a.resume;
        while from < input.len() && input[from][1] <= resume {
            from += 1;
        }
        if from < input.len() {
            input[from][0] = input[from][0].max(resume);
        }
    }
    w
}

fn threads() -> usize {
    static T: OnceLock<usize> = OnceLock::new();
    *T.get_or_init(|| std::env::var("VICTORY_VIEW_SCAN_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(4).clamp(1, 8))
}

/// Cost of the last pass, and when it ended (ns since `start`): a pass is
/// not made before twice its cost (and `MIN_GAP_NS`) has passed.
static LAST_END: AtomicU64 = AtomicU64::new(0);
static LAST_COST: AtomicU64 = AtomicU64::new(0);
const MIN_GAP_NS: u64 = 4_000_000;

/// One scan pass over every registered view, into the journal: the blocks
/// found written become pending (at all the views of their page), and the
/// guards-only blocks that waited for it are settled. Made where a
/// submission begins to ask (`watch::ask_once`); skipped when the last pass
/// ended less than twice its own cost ago, or another thread is passing.
pub(crate) fn pass() {
    if !on() {
        return;
    }
    let Some(lib) = lib() else {
        return;
    };
    let now = start().elapsed().as_nanos() as u64;
    let last = LAST_END.load(Relaxed);
    if last != 0 && now < last + MIN_GAP_NS.max(2 * LAST_COST.load(Relaxed)) {
        return;
    }
    let Ok(_one) = PASS_LOCK.try_lock() else {
        return;
    };
    let began = Instant::now();
    flush();
    let ranges: Vec<(usize, usize)> = state(|s| s.merged().to_vec());
    let mut pieces: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        let mut from = a;
        while from < b {
            let to = b.min(from + PIECE);
            pieces.push((from, to));
            from = to;
        }
    }
    let total: usize = pieces.iter().map(|p| p.1 - p.0).sum();
    let n = if total > 256 << 20 { threads() } else { 1 };
    let mut chunks: Vec<&[(usize, usize)]> = Vec::with_capacity(n);
    let (mut from, mut sum) = (0, 0);
    for (i, p) in pieces.iter().enumerate() {
        sum += p.1 - p.0;
        if sum >= total.div_ceil(n) * (chunks.len() + 1) && chunks.len() + 1 < n {
            chunks.push(&pieces[from..=i]);
            from = i + 1;
        }
    }
    chunks.push(&pieces[from..]);
    let walks: Vec<Walk> = std::thread::scope(|scope| {
        let (last, rest) = chunks.split_last().unwrap();
        let handles: Vec<_> = rest.iter().map(|&c| scope.spawn(move || walk(lib, c))).collect();
        let mut walks = vec![walk(lib, last)];
        walks.extend(handles.into_iter().filter_map(|h| h.join().ok()));
        walks
    });
    let mut written: Vec<usize> = walks.iter().flat_map(|w| w.blocks.iter().copied()).collect();
    written.sort_unstable();
    written.dedup();
    // The pages' other views (outside the lock, they take their own).
    let expanded: Vec<Vec<usize>> = written.iter().map(|&b| members(b)).collect();
    let (ns, calls, regions, scanned, lost, invalid, probe_ns) = walks.iter().fold((0, 0, 0, 0, 0, 0, 0), |a, w| (a.0 + w.ns, a.1 + w.calls, a.2 + w.regions, a.3 + w.scanned, a.4 + w.lost, a.5 + w.invalid, a.6 + w.probe_ns));
    LOST.fetch_add(lost, Relaxed);
    let mut gaps: Vec<(usize, usize)> = walks.iter().flat_map(|w| w.gaps.iter().copied()).collect();
    gaps.sort_unstable();
    let done = state(|s| {
        s.done += 1;
        let done = s.done;
        for m in expanded.iter().flatten() {
            s.pending.insert(*m, done);
        }
        if s.gap_hist.len() >= HISTORY {
            s.gap_hist.pop_front();
        }
        s.gap_hist.push_back((done, gaps.clone()));
        done
    });
    repair(lib, &gaps, done);
    state(|s| {
        settle(s);
        s.owed.retain(|_, g| *g + 3 > done);
    });
    let cost = began.elapsed().as_nanos() as u64;
    LAST_COST.store(cost, Relaxed);
    LAST_END.store(start().elapsed().as_nanos() as u64, Relaxed);
    count(PASS_NS, cost);
    count(PASSES, 1);
    count(CALLS, calls);
    count(REGIONS, regions);
    count(SCANNED, scanned);
    count(INVALID, invalid);
    count(PROBE_NS, probe_ns);
    count(THREADS, chunks.len() as u64);
    let _ = ns;
}

/// Parts of registered ranges the kernel does not have WP-allowed (the
/// mapping under them was replaced without our being told, or is gone): a
/// range that is still a view we know is registered again, the rest dropped
/// from the registry. Re-registering arms the pages (32 ms per GiB), so only
/// these ranges are.
fn repair(lib: &Lib, gaps: &[(usize, usize)], pass: u64) {
    if gaps.is_empty() {
        return;
    }
    let _g = REG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    flush_locked(lib);
    // (range, still a view)
    let mut found: Vec<(usize, usize, bool)> = Vec::new();
    state(|s| {
        for &(a, b) in gaps {
            let hit: Vec<(usize, usize)> = s.registered.range(..b).rev().take_while(|&(_, &e)| e > a).map(|(&x, &e)| (x.max(a), e.min(b))).collect();
            for (x, y) in hit {
                let mut at = x;
                while at < y {
                    let to = ((at / BLOCK + 1) * BLOCK).min(y);
                    let view = !crate::inplace::pages_of(at / BLOCK * BLOCK).is_empty();
                    match found.last_mut() {
                        Some(l) if l.1 == at && l.2 == view => l.1 = to,
                        _ => found.push((at, to, view)),
                    }
                    at = to;
                }
                s.cut(x, y);
            }
        }
    });
    let mut registered: Vec<(usize, usize)> = Vec::new();
    let mut dropped: Vec<(usize, usize)> = found.iter().filter(|f| !f.2).map(|f| (f.0, f.1)).collect();
    let views: Vec<(usize, usize)> = found.iter().filter(|f| f.2).map(|f| (f.0, f.1)).collect();
    if !views.is_empty() {
        let attempt = |list: &[(usize, usize)]| {
            let ranges: Vec<[u64; 2]> = list.iter().map(|&(a, b)| [a as u64, (b - a) as u64]).collect();
            let mut r = ManyRegArgs { ranges: ranges.as_ptr() as u64, n: ranges.len() as u64, ..Default::default() };
            lib.call(CALL_REGISTER_MANY, &mut r);
            REGISTERED.store(r.total_bytes, Relaxed);
            r.bad == 0
        };
        if attempt(&views) {
            registered = views;
        } else {
            // Some part is not mappable any more: piece by piece.
            for (a, b) in views {
                let mut at = a;
                while at < b {
                    let to = ((at / BLOCK + 1) * BLOCK).min(b);
                    if attempt(&[(at, to)]) {
                        registered.push((at, to));
                    } else {
                        dropped.push((at, to));
                    }
                    at = to;
                }
            }
        }
    }
    let sum = |v: &[(usize, usize)]| v.iter().map(|r| (r.1 - r.0) as u64).sum::<u64>();
    count(REREG, sum(&registered));
    count(DROP_BYTES, sum(&dropped));
    count(GAPS, (registered.len() + dropped.len()) as u64);
    state(|s| {
        for (list, ok) in [(&registered, true), (&dropped, false)] {
            for &(a, b) in list {
                if ok {
                    s.cut(a, b);
                    s.registered.insert(a, b);
                }
                s.event(a, b, if ok { "rereg" } else { "dropped" });
                if s.rereg.len() >= REREG_KEPT {
                    s.rereg.pop_front();
                }
                s.rereg.push_back((a, b, pass, ok));
                if LOGGED[3].fetch_add(1, Relaxed) < EXAMPLES_GAPS {
                    let since = s.since_event(Instant::now(), &[a / BLOCK * BLOCK], None).map_or("none kept".into(), |(d, k)| format!("{:.0} ms after a {k}", d.as_secs_f64() * 1e3));
                    tracing::info!(
                        "VICTORY_VIEW_SCAN example, registered but not WP-allowed: {a:#x}..{b:#x} ({} KiB), pass {pass}, {}; last event of its first block {since}",
                        (b - a) >> 10,
                        if ok { "registered again" } else { "dropped (not a view we know, or not mappable)" }
                    );
                }
            }
        }
    });
}

/// A pass is done: the guards-only blocks it tells are raced (and consumed),
/// those it and the next did not tell are sorted.
fn settle(s: &mut State) {
    let done = s.done;
    let waiting = std::mem::take(&mut s.unresolved);
    for u in waiting {
        if s.pending.get(&u.block).is_some_and(|&g| g > u.done) {
            s.pending.remove(&u.block);
            count(RACED, 1);
        } else if done >= u.done + 2 {
            sort_out(s, &u);
        } else {
            s.unresolved.push(u);
        }
    }
}

/// A guards-only block the scan did not tell in time: what explains it.
fn sort_out(s: &State, u: &Unresolved) {
    let near = s.since_event(u.at, &u.views, Some(Duration::from_millis(NEAR_MS)));
    let (cat, name) = if u.done == 0 {
        (STARTUP, "before the first pass")
    } else if !u.registered || near.is_some() {
        (NEAR_MAP, "near a mapping or remap, or not registered")
    } else if u.views.len() > crate::watch::MANY_VIEWS {
        (MANY, "aliased in many views")
    } else if u.ours || u.faulted == Some(true) {
        (OURS_GUARD, "our own write")
    } else if u.faulted.is_none() {
        (NOT_CLEAN, "no write opened it")
    } else {
        (MISSED, "MISSED")
    };
    count(cat, 1);
    let kind = usize::from(cat != MISSED);
    let limit = if cat == MISSED { EXAMPLES } else { EXAMPLES_OTHER };
    if cat != NOT_CLEAN && LOGGED[kind].fetch_add(1, Relaxed) < limit {
        let since = s.since_event(u.at, &u.views, None).map_or("none kept".into(), |(d, k)| format!("{:.0} ms ({k})", d.as_secs_f64() * 1e3));
        let own = if u.views.is_empty() { vec![u.block * BLOCK] } else { u.views.clone() };
        let hit = |a: usize, b: usize| own.iter().any(|&v| v < b && v + BLOCK > a);
        let invalid: Vec<u64> = s.gap_hist.iter().filter(|(_, g)| g.iter().any(|&(a, b)| hit(a, b))).map(|p| p.0).collect();
        let rereg = s.rereg.iter().rev().find(|r| hit(r.0, r.1)).map_or("never".into(), |r| format!("{} at pass {}", if r.3 { "re-registered" } else { "dropped" }, r.2));
        tracing::info!(
            "VICTORY_VIEW_SCAN example, guards only ({name}): block {:#x} frame {} pass {} views {} {:x?} registered {} since an event of its views {since} fault {} ours {} asked {:#x}..{:#x}; WP-allowed at last pass {} (invalid in recent passes {invalid:?}), {rereg}",
            u.block * BLOCK, u.frame, u.done, u.views.len(), &u.views[..u.views.len().min(4)], u.registered,
            match u.faulted { None => "none", Some(true) => "our code", Some(false) => "title" },
            u.ours, u.range.0 * BLOCK, u.range.1 * BLOCK, !invalid.contains(&s.done)
        );
    }
}

/// The guards looked at blocks `[first, last)` and told `guard` (blocks
/// written; `None`: not a view): compare with what the journal has there.
pub(crate) fn compare(first: usize, last: usize, guard: Option<&[usize]>) {
    if !on() || first >= last || lib().is_none() {
        return;
    }
    let Some(guard) = guard else {
        count(GUARD_NONE, 1);
        return;
    };
    count(ASKS, 1);
    let at = Instant::now();
    let frame = crate::frame::current();
    let mut n = [0u64; N];
    state(|s| {
        let done = s.done;
        let consumed: Vec<usize> = s.pending.range(first..last).map(|(&b, _)| b).collect();
        for b in &consumed {
            s.pending.remove(b);
        }
        let explained = |set: &BTreeSet<usize>, views: &[usize]| views.iter().any(|v| set.contains(&(v / BLOCK)));
        for &g in guard {
            if consumed.binary_search(&g).is_ok() {
                n[BOTH] += 1;
                s.owed.insert(g, done);
                continue;
            }
            if s.unresolved.len() >= UNRESOLVED {
                n[DROPPED] += 1;
                continue;
            }
            let views = crate::inplace::pages_of(g * BLOCK);
            let own = if views.is_empty() { vec![g * BLOCK] } else { views.clone() };
            let faulted = own.iter().filter_map(|v| s.faulted.get(&(v / BLOCK))).copied().reduce(|a, b| a & b);
            let (ours, registered) = (explained(&s.ours, &own), s.overlaps(g * BLOCK, (g + 1) * BLOCK));
            s.unresolved.push(Unresolved { block: g, at, frame, done, views, registered, faulted, ours, range: (first, last) });
        }
        for &c in &consumed {
            if guard.binary_search(&c).is_ok() {
                continue;
            }
            if s.owed.get(&c).is_some_and(|&g| done <= g + 2) {
                s.owed.remove(&c);
                n[LATE] += 1;
                continue;
            }
            let views = crate::inplace::pages_of(c * BLOCK);
            let own = if views.is_empty() { vec![c * BLOCK] } else { views.clone() };
            if explained(&s.ours, &own) {
                n[OURS] += 1;
            } else {
                n[UNEXPLAINED] += 1;
                if LOGGED[2].fetch_add(1, Relaxed) < EXAMPLES {
                    let since = s.since_event(at, &own, None).map_or("none kept".into(), |(d, k)| format!("{:.0} ms ({k})", d.as_secs_f64() * 1e3));
                    tracing::info!(
                        "VICTORY_VIEW_SCAN example, scan only (unexplained): block {:#x} frame {frame} pass {done} views {} {:x?} registered {} since an event of its views {since} asked {:#x}..{:#x}",
                        c * BLOCK, views.len(), &views[..views.len().min(4)], s.overlaps(c * BLOCK, (c + 1) * BLOCK), first * BLOCK, last * BLOCK
                    );
                }
            }
        }
        for block in first..last {
            s.ours.remove(&block);
            s.faulted.remove(&block);
        }
    });
    for i in [BOTH, LATE, OURS, UNEXPLAINED, DROPPED] {
        count(i, n[i]);
    }
}

/// The frame-rate line's: one line, `frames` since the last.
pub(crate) fn line(frames: f64) {
    let Some(lib) = lib() else {
        return;
    };
    if !on() {
        return;
    }
    let c: Vec<f64> = COUNT.iter().map(|n| n.swap(0, Relaxed) as f64).collect();
    let t = |i: usize| TOTAL[i].load(Relaxed);
    let reg_ns = REG_NS.swap(0, Relaxed) as f64;
    let reg_calls = REG_CALLS.swap(0, Relaxed);
    let reg_views = REG_VIEWS.swap(0, Relaxed);
    let unreg = UNREG_CALLS.swap(0, Relaxed);
    let (pending, owed, waiting, ranges, merged) = state(|s| (s.pending.len(), s.owed.len(), s.unresolved.len(), s.registered.len(), s.merged().len()));
    let mut st = StatsArgs::default();
    lib.call(CALL_STATS, &mut st);
    let f = |i: usize| c[i] / frames;
    let passes = c[PASSES].max(1.0);
    tracing::info!(
        "VICTORY_VIEW_SCAN (shadow) per frame: {:.1} askings compared ({:.2} not views); blocks written in both {:.1}; guards only: {:.2} startup, {:.2} near a map/remap, {:.2} many views, {:.2} ours, {:.1} no proof, {:.2} MISSED, {:.2} raced; scan only: {:.2} ours, {:.2} late, {:.2} unexplained; \
         since start (guards only): {} startup, {} near map/remap, {} many views, {} ours, {} no proof, {} MISSED, {} raced; scan only: {} unexplained, {} dropped waiting; \
         pass {:.2} ms x {:.2} a frame ({:.2} ms each), {:.0} calls on {:.1} threads each, {:.1} regions, {:.0} MB walked, {:.2} ms pre-scan WP-allowed a pass, {:.1} MB invalid a pass ({} ranges, {} MB re-registered, {} MB dropped, {} skipped as not ours since start), {} bytes lost to failed scans; \
         registered {:.1} MB in {ranges} ranges ({merged} joined, {} in the unixlib), {reg_views} views in {reg_calls} batches {:.1} ms this period ({:.1} ms in all: ioctl register {:.1} ms in {}, write-protect {:.1} ms in {}; {} bytes refused), {unreg} unregistrations; {pending} pending, {owed} owed, {waiting} waiting",
        f(ASKS),
        f(GUARD_NONE),
        f(BOTH),
        f(STARTUP),
        f(NEAR_MAP),
        f(MANY),
        f(OURS_GUARD),
        f(NOT_CLEAN),
        f(MISSED),
        f(RACED),
        f(OURS),
        f(LATE),
        f(UNEXPLAINED),
        t(STARTUP),
        t(NEAR_MAP),
        t(MANY),
        t(OURS_GUARD),
        t(NOT_CLEAN),
        t(MISSED),
        t(RACED),
        t(UNEXPLAINED),
        t(DROPPED),
        c[PASS_NS] / 1e6 / frames,
        f(PASSES),
        c[PASS_NS] / 1e6 / passes,
        c[CALLS] / passes,
        c[THREADS] / passes,
        c[REGIONS] / passes,
        c[SCANNED] / 1e6 / passes,
        c[PROBE_NS] / 1e6 / passes,
        c[INVALID] / 1e6 / passes,
        t(GAPS),
        t(REREG) / 1_000_000,
        t(DROP_BYTES) / 1_000_000,
        t(SKIPPED),
        LOST.load(Relaxed),
        REGISTERED.load(Relaxed) as f64 / 1e6,
        st.ranges,
        reg_ns / 1e6,
        REG_TOTAL_NS.load(Relaxed) as f64 / 1e6,
        st.ns_register as f64 / 1e6,
        st.n_register,
        st.ns_wp as f64 / 1e6,
        st.n_wp,
        REG_BAD.load(Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_ranges_are_cut_and_joined() {
        let mut s = State::default();
        s.registered.insert(0x10000, 0x40000);
        s.cut(0x20000, 0x30000);
        assert_eq!(s.registered.iter().map(|(&a, &b)| (a, b)).collect::<Vec<_>>(), vec![(0x10000, 0x20000), (0x30000, 0x40000)]);
        assert!(s.overlaps(0x1f000, 0x21000));
        assert!(!s.overlaps(0x20000, 0x30000));
        s.registered.insert(0x40000, 0x50000);
        s.merged_from(&[(0, 0x25000), (0x30000, 0x48000)]);
        // 0x48000..0x50000 is no known view: dropped, and not scanned.
        assert_eq!(s.merged.as_deref().unwrap(), [(0x10000, 0x20000), (0x30000, 0x48000)]);
        assert!(!s.overlaps(0x48000, 0x50000));
        s.registered.insert(0x48000, 0x50000);
        s.merged = None;
        s.cut(0, usize::MAX);
        assert!(s.registered.is_empty());
        assert!(s.merged.is_none());
    }
}
