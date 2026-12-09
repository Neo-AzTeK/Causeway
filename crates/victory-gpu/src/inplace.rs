//! Title memory the GPU uses where it is, without a host copy
//! (`ID3D12Device3::OpenExistingHeapFromAddress` and the sized
//! `ID3D12Device13` form; idea from xcl-dev/xcl, our own code). Host copies
//! of buffers live in system memory (`crate::shadow`), so the GPU reads such
//! memory at the same cost; what goes away is the refresh, the snapshot and
//! the copy-back.
//!
//! An open heap pins its pages: Windows then refuses to free or unmap them
//! (the probes below). Only views the runtime maps are opened, since it
//! tells us before it unmaps one (`crate::watch::title_memory_remapped`),
//! and the copies over it are let go first ([`crate::shadow`]). Pools the
//! title frees itself stay copied, unless `VICTORY_IN_PLACE_POOLS=1`,
//! whose releases wait for their copies to go ([`release`]).

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface;

use crate::caps::ExistingHeaps;

/// One region of the address space, as `VirtualQuery` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Region {
    pub(crate) start: u64,
    pub(crate) len: u64,
    pub(crate) allocation: u64,
    pub(crate) committed: bool,
    /// A view of a section (`MEM_MAPPED`).
    pub(crate) mapped: bool,
}

/// The window `(start, len)` a heap is opened over for title memory at
/// `[at, at + n)`: the whole section view holding it, when it is committed
/// throughout (the runtime commits a view whole when it maps it), so that
/// one heap serves every buffer in it. `regions` are the view's, in order
/// from its start. None where `[at, at + n)` leaves the view or the device
/// opens no existing memory.
pub(crate) fn window(form: ExistingHeaps, at: u64, n: u64, regions: &[Region]) -> Option<(u64, u64)> {
    window_of(form, at, n, regions, true)
}

/// [`window`] for a pool of the runtime's (`VICTORY_IN_PLACE_POOLS`): the
/// whole private allocation holding `[at, at + n)`, committed throughout
/// and at most [`RUN_LIMIT`] long.
pub(crate) fn pool_window(form: ExistingHeaps, at: u64, n: u64, regions: &[Region]) -> Option<(u64, u64)> {
    window_of(form, at, n, regions, false).filter(|&(_, len)| len <= RUN_LIMIT)
}

/// The allocation in `regions` as one window, if all of it is committed
/// and mapped from a section (`mapped`) or private (not).
fn window_of(form: ExistingHeaps, at: u64, n: u64, regions: &[Region], mapped: bool) -> Option<(u64, u64)> {
    let end = at.checked_add(n.max(1))?;
    let first = regions.first()?;
    if form == ExistingHeaps::None || first.start != first.allocation {
        return None;
    }
    let mut covered = first.start;
    for r in regions {
        if r.start != covered || r.allocation != first.allocation || !r.committed || r.mapped != mapped {
            return None;
        }
        covered = r.start + r.len;
    }
    (first.start <= at && end <= covered).then_some((first.start, covered - first.start))
}

/// The regions of the allocation holding `at`, from its start.
fn regions(at: u64) -> Vec<Region> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let query = |at: u64| {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: a query of our own address space into a local.
        let got = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        (got != 0 && info.RegionSize != 0).then_some(Region {
            start: info.BaseAddress as u64,
            len: info.RegionSize as u64,
            allocation: info.AllocationBase as u64,
            committed: info.State == MEM_COMMIT,
            mapped: info.Type == MEM_MAPPED,
        })
    };
    let Some(allocation) = query(at).map(|r| r.allocation).filter(|&a| a != 0) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut next = allocation;
    while let Some(r) = query(next).filter(|r| r.allocation == allocation) {
        out.push(r);
        next = r.start + r.len;
    }
    out
}

/// Opened title memory: a buffer placed in a heap, showing title addresses
/// `[start, start + len)`.
pub(crate) struct Opened {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) heap: ID3D12Heap,
    pub(crate) start: u64,
    pub(crate) len: u64,
    /// Whether the heap pins the title's view (opened from its address):
    /// Windows then refuses the title's unmap while the heap lives. A
    /// section opened whole pins only a view of our own, no title address.
    pub(crate) pins: bool,
    /// Where the buffer's first byte lies, when it is placed in a section
    /// opened whole: the section (the runtime's id for it) and the offset.
    pub(crate) place: Option<(usize, u64)>,
}

/// Whether title views are opened by address: `VICTORY_IN_PLACE=1`. Off by
/// default: in a world run the title unmapped views whose copies lists or
/// slots still held, Windows refused, and the title crashed.
fn wanted() -> bool {
    static WANTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WANTED.get_or_init(|| std::env::var("VICTORY_IN_PLACE").is_ok_and(|v| v == "1"))
}

/// Whether the runtime's write-watched pools, memory the title's CPU
/// writes, are opened by address: `VICTORY_IN_PLACE_POOLS=1`. Off by
/// default until a run shows it safe. Unlike views, the title only frees a
/// pool, never maps other memory at its addresses, so the release Windows
/// refuses while a heap pins it waits until the copies over it are gone
/// ([`release`]).
fn pools_wanted() -> bool {
    #[cfg(test)]
    if POOLS.get() {
        return true;
    }
    static WANTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WANTED.get_or_init(|| std::env::var("VICTORY_IN_PLACE_POOLS").is_ok_and(|v| v == "1"))
}

/// Pools whose heap the device refused, by start: copied, not asked again.
static REFUSED_POOLS: std::sync::Mutex<std::collections::BTreeSet<u64>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Pool releases Windows refused while a heap pinned them, by start: done
/// once their in-place copies are gone ([`retry_releases`]).
static HELD_RELEASES: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

/// The title frees the pool reservation at `at` (`XMemFreeDefault`): the
/// copies the GPU uses in place over it go first, then it is released;
/// held if a list or slot still holds its heap, and released later.
pub fn release(at: usize) {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    crate::watch::title_memory_freed(at);
    if let Some(end) = regions(at as u64).last().map(|r| r.start + r.len) {
        crate::shadow::let_go(at as u64, end.saturating_sub(at as u64));
    }
    REFUSED_POOLS.lock().unwrap_or_else(|e| e.into_inner()).remove(&(at as u64));
    // SAFETY: the title's own reservation, which it gives up.
    if unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) } == 0 {
        tracing::info!(at = format_args!("{at:#x}"), "pool release held while its heap is in use");
        HELD_RELEASES.lock().unwrap_or_else(|e| e.into_inner()).push(at as u64);
    }
}

/// Releases held pools whose heaps have gone since (after a submission
/// completed: lists that held them may have been reset).
pub(crate) fn retry_releases() {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    let mut held = HELD_RELEASES.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: reservations the title gave up, released once.
    held.retain(|&at| unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) } == 0);
}

/// Pool releases still held (tests).
#[cfg(test)]
pub(crate) fn held_releases() -> usize {
    HELD_RELEASES.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Whether the physical-page sections title memory is mapped from are
/// opened whole, so the GPU uses that memory in place: on unless
/// `VICTORY_IN_PLACE=0`.
fn sections_wanted() -> bool {
    static WANTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WANTED.get_or_init(|| std::env::var("VICTORY_IN_PLACE").map_or(true, |v| v != "0"))
}

/// A section the runtime maps title memory from: our own handle to it, its
/// size, and its heap once asked for (`Some(None)`: the device refused),
/// opened over a view of the whole section we map (`view`, 0 for none),
/// and a buffer over all of it once page tables asked for one ([`shown`];
/// `Some(None)`: refused). Kept for the process's life: the heap holds the
/// section's memory, and a list may still use it after the title frees its
/// pages.
struct Section {
    handle: windows::Win32::Foundation::HANDLE,
    size: u64,
    heap: Option<Option<ID3D12Heap>>,
    view: usize,
    whole: Option<Option<ID3D12Resource>>,
}

/// A title view of a section: its length and its offset in the section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SectionView {
    len: u64,
    section: usize,
    offset: u64,
}

#[derive(Default)]
struct Sections {
    /// Title views by address.
    views: std::collections::BTreeMap<u64, SectionView>,
    /// Sections by the runtime's identity for them.
    sections: std::collections::HashMap<usize, Section>,
    /// Bumped whenever `views` changes: [`shown`] made for a generation
    /// holds until the next.
    generation: u64,
}

// SAFETY: a handle and a COM heap (agile), used under the lock.
unsafe impl Send for Sections {}

static SECTIONS: std::sync::LazyLock<std::sync::Mutex<Sections>> = std::sync::LazyLock::new(Default::default);

fn sections() -> std::sync::MutexGuard<'static, Sections> {
    SECTIONS.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(feature = "diagnostics")]
pub(crate) mod history;

/// Diagnostics, for the crash report: the section page title address `at`
/// shows, the pages it showed before, where else they were mapped and the
/// in-place buffers placed over them ([`history`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn physical(at: u64) -> Option<String> {
    let now = SECTIONS.try_lock().ok().map(|s| shown_now(&s.views, at));
    history::note(at, now, PAGE)
}

/// Diagnostics: the section view the runtime mapped holding `at` (title
/// start, bytes, section, offset in it), if any.
#[cfg(feature = "diagnostics")]
pub(crate) fn view_at(at: u64) -> Option<(u64, u64, usize, u64)> {
    let s = SECTIONS.try_lock().ok()?;
    let (&base, v) = s.views.range(..=at).next_back().filter(|(b, v)| at < **b + v.len)?;
    Some((base, v.len, v.section, v.offset))
}

/// Diagnostics: whether the section page title address `at` shows is also
/// shown at another title address now (a CPU object there sees what GPU
/// work writes here).
#[cfg(feature = "diagnostics")]
pub(crate) fn shown_elsewhere(at: u64) -> bool {
    let Ok(s) = SECTIONS.try_lock() else { return false };
    let Some((section, offset)) = shown_now(&s.views, at) else { return false };
    let page = at / PAGE * PAGE;
    s.views.iter().any(|(&base, v)| {
        v.section == section && (v.offset..v.offset + v.len).contains(&offset) && base + (offset - v.offset) != page
    })
}

/// Whether title address `at` shows a page of a section now (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn in_section(at: u64) -> bool {
    shown_now(&sections().views, at).is_some()
}

/// The runtime mapped `[at, at + len)` of title memory from `offset` of a
/// section of `size` bytes (`handle`, which it may close later; `section`
/// names it, never reused for another in the process: the registry keeps a
/// section, its handle and heap, for the process's life, so a handle value,
/// which the system gives out again once closed, is no name). Called after
/// the mapping.
pub fn title_memory_section(at: usize, len: usize, section: usize, handle: isize, size: u64, offset: u64) {
    if !sections_wanted() || len == 0 {
        return;
    }
    let mut s = sections();
    if let std::collections::hash_map::Entry::Vacant(entry) = s.sections.entry(section) {
        use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut own = HANDLE::default();
        // SAFETY: duplicates a live handle of this process into a local.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                HANDLE(handle as *mut _),
                GetCurrentProcess(),
                &mut own,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok.is_err() {
            return;
        }
        entry.insert(Section { handle: own, size, heap: None, view: 0, whole: None });
    }
    let own = s.sections.get(&section).map_or(0, |x| x.handle.0 as isize);
    s.views.insert(at as u64, SectionView { len: len as u64, section, offset });
    s.generation += 1;
    own_views().insert(at as u64, (len as u64, own, offset));
    drop(s);
    // Page tables name every page a section shows, where they do ([`shown`]).
    if crate::memory::shows_sections() {
        crate::shadow::changed(crate::shadow::Why::Section);
    }
    #[cfg(feature = "diagnostics")]
    history::mapped(at as u64, len as u64, section, offset);
}

/// Whether a section view the runtime mapped ([`title_memory_section`],
/// with in-place sections on) holds title address `at` now.
pub fn title_memory_section_holds(at: usize) -> bool {
    shown_now(&sections().views, at as u64).is_some()
}

/// The title's section views by address, each with our own handle to its
/// section and its offset there: [`write_beside`] writes their pages
/// through a view of ours. A lock of its own taken last: nothing else is
/// taken while it is held, so it serves under the guard lock
/// (`crate::watch`), which [`lend`] takes while holding [`SECTIONS`].
#[allow(clippy::type_complexity)]
static OWN_VIEWS: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeMap<u64, (u64, isize, u64)>>> =
    std::sync::LazyLock::new(Default::default);

fn own_views() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<u64, (u64, isize, u64)>> {
    OWN_VIEWS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hands `write` the 64 KiB section page title page `at` shows, through a
/// view of ours, while the title's own page keeps its protection: a disk
/// load's bytes go in before any title thread can touch the page
/// (`crate::watch`'s fills). False, with `write` not called, where no
/// section view the runtime mapped holds `at` or ours cannot be mapped.
/// shortcut: only section views the runtime told us of
/// ([`title_memory_section`], with in-place sections on); other memory is
/// opened first and filled then.
pub(crate) fn write_beside(at: usize, write: impl FnOnce(&mut [u8])) -> bool {
    use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
    // `VICTORY_FILL_BESIDE=0`: every fill opens the page first, as before.
    static WANTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*WANTED.get_or_init(|| std::env::var("VICTORY_FILL_BESIDE").map_or(true, |v| v != "0")) {
        return false;
    }
    let at = at as u64 / PAGE * PAGE;
    let found = own_views()
        .range(..=at)
        .next_back()
        .filter(|(base, (len, handle, _))| at < **base + len && *handle != 0)
        .map(|(base, &(_, handle, offset))| (handle, offset + (at - base)));
    let Some((handle, offset)) = found else {
        return false;
    };
    let len = PAGE as usize;
    // SAFETY: our own handle to a live section (kept for the process's
    // life); `offset` is a multiple of 64 KiB, the system's granularity.
    let view = unsafe { map_beyond_title(handle as _, offset, len) };
    if view.is_null() {
        return false;
    }
    // SAFETY: the page of our new view, committed where the title's view
    // of it is; nothing else uses this view.
    write(unsafe { std::slice::from_raw_parts_mut(view.cast::<u8>(), len) });
    // SAFETY: the view just mapped.
    unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view }) };
    true
}

