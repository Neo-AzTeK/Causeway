//! Which title memory changed since a host copy took it. Each host copy of title
//! memory (`crate::shadow`) and each texture's staging (`crate::texture`)
//! tracks its memory ([`Tracked`]): the 64 KiB pages it has not taken since
//! they last changed. Taking pages makes their blocks read-only (guards);
//! the first write to a guarded block faults into our vectored handler,
//! which gives write access back and marks the block changed in every copy
//! holding it. Writers that do not fault say so: our own and the kernel's
//! writes into title memory ([`writing`], before they write), and the
//! runtime mapping or unmapping memory ([`title_memory_remapped`]). So
//! bringing a copy up to date costs what changed since, not how much memory
//! it covers: no system call for memory nobody wrote.
//!
//! Only the runtime's GPU memory is tracked: its write-watched pools, its
//! physical-page views and their placeholders. Other memory a copy takes
//! (the C heap, where the kernel writes system call results into buffers a
//! guard would make fail) is copied whole every time, also where a tracked
//! range covers it (a loose copy's 4 MiB window around title memory may
//! cover the C heap): a guard there made the heap's own writes fault into
//! our handler, which waits for the guard lock its thread may hold, and
//! made kernel copies into the heap fail.
//!
//! Blocks that cannot be made read-only (placeholders, nothing mapped)
//! read as zeros and count as taken: only a mapping changes them, which the
//! runtime reports.
//!
//! Physical pages may be mapped at several addresses (the title fills
//! pages through a pool view and maps them into its heaps), so a write at
//! one is a change at all of them: the runtime says where else memory is
//! mapped whenever it maps it ([`title_memory_aliased`]); taking a page
//! guards every address showing it, and a write at any of them marks the
//! trackers at all. (Asking the runtime at each take instead waited for
//! its lock, which the title's page mappings hold: 4 s per world frame.)
//! DirectStorage writing pages through views of the runtime's own reports
//! the addresses showing them as written.
//!
//! Pages disk loads left without bytes (`crate::lazy`) are guarded without
//! any access and counted as guarded: an access fills them first
//! ([`fill`]), our reads take their bytes from the load ([`read_lazy`]).
//!
//! shortcut: a system call writing into a guarded block fails; the known
//! ones (file reads, DirectStorage) open their blocks first. Memory freed
//! and allocated again while a tracker holds it is not seen.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The unit tracked and copied: 64 KiB, the console's page. Finer units
/// made the checks of the world's big buffers cost more than the copies
/// they saved.
pub(crate) const PAGE: usize = 64 << 10;

/// The pages a tracker has not taken since they changed, and what it saves
/// of pages it armed, and how many pages the set holds: kept with the set
/// under its lock, read without it, so a check of a tracker with nothing
/// changed costs one load (`docs/memory.md`, step 1).
struct Changed(
    Mutex<BTreeSet<usize>>,
    Mutex<Saved>,
    AtomicUsize,
    // The textures to tell of a change ([`Tracked::notify_as`]).
    Mutex<Vec<usize>>,
);

/// Pages (page numbers) whose bytes a tracker keeps when they are first
/// written after it took them, and those bytes: while shaders may be
/// writing its copy of them, what it held before (`crate::shadow`'s
/// copy-back of marked pages).
#[derive(Default)]
struct Saved {
    armed: BTreeSet<usize>,
    bytes: std::collections::HashMap<usize, Box<[u8]>>,
}

impl Changed {
    /// The set changed: its size, stored while its lock is still held so the
    /// count never trails a page a check could miss.
    fn count(&self, set: &BTreeSet<usize>) {
        self.2.store(set.len(), Ordering::Release);
    }

    /// A page was marked changed: whoever asked to hear of it
    /// ([`Tracked::notify_as`], the fourth field) is told, which puts each
    /// texture on the ready list (`crate::texture::mark_ready`; the worker
    /// finds the upload state by the first one's key alone).
    fn announce(&self) {
        let keys = self.3.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((&first, rest)) = keys.split_first() {
            crate::texture::mark_ready(first);
            rest.iter().for_each(|&k| crate::texture::keep_ready(k));
        }
    }

    /// Page `page` was taken: what it saved of it is stale.
    fn taken(&self, page: usize) {
        self.1
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bytes
            .remove(&page);
    }

    /// Page `page` is about to change for the first time since it was
    /// taken: its bytes now, if armed for it.
    fn save(&self, page: usize) {
        let mut saved = self.1.lock().unwrap_or_else(|e| e.into_inner());
        if !saved.armed.contains(&page) || saved.bytes.contains_key(&page) {
            return;
        }
        let mut bytes = vec![0u8; PAGE].into_boxed_slice();
        if crate::host::read_into((page * PAGE) as *const u8, &mut bytes) {
            saved.bytes.insert(page, bytes);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::SavedPages, 1);
        }
    }
}

/// Title memory a host copy or texture staging takes: bytes `[start, end)`.
pub(crate) struct Tracked {
    start: usize,
    end: usize,
    changed: Arc<Changed>,
}

struct Guards {
    /// Blocks (pages) we made read-only.
    protected: BTreeSet<usize>,
    /// The trackers holding each page.
    holders: BTreeMap<usize, Vec<Arc<Changed>>>,
    /// Pages `[first, last)` of writes the guards do not see that are under
    /// way ([`Writing`]): not guarded until they end, or the write fails.
    busy: Vec<(usize, usize)>,
    /// Pages showing the same physical pages elsewhere, both ways, as the
    /// runtime told when it mapped them: a write at one marks the others,
    /// with no question to the runtime (whose lock its page mappings hold
    /// for long).
    alias_of: BTreeMap<usize, Vec<usize>>,
    /// Pages left without bytes by disk loads (`crate::lazy`), with no
    /// access, and what bytes each holds. Each is in `protected` too.
    lazy: BTreeMap<usize, crate::lazy::Page>,
    /// Pages filled from their loads and written by nothing since, with
    /// what bytes each holds: still those loads' bytes (`crate::store`).
    /// Each stays guarded (read-only), so a write is seen and ends it.
    filled: BTreeMap<usize, crate::lazy::Page>,
    /// Tracked pages written this frame and the frame before (diagnostics).
    #[cfg(feature = "diagnostics")]
    written: BTreeSet<usize>,
    #[cfg(feature = "diagnostics")]
    written_before: BTreeSet<usize>,
    /// Pages [`Tracked::take`] gave to copy this frame (diagnostics).
    #[cfg(feature = "diagnostics")]
    copied: BTreeSet<usize>,
    /// Pages a take copies whole, not only the parts the system's write
    /// watch saw written (`VICTORY_WRITE_WATCH`): marked changed by
    /// anything but a title write fault (loads, kernel and GPU writes,
    /// unmaps, new copies), until their watch is reset.
    whole: BTreeSet<usize>,
    /// Set by the fault handler while it marks a title write.
    by_fault: bool,
    /// Pages the title announced as final until freed
    /// ([`crate::announce`]): a take copies them and does not guard them.
    /// A fault there (a guard from before the announcement) is a broken
    /// promise and ends it.
    finals: BTreeSet<usize>,
    /// Set while an announcement marks pages, which sets `by_fault` too:
    /// those are not faults (the coverage check counts only real ones).
    announcing: bool,
    /// The coverage check of the announcements (diagnostics).
    #[cfg(feature = "diagnostics")]
    cover: Cover,
}

/// Pages in announce-only mode ([`crate::announce::announce_only`]): never
/// guarded, never scanned, copied only where the title said it wrote. Under
/// a lock of their own, so that the title's threads announcing there never
/// wait for the guard lock (which takes and faults hold). Lock order: the
/// guard lock, then this one; an announcement takes this one alone.
struct Only {
    pages: BTreeSet<usize>,
    /// Per announce-only page, the byte ranges announced written since every
    /// tracker took the page (a page nobody announced marks whole).
    announced: BTreeMap<usize, Vec<(usize, usize)>>,
    /// Pages announced and not yet marked changed in the trackers holding
    /// them: [`settle_announced`] does it, ahead of anything that reads the
    /// trackers.
    pending: BTreeSet<usize>,
}

static ONLY: Mutex<Only> = Mutex::new(Only {
    pages: BTreeSet::new(),
    announced: BTreeMap::new(),
    pending: BTreeSet::new(),
});

/// How many pages [`Only::pending`] holds, for a look with no lock.
static PENDING: AtomicUsize = AtomicUsize::new(0);

fn only() -> std::sync::MutexGuard<'static, Only> {
    ONLY.lock().unwrap_or_else(|e| e.into_inner())
}

static GUARDS: Mutex<Guards> = Mutex::new(Guards {
    protected: BTreeSet::new(),
    holders: BTreeMap::new(),
    busy: Vec::new(),
    alias_of: BTreeMap::new(),
    lazy: BTreeMap::new(),
    filled: BTreeMap::new(),
    #[cfg(feature = "diagnostics")]
    written: BTreeSet::new(),
    #[cfg(feature = "diagnostics")]
    written_before: BTreeSet::new(),
    #[cfg(feature = "diagnostics")]
    copied: BTreeSet::new(),
    whole: BTreeSet::new(),
    by_fault: false,
    finals: BTreeSet::new(),
    announcing: false,
    #[cfg(feature = "diagnostics")]
    cover: Cover::new(),
});

thread_local! {
    /// Guard locks this thread holds now: a tracker dropped meanwhile (the
    /// last owner of a copy, from code under the lock) is let go by the
    /// next taker of the lock ([`LATE`]), not by waiting on itself.
    static HOLDING: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Trackers dropped while their thread held the guard lock: start, end and
/// their pages' holder, let go by the next [`guards`].
static LATE: Mutex<Vec<(usize, usize, Arc<Changed>)>> = Mutex::new(Vec::new());
static ANY_LATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The guard lock just taken: this thread holds it, and trackers let go
/// late are let go now.
fn taken(g: &mut Guards) {
    use std::sync::atomic::Ordering::{Acquire, Release};
    HOLDING.set(HOLDING.get() + 1);
    while ANY_LATE.load(Acquire) {
        ANY_LATE.store(false, Release);
        let late = std::mem::take(&mut *LATE.lock().unwrap_or_else(|e| e.into_inner()));
        for (start, end, changed) in &late {
            let_go(g, *start, *end, changed);
        }
    }
}

#[cfg(not(feature = "diagnostics"))]
fn guards() -> Held {
    let mut held = Held(Some(GUARDS.lock().unwrap_or_else(|e| e.into_inner())));
    taken(&mut held);
    held
}

#[cfg(not(feature = "diagnostics"))]
struct Held(Option<std::sync::MutexGuard<'static, Guards>>);

#[cfg(not(feature = "diagnostics"))]
impl std::ops::Deref for Held {
    type Target = Guards;
    fn deref(&self) -> &Guards {
        self.0.as_ref().expect("held until dropped")
    }
}

#[cfg(not(feature = "diagnostics"))]
impl std::ops::DerefMut for Held {
    fn deref_mut(&mut self) -> &mut Guards {
        self.0.as_mut().expect("held until dropped")
    }
}

#[cfg(not(feature = "diagnostics"))]
impl Drop for Held {
    fn drop(&mut self) {
        drop(self.0.take());
        HOLDING.set(HOLDING.get() - 1);
    }
}


/// The guard lock, timed while held by the line that took it
/// (diagnostics: [`held_times`]).
#[cfg(feature = "diagnostics")]
#[track_caller]
fn guards() -> Held {
    let line = std::panic::Location::caller().line();
    let guard = GUARDS.lock().unwrap_or_else(|e| e.into_inner());
    let mut held = Held(Some(guard), std::time::Instant::now(), line);
    taken(&mut held);
    held
}

#[cfg(feature = "diagnostics")]
struct Held(
    Option<std::sync::MutexGuard<'static, Guards>>,
    std::time::Instant,
    u32,
);

#[cfg(feature = "diagnostics")]
impl std::ops::Deref for Held {
    type Target = Guards;
    fn deref(&self) -> &Guards {
        self.0.as_ref().expect("held until dropped")
    }
}

#[cfg(feature = "diagnostics")]
impl std::ops::DerefMut for Held {
    fn deref_mut(&mut self) -> &mut Guards {
        self.0.as_mut().expect("held until dropped")
    }
}

/// Per line taking the guard lock: the line, microseconds held in all, the
/// longest hold (no allocation: the fault handler takes the lock).
#[cfg(feature = "diagnostics")]
static HELD: [[std::sync::atomic::AtomicU64; 3]; 16] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; 3] }; 16];

#[cfg(feature = "diagnostics")]
impl Drop for Held {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        let us = self.1.elapsed().as_micros() as u64;
        drop(self.0.take());
        HOLDING.set(HOLDING.get() - 1);
        let line = u64::from(self.2);
        if let Some(slot) = HELD.iter().find(|s| {
            s[0].load(Relaxed) == line || s[0].compare_exchange(0, line, Relaxed, Relaxed).is_ok()
        }) {
            slot[1].fetch_add(us, Relaxed);
            slot[2].fetch_max(us, Relaxed);
        }
    }
}

/// Since the last call, per line of this file taking the guard lock: (line,
/// milliseconds held, longest hold in milliseconds), most held first.
#[cfg(feature = "diagnostics")]
pub(crate) fn held_times() -> Vec<(u64, f64, f64)> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut out: Vec<(u64, f64, f64)> = HELD
        .iter()
        .filter(|s| s[0].load(Relaxed) != 0)
        .map(|s| {
            (
                s[0].load(Relaxed),
                s[1].swap(0, Relaxed) as f64 / 1e3,
                s[2].swap(0, Relaxed) as f64 / 1e3,
            )
        })
        .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out
}

/// (page, other page) for the pages (page numbers) showing the same memory
/// as `pages` elsewhere.
fn aliases(g: &Guards, pages: &[usize]) -> Vec<(usize, usize)> {
    pages
        .iter()
        .flat_map(|&p| {
            g.alias_of
                .get(&p)
                .into_iter()
                .flatten()
                .map(move |&a| (p, a))
        })
        .collect()
}

/// Guards the other mappings of taken pages.
fn guard_aliases(g: &mut Guards, pairs: &[(usize, usize)]) {
    let others: Vec<usize> = pairs.iter().map(|&(_, a)| a).collect();
    protect(g, &others);
}

/// Tracks `[start, start + len)` if it is the runtime's GPU memory (every
/// page changed at first); `None` for other memory, and with `views` false
/// for anything but its write-watched pools (physical-page views are
/// written through other views showing the same pages: the title fills
/// streamed textures and video planes through a pool view and maps the
/// pages into its tiled heap, where a guard sees none of it).
pub(crate) fn track(start: usize, len: usize, views: bool) -> Option<Tracked> {
    if len == 0 || !runtime_memory(start, views) {
        return None;
    }
    install();
    let end = start + len;
    let pages = start / PAGE..end.div_ceil(PAGE);
    let changed = Arc::new(Changed(
        Mutex::new(pages.clone().collect()),
        Mutex::default(),
        AtomicUsize::new(pages.len()),
        Mutex::default(),
    ));
    let mut g = guards();
    for page in pages {
        // Its first bytes: all of them.
        if write_watch() {
            g.whole.insert(page);
        }
        g.holders.entry(page).or_default().push(changed.clone());
    }
    Some(Tracked {
        start,
        end,
        changed,
    })
}

/// [`runtime_memory`] with views: memory the title may reach, not ours.
pub(crate) fn is_title_memory(at: usize) -> bool {
    runtime_memory(at, true)
}

/// The 4 KiB parts of a 64 KiB page.
const PART: usize = 4 << 10;

/// `GetWriteWatch` 4 KiB sub-page dirty tracking: enabled automatically when
/// `caps.os_memory.dirty_tracking == DirtyTracker::WriteWatch` (unless
/// `VICTORY_WRITE_WATCH=0`), or forced with `VICTORY_WRITE_WATCH=1`. A take
/// copies of a changed 64 KiB page only the 4 KiB parts the OS write watch saw
/// written since the page was last clean in every copy (`victory_hle` xmem
/// allocates private pools with `MEM_WRITE_WATCH`); pages marked by anything
/// other than a title write fault go whole (`Guards::whole`).
pub(crate) fn write_watch() -> bool {
    // Tests ask for it themselves: the plan's default would follow
    // whichever test made the host first.
    #[cfg(test)]
    return tests::WRITE_WATCH.get();
    #[cfg(not(test))]
    {
        static ENV: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        match *ENV.get_or_init(|| match std::env::var("VICTORY_WRITE_WATCH").ok().as_deref() {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        }) {
            Some(v) => v,
            None => crate::vmm::global()
                .is_some_and(|v| v.plan().dirty_tracking == crate::caps::DirtyTracker::WriteWatch),
        }
    }
}

/// The parts of page `page` written since its watch was last reset, a bit
/// per part; `None` if it is not watched (views, the C heap).
fn written_parts(page: usize) -> Option<u16> {
    use windows_sys::Win32::System::Memory::GetWriteWatch;
    let mut found = [0usize; PAGE / PART];
    let (mut count, mut granularity) = (found.len(), 0u32);
    // SAFETY: room for `count` addresses; no reset.
    let read = unsafe {
        GetWriteWatch(
            0,
            (page * PAGE) as *const _,
            PAGE,
            found.as_mut_ptr().cast(),
            &mut count,
            &mut granularity,
        )
    };
    if read != 0 || granularity as usize != PART {
        return None;
    }
    Some(
        found[..count]
            .iter()
            .fold(0u16, |m, &at| m | 1 << ((at - page * PAGE) / PART)),
    )
}

/// Starts page `page`'s watch over; false if it is not watched.
fn reset_watch(page: usize) -> bool {
    use windows_sys::Win32::System::Memory::ResetWriteWatch;
    // SAFETY: a plain call on our address range.
    unsafe { ResetWriteWatch((page * PAGE) as *const _, PAGE) == 0 }
}

/// The address runs of page `page` to copy: its written parts, or all of
/// it without them.
fn written_runs(page: usize, parts: Option<u16>) -> Vec<(usize, usize)> {
    let base = page * PAGE;
    let Some(mask) = parts else {
        return vec![(base, base + PAGE)];
    };
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for k in (0..PAGE / PART).filter(|k| mask >> k & 1 != 0) {
        let (a, b) = (base + k * PART, base + (k + 1) * PART);
        match runs.last_mut() {
            Some((_, end)) if *end == a => *end = b,
            _ => runs.push((a, b)),
        }
    }
    runs
}

/// Whether memory at `at` is the runtime's GPU memory: a write-watched
/// pool, or (with `views`) a view or a placeholder (anything but plain
/// committed memory).
fn runtime_memory(at: usize, views: bool) -> bool {
    use windows_sys::Win32::System::Memory::GetWriteWatch;
    let page = at & !(4096 - 1);
    #[cfg(feature = "diagnostics")]
    let asked = std::time::Instant::now();
    let (mut found, mut count, mut granularity) = (0usize, 1usize, 0u32);
    // SAFETY: room for one answer; no reset, so nothing changes.
    let watched = unsafe {
        GetWriteWatch(
            0,
            page as *const _,
            4096,
            (&raw mut found).cast(),
            &mut count,
            &mut granularity,
        )
    } == 0;
    #[cfg(feature = "diagnostics")]
    let asked = {
        crate::copystat::part(crate::copystat::PART_TRACK_WATCHED, asked.elapsed().as_nanos() as u64);
        std::time::Instant::now()
    };
    if watched || !views {
        return watched;
    }
    let answer = by_allocation(page).unwrap_or_else(|| by_query(page));
    #[cfg(feature = "diagnostics")]
    crate::copystat::part(crate::copystat::PART_TRACK_QUERY, asked.elapsed().as_nanos() as u64);
    answer
}

/// [`runtime_memory`]'s answer for a page not write-watched, from what
/// `VirtualQuery` says of it.
fn by_query(page: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(page as *const _, &mut info, size_of_val(&info)) };
    // Title memory the card driver shows is committed private memory to
    // the host, and a view all the same.
    n != 0 && !(info.State == MEM_COMMIT && info.Type == MEM_PRIVATE && !crate::um::holds(page))
}

