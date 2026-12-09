//! Diagnostics: where the submission copies of title memory go (which
//! ranges, how often, of what memory) and what limits their rate, logged
//! with the frame-rate line. `VICTORY_COPY_MODE=plain` copies without the
//! mapped-page guard, `none` skips the copies (both for timing only).

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Counters since the last line.
#[derive(Clone, Copy, Debug)]
pub(crate) enum C {
    Submissions,
    Copies,
    CopyBytes,
    Refreshes,
    RefreshBytes,
    Skipped,
    SkippedBytes,
    Runs,
    RunUs,
    Queries,
    QueryUs,
    MoveUs,
    Unmapped,
    /// Write-watch askings and their time.
    Watches,
    WatchUs,
    /// Bytes of watched ranges checked, and of those found unchanged.
    Checked,
    Unchanged,
    /// Copies that met an unmapped page.
    Fallbacks,
    /// Writes taken by the guard on view memory.
    GuardFaults,
    /// Texture bytes detiled after a watched write; hashed; detiled after a
    /// hash change.
    TexWatched,
    TexHashed,
    TexChanged,
    /// Copy-back: bytes of pieces the GPU changed, and microseconds in the
    /// comparison, title reads, merges, title writes and the final watch.
    BackDiffBytes,
    BackCompareUs,
    BackReadUs,
    BackMergeUs,
    BackWriteUs,
    BackWatchUs,
    /// Of the title writes: opening the guards (`watch::gpu_writing`), the
    /// copy itself, closing them.
    BackOpenUs,
    BackCopyUs,
    BackCloseUs,
    /// Of the title writes of marked pages: opening the guards, the put,
    /// and diagnostics' own notes (writer, trail, write-back counts).
    MarkedOpenUs,
    MarkedPutUs,
    MarkedDiagUs,
    /// Time in the kernel's write-watch answers, in the view check of the
    /// guard, in protecting; bytes and time of copies of memory neither
    /// watched nor guarded (copied whole).
    KernelUs,
    ViewQueryUs,
    ProtectUs,
    WholeBytes,
    WholeUs,
    /// Snapshots of ranges shaders write (bytes, time); page faults while
    /// preparing submissions and while copying back.
    SnapshotBytes,
    SnapshotUs,
    FaultsPrep,
    FaultsBack,
    /// Of the faults in refresh copies: those reading title memory (each
    /// 4 KiB page touched first), and those in the copy after (writing the
    /// host copy). Other threads' faults meanwhile count too.
    CopyFaultsTitle,
    CopyFaultsCopy,
    /// Of the 4 KiB pages refresh copies touch, those out of the working
    /// set just before ([`pages_out`]): title memory read, the host copy
    /// written on its first refresh, and on a later one.
    CopyOutTitle,
    /// Of those title pages: disk loads left them without bytes (read from
    /// the load, no fault); in the working set at an earlier refresh (left
    /// it since: trimmed or mapped again); never seen in it.
    CopyOutLazy,
    CopyOutLeft,
    CopyOutNever,
    CopyOutFirst,
    CopyOutLater,
    /// Time reading pages disk loads left without bytes from their loads
    /// (`watch::read_lazy`), inside copies.
    LazyReadUs,
    /// Pages marked changed because a write landed on another mapping of
    /// them.
    AliasMarks,
    /// Time in the guard handler; protection changes making pages read-only
    /// (calls, pages) and giving write access back (pages).
    HandlerUs,
    ProtectCalls,
    ProtectPages,
    OpenPages,
    /// Tracked pages written (distinct, per frame), and of those the ones
    /// written the frame before too.
    WrittenPages,
    WrittenAgain,
    /// In change checks: time asking the runtime for other mappings, and
    /// waiting for the guard lock.
    AliasUs,
    GuardWaitUs,
    /// Preparing submissions: refresh batches done (copies and change
    /// checks); time in each kind of step (a step that flushes the batch
    /// counts that too); texture uploads for heaps; state preludes.
    FlushUs,
    StepRefreshUs,
    StepCopyUs,
    StepWorkUs,
    StepGpuWriteUs,
    StepTextureUs,
    StepHeapUs,
    StepMemoryUs,
    UploadsUs,
    PreludeUs,
    /// Copying back: bytes of copies compared with their snapshots, and
    /// the time.
    CompareBytes,
    CompareUs,
    /// Copying back pages shaders marked as written through views: pages
    /// compared, bytes written back, the time; pages that kept the title's
    /// bytes (it wrote them, their bytes from before unknown); pages whose
    /// bytes the title's first write saved.
    MarkedPages,
    MarkedBytes,
    MarkedUs,
    MarkedKept,
    SavedPages,
    /// Preparing submissions, the parts outside the steps: title heaps
    /// mirrored, host textures touched, the last refresh batch, residency,
    /// written-pages read-backs; and the whole preparing.
    SyncHeapsUs,
    TouchUs,
    LastFlushUs,
    ResidentUs,
    MarksUs,
    /// Preparing, untimed before: the journal entry, conversion lists
    /// recorded, in-place pages filled and lent.
    JournalUs,
    ConvertUs,
    LendUs,
    /// Preparing, untimed before: in-place written ranges and their
    /// probes, the memory-wait check, the list to video-memory copies.
    InPlaceWrittenUs,
    MemoryWaitsUs,
    ToVideoUs,
    /// `run_deferred` whole, of which the steps are parts.
    DeferredUs,
    /// Why title copies changed (each a page-table rewrite later), by
    /// [`crate::shadow::Why`], in its order.
    GenWhy0,
    GenWhy1,
    GenWhy2,
    GenWhy3,
    GenWhy4,
    GenWhy5,
    GenWhy6,
    GenWhy7,
    /// Of lending: the lists' in-place ranges collected (ranges, time), and
    /// their pages disk loads left without bytes filled (time).
    LendRanges,
    LendCollectUs,
    LendFillUs,
    /// Inside `inplace::lend`: let-go uses handed in, the wait for the
    /// sections lock, the walk over their pages, the pass over the views,
    /// reading and lending pages, microseconds.
    LendUses,
    LendLockUs,
    LendWalkUs,
    LendViewsUs,
    LendReadUs,
    /// Of title-memory steps (`memory::prepare`): every buffer copied for
    /// shown sections, missed ranges covered, page tables rewritten (calls,
    /// time), copies added to the batch (copies, time).
    MemEagerUs,
    MemCoverUs,
    MemRewrites,
    MemRewriteUs,
    MemAdded,
    MemAddUs,
    /// Of page-table rewrites: placing (`table_and_places`), copying the
    /// table into its buffer (time, dwords).
    MemPlaceUs,
    MemTableUs,
    MemTableDwords,
    /// Of page-table rewrites: the copies collected and their views made,
    /// the sections shown and their views (microseconds).
    MemCopiesUs,
    MemShownUs,
    PrepareUs,
    /// Title heap slots synced (their page written), and of all mirrored
    /// slots those made again.
    SyncSlots,
    SyncMade,
    /// Of [C::SyncHeapsUs]: checking the written slots' records, and making
    /// the changed ones.
    SyncScanUs,
    SyncMakeUs,
    /// Of [C::SyncMakeUs]: slots made, and the wait for a heap's made-slot
    /// lock (title threads hold it too).
    SyncOwnMade,
    SyncMadeWaitUs,
    /// Title heaps mirrored beside the running submission, before the wait
    /// for it (not part of preparing's serial path).
    SyncHeapsEarlyUs,
    /// Refresh batches: time bringing ranges up to date where no shader
    /// writes, and under ranges shaders write.
    UpdateFreeUs,
    UpdateBusyUs,
    /// Refresh batches done, and title writes that made the submission's
    /// copies due again.
    BatchFlushes,
    BatchInvalidations,
    /// Refreshes skipped (nothing changed in the range), refreshes run, and
    /// their time in nanoseconds (most take under a microsecond).
    CleanSkips,
    Updates,
    UpdateNs,
    /// Ranges shaders write that updates looked through, and the time
    /// finding those over the range.
    PendingScanned,
    PendingUs,
    /// Pages given to copy by change checks (a page counts each time), those
    /// of them covered only in part by the range asked (they stay changed,
    /// so the next check copies them again), whole ones that could not be
    /// guarded (they stay changed too), and the distinct pages of each frame.
    TakenPages,
    PartPages,
    UnguardedPages,
    DistinctTakenPages,
    /// Pages a copy-back found written by the title while they were open
    /// for its put ([`crate::watch::written_while_open`]).
    WrittenWhileOpen,
    /// Lazy copy-back: pages (with their aliases) left owing what shaders
    /// wrote, and owed pages filled since (by a touch, our write or a
    /// remap).
    OwedPages,
    OwedFilled,
    /// Of those, filled by a title thread's fault: reading the page,
    /// writing it (the rest: our own code taking the page).
    OwedFilledRead,
    OwedFilledWrite,
    /// Pages a disk load left without bytes, filled through a view of ours
    /// of their section before they open, and filled once open (memory no
    /// such view shows).
    FillsBeside,
    FillsInPlace,
    /// The title asking its fences how far the GPU is (completed values),
    /// and waiting for one (events): how often it needs GPU results, against
    /// submissions (`mem_opti.md` phase 3).
    FenceReads,
    FenceWaits,
    /// With `VICTORY_COUNT_CHANGED=1`: bytes refreshes copied and compared
    /// with what the copy held, and the bytes of the 64-byte chunks, 4 KiB
    /// and 64 KiB pages among them that differ: how much finer tracking or
    /// a changed-bytes upload would leave to move.
    ChangedCompared,
    Changed64B,
    Changed4K,
    Changed64K,
    /// The heaps step: heaps whose slots were walked again for the ranges
    /// they reach (a view changed), the time that took, then the ranges
    /// added to the batch and their bytes (the rest of the step is the
    /// batch it flushes).
    HeapWalks,
    HeapWalkUs,
    HeapRanges,
    HeapRangeBytes,
    /// With `VICTORY_MERGE=1`: title lists held back to run with the next.
    MergedLists,
    /// Copy-back, the parts outside marked pages: declared ranges copied
    /// back or kept, writes in place told to trackers (time, pages), and the
    /// lists' work after it (time).
    BackRangesUs,
    InPlaceUs,
    InPlacePages,
    BackAfterUs,
    /// Marked pages by kind: shown by several copies marked together,
    /// merged with the title's writes, in a pool of the runtime's, and left
    /// owing with no protection change (this copy owed them already).
    MarkedShared,
    MarkedMerged,
    MarkedPool,
    OwedAgain,
    /// The GPU part of waited submissions (`host.rs`'s bracket): recording
    /// our lists after preparing, from the first execute to the card's
    /// start; on the card, the title's runs, the run of the upload list
    /// (with its waits for the copy and compute queues), the copies to
    /// video memory first and the written-pages read-back last; from the
    /// card's end to the wake; submissions timed.
    GpuRecordUs,
    GpuLaunchUs,
    GpuCardUs,
    GpuUploadRunUs,
    /// Of the upload run, where other queues have work: before it (the
    /// prelude of the run), and the wait for them (copies, GPU detiling).
    GpuPreludeUs,
    GpuSideQueuesUs,
    /// And from then to the upload list's first command (the card waiting
    /// before it starts).
    GpuUploadWaitUs,
    /// Of the upload list: textures' updates, their moves to the
    /// shader-readable state (and how many), the rest between, and what
    /// closing it added.
    GpuUploadWorkUs,
    GpuUploadReadableUs,
    GpuUploadTextures,
    GpuUploadOtherUs,
    GpuUploadCloseUs,
    /// Calls that sent title runs (groups after the upload run).
    GpuTitleExecutes,
    GpuToVideoUs,
    GpuTailUs,
    GpuWakeUs,
    /// From the launch to the wake: wall time, and the processor time of
    /// this process (all its threads) and of the other processes.
    GpuWindowUs,
    GpuProcessCpuUs,
    GpuOthersCpuUs,
    /// `VICTORY_PROBE_OVERLAP` (`crate::overlapprobe`): submissions
    /// prepared, their preparing, the wait before it, the preparing before
    /// the first step over the last submission's writes, the smaller of
    /// that and the wait, and submissions with such a step; then those
    /// steps and their bytes by kind.
    OverlapSubmissions,
    OverlapPreparedUs,
    OverlapWaitUs,
    OverlapFreeUs,
    OverlapGainUs,
    OverlapHitSubmissions,
    OverlapRefreshHits,
    OverlapRefreshBytes,
    OverlapCopyHits,
    OverlapCopyBytes,
    OverlapSnapshotHits,
    OverlapSnapshotBytes,
    /// `VICTORY_OVERLAP` (`crate::overlap`): submissions prepared early,
    /// and not though one ran, by why (its shaders wrote through the page
    /// table, or views of a heap its list did not name; it named their
    /// lists); preparing before the wait, the wait; waits by reason.
    OverlapEarly,
    OverlapNeverTable,
    OverlapNeverViews,
    OverlapNeverList,
    OverlapEarlyUs,
    OverlapLandUs,
    OverlapByRefresh,
    OverlapBySnapshot,
    OverlapByCopy,
    OverlapByTexture,
    OverlapByTable,
    OverlapByEnd,
    GpuBracketed,
}
const COUNTERS: usize = C::GpuBracketed as usize + 1;
static COUNT: [AtomicU64; COUNTERS] = [const { AtomicU64::new(0) }; COUNTERS];

