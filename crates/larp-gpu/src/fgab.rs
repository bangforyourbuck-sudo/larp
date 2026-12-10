//! Fork test build only (never for upstream): frame generation's rates and
//! pacers taken in turn in one run, so that each is measured on the same
//! scene a few seconds apart, and a log line for every picture given to the
//! swap chain. Nothing here runs unless `LARP_FG_AB` is set.
//!
//! - `LARP_FG_AB`: the variants, separated by commas: a rate (`2` to `6`,
//!   for 2x to 6x), with `m` behind it for the midframe pacer on
//!   (`LARP_FG_MIDFRAME`'s), without for off. `2,2m,4,4m`.
//! - `LARP_FG_AB_SECONDS`: how long each variant stays (4 to 120, default 12).
//! - `LARP_FG_AB_CYCLES`: the rounds of all the variants (1 to 50, default
//!   4); every other round takes them in reverse order. After the last the
//!   test build ends the run.
//! - `LARP_FG_AB_START`: the seconds frames have to be generated without a
//!   break before the first variant begins (5 to 300, default 15): the
//!   game's world, not a menu or a loading screen.
//!
//! - `LARP_FG_AB_CSV`: the file a row is written to for every picture
//!   given to the swap chain, every variant taken and every arming of the
//!   midframe pacer (written from a thread of its own, every quarter of a
//!   second).
//!
//! Rows and lines carry the performance counter's raw value, which a
//! PresentMon capture with `--qpc_time` carries too, so each present of the
//! capture can be given its variant and its place among a frame's pictures.

use std::sync::atomic::{AtomicU8, AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A rate with a pacer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Variant {
    /// Frames generated to each of the title's (1: 2x).
    each: u32,
    midframe: bool,
}

impl Variant {
    fn name(self) -> String {
        format!("{}{}", self.each + 1, if self.midframe { "m" } else { "" })
    }
}

/// `LARP_FG_AB`'s variants; names that are none are left out.
fn parse_variants(value: Option<&str>) -> Vec<Variant> {
    let Some(value) = value else { return Vec::new() };
    value
        .split([',', ' ', ';'])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .filter_map(|name| {
            let (rate, midframe) = match name.strip_suffix(['m', 'M']) {
                Some(rate) => (rate, true),
                None => (name, false),
            };
            let rate = rate.trim_end_matches(['x', 'X']).parse::<u32>().ok()?;
            (2..=6).contains(&rate).then_some(Variant { each: rate - 1, midframe })
        })
        .collect()
}

fn parse_number(value: Option<&str>, least: u64, most: u64, default: u64) -> u64 {
    value.and_then(|v| v.trim().parse::<u64>().ok()).filter(|n| (least..=most).contains(n)).unwrap_or(default)
}

/// The variants in the order they are taken: every other round reversed, so
/// that a slow drift of the scene or the card weighs on each alike.
fn order(variants: &[Variant], cycles: u64) -> Vec<Variant> {
    let mut turns = Vec::new();
    for round in 0..cycles {
        if round % 2 == 0 {
            turns.extend(variants.iter().copied());
        } else {
            turns.extend(variants.iter().rev().copied());
        }
    }
    turns
}

struct Plan {
    turns: Vec<Variant>,
    each: Duration,
    start: Duration,
}

fn plan() -> Option<&'static Plan> {
    static PLAN: OnceLock<Option<Plan>> = OnceLock::new();
    PLAN.get_or_init(|| {
        let env = |name: &str| std::env::var(name).ok();
        let variants = parse_variants(env("LARP_FG_AB").as_deref());
        if variants.is_empty() {
            return None;
        }
        let seconds = parse_number(env("LARP_FG_AB_SECONDS").as_deref(), 4, 120, 12);
        let cycles = parse_number(env("LARP_FG_AB_CYCLES").as_deref(), 1, 50, 4);
        let start = parse_number(env("LARP_FG_AB_START").as_deref(), 5, 300, 15);
        let turns = order(&variants, cycles);
        let names: Vec<_> = turns.iter().map(|v| v.name()).collect();
        tracing::info!(
            target: "larp_gpu::fgab",
            "fgab plan seconds={seconds} cycles={cycles} start={start} freq={} order={}",
            frequency(),
            names.join(",")
        );
        Some(Plan {
            turns,
            each: Duration::from_secs(seconds),
            start: Duration::from_secs(start),
        })
    })
    .as_ref()
}

/// Whether the test runs (`LARP_FG_AB` names a variant).
pub(crate) fn on() -> bool {
    plan().is_some()
}

/// What the file gets a row of.
enum Row {
    /// A picture given to the swap chain: its place among its frame's
    /// pictures (the title's own last), how many were generated, what gave
    /// it (see [`HOW`]), whether on the present queue.
    Shown { qpc: i64, place: u8, each: u8, how: u8, on_queue: u8 },
    /// The host's plain present (frame generation off).
    Plain { qpc: i64 },
    Variant { qpc: i64, turn: usize, name: String, each: u32, midframe: bool },
    Armed { qpc: i64, lists: usize, targets: String, splits: String },
}

