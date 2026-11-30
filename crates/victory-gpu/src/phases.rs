//! Diagnostics: `VICTORY_PHASES=1`. An exclusive wall-clock breakdown of the
//! submitting thread (the lane's thread with `VICTORY_ASYNC_SUBMIT=1`, else
//! the first thread to submit): at every instant it is in exactly one
//! innermost phase, and a phase that nests in another is subtracted from it.
//! The phases of a frame therefore add up to the thread's wall time. Work
//! that other threads do on the thread's behalf (the wide pool) shows as
//! "pool join"; its bytes are counted with the thread's own and apart.
//! The relay and the pool threads get a coarser busy/idle split.
//!
//! Off, a phase is one load of a flag.
#![allow(dead_code)]

/// The phases, in the order of the log's names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum P {
    /// Not in our code on this thread (the title runs; the lane has no job).
    Outside,
    /// The lane's thread waits for a job.
    LaneIdle,
    /// Inside a call of ours, in nothing named.
    Other,
    /// The lists' steps, preludes.
    ListSteps,
    /// Texture uploads and refreshes.
    Textures,
    /// Descriptor heaps' sync.
    Descriptors,
    /// The sweep of what is let go.
    Sweep,
    /// Asking the write watch: the journal and what to ask.
    AskWatch,
    /// The kernel's GetWriteWatch.
    AskKernel,
    /// The shadow scan's pass over views.
    ViewScan,
    /// VirtualProtect of guards (protect, open).
    Guard,
    /// Waits for the ranges held, the journal (read, write), the guards.
    LockRanges,
    LockJournalR,
    LockJournalW,
    LockGuards,
    /// The submission lock, the line's lock.
    LockSubmit,
    LockLine,
    /// The wait for the heaps' records.
    HeapWait,
    /// Refreshes' bookkeeping, and proofs that nothing is new.
    RefreshBook,
    Proof,
    /// Title bytes copied into host copies (memcpy), and fills.
    RefreshCopy,
    Fill,
    /// What a send-changed or landed-echo refresh compares.
    UpCompare,
    /// Waiting for the pool's threads to finish a batch.
    PoolJoin,
    /// Snapshots of ranges shaders may write.
    Snapshot,
    /// The CPU compare of what shaders wrote.
    Compare,
    /// Landing and merging into title memory; settle's own work.
    Land,
    /// Landed lists reset and given back.
    Recycle,
    /// Steps planned for the card.
    CardPlan,
    /// Waits: a flight's fence, the relay's landings.
    WaitFence,
    WaitRelay,
    /// ExecuteCommandLists, Signal.
    Send,
    Present,
}

/// Bytes counted.
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum B {
    Refresh,
    Fill,
    UpCompare,
    Snapshot,
    Compare,
    Land,
}

/// Threads given a coarse busy/idle split.
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum C {
    /// The relay waiting for a flight; waiting for the card.
    RelayNone,
    RelayCard,
    /// A pool thread waiting for a job.
    Wide,
}

