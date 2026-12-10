//! Where every thread is: `LARP_STACKS=<seconds>[,<seconds>...]` prints
//! each thread's unwound stack as `module+rva` that many seconds after
//! [`dump_stacks_on_schedule`], to find what a title waits on.

use std::ffi::c_void;

use windows_sys::Wdk::System::Threading::{
    NtQueryInformationThread, ThreadBasicInformation, ThreadQuerySetWin32StartAddress,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, CONTEXT_FULL_AMD64, GetThreadContext, IMAGEHLP_LINEW64, ReadProcessMemory, SYMBOL_INFOW,
    SYMOPT_DEFERRED_LOADS, SYMOPT_FAIL_CRITICAL_ERRORS, SYMOPT_LOAD_LINES, SYMOPT_NO_PROMPTS, SYMOPT_UNDNAME,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetThreadDescription, OpenThread, ResumeThread,
    SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
};

use crate::crash::{MAX_FRAMES, locate, unwind_copy};

/// The most of a stack copied for a walk ([`frames_of`]), and the zeros after.
const COPY_BYTES: usize = 512 << 10;
const COPY_SLACK: usize = 64 << 10;

thread_local! {
    /// A walking thread's copy of the stack it walks, made before any suspend.
    static COPY: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; COPY_BYTES + COPY_SLACK]);
}

/// Reads `LARP_STACKS` and, if set, starts a thread that prints every
/// thread's stack at each listed time (seconds from now).
pub fn dump_stacks_on_schedule() {
    let Ok(list) = std::env::var("LARP_STACKS") else {
        return;
    };
    let times = parse_times(&list);
    let start = std::time::Instant::now();
    std::thread::spawn(move || {
        for at in times {
            std::thread::sleep(at.saturating_sub(start.elapsed()));
            dump_stacks();
        }
    });
}

/// Parses the comma-separated seconds of `LARP_STACKS` into sorted
/// durations. Non-finite or overflowing values saturate to
/// [`std::time::Duration::MAX`] instead of panicking (which would kill the
/// dump thread and print no stacks at all); finite negatives clamp to
/// zero, as before (non-finite values, including `-inf`, saturate to MAX).
fn parse_times(list: &str) -> Vec<std::time::Duration> {
    let mut times: Vec<std::time::Duration> = list
        .split(',')
        .filter_map(|t| t.trim().parse::<f64>().ok())
        .map(|t| {
            if !t.is_finite() {
                std::time::Duration::MAX
            } else if t <= 0.0 {
                std::time::Duration::ZERO
            } else if t >= u64::MAX as f64 {
                std::time::Duration::MAX
            } else {
                std::time::Duration::from_secs_f64(t)
            }
        })
        .collect();
    times.sort();
    times
}

/// `THREAD_BASIC_INFORMATION` (ntddk).
#[repr(C)]
struct BasicInfo {
    exit_status: i32,
    teb: *const usize,
    client_id: [usize; 2],
    affinity: usize,
    priority: i32,
    base_priority: i32,
}

/// `GetThreadContext` wants a 16-byte aligned context.
#[repr(C, align(16))]
struct Aligned(CONTEXT);

/// Prints every other thread's stack to stderr. Each thread is suspended
/// only while its context is read and unwound into a buffer allocated
/// beforehand (it may hold the heap lock).
pub fn dump_stacks() {
    // SAFETY: plain queries and a snapshot of this process's threads.
    let (me, process, snapshot) = unsafe {
        (
            GetCurrentThreadId(),
            GetCurrentProcessId(),
            CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0),
        )
    };
    if snapshot == INVALID_HANDLE_VALUE {
        return;
    }
    let mut ids = Vec::new();
    // SAFETY: zeroed is a valid THREADENTRY32; its size is set before use.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    // SAFETY: `snapshot` is open; `entry` is sized.
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == process && entry.th32ThreadID != me {
            ids.push(entry.th32ThreadID);
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    // SAFETY: we opened it.
    unsafe { CloseHandle(snapshot) };
    eprintln!("larp: stacks of {} threads", ids.len());
    for id in ids {
        // SAFETY: opens a thread of our own process.
        let thread = unsafe {
            OpenThread(
                THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
                0,
                id,
            )
        };
        if thread.is_null() {
            continue;
        }
        let (frames, (priority, base)) = frames_of(thread);
        eprintln!(
            "  thread {id} \"{}\" start {} priority {priority} (base {base})",
            name_of(thread),
            locate(start_of(thread))
        );
        for (i, pc) in frames.into_iter().enumerate() {
            eprintln!("    #{i:<2} {}", locate(pc as usize));
        }
        // SAFETY: we opened it.
        unsafe { CloseHandle(thread) };
    }
}

