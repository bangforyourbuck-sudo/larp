//! Fork test build (the 1.3.x hitch hunt; never upstream as is): what the
//! hitch watcher in `larp` (`apps/larp/src/hitch.rs`) reads while the title
//! makes no frame. On the paths that run each frame these are plain atomic
//! stores; the watcher reads them from its own thread.
//!
//! - The stages of the title's frame ([`stage`]): the update thread's tick,
//!   its flip of the frame heaps, the render thread's token, the submit
//!   thread's origin event, its submissions and its present, and the
//!   present as the frame meter counts it. Each keeps the times of its last
//!   [`RING`] events.
//! - The pipeline waits of title threads ([`wait_ended`]), the short ones
//!   too: the log says only a wait of 250 ms or more.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{
    AtomicU32, AtomicU64, Ordering::Acquire, Ordering::Relaxed, Ordering::Release,
};
use std::time::Instant;

/// Microseconds since the first call in this process.
pub fn now_us() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

pub(crate) fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

/// A stage of the title's frame, in the order a frame passes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The update thread begins a game tick (`crate::reflex::tick_begin`).
    TickBegin = 0,
    /// The game tick returned.
    TickEnd,
    /// The update thread flips the frame heaps: a frame for the render
    /// thread (`crate::reflex::frame_built`).
    HeapsFlipped,
    /// The render thread posts the frame's token (`crate::reflex::frame_posted`).
    TokenPosted,
    /// The submit thread begins a frame at the origin event (`crate::reflex::submit_begin`).
    SubmitBegin,
    /// The title submits command lists (`crate::queue`'s `execute`).
    Executed,
    /// The submit thread presents (`crate::reflex::present_begin`).
    PresentBegin,
    /// The present returned (`crate::reflex::present_end`).
    PresentEnd,
    /// The frame meter counted the present (`crate::host`'s `Meter`): what
    /// the log's "times between presents" are measured between.
    Counted,
}

pub const STAGES: usize = 9;

/// Every [`Stage`], in order.
pub const ALL_STAGES: [Stage; STAGES] = [
    Stage::TickBegin,
    Stage::TickEnd,
    Stage::HeapsFlipped,
    Stage::TokenPosted,
    Stage::SubmitBegin,
    Stage::Executed,
    Stage::PresentBegin,
    Stage::PresentEnd,
    Stage::Counted,
];

/// What each [`Stage`] is called in the watcher's report.
pub const STAGE_NAMES: [&str; STAGES] = [
    "tick began",
    "tick ended",
    "heaps flipped",
    "token posted",
    "submission began",
    "lists executed",
    "present began",
    "present ended",
    "present counted",
];

/// The events of each stage whose times are kept.
pub const RING: usize = 256;

struct Kept {
    count: AtomicU64,
    thread: AtomicU32,
    at: [AtomicU64; RING],
}

static KEPT_STAGES: [Kept; STAGES] = [const {
    Kept {
        count: AtomicU64::new(0),
        thread: AtomicU32::new(0),
        at: [const { AtomicU64::new(0) }; RING],
    }
}; STAGES];

/// The title's frame reached `stage` on this thread, now. Each stage is
/// reached by one thread at a time.
pub(crate) fn stage(stage: Stage) {
    let kept = &KEPT_STAGES[stage as usize];
    let n = kept.count.load(Relaxed);
    kept.at[n as usize % RING].store(now_us(), Relaxed);
    kept.thread.store(thread_id(), Relaxed);
    kept.count.store(n + 1, Release);
}

/// How many times `stage` was reached, the time of the last ([`now_us`]; 0
/// before the first) and its thread.
pub fn last(stage: Stage) -> (u64, u64, u32) {
    let kept = &KEPT_STAGES[stage as usize];
    let n = kept.count.load(Acquire);
    let at = if n == 0 {
        0
    } else {
        kept.at[(n - 1) as usize % RING].load(Relaxed)
    };
    (n, at, kept.thread.load(Relaxed))
}

/// The times of `stage`'s last events (at most [`RING`]), oldest first,
/// that are at or after `since_us`.
pub fn times(stage: Stage, since_us: u64) -> Vec<u64> {
    let kept = &KEPT_STAGES[stage as usize];
    let n = kept.count.load(Acquire);
    let first = n.saturating_sub(RING as u64);
    (first..n)
        .map(|i| kept.at[i as usize % RING].load(Relaxed))
        .filter(|&at| at >= since_us)
        .collect()
}

/// One pipeline wait of a title thread that took [`KEPT_WAIT_US`] or more.
#[derive(Clone, Debug)]
pub struct Wait {
    /// When it ended ([`now_us`]) and how long it took.
    pub ended_us: u64,
    pub us: u64,
    pub thread: u32,
    /// The waiting thread made it itself (else a worker did).
    pub made_here: bool,
    pub compute: bool,
    /// Made here: from its blob on disk (else compiled), and the driver's
    /// time in the creation call.
    pub from_blob: Option<bool>,
    pub driver_us: u64,
    /// Pipelines being made (queued or under way) when it ended.
    pub being_made: u64,
    pub key: String,
}