/// [`runtime_memory`]'s answer for a page not write-watched, from its
/// allocation alone ([`region_info`]) where that settles it: a mapped view,
/// or private memory all committed (the card driver's pools: title memory)
/// or none. None otherwise, or if the system cannot say: `VirtualQuery`
/// then.
fn by_allocation(page: usize) -> Option<bool> {
    const PRIVATE: u32 = 1;
    const MAPPED_DATA_FILE: u32 = 1 << 1;
    const MAPPED_PAGE_FILE: u32 = 1 << 3;
    /// Flags of plain private memory: private, 64 KiB pages.
    const PLAIN: u32 = PRIVATE | 1 << 7;
    let info = region_info(page)?;
    // SAFETY: the union's flags word.
    let flags = unsafe { info.Anonymous.Flags };
    let (region, commit) = (info.RegionSize, info.CommitSize);
    if flags & PRIVATE == 0 && flags & (MAPPED_DATA_FILE | MAPPED_PAGE_FILE) != 0 {
        return Some(true);
    }
    if flags & !PLAIN != 0 || region == 0 {
        return None;
    }
    match commit {
        0 => Some(true),
        c if c == region => Some(crate::um::holds(page)),
        _ => None,
    }
}

impl Drop for Tracked {
    /// Pages no tracker holds any more get write access back, so that the
    /// guard set never names memory freed and allocated again.
    ///
    /// Dropped by a thread holding the guard lock (a copy's last owner let
    /// go under it: a page's entry, a load), the next taker of the lock
    /// does it: asking for the lock here would wait forever.
    fn drop(&mut self) {
        if HOLDING.get() > 0 {
            LATE.lock().unwrap_or_else(|e| e.into_inner()).push((self.start, self.end, self.changed.clone()));
            ANY_LATE.store(true, std::sync::atomic::Ordering::Release);
            return;
        }
        let mut g = guards();
        let_go(&mut g, self.start, self.end, &self.changed);
    }
}

/// A tracker of `[start, end)` holding pages through `changed` let them go:
/// pages no tracker holds any more get write access back.
fn let_go(g: &mut Guards, start: usize, end: usize, changed: &Arc<Changed>) {
    let mut free = Vec::new();
    for page in start / PAGE..end.div_ceil(PAGE) {
        if let Some(holders) = g.holders.get_mut(&page) {
            holders.retain(|c| !Arc::ptr_eq(c, changed));
            if holders.is_empty() {
                g.holders.remove(&page);
                free.push(page);
            }
        }
    }
    for page in free {
        open(g, page);
    }
}

/// Gives write access back to page `page` if we guarded it.
fn open(g: &mut Guards, page: usize) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    // A write is coming: the page takes its load's bytes first.
    if let Some(entry) = g.lazy.remove(&page) {
        #[cfg(feature = "diagnostics")]
        crate::trail::step(page, "filled before a write or an unmap", entry.a_load());
        fill(g, page, entry);
    }
    // Written now: no longer the load's bytes.
    g.filled.remove(&page);
    if !g.protected.remove(&page) {
        return false;
    }
    let mut old = 0;
    // SAFETY: a block we made read-only (failing harmlessly if it is gone).
    unsafe { VirtualProtect((page * PAGE) as *const _, PAGE, PAGE_READWRITE, &mut old) };
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::OpenPages, 1);
    true
}

/// Sets the protection of page `page`.
fn set_protection(page: usize, protection: u32) -> bool {
    use windows_sys::Win32::System::Memory::VirtualProtect;
    let mut old = 0;
    // SAFETY: title memory; only its protection changes (failing
    // harmlessly if it is gone).
    unsafe { VirtualProtect((page * PAGE) as *const _, PAGE, protection, &mut old) != 0 }
}

#[cfg(feature = "diagnostics")]
thread_local! {
    /// The access a title thread's fault being handled on this thread
    /// made (`ExceptionInformation[0]`): fills it causes are counted by it.
    static FAULT_KIND: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}
#[cfg(feature = "diagnostics")]
const READ_FAULT: usize = 0;
#[cfg(feature = "diagnostics")]
const WRITE_FAULT: usize = 1;

/// Fills page `page`, which a disk load left without bytes and whose entry
/// was just taken out of `lazy`, from that load, leaving it read-write.
/// Addresses showing the same physical page (`alias_of`) left without
/// bytes by the same load now show the bytes too: their entries go, and
/// they are guarded as other pages ([`settle`]).
fn fill(g: &mut Guards, page: usize, entry: crate::lazy::Page) {
    fill_from(g, page, entry, None);
}

/// [`fill`], with the load's bytes read already where `read` is given
/// (false: they could not be read).
fn fill_from(g: &mut Guards, page: usize, entry: crate::lazy::Page, read: Option<(&[u8], bool)>) {
    use crate::ledger::{Owner, add};
    use windows_sys::Win32::System::Memory::PAGE_READWRITE;
    add(Owner::LazyPages, -(PAGE as i64));
    add(Owner::LazyFilled, PAGE as i64);
    #[cfg(feature = "diagnostics")]
    if entry.gpu_written() {
        crate::copystat::add(crate::copystat::C::OwedFilled, 1);
        match FAULT_KIND.get() {
            Some(READ_FAULT) => crate::copystat::add(crate::copystat::C::OwedFilledRead, 1),
            Some(WRITE_FAULT) => crate::copystat::add(crate::copystat::C::OwedFilledWrite, 1),
            _ => {}
        }
    }
    // invariant(a_fill_reads_its_bytes_before_the_page_opens): the bytes
    // are read before the page opens: once it is read-write the title's
    // threads use it without faulting, and a disk read or a decode takes
    // milliseconds.
    let mut fetched = Vec::new();
    let (bytes, ok) = match read {
        Some(read) => read,
        None => {
            fetched.resize(PAGE, 0);
            let ok = entry.read(0, &mut fetched);
            (&fetched[..], ok)
        }
    };
    // invariant(a_fill_lands_before_the_page_opens): the bytes go in
    // through a view of ours of the page's section while the title's page
    // stays without access. A title thread touching it meanwhile faults
    // and waits on the guard lock; once the page opens it holds its bytes.
    // Opened first and filled then, a thread touching it in between reads
    // it without them, and what it writes is copied over (a pointer the
    // title set back to the file's -1).
    let fill = |out: &mut [u8]| {
        if ok {
            entry.copy_loads(bytes, out);
        } else {
            entry.zero_loads(out);
        }
    };
    let beside = crate::inplace::write_beside(page * PAGE, fill);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(if beside { crate::copystat::C::FillsBeside } else { crate::copystat::C::FillsInPlace }, 1);
    if !set_protection(page, PAGE_READWRITE) {
        return;
    }
    #[cfg(test)]
    tests::opened(page);
    if !beside {
        // Diagnostics: the window in which the page is open but not filled
        // yet, widened (`VICTORY_PROBE_FILL_WINDOW_US`).
        #[cfg(feature = "diagnostics")]
        probe_fill_window();
        // SAFETY: a committed page we just made read-write.
        let out = unsafe { std::slice::from_raw_parts_mut((page * PAGE) as *mut u8, PAGE) };
        // shortcut: memory no section view of ours shows (private pools,
        // in-place sections off) is filled once open, as above.
        fill(out);
    }
    if ok {
        g.filled.insert(page, entry.clone());
        if let Some(vmm) = crate::vmm::global() {
            vmm.set_home((page * PAGE) as u64, crate::vmm::PageHome::HostRam, crate::vmm::next_tick());
        }
    } else {
        #[cfg(feature = "diagnostics")]
        crate::trail::step(
            page,
            "filled with zeros: the load could not be read",
            entry.a_load(),
        );
        tracing::warn!(
            page = format_args!("{:#x}", page * PAGE),
            "a disk load's bytes could not be read again: zeros"
        );
    }
    let others = g.alias_of.get(&page).cloned().unwrap_or_default();
    for other in others {
        if g.lazy.get(&other).is_some_and(|p| p.same(&entry)) {
            #[cfg(feature = "diagnostics")]
            crate::trail::step(other, "filled at another address", entry.a_load());
            g.lazy.remove(&other);
            add(Owner::LazyPages, -(PAGE as i64));
            if ok {
                g.filled.insert(other, entry.clone());
            }
            settle(g, other);
        }
    }
}

/// Diagnostics: waits `VICTORY_PROBE_FILL_WINDOW_US` microseconds (none
/// unset), spinning, so the time does not depend on the timer.
#[cfg(feature = "diagnostics")]
fn probe_fill_window() {
    static US: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let us = *US.get_or_init(|| std::env::var("VICTORY_PROBE_FILL_WINDOW_US").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
    if us == 0 {
        return;
    }
    let until = std::time::Instant::now() + std::time::Duration::from_micros(us);
    while std::time::Instant::now() < until {
        std::hint::spin_loop();
    }
}

/// After [`fill`] outside a write: a page trackers hold stays guarded
/// (read-only), others become plain read-write memory.
fn settle(g: &mut Guards, page: usize) {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE};
    if g.holders.contains_key(&page) || g.filled.contains_key(&page) {
        set_protection(page, PAGE_READONLY);
    } else {
        g.protected.remove(&page);
        set_protection(page, PAGE_READWRITE);
    }
}

/// A disk load (`load`) leaves the title page at `at` without bytes; its
/// bytes are `[offset, offset + PAGE)` of the load. What trackers hold of
/// the page is stale, as before a write. False if the page cannot be left
/// so (a write under way, not committed, or the protection failed): the
/// caller writes it then. The runtime calls it for every address showing
/// the page.
pub fn title_memory_lazy(load: &Arc<crate::lazy::Load>, at: usize, offset: usize) -> bool {
    title_memory_lazy_run(load, at, 1, offset) == 1
}

/// [`title_memory_lazy`] for `count` pages from `at`, the load's bytes from
/// `offset` on, under one lock and with one discard and one protection
/// change for the run where the system takes them whole (a run within one
/// allocation). How many pages from `at` were left so: a run stops at its
/// allocation's end or before a page that cannot be left, and the caller
/// calls again from there (0: the page at `at` could not be left, and the
/// caller writes it).
pub fn title_memory_lazy_run(
    load: &Arc<crate::lazy::Load>,
    at: usize,
    count: usize,
    offset: usize,
) -> usize {
    use windows_sys::Win32::System::Memory::{DiscardVirtualMemory, PAGE_NOACCESS, VirtualProtect};
    if !at.is_multiple_of(PAGE) || count == 0 {
        return 0;
    }
    let first = at / PAGE;
    // Asked once for the run, which stops where its allocation ends (what
    // memory it is holds for the whole allocation).
    let Some((end, private)) = allocation(at) else {
        return 0;
    };
    if private && !runtime_memory(at, false) {
        return 0;
    }
    let count = count.min((end - at) / PAGE);
    // The handler fills them on access.
    install();
    let mut g = guards();
    let mut n = (0..count)
        .position(|k| g.busy.iter().any(|&(a, b)| (a..b).contains(&(first + k))))
        .unwrap_or(count);
    if n == 0 {
        return 0;
    }
    // Loaded over again: the older load's bytes are not wanted.
    let again: Vec<usize> = g.lazy.range(first..first + n).map(|(&p, _)| p).collect();
    for page in again {
        g.lazy.remove(&page);
        crate::ledger::add(crate::ledger::Owner::LazyPages, -(PAGE as i64));
    }
    changed_here(&mut g, first, first + n, true, true);
    // What the pages held goes back to the system; the protection below
    // keeps them from being read before they are filled.
    // SAFETY: committed title pages whose bytes are replaced.
    if unsafe { DiscardVirtualMemory(at as *mut _, n * PAGE) } != 0 {
        for k in 0..n {
            // SAFETY: as above, one page.
            unsafe { DiscardVirtualMemory((at + k * PAGE) as *mut _, PAGE) };
        }
    }
    let mut old = 0;
    // SAFETY: title memory; only its protection changes (failing
    // harmlessly where the run spans allocations or is not committed).
    if unsafe { VirtualProtect(at as *const _, n * PAGE, PAGE_NOACCESS, &mut old) } == 0 {
        // Fails where nothing is committed: the caller writes it then.
        n = (0..n)
            .position(|k| !set_protection(first + k, PAGE_NOACCESS))
            .unwrap_or(n);
    }
    for k in 0..n {
        let page = first + k;
        g.protected.insert(page);
        g.lazy.insert(
            page,
            crate::lazy::Page::whole(load.clone(), offset + k * PAGE, PAGE),
        );
        #[cfg(feature = "diagnostics")]
        crate::trail::step(page, "left without bytes", Some((load, offset + k * PAGE)));
    }
    crate::ledger::add(crate::ledger::Owner::LazyPages, (n * PAGE) as i64);
    if n > 0
        && let Some(vmm) = crate::vmm::global()
    {
        vmm.register_range(
            at as u64,
            (n * PAGE) as u64,
            crate::vmm::AllocClass::DiskLazy,
            crate::vmm::PageHome::DiskLazy { source_id: load.id(), offset: offset as u64 },
            crate::vmm::next_tick(),
        );
    }
    n
}

/// Whether disk loads may leave title memory at `at` without bytes: only
/// the runtime's GPU memory, its views and its write-watched pools (the C
/// heap's own accesses must never fault here). Asked without
/// `VirtualQuery`, which walks a whole view ([`allocation`]).
fn lazy_memory(at: usize) -> bool {
    match allocation(at) {
        Some((_, false)) => true,
        Some((_, true)) => runtime_memory(at, false),
        None => false,
    }
}

/// [`title_memory_lazy`] for part of a page: a disk load's bytes from
/// `offset` on go to `[at, at + len)`, within one page. What the page holds
/// elsewhere stays in memory, or what earlier loads left it, so a later
/// load can cover the rest. False as there: the caller writes its part.
pub fn title_memory_lazy_part(
    load: &Arc<crate::lazy::Load>,
    at: usize,
    len: usize,
    offset: usize,
) -> bool {
    use windows_sys::Win32::System::Memory::PAGE_NOACCESS;
    let page = at / PAGE;
    let view = matches!(allocation(at), Some((_, false)));
    if !crate::lazy::parts_wanted(view)
        || len == 0
        || (at + len).div_ceil(PAGE) != page + 1
        || !lazy_memory(at)
    {
        return false;
    }
    install();
    let mut g = guards();
    if g.busy.iter().any(|&(a, b)| (a..b).contains(&page)) {
        return false;
    }
    let (from, to) = (at % PAGE, at % PAGE + len);
    if let Some(entry) = g.lazy.get_mut(&page) {
        entry.put(from, to, load.clone(), offset);
        // Nothing can have read the old bytes without filling the page:
        // trackers only learn it changed.
        mark_holders(&mut g, page, page + 1, false);
        return true;
    }
    // Filled from loads and unwritten since: those pieces stay theirs.
    let was = g.filled.get(&page).cloned();
    changed_here(&mut g, page, page + 1, true, true);
    // Its memory stays: what it holds outside the load is still there
    // when it is filled. Fails where nothing is committed: the caller
    // writes it then.
    if !set_protection(page, PAGE_NOACCESS) {
        return false;
    }
    let entry = crate::lazy::Page::part(PAGE, was.as_ref(), from, to, load.clone(), offset);
    g.protected.insert(page);
    g.lazy.insert(page, entry);
    #[cfg(feature = "diagnostics")]
    crate::trail::step(page, "left without bytes in part", Some((load, offset)));
    crate::ledger::add(crate::ledger::Owner::LazyPages, PAGE as i64);
    true
}

/// Lazy copy-back (`crate::shadow`): shaders wrote title memory `[at, at +
/// len)`, within one page, into the host copy `owner` tracks it for, whose
/// bytes `load` reads from `offset` on. Instead of being written back, the
/// page and every address showing it are left without access, as pages a
/// disk load left without bytes: whatever touches them first fills them
/// from the copy (the handler, [`open`], [`fill_lazy`]; our reads take the
/// bytes from it, [`read_lazy`]). The copy keeps the page taken (it holds
/// what title memory is to hold), other trackers holding it learn it
/// changed. False where it cannot be left so (not the runtime's memory, a
/// write under way, bytes of a disk load or of another copy, the protection
/// failed): the caller writes it back now.
pub(crate) fn title_memory_owed(
    load: &Arc<crate::lazy::Load>,
    at: usize,
    len: usize,
    offset: usize,
    owner: &Tracked,
) -> bool {
    use windows_sys::Win32::System::Memory::PAGE_NOACCESS;
    let page = at / PAGE;
    let Some(copy) = load.copy() else {
        return false;
    };
    if len == 0 || (at + len).div_ceil(PAGE) != page + 1 || !lazy_memory(at) {
        return false;
    }
    install();
    let mut g = guards();
    // The page first: an alias that cannot be left so shows nothing.
    let mut pages = vec![page];
    pages.extend(g.alias_of.get(&page).into_iter().flatten().copied());
    if pages.iter().any(|&p| {
        g.busy.iter().any(|&(a, b)| (a..b).contains(&p))
            || g.lazy.get(&p).is_some_and(|e| !e.owed_by(copy))
    }) {
        return false;
    }
    // Written by the title since the copy took it: the caller merges.
    if owner.changed(page) {
        return false;
    }
    let (from, to) = (at % PAGE, at % PAGE + len);
    // Owed so already by every address (the GPU wrote the page again): its
    // entries stay, the other trackers learn it changed again.
    if pages.iter().all(|p| {
        g.lazy
            .get(p)
            .is_some_and(|e| e.owes(copy, from, to, offset))
    }) {
        for &p in &pages {
            mark_holders(&mut g, p, p + 1, false);
        }
        // Under the guard lock, as below: a title write meanwhile must not
        // be taken away.
        let mut set = owner.changed.0.lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&page);
        owner.changed.taken(page);
        owner.changed.count(&set);
        drop(set);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::OwedAgain, 1);
        return true;
    }
    // One entry for every address, so that filling one fills them all
    // (`fill_from`): filled apart, a later fill of an alias would put the
    // copy's bytes over what the title wrote at the page since.
    let entry = match g.lazy.get(&page) {
        Some(e) => {
            let mut e = e.clone();
            e.put(from, to, load.clone(), offset);
            e
        }
        None => crate::lazy::Page::part(PAGE, g.filled.get(&page), from, to, load.clone(), offset),
    };
    let mut left = 0u64;
    for &p in &pages {
        let again = g.lazy.contains_key(&p);
        if !again && !set_protection(p, PAGE_NOACCESS) {
            if p == page {
                return false;
            }
            continue;
        }
        if !again {
            crate::ledger::add(crate::ledger::Owner::LazyPages, PAGE as i64);
        }
        g.protected.insert(p);
        g.filled.remove(&p);
        g.lazy.insert(p, entry.clone());
        mark_holders(&mut g, p, p + 1, false);
        left += 1;
    }
    // The copy holds what title memory is to hold there (marked above
    // with the others).
    let mut set = owner.changed.0.lock().unwrap_or_else(|e| e.into_inner());
    set.remove(&page);
    owner.changed.taken(page);
    owner.changed.count(&set);
    drop(set);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::OwedPages, left);
    #[cfg(not(feature = "diagnostics"))]
    let _ = left;
    true
}

/// What memory `at` is, as [`title_memory_lazy`] tells it apart: a view,
/// a write-watched pool, other private memory, or not answered.
pub fn memory_kind(at: usize) -> &'static str {
    match allocation(at) {
        Some((_, false)) => "view",
        Some((_, true)) if runtime_memory(at, false) => "pool",
        Some((_, true)) => "plain",
        None => "unknown",
    }
}

/// Whether `at` is in a pool of the runtime's: private memory it
/// write-watches, which the title's CPU writes.
pub(crate) fn is_pool(at: usize) -> bool {
    matches!(allocation(at), Some((_, true))) && runtime_memory(at, false)
}

