//! Diagnostics: what happened to each title page a disk load left without
//! bytes (`crate::lazy`, `crate::watch`), for the crash report. A title
//! that reads a bad pointer from such a page shows whether the page holds
//! its load's bytes there (the load itself, or where it was read from, is
//! wrong), or other bytes (something wrote it after, or it was filled from
//! another load), and every step that page went through. For every page,
//! also the last writes the title's code did not make itself (write-backs
//! of host copies, kernel reads) and remaps: who last wrote memory a bad
//! pointer came from.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::lazy::Load;
use crate::watch::PAGE;

/// Steps kept per page, newest last.
const STEPS: usize = 8;

struct Step {
    /// Seconds since the first step of the process.
    at: f32,
    what: &'static str,
    /// The load and where in it the page starts, where the step names one.
    /// Not kept alive by the trail: a step pushed out must never drop a
    /// load, whose copy's drop takes the watch's lock, which callers of
    /// [`step`] may hold.
    load: Option<(Weak<Load>, usize)>,
}

static TRAIL: Mutex<Option<HashMap<usize, Vec<Step>>>> = Mutex::new(None);

fn seconds() -> f32 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs_f32()
}

/// Page `page` (a page number) went through `what`, with `load` at that
/// offset where given.
pub(crate) fn step(page: usize, what: &'static str, load: Option<(&Arc<Load>, usize)>) {
    let at = seconds();
    let mut trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    let steps = trail
        .get_or_insert_with(HashMap::new)
        .entry(page)
        .or_default();
    push(
        steps,
        Step {
            at,
            what,
            load: load.map(|(l, o)| (Arc::downgrade(l), o)),
        },
    );
}

/// Adds `step`; when full, the oldest step after the first few goes (how
/// the page was first left and filled stays).
fn push(steps: &mut Vec<Step>, step: Step) {
    const KEPT: usize = 3;
    if steps.len() == STEPS {
        steps.remove(KEPT);
    }
    steps.push(step);
}

/// [`step`] for pages that have a trail already (every page disk loads
/// once left without bytes): the steps of other writers there.
pub(crate) fn step_if_seen(first: usize, last: usize, what: &'static str) {
    let mut trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(trail) = trail.as_mut() else {
        return;
    };
    let at = seconds();
    // A range may be far larger than the trail (a title's saturated length).
    let pages: Vec<usize> = if last.saturating_sub(first) > trail.len() {
        trail
            .keys()
            .copied()
            .filter(|p| (first..last).contains(p))
            .collect()
    } else {
        (first..last).filter(|p| trail.contains_key(p)).collect()
    };
    for page in pages {
        if let Some(steps) = trail.get_mut(&page) {
            push(
                steps,
                Step {
                    at,
                    what,
                    load: None,
                },
            );
        }
    }
}

/// Writes kept per page, newest last.
const WRITES: usize = 4;

/// Pages one write is kept for at most: a title's lengths may be saturated
/// (`fread`'s size times count).
const WRITE_PAGES: usize = 1024;

/// A write into title memory that the title's own code did not make, or a
/// change of what an address shows.
struct Write {
    at: f32,
    what: &'static str,
    /// Where in the page, and how many bytes there.
    from: u32,
    len: u32,
    /// The host copy whose bytes went there: its title address and length.
    copy: Option<(u64, u64)>,
}

/// Every page's last writes, whether or not a disk load left it: a title
/// that reads a bad pointer shows who last wrote the memory it came from.
static WRITTEN: Mutex<Option<HashMap<usize, Vec<Write>>>> = Mutex::new(None);

/// `what` wrote `[at, at + len)` of title memory (from host copy `copy`
/// where given), or changed what it shows.
pub(crate) fn wrote(at: usize, len: usize, what: &'static str, copy: Option<(u64, u64)>) {
    let now = seconds();
    let end = at.saturating_add(len);
    let first = at / PAGE;
    let last = end.div_ceil(PAGE).min(first + WRITE_PAGES);
    let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    let written = written.get_or_insert_with(HashMap::new);
    for page in first..last {
        let from = at.max(page * PAGE);
        let to = end.min((page + 1).saturating_mul(PAGE));
        let writes = written.entry(page).or_default();
        if writes.len() == WRITES {
            writes.remove(0);
        }
        writes.push(Write {
            at: now,
            what,
            from: (from - page * PAGE) as u32,
            len: (to - from) as u32,
            copy,
        });
    }
}