/// Waits shorter than this are only counted ([`waits`]).
const KEPT_WAIT_US: u64 = 2_000;
const KEPT_WAITS: usize = 512;

static WAITS: AtomicU64 = AtomicU64::new(0);
static WAITED_US: AtomicU64 = AtomicU64::new(0);
static KEPT: Mutex<VecDeque<Wait>> = Mutex::new(VecDeque::new());

/// A title thread's pipeline wait of `us` microseconds ended
/// (`crate::pipeline::make`'s `wait_for`): counted, and kept if it was long
/// enough to matter.
pub(crate) fn wait_ended(us: u64, wait: impl FnOnce() -> Wait) {
    WAITS.fetch_add(1, Relaxed);
    WAITED_US.fetch_add(us, Relaxed);
    if us < KEPT_WAIT_US {
        return;
    }
    let wait = wait();
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() == KEPT_WAITS {
        kept.pop_front();
    }
    kept.push_back(wait);
}

/// Pipeline waits of title threads so far: how many, and their time (µs).
pub fn waits() -> (u64, u64) {
    (WAITS.load(Relaxed), WAITED_US.load(Relaxed))
}

/// The kept waits ([`KEPT_WAIT_US`] or longer) that ended after `since_us`.
pub fn waits_since(since_us: u64) -> Vec<Wait> {
    let kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    kept.iter()
        .filter(|w| w.ended_us > since_us)
        .cloned()
        .collect()
}

/// The pipeline counters a report gives.
#[derive(Clone, Copy, Debug, Default)]
pub struct Pipelines {
    /// Made by title threads that waited, from their blob: count, driver ms.
    pub from_blob: (u64, f64),
    /// The same, compiled without a blob.
    pub compiled: (u64, f64),
    /// Queued or being made.
    pub waiting: u64,
    /// Being made right now, by workers and title threads.
    pub making: u64,
}

pub fn pipelines() -> Pipelines {
    let (from_blob, compiled) = crate::pipeline::blobs_in_play_counts();
    Pipelines {
        from_blob,
        compiled,
        waiting: crate::pipeline::make_waiting(),
        making: crate::pipeline::make_making_now(),
    }
}

/// Lines of the threads of ours that noted a wait (`crate::stall`), with
/// how long each has waited, and what is being submitted.
pub fn noted_waits() -> Vec<String> {
    crate::stall::noted_lines()
}

/// Moves the clock the wait notes read (`crate::stall`): it is otherwise
/// moved every 100 ms, and a hitch's notes should say their time closer.
pub fn keep_note_clock() {
    crate::stall::tick_coarse();
}

/// What the process and the PC have counted so far: a hitch's report gives
/// the change over the hitch beside the usual change.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counters {
    /// Page faults of the process (soft and hard together).
    pub page_faults: u64,
    /// Working set and private commit of the process, bytes.
    pub working_set: u64,
    pub private: u64,
    /// File and device reads, writes and other calls of the process, and
    /// the bytes read and written.
    pub reads: u64,
    pub writes: u64,
    pub others: u64,
    pub read_bytes: u64,
    pub written_bytes: u64,
    /// The PC's free physical memory and free commit, bytes.
    pub free_ram: u64,
    pub free_commit: u64,
}

pub fn counters() -> Counters {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS,
    };
    let mut all = Counters::default();
    // SAFETY: zeroed counters are valid; each call fills a structure of the
    // size it is told, for this process.
    unsafe {
        let mut memory: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        memory.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut memory, memory.cb) != 0 {
            all.page_faults = u64::from(memory.PageFaultCount);
            all.working_set = memory.WorkingSetSize as u64;
            all.private = memory.PagefileUsage as u64;
        }
        let mut io: IO_COUNTERS = std::mem::zeroed();
        if GetProcessIoCounters(GetCurrentProcess(), &mut io) != 0 {
            all.reads = io.ReadOperationCount;
            all.writes = io.WriteOperationCount;
            all.others = io.OtherOperationCount;
            all.read_bytes = io.ReadTransferCount;
            all.written_bytes = io.WriteTransferCount;
        }
        let mut pc: MEMORYSTATUSEX = std::mem::zeroed();
        pc.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut pc) != 0 {
            all.free_ram = pc.ullAvailPhys;
            all.free_commit = pc.ullAvailPageFile;
        }
    }
    all
}

/// Draws run on the host so far (`crate::draw`): the watcher's measure of
/// whether the title is in its world (thousands a frame) or at a menu.
pub fn draws() -> u64 {
    crate::draw::drawn()
}
