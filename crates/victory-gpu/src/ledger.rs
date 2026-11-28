//! Memory by owner (`docs/memory-design.md`, step 0): what each part of
//! the process holds, kept by the parts themselves and logged with the
//! frame rate, with or without diagnostics. Figures that live elsewhere
//! (host textures, video memory) are logged there.

use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

#[derive(Clone, Copy)]
pub enum Owner {
    /// Host copies of title buffers (system memory the GPU reads).
    BufferCopies,
    /// Texture staging the CPU way keeps (`crate::texture`): upload buffers
    /// and the bytes read for detiling.
    TextureStaging,
    /// Snapshot memory kept for reuse.
    SnapshotPool,
    /// Title pages left without bytes by disk loads, now.
    LazyPages,
    /// Bytes of such pages filled since start (title accesses and writes).
    LazyFilled,
    /// Of those, pages the title's CPU touched (faults).
    LazyFaults,
    /// Bytes read or decoded from load sources since start.
    SourceRead,
    /// Decoded loads cached.
    DecodeCache,
    /// Bytes of disk loads written into title memory since start (not left
    /// without bytes).
    LoadsWritten,
    /// Of those, loads from title memory (`MEMORY_SOURCE`).
    LoadsFromMemory,
    /// Of those, loads shorter than a page.
    LoadsSmall,
    /// The pipeline library's serialized size.
    PipelineLibrary,
    /// The title's heap (`XMemAllocDefault`).
    TitleHeap,
    /// Bytes the title committed through `XMemVirtualAlloc` since start
    /// (it frees through the host directly, so this never falls).
    TitleVirtual,
    /// Title physical-page sections, committed.
    TitleSections,
    /// Bytes the title committed through the host's `VirtualAlloc` and not
    /// freed (approximate: committing pages twice counts them twice).
    TitleVirtualDirect,
}

/// One count per owner: the last one's number and one.
const N: usize = Owner::TitleVirtualDirect as usize + 1;
static BYTES: [AtomicI64; N] = [const { AtomicI64::new(0) }; N];

pub fn add(owner: Owner, n: i64) {
    BYTES[owner as usize].fetch_add(n, Relaxed);
}

pub fn set(owner: Owner, n: i64) {
    BYTES[owner as usize].store(n, Relaxed);
}

/// Bytes held by `owner` now.
pub fn bytes(owner: Owner) -> i64 {
    BYTES[owner as usize].load(Relaxed)
}

fn get(owner: Owner) -> f64 {
    BYTES[owner as usize].load(Relaxed) as f64
}

/// One log line: the process's figures, then each owner's.
pub(crate) fn line() -> String {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    let mb = |v: f64| v / 1e6;
    // The host's commit (every process's, sections included) against its
    // limit: what a failed allocation ran into.
    let mut p = windows_sys::Win32::System::ProcessStatus::PERFORMANCE_INFORMATION {
        cb: size_of::<windows_sys::Win32::System::ProcessStatus::PERFORMANCE_INFORMATION>() as u32,
        ..Default::default()
    };
    // SAFETY: a sized structure.
    unsafe { windows_sys::Win32::System::ProcessStatus::K32GetPerformanceInfo(&mut p, p.cb) };
    let page = p.PageSize as f64;
    format!(
        "memory: host commit {:.0} of {:.0} MB; private {:.0} MB, working set {:.0} MB; title heap {:.0} MB, title virtual commits {:.0} MB since start, title sections {:.0} MB, title VirtualAlloc {:.0} MB, buffer copies {:.0} MB, host textures (the driver commits their size) {:.0} MB, texture staging {:.0} MB, \
         snapshot pool {:.0} MB, pipeline library {:.0} MB, decode cache {:.0} MB; loads left without \
         bytes {:.0} MB now, filled {:.0} MB ({:.0} MB by title accesses), read from sources {:.0} MB; loads written {:.0} MB ({:.0} MB from title memory, {:.0} MB shorter than a page)",
        mb(p.CommitTotal as f64 * page),
        mb(p.CommitLimit as f64 * page),
        mb(c.PagefileUsage as f64),
        mb(c.WorkingSetSize as f64),
        mb(get(Owner::TitleHeap)),
        mb(get(Owner::TitleVirtual)),
        mb(get(Owner::TitleSections)),
        mb(get(Owner::TitleVirtualDirect)),
        mb(get(Owner::BufferCopies)),
        mb(crate::resource::texture_counts().1 as f64),
        mb(get(Owner::TextureStaging)),
        mb(get(Owner::SnapshotPool)),
        mb(get(Owner::PipelineLibrary)),
        mb(get(Owner::DecodeCache)),
        mb(get(Owner::LazyPages)),
        mb(get(Owner::LazyFilled)),
        mb(get(Owner::LazyFaults)),
        mb(get(Owner::SourceRead)),
        mb(get(Owner::LoadsWritten)),
        mb(get(Owner::LoadsFromMemory)),
        mb(get(Owner::LoadsSmall)),
    )
}

