//! Fork test build (the 1.3.x hitch hunt; never upstream as is): a watcher
//! that records what every thread is doing while the title presents no
//! frame, and writes it to a file of its own when the gap turns out long.
//!
//! `LARP_HITCH_FILE=<path>` turns it on. `LARP_HITCH_MS` is the shortest
//! gap between two of the title's presents that is written (95 by default),
//! `LARP_HITCH_MOST` the most hitches written in a run (300).
//!
//! One thread looks every millisecond at when the title last presented
//! (`larp_gpu::hitch`, what the log's "times between presents" count).
//! At each present it keeps every thread's CPU time and the process's
//! counters. When the gap since the last present passes about one and a
//! half usual frames it takes the threads' stacks, the title's update,
//! render and submit threads first, then the threads that used CPU in the
//! gap, then the rest, and stops as soon as a present ends the gap. A long
//! gap is looked at again and again, further apart each time. Nothing is
//! named or written while the gap lasts: a second thread names the
//! addresses (dbghelp, `larp.pdb` beside `larp.exe`) and writes the file.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use larp_gpu::hitch::{self as probe, Counters, Pipelines, Stage, Wait};
use larp_loader::hitch_stacks::{CpuWatch, Taken, capture, describe, name_frame, refresh_symbols};

/// Looks at the threads in one gap at most.
const SAMPLES: usize = 10;
/// Threads of a look between the full ones: the title's three, and those
/// that used CPU.
const QUICK_THREADS: usize = 28;
/// Presents whose CPU times and counters are kept: what "usual" is taken over.
const KEPT_PRESENTS: usize = 33;
/// Draws a frame from which the title is taken to be in its world.
const WORLD_DRAWS: u64 = 300;
/// Stage events this long before a gap are in its report.
const BEFORE_US: u64 = 250_000;

/// What the watcher kept at a present.
struct AtPresent {
    cpu: Vec<(u32, u64)>,
    counters: Counters,
    draws: u64,
    waits: (u64, u64),
    pipelines: Pipelines,
}

/// One look at the threads during a gap.
struct Sample {
    /// Microseconds into the gap that it began and ended.
    at_us: u64,
    end_us: u64,
    /// The threads asked for, and whether a present cut the look short.
    asked: usize,
    cut: bool,
    full: bool,
    taken: Vec<Taken>,
    noted: Vec<String>,
    pipelines: Pipelines,
}

/// A gap long enough to write.
struct Hitch {
    number: u64,
    /// The presents the gap is between (`probe::now_us`), and the clock
    /// when the watcher saw the second.
    from_us: u64,
    to_us: u64,
    seen_us: u64,
    wall: SystemTime,
    /// The usual time between presents (median of the last 120) and the
    /// usual draws a frame.
    usual_us: u64,
    draws_usual: u64,
    draws_gap: u64,
    presents: u64,
    /// When the watcher first saw a game tick (0: none yet).
    first_tick_us: u64,
    stages: Vec<(Stage, u32, Vec<u64>)>,
    waits: Vec<Wait>,
    /// Pipeline waits (count, µs) in the gap, and a usual frame's.
    waits_gap: (u64, u64),
    waits_usual: (f64, f64),
    pipelines_before: Pipelines,
    pipelines_after: Pipelines,
    /// Counters at the gap's two ends, and a usual frame's change.
    before: Counters,
    after: Counters,
    usual: Option<(Counters, Counters, u64)>,
    /// Each thread's CPU time (µs) in the gap, and in a usual frame.
    cpu: Vec<(u32, u64, f64)>,
    /// The title's update, render and submit threads.
    key: [u32; 3],
    samples: Vec<Sample>,
    /// Gaps looked at so far that ended too soon to write.
    short: u64,
}

enum Message {
    Hitch(Box<Hitch>),
    Status(String),
}

