//! The title's statements that a range of its graphics heap is written:
//! each detour turns its function's arguments into byte ranges of title
//! memory and calls `victory_gpu::announce::written`. What the announcement
//! does with a range is the GPU side's business.
//!
//! The functions and structure layouts for the build are
//! `victory_game::hooks::heap`; this file holds no offsets of the title's
//! except through that table.
//!
//! Rewritten for this project after reading the layer `larp-amd` (GPL-3.0)
//! builds on the same title, `apps/larp/src/heap_events.rs` at commit
//! a02f916; the page and mark bookkeeping follows its reading of the
//! title's code. Left out of that file: the workaround that removes entries
//! from a view's list to end a hang (not an announcement) and the frame
//! pacing call of its flip hook.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};

use victory_game::hooks::heap::{self as h, Layout};
use victory_gpu::announce;

/// The build's layout and the image's base, set before the first detour is
/// placed.
struct Image {
    layout: Layout,
    base: usize,
}

static IMAGE: OnceLock<Image> = OnceLock::new();

/// The functions as they were, by the indices of `victory_game::hooks::heap`.
static ORIGINALS: [AtomicUsize; h::COUNT] = [const { AtomicUsize::new(0) }; h::COUNT];

/// Whether every detour is placed: until then (and if one cannot be) each
/// detour only calls its function.
static ALL_IN: AtomicBool = AtomicBool::new(false);

/// Stores where the function of site `index` continues (the copy of its
/// start `hook_replace` made).
pub fn set_original(index: usize, at: usize) {
    ORIGINALS[index].store(at, Ordering::Release);
}

/// Sets the layout the detours read; before any is placed.
pub fn set_image(layout: Layout, base: usize) {
    let _ = IMAGE.set(Image { layout, base });
}

/// Every detour is in: they announce from now on.
pub fn all_in() {
    ALL_IN.store(true, Ordering::Release);
}

/// The image, once every detour is in.
fn live() -> Option<&'static Image> {
    if ALL_IN.load(Ordering::Acquire) {
        IMAGE.get()
    } else {
        None
    }
}

/// # Safety
/// Slot `row` of [`ORIGINALS`] holds the function as it was, of type `F`
/// (stored before its detour could be reached).
unsafe fn original<F: Copy>(row: usize) -> F {
    let at = ORIGINALS[row].load(Ordering::Acquire);
    // SAFETY: by the contract, a function pointer of type `F`.
    unsafe { std::mem::transmute_copy(&at) }
}

/// A field of a title structure.
///
/// # Safety
/// `address` is readable for a `T`.
unsafe fn load<T: Copy>(address: usize) -> T {
    // SAFETY: by the contract.
    unsafe { (address as *const T).read_unaligned() }
}

/// A title global, which other threads may store meanwhile (one aligned
/// load).
///
/// # Safety
/// `address` is a global of the title's image, aligned for a `T`.
unsafe fn global<T: Copy>(address: usize) -> T {
    // SAFETY: by the contract.
    unsafe { (address as *const T).read_volatile() }
}

/// `[at, at + len)` of the heap is written (and final until written again).
fn tell(at: usize, len: usize) {
    #[cfg(test)]
    if sink::put(at, len) {
        return;
    }
    if let Some(end) = at.checked_add(len) {
        announce::written(at..end);
    }
}

#[cfg(test)]
mod sink {
    use std::cell::RefCell;
    thread_local! {
        static TOLD: RefCell<Option<Vec<(usize, usize)>>> = const { RefCell::new(None) };
    }

    /// Records the announcement if a test collects them.
    pub fn put(at: usize, len: usize) -> bool {
        TOLD.with(|t| t.borrow_mut().as_mut().map(|v| v.push((at, len))).is_some())
    }

    /// Runs `f` and returns what it announced.
    pub fn collect(f: impl FnOnce()) -> Vec<(usize, usize)> {
        TOLD.with(|t| *t.borrow_mut() = Some(Vec::new()));
        f();
        TOLD.with(|t| t.borrow_mut().take()).unwrap_or_default()
    }
}

/// What the detours saw that the reading of the title's code says does not
/// happen, since the start, by the indices below.
static SEEN: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
/// A page chain longer than the pool has pages (the walk stopped).
const WALK_STOPPED: usize = 0;
/// A page or a kept cursor outside the transient pool or its page.
const OUTSIDE: usize = 1;
/// A page's mark below its cursor: of an earlier lifetime of the page.
const STALE_MARK: usize = 2;
/// Bytes by which a context's cursor at a nested enqueue stood below its
/// cursor at the outer entry less the trim, for kicks and for phase ends.
const KICK_BELOW_TRIM: usize = 3;
const PHASE_BELOW_TRIM: usize = 4;
/// Transient bytes allocated inside an async kick.
const ASYNC_KICK_ALLOCATED: usize = 5;
/// Binds that ended while a constants setter ran on another thread, and
/// those that waited for a setter of the bound material.
const BIND_WHILE_SETTING: usize = 6;
const BIND_WAITED: usize = 7;

fn seen(what: usize, n: u64) {
    SEEN[what].fetch_add(n, Ordering::Relaxed);
}

/// The flips between two lines of [`SEEN`].
#[cfg(feature = "diagnostics")]
const FLIPS_PER_LINE: u64 = 300;
static FLIPS: AtomicU64 = AtomicU64::new(0);

/// A walk's bound where the title gives none (a batch's entries, and the
/// pages before the pool is known): far above what a batch holds, against a
/// wrong offset on a title thread.
const WALK_GUARD: usize = 1 << 16;

/// The transient pool as the title made it, and per page the cursor its
/// holder had at its last kick (0: none since its last release).
struct Pool {
    base: usize,
    page: usize,
    marks: Box<[AtomicUsize]>,
}

impl Pool {
    /// The mark of the page at `memory`, if it is a page of the pool.
    fn mark(&self, memory: usize) -> Option<&AtomicUsize> {
        let offset = memory.wrapping_sub(self.base);
        if !offset.is_multiple_of(self.page) {
            return None;
        }
        self.marks.get(offset / self.page)
    }
}

/// The detours' own state: how far each frame heap's write-back job went
/// (per heap of `written_back`, the base it wrote back from and the end of
/// its range; (0, 0): none since the last flip), and the transient pages'
/// marks. The job writes on its thread and the flip reads on the update
/// thread; a page's mark is set by its context's thread at a kick and taken
/// by the enqueuing or discarding thread at its release, which follows the
/// page's retirement. The enqueues and the discard are the only releases of
/// a page to the free list.
struct Marks {
    heaps: Mutex<[(usize, usize); 3]>,
    pool: OnceLock<Pool>,
}

static MARKS: Marks = Marks {
    heaps: Mutex::new([(0, 0); 3]),
    pool: OnceLock::new(),
};

impl Marks {
    /// The write-back job wrote heap `i` back from its base to `end`.
    fn job_wrote(&self, i: usize, base: usize, end: usize) {
        self.heaps.lock().unwrap_or_else(PoisonError::into_inner)[i] = (base, end);
    }