/// The runtime unmaps or remaps `[at, at + len)`: the section views there
/// go (buffers already placed keep their section's memory).
pub(crate) fn forget(at: u64, len: u64) {
    let mut s = sections();
    if s.views.is_empty() {
        return;
    }
    let end = at.saturating_add(len);
    let first = s.views.range(..=at).next_back().filter(|(b, v)| **b + v.len > at).map(|(b, _)| *b);
    let hit: Vec<u64> = first.into_iter().chain(s.views.range(at.saturating_add(1)..end).map(|(b, _)| *b)).collect();
    let mut own = own_views();
    let gone = !hit.is_empty();
    for b in hit {
        s.views.remove(&b);
        own.remove(&b);
    }
    if gone {
        s.generation += 1;
    }
    drop(own);
    drop(s);
    if gone && crate::memory::shows_sections() {
        crate::shadow::changed(crate::shadow::Why::Forgotten);
    }
}

/// Title memory shown from sections, for page tables (`crate::memory`):
/// the GPU reaches every page of a section view the runtime mapped at its
/// place in the section, as the console GPU reaches physical pages through
/// its page table, so a shader's first read of such memory is the title's
/// bytes, not a miss (problem `memory-misses`).
#[derive(Default)]
pub(crate) struct Shown {
    /// Per section the device opens: its identity, a buffer over all of it,
    /// its size.
    pub(crate) sections: Vec<(usize, ID3D12Resource, u64)>,
    /// Each title view of those sections: title start, bytes, index in
    /// `sections`, offset in the section.
    pub(crate) views: Vec<(u64, u64, usize, u64)>,
}

/// Diagnostics: the 64 KiB page at `offset` of section `id`, read through
/// our own view of it (no title guard on it); none where we have no view.
#[cfg(feature = "diagnostics")]
pub(crate) fn section_page(id: usize, offset: u64) -> Option<Vec<u8>> {
    let view = SECTIONS.try_lock().ok()?.sections.get(&id).filter(|s| s.view != 0 && offset + PAGE <= s.size)?.view;
    // SAFETY: our view of the whole section, kept for the process's life.
    Some(unsafe { std::slice::from_raw_parts((view as u64 + offset) as *const u8, PAGE as usize) }.to_vec())
}

/// For tests: where our own view of section `id` is (0 for none).
#[cfg(test)]
pub(crate) fn own_view_of(id: usize) -> usize {
    sections().sections.get(&id).map_or(0, |s| s.view)
}

/// What [`Shown`] names now; empty where the device opens no sections.
/// Made again only once the views changed: a world frame's page tables are
/// rewritten twice over a hundred thousand views, mostly unchanged since.
pub(crate) fn shown() -> std::sync::Arc<Shown> {
    static LAST: std::sync::Mutex<Option<(u64, std::sync::Arc<Shown>)>> = std::sync::Mutex::new(None);
    let mut out = Shown::default();
    let Some(host) = crate::host::host() else { return out.into() };
    if !sections_wanted() || host.caps.existing_heaps == ExistingHeaps::None {
        return out.into();
    }
    let Ok(device3) = host.device.cast::<ID3D12Device3>() else { return out.into() };
    let mut guard = sections();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((generation, shown)) = &*last
        && *generation == guard.generation
    {
        return shown.clone();
    }
    let generation = guard.generation;
    let Sections { views, sections, .. } = &mut *guard;
    let mut index: std::collections::HashMap<usize, Option<usize>> = std::collections::HashMap::new();
    for (&at, v) in views.iter() {
        let k = *index.entry(v.section).or_insert_with(|| {
            let s = sections.get_mut(&v.section)?;
            if s.whole.is_none() {
                // A buffer no longer than in-place copies get, which every
                // device takes; a longer section is not shown.
                let whole = (s.size <= RUN_LIMIT)
                    .then(|| section_heap(&device3, s).and_then(|heap| placed(&host.device, &heap, 0, s.size)))
                    .flatten();
                if let Some(b) = &whole {
                    crate::host::name(b, || format!("title memory section of {:#x} bytes", s.size));
                }
                s.whole = Some(whole);
            }
            let whole = s.whole.clone().flatten()?;
            out.sections.push((v.section, whole, s.size));
            Some(out.sections.len() - 1)
        });
        if let Some(k) = k {
            out.views.push((at, v.len, k, v.offset));
        }
    }
    let out = std::sync::Arc::new(out);
    *last = Some((generation, out.clone()));
    out
}

/// Largest run of title memory one placed buffer shows: buffers stay well
/// under every device's size limit, and finding a run walks its views.
const RUN_LIMIT: u64 = 1 << 30;

/// The run of title memory around `[at, at + n)` mapped from consecutive
/// offsets of one section: `(start, len, section, offset)`. None where the
/// range is not mapped that way throughout.
fn run(views: &std::collections::BTreeMap<u64, SectionView>, at: u64, n: u64) -> Option<(u64, u64, usize, u64)> {
    let end_wanted = at.checked_add(n.max(1))?;
    let (&base, v) = views.range(..=at).next_back().filter(|(b, v)| at < **b + v.len)?;
    let (section, mut start, mut offset, mut end) = (v.section, base, v.offset, base + v.len);
    while end - start < RUN_LIMIT {
        let Some((&b, p)) = views.range(..start).next_back() else { break };
        if b + p.len != start || p.section != section || p.offset + p.len != offset {
            break;
        }
        (start, offset) = (b, p.offset);
    }
    while end < end_wanted || end - start < RUN_LIMIT {
        let Some(next) = views.get(&end) else { break };
        if next.section != section || next.offset != offset + (end - start) {
            break;
        }
        end += next.len;
    }
    (end >= end_wanted).then_some((start, end - start, section, offset))
}

/// The heap of section `id`, opened on first use. Devices open committed
/// sections under 4 GiB, by handle and by address alike (probe
/// `sections_the_device_opens`); the runtime
/// makes physical-page sections so where the host can commit them.
///
/// Opened by address over a view of the whole section that we map and keep,
/// not by the section's handle (`OpenExistingHeapFromFileMapping`): a
/// driver was seen to keep a section opened by handle charged to system
/// commit after the process ended, heap released or not, until the machine
/// restarts; a view opened by address left nothing (probe
/// `section_commit_after_exit`). The heap pins our view, never a title one.
fn section_heap(device: &ID3D12Device3, s: &mut Section) -> Option<ID3D12Heap> {
    if let Some(heap) = &s.heap {
        return heap.clone();
    }
    let heap = section_view_heap(device, s);
    let heap = match heap {
        Ok(heap) => {
            tracing::info!(size = s.size, "title memory section opened for the GPU in place");
            Some(heap)
        }
        Err(e) => {
            refused(&e, 0, s.size);
            None
        }
    };
    s.heap = Some(heap.clone());
    heap
}

/// Where our own views of title sections go: at or above 2^40, past every
/// address the title's GPU reaches through page tables (`crate::memory`)
/// and its 40-bit pointers. A view of ours placed among the title's
/// addresses is memory the console does not have there: shaders reaching
/// such an address (unmapped on the console: reads zero, writes dropped)
/// got an in-place copy over it and wrote onto pages the title shows
/// elsewhere as CPU objects (problem `memory-misses`).
const OWN_VIEWS_FROM: u64 = 1 << 40;

/// Maps `len` bytes of section `handle` from `offset` read-write into a
/// view of ours at or above [`OWN_VIEWS_FROM`]; null where it cannot.
///
/// # Safety
/// `handle` is a live section handle; `offset` a multiple of 64 KiB.
unsafe fn map_beyond_title(handle: windows_sys::Win32::Foundation::HANDLE, offset: u64, len: usize) -> *mut core::ffi::c_void {
    use windows_sys::Win32::System::Memory::{
        MEM_ADDRESS_REQUIREMENTS, MEM_EXTENDED_PARAMETER, MapViewOfFile3, MemExtendedParameterAddressRequirements, PAGE_READWRITE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: OWN_VIEWS_FROM as *mut _,
        HighestEndingAddress: std::ptr::null_mut(),
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: as the caller promises; the parameter points at
    // `requirements`, which outlives the call.
    unsafe { MapViewOfFile3(handle, GetCurrentProcess(), std::ptr::null(), offset, len, 0, PAGE_READWRITE, &mut parameter, 1) }.Value
}

/// Maps section `s` whole into a view of ours (kept, recorded in `s.view`)
/// and opens the heap over it; a view not committed throughout is refused.
fn section_view_heap(device: &ID3D12Device3, s: &mut Section) -> windows::core::Result<ID3D12Heap> {
    use windows::Win32::Foundation::E_INVALIDARG;
    use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
    let len = usize::try_from(s.size).map_err(|_| windows::core::Error::from(E_INVALIDARG))?;
    // SAFETY: maps our own handle to a live section, whole.
    let view = unsafe { map_beyond_title(s.handle.0 as _, 0, len) } as usize;
    if view == 0 {
        return Err(windows::core::Error::from_thread());
    }
    let unmap = || {
        // SAFETY: our view, which nothing else uses.
        unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut _ }) };
    };
    if window(ExistingHeaps::Whole, view as u64, s.size, &regions(view as u64)) != Some((view as u64, s.size)) {
        unmap();
        return Err(windows::core::Error::new(E_INVALIDARG, "section not committed throughout"));
    }
    // SAFETY: the start of our committed view, kept for the process's life.
    match unsafe { device.OpenExistingHeapFromAddress(view as *const _) } {
        Ok(heap) => {
            s.view = view;
            Ok(heap)
        }
        Err(e) => {
            unmap();
            Err(e)
        }
    }
}

/// Title memory around `[at, at + n)` used in place from its section: a
/// buffer placed at the run's offset in the section's heap.
fn open_section(device: &ID3D12Device, at: u64, n: u64) -> Option<Opened> {
    if !sections_wanted() {
        return None;
    }
    let device3 = device.cast::<ID3D12Device3>().ok()?;
    let mut s = sections();
    let (start, len, id, offset) = run(&s.views, at, n)?;
    let heap = section_heap(&device3, s.sections.get_mut(&id)?)?;
    drop(s);
    let buffer = placed(device, &heap, offset, len)?;
    Some(Opened { buffer, heap, start, len, pins: false, place: Some((id, offset)) })
}

/// The section page title address `at` shows now: the section and the
/// offset of the 64 KiB page holding `at`. None where no section view the
/// runtime mapped holds it.
fn shown_now(views: &std::collections::BTreeMap<u64, SectionView>, at: u64) -> Option<(usize, u64)> {
    let (&base, v) = views.range(..=at).next_back().filter(|(b, v)| at < **b + v.len)?;
    Some((v.section, v.offset + (at - base) / PAGE * PAGE))
}

/// Where address `at` (a page's start) shows the section page `own`, the
/// first page past the view showing it: a view and a buffer placed in a
/// section both advance a page a page, so every page of the view from `at`
/// on shows the buffer's own page too. None where `at` shows another page,
/// or no view is known there.
fn shows_itself_until(views: &std::collections::BTreeMap<u64, SectionView>, at: u64, own: (usize, u64)) -> Option<u64> {
    let (&base, v) = views.range(..=at).next_back().filter(|(b, v)| at < **b + v.len)?;
    ((v.section, v.offset + (at - base) / PAGE * PAGE) == own).then(|| (base + v.len).div_ceil(PAGE) * PAGE)
}

/// The 64 KiB unit of sections, title views and remaps (the runtime's
/// physical page).
const PAGE: u64 = crate::watch::PAGE as u64;

/// One page a submitted list reaches through an in-place buffer whose title
/// address shows another page since the list was recorded: for the run,
/// the buffer's page (`old`, in our view of its section) holds what the
/// address shows (`put`), and its own bytes (`saved`) wait aside.
struct Lent {
    at: u64,
    old: *mut u8,
    saved: Vec<u8>,
    put: Vec<u8>,
}

/// What [`lend`] did, undone by [`Lending::give_back`] once the GPU is done.
#[derive(Default)]
pub(crate) struct Lending {
    pages: Vec<Lent>,
    kept: Vec<Kept>,
}

/// One page a submitted list reaches through an in-place buffer whose title
/// address (`at`) is unmapped now: the console's GPU faults there, ours
/// reaches the buffer's old page (`old`), which other title addresses may
/// show now (`shown`). What the GPU changes in the ranges the list uses
/// there (`within`, offsets in the page) gets its bytes (`saved`) back.
struct Kept {
    at: u64,
    old: *mut u8,
    saved: Vec<u8>,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    shown: Vec<u64>,
    within: Vec<(usize, usize)>,
}

/// What reaches one old page in [`lend`]: the title page whose buffer holds
/// it, its section and offset, whether a view is known at the page, and the
/// ranges every holder uses in it (offsets in the page).
struct Reach {
    page: u64,
    section: usize,
    offset: u64,
    known: bool,
    within: Vec<(usize, usize)>,
}

/// A page [`lend`] looks at: the page, its old page in our view, whether a
/// view is known at the page, the title addresses that show the old page
/// now, and the ranges the lists use in it (offsets in the page).
type Wanted = (u64, usize, bool, Vec<u64>, Vec<(usize, usize)>);

