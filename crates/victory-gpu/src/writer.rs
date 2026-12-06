//! Diagnostics: `VICTORY_WRITER=<len>,...` (hex) names the code that writes
//! title buffers of those lengths. Each such buffer (and every other address
//! showing its pages) is kept read-only in 4 KiB blocks; a write faults into
//! [`crate::watch`]'s handler, which hands it here: the block opens, the
//! one opened two blocks before closes, and the writing instruction is recorded once
//! per buffer and instruction, with its registers and the return addresses
//! on its stack that lie in the same allocation (an image: its base and the
//! offsets, which are the RVAs). A thread logs the records once a second,
//! off the faulting thread. A writer sweeping the buffer costs one fault
//! per block; a later write to another block faults again. The block opened
//! before the latest stays open, so a write across a block boundary goes
//! through.
//! `VICTORY_WRITER_RANGE=<start>,<len>` (hex) watches one address range, once
//! the title reserves memory holding its start.
//! `VICTORY_WRITER_STRIDE=<stride>,...` (hex) watches the same way the title
//! memory that buffer views of structures of those sizes read.
//!
//! Only blocks found read-write are closed (again once a second, as pages
//! get mapped and shown elsewhere): blocks a disk load left without
//! bytes and the watch's own guards stay as they are. A system call writing
//! into a closed block fails, as into a guard (`crate::watch`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

const BLOCK: usize = 4 << 10;
/// No block.
const NONE: usize = usize::MAX;
/// Buffers watched at most.
const BUFFERS: usize = 16;
/// Instructions recorded at most.
const RECORDS: usize = 256;
/// Faults by one instruction whose registers are recorded.
const SAMPLES: u32 = 2;

/// An address range showing a watched buffer's bytes.
#[derive(Clone, Copy)]
struct Window {
    at: usize,
    len: usize,
    /// The buffer's own start, and where in it `at` lies.
    buffer: usize,
    offset: usize,
}

#[derive(Clone, Copy, Default)]
struct Record {
    buffer: usize,
    rip: usize,
    base: usize,
    faults: u32,
    /// The first and last offsets into the buffer faulted at.
    first: usize,
    last: usize,
    /// The registers at the first faults (rax, rbx, rcx, rdx, rsi, rdi, rbp,
    /// rsp, r8..r15), and the offset each faulted at.
    regs: [[u64; 16]; SAMPLES as usize],
    at: [usize; SAMPLES as usize],
    /// Return addresses on the stack within `base`'s allocation, nearest first.
    stack: [usize; 8],
    logged_faults: u32,
}

/// The fault path only reads and changes what is there: `records` has its
/// whole capacity from the first buffer on, so a fault never allocates.
struct State {
    /// Each buffer's start and length, and the blocks it last opened, the
    /// latest first ([`NONE`]: none): two stay open, so that one write
    /// across a block boundary goes through.
    buffers: Vec<(usize, usize, [usize; 2])>,
    windows: Vec<Window>,
    records: Vec<Record>,
}

static STATE: Mutex<State> = Mutex::new(State {
    buffers: Vec::new(),
    windows: Vec::new(),
    records: Vec::new(),
});
static ANY: AtomicBool = AtomicBool::new(false);

/// The hex numbers of a switch's comma-separated list.
fn numbers(name: &str) -> Vec<usize> {
    std::env::var(name)
        .map(|v| {
            v.split(',').filter_map(|n| usize::from_str_radix(n.trim().trim_start_matches("0x"), 16).ok()).collect()
        })
        .unwrap_or_default()
}

fn lengths() -> &'static [usize] {
    static LENS: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();
    LENS.get_or_init(|| numbers("VICTORY_WRITER"))
}

fn strides() -> &'static [usize] {
    static STRIDES: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();
    STRIDES.get_or_init(|| numbers("VICTORY_WRITER_STRIDE"))
}

/// `VICTORY_WRITER_RANGE=<start>,<len>` (hex): one address range watched like
/// a buffer, for memory no buffer of a known length covers.
fn range() -> Option<(usize, usize)> {
    static RANGE: std::sync::OnceLock<Option<(usize, usize)>> = std::sync::OnceLock::new();
    *RANGE.get_or_init(|| match numbers("VICTORY_WRITER_RANGE")[..] {
        [start, len, ..] if len != 0 => Some((start, len)),
        _ => None,
    })
}

