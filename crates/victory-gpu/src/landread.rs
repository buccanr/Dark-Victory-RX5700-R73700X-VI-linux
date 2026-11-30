//! What shaders write is left on the card where nothing on the CPU reads it
//! (`VICTORY_LAND_READ_ONLY`, off by default; fixed for a run).
//!
//! Adapted from liam-mcelhaney122/VIctory-Drumroll (GPL-3.0-or-later):
//! `crates/victory-gpu/src/landread.rs` and `re_notes/landread.md` (commits
//! df0afd9, 32096e8, 29ee214, 5263dfd) for the switch, its `trip` mode, the
//! counters and the rule "the card's copy is the only current one, and what
//! touches the memory brings it back first"; `cardonly.rs` for the tripwire
//! (title memory made inaccessible, the first access served by a thread of
//! the module's that fetches the card's bytes). Drumroll decides what the
//! title never reads from its buffer port's class table and lock hooks,
//! which this tree does not have; here nothing is assumed about the title:
//! every block left on the card is closed to it, and its first touch is
//! what says it is read.
//!
//! Settings:
//! - unset, empty or `0`: nothing changes.
//! - `1`: a 64 KiB block of title memory that shaders wrote in each of the
//!   last `VICTORY_LAND_READ_ONLY_AFTER` frames (30), and that nothing else
//!   touched meanwhile, is *left on the card*: the pieces of it that the
//!   card's compare flags are no longer fetched or merged into title memory
//!   and the CPU's side of the copy. Its title view is made `PAGE_NOACCESS`
//!   ([`crate::watch::close`]).
//! - `trip`: the same blocks are chosen and closed, but everything is still
//!   fetched and landed as before (through our own view of the pages). Each
//!   touch of a closed block is counted and named, and the block is opened:
//!   the touches are what `1` would have had to bring back.
//!
//! Only with the relay, copies in the card's memory, the landing on threads
//! and the safe copies (`VICTORY_RELAY`, `VICTORY_CARD_BUFFERS`,
//! `VICTORY_LAND`, `VICTORY_SAFE_COPY`, all on by default); else it is off,
//! and says so.
//!
//! Which blocks ([`keep_round`]): of a title buffer's copy in the card's
//! memory (no window, not in place), wholly inside it; view memory with a
//! view of ours beside it (`crate::inplace::beside_views`) and shown at no
//! more than 8 addresses, each showing the whole 64 KiB; guarded and clean,
//! and every other view of its pages read-only by our hand together with it
//! (`crate::watch::close_groups`: nothing wrote it since the copy took it);
//! held by no other host copy at any of its addresses
//! ([`crate::shadow::Shadow::others_meeting`]: that one would never see
//! what the shaders wrote), nor by the copy itself at another address; never
//! closed before in the run. Memory the kernel watches (no view) is never
//! left: nothing there can be closed with a view of ours beside it.
//!
//! A block shown at several addresses (`VICTORY_LAND_READ_ONLY_VIEWS`, on
//! unless `0`, which keeps to blocks shown once) is a *group*: every view of
//! its pages is closed with it (all noted closed first, then each made
//! `PAGE_NOACCESS`; if one cannot be, all are given back what they had), a
//! touch of any brings all back (the card's bytes landed once, through our
//! view of the whole section, and every view told written; then each view
//! gets what its own guard says), and a title store or a read of the
//! layer's through any view breaks the block's streak. The guards never
//! change a closed block's protection: what would (an opening of all the
//! views of a page, a guard put on again) leaves it no-access and has it
//! brought back ([`guard_change_on_closed`]).
//!
//! Why it stays correct. A closed block is, for `crate::watch`, a guarded
//! clean block (which it is: nothing can write it without a fault), so no
//! refresh reads it, nothing of the CPU's side goes up over it
//! (`Shadow::card_changed_runs` cuts it out, for whatever asks), and the
//! title's bytes put in under shader writes find nothing there. The card's
//! compare still runs over it (its hashes stay those of the card's bytes).
//! What brings a block back ([`serve`]): the card's bytes of it are fetched
//! on the drawing queue, behind every flight sent so far, and landed as any
//! fetched piece is (`Shadow::land_card_through`: the dwords that differ
//! from the CPU's side go into title memory and the CPU's side, title bytes
//! still to go up left out), through our view; then the view gets the
//! guard's protection back and the access is made again. A flight in the
//! air then lands as before (the relay asks at landing time whether a piece
//! is still left, under the same lock the bring-back holds, [`turn`]).
//!
//! What brings back (and is counted by cause):
//! - any instruction that reads or writes the block through the title's
//!   address: the title's, the layer's direct reads, the layer's safe copies
//!   (`crate::safecopy`: reads of title memory for fills, textures, buffer
//!   copies, descriptors), code of other modules in the process (the fault
//!   handler of `crate::watch`, first in the process);
//! - our own and the kernel's writes announced to `crate::watch`
//!   (`writing`, `kernel_writing`, `stream_kernel_writing`,
//!   `title_memory_written`): file and DirectStorage reads into title
//!   memory, the title's buffer copies done on the CPU, read-backs;
//! - a change of mapping (unmapping, mapping, splitting, freeing, a second
//!   view of the same pages mapped);
//! - the title buffer released, or opened in place.
//!
//! What is NOT seen (see the commit message too): a system call that *reads*
//! a closed block as its input on the title's behalf (a file write out of a
//! shader-written buffer) fails instead of faulting, and nothing announces
//! it; the title's `VirtualQuery` of the block says `PAGE_NOACCESS`; a view
//! of the same pages the runtime maps without telling `crate::watch`. A
//! DirectStorage write into physical pages that is only told afterwards
//! (`title_memory_written` with `pages`) is merged with the card's bytes:
//! where shaders wrote the same dwords since the block was closed, the
//! card's win.
//!
//! A block brought back is never closed again in the run, so title code
//! that reads a shader-written buffer costs one bring-back per megabyte
//! (the blocks of the megabyte around the touch come back together).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};

use crate::shadow::Shadow;

/// The unit: the watch's block.
const BLOCK: usize = 64 << 10;
/// Blocks brought back around a touched one.
const WINDOW: usize = 16;
/// The most blocks closed in one round, and at once.
const ROUND_MOST: usize = 512;
/// How long a thread that touched a closed block waits for its bytes.
const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// Frames between rounds.
const ROUND_EVERY: u64 = 8;
/// Frames a block may go without a flagged piece and keep its streak.
const GAP: u64 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    On,
    Trip,
}

pub(crate) fn mode_of(text: &str) -> Mode {
    match text.trim() {
        "1" => Mode::On,
        t if t.eq_ignore_ascii_case("trip") => Mode::Trip,
        _ => Mode::Off,
    }
}

/// 0: not asked yet; 1 off, 2 on, 3 trip.
static MODE: AtomicU8 = AtomicU8::new(0);