    /// Where the job's range of heap `i` ended, if it was of the buffer at
    /// `base`; forgotten either way (the flip moves the heap on).
    fn job_end(&self, i: usize, base: usize) -> Option<usize> {
        let (of, end) =
            std::mem::take(&mut self.heaps.lock().unwrap_or_else(PoisonError::into_inner)[i]);
        (of == base && base != 0).then_some(end)
    }

    /// The transient pool, once the title has made it.
    fn pool(&self, t: &Layout, image: usize) -> Option<&Pool> {
        if let Some(pool) = self.pool.get() {
            return Some(pool);
        }
        let tp = &t.transient;
        // SAFETY: the title's globals, aligned, in its mapped image; written
        // once before any page is handed out.
        let (base, page, count) = unsafe {
            (
                global::<usize>(image + tp.pool_base),
                global::<u32>(image + tp.page_size) as usize,
                global::<u32>(image + tp.page_count) as usize,
            )
        };
        if base == 0 || page == 0 || count == 0 {
            return None;
        }
        let marks = (0..count).map(|_| AtomicUsize::new(0)).collect();
        let _ = self.pool.set(Pool { base, page, marks });
        self.pool.get()
    }
}

/// In place of the cache write-back of `[address, address + len)`: the
/// range is final. A range from the current base of a heap the job writes
/// back is the job's (no other writer starts there), and its end is that
/// heap's mark. Then the function.
extern "system" fn flush_range(address: usize, len: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize) -> u64 = unsafe { original(h::FLUSH_RANGE) };
    if let Some(Image {
        layout: t,
        base: image,
    }) = live()
    {
        if len > 0 {
            tell(address, len);
        }
        let f = &t.frame_heaps;
        for (i, &heap) in f.written_back.iter().enumerate() {
            // SAFETY: the title's global, eight bytes per heap.
            let base: usize = unsafe { global(image + f.base + size_of::<u64>() * heap) };
            if base != 0 && base == address {
                MARKS.job_wrote(i, base, address + len);
            }
        }
    }
    original(address, len)
}

/// In place of the frame heaps' flip: before the function, the bottom-up
/// ranges of the written-back heaps the job did not write back (from its
/// mark, or from the base without one, to the bottom cursor), the heaps'
/// regions for the report, and the transient pool; then the flip.
extern "system" fn frame_flip() -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn() -> u64 = unsafe { original(h::FRAME_FLIP) };
    if let Some(Image {
        layout: t,
        base: image,
    }) = live()
    {
        // SAFETY: the layout's globals of this image; the flip runs on the
        // update thread with the render thread idle, so each heap's base and
        // cursors are those of the ending frame.
        unsafe { flip_ranges(t, *image) };
        #[cfg(feature = "diagnostics")]
        if FLIPS.fetch_add(1, Ordering::Relaxed) % FLIPS_PER_LINE == FLIPS_PER_LINE - 1 {
            print_seen();
        }
        #[cfg(not(feature = "diagnostics"))]
        FLIPS.fetch_add(1, Ordering::Relaxed);
    }
    original()
}

const NAMES: [[&str; 3]; 6] = [
    [
        "frame heap 0, buffer 0",
        "frame heap 0, buffer 1",
        "frame heap 0, buffer 2",
    ],
    [
        "frame heap 1, buffer 0",
        "frame heap 1, buffer 1",
        "frame heap 1, buffer 2",
    ],
    [
        "frame heap 2, buffer 0",
        "frame heap 2, buffer 1",
        "frame heap 2, buffer 2",
    ],
    [
        "frame heap 3, buffer 0",
        "frame heap 3, buffer 1",
        "frame heap 3, buffer 2",
    ],
    [
        "frame heap 4, buffer 0",
        "frame heap 4, buffer 1",
        "frame heap 4, buffer 2",
    ],
    [
        "frame heap 5, buffer 0",
        "frame heap 5, buffer 1",
        "frame heap 5, buffer 2",
    ],
];

/// # Safety
/// `t` is the layout of the image at `image`, whose frame heaps and pool are
/// laid out.
unsafe fn flip_ranges(t: &Layout, image: usize) {
    let f = &t.frame_heaps;
    for (i, &heap) in f.written_back.iter().enumerate() {
        // SAFETY: by the contract, eight bytes per heap each; the state's
        // low dword is the bottom cursor.
        let (base, state) = unsafe {
            (
                global::<usize>(image + f.base + size_of::<u64>() * heap),
                global::<u64>(image + f.state + size_of::<u64>() * heap),
            )
        };
        let start = MARKS.job_end(i, base).unwrap_or(base);
        let end = base + (state as u32) as usize;
        if base != 0 && end > start {
            tell(start, end - start);
        }
    }
    // The heaps' buffers by name, for the report; the card-only heap's too,
    // which the CPU never writes.
    let mut named = Vec::with_capacity(NAMES.len() * f.buffer_slots + 2);
    let mut card_only = Vec::new();
    for (heap, names) in NAMES.iter().enumerate() {
        // SAFETY: by the contract, a u32 per heap each and the heap's buffer
        // slots.
        unsafe {
            let count = (global::<u32>(image + f.counts + size_of::<u32>() * heap) as usize)
                .min(f.buffer_slots);
            let size = global::<u32>(image + f.sizes + size_of::<u32>() * heap) as usize;
            for (slot, &name) in names.iter().enumerate().take(count) {
                let buffer: usize =
                    global(image + f.buffers + f.buffer_stride * heap + size_of::<u64>() * slot);
                if buffer != 0 && size != 0 {
                    named.push((buffer..buffer + size, name));
                    if heap == f.card_only {
                        card_only.push(buffer..buffer + size);
                    }
                }
            }
        }
    }
    // SAFETY: by the contract: the pool region's address and size.
    let (pool, bytes) = unsafe {
        (
            global::<usize>(image + f.pool),
            global::<u64>(image + f.pool_size) as usize,
        )
    };
    if pool != 0 && bytes != 0 {
        named.push((pool..pool + bytes, "the write-back pool region"));
    }
    let tp = &t.transient;
    // SAFETY: by the contract.
    let (tpool, tbytes) = unsafe {
        (
            global::<usize>(image + tp.pool_base),
            global::<u64>(image + tp.pool_size) as usize,
        )
    };
    if tpool != 0 && tbytes != 0 {
        named.push((tpool..tpool + tbytes, "the transient pool"));
    }
    announce::card_only(card_only);
    announce::name_ranges(named);
}

/// The line of what the detours saw ([`SEEN`]).
#[cfg(feature = "diagnostics")]
fn print_seen() {
    let n = |i: usize| SEEN[i].load(Ordering::Relaxed);
    println!(
        "title hooks    saw: page walks stopped {}, pages outside the pool {}, stale marks {}, bytes below the \
         trimmed cursor at a nested enqueue (kicks {}, phase ends {}), bytes allocated inside an async kick {}, \
         binds ended while a setter ran {}, waiting for one {}",
        n(WALK_STOPPED),
        n(OUTSIDE),
        n(STALE_MARK),
        n(KICK_BELOW_TRIM),
        n(PHASE_BELOW_TRIM),
        n(ASYNC_KICK_ALLOCATED),
        n(BIND_WHILE_SETTING),
        n(BIND_WAITED),
    );
}