/// The title reserved `[start, end)`: watched if it holds the start of the
/// range asked for (`VICTORY_WRITER_RANGE`). Its pages are committed later;
/// the thread that looks again once a second closes them as they come.
pub(crate) fn reserved(start: usize, end: usize) {
    if let Some((at, len)) = range()
        && (start..end).contains(&at)
    {
        watch(at, len);
    }
}

/// A title buffer exists at `start` (`len` bytes): watched if its length is
/// one asked for.
pub(crate) fn buffer(start: usize, len: usize) {
    if lengths().contains(&len) {
        watch(start, len);
    }
}

/// A buffer view of structures of `stride` bytes reads `[start, start +
/// len)` of title memory: watched if its stride is one asked for
/// (`VICTORY_WRITER_STRIDE`). Tables inside a larger allocation of the
/// title's have no buffer of their own; the views the shaders read them by
/// name them.
pub(crate) fn view(stride: u32, start: u64, len: u64) {
    if strides().is_empty() || stride == 0 {
        return;
    }
    // Each stride seen once, so a stride asked for that no view has shows.
    static SEEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&stride) {
            seen.push(stride);
            tracing::info!(stride, start = format_args!("{start:#x}"), len, "VICTORY_WRITER: a view of this stride");
        }
    }
    if strides().contains(&(stride as usize)) && len != 0 {
        watch(start as usize, len as usize);
    }
}

/// Watches `[start, start + len)`. Its pages are often mapped after it is
/// known, and shown at other addresses later, so a thread looks again once
/// a second ([`refresh`]).
fn watch(start: usize, len: usize) {
    {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if s.buffers.iter().any(|b| b.0 == start) {
            return;
        }
        if s.buffers.len() == BUFFERS {
            tracing::warn!(start = format_args!("{start:#x}"), "VICTORY_WRITER: too many buffers, not watched");
            return;
        }
        if s.records.capacity() == 0 {
            s.records.reserve_exact(RECORDS);
        }
        s.buffers.push((start, len, [NONE; 2]));
    }
    crate::watch::install();
    crate::safecopy::on();
    ANY.store(true, Ordering::Release);
    tracing::info!(start = format_args!("{start:#x}"), len = format_args!("{len:#x}"), "VICTORY_WRITER: watching writes");
    static LOGGER: std::sync::Once = std::sync::Once::new();
    LOGGER.call_once(|| {
        std::thread::spawn(|| {
            loop {
                refresh();
                std::thread::sleep(std::time::Duration::from_secs(1));
                log();
                log_ours();
                log_copies();
                log_markers();
            }
        });
    });
}

/// Finds every address showing each buffer's pages again and closes their
/// read-write blocks, but the one each buffer last opened.
fn refresh() {
    let buffers = STATE.lock().unwrap_or_else(|e| e.into_inner()).buffers.clone();
    let mut windows = Vec::new();
    for &(start, len, _) in &buffers {
        windows.push(Window { at: start, len, buffer: start, offset: 0 });
        for page in (start / crate::watch::PAGE)..(start + len).div_ceil(crate::watch::PAGE) {
            let at = page * crate::watch::PAGE;
            let from = at.max(start);
            let to = (at + crate::watch::PAGE).min(start + len);
            for other in crate::watch::shown_elsewhere(at) {
                windows.push(Window { at: other + (from - at), len: to - from, buffer: start, offset: from - start });
            }
        }
    }
    // What each buffer's own address holds, when that changes: memory
    // neither read-write nor guarded is not closed.
    static SEEN: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());
    for &(start, len, _) in &buffers {
        let now = census(start, len);
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let changed = match seen.iter_mut().find(|e| e.0 == start) {
            Some(e) if e.1 == now => false,
            Some(e) => {
                e.1.clone_from(&now);
                true
            }
            None => {
                seen.push((start, now.clone()));
                true
            }
        };
        if changed {
            tracing::info!(start = format_args!("{start:#x}"), blocks = now, "VICTORY_WRITER: protection");
        }
    }
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if windows.len() != s.windows.len() {
        tracing::info!(addresses = windows.len(), "VICTORY_WRITER: addresses watched");
    }
    s.windows = windows;
    for w in &s.windows {
        let keep = s.buffers.iter().find(|b| b.0 == w.buffer).map_or([NONE; 2], |b| b.2);
        close_writable(w.at, w.len, keep);
    }
}