/// See the file. The first ask must not come from the fault handler
/// ([`active`] is what that one asks).
pub(crate) fn mode() -> Mode {
    match MODE.load(Relaxed) {
        2 => return Mode::On,
        3 => return Mode::Trip,
        1 => return Mode::Off,
        _ => {}
    }
    static ASKED: OnceLock<Mode> = OnceLock::new();
    let mode = *ASKED.get_or_init(|| {
        let text = std::env::var("VICTORY_LAND_READ_ONLY").unwrap_or_default();
        let mut mode = mode_of(&text);
        if mode != Mode::Off
            && !(crate::shadow::relay() && crate::shadow::cards() && crate::land::on() && crate::safecopy::on())
        {
            tracing::warn!(
                "VICTORY_LAND_READ_ONLY={}: needs VICTORY_RELAY, VICTORY_CARD_BUFFERS, VICTORY_LAND and VICTORY_SAFE_COPY (all on by \
                 default); one of them is off, so nothing is left on the card",
                text.trim()
            );
            mode = Mode::Off;
        }
        if mode != Mode::Off {
            tracing::warn!(
                mode = ?mode,
                after = after(),
                "VICTORY_LAND_READ_ONLY: 64 KiB blocks of title memory that only shaders write are closed to the title (PAGE_NOACCESS); {}",
                if mode == Mode::Trip {
                    "everything is still fetched and landed, and each touch of a closed block is counted (what =1 would bring back)"
                } else {
                    "what shaders write there stays on the card until something touches the block, which then waits for the card's bytes"
                }
            );
        }
        mode
    });
    MODE.store(
        match mode {
            Mode::Off => 1,
            Mode::On => 2,
            Mode::Trip => 3,
        },
        Relaxed,
    );
    mode
}

/// Whether the switch is on (`1` or `trip`), as far as anyone has asked:
/// one load, for the fault handler and the hot paths.
#[inline]
pub(crate) fn active() -> bool {
    MODE.load(Relaxed) >= 2
}

/// Frames in a row before a block is left (`VICTORY_LAND_READ_ONLY_AFTER`).
fn after() -> u64 {
    static AFTER: OnceLock<u64> = OnceLock::new();
    *AFTER.get_or_init(|| std::env::var("VICTORY_LAND_READ_ONLY_AFTER").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(30u64).max(2))
}

/// The most megabytes of title memory closed at once
/// (`VICTORY_LAND_READ_ONLY_MB`, 512).
fn most_blocks() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| {
        let mb = std::env::var("VICTORY_LAND_READ_ONLY_MB").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(512);
        mb.saturating_mul(1 << 20) / BLOCK
    })
}

/// Why a block came back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    /// An instruction read it (not one of the layer's safe copies).
    Read = 0,
    /// An instruction wrote it.
    Store = 1,
    /// A safe copy of the layer's read it.
    LayerRead = 2,
    /// A safe copy of the layer's wrote it.
    LayerStore = 3,
    /// A write of ours or the kernel's announced to the watch.
    Write = 4,
    /// The kernel's write on the title's behalf.
    Kernel = 5,
    /// A change of mapping.
    Mapping = 6,
    /// Another host copy of the memory, in place.
    Copy = 7,
    /// The title buffer released.
    Released = 8,
    /// The copy's own refresh read it (no reader of what shaders wrote: it
    /// looks for what the title wrote).
    Refresh = 9,
    /// The guards took it as written while it was closed (`crate::watch`'s
    /// `unguard`): brought back at once, not waited for.
    Guard = 10,
}

const WHYS: usize = 11;
const WHY: [&str; WHYS] = [
    "reads by instructions",
    "stores by instructions",
    "reads by the layer's copies",
    "stores by the layer's copies",
    "announced writes",
    "kernel writes",
    "changes of mapping",
    "opened in place",
    "buffers released",
    "reads by the copy's own refresh",
    "guards opened under it",
];

/// A block left on the card, with every other address the title sees its
/// pages at (its group: closed together, brought back together).
#[derive(Clone)]
struct Kept {
    copy: Arc<Shadow>,
    /// An address of ours that shows the block's pages.
    ours: usize,
    /// The block the copy holds.
    primary: usize,
    /// The blocks of every view of the pages, `primary` first.
    views: Arc<[usize]>,
    /// The frame it was closed.
    since: u64,
}

/// By block number, every view's block of a group.
static KEPT: Mutex<BTreeMap<usize, Kept>> = Mutex::new(BTreeMap::new());
/// Blocks in it, and groups.
static KEPT_COUNT: AtomicUsize = AtomicUsize::new(0);
static KEPT_GROUPS: AtomicUsize = AtomicUsize::new(0);

fn kept() -> MutexGuard<'static, BTreeMap<usize, Kept>> {
    KEPT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Notes `k`'s group in `kept`.
fn keep(kept: &mut BTreeMap<usize, Kept>, k: &Kept) {
    for &view in k.views.iter() {
        kept.insert(view, k.clone());
    }
    KEPT_GROUPS.fetch_add(1, Relaxed);
    KEPT_COUNT.store(kept.len(), Relaxed);
}

/// Forgets the groups of `blocks`; every view's block of them, in order.
fn take_groups(kept: &mut BTreeMap<usize, Kept>, blocks: impl IntoIterator<Item = usize>) -> Vec<usize> {
    let mut all = Vec::new();
    for block in blocks {
        let Some(k) = kept.get(&block).cloned() else {
            continue;
        };
        for view in k.views.iter() {
            if kept.remove(view).is_some() {
                all.push(*view);
            }
        }
        KEPT_GROUPS.fetch_sub(1, Relaxed);
    }
    KEPT_COUNT.store(kept.len(), Relaxed);
    all.sort_unstable();
    all
}

/// Whether blocks shown at several addresses are closed together
/// (`VICTORY_LAND_READ_ONLY_VIEWS`, on unless `0`).
fn multi() -> bool {
    static MULTI: OnceLock<bool> = OnceLock::new();
    *MULTI.get_or_init(|| std::env::var("VICTORY_LAND_READ_ONLY_VIEWS").map_or(true, |v| v.trim() != "0"))
}

/// Whether any block is left on the card now.
#[inline]
pub(crate) fn any_kept() -> bool {
    KEPT_COUNT.load(Relaxed) != 0
}

/// One landing or bring-back at a time ([`turn`]).
static TURN: Mutex<()> = Mutex::new(());

/// Held by the relay while it decides which pieces to fetch, fetches and
/// merges them, and by a bring-back from before its fetch until the block is
/// open: so a flight's landing either came before the bring-back's fetch was
/// sent (the fetch then ran behind the flight and holds what it wrote) or
/// finds the block open and lands it as before. No block is closed while it
/// is held either. `None` when the switch is off.
pub(crate) fn turn() -> Option<MutexGuard<'static, ()>> {
    (mode() != Mode::Off).then(|| TURN.lock().unwrap_or_else(|e| e.into_inner()))
}