/// Starts the watcher if `LARP_HITCH_FILE` names a file.
pub fn start() {
    let Some(path) = std::env::var_os("LARP_HITCH_FILE").filter(|p| !p.is_empty()) else {
        return;
    };
    let number = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default)
    };
    let least_us = number("LARP_HITCH_MS", 95).clamp(20, 60_000) * 1000;
    let most = number("LARP_HITCH_MOST", 300);
    let file = match std::fs::File::create(&path) {
        Ok(file) => file,
        Err(e) => {
            tracing::warn!(
                "hitch watcher: off, {} cannot be written: {e}",
                std::path::Path::new(&path).display()
            );
            return;
        }
    };
    let (to_writer, from_watcher) = channel();
    let writer = std::thread::Builder::new()
        .name("larp-hitch-write".into())
        .spawn(move || write(file, from_watcher));
    let watcher = std::thread::Builder::new()
        .name("larp-hitch-watch".into())
        .spawn(move || watch(least_us, most, to_writer));
    match (writer, watcher) {
        (Ok(_), Ok(_)) => tracing::info!(
            "hitch watcher: on (fork test build): every thread's stack while the title presents no frame, written for \
             gaps of {} ms or more",
            least_us / 1000
        ),
        _ => tracing::warn!("hitch watcher: off, its threads could not be started"),
    }
}

fn median(of: &VecDeque<u32>) -> Option<u64> {
    if of.len() < 8 {
        return None;
    }
    let mut sorted: Vec<u32> = of.iter().copied().collect();
    sorted.sort_unstable();
    Some(u64::from(sorted[sorted.len() / 2]))
}

/// The gap under way, once it is looked at.
struct Gap {
    samples: Vec<Sample>,
    next_us: u64,
}