/// The blocks of `[at, at + len)` by state, protection, type and
/// allocation, as `state/protection/type@allocation:count`, and what the
/// range holds.
fn census(at: usize, len: usize) -> String {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut counts = std::collections::BTreeMap::new();
    let end = at + len;
    let mut p = at & !(BLOCK - 1);
    while p < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) } == 0 {
            break;
        }
        let run_end = (info.BaseAddress as usize + info.RegionSize).min(end.next_multiple_of(BLOCK)).max(p + BLOCK);
        *counts.entry((info.State, info.Protect, info.Type, info.AllocationBase as usize)).or_insert(0) +=
            (run_end - p) / BLOCK;
        p = run_end;
    }
    let blocks = counts
        .iter()
        .map(|((s, pr, ty, base), n)| format!("{s:#x}/{pr:#x}/{ty:#x}@{base:#x}:{n}"))
        .collect::<Vec<_>>()
        .join(" ");
    // What it holds: words other than all ones, and a sum of them, read
    // where readable.
    let mut words = vec![0u32; len / 4];
    // SAFETY: our buffer of that length; the read fails instead of faulting.
    let read = unsafe { crate::safecopy::copy(words.as_mut_ptr().cast(), at as *const u8, len / 4 * 4) };
    if !read {
        return format!("{blocks} unreadable");
    }
    let set: Vec<u32> = words.into_iter().filter(|&w| w != u32::MAX).collect();
    let sum = set.iter().fold(0u64, |a, &w| a.wrapping_mul(31).wrapping_add(u64::from(w)));
    format!("{blocks} words not all ones {} (sum {sum:#x})", set.len())
}

/// Makes the read-write blocks of `[at, at + len)` read-only, except the
/// blocks at `keep` ([`NONE`]: none).
fn close_writable(at: usize, len: usize, keep: [usize; 2]) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualProtect, VirtualQuery,
    };
    let end = at + len;
    let mut p = at & !(BLOCK - 1);
    while p < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) } == 0 {
            return;
        }
        let run_end = (info.BaseAddress as usize + info.RegionSize).min(end.next_multiple_of(BLOCK));
        // Modifiers (write-combined, uncached) stay.
        if info.State == MEM_COMMIT && info.Protect & 0xff == PAGE_READWRITE {
            let closed = PAGE_READONLY | (info.Protect & !0xff);
            let mut old = 0;
            let mut close = |from: usize, to: usize| {
                if to > from {
                    // SAFETY: title memory; only its protection changes.
                    unsafe { VirtualProtect(from as *const _, to - from, closed, &mut old) };
                }
            };
            let mut from = p;
            let mut kept: Vec<usize> = keep.into_iter().filter(|k| (p..run_end).contains(k)).collect();
            kept.sort_unstable();
            for k in kept {
                close(from, k);
                from = from.max(k + BLOCK);
            }
            close(from, run_end);
        }
        p = run_end.max(p + BLOCK);
    }
}