thread_local! {
    /// Inside a refresh's reads of title memory ([`refreshing`]).
    static REFRESHING: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Until what it returns is dropped, this thread reads title memory for a
/// copy's refresh.
pub(crate) struct Refreshing(bool);

#[inline]
pub(crate) fn refreshing() -> Refreshing {
    let on = any_kept();
    if on {
        REFRESHING.set(REFRESHING.get() + 1);
    }
    Refreshing(on)
}

impl Drop for Refreshing {
    fn drop(&mut self) {
        if self.0 {
            REFRESHING.set(REFRESHING.get() - 1);
        }
    }
}

mod stat {
    /// Flagged pieces in closed blocks, and their bytes: not fetched (`1`),
    /// fetched all the same (`trip`).
    pub(super) const PIECES: usize = 0;
    pub(super) const BYTES: usize = 1;
    /// Bring-backs served (requests), their blocks (every view's), their
    /// bytes put into title memory, microseconds, fetches that failed.
    pub(super) const BACKS: usize = 2;
    pub(super) const BACK_BLOCKS: usize = 3;
    pub(super) const BACK_PUT: usize = 4;
    pub(super) const BACK_US: usize = 5;
    pub(super) const FAILED: usize = 6;
    /// Threads that gave up waiting and went on with title memory's bytes.
    pub(super) const STALE: usize = 7;
    /// Groups closed, and the bytes a frame shaders wrote in them.
    pub(super) const CLOSED: usize = 8;
    pub(super) const CLOSED_BYTES: usize = 9;
    /// Of those, groups of more than one view.
    pub(super) const GROUPS_CLOSED: usize = 10;
    /// Bytes of the CPU's side kept from going up over closed blocks.
    pub(super) const SENDS_CUT: usize = 11;
    /// Bring-backs asked through another view than the copy's.
    pub(super) const BACK_ALIAS: usize = 12;
    /// Guards' changes that met a closed block (left out, and the block
    /// brought back).
    pub(super) const UNGUARD_CLOSED: usize = 13;
    /// Groups given back what they had because one view could not be closed.
    pub(super) const ROLLBACK: usize = 14;
    /// Groups closed by how many views (1 to 8).
    pub(super) const VIEWS: usize = 15;
    /// By cause ([`super::Why`]).
    pub(super) const WHY: usize = VIEWS + crate::inplace::MOST_VIEWS;
    /// Candidates refused by reason ([`super::refusal`]), and the bytes a
    /// frame shaders wrote in them.
    pub(super) const REFUSED: usize = WHY + super::WHYS;
    pub(super) const REFUSED_BYTES: usize = REFUSED + super::refusal::COUNT;
    pub(super) const COUNT: usize = REFUSED_BYTES + super::refusal::COUNT;
}

/// Why a candidate block is not closed.
mod refusal {
    /// Another host copy over the block or another view of it, by kind
    /// (`crate::shadow::OTHER_*`): a title buffer's, a loose one, an exact
    /// one, memory in place, the copy itself over another view.
    pub(super) const NOT_ALONE: usize = 0;
    /// No view of ours: private memory (no view of a section).
    pub(super) const PRIVATE: usize = 5;
    /// Shown at 2 to 8 addresses, with `VICTORY_LAND_READ_ONLY_VIEWS=0`.
    pub(super) const SEVERAL: usize = 6;
    /// Shown at more than 8.
    pub(super) const MANY: usize = 7;
    /// No view of ours of the whole section.
    pub(super) const NO_WHOLE: usize = 8;
    /// A view that shows part of the page, or not aligned.
    pub(super) const ODD: usize = 9;
    /// The copy does not hold it as title memory has it (yet).
    pub(super) const NOT_UP_TO_DATE: usize = 10;
    /// `crate::watch::close_groups`: the copy's block not guarded and clean,
    /// another view not guarded with it, left alone or busy.
    pub(super) const NOT_GUARDED: usize = 11;
    pub(super) const ALIAS_NOT_GUARDED: usize = 12;
    pub(super) const BUSY: usize = 13;
    pub(super) const COUNT: usize = 14;
}

static STATS: [AtomicU64; stat::COUNT] = [const { AtomicU64::new(0) }; stat::COUNT];
/// Touches since the start (`trip`: the hits), and blocks brought back.
static HITS: AtomicU64 = AtomicU64::new(0);
static EVER_BACK: AtomicU64 = AtomicU64::new(0);

fn count(i: usize, n: u64) {
    STATS[i].fetch_add(n, Relaxed);
}

/// A candidate refused for `why` ([`refusal`]), which shaders wrote `rate`
/// bytes a frame of.
fn refuse(why: usize, rate: u64) {
    count(stat::REFUSED + why, 1);
    count(stat::REFUSED_BYTES + why, rate);
}

/// Frames presented.
static FRAME: AtomicU64 = AtomicU64::new(0);

/// When a block was last touched by what is no shader: a title store that
/// met its guard, a read of the layer's for its steps. By a hash of the
/// block; a block that shares a place with another is taken for touched
/// when that one is.
static TOUCHED: [AtomicU32; 1 << 16] = [const { AtomicU32::new(0) }; 1 << 16];
/// A read too long to note block by block.
static TOUCHED_ALL: AtomicU64 = AtomicU64::new(0);

fn touched_at(block: usize) -> &'static AtomicU32 {
    &TOUCHED[(block.wrapping_mul(0x9e37_79b9) >> 7) & (TOUCHED.len() - 1)]
}

fn touched(block: usize) -> u64 {
    u64::from(touched_at(block).load(Relaxed)).max(TOUCHED_ALL.load(Relaxed))
}

/// A title store met the guard of the block at `at` (`crate::watch`'s
/// handler).
#[inline]
pub(crate) fn stored(at: usize) {
    if active() {
        touched_at(at / BLOCK).store(FRAME.load(Relaxed) as u32, Relaxed);
    }
}

/// The layer reads title memory `[at, at + len)` for a step of its own
/// (`crate::host`'s reads; `file` is the caller's). A refresh's reads are
/// not counted: they are the copy's own look at what the title wrote.
#[inline]
pub(crate) fn host_read(at: usize, len: usize, file: &str) {
    if !active() || len == 0 {
        return;
    }
    host_read_slow(at, len, file);
}

fn host_read_slow(at: usize, len: usize, file: &str) {
    if file.ends_with("shadow.rs") {
        return;
    }
    let frame = FRAME.load(Relaxed);
    let (first, last) = (at / BLOCK, (at.saturating_add(len) - 1) / BLOCK);
    if last - first >= 1024 {
        TOUCHED_ALL.store(frame, Relaxed);
        return;
    }
    for block in first..=last {
        touched_at(block).store(frame as u32, Relaxed);
    }
}

/// Blocks shaders wrote lately, as the card's compare flags them.
#[derive(Default)]
struct Seen(HashMap<usize, Cand>);