/// The runtime releases the title reservation holding `at`: pages disk
/// loads left without bytes there go without being filled, and are no
/// longer guarded (the addresses may hold other memory later).
pub fn title_memory_freed(at: usize) {
    let Some((end, _)) = allocation(at) else {
        return;
    };
    let mut g = guards();
    let pages: Vec<usize> = g
        .lazy
        .range(at / PAGE..end.div_ceil(PAGE))
        .map(|(&p, _)| p)
        .collect();
    for page in pages {
        #[cfg(feature = "diagnostics")]
        crate::trail::step(page, "freed without a fill", None);
        g.lazy.remove(&page);
        g.protected.remove(&page);
        crate::ledger::add(crate::ledger::Owner::LazyPages, -(PAGE as i64));
    }
    let filled: Vec<usize> = g
        .filled
        .range(at / PAGE..end.div_ceil(PAGE))
        .map(|(&p, _)| p)
        .collect();
    for page in filled {
        g.filled.remove(&page);
        if !g.holders.contains_key(&page) {
            g.protected.remove(&page);
        }
    }
    // Every guard record of the range goes: the reservation's protection
    // died with it, and a later allocation at these addresses must be
    // guarded for real, not skipped as already protected (`protect`);
    // trackers of the freed memory must not see the next tenant's writes
    // as marks, and its aliases must not open or mark them either.
    let (first, last) = (at / PAGE, end.div_ceil(PAGE));
    let guarded: Vec<usize> = g.protected.range(first..last).copied().collect();
    for page in guarded {
        g.protected.remove(&page);
    }
    let wholes: Vec<usize> = g.whole.range(first..last).copied().collect();
    for page in wholes {
        g.whole.remove(&page);
    }
    forget_pages(&mut g, first, last);
    let held: Vec<usize> = g.holders.range(first..last).map(|(&p, _)| p).collect();
    for page in held {
        g.holders.remove(&page);
    }
    let aliased: Vec<usize> = g.alias_of.range(first..last).map(|(&p, _)| p).collect();
    for page in aliased {
        for other in g.alias_of.remove(&page).unwrap_or_default() {
            if let Some(links) = g.alias_of.get_mut(&other) {
                links.retain(|&p| p != page);
                if links.is_empty() {
                    g.alias_of.remove(&other);
                }
            }
        }
    }
    if let Some(vmm) = crate::vmm::global() {
        vmm.unregister_range(at as u64, (end - at) as u64);
    }
}

/// Discards up to `max_pages` clean, unheld, disk-backed pages from `g.filled`
/// back to `g.lazy` (`PAGE_NOACCESS` + `DiscardVirtualMemory`) under host RAM
/// or GTT pressure. Returns how many 64 KiB pages were discarded.
pub(crate) fn discard_clean_filled(max_pages: usize) -> usize {
    use windows_sys::Win32::System::Memory::{DiscardVirtualMemory, PAGE_NOACCESS};
    if max_pages == 0 {
        return 0;
    }
    let mut g = guards();
    let candidates: Vec<usize> = g
        .filled
        .iter()
        .filter(|&(&page, entry)| {
            entry.loaded(0, PAGE)
                && !entry.gpu_written()
                && !g.holders.contains_key(&page)
                && !g.alias_of.contains_key(&page)
                && !g.busy.iter().any(|&(a, b)| (a..b).contains(&page))
        })
        .take(max_pages)
        .map(|(&page, _)| page)
        .collect();
    let mut discarded = 0usize;
    let tick = crate::vmm::next_tick();
    for page in candidates {
        if !set_protection(page, PAGE_NOACCESS) {
            continue;
        }
        let Some(entry) = g.filled.remove(&page) else {
            continue;
        };
        let addr = page * PAGE;
        // SAFETY: committed, read-only clean page whose bytes are reloaded from `entry`.
        unsafe { DiscardVirtualMemory(addr as *mut _, PAGE) };
        g.protected.insert(page);
        g.lazy.insert(page, entry);
        crate::ledger::add(crate::ledger::Owner::LazyFilled, -(PAGE as i64));
        crate::ledger::add(crate::ledger::Owner::LazyPages, PAGE as i64);
        if let Some(vmm) = crate::vmm::global() {
            vmm.set_home(addr as u64, crate::vmm::PageHome::DiskLazy { source_id: 0, offset: 0 }, tick);
        }
        discarded += 1;
    }
    discarded
}

/// [`lazy_span`]'s answer: bytes `[from, to)` of the range (from its
/// start) are `load`'s decoded bytes from `at` on.
pub(crate) struct SpanPart {
    pub(crate) from: usize,
    pub(crate) to: usize,
    pub(crate) load: Arc<crate::lazy::Load>,
    pub(crate) at: usize,
}

/// Title memory `[at, at + len)` as pieces of disk loads (`crate::store`'s
/// recipes), in order and whole, if every page of it is still left without
/// bytes by loads, or filled from them and unwritten since, and loads
/// cover every byte of it there. Else why not.
pub(crate) fn lazy_span(at: usize, len: usize) -> Result<Vec<SpanPart>, crate::store::Unfit> {
    use crate::lazy::Bytes;
    use crate::store::Unfit;
    let end = at.checked_add(len).ok_or(Unfit::WrittenInside)?;
    let g = guards();
    let mut parts: Vec<SpanPart> = Vec::new();
    let mut loaded = false;
    for page in at / PAGE..end.div_ceil(PAGE) {
        let base = page * PAGE;
        let Some(entry) = g.lazy.get(&page).or_else(|| g.filled.get(&page)) else {
            return Err(if loaded {
                Unfit::WrittenInside
            } else {
                Unfit::NoLoadPage
            });
        };
        for p in entry.pieces() {
            let (a, b) = ((base + p.from).max(at), (base + p.to).min(end));
            if a >= b {
                continue;
            }
            let Bytes::Load(load, load_at) = &p.bytes else {
                return Err(Unfit::WrittenInside);
            };
            loaded = true;
            let (from, to, load_at) = (a - at, b - at, load_at + (a - base - p.from));
            match parts.last_mut() {
                Some(last)
                    if Arc::ptr_eq(&last.load, load)
                        && last.to == from
                        && last.at + (from - last.from) == load_at =>
                {
                    last.to = to;
                }
                _ => parts.push(SpanPart {
                    from,
                    to,
                    load: load.clone(),
                    at: load_at,
                }),
            }
        }
    }
    Ok(parts)
}

/// Reads title memory `[src, src + len)` into `dst` where disk loads left
/// pages without bytes, taking those from their loads and the rest from
/// memory: what a kernel read that stopped at such a page reads. False if
/// no page of the range was left so, or a piece cannot be read.
pub(crate) fn read_lazy(src: usize, dst: *mut u8, len: usize) -> bool {
    let entries: Vec<(usize, crate::lazy::Page)> = {
        let g = guards();
        if g.lazy.is_empty() {
            return false;
        }
        g.lazy
            .range(src / PAGE..src.saturating_add(len).div_ceil(PAGE))
            .map(|(&p, e)| (p, e.clone()))
            .collect()
    };
    if entries.is_empty() {
        return false;
    }
    let (mut at, end) = (src, src + len);
    while at < end {
        let page = at / PAGE;
        let to = ((page + 1) * PAGE).min(end);
        // SAFETY: the caller's destination holds `len` bytes.
        let out = unsafe { std::slice::from_raw_parts_mut(dst.add(at - src), to - at) };
        #[cfg(feature = "diagnostics")]
        let piece = std::time::Instant::now();
        let (read, _kind) = match entries.iter().find(|e| e.0 == page) {
            Some((_, entry)) if entry.loaded(at % PAGE, at % PAGE + out.len()) => {
                (entry.read(at % PAGE, out), 0)
            }
            // Part of it is in memory, behind the protection: filled first.
            Some(_) => {
                fill_unlocked(page);
                (crate::host::read_kernel(at as *const u8, out.as_mut_ptr(), out.len()), 1)
            }
            None => (crate::host::read_kernel(at as *const u8, out.as_mut_ptr(), out.len()), 2),
        };
        #[cfg(feature = "diagnostics")]
        LAZY_SPLIT.with(|s| {
            s[_kind * 2].set(s[_kind * 2].get() + piece.elapsed().as_micros() as u64);
            s[_kind * 2 + 1].set(s[_kind * 2 + 1].get() + 1);
        });
        if !read {
            return false;
        }
        at = to;
    }
    true
}

#[cfg(feature = "diagnostics")]
thread_local! {
    /// [`read_lazy`]'s pages on this thread since [`take_lazy_split`], by
    /// how each was read: from its load, filled first, from memory alone;
    /// microseconds and pages of each (diagnostics).
    static LAZY_SPLIT: [std::cell::Cell<u64>; 6] =
        const { [const { std::cell::Cell::new(0) }; 6] };
}

/// [`read_lazy`]'s pages on this thread since the last call (see
/// `LAZY_SPLIT`), and starts over.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_lazy_split() -> [u64; 6] {
    LAZY_SPLIT.with(|s| s.each_ref().map(|c| c.replace(0)))
}

/// Per page of `[at, at + len)`: 1 left without bytes by a disk load, 2
/// filled from one and unwritten since, 0 neither (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn page_kinds(at: usize, len: usize) -> Vec<u8> {
    let g = guards();
    (at / PAGE..at.saturating_add(len).div_ceil(PAGE))
        .map(|p| {
            if g.lazy.contains_key(&p) {
                1
            } else if g.filled.contains_key(&p) {
                2
            } else {
                0
            }
        })
        .collect()
}

/// The pages of `[at, at + len)` disk loads left without bytes, by
/// address.
pub(crate) fn lazy_pages(at: usize, len: usize) -> std::collections::HashSet<usize> {
    let g = guards();
    g.lazy
        .range(at / PAGE..at.saturating_add(len).div_ceil(PAGE))
        .map(|(&p, _)| p * PAGE)
        .collect()
}

/// The GPU writes `[at, at + len)` in place (past the guard): those
/// pages are no longer their load's bytes (`Guards::filled`).
pub(crate) fn gpu_writes(at: usize, len: usize) {
    let mut g = guards();
    let pages: Vec<usize> = g
        .filled
        .range(at / PAGE..at.saturating_add(len).div_ceil(PAGE))
        .map(|(&p, _)| p)
        .collect();
    for page in pages {
        g.filled.remove(&page);
        // Guarded only to see a write end it: no longer, unless trackers
        // hold it.
        settle(&mut g, page);
    }
}

/// Whether a page of `[at, at + len)` is one a disk load left without
/// bytes (not filled yet).
pub(crate) fn lazy_within(at: usize, len: usize) -> bool {
    if crate::ledger::bytes(crate::ledger::Owner::LazyPages) <= 0 {
        return false;
    }
    guards()
        .lazy
        .range(at / PAGE..at.saturating_add(len).div_ceil(PAGE))
        .next()
        .is_some()
}

/// Fills the pages of `[at, at + len)` disk loads left without bytes: the
/// GPU is about to read that memory where it lies (copies used in place,
/// `crate::inplace`).
pub(crate) fn fill_lazy(at: usize, len: usize) {
    fill_lazy_many([(at, len)]);
}

/// [`fill_lazy`] of every range `(at, len)`, with one take of the guard lock
/// to find their pages (a submission's in-place ranges are thousands, and
/// title threads' faults wait on that lock).
pub(crate) fn fill_lazy_many(ranges: impl IntoIterator<Item = (usize, usize)>) {
    if crate::ledger::bytes(crate::ledger::Owner::LazyPages) <= 0 {
        return;
    }
    let mut pages: Vec<usize> = {
        let g = guards();
        let mut pages = Vec::new();
        for (at, len) in ranges {
            pages.extend(
                g.lazy
                    .range(at / PAGE..at.saturating_add(len).div_ceil(PAGE))
                    .map(|(&p, _)| p),
            );
        }
        pages
    };
    pages.sort_unstable();
    pages.dedup();
    for page in pages {
        fill_unlocked(page);
    }
}

/// Fills page `page` if a disk load left it without bytes, reading the
/// load's bytes without the guard lock: a read may wait on the disk or
/// decode a whole load, and every guarded write in the process waits on
/// that lock. Until the page is filled it stays without access, so threads
/// touching it fault and fill it too; whichever finishes first writes it.
/// False if the page was not left without bytes.
fn fill_unlocked(page: usize) -> bool {
    loop {
        let Some(entry) = guards().lazy.get(&page).cloned() else {
            return false;
        };
        let mut bytes = vec![0u8; PAGE];
        let ok = entry.read(0, &mut bytes);
        let mut g = guards();
        match g.lazy.get(&page) {
            // Filled by another thread meanwhile.
            None => return true,
            Some(e) if e.same(&entry) => {}
            // Loaded over again meanwhile: read that load.
            Some(_) => continue,
        }
        g.lazy.remove(&page);
        #[cfg(feature = "diagnostics")]
        crate::trail::step(page, "filled, read without the lock", entry.a_load());
        fill_from(&mut g, page, entry, Some((&bytes, ok)));
        settle(&mut g, page);
        return true;
    }
}

impl Tracked {
    /// Takes the changed pages of `[from, to)`: guards them (writes from
    /// now on mark them again) and returns the byte ranges to copy, cut to
    /// `[from, to)`, in order. A page whose part in the tracked memory lies
    /// only partly in `[from, to)` is copied in part and stays changed.
    pub(crate) fn take(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
        Tracked::take_many(&[(self, from, to)])
            .pop()
            .unwrap_or_default()
    }

    /// [`Tracked::take`] of each request, under one hold of the guard lock
    /// and one protection pass for all of them (a flush asks for dozens of
    /// copies; one hold each was most of the guard-lock wait). Requests
    /// with no changed page never take the guard lock. The same pages are
    /// taken and guarded as by the takes one by one.
    pub(crate) fn take_many(requests: &[(&Tracked, usize, usize)]) -> Vec<Vec<(usize, usize)>> {
        settle_announced();
        // Per request: its range cut to the tracker, its changed pages, and
        // those wholly inside the range.
        let mut asked: Vec<(usize, usize, Vec<usize>, Vec<usize>)> =
            Vec::with_capacity(requests.len());
        for &(t, from, to) in requests {
            let (from, to) = (from.max(t.start), to.min(t.end));
            let pages: Vec<usize> = if from < to && t.changed.2.load(Ordering::Acquire) != 0 {
                #[cfg(feature = "diagnostics")]
                let waited = Timed::new(crate::copystat::C::GuardWaitUs);
                let changed = t.changed.0.lock().unwrap_or_else(|e| e.into_inner());
                #[cfg(feature = "diagnostics")]
                drop(waited);
                changed
                    .range(from / PAGE..to.div_ceil(PAGE))
                    .copied()
                    .collect()
            } else {
                Vec::new()
            };
            let whole = pages
                .iter()
                .copied()
                .filter(|&p| (p * PAGE).max(t.start) >= from && ((p + 1) * PAGE).min(t.end) <= to)
                .collect();
            asked.push((from, to, pages, whole));
        }
        if asked.iter().all(|a| a.2.is_empty()) {
            return vec![Vec::new(); requests.len()];
        }
        let mut all: Vec<usize> = asked.iter().flat_map(|a| a.3.iter().copied()).collect();
        all.sort_unstable();
        all.dedup();
        // Every address showing the same pages is guarded too. A write in
        // between marks them changed again; the copy, made after, has it.
        #[cfg(feature = "diagnostics")]
        let waited = Timed::new(crate::copystat::C::GuardWaitUs);
        let mut g = guards();
        #[cfg(feature = "diagnostics")]
        drop(waited);
        #[cfg(feature = "diagnostics")]
        let looked = Timed::new(crate::copystat::C::AliasUs);
        let others = aliases(&g, &all);
        guard_aliases(&mut g, &others);
        #[cfg(feature = "diagnostics")]
        drop(looked);
        // Which of the pages asked for are announce-only (one look at the
        // set, under its lock).
        let in_only: BTreeSet<usize> = {
            let o = only();
            if o.pages.is_empty() {
                BTreeSet::new()
            } else {
                asked
                    .iter()
                    .flat_map(|a| a.2.iter().chain(&a.3))
                    .chain(&all)
                    .filter(|p| o.pages.contains(p))
                    .copied()
                    .collect()
            }
        };
        // Pages the title announced final are copied and not guarded.
        #[cfg(feature = "diagnostics")]
        let whole_asked = all.clone();
        let (finals, all): (Vec<usize>, Vec<usize>) =
            all.into_iter().partition(|p| g.finals.contains(p) || in_only.contains(p));
        let mut taken: BTreeSet<usize> = protect(&mut g, &all).into_iter().collect();
        taken.extend(finals);
        #[cfg(feature = "diagnostics")]
        g.cover.at_take(&taken, &whole_asked);
        // The parts written of each page asked for, read once guarded:
        // nothing writes a guarded page without the lock we hold.
        let parts: BTreeMap<usize, u16> = if write_watch() {
            let mut asked_pages: Vec<usize> =
                asked.iter().flat_map(|a| a.2.iter().copied()).collect();
            asked_pages.sort_unstable();
            asked_pages.dedup();
            asked_pages
                .into_iter()
                .filter(|p| !g.whole.contains(p) && !in_only.contains(p))
                .filter_map(|p| written_parts(p).map(|m| (p, m)))
                .collect()
        } else {
            BTreeMap::new()
        };
        for (&(t, ..), (_, _, _pages, whole)) in requests.iter().zip(&asked) {
            if whole.is_empty() {
                continue;
            }
            let mut changed = t.changed.0.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(feature = "diagnostics")]
            let mut guarded = 0;
            for page in whole.iter().filter(|p| taken.contains(p)) {
                changed.remove(page);
                t.changed.taken(*page);
                #[cfg(feature = "diagnostics")]
                {
                    guarded += 1;
                }
            }
            t.changed.count(&changed);
            drop(changed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(
                crate::copystat::C::UnguardedPages,
                (whole.len() - guarded) as u64,
            );
        }
        // Pages no tracker holds changed any more: every copy matches them
        // and they are guarded, so their watch starts over.
        if write_watch() {
            for &page in &taken {
                let clean = g.holders.get(&page).is_none_or(|holders| {
                    holders.iter().all(|c| {
                        !c.0.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .contains(&page)
                    })
                });
                if clean && reset_watch(page) {
                    g.whole.remove(&page);
                }
            }
        }
        // Announce-only pages: what was announced of them, and once no
        // tracker holds them changed any more, nothing is owed.
        let mut announced: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
        if !in_only.is_empty() {
            let mut o = only();
            for &page in &taken {
                if !in_only.contains(&page) {
                    continue;
                }
                let clean = g.holders.get(&page).is_none_or(|holders| {
                    holders.iter().all(|c| {
                        !c.0.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .contains(&page)
                    })
                });
                let ranges = if clean {
                    o.announced.remove(&page)
                } else {
                    o.announced.get(&page).cloned()
                };
                // A page changed with nothing announced (a load, a remap):
                // whole.
                announced.insert(
                    page,
                    ranges.unwrap_or_else(|| vec![(page * PAGE, (page + 1) * PAGE)]),
                );
            }
        }
        #[cfg(feature = "diagnostics")]
        for (_, _, pages, whole) in &asked {
            use crate::copystat::{C, add};
            add(C::TakenPages, pages.len() as u64);
            add(C::PartPages, (pages.len() - whole.len()) as u64);
            g.copied.extend(pages);
        }
        drop(g);
        asked
            .into_iter()
            .map(|(from, to, pages, _)| {
                let mut runs: Vec<(usize, usize)> = Vec::new();
                for p in pages {
                    let page_runs = match announced.get(&p) {
                        Some(ranges) => ranges.clone(),
                        None => written_runs(p, parts.get(&p).copied()),
                    };
                    for (a, b) in page_runs {
                        let (a, b) = (a.max(from), b.min(to));
                        if a >= b {
                            continue;
                        }
                        match runs.last_mut() {
                            Some((_, end)) if *end == a => *end = b,
                            _ => runs.push((a, b)),
                        }
                    }
                }
                runs
            })
            .collect()
    }