/// A write fault at `at` by the thread whose context `context` is: true if
/// it was in a watched buffer, whose block is open now. Called with the
/// watch's guard lock held, after the watch took its own part.
pub(crate) fn fault(at: usize, context: &windows_sys::Win32::System::Diagnostics::Debug::CONTEXT) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    if !ANY.load(Ordering::Acquire) {
        return false;
    }
    // Held briefly by the logger and by new buffers, neither of which
    // writes title memory.
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = s.windows.iter().find(|w| (w.at..w.at + w.len).contains(&at)).copied() else {
        return false;
    };
    let offset = w.offset + (at - w.at);
    let start = w.buffer;
    let block = at & !(BLOCK - 1);
    let mut old = 0;
    // SAFETY: title memory; only its protection changes.
    unsafe { VirtualProtect(block as *const _, BLOCK, PAGE_READWRITE, &mut old) };
    if old & !0xff != 0 {
        // SAFETY: as above, with the block's modifiers kept.
        unsafe { VirtualProtect(block as *const _, BLOCK, PAGE_READWRITE | (old & !0xff), &mut old) };
    }
    // The rest of this block's 64 KiB page (the watch opens whole pages)
    // closes again, but for the block opened before: a write across their
    // boundary needs both.
    let page = at & !(crate::watch::PAGE - 1);
    let from = page.max(w.at);
    let to = (page + crate::watch::PAGE).min(w.at + w.len);
    let latest = s.buffers.iter().find(|b| b.0 == start).map_or(NONE, |b| b.2[0]);
    close_writable(from, to - from, [block, latest]);
    if let Some(b) = s.buffers.iter_mut().find(|b| b.0 == start)
        && b.2[0] != block
    {
        // The block opened before stays open with this one; the one before
        // it closes.
        if b.2[1] != NONE && b.2[1] != block {
            close_writable(b.2[1], BLOCK, [NONE; 2]);
        }
        b.2 = [block, b.2[0]];
    }
    let rip = context.Rip as usize;
    let found = s.records.iter().position(|r| r.rip == rip && r.buffer == start);
    let i = match found {
        Some(i) => i,
        None if s.records.len() < s.records.capacity() => {
            let base = allocation(rip).unwrap_or(0);
            let stack = returns(context.Rsp as usize, base);
            s.records.push(Record { buffer: start, rip, base, first: offset, stack, ..Default::default() });
            s.records.len() - 1
        }
        None => return true,
    };
    let r = &mut s.records[i];
    if r.faults < SAMPLES {
        let c = context;
        r.regs[r.faults as usize] = [
            c.Rax, c.Rbx, c.Rcx, c.Rdx, c.Rsi, c.Rdi, c.Rbp, c.Rsp, c.R8, c.R9, c.R10, c.R11, c.R12, c.R13, c.R14, c.R15,
        ];
        r.at[r.faults as usize] = offset;
    }
    r.faults = r.faults.saturating_add(1);
    r.last = offset;
    true
}

/// The start of the allocation holding `at`.
fn allocation(at: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    (n != 0).then_some(info.AllocationBase as usize)
}

/// Quadwords on the stack from `rsp` that point into executable memory of
/// the allocation at `base`, nearest first.
fn returns(rsp: usize, base: usize) -> [usize; 8] {
    let own = returns_in(rsp, base, true);
    // A library routine (a fill, a copy) has its callers elsewhere: then the
    // executable addresses of other allocations, logged with their own.
    if own[0] == 0 { returns_in(rsp, base, false) } else { own }
}

fn returns_in(rsp: usize, base: usize, same: bool) -> [usize; 8] {
    use windows_sys::Win32::System::Memory::{
        MEMORY_BASIC_INFORMATION, PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
        VirtualQuery,
    };
    let mut out = [0; 8];
    if base == 0 {
        return out;
    }
    let mut n = 0;
    for i in 0..1024 {
        let at = rsp + i * 8;
        let mut value = 0u64;
        // SAFETY: eight bytes of ours; the stack read fails instead of
        // faulting past its end.
        if !unsafe { crate::safecopy::copy((&raw mut value).cast(), at as *const u8, 8) } {
            break;
        }
        let v = value as usize;
        if same && (v < base || v - base > 1 << 30) || !same && v < 0x10000 {
            continue;
        }
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let ok = unsafe { VirtualQuery(v as *const _, &mut info, size_of_val(&info)) } != 0;
        let exec = PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
        if ok && (info.AllocationBase as usize == base) == same && info.Protect & exec != 0 {
            out[n] = v;
            n += 1;
            if n == out.len() {
                break;
            }
        }
    }
    out
}