/// The thread's frames and its current and base scheduling priority (0-31).
fn frames_of(thread: HANDLE) -> (Vec<u64>, (i32, i32)) {
    let mut frames = Vec::with_capacity(MAX_FRAMES);
    // The copy's buffer is made now, before the suspend below (a suspended
    // thread may hold the heap's lock).
    COPY.with(|_| ());
    let mut info: BasicInfo = BasicInfo {
        exit_status: 0,
        teb: std::ptr::null(),
        client_id: [0; 2],
        affinity: 0,
        priority: 0,
        base_priority: 0,
    };
    // SAFETY: writes `info`, whose layout and size are the system's.
    let status = unsafe {
        NtQueryInformationThread(
            thread,
            ThreadBasicInformation,
            (&raw mut info).cast(),
            size_of::<BasicInfo>() as u32,
            std::ptr::null_mut(),
        )
    };
    if status != 0 || info.teb.is_null() {
        return (frames, (0, 0));
    }
    // SAFETY: the TEB of a live thread of this process: its NT_TIB holds
    // the stack base at +8 and the stack limit at +0x10.
    let (high, low) = unsafe { (info.teb.add(1).read(), info.teb.add(2).read()) };
    // SAFETY: zeroed is a valid CONTEXT.
    let mut context = Aligned(unsafe { std::mem::zeroed() });
    context.0.ContextFlags = CONTEXT_FULL_AMD64;
    // The stack is copied while the thread is suspended and unwound after
    // the resume, in the copy (`unwind_copy`): unwinding the live stack can
    // read pages the thread never committed and fault. The read goes through
    // the kernel, which fails where memory is missing instead of faulting;
    // the buffer was made before the suspend.
    COPY.with(|copy| {
        let mut copy = copy.borrow_mut();
        let mut got = None;
        // SAFETY: suspends, reads and resumes a thread that is not this one;
        // nothing between suspend and resume allocates or takes a lock the
        // thread could hold.
        unsafe {
            if SuspendThread(thread) == u32::MAX {
                return;
            }
            if GetThreadContext(thread, &mut context.0) != 0 {
                let rsp = context.0.Rsp as usize;
                let want = high.saturating_sub(rsp).min(COPY_BYTES);
                let mut read = 0usize;
                let ok = rsp >= low
                    && want > 0
                    && ReadProcessMemory(
                        GetCurrentProcess(),
                        rsp as *const c_void,
                        copy.as_mut_ptr().cast(),
                        want,
                        &mut read,
                    ) != 0;
                got = Some(if ok { want } else { read });
            }
            ResumeThread(thread);
        }
        if let Some(len) = got {
            copy[len..].fill(0);
            unwind_copy(context.0, &copy, len, &mut frames);
        }
    });
    (frames, (info.priority, info.base_priority))
}

fn start_of(thread: HANDLE) -> usize {
    let mut start = 0usize;
    // SAFETY: writes one pointer-sized start address.
    unsafe {
        NtQueryInformationThread(
            thread,
            ThreadQuerySetWin32StartAddress,
            (&raw mut start).cast(),
            size_of::<usize>() as u32,
            std::ptr::null_mut(),
        )
    };
    start
}

fn name_of(thread: HANDLE) -> String {
    let mut name = std::ptr::null_mut();
    // SAFETY: the system allocates the string; we free it with LocalFree.
    unsafe {
        if GetThreadDescription(thread, &mut name) < 0 || name.is_null() {
            return String::new();
        }
        let len = (0..).take_while(|&i| *name.add(i) != 0).count();
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
        LocalFree(name.cast::<c_void>());
        text
    }
}