/// Each page on the freed chains of a batch's entries, the pages the title
/// releases with the batch: `each(pool, memory, page size)`.
///
/// # Safety
/// `batch` is a submit batch the title passed to an enqueue or a discard,
/// alive for the call, laid out as `t` says; `t` is the layout of the image
/// at `image`.
unsafe fn walk_freed(
    t: &Layout,
    image: usize,
    batch: usize,
    each: impl FnMut(Option<&Pool>, usize, usize),
) {
    let tp = &t.transient;
    // SAFETY: by the contract.
    unsafe { walk_pages(t, image, batch, tp.entry_freed_at, tp.page_next_at, each) };
}

/// Each page on one chain of a batch's entries: the chain whose head is at
/// `head_at` of an entry and whose link is at `next_at` of a page record.
///
/// # Safety
/// As [`walk_freed`]; the two offsets are those of one of an entry's page
/// chains.
unsafe fn walk_pages(
    t: &Layout,
    image: usize,
    batch: usize,
    head_at: usize,
    next_at: usize,
    mut each: impl FnMut(Option<&Pool>, usize, usize),
) {
    let tp = &t.transient;
    let pool = MARKS.pool(t, image);
    // SAFETY: by the contract, the title's global.
    let page = pool.map_or_else(
        || unsafe { global::<u32>(image + tp.page_size) } as usize,
        |p| p.page,
    );
    if batch == 0 || page == 0 {
        return;
    }
    // A page is on one chain at a time.
    let most = pool.map_or(WALK_GUARD, |p| p.marks.len());
    let (mut entries, mut pages) = (0, 0);
    // SAFETY: by the contract: the batch's entries and their page chains,
    // each ending at 0, every link read only when not 0.
    unsafe {
        let mut entry: usize = load(batch + tp.batch_entries_at);
        while entry != 0 {
            entries += 1;
            if entries > WALK_GUARD {
                seen(WALK_STOPPED, 1);
                return;
            }
            let mut record: usize = load(entry + head_at);
            while record != 0 {
                pages += 1;
                if pages > most {
                    seen(WALK_STOPPED, 1);
                    return;
                }
                each(pool, load(record + tp.page_memory_at), page);
                record = load(record + next_at);
            }
            entry = load(entry + tp.entry_next_at);
        }
    }
}

/// The pages on the freed chains of a batch's entries are final: each goes
/// up whole, or below its mark if it was kicked (the bytes above were told
/// at the kicks), and its mark is forgotten.
///
/// # Safety
/// As [`walk_freed`].
unsafe fn release_freed(t: &Layout, image: usize, batch: usize) {
    // SAFETY: by the contract.
    unsafe { walk_freed(t, image, batch, release_page) };
}

/// What a keeping enqueue's context holds at its nested enqueue: its kept
/// page's memory (0: none), and the page it kept at its keeping enqueue
/// before with the cursor it had there, if it has left that page since.
#[derive(Clone, Copy, Default)]
struct Held {
    kept: usize,
    left: Option<(usize, usize)>,
}

/// Per context (its page state's address): the page it kept at its last
/// keeping enqueue of the graphics queue and its cursor there, which is
/// that page's mark until the page is released.
static LAST_KEPT: Mutex<BTreeMap<usize, (usize, usize)>> = Mutex::new(BTreeMap::new());

/// The pages a batch of the graphics queue names, at its enqueue: its freed
/// pages are final ([`release_freed`]); so are the pages its context retired
/// and still holds. A context changes page when the current one is full and
/// drops only its own reference to the old one, while every constants block
/// bound from the old page keeps one until its slot is bound again or the
/// context closes; such a page is on no freed chain and is not the kept
/// page, and the lists a kick enqueues read it. The title names those pages
/// at the enqueue: every page first taken since the context's enqueue
/// before is on a chain of the batch's entries, and the one other page
/// written since is the page kept there, which we know by its mark. Each
/// page that is neither freed nor kept goes up, whole or below its mark:
/// nothing but the CPU writes a page of the pool, and below a retired
/// page's last cursor lie bytes no list of this lifetime reads. Its release
/// later tells it again.
///
/// # Safety
/// As [`walk_freed`].
unsafe fn enqueue_pages(t: &Layout, image: usize, batch: usize, held: Held) {
    let tp = &t.transient;
    let mut freed = Vec::new();
    // SAFETY: by the contract.
    unsafe {
        walk_freed(t, image, batch, |pool, memory, page| {
            freed.push(memory);
            release_page(pool, memory, page);
        });
        walk_pages(
            t,
            image,
            batch,
            tp.entry_taken_at,
            tp.page_next_taken_at,
            |_, memory, page| {
                if memory != 0 && memory != held.kept && !freed.contains(&memory) {
                    tell(memory, page);
                }
            },
        );
    }
    // The page kept at the keeping enqueue before, left since and not
    // released with this batch (its mark is still that cursor).
    if let Some((memory, cursor)) = held.left
        && cursor > memory
        && let Some(mark) = MARKS.pool(t, image).and_then(|p| p.mark(memory))
        && mark.load(Ordering::Acquire) == cursor
    {
        tell(memory, cursor - memory);
    }
}

/// One released page at `memory`, `page` bytes.
fn release_page(pool: Option<&Pool>, memory: usize, page: usize) {
    if memory == 0 {
        seen(OUTSIDE, 1);
        return;
    }
    let end = memory + page;
    let mark = match pool.and_then(|p| p.mark(memory)) {
        Some(mark) => mark.swap(0, Ordering::AcqRel),
        None => {
            seen(OUTSIDE, 1);
            0
        }
    };
    let top = match mark {
        0 => end,
        m if (memory..=end).contains(&m) => m,
        _ => {
            seen(STALE_MARK, 1);
            end
        }
    };
    if top > memory {
        tell(memory, top - memory);
    }
}

/// A context's page state as it stands.
#[derive(Clone, Copy)]
struct PageState {
    /// The page record (0: no page), the page's memory and the cursor.
    record: usize,
    memory: usize,
    cursor: usize,
    /// The bytes left below the cursor.
    left: usize,
}

/// # Safety
/// `state` is a context's page state, laid out as `t` says.
unsafe fn page_state(t: &Layout, state: usize) -> PageState {
    let tp = &t.transient;
    // SAFETY: by the contract; the record's memory read only when there is a
    // record.
    unsafe {
        let record: usize = load(state + tp.page_at);
        PageState {
            record,
            memory: if record == 0 {
                0
            } else {
                load(record + tp.page_memory_at)
            },
            cursor: load(state + tp.cursor_at),
            left: load::<u32>(state + tp.left_at) as usize,
        }
    }
}

/// Where a cursor stands after the trim before a keeping enqueue.
fn trimmed(t: &Layout, state: PageState) -> usize {
    state.cursor - (state.cursor % t.transient.trim).min(state.left)
}

