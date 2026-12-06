//! What the title's graphics-heap functions mean: each event turns the
//! arguments of one function (and the title memory they point to) into the
//! byte ranges of the heap the function wrote, plus the page and mark
//! bookkeeping some of them need across calls. Plain functions over a
//! [`ReadMem`], so they run on fake memory in tests; the code that detours
//! the functions (`apps/victory`) reads real memory and hands the ranges to
//! `victory_gpu::announce`. Nothing here depends on the GPU side.
//!
//! The functions and structure layouts are in [`super::heap`]; this file
//! holds no offsets of the title's besides that table.
//!
//! Rewritten for this project after reading the layer `larp-amd` (GPL-3.0)
//! builds on the same title, `apps/larp/src/heap_events.rs` at commit
//! a02f916; the page and mark bookkeeping follows its reading of the
//! title's code. Left out of that file: the workaround that removes entries
//! from a view's list to end a hang (not an announcement) and the frame
//! pacing call of its flip hook.
//!
//! Each event is split where the title's function is: what is read before it
//! runs (`*_enter`, notes, guards) and what after (`*_returned`, the plain
//! name); the detour calls them around the function in that order.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};

use super::heap::Layout;

/// Reads the title's memory: `out` is filled from `address`; false if the
/// bytes cannot be read (the event then reads zeros, which every structure
/// here takes for "none").
pub trait ReadMem {
    fn read(&self, address: usize, out: &mut [u8]) -> bool;
}

/// Typed reads over a [`ReadMem`]; an unreadable field is 0.
struct Mem<'a>(&'a dyn ReadMem);

impl Mem<'_> {
    fn bytes<const N: usize>(&self, address: usize) -> [u8; N] {
        let mut b = [0; N];
        if !self.0.read(address, &mut b) {
            b = [0; N];
        }
        b
    }
    fn u8(&self, a: usize) -> u8 {
        self.bytes::<1>(a)[0]
    }
    fn u16(&self, a: usize) -> u16 {
        u16::from_le_bytes(self.bytes(a))
    }
    fn u32(&self, a: usize) -> u32 {
        u32::from_le_bytes(self.bytes(a))
    }
    fn i32(&self, a: usize) -> i32 {
        i32::from_le_bytes(self.bytes(a))
    }
    fn i64(&self, a: usize) -> i64 {
        i64::from_le_bytes(self.bytes(a))
    }
    fn u64(&self, a: usize) -> u64 {
        u64::from_le_bytes(self.bytes(a))
    }
    fn ptr(&self, a: usize) -> usize {
        self.u64(a) as usize
    }
}

/// `[at, at + len)` of the heap is written (and final until written again).
fn tell(out: &mut Vec<Range<usize>>, at: usize, len: usize) {
    if let Some(end) = at.checked_add(len)
        && len > 0
    {
        out.push(at..end);
    }
}

/// What the events saw that the reading of the title's code says does not
/// happen, by the indices below.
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
/// ([`HeapEvents::bind_returned`]): what was announced for the bind is then
/// complete, and the setter's announcement comes after it. The setters take
/// only the pool's free-list lock and the current thread's allocator, and
/// none of them waits for a recording thread or calls a bind, so a waiting
/// bind cannot hold up what it waits for.
struct Setters {
    materials: Mutex<Vec<usize>>,
    done: Condvar,
    /// How many entries `materials` holds: read by every bind with no lock,
    /// so that binds take the lock only while some setter is in flight.
    count: AtomicUsize,
}

/// A setter of a material's constants in flight on this thread, from before
/// its function to after its announcement: dropped once the announcement is
/// made.
pub struct Setting<'a> {
    of: &'a Setters,
    material: usize,
}