pub(crate) fn add(c: C, n: u64) {
    COUNT[c as usize].fetch_add(n, Relaxed);
}

/// The counters of title copies changed, by [`crate::shadow::Why`].
pub(crate) const GEN_WHY: [C; 8] =
    [C::GenWhy0, C::GenWhy1, C::GenWhy2, C::GenWhy3, C::GenWhy4, C::GenWhy5, C::GenWhy6, C::GenWhy7];

/// A counter's value now (tests: other tests only add to it).
#[cfg(test)]
pub(crate) fn count(c: C) -> u64 {
    COUNT[c as usize].load(Relaxed)
}

/// Page faults (every thread's) while each timer ran ([`crate::watch::Timed`]),
/// by timer: which of our steps the faults coincide with.
static FAULTS_IN: [AtomicU64; COUNTERS] = [const { AtomicU64::new(0) }; COUNTERS];

static FAULT_NAMES: [std::sync::OnceLock<C>; COUNTERS] = [const { std::sync::OnceLock::new() }; COUNTERS];

pub(crate) fn add_faults(c: C, n: u64) {
    FAULT_NAMES[c as usize].get_or_init(|| c);
    FAULTS_IN[c as usize].fetch_add(n, Relaxed);
}

/// Recording on the title's threads (`list::with_state`): state calls, then
/// draws and dispatches; each a count, nanoseconds, and of those the
/// nanoseconds spent waiting for the list's state.
static RECORDED: [[AtomicU64; 3]; 2] = [const { [const { AtomicU64::new(0) }; 3] }; 2];