/// The kept page of the context at `state` as it stands: from its cursor
/// up to its mark, or to its end without one, is final, and the mark moves
/// to the cursor. The state read, if the context has a page in the pool.
///
/// # Safety
/// As [`page_state`]; `t` is the layout of the image at `image`.
unsafe fn kept(t: &Layout, image: usize, state: usize) -> Option<PageState> {
    // SAFETY: by the contract.
    let now = unsafe { page_state(t, state) };
    if now.record == 0 {
        return None;
    }
    let pool = MARKS.pool(t, image)?;
    let end = now.memory + pool.page;
    if now.memory == 0 || !(now.memory..=end).contains(&now.cursor) {
        seen(OUTSIDE, 1);
        return None;
    }
    // A page outside the pool has no mark: its kicks and its release each
    // tell it whole.
    let previous = match pool.mark(now.memory) {
        Some(mark) => mark.swap(now.cursor, Ordering::AcqRel),
        None => {
            seen(OUTSIDE, 1);
            0
        }
    };
    let top = match previous {
        0 => end,
        m if (now.cursor..=end).contains(&m) => m,
        _ => {
            seen(STALE_MARK, 1);
            end
        }
    };
    if top > now.cursor {
        tell(now.cursor, top - now.cursor);
    }
    Some(now)
}

/// A keeping enqueue of the graphics queue running on this thread: its
/// context's page state address, that state at the outer function's entry,
/// and the [`SEEN`] counter for the cursor's fall beyond the trim.
#[derive(Clone, Copy)]
struct Keeping {
    state: usize,
    entry: PageState,
    below_trim: usize,
}

thread_local! {
    /// The keeping enqueue this thread is in, until the nested enqueue
    /// takes it or the outer function returns.
    static KEEPING: Cell<Option<Keeping>> = const { Cell::new(None) };
}

/// The note of a keeping enqueue, cleared when the outer function returns.
struct KeepNote(Option<Keeping>);

impl KeepNote {
    fn new(keeping: Keeping) -> Self {
        KeepNote(KEEPING.replace(Some(keeping)))
    }
}

impl Drop for KeepNote {
    fn drop(&mut self) {
        KEEPING.set(self.0);
    }
}

/// The note for a keeping enqueue of the context at `state`, at the outer
/// function's entry.
///
/// # Safety
/// As [`page_state`].
unsafe fn keep_note(t: &Layout, state: usize, below_trim: usize) -> KeepNote {
    // SAFETY: by the contract.
    let entry = unsafe { page_state(t, state) };
    KeepNote::new(Keeping { state, entry, below_trim })
}

/// At the nested enqueue of a keeping enqueue on this thread (after the
/// list close and the trim, before anything is posted): the kept page from
/// the cursor as it stands now, and how far the cursor fell beyond the trim
/// since the outer entry, on the same page. What the context holds, for
/// [`enqueue_pages`].
///
/// # Safety
/// As [`kept`]; the note's page state is the title's, alive while the outer
/// function runs.
unsafe fn kept_at_enqueue(t: &Layout, image: usize, keeping: Keeping) -> Held {
    // SAFETY: by the contract.
    let now = unsafe { kept(t, image, keeping.state) };
    let mut last = LAST_KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(now) = now else {
        last.remove(&keeping.state);
        return Held::default();
    };
    let before = last.insert(keeping.state, (now.memory, now.cursor));
    drop(last);
    if now.record == keeping.entry.record {
        let expected = trimmed(t, keeping.entry);
        if now.cursor < expected {
            seen(keeping.below_trim, (expected - now.cursor) as u64);
        }
    }
    Held {
        kept: now.memory,
        left: before.filter(|b| b.0 != now.memory),
    }
}

/// In place of the graphics queue's enqueue of a batch of lists: a keeping
/// enqueue this thread is in tells its context's kept page; the batch's
/// freed pages are final, and the pages its context retired and still holds
/// ([`enqueue_pages`]); then the function.
extern "system" fn queue_lists(batch: usize, b: usize, c: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 =
        unsafe { original(h::QUEUE_LISTS) };
    if let Some(Image {
        layout: t,
        base: image,
    }) = live()
    {
        // SAFETY: the context of the keeping enqueue this call is nested in,
        // on this thread.
        let held = KEEPING.take().map_or_else(Held::default, |keeping| unsafe {
            kept_at_enqueue(t, *image, keeping)
        });
        // SAFETY: the batch the title passed, alive for this call.
        unsafe { enqueue_pages(t, *image, batch, held) };
    }
    original(batch, b, c)
}

/// In place of the compute queues' enqueue of a batch: its freed pages are
/// final; then the function.
extern "system" fn queue_batch(queue: usize, batch: usize, c: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 =
        unsafe { original(h::QUEUE_BATCH) };
    if let Some(Image {
        layout: t,
        base: image,
    }) = live()
    {
        // SAFETY: the batch the title passed, alive for this call.
        unsafe { release_freed(t, *image, batch) };
    }
    original(queue, batch, c)
}

/// In place of the discard of a batch never executed: its freed pages go
/// back to the free list; nothing is told (no list reads them) and their
/// marks are forgotten so that none outlives the release. Then the function.
extern "system" fn queue_discard(queue: usize, batch: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize) -> u64 = unsafe { original(h::QUEUE_DISCARD) };
    if let Some(Image {
        layout: t,
        base: image,
    }) = live()
    {
        // SAFETY: the batch the title passed, alive for this call.
        unsafe {
            walk_freed(t, *image, batch, |pool, memory, _| {
                if let Some(mark) = pool.and_then(|p| p.mark(memory)) {
                    mark.store(0, Ordering::Release);
                }
            })
        };
    }
    original(queue, batch)
}

/// In place of a graphics context's keeping enqueue `(state, token, ctx)`:
/// noted on this thread for the nested enqueue of lists, which tells the kept
/// page after the close and the trim; then the function.
extern "system" fn context_kick(state: usize, token: usize, ctx: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 =
        unsafe { original(h::CONTEXT_KICK) };
    // SAFETY: the context's page state the title passed, alive for this call.
    let _note = live().map(|i| unsafe { keep_note(&i.layout, state, KICK_BELOW_TRIM) });
    original(state, token, ctx)
}

/// In place of the end of a render phase `(ctx)`: when the context's flag
/// says it enqueues, noted as [`context_kick`] does for its page state;
/// then the function.
extern "system" fn phase_submit(ctx: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(h::PHASE_SUBMIT) };
    let _note = live().and_then(|i| {
        let tp = &i.layout.transient;
        // SAFETY: the context the title passed, alive for this call: its flag
        // byte and its page state.
        unsafe {
            (load::<u8>(ctx + tp.submit_flag_at) == tp.submit_flag)
                .then(|| keep_note(&i.layout, ctx + tp.context_page_state_at, PHASE_BELOW_TRIM))
        }
    });
    original(ctx)
}

/// In place of an async compute context's keeping enqueue `(state, token,
/// cctx)`: the kept page from its cursor at entry is final (the batch may be
/// enqueued on another thread before the function returns); then the
/// function, and if the cursor fell beyond the trim meanwhile on the same
/// page, those bytes too, with the mark lowered to the cursor.
extern "system" fn compute_kick(state: usize, token: usize, cctx: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 =
        unsafe { original(h::COMPUTE_KICK) };
    let Some(Image {
        layout: t,
        base: image,
    }) = live()
    else {
        return original(state, token, cctx);
    };
    // SAFETY: the context's page state the title passed, alive for this call
    // and after it (its context's).
    let entry = unsafe { kept(t, *image, state) };
    let result = original(state, token, cctx);
    if let Some(entry) = entry {
        // SAFETY: as above.
        let now = unsafe { page_state(t, state) };
        let expected = trimmed(t, entry);
        if now.record == entry.record && now.cursor < expected {
            tell(now.cursor, entry.cursor - now.cursor);
            if let Some(mark) = MARKS.pool(t, *image).and_then(|p| p.mark(entry.memory)) {
                mark.store(now.cursor, Ordering::Release);
            }
            seen(ASYNC_KICK_ALLOCATED, (expected - now.cursor) as u64);
        }
    }
    result
}

