//! Reflex (NVIDIA's low latency mode): the driver holds the title's update
//! thread at the start of a game tick until the card can take the frame that
//! tick makes, so the frame's input is read as late as it can be and no
//! frame waits in the queue behind another.
//!
//! The driver needs two things from an application: a call in which it may
//! sleep, just before a frame's simulation reads its input, and markers that
//! say where a frame's simulation, its submission and its present begin and
//! end, each with the frame's number. The title has neither (a console has
//! no such driver), so the layer gives both from what it knows of the
//! title's frame:
//!
//! - The sleep and the simulation's markers stand around the title's
//!   in-game tick (`larp_game::hooks::Hooks::ingame_tick`), on its update
//!   thread: the tick runs the job graph that reads the pads, updates the
//!   game, then waits for the render thread and builds the frame's draws.
//! - The submission begins where the title's submit thread begins a frame
//!   (the origin event, [`crate::frame`]) and ends at its present; the
//!   present's markers stand around the layer's present of it. With frame
//!   generation that is where the frame is handed over: the driver puts the
//!   number on the swap chain's next present, whichever picture that shows.
//!
//! A frame's number is given at its tick and has to stand on its present,
//! which another thread makes a tick or two later. It goes there with the
//! frame, by the three places where the title hands a frame on:
//!
//! - The update thread flips the frame heaps once in the tick, when the
//!   render thread has finished the frame before and before it is let into
//!   this one ([`frame_built`]): the tick's number waits there for the
//!   render thread. A number still waiting from an earlier flip is of a
//!   frame the render thread never began.
//! - The render thread begins a frame by posting its token item to the
//!   submit thread ([`frame_posted`], `Hooks::post_frame_token`): the
//!   number joins a queue in the items' order, or with no number waiting
//!   (a frame no tick built: the loading screen) a new one does.
//! - The submit thread runs that item as the origin event and takes the
//!   queue's oldest number; the present that follows carries it.
//!
//! A tick that builds no frame (a change of the game's state) marks a
//! simulation whose number no present takes.
//!
//! The calls are NVAPI's (`nvapi64.dll`): the driver's own on Windows, and
//! under Proton dxvk-nvapi's, which hands them to vkd3d-proton's low latency
//! device (`VK_NV_low_latency2`). dxvk-nvapi numbers the frames anew in the
//! order it first sees each; vkd3d-proton takes the number 0 as none,
//! expects the presents' numbers to rise, and gives each submission the
//! lowest number of a simulation start above the last present's end. Numbers
//! from one counter, first marked at their ticks and presented in the ticks'
//! order, meet all of it; where frames of ticks and frames of none mix (into
//! and out of the loading screen) a present can come out of order, and
//! vkd3d-proton then leaves it without a number.
//!
//! The mode is asked for ([`set`]: off, on, or on with boost, which also
//! holds the card at its highest clock whatever the load) by the layer's
//! settings, at the start and from its menu while the title runs. What is
//! asked for is given to the driver by the title's thread that next comes
//! to a tick, an origin event or a present, so NVAPI is first called where
//! the host device is sure to be there, and is not loaded at all while the
//! mode stays off.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use windows::core::Interface;

/// NVAPI's functions, by their numbers for `nvapi_QueryInterface`.
const INITIALIZE: u32 = 0x0150_E828;
const SET_SLEEP_MODE: u32 = 0xAC1C_A9E0;
const SLEEP: u32 = 0x852C_D1D2;
const SET_LATENCY_MARKER: u32 = 0xD998_4C05;
const GET_LATENCY: u32 = 0x1A58_7F9C;

/// `NV_SET_SLEEP_MODE_PARAMS_V1`.
#[repr(C)]
struct SleepMode {
    version: u32,
    low_latency: u8,
    boost: u8,
    /// The shortest frame the driver's sleep allows, 0 for no limit.
    minimum_interval_us: u32,
    use_markers: u8,
    use_min_queue_time: u8,
    reserved: [u8; 30],
}

/// `NV_LATENCY_MARKER_PARAMS_V1`.
#[repr(C)]
struct Marker {
    version: u32,
    frame: u64,
    kind: u32,
    reserved0: u64,
    reserved: [u8; 56],
}

/// One frame of `NV_LATENCY_RESULT_PARAMS_V1`: when the driver saw each of
/// the frame's markers and its own steps, in microseconds of one clock (0
/// for one it did not see).
#[derive(Clone, Copy)]
#[repr(C)]
struct FrameReport {
    frame: u64,
    input_sample: u64,
    sim_start: u64,
    sim_end: u64,
    submit_start: u64,
    submit_end: u64,
    present_start: u64,
    present_end: u64,
    driver_start: u64,
    driver_end: u64,
    os_queue_start: u64,
    os_queue_end: u64,
    gpu_start: u64,
    gpu_end: u64,
    /// The card's time between its start and end of the frame, without
    /// the idle time between.
    gpu_active_us: u32,
    /// From the previous frame's end on the card to this one's.
    gpu_frame_us: u32,
    camera_constructed: u64,
    cross_adapter_copy_us: u32,
    ai_frame_us: u32,
    reserved: [u8; 104],
}

/// `NV_LATENCY_RESULT_PARAMS_V1`: the last 64 frames the card finished,
/// oldest first (all zero until the driver has enough of them).
#[repr(C)]
struct LatencyResult {
    version: u32,
    reports: [FrameReport; 64],
    reserved: [u8; 32],
}

const _: () = assert!(size_of::<SleepMode>() == 44 && size_of::<Marker>() == 88);
const _: () = assert!(size_of::<FrameReport>() == 240 && size_of::<LatencyResult>() == 15400);
const _: () = assert!(
    std::mem::offset_of!(FrameReport, gpu_active_us) == 112
        && std::mem::offset_of!(FrameReport, camera_constructed) == 120
        && std::mem::offset_of!(FrameReport, reserved) == 136
        && std::mem::offset_of!(LatencyResult, reports) == 8
);

/// A structure's version word: its size, and version 1 above it.
const fn version<T>() -> u32 {
    size_of::<T>() as u32 | 1 << 16
}

/// `NV_LATENCY_MARKER_TYPE`.
#[derive(Clone, Copy)]
#[repr(u32)]
enum Kind {
    SimulationStart = 0,
    SimulationEnd = 1,
    SubmitStart = 2,
    SubmitEnd = 3,
    PresentStart = 4,
    PresentEnd = 5,
}

struct Api {
    /// Through Streamline (`crate::slfg`, whose frame generation needs its
    /// Reflex): the NVAPI fields are not used.
    streamline: bool,
    /// The host device (it lives as long as the process), as NVAPI takes it.
    device: usize,
    set_sleep_mode: unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32,
    sleep: unsafe extern "C" fn(*mut c_void) -> i32,
    marker: unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32,
    /// `NvAPI_D3D_GetLatency`, where the driver has it (not through
    /// Streamline).
    get_latency: Option<unsafe extern "C" fn(*mut c_void, *mut LatencyResult) -> i32>,
}

/// What the driver's low latency mode is asked to be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Mode {
    Off = 0,
    On = 1,
    /// On, and the card held at its highest clock.
    Boost = 2,
}

/// NVAPI's calls, or why there are none; looked for when the mode is first
/// asked to be on.
static API: OnceLock<Result<Api, String>> = OnceLock::new();
/// The mode asked for, the one last given to the driver (`NONE` before the
/// first), and whether the driver has the mode on.
static WANTED: AtomicU8 = AtomicU8::new(Mode::On as u8);
static GIVEN: AtomicU8 = AtomicU8::new(NONE);
static ACTIVE: AtomicBool = AtomicBool::new(false);
const NONE: u8 = u8::MAX;

/// Asks for `mode`, from any thread at any time.
pub fn set(mode: Mode) {
    WANTED.store(mode as u8, Relaxed);
}