struct Cand {
    id: u64,
    copy: Weak<Shadow>,
    /// The frame its streak began, and the last a piece of it was flagged.
    since: u64,
    last: u64,
    /// Bytes of its pieces flagged since `since`.
    bytes: u64,
}

impl Cand {
    /// Bytes flagged a frame in its streak.
    fn rate(&self) -> u64 {
        self.bytes / (self.last.saturating_sub(self.since) + 1)
    }
}

impl Seen {
    /// A piece of `len` bytes in `block` of copy `id` was flagged in `frame`.
    fn flag(&mut self, block: usize, id: u64, copy: impl FnOnce() -> Weak<Shadow>, frame: u64, len: u64) {
        match self.0.get_mut(&block) {
            Some(c) if c.id == id && frame.saturating_sub(c.last) <= GAP => {
                c.last = frame;
                c.bytes += len;
            }
            Some(c) => *c = Cand { id, copy: copy(), since: frame, last: frame, bytes: len },
            None => {
                self.0.insert(block, Cand { id, copy: copy(), since: frame, last: frame, bytes: len });
            }
        }
    }

    /// The blocks flagged for `after` frames up to `frame` that nothing
    /// touched since their streak began (`touched`: the frame of a block's
    /// last touch, through any view of its pages), by copy, in order, with
    /// the bytes a frame flagged in them; they stay until [`Seen::forget`].
    /// Streaks that ended, and those of copies that are gone, are dropped.
    fn ripe(&mut self, frame: u64, after: u64, touched: impl Fn(usize) -> u64) -> Vec<(Arc<Shadow>, Vec<(usize, u64)>)> {
        let mut by: BTreeMap<u64, (Arc<Shadow>, Vec<(usize, u64)>)> = BTreeMap::new();
        self.0.retain(|&block, c| {
            if frame.saturating_sub(c.last) > GAP {
                return false;
            }
            if touched(block) >= c.since {
                // The streak starts over behind the touch.
                c.since = frame;
                c.bytes = 0;
                return true;
            }
            if c.last - c.since < after {
                return true;
            }
            match c.copy.upgrade() {
                Some(copy) => {
                    by.entry(c.id).or_insert_with(|| (copy, Vec::new())).1.push((block, c.rate()));
                    true
                }
                None => false,
            }
        });
        by.into_values()
            .map(|(copy, mut blocks)| {
                blocks.sort_unstable();
                (copy, blocks)
            })
            .collect()
    }
}

impl Seen {
    /// `blocks` are closed, or never will be.
    fn forget(&mut self, blocks: &[usize]) {
        for block in blocks {
            self.0.remove(block);
        }
    }
}

static SEEN: Mutex<Option<Seen>> = Mutex::new(None);

/// The relay, under [`turn`], is about to fetch a piece the compare flagged:
/// `len` bytes of `copy` at title address `at`, within one block. Whether it
/// is left out: its block is left on the card (`1`). With `trip` such a
/// piece is counted and fetched. A piece of an open block is noted for the
/// next round.
pub(crate) fn leaves(copy: &Arc<Shadow>, at: usize, len: usize) -> bool {
    let mode = mode();
    if mode == Mode::Off {
        return false;
    }
    let block = at / BLOCK;
    if crate::watch::closed(block) {
        count(stat::PIECES, 1);
        count(stat::BYTES, len as u64);
        return mode == Mode::On;
    }
    if !crate::watch::ever_closed(block) && copy.leavable() {
        let frame = FRAME.load(Relaxed);
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        seen.get_or_insert_with(Seen::default).flag(block, copy.id(), || Arc::downgrade(copy), frame, len as u64);
    }
    false
}

/// `[from, to)` of title memory less the blocks left on the card: the parts
/// that may go up to the card. All of it, at no cost, when nothing is left.
pub(crate) fn open_parts(from: usize, to: usize) -> OpenParts {
    OpenParts { at: from, to, check: any_kept() }
}

pub(crate) struct OpenParts {
    at: usize,
    to: usize,
    check: bool,
}

impl Iterator for OpenParts {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<(usize, usize)> {
        if self.at >= self.to {
            return None;
        }
        if !self.check {
            let all = (self.at, self.to);
            self.at = self.to;
            return Some(all);
        }
        let closed = |at: usize| crate::watch::closed(at / BLOCK);
        let next = |at: usize| (at / BLOCK + 1) * BLOCK;
        while self.at < self.to && closed(self.at) {
            let end = next(self.at).min(self.to);
            count(stat::SENDS_CUT, (end - self.at) as u64);
            self.at = end;
        }
        if self.at >= self.to {
            return None;
        }
        let from = self.at;
        let mut end = next(from).min(self.to);
        while end < self.to && !closed(end) {
            end = next(end).min(self.to);
        }
        self.at = end;
        Some((from, end))
    }
}

/// A touch of closed blocks, for the thread that serves them.
struct Ask {
    first: usize,
    last: usize,
    why: Why,
    /// The instruction, for a fault.
    at: usize,
}

struct Queue {
    asks: Vec<Ask>,
    round: bool,
    started: bool,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue { asks: Vec::new(), round: false, started: false });
static WAKE: Condvar = Condvar::new();
static SERVED: Condvar = Condvar::new();