fn watch(least_us: u64, most: u64, to_writer: Sender<Message>) {
    let mut cpu = CpuWatch::new();
    let mut refreshed = Instant::now();
    let mut status = Instant::now();
    let (mut seen, mut last_us, _) = probe::last(Stage::Counted);
    let mut intervals: VecDeque<u32> = VecDeque::with_capacity(121);
    let mut kept: VecDeque<AtPresent> = VecDeque::with_capacity(KEPT_PRESENTS + 1);
    let mut gap: Option<Gap> = None;
    let (mut written, mut short, mut longest_us) = (0u64, 0u64, 0u64);
    let mut by_size = [0u64; 5];
    // When the watcher first saw a game tick (0: none yet).
    let mut first_tick_us = 0u64;
    let mut clock_moved = 0u64;
    loop {
        std::thread::sleep(Duration::from_millis(1));
        let (n, _, _) = probe::last(Stage::Counted);
        let now = probe::now_us();
        if now.saturating_sub(clock_moved) >= 5_000 {
            // The wait notes' clock to 5 ms, so their "for N ms" says when
            // a wait began within the gap.
            probe::keep_note_clock();
            clock_moved = now;
        }
        let usual_us = median(&intervals).unwrap_or(33_333);
        if n != seen {
            // Presents since the last look: the first of them ends the gap.
            let new = probe::times(Stage::Counted, last_us + 1);
            let at_present = AtPresent {
                cpu: cpu.times(),
                counters: probe::counters(),
                draws: probe::draws(),
                waits: probe::waits(),
                pipelines: probe::pipelines(),
            };
            if first_tick_us == 0 && probe::last(Stage::TickBegin).0 != 0 {
                first_tick_us = now;
            }
            let ended = new.first().copied().unwrap_or(now);
            let length = if last_us == 0 {
                0
            } else {
                ended.saturating_sub(last_us)
            };
            if let Some(g) = gap.take() {
                let in_world = usual_draws(&kept).is_some_and(|d| d >= WORLD_DRAWS);
                if length >= least_us.max(usual_us * 7 / 4)
                    && in_world
                    && written < most
                    && !g.samples.is_empty()
                {
                    written += 1;
                    longest_us = longest_us.max(length);
                    by_size[size_class(length)] += 1;
                    let hitch = hitch(
                        written,
                        (last_us, ended, now),
                        usual_us,
                        n,
                        first_tick_us,
                        &kept,
                        &at_present,
                        g.samples,
                        short,
                    );
                    if to_writer.send(Message::Hitch(Box::new(hitch))).is_err() {
                        return;
                    }
                } else {
                    short += 1;
                }
            }
            for at in &new {
                if last_us != 0 {
                    if intervals.len() == 120 {
                        intervals.pop_front();
                    }
                    intervals.push_back(at.saturating_sub(last_us).min(u64::from(u32::MAX)) as u32);
                }
                last_us = *at;
            }
            seen = n;
            if kept.len() == KEPT_PRESENTS {
                kept.pop_front();
            }
            kept.push_back(at_present);
            if refreshed.elapsed() >= Duration::from_secs(5) {
                // Threads come and go: the list is read again at a present
                // (reading it takes tens of ms: every thread of the PC).
                cpu.refresh();
                refreshed = Instant::now();
            }
            if status.elapsed() >= Duration::from_secs(30) {
                status = Instant::now();
                let line = format!(
                    "watching: {n} presents so far, usual time between presents {:.1} ms, usual draws a frame {}, {written} \
                     hitches written (95-150 ms: {}, 150-250: {}, 250-500: {}, 500-1000: {}, over 1 s: {}; longest {:.1} \
                     ms), {short} gaps looked at that ended sooner",
                    usual_us as f64 / 1e3,
                    usual_draws(&kept).unwrap_or(0),
                    by_size[0],
                    by_size[1],
                    by_size[2],
                    by_size[3],
                    by_size[4],
                    longest_us as f64 / 1e3,
                );
                if to_writer.send(Message::Status(line)).is_err() {
                    return;
                }
            }
            continue;
        }
        if last_us == 0 || kept.is_empty() {
            continue;
        }
        let since = now.saturating_sub(last_us);
        // The first look: one and a half usual frames and a little, at
        // least 60 ms (a frame that only missed its tick is not looked at).
        let first_us = (usual_us * 3 / 2 + 12_000).max(60_000);
        let due = gap.as_ref().map_or(first_us, |g| g.next_us);
        if since < due || written >= most {
            continue;
        }
        if gap.as_ref().is_some_and(|g| g.samples.len() >= SAMPLES) {
            continue;
        }
        probe::keep_note_clock();
        clock_moved = probe::now_us();
        let g = gap.get_or_insert_with(|| Gap {
            samples: Vec::with_capacity(SAMPLES),
            next_us: first_us,
        });
        // The title's three threads, then those that used CPU in the gap,
        // most first, then the rest (every third look and the first).
        let full = g.samples.len().is_multiple_of(3);
        let key = key_threads();
        let before = &kept.back().expect("checked above").cpu;
        let mut used: Vec<(u32, u64)> = cpu
            .times()
            .into_iter()
            .map(|(id, us)| {
                (
                    id,
                    us.saturating_sub(before.iter().find(|b| b.0 == id).map_or(us, |b| b.1)),
                )
            })
            .collect();
        used.sort_by_key(|u| std::cmp::Reverse(u.1));
        let mut order: Vec<u32> = key.iter().copied().filter(|&id| id != 0).collect();
        for &(id, us) in &used {
            if !order.contains(&id) && (full || (us >= 1_000 && order.len() < QUICK_THREADS)) {
                order.push(id);
            }
        }
        let began = probe::now_us();
        let stop = || probe::last(Stage::Counted).0 != seen;
        let taken = capture(&order, &stop);
        let ended = probe::now_us();
        let cut = taken.len() < order.len() && stop();
        g.samples.push(Sample {
            at_us: began.saturating_sub(last_us),
            end_us: ended.saturating_sub(last_us),
            asked: order.len(),
            cut,
            full,
            taken,
            noted: probe::noted_waits(),
            pipelines: probe::pipelines(),
        });
        // The next look: half as long again into the gap, and at least
        // 25 ms after this one ended.
        g.next_us = (since * 3 / 2).max(ended.saturating_sub(last_us) + 25_000);
    }
}