/// For the settings menu: how the mode stands now.
pub fn status() -> String {
    let wanted = wanted_now();
    if GIVEN.load(Relaxed) != wanted {
        return larp_core::i18n::text("status.reflex_next_frame").to_owned();
    }
    match API.get() {
        Some(Err(why)) if wanted != Mode::Off as u8 => larp_core::i18n::format("status.not_there", &[why]),
        _ if wanted != Mode::Off as u8 && !ACTIVE.load(Relaxed) => {
            larp_core::i18n::text("status.reflex_refused").to_owned()
        }
        _ => String::new(),
    }
}

/// The calls while the mode is on. A change of what is asked for is given
/// to the driver first.
/// The mode asked for; at least on while Streamline generates frames,
/// which needs Reflex.
fn wanted_now() -> u8 {
    let wanted = WANTED.load(Relaxed);
    if wanted == Mode::Off as u8 && crate::slfg::live() && crate::dlssfg::asked_count() != 0 { Mode::On as u8 } else { wanted }
}

fn api() -> Option<&'static Api> {
    let wanted = wanted_now();
    if GIVEN.load(Relaxed) != wanted {
        give(wanted);
    }
    if ACTIVE.load(Relaxed) { API.get()?.as_ref().ok() } else { None }
}

/// Gives the mode asked for to the driver: one thread at a time.
#[cold]
fn give(wanted: u8) {
    static GIVING: Mutex<()> = Mutex::new(());
    let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
    if GIVEN.load(Relaxed) == wanted {
        return;
    }
    let on = wanted != Mode::Off as u8;
    // Off with NVAPI never loaded: nothing to tell the driver.
    let api = if on { Some(API.get_or_init(load)) } else { API.get() };
    let active = match api {
        None => false,
        Some(Err(why)) => {
            if on {
                tracing::info!("Reflex: not available: {why}");
            }
            false
        }
        Some(Ok(api)) => {
            let boost = wanted == Mode::Boost as u8;
            let variant = variant();
            let mut mode = SleepMode {
                version: version::<SleepMode>(),
                low_latency: u8::from(on),
                boost: u8::from(boost),
                minimum_interval_us: 0,
                use_markers: u8::from(!matches!(variant, Variant::NoMarkers | Variant::AtFlip)),
                use_min_queue_time: u8::from(variant == Variant::MinQueue),
                reserved: [0; 30],
            };
            // SAFETY: the host device and a structure of the version it
            // names. The mode is the device's: a swap chain made later
            // takes it.
            let status = if api.streamline {
                crate::slfg::reflex_set(u32::from(on) + u32::from(boost))
            } else {
                unsafe { (api.set_sleep_mode)(api.device as *mut c_void, &mut mode) }
            };
            if status != 0 {
                tracing::warn!(status, "Reflex: NvAPI_D3D_SetSleepMode refused the low latency mode (status -3: the driver has none)");
                false
            } else if on {
                tracing::info!(
                    boost,
                    streamline = api.streamline,
                    variant = variant.name(),
                    use_markers = mode.use_markers,
                    use_min_queue_time = mode.use_min_queue_time,
                    "Reflex: low latency mode on; the update thread sleeps before each game tick for as long as the driver says"
                );
                true
            } else {
                tracing::info!("Reflex: low latency mode off");
                false
            }
        }
    };
    ACTIVE.store(active, Relaxed);
    GIVEN.store(wanted, Relaxed);
}

fn load() -> Result<Api, String> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let host = crate::host::host().ok_or("no host device")?;
    if crate::slfg::reflex_ready() {
        unsafe extern "C" fn unused_mode(_: *mut c_void, _: *mut SleepMode) -> i32 {
            -1
        }
        unsafe extern "C" fn unused_sleep(_: *mut c_void) -> i32 {
            -1
        }
        unsafe extern "C" fn unused_marker(_: *mut c_void, _: *mut Marker) -> i32 {
            -1
        }
        tracing::info!("Reflex: through Streamline (its frame generation needs Streamline's Reflex and PCL markers)");
        return Ok(Api {
            streamline: true,
            device: 0,
            set_sleep_mode: unused_mode,
            sleep: unused_sleep,
            marker: unused_marker,
            get_latency: None,
        });
    }
    let name: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
    // SAFETY: a terminated name.
    let module = unsafe { LoadLibraryW(name.as_ptr()) };
    if module.is_null() {
        return Err("no nvapi64.dll: the card's driver is not NVIDIA's".into());
    }
    // SAFETY: a loaded module and a terminated name.
    let query = unsafe { GetProcAddress(module, c"nvapi_QueryInterface".as_ptr().cast()) }
        .ok_or("nvapi64.dll has no nvapi_QueryInterface")?;
    // SAFETY: NVAPI's one export, which takes a function's number and
    // returns the function or null.
    let query: unsafe extern "C" fn(u32) -> *mut c_void = unsafe { std::mem::transmute(query) };
    let find = |id: u32, name: &str| {
        // SAFETY: as above.
        let f = unsafe { query(id) };
        if f.is_null() { Err(format!("NVAPI has no {name}")) } else { Ok(f) }
    };
    // SAFETY: each is NVAPI's function of that number, with its signature
    // from NVAPI's header.
    let (initialize, set_sleep_mode, sleep, marker) = unsafe {
        (
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(find(INITIALIZE, "NvAPI_Initialize")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32>(find(
                SET_SLEEP_MODE,
                "NvAPI_D3D_SetSleepMode",
            )?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> i32>(find(SLEEP, "NvAPI_D3D_Sleep")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32>(find(
                SET_LATENCY_MARKER,
                "NvAPI_D3D_SetLatencyMarker",
            )?),
        )
    };
    // SAFETY: as above; the driver's latency report is only read, so a
    // driver without it loses that alone.
    let get_latency = find(GET_LATENCY, "NvAPI_D3D_GetLatency")
        .ok()
        .map(|f| unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut LatencyResult) -> i32>(f) });
    // SAFETY: NVAPI's initialisation, which takes nothing.
    let status = unsafe { initialize() };
    if status != 0 {
        return Err(format!("NvAPI_Initialize: status {status}"));
    }
    Ok(Api { streamline: false, device: host.device.as_raw() as usize, set_sleep_mode, sleep, marker, get_latency })
}

/// The counter the frames' numbers come from (the first is 1).
static LAST: AtomicU64 = AtomicU64::new(0);

fn number() -> u64 {
    LAST.fetch_add(1, Relaxed) + 1
}

/// The frame of the tick being run (only the update thread ticks), and the
/// last one whose heaps flipped.
static TICK: AtomicU64 = AtomicU64::new(0);
static FLIPPED: AtomicU64 = AtomicU64::new(0);

/// The frame the update thread has built and the render thread has not
/// begun, 0 for none.
static BUILT: AtomicU64 = AtomicU64::new(0);

/// A frame's number, and whether a tick gave it.
type Frame = (u64, bool);

/// Frames whose token item the render thread has posted and the submit
/// thread has not run, oldest first, and the frame the submit thread is in.
#[derive(Default)]
struct Submitting {
    posted: VecDeque<Frame>,
    current: Option<Frame>,
}

/// The render thread ends a frame only when the submit thread has made the
/// present before last (one present is in flight), so more posted frames
/// than this are of items that did not come to the origin event.
const POSTED: usize = 4;

fn submitting() -> std::sync::MutexGuard<'static, Submitting> {
    static SUBMITTING: OnceLock<Mutex<Submitting>> = OnceLock::new();
    SUBMITTING.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

/// Since the last line: sleeps, their microseconds and the longest; presents
/// that carried a tick's number and those that carried their own; built
/// frames the render thread did not begin and posted ones the submit thread
/// did not; calls NVAPI refused.
static SLEEPS: AtomicU64 = AtomicU64::new(0);
static SLEPT_US: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);
static OF_A_TICK: AtomicU64 = AtomicU64::new(0);
static OF_THEIR_OWN: AtomicU64 = AtomicU64::new(0);
static NOT_BEGUN: AtomicU64 = AtomicU64::new(0);
static NOT_RUN: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
/// Game ticks since the last line (none outside the game's world).
static TICKS: AtomicU64 = AtomicU64::new(0);