thread_local! {
    /// The thread that serves.
    static SERVING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn queue() -> MutexGuard<'static, Queue> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The closed blocks of `[first, last]` (by number), and those of every
/// other view of their pages (their groups'), in order.
fn closed_in(first: usize, last: usize) -> Vec<usize> {
    let mut all: Vec<usize> = kept().range(first..=last).flat_map(|(_, k)| k.views.iter().copied().collect::<Vec<_>>()).collect();
    all.retain(|&block| crate::watch::closed(block));
    all.sort_unstable();
    all.dedup();
    all
}

/// Asks for the closed blocks of `[first, last]` and waits until none of
/// them (nor of their groups) is closed; after [`WAIT`] they are opened as
/// they are (title memory's older bytes), and that is said.
fn ask(first: usize, last: usize, why: Why, at: usize) {
    let blocks = closed_in(first, last);
    if blocks.is_empty() {
        return;
    }
    let began = std::time::Instant::now();
    let mut q = queue();
    q.asks.push(Ask { first, last, why, at });
    WAKE.notify_one();
    loop {
        if !blocks.iter().any(|&block| crate::watch::closed(block)) {
            return;
        }
        let Some(left) = WAIT.checked_sub(began.elapsed()) else {
            break;
        };
        q = SERVED.wait_timeout(q, left.min(std::time::Duration::from_millis(50))).unwrap_or_else(|e| e.into_inner()).0;
    }
    drop(q);
    // Nothing served it (the thread that would is held up, or by what this
    // thread holds): the blocks are opened with what title memory has.
    let mut all = take_groups(&mut kept(), blocks.iter().copied());
    all.extend(&blocks);
    all.sort_unstable();
    all.dedup();
    crate::watch::reopen(&all);
    count(stat::STALE, 1);
    static SAID: AtomicU64 = AtomicU64::new(0);
    let said = SAID.fetch_add(1, Relaxed) + 1;
    if said <= 8 || said.is_power_of_two() {
        tracing::error!(
            said,
            blocks = all.len(),
            first = format_args!("{:#x}", blocks[0] * BLOCK),
            why = WHY[why as usize],
            "VICTORY_LAND_READ_ONLY: the card's bytes of closed title memory did not come back in {WAIT:?}; it is opened with the older \
             bytes title memory held"
        );
    }
}

/// An access to `at` faulted (`write`: a write), at `instruction`. Whether
/// it was a closed block's, which is open now with the card's bytes in it:
/// the access is to be made again.
pub(crate) fn fault(at: usize, write: bool, instruction: usize) -> bool {
    let block = at / BLOCK;
    if !crate::watch::closed(block) {
        // Opened between the fault and here (brought back, or a group given
        // back what it had when one view could not be closed): a read goes
        // through now. (A write is the guard's to take.)
        return !write && crate::watch::shut_once(block) && crate::watch::readable_now(at);
    }
    if SERVING.get() {
        return false;
    }
    let layer = crate::safecopy::failing_exit(instruction).is_some();
    let why = match (layer, write) {
        _ if REFRESHING.get() != 0 => Why::Refresh,
        (false, false) => Why::Read,
        (false, true) => Why::Store,
        (true, false) => Why::LayerRead,
        (true, true) => Why::LayerStore,
    };
    ask(block, block, why, instruction);
    true
}

/// Title memory `[at, at + len)` is about to be touched in a way no fault
/// tells (the kernel's writes, a change of mapping, a release): what is
/// left on the card of it, and of every other view of its pages, comes
/// back first. One load when nothing is left.
#[inline]
pub(crate) fn touch(at: usize, len: usize, why: Why) {
    if !any_kept() || len == 0 {
        return;
    }
    if SERVING.get() {
        return;
    }
    ask(at / BLOCK, (at.saturating_add(len) - 1) / BLOCK, why, 0);
}

/// `crate::watch` took `blocks`, closed ones, as written (they are no longer
/// guarded) while holding its lock, where nothing may be waited for: their
/// protection is left as it is (no access), and they are brought back by
/// this module's thread as soon as it can. Whatever touches them meanwhile
/// waits for that, as for any closed block.
pub(crate) fn guard_change_on_closed(blocks: &[usize]) {
    if blocks.is_empty() {
        return;
    }
    count(stat::UNGUARD_CLOSED, blocks.len() as u64);
    static SAID: AtomicU64 = AtomicU64::new(0);
    let said = SAID.fetch_add(1, Relaxed) + 1;
    if said <= 8 || said.is_power_of_two() {
        tracing::warn!(
            said,
            blocks = blocks.len(),
            first = format_args!("{:#x}", blocks[0] * BLOCK),
            "VICTORY_LAND_READ_ONLY: the guards were to change a closed block; it stays closed and is brought back"
        );
    }
    let mut q = queue();
    for &block in blocks {
        q.asks.push(Ask { first: block, last: block, why: Why::Guard, at: 0 });
    }
    WAKE.notify_one();
}

/// A frame was presented.
pub(crate) fn frame() {
    if mode() == Mode::Off {
        return;
    }
    let frame = FRAME.fetch_add(1, Relaxed) + 1;
    if !frame.is_multiple_of(ROUND_EVERY) {
        return;
    }
    let mut q = queue();
    if !q.started {
        q.started = true;
        let made = std::thread::Builder::new().name("victory-landread".into()).spawn(serving);
        if let Err(e) = made {
            tracing::error!(error = %e, "VICTORY_LAND_READ_ONLY: no thread to bring back what is left on the card; nothing is left");
            return;
        }
    }
    q.round = true;
    WAKE.notify_one();
}

/// The instructions that touched closed blocks: how often, and whether one
/// was a store.
static SITES: Mutex<BTreeMap<usize, (u64, bool)>> = Mutex::new(BTreeMap::new());

/// The image an instruction of ours is in (the layer's and the runtime's).
fn image() -> (usize, usize) {
    static IMAGE: OnceLock<(usize, usize)> = OnceLock::new();
    *IMAGE.get_or_init(|| {
        // SAFETY: the process's own image, whose headers are mapped.
        unsafe {
            let base = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) as usize;
            if base == 0 {
                return (0, 0);
            }
            let nt = base + (base as *const u8).add(0x3c).cast::<u32>().read_unaligned() as usize;
            let size = (nt as *const u8).add(0x50).cast::<u32>().read_unaligned() as usize;
            (base, base + size)
        }
    })
}

fn site(at: usize) -> String {
    let (base, end) = image();
    if (base..end).contains(&at) { format!("victory.exe+{:#x}", at - base) } else { format!("{at:#x}") }
}

/// The thread that closes blocks and brings them back.
fn serving() {
    SERVING.set(true);
    crate::cores::keep_on_fast_cores("victory-landread");
    let _ = image();
    let mut fetch = None;
    loop {
        let (asks, round) = {
            let mut q = queue();
            while q.asks.is_empty() && !q.round {
                q = WAKE.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            (std::mem::take(&mut q.asks), std::mem::take(&mut q.round))
        };
        if !asks.is_empty() {
            serve(&asks, &mut fetch);
            // (Under the queue's lock: a thread that looked and is about to
            // wait is told.)
            let _q = queue();
            SERVED.notify_all();
        }
        if round {
            keep_round();
        }
    }
}

/// Says what a touch of closed blocks met (the first ones, then now and
/// then): the block touched, its group's block in the copy, the copy, the
/// frames since it was closed, its views.
fn note_hit(ask: &Ask, touched: usize, k: &Kept, frame: u64) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    let said = SAID.fetch_add(1, Relaxed) + 1;
    if said > 32 && !said.is_power_of_two() {
        return;
    }
    let (start, len) = k.copy.span();
    let at = if ask.at != 0 { site(ask.at) } else { "-".to_owned() };
    tracing::info!(
        said,
        block = format_args!("{:#x}", touched * BLOCK),
        primary = format_args!("{:#x}", k.primary * BLOCK),
        through_another_view = touched != k.primary,
        copy = k.copy.id(),
        span = format_args!("{start:#x}+{len:#x}"),
        frames_since_closed = frame.saturating_sub(k.since),
        views = k.views.len(),
        why = WHY[ask.why as usize],
        at = %at,
        "VICTORY_LAND_READ_ONLY: a closed block was touched"
    );
}