    /// Whether page `page` (a page number) changed since it was taken.
    pub(crate) fn changed(&self, page: usize) -> bool {
        settle_announced();
        self.changed
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&page)
    }

    /// From now on a page marked changed puts `key` (a texture) on the
    /// ready list, with the keys asked for before: textures sharing a host
    /// copy share its tracker, and heaps may view any of them. If pages are
    /// changed already, a new key goes there now.
    // shortcut: a released texture's key stays: listed at each change and
    // never looked at (no heap views it), an entry of the ready list.
    pub(crate) fn notify_as(&self, key: usize) {
        let first = {
            let mut keys = self.changed.3.lock().unwrap_or_else(|e| e.into_inner());
            if keys.contains(&key) {
                return;
            }
            keys.push(key);
            keys.len() == 1
        };
        if self.changed.2.load(Ordering::Acquire) != 0 {
            if first {
                crate::texture::mark_ready(key);
            } else {
                crate::texture::keep_ready(key);
            }
        }
    }

    /// Every key goes on the ready list: the tracker is about to go, and
    /// with it what would have told them of a change.
    pub(crate) fn relist(&self) {
        let keys = self.changed.3.lock().unwrap_or_else(|e| e.into_inner());
        keys.iter().for_each(|&k| crate::texture::keep_ready(k));
    }

    /// Whether [`Tracked::take`] of `[from, to)` would return anything.
    pub(crate) fn any_changed(&self, from: usize, to: usize) -> bool {
        let (from, to) = (from.max(self.start), to.min(self.end));
        settle_announced();
        from < to
            && self.changed.2.load(Ordering::Acquire) != 0
            && self
                .changed
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .range(from / PAGE..to.div_ceil(PAGE))
                .next()
                .is_some()
    }

    /// The caller made pages (page numbers) of its copy equal to title
    /// memory itself (what shaders wrote went back): taken and guarded.
    pub(crate) fn taken(&self, pages: &[usize]) {
        let mut g = guards();
        let mut changed = self.changed.0.lock().unwrap_or_else(|e| e.into_inner());
        let others = aliases(&g, pages);
        guard_aliases(&mut g, &others);
        for page in protect(&mut g, pages) {
            changed.remove(&page);
            self.changed.taken(page);
        }
        self.changed.count(&changed);
    }

    /// Shaders may write the copy's bytes `[from, to)` until [`Tracked::disarm`]:
    /// pages there written next after they were taken have their bytes kept
    /// first ([`Tracked::saved`]).
    pub(crate) fn arm(&self, from: usize, to: usize) {
        let (from, to) = (from.max(self.start), to.min(self.end));
        if from < to {
            self.changed
                .1
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .armed
                .extend(from / PAGE..to.div_ceil(PAGE));
        }
    }

    /// Page `page` (a page number) needs no saving any more: its copy-back
    /// is under way.
    pub(crate) fn unarm(&self, page: usize) {
        self.changed
            .1
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .armed
            .remove(&page);
    }

    /// No shader writes the copy any more: nothing is armed or kept.
    pub(crate) fn disarm(&self) {
        let mut saved = self.changed.1.lock().unwrap_or_else(|e| e.into_inner());
        saved.armed.clear();
        saved.bytes.clear();
    }

    /// One submission's shaders no longer write the copy's bytes in
    /// `ranges`, while another's still may elsewhere: their pages are no
    /// longer armed or kept.
    pub(crate) fn disarm_ranges(&self, ranges: &[(usize, usize)]) {
        if ranges.is_empty() {
            return;
        }
        let mut saved = self.changed.1.lock().unwrap_or_else(|e| e.into_inner());
        for &(from, to) in ranges {
            let (from, to) = (from.max(self.start), to.min(self.end));
            if from >= to {
                continue;
            }
            for page in from / PAGE..to.div_ceil(PAGE) {
                saved.armed.remove(&page);
                saved.bytes.remove(&page);
            }
        }
    }

    /// The bytes page `page` (a page number) held when it was first written
    /// since it was taken, if it was armed then (and so changed).
    pub(crate) fn saved(&self, page: usize) -> Option<Box<[u8]>> {
        self.changed
            .1
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bytes
            .remove(&page)
    }
}

/// What the system records of the allocation holding `at` (flags, sizes),
/// without `VirtualQuery`, which walks every page to the end of a region:
/// 10 us per MiB of a committed view, 60 ms for a page of the runtime's
/// 5.5 GiB pool view. `None` if not answered.
fn region_info(at: usize) -> Option<windows_sys::Win32::System::Memory::WIN32_MEMORY_REGION_INFORMATION> {
    use windows_sys::Win32::System::Memory::{
        MemoryRegionInfo, QueryVirtualMemoryInformation, WIN32_MEMORY_REGION_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut info = WIN32_MEMORY_REGION_INFORMATION::default();
    // SAFETY: an out value of the right size for its class.
    let ok = unsafe {
        QueryVirtualMemoryInformation(
            GetCurrentProcess(),
            at as *const _,
            MemoryRegionInfo,
            (&raw mut info).cast(),
            size_of_val(&info),
            std::ptr::null_mut(),
        )
    } != 0;
    ok.then_some(info)
}

/// The end of the allocation holding `at`, and whether it is private
/// memory (not a view) ([`region_info`]).
fn allocation(at: usize) -> Option<(usize, bool)> {
    let info = region_info(at)?;
    // SAFETY: plain flags.
    let private = unsafe { info.Anonymous.Flags } & 1 != 0;
    let end = (info.AllocationBase as usize).saturating_add(info.RegionSize);
    (end > at).then_some((end, private))
}

/// Of pages `[first, last)`, the runs `[a, b)` holding plain committed
/// memory now (private and not write-watched: the C heap), which no guard
/// may cover. A page partly plain counts whole. Asked when guarding, not
/// when tracking: the heap commits pages of its reservations later, also
/// inside a loose copy's window. Title pools answer in one call, views in
/// one per view.
fn plain_pages(first: usize, last: usize) -> Vec<(usize, usize)> {
    use windows_sys::Win32::System::Memory::{
        GetWriteWatch, MEM_COMMIT, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, VirtualQuery,
    };
    let watched = |at: usize, len: usize| {
        let (mut found, mut count, mut granularity) = (0usize, 1usize, 0u32);
        // SAFETY: room for one answer; no reset, so nothing changes.
        unsafe {
            GetWriteWatch(
                0,
                at as *const _,
                len,
                (&raw mut found).cast(),
                &mut count,
                &mut granularity,
            ) == 0
        }
    };
    let (start, end) = (first * PAGE, last * PAGE);
    if watched(start, end - start) {
        return Vec::new();
    }
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut at = start;
    while at < end {
        // Views are never plain.
        if let Some((allocation_end, false)) = allocation(at) {
            at = allocation_end.min(end);
            continue;
        }
        #[cfg(test)]
        tests::REGION_WALKS.with(|n| n.set(n.get() + 1));
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) } == 0 {
            break;
        }
        let region_end = (info.BaseAddress as usize)
            .saturating_add(info.RegionSize)
            .min(end);
        if region_end <= at {
            break;
        }
        if info.State == MEM_COMMIT && info.Type == MEM_PRIVATE && !watched(at, 4096) && !crate::um::holds(at) {
            let (a, b) = (at / PAGE, region_end.div_ceil(PAGE));
            match runs.last_mut() {
                Some((_, l)) if *l >= a => *l = (*l).max(b),
                _ => runs.push((a, b)),
            }
        }
        at = region_end;
    }
    runs
}

/// Makes `pages` read-only where not already (in runs), and returns those
/// now guarded or with nothing mapped (taken either way); a page that is
/// mapped but cannot be guarded, or holds plain memory ([`plain_pages`]),
/// is left out (it stays changed).
fn protect(g: &mut Guards, pages: &[usize]) -> Vec<usize> {
    #[cfg(feature = "diagnostics")]
    let counted = |calls: u64, pages: u64| {
        crate::copystat::add(crate::copystat::C::ProtectCalls, calls);
        crate::copystat::add(crate::copystat::C::ProtectPages, pages);
    };
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READONLY, VirtualProtect, VirtualQuery,
    };
    #[cfg(feature = "diagnostics")]
    let _timed = Timed::new(crate::copystat::C::ProtectUs);
    let set = |from: usize, to: usize| {
        let mut old = 0;
        // SAFETY: title memory; only its protection changes.
        unsafe {
            VirtualProtect(
                (from * PAGE) as *const _,
                (to - from) * PAGE,
                PAGE_READONLY,
                &mut old,
            ) != 0
        }
    };
    let unmapped = |page: usize| {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery((page * PAGE) as *const _, &mut info, size_of_val(&info)) };
        n == 0 || info.State != MEM_COMMIT
    };
    let mut taken = Vec::with_capacity(pages.len());
    let busy = |page: usize| g.busy.iter().any(|&(a, b)| (a..b).contains(&page));
    let pages: Vec<usize> = pages.iter().copied().filter(|&p| !busy(p)).collect();
    let mut i = 0;
    while i < pages.len() {
        if g.protected.contains(&pages[i]) {
            taken.push(pages[i]);
            i += 1;
            continue;
        }
        // A run of consecutive pages not guarded yet.
        let first = i;
        while i + 1 < pages.len()
            && pages[i + 1] == pages[i] + 1
            && !g.protected.contains(&pages[i + 1])
        {
            i += 1;
        }
        let run = &pages[first..=i];
        i += 1;
        #[cfg(feature = "diagnostics")]
        counted(1, run.len() as u64);
        let plain = plain_pages(run[0], run[run.len() - 1] + 1);
        if plain.is_empty() && set(run[0], run[run.len() - 1] + 1) {
            g.protected.extend(run);
            taken.extend(run);
            continue;
        }
        for &page in run {
            if plain.iter().any(|&(a, b)| (a..b).contains(&page)) {
                // Left out: it stays changed, copied whole each time.
                continue;
            }
            if set(page, page + 1) {
                g.protected.insert(page);
                taken.push(page);
            } else if unmapped(page) {
                taken.push(page);
            }
        }
    }
    taken
}

/// Pages `[first, last)` changed, and so the pages showing the same memory
/// elsewhere: gives write access back where we guarded them and marks them
/// in every tracker holding them. True if one of `[first, last)` was
/// guarded.
fn changed(g: &mut Guards, first: usize, last: usize, save: bool) -> bool {
    changed_in(g, first, last, save, true)
}

/// [`changed`]; with `open_guarded` false, guarded pages stay guarded: a
/// write that has landed already (GPU work in place) needs no access, and
/// the title's next write faults and marks them again, so the guard and
/// the tracker's next take need no protection change.
fn changed_in(g: &mut Guards, first: usize, last: usize, save: bool, open_guarded: bool) -> bool {
    let guarded = changed_here(g, first, last, save, open_guarded);
    let others: Vec<usize> = g
        .alias_of
        .range(first..last)
        .flat_map(|(_, o)| o.iter().copied())
        .collect();
    #[cfg(feature = "diagnostics")]
    {
        let held = others.iter().filter(|p| g.holders.contains_key(p)).count();
        crate::copystat::add(crate::copystat::C::AliasMarks, held as u64);
    }
    for page in others {
        changed_here(g, page, page + 1, save, open_guarded);
    }
    guarded
}