/// Logs the instructions recorded, each again when its count grew.
fn log() {
    let records: Vec<Record> = {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for r in &mut s.records {
            if r.faults != r.logged_faults {
                out.push(*r);
                r.logged_faults = r.faults;
            }
        }
        out
    };
    for r in records {
        let rel = |v: usize| {
            if r.base != 0 && v >= r.base { format!("+{:#x}", v - r.base) } else { format!("{v:#x}") }
        };
        let stack: Vec<String> = r
            .stack
            .iter()
            .filter(|&&v| v != 0)
            .map(|&v| match allocation(v) {
                Some(b) if b != r.base => format!("{b:#x}+{:#x}", v - b),
                _ => rel(v),
            })
            .collect();
        let regs: Vec<String> = (0..(r.faults.min(SAMPLES) as usize))
            .map(|k| {
                let names = [
                    "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "rsp", "r8", "r9", "r10", "r11", "r12", "r13",
                    "r14", "r15",
                ];
                let list: Vec<String> =
                    names.iter().zip(r.regs[k]).map(|(n, v)| format!("{n}={v:#x}")).collect();
                format!("at +{:#x}: {}", r.at[k], list.join(" "))
            })
            .collect();
        tracing::info!(
            buffer = format_args!("{:#x}", r.buffer),
            code = format_args!("{} (allocation {:#x})", rel(r.rip), r.base),
            faults = r.faults,
            offsets = format_args!("+{:#x}..+{:#x}", r.first, r.last),
            stack = stack.join(" "),
            "VICTORY_WRITER: written by; {}",
            regs.join("; ")
        );
    }
}

/// Writes of our own into watched buffers, by who announced them: the
/// count, the bytes, and the first stacks.
struct Ours {
    buffer: usize,
    who: &'static str,
    count: u64,
    bytes: u64,
    stacks: Vec<std::backtrace::Backtrace>,
    logged: u64,
}

static OURS: Mutex<Vec<Ours>> = Mutex::new(Vec::new());

/// Stacks kept per buffer and writer.
const STACKS: usize = 3;

/// Our own write of `[at, at + len)` into title memory, announced as `who`
/// (GPU work copied back, the runtime or the kernel): recorded where it
/// touches a watched buffer.
pub(crate) fn ours(at: usize, len: usize, who: &'static str) {
    if !ANY.load(Ordering::Acquire) {
        return;
    }
    let buffer = {
        let s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        s.windows.iter().find(|w| at < w.at + w.len && w.at < at + len).map(|w| w.buffer)
    };
    let Some(buffer) = buffer else {
        return;
    };
    let mut ours = OURS.lock().unwrap_or_else(|e| e.into_inner());
    let i = match ours.iter().position(|o| o.buffer == buffer && o.who == who) {
        Some(i) => i,
        None => {
            ours.push(Ours { buffer, who, count: 0, bytes: 0, stacks: Vec::new(), logged: 0 });
            ours.len() - 1
        }
    };
    let o = &mut ours[i];
    o.count += 1;
    o.bytes += len as u64;
    if o.stacks.len() < STACKS {
        o.stacks.push(std::backtrace::Backtrace::force_capture());
    }
}

/// A copy of ours failed on a watched buffer's closed block (the copy's
/// own fault exit took it): counted, without waiting for a lock.
pub(crate) fn copy_failed(at: usize) {
    if !ANY.load(Ordering::Acquire) {
        return;
    }
    let Ok(s) = STATE.try_lock() else {
        return;
    };
    if s.windows.iter().any(|w| (w.at..w.at + w.len).contains(&at)) {
        COPIES_FAILED.fetch_add(1, Ordering::Relaxed);
    }
}

static COPIES_FAILED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Logs our own writes recorded since the last call.
fn log_ours() {
    let mut ours = OURS.lock().unwrap_or_else(|e| e.into_inner());
    for o in ours.iter_mut().filter(|o| o.count != o.logged) {
        let first = o.logged == 0;
        o.logged = o.count;
        let stacks = if first {
            o.stacks.iter().map(|b| format!("\n{b}")).collect::<String>()
        } else {
            String::new()
        };
        tracing::info!(
            buffer = format_args!("{:#x}", o.buffer),
            who = o.who,
            count = o.count,
            bytes = o.bytes,
            copies_failed = COPIES_FAILED.load(Ordering::Relaxed),
            "VICTORY_WRITER: written by us{stacks}"
        );
    }
}