pub(crate) fn recorded(took: std::time::Duration, waiting: std::time::Duration, draw: bool) {
    let r = &RECORDED[usize::from(draw)];
    r[0].fetch_add(1, Relaxed);
    r[1].fetch_add(took.as_nanos() as u64, Relaxed);
    r[2].fetch_add(waiting.as_nanos() as u64, Relaxed);
}

/// Parts of recording a draw or dispatch (`draw.rs`), summed over the
/// title's threads; [`Rec::Tables`] and [`Rec::HeapTextures`] are within
/// [`Rec::Bind`], [`Rec::Readable`] mostly within [`Rec::Tables`].
#[derive(Clone, Copy)]
pub(crate) enum Rec {
    /// Finding the host pipeline (`pipeline::host_pipeline`).
    Pipeline,
    /// `State::bind`: heaps, root signature, pipeline, tables, user data.
    Bind,
    /// `State::tables`: the views of the tables a shader reads.
    Tables,
    /// `readable`: textures a view reads made readable.
    Readable,
    /// `serve_textures` for shaders reading the heap by index.
    HeapTextures,
    /// Diagnostics probes and notes of captured frames.
    Probes,
    /// `State::execute_indirect`, whole.
    Indirect,
    /// In `State::execute_indirect`: its records and count word brought up
    /// to date from title memory.
    IndirectRefresh,
    /// In `State::execute_indirect`: the records' clamp (`indirect::bound`).
    IndirectClamp,
    /// In `State::tables`: grouping the slots and reading tables the host
    /// heap covers (`read_through_table`).
    TablesSlots,
    /// In `State::tables`: each entry of a table the host heap covers
    /// (`table_entry`: its view mirrored, made readable).
    TablesEntries,
    /// In `State::tables`: tables made afresh in dynamic slots.
    TablesFresh,
}

const RECS: usize = 12;

/// Per [`Rec`]: count, nanoseconds.
static REC: [[AtomicU64; 2]; RECS] = [const { [const { AtomicU64::new(0) }; 2] }; RECS];

/// Counts the time until it is dropped as part `.0` of recording.
pub(crate) struct RecTimer(Rec, std::time::Instant);

/// Times part `part` of recording a draw or dispatch until the result is
/// dropped.
pub(crate) fn rec(part: Rec) -> RecTimer {
    RecTimer(part, std::time::Instant::now())
}

impl Drop for RecTimer {
    fn drop(&mut self) {
        let r = &REC[self.0 as usize];
        r[0].fetch_add(1, Relaxed);
        r[1].fetch_add(self.1.elapsed().as_nanos() as u64, Relaxed);
    }
}

/// Heap slots made (again) by view kind (`View::kind`): count, microseconds.
static MADE: [[AtomicU64; 2]; 8] = [const { [const { AtomicU64::new(0) }; 2] }; 8];

/// A heap slot of view kind `kind` was made in `us`.
pub(crate) fn made(kind: usize, us: u64) {
    if let Some([n, t]) = MADE.get(kind) {
        n.fetch_add(1, Relaxed);
        t.fetch_add(us, Relaxed);
    }
}

/// Parts of making placed buffer views (kind 4) and buffer views at
/// large, nanoseconds: making the descriptor, the heap's bindless record,
/// the slot's held resource; `shadow::for_view` (all buffer views), and
/// copies of single views made (count, time).
pub(crate) const PART_MAKE: usize = 0;
pub(crate) const PART_VIEWED: usize = 1;
pub(crate) const PART_KEEP: usize = 2;
pub(crate) const PART_FOR_VIEW: usize = 3;
pub(crate) const PART_EXACT_N: usize = 4;
pub(crate) const PART_EXACT: usize = 5;
/// Waiting for the view list's lock (`descriptor::VIEWS`), nanoseconds.
pub(crate) const PART_VIEWS_WAIT: usize = 6;
/// Waiting for a host heap's made-slot lock (`HostHeap::made`), nanoseconds.
pub(crate) const PART_MADE_WAIT: usize = 7;
/// Table reads of slots ready from the record they hold, without the
/// made-slot lock (`HostHeap::ready`): a count.
pub(crate) const PART_READY: usize = 8;
/// Reads that took the made-slot lock, by what they found: made from the
/// record already, made now, a table's slot past the host's, no view.
pub(crate) const PART_SLOW_DONE: usize = 9;
pub(crate) const PART_SLOW_MADE: usize = 10;
pub(crate) const PART_SLOW_PAST: usize = 11;
pub(crate) const PART_SLOW_NONE: usize = 12;
/// The made-slot lock held while making a slot, nanoseconds.
pub(crate) const PART_MADE_HELD: usize = 13;
/// Waiting for the title buffers' lock (`shadow::buffers`), nanoseconds.
pub(crate) const PART_BUFFERS_WAIT: usize = 14;
/// Of [`PART_EXACT`]: placing the copy's buffer, and making the copy
/// (`Shadow::new`: its watch and marks), nanoseconds.
pub(crate) const PART_EXACT_PLACE: usize = 15;
pub(crate) const PART_EXACT_NEW: usize = 16;
/// Of making any copy (`Shadow::new`): its watch (`watch::track`), and its
/// marks, nanoseconds.
pub(crate) const PART_NEW_TRACK: usize = 17;
pub(crate) const PART_NEW_MARKS: usize = 18;
/// Of [`PART_NEW_TRACK`]: asking whether the memory is watched
/// (`GetWriteWatch`), and what it is (`VirtualQuery`), nanoseconds.
pub(crate) const PART_TRACK_WATCHED: usize = 19;
pub(crate) const PART_TRACK_QUERY: usize = 20;
/// Other `VirtualQuery` users that may run each frame: title copies'
/// commit checks (`texture::committed`), and the page-table misses'
/// regions (`memory::query`), nanoseconds.
pub(crate) const PART_QUERY_COMMITTED: usize = 21;
pub(crate) const PART_QUERY_MISSED: usize = 22;
static PARTS: [AtomicU64; 23] = [const { AtomicU64::new(0) }; 23];

pub(crate) fn part(i: usize, n: u64) {
    PARTS[i].fetch_add(n, Relaxed);
}

/// How copies run: 0 guarded (the default), 1 plain, 2 not at all.
pub(crate) fn mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_COPY_MODE").as_deref() {
        Ok("plain") => 1,
        Ok("none") => 2,
        _ => 0,
    })
}

/// `VICTORY_COPY_WORKING_SET=1`: refresh copies ask which of their pages are
/// out of the working set ([`pages_out`]); it doubles preparing time.
/// `VICTORY_COUNT_CHANGED=1`: refreshes compare what they copy with what
/// the copy held (`C::ChangedCompared`); a copy of each refreshed range
/// first, so preparing is slower.
pub(crate) fn changed_probe() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_COUNT_CHANGED").is_ok_and(|v| v == "1"))
}

/// Counts a refresh of title address `from`: `was` the copy's bytes
/// before, `now` after.
pub(crate) fn count_changed(from: usize, was: &[u8], now: &[u8]) {
    add(C::ChangedCompared, now.len() as u64);
    for (unit, c) in [(64, C::Changed64B), (0x1000, C::Changed4K), (0x10000, C::Changed64K)] {
        add(c, differing(from, was, now, unit) as u64);
    }
}