impl Drop for Setting<'_> {
    fn drop(&mut self) {
        let mut materials = self.of.materials.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = materials.iter().position(|&m| m == self.material) {
            materials.swap_remove(i);
        }
        self.of.count.fetch_sub(1, Ordering::SeqCst);
        drop(materials);
        self.of.done.notify_all();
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

/// What a keeping enqueue's context holds at its nested enqueue: its kept
/// page's memory (0: none), and the page it kept at its keeping enqueue
/// before with the cursor it had there, if it has left that page since.
#[derive(Clone, Copy, Default)]
struct Held {
    kept: usize,
    left: Option<(usize, usize)>,
}

/// A keeping enqueue of the graphics queue running on this thread: its
/// context's page state address, that state at the outer function's entry,
/// and the counter for the cursor's fall beyond the trim.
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
pub struct KeepNote(Option<Keeping>);

impl Drop for KeepNote {
    fn drop(&mut self) {
        KEEPING.set(self.0);
    }
}

/// What a compute kick read at its entry, for [`HeapEvents::compute_kick_returned`].
pub struct KickEntry(PageState);

/// What the flip says besides ranges, for the report.
#[derive(Default)]
pub struct Flip {
    /// Written ranges.
    pub written: Vec<Range<usize>>,
    /// The ranges only the card writes.
    pub card_only: Vec<Range<usize>>,
    /// Names for the heap's regions.
    pub named: Vec<(Range<usize>, &'static str)>,
}

const NAMES: [[&str; 3]; 6] = [
    ["frame heap 0, buffer 0", "frame heap 0, buffer 1", "frame heap 0, buffer 2"],
    ["frame heap 1, buffer 0", "frame heap 1, buffer 1", "frame heap 1, buffer 2"],
    ["frame heap 2, buffer 0", "frame heap 2, buffer 1", "frame heap 2, buffer 2"],
    ["frame heap 3, buffer 0", "frame heap 3, buffer 1", "frame heap 3, buffer 2"],
    ["frame heap 4, buffer 0", "frame heap 4, buffer 1", "frame heap 4, buffer 2"],
    ["frame heap 5, buffer 0", "frame heap 5, buffer 1", "frame heap 5, buffer 2"],
];

/// A material's instances as its structures hold them now.
struct Instances {
    /// S, the handles H (0: none), the blocks `n` and the table's slots.
    shader: usize,
    handles: usize,
    blocks: usize,
    slots: usize,
}

/// The events of one image's graphics heap, and the state they keep between
/// calls: the write-back job's marks per frame heap, the transient pool's
/// page marks, the setters in flight. A page's mark is set by its context's
/// thread at a kick and taken by the enqueuing or discarding thread at its
/// release, which follows the page's retirement; the enqueues and the
/// discard are the only releases of a page to the free list.
pub struct HeapEvents {
    t: Layout,
    /// The image's base address (the layout's globals are offsets in it).
    image: usize,
    /// Per heap of `written_back`, the base the write-back job wrote back
    /// from and the end of its range ((0, 0): none since the last flip).
    heaps: Mutex<[(usize, usize); 3]>,
    pool: OnceLock<Pool>,
    /// Per context (its page state's address): the page it kept at its last
    /// keeping enqueue of the graphics queue and its cursor there, which is
    /// that page's mark until the page is released.
    last_kept: Mutex<BTreeMap<usize, (usize, usize)>>,
    setters: Setters,
    seen: [AtomicU64; 8],
}

impl HeapEvents {
    pub fn new(layout: Layout, image: usize) -> Self {
        HeapEvents {
            t: layout,
            image,
            heaps: Mutex::new([(0, 0); 3]),
            pool: OnceLock::new(),
            last_kept: Mutex::new(BTreeMap::new()),
            setters: Setters {
                materials: Mutex::new(Vec::new()),
                done: Condvar::new(),
                count: AtomicUsize::new(0),
            },
            seen: [const { AtomicU64::new(0) }; 8],
        }
    }

    fn seen(&self, what: usize, n: u64) {
        self.seen[what].fetch_add(n, Ordering::Relaxed);
    }

    /// The line of what the events saw that should not happen.
    pub fn seen_line(&self) -> String {
        let n = |i: usize| self.seen[i].load(Ordering::Relaxed);
        format!(
            "page walks stopped {}, pages outside the pool {}, stale marks {}, bytes below the \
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
        )
    }

    /// An address inside the graphics heap's own title buffer, once the
    /// title has made the transient pool (its first page): 0 before that.
    pub fn heap_address(&self, m: &dyn ReadMem) -> usize {
        Mem(m).ptr(self.image + self.t.transient.pool_base)
    }

    fn pool(&self, m: &Mem) -> Option<&Pool> {
        if let Some(pool) = self.pool.get() {
            return Some(pool);
        }
        let tp = &self.t.transient;
        let (base, page, count) = (
            m.ptr(self.image + tp.pool_base),
            m.u32(self.image + tp.page_size) as usize,
            m.u32(self.image + tp.page_count) as usize,
        );
        if base == 0 || page == 0 || count == 0 {
            return None;
        }
        let marks = (0..count).map(|_| AtomicUsize::new(0)).collect();
        let _ = self.pool.set(Pool { base, page, marks });
        self.pool.get()
    }

    fn job_wrote(&self, i: usize, base: usize, end: usize) {
        self.heaps.lock().unwrap_or_else(PoisonError::into_inner)[i] = (base, end);
    }

    /// Where the job's range of heap `i` ended, if it was of the buffer at
    /// `base`; forgotten either way (the flip moves the heap on).
    fn job_end(&self, i: usize, base: usize) -> Option<usize> {
        let (of, end) = std::mem::take(&mut self.heaps.lock().unwrap_or_else(PoisonError::into_inner)[i]);
        (of == base && base != 0).then_some(end)
    }

    // ---- the cache write-back and the flip ----

    /// Before the cache write-back of `[address, address + len)`: the range
    /// is final. A range from the current base of a heap the job writes back
    /// is the job's (no other writer starts there), and its end is that
    /// heap's mark.
    pub fn flush_range(&self, m: &dyn ReadMem, address: usize, len: usize) -> Vec<Range<usize>> {
        let m = Mem(m);
        let mut out = Vec::new();
        tell(&mut out, address, len);
        let f = &self.t.frame_heaps;
        for (i, &heap) in f.written_back.iter().enumerate() {
            let base = m.ptr(self.image + f.base + size_of::<u64>() * heap);
            if base != 0 && base == address {
                self.job_wrote(i, base, address + len);
            }
        }
        out
    }

    /// Before the frame heaps' flip: the bottom-up ranges of the
    /// written-back heaps the job did not write back (from its mark, or from
    /// the base without one, to the bottom cursor), the heaps' regions for
    /// the report, and the transient pool. The flip runs on the update
    /// thread with the render thread idle, so each heap's base and cursors
    /// are those of the ending frame.
    pub fn flip(&self, m: &dyn ReadMem) -> Flip {
        let m = Mem(m);
        let f = &self.t.frame_heaps;
        let image = self.image;
        let mut out = Flip::default();
        for (i, &heap) in f.written_back.iter().enumerate() {
            // The state's low dword is the bottom cursor.
            let base = m.ptr(image + f.base + size_of::<u64>() * heap);
            let state = m.u64(image + f.state + size_of::<u64>() * heap);
            let start = self.job_end(i, base).unwrap_or(base);
            let end = base + (state as u32) as usize;
            if base != 0 && end > start {
                tell(&mut out.written, start, end - start);
            }
        }
        // The heaps' buffers by name, for the report; the card-only heap's
        // too, which the CPU never writes.
        for (heap, names) in NAMES.iter().enumerate() {
            let count = (m.u32(image + f.counts + size_of::<u32>() * heap) as usize).min(f.buffer_slots);
            let size = m.u32(image + f.sizes + size_of::<u32>() * heap) as usize;
            for (slot, &name) in names.iter().enumerate().take(count) {
                let buffer = m.ptr(image + f.buffers + f.buffer_stride * heap + size_of::<u64>() * slot);
                if buffer != 0 && size != 0 {
                    out.named.push((buffer..buffer + size, name));
                    if heap == f.card_only {
                        out.card_only.push(buffer..buffer + size);
                    }
                }
            }
        }
        let (pool, bytes) = (m.ptr(image + f.pool), m.u64(image + f.pool_size) as usize);
        if pool != 0 && bytes != 0 {
            out.named.push((pool..pool + bytes, "the write-back pool region"));
        }
        let tp = &self.t.transient;
        let (tpool, tbytes) = (m.ptr(image + tp.pool_base), m.u64(image + tp.pool_size) as usize);
        if tpool != 0 && tbytes != 0 {
            out.named.push((tpool..tpool + tbytes, "the transient pool"));
        }
        out
    }

    // ---- the transient pool's pages ----

    /// Each page on one chain of a batch's entries: the chain whose head is
    /// at `head_at` of an entry and whose link is at `next_at` of a page
    /// record. `each(pool, memory, page size)`.
    fn walk_pages(
        &self,
        m: &Mem,
        batch: usize,
        head_at: usize,
        next_at: usize,
        mut each: impl FnMut(Option<&Pool>, usize, usize),
    ) {
        let tp = &self.t.transient;
        let pool = self.pool(m);
        let page = pool.map_or_else(|| m.u32(self.image + tp.page_size) as usize, |p| p.page);
        if batch == 0 || page == 0 {
            return;
        }
        // A page is on one chain at a time.
        let most = pool.map_or(WALK_GUARD, |p| p.marks.len());
        let (mut entries, mut pages) = (0, 0);
        let mut entry = m.ptr(batch + tp.batch_entries_at);
        while entry != 0 {
            entries += 1;
            if entries > WALK_GUARD {
                self.seen(WALK_STOPPED, 1);
                return;
            }
            let mut record = m.ptr(entry + head_at);
            while record != 0 {
                pages += 1;
                if pages > most {
                    self.seen(WALK_STOPPED, 1);
                    return;
                }
                each(pool, m.ptr(record + tp.page_memory_at), page);
                record = m.ptr(record + next_at);
            }
            entry = m.ptr(entry + tp.entry_next_at);
        }
    }

    /// Each page on the freed chains of a batch's entries, the pages the
    /// title releases with the batch.
    fn walk_freed(&self, m: &Mem, batch: usize, each: impl FnMut(Option<&Pool>, usize, usize)) {
        let tp = &self.t.transient;
        self.walk_pages(m, batch, tp.entry_freed_at, tp.page_next_at, each);
    }

    /// One released page at `memory`, `page` bytes: it goes up whole, or
    /// below its mark if it was kicked (the bytes above were told at the
    /// kicks), and its mark is forgotten.
    fn release_page(&self, out: &mut Vec<Range<usize>>, pool: Option<&Pool>, memory: usize, page: usize) {
        if memory == 0 {
            self.seen(OUTSIDE, 1);
            return;
        }
        let end = memory + page;
        let mark = match pool.and_then(|p| p.mark(memory)) {
            Some(mark) => mark.swap(0, Ordering::AcqRel),
            None => {
                self.seen(OUTSIDE, 1);
                0
            }
        };
        let top = match mark {
            0 => end,
            m if (memory..=end).contains(&m) => m,
            _ => {
                self.seen(STALE_MARK, 1);
                end
            }
        };
        tell(out, memory, top.saturating_sub(memory));
    }

    fn page_state(&self, m: &Mem, state: usize) -> PageState {
        let tp = &self.t.transient;
        let record = m.ptr(state + tp.page_at);
        PageState {
            record,
            memory: if record == 0 { 0 } else { m.ptr(record + tp.page_memory_at) },
            cursor: m.ptr(state + tp.cursor_at),
            left: m.u32(state + tp.left_at) as usize,
        }
    }

    /// Where a cursor stands after the trim before a keeping enqueue.
    fn trimmed(&self, state: PageState) -> usize {
        state.cursor - (state.cursor % self.t.transient.trim).min(state.left)
    }

    /// The kept page of the context at `state` as it stands: from its cursor
    /// up to its mark, or to its end without one, is final, and the mark
    /// moves to the cursor. The state read, if the context has a page in the
    /// pool.
    fn kept(&self, m: &Mem, state: usize, out: &mut Vec<Range<usize>>) -> Option<PageState> {
        let now = self.page_state(m, state);
        if now.record == 0 {
            return None;
        }
        let pool = self.pool(m)?;
        let end = now.memory + pool.page;
        if now.memory == 0 || !(now.memory..=end).contains(&now.cursor) {
            self.seen(OUTSIDE, 1);
            return None;
        }
        // A page outside the pool has no mark: its kicks and its release
        // each tell it whole.
        let previous = match pool.mark(now.memory) {
            Some(mark) => mark.swap(now.cursor, Ordering::AcqRel),
            None => {
                self.seen(OUTSIDE, 1);
                0
            }
        };
        let top = match previous {
            0 => end,
            m if (now.cursor..=end).contains(&m) => m,
            _ => {
                self.seen(STALE_MARK, 1);
                end
            }
        };
        tell(out, now.cursor, top.saturating_sub(now.cursor));
        Some(now)
    }

    /// The pages a batch of the graphics queue names, at its enqueue: its
    /// freed pages are final; so are the pages its context retired and still
    /// holds. A context changes page when the current one is full and drops
    /// only its own reference to the old one, while every constants block
    /// bound from the old page keeps one until its slot is bound again or
    /// the context closes; such a page is on no freed chain and is not the
    /// kept page, and the lists a kick enqueues read it. The title names
    /// those pages at the enqueue: every page first taken since the
    /// context's enqueue before is on a chain of the batch's entries, and
    /// the one other page written since is the page kept there, which we
    /// know by its mark. Each page that is neither freed nor kept goes up,
    /// whole or below its mark: nothing but the CPU writes a page of the
    /// pool, and below a retired page's last cursor lie bytes no list of
    /// this lifetime reads. Its release later tells it again.
    fn enqueue_pages(&self, m: &Mem, batch: usize, held: Held, out: &mut Vec<Range<usize>>) {
        let tp = &self.t.transient;
        let mut freed = Vec::new();
        self.walk_freed(m, batch, |pool, memory, page| {
            freed.push(memory);
            self.release_page(out, pool, memory, page);
        });
        self.walk_pages(m, batch, tp.entry_taken_at, tp.page_next_taken_at, |_, memory, page| {
            if memory != 0 && memory != held.kept && !freed.contains(&memory) {
                tell(out, memory, page);
            }
        });
        // The page kept at the keeping enqueue before, left since and not
        // released with this batch (its mark is still that cursor).
        if let Some((memory, cursor)) = held.left
            && cursor > memory
            && let Some(mark) = self.pool(m).and_then(|p| p.mark(memory))
            && mark.load(Ordering::Acquire) == cursor
        {
            tell(out, memory, cursor - memory);
        }
    }

    /// The note for a keeping enqueue of the context at `state`, at the
    /// outer function's entry.
    fn keep_note(&self, m: &Mem, state: usize, below_trim: usize) -> KeepNote {
        let entry = self.page_state(m, state);
        KeepNote(KEEPING.replace(Some(Keeping { state, entry, below_trim })))
    }

    /// At the nested enqueue of a keeping enqueue on this thread (after the
    /// list close and the trim, before anything is posted): the kept page
    /// from the cursor as it stands now, and how far the cursor fell beyond
    /// the trim since the outer entry, on the same page.
    fn kept_at_enqueue(&self, m: &Mem, keeping: Keeping, out: &mut Vec<Range<usize>>) -> Held {
        let now = self.kept(m, keeping.state, out);
        let mut last = self.last_kept.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(now) = now else {
            last.remove(&keeping.state);
            return Held::default();
        };
        let before = last.insert(keeping.state, (now.memory, now.cursor));
        drop(last);
        if now.record == keeping.entry.record {
            let expected = self.trimmed(keeping.entry);
            if now.cursor < expected {
                self.seen(keeping.below_trim, (expected - now.cursor) as u64);
            }
        }
        Held {
            kept: now.memory,
            left: before.filter(|b| b.0 != now.memory),
        }
    }

    /// Before the graphics queue's enqueue of a batch of lists: a keeping
    /// enqueue this thread is in tells its context's kept page; the batch's
    /// freed pages are final, and the pages its context retired and still
    /// holds.
    pub fn queue_lists(&self, m: &dyn ReadMem, batch: usize) -> Vec<Range<usize>> {
        let m = Mem(m);
        let mut out = Vec::new();
        let held = KEEPING
            .take()
            .map_or_else(Held::default, |keeping| self.kept_at_enqueue(&m, keeping, &mut out));
        self.enqueue_pages(&m, batch, held, &mut out);
        out
    }

    /// Before the compute queues' enqueue of a batch: its freed pages are
    /// final.
    pub fn queue_batch(&self, m: &dyn ReadMem, batch: usize) -> Vec<Range<usize>> {
        let m = Mem(m);
        let mut out = Vec::new();
        self.walk_freed(&m, batch, |pool, memory, page| self.release_page(&mut out, pool, memory, page));
        out
    }

    /// Before the discard of a batch never executed: its freed pages go back
    /// to the free list; nothing is told (no list reads them) and their
    /// marks are forgotten so that none outlives the release.
    pub fn queue_discard(&self, m: &dyn ReadMem, batch: usize) {
        self.walk_freed(&Mem(m), batch, |pool, memory, _| {
            if let Some(mark) = pool.and_then(|p| p.mark(memory)) {
                mark.store(0, Ordering::Release);
            }
        });
    }

    /// Before a graphics context's keeping enqueue (its page state at
    /// `state`): noted on this thread for the nested enqueue of lists, which
    /// tells the kept page; the note ends when the result is dropped.
    pub fn context_kick(&self, m: &dyn ReadMem, state: usize) -> KeepNote {
        self.keep_note(&Mem(m), state, KICK_BELOW_TRIM)
    }

    /// Before the end of a render phase of the context `ctx`: when the
    /// context's flag says it enqueues, noted as [`Self::context_kick`] does
    /// for its page state.
    pub fn phase_submit(&self, m: &dyn ReadMem, ctx: usize) -> Option<KeepNote> {
        let m = Mem(m);
        let tp = &self.t.transient;
        (m.u8(ctx + tp.submit_flag_at) == tp.submit_flag)
            .then(|| self.keep_note(&m, ctx + tp.context_page_state_at, PHASE_BELOW_TRIM))
    }

    /// Before an async compute context's keeping enqueue (page state at
    /// `state`): the kept page from its cursor at entry is final (the batch
    /// may be enqueued on another thread before the function returns).
    pub fn compute_kick(&self, m: &dyn ReadMem, state: usize) -> (Vec<Range<usize>>, Option<KickEntry>) {
        let mut out = Vec::new();
        let entry = self.kept(&Mem(m), state, &mut out).map(KickEntry);
        (out, entry)
    }

    /// After that function: if the cursor fell beyond the trim meanwhile on
    /// the same page, those bytes too, with the mark lowered to the cursor.
    pub fn compute_kick_returned(&self, m: &dyn ReadMem, state: usize, entry: Option<KickEntry>) -> Vec<Range<usize>> {
        let m = Mem(m);
        let mut out = Vec::new();
        if let Some(KickEntry(entry)) = entry {
            let now = self.page_state(&m, state);
            let expected = self.trimmed(entry);
            if now.record == entry.record && now.cursor < expected {
                tell(&mut out, now.cursor, entry.cursor - now.cursor);
                if let Some(mark) = self.pool(&m).and_then(|p| p.mark(entry.memory)) {
                    mark.store(now.cursor, Ordering::Release);
                }
                self.seen(ASYNC_KICK_ALLOCATED, (expected - now.cursor) as u64);
            }
        }
        out
    }

    // ---- materials' constants ----

    /// `material`'s structures, if it is a material with handles.
    fn instances(&self, m: &Mem, material: usize) -> Option<Instances> {
        let t = &self.t.materials;
        if material == 0 {
            return None;
        }
        let p = m.ptr(material);
        if p == 0 {
            return None;
        }
        let shader = m.ptr(p);
        if shader == 0 {
            return None;
        }
        Some(Instances {
            shader,
            handles: m.ptr(material + t.handles_at),
            blocks: usize::from(m.u8(shader + t.block_count_at)),
            slots: usize::from(m.u8(p + t.table_slots_at)),
        })
        .filter(|of| of.handles != 0)
    }

    /// Handle `i` of the instances (its pointer at +0).
    fn handle(&self, of: &Instances, i: usize) -> usize {
        of.handles + self.t.materials.handle * i
    }

    fn stamp(&self, m: &Mem, of: &Instances, i: usize) -> u64 {
        m.u64(self.handle(of, i) + self.t.materials.stamp_at)
    }

    /// Block `k`'s instance is final.
    fn block_written(&self, m: &Mem, of: &Instances, k: usize, out: &mut Vec<Range<usize>>) {
        if k >= of.blocks {
            return;
        }
        let sizes = m.ptr(of.shader + self.t.materials.block_sizes_at);
        if sizes == 0 {
            return;
        }
        let size = usize::from(m.u16(sizes + size_of::<u16>() * k));
        let ptr = m.ptr(self.handle(of, k));
        if ptr != 0 && size != 0 {
            tell(out, ptr, size);
        }
    }

    /// The slot table's instance is final.
    fn table_written(&self, m: &Mem, of: &Instances, out: &mut Vec<Range<usize>>) {
        if of.slots == 0 {
            return;
        }
        // With slots, the handles are n + 1 and the table's is H[n].
        let ptr = m.ptr(self.handle(of, of.blocks));
        if ptr != 0 {
            tell(out, ptr, self.t.materials.table_slot * of.slots);
        }
    }

    /// The instances of the material at `material`, as its writer left them.
    fn material_written(&self, m: &Mem, material: usize, blocks: bool, table: bool) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        let Some(of) = self.instances(m, material) else {
            return out;
        };
        if blocks {
            for k in 0..of.blocks {
                self.block_written(m, &of, k, &mut out);
            }
        }
        if table {
            self.table_written(m, &of, &mut out);
        }
        out
    }

    /// A setter of `material`'s constants is about to run (set a parameter,
    /// set a slot, rebuild the table): in flight until the result is
    /// dropped, which is after its announcement. Entered before the title's
    /// function: the count's increment is a locked instruction, so it is
    /// visible before any store or load of the function (the handle's store,
    /// the stamp's test).
    pub fn setting(&self, material: usize) -> Setting<'_> {
        let mut materials = self.setters.materials.lock().unwrap_or_else(PoisonError::into_inner);
        materials.push(material);
        self.setters.count.fetch_add(1, Ordering::SeqCst);
        Setting {
            of: &self.setters,
            material,
        }
    }

    /// After the creation of a material's constants: every block and the
    /// table.
    pub fn constants_created(&self, m: &dyn ReadMem, material: usize) -> Vec<Range<usize>> {
        self.material_written(&Mem(m), material, true, true)
    }

    /// After the setter of one parameter: the parameter's block (its handle
    /// read after the function, which may have replaced it); parameter 0
    /// writes nothing.
    pub fn constants_set(&self, m: &dyn ReadMem, material: usize, param: usize) -> Vec<Range<usize>> {
        let m = Mem(m);
        let t = &self.t.materials;
        let mut out = Vec::new();
        // A byte, in the low byte of its register.
        let param = param & 0xff;
        if param != 0
            && let Some(of) = self.instances(&m, material)
        {
            let params = m.ptr(of.shader + t.params_at);
            if params != 0 {
                let k = m.u16(params + t.param_stride * (param - 1) + t.param_block_at);
                self.block_written(&m, &of, usize::from(k), &mut out);
            }
        }
        out
    }

    /// After the copy of one parameter from another material: for a
    /// constant parameter, its block, which the function wrote whole in
    /// place whatever the instance's stamp.
    pub fn constants_copied(&self, m: &dyn ReadMem, material: usize, param: usize) -> Vec<Range<usize>> {
        let m = Mem(m);
        let t = &self.t.materials;
        let mut out = Vec::new();
        let param = param & 0xff;
        if param != 0
            && let Some(of) = self.instances(&m, material)
        {
            let params = m.ptr(of.shader + t.params_at);
            if params != 0 {
                let record = params + t.param_stride * (param - 1);
                if m.u8(record + t.param_kind_at) == t.param_constant {
                    self.block_written(&m, &of, usize::from(m.u16(record + t.param_block_at)), &mut out);
                }
            }
        }
        out
    }

    /// After the setter of one texture slot or the rebuild of the slot
    /// table: the table.
    pub fn slots_written(&self, m: &dyn ReadMem, material: usize) -> Vec<Range<usize>> {
        self.material_written(&Mem(m), material, false, true)
    }

    /// Before the bind of a material's constants `(material, ctx,
    /// descriptor)`: each handle the descriptor names whose stamp is 0 (bound
    /// for the first time since it was written; a later writer of a stamped
    /// handle replaces it) is final; the function then reads the handles
    /// again, binds and stamps them all.
    pub fn bind(&self, m: &dyn ReadMem, material: usize, descriptor: usize) -> Vec<Range<usize>> {
        let m = Mem(m);
        let t = &self.t.materials;
        let mut out = Vec::new();
        if descriptor == 0 {
            return out;
        }
        if let Some(of) = self.instances(&m, material) {
            let root = m.u8(descriptor + t.bind_root_at);
            let view = m.u8(descriptor + t.bind_view_at);
            if (root != t.no_root_constant || view != 0) && of.slots != 0 && self.stamp(&m, &of, of.blocks) == 0 {
                self.table_written(&m, &of, &mut out);
            }
            let textures = usize::from(m.u8(descriptor + t.bind_textures_at));
            let blocks_at = descriptor + t.bind_textures_at + 1 + textures;
            let named = usize::from(m.u8(blocks_at));
            for j in 0..named {
                let k = usize::from(m.u8(blocks_at + 1 + j));
                if k < of.blocks && self.stamp(&m, &of, k) == 0 {
                    self.block_written(&m, &of, k, &mut out);
                }
            }
        }
        out
    }

    /// After the bind: while a setter of the material is in flight, waits for
    /// its announcement. The function's stamps and the load of the count are
    /// kept in order by a full fence: a setter the load does not see had not
    /// entered when the stamps were stored, so its stamp test finds them and
    /// it writes a new instance this bind did not name; one that published a
    /// handle this bind read had entered before. Once per draw: the fence
    /// and a load of the count.
    pub fn bind_returned(&self, material: usize) {
        fence(Ordering::SeqCst);
        if self.setters.count.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.seen(BIND_WHILE_SETTING, 1);
        let mut materials = self.setters.materials.lock().unwrap_or_else(PoisonError::into_inner);
        if !materials.contains(&material) {
            return;
        }
        self.seen(BIND_WAITED, 1);
        while materials.contains(&material) {
            materials = self.setters.done.wait(materials).unwrap_or_else(PoisonError::into_inner);
        }
    }

    // ---- records ----

    /// Before the writer of one 48-byte record `(set)`: whether it writes a
    /// record is read at entry.
    pub fn record_rebuild(&self, m: &dyn ReadMem, set: usize) -> bool {
        set != 0 && Mem(m).i64(set + self.t.records.rebuild_at) < 0
    }

    /// After it: the record it wrote, by the index it returned.
    pub fn record_rebuilt(&self, m: &dyn ReadMem, result: u64) -> Vec<Range<usize>> {
        let m = Mem(m);
        let r = &self.t.records;
        let mut out = Vec::new();
        // The pool's descriptor: its records' base and stride.
        let pool = m.ptr(self.image + r.pool);
        if pool != 0 {
            let records = m.ptr(pool + r.records_at);
            let stride = m.u32(pool + r.stride_at) as usize;
            let index = (result & r.index_mask) as usize;
            if records != 0 {
                tell(&mut out, records + index * stride, r.record);
            }
        }
        out
    }

    /// After the builder of an item's draw record: the item's 92-byte
    /// record, which it writes on every path after its write-backs.
    pub fn draw_record_built(&self, m: &dyn ReadMem, item: usize) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        if item != 0 {
            let record = Mem(m).ptr(item + self.t.draw_record_at);
            if record != 0 {
                tell(&mut out, record, self.t.draw_record);
            }
        }
        out
    }

    // ---- views ----

    /// The item of `entity` for `view` with sub-item 0; 0 if it has none.
    fn view_item(&self, m: &Mem, entity: usize, view: u32) -> usize {
        let v = &self.t.views;
        let count = (m.u32(entity + v.item_count_at) as usize).min(v.items_most);
        for i in 0..count {
            let item = m.ptr(entity + v.items_at + size_of::<u64>() * i);
            if item == 0 {
                continue;
            }
            let key = m.u32(item + v.item_key_at);
            if key >> v.view_shift == view && (key >> v.sub_shift) & v.sub_mask == 0 {
                return item;
            }
        }
        0
    }

    /// After a view's finish job `(vis)`: the per-LOD instance lists of the
    /// items it filled, final now: the items of the view's entities that are
    /// not passed over, each list whole (as many entries as the item's draw
    /// record says; the function fills a part). The view's list was just
    /// walked by the function and no other thread changes it while the
    /// view's job runs.
    pub fn view_lists_finished(&self, m: &dyn ReadMem, vis: usize) -> Vec<Range<usize>> {
        let m = Mem(m);
        let (t, v) = (&self.t, &self.t.views);
        let mut out = Vec::new();
        if vis == 0 {
            return out;
        }
        let view = m.i32(vis + v.view_at);
        if view < 0 {
            return out;
        }
        let list = self.image + v.lists + v.list_stride * view as usize;
        let count = m.u32(list + v.count_at) as usize;
        let entries = m.ptr(list + v.entries_at);
        if entries == 0 {
            return out;
        }
        // Consecutive entries of one entity are the rule: its item is told
        // once.
        let (mut last, mut told) = (0, 0);
        for i in 0..count.min(WALK_GUARD) {
            let entity = m.ptr(entries + v.entry * i + v.entry_entity_at);
            if entity == 0 || entity == last || m.u8(entity + v.skip_at) & v.skip_bit != 0 {
                continue;
            }
            last = entity;
            let item = self.view_item(&m, entity, view as u32);
            if item == 0 || item == told {
                continue;
            }
            told = item;
            let record = m.ptr(item + t.draw_record_at);
            if record == 0 {
                continue;
            }
            let bytes = m.u32(record + v.record_count_at) as usize * v.list_entry;
            for lod in 0..v.lods {
                let lod_list = m.ptr(item + v.lod_lists_at + size_of::<u64>() * lod);
                if lod_list != 0 && bytes != 0 {
                    tell(&mut out, lod_list, bytes);
                }
            }
        }
        if count > WALK_GUARD {
            self.seen(WALK_STOPPED, 1);
        }
        out
    }
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)] // one announced range, written as the slice it is compared with
mod tests {
    use super::*;
    use crate::hooks::heap::LAYOUT_SERIES_1_0_2_1 as T;

