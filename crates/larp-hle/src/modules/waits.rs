//! The title's `Sleep`, passed to the host with the call's place in the
//! title noted for the frame's waits (`larp_gpu::framewaits`): its
//! polls sleep where its render thread ends a frame and where one of its
//! pools has run out, and only the place tells those apart.
//!
//! The title's `Sleep(1)` to `Sleep(10)` are also timed, always, to tell
//! a machine whose short sleeps come back several milliseconds late
//! ([`ShortSleeps`]): a warning in the log names it once.
//!
//! The optional `LARP_WAIT_SPIN_US` setting lets all title-imported non-alertable single-object waits poll briefly
//! before blocking; it has no caller-RVA filter. It is off by default; see the FAQ before enabling it.
#![allow(non_snake_case)]

use std::hint::spin_loop;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    WaitForSingleObject as host_wait_for_single_object,
    WaitForSingleObjectEx as host_wait_for_single_object_ex,
};

use crate::{HleModule, hle_export, runtime};

/// `Sleep(ms)`: the return address is the place, and it is on the stack
/// only here, before any frame of ours.
#[unsafe(naked)]
extern "system" fn Sleep(_ms: u32) {
    core::arch::naked_asm!("mov rdx, [rsp]", "jmp {from}", from = sym sleep_from)
}

/// `Sleep(ms)` called from `caller`.
extern "system" fn sleep_from(ms: u32, caller: usize) {
    // An offset past the image's end is a caller above the title, and
    // reads as one.
    let place = runtime::main_image()
        .and_then(|base| caller.checked_sub(base))
        .unwrap_or(0);
    let timed = SHORT_SLEEP_MS.contains(&ms) && !SLOW_SLEEPS_TOLD.load(Relaxed);
    larp_gpu::framewaits::title_sleep(place, ms, || {
        let began = timed.then(Instant::now);
        // SAFETY: plain wait.
        unsafe { windows_sys::Win32::System::Threading::Sleep(ms) };
        if let Some(began) = began {
            short_sleep_returned(ms, began.elapsed());
        }
    });
}

/// The sleeps that are timed: the few milliseconds of the title's polls
/// and waits (not `Sleep(0)`, its spin on a fence's memory).
const SHORT_SLEEP_MS: RangeInclusive<u32> = 1..=10;

/// A short sleep that returns this much later than it asked is late. With
/// the millisecond timer larp asks for (`runtime::use_console_timers`), a
/// `Sleep(1)` takes 1.5 to 2.6 ms; on the machines of #4068 the title's short
/// sleeps took 7 to 8 ms (`Sleep(1)` 8.1 ms, `Sleep(2)` 7.4 ms, `Sleep(4)`
/// 8.2 ms on average).
const LATE_BY: Duration = Duration::from_millis(3);

/// Short sleeps judged together: one late sleep is a thread that waited
/// for a processor, more than half of these is the machine's timer.
const SHORT_SLEEP_WINDOW: u32 = 1000;

/// Whether the warning has been written: then nothing more is timed.
static SLOW_SLEEPS_TOLD: AtomicBool = AtomicBool::new(false);

static SHORT_SLEEPS: Mutex<ShortSleeps> = Mutex::new(ShortSleeps::new());

/// The title's short sleeps since the last window was judged.
#[derive(Debug, PartialEq)]
struct ShortSleeps {
    calls: u32,
    late: u32,
    asked_ms: u64,
    slept_us: u64,
}

/// A window of short sleeps more than half of which came back late.
#[derive(Debug, PartialEq)]
struct SlowSleeps {
    calls: u32,
    late: u32,
    /// The milliseconds asked for and slept, on average.
    asked_ms: f64,
    slept_ms: f64,
}

impl ShortSleeps {
    const fn new() -> Self {
        Self {
            calls: 0,
            late: 0,
            asked_ms: 0,
            slept_us: 0,
        }
    }