static ROWS: Mutex<Vec<Row>> = Mutex::new(Vec::new());

fn row(row: Row) {
    if csv_path().is_none() {
        return;
    }
    ROWS.lock().unwrap_or_else(|e| e.into_inner()).push(row);
}

fn csv_path() -> Option<&'static std::path::Path> {
    static PATH: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = std::env::var_os("LARP_FG_AB_CSV").filter(|p| !p.is_empty())?;
        if !on() {
            return None;
        }
        let path = std::path::PathBuf::from(path);
        let file = std::fs::File::create(&path)
            .inspect_err(|e| tracing::warn!(target: "larp_gpu::fgab", "fgab: LARP_FG_AB_CSV not written: {e}"))
            .ok()?;
        let _ = std::thread::Builder::new().name("larp-fgab-rows".into()).spawn(move || {
            let mut file = std::io::BufWriter::new(file);
            let _ = writeln!(file, "row,qpc,a,b,c,d,e");
            let _ = writeln!(file, "f,{},,,,,", frequency());
            loop {
                std::thread::sleep(Duration::from_millis(250));
                write_rows(&mut file);
            }
        });
        Some(path)
    })
    .as_deref()
}

use std::io::Write;

fn write_rows(file: &mut impl Write) {
    let rows = std::mem::take(&mut *ROWS.lock().unwrap_or_else(|e| e.into_inner()));
    for r in rows {
        let _ = match r {
            Row::Shown { qpc, place, each, how, on_queue } => {
                writeln!(file, "s,{qpc},{place},{each},{},{on_queue},", how as char)
            }
            Row::Plain { qpc } => writeln!(file, "p,{qpc},,,,,"),
            Row::Variant { qpc, turn, name, each, midframe } => {
                writeln!(file, "v,{qpc},{turn},{name},{each},{},", u8::from(midframe))
            }
            Row::Armed { qpc, lists, targets, splits } => writeln!(file, "a,{qpc},{lists},{targets},{splits},,"),
        };
    }
    let _ = file.flush();
}

/// The rows not yet written, at the end of the run.
fn flush_rows() {
    let Some(path) = csv_path() else { return };
    // The writer thread keeps its own handle; these go to the end of the
    // file through another.
    if let Ok(file) = std::fs::OpenOptions::new().append(true).open(path) {
        let mut file = std::io::BufWriter::new(file);
        write_rows(&mut file);
    }
}

/// The performance counter, as PresentMon's `--qpc_time` writes it.
fn qpc() -> i64 {
    let mut count = 0i64;
    // SAFETY: a plain query into a local.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut count) };
    count
}

fn frequency() -> i64 {
    let mut count = 0i64;
    // SAFETY: a plain query into a local.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut count) };
    count
}

/// The midframe pacer as the variant in turn has it: 0 none in turn (the
/// environment's), 1 off, 2 on.
static MIDFRAME: AtomicU8 = AtomicU8::new(0);