/// [`changed_in`] of `[first, last)` alone. With `save`, before the write
/// lands: trackers armed for a page they had taken keep its bytes.
fn changed_here(g: &mut Guards, first: usize, last: usize, save: bool, open_guarded: bool) -> bool {
    let filled: Vec<usize> = g.filled.range(first..last).map(|(&p, _)| p).collect();
    if !filled.is_empty()
        && let Some(vmm) = crate::vmm::global()
    {
        let tick = crate::vmm::next_tick();
        for &page in &filled {
            vmm.mark_written((page * PAGE) as u64, PAGE as u64, tick);
        }
    }
    for page in filled {
        g.filled.remove(&page);
    }
    if !g.by_fault {
        let mut o = only();
        if !o.pages.is_empty() {
            let pages: Vec<usize> = o.pages.range(first..last).copied().collect();
            for page in pages {
                o.announced
                    .insert(page, vec![(page * PAGE, (page + 1) * PAGE)]);
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    if g.by_fault && !g.announcing {
        g.cover.faulted(first, last);
    }
    if g.by_fault {
        let broken: Vec<usize> = g.finals.range(first..last).copied().collect();
        for page in broken {
            g.finals.remove(&page);
        }
    }
    let guarded: Vec<usize> = g.protected.range(first..last).copied().collect();
    if open_guarded {
        for &page in &guarded {
            open(g, page);
        }
    }
    mark_holders(g, first, last, save);
    !guarded.is_empty()
}

/// Marks pages `[first, last)` changed in every tracker holding them (with
/// `save`, as [`changed_here`]).
fn mark_holders(g: &mut Guards, first: usize, last: usize, save: bool) {
    if !g.by_fault && write_watch() {
        let held: Vec<usize> = g.holders.range(first..last).map(|(&p, _)| p).collect();
        g.whole.extend(held);
    }
    for (&page, holders) in g.holders.range(first..last) {
        for c in holders {
            let mut set = c.0.lock().unwrap_or_else(|e| e.into_inner());
            let first_write = set.insert(page);
            c.count(&set);
            drop(set);
            c.announce();
            if first_write && save {
                c.save(page);
            }
        }
        #[cfg(feature = "diagnostics")]
        g.written.insert(page);
    }
}

/// The coverage check of the announcements (diagnostics, with the
/// announced buffer ([`crate::announce::announce_only_buffer_at`]) with
/// detection still on): for the heap's pages, whether what a title write
/// marked by a fault was announced too. A page counts at its take, which is
/// when announce-only mode would copy it: its written parts (the write
/// watch's, else the whole page) minus the byte ranges announced since its
/// last take are what no announcement carried. What is still owed when the
/// frame ends is a miss; what an announcement carried after the take is
/// late only.
#[cfg(feature = "diagnostics")]
struct Cover {
    /// The heap's reservations, as page ranges.
    heap: Vec<(usize, usize)>,
    /// Heap pages marked by a fault since their last take.
    faulted: BTreeSet<usize>,
    /// Per heap page the byte ranges announced since its last take.
    told: BTreeMap<usize, Vec<(usize, usize)>>,
    /// Per heap page the byte ranges taken with no announcement over them,
    /// until one comes.
    owed: BTreeMap<usize, Vec<(usize, usize)>>,
    frame: Tally,
    total: Tally,
    frames: u64,
    /// The missed pages in no named region, over the run, by reservation
    /// (its first page) and 1 MiB of offset into it: pages, bytes, and the
    /// lowest and highest offset (in KiB) of a page missed there.
    other: BTreeMap<(usize, usize), (u64, u64, usize, usize)>,
    /// The missed pages in a named region, over the run, by the region's
    /// name and the tenth of its length they lie in (0 to 9).
    named_at: BTreeMap<(&'static str, usize), u64>,
}

/// What the check counted in a frame (or in the run).
#[cfg(feature = "diagnostics")]
#[derive(Default)]
struct Tally {
    /// Heap pages marked by a fault and taken, and of them those with every
    /// written part announced, and those not at the take (with their bytes).
    faulted: u64,
    covered: u64,
    uncovered: u64,
    uncovered_bytes: u64,
    /// Faults in the ranges only the GPU writes (nothing is owed there).
    card_only: u64,
    /// Heap pages taken whole with no guard on them: detection has no fault
    /// to show for them.
    unguarded: u64,
    /// Still unannounced at the end of the frame: pages and bytes.
    missed: u64,
    missed_bytes: u64,
    /// By the region's name: pages not covered at the take, pages and bytes
    /// missed.
    regions: BTreeMap<&'static str, (u64, u64, u64)>,
}

#[cfg(feature = "diagnostics")]
impl Tally {
    fn add(&mut self, o: &Tally) {
        self.faulted += o.faulted;
        self.covered += o.covered;
        self.uncovered += o.uncovered;
        self.uncovered_bytes += o.uncovered_bytes;
        self.card_only += o.card_only;
        self.unguarded += o.unguarded;
        self.missed += o.missed;
        self.missed_bytes += o.missed_bytes;
        for (name, r) in &o.regions {
            let t = self.regions.entry(*name).or_default();
            (t.0, t.1, t.2) = (t.0 + r.0, t.1 + r.1, t.2 + r.2);
        }
    }

    fn line(&self) -> String {
        let regions: Vec<String> = self
            .regions
            .iter()
            .map(|(n, r)| format!("{n}: {} at take, {} missed ({} KiB)", r.0, r.1, r.2 / 1024))
            .collect();
        format!(
            "{} pages marked by a fault ({} fully announced, {} not at the take: {} KiB); {} heap pages \
             taken unguarded; {} faults in card-only ranges; unannounced at the frame's end: {} pages, {} KiB [{}]",
            self.faulted,
            self.covered,
            self.uncovered,
            self.uncovered_bytes / 1024,
            self.unguarded,
            self.card_only,
            self.missed,
            self.missed_bytes / 1024,
            regions.join("; "),
        )
    }
}

/// `ranges` (sorted, merged) without `taken` (the same).
#[cfg(feature = "diagnostics")]
fn without_ranges(ranges: Vec<(usize, usize)>, taken: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (mut a, b) in ranges {
        for &(ta, tb) in taken {
            if tb <= a || ta >= b {
                continue;
            }
            if ta > a {
                out.push((a, ta));
            }
            a = a.max(tb);
            if a >= b {
                break;
            }
        }
        if a < b {
            out.push((a, b));
        }
    }
    out
}

#[cfg(feature = "diagnostics")]
impl Cover {
    const fn new() -> Self {
        Cover {
            heap: Vec::new(),
            faulted: BTreeSet::new(),
            told: BTreeMap::new(),
            owed: BTreeMap::new(),
            frame: Tally::EMPTY,
            total: Tally::EMPTY,
            frames: 0,
            other: BTreeMap::new(),
            named_at: BTreeMap::new(),
        }
    }

    fn in_heap(&self, page: usize) -> bool {
        self.heap.iter().any(|&(a, b)| (a..b).contains(&page))
    }

    /// Pages `[first, last)` were marked by a title write fault.
    fn faulted(&mut self, first: usize, last: usize) {
        for page in first..last {
            if self.in_heap(page) {
                self.faulted.insert(page);
            }
        }
    }

    /// `[at, end)` was announced.
    fn told(&mut self, at: usize, end: usize) {
        if self.heap.is_empty() {
            return;
        }
        for page in at / PAGE..end.div_ceil(PAGE) {
            if !self.in_heap(page) {
                continue;
            }
            let (a, b) = (at.max(page * PAGE), end.min((page + 1) * PAGE));
            add_range(self.told.entry(page).or_default(), a, b);
            if let Some(owed) = self.owed.get_mut(&page) {
                *owed = without_ranges(std::mem::take(owed), &[(a, b)]);
                if owed.is_empty() {
                    self.owed.remove(&page);
                }
            }
        }
    }

    /// A take gave `taken` (pages) to copy; `whole` are the pages asked for
    /// whole, of which those not in `taken` are not guarded.
    fn at_take(&mut self, taken: &BTreeSet<usize>, whole: &[usize]) {
        if self.heap.is_empty() {
            return;
        }
        let unguarded = whole.iter().filter(|p| !taken.contains(p) && self.in_heap(**p)).count();
        self.frame.unguarded += unguarded as u64;
        for &page in taken {
            if !self.in_heap(page) {
                continue;
            }
            let was_faulted = self.faulted.remove(&page);
            let told = self.told.remove(&page).unwrap_or_default();
            if !was_faulted {
                continue;
            }
            if crate::announce::is_card_only(page * PAGE) {
                self.frame.card_only += 1;
                continue;
            }
            let mask = if write_watch() { written_parts(page) } else { None };
            let owed = without_ranges(written_runs(page, mask), &told);
            self.frame.faulted += 1;
            if owed.is_empty() {
                self.frame.covered += 1;
                continue;
            }
            self.frame.uncovered += 1;
            self.frame.uncovered_bytes += owed.iter().map(|(a, b)| (b - a) as u64).sum::<u64>();
            self.frame.regions.entry(crate::announce::name_of(page * PAGE)).or_default().0 += 1;
            self.owed.insert(page, owed);
        }
    }

    /// The frame ended: what is still owed is missed. The line of the frame.
    fn frame_done(&mut self) {
        if self.heap.is_empty() {
            return;
        }
        for (&page, owed) in &self.owed {
            let bytes: usize = owed.iter().map(|(a, b)| b - a).sum();
            self.frame.missed += 1;
            self.frame.missed_bytes += bytes as u64;
            let r = self.frame.regions.entry(crate::announce::name_of(page * PAGE)).or_default();
            (r.1, r.2) = (r.1 + 1, r.2 + bytes as u64);
            if let Some((range, name)) = crate::announce::region_of(page * PAGE) {
                let tenth = (page * PAGE - range.start) * 10 / (range.end - range.start).max(1);
                *self.named_at.entry((name, tenth.min(9))).or_default() += 1;
            }
            if crate::announce::name_of(page * PAGE) == "other"
                && let Some(&(first, _)) = self.heap.iter().find(|&&(a, b)| (a..b).contains(&page))
            {
                let offset = (page - first) * PAGE;
                let o = self.other.entry((first, offset >> 20)).or_insert((0, 0, usize::MAX, 0));
                o.0 += 1;
                o.1 += bytes as u64;
                o.2 = o.2.min(offset >> 10);
                o.3 = o.3.max(offset >> 10);
            }
        }
        self.owed.clear();
        self.frames += 1;
        let frame = std::mem::take(&mut self.frame);
        if frame.faulted + frame.unguarded + frame.card_only + frame.missed > 0 {
            tracing::info!("heap coverage, frame {}: {}", self.frames, frame.line());
        }
        self.total.add(&frame);
        if self.frames.is_multiple_of(300) {
            tracing::info!("heap coverage, {} frames in all: {}", self.frames, self.total.line());
            self.log_other();
            if let Some(&(a, b)) = self.heap.first() {
                tracing::info!("heap coverage, heap buffer {:#x}+{:#x}", a * PAGE, (b - a) * PAGE);
            }
        }
        if self.frames.is_multiple_of(100) {
            let at: Vec<String> = self.named_at.iter().map(|((n, t), c)| format!("{n} [{t}/10]: {c}")).collect();
            tracing::info!("heap coverage, missed pages in named regions by tenth of the region: {}", at.join("; "));
        }
    }
}

#[cfg(feature = "diagnostics")]
impl Cover {
    /// The top ranges of the missed pages in no named region.
    fn log_other(&self) {
        let mut top: Vec<_> = self.other.iter().collect();
        top.sort_by_key(|(_, o)| std::cmp::Reverse(o.0));
        for (&(first, mib), &(pages, bytes, lo, hi)) in top.into_iter().take(8) {
            let len = self.heap.iter().find(|r| r.0 == first).map_or(0, |r| (r.1 - r.0) * PAGE);
            tracing::info!(
                "heap coverage, unnamed missed pages: reservation {:#x} (len {:#x}) offset {:#x}..{:#x} \
                 (MiB {mib}): {pages} pages, {} KiB",
                first * PAGE,
                len,
                lo << 10,
                (hi << 10) + PAGE,
                bytes / 1024,
            );
        }
    }
}

#[cfg(feature = "diagnostics")]
impl Tally {
    const EMPTY: Tally = Tally {
        faulted: 0,
        covered: 0,
        uncovered: 0,
        uncovered_bytes: 0,
        card_only: 0,
        unguarded: 0,
        missed: 0,
        missed_bytes: 0,
        regions: BTreeMap::new(),
    };
}

/// `[start, end)` is the title buffer the announcements feed
/// ([`crate::announce::announce_only_buffer_at`]), under the coverage check
/// (replacing an earlier one).
#[cfg(feature = "diagnostics")]
pub(crate) fn cover_buffer(start: usize, end: usize) {
    let range = (start / PAGE, end.div_ceil(PAGE));
    tracing::info!("heap coverage: heap buffer {start:#x}+{:#x}", end - start);
    guards().cover.heap = vec![range];
}

/// At each presented frame (diagnostics): counts the tracked pages written
/// in it, and those written the frame before too.
#[cfg(feature = "diagnostics")]
pub(crate) fn frame_done() {
    let mut g = guards();
    let written = std::mem::take(&mut g.written);
    let again = written.intersection(&g.written_before).count();
    crate::copystat::add(crate::copystat::C::WrittenPages, written.len() as u64);
    crate::copystat::add(crate::copystat::C::WrittenAgain, again as u64);
    crate::memclass::frame(
        g.holders.keys().map(|p| p * PAGE),
        written.iter().map(|p| p * PAGE),
    );
    g.written_before = written;
    let copied = std::mem::take(&mut g.copied);
    crate::copystat::add(crate::copystat::C::DistinctTakenPages, copied.len() as u64);
    g.cover.frame_done();
}

/// A write into title memory the guards do not see, under way: its pages
/// stay open (a tracker taking them meanwhile would guard them, and the
/// kernel's write would fail) until it is dropped, which marks them changed
/// once more.
#[must_use = "the write must happen while this lives"]
pub struct Writing {
    first: usize,
    last: usize,
    /// Diagnostics: the bytes written, scanned once written for the empty
    /// bounds the title faulted on, and what to call a hit in the trail.
    #[cfg(feature = "diagnostics")]
    scan: (usize, usize, &'static str),
}

impl Drop for Writing {
    fn drop(&mut self) {
        {
            let mut g = guards();
            if let Some(i) = g.busy.iter().position(|&r| r == (self.first, self.last)) {
                g.busy.swap_remove(i);
            }
            changed(&mut g, self.first, self.last, false);
        }
        #[cfg(feature = "diagnostics")]
        if crate::trail::probe_empty_bounds() {
            crate::trail::scan_empty_bounds(self.scan.0, self.scan.1, self.scan.2);
        }
    }
}

/// After a copy-back's put into title memory at `at` and its pages taken
/// again ([`Tracked::taken`], guarded): title memory there is to hold
/// `expect`. While the put held the pages open ([`gpu_writing`]) the
/// title's writes there landed without a fault, and the take that follows
/// would leave them out of every copy for good (the next copy-back puts
/// the copy's bytes over them): pages that differ are marked changed in
/// every tracker holding them. Returns how many.
pub(crate) fn written_while_open(at: usize, expect: &[u8]) -> usize {
    let mut now = vec![0u8; expect.len()];
    let read = crate::host::read_into(at as *const u8, &mut now);
    let (first, last) = (at / PAGE, (at + expect.len()).div_ceil(PAGE));
    let mut marked = 0;
    for page in first..last {
        let (a, b) = ((page * PAGE).max(at) - at, ((page + 1) * PAGE).min(at + expect.len()) - at);
        // Unreadable: unmapped or left without bytes since; changed is safe.
        if !read || now[a..b] != expect[a..b] {
            changed(&mut guards(), page, page + 1, false);
            marked += 1;
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::WrittenWhileOpen, marked as u64);
    marked
}

/// Before our own write into title memory `[at, at + len)` through the
/// kernel (which does not fault into our handler) or another write the
/// guards do not see: opens its guarded blocks, marks them changed and
/// keeps them open while the result lives. The runtime calls it (as
/// `kernel_will_write`) around the title's kernel reads into its own
/// memory and DirectStorage's writes to addresses.
pub fn kernel_will_write(at: usize, len: usize) -> Writing {
    #[cfg(feature = "diagnostics")]
    crate::memclass::wrote(crate::memclass::Writer::Kernel, at, len);
    #[cfg(feature = "diagnostics")]
    crate::writer::ours(at, len, "the runtime or the kernel");
    #[cfg(feature = "diagnostics")]
    crate::trail::step_if_seen(
        at / PAGE,
        at.saturating_add(len).div_ceil(PAGE),
        "written by the runtime or the kernel",
    );
    #[cfg(feature = "diagnostics")]
    crate::trail::wrote(at, len, "written by the runtime or the kernel", None);
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_mut))]
    let mut w = writing(at, len);
    #[cfg(feature = "diagnostics")]
    {
        w.scan = (
            at,
            len,
            "the runtime or the kernel wrote -1 beside infinities (empty bounds)",
        );
    }
    w
}

/// [`writing`] for what GPU work wrote: write-backs of host copies, and
/// copies the title's lists make into title memory.
pub(crate) fn gpu_writing(at: usize, len: usize) -> Writing {
    #[cfg(feature = "diagnostics")]
    crate::memclass::wrote(crate::memclass::Writer::Gpu, at, len);
    #[cfg(feature = "diagnostics")]
    crate::writer::ours(at, len, "GPU work");
    #[cfg(feature = "diagnostics")]
    crate::trail::step_if_seen(
        at / PAGE,
        at.saturating_add(len).div_ceil(PAGE),
        "written by GPU work",
    );
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_mut))]
    let mut w = writing(at, len);
    #[cfg(feature = "diagnostics")]
    {
        w.scan = (
            at,
            len,
            "GPU work wrote -1 beside infinities (empty bounds)",
        );
    }
    w
}

/// After GPU work wrote `[at, at + len)` where it lies (copies used in
/// place, `crate::inplace`): trackers of those pages and of the other
/// addresses showing them (`alias_of`) see a write. Unlike [`gpu_writing`]
/// it saves nothing and opens no guard: the write has landed. Without it a
/// host copy or a texture over another mapping of the pages keeps the
/// bytes from before the GPU's. Called after the submission's copy-backs,
/// which read a changed page as the title's write.
pub(crate) fn gpu_wrote(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    // The ranges are what lists declare (up to a whole copy), most of it
    // not written; diagnostics keep as much as a root view declares
    // (1 MiB): whole ranges cost ~80 ms of copying back a world frame
    // (rb-h12b-3).
    #[cfg(feature = "diagnostics")]
    {
        let kept = len.min(1 << 20);
        crate::memclass::wrote(crate::memclass::Writer::Gpu, at, len);
        crate::writer::ours(at, len, "GPU work in place");
        crate::trail::step_if_seen(first, last, "written by GPU work in place");
        crate::trail::wrote(at, kept, "written by GPU work in place", None);
    }
    // Opening their guarded pages cost ~6000 protection changes a world
    // frame (rb-h12-1).
    changed_in(&mut guards(), first, last, false, false);
}

/// The other addresses (page starts) the title shows the page holding
/// `at` at (`alias_of`).
pub(crate) fn shown_elsewhere(at: usize) -> Vec<usize> {
    guards()
        .alias_of
        .get(&(at / PAGE))
        .map_or_else(Vec::new, |o| o.iter().map(|p| p * PAGE).collect())
}

/// Diagnostics, for the crash report: [`shown_elsewhere`] without waiting
/// for the lock (`None` while another thread holds it: a crash there would
/// wait forever).
#[cfg(feature = "diagnostics")]
pub(crate) fn try_shown_elsewhere(at: usize) -> Option<Vec<usize>> {
    let g = GUARDS.try_lock().ok()?;
    Some(
        g.alias_of
            .get(&(at / PAGE))
            .map_or_else(Vec::new, |o| o.iter().map(|p| p * PAGE).collect()),
    )
}

/// What [`kernel_will_write`] and [`gpu_writing`] do.
fn writing(at: usize, len: usize) -> Writing {
    // The length is the title's (`fread`'s size times count, saturated).
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    // Pages a disk load left without bytes take them first, read without
    // the guard lock ([`fill_lazy`]): a read may wait on the disk.
    fill_lazy(at, len);
    let mut g = guards();
    g.busy.push((first, last));
    changed(&mut g, first, last, true);
    Writing {
        first,
        last,
        #[cfg(feature = "diagnostics")]
        scan: (at, 0, ""),
    }
}

/// Pages `[first, last)` are no longer final.
fn forget_finals(g: &mut Guards, first: usize, last: usize) {
    let pages: Vec<usize> = g.finals.range(first..last).copied().collect();
    for page in pages {
        g.finals.remove(&page);
    }
}

/// Pages `[first, last)` are gone: not final, not announce-only.
fn forget_pages(g: &mut Guards, first: usize, last: usize) {
    forget_finals(g, first, last);
    forget_only(first, last);
}

/// Puts `[at, at + len)` in announce-only mode, or takes it out (`on`
/// false). Pages already guarded are opened.
pub(crate) fn announce_only(at: usize, len: usize, on: bool) {
    if len == 0 {
        return;
    }
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    let mut g = guards();
    if on {
        for page in first..last {
            open(&mut g, page);
        }
        let mut o = only();
        o.pages.extend(first..last);
        // Whatever is owed now is copied whole once.
        for page in first..last {
            o.announced.insert(page, vec![(page * PAGE, (page + 1) * PAGE)]);
        }
    } else {
        forget_only(first, last);
        // Nothing was watching: every copy takes the range again, which
        // guards it.
        changed_in(&mut g, first, last, false, true);
    }
}

/// Pages `[first, last)` leave announce-only mode.
fn forget_only(first: usize, last: usize) {
    let mut o = only();
    let pages: Vec<usize> = o.pages.range(first..last).copied().collect();
    for page in pages {
        o.pages.remove(&page);
        o.announced.remove(&page);
    }
    o.pending.retain(|p| !(first..last).contains(p));
    PENDING.store(o.pending.len(), Ordering::Release);
}

/// Adds `[a, b)` to the sorted, merged byte ranges of a page.
fn add_range(ranges: &mut Vec<(usize, usize)>, a: usize, b: usize) {
    ranges.push((a, b));
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for &(a, b) in ranges.iter() {
        match merged.last_mut() {
            Some((_, e)) if a <= *e => *e = (*e).max(b),
            _ => merged.push((a, b)),
        }
    }
    *ranges = merged;
}

/// The title announced that `[at, at + len)` changed ([`crate::announce`]):
/// it is no longer final, and trackers of its pages (and of the other
/// addresses showing them) see a write, with no fault: the guards of its
/// pages open here. With the write watch, only the parts the title wrote
/// are copied, as for a faulting write. The announce-only pages of it are
/// recorded under their own lock and marked in the trackers by the next
/// look at them ([`settle_announced`]); the guard lock is taken only for
/// the rest.
pub(crate) fn announce_written(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    let end = at.saturating_add(len);
    // The runs of pages that are not announce-only.
    let mut rest: Vec<(usize, usize)> = Vec::new();
    {
        let mut o = only();
        if o.pages.is_empty() {
            rest.push((first, last));
        } else {
            for page in first..last {
                if !o.pages.contains(&page) {
                    match rest.last_mut() {
                        Some((_, e)) if *e == page => *e += 1,
                        _ => rest.push((page, page + 1)),
                    }
                    continue;
                }
                let (a, b) = (at.max(page * PAGE), end.min((page + 1) * PAGE));
                let ranges = o.announced.entry(page).or_default();
                // Whole already: nothing to add.
                if ranges.first() != Some(&(page * PAGE, (page + 1) * PAGE)) {
                    add_range(ranges, a, b);
                }
                o.pending.insert(page);
            }
            PENDING.store(o.pending.len(), Ordering::Release);
        }
    }
    if rest.is_empty() {
        return;
    }
    let mut g = guards();
    for (first, last) in rest {
        forget_finals(&mut g, first, last);
        // The write is the title's, as if its fault had marked it.
        let before = std::mem::replace(&mut g.by_fault, true);
        g.announcing = true;
        changed_in(&mut g, first, last, false, true);
        g.announcing = false;
        g.by_fault = before;
    }
    #[cfg(feature = "diagnostics")]
    g.cover.told(at, end);
}

/// Marks changed, in the trackers holding them, the announce-only pages
/// announced since the last time: ahead of anything that reads the trackers'
/// changed pages. With none pending, one load.
fn settle_announced() {
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut g = guards();
    let pending = {
        let mut o = only();
        PENDING.store(0, Ordering::Release);
        std::mem::take(&mut o.pending)
    };
    let before = std::mem::replace(&mut g.by_fault, true);
    g.announcing = true;
    let mut pages = pending.into_iter().peekable();
    while let Some(first) = pages.next() {
        let mut last = first + 1;
        while pages.next_if_eq(&last).is_some() {
            last += 1;
        }
        changed_in(&mut g, first, last, false, true);
    }
    g.announcing = false;
    g.by_fault = before;
}

/// The title announced that `[at, at + len)` is complete until freed: the
/// next take of its changed pages copies them and leaves them unguarded.
/// Pages already guarded stay so (a write there faults, ends the promise
/// and is copied as ever).
pub(crate) fn announce_final(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    guards().finals.extend(first..last);
}

/// The title announced that `[at, at + len)` is gone.
pub(crate) fn announce_released(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    forget_pages(&mut guards(), first, last);
}