/// Whether quadword `q` holds only infinities: four halves or two floats,
/// each `+inf` or `-inf` (an empty box's corners).
fn infinities(q: u64) -> bool {
    let halves = (0..4).all(|k| matches!((q >> (16 * k)) as u16, 0x7c00 | 0xfc00));
    let floats = (0..2).all(|k| matches!((q >> (32 * k)) as u32, 0x7f80_0000 | 0xff80_0000));
    halves || floats
}

/// Whether writes the guards do not see ([`crate::watch::Writing`]) and
/// ranges GPU work may have written in place are scanned for empty bounds
/// (`VICTORY_PROBE_EMPTY_BOUNDS=1`; a scan reads up to 64 MiB a write).
/// Each in-place range is read before and after every submission; bounds
/// found only after appeared while the lists ran (written by the GPU, or
/// by a title thread meanwhile).
pub(crate) fn probe_empty_bounds() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_PROBE_EMPTY_BOUNDS").is_ok_and(|v| v == "1"))
}

/// After a write that `what` names into `[at, at + len)` (pages [`wrote`]
/// keeps at most): the first quadword of -1 beside one of infinities in
/// each page, the empty bounds the title faulted on reading as a pointer,
/// becomes a write of the page's trail, so that a crash report tells
/// whether that write brought them.
pub(crate) fn scan_empty_bounds(at: usize, len: usize, what: &'static str) {
    scan_new_empty_bounds(at, len, &[], what);
}

/// [`scan_empty_bounds`], leaving out the bounds at `before` (addresses
/// [`empty_bounds`] gave before the write): what is left appeared since.
/// Returns the bounds noted (the first new ones of each page).
pub(crate) fn scan_new_empty_bounds(at: usize, len: usize, before: &[usize], what: &'static str) -> Vec<usize> {
    let mut noted = Vec::new();
    for hit in empty_bounds(at, len) {
        if noted.last().is_some_and(|&n: &usize| n / PAGE == hit / PAGE) || before.binary_search(&hit).is_ok() {
            continue;
        }
        noted.push(hit);
        wrote(hit, 16, what, None);
        // Also where else the title shows the page: the address its code
        // reads may be another mapping of it.
        for other in crate::watch::shown_elsewhere(hit) {
            wrote(other + hit % PAGE, 16, what, None);
        }
    }
    noted
}

/// In-place ranges scanned before and after a submission, and those where
/// empty bounds appeared: [written, only read] x [scanned, with a hit].
static PROBED: [[std::sync::atomic::AtomicU64; 2]; 2] = [
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)],
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)],
];

/// Counts one in-place range scanned (`written` by the lists, or only read)
/// and whether empty bounds appeared in it; every 20000 ranges the totals
/// are logged: hits in ranges only read are mostly a title thread's (the
/// control, `Host::execute`), so a like share in written ranges says those
/// are mostly not the GPU's either.
pub(crate) fn probe_count(written: bool, hit: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let k = usize::from(!written);
    let n = PROBED[k][0].fetch_add(1, Relaxed) + 1;
    if hit {
        PROBED[k][1].fetch_add(1, Relaxed);
    }
    let all = n + PROBED[1 - k][0].load(Relaxed);
    if all.is_multiple_of(20000) {
        let g = |i: usize, j: usize| PROBED[i][j].load(Relaxed);
        tracing::info!(
            "empty-bounds probe: written in place {} ranges, {} with bounds appeared; only read {} ranges, {} with bounds appeared",
            g(0, 0), g(0, 1), g(1, 0), g(1, 1)
        );
    }
}