/// Before a submission runs, for the in-place buffers its lists hold and the
/// ranges they use there (`uses`): the console's GPU reads a title address
/// through the page tables when it runs, so a list recorded before the title
/// remapped an address sees the new page. Ours hold a buffer placed on the
/// section's old page (`crate::shadow::let_go`): for the run, each such
/// page of the buffer, declared or not, takes the bytes its address shows
/// now, and what the GPU writes there goes to the address afterwards
/// ([`Lending::give_back`]). Where the address is
/// unmapped now, the console's GPU faults and writes nothing; ours reaches
/// the old page, which the title may show at another address by then: what
/// the GPU changes there in the ranges the lists use goes back to the bytes
/// from before the run.
///
/// Not page tables of the host's own (a reserved buffer whose 64 KiB tiles
/// map section pages, mapped again at each remap): D3D12 refuses tiles over
/// a heap opened from an address (`UpdateTileMappings` onto one gives
/// `DXGI_ERROR_INVALID_CALL` and removes the device).
///
/// shortcut: the old page is the title's memory too. Where another title
/// address shows it, the title's threads and the submission's other lists
/// reaching it there see the lent bytes during the run; what lists write
/// there meanwhile goes to the lending address instead, and what the title
/// writes there is lost (counted as `elsewhere` in the log line). The same
/// holds for an unmapped address's old page shown elsewhere: the title's
/// threads see the GPU's writes there during the run, and what the title or
/// other lists write there in the ranges used goes back too. Copies
/// opened by address (`Opened::place` none) are not lent: they pin the
/// view, so the runtime's unmap fails while lists hold them.
pub(crate) fn lend<'a>(
    uses: impl Iterator<Item = (&'a crate::shadow::Shadow, &'a std::collections::HashSet<(u64, u64)>)>,
) -> Lending {
    let mut lending = Lending::default();
    let wanted: Vec<Wanted> = {
        #[cfg(feature = "diagnostics")]
        let waiting = crate::watch::Timed::new(crate::copystat::C::LendLockUs);
        let s = sections();
        #[cfg(feature = "diagnostics")]
        drop(waiting);
        #[cfg(feature = "diagnostics")]
        let walking = crate::watch::Timed::new(crate::copystat::C::LendWalkUs);
        // By old page.
        let mut taken: std::collections::BTreeMap<usize, Reach> = std::collections::BTreeMap::new();
        for (shadow, ranges) in uses {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::LendUses, 1);
            if !shadow.is_let_go() {
                continue;
            }
            let Some((start, len, section, offset)) = shadow.placed_run() else {
                continue;
            };
            let Some(view) = s.sections.get(&section).map(|x| x.view).filter(|&v| v != 0) else {
                continue;
            };
            // From the lowest address the lists use to the buffer's end,
            // not only the ranges they declare: a root view reaches past its
            // declared range (the console's GPU reads each address through
            // the page tables), and nothing below what they use.
            let Some(lowest) = ranges.iter().map(|&(at, _)| at.max(start)).filter(|&at| at < start + len).min() else {
                continue;
            };
            let (end, mut page) = (start + len, lowest / PAGE * PAGE);
            // Where the declared ranges are, by start: pages with no view
            // and none of them are passed over.
            let mut spans: Vec<(u64, u64)> = ranges.iter().map(|&(at, n)| (at, at.saturating_add(n))).collect();
            spans.sort_unstable();
            while page < end {
                let page_offset = offset + (page - start);
                // Not lent where the address shows this very page. A view
                // and the buffer both advance a page a page, so a view
                // showing this one shows the buffer's own pages to its end:
                // they are passed over at once.
                if let Some(past) = shows_itself_until(&s.views, page, (section, page_offset)) {
                    page = past.min(end);
                    continue;
                }
                // With no view known there (memory mapped otherwise, or one
                // the runtime is mapping right now, between `forget` and
                // `title_memory_section`, which may show this page again)
                // it is lent only if the address shows other bytes (below).
                // Pages with no view and no declared use (mostly addresses
                // unmapped since) are left: their GPU writes are undone only
                // in the ranges declared (`Kept`); the next page with either
                // is where the walk goes on.
                let known = shown_now(&s.views, page).is_some();
                if !known {
                    let next_view = s.views.range(page + 1..).next().map_or(u64::MAX, |(&base, _)| base);
                    let next_use = spans.iter().filter(|&&(_, to)| to > page).map(|&(at, _)| at.max(page) / PAGE * PAGE).min();
                    match next_use {
                        Some(used) if used == page => {}
                        Some(used) if used > page && used < next_view.min(end) => {
                            page = used;
                            continue;
                        }
                        _ => {
                            page = next_view.min(end).max(page + PAGE);
                            continue;
                        }
                    }
                }
                // The next page is set now: what follows is this one's.
                let this = page;
                page += PAGE;
                let page = this;
                let within: Vec<(usize, usize)> = spans
                    .iter()
                    .filter_map(|&(at, to)| {
                        let (from, to) = (at.max(page), to.min(page + PAGE));
                        (from < to).then(|| ((from - page) as usize, (to - page) as usize))
                    })
                    .collect();
                let old = view + page_offset as usize;
                match taken.entry(old) {
                    std::collections::btree_map::Entry::Vacant(e) => {
                        e.insert(Reach { page, section, offset: page_offset, known, within });
                    }
                    // Another holder of the same page: its ranges count too.
                    std::collections::btree_map::Entry::Occupied(mut e) if e.get().page == page => {
                        e.get_mut().within.extend(within);
                    }
                    // Two addresses reaching one old page: one whose address
                    // shows another page (lent) goes before one with no view
                    // (unmapped since, kept); between two lent, the first.
                    std::collections::btree_map::Entry::Occupied(mut e) => {
                        if known && !e.get().known {
                            e.insert(Reach { page, section, offset: page_offset, known, within });
                        } else if known {
                            count(&COUNTS.conflicts);
                        }
                    }
                }
            }
        }
        let wanted: Vec<(usize, Reach)> = taken.into_iter().collect();
        #[cfg(feature = "diagnostics")]
        drop(walking);
        #[cfg(feature = "diagnostics")]
        let _viewing = crate::watch::Timed::new(crate::copystat::C::LendViewsUs);
        // `page` shows another page now, so a view holding the old one is
        // at another address: one pass over the views for all of them.
        // Nothing wanted (most submissions): the views are left unread.
        let mut shown: Vec<Vec<u64>> = vec![Vec::new(); wanted.len()];
        if !wanted.is_empty() {
            for (&base, v) in &s.views {
                for ((_, w), shown) in wanted.iter().zip(&mut shown) {
                    if w.section == v.section && v.offset <= w.offset && w.offset < v.offset + v.len {
                        shown.push(base + (w.offset - v.offset));
                    }
                }
            }
        }
        let elsewhere: usize = shown.iter().map(Vec::len).sum();
        COUNTS.elsewhere.fetch_add(elsewhere as u64, std::sync::atomic::Ordering::Relaxed);
        wanted
            .into_iter()
            .zip(shown)
            .map(|((old, w), shown)| (w.page, old, w.known, shown, w.within))
            .collect()
    };
    #[cfg(feature = "diagnostics")]
    let reading = crate::watch::Timed::new(crate::copystat::C::LendReadUs);
    // Every page's bytes are read before any old page is written: an
    // address may show another lent page now (pages swapped or moved along
    // a chain), whose own bytes it must lend. Through the kernel, which
    // refuses a page the title decommitted instead of faulting.
    let read: Vec<Lent> = wanted
        .into_iter()
        .filter_map(|(at, old, known, shown, within)| {
            let old = old as *mut u8;
            let mut saved = vec![0u8; PAGE as usize];
            let mut put = vec![0u8; PAGE as usize];
            let kept = crate::host::read_kernel(old, saved.as_mut_ptr(), saved.len());
            let ok = kept && crate::host::read_into(at as *const u8, &mut put);
            if !ok {
                count(&COUNTS.unmapped);
                // The address is unmapped: the GPU still reaches the old
                // page, where its writes are undone after the run.
                if kept && !within.is_empty() {
                    lending.kept.push(Kept { at, old, saved, shown, within });
                }
                return None;
            }
            // The same bytes with no view known: maybe this very page, whose
            // GPU writes the give-back would undo; lending equal bytes would
            // change nothing the GPU reads anyway.
            if !known && put == saved {
                count(&COUNTS.same);
                return None;
            }
            if !known {
                count(&COUNTS.unknown);
            }
            Some(Lent { at, old, saved, put })
        })
        .collect();
    for page in read {
        if crate::host::read_kernel(page.put.as_ptr(), page.old, page.put.len()) {
            count(&COUNTS.lent);
            lending.pages.push(page);
        } else {
            // Partly written at most: its own bytes go back.
            crate::host::read_kernel(page.saved.as_ptr(), page.old, page.saved.len());
            count(&COUNTS.unmapped);
        }
    }
    #[cfg(feature = "diagnostics")]
    drop(reading);
    if !lending.pages.is_empty() || !lending.kept.is_empty() {
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
            let get = |c: &std::sync::atomic::AtomicU64| c.load(std::sync::atomic::Ordering::Relaxed);
            tracing::info!(
                pages = lending.pages.len(),
                lent = get(&COUNTS.lent),
                elsewhere = get(&COUNTS.elsewhere),
                unmapped = get(&COUNTS.unmapped),
                unknown = get(&COUNTS.unknown),
                same = get(&COUNTS.same),
                conflicts = get(&COUNTS.conflicts),
                dropped = get(&COUNTS.dropped),
                "a submission reaches remapped or unmapped title pages through in-place buffers recorded before: old pages lent the new bytes, or kept from GPU writes"
            );
        }
    }
    lending
}

impl Lending {
    /// Once the GPU is done: what it wrote in each lent page goes to the
    /// title address (bytes that differ from those lent), and the page gets
    /// its own bytes back. Before the copy-backs and bottom-of-pipe writes.
    pub(crate) fn give_back(mut self) {
        self.undo(true);
    }

    /// What the GPU wrote is read from every lent page, then every page gets
    /// its bytes back, then the writes go to the addresses: an address may
    /// show another lent page, which must hold its own bytes by then.
    fn undo(&mut self, gpu_ran: bool) {
        // First: a lent page's give-back may write an address that shows
        // a kept page.
        let kept = std::mem::take(&mut self.kept);
        if gpu_ran {
            drop_writes(kept);
        }
        let pages = std::mem::take(&mut self.pages);
        let written: Vec<Option<Vec<u8>>> = pages
            .iter()
            .map(|page| {
                let mut now = vec![0u8; PAGE as usize];
                (gpu_ran && crate::host::read_kernel(page.old, now.as_mut_ptr(), now.len())).then_some(now)
            })
            .collect();
        for page in &pages {
            crate::host::read_kernel(page.saved.as_ptr(), page.old, page.saved.len());
        }
        for (page, now) in pages.iter().zip(written) {
            let Some(now) = now else { continue };
            for (from, to) in differing(&page.put, &now) {
                let at = page.at as usize + from;
                let _writing = crate::watch::gpu_writing(at, to - from);
                #[cfg(feature = "diagnostics")]
                crate::trail::wrote(at, to - from, "given back from a lent page", None);
                crate::host::write_mapped(at as *mut u8, now[from..].as_ptr(), to - from);
            }
        }
    }
}

impl Drop for Lending {
    /// Pages still lent (a submission that never ran) get their bytes back.
    fn drop(&mut self) {
        self.undo(false);
    }
}

/// After the run, for pages lists reached through in-place addresses
/// unmapped since they were recorded: what changed in the ranges they use
/// gets its bytes back (the console's GPU faults on an unmapped address and
/// writes nothing), so the memory other title addresses show there now
/// keeps its bytes.
fn drop_writes(kept: Vec<Kept>) {
    for w in kept {
        let mut now = vec![0u8; PAGE as usize];
        if !crate::host::read_kernel(w.old, now.as_mut_ptr(), now.len()) {
            continue;
        }
        let runs: Vec<(usize, usize)> = differing(&w.saved, &now)
            .into_iter()
            .flat_map(|(a, b)| w.within.iter().map(move |&(c, d)| (a.max(c), b.min(d))))
            .filter(|(a, b)| a < b)
            .collect();
        if runs.is_empty() {
            continue;
        }
        for &(from, to) in &runs {
            // SAFETY: inside both pages.
            crate::host::read_kernel(unsafe { w.saved.as_ptr().add(from) }, unsafe { w.old.add(from) }, to - from);
        }
        count(&COUNTS.dropped);
        #[cfg(feature = "diagnostics")]
        for &(from, to) in &runs {
            for &b in &w.shown {
                crate::trail::wrote(
                    b as usize + from,
                    to - from,
                    "GPU writes undone: through an in-place address unmapped since",
                    Some((w.at, PAGE)),
                );
            }
        }
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
            let bytes: usize = runs.iter().map(|(a, b)| b - a).sum();
            tracing::info!(
                at = format_args!("{:#x}", w.at),
                shown = format_args!("{:x?}", w.shown),
                bytes,
                runs = runs.len(),
                first = format_args!("+{:#x}", runs[0].0),
                "a list wrote an in-place address unmapped since it was recorded: its writes undone in the old page, which another address shows"
            );
        }
    }
}

/// The runs `[from, to)` where `a` and `b` differ.
fn differing(a: &[u8], b: &[u8]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let n = a.len().min(b.len());
    let mut i = 0;
    while i < n {
        if a[i] == b[i] {
            i += 1;
            continue;
        }
        let from = i;
        while i < n && a[i] != b[i] {
            i += 1;
        }
        runs.push((from, i));
    }
    runs
}

/// What [`lend`] did over the run, for its log line.
struct Counts {
    lent: std::sync::atomic::AtomicU64,
    elsewhere: std::sync::atomic::AtomicU64,
    unmapped: std::sync::atomic::AtomicU64,
    /// Lent with no section view known at the address.
    unknown: std::sync::atomic::AtomicU64,
    /// Not lent: no view known and the same bytes.
    same: std::sync::atomic::AtomicU64,
    conflicts: std::sync::atomic::AtomicU64,
    /// Kept pages whose GPU writes were undone.
    dropped: std::sync::atomic::AtomicU64,
}