/// A material's instances as its structures hold them now.
struct Instances {
    /// S, the handles H (0: none), the blocks `n` and the table's slots.
    shader: usize,
    handles: usize,
    blocks: usize,
    slots: usize,
}

/// # Safety
/// `material` is 0 or a material the title passed, alive for the call, laid
/// out as `t` says.
unsafe fn instances(t: &Layout, material: usize) -> Option<Instances> {
    let m = &t.materials;
    if material == 0 {
        return None;
    }
    // SAFETY: by the contract: P at +0, S at P+0, each read only when not 0.
    unsafe {
        let p: usize = load(material);
        if p == 0 {
            return None;
        }
        let shader: usize = load(p);
        if shader == 0 {
            return None;
        }
        Some(Instances {
            shader,
            handles: load(material + m.handles_at),
            blocks: usize::from(load::<u8>(shader + m.block_count_at)),
            slots: usize::from(load::<u8>(p + m.table_slots_at)),
        })
    }
}

/// Handle `i` of the instances (its pointer at +0).
fn handle(t: &Layout, of: &Instances, i: usize) -> usize {
    of.handles + t.materials.handle * i
}

/// # Safety
/// `of` was read by [`instances`] with handles; handle `i` exists.
unsafe fn stamp(t: &Layout, of: &Instances, i: usize) -> u64 {
    // SAFETY: by the contract.
    unsafe { load(handle(t, of, i) + t.materials.stamp_at) }
}

/// Block `k`'s instance is final.
///
/// # Safety
/// `of` was read by [`instances`] with handles.
unsafe fn block_written(t: &Layout, of: &Instances, k: usize) {
    if k >= of.blocks {
        return;
    }
    // SAFETY: by the contract: handle k of n, and the shader's sizes (u16
    // each), read only when not 0.
    unsafe {
        let sizes: usize = load(of.shader + t.materials.block_sizes_at);
        if sizes == 0 {
            return;
        }
        let size = usize::from(load::<u16>(sizes + size_of::<u16>() * k));
        let ptr: usize = load(handle(t, of, k));
        if ptr != 0 && size != 0 {
            tell(ptr, size);
        }
    }
}

/// The slot table's instance is final.
///
/// # Safety
/// `of` was read by [`instances`] with handles.
unsafe fn table_written(t: &Layout, of: &Instances) {
    if of.slots == 0 {
        return;
    }
    // SAFETY: by the contract: with slots, the handles are n + 1 and the
    // table's is H[n].
    let ptr: usize = unsafe { load(handle(t, of, of.blocks)) };
    if ptr != 0 {
        tell(ptr, t.materials.table_slot * of.slots);
    }
}

/// The setters of a material's constants in flight, which can be inside
/// their function while another thread binds that material (set a
/// parameter, set a slot, rebuild the table), by the material each was
/// passed. A setter that replaces a stamped instance stores the new handle
/// before it fills the new instance, and one that finds the instance
/// unstamped writes it in place; neither holds anything against a bind. A
/// bind in between binds and stamps the handle as it then stands, and the
/// bytes announced for it are of an instance still being written. Here the
/// copy is taken when a list is submitted, which can come before the
/// setter's own announcement at its return. So a bind whose material has a
/// setter in flight ends only when that setter's announcement is made
/// ([`setters_done`]): what was announced for the bind is then complete, and
/// the setter's announcement comes after it. The setters take only the
/// pool's free-list lock and the current thread's allocator, and none of
/// them waits for a recording thread or calls a bind, so a waiting bind
/// cannot hold up what it waits for.
struct Setters {
    materials: Mutex<Vec<usize>>,
    done: Condvar,
}

static SETTERS: Setters = Setters {
    materials: Mutex::new(Vec::new()),
    done: Condvar::new(),
};

/// How many entries [`SETTERS`] holds: read by every bind with no lock, so
/// that binds take the lock only while some setter is in flight.
static SETTING: AtomicUsize = AtomicUsize::new(0);

/// A setter of the material's constants in flight on this thread, from
/// before its function to after its announcement.
struct Setting(usize);

impl Setting {
    /// Entered before the title's function: the count's increment is a
    /// locked instruction, so it is visible before any store or load of the
    /// function (the handle's store, the stamp's test).
    fn new(material: usize) -> Self {
        let mut materials = SETTERS
            .materials
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        materials.push(material);
        SETTING.fetch_add(1, Ordering::SeqCst);
        Setting(material)
    }
}

impl Drop for Setting {
    /// Left after the setter's announcement is made.
    fn drop(&mut self) {
        let mut materials = SETTERS
            .materials
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = materials.iter().position(|&m| m == self.0) {
            materials.swap_remove(i);
        }
        SETTING.fetch_sub(1, Ordering::SeqCst);
        drop(materials);
        SETTERS.done.notify_all();
    }
}

/// At the end of a bind of `material`, with a setter in flight somewhere:
/// waits until no setter of `material` is.
fn setters_done(material: usize) {
    seen(BIND_WHILE_SETTING, 1);
    let mut materials = SETTERS
        .materials
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !materials.contains(&material) {
        return;
    }
    seen(BIND_WAITED, 1);
    while materials.contains(&material) {
        materials = SETTERS
            .done
            .wait(materials)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// The instances of the material at `material`, as its writer left them.
fn material_written(t: &Layout, material: usize, blocks: bool, table: bool) {
    // SAFETY: the material the title passed to the writer, alive at its
    // return; the handles read only when not 0.
    unsafe {
        let Some(of) = instances(t, material).filter(|of| of.handles != 0) else {
            return;
        };
        if blocks {
            for k in 0..of.blocks {
                block_written(t, &of, k);
            }
        }
        if table {
            table_written(t, &of);
        }
    }
}

/// In place of the creation of a material's constants `(material)`: the
/// function, then every block and the table.
extern "system" fn constants_create(material: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(h::CONSTANTS_CREATE) };
    let result = original(material);
    if let Some(i) = live() {
        material_written(&i.layout, material, true, true);
    }
    result
}

/// In place of the setter of one parameter `(material, param, source,
/// size)`: the function, then the parameter's block (its handle read after
/// the function, which may have replaced it); parameter 0 writes nothing. A
/// setter in flight ([`Setting`]) from before the function to after the
/// block.
extern "system" fn constants_set(material: usize, param: usize, source: usize, size: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize, usize) -> u64 =
        unsafe { original(h::CONSTANTS_SET) };
    let Some(i) = live() else {
        return original(material, param, source, size);
    };
    let _setting = Setting::new(material);
    let result = original(material, param, source, size);
    // A byte, in the low byte of its register.
    let param = param & 0xff;
    if param != 0 {
        let (t, m) = (&i.layout, &i.layout.materials);
        // SAFETY: the material the title passed, alive at the return: its
        // shader's parameter table (read only when not 0) and the block it
        // names.
        unsafe {
            if let Some(of) = instances(t, material).filter(|of| of.handles != 0) {
                let params: usize = load(of.shader + m.params_at);
                if params != 0 {
                    let k = load::<u16>(params + m.param_stride * (param - 1) + m.param_block_at);
                    block_written(t, &of, usize::from(k));
                }
            }
        }
    }
    result
}