/// The title addresses (the first of each page) of quadwords of -1 beside
/// one of infinities in `gpu`, the bytes of title memory at `at`, where
/// `old` held no -1: aligned to 8 in title memory, as [`empty_bounds`].
fn own_empty_bounds(at: usize, gpu: &[u8], old: &[u8]) -> Vec<usize> {
    let skip = at.wrapping_neg() & 7;
    let (at, gpu, old) = (at + skip, gpu.get(skip..).unwrap_or(&[]), old.get(skip..).unwrap_or(&[]));
    let q = |b: &[u8], i: usize| b.get(8 * i..8 * i + 8).map(|w| u64::from_le_bytes(w.try_into().expect("8 bytes")));
    let n = gpu.len().min(old.len()) / 8;
    let mut hits: Vec<usize> = Vec::new();
    for i in 0..n {
        if q(gpu, i) != Some(u64::MAX) || q(old, i) == Some(u64::MAX) {
            continue;
        }
        let beside = |j: usize| j < n && q(gpu, j).is_some_and(infinities);
        if !(beside(i + 1) || (i > 0 && beside(i - 1))) {
            continue;
        }
        let hit = at + 8 * i;
        if hits.last().is_some_and(|&h| h / PAGE == hit / PAGE) {
            continue;
        }
        hits.push(hit);
    }
    hits
}

/// Copy-back of a page wrote `now` over title memory `title` at `at`: each
/// run of bytes it changed goes into the trail as `what` (at most 32), and
/// a run within 64 bytes of a pointer into a loaded image (a CPU object's
/// table of functions, which GPU work does not write beside) is logged with
/// its bytes before and after (at most 64 lines). Returns the bytes changed.
pub(crate) fn copied_back(at: usize, title: &[u8], now: &[u8], what: &'static str, copy: (u64, u64)) -> usize {
    use std::sync::atomic::{AtomicU32, Ordering};
    static LINES: AtomicU32 = AtomicU32::new(0);
    const BESIDE: usize = 64;
    let n = title.len().min(now.len());
    let (mut k, mut runs, mut changed) = (0, 0, 0);
    while k < n {
        // Equal words skipped whole: most of a page is.
        if k % 8 == 0 && k + 8 <= n && title[k..k + 8] == now[k..k + 8] {
            k += 8;
            continue;
        }
        if title[k] == now[k] {
            k += 1;
            continue;
        }
        let from = k;
        while k < n && title[k] != now[k] {
            k += 1;
        }
        changed += k - from;
        if runs < 32 {
            wrote(at + from, k - from, what, Some(copy));
        }
        runs += 1;
        if runs > 32 || LINES.load(Ordering::Relaxed) >= 64 {
            continue;
        }
        let (lo, hi) = (from.saturating_sub(BESIDE) & !7, (k + BESIDE).min(n) & !7);
        let word = |w: usize| u64::from_le_bytes(title[w..w + 8].try_into().unwrap_or_default());
        let Some(code) = (lo..hi).step_by(8).find(|&w| in_image(word(w))) else { continue };
        if LINES.fetch_add(1, Ordering::Relaxed) >= 64 {
            continue;
        }
        let shown = |b: &[u8]| b.iter().take(16).map(|x| format!("{x:02x}")).collect::<String>();
        tracing::warn!(
            address = format_args!("{:#x}", at + from),
            len = k - from,
            before = shown(&title[from..k]),
            after = shown(&now[from..k]),
            code_word = format_args!("{:+#x}", code as i64 - from as i64),
            copy = format_args!("{:#x}+{:#x}", copy.0, copy.1),
            "{what}: bytes beside a pointer into code (a CPU object?) (probe)"
        );
        // How the page came to be shown where the GPU wrote it and where
        // the title keeps objects: what each address shows and when it was
        // mapped there (the first lines only).
        if LINES.load(Ordering::Relaxed) <= 8 {
            let page = (at + from) / PAGE * PAGE;
            let elsewhere: Vec<String> = crate::watch::try_shown_elsewhere(page)
                .unwrap_or_default()
                .into_iter()
                .map(|o| format!("{o:#x}: {}", crate::inplace::physical(o as u64).unwrap_or_default()))
                .collect();
            tracing::warn!(
                page = format_args!("{page:#x}"),
                here = crate::inplace::physical(page as u64).unwrap_or_default(),
                elsewhere = elsewhere.join(" | "),
                writers = crate::memory::miss_probe::host_copy_writers(page),
                "bytes beside a pointer into code: the page's mappings (probe)"
            );
        }
    }
    changed
}