fn mark(api: &Api, frame: u64, kind: Kind) {
    if api.streamline {
        if crate::slfg::pcl_marker(frame, kind as u32) != 0 {
            REFUSED.fetch_add(1, Relaxed);
        }
        return;
    }
    let mut marker = Marker { version: version::<Marker>(), frame, kind: kind as u32, reserved0: 0, reserved: [0; 56] };
    // SAFETY: the host device and a structure of the version it names.
    if unsafe { (api.marker)(api.device as *mut c_void, &mut marker) } != 0 {
        REFUSED.fetch_add(1, Relaxed);
    }
}

fn parse_sleep_enabled(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// Whether [`tick_begin`] invokes the driver's pre-tick sleep (`LARP_REFLEX_SLEEP`,
/// default `1`). Setting `LARP_REFLEX_SLEEP=0` keeps Reflex initialized and all
/// Streamline PCL frame markers active (required by DLSS Frame Generation) while
/// allowing one queued frame ahead so copy-queue work can overlap with graphics
/// work instead of waiting behind the pre-tick sleep.
fn sleep_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_sleep_enabled(std::env::var("LARP_REFLEX_SLEEP").ok().as_deref());
        if !on {
            tracing::info!(
                "Reflex: pre-tick CPU sleep disabled (LARP_REFLEX_SLEEP=0); Streamline Reflex & PCL markers remain active for frame generation"
            );
        }
        on
    })
}

/// The title's update thread is about to run a game tick: the driver's
/// sleep, then the simulation of a new frame begins.
pub fn tick_begin() {
    let Some(api) = api() else { return };
    let frame = number();
    TICKS.fetch_add(1, Relaxed);
    let variant = variant();
    UPDATE_THREAD.store(thread(), Relaxed);
    note(frame, At::Tick);
    if sleep_enabled() && !matches!(variant, Variant::NoSleep | Variant::GateOnly | Variant::AtFlip) {
        let _zone = larp_tracy::zone!("Reflex: the driver's sleep before the game tick");
        driver_sleep(api, frame);
        note(frame, At::Slept);
    }
    if matches!(variant, Variant::Gate | Variant::GateOnly) {
        gate();
    }
    TICK.store(frame, Relaxed);
    note(frame, At::Simulation);
    mark(api, frame, Kind::SimulationStart);
}

/// The driver's sleep, counted for [`line`].
fn driver_sleep(api: &Api, frame: u64) {
    let before = Instant::now();
    let refused = if api.streamline {
        crate::slfg::reflex_sleep(frame) != 0
    } else {
        // SAFETY: the host device.
        unsafe { (api.sleep)(api.device as *mut c_void) != 0 }
    };
    if refused {
        REFUSED.fetch_add(1, Relaxed);
    }
    slept(before.elapsed().as_micros() as u64);
}

/// Counts a sleep before a game tick of `us` microseconds, for [`line`].
fn slept(us: u64) {
    SLEEPS.fetch_add(1, Relaxed);
    SLEPT_US.fetch_add(us, Relaxed);
    LONGEST_US.fetch_max(us, Relaxed);
}

/// The game tick [`tick_begin`] opened has returned.
pub fn tick_end() {
    let frame = TICK.swap(0, Relaxed);
    if frame != 0
        && let Some(api) = api()
    {
        note(frame, At::SimulationEnd);
        mark(api, frame, Kind::SimulationEnd);
    }
}

/// The update thread flips the frame heaps: the tick it is in has a frame
/// for the render thread. Outside a tick (the title's start and end) and at
/// a tick's second flip, nothing.
pub fn frame_built() {
    let frame = TICK.load(Relaxed);
    if frame == 0 || FLIPPED.swap(frame, Relaxed) == frame {
        return;
    }
    note(frame, At::Flip);
    // Test variant: the driver's sleep here, where the render thread has
    // finished the frame before and waits for this one.
    if variant() == Variant::AtFlip
        && sleep_enabled()
        && let Some(api) = api()
    {
        driver_sleep(api, frame);
        note(frame, At::FlipSlept);
    }
    if BUILT.swap(frame, Relaxed) != 0 {
        NOT_BEGUN.fetch_add(1, Relaxed);
    }
}

/// The render thread posts a frame's token item, with the token the frame's
/// record has: 0 for a new frame, whose item the submit thread runs as the
/// origin event. A record that has its token is shown again with no origin
/// event; its present takes a number of its own.
pub fn frame_posted(token: u64) {
    let built = BUILT.swap(0, Relaxed);
    if token != 0 {
        NOT_BEGUN.fetch_add(u64::from(built != 0), Relaxed);
        return;
    }
    if !ACTIVE.load(Relaxed) {
        return;
    }
    let frame = if built != 0 { (built, true) } else { (number(), false) };
    RENDER_THREAD.store(thread(), Relaxed);
    note(frame.0, At::Posted);
    let mut submitting = submitting();
    submitting.posted.push_back(frame);
    while submitting.posted.len() > POSTED {
        submitting.posted.pop_front();
        NOT_RUN.fetch_add(1, Relaxed);
    }
}

/// The title's submit thread begins a frame at the origin event: the oldest
/// posted one, or with none posted one of its own.
pub(crate) fn submit_begin() {
    let Some(api) = api() else { return };
    let frame = {
        let mut submitting = submitting();
        let frame = submitting.posted.pop_front().unwrap_or_else(|| (number(), false));
        submitting.current = Some(frame);
        frame.0
    };
    SUBMIT_THREAD.store(thread(), Relaxed);
    opened(frame);
    mark(api, frame, Kind::SubmitStart);
}

/// The title presents: the frame its submission ends and its present
/// begins with, for [`present_end`]; 0 without the mode.
pub(crate) fn present_begin() -> u64 {
    let Some(api) = api() else { return 0 };
    let (frame, ticked) = submitting().current.take().unwrap_or_else(|| (number(), false));
    if ticked { &OF_A_TICK } else { &OF_THEIR_OWN }.fetch_add(1, Relaxed);
    closed(frame);
    mark(api, frame, Kind::SubmitEnd);
    mark(api, frame, Kind::PresentStart);
    PRESENTING.store(frame, Relaxed);
    frame
}

/// The number of the frame being presented (0: none, Reflex inactive), for
/// Streamline's tags of it (`crate::slfg`).
static PRESENTING: AtomicU64 = AtomicU64::new(0);

pub(crate) fn presenting() -> u64 {
    if ACTIVE.load(Relaxed) { PRESENTING.load(Relaxed) } else { 0 }
}

/// The present [`present_begin`] opened has been made.
pub(crate) fn present_end(frame: u64) {
    presented(frame);
    if frame != 0
        && let Some(api) = api()
    {
        mark(api, frame, Kind::PresentEnd);
        // The driver keeps its last 64 frames: read every 16th present, no
        // frame is missed at any rate.
        if PRESENTS.fetch_add(1, Relaxed) % 16 == 15 {
            collect(api);
        }
    }
}

