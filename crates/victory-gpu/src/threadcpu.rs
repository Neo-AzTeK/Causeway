//! Processor time of this process's threads while the card runs a
//! submission, by kind of thread (diagnostics): the CPU's memory traffic
//! slows the card's reads of system memory, so which threads run then
//! matters.
//!
//! A thread's kind is its name with any trailing number dropped (a pool's
//! threads are one kind), or for an unnamed thread its start address as
//! module and offset (the title's threads start in its image), or `outside
//! modules` (code no loaded module holds).

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Wdk::System::Threading::{
    NtQueryInformationThread, ThreadQuerySetWin32StartAddress,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetThreadDescription, GetThreadTimes, OpenThread,
    THREAD_QUERY_INFORMATION, THREAD_QUERY_LIMITED_INFORMATION,
};

/// This process's threads: id, an open handle, kind.
struct Threads {
    list: Vec<(u32, HANDLE, Arc<str>)>,
    at: Instant,
}

// SAFETY: thread handles may be used from any thread.
unsafe impl Send for Threads {}

static THREADS: Mutex<Option<Threads>> = Mutex::new(None);
/// Processor time by kind, in 100 ns units, since the last [`take`].
static TOTALS: Mutex<Option<HashMap<Arc<str>, u64>>> = Mutex::new(None);
/// And by thread id: which of a kind's threads ran (stack dumps name ids).
static BY_THREAD: Mutex<Option<HashMap<u32, u64>>> = Mutex::new(None);

/// How often the thread list is taken again: threads come and go rarely.
const REFRESH: Duration = Duration::from_secs(1);

/// Each thread's processor time so far (user and kernel, 100 ns units).
pub(crate) type Sample = Vec<(u32, u64)>;

/// Every thread's processor time now.
pub(crate) fn sample() -> Sample {
    let mut threads = THREADS.lock().unwrap_or_else(|e| e.into_inner());
    if threads.as_ref().is_none_or(|t| t.at.elapsed() > REFRESH) {
        let old = threads.take().map(|t| t.list).unwrap_or_default();
        *threads = Some(Threads {
            list: refresh(old),
            at: Instant::now(),
        });
    }
    let list = threads.as_ref().map(|t| &t.list[..]).unwrap_or_default();
    list.iter()
        .map(|&(id, handle, _)| (id, times(handle)))
        .collect()
}

/// Adds each thread's processor time between two samples to its kind.
pub(crate) fn account(before: &Sample, after: &Sample) {
    let threads = THREADS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(threads) = threads.as_ref() else {
        return;
    };
    let then: HashMap<u32, u64> = before.iter().copied().collect();
    let mut totals = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
    let totals = totals.get_or_insert_with(HashMap::new);
    let mut by_thread = BY_THREAD.lock().unwrap_or_else(|e| e.into_inner());
    let by_thread = by_thread.get_or_insert_with(HashMap::new);
    for &(id, now) in after {
        let (Some(&was), Some((_, _, kind))) =
            (then.get(&id), threads.list.iter().find(|t| t.0 == id))
        else {
            continue;
        };
        *totals.entry(kind.clone()).or_default() += now.saturating_sub(was);
        *by_thread.entry(id).or_default() += now.saturating_sub(was);
    }
}

/// The kinds by processor time since the last call, most first: kind and
/// microseconds.
pub(crate) fn take() -> Vec<(Arc<str>, u64)> {
    let totals = TOTALS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    let mut v: Vec<_> = totals.into_iter().map(|(k, t)| (k, t / 10)).collect();
    v.sort_by_key(|&(_, us)| std::cmp::Reverse(us));
    v
}

/// The process's threads now, keeping the handles of `old` that still run.
fn refresh(old: Vec<(u32, HANDLE, Arc<str>)>) -> Vec<(u32, HANDLE, Arc<str>)> {
    // SAFETY: a snapshot of the system's threads, closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return old;
    }
    // SAFETY: a plain query.
    let process = unsafe { GetCurrentProcessId() };
    let mut ids = Vec::new();
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        // SAFETY: a plain C struct of integers, all zero valid.
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: `entry` is sized; the snapshot is ours.
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == process {
            ids.push(entry.th32ThreadID);
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    // SAFETY: our snapshot.
    unsafe { CloseHandle(snapshot) };
    let mut out = Vec::with_capacity(ids.len());
    let mut old: HashMap<u32, (HANDLE, Arc<str>)> =
        old.into_iter().map(|(i, h, k)| (i, (h, k))).collect();
    for id in ids {
        if let Some((handle, kind)) = old.remove(&id) {
            out.push((id, handle, kind));
            continue;
        }
        // SAFETY: a thread of our process, opened to query it.
        let handle = unsafe {
            OpenThread(
                THREAD_QUERY_INFORMATION | THREAD_QUERY_LIMITED_INFORMATION,
                0,
                id,
            )
        };
        if handle.is_null() {
            continue;
        }
        out.push((id, handle, kind_of(handle)));
    }
    for (handle, _) in old.into_values() {
        // SAFETY: a handle we opened, of a thread that has ended.
        unsafe { CloseHandle(handle) };
    }
    out
}

fn times(thread: HANDLE) -> u64 {
    let mut t = [FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    }; 4];
    let [created, exited, kernel, user] = &mut t;
    // SAFETY: four times of a thread we hold open.
    unsafe { GetThreadTimes(thread, created, exited, kernel, user) };
    let v = |f: &FILETIME| u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime);
    v(kernel) + v(user)
}

fn kind_of(thread: HANDLE) -> Arc<str> {
    let name = name_of(thread);
    let name = name
        .trim_end_matches(|c: char| c.is_ascii_digit())
        .trim_end_matches([' ', '-', '_', '#']);
    if !name.is_empty() {
        return name.into();
    }
    module_of(start_of(thread))
        .unwrap_or_else(|| "outside modules".into())
        .into()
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

/// `address` as the file name of the module holding it and the offset in
/// it: an unnamed thread's start.
fn module_of(address: usize) -> Option<String> {
    if address == 0 {
        return None;
    }
    let mut module = std::ptr::null_mut();
    // SAFETY: looks up the module containing `address`; no reference taken.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            address as *const u16,
            &mut module,
        )
    };
    if found == 0 {
        return None;
    }
    let mut path = [0u16; 260];
    // SAFETY: `module` is a loaded module; the buffer length is passed.
    let len = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) };
    let path = String::from_utf16_lossy(&path[..len as usize]);
    let name = path.rsplit('\\').next().unwrap_or(&path);
    Some(format!("{name}+{:#x}", address - module as usize))
}

/// The threads by processor time since the last call, most first: id and
/// microseconds.
pub(crate) fn take_threads() -> Vec<(u32, u64)> {
    let totals = BY_THREAD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    let mut v: Vec<_> = totals.into_iter().map(|(k, t)| (k, t / 10)).collect();
    v.sort_by_key(|&(_, us)| std::cmp::Reverse(us));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_named_thread_is_counted_under_its_kind() {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        let busy = std::thread::Builder::new()
            .name("threadcpu probe 7".into())
            .spawn(move || {
                while !s.load(std::sync::atomic::Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            })
            .unwrap();
        // The new thread is in the list once it is taken again.
        std::thread::sleep(REFRESH + Duration::from_millis(100));
        let before = sample();
        std::thread::sleep(Duration::from_millis(300));
        let after = sample();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        busy.join().unwrap();
        account(&before, &after);
        let kinds = take();
        let probe = kinds.iter().find(|(k, _)| &**k == "threadcpu probe");
        assert!(probe.is_some_and(|&(_, us)| us > 0), "{kinds:?}");
    }
}