    const PAGE: usize = 0x100;
    const IMAGE: usize = 0x1000_0000;
    const POOL: usize = 0x2000_0000;

    /// Sparse fake title memory: unwritten bytes read 0.
    #[derive(Default)]
    struct Fake(BTreeMap<usize, u8>);

    impl ReadMem for Fake {
        fn read(&self, address: usize, out: &mut [u8]) -> bool {
            for (i, b) in out.iter_mut().enumerate() {
                *b = self.0.get(&(address + i)).copied().unwrap_or(0);
            }
            true
        }
    }

    impl Fake {
        fn put(&mut self, at: usize, bytes: &[u8]) {
            for (i, &b) in bytes.iter().enumerate() {
                self.0.insert(at + i, b);
            }
        }
        fn ptr(&mut self, at: usize, v: usize) {
            self.put(at, &(v as u64).to_le_bytes());
        }
        fn u32(&mut self, at: usize, v: u32) {
            self.put(at, &v.to_le_bytes());
        }
    }

    /// A fake image with the transient pool of four pages made, and the
    /// events over it.
    fn world() -> (Fake, HeapEvents) {
        let mut f = Fake::default();
        let tp = T.transient;
        f.ptr(IMAGE + tp.pool_base, POOL);
        f.put(IMAGE + tp.pool_size, &((4 * PAGE) as u64).to_le_bytes());
        f.u32(IMAGE + tp.page_count, 4);
        f.u32(IMAGE + tp.page_size, PAGE as u32);
        (f, HeapEvents::new(T, IMAGE))
    }