/// Bytes of the `unit`-aligned blocks (by title address, cut to the range)
/// where `was` and `now` differ, for a range starting at `from`.
fn differing(from: usize, was: &[u8], now: &[u8], unit: usize) -> usize {
    let mut bytes = 0;
    let mut i = 0;
    while i < now.len() {
        let end = ((from + i) / unit * unit + unit - from).min(now.len());
        if was[i..end] != now[i..end] {
            bytes += end - i;
        }
        i = end;
    }
    bytes
}

pub(crate) fn working_set_probe() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_COPY_WORKING_SET").is_ok_and(|v| v == "1"))
}

/// Per source range (start, length): copies, bytes, microseconds, memory type.
type Ranges = HashMap<(usize, usize), (u64, u64, u64, u32)>;
static RANGES: Mutex<Option<Ranges>> = Mutex::new(None);

/// A refresh of the host copy of `[src, src + len)` (memory type `kind`)
/// copied `bytes` in `us`.
pub(crate) fn range(src: usize, len: usize, bytes: u64, us: u64, kind: u32) {
    let mut map = RANGES.lock().unwrap_or_else(|e| e.into_inner());
    let e = map
        .get_or_insert_with(HashMap::new)
        .entry((src, len))
        .or_insert((0, 0, 0, kind));
    e.0 += 1;
    e.1 += bytes;
    e.2 += us;
}

/// Snapshot bytes per host copy (its title start and length).
static SNAPSHOTS: Mutex<Option<HashMap<(u64, u64), u64>>> = Mutex::new(None);

/// A snapshot of `bytes` of the copy of `[start, start + len)`.
/// Emulated mesh batches by where in our code the call that ended each
/// was recorded: (batches, calls).
type Ended = HashMap<(&'static str, u32), (u64, u64)>;
static MESH_FLUSHES: Mutex<Option<Ended>> = Mutex::new(None);

/// A batch of `calls` emulated mesh calls ran, ended by a call recorded at
/// `at` (`crate::draw::State::flush_mesh`).
pub(crate) fn mesh_flush(at: &'static std::panic::Location<'static>, calls: u64) {
    let mut map = MESH_FLUSHES.lock().unwrap_or_else(|e| e.into_inner());
    let e = map.get_or_insert_with(HashMap::new).entry((at.file(), at.line())).or_default();
    e.0 += 1;
    e.1 += calls;
}

/// Commit checks (`crate::texture::committed`) by the line that asked:
/// (nanoseconds, calls).
static COMMIT_CHECKS: Mutex<Option<Ended>> = Mutex::new(None);

/// A commit check asked at `at` took `ns`.
pub(crate) fn commit_check(at: &'static std::panic::Location<'static>, ns: u64) {
    let mut map = COMMIT_CHECKS.lock().unwrap_or_else(|e| e.into_inner());
    let e = map.get_or_insert_with(HashMap::new).entry((at.file(), at.line())).or_default();
    e.0 += ns;
    e.1 += 1;
}

pub(crate) fn snapshot(start: u64, len: u64, bytes: u64) {
    *SNAPSHOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .entry((start, len))
        .or_default() += bytes;
}

/// Our process's working set, bytes.
fn working_set() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.WorkingSetSize as u64
}

/// Our process's hard page faults so far (read from disk or the page
/// file), from the system's process list: `HardFaultCount` at +0x10 of
/// each entry, the process id at +0x50.
fn hard_faults() -> u64 {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(class: u32, info: *mut u8, len: u32, ret: *mut u32) -> i32;
    }
    const PROCESSES: u32 = 5;
    let id = std::process::id() as usize;
    let mut buf = vec![0u8; 4 << 20];
    let mut ret = 0;
    // SAFETY: a buffer of that length.
    if unsafe { NtQuerySystemInformation(PROCESSES, buf.as_mut_ptr(), buf.len() as u32, &mut ret) } < 0 {
        return 0;
    }
    let mut at = 0usize;
    loop {
        let entry = &buf[at..];
        let next = u32::from_le_bytes(entry[0..4].try_into().unwrap_or_default()) as usize;
        let pid = usize::from_le_bytes(entry[0x50..0x58].try_into().unwrap_or_default());
        if pid == id {
            return u64::from(u32::from_le_bytes(entry[0x10..0x14].try_into().unwrap_or_default()));
        }
        if next == 0 || at + next + 0x58 > buf.len() {
            return 0;
        }
        at += next;
    }
}

pub(crate) fn page_faults() -> u64 {
    // Wine leaves the count 0, and the query costs ~36 us there: with two
    // a `watch::Timed`, tens of thousands a frame, the timing inflated the
    // preparing it measured. Asked once; never again if the process has
    // no faults to report.
    static COUNTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*COUNTED.get_or_init(|| query_page_faults() != 0) {
        return 0;
    }
    query_page_faults()
}

fn query_page_faults() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    u64::from(c.PageFaultCount)
}

/// The 4 KiB pages of `[from, to)` not in our working set now: a touch of
/// each faults (zero-filled on first touch, or brought back from the
/// standby or modified lists after a trim). Asked of the system for those
/// pages alone, unlike [`page_faults`], which counts every thread's.
pub(crate) fn pages_out(from: usize, to: usize) -> u64 {
    out_pages(from, to).len() as u64
}