/// Whether `word` points into a loaded image. The answer is kept per
/// 64 KiB (the allocation granularity: one allocation each), as GPU data
/// is full of title addresses and a query per word cost copy-back seconds
/// a frame.
pub(crate) fn in_image(word: u64) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_IMAGE, MEMORY_BASIC_INFORMATION, VirtualQuery};
    static KNOWN: Mutex<Option<HashMap<u64, bool>>> = Mutex::new(None);
    // Canonical user addresses above the low 4 GiB only: small numbers
    // and floats in a high half are not pointers.
    if !(0x1_0000_0000..0x8000_0000_0000).contains(&word) {
        return false;
    }
    let granule = word >> 16;
    if let Some(&known) = KNOWN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).get(&granule) {
        return known;
    }
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: a query of our own address space into a local.
    let got = unsafe { VirtualQuery(word as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
    let image = got != 0 && info.Type == MEM_IMAGE;
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let known = known.get_or_insert_with(HashMap::new);
    if known.len() >= 1 << 16 {
        known.clear();
    }
    known.insert(granule, image);
    image
}

/// Copy-backs (`VICTORY_PROBE_EMPTY_BOUNDS`): `gpu` is what a host copy of
/// title memory at `at` holds after a submission, `old` what it held
/// before. Empty bounds among the quadwords the GPU changed are its own
/// writes (unlike [`scan_new_empty_bounds`], whose hits a title thread may
/// have written meanwhile): each becomes a write of the trail, here and
/// where else the title shows the page, and the first few are logged with
/// the copy (`copy`: its title address and length).
pub(crate) fn gpu_wrote_empty_bounds(at: usize, gpu: &[u8], old: &[u8], copy: (u64, u64)) {
    if !probe_empty_bounds() {
        return;
    }
    for hit in own_empty_bounds(at, gpu, old) {
        const WHAT: &str = "the GPU's own bytes: -1 beside infinities (empty bounds), written back";
        wrote(hit, 16, WHAT, Some(copy));
        let others = crate::watch::shown_elsewhere(hit);
        for &other in &others {
            wrote(other + hit % PAGE, 16, WHAT, Some(copy));
        }
        static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 300 {
            tracing::warn!(
                hit = format_args!("{hit:#x}"),
                copy = format_args!("{:#x}+{:#x}", copy.0, copy.1),
                shown_also = ?others.iter().map(|p| format!("{:#x}", p + hit % PAGE)).collect::<Vec<_>>(),
                "GPU work wrote empty bounds into title memory (its own bytes, written back)"
            );
        }
    }
}

/// The addresses in `[at, at + len)` (pages [`wrote`] keeps at most), in
/// order, of each quadword of -1 beside one of infinities.
pub(crate) fn empty_bounds(at: usize, len: usize) -> Vec<usize> {
    let end = at.saturating_add(len).min((at / PAGE * PAGE).saturating_add(WRITE_PAGES * PAGE));
    let mut hits = Vec::new();
    let mut page = at / PAGE * PAGE;
    while page < end {
        let (from, to) = (at.max(page) & !7, end.min(page.saturating_add(PAGE)));
        let n = to.saturating_sub(from) / 8;
        let mut q = vec![0u64; n];
        if n >= 2 && crate::host::read_kernel(from as *const u8, q.as_mut_ptr().cast(), 8 * n) {
            hits.extend((0..n).filter(|&i| {
                q[i] == u64::MAX && (q.get(i + 1).is_some_and(|&b| infinities(b)) || (i > 0 && infinities(q[i - 1])))
            }).map(|i| from + 8 * i));
        }
        let Some(next) = page.checked_add(PAGE) else { break };
        page = next;
    }
    hits
}

/// The last writes of the page holding `at` ([`wrote`]), oldest first.
fn writes(at: usize) -> Option<String> {
    let written = WRITTEN.try_lock().ok()?;
    let writes = written.as_ref()?.get(&(at / PAGE))?;
    let now = seconds();
    let text: Vec<String> = writes
        .iter()
        .map(|w| {
            let copy = w.copy.map_or(String::new(), |(a, l)| format!(" from the copy of {a:#x}+{l:#x}"));
            format!(
                "{:.1}s ago {} +{:#x}..+{:#x}{copy}",
                now - w.at,
                w.what,
                w.from,
                w.from + w.len
            )
        })
        .collect();
    Some(format!("page {:#x} last written: {}", at / PAGE * PAGE, text.join("; ")))
}

/// For the crash report: [`loaded`] and [`writes`] of the page holding
/// `at`, and the GPU copies holding it (`crate::shadow::holding`). `None`
/// if it has none, or another thread holds them (a crash on several threads
/// at once).
pub fn note(at: u64) -> Option<String> {
    let mut parts: Vec<String> =
        [loaded(at), writes(at as usize), crate::shadow::holding(at), crate::inplace::physical(at)].into_iter().flatten().collect();
    // The same physical page at other addresses: GPU work writing there
    // lands here (empty bounds seen there are noted on this page too,
    // [`scan_new_empty_bounds`]).
    for other in crate::watch::try_shown_elsewhere(at as usize).unwrap_or_default() {
        let there = other as u64 + at % PAGE as u64;
        let what: Vec<String> = [writes(there as usize), crate::shadow::holding(there)].into_iter().flatten().collect();
        let what = if what.is_empty() { "no writes kept".to_string() } else { what.join("; ") };
        parts.push(format!("shown also at {there:#x}: {what}"));
    }
    (!parts.is_empty()).then(|| parts.join("\n    "))
}

/// The trail of the page holding `at`, and, for the newest step naming a
/// load, the eight quadwords at `at` in memory and in that load. `None` if
/// the page has no trail (no disk load ever left it without bytes).
fn loaded(at: u64) -> Option<String> {
    let at = at as usize;
    let page = at / PAGE;
    let (steps, load) = {
        let trail = TRAIL.try_lock().ok()?;
        let steps = trail.as_ref()?.get(&page)?;
        let now = seconds();
        let text: Vec<String> = steps
            .iter()
            .map(|s| match &s.load {
                Some((l, o)) => format!(
                    "{:.1}s ago {} (load {} +{o:#x})",
                    now - s.at,
                    s.what,
                    l.upgrade().map_or_else(|| "gone".to_string(), |l| l.name())
                ),
                None => format!("{:.1}s ago {}", now - s.at, s.what),
            })
            .collect();
        let load = steps
            .iter()
            .rev()
            .find_map(|s| s.load.as_ref())
            .and_then(|(l, o)| Some((l.upgrade()?, *o)));
        (text.join("; "), load)
    };
    let mut out = format!("page {:#x}: {steps}", page * PAGE);
    if let Some((load, offset)) = load {
        let within = at % PAGE;
        let n = 64.min(PAGE - within);
        let mut memory = vec![0u8; n];
        let mut from_load = vec![0u8; n];
        let read = crate::host::read_kernel(at as *const u8, memory.as_mut_ptr(), n);
        let loaded = load.bytes(offset + within, &mut from_load);
        let words = |b: &[u8]| {
            b.as_chunks::<8>()
                .0
                .iter()
                .map(|w| format!("{:#x}", u64::from_le_bytes(*w)))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let differ = |a: &[u8], b: &[u8]| a.iter().zip(b).filter(|(x, y)| x != y).count();
        out.push_str(&match (read, loaded) {
            (true, true) if memory == from_load => {
                format!("\n    memory = load: {}", words(&memory))
            }
            (true, true) => format!(
                "\n    memory: {}\n    load:   {} ({} of {n} bytes differ)",
                words(&memory),
                words(&from_load),
                differ(&memory, &from_load)
            ),
            (false, true) => format!("\n    memory not readable; load: {}", words(&from_load)),
            (_, false) => "\n    the load's bytes could not be read".to_string(),
        });
        // The whole page against the load: where the title wrote after the
        // fill, and how much.
        let mut page_bytes = vec![0u8; PAGE];
        let mut load_page = vec![0u8; PAGE];
        if crate::host::read_kernel((page * PAGE) as *const u8, page_bytes.as_mut_ptr(), PAGE)
            && load.bytes(offset, &mut load_page)
        {
            let first = page_bytes.iter().zip(&load_page).position(|(a, b)| a != b);
            out.push_str(&format!(
                "\n    whole page: {} of {PAGE} bytes differ from the load{}",
                differ(&page_bytes, &load_page),
                first.map_or(String::new(), |f| format!(", first at +{f:#x}"))
            ));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` whole pages this test alone owns: a fresh write-watched
    /// allocation, whose pages no other test's memory shares. The maps
    /// [`note`] reads key pages by number and outlive the tests whose
    /// memory they name, so those of a finished test (freed and handed to
    /// ours) still hold its records: dropped first.
    fn owned(n: usize) -> usize {
        let p = crate::watch::tests::pool(n);
        let pages = p / PAGE..p / PAGE + n;
        let mut trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(trail) = trail.as_mut() {
            trail.retain(|page, _| !pages.contains(page));
        }
        drop(trail);
        let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(written) = written.as_mut() {
            written.retain(|page, _| !pages.contains(page));
        }
        p
    }

    /// [`note`] of an address this test's records name: it gives up while
    /// another thread holds one of the maps it reads without waiting (a
    /// crash there would wait forever), so keep asking; the records do not
    /// go anywhere.
    fn noted(at: u64) -> String {
        let start = std::time::Instant::now();
        loop {
            match note(at) {
                Some(n) => return n,
                None if start.elapsed() < std::time::Duration::from_secs(10) => {
                    std::thread::yield_now();
                }
                None => panic!("no note of {at:#x}: the maps stayed held"),
            }
        }
    }

    struct Bytes(Vec<u8>);

    impl crate::lazy::Source for Bytes {
        fn size(&self) -> usize {
            self.0.len()
        }
        fn whole(&self) -> bool {
            false
        }
        fn read(&self, at: usize, out: &mut [u8]) -> bool {
            out.copy_from_slice(&self.0[at..at + out.len()]);
            true
        }
    }

    #[test]
    fn a_note_tells_the_steps_and_where_memory_and_load_differ() {
        let page = owned(3);
        let loaded: Vec<u8> = (0..PAGE).map(|i| (i * 7) as u8).collect();
        // SAFETY: our pages from `owned`, filled with the load's bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(loaded.as_ptr(), page as *mut u8, PAGE);
            (page as *mut u8).add(0x48).write_volatile(loaded[0x48] ^ 0xff);
        }
        let load = Load::new(Box::new(Bytes(loaded)));
        step(page / PAGE, "left without bytes", Some((&load, 0)));
        step_if_seen(page / PAGE, usize::MAX, "written by the title");
        let n = noted((page + 0x40) as u64);
        assert!(n.contains("left without bytes (load"), "{n}");
        assert!(n.contains("written by the title"), "{n}");
        assert!(n.contains("1 of 64 bytes differ"), "{n}");
        assert!(
            n.contains("1 of 65536 bytes differ from the load, first at +0x48"),
            "{n}"
        );
        assert!(note((page + PAGE) as u64).is_none());
        crate::watch::tests::free(page);
    }

    #[test]
    fn a_write_of_empty_bounds_is_noted() {
        // Only read: fresh committed pages will do.
        let page = owned(3);
        let put = |offset: usize, q: u64| {
            // SAFETY: a quadword of our pages from `owned`.
            unsafe { ((page + offset) as *mut u64).write_volatile(q) }
        };
        put(0x50, u64::MAX);
        put(0x58, 0x7f80_0000_ff80_0000);
        put(PAGE + 0x100, 0xfc00_fc00_7c00_7c00);
        put(PAGE + 0x108, u64::MAX);
        put(PAGE + 0x200, u64::MAX);
        scan_empty_bounds(page + 8, 2 * PAGE - 64, "test: empty bounds");
        let n = noted((page + 0x50) as u64);
        assert!(n.contains("test: empty bounds +0x50..+0x60"), "floats after -1: {n}");
        let n = noted((page + PAGE) as u64);
        assert!(n.contains("test: empty bounds +0x108..+0x118"), "halves before -1: {n}");
        assert!(!n.contains("+0x200"), "-1 alone is not one: {n}");
        crate::watch::tests::free(page);
    }

    #[test]
    fn only_empty_bounds_that_appeared_are_noted() {
        // Only read: fresh committed pages will do.
        let page = owned(2);
        let put = |offset: usize, q: u64| {
            // SAFETY: a quadword of our pages from `owned`.
            unsafe { ((page + offset) as *mut u64).write_volatile(q) }
        };
        put(0x40, u64::MAX);
        put(0x48, 0x7f80_0000_7f80_0000);
        let before = empty_bounds(page, PAGE);
        assert_eq!(before, [page + 0x40]);
        put(0x300, u64::MAX);
        put(0x308, 0xff80_0000_ff80_0000);
        let new = scan_new_empty_bounds(page, PAGE, &before, "test: appeared");
        assert_eq!(new, [page + 0x300], "the new one only");
        let n = noted((page + 0x40) as u64);
        assert!(n.contains("test: appeared +0x300..+0x310"), "the new one: {n}");
        assert!(!n.contains("+0x40..+0x50"), "not the one there before: {n}");
        crate::watch::tests::free(page);
    }

    #[test]
    fn only_empty_bounds_the_gpu_changed_are_its_own() {
        // An address no test maps: only numbers are compared.
        let at = 0x7_2340_0000usize;
        let mut old = vec![0u8; PAGE + 64];
        let put = |b: &mut [u8], offset: usize, q: u64| b[offset..offset + 8].copy_from_slice(&q.to_le_bytes());
        // There before: not the GPU's.
        put(&mut old, 0x40, u64::MAX);
        put(&mut old, 0x48, 0x7f80_0000_7f80_0000);
        let mut gpu = old.clone();
        // Written by the GPU: the first of the page counts, then the next page's.
        put(&mut gpu, 0x100, u64::MAX);
        put(&mut gpu, 0x108, 0xff80_0000_ff80_0000);
        put(&mut gpu, 0x200, u64::MAX);
        put(&mut gpu, 0x1f8, 0x7c00_fc00_7c00_7c00);
        put(&mut gpu, PAGE + 8, u64::MAX);
        put(&mut gpu, PAGE + 16, 0x7f80_0000_ff80_0000);
        // -1 beside no infinities: not bounds.
        put(&mut gpu, 0x400, u64::MAX);
        assert_eq!(own_empty_bounds(at, &gpu, &old), [at + 0x100, at + PAGE + 8]);
        // From an address 4 bytes past a quadword: the same quadwords of
        // title memory.
        assert_eq!(own_empty_bounds(at - 4, &[&[0u8; 4][..], &gpu].concat(), &[&[0u8; 4][..], &old].concat()), [at + 0x100, at + PAGE + 8]);
    }

    #[test]
    fn a_note_tells_the_last_writes_of_any_page() {
        // An address no test maps: the trail only keeps numbers.
        let page = 0x7_1234_0000usize;
        for k in 0..WRITES + 1 {
            wrote(page + 0x100 * k, 0x10, "written by GPU work", Some((0x7_1230_0000, 0x8_0000)));
        }
        wrote(page + PAGE - 8, 16, "written by the runtime or the kernel", None);
        let n = noted((page + 0x40) as u64);
        assert!(!n.contains("+0x0..+0x10 "), "the oldest write went: {n}");
        assert!(n.contains("written by GPU work +0x400..+0x410 from the copy of 0x712300000+0x80000"), "{n}");
        assert!(n.contains("written by the runtime or the kernel +0xfff8..+0x10000"), "{n}");
        let next = noted((page + PAGE) as u64);
        assert!(next.contains("+0x0..+0x8"), "{next}");
        assert_eq!(n.matches("ago").count(), WRITES);
    }

    /// Copy-back counts the bytes it changed, run by run, across equal
    /// words skipped whole and runs that straddle a word.
    #[test]
    fn copied_back_counts_changed_bytes() {
        let title = vec![0u8; 256];
        let mut now = title.clone();
        now[6..11].fill(1);
        now[100] = 2;
        now[248..256].fill(3);
        let n = copied_back(0x7000_0000_0000, &title, &now, "test", (0, 0));
        assert_eq!(n, 5 + 1 + 8);
    }
}