/// Brings back the closed blocks `asks` name, and for a fault those of the
/// megabyte around it; each with every other view of its pages.
fn serve(asks: &[Ask], fetch: &mut Option<crate::host::LeftFetch>) {
    let began = std::time::Instant::now();
    let mode = mode();
    let frame = FRAME.load(Relaxed);
    // (`trip`: nothing is fetched or landed here, and the relay, which lands
    // closed blocks then, may be what asks.)
    let _turn = (mode == Mode::On).then(|| TURN.lock().unwrap_or_else(|e| e.into_inner()));
    // Under the turn: what the relay left out so far ran before the fetch.
    // By the block the copy holds.
    let mut groups: BTreeMap<usize, Kept> = BTreeMap::new();
    {
        let kept = kept();
        for ask in asks {
            let (mut first, mut last) = (ask.first, ask.last);
            if ask.at != 0 {
                first = first / WINDOW * WINDOW;
                last = first + WINDOW - 1;
                let mut sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
                if sites.len() < 256 || sites.contains_key(&ask.at) {
                    let entry = sites.entry(ask.at).or_insert((0, false));
                    entry.0 += 1;
                    entry.1 |= matches!(ask.why, Why::Store | Why::LayerStore);
                }
            }
            let mut any = false;
            for (_, k) in kept.range(first..=last) {
                any = true;
                groups.entry(k.primary).or_insert_with(|| k.clone());
            }
            if any {
                count(stat::WHY + ask.why as usize, 1);
                count(stat::BACKS, 1);
                if ask.why != Why::Refresh {
                    HITS.fetch_add(1, Relaxed);
                }
                // What was touched itself (not the window around it).
                let mut touched = kept.range(ask.first..=ask.last).peekable();
                if let Some(&(&block, k)) = touched.peek() {
                    note_hit(ask, block, k, frame);
                }
                if touched.all(|(&block, k)| block != k.primary) {
                    count(stat::BACK_ALIAS, 1);
                }
            }
        }
    }
    if groups.is_empty() {
        return;
    }
    if mode == Mode::On {
        // Runs of blocks of one copy, each a copy on the card.
        let mut runs: Vec<(Arc<Shadow>, usize, usize, u64)> = Vec::new();
        let mut total = 0u64;
        for (&block, k) in &groups {
            let lo = block * BLOCK - k.copy.span().0 as usize;
            match runs.last_mut() {
                Some(run) if Arc::ptr_eq(&run.0, &k.copy) && run.2 == lo => run.2 = lo + BLOCK,
                _ => runs.push((k.copy.clone(), lo, lo + BLOCK, total)),
            }
            total += BLOCK as u64;
        }
        let fetched = crate::host::host().and_then(|host| host.left_fetch(fetch, &runs, total));
        match fetched {
            Some((data, after)) => {
                let mut notes = crate::land::Notes::default();
                let mut put = 0;
                for (copy, lo, hi, at) in &runs {
                    let pieces = (*lo..*hi).step_by(BLOCK).map(|piece| {
                        let ours = groups[&((copy.span().0 as usize + piece) / BLOCK)].ours;
                        (piece, piece + BLOCK, data + *at as usize + (piece - lo), ours)
                    });
                    // SAFETY: the fetch has finished and its memory stays as
                    // it is until the next; each piece is one block, shown at
                    // `ours` (asked when it was closed, and a change of the
                    // mapping of any view of it brings it back first). The
                    // notes name the copy's title addresses: the other views
                    // are told written by `crate::watch::landed_beside`.
                    put += unsafe { copy.land_card_through(pieces, after, &mut notes) };
                }
                notes.flush();
                count(stat::BACK_PUT, put);
            }
            None => {
                count(stat::FAILED, 1);
                tracing::error!(
                    groups = groups.len(),
                    "VICTORY_LAND_READ_ONLY: the card's bytes of closed title memory could not be fetched; it is opened with the older \
                     bytes title memory held"
                );
            }
        }
    }
    let all = take_groups(&mut kept(), groups.keys().copied());
    // Every view, each to what its guard says, its bit cleared after.
    crate::watch::reopen(&all);
    count(stat::BACK_BLOCKS, all.len() as u64);
    count(stat::BACK_US, began.elapsed().as_micros() as u64);
    EVER_BACK.fetch_add(groups.len() as u64, Relaxed);
}

/// A block about to be closed: the copy's, and every view of its pages.
struct Want {
    block: usize,
    copy: Arc<Shadow>,
    ours: usize,
    /// Blocks, `block` first.
    views: Vec<usize>,
    /// Bytes a frame shaders wrote in it.
    rate: u64,
}

/// The last frame a title store or a read of the layer's touched `block`
/// through any view of its pages.
fn touched_group(block: usize) -> u64 {
    crate::inplace::pages_of(block * BLOCK).iter().map(|&view| touched(view / BLOCK)).fold(touched(block), u64::max)
}