fn size_class(us: u64) -> usize {
    match us / 1000 {
        0..150 => 0,
        150..250 => 1,
        250..500 => 2,
        500..1000 => 3,
        _ => 4,
    }
}

/// The title's update, render and submit threads, as the stages last saw them.
fn key_threads() -> [u32; 3] {
    let submit = match probe::last(Stage::PresentBegin).2 {
        0 => probe::last(Stage::SubmitBegin).2,
        thread => thread,
    };
    [
        probe::last(Stage::TickBegin).2,
        probe::last(Stage::TokenPosted).2,
        submit,
    ]
}

/// Draws a frame over the presents kept.
fn usual_draws(kept: &VecDeque<AtPresent>) -> Option<u64> {
    let (first, last) = (kept.front()?, kept.back()?);
    (kept.len() >= 2).then(|| last.draws.saturating_sub(first.draws) / (kept.len() as u64 - 1))
}

#[allow(clippy::too_many_arguments)]
fn hitch(
    number: u64,
    (from_us, to_us, seen_us): (u64, u64, u64),
    usual_us: u64,
    presents: u64,
    first_tick_us: u64,
    kept: &VecDeque<AtPresent>,
    after: &AtPresent,
    samples: Vec<Sample>,
    short: u64,
) -> Hitch {
    let before = kept
        .back()
        .expect("the watcher looks only with a present kept");
    let oldest = kept.front().expect("as above");
    let frames = kept.len() as u64 - 1;
    let since = from_us.saturating_sub(BEFORE_US);
    let stages = probe::ALL_STAGES
        .iter()
        .map(|&stage| {
            (
                stage,
                probe::last(stage).2,
                probe::times(stage, since)
                    .into_iter()
                    .filter(|&at| at <= seen_us)
                    .collect(),
            )
        })
        .collect();
    let cpu = after
        .cpu
        .iter()
        .map(|&(id, us)| {
            let was = before.cpu.iter().find(|b| b.0 == id).map_or(us, |b| b.1);
            let usual = match (frames, oldest.cpu.iter().find(|b| b.0 == id)) {
                (1.., Some(old)) => was.saturating_sub(old.1) as f64 / frames as f64,
                _ => 0.0,
            };
            (id, us.saturating_sub(was), usual)
        })
        .collect();
    let per_frame = |now: u64, old: u64| {
        if frames == 0 {
            0.0
        } else {
            now.saturating_sub(old) as f64 / frames as f64
        }
    };
    Hitch {
        number,
        from_us,
        to_us,
        seen_us,
        wall: SystemTime::now(),
        usual_us,
        draws_usual: usual_draws(kept).unwrap_or(0),
        draws_gap: after.draws.saturating_sub(before.draws),
        presents,
        first_tick_us,
        stages,
        waits: probe::waits_since(from_us),
        waits_gap: (
            after.waits.0.saturating_sub(before.waits.0),
            after.waits.1.saturating_sub(before.waits.1),
        ),
        waits_usual: (
            per_frame(before.waits.0, oldest.waits.0),
            per_frame(before.waits.1, oldest.waits.1),
        ),
        pipelines_before: before.pipelines,
        pipelines_after: after.pipelines,
        before: before.counters,
        after: after.counters,
        usual: (frames != 0).then_some((oldest.counters, before.counters, frames)),
        cpu,
        key: key_threads(),
        samples,
        short,
    }
}

/// Names of threads and of addresses, kept across hitches: most stacks are
/// the same from one look to the next.
#[derive(Default)]
struct Names {
    threads: HashMap<u32, (String, String)>,
    frames: HashMap<(u64, bool), String>,
}

impl Names {
    fn thread(&mut self, id: u32) -> &(String, String) {
        self.threads
            .entry(id)
            .or_insert_with(|| describe(id).unwrap_or_else(|| ("(ended)".into(), "?".into())))
    }