/// Diagnostics, with `VICTORY_MEMORY_CENSUS=1`: every 30 s a thread walks
/// the address space and logs committed memory by kind, private memory
/// by allocation (the ledger's owners cover only part of it), and the
/// process heaps' committed size. A walk over the title's large views is
/// slow (`VirtualQuery` walks a view's pages), hence a thread and a switch.
#[cfg(feature = "diagnostics")]
pub(crate) fn census_start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    if std::env::var("VICTORY_MEMORY_CENSUS").as_deref() != Ok("1") {
        return;
    }
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("memory census".into()).spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(30));
            census();
        });
    });
}

#[cfg(feature = "diagnostics")]
fn census() {
    use std::collections::BTreeMap;
    use windows_sys::Win32::System::Memory::{
        GetProcessHeaps, GetWriteWatch, HeapSummary, HEAP_SUMMARY, MEM_COMMIT, MEM_IMAGE, MEM_MAPPED,
        MEM_PRIVATE, MEMORY_BASIC_INFORMATION, VirtualQuery,
    };
    let started = std::time::Instant::now();
    // Committed private bytes and reserved bytes by allocation base, and
    // the protection seen most.
    let mut private: BTreeMap<usize, (usize, usize, u32)> = BTreeMap::new();
    let (mut mapped, mut image) = (0usize, 0usize);
    let mut at = 0usize;
    loop {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) } == 0 {
            break;
        }
        let (base, size) = (info.BaseAddress as usize, info.RegionSize);
        if info.State == MEM_COMMIT {
            match info.Type {
                MEM_PRIVATE => {
                    let e = private.entry(info.AllocationBase as usize).or_default();
                    e.0 += size;
                    e.2 = info.Protect;
                }
                MEM_MAPPED => mapped += size,
                MEM_IMAGE => image += size,
                _ => {}
            }
        }
        if info.Type == MEM_PRIVATE {
            private.entry(info.AllocationBase as usize).or_default().1 += size;
        }
        match base.checked_add(size) {
            Some(next) if next > at => at = next,
            _ => break,
        }
    }
    let watched = |at: usize| {
        let (mut found, mut count, mut granularity) = (0usize, 1usize, 0u32);
        // SAFETY: room for one answer; no reset, so nothing changes.
        unsafe { GetWriteWatch(0, at as *const _, 4096, (&raw mut found).cast(), &mut count, &mut granularity) == 0 }
    };
    // Process heaps: their committed bytes (the host's own allocations,
    // ours and the C runtime's and the driver's, share them).
    let mut heaps = vec![std::ptr::null_mut(); 256];
    // SAFETY: room for `heaps.len()` handles.
    let n = (unsafe { GetProcessHeaps(heaps.len() as u32, heaps.as_mut_ptr()) } as usize).min(heaps.len());
    let mut heap_committed = 0usize;
    for &h in &heaps[..n] {
        let mut s = HEAP_SUMMARY { cb: size_of::<HEAP_SUMMARY>() as u32, ..Default::default() };
        // SAFETY: a heap handle of this process and a sized structure.
        if unsafe { HeapSummary(h, 0, &mut s) } != 0 {
            heap_committed += s.cbCommitted;
        }
    }
    let mb = |v: usize| v as f64 / 1e6;
    let total: usize = private.values().map(|e| e.0).sum();
    let in_watched: usize = private.iter().filter(|&(&b, e)| e.0 > 0 && watched(b)).map(|(_, e)| e.0).sum();
    // Allocations by reserved size: driver and runtime allocators reserve
    // in fixed sizes.
    let mut by_size: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    for e in private.values().filter(|e| e.0 > 0) {
        let s = by_size.entry(e.1).or_default();
        s.0 += 1;
        s.1 += e.0;
    }
    let mut sizes: Vec<_> = by_size.into_iter().collect();
    sizes.sort_by_key(|s| std::cmp::Reverse(s.1.1));
    let sizes: Vec<String> = sizes
        .iter()
        .take(12)
        .map(|(size, (count, committed))| format!("{count}x {:.1} MB reserved: {:.0} MB", mb(*size), mb(*committed)))
        .collect();
    let mut largest: Vec<_> = private.iter().filter(|e| e.1.0 > 0).collect();
    largest.sort_by_key(|e| std::cmp::Reverse(e.1.0));
    let largest: Vec<String> = largest
        .iter()
        .take(12)
        .map(|&(&b, &(c, r, p))| {
            format!("{b:#x} {:.0} of {:.0} MB prot {p:#x}{}", mb(c), mb(r), if watched(b) { " watched" } else { "" })
        })
        .collect();
    tracing::info!(
        "memory census: private committed {:.0} MB in {} allocations ({:.0} MB write-watched, process heaps {:.0} MB committed in {n}); mapped {:.0} MB, image {:.0} MB; walked in {} ms",
        mb(total),
        private.values().filter(|e| e.0 > 0).count(),
        mb(in_watched),
        mb(heap_committed),
        mb(mapped),
        mb(image),
        started.elapsed().as_millis()
    );
    tracing::info!("memory census: private by reserved size: {}", sizes.join(", "));
    tracing::info!("memory census: largest private allocations: {}", largest.join(", "));
    // The title's own allocations (host `VirtualAlloc`), by reserved size.
    let title: Vec<usize> = TITLE_ALLOCATIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().copied().collect();
    let mut title_sizes: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    for base in &title {
        if let Some(&(committed, reserved, _)) = private.get(base) {
            let s = title_sizes.entry(reserved).or_default();
            s.0 += 1;
            s.1 += committed;
        }
    }
    let title_total: usize = title_sizes.values().map(|s| s.1).sum();
    let mut title_sizes: Vec<_> = title_sizes.into_iter().collect();
    title_sizes.sort_by_key(|s| std::cmp::Reverse(s.1.1));
    let title_sizes: Vec<String> = title_sizes
        .iter()
        .take(8)
        .map(|(size, (count, committed))| format!("{count}x {:.1} MB reserved: {:.0} MB", mb(*size), mb(*committed)))
        .collect();
    tracing::info!(
        "memory census: the title's own VirtualAlloc: {:.0} MB committed in {} allocations: {}",
        mb(title_total),
        title.len(),
        title_sizes.join(", ")
    );
    // Buffer copies by the reserved size of the allocation holding them:
    // which sizes are the driver's memory for our copies.
    let (copies, [heaps, free, cooling]) = crate::shadow::census();
    // By reserved size: copies, their bytes, the allocations holding them
    // and those allocations' committed bytes.
    let mut held: BTreeMap<usize, (usize, usize, std::collections::BTreeSet<usize>)> = BTreeMap::new();
    let mut outside = 0usize;
    for &(at, len) in &copies {
        match private.range(..=at).next_back() {
            Some((&base, &(_, reserved, _))) if at < base + reserved => {
                let h = held.entry(reserved).or_default();
                h.0 += 1;
                h.1 += len;
                h.2.insert(base);
            }
            _ => outside += len,
        }
    }
    let held: Vec<String> = held
        .iter()
        .filter(|(_, h)| h.1 >= 4_000_000)
        .map(|(size, (n, bytes, bases))| {
            let committed: usize = bases.iter().map(|b| private[b].0).sum();
            format!(
                "{n} in {} of the {:.1} MB allocations: {:.0} MB of their {:.0} MB",
                bases.len(),
                mb(*size),
                mb(*bytes),
                mb(committed)
            )
        })
        .collect();
    tracing::info!(
        "memory census: buffer copies {} mapped, {:.0} MB: {}; {:.0} MB outside private memory; view-copy heaps {heaps} ({free} blocks free, {cooling} cooling)",
        copies.len(),
        mb(copies.iter().map(|c| c.1).sum()),
        held.join(", "),
        mb(outside)
    );
    // CPU buffers by the code that made them: how many, their bytes, and
    // the 32 MiB-class allocations (the driver's chunks) holding them.
    let mut buffers = CPU_BUFFERS.lock().unwrap_or_else(|e| e.into_inner());
    let holder = |at: usize| private.range(..=at).next_back().filter(|&(&b, e)| at < b + e.1 && e.0 > 0).map(|(&b, e)| (b, e.1));
    buffers.retain(|&at, _| holder(at).is_some());
    let mut by_caller: BTreeMap<String, (usize, usize, std::collections::BTreeSet<usize>)> = BTreeMap::new();
    for (&at, &(size, caller)) in buffers.iter() {
        let e = by_caller.entry(format!("{}:{}", caller.file().rsplit(['/', '\\']).next().unwrap_or(""), caller.line())).or_default();
        e.0 += 1;
        e.1 += size;
        if let Some((base, reserved)) = holder(at)
            && (30 << 20..40 << 20).contains(&reserved)
        {
            e.2.insert(base);
        }
    }
    drop(buffers);
    let mut by_caller: Vec<_> = by_caller.into_iter().collect();
    by_caller.sort_by_key(|c| std::cmp::Reverse(c.1.1));
    let callers: Vec<String> = by_caller
        .iter()
        .take(16)
        .map(|(at, (n, bytes, chunks))| format!("{at} {n}x {:.0} MB (in {} 32 MiB chunks)", mb(*bytes), chunks.len()))
        .collect();
    tracing::info!(
        "memory census: host lists live {}; host pipelines made {}, loaded {}; CPU buffers by maker: {}",
        LIVE_LISTS.load(Relaxed),
        crate::pipeline::host_counts().0,
        crate::pipeline::host_counts().1,
        callers.join(", ")
    );
    let mut probes: Vec<_> = PROBES.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(&c, &v)| (c, v)).collect();
    probes.sort_by_key(|p| std::cmp::Reverse(p.1.1));
    let probes: Vec<String> = probes
        .iter()
        .take(16)
        .map(|(c, (n, sum, jumps))| {
            format!("{}:{} {n}x {:+.0} MB ({jumps} jumps)", c.file().rsplit(['/', '\\']).next().unwrap_or(""), c.line(), *sum as f64 / 1e6)
        })
        .collect();
    tracing::info!("memory census: private commit across host calls: {}", probes.join(", "));
    let t = |c: usize, r: usize| {
        let (n, bytes) = &TEXTURES[c][r];
        format!("{}x {:.0} MB", n.load(Relaxed), mb(bytes.load(Relaxed) as usize))
    };
    tracing::info!(
        "memory census: host textures made: castable {} not resident, {} resident; plain {} not resident, {} resident",
        t(0, 0),
        t(0, 1),
        t(1, 0),
        t(1, 1)
    );
}

