//! `VICTORY_BVH_PROFILE=1`: GPU timestamps around every dispatch of the
//! ray-tracing structure builder, summed per stage (pipeline) and logged
//! every 20 frames. Which stages make the builder cost ~110 ms of the card a
//! frame (RX 5700, Series S, 2026-12-01), to build those less often.
//!
//! A ring of timestamp pairs in one query heap, resolved right after each
//! dispatch into a mapped read-back buffer and read a few frames later, when
//! the card has long run them. Dispatches without a barrier between them may
//! overlap, so a stage's time is an upper bound; the sum over a frame is
//! close to the builder's share.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use crate::host::host;

const PAIRS: u32 = 16384;
/// Frames before a pair is read: the card has run it by then.
const SETTLE: u64 = 6;
/// Frames summed per log line.
const WINDOW: u64 = 20;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_PROFILE").is_some_and(|v| v == "1"))
}

struct Ring {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    stamps: *const u64,
    next: u32,
    /// Written pairs not read yet: (pair, frame, stage).
    pending: Vec<(u32, u64, String)>,
    /// Per stage: (dispatches, microseconds, most microseconds).
    sums: HashMap<String, (u64, u64, u64)>,
    since: u64,
}

// SAFETY: D3D12 objects are free-threaded; the mapped pointer is only read
// under the mutex.
unsafe impl Send for Ring {}

static RING: Mutex<Option<Ring>> = Mutex::new(None);

fn make() -> Option<Ring> {
    let device = &host()?.device;
    let mut heap = None;
    let mut back: Option<ID3D12Resource> = None;
    let readback = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: u64::from(PAIRS) * 16,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    // SAFETY: plain creation calls; the mapping stays for the run.
    unsafe {
        device
            .CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: PAIRS * 2, NodeMask: 0 },
                &mut heap,
            )
            .ok()?;
        device
            .CreateCommittedResource(&readback, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back)
            .ok()?;
        let back = back?;
        let mut data = std::ptr::null_mut();
        back.Map(0, None, Some(&mut data)).ok()?;
        tracing::info!("structure builder profile on (VICTORY_BVH_PROFILE=1)");
        Some(Ring {
            heap: heap?,
            back,
            stamps: data.cast::<u64>(),
            next: 0,
            pending: Vec::new(),
            sums: HashMap::new(),
            since: crate::frame::current(),
        })
    }
}

/// Before a builder dispatch: the pair it is timed with.
pub(crate) fn begin(list: &ID3D12GraphicsCommandList) -> Option<u32> {
    // Only once the live word is written (after the load), one frame in 4.
    use crate::pipeline::host::{LIVE_ALL_PROFILE, LIVE_BVH_PROFILE, live_flag};
    if !on()
        || !(live_flag(LIVE_BVH_PROFILE) || live_flag(LIVE_ALL_PROFILE))
        || !crate::frame::current().is_multiple_of(4)
    {
        return None;
    }
    let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    if ring.is_none() {
        *ring = make();
    }
    let r = ring.as_mut()?;
    let pair = r.next;
    // A pair still unread is lapped: leave this dispatch untimed.
    if r.pending.iter().any(|(p, ..)| *p == pair) {
        return None;
    }
    r.next = (r.next + 1) % PAIRS;
    // SAFETY: an open list and our heap.
    unsafe { list.EndQuery(&r.heap, D3D12_QUERY_TYPE_TIMESTAMP, pair * 2) };
    Some(pair)
}

/// After it: resolves the pair and sums what has settled.
pub(crate) fn end(list: &ID3D12GraphicsCommandList, pair: Option<u32>, stage: &str) {
    let Some(pair) = pair else { return };
    let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(r) = ring.as_mut() else { return };
    // SAFETY: an open list, our heap and read-back buffer.
    unsafe {
        list.EndQuery(&r.heap, D3D12_QUERY_TYPE_TIMESTAMP, pair * 2 + 1);
        list.ResolveQueryData(&r.heap, D3D12_QUERY_TYPE_TIMESTAMP, pair * 2, 2, &r.back, u64::from(pair) * 16);
    }
    let now = crate::frame::current();
    r.pending.push((pair, now, stage.to_owned()));
    let hz = host().and_then(|h| unsafe { h.queue().GetTimestampFrequency() }.ok()).filter(|&hz| hz != 0);
    let Some(hz) = hz else { return };
    let mut i = 0;
    while i < r.pending.len() {
        if r.pending[i].1 + SETTLE > now {
            i += 1;
            continue;
        }
        let (p, _, stage) = r.pending.swap_remove(i);
        // SAFETY: inside the mapping; the card resolved these frames ago.
        let (a, b) = unsafe { (*r.stamps.add(p as usize * 2), *r.stamps.add(p as usize * 2 + 1)) };
        if b > a {
            let us = (b - a).saturating_mul(1_000_000) / hz;
            // A list never run, or garbage: more than a second is not one dispatch.
            if us < 1_000_000 {
                let e = r.sums.entry(stage).or_insert((0, 0, 0));
                e.0 += 1;
                e.1 += us;
                e.2 = e.2.max(us);
            }
        }
    }
    if now >= r.since + WINDOW {
        // Timed one frame in 4 (`begin`).
        let frames = (now - r.since) as f64 / 4.0;
        r.since = now;
        let mut rows: Vec<_> = std::mem::take(&mut r.sums).into_iter().collect();
        rows.sort_by_key(|row| std::cmp::Reverse((row.1).1));
        let total: u64 = rows.iter().map(|row| (row.1).1).sum();
        let text = rows
            .iter()
            .take(16)
            .map(|(stage, (n, us, most))| {
                format!(
                    "{stage}: {:.2} ms/frame ({:.1}/frame, most {:.2} ms)",
                    *us as f64 / 1000.0 / frames,
                    *n as f64 / frames,
                    *most as f64 / 1000.0
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        tracing::info!(
            stages = rows.len(),
            "profiled GPU time (builder, or all dispatches with allprof) {:.1} ms/frame (VICTORY_BVH_PROFILE=1): {text}",
            total as f64 / 1000.0 / frames
        );
    }
}
