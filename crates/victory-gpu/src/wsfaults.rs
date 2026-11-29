//! `VICTORY_WS_FAULTS=1` (diagnostics): every page fault that brings a page
//! into our working set, by the thread that faulted, the code that faulted
//! and the memory it touched, split by whether a submission was being
//! prepared. The system records them for our own process
//! (`InitializeProcessForWsWatch`, no rights needed); a thread drains its
//! buffer every millisecond. Faults that bring no page in (guard faults on
//! read-only pages) are not recorded.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Whether a submission is being prepared now (`Host::submit`).
pub(crate) static PREPARING: AtomicBool = AtomicBool::new(false);
/// The thread that last prepared a submission (its faults are listed apart).
pub(crate) static SUBMITTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Faults by (preparing, what), per kind of `what`.
#[derive(Default)]
struct Counts {
    threads: HashMap<(bool, String), u64>,
    code: HashMap<(bool, String), u64>,
    memory: HashMap<(bool, String), u64>,
    /// The submitting thread's faults by code.
    submitter: HashMap<(bool, String), u64>,
    total: [u64; 2],
}

static COUNTS: Mutex<Option<Counts>> = Mutex::new(None);
/// Drains that found the system's buffer full (faults lost meanwhile).
static FULL: AtomicU64 = AtomicU64::new(0);

/// Starts the watch if `VICTORY_WS_FAULTS=1`, once.
pub(crate) fn start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if !std::env::var("VICTORY_WS_FAULTS").is_ok_and(|v| v == "1") {
            return;
        }
        use windows_sys::Win32::System::ProcessStatus::K32InitializeProcessForWsWatch;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: our own process.
        if unsafe { K32InitializeProcessForWsWatch(GetCurrentProcess()) } == 0 {
            tracing::warn!("working-set fault watch refused");
            return;
        }
        *COUNTS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Counts::default());
        let _ = std::thread::Builder::new().name("victory ws faults".into()).spawn(drain);
        tracing::info!("working-set fault watch on (VICTORY_WS_FAULTS)");
    });
}

/// One record of the system's layout (`PSAPI_WS_WATCH_INFORMATION_EX`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Record {
    pc: usize,
    va: usize,
    thread: usize,
    flags: usize,
}