/// The host copies (their title ranges) whose shader-marked pages were
/// copied back into watched buffers, and how often: buffer, copy start,
/// copy length, pages, pages last logged.
type Copies = Vec<(usize, usize, usize, u64, u64)>;
static COPIES: Mutex<Copies> = Mutex::new(Vec::new());

/// A marked page of the host copy of `[start, start + len)` goes back to
/// `[at, at + n)`: recorded where that touches a watched buffer.
pub(crate) fn copy_of(at: usize, n: usize, start: usize, len: usize) {
    if !ANY.load(Ordering::Acquire) {
        return;
    }
    let buffer = {
        let s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        s.windows.iter().find(|w| at < w.at + w.len && w.at < at + n).map(|w| w.buffer)
    };
    let Some(buffer) = buffer else {
        return;
    };
    let mut copies = COPIES.lock().unwrap_or_else(|e| e.into_inner());
    match copies.iter_mut().find(|c| c.0 == buffer && c.1 == start && c.2 == len) {
        Some(c) => c.3 += 1,
        None => copies.push((buffer, start, len, 1, 0)),
    }
}

/// Logs the copies [`copy_of`] recorded, each again when its count grew.
fn log_copies() {
    let mut copies = COPIES.lock().unwrap_or_else(|e| e.into_inner());
    for c in copies.iter_mut().filter(|c| c.3 != c.4) {
        c.4 = c.3;
        tracing::info!(
            buffer = format_args!("{:#x}", c.0),
            copy = format_args!("{:#x}+{:#x}", c.1, c.2),
            pages = c.3,
            "VICTORY_WRITER: copied back from the host copy"
        );
    }
}

/// Per watched buffer: how many submissions marked its pages, how many of
/// them bound each pipeline (what wrote it is among the most frequent), and
/// the count last logged.
type Markers = Vec<(usize, u64, std::collections::BTreeMap<String, u64>, u64)>;
static MARKERS: Mutex<Markers> = Mutex::new(Vec::new());

/// A submission's shaders marked `pages` (title page addresses) as written;
/// `pipelines` gives the pipelines its lists bound.
pub(crate) fn marked(
    pages: impl Iterator<Item = usize>,
    pipelines: impl FnOnce() -> std::collections::BTreeSet<String>,
) {
    if !ANY.load(Ordering::Acquire) {
        return;
    }
    let mut hit: Vec<usize> = {
        let s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        pages
            .filter_map(|p| {
                s.windows
                    .iter()
                    .find(|w| p < w.at + w.len && w.at < p + crate::watch::PAGE)
                    .map(|w| w.buffer)
            })
            .collect()
    };
    if hit.is_empty() {
        return;
    }
    hit.sort_unstable();
    hit.dedup();
    let all = pipelines();
    let mut markers = MARKERS.lock().unwrap_or_else(|e| e.into_inner());
    for buffer in hit {
        let m = match markers.iter().position(|m| m.0 == buffer) {
            Some(i) => &mut markers[i],
            None => {
                markers.push((buffer, 0, Default::default(), 0));
                markers.last_mut().expect("pushed")
            }
        };
        m.1 += 1;
        if m.1 <= 8 {
            tracing::info!(
                buffer = format_args!("{buffer:#x}"),
                submission = m.1,
                count = all.len(),
                pipelines = ?all,
                "VICTORY_WRITER: a submission that marked it"
            );
        }
        if all.is_empty() {
            *m.2.entry("(no pipeline)".to_owned()).or_default() += 1;
        }
        for p in &all {
            *m.2.entry(p.clone()).or_default() += 1;
        }
    }
}

/// Logs [`marked`]'s counts, each buffer again when it was marked again:
/// the pipelines bound by the most of its marking submissions.
fn log_markers() {
    let mut markers = MARKERS.lock().unwrap_or_else(|e| e.into_inner());
    for m in markers.iter_mut().filter(|m| m.1 != m.3) {
        m.3 = m.1;
        let mut top: Vec<(&String, &u64)> = m.2.iter().collect();
        top.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        top.truncate(40);
        tracing::info!(
            buffer = format_args!("{:#x}", m.0),
            submissions = m.1,
            pipelines = ?top,
            "VICTORY_WRITER: pipelines bound by the submissions that marked it"
        );
    }
}