#[cfg(all(windows, feature = "diagnostics"))]
mod imp {
    use super::{B, C, P};
    use std::cell::Cell;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};

    const N: usize = P::Present as usize + 1;
    const K: usize = B::Land as usize + 1;
    const NC: usize = C::Wide as usize + 1;

    const NAMES: [&str; N] = [
        "outside", "lane idle", "other", "list steps", "textures", "descriptors", "sweep", "ask bookkeeping",
        "ask kernel", "view scan", "guard protect", "lock ranges", "lock journal-r", "lock journal-w", "lock guards",
        "lock submit", "lock line", "heap wait", "refresh bookkeeping", "nothing-new proofs", "refresh memcpy",
        "fill memcpy", "upload compare", "pool join", "snapshots", "CPU compare", "landing", "recycle lists",
        "card plan", "wait fence", "wait relay", "send", "present",
    ];
    const BYTE_NAMES: [&str; K] = ["refresh memcpy", "fill memcpy", "upload compare", "snapshots", "CPU compare", "landing"];

    /// 0 unknown, 1 off, 2 on.
    static STATE: AtomicU8 = AtomicU8::new(0);
    static START: Mutex<Option<(std::time::Instant, u64)>> = Mutex::new(None);

    #[inline(always)]
    fn tsc() -> u64 {
        // SAFETY: no preconditions.
        unsafe { core::arch::x86_64::_rdtsc() }
    }

    #[cold]
    fn init() -> bool {
        let on = std::env::var_os("VICTORY_PHASES").is_some_and(|v| v == "1");
        if on {
            *START.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), tsc()));
            tracing::info!("phases of the submitting thread are timed (VICTORY_PHASES=1)");
        }
        STATE.store(if on { 2 } else { 1 }, Relaxed);
        on
    }

    #[inline(always)]
    pub(crate) fn on() -> bool {
        match STATE.load(Relaxed) {
            2 => true,
            1 => false,
            _ => init(),
        }
    }

    /// What the owner thread has timed since its last flush.
    struct Local {
        own: Cell<bool>,
        cur: Cell<u8>,
        depth: Cell<u32>,
        last: Cell<u64>,
        flushed: Cell<u64>,
        ns: [Cell<u64>; N],
        bytes: [Cell<u64>; K],
    }

    thread_local! {
        static T: Local = const { Local {
            own: Cell::new(false),
            cur: Cell::new(0),
            depth: Cell::new(0),
            last: Cell::new(0),
            flushed: Cell::new(0),
            ns: [const { Cell::new(0) }; N],
            bytes: [const { Cell::new(0) }; K],
        } };
    }

    /// What was flushed: ticks per phase, bytes, wall ticks, flushes.
    struct Acc {
        ticks: [u64; N],
        bytes: [u64; K],
        wall: u64,
        /// Flushes since the last line; the thread's name.
        name: String,
    }
    static ACC: Mutex<Acc> = Mutex::new(Acc { ticks: [0; N], bytes: [0; K], wall: 0, name: String::new() });
    static OWNER: AtomicUsize = AtomicUsize::new(0);
    /// Bytes of all threads.
    static BYTES_ALL: [AtomicU64; K] = [const { AtomicU64::new(0) }; K];
    static IDLE: [AtomicU64; NC] = [const { AtomicU64::new(0) }; NC];
    static THREADS: [AtomicUsize; NC] = [const { AtomicUsize::new(0) }; NC];
    static LAST_LINE: Mutex<u64> = Mutex::new(0);

    /// This thread is the one timed (`name` for the log), if none is.
    pub(crate) fn claim(name: &str) {
        if !on() {
            return;
        }
        if OWNER.compare_exchange(0, 1, Relaxed, Relaxed).is_err() {
            return;
        }
        ACC.lock().unwrap_or_else(|e| e.into_inner()).name = name.to_string();
        let now = tsc();
        T.with(|t| {
            t.own.set(true);
            t.last.set(now);
            t.flushed.set(now);
        });
        *LAST_LINE.lock().unwrap_or_else(|e| e.into_inner()) = now;
    }

    /// As [`claim`], for a thread that submits.
    #[inline(always)]
    pub(crate) fn claim_if_none() {
        if on() && OWNER.load(Relaxed) == 0 {
            let thread = std::thread::current();
            claim(thread.name().unwrap_or("a title thread"));
        }
    }

    /// While it lives, the thread is in the phase it was made for.
    pub(crate) struct Guard(u8);

    const INERT: u8 = u8::MAX;

    #[inline(always)]
    pub(crate) fn enter(p: P) -> Guard {
        if !on() {
            return Guard(INERT);
        }
        enter_on(p)
    }

    #[inline(never)]
    fn enter_on(p: P) -> Guard {
        T.with(|t| {
            if !t.own.get() {
                return Guard(INERT);
            }
            let now = tsc();
            let cur = t.cur.get() as usize;
            t.ns[cur].set(t.ns[cur].get() + now.wrapping_sub(t.last.get()));
            t.last.set(now);
            t.cur.set(p as u8);
            t.depth.set(t.depth.get() + 1);
            Guard(cur as u8)
        })
    }

    impl Drop for Guard {
        #[inline(always)]
        fn drop(&mut self) {
            if self.0 != INERT {
                leave(self.0);
            }
        }
    }

    #[inline(never)]
    fn leave(prev: u8) {
        T.with(|t| {
            let now = tsc();
            let cur = t.cur.get() as usize;
            t.ns[cur].set(t.ns[cur].get() + now.wrapping_sub(t.last.get()));
            t.last.set(now);
            t.cur.set(prev);
            let depth = t.depth.get() - 1;
            t.depth.set(depth);
            // Back at the bottom: a moment where everything is accounted.
            if depth == 0 && now.wrapping_sub(t.flushed.get()) > 2_000_000 {
                flush(t, now);
            }
        })
    }

    fn flush(t: &Local, now: u64) {
        let mut acc = ACC.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..N {
            acc.ticks[i] += t.ns[i].replace(0);
        }
        for i in 0..K {
            acc.bytes[i] += t.bytes[i].replace(0);
        }
        acc.wall += now.wrapping_sub(t.flushed.replace(now));
    }

    /// `n` bytes of kind `b` were copied or compared (by any thread; by the
    /// timed thread, too, if it is that).
    #[inline(always)]
    pub(crate) fn bytes(b: B, n: usize) {
        if on() {
            bytes_on(b, n);
        }
    }

    #[inline(never)]
    fn bytes_on(b: B, n: usize) {
        BYTES_ALL[b as usize].fetch_add(n as u64, Relaxed);
        T.with(|t| {
            if t.own.get() {
                t.bytes[b as usize].set(t.bytes[b as usize].get() + n as u64);
            }
        });
    }

    /// A thread of the kind `c` exists (for its busy share).
    pub(crate) fn register(c: C) {
        if on() {
            THREADS[c as usize].fetch_add(1, Relaxed);
        }
    }

    /// While it lives, the thread idles as `c`.
    pub(crate) struct Idle(Option<(C, u64)>);

    #[inline(always)]
    pub(crate) fn idle(c: C) -> Idle {
        Idle(on().then(|| (c, tsc())))
    }

    impl Drop for Idle {
        #[inline(always)]
        fn drop(&mut self) {
            if let Some((c, from)) = self.0 {
                IDLE[c as usize].fetch_add(tsc().wrapping_sub(from), Relaxed);
            }
        }
    }

    /// The log lines for the last `frames` frames, of `ms` each.
    pub(crate) fn line(frames: f64, ms: f64) {
        if !on() || frames <= 0.0 {
            return;
        }
        let per_ns = {
            let start = START.lock().unwrap_or_else(|e| e.into_inner());
            let Some((at, t0)) = *start else {
                return;
            };
            (tsc().wrapping_sub(t0)) as f64 / at.elapsed().as_nanos().max(1) as f64
        };
        let to_ms = |ticks: f64| ticks / per_ns / 1e6 / frames;
        let (ticks, bytes, wall, name) = {
            let mut acc = ACC.lock().unwrap_or_else(|e| e.into_inner());
            let out = (acc.ticks, acc.bytes, acc.wall, acc.name.clone());
            acc.ticks = [0; N];
            acc.bytes = [0; K];
            acc.wall = 0;
            out
        };
        let all: Vec<u64> = BYTES_ALL.iter().map(|b| b.swap(0, Relaxed)).collect();
        let sum: f64 = ticks.iter().map(|&t| t as f64).sum();
        let mut order: Vec<usize> = (0..N).filter(|&i| ticks[i] > 0).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(ticks[i]));
        let top: Vec<String> = order
            .iter()
            .take(3)
            .map(|&i| format!("{} {:.0}%", NAMES[i], 100.0 * ticks[i] as f64 / sum.max(1.0)))
            .collect();
        let list: Vec<String> = order.iter().map(|&i| format!("{} {:.1}", NAMES[i], to_ms(ticks[i] as f64))).collect();
        let mut gb = Vec::new();
        for (i, label) in BYTE_NAMES.iter().enumerate() {
            if all[i] == 0 {
                continue;
            }
            let phase = [P::RefreshCopy, P::Fill, P::UpCompare, P::Snapshot, P::Compare, P::Land][i] as usize;
            let own = bytes[i] as f64;
            let own_ms = to_ms(ticks[phase] as f64) * frames;
            gb.push(format!(
                "{label} {:.1} MB/frame by this thread ({:.1} by all), {:.0} ms/GB of its phase",
                own / 1e6 / frames,
                all[i] as f64 / 1e6 / frames,
                if own > 0.0 { own_ms / (own / 1e9) } else { 0.0 },
            ));
        }
        let owner_wall = to_ms(wall as f64);
        tracing::info!(
            "phases per frame, {name}: frame {ms:.1} ms, thread wall {owner_wall:.1} ms ({:.0}% of the frame), phases sum {:.1} ms ({:.0}% of the wall); \
             top 3: {}; all, ms: {}; bytes: {}",
            100.0 * owner_wall / ms.max(0.001),
            to_ms(sum),
            100.0 * sum / (wall as f64).max(1.0),
            top.join(", "),
            list.join(", "),
            gb.join("; "),
        );
        // The coarse split of the others: busy is what is not idle, of the
        // time the thread has been there.
        let since = {
            let mut last = LAST_LINE.lock().unwrap_or_else(|e| e.into_inner());
            let now = tsc();
            let since = now.wrapping_sub(*last) as f64;
            *last = now;
            since
        };
        let idle = |c: C| IDLE[c as usize].swap(0, Relaxed) as f64;
        let share = |idle: f64, threads: usize| {
            if threads == 0 || since <= 0.0 { 0.0 } else { 100.0 * idle / (since * threads as f64) }
        };
        let (none, card, wide) = (idle(C::RelayNone), idle(C::RelayCard), idle(C::Wide));
        let (relay_threads, wide_threads) = (THREADS[C::RelayNone as usize].load(Relaxed), THREADS[C::Wide as usize].load(Relaxed));
        tracing::info!(
            "phases of other threads: relay {} thread, idle {:.0}% waiting for a flight, {:.0}% for the card, so busy {:.0}%; \
             pool {} threads, idle {:.0}%, busy {:.0}%",
            relay_threads,
            share(none, relay_threads),
            share(card, relay_threads),
            100.0 - share(none + card, relay_threads),
            wide_threads,
            share(wide, wide_threads),
            if wide_threads == 0 { 0.0 } else { 100.0 - share(wide, wide_threads) },
        );
    }
}

#[cfg(not(all(windows, feature = "diagnostics")))]
mod imp {
    use super::{B, C, P};

    pub(crate) struct Guard;
    pub(crate) struct Idle;

    #[inline(always)]
    pub(crate) fn enter(_: P) -> Guard {
        Guard
    }
    #[inline(always)]
    pub(crate) fn claim(_: &str) {}
    #[inline(always)]
    pub(crate) fn claim_if_none() {}
    #[inline(always)]
    pub(crate) fn bytes(_: B, _: usize) {}
    #[inline(always)]
    pub(crate) fn register(_: C) {}
    #[inline(always)]
    pub(crate) fn idle(_: C) -> Idle {
        Idle
    }
    #[inline(always)]
    pub(crate) fn line(_: f64, _: f64) {}
}

#[allow(unused_imports)]
pub(crate) use imp::*;