fn drain() {
    use windows_sys::Win32::System::ProcessStatus::K32GetWsChangesEx;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId};
    // SAFETY: plain query.
    let me = unsafe { GetCurrentThreadId() } as usize;
    let mut buf = vec![Record::default(); 1 << 16];
    let mut names = Names::default();
    loop {
        let mut cb = (buf.len() * size_of::<Record>()) as u32;
        let preparing = PREPARING.load(Relaxed);
        // SAFETY: our own process and a buffer of `cb` bytes.
        let ok = unsafe { K32GetWsChangesEx(GetCurrentProcess(), buf.as_mut_ptr().cast(), &mut cb) };
        if ok == 0 {
            const INSUFFICIENT: u32 = 122;
            // SAFETY: plain query.
            if unsafe { windows_sys::Win32::Foundation::GetLastError() } == INSUFFICIENT {
                FULL.fetch_add(1, Relaxed);
                let want = (cb as usize).div_ceil(size_of::<Record>()) + 1024;
                buf.resize(want.max(buf.len() * 2), Record::default());
                continue;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
            continue;
        }
        let n = (cb as usize / size_of::<Record>()).min(buf.len());
        let records: Vec<Record> = buf[..n].iter().take_while(|r| r.pc != 0 || r.va != 0).copied().collect();
        let submitter = SUBMITTER.load(Relaxed);
        let mut seen: Vec<(String, String, String, bool)> = Vec::with_capacity(records.len());
        for r in records.iter().filter(|r| r.thread != me) {
            let ours = r.thread == submitter;
            let thread = if ours { format!("submitting ({})", r.thread) } else { names.thread(r.thread) };
            seen.push((thread, names.code(r.pc), names.memory(r.va), ours));
        }
        if !seen.is_empty() {
            let mut c = COUNTS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = c.as_mut() {
                for (t, code, mem, ours) in seen {
                    if ours {
                        *c.submitter.entry((preparing, code.clone())).or_default() += 1;
                    }
                    c.total[usize::from(preparing)] += 1;
                    *c.threads.entry((preparing, t)).or_default() += 1;
                    *c.code.entry((preparing, code)).or_default() += 1;
                    *c.memory.entry((preparing, mem)).or_default() += 1;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Names of threads, code and memory, cached.
#[derive(Default)]
struct Names {
    threads: HashMap<usize, String>,
    modules: Vec<(usize, usize, String)>,
    symbols: HashMap<usize, String>,
}

impl Names {
    fn thread(&mut self, id: usize) -> String {
        self.threads.entry(id).or_insert_with(|| thread_name(id)).clone()
    }

    /// Module and offset of `pc` (64 KiB buckets of it), or "kernel".
    fn code(&mut self, pc: usize) -> String {
        if pc >= 0xffff_8000_0000_0000 {
            return "kernel".into();
        }
        let found = self.modules.iter().find(|(b, s, _)| (*b..b + s).contains(&pc)).cloned();
        let (base, _, name) = match found {
            Some(m) => m,
            None => match module_of(pc) {
                Some(m) => {
                    self.modules.push(m.clone());
                    m
                }
                None => return "no module".into(),
            },
        };
        if name.ends_with(".exe") {
            return self.symbols.entry(pc).or_insert_with(|| format!("{}+{:#x}", symbol_of(pc as u64), pc - base)).clone();
        }
        format!("{name}+{:#x}", pc - base)
    }

    /// The kind of memory at `va` and its allocation's base.
    fn memory(&mut self, va: usize) -> String {
        use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(va as *const _, &mut info, size_of_val(&info)) } == 0 {
            return "unknown".into();
        }
        let kind = match info.Type {
            0x20000 => "private",
            0x40000 => "mapped",
            0x1000000 => "image",
            _ => "other",
        };
        if kind == "image" {
            return match module_of(va) {
                Some((_, _, n)) => format!("image {n}"),
                None => "image".into(),
            };
        }
        // The title's memory is the runtime's; ours is the C heap and the
        // driver's.
        let title = crate::watch::is_title_memory(va);
        format!("{kind} {} alloc {:#x}", if title { "title" } else { "host" }, info.AllocationBase as usize)
    }
}

fn thread_name(id: usize) -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    // SAFETY: plain open of a thread of ours by id.
    let h = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, id as u32) };
    if h.is_null() {
        return format!("thread {id}");
    }
    let mut name = std::ptr::null_mut();
    // SAFETY: a live handle and an out pointer.
    let named = unsafe { GetThreadDescription(h, &mut name) } >= 0 && !name.is_null();
    let text = if named {
        // SAFETY: a NUL-terminated string the system made.
        let len = (0..).take_while(|&i| unsafe { *name.add(i) } != 0).count();
        // SAFETY: `len` units of it.
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(name, len) });
        // SAFETY: the system's allocation.
        unsafe { windows_sys::Win32::Foundation::LocalFree(name.cast()) };
        s
    } else {
        String::new()
    };
    // SAFETY: ours.
    unsafe { CloseHandle(h) };
    if text.is_empty() { format!("thread {id}") } else { format!("{text} ({id})") }
}