/// Presents since the start, for [`present_end`]'s reading of the driver's
/// latency report.
static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// The log's lines of what was counted since the last, while the mode is
/// on, right after the frame line (`crate::host`'s meter): the sleeps for a
/// release build too, indented as that line's continuation, where there
/// were any (none with `LARP_REFLEX_SLEEP=0` or without a game tick).
pub(crate) fn line() {
    // Taken while the mode is off too: sleeps from before it went off are
    // not of the time since the last line once it is on again.
    let sleeps = SLEEPS.swap(0, Relaxed);
    let slept = SLEPT_US.swap(0, Relaxed);
    let longest = LONGEST_US.swap(0, Relaxed);
    let ticked = TICKS.swap(0, Relaxed) != 0;
    if !ACTIVE.load(Relaxed) {
        return;
    }
    if sleeps != 0 {
        tracing::info!(
            "  Reflex: {} sleeps before a game tick since the last line, {:.1} ms on average, the longest {:.1} ms",
            sleeps,
            slept as f64 / 1e3 / sleeps as f64,
            longest as f64 / 1e3,
        );
    }
    tracing::debug!(
        "Reflex since the last line: {} sleeps before a game tick, {:.1} ms on average, the longest {:.1} ms; presents with a tick's frame number {} and with one of their own {}; built frames the render thread did not begin {} and posted ones the submit thread did not {}; calls refused {}",
        sleeps,
        slept as f64 / 1e3 / sleeps.max(1) as f64,
        longest as f64 / 1e3,
        OF_A_TICK.swap(0, Relaxed),
        OF_THEIR_OWN.swap(0, Relaxed),
        NOT_BEGUN.swap(0, Relaxed),
        NOT_RUN.swap(0, Relaxed),
        REFUSED.swap(0, Relaxed),
    );
    memory_line();
    let gates = GATES.swap(0, Relaxed);
    let gated = GATE_US.swap(0, Relaxed);
    let timed_out = GATE_TIMED_OUT.swap(0, Relaxed);
    if gates != 0 {
        tracing::info!(
            "  Reflex test gate: {} game ticks waited for the present of the frame in submission, {:.1} ms on average; {} gave up after {} ms",
            gates,
            gated as f64 / 1e3 / gates as f64,
            timed_out,
            GATE_CAP.as_millis(),
        );
    }
    let frames = std::mem::take(&mut latency().frames);
    if let Some(stats) = LatencyStats::of(&frames) {
        tracing::info!("  {}", stats.line());
    }
    if let Some(csv) = csv() {
        use std::io::Write;
        let _ = csv.lock().unwrap_or_else(PoisonError::into_inner).flush();
    }
    rotate(ticked);
}

// The driver's latency report (`NvAPI_D3D_GetLatency`): for each frame it
// finished, when the frame's markers came and when the card began and
// ended it. From the simulation's start (the frame's input is read early in
// the title's tick) to the card's end of the frame is the frame's latency
// up to the display's scan-out.

/// A frame's times from the driver's report, microseconds; the parts are
/// differences of the report's times (one may be negative where markers of
/// two threads overlap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Times {
    /// From the simulation's start to the card's end of the frame.
    total: i64,
    simulation: i64,
    /// From the simulation's end to the submission's start.
    to_submit: i64,
    submit: i64,
    /// From the submission's start to the card's start of the frame.
    to_card: i64,
    /// The card's start of the frame to its end, and its time active in it.
    card: i64,
    active: i64,
}

impl Times {
    /// A finished frame's times, if the report has its simulation's start
    /// and the card's end.
    fn of(report: &FrameReport) -> Option<Times> {
        let seen = [report.frame, report.sim_start, report.sim_end, report.submit_start, report.submit_end, report.gpu_start];
        if seen.contains(&0) || report.gpu_end <= report.sim_start {
            return None;
        }
        let at = |t: u64| t as i64;
        Some(Times {
            total: at(report.gpu_end) - at(report.sim_start),
            simulation: at(report.sim_end) - at(report.sim_start),
            to_submit: at(report.submit_start) - at(report.sim_end),
            submit: at(report.submit_end) - at(report.submit_start),
            to_card: at(report.gpu_start) - at(report.submit_start),
            card: at(report.gpu_end) - at(report.gpu_start),
            active: i64::from(report.gpu_active_us),
        })
    }
}

/// The frames read since the last line, and the newest frame taken.
#[derive(Default)]
struct Latency {
    newest: u64,
    frames: Vec<Times>,
}

fn latency() -> std::sync::MutexGuard<'static, Latency> {
    static LATENCY: Mutex<Latency> = Mutex::new(Latency { newest: 0, frames: Vec::new() });
    LATENCY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads the driver's report and takes the frames newer than the last read.
#[cold]
fn collect(api: &Api) {
    let Some(get) = api.get_latency else { return };
    // SAFETY: plain integers and arrays of them; all zero is valid.
    let mut result: Box<LatencyResult> = Box::new(unsafe { std::mem::zeroed() });
    result.version = version::<LatencyResult>();
    // SAFETY: the host device and a structure of the version it names.
    if unsafe { get(api.device as *mut c_void, &mut *result) } != 0 {
        REFUSED.fetch_add(1, Relaxed);
        return;
    }
    let taken = take(&mut latency(), &result.reports);
    if let Some(csv) = csv() {
        let mut csv = csv.lock().unwrap_or_else(PoisonError::into_inner);
        for report in taken {
            write_row(&mut *csv, report);
        }
    }
}

/// Takes `reports`' frames newer than `latency`'s newest; returns them.
fn take<'a>(latency: &mut Latency, reports: &'a [FrameReport]) -> Vec<&'a FrameReport> {
    let mut taken = Vec::new();
    for report in reports {
        if report.frame <= latency.newest {
            continue;
        }
        if let Some(times) = Times::of(report) {
            latency.newest = report.frame;
            latency.frames.push(times);
            taken.push(report);
        }
    }
    taken
}

/// The middle and the tail of the frames' latency, and the middle of
/// each part, milliseconds.
#[derive(Debug, PartialEq)]
struct LatencyStats {
    frames: usize,
    median: f64,
    p95: f64,
    p99: f64,
    simulation: f64,
    to_submit: f64,
    submit: f64,
    to_card: f64,
    card: f64,
    active: f64,
}

/// The value at `share` (0..=1) of `sorted`, by nearest rank.
fn percentile(sorted: &[i64], share: f64) -> f64 {
    let rank = ((share * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1] as f64 / 1e3
}

impl LatencyStats {
    fn of(frames: &[Times]) -> Option<LatencyStats> {
        if frames.is_empty() {
            return None;
        }
        let sorted = |part: fn(&Times) -> i64| {
            let mut values: Vec<i64> = frames.iter().map(part).collect();
            values.sort_unstable();
            values
        };
        let total = sorted(|t| t.total);
        let median = |part: fn(&Times) -> i64| percentile(&sorted(part), 0.5);
        Some(LatencyStats {
            frames: frames.len(),
            median: percentile(&total, 0.5),
            p95: percentile(&total, 0.95),
            p99: percentile(&total, 0.99),
            simulation: median(|t| t.simulation),
            to_submit: median(|t| t.to_submit),
            submit: median(|t| t.submit),
            to_card: median(|t| t.to_card),
            card: median(|t| t.card),
            active: median(|t| t.active),
        })
    }

    fn line(&self) -> String {
        format!(
            "Reflex latency of {} frames (the driver's report), from the simulation's start to the card's end of the frame: median {:.1} ms, 95th percentile {:.1}, 99th {:.1}; medians of the parts: simulation {:.1} ms, from its end to the submission's start {:.1}, submission {:.1}, from the submission's start to the card's start {:.1}, the card's start to its end {:.1} ({:.1} active)",
            self.frames,
            self.median,
            self.p95,
            self.p99,
            self.simulation,
            self.to_submit,
            self.submit,
            self.to_card,
            self.card,
            self.active,
        )
    }
}

// Test build: the variants of #4642's measurements, taken in turn in one
// run so that each is measured on the same scene, a few seconds apart
// (`LARP_REFLEX_AB`), and each frame the driver reported to a file
// (`LARP_REFLEX_CSV`).

/// A way of giving Reflex to the driver.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Variant {
    /// As released: the sleep, the markers used to optimize, no minimum
    /// queue time.
    Default,
    /// No sleep before the game tick (as `LARP_REFLEX_SLEEP=0`).
    NoSleep,
    /// `bUseMinQueueTime`: the driver counts all submission overlaps.
    MinQueue,
    /// No `bUseMarkersToOptimize`.
    NoMarkers,
    /// The sleep, and then no game tick begins while a frame is in
    /// submission (from its origin event to the end of its present).
    Gate,
    /// That wait alone, without the driver's sleep.
    GateOnly,
    /// The sleep at the tick's frame-heap flip in place of the tick's
    /// start, without `bUseMarkersToOptimize`.
    AtFlip,
    /// As released, with the instruction emulation's rule 1: a writable
    /// region it remembers answers until its slot is taken (upstream's
    /// draft pull request 4396).
    Pr4396,
    /// As released, with rule 2: single pages are asked about before a
    /// region (upstream's pull request 4991).
    Pr4991,
}