// Fork test build (the 1.3.x hitch hunt; never upstream as is): stacks
// taken into memory while the title makes no frame, printed later only if
// the wait turns out to be a hitch, each address named by dbghelp (the
// build's `larp.pdb` beside `larp.exe` for the layer's own code, the
// exports for the system's).

/// One thread's stack as [`capture`] took it.
pub struct Taken {
    pub id: u32,
    pub priority: i32,
    pub base_priority: i32,
    /// The thread's CPU time so far (kernel and user), in microseconds.
    pub cpu_us: u64,
    /// Microseconds after the capture began that this thread was taken.
    pub at_us: u64,
    pub frames: Vec<u64>,
}

/// The ids of this process's threads, the calling one left out.
pub fn thread_ids() -> Vec<u32> {
    // SAFETY: plain queries and a snapshot of this process's threads.
    let (me, process, snapshot) =
        unsafe { (GetCurrentThreadId(), GetCurrentProcessId(), CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)) };
    let mut ids = Vec::new();
    if snapshot == INVALID_HANDLE_VALUE {
        return ids;
    }
    // SAFETY: zeroed is a valid THREADENTRY32; its size is set before use.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    // SAFETY: `snapshot` is open; `entry` is sized.
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == process && entry.th32ThreadID != me {
            ids.push(entry.th32ThreadID);
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    // SAFETY: we opened it.
    unsafe { CloseHandle(snapshot) };
    ids
}

/// The CPU time (kernel and user) of an open thread, in microseconds.
fn cpu_of(thread: HANDLE) -> u64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetThreadTimes;
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut ended, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: an open thread handle and four FILETIMEs to fill.
    if unsafe { GetThreadTimes(thread, &mut created, &mut ended, &mut kernel, &mut user) } == 0 {
        return 0;
    }
    let hundreds = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    (hundreds(kernel) + hundreds(user)) / 10
}

/// Takes the stack of each thread of `ids`, in that order (none of them the
/// calling thread), each suspended only while its stack is copied. Stops
/// before the next thread once `stop` says so (asked before each thread):
/// what the threads after it would show is no longer what was asked about.
pub fn capture(ids: &[u32], stop: &dyn Fn() -> bool) -> Vec<Taken> {
    let began = std::time::Instant::now();
    let mut taken = Vec::with_capacity(ids.len());
    for &id in ids {
        if stop() {
            break;
        }
        // SAFETY: opens a thread of our own process.
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, 0, id) };
        if thread.is_null() {
            continue;
        }
        let at_us = began.elapsed().as_micros() as u64;
        let (frames, (priority, base_priority)) = frames_of(thread);
        let cpu_us = cpu_of(thread);
        // SAFETY: we opened it.
        unsafe { CloseHandle(thread) };
        taken.push(Taken { id, priority, base_priority, cpu_us, at_us, frames });
    }
    taken
}

/// The name a thread was given and `module+rva` of its start address, or
/// nothing of a thread that has ended.
pub fn describe(id: u32) -> Option<(String, String)> {
    // SAFETY: opens a thread of our own process for queries only.
    let thread = unsafe { OpenThread(THREAD_QUERY_INFORMATION, 0, id) };
    if thread.is_null() {
        return None;
    }
    let described = (name_of(thread), locate(start_of(thread)));
    // SAFETY: we opened it.
    unsafe { CloseHandle(thread) };
    Some(described)
}

/// Open handles of this process's threads, for their CPU times many times
/// a second: the list is read again only when asked ([`CpuWatch::refresh`]).
pub struct CpuWatch {
    threads: Vec<(u32, usize)>,
}

impl CpuWatch {
    pub fn new() -> CpuWatch {
        let mut watch = CpuWatch { threads: Vec::new() };
        watch.refresh();
        watch
    }