/// CPU buffers the host made (upload and shared), by mapped address: their
/// size and the code that asked (diagnostics, for the census). A buffer
/// made where a freed one was replaces its entry; entries over memory no
/// longer committed are dropped at each census.
#[cfg(feature = "diagnostics")]
type CpuBuffers = std::collections::BTreeMap<usize, (usize, &'static std::panic::Location<'static>)>;

#[cfg(feature = "diagnostics")]
static CPU_BUFFERS: std::sync::Mutex<CpuBuffers> = std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(feature = "diagnostics")]
pub(crate) fn note_cpu_buffer(at: usize, size: usize, caller: &'static std::panic::Location<'static>) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var("VICTORY_MEMORY_CENSUS").as_deref() == Ok("1")) {
        CPU_BUFFERS.lock().unwrap_or_else(|e| e.into_inner()).insert(at, (size, caller));
    }
}

/// A count of live objects of one kind (diagnostics, the memory census):
/// held by each, counted while it lives.
#[cfg(feature = "diagnostics")]
pub(crate) struct Live(&'static std::sync::atomic::AtomicUsize);

#[cfg(feature = "diagnostics")]
impl Live {
    pub(crate) fn new(count: &'static std::sync::atomic::AtomicUsize) -> Self {
        count.fetch_add(1, Relaxed);
        Self(count)
    }
}

#[cfg(feature = "diagnostics")]
impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

/// Host lists alive: two command allocators each, which keep the most
/// memory they ever recorded into.
#[cfg(feature = "diagnostics")]
pub(crate) static LIVE_LISTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Allocations the title made through the host's `VirtualAlloc` (bases),
/// for the census (diagnostics): its private memory outside XMem.
#[cfg(feature = "diagnostics")]
static TITLE_ALLOCATIONS: std::sync::Mutex<std::collections::BTreeSet<usize>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The title reserved (`live`) or released the allocation at `base`.
#[cfg(feature = "diagnostics")]
pub fn title_allocation(base: usize, live: bool) {
    let mut set = TITLE_ALLOCATIONS.lock().unwrap_or_else(|e| e.into_inner());
    if live {
        set.insert(base);
    } else {
        set.remove(&base);
    }
}

/// Runs `f`, a host call that may make the driver take memory, and (with
/// the memory census on) charges the change in private commit across it to
/// the caller. Probed calls then run one at a time (slower); other
/// threads' unprobed changes in the same window are still charged, so only
/// large sums and jumps of a chunk or more say who takes memory.
#[cfg_attr(feature = "diagnostics", track_caller)]
#[inline]
pub(crate) fn probe<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(feature = "diagnostics")]
    if census_on() {
        let caller = std::panic::Location::caller();
        // One probed call at a time, so that a chunk the driver takes is
        // charged to one call; a probed call inside another runs unprobed.
        thread_local!(static IN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        if IN.get() {
            return f();
        }
        let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        IN.set(true);
        let before = private_commit();
        let out = f();
        let delta = private_commit() as i64 - before as i64;
        IN.set(false);
        drop(one);
        let mut probes = PROBES.lock().unwrap_or_else(|e| e.into_inner());
        let e = probes.entry(caller).or_default();
        e.0 += 1;
        e.1 += delta;
        if delta >= 16 << 20 {
            e.2 += 1;
        }
        return out;
    }
    f()
}