impl Variant {
    const ALL: [Variant; 9] = [
        Variant::Default,
        Variant::NoSleep,
        Variant::MinQueue,
        Variant::NoMarkers,
        Variant::Gate,
        Variant::GateOnly,
        Variant::AtFlip,
        Variant::Pr4396,
        Variant::Pr4991,
    ];

    fn name(self) -> &'static str {
        match self {
            Variant::Default => "default",
            Variant::NoSleep => "nosleep",
            Variant::MinQueue => "minqueue",
            Variant::NoMarkers => "nomarkers",
            Variant::Gate => "gate",
            Variant::GateOnly => "gateonly",
            Variant::AtFlip => "atflip",
            Variant::Pr4396 => "pr4396",
            Variant::Pr4991 => "pr4991",
        }
    }

    /// The instruction emulation's rule for writable regions
    /// (`larp_loader::regions_rule`).
    fn rule(self) -> u8 {
        match self {
            Variant::Pr4396 => 1,
            Variant::Pr4991 => 2,
            _ => 0,
        }
    }
}

/// `LARP_REFLEX_AB`: variants' names, separated by commas or spaces;
/// unknown names are left out.
fn parse_variants(value: Option<&str>) -> Vec<Variant> {
    let Some(value) = value else { return Vec::new() };
    value
        .split([',', ' ', ';'])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .filter_map(|name| Variant::ALL.into_iter().find(|v| v.name().eq_ignore_ascii_case(name)))
        .collect()
}

/// `LARP_REFLEX_AB_REPORTS`: the frame lines each variant stays for, 2 to
/// 60, default 4 (about 20 seconds).
fn parse_reports(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse::<u64>().ok()).filter(|n| (2..=60).contains(n)).unwrap_or(4)
}

/// `LARP_REFLEX_AB_CYCLES`: the rounds of all the variants after which the
/// test build ends the run, 1 to 100; 0 or unset never.
fn parse_cycles(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse::<u64>().ok()).filter(|n| *n <= 100).unwrap_or(0)
}

struct Rotation {
    variants: Vec<Variant>,
    reports: u64,
    cycles: u64,
}

fn rotation() -> &'static Rotation {
    static ROTATION: OnceLock<Rotation> = OnceLock::new();
    ROTATION.get_or_init(|| {
        let variants = parse_variants(std::env::var("LARP_REFLEX_AB").ok().as_deref());
        let reports = parse_reports(std::env::var("LARP_REFLEX_AB_REPORTS").ok().as_deref());
        let cycles = parse_cycles(std::env::var("LARP_REFLEX_AB_CYCLES").ok().as_deref());
        if !variants.is_empty() {
            let names: Vec<_> = variants.iter().map(|v| v.name()).collect();
            tracing::info!(
                "Reflex test: variants {} in turn, {} frame lines of the game's world each, {} rounds (0: until the end)",
                names.join(", "),
                reports,
                cycles
            );
        }
        Rotation { variants, reports, cycles }
    })
}

/// The variant in use (its index in the rotation) and the frame lines
/// since it began.
static TURN: AtomicU64 = AtomicU64::new(0);
static IN_TURN: AtomicU64 = AtomicU64::new(0);

fn variant() -> Variant {
    let variants = &rotation().variants;
    if variants.is_empty() { Variant::Default } else { variants[TURN.load(Relaxed) as usize % variants.len()] }
}

/// At a frame line of the game's world (`ticked`: the title ran game ticks
/// since the last), while variants are taken in turn: the line's variant,
/// and the next one after its last line (given to the driver at the next
/// tick, origin event or present). After the rounds asked for, the end of
/// the run, as the title's own end makes it (the pipelines made are kept).
fn rotate(ticked: bool) {
    let rotation = rotation();
    if rotation.variants.is_empty() || !ticked {
        return;
    }
    let line = IN_TURN.fetch_add(1, Relaxed) + 1;
    let round = TURN.load(Relaxed) / rotation.variants.len() as u64 + 1;
    tracing::info!(
        "  Reflex test variant: {} (line {} of {}, round {})",
        variant().name(),
        line,
        rotation.reports,
        round
    );
    if line < rotation.reports {
        return;
    }
    IN_TURN.store(0, Relaxed);
    let turns = TURN.fetch_add(1, Relaxed) + 1;
    if rotation.cycles != 0 && turns >= rotation.cycles * rotation.variants.len() as u64 {
        tracing::info!("Reflex test: {} rounds of the variants done; the test build ends the run", rotation.cycles);
        if let Some(csv) = csv() {
            use std::io::Write;
            let _ = csv.lock().unwrap_or_else(PoisonError::into_inner).flush();
        }
        crate::pipeline::save_pipeline_cache();
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: ends this process, as the title's own end does.
        unsafe { TerminateProcess(GetCurrentProcess(), 0) };
    }
    switched(LAST.load(Relaxed) + 1, variant());
    if let Some(memory) = MEMORY.get() {
        (memory.rule)(variant().rule());
    }
    GIVEN.store(NONE, Relaxed);
}

/// The variants' first frames, for the file's rows: the variant of a frame
/// is that of the last switch at or before it.
fn switches() -> std::sync::MutexGuard<'static, Vec<(u64, Variant)>> {
    static SWITCHES: Mutex<Vec<(u64, Variant)>> = Mutex::new(Vec::new());
    SWITCHES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn switched(from: u64, variant: Variant) {
    let mut switches = switches();
    switches.push((from, variant));
    let excess = switches.len().saturating_sub(16);
    switches.drain(..excess);
}

fn variant_of(switches: &[(u64, Variant)], frame: u64) -> Variant {
    switches.iter().rev().find(|(from, _)| *from <= frame).map_or_else(
        || rotation().variants.first().copied().unwrap_or(Variant::Default),
        |&(_, variant)| variant,
    )
}

/// `LARP_REFLEX_CSV`: the file each reported frame is written to, a row
/// each.
fn csv() -> Option<&'static Mutex<std::io::BufWriter<std::fs::File>>> {
    static CSV: OnceLock<Option<Mutex<std::io::BufWriter<std::fs::File>>>> = OnceLock::new();
    CSV.get_or_init(|| {
        use std::io::Write;
        let path = std::env::var_os("LARP_REFLEX_CSV").filter(|p| !p.is_empty())?;
        let file = std::fs::File::create(&path)
            .inspect_err(|e| tracing::warn!("Reflex test: LARP_REFLEX_CSV not written: {e}"))
            .ok()?;
        let mut file = std::io::BufWriter::new(file);
        let _ = writeln!(
            file,
            "variant,frame,input_sample,sim_start,sim_end,submit_start,submit_end,present_start,present_end,driver_start,driver_end,os_queue_start,os_queue_end,gpu_start,gpu_end,gpu_active_us,gpu_frame_us,ai_frame_us,own_tick,own_slept,own_sim,own_flip,own_flip_slept,own_sim_end,own_posted,own_origin,own_exec_first,own_exec_last,own_present,own_presented,own_execs,own_gap_us,own_gap_at"
        );
        tracing::info!("Reflex test: each frame the driver reports is written to LARP_REFLEX_CSV");
        Some(Mutex::new(file))
    })
    .as_ref()
}