    /// Opens the threads started since the last refresh and closes those
    /// that ended.
    pub fn refresh(&mut self) {
        use windows_sys::Win32::System::Threading::THREAD_QUERY_LIMITED_INFORMATION;
        let ids = thread_ids();
        self.threads.retain(|&(id, handle)| {
            let keep = ids.contains(&id);
            if !keep {
                // SAFETY: opened below, closed once.
                unsafe { CloseHandle(handle as HANDLE) };
            }
            keep
        });
        for id in ids {
            if self.threads.iter().any(|&(t, _)| t == id) {
                continue;
            }
            // SAFETY: opens a thread of our own process for queries only.
            let handle = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, id) };
            if !handle.is_null() {
                self.threads.push((id, handle as usize));
            }
        }
    }

    /// Each thread's CPU time so far (µs), as of now.
    pub fn times(&self) -> Vec<(u32, u64)> {
        self.threads.iter().map(|&(id, handle)| (id, cpu_of(handle as HANDLE))).collect()
    }

    /// The ids of the threads watched.
    pub fn ids(&self) -> Vec<u32> {
        self.threads.iter().map(|&(id, _)| id).collect()
    }
}

impl Default for CpuWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CpuWatch {
    fn drop(&mut self) {
        for &(_, handle) in &self.threads {
            // SAFETY: opened by `refresh`, closed once.
            unsafe { CloseHandle(handle as HANDLE) };
        }
    }
}

/// `module+rva`, and ` = symbol+offset (file:line)` where dbghelp knows
/// one, of frame `index` of a stack: frames after the first are return
/// addresses, named by the byte before (the call).
pub fn name_frame(pc: u64, index: usize) -> String {
    let named = symbols().map_or(String::new(), |s| s.name(pc - u64::from(index != 0 && pc != 0)));
    format!("{}{named}", locate(pc as usize))
}

/// Has dbghelp read the modules loaded since the last call (before naming
/// frames in them); whether symbols are there at all.
pub fn refresh_symbols() -> bool {
    let Some(symbols) = symbols() else { return false };
    // SAFETY: dbghelp's own call on its session, from the one thread that uses it.
    unsafe { (symbols.refresh)(symbols.process as HANDLE) };
    true
}

/// dbghelp, loaded when first asked for (not an import of the program: the
/// release build loads it only for the title's own crash handler), with a
/// session of its own.
struct Symbols {
    /// A handle of this process that only this session uses.
    process: usize,
    from_addr: unsafe extern "system" fn(HANDLE, u64, *mut u64, *mut SYMBOL_INFOW) -> i32,
    line: unsafe extern "system" fn(HANDLE, u64, *mut u32, *mut IMAGEHLP_LINEW64) -> i32,
    refresh: unsafe extern "system" fn(HANDLE) -> i32,
}

fn symbols() -> Option<&'static Symbols> {
    static SYMBOLS: std::sync::OnceLock<Option<Symbols>> = std::sync::OnceLock::new();
    SYMBOLS
        .get_or_init(|| {
            use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
            use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};
            let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
            // SAFETY: a terminated name.
            let module = unsafe { LoadLibraryW(wide("dbghelp.dll").as_ptr()) };
            if module.is_null() {
                return None;
            }
            // SAFETY: a loaded module and terminated names; each is dbghelp's
            // function of that name, with its signature from dbghelp.h.
            let (set_options, initialize, from_addr, line, refresh) = unsafe {
                (
                    std::mem::transmute::<_, unsafe extern "system" fn(u32) -> u32>(GetProcAddress(
                        module,
                        c"SymSetOptions".as_ptr().cast(),
                    )?),
                    std::mem::transmute::<_, unsafe extern "system" fn(HANDLE, *const u16, i32) -> i32>(GetProcAddress(
                        module,
                        c"SymInitializeW".as_ptr().cast(),
                    )?),
                    std::mem::transmute::<_, unsafe extern "system" fn(HANDLE, u64, *mut u64, *mut SYMBOL_INFOW) -> i32>(
                        GetProcAddress(module, c"SymFromAddrW".as_ptr().cast())?,
                    ),
                    std::mem::transmute::<_, unsafe extern "system" fn(HANDLE, u64, *mut u32, *mut IMAGEHLP_LINEW64) -> i32>(
                        GetProcAddress(module, c"SymGetLineFromAddrW64".as_ptr().cast())?,
                    ),
                    std::mem::transmute::<_, unsafe extern "system" fn(HANDLE) -> i32>(GetProcAddress(
                        module,
                        c"SymRefreshModuleList".as_ptr().cast(),
                    )?),
                )
            };
            // Symbol files only from beside the program: no server is asked.
            let beside = std::env::current_exe().ok()?.parent()?.to_str().map(wide)?;
            // SAFETY: a handle of this process for the session; options are
            // plain flags; the path is terminated.
            unsafe {
                let process = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, GetCurrentProcessId());
                if process.is_null() {
                    return None;
                }
                set_options(
                    SYMOPT_DEFERRED_LOADS | SYMOPT_UNDNAME | SYMOPT_LOAD_LINES | SYMOPT_FAIL_CRITICAL_ERRORS | SYMOPT_NO_PROMPTS,
                );
                if initialize(process, beside.as_ptr(), 1) == 0 {
                    CloseHandle(process);
                    return None;
                }
                Some(Symbols { process: process as usize, from_addr, line, refresh })
            }
        })
        .as_ref()
}