#[cfg(feature = "diagnostics")]
fn census_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_MEMORY_CENSUS").as_deref() == Ok("1"))
}

/// Calls, summed private-commit change and jumps of 16 MiB or more, by the
/// code that made a probed host call (diagnostics, for the census).
#[cfg(feature = "diagnostics")]
type Probes = std::collections::HashMap<&'static std::panic::Location<'static>, (u64, i64, u64)>;

#[cfg(feature = "diagnostics")]
static PROBES: std::sync::LazyLock<std::sync::Mutex<Probes>> = std::sync::LazyLock::new(Default::default);

/// The process's private commit (PagefileUsage), in bytes.
#[cfg(feature = "diagnostics")]
fn private_commit() -> usize {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain data filled in by the query.
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    // SAFETY: our own process and an out structure of the given size.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, size_of_val(&c) as u32) };
    c.PagefileUsage
}

/// Host textures made, by [castable, plain] and then [not resident,
/// resident]: how many and their bytes (diagnostics, for the census).
#[cfg(feature = "diagnostics")]
static TEXTURES: [[(std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64); 2]; 2] = [const { [const { (std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)) }; 2] }; 2];

#[cfg(feature = "diagnostics")]
pub(crate) fn note_texture(castable: bool, resident: bool, bytes: u64) {
    let t = &TEXTURES[usize::from(!castable)][usize::from(resident)];
    t.0.fetch_add(1, Relaxed);
    t.1.fetch_add(bytes, Relaxed);
}