/// The midframe pacer forced on or off by the variant in turn.
pub(crate) fn midframe() -> Option<bool> {
    match MIDFRAME.load(Relaxed) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

struct Turns {
    /// Since when frames have been generated without a break.
    generating: Option<Instant>,
    /// The last frame generated to.
    generated: Option<Instant>,
    /// The variant in turn (its place in the plan) and since when.
    turn: Option<(usize, Instant)>,
    done: bool,
}

static TURNS: Mutex<Turns> = Mutex::new(Turns {
    generating: None,
    generated: None,
    turn: None,
    done: false,
});

/// A frame of the title was generated to.
pub(crate) fn generated() {
    if !on() {
        return;
    }
    let now = Instant::now();
    let mut turns = TURNS.lock().unwrap_or_else(|e| e.into_inner());
    if turns.generating.is_none() {
        turns.generating = Some(now);
    }
    turns.generated = Some(now);
}

fn take(plan: &Plan, place: usize) {
    let variant = plan.turns[place];
    MIDFRAME.store(if variant.midframe { 2 } else { 1 }, Relaxed);
    crate::dlssfg::ask(variant.each);
    let at = qpc();
    tracing::info!(
        target: "larp_gpu::fgab",
        "fgab variant qpc={at} turn={} of={} name={} each={} midframe={}",
        place + 1,
        plan.turns.len(),
        variant.name(),
        variant.each,
        u8::from(variant.midframe)
    );
    row(Row::Variant { qpc: at, turn: place + 1, name: variant.name(), each: variant.each, midframe: variant.midframe });
}

/// At each present of the title, before frame generation looks at what is
/// asked of it: the first variant once frames have been generated for the
/// plan's start without a break, then the next when the one in turn has had
/// its time; after the last the end of the run, as the title's own end
/// makes it (the pipelines made are kept).
pub(crate) fn tick() {
    let Some(plan) = plan() else { return };
    let now = Instant::now();
    let mut turns = TURNS.lock().unwrap_or_else(|e| e.into_inner());
    if turns.done {
        return;
    }
    match turns.turn {
        None => {
            // A break: no frame generated for a quarter of a second.
            if turns.generated.is_none_or(|last| now.duration_since(last) > Duration::from_millis(250)) {
                turns.generating = None;
                return;
            }
            if turns.generating.is_some_and(|since| now.duration_since(since) >= plan.start) {
                turns.turn = Some((0, now));
                take(plan, 0);
            }
        }
        Some((place, since)) => {
            if now.duration_since(since) < plan.each {
                return;
            }
            if place + 1 < plan.turns.len() {
                turns.turn = Some((place + 1, now));
                take(plan, place + 1);
                return;
            }
            turns.done = true;
            tracing::info!(target: "larp_gpu::fgab", "fgab done qpc={}; the test build ends the run", qpc());
            drop(turns);
            std::thread::sleep(Duration::from_millis(300));
            flush_rows();
            crate::pipeline::save_pipeline_cache();
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
            // SAFETY: ends this process, as the title's own end does.
            unsafe { TerminateProcess(GetCurrentProcess(), 0) };
        }
    }
}

/// What gives the next picture to the swap chain: `p` the title's present
/// (the first generated picture), `t` the pacer's timer, `m` the midframe
/// pacer among the next frame's lists, `c` the next present catching up, `f`
/// the title's own after a failed generation, `q` the present queue's pacer.
static HOW: AtomicU8 = AtomicU8::new(b'?');

pub(crate) fn how(by: u8) {
    HOW.store(by, Relaxed);
}

/// The picture about to be presented: its place among the frame's (the
/// title's own last), how many are generated, and whether on the present
/// queue; none: the host's plain present.
static PICTURE: AtomicU32 = AtomicU32::new(u32::MAX);

pub(crate) fn picture(place: usize, each: usize, on_queue: bool) {
    if !on() {
        return;
    }
    PICTURE.store((place as u32 & 0xff) | (each as u32 & 0xff) << 8 | u32::from(on_queue) << 16, Relaxed);
}

/// Right before a swap chain's Present: the line of the picture it shows.
pub(crate) fn presenting() {
    if !on() {
        return;
    }
    let at = qpc();
    let picture = PICTURE.swap(u32::MAX, Relaxed);
    let how = HOW.swap(b'?', Relaxed);
    if picture == u32::MAX {
        row(Row::Plain { qpc: at });
        return;
    }
    let on_queue = (picture >> 16 & 1) as u8;
    let how = if how == b'?' && on_queue == 1 { b'q' } else { how };
    row(Row::Shown { qpc: at, place: (picture & 0xff) as u8, each: (picture >> 8 & 0xff) as u8, how, on_queue });
}

/// The midframe pacer armed at a present of the title: the graphics command
/// lists of the frame before, the injection points and the splits.
pub(crate) fn armed(lists: usize, targets: &[usize], splits: &[f64]) {
    if !on() {
        return;
    }
    let targets: Vec<_> = targets.iter().map(|t| t.to_string()).collect();
    let splits: Vec<_> = splits.iter().map(|s| format!("{s:.3}")).collect();
    row(Row::Armed {
        qpc: qpc(),
        lists,
        targets: if targets.is_empty() { "-".to_owned() } else { targets.join("/") },
        splits: splits.join("/"),
    });
}

#[cfg(test)]
mod tests {
    use super::{Variant, order, parse_number, parse_variants};

    #[test]
    fn variants_are_rates_with_or_without_the_midframe_pacer() {
        let v = |each, midframe| Variant { each, midframe };
        assert_eq!(parse_variants(Some("2,2m,3, 3M;4x 4xm")), [v(1, false), v(1, true), v(2, false), v(2, true), v(3, false), v(3, true)]);
        assert_eq!(parse_variants(Some("1,7,m,off,6m")), [v(5, true)]);
        assert!(parse_variants(None).is_empty());
        assert_eq!(v(3, true).name(), "4m");
        assert_eq!(v(1, false).name(), "2");
    }

    #[test]
    fn every_other_round_is_reversed() {
        let v = |each| Variant { each, midframe: false };
        let turns = order(&[v(1), v(2), v(3)], 3);
        let each: Vec<_> = turns.iter().map(|t| t.each).collect();
        assert_eq!(each, [1, 2, 3, 3, 2, 1, 1, 2, 3]);
    }

    #[test]
    fn numbers_out_of_range_take_the_default() {
        assert_eq!(parse_number(Some("20"), 4, 120, 12), 20);
        assert_eq!(parse_number(Some("2"), 4, 120, 12), 12);
        assert_eq!(parse_number(Some("x"), 4, 120, 12), 12);
        assert_eq!(parse_number(None, 4, 120, 12), 12);
    }
}