/// In place of the copy of one parameter from another material `(material,
/// param, source, source param)`: the function, then, for a constant
/// parameter, its block, which the function wrote whole in place whatever
/// the instance's stamp.
extern "system" fn constants_copy(
    material: usize,
    param: usize,
    source: usize,
    source_param: usize,
) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize, usize) -> u64 =
        unsafe { original(h::CONSTANTS_COPY) };
    let result = original(material, param, source, source_param);
    // A byte, in the low byte of its register.
    let param = param & 0xff;
    if param != 0
        && let Some(i) = live()
    {
        let (t, m) = (&i.layout, &i.layout.materials);
        // SAFETY: the material the title passed, alive at the return: its
        // shader's parameter table (read only when not 0), the parameter's
        // kind and the block it names.
        unsafe {
            if let Some(of) = instances(t, material).filter(|of| of.handles != 0) {
                let params: usize = load(of.shader + m.params_at);
                if params != 0 {
                    let record = params + m.param_stride * (param - 1);
                    if load::<u8>(record + m.param_kind_at) == m.param_constant {
                        block_written(t, &of, usize::from(load::<u16>(record + m.param_block_at)));
                    }
                }
            }
        }
    }
    result
}

/// In place of the setter of one texture slot `(material, slot)`: the
/// function, then the table; its value passed back. A setter in flight
/// ([`Setting`]) from before the function to after the table.
extern "system" fn slot_set(material: usize, slot: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize) -> u64 = unsafe { original(h::SLOT_SET) };
    let Some(i) = live() else {
        return original(material, slot);
    };
    let setting = Setting::new(material);
    let result = original(material, slot);
    material_written(&i.layout, material, false, true);
    drop(setting);
    result
}

/// In place of the rebuild of the slot table `(material)`: the function,
/// then the table. A setter in flight ([`Setting`]) from before the function
/// to after the table.
extern "system" fn slot_rebuild(material: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(h::SLOT_REBUILD) };
    let Some(i) = live() else {
        return original(material);
    };
    let setting = Setting::new(material);
    let result = original(material);
    material_written(&i.layout, material, false, true);
    drop(setting);
    result
}

/// In place of the bind of a material's constants `(material, ctx,
/// descriptor)`: each handle the descriptor names whose stamp is 0 (bound
/// for the first time since it was written; a later writer of a stamped
/// handle replaces it) is final; then the function, which reads the handles
/// again, binds and stamps them all; then, while a setter of the material is
/// in flight, the wait for its announcement ([`setters_done`]). The
/// function's stamps and the load of [`SETTING`] are kept in order by a full
/// fence: a setter the load does not see had not entered when the stamps
/// were stored, so its stamp test finds them and it writes a new instance
/// this bind did not name; one that published a handle this bind read had
/// entered before. Once per draw: a load per named handle when there is
/// nothing to announce, the fence, and a load of the count.
extern "system" fn constants_bind(material: usize, ctx: usize, descriptor: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 =
        unsafe { original(h::CONSTANTS_BIND) };
    let Some(i) = live().filter(|_| descriptor != 0) else {
        return original(material, ctx, descriptor);
    };
    let (t, m) = (&i.layout, &i.layout.materials);
    // SAFETY: the material and the descriptor the title passed, alive for
    // this call: the descriptor's bytes as the layout says, the handles it
    // names (which the function stamps).
    unsafe {
        if let Some(of) = instances(t, material).filter(|of| of.handles != 0) {
            let root: u8 = load(descriptor + m.bind_root_at);
            let view: u8 = load(descriptor + m.bind_view_at);
            if (root != m.no_root_constant || view != 0)
                && of.slots != 0
                && stamp(t, &of, of.blocks) == 0
            {
                table_written(t, &of);
            }
            let textures = usize::from(load::<u8>(descriptor + m.bind_textures_at));
            let blocks_at = descriptor + m.bind_textures_at + 1 + textures;
            let named = usize::from(load::<u8>(blocks_at));
            for j in 0..named {
                let k = usize::from(load::<u8>(blocks_at + 1 + j));
                if k < of.blocks && stamp(t, &of, k) == 0 {
                    block_written(t, &of, k);
                }
            }
        }
    }
    let result = original(material, ctx, descriptor);
    fence(Ordering::SeqCst);
    if SETTING.load(Ordering::Relaxed) != 0 {
        setters_done(material);
    }
    result
}

/// In place of the writer of one 48-byte record `(set)`: whether it writes a
/// record is read at entry; then the function, and the record it wrote, by
/// the index it returns (passed back).
extern "system" fn record_rebuild(set: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(h::RECORD_REBUILD) };
    let Some(Image {
        layout: t,
        base: image,
    }) = live()
    else {
        return original(set);
    };
    let r = &t.records;
    // SAFETY: the set the title passed, alive for this call.
    let writes = set != 0 && unsafe { load::<i64>(set + r.rebuild_at) } < 0;
    let result = original(set);
    if writes {
        // SAFETY: the title's global, the pool's descriptor (read only when
        // not 0): its records' base and stride.
        unsafe {
            let pool: usize = global(image + r.pool);
            if pool != 0 {
                let records: usize = load(pool + r.records_at);
                let stride = load::<u32>(pool + r.stride_at) as usize;
                let index = (result & r.index_mask) as usize;
                if records != 0 {
                    tell(records + index * stride, r.record);
                }
            }
        }
    }
    result
}

/// In place of the builder of an item's draw record `(item, model, a, b, e)`
/// (the fifth on the stack, passed on there): the function, then the item's
/// 92-byte record, which it writes on every path after its write-backs.
extern "system" fn draw_record_build(item: usize, model: usize, a: u64, b: u64, e: u64) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, u64, u64, u64) -> u64 =
        unsafe { original(h::DRAW_RECORD_BUILD) };
    let result = original(item, model, a, b, e);
    if item != 0
        && let Some(i) = live()
    {
        // SAFETY: the item the title passed; its caller uses it after the
        // call, so it is alive at the return.
        let record: usize = unsafe { load(item + i.layout.draw_record_at) };
        if record != 0 {
            tell(record, i.layout.draw_record);
        }
    }
    result
}

/// The item of `entity` for `view` with sub-item 0; 0 if it has none.
///
/// # Safety
/// `entity` is an entity the view's list names, alive while the view's
/// finish job runs, laid out as `v` says.
unsafe fn view_item(v: &h::Views, entity: usize, view: u32) -> usize {
    // SAFETY: by the contract: the entity's count of items and their
    // addresses, each item's key read only when the address is not 0.
    unsafe {
        let count = (load::<u32>(entity + v.item_count_at) as usize).min(v.items_most);
        for i in 0..count {
            let item: usize = load(entity + v.items_at + size_of::<u64>() * i);
            if item == 0 {
                continue;
            }
            let key: u32 = load(item + v.item_key_at);
            if key >> v.view_shift == view && (key >> v.sub_shift) & v.sub_mask == 0 {
                return item;
            }
        }
    }
    0
}