    fn pool_mark(e: &HeapEvents, f: &Fake, page: usize) -> usize {
        e.pool(&Mem(f)).expect("the pool").mark(page).expect("a page").load(Ordering::Relaxed)
    }

    fn set_mark(e: &HeapEvents, f: &Fake, page: usize, v: usize) {
        e.pool(&Mem(f)).expect("the pool").mark(page).expect("a page").store(v, Ordering::Release);
    }

    /// A chain of page records through `link`, each holding one page's
    /// memory; `at` is where the records are laid out.
    fn chain(f: &mut Fake, at: &mut usize, link: usize, pages: &[usize]) -> usize {
        let first = *at;
        for (i, &page) in pages.iter().enumerate() {
            let rec = *at + i * 0x100;
            f.ptr(rec + T.transient.page_memory_at, page);
            f.ptr(rec + link, if i + 1 < pages.len() { rec + 0x100 } else { 0 });
        }
        *at += pages.len().max(1) * 0x100;
        if pages.is_empty() { 0 } else { first }
    }

    /// A batch with one entry whose freed chain holds `freed` and whose
    /// taken chain holds `taken`; `n` tells batches apart.
    fn batch(f: &mut Fake, n: usize, freed: &[usize], taken: &[usize]) -> usize {
        let tp = T.transient;
        let base = 0x3000_0000 + n * 0x1_0000;
        let (batch, entry) = (base, base + 0x100);
        let mut at = base + 0x1000;
        f.ptr(batch + tp.batch_entries_at, entry);
        let fc = chain(f, &mut at, tp.page_next_at, freed);
        f.ptr(entry + tp.entry_freed_at, fc);
        let tc = chain(f, &mut at, tp.page_next_taken_at, taken);
        f.ptr(entry + tp.entry_taken_at, tc);
        batch
    }

