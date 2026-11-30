//! The console's audio decoder (`xapu.dll`): Opus packets in, float PCM out.
//!
//! A title connects once for one kind of processing, gets a block of memory
//! for its packets and output, and then queues per-stream commands
//! (activate, process, reset, deactivate) and dequeues one result per
//! command. By default a worker thread per connection decodes in queue
//! order and a dequeue answers "no result yet" until the oldest command is
//! done; with `VICTORY_APU_ASYNC=0` we decode each command when it is
//! queued, so its result is ready at once. Results always come in command
//! order.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::Layout;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;

use opus_pure::OpusDecoder;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
const QUEUE_FULL: HRESULT = 0x8AC8_1000_u32 as i32;
/// No result yet, which titles poll for.
pub(crate) const PENDING_RESULTS: HRESULT = 0x8AC8_1001_u32 as i32;
const INVALID_COMMAND: HRESULT = 0x8AC8_1002_u32 as i32;
const INVALID_STREAM: HRESULT = 0x8AC8_1003_u32 as i32;
const ALREADY_ACTIVE: HRESULT = 0x8AC8_1005_u32 as i32;
const BAD_PACKET: HRESULT = 0x8AC8_1008_u32 as i32;

/// Processing kinds; only plain decoding is implemented.
const DECODE_OPUS: u32 = 1;

const ACTIVATE: u32 = 1;
const DEACTIVATE: u32 = 2;
const PROCESS: u32 = 3;
const NOTIFY: u32 = 4;
const RESET: u32 = 5;

/// Command option: signal the connection's event when the result is ready.
const SIGNAL: u32 = 1;
/// Connect options.
const DEINTERLEAVED_OUTPUT: u32 = 4;
const RESULT_EVENT: u32 = 8;

/// The longest Opus packet duration at 48 kHz (120 ms).
const MAX_FRAMES: usize = 5760;

#[repr(C)]
pub struct ConnectInput {
    process: u32,
    streams: u32,
    commands_per_stream: u32,
    memory: u32,
    frames_per_output: u32,
    options: u32,
}

#[repr(C)]
pub struct ConnectOutput {
    memory: *mut c_void,
    result_event: HANDLE,
}

/// What every command starts with, and what its result echoes.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct CommandId {
    kind: u32,
    stream: u32,
    sequence: u32,
    options: u32,
    context: u64,
}