    fn frame(&mut self, pc: u64, first: bool) -> &str {
        self.frames
            .entry((pc, first))
            .or_insert_with(|| name_frame(pc, usize::from(!first)))
    }
}

fn write(mut file: std::fs::File, from_watcher: Receiver<Message>) {
    let mut names = Names::default();
    let symbols = refresh_symbols();
    let _ = writeln!(
        file,
        "larp hitch watcher (fork test build). Symbols: {}. Times are ms; a gap is the time between two of the title's \
         presents as the log's \"times between presents\" line counts them.",
        if symbols {
            "dbghelp"
        } else {
            "none (module+offset only)"
        }
    );
    let _ = file.flush();
    for message in from_watcher {
        match message {
            Message::Status(line) => {
                let _ = writeln!(file, "{} {line}", clock(SystemTime::now()));
            }
            Message::Hitch(hitch) => {
                refresh_symbols();
                let text = report(&hitch, &mut names);
                let _ = file.write_all(text.as_bytes());
                tracing::info!(
                    "hitch watcher: hitch {}: {:.1} ms between presents (usual {:.1}), {} looks at the threads, in the \
                     hitch file",
                    hitch.number,
                    (hitch.to_us - hitch.from_us) as f64 / 1e3,
                    hitch.usual_us as f64 / 1e3,
                    hitch.samples.len()
                );
            }
        }
        let _ = file.flush();
    }
}

/// `HH:MM:SS.mmm` UTC, as the log's lines begin.
fn clock(at: SystemTime) -> String {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (s, ms) = (since.as_secs() % 86_400, since.subsec_millis());
    format!("{:02}:{:02}:{:02}.{ms:03}Z", s / 3600, s / 60 % 60, s % 60)
}

fn ms(us: u64) -> f64 {
    us as f64 / 1e3
}