fn write_row(out: &mut impl std::io::Write, report: &FrameReport) {
    let variant = variant_of(&switches(), report.frame);
    let r = report;
    let own = own_of(&own(), r.frame);
    let _ = write!(
        out,
        "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
        variant.name(),
        r.frame,
        r.input_sample,
        r.sim_start,
        r.sim_end,
        r.submit_start,
        r.submit_end,
        r.present_start,
        r.present_end,
        r.driver_start,
        r.driver_end,
        r.os_queue_start,
        r.os_queue_end,
        r.gpu_start,
        r.gpu_end,
        r.gpu_active_us,
        r.gpu_frame_us,
        r.ai_frame_us,
    );
    for at in own.at {
        let _ = write!(out, ",{at}");
    }
    let _ = writeln!(out, ",{},{},{}", own.execs, own.gap_us, own.gap_at);
}

// Test build, second round: the layer's own times of each frame's steps
// (the driver's report has none of the flip, the token item or the title's
// submissions), two more variants, and every thread's stack while a frame
// is slow in its submission.

/// Microseconds since 1970, as the driver's report counts them.
fn now_us() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64)
}

fn thread() -> u64 {
    // SAFETY: a plain query.
    u64::from(unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() })
}

/// The title's threads that last ran a game tick, posted a frame's token
/// item and began a frame's submission.
static UPDATE_THREAD: AtomicU64 = AtomicU64::new(0);
static RENDER_THREAD: AtomicU64 = AtomicU64::new(0);
static SUBMIT_THREAD: AtomicU64 = AtomicU64::new(0);

/// A step of a frame the layer notes the time of.
#[derive(Clone, Copy)]
#[repr(usize)]
enum At {
    /// The tick's hook, before any sleep.
    Tick,
    /// After the driver's sleep before the tick.
    Slept,
    /// The simulation's start marker (after the gate's wait).
    Simulation,
    /// The tick's first frame-heap flip, and the end of the sleep there.
    Flip,
    FlipSlept,
    SimulationEnd,
    /// The render thread posts the frame's token item.
    Posted,
    /// The origin event, and the title's first and last submission after it.
    Origin,
    FirstExecute,
    LastExecute,
    /// The title's present, and its end.
    Present,
    Presented,
}

const STEPS: usize = 12;

/// The layer's own times of a frame, microseconds since 1970 (0: not seen).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Own {
    frame: u64,
    at: [u64; STEPS],
    /// The title's submissions between the origin event and the present.
    execs: u64,
    /// The longest time with no submission between the origin event and the
    /// present, and when it began.
    gap_us: u64,
    gap_at: u64,
    /// The last of the origin event and the submissions.
    progress: u64,
}

const NO_FRAME: Own = Own { frame: 0, at: [0; STEPS], execs: 0, gap_us: 0, gap_at: 0, progress: 0 };
const KEPT: usize = 256;

fn own() -> std::sync::MutexGuard<'static, [Own; KEPT]> {
    static OWN: Mutex<[Own; KEPT]> = Mutex::new([NO_FRAME; KEPT]);
    OWN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `frame`'s place in `kept`, emptied if an older frame had it.
fn own_mut(kept: &mut [Own; KEPT], frame: u64) -> &mut Own {
    let own = &mut kept[frame as usize % KEPT];
    if own.frame != frame {
        *own = Own { frame, ..NO_FRAME };
    }
    own
}

fn own_of(kept: &[Own; KEPT], frame: u64) -> Own {
    let own = kept[frame as usize % KEPT];
    if own.frame == frame { own } else { Own { frame, ..NO_FRAME } }
}

/// Notes `now` as a step of the frame's submission after which the title
/// went on: the time since the step before is a gap.
fn progressed(own: &mut Own, now: u64) {
    if own.progress != 0 && now.saturating_sub(own.progress) > own.gap_us {
        own.gap_us = now - own.progress;
        own.gap_at = own.progress;
    }
    own.progress = now;
}

/// Whether the test's own times are kept: while variants are taken in turn.
fn noting() -> bool {
    !rotation().variants.is_empty()
}

fn note(frame: u64, at: At) {
    if noting() {
        own_mut(&mut own(), frame).at[at as usize] = now_us();
    }
}

/// The frame in submission (from its origin event to its present; 0 for
/// none), when it began, its last submission (or the origin event) and how
/// many it has had: for the watcher, which takes no lock.
static OPEN_FRAME: AtomicU64 = AtomicU64::new(0);
static OPEN_SINCE: AtomicU64 = AtomicU64::new(0);
static OPEN_PROGRESS: AtomicU64 = AtomicU64::new(0);
static OPEN_EXECS: AtomicU64 = AtomicU64::new(0);
/// The frame from its origin event to the end of its present, for the gate.
static IN_SUBMISSION: AtomicU64 = AtomicU64::new(0);

/// The origin event of `frame`.
fn opened(frame: u64) {
    let now = now_us();
    OPEN_SINCE.store(now, Relaxed);
    OPEN_PROGRESS.store(now, Relaxed);
    OPEN_EXECS.store(0, Relaxed);
    OPEN_FRAME.store(frame, Relaxed);
    IN_SUBMISSION.store(frame, Relaxed);
    if noting() {
        let mut kept = own();
        let own = own_mut(&mut kept, frame);
        own.at[At::Origin as usize] = now;
        progressed(own, now);
    }
}

/// The title submits lists to a queue (`crate::queue`'s `execute`).
pub(crate) fn executed() {
    let frame = OPEN_FRAME.load(Relaxed);
    if frame == 0 {
        return;
    }
    let now = now_us();
    OPEN_PROGRESS.store(now, Relaxed);
    OPEN_EXECS.fetch_add(1, Relaxed);
    if noting() {
        let mut kept = own();
        let own = own_mut(&mut kept, frame);
        if own.execs == 0 {
            own.at[At::FirstExecute as usize] = now;
        }
        own.at[At::LastExecute as usize] = now;
        own.execs += 1;
        progressed(own, now);
    }
}

/// The title's present of `frame` begins.
fn closed(frame: u64) {
    OPEN_FRAME.store(0, Relaxed);
    if noting() {
        let now = now_us();
        let mut kept = own();
        let own = own_mut(&mut kept, frame);
        own.at[At::Present as usize] = now;
        progressed(own, now);
    }
}

/// The present has been made (`frame`: 0 without the mode).
fn presented(frame: u64) {
    if frame != 0 {
        note(frame, At::Presented);
    }
    if IN_SUBMISSION.swap(0, Relaxed) != 0 {
        drop(GATE.0.lock().unwrap_or_else(PoisonError::into_inner));
        GATE.1.notify_all();
    }
}

/// The gate's variants: a game tick waits here while a frame is in
/// submission, so the tick's job graph and the frame's recording and
/// submission do not overlap; never longer than [`GATE_CAP`].
static GATE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());
const GATE_CAP: Duration = Duration::from_millis(40);
static GATES: AtomicU64 = AtomicU64::new(0);
static GATE_US: AtomicU64 = AtomicU64::new(0);
static GATE_TIMED_OUT: AtomicU64 = AtomicU64::new(0);

fn gate() {
    if IN_SUBMISSION.load(Relaxed) == 0 {
        return;
    }
    let before = Instant::now();
    let guard = GATE.0.lock().unwrap_or_else(PoisonError::into_inner);
    let (_guard, waited) = GATE
        .1
        .wait_timeout_while(guard, GATE_CAP, |()| IN_SUBMISSION.load(Relaxed) != 0)
        .unwrap_or_else(PoisonError::into_inner);
    GATES.fetch_add(1, Relaxed);
    GATE_US.fetch_add(before.elapsed().as_micros() as u64, Relaxed);
    GATE_TIMED_OUT.fetch_add(u64::from(waited.timed_out()), Relaxed);
}