/// (base, size, file name) of the module holding `at`.
fn module_of(at: usize) -> Option<(usize, usize, String)> {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
    };
    use windows_sys::Win32::System::ProcessStatus::{K32GetModuleInformation, MODULEINFO};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut module = std::ptr::null_mut();
    // SAFETY: an address and an out pointer; the count is not changed.
    let found = unsafe {
        GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, at as *const u16, &mut module)
    };
    if found == 0 {
        return None;
    }
    // SAFETY: plain data filled in by the query.
    let mut info: MODULEINFO = unsafe { std::mem::zeroed() };
    // SAFETY: a loaded module of ours.
    unsafe { K32GetModuleInformation(GetCurrentProcess(), module, &mut info, size_of::<MODULEINFO>() as u32) };
    let mut path = [0u16; 260];
    // SAFETY: a buffer of that length.
    let n = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&path[..n]);
    let name = path.rsplit(['\\', '/']).next().unwrap_or("").to_string();
    Some((info.lpBaseOfDll as usize, info.SizeOfImage as usize, name))
}

/// Logs the faults since the last call, per frame over `frames` frames:
/// the most for each kind, preparing first.
pub(crate) fn log(frames: f64) {
    let Some(c) = COUNTS.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(std::mem::take) else {
        return;
    };
    let top = |m: &HashMap<(bool, String), u64>, preparing: bool, n: usize| -> String {
        let mut v: Vec<(&String, u64)> = m.iter().filter(|((p, _), _)| *p == preparing).map(|((_, k), &n)| (k, n)).collect();
        v.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
        v.iter().take(n).map(|(k, n)| format!("{k} {:.0}", *n as f64 / frames)).collect::<Vec<_>>().join(", ")
    };
    for preparing in [true, false] {
        tracing::info!(
            "working-set faults per frame {}: {:.0}; threads: {}; code: {}; memory: {}; the submitting thread's code: {}",
            if preparing { "while preparing" } else { "otherwise" },
            c.total[usize::from(preparing)] as f64 / frames,
            top(&c.threads, preparing, 8),
            top(&c.code, preparing, 10),
            top(&c.memory, preparing, 8),
            top(&c.submitter, preparing, 8),
        );
    }
    let full = FULL.swap(0, Relaxed);
    if full > 0 {
        tracing::info!("working-set fault watch: buffer full {full} times (faults lost)");
    }
}

/// The function holding `pc` in our exe, from the PDB beside it. Only the
/// drain thread calls dbghelp, which is not thread-safe (`VICTORY_STACKS`,
/// which also does, is not run with this).
fn symbol_of(pc: u64) -> String {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        SYMBOL_INFOW, SYMOPT_DEFERRED_LOADS, SYMOPT_UNDNAME, SymFromAddrW, SymInitializeW, SymSetOptions,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    static READY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let ready = *READY.get_or_init(|| {
        let folder: Vec<u16> = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.as_os_str().to_owned()))
            .unwrap_or_default()
            .encode_wide()
            .chain([0])
            .collect();
        // SAFETY: our own process; `folder` is a terminated string.
        unsafe {
            SymSetOptions(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS);
            SymInitializeW(GetCurrentProcess(), folder.as_ptr(), 1) != 0
        }
    });
    if !ready {
        return "exe".into();
    }
    const MAX_NAME: usize = 256;
    // u64 words keep SYMBOL_INFOW aligned; the name runs past its end.
    let mut words = [0u64; (size_of::<SYMBOL_INFOW>() + 2 * MAX_NAME) / 8 + 1];
    let info = words.as_mut_ptr().cast::<SYMBOL_INFOW>();
    let mut displacement = 0u64;
    // SAFETY: `info` has room for the struct and MAX_NAME more characters.
    unsafe {
        (*info).SizeOfStruct = size_of::<SYMBOL_INFOW>() as u32;
        (*info).MaxNameLen = MAX_NAME as u32;
        if SymFromAddrW(GetCurrentProcess(), pc, &mut displacement, info) == 0 {
            return "exe".into();
        }
        let len = ((*info).NameLen as usize).min(MAX_NAME);
        let name = std::slice::from_raw_parts((&raw const (*info).Name).cast::<u16>(), len);
        String::from_utf16_lossy(name)
    }
}