/// In place of a view's finish job `(vis)`: the function, then the per-LOD
/// instance lists of the items it filled, final now: the items of the
/// view's entities that are not passed over, each list whole (as many
/// entries as the item's draw record says; the function fills a part).
extern "system" fn view_lists_finish(vis: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(h::VIEW_LISTS_FINISH) };
    let result = original(vis);
    let Some(Image {
        layout: t,
        base: image,
    }) = live()
    else {
        return result;
    };
    if vis != 0 {
        // SAFETY: the view the title passed, alive at the return (its finish
        // job goes on with it); its list, which the function has just walked
        // and no other thread changes while the view's job runs.
        unsafe { view_lists(t, *image, vis) };
    }
    result
}

/// # Safety
/// As [`view_lists_finish`]'s call.
unsafe fn view_lists(t: &Layout, image: usize, vis: usize) {
    let v = &t.views;
    // SAFETY: by the contract; each entity and item as the function read them.
    unsafe {
        let view = load::<i32>(vis + v.view_at);
        if view < 0 {
            return;
        }
        let list = image + v.lists + v.list_stride * view as usize;
        let count = global::<u32>(list + v.count_at) as usize;
        let entries: usize = global(list + v.entries_at);
        if entries == 0 {
            return;
        }
        // Consecutive entries of one entity are the rule: its item is told
        // once.
        let (mut last, mut told) = (0, 0);
        for i in 0..count.min(WALK_GUARD) {
            let entity: usize = load(entries + v.entry * i + v.entry_entity_at);
            if entity == 0 || entity == last || load::<u8>(entity + v.skip_at) & v.skip_bit != 0 {
                continue;
            }
            last = entity;
            let item = view_item(v, entity, view as u32);
            if item == 0 || item == told {
                continue;
            }
            told = item;
            let record: usize = load(item + t.draw_record_at);
            if record == 0 {
                continue;
            }
            let bytes = load::<u32>(record + v.record_count_at) as usize * v.list_entry;
            for lod in 0..v.lods {
                let lod_list: usize = load(item + v.lod_lists_at + size_of::<u64>() * lod);
                if lod_list != 0 && bytes != 0 {
                    tell(lod_list, bytes);
                }
            }
        }
        if count > WALK_GUARD {
            seen(WALK_STOPPED, 1);
        }
    }
}