/// The instruction emulation's side of the test (`larp_loader`, which this
/// crate does not know): `rule` sets its rule for writable regions, `read`
/// gives its questions to Windows since the last call (their count, their
/// microseconds in all and the longest's, the single-page answers that were
/// enough and those that were not) and calls back with each slow one's
/// start (microseconds since 1970), microseconds, thread and region bytes.
struct Memory {
    rule: fn(u8),
    read: fn(&mut dyn FnMut(u64, u64, u32, u64)) -> [u64; 5],
}

static MEMORY: OnceLock<Memory> = OnceLock::new();

/// Gives the test the instruction emulation's rule setter and counts
/// (`larp_loader::regions_rule`, `larp_loader::memory_queries`); the first
/// variant's rule holds from now on.
pub fn memory_rules_with(rule: fn(u8), read: fn(&mut dyn FnMut(u64, u64, u32, u64)) -> [u64; 5]) {
    if MEMORY.set(Memory { rule, read }).is_ok() && noting() {
        rule(variant().rule());
    }
}

/// The log's lines of the emulation's questions since the last line: a line
/// for each slow one, then their sum.
fn memory_line() {
    let Some(memory) = MEMORY.get() else { return };
    if !noting() {
        return;
    }
    let counts = (memory.read)(&mut |began, us, thread, bytes| {
        tracing::info!("  Reflex test slow memory query: {us} us from {began} us on thread {thread}, a region of {} MiB", bytes >> 20);
    });
    tracing::info!(
        "  Reflex test memory queries of the instruction emulation since the last line: {}, {:.1} ms in all, the longest {:.1} ms; single-page answers enough {}, not enough {}",
        counts[0],
        counts[1] as f64 / 1e3,
        counts[2] as f64 / 1e3,
        counts[3],
        counts[4],
    );
}

/// `LARP_REFLEX_STACKS`: the most stack dumps of each variant, 1 to 20; 0
/// or unset none.
fn parse_stacks(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse::<u64>().ok()).filter(|n| *n <= 20).unwrap_or(0)
}

/// A frame is slow when it has been in submission for this long, or has had
/// no submission for this long.
const OLD_US: u64 = 34_000;
const QUIET_US: u64 = 10_000;

/// Why the watcher dumps the stacks now, if it does: the frame in
/// submission is `age` microseconds from its origin event and `quiet` from
/// its last submission. The two reasons alternate (`quiet_next`), so that
/// neither takes all the dumps; either does once none came for long.
fn due(age: u64, quiet: u64, quiet_next: bool, waited_long: bool) -> Option<&'static str> {
    let old = (age >= OLD_US).then_some("in submission for 34 ms");
    let quiet = (quiet >= QUIET_US).then_some("no submission for 10 ms");
    match (quiet_next, waited_long) {
        (true, false) => quiet,
        (false, false) => old,
        (true, true) => quiet.or(old),
        (false, true) => old.or(quiet),
    }
}

/// `dump` prints every thread's stack under a line it is given, the threads
/// named first (`larp_loader::dump_stacks_marked`). With
/// `LARP_REFLEX_STACKS` and variants taken in turn, a watcher calls it while
/// a frame is slow in its submission: from the second round on, a few times
/// for each variant, seconds apart.
pub fn stacks_at_slow_frames(dump: fn(&str, &[u32])) {
    let most = parse_stacks(std::env::var("LARP_REFLEX_STACKS").ok().as_deref());
    if most == 0 || rotation().variants.is_empty() {
        return;
    }
    tracing::info!("Reflex test: every thread's stack while a frame is slow in its submission, up to {most} times for each variant");
    let spawned = std::thread::Builder::new().name("larp-reflex-test".into()).spawn(move || watch(dump, most));
    if let Err(e) = spawned {
        tracing::warn!("Reflex test: no watcher thread: {e}");
    }
}

fn watch(dump: fn(&str, &[u32]), most: u64) {
    let variants = &rotation().variants;
    let mut dumps = vec![0u64; variants.len()];
    let mut total = 0u64;
    let mut last = Instant::now();
    let mut last_frame = 0;
    loop {
        std::thread::sleep(Duration::from_millis(1));
        let frame = OPEN_FRAME.load(Relaxed);
        if frame == 0 || frame == last_frame {
            continue;
        }
        let now = now_us();
        let age = now.saturating_sub(OPEN_SINCE.load(Relaxed));
        let quiet = now.saturating_sub(OPEN_PROGRESS.load(Relaxed));
        let since = last.elapsed();
        let Some(why) = due(age, quiet, total % 2 == 0, since >= Duration::from_secs(6)) else { continue };
        let turn = TURN.load(Relaxed) as usize;
        let (index, round) = (turn % variants.len(), turn / variants.len() + 1);
        // Not in the first round (the scene still loads) nor before a
        // variant's first line (the driver still has the one before's mode).
        if round < 2 || IN_TURN.load(Relaxed) == 0 || dumps[index] >= most || since < Duration::from_millis(2500) {
            continue;
        }
        if OPEN_FRAME.load(Relaxed) != frame {
            continue;
        }
        let mark = format!(
            "Reflex test frame {frame}, variant {}, round {round}: {why}; {age} us since the origin event, {quiet} us since the last submission, {} submissions; update thread {}, render thread {}, submit thread {}; at {now} us",
            variants[index].name(),
            OPEN_EXECS.load(Relaxed),
            UPDATE_THREAD.load(Relaxed),
            RENDER_THREAD.load(Relaxed),
            SUBMIT_THREAD.load(Relaxed),
        );
        let first = [SUBMIT_THREAD.load(Relaxed) as u32, RENDER_THREAD.load(Relaxed) as u32, UPDATE_THREAD.load(Relaxed) as u32];
        dump(&mark, &first);
        tracing::info!("Reflex test: stacks dumped in {:.1} ms: {mark}", now_us().saturating_sub(now) as f64 / 1e3);
        dumps[index] += 1;
        total += 1;
        last = Instant::now();
        last_frame = frame;
    }
}

/// For tests of [`line`] through the frame meter (`crate::host`'s
/// `meter_tests`, under their lock: the mode and the counts are
/// process-wide).
#[cfg(test)]
pub(crate) mod testing {
    use super::{ACTIVE, LONGEST_US, Relaxed, SLEEPS, SLEPT_US};

    /// The mode on, as if the driver had taken it, until dropped; then off
    /// with no sleeps counted.
    pub(crate) struct On;

    impl On {
        pub(crate) fn new() -> Self {
            ACTIVE.store(true, Relaxed);
            On
        }
    }

    impl Drop for On {
        fn drop(&mut self) {
            ACTIVE.store(false, Relaxed);
            for count in [&SLEEPS, &SLEPT_US, &LONGEST_US] {
                count.store(0, Relaxed);
            }
        }
    }

    /// A sleep before a game tick of `us` microseconds, counted as
    /// `tick_begin` counts the driver's.
    pub(crate) fn slept(us: u64) {
        super::slept(us);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        At, FrameReport, KEPT, Latency, LatencyStats, NO_FRAME, Own, Times, Variant, due, own_mut, own_of, parse_cycles,
        parse_reports, parse_sleep_enabled, parse_stacks, parse_variants, percentile, progressed, take, variant_of,
    };

    /// A frame the driver reported: simulation from `start` µs for 8 ms,
    /// 2 ms to the submission, which takes 10 ms; the card begins 4 ms into
    /// it and ends `total` µs after the simulation's start.
    fn report(frame: u64, start: u64, total: u64) -> FrameReport {
        // SAFETY: plain integers and arrays of them; all zero is valid.
        let mut r: FrameReport = unsafe { std::mem::zeroed() };
        r.frame = frame;
        r.sim_start = start;
        r.sim_end = start + 8_000;
        r.submit_start = start + 10_000;
        r.submit_end = start + 20_000;
        r.present_start = start + 20_000;
        r.present_end = start + 20_500;
        r.gpu_start = start + 14_000;
        r.gpu_end = start + total;
        r.gpu_active_us = 15_000;
        r
    }