/// Closes the blocks that only shaders wrote for long enough.
fn keep_round() {
    // No landing while blocks are closed: a piece the relay decided to land
    // is in title memory, and noted, before its block is closed. Not waited
    // for (the relay may be what waits for this thread): the next round.
    let _turn = match TURN.try_lock() {
        Ok(turn) => turn,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            queue().round = true;
            std::thread::sleep(std::time::Duration::from_millis(2));
            return;
        }
    };
    let room = most_blocks().saturating_sub(KEPT_GROUPS.load(Relaxed)).min(ROUND_MOST);
    let frame = FRAME.load(Relaxed);
    let ripe = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        match seen.as_mut() {
            // (With no room the streaks are kept, and looked at again.)
            Some(seen) if room > 0 => seen.ripe(frame, after(), touched_group),
            _ => return,
        }
    };
    if ripe.is_empty() {
        return;
    }
    // Blocks whose streak is done with: closed, or not to be.
    let mut over: Vec<usize> = Vec::new();
    let ripe: Vec<(Arc<Shadow>, Vec<(usize, u64)>)> = ripe
        .into_iter()
        .filter(|(copy, blocks)| {
            let leavable = copy.leavable();
            if !leavable {
                over.extend(blocks.iter().map(|b| b.0));
            }
            leavable
        })
        .collect();
    // The views stay as they are while they are asked about. (A change
    // after that takes the guard off a view, and the group is then not
    // closed, or finds it closed and brings it back.)
    let Some(reading) = crate::watch::title_memory_reading_now() else {
        return;
    };
    let multi = multi();
    let mut want: Vec<Want> = Vec::new();
    for (copy, blocks) in &ripe {
        let (start, end) = (copy.span().0 as usize, (copy.span().0 + copy.span().1) as usize);
        for &(block, rate) in blocks {
            let (from, to) = (block * BLOCK, (block + 1) * BLOCK);
            if want.len() >= room {
                continue;
            }
            if from < start || to > end {
                over.push(block);
                continue;
            }
            use crate::inplace::NoView;
            let why = match crate::inplace::beside_views(from) {
                Ok((_, views)) if views.len() > 1 && !multi => refusal::SEVERAL,
                Ok((ours, views)) => {
                    let mut blocks = vec![block];
                    blocks.extend(views.iter().map(|&view| view / BLOCK).filter(|&view| view != block));
                    want.push(Want { block, copy: copy.clone(), ours, views: blocks, rate });
                    continue;
                }
                Err(NoView::Private) => refusal::PRIVATE,
                Err(NoView::Many) => refusal::MANY,
                Err(NoView::NoWhole) => refusal::NO_WHOLE,
                Err(NoView::Odd) => refusal::ODD,
            };
            refuse(why, rate);
            over.push(block);
        }
    }
    drop(reading);
    // Held by no other host copy, at any view (no lock of ours is held
    // while the lists of copies are looked through, and none of them is
    // waited for: a copy whose lists are in use is looked at next round).
    let mut alone: Vec<Want> = Vec::with_capacity(want.len());
    let mut want = want.into_iter().peekable();
    while let Some(first) = want.next() {
        let mut group = vec![first];
        while let Some(next) = want.next_if(|w| Arc::ptr_eq(&w.copy, &group[0].copy)) {
            group.push(next);
        }
        let ranges: Vec<(usize, usize)> =
            group.iter().flat_map(|w| w.views[1..].iter().map(|&view| (view * BLOCK, (view + 1) * BLOCK))).collect();
        let Some(others) = group[0].copy.others_meeting(&ranges) else {
            continue;
        };
        for w in group {
            let met = w.views.iter().find_map(|&view| {
                let (a, b) = (view * BLOCK, (view + 1) * BLOCK);
                others.iter().find(|o| o.0 < b && o.1 > a).map(|o| o.2)
            });
            match met {
                Some(kind) => {
                    refuse(refusal::NOT_ALONE + usize::from(kind), w.rate);
                    over.push(w.block);
                }
                None => alone.push(w),
            }
        }
    }
    let mut want = alone;
    // Only blocks their copy holds as title memory has them: its refresh
    // has nothing to read there. (The others stay candidates: the refresh
    // that takes them comes, and the next round looks again.)
    let mut current: Vec<usize> = Vec::new();
    for group in want.chunk_by(|a, b| Arc::ptr_eq(&a.copy, &b.copy)) {
        let blocks: Vec<usize> = group.iter().map(|w| w.block).collect();
        current.extend(group[0].copy.up_to_date(&blocks));
    }
    current.sort_unstable();
    want.retain(|w| {
        let fine = current.binary_search(&w.block).is_ok();
        if !fine {
            refuse(refusal::NOT_UP_TO_DATE, w.rate);
        }
        fine
    });
    let forget = |over: &[usize]| {
        if let Some(seen) = SEEN.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            seen.forget(over);
        }
    };
    if want.is_empty() {
        forget(&over);
        return;
    }
    want.sort_by_key(|w| w.block);
    // Known here before they are closed (a fault on any view finds its
    // group); none of a view already known (another group's), nor twice.
    let mut kept_now: Vec<Kept> = Vec::with_capacity(want.len());
    {
        let mut kept = kept();
        let mut claimed: std::collections::HashSet<usize> = std::collections::HashSet::new();
        want.retain(|w| {
            let free = w.views.iter().all(|view| !kept.contains_key(view) && !claimed.contains(view));
            if free {
                claimed.extend(w.views.iter().copied());
            } else {
                refuse(refusal::BUSY, w.rate);
            }
            free
        });
        for w in &want {
            let k = Kept { copy: w.copy.clone(), ours: w.ours, primary: w.block, views: w.views.clone().into(), since: frame };
            keep(&mut kept, &k);
            kept_now.push(k);
        }
    }
    let groups: Vec<Vec<usize>> = want.iter().map(|w| w.views.clone()).collect();
    let shut = crate::watch::close_groups(&groups);
    let mut not: Vec<usize> = Vec::new();
    for (w, shut) in want.iter().zip(&shut) {
        use crate::watch::Shut;
        match shut {
            Shut::Closed => {
                count(stat::CLOSED, 1);
                count(stat::CLOSED_BYTES, w.rate);
                count(stat::VIEWS + (w.views.len() - 1).min(crate::inplace::MOST_VIEWS - 1), 1);
                if w.views.len() > 1 {
                    count(stat::GROUPS_CLOSED, 1);
                }
                over.push(w.block);
                continue;
            }
            Shut::NotGuarded => refuse(refusal::NOT_GUARDED, w.rate),
            Shut::AliasNotGuarded => refuse(refusal::ALIAS_NOT_GUARDED, w.rate),
            Shut::Busy => refuse(refusal::BUSY, w.rate),
            Shut::RolledBack => {
                count(stat::ROLLBACK, 1);
                // (Its streak starts over.)
                over.push(w.block);
            }
        }
        not.push(w.block);
    }
    take_groups(&mut kept(), not);
    forget(&over);
}