/// The detours' addresses, by the indices of `victory_game::hooks::heap`.
pub fn routines() -> [usize; h::COUNT] {
    let mut r = [0; h::COUNT];
    r[h::FLUSH_RANGE] = flush_range as *const () as usize;
    r[h::FRAME_FLIP] = frame_flip as *const () as usize;
    r[h::QUEUE_LISTS] = queue_lists as *const () as usize;
    r[h::QUEUE_BATCH] = queue_batch as *const () as usize;
    r[h::QUEUE_DISCARD] = queue_discard as *const () as usize;
    r[h::CONTEXT_KICK] = context_kick as *const () as usize;
    r[h::COMPUTE_KICK] = compute_kick as *const () as usize;
    r[h::PHASE_SUBMIT] = phase_submit as *const () as usize;
    r[h::CONSTANTS_CREATE] = constants_create as *const () as usize;
    r[h::CONSTANTS_SET] = constants_set as *const () as usize;
    r[h::CONSTANTS_COPY] = constants_copy as *const () as usize;
    r[h::SLOT_SET] = slot_set as *const () as usize;
    r[h::SLOT_REBUILD] = slot_rebuild as *const () as usize;
    r[h::CONSTANTS_BIND] = constants_bind as *const () as usize;
    r[h::RECORD_REBUILD] = record_rebuild as *const () as usize;
    r[h::DRAW_RECORD_BUILD] = draw_record_build as *const () as usize;
    r[h::VIEW_LISTS_FINISH] = view_lists_finish as *const () as usize;
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = 0x100;

    /// A leaked, zeroed, 8-aligned block of `bytes` bytes: fake title memory.
    fn block(bytes: usize) -> usize {
        Box::leak(vec![0u64; bytes.div_ceil(8)].into_boxed_slice()).as_ptr() as usize
    }

    fn put<T: Copy>(at: usize, v: T) {
        // SAFETY: inside a block of ours.
        unsafe { (at as *mut T).write_unaligned(v) }
    }

    /// The layout with small offsets for the globals, the fake image and the
    /// transient pool of four pages made from it (once: the marks are
    /// global).
    fn fixture() -> (Layout, usize, usize) {
        static MADE: OnceLock<(usize, usize)> = OnceLock::new();
        let mut t = h::LAYOUT_SERIES_1_0_2_1;
        (t.transient.pool_base, t.transient.pool_size) = (0, 8);
        (t.transient.page_count, t.transient.page_size) = (16, 20);
        t.views.lists = 64;
        let &(image, pool) = MADE.get_or_init(|| {
            let (image, pool) = (block(256), block(4 * PAGE));
            put(image, pool);
            put(image + 8, (4 * PAGE) as u64);
            put(image + 16, 4u32);
            put(image + 20, PAGE as u32);
            (image, pool)
        });
        (t, image, pool)
    }

    /// A chain of page records at `at`, each holding one page's memory.
    fn chain(link: usize, pages: &[usize]) -> usize {
        let t = h::LAYOUT_SERIES_1_0_2_1.transient;
        let records: Vec<usize> = pages.iter().map(|_| block(0x100)).collect();
        for (i, &page) in pages.iter().enumerate() {
            put(records[i] + t.page_memory_at, page);
            put(records[i] + link, records.get(i + 1).copied().unwrap_or(0));
        }
        records.first().copied().unwrap_or(0)
    }

    /// A batch with one entry whose freed chain holds `freed` and whose
    /// taken chain holds `taken`.
    fn batch(freed: &[usize], taken: &[usize]) -> usize {
        let t = h::LAYOUT_SERIES_1_0_2_1.transient;
        let (batch, entry) = (block(0x100), block(0x100));
        put(batch + t.batch_entries_at, entry);
        put(entry + t.entry_freed_at, chain(t.page_next_at, freed));
        put(entry + t.entry_taken_at, chain(t.page_next_taken_at, taken));
        batch
    }

    #[test]
    fn a_released_page_goes_up_whole_or_below_its_mark() {
        let (t, image, pool) = fixture();
        let (unmarked, marked) = (pool, pool + PAGE);
        let marks = MARKS.pool(&t, image).expect("the fake pool");
        marks
            .mark(marked)
            .expect("a page")
            .store(marked + 0x40, Ordering::Release);
        let told = sink::collect(|| {
            // SAFETY: the fake batch, laid out as the layout says.
            unsafe { release_freed(&t, image, batch(&[unmarked, marked], &[])) }
        });
        assert_eq!(told, [(unmarked, PAGE), (marked, 0x40)]);
        assert_eq!(
            marks.mark(marked).expect("a page").load(Ordering::Relaxed),
            0,
            "forgotten"
        );
    }

    #[test]
    fn a_mark_outside_its_page_is_ignored_and_counted() {
        let (t, image, pool) = fixture();
        let page = pool + 2 * PAGE;
        let marks = MARKS.pool(&t, image).expect("the fake pool");
        marks
            .mark(page)
            .expect("a page")
            .store(page + 3 * PAGE, Ordering::Release);
        let before = SEEN[STALE_MARK].load(Ordering::Relaxed);
        let told = sink::collect(|| release_page(Some(marks), page, PAGE));
        assert_eq!(told, [(page, PAGE)]);
        assert!(SEEN[STALE_MARK].load(Ordering::Relaxed) > before);
    }

    #[test]
    fn the_pages_a_context_retired_go_up_unless_kept_or_freed() {
        let (t, image, pool) = fixture();
        let (kept_page, freed, retired) = (pool, pool + PAGE, pool + 2 * PAGE);
        let batch = batch(&[freed], &[kept_page, freed, retired]);
        let told = sink::collect(|| {
            // SAFETY: the fake batch.
            unsafe {
                enqueue_pages(
                    &t,
                    image,
                    batch,
                    Held {
                        kept: kept_page,
                        left: None,
                    },
                )
            }
        });
        assert_eq!(told, [(freed, PAGE), (retired, PAGE)]);
    }

    #[test]
    fn a_page_left_since_its_kick_goes_up_to_its_cursor() {
        let (t, image, pool) = fixture();
        let page = pool + 3 * PAGE;
        let marks = MARKS.pool(&t, image).expect("the fake pool");
        marks
            .mark(page)
            .expect("a page")
            .store(page + 0x30, Ordering::Release);
        let held = Held {
            kept: 0,
            left: Some((page, page + 0x30)),
        };
        let told = sink::collect(|| {
            // SAFETY: an empty batch.
            unsafe { enqueue_pages(&t, image, block(0x100), held) }
        });
        assert_eq!(told, [(page, 0x30)]);
    }

    #[test]
    fn a_kept_page_goes_up_from_its_cursor_to_its_mark_and_the_mark_follows() {
        let (t, image, pool) = fixture();
        // Pages 0 to 3 are used by the other tests; a second pool would
        // clash with the marks, so this one takes page 1 after it is idle.
        let page = pool + PAGE;
        let marks = MARKS.pool(&t, image).expect("the fake pool");
        marks
            .mark(page)
            .expect("a page")
            .store(0, Ordering::Release);
        let tp = t.transient;
        let (state, record) = (block(0x100), block(0x100));
        put(state + tp.page_at, record);
        put(record + tp.page_memory_at, page);
        put(state + tp.left_at, 0x80u32);
        put(state + tp.cursor_at, page + 0x80);
        // SAFETY: the fake page state.
        let first = sink::collect(|| {
            // SAFETY: the fake page state.
            let _ = unsafe { kept(&t, image, state) };
        });
        assert_eq!(first, [(page + 0x80, 0x80)], "no mark: up to the end");
        put(state + tp.cursor_at, page + 0x40);
        // SAFETY: as above.
        let second = sink::collect(|| {
            // SAFETY: the fake page state.
            let _ = unsafe { kept(&t, image, state) };
        });
        assert_eq!(second, [(page + 0x40, 0x40)], "up to the earlier cursor");
        assert_eq!(
            marks.mark(page).expect("a page").load(Ordering::Relaxed),
            page + 0x40
        );
    }

    #[test]
    fn the_trim_lowers_the_cursor_by_the_remainder_within_what_is_left() {
        let (t, ..) = fixture();
        let at = |cursor, left| {
            trimmed(
                &t,
                PageState {
                    record: 1,
                    memory: 0,
                    cursor,
                    left,
                },
            )
        };
        let trim = t.transient.trim;
        assert_eq!(at(3 * trim + 0x10, 0x1000), 3 * trim);
        assert_eq!(at(3 * trim + 0x10, 4), 3 * trim + 0x0C);
    }

    #[test]
    fn a_materials_blocks_and_table_go_up_by_their_sizes() {
        let (t, ..) = fixture();
        let m = t.materials;
        let (material, p, shader) = (block(0x100), block(4096), block(0x100));
        put(material, p);
        put(p, shader);
        put(p + m.table_slots_at, 3u8);
        let (sizes, params) = (block(16), block(64));
        put(shader + m.block_count_at, 2u8);
        put(shader + m.block_sizes_at, sizes);
        put(shader + m.params_at, params);
        put(sizes, 16u16);
        put(sizes + 2, 32u16);
        let handles = block(64);
        put(material + m.handles_at, handles);
        let (a, b, table) = (block(64), block(64), block(64));
        for (i, ptr) in [a, b, table].into_iter().enumerate() {
            put(handles + m.handle * i, ptr);
        }
        let told = sink::collect(|| material_written(&t, material, true, true));
        assert_eq!(told, [(a, 16), (b, 32), (table, 3 * m.table_slot)]);
        let table_only = sink::collect(|| material_written(&t, material, false, true));
        assert_eq!(table_only, [(table, 3 * m.table_slot)]);
        // SAFETY: the fake material, with handles.
        let of = unsafe { instances(&t, material) }.expect("instances");
        let one = sink::collect(|| {
            // SAFETY: as above; block 1 exists, block 5 does not.
            unsafe {
                block_written(&t, &of, 1);
                block_written(&t, &of, 5);
            }
        });
        assert_eq!(one, [(b, 32)]);
    }

    #[test]
    fn a_views_lod_lists_go_up_once_per_item_at_the_records_count() {
        let (t, image, _) = fixture();
        let v = t.views;
        let (vis, entries, entity, item, record) = (
            block(0x400),
            block(48),
            block(0x400),
            block(0x100),
            block(0x100),
        );
        let lists = [block(64), 0, block(64), 0];
        put(vis + v.view_at, 1i32);
        let list = image + v.lists + v.list_stride;
        put(list + v.count_at, 2u32);
        put(list + v.entries_at, entries);
        put(entries + v.entry_entity_at, entity);
        put(entries + v.entry + v.entry_entity_at, entity);
        put(entity + v.item_count_at, 1u32);
        put(entity + v.items_at, item);
        put(item + v.item_key_at, 1u32 << v.view_shift);
        put(item + t.draw_record_at, record);
        put(record + v.record_count_at, 5u32);
        for (i, l) in lists.into_iter().enumerate() {
            put(item + v.lod_lists_at + 8 * i, l);
        }
        let told = sink::collect(|| {
            // SAFETY: the fake view, list, entity and item.
            unsafe { view_lists(&t, image, vis) }
        });
        assert_eq!(told, [(lists[0], 20), (lists[2], 20)]);
        // Another view's item is not the one.
        put(item + v.item_key_at, 2u32 << v.view_shift);
        // SAFETY: as above.
        let none = sink::collect(|| unsafe { view_lists(&t, image, vis) });
        assert!(none.is_empty());
    }

    #[test]
    fn the_detours_are_all_distinct() {
        let r = routines();
        assert!(r.iter().all(|&a| a != 0));
        let mut sorted = r.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), h::COUNT);
    }
}