    #[test]
    fn reflex_latency_times_are_the_report_differences() {
        let times = Times::of(&report(7, 1_000_000, 33_000)).unwrap();
        assert_eq!(
            times,
            Times {
                total: 33_000,
                simulation: 8_000,
                to_submit: 2_000,
                submit: 10_000,
                to_card: 4_000,
                card: 19_000,
                active: 15_000,
            }
        );
    }

    #[test]
    fn reflex_latency_skips_frames_the_driver_did_not_see_whole() {
        let mut r = report(7, 1_000_000, 33_000);
        r.sim_start = 0;
        assert_eq!(Times::of(&r), None);
        let mut r = report(7, 1_000_000, 33_000);
        r.gpu_end = r.sim_start;
        assert_eq!(Times::of(&r), None);
        let mut r = report(7, 1_000_000, 33_000);
        r.submit_start = 0;
        assert_eq!(Times::of(&r), None);
        // SAFETY: as in `report`.
        let zero: FrameReport = unsafe { std::mem::zeroed() };
        assert_eq!(Times::of(&zero), None);
    }

    #[test]
    fn reflex_latency_takes_each_frame_once() {
        let mut latency = Latency::default();
        let first = [report(1, 1_000, 30_000), report(2, 40_000, 31_000), report(3, 80_000, 32_000)];
        assert_eq!(take(&mut latency, &first).len(), 3);
        assert_eq!(latency.newest, 3);
        // The next read overlaps the last: frames 2 and 3 again, 4 new, 5
        // not whole yet.
        let mut unfinished = report(5, 160_000, 34_000);
        unfinished.gpu_start = 0;
        let second = [report(2, 40_000, 31_000), report(3, 80_000, 32_000), report(4, 120_000, 33_000), unfinished];
        let taken = take(&mut latency, &second);
        assert_eq!(taken.iter().map(|r| r.frame).collect::<Vec<_>>(), [4]);
        assert_eq!(latency.newest, 4);
        assert_eq!(latency.frames.iter().map(|t| t.total).collect::<Vec<_>>(), [30_000, 31_000, 32_000, 33_000]);
    }

    #[test]
    fn reflex_latency_percentiles_by_nearest_rank() {
        let sorted: Vec<i64> = (1..=100).map(|ms| ms * 1_000).collect();
        assert_eq!(percentile(&sorted, 0.5), 50.0);
        assert_eq!(percentile(&sorted, 0.95), 95.0);
        assert_eq!(percentile(&sorted, 0.99), 99.0);
        assert_eq!(percentile(&[7_500], 0.99), 7.5);
        let frames: Vec<Times> =
            (1..=100).map(|i| Times::of(&report(i, i * 100_000, 20_000 + i * 100)).unwrap()).collect();
        let stats = LatencyStats::of(&frames).unwrap();
        assert_eq!((stats.frames, stats.median, stats.p95, stats.p99), (100, 25.0, 29.5, 29.9));
        assert_eq!((stats.simulation, stats.to_submit, stats.submit, stats.to_card), (8.0, 2.0, 10.0, 4.0));
        assert_eq!(LatencyStats::of(&[]), None);
        assert!(stats.line().starts_with("Reflex latency of 100 frames"));
    }

    #[test]
    fn reflex_test_variants_parse_and_switch_by_frame() {
        assert_eq!(parse_variants(None), []);
        assert_eq!(parse_variants(Some("")), []);
        assert_eq!(parse_variants(Some("default,nosleep")), [Variant::Default, Variant::NoSleep]);
        assert_eq!(parse_variants(Some(" MINQUEUE nomarkers bogus ")), [Variant::MinQueue, Variant::NoMarkers]);
        assert_eq!(parse_reports(None), 4);
        assert_eq!(parse_reports(Some("3")), 3);
        assert_eq!(parse_reports(Some("1")), 4);
        assert_eq!(parse_reports(Some("x")), 4);
        assert_eq!(parse_cycles(None), 0);
        assert_eq!(parse_cycles(Some("6")), 6);
        assert_eq!(parse_cycles(Some("1000")), 0);
        let switches = [(10, Variant::NoSleep), (20, Variant::MinQueue)];
        assert_eq!(variant_of(&switches, 15), Variant::NoSleep);
        assert_eq!(variant_of(&switches, 20), Variant::MinQueue);
        // Before the first switch: the rotation's first (none in tests).
        assert_eq!(variant_of(&switches, 5), Variant::Default);
    }

    #[test]
    fn reflex_test_second_round_variants_parse() {
        assert_eq!(
            parse_variants(Some("default,gate,gateonly,atflip,nosleep")),
            [Variant::Default, Variant::Gate, Variant::GateOnly, Variant::AtFlip, Variant::NoSleep]
        );
        assert_eq!(parse_stacks(None), 0);
        assert_eq!(parse_stacks(Some("6")), 6);
        assert_eq!(parse_stacks(Some("21")), 0);
        assert_eq!(parse_stacks(Some("x")), 0);
    }

    #[test]
    fn reflex_test_memory_rule_variants_parse_with_their_rules() {
        let variants = parse_variants(Some("default,pr4396,pr4991,nosleep"));
        assert_eq!(variants, [Variant::Default, Variant::Pr4396, Variant::Pr4991, Variant::NoSleep]);
        assert_eq!(variants.iter().map(|v| v.rule()).collect::<Vec<_>>(), [0, 1, 2, 0]);
        assert!(Variant::ALL.iter().all(|v| parse_variants(Some(v.name())) == [*v]));
    }

    #[test]
    fn reflex_test_own_times_keep_the_longest_gap_of_a_frame() {
        let mut kept = [NO_FRAME; KEPT];
        let own = own_mut(&mut kept, 7);
        own.at[At::Origin as usize] = 1_000;
        // The origin event, then submissions 2, 12 and 3 ms apart.
        for now in [1_000, 3_000, 15_000, 18_000] {
            progressed(own, now);
        }
        assert_eq!((own.gap_us, own.gap_at, own.progress), (12_000, 3_000, 18_000));
        assert_eq!(own_of(&kept, 7).at[At::Origin as usize], 1_000);
        // A frame that was not noted, and one whose place a newer frame took.
        assert_eq!(own_of(&kept, 8), Own { frame: 8, ..NO_FRAME });
        own_mut(&mut kept, 7 + KEPT as u64).at[At::Tick as usize] = 5;
        assert_eq!(own_of(&kept, 7), Own { frame: 7, ..NO_FRAME });
        assert_eq!(own_of(&kept, 7 + KEPT as u64).at[At::Tick as usize], 5);
    }

    #[test]
    fn reflex_test_stack_dumps_alternate_their_reasons() {
        // Neither slow: never.
        assert_eq!(due(20_000, 5_000, true, true), None);
        // Old and quiet: the reason whose turn it is.
        assert_eq!(due(40_000, 12_000, true, false), Some("no submission for 10 ms"));
        assert_eq!(due(40_000, 12_000, false, false), Some("in submission for 34 ms"));
        // Only the other reason: not until none came for long.
        assert_eq!(due(40_000, 1_000, true, false), None);
        assert_eq!(due(40_000, 1_000, true, true), Some("in submission for 34 ms"));
        assert_eq!(due(12_000, 11_000, false, false), None);
        assert_eq!(due(12_000, 11_000, false, true), Some("no submission for 10 ms"));
    }

    #[test]
    fn reflex_sleep_defaults_on_and_honors_disable_values() {
        assert!(parse_sleep_enabled(None));
        assert!(parse_sleep_enabled(Some("")));
        assert!(parse_sleep_enabled(Some("1")));
        assert!(parse_sleep_enabled(Some("true")));
        assert!(!parse_sleep_enabled(Some("0")));
        assert!(!parse_sleep_enabled(Some("off")));
        assert!(!parse_sleep_enabled(Some("FALSE")));
        assert!(!parse_sleep_enabled(Some(" no ")));
    }
}