/// [`pages_out`]: their addresses.
pub(crate) fn out_pages(from: usize, to: usize) -> Vec<usize> {
    use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // (address, attributes), attributes bit 0 the page is valid (resident
    // in the working set).
    let mut out = Vec::new();
    let mut entries = [[0usize; 2]; 1024];
    let mut page = from & !0xfff;
    while page < to {
        let n = ((to - page).div_ceil(0x1000)).min(entries.len());
        for (i, e) in entries[..n].iter_mut().enumerate() {
            *e = [page + i * 0x1000, 0];
        }
        // SAFETY: our own process and `n` entries of the documented layout.
        let ok = unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), entries.as_mut_ptr().cast(), (n * size_of::<[usize; 2]>()) as u32) };
        if ok == 0 {
            return out;
        }
        out.extend(entries[..n].iter().filter(|e| e[1] & 1 == 0).map(|e| e[0]));
        page += n * 0x1000;
    }
    out
}
/// Logs the counters per frame over `frames` frames, and the ranges that
/// took most bytes.
pub(crate) fn log(frames: f64) {
    static FAULTS: AtomicU64 = AtomicU64::new(0);
    let faults = page_faults();
    let faults = faults - FAULTS.swap(faults, Relaxed).min(faults);
    let c: Vec<f64> = COUNT
        .iter()
        .map(|a| a.swap(0, Relaxed) as f64 / frames)
        .collect();
    let mb = |v: f64| v / 1e6;
    let ms = |v: f64| v / 1e3;
    tracing::info!(
        "copies per frame: {:.1} submissions, title fences {:.0} read {:.0} waited on; {:.0} title copies {:.1} MB; {:.0} refreshes {:.1} MB, \
         {:.0} skipped {:.1} MB; {:.0} runs {:.1} ms; {:.0} queries {:.2} ms, moves {:.2} ms, \
         {:.2} MB unmapped; {:.0} page faults; {:.0} watches {:.2} ms, {:.1} MB checked, {:.1} MB \
         unchanged; {:.1} fallbacks; {:.0} guard faults; textures {:.1} MB watched and \
         changed, {:.1} MB hashed, {:.1} MB of them changed; watch time: kernel {:.1} ms, view queries {:.1} ms, protecting {:.1} ms; copied whole (not tracked) {:.1} MB in {:.1} ms; snapshots {:.1} MB in {:.1} ms; page faults {:.0} preparing (with VICTORY_COPY_WORKING_SET: {:.0} reading title memory, {:.0} writing copies in refreshes; pages out of the working set: {:.0} of title memory ({:.0} left by loads without bytes, {:.0} in it at an earlier refresh, {:.0} never seen in it), {:.0} of copies on their first refresh, {:.0} later), {:.0} copying back; {:.0} tracked pages marked through another mapping; \
         guards: {:.2} ms in the handler, {:.0} protect calls for {:.0} pages, {:.0} pages opened; \
         {:.0} tracked pages written ({:.0} of them the frame before too); change checks: {:.1} ms \
         asking for other mappings, {:.1} ms waiting for the guard lock; preparing: {:.1} ms in \
         refresh batches, steps (each with the batch it flushes): refresh {:.1} ms, copy {:.1} ms, \
         work {:.1} ms, GPU writes {:.1} ms, textures {:.1} ms, heaps {:.1} ms, title memory {:.1} ms; \
         heap texture uploads {:.1} ms, state preludes {:.1} ms, heaps synced {:.1} ms, textures touched {:.1} ms, last batch {:.1} ms, residency {:.1} ms, mark reads {:.1} ms, in all {:.1} ms; heap slots synced {:.0} (checked in {:.1} ms), \
         made {:.0} (in {:.1} ms; by the sync {:.0}, waiting for the lock {:.1} ms); refreshes free {:.1} ms, busy {:.1} ms; copying back compared {:.1} MB          in {:.1} ms; marked pages: {:.0} compared, {:.1} MB written back in {:.1} ms, {:.0} kept the title's, {:.0} saved; working set {:.0} MB, \
         {:.0} hard faults; lazy reads {:.1} ms",
        c[C::Submissions as usize],
        c[C::FenceReads as usize],
        c[C::FenceWaits as usize],
        c[C::Copies as usize],
        mb(c[C::CopyBytes as usize]),
        c[C::Refreshes as usize],
        mb(c[C::RefreshBytes as usize]),
        c[C::Skipped as usize],
        mb(c[C::SkippedBytes as usize]),
        c[C::Runs as usize],
        ms(c[C::RunUs as usize]),
        c[C::Queries as usize],
        ms(c[C::QueryUs as usize]),
        ms(c[C::MoveUs as usize]),
        mb(c[C::Unmapped as usize]),
        faults as f64 / frames,
        c[C::Watches as usize],
        ms(c[C::WatchUs as usize]),
        mb(c[C::Checked as usize]),
        mb(c[C::Unchanged as usize]),
        c[C::Fallbacks as usize],
        c[C::GuardFaults as usize],
        mb(c[C::TexWatched as usize]),
        mb(c[C::TexHashed as usize]),
        mb(c[C::TexChanged as usize]),
        ms(c[C::KernelUs as usize]),
        ms(c[C::ViewQueryUs as usize]),
        ms(c[C::ProtectUs as usize]),
        mb(c[C::WholeBytes as usize]),
        ms(c[C::WholeUs as usize]),
        mb(c[C::SnapshotBytes as usize]),
        ms(c[C::SnapshotUs as usize]),
        c[C::FaultsPrep as usize],
        c[C::CopyFaultsTitle as usize],
        c[C::CopyFaultsCopy as usize],
        c[C::CopyOutTitle as usize],
        c[C::CopyOutLazy as usize],
        c[C::CopyOutLeft as usize],
        c[C::CopyOutNever as usize],
        c[C::CopyOutFirst as usize],
        c[C::CopyOutLater as usize],
        c[C::FaultsBack as usize],
        c[C::AliasMarks as usize],
        ms(c[C::HandlerUs as usize]),
        c[C::ProtectCalls as usize],
        c[C::ProtectPages as usize],
        c[C::OpenPages as usize],
        c[C::WrittenPages as usize],
        c[C::WrittenAgain as usize],
        ms(c[C::AliasUs as usize]),
        ms(c[C::GuardWaitUs as usize]),
        ms(c[C::FlushUs as usize]),
        ms(c[C::StepRefreshUs as usize]),
        ms(c[C::StepCopyUs as usize]),
        ms(c[C::StepWorkUs as usize]),
        ms(c[C::StepGpuWriteUs as usize]),
        ms(c[C::StepTextureUs as usize]),
        ms(c[C::StepHeapUs as usize]),
        ms(c[C::StepMemoryUs as usize]),
        ms(c[C::UploadsUs as usize]),
        ms(c[C::PreludeUs as usize]),
        ms(c[C::SyncHeapsUs as usize]),
        ms(c[C::TouchUs as usize]),
        ms(c[C::LastFlushUs as usize]),
        ms(c[C::ResidentUs as usize]),
        ms(c[C::MarksUs as usize]),
        ms(c[C::PrepareUs as usize]),
        c[C::SyncSlots as usize],
        ms(c[C::SyncScanUs as usize]),
        c[C::SyncMade as usize],
        ms(c[C::SyncMakeUs as usize]),
        c[C::SyncOwnMade as usize],
        ms(c[C::SyncMadeWaitUs as usize]),
        ms(c[C::UpdateFreeUs as usize]),
        ms(c[C::UpdateBusyUs as usize]),
        mb(c[C::CompareBytes as usize]),
        ms(c[C::CompareUs as usize]),
        c[C::MarkedPages as usize],
        mb(c[C::MarkedBytes as usize]),
        ms(c[C::MarkedUs as usize]),
        c[C::MarkedKept as usize],
        c[C::SavedPages as usize],
        working_set() as f64 / 1e6,
        {
            static HARD: AtomicU64 = AtomicU64::new(0);
            let hard = hard_faults();
            (hard - HARD.swap(hard, Relaxed).min(hard)) as f64 / frames
        },
        ms(c[C::LazyReadUs as usize]),
    );
    {
        // The parts of preparing that do not overlap, and what is left of
        // the whole: steps, then the work around them in `Host::submit`.
        let parts = [
            ("steps", [C::StepRefreshUs, C::StepCopyUs, C::StepWorkUs, C::StepGpuWriteUs, C::StepTextureUs, C::StepHeapUs, C::StepMemoryUs].iter().map(|&k| c[k as usize]).sum::<f64>()),
            ("last batch", c[C::LastFlushUs as usize]),
            ("heaps synced", c[C::SyncHeapsUs as usize]),
            ("heap texture uploads", c[C::UploadsUs as usize]),
            ("conversion lists", c[C::ConvertUs as usize]),
            ("in-place lending", c[C::LendUs as usize]),
            ("preludes", c[C::PreludeUs as usize]),
            ("textures touched", c[C::TouchUs as usize]),
            ("residency", c[C::ResidentUs as usize]),
            ("mark reads", c[C::MarksUs as usize]),
            ("journal", c[C::JournalUs as usize]),
            ("in-place written", c[C::InPlaceWrittenUs as usize]),
            ("memory waits", c[C::MemoryWaitsUs as usize]),
            ("to video memory", c[C::ToVideoUs as usize]),
        ];
        crate::descriptor::log_syncs(frames);
        tracing::info!("heaps synced beside the running submission per frame: {:.1} ms", ms(c[C::SyncHeapsEarlyUs as usize]));
        tracing::info!(
            "title-memory steps per frame: every buffer {:.1} ms, missed covered {:.1} ms, {:.0} page-table rewrites in {:.1} ms (copies and their views {:.1} ms, sections shown {:.1} ms, placing {:.1} ms, table written {:.1} ms, {:.0} dwords), {:.0} copies added in {:.1} ms",
            ms(c[C::MemEagerUs as usize]),
            ms(c[C::MemCoverUs as usize]),
            c[C::MemRewrites as usize],
            ms(c[C::MemRewriteUs as usize]),
            ms(c[C::MemCopiesUs as usize]),
            ms(c[C::MemShownUs as usize]),
            ms(c[C::MemPlaceUs as usize]),
            ms(c[C::MemTableUs as usize]),
            c[C::MemTableDwords as usize],
            c[C::MemAdded as usize],
            ms(c[C::MemAddUs as usize]),
        );
        tracing::info!(
            "title copies changed per frame, by cause: {}",
            crate::shadow::Why::ALL
                .iter()
                .map(|w| format!("{} {:.1}", w.name(), c[GEN_WHY[*w as usize] as usize]))
                .collect::<Vec<_>>()
                .join(", ")
        );
        tracing::info!(
            "in-place lending per frame: {:.0} ranges collected in {:.1} ms, fills {:.1} ms, the rest (lending) {:.1} ms: {:.0} let-go uses, sections lock wait {:.1} ms, page walk {:.1} ms, views pass {:.1} ms, reading and lending {:.1} ms",
            c[C::LendRanges as usize],
            ms(c[C::LendCollectUs as usize]),
            ms(c[C::LendFillUs as usize]),
            ms(c[C::LendUs as usize] - c[C::LendCollectUs as usize] - c[C::LendFillUs as usize]),
            c[C::LendUses as usize],
            ms(c[C::LendLockUs as usize]),
            ms(c[C::LendWalkUs as usize]),
            ms(c[C::LendViewsUs as usize]),
            ms(c[C::LendReadUs as usize]),
        );
        let all = c[C::PrepareUs as usize];
        let named: f64 = parts.iter().map(|(_, v)| v).sum();
        let list: Vec<String> = parts.iter().map(|(n, v)| format!("{n} {:.1}", ms(*v))).collect();
        tracing::info!(
            "preparing per frame, adding up: {:.1} ms = {}, unattributed {:.1} (lists' deferred work whole {:.1})",
            ms(all),
            list.join(", "),
            ms(all - named),
            ms(c[C::DeferredUs as usize])
        );
    }
    tracing::info!(
        "change checks per frame: {:.0} pages given to copy, {:.0} distinct in their frame; stay changed: {:.0} covered in part, {:.0} not guarded, {:.2} written by the title during a copy-back's put",
        c[C::TakenPages as usize],
        c[C::DistinctTakenPages as usize],
        c[C::PartPages as usize],
        c[C::UnguardedPages as usize],
        c[C::WrittenWhileOpen as usize],
    );
    tracing::info!(
        "copy-back per frame: {:.1} MB in pieces the GPU changed; compare {:.1} ms, title reads \
         {:.1} ms, merges {:.1} ms, title writes {:.1} ms (declared: guards opened {:.1}, copied {:.1}, closed {:.1}; \
         marked pages: guards opened {:.1}, put {:.1}, notes {:.1}), \
         watch {:.1} ms; owed {:.0} pages, {:.0} filled ({:.0} by title reads, {:.0} by title writes); load fills {:.1} beside, {:.1} once open",
        mb(c[C::BackDiffBytes as usize]),
        ms(c[C::BackCompareUs as usize]),
        ms(c[C::BackReadUs as usize]),
        ms(c[C::BackMergeUs as usize]),
        ms(c[C::BackWriteUs as usize]),
        ms(c[C::BackOpenUs as usize]),
        ms(c[C::BackCopyUs as usize]),
        ms(c[C::BackCloseUs as usize]),
        ms(c[C::MarkedOpenUs as usize]),
        ms(c[C::MarkedPutUs as usize]),
        ms(c[C::MarkedDiagUs as usize]),
        ms(c[C::BackWatchUs as usize]),
        c[C::OwedPages as usize],
        c[C::OwedFilled as usize],
        c[C::OwedFilledRead as usize],
        c[C::OwedFilledWrite as usize],
        c[C::FillsBeside as usize],
        c[C::FillsInPlace as usize],
    );
    tracing::info!(
        "copy-back split per frame: declared ranges {:.1} ms, in place {:.1} ms for {:.0} pages, after {:.1} ms; \
         marked pages: {:.0} shared by copies, {:.0} merged, {:.0} in pools, {:.0} owed again",
        ms(c[C::BackRangesUs as usize]),
        ms(c[C::InPlaceUs as usize]),
        c[C::InPlacePages as usize],
        ms(c[C::BackAfterUs as usize]),
        c[C::MarkedShared as usize],
        c[C::MarkedMerged as usize],
        c[C::MarkedPool as usize],
        c[C::OwedAgain as usize],
    );
    tracing::info!(
        "heaps step per frame: {:.0} heaps walked again in {:.1} ms; {:.0} ranges added, {:.1} MB",
        c[C::HeapWalks as usize],
        ms(c[C::HeapWalkUs as usize]),
        c[C::HeapRanges as usize],
        mb(c[C::HeapRangeBytes as usize]),
    );
    if c[C::OverlapSubmissions as usize] > 0.0 {
        tracing::info!(
            "overlap probe per frame: {:.1} submissions prepared in {:.1} ms after waiting {:.1} ms for the last; {:.1} ms of it before a step over the last one's writes, {:.1} ms of that within the wait; {:.1} submissions with such steps: refreshes {:.0} ({:.2} MB), copies {:.0} ({:.2} MB), snapshots {:.0} ({:.2} MB)",
            c[C::OverlapSubmissions as usize],
            ms(c[C::OverlapPreparedUs as usize]),
            ms(c[C::OverlapWaitUs as usize]),
            ms(c[C::OverlapFreeUs as usize]),
            ms(c[C::OverlapGainUs as usize]),
            c[C::OverlapHitSubmissions as usize],
            c[C::OverlapRefreshHits as usize],
            mb(c[C::OverlapRefreshBytes as usize]),
            c[C::OverlapCopyHits as usize],
            mb(c[C::OverlapCopyBytes as usize]),
            c[C::OverlapSnapshotHits as usize],
            mb(c[C::OverlapSnapshotBytes as usize]),
        );
    }
    if c[C::OverlapEarly as usize] + c[C::OverlapNeverTable as usize] + c[C::OverlapNeverViews as usize] + c[C::OverlapNeverList as usize] > 0.0 {
        tracing::info!(
            "overlap per frame: {:.1} submissions prepared early, not though one ran: {:.1} (it wrote through the page table), {:.1} (through views of a heap not named), {:.1} (it named their lists); {:.1} ms prepared before waiting {:.1} ms; waits at a refresh {:.1}, a snapshot {:.1}, a title copy {:.1}, a texture {:.1}, a page table {:.1}, the end {:.1}",
            c[C::OverlapEarly as usize],
            c[C::OverlapNeverTable as usize],
            c[C::OverlapNeverViews as usize],
            c[C::OverlapNeverList as usize],
            ms(c[C::OverlapEarlyUs as usize]),
            ms(c[C::OverlapLandUs as usize]),
            c[C::OverlapByRefresh as usize],
            c[C::OverlapBySnapshot as usize],
            c[C::OverlapByCopy as usize],
            c[C::OverlapByTexture as usize],
            c[C::OverlapByTable as usize],
            c[C::OverlapByEnd as usize],
        );
    }
    if c[C::GpuBracketed as usize] > 0.0 {
        tracing::info!(
            "on the GPU per frame: recording {:.1} ms, to the card's start {:.1} ms; on the card: title runs {:.1} ms in {:.0} calls, upload run {:.1} ms (before it {:.1} ms, other queues {:.1} ms, to its start {:.1} ms), to video memory {:.1} ms, read-back {:.1} ms; to the wake {:.1} ms ({:.1} submissions)",
            ms(c[C::GpuRecordUs as usize]),
            ms(c[C::GpuLaunchUs as usize]),
            ms(c[C::GpuCardUs as usize]),
            c[C::GpuTitleExecutes as usize],
            ms(c[C::GpuUploadRunUs as usize]),
            ms(c[C::GpuPreludeUs as usize]),
            ms(c[C::GpuSideQueuesUs as usize]),
            ms(c[C::GpuUploadWaitUs as usize]),
            ms(c[C::GpuToVideoUs as usize]),
            ms(c[C::GpuTailUs as usize]),
            ms(c[C::GpuWakeUs as usize]),
            c[C::GpuBracketed as usize],
        );
    }
    if c[C::GpuWindowUs as usize] > 0.0 {
        let cores = |us: f64| us / c[C::GpuWindowUs as usize];
        tracing::info!(
            "CPU while the card works per frame: {:.1} ms from launch to wake; this process {:.1} ms of processor time ({:.2} cores on average), other processes {:.1} ms ({:.2} cores)",
            ms(c[C::GpuWindowUs as usize]),
            ms(c[C::GpuProcessCpuUs as usize]),
            cores(c[C::GpuProcessCpuUs as usize]),
            ms(c[C::GpuOthersCpuUs as usize]),
            cores(c[C::GpuOthersCpuUs as usize]),
        );
        #[cfg(feature = "diagnostics")]
        {
            let kinds = crate::threadcpu::take();
            let top: Vec<String> = kinds
                .iter()
                .take(12)
                .map(|(kind, us)| format!("{kind} {:.1}", ms(*us as f64 / frames)))
                .collect();
            tracing::info!(
                "CPU while the card works per frame, by thread kind (ms): {}; {} kinds",
                top.join(", "),
                kinds.len()
            );
            let threads: Vec<String> = crate::threadcpu::take_threads()
                .iter()
                .take(8)
                .map(|(id, us)| format!("{id} {:.1}", ms(*us as f64 / frames)))
                .collect();
            tracing::info!(
                "CPU while the card works per frame, busiest threads (id ms): {}",
                threads.join(", ")
            );
        }
    }
    if c[C::GpuUploadTextures as usize] > 0.0 || c[C::GpuUploadCloseUs as usize] > 0.0 {
        tracing::info!(
            "upload list on the GPU per frame: texture updates {:.1} ms, {:.0} moves to shader-readable {:.1} ms, between {:.1} ms, closing {:.1} ms",
            ms(c[C::GpuUploadWorkUs as usize]),
            c[C::GpuUploadTextures as usize],
            ms(c[C::GpuUploadReadableUs as usize]),
            ms(c[C::GpuUploadOtherUs as usize]),
            ms(c[C::GpuUploadCloseUs as usize]),
        );
    }
    if c[C::MergedLists as usize] > 0.0 {
        tracing::info!("merging per frame: {:.0} title lists held back to run with the next", c[C::MergedLists as usize]);
    }
    if c[C::ChangedCompared as usize] > 0.0 {
        tracing::info!(
            "refresh changes per frame: {:.1} MB compared; changed {:.1} MB by 64-byte chunk, {:.1} MB by 4 KiB page, {:.1} MB by 64 KiB page",
            mb(c[C::ChangedCompared as usize]),
            mb(c[C::Changed64B as usize]),
            mb(c[C::Changed4K as usize]),
            mb(c[C::Changed64K as usize]),
        );
    }
    let kinds = ["constant", "shader", "unordered", "sampler", "placed buffer", "placed texture", "placed texture left for draws", "placed unordered"];
    let made: Vec<String> = MADE
        .iter()
        .zip(kinds)
        .map(|([n, t], kind)| {
            let (n, t) = (n.swap(0, Relaxed) as f64 / frames, t.swap(0, Relaxed) as f64 / 1e3 / frames);
            format!("{kind} {n:.0} in {t:.1} ms")
        })
        .collect();
    tracing::info!("  heap slots made per frame by kind: {}", made.join(", "));
    let [state, draws] = RECORDED.each_ref().map(|r| r.each_ref().map(|n| n.swap(0, Relaxed) as f64 / frames));
    tracing::info!(
        "  recording per frame on title threads: state calls {:.0} in {:.1} ms ({:.1} ms waiting for a list), \
         draws and dispatches {:.0} in {:.1} ms ({:.1} ms waiting)",
        state[0],
        state[1] / 1e6,
        state[2] / 1e6,
        draws[0],
        draws[1] / 1e6,
        draws[2] / 1e6
    );
    let [pipe, bind, tables, readable, heap, probes, indirect, refresh, clamp, t_slots, t_entries, t_fresh] =
        REC.each_ref().map(|r| r.each_ref().map(|n| n.swap(0, Relaxed) as f64 / frames));
    tracing::info!(
        "  recording parts per frame (all title threads): pipeline lookup {:.0} in {:.1} ms, bind {:.0} in {:.1} ms \
         (tables {:.1} ms: slots {:.1}, entries {:.0} in {:.1}, fresh {:.0} in {:.1}; heap textures {:.1} ms), \
         making textures readable {:.0} in {:.1} ms, \
         probes and notes {:.1} ms; indirect calls {:.0} in {:.1} ms (records refreshed {:.1} ms, clamped {:.1} ms)",
        pipe[0],
        pipe[1] / 1e6,
        bind[0],
        bind[1] / 1e6,
        tables[1] / 1e6,
        t_slots[1] / 1e6,
        t_entries[0],
        t_entries[1] / 1e6,
        t_fresh[0],
        t_fresh[1] / 1e6,
        heap[1] / 1e6,
        readable[0],
        readable[1] / 1e6,
        probes[1] / 1e6,
        indirect[0],
        indirect[1] / 1e6,
        refresh[1] / 1e6,
        clamp[1] / 1e6
    );
    let [mk, viewed, keep, for_view, exact_n, exact, views_wait, made_wait, ready, done, made_now, past, none, held, buffers_wait, place, new, track, marks, watched, query, committed, missed] =
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22].map(|i| PARTS[i].swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        "  placed buffer parts per frame: make {:.1} ms, bindless {:.1} ms, keep {:.1} ms; for_view (all) {:.1} ms, view copies made {exact_n:.0} in {:.1} ms (placing {:.1}, made {:.1}; copies made, all: watch {:.1} (watched {:.1}, query {:.1}), marks {:.1}; commit checks {:.1}, missed regions {:.1}); waiting for the view list's lock {:.1} ms, for heaps' made-slot locks {:.1} ms, for the title buffers' lock (all) {:.1} ms; slots read ready without it {ready:.0}, under the lock {done:.0} made already, {made_now:.0} made ({:.1} ms held), {past:.0} past the host's, {none:.0} no view",
        mk / 1e6,
        viewed / 1e6,
        keep / 1e6,
        for_view / 1e6,
        exact / 1e6,
        place / 1e6,
        new / 1e6,
        track / 1e6,
        watched / 1e6,
        query / 1e6,
        marks / 1e6,
        committed / 1e6,
        missed / 1e6,
        views_wait / 1e6,
        made_wait / 1e6,
        buffers_wait / 1e6,
        held / 1e6
    );
    let held: Vec<String> = crate::watch::held_times()
        .iter()
        .map(|(line, total, longest)| format!("watch.rs:{line} {:.1} ms (longest {longest:.1})", total / frames))
        .collect();
    tracing::info!("  guard lock held per frame: {}", held.join(", "));
    let mut snapshots: Vec<((u64, u64), u64)> =
        SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner()).take().into_iter().flatten().collect();
    snapshots.sort_by_key(|&(_, bytes)| std::cmp::Reverse(bytes));
    let snapshots: Vec<String> = snapshots
        .iter()
        .take(6)
        .map(|((start, len), bytes)| format!("{start:#x}+{len:#x} {:.1} MB", *bytes as f64 / 1e6 / frames))
        .collect();
    tracing::info!("  snapshots per frame by copy: {}", snapshots.join(", "));
    let mut flushes: Vec<_> =
        MESH_FLUSHES.lock().unwrap_or_else(|e| e.into_inner()).take().into_iter().flatten().collect();
    flushes.sort_by_key(|&(_, (n, _))| std::cmp::Reverse(n));
    let (batches, calls) = flushes.iter().fold((0, 0), |(b, c), (_, (n, k))| (b + n, c + k));
    let ended: Vec<String> = flushes
        .iter()
        .take(8)
        .map(|((file, line), (n, k))| {
            let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
            format!("{file}:{line} {:.1} ({:.0} calls)", *n as f64 / frames, *k as f64 / frames)
        })
        .collect();
    tracing::info!(
        "  emulated mesh batches per frame: {:.1} of {:.0} calls; ended by: {}",
        batches as f64 / frames,
        calls as f64 / frames,
        ended.join(", ")
    );
    let mut checks: Vec<_> =
        COMMIT_CHECKS.lock().unwrap_or_else(|e| e.into_inner()).take().into_iter().flatten().collect();
    checks.sort_by_key(|&(_, (ns, _))| std::cmp::Reverse(ns));
    let checks: Vec<String> = checks
        .iter()
        .take(8)
        .map(|((file, line), (ns, n))| {
            let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
            format!("{file}:{line} {:.1} ms ({:.0} calls)", *ns as f64 / 1e6 / frames, *n as f64 / frames)
        })
        .collect();
    tracing::info!("  commit checks per frame by caller: {}", checks.join(", "));
    tracing::info!(
        "refresh batches per frame: {:.0} flushes, {:.0} invalidations; {:.0} refreshes of unchanged          ranges skipped, {:.0} run in {:.1} ms; {:.0} shader-write ranges scanned in {:.1} ms",
        c[C::BatchFlushes as usize],
        c[C::BatchInvalidations as usize],
        c[C::CleanSkips as usize],
        c[C::Updates as usize],
        c[C::UpdateNs as usize] / 1e6,
        c[C::PendingScanned as usize],
        ms(c[C::PendingUs as usize]),
    );
    // Page faults by the timer running (nested timers both count them).
    let mut during: Vec<(String, f64)> = FAULTS_IN
        .iter()
        .zip(&FAULT_NAMES)
        .filter_map(|(n, c)| Some((format!("{:?}", c.get()?), n.swap(0, Relaxed) as f64 / frames)))
        .filter(|&(_, n)| n >= 1.0)
        .collect();
    during.sort_by(|a, b| b.1.total_cmp(&a.1));
    let during: Vec<String> = during.iter().take(16).map(|(c, n)| format!("{c} {n:.0}")).collect();
    tracing::info!("page faults per frame while our timers ran: {}", during.join(", "));
    let ranges = RANGES.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut ranges: Vec<_> = ranges.into_iter().flatten().collect();
    ranges.sort_by_key(|&(_, (_, bytes, _, _))| std::cmp::Reverse(bytes));
    // Every refreshed copy's bytes by the allocation its start lies in
    // (pools by their shown run): which allocations the refreshes come
    // from, not only the largest copies.
    {
        use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
        let mut by: HashMap<(usize, bool), (u64, u64)> = HashMap::new();
        let mut all = 0u64;
        for &((src, _), (n, bytes, _, _)) in &ranges {
            all += bytes;
            let pool = crate::um::holds(src);
            // SAFETY: plain data filled in by the query.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: a valid out pointer of the right size.
            unsafe { VirtualQuery(src as *const _, &mut info, size_of_val(&info)) };
            let e = by.entry((info.AllocationBase as usize, pool)).or_default();
            e.0 += n;
            e.1 += bytes;
        }
        let mut by: Vec<_> = by.into_iter().collect();
        by.sort_by_key(|&(_, (_, bytes))| std::cmp::Reverse(bytes));
        let top: Vec<String> = by
            .iter()
            .take(8)
            .map(|((base, pool), (n, bytes))| {
                format!("{base:#x}{} {:.1} MB in {:.0}", if *pool { " (pool)" } else { "" }, *bytes as f64 / 1e6 / frames, *n as f64 / frames)
            })
            .collect();
        let pooled: u64 = by.iter().filter(|((_, p), _)| *p).map(|(_, (_, b))| b).sum();
        tracing::info!(
            "  refreshed per frame by allocation: {:.1} MB in all, {:.1} MB of pool memory; {}",
            all as f64 / 1e6 / frames,
            pooled as f64 / 1e6 / frames,
            top.join(", ")
        );
    }
    for ((src, len), (n, bytes, us, _)) in ranges.into_iter().take(10) {
        use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        unsafe { VirtualQuery(src as *const _, &mut info, size_of_val(&info)) };
        let kind = info.Type;
        tracing::info!(
            "  refreshed copy of {src:#x}+{len:#x} (memory {kind:#x}, driver pool {}): {:.1}x/frame, {:.2} MB/frame, {:.2} ms/frame",
            crate::um::holds(src),
            n as f64 / frames,
            bytes as f64 / 1e6 / frames,
            us as f64 / 1e3 / frames
        );
    }
}

/// Runs its closure when dropped (timing a function with several returns).
pub(crate) struct OnDrop<F: FnMut()>(pub(crate) F);

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn changed_blocks_are_counted_by_title_address() {
        // A range from 0x30: its first 64-byte block is cut to 16 bytes.
        let was = vec![0u8; 0x2000];
        let mut now = was.clone();
        now[0] = 1; // block 0x00-0x40: 16 bytes of it here
        now[0x10] = 1; // block 0x40-0x80
        now[0x1fff] = 1; // address 0x202f: the last 48 bytes, from 0x2000
        assert_eq!(super::differing(0x30, &was, &now, 64), 16 + 64 + 48);
        assert_eq!(super::differing(0x30, &was, &now, 0x1000), (0x1000 - 0x30) + 0x30, "page 0x1000 unchanged");
        assert_eq!(super::differing(0x30, &was, &now, 0x10000), 0x2000);
        assert_eq!(super::differing(0x30, &was, &was, 64), 0);
    }
}