/// The frame-rate line's: one line, `frames` since the last.
pub(crate) fn log(frames: f64) {
    let mode = mode();
    if mode == Mode::Off {
        return;
    }
    let s: Vec<u64> = STATS.iter().map(|s| s.swap(0, Relaxed)).collect();
    let per = |i: usize| s[i] as f64 / frames;
    let mb = |i: usize| s[i] as f64 / (1 << 20) as f64 / frames;
    // (Bytes a frame of the blocks counted: a sum of rates.)
    let mb_rate = |i: usize| s[i] as f64 / (1 << 20) as f64;
    let causes: Vec<String> = (0..WHYS).filter(|&i| s[stat::WHY + i] != 0).map(|i| format!("{} {}", s[stat::WHY + i], WHY[i])).collect();
    let sites: Vec<String> = {
        let sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
        let mut all: Vec<(&usize, &(u64, bool))> = sites.iter().collect();
        all.sort_by_key(|(_, hit)| std::cmp::Reverse(hit.0));
        all.iter().take(6).map(|(at, hit)| format!("{} x{}{}", site(**at), hit.0, if hit.1 { " (stores)" } else { "" })).collect()
    };
    let refused = |i: usize| s[stat::REFUSED + i];
    let refused_mb = |i: usize| mb_rate(stat::REFUSED_BYTES + i);
    let not_alone: u64 = (0..5).map(|k| refused(refusal::NOT_ALONE + k)).sum();
    let not_alone_mb: f64 = (0..5).map(|k| refused_mb(refusal::NOT_ALONE + k)).sum();
    let no_view = [refusal::PRIVATE, refusal::SEVERAL, refusal::MANY, refusal::NO_WHOLE, refusal::ODD];
    let no_view_n: u64 = no_view.iter().map(|&i| refused(i)).sum();
    let no_view_mb: f64 = no_view.iter().map(|&i| refused_mb(i)).sum();
    let guards = [refusal::NOT_GUARDED, refusal::ALIAS_NOT_GUARDED, refusal::BUSY];
    let views: Vec<String> =
        (0..crate::inplace::MOST_VIEWS).filter(|&i| s[stat::VIEWS + i] != 0).map(|i| format!("{}x{}", i + 1, s[stat::VIEWS + i])).collect();
    static WARNED: AtomicBool = AtomicBool::new(false);
    if (s[stat::STALE] != 0 || s[stat::FAILED] != 0) && !WARNED.swap(true, Relaxed) {
        tracing::error!("VICTORY_LAND_READ_ONLY: title memory was opened with older bytes at least once (see the lines above): not safe as set");
    }
    tracing::info!(
        "land read-only (VICTORY_LAND_READ_ONLY={}, views {}): kept on the card {:.2} MB/frame in {:.0} flagged pieces ({}), bring-backs \
         {:.3}/frame ({:.2} blocks, {:.3} MB put, {:.2} ms/frame; {} through another view; this period: {}), trip hits {} since the start; \
         closed now {:.1} MB in {} groups ({} blocks with their views); this period {} groups closed ({:.2} MB/frame written in them; {} of \
         several views; by views: {}), {} rolled back, {} groups brought back since the start and never left again; candidates refused this period (count, MB/frame written in them): held by another \
         copy {} {:.2} (buffer {}, loose {}, exact {}, in place {}, own other view {}), no view {} {:.2} (private {} {:.2}, 2-8 views {} \
         {:.2}, many views {} {:.2}, no whole view {} {:.2}, odd {} {:.2}), not up to date {} {:.2}, guards {} {:.2} (not guarded {}, \
         other view not guarded {}, busy {}); guard changes that met closed blocks {}; failed: {} fetches, {} waits given up (opened with \
         older bytes); sends kept off closed blocks {:.2} MB/frame; instructions that touched closed blocks: {}",
        if mode == Mode::Trip { "trip" } else { "1" },
        if multi() { "several" } else { "one" },
        mb(stat::BYTES),
        per(stat::PIECES),
        if mode == Mode::Trip { "fetched and landed all the same" } else { "not fetched, not landed" },
        per(stat::BACKS),
        per(stat::BACK_BLOCKS),
        mb(stat::BACK_PUT),
        per(stat::BACK_US) / 1000.0,
        s[stat::BACK_ALIAS],
        if causes.is_empty() { "none".to_owned() } else { causes.join(", ") },
        HITS.load(Relaxed),
        (KEPT_GROUPS.load(Relaxed) * BLOCK) as f64 / (1 << 20) as f64,
        KEPT_GROUPS.load(Relaxed),
        KEPT_COUNT.load(Relaxed),
        s[stat::CLOSED],
        mb_rate(stat::CLOSED_BYTES),
        s[stat::GROUPS_CLOSED],
        if views.is_empty() { "none".to_owned() } else { views.join(" ") },
        s[stat::ROLLBACK],
        EVER_BACK.load(Relaxed),
        not_alone,
        not_alone_mb,
        refused(refusal::NOT_ALONE + usize::from(crate::shadow::OTHER_BUFFER)),
        refused(refusal::NOT_ALONE + usize::from(crate::shadow::OTHER_LOOSE)),
        refused(refusal::NOT_ALONE + usize::from(crate::shadow::OTHER_EXACT)),
        refused(refusal::NOT_ALONE + usize::from(crate::shadow::OTHER_IN_PLACE)),
        refused(refusal::NOT_ALONE + usize::from(crate::shadow::OTHER_OWN)),
        no_view_n,
        no_view_mb,
        refused(refusal::PRIVATE),
        refused_mb(refusal::PRIVATE),
        refused(refusal::SEVERAL),
        refused_mb(refusal::SEVERAL),
        refused(refusal::MANY),
        refused_mb(refusal::MANY),
        refused(refusal::NO_WHOLE),
        refused_mb(refusal::NO_WHOLE),
        refused(refusal::ODD),
        refused_mb(refusal::ODD),
        refused(refusal::NOT_UP_TO_DATE),
        refused_mb(refusal::NOT_UP_TO_DATE),
        guards.iter().map(|&i| refused(i)).sum::<u64>(),
        guards.iter().map(|&i| refused_mb(i)).sum::<f64>(),
        refused(refusal::NOT_GUARDED),
        refused(refusal::ALIAS_NOT_GUARDED),
        refused(refusal::BUSY),
        s[stat::UNGUARD_CLOSED],
        s[stat::FAILED],
        s[stat::STALE],
        mb(stat::SENDS_CUT),
        if sites.is_empty() { "none".to_owned() } else { sites.join(", ") },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_read() {
        assert_eq!(mode_of(""), Mode::Off);
        assert_eq!(mode_of("0"), Mode::Off);
        assert_eq!(mode_of(" 1 "), Mode::On);
        assert_eq!(mode_of("Trip"), Mode::Trip);
        assert_eq!(mode_of("check"), Mode::Off);
    }

    #[test]
    fn nothing_is_cut_when_nothing_is_left() {
        let parts: Vec<_> = OpenParts { at: 0x1_2345, to: 0x9_0000, check: false }.collect();
        assert_eq!(parts, [(0x1_2345, 0x9_0000)]);
        assert_eq!(OpenParts { at: 5, to: 5, check: false }.next(), None);
        // No block is closed in a test: all of it, block by block joined.
        let parts: Vec<_> = OpenParts { at: 0x1_2345, to: 0x9_0000, check: true }.collect();
        assert_eq!(parts, [(0x1_2345, 0x9_0000)]);
    }

    #[test]
    fn a_block_is_ripe_after_its_streak_and_not_if_touched() {
        let mut seen = Seen::default();
        let copy = || Weak::new();
        // Block 7 every frame, block 9 with a gap too long, block 11 touched.
        for frame in 1..=40 {
            seen.flag(7, 1, copy, frame, 4096);
            if frame < 10 || frame > 10 + GAP + 1 {
                seen.flag(9, 1, copy, frame, 4096);
            }
            seen.flag(11, 1, copy, frame, 4096);
        }
        assert_eq!(seen.0[&7].since, 1);
        assert_eq!(seen.0[&9].since, 10 + GAP + 2, "a gap longer than {GAP} frames starts the streak over");
        // (The copies are gone, so nothing is given, and what is ripe goes.)
        let ripe = seen.ripe(40, 30, |block| if block == 11 { 20 } else { 0 });
        assert!(ripe.is_empty());
        assert!(!seen.0.contains_key(&7), "ripe, and its copy is gone");
        assert!(seen.0.contains_key(&9), "not yet 30 frames");
        assert_eq!(seen.0[&11].since, 40, "touched since its streak began: it starts over");
        // Another copy at the block starts over as well.
        seen.flag(9, 2, copy, 41, 4096);
        assert_eq!(seen.0[&9].since, 41);
        seen.forget(&[11]);
        assert!(!seen.0.contains_key(&11));
        // A streak that ended is dropped.
        seen.ripe(41 + GAP + 1, 30, |_| 0);
        assert!(seen.0.is_empty());
    }
}