    /// A short sleep asked for `asked_ms` and took `slept`. At the end of a
    /// window: the window, if it was slow; the next window starts empty.
    fn note(&mut self, asked_ms: u32, slept: Duration) -> Option<SlowSleeps> {
        self.calls += 1;
        self.asked_ms += u64::from(asked_ms);
        self.slept_us += slept.as_micros() as u64;
        if slept > Duration::from_millis(u64::from(asked_ms)) + LATE_BY {
            self.late += 1;
        }
        if self.calls < SHORT_SLEEP_WINDOW {
            return None;
        }
        let window = std::mem::replace(self, Self::new());
        (window.late * 2 > window.calls).then(|| SlowSleeps {
            calls: window.calls,
            late: window.late,
            asked_ms: window.asked_ms as f64 / f64::from(window.calls),
            slept_ms: window.slept_us as f64 / 1e3 / f64::from(window.calls),
        })
    }
}

/// The title's `Sleep(asked_ms)`, a short one, took `slept`.
fn short_sleep_returned(asked_ms: u32, slept: Duration) {
    let slow = SHORT_SLEEPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .note(asked_ms, slept);
    let Some(slow) = slow else { return };
    if SLOW_SLEEPS_TOLD.swap(true, Relaxed) {
        return;
    }
    tracing::warn!(
        "the title's short sleeps come back late: {} of its last {} Sleep(1) to Sleep(10) calls returned more than {} ms \
         after the time they asked for ({:.1} ms asked, {:.1} ms slept on average). Crackling, slowed audio and slow motion \
         from the first minute have come with sleeps like these (#4068). On two AMD systems, setting the BIOS option Global \
         C-state control back to Auto fixed them; see docs/troubleshooting-and-crashes.md",
        slow.late,
        slow.calls,
        LATE_BY.as_millis(),
        slow.asked_ms,
        slow.slept_ms,
    );
}

/// Maximum spin window accepted from the environment. Longer windows
/// have already shown diminishing returns and can steal time from workers.
const MAX_WAIT_SPIN_US: u32 = 200;

/// Poll cadence while the title's wait is in its short spin window.
const WAIT_POLL_INTERVAL: Duration = Duration::from_micros(1);

/// Parse the opt-in spin window, keeping malformed values and unset values off.
fn parse_wait_spin_us(raw: Option<&str>) -> u32 {
    raw.and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0)
        .min(MAX_WAIT_SPIN_US)
}

/// The spin window is fixed at module initialization, before title imports are resolved.
fn wait_spin_us() -> u32 {
    static SPIN_US: OnceLock<u32> = OnceLock::new();
    *SPIN_US.get_or_init(|| {
        let raw = std::env::var("LARP_WAIT_SPIN_US").ok();
        let requested = raw
            .as_deref()
            .and_then(|value| value.trim().parse::<u32>().ok());
        let spin_us = parse_wait_spin_us(raw.as_deref());

        if let Some(requested) = requested {
            if requested > MAX_WAIT_SPIN_US {
                tracing::warn!(
                    requested_us = requested,
                    max_us = MAX_WAIT_SPIN_US,
                    "LARP_WAIT_SPIN_US was clamped"
                );
            }
        } else if raw.is_some() {
            tracing::warn!("invalid LARP_WAIT_SPIN_US; wait polling remains disabled");
        }

        if spin_us != 0 {
            tracing::info!(
                spin_us,
                "opt-in title wait polling enabled (non-alertable single-object waits)"
            );
        }
        spin_us
    })
}

/// Poll a waitable object briefly before making the requested blocking wait.
///
/// A zero-timeout wait is not a peek: if the object is signaled, the call
/// performs the normal acquisition/auto-reset and that result belongs to
/// the caller. Only WAIT_TIMEOUT is safe to retry. If the object is signaled
/// after the last poll, it remains signaled for the final blocking wait.
///
/// A finite timeout can be extended by the spin window plus one in-flight poll;
/// INFINITE remains infinite because internal WAIT_TIMEOUT results are never returned.
#[inline]
fn wait_with_spin(timeout_ms: u32, spin_us: u32, mut wait: impl FnMut(u32) -> u32) -> u32 {
    if timeout_ms == 0 || spin_us == 0 {
        return wait(timeout_ms);
    }

    let deadline = Instant::now() + Duration::from_micros(u64::from(spin_us));
    let mut first_poll = true;
    loop {
        if !first_poll && Instant::now() >= deadline {
            break;
        }
        first_poll = false;

        let result = wait(0);
        if result != WAIT_TIMEOUT {
            return result;
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }

        let next_poll = now + WAIT_POLL_INTERVAL;
        while {
            let now = Instant::now();
            now < next_poll && now < deadline
        } {
            spin_loop();
        }
    }

    wait(timeout_ms)
}