static COUNTS: Counts = Counts {
    lent: std::sync::atomic::AtomicU64::new(0),
    elsewhere: std::sync::atomic::AtomicU64::new(0),
    unmapped: std::sync::atomic::AtomicU64::new(0),
    unknown: std::sync::atomic::AtomicU64::new(0),
    same: std::sync::atomic::AtomicU64::new(0),
    conflicts: std::sync::atomic::AtomicU64::new(0),
    dropped: std::sync::atomic::AtomicU64::new(0),
};

fn count(c: &std::sync::atomic::AtomicU64) {
    c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// A buffer of `len` bytes at `offset` in an opened heap.
fn placed(device: &ID3D12Device, heap: &ID3D12Heap, offset: u64, len: u64) -> Option<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: len,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        // An opened heap is shared across adapters; shaders write buffers.
        Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: a buffer inside the heap, at a 64 KiB-aligned offset.
    let placed = unsafe { device.CreatePlacedResource(heap, offset, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer) };
    match (placed, buffer) {
        (Ok(()), Some(buffer)) => Some(buffer),
        (r, _) => {
            refused(&r.err().unwrap_or_else(windows::core::Error::empty), offset, len);
            None
        }
    }
}

#[cfg(test)]
thread_local! {
    /// The form a test's thread opens with (fake caps), whatever the switch.
    pub(crate) static FORM: std::cell::Cell<Option<ExistingHeaps>> = const { std::cell::Cell::new(None) };
    /// `VICTORY_IN_PLACE_POOLS` on for this thread's test.
    pub(crate) static POOLS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Title memory around `[at, at + n)` opened for the GPU, where the device
/// and the memory allow it; none where a host copy is needed.
pub(crate) fn open(at: u64, n: u64) -> Option<Opened> {
    crate::ledger::probe(|| open_here(at, n))
}

fn open_here(at: u64, n: u64) -> Option<Opened> {
    let host = crate::host::host()?;
    // Unified memory, wholly shown by the driver's pools; a range running
    // past them is copied (the mirror reads zeros where nothing is shown).
    if crate::um::holds(at as usize) {
        let covered = crate::um::covers(at as usize, n as usize);
        let opened = covered.then(|| open_unified(host, at, n)).flatten();
        #[cfg(feature = "diagnostics")]
        if opened.is_none() {
            static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
                tracing::info!(
                    at = format_args!("{at:#x}"),
                    n,
                    covered,
                    shown_to = format_args!("{:#x}", crate::um::shown_to(at as usize)),
                    "unified memory: a range starting in a pool not opened in place (first 20)"
                );
            }
        }
        return opened;
    }
    #[cfg(test)]
    let forced = FORM.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let forced = None;
    if forced.is_none()
        && host.caps.existing_heaps != ExistingHeaps::None
        && let Some(opened) = open_section(&host.device, at, n)
    {
        return Some(opened);
    }
    // A runtime pool, memory the title's CPU writes (`VICTORY_IN_PLACE_POOLS`).
    let pool = !wanted() && pools_wanted() && crate::watch::is_pool(at as usize);
    let form = match forced {
        Some(form) => form,
        None if wanted() || pool => host.caps.existing_heaps,
        None => return None,
    };
    let (start, len) = if pool {
        let (start, len) = pool_window(form, at, n, &regions(at))?;
        if REFUSED_POOLS.lock().unwrap_or_else(|e| e.into_inner()).contains(&start) {
            return None;
        }
        (start, len)
    } else {
        window(form, at, n, &regions(at))?
    };
    let refuse = |start: u64| {
        if pool {
            REFUSED_POOLS.lock().unwrap_or_else(|e| e.into_inner()).insert(start);
        }
    };
    let heap: windows::core::Result<ID3D12Heap> = match form {
        ExistingHeaps::None => return None,
        // SAFETY: committed memory of one section view the runtime mapped,
        // which it unmaps only after the copies over it are let go, or a
        // pool, released only through `release`, which waits for them too.
        ExistingHeaps::Part => unsafe {
            host.device.cast::<ID3D12Device13>().ok()?.OpenExistingHeapFromAddress1(start as *const _, len as usize)
        },
        // SAFETY: as above, from the allocation's start.
        ExistingHeaps::Whole => unsafe { host.device.cast::<ID3D12Device3>().ok()?.OpenExistingHeapFromAddress(start as *const _) },
    };
    let heap = match heap {
        Ok(heap) => heap,
        Err(e) => {
            refused(&e, start, len);
            refuse(start);
            return None;
        }
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: len,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        // An opened heap is shared across adapters; shaders write buffers.
        Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: a buffer as large as the heap, at its start.
    let placed = unsafe { host.device.CreatePlacedResource(&heap, 0, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer) };
    match (placed, buffer) {
        (Ok(()), Some(buffer)) => Some(Opened { buffer, heap, start, len, pins: true, place: None }),
        (r, _) => {
            refused(&r.err().unwrap_or_else(windows::core::Error::empty), start, len);
            refuse(start);
            None
        }
    }
}

/// The card driver's own title memory (`crate::um`): a buffer over
/// `[at, at + n)` placed in the heap that mirrors its chunk of the title
/// range. The patched driver keeps one card mapping of the whole range;
/// a heap opened at a chunk's start, one chunk long, is that mapping, and
/// shows whatever the driver shows at those addresses, now or later. So a
/// chunk is opened once and kept, and nothing pins title addresses.
fn open_unified(host: &crate::host::Host, at: u64, n: u64) -> Option<Opened> {
    use crate::um::mirror;
    static CHUNKS: std::sync::Mutex<Vec<Option<ID3D12Heap>>> = std::sync::Mutex::new(Vec::new());
    static REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if REFUSED.load(std::sync::atomic::Ordering::Relaxed) || crate::caps::unified_memory(&host.caps).is_err() {
        return None;
    }
    let (k, chunk, chunk_len) = mirror::chunk_of(at, n)?;
    let heap = {
        let mut chunks = CHUNKS.lock().unwrap_or_else(|e| e.into_inner());
        if chunks.len() <= k {
            chunks.resize(k + 1, None);
        }
        match &chunks[k] {
            Some(heap) => heap.clone(),
            None => {
                // SAFETY: the driver's mirror of the chunk: the address is
                // the chunk's start, inside the range it took, and the heap
                // reads what it shows there (zeros where nothing is).
                let heap: windows::core::Result<ID3D12Heap> = unsafe {
                    host.device.cast::<ID3D12Device13>().ok()?.OpenExistingHeapFromAddress1(chunk as *const _, chunk_len as usize)
                };
                match heap {
                    Ok(heap) => {
                        tracing::info!(chunk = k, "unified memory: the card's mirror of a title chunk opened");
                        chunks[k] = Some(heap.clone());
                        heap
                    }
                    Err(e) => {
                        REFUSED.store(true, std::sync::atomic::Ordering::Relaxed);
                        refused(&e, chunk, chunk_len);
                        return None;
                    }
                }
            }
        }
    };
    let (start, len) = mirror::placed(at, n);
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: len,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: a buffer inside the chunk's heap (`mirror::chunk_of`), at a
    // 64 KiB offset (`mirror::placed`).
    let placed = unsafe { host.device.CreatePlacedResource(&heap, start - chunk, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer) };
    match (placed, buffer) {
        (Ok(()), Some(buffer)) => {
            crate::um::residency::heat(start as usize, len as usize);
            Some(Opened { buffer, heap, start, len, pins: false, place: None })
        }
        (r, _) => {
            refused(&r.err().unwrap_or_else(windows::core::Error::empty), start, len);
            None
        }
    }
}

/// Opens a buffer over `[at, at + n)` in its chunk mirror without recording
/// an `Opened` entry (for card-side readbacks in [`crate::pull`]).
pub(crate) fn unified_buffer(host: &crate::host::Host, at: u64, n: u64) -> Option<(ID3D12Resource, u64)> {
    let opened = open_unified(host, at, n)?;
    Some((opened.buffer, opened.start))
}

fn refused(e: &windows::core::Error, start: u64, len: u64) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::warn!(
            start = format_args!("{start:#x}"),
            len,
            error = %e,
            "title memory not opened in place: such buffers are copied (logged once)"
        )
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::core::Interface;
    use windows_sys::Win32::System::Memory::{
        GetWriteWatch, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, ResetWriteWatch, VirtualAlloc,
        VirtualFree,
    };

    const MIB: usize = 1 << 20;
    const MEM_WRITE_WATCH: u32 = 0x20_0000;

    fn buffer_over(device: &ID3D12Device, heap: &ID3D12Heap, len: usize) -> windows::core::Result<ID3D12Resource> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: len as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: a buffer placed at the start of our heap, as large as it.
        unsafe { device.CreatePlacedResource(heap, 0, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made) }?;
        Ok(made.expect("made"))
    }

    /// A write-watched, wholly committed allocation (as the runtime's GPU
    /// pools are made) opened as a heap: the GPU copies one half into the
    /// other, and the CPU reads the result in the same memory. The CPU's own
    /// writes stay watched.
    #[test]
    fn unified_title_memory_is_used_through_its_chunk_mirror() {
        used_through_its_chunk_mirror(false);
    }

    /// The same with the pool in video memory (`Pool::on_card`, the
    /// console's write-combined memory): the GPU copies there, the CPU
    /// reads its result through the same addresses.
    #[test]
    fn unified_title_memory_in_video_memory_is_used_through_its_chunk_mirror() {
        if crate::um::title::on_card().1 == 0 {
            eprintln!("skipped: no CPU-mapped video memory for title pools");
            return;
        }
        used_through_its_chunk_mirror(true);
    }

    fn used_through_its_chunk_mirror(card: bool) {
        let _tables = crate::memory::tests::tables();
        use windows_sys::Win32::System::Memory as mem;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        if !crate::um::title::active() {
            eprintln!("skipped: VICTORY_UM off or no driver alias");
            return;
        }
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let len = 4 * MIB;
        let mut req = mem::MEM_ADDRESS_REQUIREMENTS {
            LowestStartingAddress: (1usize << 32) as *mut core::ffi::c_void,
            HighestEndingAddress: crate::um::title::highest() as *mut core::ffi::c_void,
            Alignment: len,
        };
        let mut p = mem::MEM_EXTENDED_PARAMETER::default();
        p.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
        p.Anonymous2.Pointer = (&raw mut req).cast();
        // SAFETY: a fresh placeholder of ours.
        let at = unsafe {
            mem::VirtualAlloc2(GetCurrentProcess(), std::ptr::null_mut(), len, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, &mut p, 1)
        } as usize;
        assert_ne!(at, 0);
        let pool = if card { crate::um::title::Pool::on_card(len) } else { crate::um::title::Pool::new(len) }.expect("pool");
        assert_eq!(pool.is_on_card(), card);
        assert!(pool.show(0, len, at));
        let words = at as *mut u32;
        for i in 0..(64 << 10) / 4 {
            // SAFETY: inside the shown range.
            unsafe { words.add(i).write(0xC0DE_0000 | i as u32) };
        }
        let opened = super::open(at as u64 + 0x10, 2 * MIB as u64).expect("opened through the mirror");
        assert_eq!((opened.start, opened.pins), (at as u64, false));
        let list = host.new_list().unwrap();
        // SAFETY: an open list; both ranges inside the buffer, apart.
        unsafe { list.list.CopyBufferRegion(&opened.buffer, MIB as u64, &opened.buffer, 0, 64 << 10) };
        list.close();
        host.execute(&[&list]);
        for i in [0usize, 1, 4095, (64 << 10) / 4 - 1] {
            // SAFETY: inside the shown range; the GPU finished.
            let got = unsafe { words.add(MIB / 4 + i).read_volatile() };
            assert_eq!(got, 0xC0DE_0000 | i as u32, "dword {i} of the GPU's copy");
        }
        drop(opened);
        crate::um::title::hide(at, len);
    }

    /// A title buffer first used before driver pages are mapped under it
    /// gets a host copy; once the runtime maps a pool's pages there (as
    /// `XMemMapPhysicalPages` does), its next use is in place, not that
    /// copy refreshed every frame.
    #[test]
    fn a_buffer_copied_before_pool_pages_are_mapped_under_it_goes_in_place() {
        use windows_sys::Win32::System::Memory as mem;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        if !crate::um::title::active() {
            eprintln!("skipped: VICTORY_UM off or no driver alias");
            return;
        }
        if crate::host::host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let len = 4 * MIB;
        let mut req = mem::MEM_ADDRESS_REQUIREMENTS {
            LowestStartingAddress: (1usize << 32) as *mut core::ffi::c_void,
            HighestEndingAddress: crate::um::title::highest() as *mut core::ffi::c_void,
            Alignment: len,
        };
        let mut p = mem::MEM_EXTENDED_PARAMETER::default();
        p.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
        p.Anonymous2.Pointer = (&raw mut req).cast();
        // SAFETY: a fresh placeholder of ours.
        let at = unsafe {
            mem::VirtualAlloc2(GetCurrentProcess(), std::ptr::null_mut(), len, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, &mut p, 1)
        } as usize;
        assert_ne!(at, 0);
        let (resource, start, n) = (0x5eed_0001usize, at as u64 + 0x340, 0x2_0000u64);
        crate::shadow::register(resource, start, n);
        let before = crate::shadow::find(start, n).expect("a copy before the mapping");
        assert!(!before.is_in_place(), "nothing shown yet: a host copy");

        let pool = crate::um::title::Pool::new(len).expect("pool");
        assert!(pool.show(0, len, at));
        crate::title_memory_remapped(at, len);
        let after = crate::shadow::find(start, n).expect("a copy after the mapping");
        let in_place = after.is_in_place();

        drop((before, after));
        crate::shadow::unregister(resource, start);
        crate::title_memory_remapped(at, len);
        crate::um::title::hide(at, len);
        assert!(in_place, "pool pages under the buffer: used in place");
    }

    /// A structured view off its copy's elements, in memory the pools show,
    /// reads the title's memory in place from a page a whole number of
    /// elements below it, not a copy of its own; the GPU reads there what
    /// the CPU wrote.
    #[test]
    fn a_view_off_its_copys_elements_in_pool_memory_is_read_in_place() {
        use windows_sys::Win32::System::Memory as mem;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        if !crate::um::title::active() {
            eprintln!("skipped: VICTORY_UM off or no driver alias");
            return;
        }
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let len = 4 * MIB;
        let mut req = mem::MEM_ADDRESS_REQUIREMENTS {
            LowestStartingAddress: (1usize << 32) as *mut core::ffi::c_void,
            HighestEndingAddress: crate::um::title::highest() as *mut core::ffi::c_void,
            Alignment: len,
        };
        let mut p = mem::MEM_EXTENDED_PARAMETER::default();
        p.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
        p.Anonymous2.Pointer = (&raw mut req).cast();
        // SAFETY: a fresh placeholder of ours.
        let at = unsafe {
            mem::VirtualAlloc2(GetCurrentProcess(), std::ptr::null_mut(), len, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, &mut p, 1)
        } as usize;
        assert_ne!(at, 0);
        let pool = crate::um::title::Pool::new(len).expect("pool");
        assert!(pool.show(0, len, at));
        crate::title_memory_remapped(at, len);
        // 16 bytes into a page: 24-byte elements fall on the page 128 KiB
        // below, not on this one.
        let view = at as u64 + 0x3_0010;
        let words = view as *mut u32;
        for i in 0..64 {
            // SAFETY: inside the shown range.
            unsafe { words.add(i).write(0xFACE_0000 | i as u32) };
        }
        let (shadow, _) = crate::shadow::for_view(view, 24 * 10, 24).expect("a copy");
        let (in_place, offset) = (shadow.is_in_place(), shadow.offset(view));

        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 256,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut back: Option<ID3D12Resource> = None;
        // SAFETY: plain creation.
        unsafe { host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back) }
            .expect("a read-back buffer");
        let back = back.expect("made");
        let list = host.new_list().unwrap();
        // SAFETY: an open list; both ranges inside their buffers.
        unsafe { list.list.CopyBufferRegion(&back, 0, &shadow.buffer, offset, 256) };
        list.close();
        host.execute(&[&list]);
        host.settle();
        let mut got = std::ptr::null_mut();
        // SAFETY: a read-back buffer the GPU finished writing.
        unsafe { back.Map(0, None, Some(&mut got)) }.expect("mapped");

        drop(shadow);
        crate::title_memory_remapped(at, len);
        crate::um::title::hide(at, len);
        assert!(in_place, "in place, not a copy of its own");
        assert_eq!(offset % 24, 0, "the view starts on an element of its copy");
        for i in [0usize, 1, 63] {
            // SAFETY: the mapped buffer holds 256 bytes.
            let word = unsafe { got.cast::<u32>().add(i).read_volatile() };
            assert_eq!(word, 0xFACE_0000 | i as u32, "dword {i} read by the GPU");
        }
    }

    #[test]
    fn title_style_memory_is_used_by_the_gpu_in_place() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let len = 2 * MIB;
        // SAFETY: a fresh allocation of our own, released below.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) };
        assert!(!at.is_null());
        let words = at.cast::<u32>();
        for i in 0..(64 << 10) / 4 {
            // SAFETY: inside the allocation.
            unsafe { words.add(i).write(0xC0DE_0000 | i as u32) };
        }
        let device3: ID3D12Device3 = host.device.cast().expect("ID3D12Device3");
        // SAFETY: the start of a committed allocation that outlives the heap.
        let heap: windows::core::Result<ID3D12Heap> = unsafe { device3.OpenExistingHeapFromAddress(at) };
        let heap = match heap {
            Ok(heap) => heap,
            Err(e) => panic!("the device does not open title-style memory: {e}"),
        };
        // SAFETY: plain query of our heap.
        let desc = unsafe { heap.GetDesc() };
        eprintln!(
            "opened {} bytes: heap type {:?}, page {:?}, pool {:?}, flags {:?}",
            desc.SizeInBytes,
            desc.Properties.Type,
            desc.Properties.CPUPageProperty,
            desc.Properties.MemoryPoolPreference,
            desc.Flags
        );
        assert_eq!(desc.SizeInBytes as usize, len);
        let buffer = buffer_over(&host.device, &heap, len).expect("a buffer placed over it");
        // What opening the heap marked written (the driver pins the pages)
        // is cleared, then the CPU writes one page again.
        let watched = |at: *mut core::ffi::c_void| {
            let mut pages = [std::ptr::null_mut::<core::ffi::c_void>(); 512];
            let (mut count, mut granularity) = (pages.len(), 0u32);
            // SAFETY: room for `count` addresses; no reset.
            let r = unsafe { GetWriteWatch(0, at, len, pages.as_mut_ptr(), &mut count, &mut granularity) };
            assert_eq!(r, 0);
            pages[..count].iter().map(|&p| (p as usize - at as usize) / 4096).collect::<Vec<usize>>()
        };
        eprintln!("write watch after opening: {} pages", watched(at).len());
        // SAFETY: our watched allocation.
        assert_eq!(unsafe { ResetWriteWatch(at, len) }, 0);
        // SAFETY: inside the allocation.
        unsafe { words.add(5).write(0xC0DE_0005) };
        let list = host.new_list().unwrap();
        // SAFETY: an open list; both ranges inside the buffer, apart.
        unsafe { list.list.CopyBufferRegion(&buffer, MIB as u64, &buffer, 0, 64 << 10) };
        list.close();
        host.execute(&[&list]);
        let half = MIB / 4;
        for i in [0usize, 1, 4095, (64 << 10) / 4 - 1] {
            // SAFETY: inside the allocation; the GPU finished (execute waits).
            let got = unsafe { words.add(half + i).read() };
            assert_eq!(got, 0xC0DE_0000 | i as u32, "dword {i} of the GPU's copy");
        }
        // The CPU's write after the reset is seen; whether the GPU's are is
        // only reported.
        let seen = watched(at);
        assert!(seen.contains(&0), "{seen:?}");
        let gpu_seen = seen.iter().filter(|&&p| p >= MIB / 4096).count();
        eprintln!("write watch after the copy: {} pages, {gpu_seen} in the GPU's 16", seen.len());
        drop(buffer);
        drop(heap);
        // SAFETY: ours; nothing uses it now.
        unsafe { VirtualFree(at, 0, MEM_RELEASE) };
    }

    /// Part of an allocation: the plain form refuses an address that is not
    /// an allocation's start (xcl's note); the sized form, where the device
    /// has it, is asked for the second megabyte only.
    #[test]
    fn part_of_an_allocation_is_opened_or_refused() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let len = 4 * MIB;
        // SAFETY: a fresh allocation of our own, released below.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) };
        assert!(!at.is_null());
        let inner = at.wrapping_byte_add(MIB);
        let device3: ID3D12Device3 = host.device.cast().expect("ID3D12Device3");
        // SAFETY: inside a committed allocation that outlives the heap.
        let plain: windows::core::Result<ID3D12Heap> = unsafe { device3.OpenExistingHeapFromAddress(inner) };
        // SAFETY: plain query.
        let plain_size = plain.as_ref().map(|h| unsafe { h.GetDesc() }.SizeInBytes);
        eprintln!("plain form at +1 MiB: {plain_size:?}");
        match host.device.cast::<ID3D12Device13>() {
            Ok(device13) => {
                // SAFETY: as above, one megabyte inside the allocation.
                let sized: windows::core::Result<ID3D12Heap> = unsafe { device13.OpenExistingHeapFromAddress1(inner, MIB) };
                // SAFETY: plain query.
                let size = sized.as_ref().map(|h| unsafe { h.GetDesc() }.SizeInBytes);
                eprintln!("sized form, 1 MiB at +1 MiB: {size:?}");
            }
            Err(e) => eprintln!("no ID3D12Device13: {e}"),
        }
        drop(plain);
        // SAFETY: ours; nothing uses it now.
        unsafe { VirtualFree(at, 0, MEM_RELEASE) };
    }

    /// Physical pages as the runtime makes them (`victory_hle` xmem): a
    /// pagefile section reserved, its view put in a placeholder, its pages
    /// committed on use. Whether the device opens such a view decides if
    /// most of the world's copies could go (they copy views like this).
    #[test]
    fn a_physical_page_view_is_opened_or_refused() {
        let _tables = crate::memory::tests::tables();
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE_PLACEHOLDER,
            MapViewOfFile3, SEC_RESERVE, UnmapViewOfFile2, VirtualAlloc2,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let len = 2 * MIB;
        // SAFETY: plain section creation, closed below.
        let section =
            unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE | SEC_RESERVE, 0, len as u32, std::ptr::null()) };
        assert!(!section.is_null());
        // SAFETY: a placeholder of our own, replaced by the view.
        let place = unsafe {
            VirtualAlloc2(GetCurrentProcess(), std::ptr::null(), len, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, 0x01, std::ptr::null_mut(), 0)
        };
        assert!(!place.is_null());
        // SAFETY: the whole placeholder replaced by the whole section.
        let view = unsafe {
            MapViewOfFile3(section, GetCurrentProcess(), place, 0, len, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, std::ptr::null_mut(), 0)
        };
        assert_eq!(view.Value, place);
        // SAFETY: commits the view's pages, as a first use does.
        assert!(!unsafe { VirtualAlloc(place, len, MEM_COMMIT, PAGE_READWRITE) }.is_null());
        // SAFETY: inside the committed view.
        unsafe { place.cast::<u32>().write(0xC0DE_0001) };
        let device3: ID3D12Device3 = host.device.cast().expect("ID3D12Device3");
        // SAFETY: the view outlives the heaps.
        let plain: windows::core::Result<ID3D12Heap> = unsafe { device3.OpenExistingHeapFromAddress(place) };
        eprintln!("plain form on a section view: {:?}", plain.as_ref().map(|_| ()).map_err(|e| e.code()));
        let sized = host.device.cast::<ID3D12Device13>().ok().map(|d13| {
            // SAFETY: as above.
            let heap: windows::core::Result<ID3D12Heap> = unsafe { d13.OpenExistingHeapFromAddress1(place, len) };
            heap
        });
        eprintln!(
            "sized form on a section view: {:?}",
            sized.as_ref().map(|r| r.as_ref().map(|_| ()).map_err(|e| e.code()))
        );
        // A heap that opened is used: the GPU copies dword 0 to 1 MiB.
        if let Some(heap) = plain.ok().or_else(|| sized.and_then(Result::ok)) {
            let buffer = buffer_over(&host.device, &heap, len).expect("a buffer placed over it");
            let list = host.new_list().unwrap();
            // SAFETY: an open list; both ranges inside the buffer.
            unsafe { list.list.CopyBufferRegion(&buffer, MIB as u64, &buffer, 0, 4) };
            list.close();
            host.execute(&[&list]);
            // SAFETY: inside the view; the GPU finished.
            let got = unsafe { place.cast::<u32>().wrapping_byte_add(MIB).read() };
            assert_eq!(got, 0xC0DE_0001, "the GPU's copy in the view");
            eprintln!("the GPU used the section view in place");
        }
        // SAFETY: ours, unused now.
        unsafe {
            UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER);
            VirtualFree(place, 0, MEM_RELEASE);
            CloseHandle(section);
        }
    }

    /// A section name for [`super::title_memory_section`] no other test
    /// has, as the runtime numbers its sections.
    pub(crate) fn section_number() -> usize {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Title memory as the runtime makes physical pages (`victory_hle`
    /// xmem): a section of `n` 64 KiB pages, page `k` filled with
    /// `0x11 * (k + 1)`, and `n` title addresses in one placeholder, each
    /// mapped and unmapped page by page in xmem's order of notices.
    struct Pages {
        section: windows_sys::Win32::Foundation::HANDLE,
        /// The name [`super::title_memory_section`] knows it by.
        number: usize,
        own: *mut u8,
        at: *mut core::ffi::c_void,
        n: usize,
    }

    impl Pages {
        const P: usize = super::PAGE as usize;

        fn new(n: usize) -> Pages {
            use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
            use windows_sys::Win32::System::Memory::{
                CreateFileMappingW, FILE_MAP_WRITE, MEM_RESERVE_PLACEHOLDER, MapViewOfFile, VirtualAlloc2,
            };
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let len = n * Self::P;
            // SAFETY: plain section creation (committed whole), closed on drop.
            let section =
                unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null()) };
            assert!(!section.is_null());
            // SAFETY: our own view of the section, to fill and inspect it.
            let own = unsafe { MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len) }.Value.cast::<u8>();
            assert!(!own.is_null());
            for k in 0..n {
                // SAFETY: inside our view.
                unsafe { std::ptr::write_bytes(own.add(k * Self::P), 0x11 * (k as u8 + 1), Self::P) };
            }
            // SAFETY: a placeholder of our own, split and replaced by views.
            let at = unsafe {
                VirtualAlloc2(GetCurrentProcess(), std::ptr::null(), len, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, 0x01, std::ptr::null_mut(), 0)
            };
            assert!(!at.is_null());
            Pages { section, number: section_number(), own, at, n }
        }

        /// The title address of slot `k`.
        fn slot(&self, k: usize) -> u64 {
            self.at as u64 + (k * Self::P) as u64
        }

        /// Maps section page `page` at slot `k`, then gives the notices of
        /// xmem's `map` (remapped, then the section view).
        fn map(&self, k: usize, page: usize) {
            use windows_sys::Win32::System::Memory::{MEM_PRESERVE_PLACEHOLDER, MEM_REPLACE_PLACEHOLDER, MapViewOfFile3};
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let base = self.slot(k) as *mut core::ffi::c_void;
            // SAFETY: splits our placeholder around the slot (failing
            // harmlessly when it is the whole placeholder), then maps one
            // section page there.
            let v = unsafe {
                VirtualFree(base, Self::P, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
                MapViewOfFile3(
                    self.section,
                    GetCurrentProcess(),
                    base,
                    (page * Self::P) as u64,
                    Self::P,
                    MEM_REPLACE_PLACEHOLDER,
                    PAGE_READWRITE,
                    std::ptr::null_mut(),
                    0,
                )
            };
            assert_eq!(v.Value, base);
            crate::watch::title_memory_remapped(base as usize, Self::P);
            let size = (self.n * Self::P) as u64;
            super::title_memory_section(base as usize, Self::P, self.number, self.section as isize, size, (page * Self::P) as u64);
        }

        /// Unmaps slot `k`, with the notice of xmem's `unmap` first.
        fn unmap(&self, k: usize) {
            use windows_sys::Win32::System::Memory::{MEM_PRESERVE_PLACEHOLDER, MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile2};
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let base = self.slot(k) as *mut core::ffi::c_void;
            crate::watch::title_memory_remapped(base as usize, Self::P);
            // SAFETY: our view over the slot, back to a placeholder.
            unsafe { UnmapViewOfFile2(GetCurrentProcess(), MEMORY_MAPPED_VIEW_ADDRESS { Value: base }, MEM_PRESERVE_PLACEHOLDER) };
        }

        /// Byte `i` of section page `page`, through our own view.
        fn page_byte(&self, page: usize, i: usize) -> u8 {
            // SAFETY: inside our view.
            unsafe { *self.own.add(page * Self::P + i) }
        }

        /// Byte `i` at slot `k`'s title address.
        fn slot_byte(&self, k: usize, i: usize) -> u8 {
            // SAFETY: a mapped slot.
            unsafe { *(self.slot(k) as *const u8).add(i) }
        }
    }

    impl Drop for Pages {
        fn drop(&mut self) {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
            for k in 0..self.n {
                self.unmap(k);
            }
            // SAFETY: ours; the section's heap keeps a view of its own.
            unsafe {
                VirtualFree(self.at, 0, MEM_RELEASE);
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.own.cast() });
                CloseHandle(self.section);
            }
        }
    }

    /// What [`record_over`] made: the list, the copy it holds, and the host
    /// buffers it reads into (with its bytes) and writes from.
    type Recorded = (crate::host::HostList, std::sync::Arc<crate::shadow::Shadow>, ID3D12Resource, *mut u8, ID3D12Resource);

    /// A list recorded over `pages` used in place: it reads 256 bytes at the
    /// start of each slot in `reads` (into the output at 256 per read) and
    /// writes `0x33 + j` at offset 256 of the `j`th slot in `writes`. None
    /// where the device opens no section in place.
    fn record_over(host: &crate::host::Host, pages: &Pages, reads: &[usize], writes: &[usize]) -> Option<Recorded> {
        let p = Pages::P;
        // The run grows over the consecutive views mapped (`run`); asked
        // for more than is mapped, a host copy of the 4 MiB window would be
        // made and kept for later tests there.
        let copy = crate::shadow::find(pages.slot(0), 512).expect("a copy");
        let (start, _, _, offset) = copy.placed_run()?;
        assert_eq!((start, offset), (pages.slot(0), 0), "placed on the first page");
        let (out, out_data) = host.shared_buffer(p as u64).expect("a host buffer");
        let (src, src_data) = host.shared_buffer(p as u64).expect("a host buffer");
        // SAFETY: inside the host buffers.
        unsafe {
            std::ptr::write_bytes(out_data, 0, p);
            for j in 0..writes.len() {
                std::ptr::write_bytes(src_data.add(256 * j), 0x33 + j as u8, 256);
            }
        }
        let list = host.new_list().unwrap();
        for (j, &k) in reads.iter().enumerate() {
            copy.refresh(&list, pages.slot(k), 256);
            // SAFETY: an open list; ranges inside the buffers.
            unsafe { list.list.CopyBufferRegion(&out, (256 * j) as u64, &copy.buffer, (k * p) as u64, 256) };
        }
        for (j, &k) in writes.iter().enumerate() {
            copy.gpu_writes(&list, pages.slot(k) + 256, 256, false);
            // SAFETY: as above.
            unsafe { list.list.CopyBufferRegion(&copy.buffer, (k * p + 256) as u64, &src, (256 * j) as u64, 256) };
        }
        list.close();
        Some((list, copy, out, out_data, src))
    }

    /// A list recorded over a title page used in place from its section,
    /// submitted after the runtime mapped another page of the section there:
    /// it reads and writes what the address shows then (the console's GPU
    /// reads addresses through the page tables when it runs), and the old
    /// page keeps its bytes.
    #[test]
    fn a_list_recorded_before_a_remap_sees_the_new_page() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let pages = Pages::new(2);
        pages.map(0, 0);
        let Some((list, copy, _out, out_data, _src)) = record_over(host, &pages, &[0], &[0]) else {
            eprintln!("skipped: the device does not open sections in place");
            return;
        };
        pages.unmap(0);
        pages.map(0, 1);
        assert!(copy.is_let_go());
        host.execute(&[&list]);
        // SAFETY: inside the host buffer; the GPU finished.
        assert_eq!(unsafe { *out_data }, 0x22, "read what the address shows now");
        assert_eq!(pages.slot_byte(0, 256), 0x33, "wrote where the address shows now");
        assert_eq!((pages.page_byte(0, 0), pages.page_byte(0, 256)), (0x11, 0x11), "the old page keeps its bytes");
    }

    /// A list recorded over a title page used in place, submitted after the
    /// runtime unmapped that address and mapped its old page at another:
    /// what the list writes there does not reach the memory the other
    /// address shows (the console's GPU faults on the unmapped address).
    #[test]
    fn a_list_recorded_before_an_unmap_writes_nothing_where_the_old_page_went() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let pages = Pages::new(2);
        pages.map(0, 0);
        let Some((list, copy, _out, _out_data, _src)) = record_over(host, &pages, &[0], &[0]) else {
            eprintln!("skipped: the device does not open sections in place");
            return;
        };
        pages.unmap(0);
        pages.map(1, 0);
        assert!(copy.is_let_go());
        host.execute(&[&list]);
        assert_eq!(pages.slot_byte(1, 256), 0x11, "the other address keeps its bytes");
        assert_eq!(pages.page_byte(0, 256), 0x11, "the old page keeps its bytes");
    }

    /// A list recorded over two pages used in place, whose shader writes a
    /// page the list did not declare (a root view's write past its declared
    /// range, a heap-indexed view), submitted after the runtime mapped
    /// another page there: the write follows the address too.
    #[test]
    fn an_undeclared_write_after_a_remap_follows_the_address() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let p = Pages::P;
        let pages = Pages::new(3);
        pages.map(0, 0);
        pages.map(1, 1);
        let copy = crate::shadow::find(pages.slot(0), 512).expect("a copy");
        let Some((start, len, _, _)) = copy.placed_run() else {
            eprintln!("skipped: the device does not open sections in place");
            return;
        };
        assert_eq!((start, len), (pages.slot(0), 2 * p as u64), "placed over both pages");
        let (src, src_data) = host.shared_buffer(p as u64).expect("a host buffer");
        // SAFETY: inside the host buffer.
        unsafe { std::ptr::write_bytes(src_data, 0x5a, 256) };
        let list = host.new_list().unwrap();
        // Declared: page 0 only.
        copy.gpu_writes(&list, pages.slot(0), 256, false);
        // SAFETY: an open list; ranges inside the buffers.
        unsafe { list.list.CopyBufferRegion(&copy.buffer, (p + 256) as u64, &src, 0, 256) };
        list.close();
        pages.unmap(1);
        pages.map(1, 2);
        assert!(copy.is_let_go());
        host.execute(&[&list]);
        assert_eq!(pages.slot_byte(1, 256), 0x5a, "wrote where the address shows now");
        assert_eq!(pages.page_byte(1, 256), 0x22, "the old page keeps its bytes");
    }

    /// One section page shown at two title addresses (the title maps its
    /// pages twice): what a list writes in place at the first is a write
    /// for a tracker of the second (a host copy or a texture there), as a
    /// copy-back's is.
    #[test]
    fn a_write_in_place_is_seen_where_else_the_page_is_shown() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let p = Pages::P;
        let pages = Pages::new(2);
        pages.map(0, 0);
        pages.map(1, 0);
        crate::watch::title_memory_aliased(pages.slot(1) as usize, &[pages.slot(0) as usize]);
        let copy = crate::shadow::find(pages.slot(0), 512).expect("a copy");
        if copy.placed_run().is_none() {
            eprintln!("skipped: the device does not open sections in place");
            return;
        }
        let other = pages.slot(1) as usize;
        let t = crate::watch::track(other, p, true).expect("a view is tracked");
        t.take(other, other + p);
        assert!(t.take(other, other + p).is_empty(), "taken");
        let (src, src_data) = host.shared_buffer(p as u64).expect("a host buffer");
        // SAFETY: inside the host buffer.
        unsafe { std::ptr::write_bytes(src_data, 0x44, 256) };
        let list = host.new_list().unwrap();
        copy.gpu_writes(&list, pages.slot(0) + 256, 256, false);
        // SAFETY: an open list; ranges inside the buffers.
        unsafe { list.list.CopyBufferRegion(&copy.buffer, 256, &src, 0, 256) };
        list.close();
        host.execute(&[&list]);
        assert_eq!(pages.slot_byte(1, 256), 0x44, "the other address shows the write");
        assert_eq!(t.take(other, other + p), [(other, other + p)], "and its tracker sees it");
        drop(t);
    }

    /// Sections made and closed one after another, the next often given
    /// the handle value of the last: a list over a page of each reads that
    /// section's bytes, not an earlier one's.
    #[test]
    fn a_new_section_is_not_taken_for_a_closed_one() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let mut handles = Vec::new();
        for round in 0..8u8 {
            let pages = Pages::new(1);
            handles.push(pages.section as usize);
            // SAFETY: inside our view.
            unsafe { std::ptr::write_bytes(pages.own, 0x80 + round, Pages::P) };
            pages.map(0, 0);
            let Some((list, _copy, _out, out_data, _src)) = record_over(host, &pages, &[0], &[]) else {
                eprintln!("skipped: the device does not open sections in place");
                return;
            };
            host.execute(&[&list]);
            // SAFETY: inside the host buffer; the GPU finished.
            assert_eq!(unsafe { *out_data }, 0x80 + round, "round {round} (handles {handles:x?}): read this section's page");
        }
    }

    /// A disk load's bytes, all `0x77`.
    struct Loaded;

    impl crate::lazy::Source for Loaded {
        fn size(&self) -> usize {
            Pages::P
        }
        fn whole(&self) -> bool {
            false
        }
        fn read(&self, _: usize, out: &mut [u8]) -> bool {
            out.fill(0x77);
            true
        }
    }

    /// A list recorded over a title page used in place, submitted after a
    /// disk load left that page without bytes (filled on access): the GPU,
    /// which reads the page without faulting, reads the load's bytes, as a
    /// host copy's refresh at submission would.
    #[test]
    fn a_page_loaded_after_the_list_was_recorded_is_filled_before_it_runs() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let pages = Pages::new(1);
        pages.map(0, 0);
        let Some((list, _copy, _out, out_data, _src)) = record_over(host, &pages, &[0], &[]) else {
            eprintln!("skipped: the device does not open sections in place");
            return;
        };
        let load = crate::lazy::Load::new(Box::new(Loaded));
        assert!(crate::watch::title_memory_lazy(&load, pages.slot(0) as usize, 0), "left without bytes");
        host.execute(&[&list]);
        // SAFETY: inside the host buffer; the GPU finished.
        assert_eq!(unsafe { *out_data }, 0x77, "read the load's bytes");
        assert_eq!(pages.page_byte(0, 0), 0x77, "the page holds them");
    }

    /// A range a submission brings up to date (heap-indexed views, the page
    /// table) over a copy used in place, where a disk load left a page
    /// without bytes: stale, and its update fills the page.
    #[test]
    fn an_update_in_place_fills_a_page_left_without_bytes() {
        if crate::host::host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let pages = Pages::new(1);
        pages.map(0, 0);
        let copy = crate::shadow::find(pages.slot(0), 512).expect("a copy");
        if copy.placed_run().is_none() {
            eprintln!("skipped: the device does not open sections in place");
            return;
        }
        let at = pages.slot(0) as usize;
        assert!(!copy.stale(at, 256), "nothing to bring up to date");
        let load = crate::lazy::Load::new(Box::new(Loaded));
        assert!(crate::watch::title_memory_lazy(&load, at, 0), "left without bytes");
        assert!(copy.stale(at + 16, 256), "a page left without bytes");
        assert_eq!(copy.update(at + 16, 256), 0, "nothing copied");
        assert!(!copy.stale(at, 256), "filled");
        assert_eq!(pages.page_byte(0, 0), 0x77, "the page holds the load's bytes");
    }

    /// One section page used in place at two addresses by one list, the
    /// first unmapped and the second mapped to another page before the
    /// submission: the read at the second address sees the new page, in
    /// whichever order the list's copies come (the unmapped address's claim
    /// on the old page does not keep it from being lent).
    #[test]
    fn an_old_page_unmapped_at_one_address_is_still_lent_for_another() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let p = Pages::P as u64;
        let pages = Pages::new(2);
        pages.map(0, 0);
        pages.map(1, 0);
        let (Some(a), Some(c)) = (crate::shadow::find(pages.slot(0), 512), crate::shadow::find(pages.slot(1), 512)) else {
            panic!("copies");
        };
        if a.placed_run().is_none() || c.placed_run().is_none() {
            eprintln!("skipped: the device does not open sections in place");
            return;
        }
        assert_eq!((a.placed_run().unwrap().1, c.placed_run().unwrap().1), (p, p), "one page each");
        let (out, out_data) = host.shared_buffer(p).expect("a host buffer");
        // SAFETY: inside the host buffer.
        unsafe { std::ptr::write_bytes(out_data, 0, 512) };
        let list = host.new_list().unwrap();
        a.refresh(&list, pages.slot(0), 256);
        c.refresh(&list, pages.slot(1), 256);
        // SAFETY: an open list; ranges inside the buffers.
        unsafe {
            list.list.CopyBufferRegion(&out, 0, &a.buffer, 0, 256);
            list.list.CopyBufferRegion(&out, 256, &c.buffer, 0, 256);
        }
        list.close();
        pages.unmap(0);
        pages.unmap(1);
        pages.map(1, 1);
        assert!(a.is_let_go() && c.is_let_go());
        host.execute(&[&list]);
        // SAFETY: inside the host buffer; the GPU finished.
        assert_eq!(unsafe { *out_data.add(256) }, 0x22, "the second address's read sees its new page");
        assert_eq!(pages.page_byte(0, 0), 0x11, "the old page keeps its bytes");
    }

    /// A buffer first used while the runtime unmaps its view, between the
    /// copies over it letting go and the view being forgotten (another
    /// thread records while one unmaps): it is not placed on the section
    /// page the address stops showing, which nothing would let go again.
    #[test]
    fn a_copy_opened_during_an_unmap_is_not_placed_on_the_old_page() {
        let _tables = crate::memory::tests::tables();
        if crate::host::host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let pages = Pages::new(1);
        pages.map(0, 0);
        // The first half of the unmap's notice (`watch::title_memory_remapped`).
        crate::shadow::let_go(pages.slot(0), super::PAGE);
        // Opened directly: through `shadow::find`, memory with no view gets a
        // host copy of its 4 MiB window, which guards other tests' memory.
        let opened = super::open(pages.slot(0), 512);
        assert!(
            opened.as_ref().is_none_or(|o| o.place.is_none()),
            "opened on the section page the address stops showing"
        );
        drop(opened);
    }

    /// Two pages of one in-place buffer swapped by the runtime, a third left
    /// alone, before a list recorded over all three is submitted: each read
    /// and write follows its address, though each address now shows the
    /// other's old page (all lent bytes are read before any is written).
    #[test]
    fn a_list_recorded_before_pages_swap_sees_each_new_page() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let pages = Pages::new(3);
        for k in 0..3 {
            pages.map(k, k);
        }
        let Some((list, copy, _out, out_data, _src)) = record_over(host, &pages, &[0, 1, 2], &[0, 1]) else {
            eprintln!("skipped: the device does not open sections in place");
            return;
        };
        pages.unmap(0);
        pages.unmap(1);
        pages.map(0, 1);
        pages.map(1, 0);
        assert!(copy.is_let_go());
        host.execute(&[&list]);
        // SAFETY: inside the host buffer; the GPU finished.
        let read = unsafe { [*out_data, *out_data.add(256), *out_data.add(512)] };
        assert_eq!(read, [0x22, 0x11, 0x33], "each read follows its address; the third page is unchanged");
        assert_eq!((pages.slot_byte(0, 256), pages.slot_byte(1, 256)), (0x33, 0x34), "each write follows its address");
        assert_eq!((pages.page_byte(1, 256), pages.page_byte(0, 256)), (0x33, 0x34), "in the pages the addresses show");
        assert_eq!((pages.page_byte(0, 0), pages.page_byte(1, 0), pages.page_byte(2, 256)), (0x11, 0x22, 0x33), "untouched bytes stay");
    }

    /// The title unmaps a view while a heap opened over it pins its pages,
    /// then maps other pages there: whether the unmap is refused, and
    /// whether the GPU's writes through the old heap land in the new view
    /// (they must not be relied on: the in-place copy is retired then).
    #[test]
    fn a_view_unmapped_under_an_open_heap() {
        let _tables = crate::memory::tests::tables();
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE_PLACEHOLDER,
            MapViewOfFile3, SEC_RESERVE, UnmapViewOfFile2, VirtualAlloc2,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let Ok(device13) = host.device.cast::<ID3D12Device13>() else {
            eprintln!("skipped: no ID3D12Device13");
            return;
        };
        let len = 2 * MIB;
        let section = || {
            // SAFETY: plain section creation, closed below.
            let s = unsafe {
                CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE | SEC_RESERVE, 0, len as u32, std::ptr::null())
            };
            assert!(!s.is_null());
            s
        };
        let (first, second) = (section(), section());
        // SAFETY: a placeholder of our own, replaced by the views.
        let place = unsafe {
            VirtualAlloc2(GetCurrentProcess(), std::ptr::null(), len, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, 0x01, std::ptr::null_mut(), 0)
        };
        let map = |s| {
            // SAFETY: the whole placeholder replaced by a whole section; its
            // pages committed as a first use does.
            unsafe {
                let view = MapViewOfFile3(s, GetCurrentProcess(), place, 0, len, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, std::ptr::null_mut(), 0);
                assert_eq!(view.Value, place);
                assert!(!VirtualAlloc(place, len, MEM_COMMIT, PAGE_READWRITE).is_null());
                view
            }
        };
        let view = map(first);
        // SAFETY: inside the committed view.
        unsafe { place.cast::<u32>().write(0xC0DE_0001) };
        // SAFETY: the view outlives the heap's use below or is reported.
        let heap: ID3D12Heap = unsafe { device13.OpenExistingHeapFromAddress1(place, len) }.expect("opened");
        let buffer = buffer_over(&host.device, &heap, len).expect("a buffer placed over it");
        // SAFETY: our view; the heap still pins it.
        let unmapped = unsafe { UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER) };
        eprintln!("unmap under an open heap: {}", if unmapped != 0 { "done" } else { "refused" });
        if unmapped == 0 {
            drop(buffer);
            drop(heap);
            // SAFETY: ours, unused now.
            unsafe { UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER) };
        } else {
            let again = map(second);
            // SAFETY: inside the committed view.
            unsafe { place.cast::<u32>().write(0xC0DE_0002) };
            let list = host.new_list().unwrap();
            // SAFETY: an open list; both ranges inside the buffer.
            unsafe { list.list.CopyBufferRegion(&buffer, MIB as u64, &buffer, 0, 4) };
            list.close();
            host.execute(&[&list]);
            // SAFETY: inside the new view; the GPU finished.
            let got = unsafe { place.cast::<u32>().wrapping_byte_add(MIB).read() };
            eprintln!("the GPU's copy through the old heap, read in the new view: {got:#x} (0 = old pages)");
            drop(buffer);
            drop(heap);
            // SAFETY: ours, unused now.
            unsafe { UnmapViewOfFile2(GetCurrentProcess(), again, MEM_PRESERVE_PLACEHOLDER) };
        }
        // SAFETY: ours, unused now.
        unsafe {
            VirtualFree(place, 0, MEM_RELEASE);
            CloseHandle(first);
            CloseHandle(second);
        }
    }

    /// The title frees a pool while a heap opened over it pins it: whether
    /// the free is refused.
    #[test]
    fn a_pool_freed_under_an_open_heap() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let len = 2 * MIB;
        // SAFETY: a fresh allocation of our own.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) };
        assert!(!at.is_null());
        let device3: ID3D12Device3 = host.device.cast().expect("ID3D12Device3");
        // SAFETY: the start of a committed allocation.
        let heap: ID3D12Heap = unsafe { device3.OpenExistingHeapFromAddress(at) }.expect("opened");
        // SAFETY: ours; the heap still pins it.
        let freed = unsafe { VirtualFree(at, 0, MEM_RELEASE) };
        eprintln!("free under an open heap: {}", if freed != 0 { "done" } else { "refused" });
        drop(heap);
        if freed == 0 {
            // SAFETY: ours, unused now.
            unsafe { VirtualFree(at, 0, MEM_RELEASE) };
        }
    }

    /// With `VICTORY_IN_PLACE_POOLS`, a pool (write-watched memory) is
    /// opened whole by address; the title's release of it waits while the
    /// copy lives (if Windows refuses it) and is done once it is gone.
    #[test]
    fn a_pool_is_used_in_place_and_released_after() {
        let _tables = crate::memory::tests::tables();
        if crate::host::host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let len = 2 * MIB;
        // SAFETY: a fresh allocation of our own.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) };
        assert!(!at.is_null());
        assert!(crate::watch::is_pool(at as usize), "write-watched private memory is a pool");
        FORM.set(Some(ExistingHeaps::Whole));
        super::POOLS.set(true);
        let opened = super::open(at as u64 + 0x1234, 256);
        super::POOLS.set(false);
        FORM.set(None);
        let opened = opened.expect("a pool opened in place");
        assert_eq!((opened.start, opened.len, opened.pins), (at as u64, len as u64, true), "the whole pool, pinned");
        let before = super::held_releases();
        super::release(at as usize);
        let held = super::held_releases() > before;
        eprintln!("release under an open heap: {}", if held { "held" } else { "done" });
        drop(opened);
        // The heap's Release lets Windows take the reservation back, but the
        // driver may hand its pages over only at its next quiet point: ask
        // again after each settle, as `unmap_once_retired` does.
        let mut released = false;
        for _ in 0..500 {
            super::retry_releases();
            if super::held_releases() == before {
                released = true;
                break;
            }
            if let Some(host) = crate::host::host() {
                host.settle();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(released, "released once the copy is gone");
    }

    /// The pool window is the whole private allocation; views are not
    /// pools, and pools past the run limit are copied.
    #[test]
    fn the_pool_window_is_the_whole_allocation() {
        let v = 0x1_0000_0000u64;
        let pool = [Region { mapped: false, ..region(v, 0x10000, v) }, Region { mapped: false, ..region(v + 0x10000, 0x10000, v) }];
        assert_eq!(super::pool_window(ExistingHeaps::Whole, v + 0x100, 16, &pool), Some((v, 0x20000)));
        assert_eq!(super::pool_window(ExistingHeaps::Whole, v, 16, &[region(v, 0x10000, v)]), None, "a view");
        let huge = [Region { mapped: false, ..region(v, 2 << 30, v) }];
        assert_eq!(super::pool_window(ExistingHeaps::Whole, v, 16, &huge), None, "past the run limit");
    }

    use super::{ExistingHeaps, FORM, Region, window};

    /// Lending passes over a view's pages that show the buffer's own pages
    /// in one step, and stops at a page that shows another one.
    #[test]
    fn a_view_showing_the_buffers_own_page_shows_them_to_its_end() {
        use super::{PAGE, SectionView, shows_itself_until};
        let at = 0x2_0000_0000u64;
        let views: std::collections::BTreeMap<u64, SectionView> = [
            (at, SectionView { len: 4 * PAGE, section: 7, offset: 8 * PAGE }),
            // Remapped: the next address shows another page of the section.
            (at + 4 * PAGE, SectionView { len: 2 * PAGE, section: 7, offset: 40 * PAGE }),
        ]
        .into();
        assert_eq!(shows_itself_until(&views, at + PAGE, (7, 9 * PAGE)), Some(at + 4 * PAGE));
        assert_eq!(shows_itself_until(&views, at + 4 * PAGE, (7, 12 * PAGE)), None, "another page");
        assert_eq!(shows_itself_until(&views, at + PAGE, (8, 9 * PAGE)), None, "another section");
        assert_eq!(shows_itself_until(&views, at + 6 * PAGE, (7, 14 * PAGE)), None, "no view");
    }

    fn region(start: u64, len: u64, allocation: u64) -> Region {
        Region { start, len, allocation, committed: true, mapped: true }
    }

    /// A view committed throughout is opened whole for any memory inside
    /// it; a range leaving it, a gap, a region not committed or not a view,
    /// or a device with no form opens nothing.
    #[test]
    fn the_window_is_the_whole_view() {
        let v = 0x1_0000_0000u64;
        let view = [region(v, 0x10000, v), region(v + 0x10000, 0x30000, v)];
        for form in [ExistingHeaps::Part, ExistingHeaps::Whole] {
            assert_eq!(window(form, v + 0x12345, 0x100, &view), Some((v, 0x40000)));
            assert_eq!(window(form, v, 0x40000, &view), Some((v, 0x40000)));
            assert_eq!(window(form, v + 0x3ff00, 0x101, &view), None, "leaves the view");
        }
        assert_eq!(window(ExistingHeaps::None, v, 16, &view), None);
        assert_eq!(window(ExistingHeaps::Part, v, 16, &[]), None);
        let gap = [region(v, 0x10000, v), region(v + 0x20000, 0x10000, v)];
        assert_eq!(window(ExistingHeaps::Part, v, 16, &gap), None);
        let reserved = [region(v, 0x10000, v), Region { committed: false, ..region(v + 0x10000, 0x10000, v) }];
        assert_eq!(window(ExistingHeaps::Part, v, 16, &reserved), None, "a part not committed");
        let private = [Region { mapped: false, ..region(v, 0x10000, v) }];
        assert_eq!(window(ExistingHeaps::Part, v, 16, &private), None, "not a view: the title frees it itself");
        let inner = [region(v + 0x10000, 0x10000, v)];
        assert_eq!(window(ExistingHeaps::Part, v + 0x10000, 16, &inner), None, "not from the view's start");
    }

    /// A committed pagefile view of `len` bytes, as the runtime maps the
    /// title's physical pages.
    pub(crate) fn view(len: usize) -> usize {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile};
        // SAFETY: a pagefile section mapped once; the view keeps it.
        unsafe {
            let section =
                CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
            assert!(!section.is_null());
            let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
            windows_sys::Win32::Foundation::CloseHandle(section);
            assert_ne!(at, 0);
            at
        }
    }

    pub(crate) fn unmap(at: usize) -> bool {
        use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
        // SAFETY: a view of ours.
        unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut _ }) != 0 }
    }

    /// Unmaps a view whose heaps are given up: Windows refuses while a heap
    /// opened over it lives, and one given up is retired at the GPU's next
    /// quiet point (another test's submission may be what reaches it), so
    /// it is asked again after each settle; only never succeeding is a
    /// failure.
    pub(crate) fn unmap_once_retired(at: usize) -> bool {
        for _ in 0..500 {
            if let Some(host) = crate::host::host() {
                host.settle();
            }
            if unmap(at) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    /// A title buffer in a view: one in-place
    /// copy serves the buffer and loose memory of the view; nothing is
    /// refreshed or copied back; the GPU's copy lands in title memory; and
    /// once let go (the runtime is about to unmap), the view unmaps. Both
    /// forms (sized, and whole allocations).
    /// Loose memory of a view the GPU uses in place, with no title buffer
    /// in it, is named by page tables: shaders reaching it through the
    /// page table read it instead of missing (problem `memory-misses`).
    #[test]
    fn loose_memory_of_a_view_is_in_page_tables() {
        let _tables = crate::memory::tests::tables();
        if crate::host::host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let len = 2 * MIB;
        let at = view(len);
        FORM.set(Some(ExistingHeaps::Part));
        let copy = crate::shadow::cover((at + MIB) as u64, 1 << 16).expect("a copy");
        FORM.set(None);
        assert!(copy.in_place());
        let has = |all: Vec<std::sync::Arc<crate::shadow::Shadow>>| all.iter().any(|c| std::sync::Arc::ptr_eq(c, &copy));
        assert!(!has(crate::shadow::all()), "no title buffer holds it");
        assert!(has(crate::shadow::for_tables()));
        crate::shadow::let_go(at as u64, len as u64);
        assert!(!has(crate::shadow::for_tables()), "let go: no longer named");
        drop(copy);
        assert!(unmap_once_retired(at), "the view unmaps once its copy let go");
    }

    #[test]
    fn a_buffer_in_a_view_is_used_in_place() {
        let _tables = crate::memory::tests::tables();
        for form in [ExistingHeaps::Part, ExistingHeaps::Whole] {
            in_place_with(form);
        }
    }

    fn in_place_with(form: ExistingHeaps) {
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let len = 2 * MIB;
        let at = view(len);
        let buffer = (at + 0x1000) as u64;
        FORM.set(Some(form));
        crate::shadow::register(0x1a_5eed, buffer, 0x2000);
        let copy = crate::shadow::find(buffer, 16).expect("a copy");
        let other = crate::shadow::find((at + MIB) as u64, 16).expect("loose memory of the view");
        FORM.set(None);
        assert!(copy.in_place());
        assert!(std::sync::Arc::ptr_eq(&copy, &other), "one copy per view");
        assert_eq!(copy.range(), (at as u64, len as u64));
        let words = buffer as *mut u32;
        for i in 0..64 {
            // SAFETY: inside the view.
            unsafe { words.add(i).write(0xC0DE_0000 | i as u32) };
        }
        assert!(!copy.stale(buffer as usize, 256), "nothing to refresh");
        assert_eq!(copy.update(buffer as usize, 256), 0);
        let list = host.new_list().unwrap();
        let (from, to) = (copy.offset(buffer), copy.offset(buffer + 0x10000));
        // SAFETY: an open list; both ranges inside the view's buffer.
        unsafe { list.list.CopyBufferRegion(&copy.buffer, to, &copy.buffer, from, 256) };
        list.close();
        host.execute(&[&list]);
        assert_eq!(copy.copy_back(buffer as usize + 0x10000, 256), 0, "nothing to copy back");
        for i in [0usize, 1, 63] {
            // SAFETY: inside the view; the GPU finished.
            let got = unsafe { ((buffer + 0x10000) as *const u32).add(i).read() };
            assert_eq!(got, 0xC0DE_0000 | i as u32, "dword {i} of the GPU's copy in title memory");
        }
        crate::shadow::unregister(0x1a_5eed, buffer);
        crate::shadow::let_go(at as u64, len as u64);
        drop((copy, other));
        assert!(unmap_once_retired(at), "the view unmaps once its copy let go");
    }

    /// A buffer in a view, inside a buffer copied to the host before the
    /// view was opened, takes that copy: the page table gives the pages to
    /// it, so shaders reaching them by address and the buffer's views see
    /// one memory (problem `title-read-minus-one`).
    #[test]
    fn a_buffer_inside_a_host_copy_takes_it_not_its_view() {
        let _tables = crate::memory::tests::tables();
        if crate::host::host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let len = 2 * MIB;
        let at = view(len);
        let (outer, inner) = (at as u64, (at + 0x10000) as u64);
        FORM.set(Some(ExistingHeaps::None));
        crate::shadow::register(0x1a_5ef0, outer, 0x10_0000);
        let host_copy = crate::shadow::find(outer, 16).expect("a copy");
        assert!(!host_copy.in_place());
        FORM.set(Some(ExistingHeaps::Part));
        crate::shadow::register(0x1a_5ef1, inner, 0x2000);
        let copy = crate::shadow::find(inner, 16).expect("a copy");
        FORM.set(None);
        assert!(std::sync::Arc::ptr_eq(&copy, &host_copy), "the enclosing host copy, not one in place");
        crate::shadow::unregister(0x1a_5ef1, inner);
        crate::shadow::unregister(0x1a_5ef0, outer);
        crate::shadow::let_go(at as u64, len as u64);
        drop((copy, host_copy));
        assert!(unmap_once_retired(at), "the view unmaps once let go");
    }

    /// A device that opens no existing memory (fake caps): the buffer gets
    /// a host copy, as before.
    #[test]
    fn without_the_form_a_buffer_is_copied() {
        let _tables = crate::memory::tests::tables();
        if crate::host::host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let len = 2 * MIB;
        let at = view(len);
        let buffer = (at + 0x1000) as u64;
        FORM.set(Some(ExistingHeaps::None));
        crate::shadow::register(0x1a_5eee, buffer, 0x2000);
        let copy = crate::shadow::find(buffer, 16).expect("a copy");
        FORM.set(None);
        assert!(!copy.in_place());
        assert_eq!(copy.range(), (buffer, 0x2000));
        crate::shadow::unregister(0x1a_5eee, buffer);
        drop(copy);
        assert!(unmap(at));
    }

    /// A buffer first used for shaders' writes, where video memory takes
    /// its copy: a copy of its own there, not the view in place, whose
    /// memory the card stores into slowly; read, it is used in place.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_buffer_made_for_writes_is_copied_to_video_memory() {
        let _tables = crate::memory::tests::tables();
        if crate::host::host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let len = 2 * MIB;
        let at = view(len);
        let buffer = (at + 0x1000) as u64;
        FORM.set(Some(ExistingHeaps::Whole));
        crate::vramcopy::tests::TWIN_HERE.set(true);
        crate::shadow::register(0x1a_5eef, buffer, 0x2000);
        let copy = crate::shadow::for_writes(|| crate::shadow::find(buffer, 16)).expect("a copy");
        let read = crate::shadow::find((at + MIB) as u64, 16).expect("loose memory of the view");
        crate::vramcopy::tests::TWIN_HERE.set(false);
        FORM.set(None);
        assert!(!copy.in_place(), "written: a copy of its own");
        assert_eq!(copy.range(), (buffer, 0x2000));
        assert!(read.in_place(), "read: the view in place");
        crate::shadow::unregister(0x1a_5eef, buffer);
        crate::shadow::let_go(at as u64, len as u64);
        drop((copy, read));
        assert!(unmap_once_retired(at), "the view unmaps once its copy let go");
    }

    /// Which sections this device opens whole: prints each kind's answer
    /// (a probe, run by hand with `--ignored --nocapture`).
    #[test]
    #[ignore]
    fn sections_the_device_opens() {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, PAGE_READWRITE, SEC_COMMIT, SEC_RESERVE};
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let device = host.device.cast::<ID3D12Device3>().unwrap();
        for (what, kind, size) in [
            ("reserved 64 MiB", SEC_RESERVE, 64u64 << 20),
            ("committed 64 MiB", SEC_COMMIT, 64 << 20),
            ("committed 1 GiB", SEC_COMMIT, 1 << 30),
            ("committed 4 GiB + 64 KiB", SEC_COMMIT, (4 << 30) + (64 << 10)),
        ] {
            // SAFETY: a plain pagefile-backed section.
            let h = unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE | kind, (size >> 32) as u32, size as u32, std::ptr::null()) };
            assert!(!h.is_null(), "{what}: no section");
            // SAFETY: a live section handle.
            let heap: windows::core::Result<ID3D12Heap> = unsafe { device.OpenExistingHeapFromFileMapping(windows::Win32::Foundation::HANDLE(h)) };
            eprintln!("{what}, by handle: {:?}", heap.as_ref().map(|_| "opened").map_err(|e| e.message()));
            drop(heap);
            // The runtime's path: a view of ours, opened by address.
            let mut s = super::Section { handle: windows::Win32::Foundation::HANDLE(h), size, heap: None, view: 0, whole: None };
            let heap = super::section_view_heap(&device, &mut s);
            eprintln!("{what}, by address: {:?}", heap.as_ref().map(|_| "opened").map_err(|e| e.message()));
            drop(heap);
            if s.view != 0 {
                use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
                // SAFETY: the probe's own view, its heap released.
                unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: s.view as *mut _ }) };
            }
            // SAFETY: our handle.
            unsafe { CloseHandle(h) };
        }
    }

    /// System commit in use and physical memory available, in MiB.
    fn memory_mib() -> (u64, u64) {
        use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
        // SAFETY: plain integers, all-zero valid.
        let mut info: PERFORMANCE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a sized out struct.
        assert!(unsafe { GetPerformanceInfo(&mut info, std::mem::size_of_val(&info) as u32) } != 0);
        ((info.CommitTotal * info.PageSize) as u64 >> 20, (info.PhysicalAvailable * info.PageSize) as u64 >> 20)
    }

    fn commit_mib() -> u64 {
        memory_mib().0
    }

    fn phys_free_mib() -> u64 {
        memory_mib().1
    }

    const LEAK_CHILD: &str = "VICTORY_TEST_SECTION_LEAK_CHILD";

    /// How much of a 1 GiB committed section a process leaves charged to
    /// system commit after it ends, for each way it opens the section for
    /// the GPU and ends (a probe, run by hand with `--ignored --nocapture`).
    #[test]
    #[ignore]
    fn section_commit_after_exit() {
        use windows_sys::Win32::Foundation::{HANDLE as RAW, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, SEC_COMMIT};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        const SIZE: usize = 1 << 30;
        if let Ok(how) = std::env::var(LEAK_CHILD) {
            let Some(host) = crate::host::host() else { std::process::exit(3) };
            let device = host.device.cast::<ID3D12Device3>().unwrap();
            // SAFETY: a plain pagefile-backed section.
            let h: RAW = unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE | SEC_COMMIT, 0, SIZE as u32, std::ptr::null()) };
            assert!(!h.is_null());
            let mut heap: Option<ID3D12Heap> = None;
            if how != "runtime" {
                eprintln!("{how}: physical memory free before the open {} MiB", phys_free_mib());
            }
            if how == "runtime" {
                // The runtime's path: a title view of the section, then a buffer in it.
                // SAFETY: maps our section whole.
                let at = unsafe { MapViewOfFile(h, FILE_MAP_WRITE, 0, 0, SIZE) }.Value as usize;
                assert_ne!(at, 0);
                let free = || phys_free_mib();
                let before = free();
                super::title_memory_section(at, SIZE, 0x5ec7, h as isize, SIZE as u64, 0);
                let opened = super::open(at as u64, 0x1_0000).expect("opened in place");
                assert!(!opened.pins, "a section heap pins no title view");
                eprintln!("runtime: physical memory taken by the open {} MiB", before as i64 - free() as i64);
                std::mem::forget(opened);
            } else if how.starts_with("file") {
                // SAFETY: a live section handle.
                heap = Some(unsafe { device.OpenExistingHeapFromFileMapping(windows::Win32::Foundation::HANDLE(h)) }.unwrap());
            } else if how.starts_with("address") {
                // SAFETY: maps our section whole.
                let at = unsafe { MapViewOfFile(h, FILE_MAP_WRITE, 0, 0, SIZE) }.Value;
                assert!(!at.is_null());
                // SAFETY: the start of a live view.
                heap = Some(unsafe { device.OpenExistingHeapFromAddress(at) }.unwrap());
            }
            let buffer = heap.as_ref().map(|heap| buffer_over(&host.device, heap, SIZE).unwrap());
            if !how.ends_with("released") && how != "none" && how != "runtime" {
                eprintln!("{how}: physical memory free after the open {} MiB", phys_free_mib());
            }
            if how.ends_with("released") {
                drop(buffer);
                drop(heap);
            } else {
                std::mem::forget((buffer, heap));
            }
            // SAFETY: ends this process as the runtime's `end` does.
            unsafe { TerminateProcess(GetCurrentProcess(), 0) };
            unreachable!();
        }
        let name = "inplace::tests::section_commit_after_exit";
        let mut left_by_runtime = 0;
        for how in ["none", "file", "file-released", "address", "address-released", "runtime"] {
            let before = commit_mib();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--ignored", "--nocapture"])
                .env(LEAK_CHILD, how)
                .status()
                .unwrap();
            if status.code() == Some(3) {
                eprintln!("skipped: no host GPU");
                return;
            }
            assert_eq!(status.code(), Some(0), "{how}: the child failed");
            std::thread::sleep(std::time::Duration::from_secs(3));
            let left = commit_mib() as i64 - before as i64;
            eprintln!("{how}: commit left {left} MiB");
            if how == "runtime" {
                left_by_runtime = left;
            }
        }
        assert!(left_by_runtime < 256, "the runtime's section heap left {left_by_runtime} MiB of commit after exit");
    }
}