    /// A context's page state holding `page` with its cursor and bytes left.
    fn page_state(f: &mut Fake, state: usize, page: usize, cursor: usize, left: u32) {
        let tp = T.transient;
        let record = state + 0x400;
        f.ptr(state + tp.page_at, record);
        f.ptr(record + tp.page_memory_at, page);
        f.u32(state + tp.left_at, left);
        f.ptr(state + tp.cursor_at, cursor);
    }

    #[test]
    fn a_released_page_goes_up_whole_or_below_its_mark() {
        let (mut f, e) = world();
        let (unmarked, marked) = (POOL, POOL + PAGE);
        set_mark(&e, &f, marked, marked + 0x40);
        let b = batch(&mut f, 0, &[unmarked, marked], &[]);
        let told = e.queue_batch(&f, b);
        assert_eq!(told, [unmarked..unmarked + PAGE, marked..marked + 0x40]);
        assert_eq!(pool_mark(&e, &f, marked), 0, "forgotten");
    }

    #[test]
    fn a_mark_outside_its_page_is_ignored_and_counted() {
        let (mut f, e) = world();
        let page = POOL + 2 * PAGE;
        set_mark(&e, &f, page, page + 3 * PAGE);
        let b = batch(&mut f, 0, &[page], &[]);
        assert_eq!(e.queue_batch(&f, b), [page..page + PAGE]);
        assert_eq!(e.seen[STALE_MARK].load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_batch_with_a_page_outside_the_pool_tells_it_whole_and_counts_it() {
        let (mut f, e) = world();
        let b = batch(&mut f, 0, &[POOL + 8 * PAGE], &[]);
        assert_eq!(e.queue_batch(&f, b), [POOL + 8 * PAGE..POOL + 9 * PAGE]);
        assert_eq!(e.seen[OUTSIDE].load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_pages_a_context_retired_go_up_unless_kept_or_freed() {
        let (mut f, e) = world();
        let (kept_page, freed, retired) = (POOL, POOL + PAGE, POOL + 2 * PAGE);
        let b = batch(&mut f, 0, &[freed], &[kept_page, freed, retired]);
        // The enqueue of lists nested in a keeping enqueue whose context
        // holds `kept_page`.
        let state = 0x4000_0000;
        page_state(&mut f, state, kept_page, kept_page + 0x80, 0x80);
        let _note = e.context_kick(&f, state);
        let told = e.queue_lists(&f, b);
        // The kept page from its cursor, the freed page whole, the retired one whole.
        assert_eq!(
            told,
            [kept_page + 0x80..kept_page + PAGE, freed..freed + PAGE, retired..retired + PAGE]
        );
    }

    #[test]
    fn a_page_left_since_its_kick_goes_up_to_its_cursor() {
        let (mut f, e) = world();
        let page = POOL + 3 * PAGE;
        let state = 0x4000_0000;
        // First kick: the context holds `page` with its cursor at +0x30.
        let (b0, b1) = (batch(&mut f, 0, &[], &[]), batch(&mut f, 1, &[], &[]));
        page_state(&mut f, state, page, page + 0x30, 0x20);
        let first = {
            let _note = e.context_kick(&f, state);
            e.queue_lists(&f, b0)
        };
        assert_eq!(first, [page + 0x30..page + PAGE]);
        assert_eq!(pool_mark(&e, &f, page), page + 0x30);
        // Second kick: the context moved to another page; the old one is
        // told up to its cursor.
        let other = POOL + PAGE;
        page_state(&mut f, state, other, other + 0x80, 0x80);
        let second = {
            let _note = e.context_kick(&f, state);
            e.queue_lists(&f, b1)
        };
        assert_eq!(second, [other + 0x80..other + PAGE, page..page + 0x30]);
    }

    #[test]
    fn a_kept_page_goes_up_from_its_cursor_to_its_mark_and_the_mark_follows() {
        let (mut f, e) = world();
        let page = POOL + PAGE;
        let state = 0x4000_0000;
        page_state(&mut f, state, page, page + 0x80, 0x80);
        let mut out = Vec::new();
        let _ = e.kept(&Mem(&f), state, &mut out);
        assert_eq!(out, [page + 0x80..page + PAGE], "no mark: up to the end");
        f.ptr(state + T.transient.cursor_at, page + 0x40);
        let mut out = Vec::new();
        let _ = e.kept(&Mem(&f), state, &mut out);
        assert_eq!(out, [page + 0x40..page + 0x80], "up to the earlier cursor");
        assert_eq!(pool_mark(&e, &f, page), page + 0x40);
    }

    #[test]
    fn the_trim_lowers_the_cursor_by_the_remainder_within_what_is_left() {
        let (_, e) = world();
        let at = |cursor, left| e.trimmed(PageState { record: 1, memory: 0, cursor, left });
        let trim = T.transient.trim;
        assert_eq!(at(3 * trim + 0x10, 0x1000), 3 * trim);
        assert_eq!(at(3 * trim + 0x10, 4), 3 * trim + 0x0C);
    }

    #[test]
    fn a_compute_kick_tells_the_kept_page_and_what_was_allocated_inside_it() {
        let (mut f, e) = world();
        let page = POOL;
        let state = 0x4000_0000;
        let trim = T.transient.trim;
        // The cursor stands above the trim granule.
        page_state(&mut f, state, page, page + trim + 0x10, 0x80);
        let (before, entry) = e.compute_kick(&f, state);
        assert_eq!(before, [page + trim + 0x10..page + PAGE]);
        // The function allocated from the page: the cursor fell below the
        // trimmed one.
        f.ptr(state + T.transient.cursor_at, page + trim - 0x20);
        let after = e.compute_kick_returned(&f, state, entry);
        assert_eq!(after, [page + trim - 0x20..page + trim + 0x10]);
        assert_eq!(pool_mark(&e, &f, page), page + trim - 0x20);
        assert!(e.seen[ASYNC_KICK_ALLOCATED].load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn a_phase_end_notes_its_context_only_when_its_flag_says() {
        let (mut f, e) = world();
        let ctx = 0x5000_0000;
        assert!(e.phase_submit(&f, ctx).is_none());
        f.put(ctx + T.transient.submit_flag_at, &[T.transient.submit_flag]);
        let state = ctx + T.transient.context_page_state_at;
        page_state(&mut f, state, POOL, POOL + 0x80, 0x80);
        let note = e.phase_submit(&f, ctx);
        assert!(note.is_some());
        assert_eq!(e.queue_lists(&f, 0), [POOL + 0x80..POOL + PAGE]);
        drop(note);
        assert!(KEEPING.take().is_none(), "ended with the function");
    }

    #[test]
    fn a_discarded_batch_tells_nothing_and_forgets_the_marks() {
        let (mut f, e) = world();
        let page = POOL + PAGE;
        set_mark(&e, &f, page, page + 0x40);
        let b = batch(&mut f, 0, &[page], &[]);
        e.queue_discard(&f, b);
        assert_eq!(pool_mark(&e, &f, page), 0);
    }

    /// A material with two blocks (16 and 32 bytes), three table slots and
    /// the parameters 1 (block 1, a constant) and 2 (a texture).
    fn material(f: &mut Fake) -> (usize, [usize; 3]) {
        let m = T.materials;
        let (material, p, shader) = (0x6000_0000, 0x6000_1000, 0x6000_2000);
        f.ptr(material, p);
        f.ptr(p, shader);
        f.put(p + m.table_slots_at, &[3]);
        let (sizes, params, handles) = (0x6000_3000, 0x6000_4000, 0x6000_5000);
        f.put(shader + m.block_count_at, &[2]);
        f.ptr(shader + m.block_sizes_at, sizes);
        f.ptr(shader + m.params_at, params);
        f.put(sizes, &16u16.to_le_bytes());
        f.put(sizes + 2, &32u16.to_le_bytes());
        // Parameter 1: block 1, a constant; parameter 2: another kind.
        f.put(params + m.param_block_at, &1u16.to_le_bytes());
        f.put(params + m.param_kind_at, &[m.param_constant]);
        f.put(params + m.param_stride + m.param_kind_at, &[m.param_constant + 1]);
        f.ptr(material + m.handles_at, handles);
        let ptrs = [0x7000_0000, 0x7000_1000, 0x7000_2000];
        for (i, &ptr) in ptrs.iter().enumerate() {
            f.ptr(handles + m.handle * i, ptr);
        }
        (material, ptrs)
    }

    #[test]
    fn a_materials_blocks_and_table_go_up_by_their_sizes() {
        let (mut f, e) = world();
        let (material, [a, b, table]) = material(&mut f);
        let slot = T.materials.table_slot;
        assert_eq!(e.constants_created(&f, material), [a..a + 16, b..b + 32, table..table + 3 * slot]);
        assert_eq!(e.slots_written(&f, material), [table..table + 3 * slot]);
        assert!(e.constants_created(&f, 0).is_empty());
        let mut out = Vec::new();
        let of = e.instances(&Mem(&f), material).expect("instances");
        e.block_written(&Mem(&f), &of, 1, &mut out);
        e.block_written(&Mem(&f), &of, 5, &mut out);
        assert_eq!(out, [b..b + 32], "block 1 exists, block 5 does not");
    }

    #[test]
    fn a_parameter_setter_tells_its_block_and_parameter_0_nothing() {
        let (mut f, e) = world();
        let (material, [_, b, _]) = material(&mut f);
        assert_eq!(e.constants_set(&f, material, 1), [b..b + 32]);
        // Only the low byte of the register is the parameter.
        assert_eq!(e.constants_set(&f, material, 0x1_0001), [b..b + 32]);
        assert!(e.constants_set(&f, material, 0).is_empty());
        assert!(e.constants_set(&f, material, 0x100).is_empty());
    }

    #[test]
    fn a_parameter_copy_tells_its_block_only_for_a_constant() {
        let (mut f, e) = world();
        let (material, [_, b, _]) = material(&mut f);
        assert_eq!(e.constants_copied(&f, material, 1), [b..b + 32]);
        assert!(e.constants_copied(&f, material, 2).is_empty(), "a texture parameter");
        assert!(e.constants_copied(&f, material, 0).is_empty());
    }

    #[test]
    fn a_bind_tells_the_handles_not_yet_stamped_that_it_names() {
        let (mut f, e) = world();
        let m = T.materials;
        let (material, [a, b, table]) = material(&mut f);
        // The descriptor: a root constant for the table, no textures, blocks 0 and 1.
        let d = 0x8000_0000;
        f.put(d + m.bind_root_at, &[1]);
        f.put(d + m.bind_view_at, &[0]);
        f.put(d + m.bind_textures_at, &[0]);
        f.put(d + m.bind_textures_at + 1, &[2, 0, 1]);
        let handles = 0x6000_5000;
        assert_eq!(e.bind(&f, material, d), [table..table + 3 * m.table_slot, a..a + 16, b..b + 32]);
        // Block 0 stamped: not told again.
        f.put(handles + m.stamp_at, &1u64.to_le_bytes());
        assert_eq!(e.bind(&f, material, d), [table..table + 3 * m.table_slot, b..b + 32]);
        assert!(e.bind(&f, material, 0).is_empty());
        e.bind_returned(material);
    }

    #[test]
    fn a_bind_waits_for_a_setter_of_its_material_to_announce() {
        let (_, e) = world();
        let e = std::sync::Arc::new(e);
        let setting = e.setting(0x42);
        let done = std::sync::Arc::new(AtomicUsize::new(0));
        let waiter = {
            let (e, done) = (e.clone(), done.clone());
            std::thread::spawn(move || {
                e.bind_returned(0x42);
                done.store(1, Ordering::SeqCst);
            })
        };
        // Another material's bind does not wait.
        e.bind_returned(0x43);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(done.load(Ordering::SeqCst), 0, "waiting for the setter");
        drop(setting);
        waiter.join().expect("joined");
        assert_eq!(done.load(Ordering::SeqCst), 1);
        assert_eq!(e.setters.count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_record_writer_tells_the_record_its_index_names() {
        let (mut f, e) = world();
        let r = T.records;
        let (set, pool, records) = (0x9000_0000, 0x9100_0000, 0x9200_0000);
        f.ptr(IMAGE + r.pool, pool);
        f.ptr(pool + r.records_at, records);
        f.u32(pool + r.stride_at, 64);
        assert!(!e.record_rebuild(&f, set), "no word set: nothing to write");
        f.put(set + r.rebuild_at, &(-1i64).to_le_bytes());
        assert!(e.record_rebuild(&f, set));
        assert!(!e.record_rebuild(&f, 0));
        // The high bits of the result are not the index.
        let told = e.record_rebuilt(&f, 0xAB00_0000_0000_0000 | 5);
        assert_eq!(told, [records + 5 * 64..records + 5 * 64 + r.record]);
    }

    #[test]
    fn a_draw_record_builder_tells_the_items_record() {
        let (mut f, e) = world();
        let (item, record) = (0xA000_0000, 0xA100_0000);
        assert!(e.draw_record_built(&f, item).is_empty(), "no record yet");
        f.ptr(item + T.draw_record_at, record);
        assert_eq!(e.draw_record_built(&f, item), [record..record + T.draw_record]);
        assert!(e.draw_record_built(&f, 0).is_empty());
    }

    #[test]
    fn a_views_lod_lists_go_up_once_per_item_at_the_records_count() {
        let (mut f, e) = world();
        let v = T.views;
        let (vis, entries, entity, item, record) =
            (0xB000_0000, 0xB100_0000, 0xB200_0000, 0xB300_0000, 0xB400_0000);
        let lists = [0xB500_0000, 0, 0xB600_0000, 0];
        f.put(vis + v.view_at, &1i32.to_le_bytes());
        let list = IMAGE + v.lists + v.list_stride;
        f.u32(list + v.count_at, 2);
        f.ptr(list + v.entries_at, entries);
        f.ptr(entries + v.entry_entity_at, entity);
        f.ptr(entries + v.entry + v.entry_entity_at, entity);
        f.u32(entity + v.item_count_at, 1);
        f.ptr(entity + v.items_at, item);
        f.u32(item + v.item_key_at, 1 << v.view_shift);
        f.ptr(item + T.draw_record_at, record);
        f.u32(record + v.record_count_at, 5);
        for (i, l) in lists.into_iter().enumerate() {
            f.ptr(item + v.lod_lists_at + 8 * i, l);
        }
        assert_eq!(e.view_lists_finished(&f, vis), [lists[0]..lists[0] + 20, lists[2]..lists[2] + 20]);
        // Another view's item is not the one.
        f.u32(item + v.item_key_at, 2 << v.view_shift);
        assert!(e.view_lists_finished(&f, vis).is_empty());
        assert!(e.view_lists_finished(&f, 0).is_empty());
    }

    #[test]
    fn a_flush_is_told_and_a_write_back_jobs_range_ends_at_the_flip() {
        let (mut f, e) = world();
        let fh = T.frame_heaps;
        let heap = fh.written_back[0];
        let (base, state) = (0xC000_0000, IMAGE + fh.state + 8 * heap);
        f.ptr(IMAGE + fh.base + 8 * heap, base);
        f.put(state, &0x1000u64.to_le_bytes());
        // The job wrote the first 0x400 bytes back.
        assert_eq!(e.flush_range(&f, base, 0x400), [base..base + 0x400]);
        // The flip tells what the job did not: from its end to the cursor.
        let flip = e.flip(&f);
        assert_eq!(flip.written, [base + 0x400..base + 0x1000]);
        // Forgotten: the next flip tells from the base.
        assert_eq!(e.flip(&f).written, [base..base + 0x1000]);
    }

    #[test]
    fn the_flip_names_the_heaps_buffers_and_the_card_only_ones() {
        let (mut f, e) = world();
        let fh = T.frame_heaps;
        let heap = fh.card_only;
        let buffer = 0xD000_0000;
        f.u32(IMAGE + fh.counts + 4 * heap, 2);
        f.u32(IMAGE + fh.sizes + 4 * heap, 0x1000);
        f.ptr(IMAGE + fh.buffers + fh.buffer_stride * heap, buffer);
        f.ptr(IMAGE + fh.buffers + fh.buffer_stride * heap + 8, buffer + 0x1000);
        f.ptr(IMAGE + fh.pool, 0xE000_0000);
        f.put(IMAGE + fh.pool_size, &0x2000u64.to_le_bytes());
        let flip = e.flip(&f);
        assert_eq!(flip.card_only, [buffer..buffer + 0x1000, buffer + 0x1000..buffer + 0x2000]);
        let names: Vec<_> = flip.named.iter().map(|(_, n)| *n).collect();
        assert_eq!(
            names,
            ["frame heap 4, buffer 0", "frame heap 4, buffer 1", "the write-back pool region", "the transient pool"]
        );
        assert!(flip.written.is_empty());
    }

    #[test]
    fn the_heaps_address_is_the_transient_pools_first_page_once_it_is_made() {
        let (f, e) = world();
        assert_eq!(e.heap_address(&f), POOL);
        assert_eq!(e.heap_address(&Fake::default()), 0);
    }
}