#[repr(C, packed)]
struct Activate {
    id: CommandId,
    channels: u32,
    init_length: u32,
    init: *const c_void,
    start_pitch: f32,
    processing_length: u32,
    processing: *mut c_void,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Process {
    id: CommandId,
    pitch_ramp: f32,
    target_pitch: f32,
    first_frame: u32,
    frame_count: u32,
    input_length: u32,
    input: *const u8,
    output_length: u32,
    output: *mut u8,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct ApuResult {
    id: CommandId,
    state: u32,
    state_data: u64,
    usec: u64,
    error: HRESULT,
    frames: u32,
    output_length: u32,
    output: *mut u8,
    pitch: f32,
    input_length: u32,
    input: *const u8,
}

// SAFETY: the raw pointers are title addresses carried through, never
// dereferenced after the result is made.
unsafe impl Send for ApuResult {}

pub struct Connection {
    memory: *mut u8,
    layout: Layout,
    event: HANDLE,
    options: u32,
    per_stream: u32,
    /// Decode on a worker thread (default; `VICTORY_APU_ASYNC=0` decodes inline).
    asynchronous: bool,
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

/// State shared with the worker thread.
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    options: u32,
    event: SendPtr,
    stats: Stats,
}

/// A raw pointer that may cross threads.
#[derive(Clone, Copy)]
struct SendPtr(HANDLE);
// SAFETY: a Win32 event handle (or null); handles are usable from any thread,
// and the worker is joined before the handle is closed.
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

/// One queued command, as the worker will run it.
#[derive(Clone, Copy)]
enum Cmd {
    Activate { channels: u32 },
    Deactivate,
    Reset,
    Notify,
    Process(Process),
}

/// A command waiting for the worker, with the result it fills in.
struct Job {
    cmd: Cmd,
    result: ApuResult,
}
// SAFETY: `Process` carries the title's input and output addresses. By the
// hardware's contract the title leaves that memory alone until it dequeues
// the command's result, and `XApuDisconnect` joins the worker before the
// connection memory is freed, so the worker's accesses are exclusive and in
// bounds. Nothing else in a `Job` is a pointer.
unsafe impl Send for Job {}

struct State {
    streams: Vec<Option<OpusDecoder>>,
    /// Results not yet dequeued, per stream.
    queued: Vec<u32>,
    /// Finished results, in command order, not yet dequeued.
    results: VecDeque<ApuResult>,
    /// Commands the worker has not started (asynchronous mode).
    jobs: VecDeque<Job>,
    /// Commands handed to the worker whose result is not yet in `results`.
    inflight: usize,
    shutdown: bool,
    commands: u32,
    dequeued: u32,
}

/// Counters for the asynchronous mode, logged about once a second.
struct Stats {
    start: Instant,
    last_log_ms: AtomicU64,
    decoded: AtomicU64,
    decode_ns: AtomicU64,
    max_depth: AtomicU64,
    polls_pending: AtomicU64,
}

/// On unless `VICTORY_APU_ASYNC=0`, read once (on by default since
/// 2026-11-30: about +1 FPS, sound fine, no polls left without a result).
fn async_enabled() -> bool {
    static ASYNC: OnceLock<bool> = OnceLock::new();
    *ASYNC.get_or_init(|| std::env::var("VICTORY_APU_ASYNC").as_deref() != Ok("0"))
}

fn lock(c: &Connection) -> std::sync::MutexGuard<'_, State> {
    c.shared.state.lock().unwrap_or_else(|e| e.into_inner())
}

pub extern "system" fn XApuConnect(
    input: *const ConnectInput,
    output: *mut ConnectOutput,
    handle: *mut *mut Connection,
) -> HRESULT {
    connect(input, output, handle, async_enabled())
}

fn connect(
    input: *const ConnectInput,
    output: *mut ConnectOutput,
    handle: *mut *mut Connection,
    asynchronous: bool,
) -> HRESULT {
    if input.is_null() || output.is_null() || handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    let input = unsafe { &*input };
    if !(1..=500).contains(&input.streams)
        || !(1..=16).contains(&input.commands_per_stream)
        || input.memory == 0
    {
        return E_INVALIDARG;
    }
    if input.process != DECODE_OPUS {
        // shortcut: rate conversion (decode-convert, PCM convert) is not
        // implemented; add a resampler if a title connects for it.
        tracing::warn!(
            process = input.process,
            "audio decoder: processing kind not implemented"
        );
        return E_NOTIMPL;
    }
    if input.frames_per_output != 0 {
        return E_INVALIDARG;
    }
    let Ok(layout) = Layout::from_size_align(input.memory as usize, 16) else {
        return E_INVALIDARG;
    };
    // SAFETY: non-zero size.
    let memory = unsafe { std::alloc::alloc_zeroed(layout) };
    if memory.is_null() {
        return E_OUTOFMEMORY;
    }
    let event = if input.options & RESULT_EVENT != 0 {
        // SAFETY: plain auto-reset event, no name.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            // SAFETY: allocated above with `layout`.
            unsafe { std::alloc::dealloc(memory, layout) };
            return E_OUTOFMEMORY;
        }
        event
    } else {
        std::ptr::null_mut()
    };
    let streams = input.streams as usize;
    tracing::info!(
        streams,
        memory = input.memory,
        options = input.options,
        "audio decoder connected"
    );
    let connection = Box::new(Connection {
        memory,
        layout,
        event,
        options: input.options,
        per_stream: input.commands_per_stream,
        asynchronous,
        shared: Arc::new(Shared {
            state: Mutex::new(State {
                streams: (0..streams).map(|_| None).collect(),
                queued: vec![0; streams],
                results: VecDeque::new(),
                jobs: VecDeque::new(),
                inflight: 0,
                shutdown: false,
                commands: 0,
                dequeued: 0,
            }),
            wake: Condvar::new(),
            options: input.options,
            event: SendPtr(event),
            stats: Stats {
                start: Instant::now(),
                last_log_ms: AtomicU64::new(0),
                decoded: AtomicU64::new(0),
                decode_ns: AtomicU64::new(0),
                max_depth: AtomicU64::new(0),
                polls_pending: AtomicU64::new(0),
            },
        }),
        worker: Mutex::new(None),
    });
    // SAFETY: checked non-null.
    unsafe {
        output.write(ConnectOutput {
            memory: memory.cast(),
            result_event: event,
        });
        handle.write(Box::into_raw(connection));
    }
    S_OK
}