/// Holds the guard lock until dropped (tests).
#[cfg(test)]
pub(crate) fn hold_guard_lock() -> impl Sized {
    GUARDS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Pages announced final and not freed since (tests).
#[cfg(test)]
pub(crate) fn final_pages(first: usize, last: usize) -> usize {
    guards().finals.range(first..last).count()
}

/// Whether page `page` (a page number) is guarded (tests).
#[cfg(test)]
pub(crate) fn is_guarded(page: usize) -> bool {
    guards().protected.contains(&page)
}

/// The runtime mapped or unmapped title memory `[at, at + len)`: what it
/// shows is new, and read-write. Called before an unmap.
pub fn title_memory_remapped(at: usize, len: usize) {
    // Reserved host textures look at their levels again.
    #[cfg(windows)]
    crate::tiles::remapped(at, len);
    // Copies the GPU uses in place go first, before the runtime unmaps:
    // those opened by address pin the pages, and the addresses will show
    // other memory. Their section views are forgotten with them.
    crate::shadow::let_go(at as u64, len as u64);
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    #[cfg(feature = "diagnostics")]
    crate::trail::step_if_seen(first, last, "mapped or unmapped");
    #[cfg(feature = "diagnostics")]
    crate::trail::wrote(at, len, "mapped or unmapped", None);
    // A page a disk load left without bytes that another address still
    // shows, left so by the same load, keeps its bytes there; the others
    // are filled before they go: the physical page may be mapped again
    // later. They are read without the guard lock first ([`fill_unlocked`]):
    // a read may wait on the disk or decode a whole load, and every guarded
    // write in the process waits on that lock. One loaded again meanwhile
    // is filled under it (`open`, below).
    if crate::ledger::bytes(crate::ledger::Owner::LazyPages) > 0 {
        let fill: Vec<usize> = {
            let g = guards();
            g.lazy
                .range(first..last)
                .filter(|&(&p, e)| !load_shown_elsewhere(&g, p, e, first, last))
                .map(|(&p, _)| p)
                .collect()
        };
        for page in fill {
            fill_unlocked(page);
        }
    }
    let mut g = guards();
    // Diagnostics: a remap holding the lock long says where the time went.
    #[cfg(feature = "diagnostics")]
    let (started, counts) = (
        std::time::Instant::now(),
        (
            g.lazy.range(first..last).count(),
            g.protected.range(first..last).count(),
            g.holders
                .range(first..last)
                .map(|(_, h)| h.len())
                .sum::<usize>(),
            g.alias_of.range(first..last).count(),
        ),
    );
    let lazy: Vec<usize> = g.lazy.range(first..last).map(|(&p, _)| p).collect();
    for page in lazy {
        let entry = g.lazy[&page].clone();
        if load_shown_elsewhere(&g, page, &entry, first, last) {
            #[cfg(feature = "diagnostics")]
            crate::trail::step(
                page,
                "unmapped without a fill: shown at another address",
                entry.a_load(),
            );
            g.lazy.remove(&page);
            g.protected.remove(&page);
            crate::ledger::add(crate::ledger::Owner::LazyPages, -(PAGE as i64));
        }
    }
    // What it showed is gone already: nothing to keep. Only here: another
    // address showing the same page shows what it showed before (marking
    // it would also fill it under the lock if a load left it without bytes).
    changed_here(&mut g, first, last, false, true);
    forget_pages(&mut g, first, last);
    #[cfg(feature = "diagnostics")]
    let marked = started.elapsed();
    // What it showed is not what it shows now: its links go, both ways.
    let stale: Vec<usize> = g.alias_of.range(first..last).map(|(&p, _)| p).collect();
    for page in stale {
        for other in g.alias_of.remove(&page).unwrap_or_default() {
            if let Some(links) = g.alias_of.get_mut(&other) {
                links.retain(|&p| p != page);
                if links.is_empty() {
                    g.alias_of.remove(&other);
                }
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    if started.elapsed() > std::time::Duration::from_millis(2) {
        let (lazy, protected, holders, aliased) = counts;
        tracing::info!(
            at = format_args!("{at:#x}"),
            pages = last - first,
            lazy,
            protected,
            holders,
            aliased,
            changed_ms = marked.as_secs_f64() * 1e3,
            all_ms = started.elapsed().as_secs_f64() * 1e3,
            "a remap held the guard lock long"
        );
    }
}

/// Whether page `page`, which load `entry` left without bytes, is shown
/// outside `[first, last)` by an address the same load left so.
fn load_shown_elsewhere(
    g: &Guards,
    page: usize,
    entry: &crate::lazy::Page,
    first: usize,
    last: usize,
) -> bool {
    g.alias_of.get(&page).is_some_and(|others| {
        others
            .iter()
            .any(|o| !(first..last).contains(o) && g.lazy.get(o).is_some_and(|e| e.same(entry)))
    })
}

/// The runtime mapped the page at `at` where `others` show it already: the
/// pages are linked both ways, and if we guard it there, it is guarded here
/// too (a write through the new mapping must not go unseen by the trackers
/// there).
pub fn title_memory_aliased(at: usize, others: &[usize]) {
    let mut g = guards();
    let page = at / PAGE;
    for &other in others {
        for (x, y) in [(other / PAGE, page), (page, other / PAGE)] {
            let links = g.alias_of.entry(x).or_default();
            if !links.contains(&y) {
                links.push(y);
            }
        }
    }
    // Shows a page a disk load left without bytes: left so here too.
    let lazy = others
        .iter()
        .find_map(|&o| g.lazy.get(&(o / PAGE)).cloned());
    if let Some(entry) = lazy {
        use windows_sys::Win32::System::Memory::PAGE_NOACCESS;
        #[cfg(feature = "diagnostics")]
        crate::trail::step(
            page,
            "mapped where a load left the page without bytes",
            entry.a_load(),
        );
        if set_protection(page, PAGE_NOACCESS) {
            g.protected.insert(page);
            if g.lazy.insert(page, entry).is_none() {
                crate::ledger::add(crate::ledger::Owner::LazyPages, PAGE as i64);
            }
            return;
        }
        #[cfg(feature = "diagnostics")]
        crate::trail::step(page, "its protection failed: readable without bytes", None);
    }
    if others.iter().any(|&o| g.protected.contains(&(o / PAGE))) {
        protect(&mut g, &[page]);
    }
}

/// Registers the handler that takes writes to guarded blocks, once, ahead
/// of the crash reporter's.
pub(crate) fn install() {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
        EXCEPTION_POINTERS,
    };
    unsafe extern "system" fn on_write(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched.
        let r = unsafe { &*(*info).ExceptionRecord };
        // A fault of our own copies (`crate::safecopy`), whatever it is: the
        // copy fails, as the kernel's did. First and without a lock, so a
        // copy made while holding one cannot wait on itself.
        if let Some(exit) = crate::safecopy::failing_exit(r.ExceptionAddress as usize) {
            #[cfg(feature = "diagnostics")]
            if r.NumberParameters >= 2 {
                crate::writer::copy_failed(r.ExceptionInformation[1]);
            }
            // SAFETY: the context the system passes, to go on from.
            unsafe { (*(*info).ContextRecord).Rip = exit as u64 };
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        const WRITE: usize = 1;
        if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS || r.NumberParameters < 2 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // Reads and other faults are ours only once loads have left pages
        // without bytes: the lock is not taken for others (a fault in code
        // holding it would wait forever).
        let lazy_seen = crate::ledger::bytes(crate::ledger::Owner::LazyPages) > 0
            || crate::ledger::bytes(crate::ledger::Owner::LazyFilled) > 0;
        if r.ExceptionInformation[0] != WRITE && !lazy_seen {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let at = r.ExceptionInformation[1];
        #[cfg(feature = "diagnostics")]
        let _timed = Timed::new(crate::copystat::C::HandlerUs);
        // Any access to a page a disk load left without bytes fills it; a
        // write then faults again on the guard as any other.
        #[cfg(feature = "diagnostics")]
        FAULT_KIND.set(Some(r.ExceptionInformation[0]));
        let filled = lazy_seen && fill_unlocked(at / PAGE);
        #[cfg(feature = "diagnostics")]
        FAULT_KIND.set(None);
        if filled {
            crate::ledger::add(crate::ledger::Owner::LazyFaults, PAGE as i64);
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        if r.ExceptionInformation[0] != WRITE {
            // A read of a page another thread filled since this one
            // faulted: it reads again.
            const READ: usize = 0;
            return if r.ExceptionInformation[0] == READ && readable(at) {
                EXCEPTION_CONTINUE_EXECUTION
            } else {
                EXCEPTION_CONTINUE_SEARCH
            };
        }
        // Held across all checks: another thread may have opened the block
        // since this one faulted, and a copy may have guarded it again since
        // (then it is ours again, not read-only for some other reason).
        let mut g = guards();
        g.by_fault = true;
        let marked = changed(&mut g, at / PAGE, at / PAGE + 1, true);
        g.by_fault = false;
        if marked {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::GuardFaults, 1);
            #[cfg(feature = "diagnostics")]
            crate::memclass::wrote(crate::memclass::Writer::Cpu, at, 1);
            #[cfg(feature = "diagnostics")]
            crate::trail::step_if_seen(at / PAGE, at / PAGE + 1, "written by the title");
            #[cfg(feature = "diagnostics")]
            crate::trail::wrote(at, 1, "written by the title", None);
            // SAFETY: the context the system passes.
            #[cfg(feature = "diagnostics")]
            crate::writer::fault(at, unsafe { &*(*info).ContextRecord });
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // A buffer `VICTORY_WRITER` watches (diagnostics).
        // SAFETY: the context the system passes.
        #[cfg(feature = "diagnostics")]
        if crate::writer::fault(at, unsafe { &*(*info).ContextRecord }) {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        if writable(at) {
            EXCEPTION_CONTINUE_EXECUTION
        } else {
            EXCEPTION_CONTINUE_SEARCH
        }
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: the handler only touches our guard state and protections.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(1, Some(on_write));
    });
}

/// Whether `at` is committed memory a read may touch now.
fn readable(at: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
    };
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    n != 0
        && info.State == MEM_COMMIT
        && info.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0
        && info.Protect != 0
}

/// Whether `at` is committed read-write memory now.
fn writable(at: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery,
    };
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    n != 0 && info.State == MEM_COMMIT && info.Protect == PAGE_READWRITE
}

/// Adds the time since it was made to a counter when dropped, and the
/// page faults meanwhile to that counter's faults (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) struct Timed(std::time::Instant, crate::copystat::C, u64);

#[cfg(feature = "diagnostics")]
impl Timed {
    pub(crate) fn new(c: crate::copystat::C) -> Self {
        Self::since(std::time::Instant::now(), c)
    }

    /// Timed from `started`; faults from now.
    pub(crate) fn since(started: std::time::Instant, c: crate::copystat::C) -> Self {
        Self(started, c, crate::copystat::page_faults())
    }
}

#[cfg(feature = "diagnostics")]
impl Drop for Timed {
    fn drop(&mut self) {
        crate::copystat::add(self.1, self.0.elapsed().as_micros() as u64);
        crate::copystat::add_faults(
            self.1,
            crate::copystat::page_faults().saturating_sub(self.2),
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    pub(crate) const MEM_WRITE_WATCH: u32 = 0x20_0000;

    thread_local! {
        /// `plain_pages`' region queries on this thread.
        pub(super) static REGION_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// `VICTORY_WRITE_WATCH` on for takes on this thread.
        pub(super) static WRITE_WATCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// With the write watch, takes copy only the 4 KiB parts written since
    /// every copy was last clean: a part another copy still owes stays in
    /// both, and a write the guards do not fault on goes whole.
    #[test]
    fn takes_copy_only_the_parts_written() {
        WRITE_WATCH.set(true);
        let p = pool(2);
        let a = track(p, 2 * PAGE, true).expect("tracked");
        let b = track(p + PAGE, PAGE, true).expect("tracked");
        let rel = |r: Vec<(usize, usize)>| {
            r.into_iter()
                .map(|(x, y)| (x - p, y - p))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rel(a.take(p, p + 2 * PAGE)),
            [(0, 2 * PAGE)],
            "new copies take all"
        );
        assert_eq!(rel(b.take(p + PAGE, p + 2 * PAGE)), [(PAGE, 2 * PAGE)]);
        let write = |at: usize| {
            // SAFETY: our pool, guarded since the takes.
            unsafe { ((p + at) as *mut u8).write_volatile(1) };
        };
        write(8);
        write(PAGE + 2 * PART + 8);
        assert_eq!(
            rel(a.take(p, p + 2 * PAGE)),
            [(0, PART), (PAGE + 2 * PART, PAGE + 3 * PART)]
        );
        assert_eq!(
            rel(b.take(p + PAGE, p + 2 * PAGE)),
            [(PAGE + 2 * PART, PAGE + 3 * PART)]
        );
        // Both clean: the watch started over.
        write(PAGE + 5 * PART);
        assert_eq!(
            rel(a.take(p, p + 2 * PAGE)),
            [(PAGE + 5 * PART, PAGE + 6 * PART)]
        );
        assert_eq!(
            rel(b.take(p + PAGE, p + 2 * PAGE)),
            [(PAGE + 5 * PART, PAGE + 6 * PART)]
        );
        // A kernel write: whole.
        drop(kernel_will_write(p + 16, 4));
        assert_eq!(rel(a.take(p, p + 2 * PAGE)), [(0, PAGE)]);
        drop((a, b));
        free(p);
        WRITE_WATCH.set(false);
    }

    /// A page of a big committed view (the runtime's pool view of its
    /// physical pages) is not plain, found without a region query, which
    /// walks the view to its end (60 ms a page in the title's menus).
    #[test]
    fn plain_pages_skip_views_without_walking_them() {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
            SEC_RESERVE, UnmapViewOfFile,
        };
        const SIZE: usize = 256 << 20;
        // SAFETY: a pagefile-backed section, one view of it, its pages
        // committed (charged, never touched); all released below.
        let (section, view) = unsafe {
            let section = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE | SEC_RESERVE,
                0,
                SIZE as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
            assert_ne!(view, 0);
            assert!(!VirtualAlloc(view as *const _, SIZE, MEM_COMMIT, PAGE_READWRITE).is_null());
            (section, view)
        };
        let page = view.div_ceil(PAGE) + 1;
        REGION_WALKS.with(|n| n.set(0));
        assert_eq!(plain_pages(page, page + 2), [], "a view is never plain");
        assert_eq!(REGION_WALKS.with(|n| n.get()), 0, "nor walked");
        // SAFETY: the view and section made above.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: view as *mut _,
            });
            CloseHandle(section);
        }
    }

    /// A write-watched allocation of `pages` pages (as the runtime's pools),
    /// on a 64 KiB boundary (the allocation granularity).
    pub(crate) fn pool(pages: usize) -> usize {
        // SAFETY: a fresh allocation, freed by the test or leaked.
        let p = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                pages * PAGE,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        } as usize;
        assert!(p != 0 && p.is_multiple_of(PAGE));
        p
    }

    /// `words` dwords counting up from 0 in memory that owns the whole 4 MiB
    /// window around it ([`crate::shadow`]'s loose copies take windows):
    /// never on the host heap. A copy of a window write-protects all of it,
    /// so one over the heap faults the host's own allocations into the
    /// handler on the thread holding the guards, which then waits for itself
    /// (a hang about every second run). Leaked: the loose copy outlives the
    /// test (shortcut: never freed).
    pub(crate) fn owned_window(words: usize) -> *const u32 {
        const WINDOW: usize = 4 << 20;
        assert!(words * 4 <= WINDOW);
        // SAFETY: a fresh allocation, leaked.
        let p = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                2 * WINDOW,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        } as usize;
        assert!(p != 0);
        let start = p.next_multiple_of(WINDOW) as *mut u32;
        for k in 0..words {
            // SAFETY: inside the allocation.
            unsafe { start.add(k).write(k as u32) };
        }
        start
    }

    pub(crate) fn free(p: usize) {
        // What tracked and guarded it goes first: the reservation's pages
        // must leave no record behind, or a later allocation at these
        // addresses is never guarded for real and collects phantom marks
        // (`title_memory_freed`, as `release` does before its free).
        super::title_memory_freed(p);
        // SAFETY: an allocation of ours.
        unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
    }

    /// Everything is changed at first; after taking, only what is written
    /// (by faults, or reported) is, and every tracker of a page sees it.
    #[test]
    fn writes_mark_every_tracker_of_their_page() {
        let p = pool(4);
        let a = track(p, 4 * PAGE, true).expect("pool memory is tracked");
        let b = track(p + PAGE, 2 * PAGE, true).expect("tracked");
        assert_eq!(a.take(p, p + 4 * PAGE), [(p, p + 4 * PAGE)]);
        assert_eq!(b.take(p, p + 4 * PAGE), [(p + PAGE, p + 3 * PAGE)]);
        assert!(a.take(p, p + 4 * PAGE).is_empty() && b.take(p, p + 4 * PAGE).is_empty());
        // SAFETY: committed pages of ours, now read-only: the handler opens
        // the block; the second write needs no fault.
        unsafe {
            ((p + PAGE + 8) as *mut u8).write_volatile(1);
            ((p + PAGE + 9) as *mut u8).write_volatile(2);
        }
        assert_eq!(a.take(p, p + 4 * PAGE), [(p + PAGE, p + 2 * PAGE)]);
        // `a` guarded it again; `b` still has it changed.
        assert!(b.changed(p / PAGE + 1));
        assert_eq!(b.take(p, p + 4 * PAGE), [(p + PAGE, p + 2 * PAGE)]);
        // SAFETY: as above: a fault again, for both.
        unsafe { ((p + PAGE + 10) as *mut u8).write_volatile(3) };
        assert!(a.changed(p / PAGE + 1) && b.changed(p / PAGE + 1));
        assert_eq!(a.take(p, p + 4 * PAGE), [(p + PAGE, p + 2 * PAGE)]);
        drop(writing(p + 3 * PAGE + 5, 1));
        assert_eq!(a.take(p, p + 4 * PAGE), [(p + 3 * PAGE, p + 4 * PAGE)]);
        title_memory_remapped(p, PAGE);
        assert!(a.changed(p / PAGE) && !a.changed(p / PAGE + 1));
        drop((a, b));
        free(p);
    }

    /// A range is loads' bytes, in order, while every byte of it is in a
    /// page left without bytes, or filled and unwritten since, and a
    /// load's there; pages loads cover in part keep the rest aside until
    /// other loads cover it.
    #[test]
    fn a_span_of_lazy_pages_names_its_loads() {
        struct Pattern(usize, u8);
        impl crate::lazy::Source for Pattern {
            fn size(&self) -> usize {
                self.0
            }
            fn whole(&self) -> bool {
                false
            }
            fn read(&self, at: usize, out: &mut [u8]) -> bool {
                for (i, b) in out.iter_mut().enumerate() {
                    *b = ((at + i) % 251) as u8 ^ self.1;
                }
                true
            }
        }
        use crate::store::Unfit;
        let parts = |at: usize, len: usize| {
            lazy_span(at, len).map(|s| {
                s.iter()
                    .map(|p| (p.from, p.to, p.load.size(), p.at))
                    .collect::<Vec<_>>()
            })
        };
        let p = pool(4);
        // SAFETY: committed pool memory nothing else uses.
        unsafe { std::ptr::write_bytes(p as *mut u8, 0xee, 4 * PAGE) };
        let a = crate::lazy::Load::new(Box::new(Pattern(8 * PAGE, 0)));
        // Pages 1 and 2 are a's bytes from 5 pages in; 0 and 3 in memory.
        assert!(title_memory_lazy(&a, p + PAGE, 5 * PAGE));
        assert!(title_memory_lazy(&a, p + 2 * PAGE, 6 * PAGE));
        assert_eq!(
            parts(p + PAGE, 2 * PAGE),
            Ok(vec![(0, 2 * PAGE, 8 * PAGE, 5 * PAGE)])
        );
        assert_eq!(
            parts(p + PAGE + 100, 10),
            Ok(vec![(0, 10, 8 * PAGE, 5 * PAGE + 100)])
        );
        assert_eq!(
            parts(p + 100, PAGE).err(),
            Some(Unfit::NoLoadPage),
            "its first page in memory"
        );
        assert_eq!(
            parts(p + PAGE, 3 * PAGE).err(),
            Some(Unfit::WrittenInside),
            "its last page in memory"
        );
        // b covers the head of page 3, c its tail: a load at 1000 bytes in.
        let b = crate::lazy::Load::new(Box::new(Pattern(PAGE, 1)));
        assert!(title_memory_lazy_part(&b, p + 3 * PAGE, 1000, 7));
        assert_eq!(
            parts(p + PAGE, 2 * PAGE + 1000),
            Ok(vec![
                (0, 2 * PAGE, 8 * PAGE, 5 * PAGE),
                (2 * PAGE, 2 * PAGE + 1000, PAGE, 7)
            ])
        );
        assert_eq!(
            parts(p + 3 * PAGE, 1001).err(),
            Some(Unfit::WrittenInside),
            "byte 1000 is put aside"
        );
        // Our read: b's bytes, then what the page held.
        let mut out = vec![0u8; 1002];
        assert!(crate::host::read_into(
            (p + 3 * PAGE) as *const u8,
            &mut out
        ));
        assert_eq!(
            (out[0], out[999], out[1000], out[1001]),
            (7 ^ 1, (1006 % 251) as u8 ^ 1, 0xee, 0xee)
        );
        let c = crate::lazy::Load::new(Box::new(Pattern(2 * PAGE, 2)));
        assert!(title_memory_lazy_part(
            &c,
            p + 3 * PAGE + 1000,
            PAGE - 1000,
            0
        ));
        assert_eq!(
            parts(p + 3 * PAGE, PAGE),
            Ok(vec![(0, 1000, PAGE, 7), (1000, PAGE, 2 * PAGE, 0)])
        );
        assert!(
            !title_memory_lazy_part(&c, p + 3 * PAGE + 10, PAGE, 0),
            "past its page"
        );
        // A title read fills page 3 from both, in order: still theirs.
        // SAFETY: a committed page of ours without access: the handler
        // fills it.
        let read = |at: usize| unsafe { (at as *const u8).read_volatile() };
        assert_eq!(
            (read(p + 3 * PAGE + 999), read(p + 3 * PAGE + 1000)),
            ((1006 % 251) as u8 ^ 1, 2)
        );
        assert_eq!(
            parts(p + 3 * PAGE, PAGE),
            Ok(vec![(0, 1000, PAGE, 7), (1000, PAGE, 2 * PAGE, 0)])
        );
        // A load over part of a filled page: the rest is what it holds.
        assert!(title_memory_lazy_part(&b, p + 3 * PAGE + 500, 100, 0));
        assert_eq!(
            parts(p + 3 * PAGE + 400, 300),
            Ok(vec![
                (0, 100, PAGE, 407),
                (100, 200, PAGE, 0),
                (200, 300, PAGE, 607)
            ])
        );
        assert_eq!(
            (read(p + 3 * PAGE + 550), read(p + 3 * PAGE + 650)),
            (50 ^ 1, (657 % 251) as u8 ^ 1)
        );
        // A title write ends it; the GPU writing in place too.
        // SAFETY: filled and guarded read-only: the handler opens it.
        unsafe { ((p + 3 * PAGE + 9) as *mut u8).write_volatile(4) };
        assert_eq!(parts(p + 3 * PAGE, 10).err(), Some(Unfit::NoLoadPage));
        let _ = read(p + PAGE);
        assert_eq!(
            parts(p + PAGE, PAGE),
            Ok(vec![(0, PAGE, 8 * PAGE, 5 * PAGE)]),
            "filled, unwritten"
        );
        gpu_writes(p + PAGE, 10);
        assert_eq!(parts(p + PAGE, 2 * PAGE).err(), Some(Unfit::NoLoadPage));
        title_memory_freed(p);
        free(p);
    }

    /// Pages a disk load leaves without bytes: changed for trackers, read
    /// from the load by our reads without being filled, filled by a title
    /// access (then guarded as before), and filled before our writes.
    #[test]
    fn pages_left_without_bytes_fill_on_access() {
        struct Pattern;
        impl crate::lazy::Source for Pattern {
            fn size(&self) -> usize {
                2 * PAGE
            }
            fn whole(&self) -> bool {
                false
            }
            fn read(&self, at: usize, out: &mut [u8]) -> bool {
                for (i, b) in out.iter_mut().enumerate() {
                    *b = ((at + i) % 251) as u8;
                }
                true
            }
        }
        let byte = |at: usize| (at % 251) as u8;
        let p = pool(3);
        let t = track(p, 3 * PAGE, true).expect("pool memory is tracked");
        assert_eq!(t.take(p, p + 3 * PAGE), [(p, p + 3 * PAGE)]);
        let load = crate::lazy::Load::new(Box::new(Pattern));
        assert!(title_memory_lazy(&load, p + PAGE, 0));
        assert!(title_memory_lazy(&load, p + 2 * PAGE, PAGE));
        assert!(!title_memory_lazy(&load, p + 5, 0), "not a page start");
        assert_eq!(
            t.take(p, p + 3 * PAGE),
            [(p + PAGE, p + 3 * PAGE)],
            "loaded pages changed"
        );
        // Our read: page 0 from memory, the others from the load.
        let mut out = vec![9u8; 3 * PAGE - 10];
        assert!(crate::host::read_into((p + 10) as *const u8, &mut out));
        assert_eq!(out[0], 0);
        assert_eq!(out[PAGE - 10 + 3], byte(3));
        assert_eq!(out[2 * PAGE - 10 + 7], byte(PAGE + 7));
        assert!(
            guards().lazy.contains_key(&(p / PAGE + 1)),
            "a read does not fill"
        );
        // SAFETY: a committed page of ours without access: the handler
        // fills it.
        let v = unsafe { ((p + 2 * PAGE + 7) as *const u8).read_volatile() };
        assert_eq!(v, byte(PAGE + 7));
        assert!(!guards().lazy.contains_key(&(p / PAGE + 2)));
        // Tracked, so guarded again: a write is seen.
        // SAFETY: as above, now read-only.
        unsafe { ((p + 2 * PAGE + 7) as *mut u8).write_volatile(1) };
        assert_eq!(t.take(p, p + 3 * PAGE), [(p + 2 * PAGE, p + 3 * PAGE)]);
        // Our write fills the page first.
        drop(writing(p + PAGE + 1, 1));
        assert_eq!(
            // SAFETY: filled and open now.
            unsafe { ((p + PAGE + 2) as *const u8).read_volatile() },
            byte(2)
        );
        assert!(
            guards().lazy.is_empty() || !guards().lazy.range(p / PAGE..p / PAGE + 3).any(|_| true)
        );
        // A reservation released with pages left so drops them unfilled.
        assert!(title_memory_lazy(&load, p + PAGE, 0));
        title_memory_freed(p);
        assert!(!guards().lazy.range(p / PAGE..p / PAGE + 3).any(|_| true));
        drop(t);
        free(p);
    }

    /// What shaders wrote into a host copy, for the lazy copy-back tests:
    /// `bytes` as host copy number `id` holds them.
    struct Wrote(Vec<u8>, usize);

    impl crate::lazy::Source for Wrote {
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
        fn copy(&self) -> Option<usize> {
            Some(self.1)
        }
    }

    /// A tracker dropped by a thread holding the guard lock (a copy's last
    /// owner let go under it) does not wait on itself: the next taker of
    /// the lock lets its pages go.
    #[test]
    fn a_tracker_dropped_under_the_guard_lock_is_let_go_after() {
        let p = pool(1);
        let t = track(p, PAGE, true).expect("pool memory is tracked");
        assert_eq!(t.take(p, p + PAGE), [(p, p + PAGE)]);
        assert!(guards().holders.contains_key(&(p / PAGE)), "the tracker holds its page");
        let (sent, got) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let g = guards();
            drop(t);
            drop(g);
            let _ = sent.send(());
        });
        assert!(
            got.recv_timeout(std::time::Duration::from_secs(60)).is_ok(),
            "dropped under the lock without waiting on itself"
        );
        assert!(!guards().holders.contains_key(&(p / PAGE)), "the next taker let the page go");
    }

    /// A title thread reading an owed page fills it, and the fill is counted
    /// as the title's read; one writing an owed page, as its write.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn owed_fills_are_counted_by_the_access() {
        use crate::copystat::{C, count};
        let p = pool(2);
        let owner = track(p, 2 * PAGE, true).expect("pool memory is tracked");
        assert_eq!(owner.take(p, p + 2 * PAGE), [(p, p + 2 * PAGE)]);
        let bytes: Vec<u8> = (0..2 * PAGE).map(|i| (i % 251) as u8 ^ 0x3c).collect();
        let load = crate::lazy::Load::new(Box::new(Wrote(bytes.clone(), 1)));
        assert!(title_memory_owed(&load, p, PAGE, 0, &owner));
        assert!(title_memory_owed(&load, p + PAGE, PAGE, PAGE, &owner));
        let (reads, writes) = (count(C::OwedFilledRead), count(C::OwedFilledWrite));
        // SAFETY: pool memory, owed: the read faults and the handler fills it.
        let got = unsafe { std::ptr::read_volatile((p + 8) as *const u8) };
        assert_eq!(got, bytes[8]);
        assert!(count(C::OwedFilledRead) > reads, "a title read filled it");
        // SAFETY: as above, a write.
        unsafe { std::ptr::write_volatile((p + PAGE + 8) as *mut u8, 0xee) };
        assert!(count(C::OwedFilledWrite) > writes, "a title write filled it");
        // SAFETY: as above, now open.
        let kept = unsafe { std::ptr::read_volatile((p + PAGE + 9) as *const u8) };
        assert_eq!(kept, bytes[PAGE + 9], "the write landed on the copy's bytes");
    }

    /// Lazy copy-back: a page left owing a copy's bytes stays taken for that
    /// copy and changed for the others; our reads take the copy's bytes
    /// without filling it, a title access fills it (then it is guarded as
    /// before), and the same copy may leave it owing again.
    #[test]
    fn owed_pages_take_the_copys_bytes_when_touched() {
        let p = pool(2);
        let owner = track(p, 2 * PAGE, true).expect("pool memory is tracked");
        let other = track(p, PAGE, true).expect("pool memory is tracked");
        assert_eq!(owner.take(p, p + 2 * PAGE), [(p, p + 2 * PAGE)]);
        assert_eq!(other.take(p, p + PAGE), [(p, p + PAGE)]);
        let bytes: Vec<u8> = (0..2 * PAGE).map(|i| (i % 253) as u8 ^ 0x5a).collect();
        let load = crate::lazy::Load::new(Box::new(Wrote(bytes.clone(), 1)));
        // Part of the page: the rest stays what memory holds.
        assert!(title_memory_owed(&load, p + 16, PAGE - 16, 16, &owner));
        assert!(
            owner.take(p, p + 2 * PAGE).is_empty(),
            "the copy holds what title memory is to hold"
        );
        assert_eq!(
            other.take(p, p + PAGE),
            [(p, p + PAGE)],
            "the others learn it changed"
        );
        let mut out = vec![0u8; 48];
        assert!(crate::host::read_into((p + 16) as *const u8, &mut out));
        assert_eq!(out[..], bytes[16..64]);
        assert!(
            guards().lazy.contains_key(&(p / PAGE)),
            "a read of owed bytes alone does not fill"
        );
        // One reaching what memory holds fills the page first.
        let mut out = vec![9u8; 32];
        assert!(crate::host::read_into(p as *const u8, &mut out));
        assert_eq!(out[..16], [0u8; 16], "memory where nothing is owed");
        assert_eq!(out[16..], bytes[16..32]);
        assert!(
            owner.take(p, p + PAGE).is_empty(),
            "the fill put back what the copy holds"
        );
        // Owed again by the same copy; another copy's bytes are refused.
        assert!(title_memory_owed(&load, p, PAGE, 0, &owner));
        let theirs = crate::lazy::Load::new(Box::new(Wrote(bytes.clone(), 2)));
        assert!(
            !title_memory_owed(&theirs, p, PAGE, 0, &other),
            "owed to another copy"
        );
        // SAFETY: a committed page of ours without access: the handler fills it.
        let v = unsafe { ((p + 9) as *const u8).read_volatile() };
        assert_eq!(v, bytes[9]);
        assert!(!guards().lazy.contains_key(&(p / PAGE)));
        // SAFETY: filled, guarded read-only for the trackers: a write is seen.
        unsafe { ((p + 9) as *mut u8).write_volatile(1) };
        assert_eq!(owner.take(p, p + PAGE), [(p, p + PAGE)]);
        // Written by the title since the copy took it: refused (merged now).
        // SAFETY: the second page, taken by the owner: guarded read-only.
        unsafe { ((p + PAGE + 3) as *mut u8).write_volatile(3) };
        assert!(
            !title_memory_owed(&load, p + PAGE, PAGE, PAGE, &owner),
            "the title wrote it since"
        );
        // Our writes fill an owed page first.
        assert_eq!(
            owner.take(p + PAGE, p + 2 * PAGE),
            [(p + PAGE, p + 2 * PAGE)]
        );
        assert!(title_memory_owed(&load, p + PAGE, PAGE, PAGE, &owner));
        drop(writing(p + PAGE + 1, 1));
        assert_eq!(
            // SAFETY: filled and open now.
            unsafe { ((p + PAGE + 2) as *const u8).read_volatile() },
            bytes[PAGE + 2]
        );
        assert!(!guards().lazy.range(p / PAGE..p / PAGE + 2).any(|_| true));
        // A disk load's page is not owed.
        assert_eq!(owner.take(p, p + 2 * PAGE).len(), 1);
        let disk = crate::lazy::Load::new(Box::new(Wrote(bytes.clone(), 0)));
        assert!(title_memory_lazy_part(&disk, p, 100, 0) || title_memory_lazy(&disk, p, 0));
        assert!(
            !title_memory_owed(&load, p, PAGE, 0, &owner),
            "bytes of a disk load there"
        );
        title_memory_freed(p);
        drop((owner, other));
        free(p);
    }

    /// An owed page shown at another address too: both are without access,
    /// and touching either fills both.
    #[test]
    fn owed_pages_fill_at_every_address_showing_them() {
        let (a, b) = twin_views(1);
        title_memory_aliased(b, &[a]);
        let owner = track(a, PAGE, true).expect("views are tracked");
        assert_eq!(owner.take(a, a + PAGE), [(a, a + PAGE)]);
        let bytes: Vec<u8> = (0..PAGE).map(|i| (i % 249) as u8 | 1).collect();
        let load = crate::lazy::Load::new(Box::new(Wrote(bytes.clone(), 1)));
        assert!(title_memory_owed(&load, a, PAGE, 0, &owner));
        assert!(
            guards().lazy.contains_key(&(b / PAGE)),
            "the other address owes it too"
        );
        // SAFETY: the other view, without access: the handler fills both.
        assert_eq!(unsafe { ((b + 5) as *const u8).read_volatile() }, bytes[5]);
        assert!(
            !guards().lazy.contains_key(&(a / PAGE)) && !guards().lazy.contains_key(&(b / PAGE))
        );
        // SAFETY: the tracked view, filled through the other.
        assert_eq!(unsafe { ((a + 7) as *const u8).read_volatile() }, bytes[7]);
        drop(owner);
    }

    /// A run of pages left in one call: each takes its own part of the
    /// load, the run stops before a page under a write (none of it left)
    /// and at its allocation's end, and the pages fill on access as one at
    /// a time do.
    #[test]
    fn a_run_of_pages_is_left_in_one_call() {
        struct Pattern;
        impl crate::lazy::Source for Pattern {
            fn size(&self) -> usize {
                4 * PAGE
            }
            fn whole(&self) -> bool {
                false
            }
            fn read(&self, at: usize, out: &mut [u8]) -> bool {
                for (i, b) in out.iter_mut().enumerate() {
                    *b = ((at + i) % 251) as u8;
                }
                true
            }
        }
        let byte = |at: usize| (at % 251) as u8;
        let p = pool(4);
        let t = track(p, 4 * PAGE, true).expect("pool memory is tracked");
        assert_eq!(t.take(p, p + 4 * PAGE), [(p, p + 4 * PAGE)]);
        let load = crate::lazy::Load::new(Box::new(Pattern));
        let w = writing(p + 2 * PAGE, 1);
        assert_eq!(
            title_memory_lazy_run(&load, p, 4, 0),
            2,
            "stops before the page under a write"
        );
        assert!(!guards().lazy.contains_key(&(p / PAGE + 2)));
        drop(w);
        assert_eq!(
            title_memory_lazy_run(&load, p + 2 * PAGE, 8, 2 * PAGE),
            2,
            "stops at the pool's end"
        );
        assert_eq!(
            t.take(p, p + 4 * PAGE),
            [(p, p + 4 * PAGE)],
            "every page changed"
        );
        assert_eq!(guards().lazy.range(p / PAGE..p / PAGE + 4).count(), 4);
        for k in 0..4 {
            // SAFETY: committed pages of ours without access: the handler
            // fills each from its part of the load.
            let v = unsafe { ((p + k * PAGE + 7) as *const u8).read_volatile() };
            assert_eq!(v, byte(k * PAGE + 7), "page {k}");
        }
        assert!(!guards().lazy.range(p / PAGE..p / PAGE + 4).any(|_| true));
        drop(t);
        free(p);
    }

    /// A remap fills the pages a disk load left without bytes before they
    /// go, and a kernel write before it lands, reading the load without the
    /// guard lock: every guarded write in the process waits on that lock,
    /// and a read may wait on the disk. Another address showing the page
    /// keeps it as it was.
    #[test]
    fn remaps_and_kernel_writes_read_loads_without_the_guard_lock() {
        static HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        static READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        struct Free;
        impl crate::lazy::Source for Free {
            fn size(&self) -> usize {
                2 * PAGE
            }
            fn whole(&self) -> bool {
                false
            }
            fn read(&self, at: usize, out: &mut [u8]) -> bool {
                // Another thread takes the lock while this read runs.
                READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    drop(guards());
                    let _ = tx.send(());
                });
                if rx.recv_timeout(std::time::Duration::from_secs(10)).is_err() {
                    HELD.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                for (i, b) in out.iter_mut().enumerate() {
                    *b = ((at + i) % 251) as u8;
                }
                true
            }
        }
        let byte = |at: usize| (at % 251) as u8;
        let p = pool(2);
        let load = crate::lazy::Load::new(Box::new(Free));
        assert!(title_memory_lazy(&load, p, 0));
        title_memory_remapped(p, PAGE);
        assert!(
            !guards().lazy.contains_key(&(p / PAGE)),
            "filled before it goes"
        );
        // SAFETY: our pool page, read-write after the remap.
        assert_eq!(unsafe { ((p + 7) as *const u8).read_volatile() }, byte(7));
        assert!(title_memory_lazy(&load, p + PAGE, PAGE));
        drop(kernel_will_write(p + PAGE + 1, 1));
        assert_eq!(
            // SAFETY: filled and open after the kernel write.
            unsafe { ((p + PAGE + 2) as *const u8).read_volatile() },
            byte(PAGE + 2)
        );
        assert!(
            !HELD.load(std::sync::atomic::Ordering::Relaxed),
            "a load was read under the guard lock"
        );
        // An address showing a page another address shows, both left
        // without bytes by the same load: remapping one leaves the other
        // as it was (not read, not filled).
        let reads = || READS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(title_memory_lazy(&load, p, 0));
        title_memory_aliased(p + PAGE, &[p]);
        assert!(
            guards().lazy.contains_key(&(p / PAGE + 1)),
            "left so there too"
        );
        let before = reads();
        title_memory_remapped(p + PAGE, PAGE);
        assert!(
            guards().lazy.contains_key(&(p / PAGE)),
            "the other address keeps it"
        );
        assert_eq!(reads(), before, "not read");
        title_memory_freed(p);
        free(p);
    }

    /// A page our write fills from its load stays without access while the
    /// load's bytes are read (a disk read or a decode, milliseconds): open
    /// before, the title's threads would read it unfilled, without faulting.
    #[test]
    fn a_fill_reads_its_bytes_before_the_page_opens() {
        use std::sync::atomic::Ordering::Relaxed;
        use windows_sys::Win32::System::Memory::{
            MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, VirtualQuery,
        };
        struct Checking(usize, Arc<std::sync::atomic::AtomicU32>);
        impl crate::lazy::Source for Checking {
            fn size(&self) -> usize {
                PAGE
            }
            fn whole(&self) -> bool {
                false
            }
            fn read(&self, _: usize, out: &mut [u8]) -> bool {
                // SAFETY: plain data filled in by the query.
                let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
                // SAFETY: a valid out pointer of the right size.
                unsafe { VirtualQuery(self.0 as *const _, &mut info, size_of_val(&info)) };
                self.1.store(info.Protect, Relaxed);
                out.fill(7);
                true
            }
        }
        let p = pool(2);
        let seen = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let load = crate::lazy::Load::new(Box::new(Checking(p + PAGE, seen.clone())));
        assert!(title_memory_lazy(&load, p + PAGE, 0));
        drop(writing(p + PAGE + 1, 1));
        assert_eq!(
            seen.load(Relaxed),
            PAGE_NOACCESS,
            "the page opened before its bytes were read"
        );
        // SAFETY: filled and open now.
        assert_eq!(unsafe { ((p + PAGE + 2) as *const u8).read_volatile() }, 7);
        free(p);
    }

    /// Pages filled in tests, and their first byte at the moment each was
    /// opened ([`fill_from`]).
    static OPENED: std::sync::Mutex<Vec<(usize, u8)>> = std::sync::Mutex::new(Vec::new());

    pub(super) fn opened(page: usize) {
        // SAFETY: the page was just made read-write.
        let first = unsafe { ((page * PAGE) as *const u8).read_volatile() };
        OPENED.lock().unwrap_or_else(|e| e.into_inner()).push((page, first));
    }

    /// A page of a section view a disk load left without bytes holds them
    /// the moment it opens: they go in through a view of ours while it stays
    /// without access. Open first, a title thread touching it before the
    /// copy ends reads it without them, and its write is copied over.
    #[test]
    fn a_fill_lands_before_the_page_opens() {
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
        struct Sevens;
        impl crate::lazy::Source for Sevens {
            fn size(&self) -> usize {
                PAGE
            }
            fn whole(&self) -> bool {
                false
            }
            fn read(&self, _: usize, out: &mut [u8]) -> bool {
                out.fill(7);
                true
            }
        }
        let len = 2 * PAGE;
        // SAFETY: a pagefile section mapped once, kept for the test (the
        // section registry keeps its own handle).
        let (section, a) = unsafe {
            let section = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
            assert!(!section.is_null());
            (section, MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize)
        };
        assert_ne!(a, 0);
        // SAFETY: our view; the page's old bytes, not the load's.
        unsafe { std::ptr::write_bytes((a + PAGE) as *mut u8, 0x11, PAGE) };
        let number = crate::inplace::tests::section_number();
        crate::inplace::title_memory_section(a, len, number, section as isize, len as u64, 0);
        let load = crate::lazy::Load::new(Box::new(Sevens));
        assert!(title_memory_lazy(&load, a + PAGE, 0));
        drop(writing(a + PAGE + 1, 1));
        let page = (a + PAGE) / PAGE;
        let seen = OPENED.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().find(|o| o.0 == page).map(|o| o.1);
        assert_eq!(seen, Some(7), "the page opened before its bytes were in");
        crate::inplace::forget(a as u64, len as u64);
    }

    /// A page only partly in the range asked is copied in part and stays
    /// changed; edge pages count whole when the tracked part is covered.
    #[test]
    fn partial_pages_stay_changed() {
        let p = pool(3);
        let t = track(p + 100, 2 * PAGE, true).expect("tracked");
        assert_eq!(t.take(p + 100, p + PAGE + 10), [(p + 100, p + PAGE + 10)]);
        assert!(!t.changed(p / PAGE) && t.changed(p / PAGE + 1));
        assert_eq!(t.take(p, p + 3 * PAGE), [(p + PAGE, p + 2 * PAGE + 100)]);
        assert!(t.take(p, p + 3 * PAGE).is_empty());
        drop(t);
        free(p);
    }

    /// Where the allocation settles [`runtime_memory`]'s answer, it is
    /// what `VirtualQuery` says: a mapped view, private memory reserved or
    /// all committed; committed in part is left to the query.
    #[test]
    fn allocations_answer_as_the_query_does() {
        use windows_sys::Win32::System::Memory::*;
        // SAFETY: plain reservations, commits and a mapping of our own.
        unsafe {
            let reserved = VirtualAlloc(std::ptr::null(), 1 << 30, MEM_RESERVE, PAGE_READWRITE) as usize;
            let some = VirtualAlloc(std::ptr::null(), 1 << 24, MEM_RESERVE, PAGE_READWRITE) as usize;
            VirtualAlloc((some + (1 << 20)) as *const _, 1 << 16, MEM_COMMIT, PAGE_READWRITE);
            let all = VirtualAlloc(std::ptr::null(), 1 << 20, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) as usize;
            let section = windows_sys::Win32::System::Memory::CreateFileMappingW(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE | SEC_RESERVE,
                1,
                0,
                std::ptr::null(),
            );
            let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 1 << 32).Value as usize;
            assert!(reserved != 0 && some != 0 && all != 0 && view != 0);
            let heap = vec![0u8; 1 << 20];
            for (what, at, settled) in [
                ("reserved", reserved + (1 << 29), Some(true)),
                ("committed in part", some, Some(false)),
                ("all committed", all + 4096, Some(true)),
                ("a view", view + (1 << 31), Some(true)),
                // The allocator's own: settled or not, as it allocated.
                ("the heap", heap.as_ptr() as usize & !4095, None),
            ] {
                let fast = super::by_allocation(at);
                if let Some(settled) = settled {
                    assert_eq!(fast.is_some(), settled, "{what}: {fast:?}");
                }
                if let Some(answer) = fast {
                    assert_eq!(answer, super::by_query(at), "{what}");
                }
            }
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut _ });
            windows_sys::Win32::Foundation::CloseHandle(section);
            for at in [reserved, some, all] {
                VirtualFree(at as *mut _, 0, MEM_RELEASE);
            }
        }
    }

    /// [`Tracked::any_changed`] says whether a take would return anything.
    #[test]
    fn any_changed_agrees_with_take() {
        let p = pool(4);
        let t = track(p + 100, 3 * PAGE, true).expect("tracked");
        let (start, end) = (p + 100, p + 100 + 3 * PAGE);
        assert!(t.any_changed(start, end), "all changed at first");
        t.take(start, end);
        assert!(!t.any_changed(start, end));
        // SAFETY: our pool, guarded since the take.
        unsafe { ((p + 2 * PAGE + 8) as *mut u8).write_volatile(1) };
        assert!(t.any_changed(start, end) && t.any_changed(p + 2 * PAGE, p + 2 * PAGE + 1));
        assert!(!t.any_changed(start, p + 2 * PAGE), "the pages before it");
        assert!(!t.any_changed(p + 3 * PAGE, end), "the pages after it");
        // Outside the tracked memory, or empty.
        assert!(!t.any_changed(p, start) && !t.any_changed(end, end + PAGE));
        assert!(!t.any_changed(p + 2 * PAGE, p + 2 * PAGE));
        // A page taken in part stays changed.
        assert_eq!(t.take(p + 2 * PAGE, p + 2 * PAGE + 16).len(), 1);
        assert!(t.any_changed(start, end));
        assert_eq!(t.take(start, end).len(), 1);
        assert!(!t.any_changed(start, end));
        drop(t);
        free(p);
    }

    /// A tracked texture reaches the ready list when its pages change, and
    /// not otherwise (`crate::texture::take_ready`).
    #[test]
    fn a_changed_page_puts_its_texture_on_the_ready_list() {
        let key = 0x7e57_0001usize;
        let p = pool(2);
        let t = track(p, 2 * PAGE, true).expect("tracked");
        let marked =
            || crate::texture::MARKED.with_borrow_mut(|m| std::mem::take(m).contains(&key));
        t.notify_as(key);
        assert!(marked(), "changed from the start");
        t.take(p, p + 2 * PAGE);
        assert!(!marked(), "nothing changed since");
        // SAFETY: our pool, guarded since the take.
        unsafe { ((p + PAGE + 8) as *mut u8).write_volatile(1) };
        assert!(marked(), "a write");
        drop(t);
        free(p);
    }

    /// [`Tracked::take_many`] takes, guards and leaves changed the same
    /// pages as the same takes one by one: two trackers sharing pages, a
    /// range ending inside a page, a request with nothing changed.
    #[test]
    fn take_many_is_the_takes_one_by_one() {
        // Runs, protections and what stays changed, relative to the pool.
        let outcome = |together: bool| {
            let p = pool(6);
            let a = track(p, 4 * PAGE, true).expect("tracked");
            let b = track(p + 2 * PAGE, 4 * PAGE, true).expect("tracked");
            let quiet = track(p + 5 * PAGE, PAGE, true).expect("tracked");
            quiet.take(p + 5 * PAGE, p + 6 * PAGE);
            a.take(p, p + 4 * PAGE);
            b.take(p + 2 * PAGE, p + 6 * PAGE);
            for page in [1, 2, 3, 4] {
                // SAFETY: our pool, guarded since the takes.
                unsafe { ((p + page * PAGE + 8) as *mut u8).write_volatile(1) };
            }
            let requests = [
                (&a, p + PAGE, p + 3 * PAGE + 100),
                (&b, p + 2 * PAGE, p + 6 * PAGE),
                (&quiet, p + 5 * PAGE, p + 6 * PAGE),
            ];
            let runs = if together {
                Tracked::take_many(&requests)
            } else {
                requests
                    .iter()
                    .map(|&(t, from, to)| t.take(from, to))
                    .collect()
            };
            let runs: Vec<Vec<(usize, usize)>> = runs
                .into_iter()
                .map(|r| r.into_iter().map(|(x, y)| (x - p, y - p)).collect())
                .collect();
            let protections: Vec<u32> = (0..6).map(|i| protection(p + i * PAGE)).collect();
            let left = [
                a.any_changed(p, p + 4 * PAGE),
                a.changed((p + 3 * PAGE) / PAGE),
                b.any_changed(p + 2 * PAGE, p + 6 * PAGE),
            ];
            drop((a, b, quiet));
            free(p);
            (runs, protections, left)
        };
        let (one_by_one, together) = (outcome(false), outcome(true));
        assert_eq!(together, one_by_one);
        assert_eq!(
            together.0[0],
            [(PAGE, 3 * PAGE + 100)],
            "pages 1, 2 and part of 3"
        );
        assert!(
            together.0[2].is_empty() && together.2[1],
            "nothing for the quiet one; a's page 3 stays changed"
        );
    }

    /// Every way a page is marked changed reaches the check, also on a
    /// tracker with no changed page left (where the check skips its lock):
    /// a kernel write, a remap, and a page taken by copy-back then written.
    #[test]
    fn a_quiet_tracker_sees_every_kind_of_write() {
        let p = pool(4);
        let t = track(p, 4 * PAGE, true).expect("tracked");
        let all = (p, p + 4 * PAGE);
        let quiet = |t: &Tracked| {
            t.take(all.0, all.1);
            assert!(!t.any_changed(all.0, all.1), "nothing changed after a take");
        };
        quiet(&t);
        drop(kernel_will_write(p + PAGE + 3, 10));
        assert!(t.any_changed(p + PAGE, p + 2 * PAGE), "a kernel write");
        quiet(&t);
        title_memory_remapped(p + 2 * PAGE, PAGE);
        assert!(t.any_changed(p + 2 * PAGE, p + 3 * PAGE), "a remap");
        quiet(&t);
        // Copy-back made page 3 equal to title memory: taken, then written.
        let page = (p + 3 * PAGE) / PAGE;
        drop(gpu_writing(p + 3 * PAGE, 8));
        t.taken(&[page]);
        assert!(!t.any_changed(all.0, all.1), "taken by copy-back");
        // SAFETY: our pool, guarded since it was taken.
        unsafe { ((p + 3 * PAGE + 8) as *mut u8).write_volatile(1) };
        assert!(
            t.any_changed(p + 3 * PAGE, p + 4 * PAGE),
            "a title write after copy-back"
        );
        drop(t);
        free(p);
    }

    /// A title write while a copy-back's put held the page open lands with
    /// no fault: the take after the put would leave it out of the copy for
    /// good. The read back after the take finds it and marks the page; a
    /// page holding what was put stays taken.
    #[test]
    fn a_title_write_during_a_copy_back_put_marks_the_page() {
        let p = pool(2);
        let t = track(p, 2 * PAGE, true).expect("tracked");
        t.take(p, p + 2 * PAGE);
        let mut expect = vec![0u8; 2 * PAGE];
        // SAFETY: our pool, read while guarded.
        unsafe { std::ptr::copy_nonoverlapping(p as *const u8, expect.as_mut_ptr(), 2 * PAGE) };
        {
            let _put = gpu_writing(p, 2 * PAGE);
            expect[16] ^= 0x5a;
            expect[PAGE + 16] ^= 0x5a;
            // SAFETY: our pool, open for the put.
            unsafe {
                ((p + 16) as *mut u8).write_volatile(expect[16]);
                ((p + PAGE + 16) as *mut u8).write_volatile(expect[PAGE + 16]);
                // The title's write meanwhile, on the second page alone.
                ((p + PAGE + 40) as *mut u8).write_volatile(0xa5 ^ expect[PAGE + 40]);
            }
        }
        t.taken(&[p / PAGE, p / PAGE + 1]);
        assert!(!t.any_changed(p, p + 2 * PAGE), "taken after the put");
        assert_eq!(written_while_open(p, &expect), 1);
        assert!(!t.any_changed(p, p + PAGE), "the page holding the put stays taken");
        assert!(t.any_changed(p + PAGE, p + 2 * PAGE), "the title's write while open");
        drop(t);
        free(p);
    }

    /// Plain committed memory (the C heap) is not tracked; reserved memory
    /// is, reads as taken, and changes when the runtime maps it.
    #[test]
    fn heap_memory_is_not_tracked_and_placeholders_wait_for_mappings() {
        let plain = vec![0u8; 2 * PAGE];
        assert!(track(plain.as_ptr() as usize, plain.len(), true).is_none());
        // SAFETY: a reservation of ours, freed below.
        let r = unsafe { VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE, PAGE_READWRITE) }
            as usize;
        assert_ne!(r, 0);
        let t = track(r, 2 * PAGE, true).expect("reserved memory is tracked");
        assert_eq!(t.take(r, r + 2 * PAGE).len(), 1, "copied once (as zeros)");
        assert!(t.take(r, r + 2 * PAGE).is_empty());
        title_memory_remapped(r, PAGE);
        assert_eq!(t.take(r, r + 2 * PAGE), [(r, r + PAGE)]);
        drop(t);
        // SAFETY: our reservation.
        unsafe { VirtualFree(r as *mut _, 0, MEM_RELEASE) };
    }

    fn protection(at: usize) -> u32 {
        use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        assert_ne!(
            // SAFETY: a valid out pointer of the right size.
            unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) },
            0
        );
        info.Protect
    }

    /// Plain committed memory in a tracked range (a loose copy's window
    /// over the C heap, which commits its reserved pages later) is never
    /// guarded: copied every time, writable without our handler.
    #[test]
    fn plain_memory_in_a_tracked_range_is_never_guarded() {
        use windows_sys::Win32::System::Memory::PAGE_READONLY;
        // SAFETY: a reservation of ours (tracked, as a placeholder); its
        // second page committed as plain private memory once tracked.
        let r = unsafe { VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE, PAGE_READWRITE) }
            as usize;
        assert_ne!(r, 0);
        let t = track(r, 2 * PAGE, true).expect("a reservation is tracked");
        // SAFETY: inside our reservation.
        let plain =
            unsafe { VirtualAlloc((r + PAGE) as *const _, PAGE, MEM_COMMIT, PAGE_READWRITE) }
                as usize;
        assert_eq!(plain, r + PAGE);
        assert_eq!(
            t.take(r, r + 2 * PAGE),
            [(r, r + 2 * PAGE)],
            "all of it at first"
        );
        assert_eq!(
            t.take(r, r + 2 * PAGE),
            [(r + PAGE, r + 2 * PAGE)],
            "the plain page every time"
        );
        assert_ne!(protection(plain), PAGE_READONLY, "not guarded by a take");
        t.taken(&[r / PAGE + 1]);
        assert_ne!(
            protection(plain),
            PAGE_READONLY,
            "not guarded by a copy-back"
        );
        assert!(t.changed(r / PAGE + 1));
        drop(t);
        // SAFETY: our reservation.
        unsafe { VirtualFree(r as *mut _, 0, MEM_RELEASE) };
    }

    /// A run of pages from a write-watched pool into plain memory next to
    /// it: the pool's page is guarded, the plain one is not.
    #[test]
    fn a_run_from_a_pool_into_plain_memory_guards_only_the_pool() {
        use windows_sys::Win32::System::Memory::PAGE_READONLY;
        // Two pages of address space, then a pool and plain memory in them.
        let r = pool(2);
        free(r);
        // SAFETY: fresh allocations where we just freed ours (another
        // thread may take the space first: then there is nothing to test).
        let (p, plain) = unsafe {
            let p = VirtualAlloc(
                r as *const _,
                PAGE,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            ) as usize;
            let plain = VirtualAlloc(
                (r + PAGE) as *const _,
                PAGE,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            ) as usize;
            (p, plain)
        };
        if p == r && plain == r + PAGE {
            let t = track(r, 2 * PAGE, true).expect("pool memory is tracked");
            assert_eq!(t.take(r, r + 2 * PAGE), [(r, r + 2 * PAGE)]);
            assert_eq!(protection(r), PAGE_READONLY, "the pool's page guarded");
            assert_ne!(protection(plain), PAGE_READONLY, "the plain page not");
            assert_eq!(t.take(r, r + 2 * PAGE), [(r + PAGE, r + 2 * PAGE)]);
            drop(t);
        }
        for a in [p, plain].into_iter().filter(|&a| a != 0) {
            free(a);
        }
    }

    /// A kernel read into a guarded view block fails; opened first, it
    /// lands and the block counts as changed.
    #[test]
    fn kernel_reads_into_guarded_blocks_after_opening() {
        use std::io::{Read, Seek, Write};
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile,
        };
        // SAFETY: a pagefile section of two blocks, mapped read-write.
        let view = unsafe {
            let section = CreateFileMappingW(
                -1isize as _,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                (2 * PAGE) as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 2 * PAGE).Value as usize
        };
        assert_ne!(view, 0);
        assert!(
            track(view, 2 * PAGE, false).is_none(),
            "views only where asked"
        );
        let t = track(view, 2 * PAGE, true).expect("views are tracked");
        assert_eq!(t.take(view, view + 2 * PAGE), [(view, view + 2 * PAGE)]); // now read-only
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"from the disk").unwrap();
        // `ReadFile` inside: the kernel writes the view.
        let read = |file: &mut std::fs::File| {
            file.rewind().unwrap();
            // SAFETY: 13 bytes of our view, nothing else refers to them.
            let into = unsafe { std::slice::from_raw_parts_mut((view + 100) as *mut u8, 13) };
            file.read(into).is_ok_and(|n| n == 13)
        };
        assert!(
            !read(&mut file),
            "the kernel does not fault into our handler"
        );
        let write = writing(view + 100, 13);
        // A tracker taking the page meanwhile leaves it open.
        assert_eq!(t.take(view, view + 2 * PAGE), [(view, view + PAGE)]);
        assert!(read(&mut file));
        drop(write);
        assert_eq!(
            // SAFETY: the bytes just read.
            unsafe { std::slice::from_raw_parts((view + 100) as *const u8, 13) },
            b"from the disk"
        );
        assert_eq!(t.take(view, view + 2 * PAGE), [(view, view + PAGE)]);
        drop(t);
        // SAFETY: our view.
        unsafe {
            UnmapViewOfFile(
                windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: view as *mut _,
                },
            )
        };
    }

    /// `pages` pages of a fresh pagefile section mapped twice (as the
    /// title's pool view and tiled heap show the same physical pages),
    /// reported as the runtime does when it maps them.
    pub(crate) fn twin_views(pages: usize) -> (usize, usize) {
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile,
        };
        let len = pages * PAGE;
        // SAFETY: a pagefile section mapped read-write twice; the test
        // keeps both views.
        let (a, b) = unsafe {
            let section = CreateFileMappingW(
                -1isize as _,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                len as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            (
                MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize,
                MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize,
            )
        };
        assert!(a != 0 && b != 0);
        for k in (0..len).step_by(PAGE) {
            title_memory_aliased(b + k, &[a + k]);
        }
        (a, b)
    }

    /// A write through another mapping of the same pages marks the tracker
    /// (the guard there faults, the runtime says where else it is mapped);
    /// so does a write the runtime reports at the other mapping.
    #[test]
    fn writes_through_another_mapping_mark_the_tracker() {
        let (a, b) = twin_views(2);
        let t = track(a, 2 * PAGE, true).expect("views are tracked");
        assert_eq!(t.take(a, a + 2 * PAGE), [(a, a + 2 * PAGE)]);
        // SAFETY: the second view of the pages, guarded by the take.
        unsafe { ((b + PAGE + 4) as *mut u32).write_volatile(7) };
        assert_eq!(t.take(a, a + 2 * PAGE), [(a + PAGE, a + 2 * PAGE)]);
        // SAFETY: the tracked view, which shows the write.
        assert_eq!(unsafe { ((a + PAGE + 4) as *const u32).read_volatile() }, 7);
        drop(writing(b, 8));
        assert_eq!(t.take(a, a + 2 * PAGE), [(a, a + PAGE)]);
        assert!(t.take(a, a + 2 * PAGE).is_empty());
        // A third mapping made later starts guarded, so its writes count.
        let (c, _) = twin_views(1);
        title_memory_aliased(c, &[a]);
        // SAFETY: a view of ours (another section: only the tracking
        // takes it for `a`'s pages here).
        unsafe { (c as *mut u32).write_volatile(1) };
        assert_eq!(t.take(a, a + 2 * PAGE), [(a, a + PAGE)]);
    }

    /// A write or mapping that runs past the end of the address space (a
    /// title's `fread` with a huge count) covers up to the end: the sum must
    /// not overflow. Up there no test has guarded blocks.
    #[test]
    fn ranges_past_the_address_space_end_do_not_overflow() {
        let top = usize::MAX - 16;
        drop(writing(top, PAGE));
        title_memory_remapped(top, usize::MAX);
    }
}