impl Symbols {
    /// ` = symbol+offset (file:line)` of `address`, or nothing.
    fn name(&self, address: u64) -> String {
        const NAME: usize = 384;
        /// `SYMBOL_INFOW` and the room for its name after it.
        #[repr(C)]
        struct Named {
            info: SYMBOL_INFOW,
            more: [u16; NAME],
        }
        // SAFETY: plain integers and arrays of them; all zero is valid.
        let mut named: Named = unsafe { std::mem::zeroed() };
        named.info.SizeOfStruct = size_of::<SYMBOL_INFOW>() as u32;
        named.info.MaxNameLen = NAME as u32;
        let mut offset = 0u64;
        // SAFETY: the session's handle and a structure sized as it says,
        // with room for the name it allows.
        if unsafe { (self.from_addr)(self.process as HANDLE, address, &mut offset, &mut named.info) } == 0 {
            return String::new();
        }
        let len = (named.info.NameLen as usize).min(NAME);
        // SAFETY: the name's characters begin at `Name` and run into `more`,
        // which the structure's layout puts right after.
        let name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts((&raw const named.info.Name).cast::<u16>(), len) });
        // SAFETY: zeroed is a valid IMAGEHLP_LINEW64; its size is set.
        let mut line: IMAGEHLP_LINEW64 = unsafe { std::mem::zeroed() };
        line.SizeOfStruct = size_of::<IMAGEHLP_LINEW64>() as u32;
        let mut column = 0u32;
        // SAFETY: as above; the file's name is dbghelp's terminated string.
        let at = unsafe {
            if (self.line)(self.process as HANDLE, address, &mut column, &mut line) != 0 && !line.FileName.is_null() {
                let len = (0..1024).take_while(|&i| *line.FileName.add(i) != 0).count();
                let file = String::from_utf16_lossy(std::slice::from_raw_parts(line.FileName, len));
                let short: Vec<&str> = file.rsplit(['\\', '/']).take(3).collect();
                format!(" ({}:{})", short.into_iter().rev().collect::<Vec<_>>().join("/"), line.LineNumber)
            } else {
                String::new()
            }
        };
        format!(" = {name}+{offset:#x}{at}")
    }
}

#[cfg(test)]
mod tests {
    use super::parse_times;

    /// Valid inputs are unchanged by the clamp: sorted, exact durations.
    #[test]
    fn parse_times_keeps_valid_values() {
        assert_eq!(
            parse_times("5,2.5"),
            vec![
                std::time::Duration::from_secs_f64(2.5),
                std::time::Duration::from_secs_f64(5.0)
            ]
        );
    }

    /// Non-finite or overflowing values saturate instead of panicking:
    /// pre-fix, `Duration::from_secs_f64(inf)` panicked and killed the dump
    /// thread, so no stacks were ever printed.
    #[test]
    fn parse_times_saturates_non_finite() {
        assert_eq!(
            parse_times("inf,1e30"),
            vec![std::time::Duration::MAX, std::time::Duration::MAX]
        );
    }
}