pub extern "system" fn XApuDisconnect(handle: *mut Connection) -> HRESULT {
    if handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XApuConnect`; disconnected once.
    let connection = unsafe { Box::from_raw(handle) };
    // Stop the worker first (dropping work it has not started): it may be
    // writing into the connection memory or signalling the event.
    lock(&connection).shutdown = true;
    connection.shared.wake.notify_all();
    let worker = connection
        .worker
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(worker) = worker {
        let _ = worker.join();
    }
    if !connection.event.is_null() {
        // SAFETY: our event.
        unsafe { CloseHandle(connection.event) };
    }
    // SAFETY: allocated in `XApuConnect` with this layout.
    unsafe { std::alloc::dealloc(connection.memory, connection.layout) };
    S_OK
}

pub extern "system" fn XApuEnqueueCommand(
    handle: *mut Connection,
    command: *const CommandId,
    total: *mut u32,
) -> HRESULT {
    if handle.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a connection from `XApuConnect`; every command starts with an id.
    let (connection, id) = unsafe { (&*handle, command.read_unaligned()) };
    let mut state = lock(connection);
    let stream = id.stream as usize;
    if stream >= state.streams.len() {
        return INVALID_STREAM;
    }
    if state.queued[stream] >= connection.per_stream {
        return QUEUE_FULL;
    }
    let result = ApuResult {
        id,
        state: 0,
        state_data: 0,
        usec: 0,
        error: S_OK,
        frames: 0,
        output_length: 0,
        output: std::ptr::null_mut(),
        pitch: 1.0,
        input_length: 0,
        input: std::ptr::null(),
    };
    let cmd = match id.kind {
        // SAFETY: an activate command is this struct.
        ACTIVATE => Cmd::Activate {
            channels: unsafe { command.cast::<Activate>().read_unaligned() }.channels,
        },
        DEACTIVATE => Cmd::Deactivate,
        RESET => Cmd::Reset,
        NOTIFY => Cmd::Notify,
        // SAFETY: a process command is this struct.
        PROCESS => Cmd::Process(unsafe { command.cast::<Process>().read_unaligned() }),
        _ => return INVALID_COMMAND,
    };
    state.queued[stream] += 1;
    state.commands = state.commands.wrapping_add(1);
    if !total.is_null() {
        // SAFETY: optional out parameter.
        unsafe { total.write(state.commands) };
    }
    if connection.asynchronous {
        // The queue is bounded by `streams * commands_per_stream` (the per
        // stream check above), at most 8000 entries, so it never blocks and
        // never needs an inline fallback.
        // Assumption: the title's input and output memory stay untouched
        // until it dequeues this command's result, as with the hardware (the
        // result echoes both pointers so the title can reclaim them then);
        // the packet bytes are therefore read by the worker, not copied.
        state.jobs.push_back(Job { cmd, result });
        state.inflight += 1;
        let depth = (state.jobs.len() + state.inflight) as u64;
        connection.shared.stats.max_depth.fetch_max(depth, Relaxed);
        drop(state);
        connection.shared.wake.notify_one();
        spawn_worker(connection);
        return S_OK;
    }
    let mut result = result;
    let State { streams, .. } = &mut *state;
    execute(streams, connection.options, stream, cmd, &mut result);
    state.results.push_back(result);
    drop(state);
    if id.options & SIGNAL != 0 && !connection.event.is_null() {
        // SAFETY: our event.
        unsafe { SetEvent(connection.event) };
    }
    S_OK
}

/// Starts the connection's worker on the first asynchronous enqueue.
/// One worker per connection keeps every stream's commands in order;
/// per-stream parallelism could come later (a worker per group of streams,
/// with results still released in command order).
fn spawn_worker(connection: &Connection) {
    let mut worker = connection.worker.lock().unwrap_or_else(|e| e.into_inner());
    if worker.is_some() {
        return;
    }
    let shared = connection.shared.clone();
    let streams = lock(connection).streams.len();
    *worker = std::thread::Builder::new()
        .name("victory-apu".into())
        .spawn(move || worker_loop(&shared, streams))
        .map_err(|e| tracing::error!(%e, "audio decoder worker did not start"))
        .ok();
}

fn worker_loop(shared: &Shared, streams: usize) {
    // The decoders belong to this thread alone.
    let mut decoders: Vec<Option<OpusDecoder>> = (0..streams).map(|_| None).collect();
    loop {
        let job = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.shutdown {
                    return;
                }
                if let Some(job) = state.jobs.pop_front() {
                    break job;
                }
                state = shared.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Job { cmd, mut result } = job;
        let started = Instant::now();
        execute(
            &mut decoders,
            shared.options,
            result.id.stream as usize,
            cmd,
            &mut result,
        );
        let ns = started.elapsed().as_nanos() as u64;
        shared.stats.decoded.fetch_add(1, Relaxed);
        shared.stats.decode_ns.fetch_add(ns, Relaxed);
        let signal = result.id.options & SIGNAL != 0;
        {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.results.push_back(result);
            state.inflight -= 1;
        }
        if signal && !shared.event.0.is_null() {
            // SAFETY: the connection's event, closed only after this thread is joined.
            unsafe { SetEvent(shared.event.0) };
        }
    }
}

/// Runs one command against the stream decoders.
fn execute(
    streams: &mut [Option<OpusDecoder>],
    options: u32,
    stream: usize,
    cmd: Cmd,
    result: &mut ApuResult,
) {
    let decoder = &mut streams[stream];
    match cmd {
        Cmd::Activate { channels } => {
            tracing::debug!(stream, channels, "Opus stream activated");
            result.error = if decoder.is_some() {
                ALREADY_ACTIVE
            } else if !(1..=2).contains(&channels) {
                E_INVALIDARG
            } else {
                match OpusDecoder::new(48_000, channels as usize) {
                    Ok(d) => {
                        *decoder = Some(d);
                        S_OK
                    }
                    Err(_) => E_INVALIDARG,
                }
            };
        }
        Cmd::Deactivate => *decoder = None,
        Cmd::Reset => {
            if let Some(d) = decoder {
                let _ = d.reset_state();
            }
        }
        Cmd::Notify => {}
        Cmd::Process(command) => match decoder {
            Some(d) => process(d, options, &command, result),
            None => result.error = INVALID_STREAM,
        },
    }
}

/// Decodes one packet into the command's output buffer, keeping the frames
/// from `first_frame` on, at most `frame_count` of them.
fn process(decoder: &mut OpusDecoder, options: u32, command: &Process, result: &mut ApuResult) {
    let channels = decoder.channels();
    let (input, input_length) = (command.input, command.input_length);
    let (output, output_length) = (command.output, command.output_length);
    result.input = input;
    result.input_length = input_length;
    result.output = output;
    if input.is_null() || output.is_null() || input_length == 0 {
        result.error = E_INVALIDARG;
        return;
    }
    // SAFETY: the title's packet in its connection memory.
    let packet = unsafe { std::slice::from_raw_parts(input, input_length as usize) };
    let mut pcm = vec![0f32; MAX_FRAMES * channels];
    // `VICTORY_APU_SILENT=1` (a diagnostic): no decoding, silence of the
    // packet's length, to see whether the decoding thread holds the frame.
    static SILENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let silent = *SILENT.get_or_init(|| std::env::var("VICTORY_APU_SILENT").as_deref() == Ok("1"));
    let decoded = if silent {
        opus_pure::packet::samples(packet, 48_000).map(|n| n.min(MAX_FRAMES))
    } else {
        decoder.decode(packet, MAX_FRAMES, &mut pcm)
    };
    let decoded = match decoded {
        Ok(n) => n,
        Err(_) => {
            result.error = BAD_PACKET;
            return;
        }
    };
    let first = (command.first_frame as usize).min(decoded);
    let frames = (decoded - first)
        .min(command.frame_count as usize)
        .min(output_length as usize / (4 * channels));
    let kept = &pcm[first * channels..(first + frames) * channels];
    let bytes = frames * channels * 4;
    if bytes > 0 {
        // SAFETY: `output` is non-null and holds at least `bytes <= output_length` bytes;
        // writing raw bytes avoids requiring 4-byte alignment on the title's `*mut u8`.
        let out = unsafe { std::slice::from_raw_parts_mut(output, bytes) };
        if options & DEINTERLEAVED_OUTPUT != 0 && channels == 2 {
            let (left, right) = out.split_at_mut(frames * 4);
            let (left, _) = left.as_chunks_mut::<4>();
            let (right, _) = right.as_chunks_mut::<4>();
            for (i, frame) in kept.as_chunks::<2>().0.iter().enumerate() {
                left[i] = frame[0].to_le_bytes();
                right[i] = frame[1].to_le_bytes();
            }
        } else {
            for (dst, &sample) in out.as_chunks_mut::<4>().0.iter_mut().zip(kept) {
                *dst = sample.to_le_bytes();
            }
        }
    }
    result.frames = frames as u32;
    result.output_length = bytes as u32;
}

pub extern "system" fn XApuDequeueResult(handle: *mut Connection, out: *mut ApuResult) -> HRESULT {
    if handle.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a connection from `XApuConnect`.
    let connection = unsafe { &*handle };
    let mut state = lock(connection);
    let Some(result) = state.results.pop_front() else {
        // Results come out in command order, so while the oldest command is
        // still being decoded the answer is "no result yet", never a later one.
        if state.inflight > 0 {
            connection.shared.stats.polls_pending.fetch_add(1, Relaxed);
        }
        drop(state);
        log_stats(connection);
        return PENDING_RESULTS;
    };
    let stream = result.id.stream as usize;
    state.queued[stream] -= 1;
    state.dequeued = state.dequeued.wrapping_add(1);
    // SAFETY: the title passes room for one result.
    unsafe { out.write_unaligned(result) };
    drop(state);
    log_stats(connection);
    S_OK
}

/// Logs and resets the asynchronous counters when a second has passed.
fn log_stats(connection: &Connection) {
    if !connection.asynchronous {
        return;
    }
    let stats = &connection.shared.stats;
    let now = stats.start.elapsed().as_millis() as u64;
    let last = stats.last_log_ms.load(Relaxed);
    if now < last + 1000
        || stats
            .last_log_ms
            .compare_exchange(last, now, Relaxed, Relaxed)
            .is_err()
    {
        return;
    }
    let decoded = stats.decoded.swap(0, Relaxed);
    let ns = stats.decode_ns.swap(0, Relaxed);
    tracing::info!(
        "apu async: decoded={decoded} max_queue_depth={} polls_no_result={} avg_decode_us={}",
        stats.max_depth.swap(0, Relaxed),
        stats.polls_pending.swap(0, Relaxed),
        ns / 1000 / decoded.max(1)
    );
}

pub extern "system" fn XApuGetResultCount(handle: *mut Connection, total: *mut u32) -> u32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: a connection from `XApuConnect`.
    let state = lock(unsafe { &*handle });
    if !total.is_null() {
        // SAFETY: optional out parameter.
        unsafe { total.write(state.dequeued) };
    }
    state.results.len() as u32
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "apu",
        dlls: &["xapu.dll"],
        exports: vec![
            hle_export!(XApuConnect),
            hle_export!(XApuDisconnect),
            hle_export!(XApuEnqueueCommand),
            hle_export!(XApuDequeueResult),
            hle_export!(XApuGetResultCount),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus_pure::{Application, OpusEncoder};

    fn id(kind: u32, stream: u32) -> CommandId {
        CommandId {
            kind,
            stream,
            sequence: 7,
            options: 0,
            context: 0x1234,
        }
    }

    #[test]
    fn decodes_opus_as_the_title_drives_it() {
        assert_eq!(size_of::<ApuResult>(), 0x50);
        // 256 mono/stereo streams, two commands each, as the title connects.
        let input = ConnectInput {
            process: DECODE_OPUS,
            streams: 256,
            commands_per_stream: 2,
            memory: 0x10_4000,
            frames_per_output: 0,
            options: 1,
        };
        let mut output = ConnectOutput {
            memory: std::ptr::null_mut(),
            result_event: std::ptr::null_mut(),
        };
        let mut handle = std::ptr::null_mut();
        assert_eq!(XApuConnect(&input, &mut output, &mut handle), S_OK);
        let base = output.memory.cast::<u8>();

        let activate = Activate {
            id: id(ACTIVATE, 3),
            channels: 2,
            init_length: 0,
            init: std::ptr::null(),
            start_pitch: 1.0,
            processing_length: 0,
            processing: std::ptr::null_mut(),
        };
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const activate).cast(), std::ptr::null_mut()),
            S_OK
        );

        // A 20 ms stereo packet of a 440 Hz tone.
        let tone: Vec<f32> = (0..960 * 2)
            .map(|i| ((i / 2) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5)
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();
        // SAFETY: inside the connection memory.
        unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };
        let process = Process {
            id: id(PROCESS, 3),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: n as u32,
            input: base,
            output_length: 0xf00 * 2,
            output: base.wrapping_add(0x14000),
        };
        let mut total = 0;
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const process).cast(), &mut total),
            S_OK
        );
        assert_eq!(total, 2);
        // Two results queued for stream 3: its queue is full.
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const process).cast(), &mut total),
            QUEUE_FULL
        );
        assert_eq!(XApuGetResultCount(handle, std::ptr::null_mut()), 2);

        let mut result = std::mem::MaybeUninit::<ApuResult>::zeroed();
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let first = unsafe { result.assume_init() };
        let (kind, error, context) = (first.id.kind, first.error, first.id.context);
        assert_eq!((kind, error, context), (ACTIVATE, S_OK, 0x1234));
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let decoded = unsafe { result.assume_init() };
        let (kind, error, frames, length) = (
            decoded.id.kind,
            decoded.error,
            decoded.frames,
            decoded.output_length,
        );
        assert_eq!((kind, error, frames, length), (PROCESS, S_OK, 960, 960 * 8));
        // SAFETY: the decoder wrote 960 stereo frames there.
        let pcm =
            unsafe { std::slice::from_raw_parts(base.wrapping_add(0x14000).cast::<f32>(), 1920) };
        let energy: f32 = pcm.iter().map(|s| s * s).sum::<f32>() / 1920.0;
        assert!(energy > 0.01, "decoded a tone, energy {energy}");
        assert_eq!(
            XApuDequeueResult(handle, result.as_mut_ptr()),
            PENDING_RESULTS
        );
        let mut dequeued = 0;
        assert_eq!(XApuGetResultCount(handle, &mut dequeued), 0);
        assert_eq!(dequeued, 2);

        // A process on a stream that was never activated fails in its result.
        let mut stray = process;
        stray.id.stream = 4;
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const stray).cast(), &mut total),
            S_OK
        );
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let error = unsafe { result.assume_init() }.error;
        assert_eq!(error, INVALID_STREAM);
        assert_eq!(XApuDisconnect(handle), S_OK);
    }

    /// Runs a fixed command sequence and returns every result's header and the
    /// output bytes, polling until each result is ready.
    fn run_flow(asynchronous: bool) -> Vec<(u32, u32, HRESULT, u32, u32, Vec<u8>)> {
        let tone: Vec<f32> = (0..960 * 2)
            .map(|i| ((i / 2) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5)
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();
        let input = ConnectInput {
            process: DECODE_OPUS,
            streams: 4,
            commands_per_stream: 16,
            memory: 0x10_0000,
            frames_per_output: 0,
            options: 1,
        };
        let mut output = ConnectOutput {
            memory: std::ptr::null_mut(),
            result_event: std::ptr::null_mut(),
        };
        let mut handle = std::ptr::null_mut();
        assert_eq!(
            connect(&input, &mut output, &mut handle, asynchronous),
            S_OK
        );
        let base = output.memory.cast::<u8>();
        // SAFETY: inside the connection memory.
        unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };
        let enqueue = |c: *const CommandId| {
            assert_eq!(XApuEnqueueCommand(handle, c, std::ptr::null_mut()), S_OK)
        };
        let activate = Activate {
            id: id(ACTIVATE, 1),
            channels: 2,
            init_length: 0,
            init: std::ptr::null(),
            start_pitch: 1.0,
            processing_length: 0,
            processing: std::ptr::null_mut(),
        };
        enqueue((&raw const activate).cast());
        let mut count = 1;
        for k in 0..10u32 {
            let mut p = Process {
                id: id(PROCESS, 1),
                pitch_ramp: 0.0,
                target_pitch: 1.0,
                first_frame: 0,
                frame_count: 960,
                input_length: n as u32,
                input: base,
                output_length: 960 * 8,
                output: base.wrapping_add(0x1000 + 0x2000 * k as usize),
            };
            p.id.sequence = k;
            enqueue((&raw const p).cast());
            count += 1;
        }
        let reset = id(RESET, 1);
        enqueue(&reset);
        let deactivate = id(DEACTIVATE, 1);
        enqueue(&deactivate);
        count += 2;
        let mut got = Vec::new();
        let mut seen_kinds = Vec::new();
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while got.len() < count {
            assert!(Instant::now() < deadline, "results did not arrive");
            let mut r = std::mem::MaybeUninit::<ApuResult>::zeroed();
            match XApuDequeueResult(handle, r.as_mut_ptr()) {
                S_OK => {
                    // SAFETY: written by `XApuDequeueResult`.
                    let r = unsafe { r.assume_init() };
                    let (kind, seq, err, frames, len) =
                        (r.id.kind, r.id.sequence, r.error, r.frames, r.output_length);
                    seen_kinds.push(kind);
                    let out = if len > 0 {
                        // SAFETY: the decoder wrote `len` bytes there.
                        unsafe { std::slice::from_raw_parts(r.output, len as usize) }.to_vec()
                    } else {
                        Vec::new()
                    };
                    got.push((kind, seq, err, frames, len, out));
                }
                PENDING_RESULTS => std::thread::yield_now(),
                other => panic!("dequeue failed: {other:#x}"),
            }
        }
        assert_eq!(seen_kinds[0], ACTIVATE);
        assert_eq!(*seen_kinds.last().unwrap(), DEACTIVATE);
        assert_eq!(XApuDisconnect(handle), S_OK);
        got
    }

    #[test]
    fn asynchronous_decoding_matches_inline_and_keeps_order() {
        let inline = run_flow(false);
        let worker = run_flow(true);
        assert_eq!(inline.len(), 13);
        let sequences: Vec<u32> = worker[1..11].iter().map(|r| r.1).collect();
        assert_eq!(sequences, (0..10).collect::<Vec<u32>>());
        assert!(worker[1].5.iter().any(|&b| b != 0), "decoded a tone");
        assert_eq!(inline, worker);
    }

    #[test]
    fn decodes_into_unaligned_output_interleaved_and_deinterleaved() {
        let tone: Vec<f32> = (0..960 * 2)
            .map(|i| {
                let phase = (i / 2) as f32 * std::f32::consts::TAU / 48_000.0;
                if i % 2 == 0 {
                    (phase * 440.0).sin() * 0.5
                } else {
                    (phase * 880.0).sin() * 0.25
                }
            })
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();

        for (options, deinterleaved) in [(0u32, false), (DEINTERLEAVED_OUTPUT, true)] {
            let input = ConnectInput {
                process: DECODE_OPUS,
                streams: 4,
                commands_per_stream: 4,
                memory: 0x4_0000,
                frames_per_output: 0,
                options,
            };
            let mut output = ConnectOutput {
                memory: std::ptr::null_mut(),
                result_event: std::ptr::null_mut(),
            };
            let mut handle = std::ptr::null_mut();
            assert_eq!(XApuConnect(&input, &mut output, &mut handle), S_OK);
            let base = output.memory.cast::<u8>();

            // Invalid channel counts fail cleanly without activating the stream.
            for bad_channels in [0u32, 3, u32::MAX] {
                let bad = Activate {
                    id: id(ACTIVATE, 0),
                    channels: bad_channels,
                    init_length: 0,
                    init: std::ptr::null(),
                    start_pitch: 1.0,
                    processing_length: 0,
                    processing: std::ptr::null_mut(),
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const bad).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let err = unsafe { res.assume_init() }.error;
                assert_eq!(err, E_INVALIDARG, "channels={bad_channels}");
            }

            // Activate two identical stereo decoders so aligned and unaligned outputs match bit-for-bit.
            for stream in [0u32, 1] {
                let activate = Activate {
                    id: id(ACTIVATE, stream),
                    channels: 2,
                    init_length: 0,
                    init: std::ptr::null(),
                    start_pitch: 1.0,
                    processing_length: 0,
                    processing: std::ptr::null_mut(),
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const activate).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let err = unsafe { res.assume_init() }.error;
                assert_eq!(err, S_OK);
            }

            // SAFETY: inside the connection memory.
            unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };
            let aligned_out = base.wrapping_add(0x10000);
            let unaligned_out = base.wrapping_add(0x20001); // 1 mod 4: misaligned for f32

            for (stream, out_ptr, frame_count) in [
                (0u32, aligned_out, 960u32),
                (1u32, unaligned_out, 960u32),
                (1u32, base.wrapping_add(0x30003), 0u32), // zero frames at misaligned ptr
            ] {
                let proc_cmd = Process {
                    id: id(PROCESS, stream),
                    pitch_ramp: 0.0,
                    target_pitch: 1.0,
                    first_frame: 0,
                    frame_count,
                    input_length: n as u32,
                    input: base,
                    output_length: 960 * 8,
                    output: out_ptr,
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const proc_cmd).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let decoded = unsafe { res.assume_init() };
                let (err, frames, len) = (decoded.error, decoded.frames, decoded.output_length);
                assert_eq!((err, frames, len), (S_OK, frame_count, frame_count * 8));
            }

            // SAFETY: both output regions are inside connection memory and hold 960 * 8 bytes.
            let (aligned_bytes, unaligned_bytes) = unsafe {
                (
                    std::slice::from_raw_parts(aligned_out, 960 * 8),
                    std::slice::from_raw_parts(unaligned_out, 960 * 8),
                )
            };
            assert_eq!(
                unaligned_bytes, aligned_bytes,
                "unaligned output must match aligned output (deinterleaved={deinterleaved})"
            );
            let samples: Vec<f32> = unaligned_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            let energy: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
            assert!(
                energy > 0.01,
                "expected decoded tone (deinterleaved={deinterleaved}), energy={energy}"
            );
            assert_eq!(XApuDisconnect(handle), S_OK);
        }
    }
}