/// Alertable waits are passed straight through so APC delivery remains exactly
/// the host API's responsibility.
#[inline]
fn wait_ex_with_spin(
    timeout_ms: u32,
    spin_us: u32,
    alertable: i32,
    mut wait: impl FnMut(u32, i32) -> u32,
) -> u32 {
    if alertable != 0 {
        return wait(timeout_ms, alertable);
    }

    wait_with_spin(timeout_ms, spin_us, |timeout| wait(timeout, alertable))
}

/// The title's WaitForSingleObject, with the optional poll-before-block path.
extern "system" fn WaitForSingleObject(handle: HANDLE, timeout_ms: u32) -> u32 {
    wait_with_spin(timeout_ms, wait_spin_us(), |timeout| unsafe {
        host_wait_for_single_object(handle, timeout)
    })
}

/// The title's WaitForSingleObjectEx; alertable waits are never polled.
extern "system" fn WaitForSingleObjectEx(handle: HANDLE, timeout_ms: u32, alertable: i32) -> u32 {
    wait_ex_with_spin(
        timeout_ms,
        wait_spin_us(),
        alertable,
        |timeout, alertable| unsafe { host_wait_for_single_object_ex(handle, timeout, alertable) },
    )
}

pub(crate) fn module() -> HleModule {
    let mut exports = vec![hle_export!(Sleep)];
    // Do not install wait hooks at all unless explicitly enabled. The default
    // path therefore adds no per-wait branch or atomic read.
    if wait_spin_us() != 0 {
        exports.push(hle_export!(WaitForSingleObject));
        exports.push(hle_export!(WaitForSingleObjectEx));
    }

    HleModule {
        name: "waits",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-synch-*"],
        exports,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, ReleaseMutex, SetEvent,
    };

    /// One full window of short sleeps: `late` of them slept `slept_late`,
    /// the rest `slept_on_time`, all asking for `asked_ms`.
    fn window(
        sleeps: &mut ShortSleeps,
        asked_ms: u32,
        late: u32,
        slept_late: Duration,
        slept_on_time: Duration,
    ) -> Option<SlowSleeps> {
        for i in 0..SHORT_SLEEP_WINDOW - 1 {
            let slept = if i < late { slept_late } else { slept_on_time };
            assert_eq!(
                sleeps.note(asked_ms, slept),
                None,
                "judged before the window ended"
            );
        }
        let slept = if late == SHORT_SLEEP_WINDOW {
            slept_late
        } else {
            slept_on_time
        };
        sleeps.note(asked_ms, slept)
    }

    #[test]
    fn short_sleeps_that_return_on_time_are_not_slow() {
        let mut sleeps = ShortSleeps::new();
        // A healthy machine: Sleep(1) takes 1.5 to 2.6 ms.
        let on_time = Duration::from_micros(2_600);
        assert_eq!(window(&mut sleeps, 1, 0, on_time, on_time), None);
        // A few threads that waited long for a processor.
        let preempted = Duration::from_millis(30);
        assert_eq!(window(&mut sleeps, 1, 100, preempted, on_time), None);
        // The window was judged and the next one starts empty.
        assert_eq!(sleeps, ShortSleeps::new());
    }

    #[test]
    fn short_sleeps_of_a_late_timer_are_slow() {
        // #4068: Sleep(1) took 8.1 ms on average.
        let mut sleeps = ShortSleeps::new();
        let slow = window(
            &mut sleeps,
            1,
            SHORT_SLEEP_WINDOW,
            Duration::from_micros(8_100),
            Duration::ZERO,
        )
        .expect("a slow window");
        assert_eq!(
            (slow.calls, slow.late),
            (SHORT_SLEEP_WINDOW, SHORT_SLEEP_WINDOW)
        );
        assert!((slow.asked_ms - 1.0).abs() < 1e-9);
        assert!((slow.slept_ms - 8.1).abs() < 1e-9);
        // Sleep(4) at 8.2 ms is late too: 4.2 ms past what it asked for.
        let slow = window(
            &mut sleeps,
            4,
            SHORT_SLEEP_WINDOW,
            Duration::from_micros(8_200),
            Duration::ZERO,
        );
        assert!(slow.is_some());
    }

    #[test]
    fn late_is_more_than_three_ms_past_the_time_asked_for() {
        let mut sleeps = ShortSleeps::new();
        let just_on_time = Duration::from_millis(10 + 3);
        assert_eq!(window(&mut sleeps, 10, 0, just_on_time, just_on_time), None);
        let just_late = just_on_time + Duration::from_micros(1);
        assert!(window(&mut sleeps, 10, SHORT_SLEEP_WINDOW, just_late, just_late).is_some());
    }

    #[test]
    fn a_window_is_slow_only_when_more_than_half_is_late() {
        let mut sleeps = ShortSleeps::new();
        let (late, on_time) = (Duration::from_millis(8), Duration::from_millis(2));
        let half = SHORT_SLEEP_WINDOW / 2;
        assert_eq!(window(&mut sleeps, 1, half, late, on_time), None);
        let slow = window(&mut sleeps, 1, half + 1, late, on_time).expect("a slow window");
        assert_eq!(slow.late, half + 1);
    }

    #[test]
    fn only_short_sleeps_are_timed() {
        assert!(!SHORT_SLEEP_MS.contains(&0));
        assert!(SHORT_SLEEP_MS.contains(&1));
        assert!(SHORT_SLEEP_MS.contains(&10));
        assert!(!SHORT_SLEEP_MS.contains(&16));
    }

    #[test]
    fn spin_setting_is_off_by_default_and_bounded() {
        assert_eq!(parse_wait_spin_us(None), 0);
        assert_eq!(parse_wait_spin_us(Some("0")), 0);
        assert_eq!(parse_wait_spin_us(Some(" 50 ")), 50);
        assert_eq!(parse_wait_spin_us(Some("200")), 200);
        assert_eq!(parse_wait_spin_us(Some("201")), MAX_WAIT_SPIN_US);
        assert_eq!(parse_wait_spin_us(Some("not-a-number")), 0);
    }

    #[test]
    fn signaled_poll_result_is_returned_without_a_second_wait() {
        let mut calls = Vec::new();
        let result = wait_with_spin(100, 50, |timeout| {
            calls.push(timeout);
            WAIT_OBJECT_0
        });

        assert_eq!(result, WAIT_OBJECT_0);
        assert_eq!(calls, [0]);
    }

    #[test]
    fn zero_timeout_is_not_extended_by_the_spin_window() {
        let mut calls = Vec::new();
        let result = wait_with_spin(0, 50, |timeout| {
            calls.push(timeout);
            WAIT_TIMEOUT
        });

        assert_eq!(result, WAIT_TIMEOUT);
        assert_eq!(calls, [0]);
    }

    #[test]
    fn disabled_spin_uses_the_original_timeout_once() {
        let mut calls = Vec::new();
        let result = wait_with_spin(17, 0, |timeout| {
            calls.push(timeout);
            WAIT_TIMEOUT
        });

        assert_eq!(result, WAIT_TIMEOUT);
        assert_eq!(calls, [17]);
    }

    #[test]
    fn final_wait_keeps_the_callers_original_timeout() {
        for original_timeout in [17, u32::MAX] {
            let mut calls = Vec::new();
            let result = wait_with_spin(original_timeout, 1, |timeout| {
                calls.push(timeout);
                if timeout == 0 {
                    WAIT_TIMEOUT
                } else {
                    WAIT_OBJECT_0
                }
            });

            assert_eq!(result, WAIT_OBJECT_0);
            assert_eq!(calls.first(), Some(&0));
            assert_eq!(calls.last(), Some(&original_timeout));
        }
    }

    #[test]
    fn non_timeout_statuses_are_returned_without_retrying() {
        for status in [0x80, u32::MAX] {
            let mut calls = 0;
            let result = wait_with_spin(17, 50, |_| {
                calls += 1;
                status
            });

            assert_eq!(result, status);
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn alertable_waits_bypass_polling() {
        let mut calls = Vec::new();
        let result = wait_ex_with_spin(17, 50, 1, |timeout, alertable| {
            calls.push((timeout, alertable));
            WAIT_TIMEOUT
        });

        assert_eq!(result, WAIT_TIMEOUT);
        assert_eq!(calls, [(17, 1)]);
    }

    #[test]
    fn auto_reset_event_poll_consumes_the_signal_exactly_once() {
        // SAFETY: create and close an event owned by this test.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!event.is_null());
        // SAFETY: event is valid and owned by this test.
        assert_ne!(unsafe { SetEvent(event) }, 0);

        let result = wait_ex_with_spin(u32::MAX, 50, 0, |timeout, alertable| unsafe {
            host_wait_for_single_object_ex(event, timeout, alertable)
        });
        assert_eq!(result, WAIT_OBJECT_0);

        // The successful poll was the caller's wait and consumed the auto-reset
        // signal; it must not be consumed a second time.
        // SAFETY: event remains valid until CloseHandle below.
        assert_eq!(
            unsafe { host_wait_for_single_object(event, 0) },
            WAIT_TIMEOUT
        );
        // SAFETY: close the handle created above.
        assert_ne!(unsafe { CloseHandle(event) }, 0);
    }

    #[test]
    fn abandoned_mutex_result_is_returned_and_ownership_is_granted_once() {
        // SAFETY: create and close a mutex owned by this test.
        let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, std::ptr::null()) };
        assert!(!mutex.is_null());

        let mutex_handle = mutex as usize;
        let owner = std::thread::spawn(move || {
            // SAFETY: the parent keeps the mutex handle open until this thread joins.
            assert_eq!(
                unsafe { host_wait_for_single_object(mutex_handle as HANDLE, u32::MAX) },
                WAIT_OBJECT_0
            );
            // Exiting while owning the mutex deliberately makes it abandoned.
        });
        owner.join().expect("mutex owner thread");

        let mut calls = Vec::new();
        let result = wait_ex_with_spin(1_000, 50, 0, |timeout, alertable| {
            calls.push(timeout);
            // SAFETY: the mutex remains valid and is not owned by another thread.
            unsafe { host_wait_for_single_object_ex(mutex, timeout, alertable) }
        });

        assert_eq!(result, 0x80); // WAIT_ABANDONED_0
        assert_eq!(calls, [0]);
        // SAFETY: WAIT_ABANDONED granted ownership to this thread.
        assert_ne!(unsafe { ReleaseMutex(mutex) }, 0);
        // SAFETY: close the mutex created above.
        assert_ne!(unsafe { CloseHandle(mutex) }, 0);
    }

    #[test]
    fn signal_after_the_spin_window_is_seen_by_the_final_wait() {
        // SAFETY: create an event shared with the signaling test thread.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!event.is_null());

        let signal_handle = event as usize;
        let signaler = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            // SAFETY: the parent keeps the event alive until this thread joins.
            assert_ne!(unsafe { SetEvent(signal_handle as HANDLE) }, 0);
        });

        let result = wait_ex_with_spin(1_000, 50, 0, |timeout, alertable| unsafe {
            host_wait_for_single_object_ex(event, timeout, alertable)
        });
        assert_eq!(result, WAIT_OBJECT_0);
        signaler.join().expect("event signaler thread");

        // SAFETY: close the handle created above after the signaler has joined.
        assert_ne!(unsafe { CloseHandle(event) }, 0);
    }
}