fn report(h: &Hitch, names: &mut Names) -> String {
    let mut out = String::with_capacity(128 << 10);
    let length = h.to_us - h.from_us;
    let _ = writeln!(
        out,
        "\n=== hitch {}: {:.1} ms between presents, seen at {} (present {}); usual {:.1} ms; {:.1} s after the first game \
         tick; draws in the gap {} (usual {} a frame); {} gaps looked at before that ended sooner",
        h.number,
        ms(length),
        clock(h.wall),
        h.presents,
        ms(h.usual_us),
        if h.first_tick_us == 0 {
            -1.0
        } else {
            h.to_us.saturating_sub(h.first_tick_us) as f64 / 1e6
        },
        h.draws_gap,
        h.draws_usual,
        h.short,
    );
    // The frame's stages around the gap, each event's time counted from the
    // present the gap began at (negative: before it).
    let rel = |at: u64| (at as f64 - h.from_us as f64) / 1e3;
    let _ = writeln!(
        out,
        "stages, ms from the present the gap began at (the gap ends at {:.1}; the watcher saw it at {:.1}):",
        ms(length),
        rel(h.seen_us)
    );
    for (stage, thread, times) in &h.stages {
        let name = probe::STAGE_NAMES[*stage as usize];
        let _ = write!(out, "  {name:<17} thread {thread:<6}");
        if *stage == Stage::Executed {
            // Many a frame: how many in the gap, the first and last, and
            // the longest time without one.
            let inside: Vec<u64> = times
                .iter()
                .copied()
                .filter(|&at| at > h.from_us && at <= h.to_us)
                .collect();
            let mut longest = (0u64, 0u64);
            let mut before = h.from_us;
            for &at in inside.iter().chain([&h.to_us]) {
                if at - before > longest.0 {
                    longest = (at - before, before);
                }
                before = at;
            }
            let _ = writeln!(
                out,
                " {} in the gap{}; longest time without one {:.1} ms, from {:.1}",
                inside.len(),
                match (inside.first(), inside.last()) {
                    (Some(&first), Some(&last)) =>
                        format!(", first at {:.1}, last at {:.1}", rel(first), rel(last)),
                    _ => String::new(),
                },
                ms(longest.0),
                rel(longest.1),
            );
            continue;
        }
        for at in times {
            let _ = write!(out, " {:.1}", rel(*at));
        }
        let _ = writeln!(out);
    }
    // Pipeline waits of title threads.
    let (pb, pa) = (&h.pipelines_before, &h.pipelines_after);
    let _ = writeln!(
        out,
        "pipeline waits of title threads in the gap: {} taking {:.1} ms (usual a frame: {:.2} taking {:.2} ms); made by the \
         waiting thread in the gap: {} from a blob ({:.1} ms in the driver), {} compiled ({:.1} ms); queued or being \
         made: {} before, {} after",
        h.waits_gap.0,
        ms(h.waits_gap.1),
        h.waits_usual.0,
        h.waits_usual.1 / 1e3,
        pa.from_blob.0.saturating_sub(pb.from_blob.0),
        pa.from_blob.1 - pb.from_blob.1,
        pa.compiled.0.saturating_sub(pb.compiled.0),
        pa.compiled.1 - pb.compiled.1,
        pb.waiting,
        pa.waiting,
    );
    for wait in &h.waits {
        let _ = writeln!(
            out,
            "  wait of {:.1} ms ended at {:.1} on thread {}: {} pipeline {}, {}; {} being made then",
            ms(wait.us),
            rel(wait.ended_us),
            wait.thread,
            if wait.compute { "compute" } else { "graphics" },
            wait.key,
            match (wait.made_here, wait.from_blob) {
                (true, Some(true)) => format!(
                    "made by this thread from its blob, {:.1} ms in the driver",
                    ms(wait.driver_us)
                ),
                (true, Some(false)) => format!(
                    "made by this thread, compiled, {:.1} ms in the driver",
                    ms(wait.driver_us)
                ),
                (true, None) => "made by this thread, nothing created".to_owned(),
                (false, _) => "made by a worker".to_owned(),
            },
            wait.being_made,
        );
    }
    // The process's counters over the gap, beside a usual frame's.
    let (b, a) = (&h.before, &h.after);
    let usual = |pick: fn(&Counters) -> u64| match &h.usual {
        Some((old, new, frames)) => format!(
            "{:.1}",
            pick(new).saturating_sub(pick(old)) as f64 / *frames as f64
        ),
        None => "?".to_owned(),
    };
    let _ = writeln!(
        out,
        "process in the gap (usual a frame): page faults {} ({}); reads {} ({}) of {:.2} MB; writes {} ({}) of {:.2} MB; \
         other device calls {} ({}); private memory {:+.1} MB to {:.0} MB; working set {:+.1} MB to {:.0} MB; the PC's \
         free memory {:+.1} MB to {:.0} MB, free commit {:.0} MB",
        a.page_faults.saturating_sub(b.page_faults),
        usual(|c| c.page_faults),
        a.reads.saturating_sub(b.reads),
        usual(|c| c.reads),
        a.read_bytes.saturating_sub(b.read_bytes) as f64 / 1048576.0,
        a.writes.saturating_sub(b.writes),
        usual(|c| c.writes),
        a.written_bytes.saturating_sub(b.written_bytes) as f64 / 1048576.0,
        a.others.saturating_sub(b.others),
        usual(|c| c.others),
        (a.private as f64 - b.private as f64) / 1048576.0,
        a.private as f64 / 1048576.0,
        (a.working_set as f64 - b.working_set as f64) / 1048576.0,
        a.working_set as f64 / 1048576.0,
        (a.free_ram as f64 - b.free_ram as f64) / 1048576.0,
        a.free_ram as f64 / 1048576.0,
        a.free_commit as f64 / 1048576.0,
    );
    // CPU time by thread over the gap: who worked while no frame came.
    let mut cpu: Vec<&(u32, u64, f64)> = h
        .cpu
        .iter()
        .filter(|c| c.1 >= 1_000 || c.2 >= 1_000.0)
        .collect();
    cpu.sort_by_key(|c| std::cmp::Reverse(c.1));
    let all: u64 = h.cpu.iter().map(|c| c.1).sum();
    let all_usual: f64 = h.cpu.iter().map(|c| c.2).sum();
    let _ = writeln!(
        out,
        "CPU time in the gap, all threads {:.1} ms ({:.1} cores busy; a usual frame takes {:.1} ms of CPU, {:.1} cores); \
         by thread, 1 ms or more (ms in the gap, share of the gap, ms in a usual frame):",
        ms(all),
        all as f64 / length.max(1) as f64,
        all_usual / 1e3,
        all_usual / h.usual_us.max(1) as f64,
    );
    for &&(id, us, usual) in cpu.iter().take(48) {
        let what = role(id, &h.key);
        let (name, start) = names.thread(id).clone();
        let _ = writeln!(
            out,
            "  thread {id:<6} {:>8.1} ms {:>4.0}%  usual {:>6.1}  \"{name}\" start {start}{what}",
            ms(us),
            us as f64 * 100.0 / length.max(1) as f64,
            usual / 1e3,
        );
    }
    // The looks at the threads. Threads whose stacks are the same are
    // written once, and a stack the thread had at the look before is not
    // written again.
    let mut last: HashMap<u32, Vec<u64>> = HashMap::new();
    for (i, sample) in h.samples.iter().enumerate() {
        let _ = writeln!(
            out,
            "look {} at {:.1} ms into the gap, until {:.1}: {} of {} threads{}{}; queued or being made {}, being made now {}",
            i + 1,
            ms(sample.at_us),
            ms(sample.end_us),
            sample.taken.len(),
            sample.asked,
            if sample.full {
                ""
            } else {
                " (the title's and the busy ones only)"
            },
            if sample.cut {
                ", cut short by the present"
            } else {
                ""
            },
            sample.pipelines.waiting,
            sample.pipelines.making,
        );
        for line in &sample.noted {
            let _ = writeln!(out, "  noted: {line}");
        }
        let mut groups: Vec<(&Vec<u64>, Vec<&Taken>)> = Vec::new();
        let mut same: Vec<u32> = Vec::new();
        for taken in &sample.taken {
            if i != 0
                && last.get(&taken.id) == Some(&taken.frames)
                && role(taken.id, &h.key).is_empty()
            {
                same.push(taken.id);
                continue;
            }
            match groups.iter_mut().find(|g| g.0 == &taken.frames) {
                Some(group) => group.1.push(taken),
                None => groups.push((&taken.frames, vec![taken])),
            }
        }
        for (frames, threads) in &groups {
            for taken in threads {
                let (name, start) = names.thread(taken.id).clone();
                let used = h.cpu.iter().find(|c| c.0 == taken.id).map_or(0, |c| c.1);
                let _ = writeln!(
                    out,
                    "  thread {} \"{name}\" start {start} priority {} (base {}){} taken at {:.1} ms; CPU in the gap {:.1} ms",
                    taken.id,
                    taken.priority,
                    taken.base_priority,
                    role(taken.id, &h.key),
                    ms(sample.at_us + taken.at_us),
                    ms(used),
                );
            }
            for (depth, &pc) in frames.iter().enumerate() {
                let _ = writeln!(out, "    #{depth:<2} {}", names.frame(pc, depth == 0));
            }
        }
        if !same.is_empty() {
            let _ = writeln!(out, "  as at the look before: threads {same:?}");
        }
        for taken in &sample.taken {
            last.insert(taken.id, taken.frames.clone());
        }
    }
    out
}

/// ` [update thread]` and the like for the title's three.
fn role(id: u32, key: &[u32; 3]) -> &'static str {
    match key.iter().position(|&k| k == id && id != 0) {
        Some(0) => " [update thread]",
        Some(1) => " [render thread]",
        Some(2) => " [submit thread]",
        _ => "",
    }
}
