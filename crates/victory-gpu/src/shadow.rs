//! Host copies of title buffers. Title buffers are title memory, which the host GPU cannot
//! read, so a buffer a draw uses gets a persistent host buffer of its size
//! on first use (system memory shaders may also write), and the ranges each
//! submission reads (vertex, index and constant data, buffer views) are
//! brought up to date from title memory before it runs: the 64 KiB pages
//! the title wrote since they were last copied ([`crate::watch`]: read-only
//! guards and the runtime's reports), all of it where the memory is not the
//! runtime's. A title GPU address inside the buffer is the same offset
//! in its copy. Ranges shaders write go back to title memory after the
//! submission ([`Shadow::gpu_writes`]).
//!
//! The ranges brought up to date are those draws are known to read (vertex
//! and index buffer views, constant buffers in tables, root descriptors,
//! buffer views in tables) and, for shaders that index the heap
//! themselves, every buffer range the heap's views reach
//! (`crate::bindless`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::{ID3D12Heap, ID3D12Resource};

use crate::host::{HostList, host};
use crate::watch::PAGE;

/// A title buffer's host copy.
pub(crate) struct Shadow {
    pub(crate) buffer: ID3D12Resource,
    data: *mut u8,
    gpu: u64,
    /// Where the title buffer starts and how long it is.
    pub(crate) start: u64,
    pub(crate) len: u64,
    /// Made for missed pages alone ([`cover`]): views of memory there find
    /// another copy ([`find`]), so page tables prefer any other.
    missed_pages: bool,
    /// The pages changed since the copy took them (none: the memory is not
    /// the runtime's, copied whole each time).
    tracked: Option<crate::watch::Tracked>,
    /// Ranges shaders of submissions not yet copied back may be writing:
    /// title memory there is older than the copy. One set per submission
    /// ([`Pending`]): one prepared early (`crate::overlap`) declares ranges
    /// while the one before it still runs.
    pending: Mutex<Vec<Pending>>,
    /// The copy's bytes before a submission ran where its shaders write:
    /// what the GPU wrote differs. Per submission (its epoch,
    /// `crate::overlap::epoch`): disjoint segments (offset, bytes) in
    /// order, and the 64 KiB pieces (by title address) already compared.
    before: Mutex<Vec<(u64, Snapshot)>>,
    /// Its first bit in the buffer views' written-pages bitmap, one per
    /// 64 KiB title page it touches (tracked memory only): writes through
    /// views of it are marked there ([`Shadow::mark_entry`]).
    marks: Option<u32>,
    /// `data` maps video memory (a GPU upload heap, `crate::upload`): the
    /// CPU writes it, and reads it only through [`Shadow::host_read`].
    upload: bool,
    /// The block of a view-copy heap its buffer is placed on ([`BLOCKS`]),
    /// given back when the copy dies (copies of single views, [`exact`]).
    block: Option<Block>,
    /// The heap of title memory the GPU uses in place (`crate::inplace`):
    /// `data` is title memory itself, and there is nothing to refresh,
    /// snapshot or copy back.
    in_place: Option<ID3D12Heap>,
    /// Whether that heap pins the title's view (`crate::inplace::Opened::pins`).
    pins: bool,
    /// Where the in-place buffer lies in its section
    /// (`crate::inplace::Opened::place`).
    place: Option<(usize, u64)>,
    /// An in-place copy the runtime let go before remapping its memory
    /// ([`let_go`]): its buffer shows the section's old pages, no longer
    /// what the title addresses show.
    let_go: std::sync::atomic::AtomicBool,
    /// The system-memory buffer `data` maps, when shaders use `buffer` in
    /// video memory instead (`crate::vramcopy`).
    home: Option<ID3D12Resource>,
    /// With `home`: the copy-back ([`crate::vramcopy::backs`]) and the
    /// ranges of the copy (offsets, sorted, disjoint) brought back in it.
    fetched: Mutex<(u64, Vec<(usize, usize)>)>,
    /// Whether a refresh has copied into it yet (diagnostics: page faults
    /// on first touch).
    #[cfg(feature = "diagnostics")]
    refreshed: std::sync::atomic::AtomicBool,
    /// Whether shaders were seen writing it ([`Shadow::written_where`]).
    seen_written: std::sync::atomic::AtomicBool,
}

thread_local! {
    /// Copies made on this thread now are made for shaders' writes
    /// ([`for_writes`]).
    static WRITE_USE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f`, in which a copy made is made for shaders to write (an
/// unordered access view or root UAV of it): where placement allows, such a
/// copy goes to video memory whatever its size (`crate::vramcopy::twin`).
/// A copy's place is fixed when it is made, and the card's stores into
/// system memory cost tens of times its loads (`docs/TODO/frame-100ms.md`).
pub(crate) fn for_writes<R>(f: impl FnOnce() -> R) -> R {
    let was = WRITE_USE.replace(true);
    let r = f();
    WRITE_USE.set(was);
    r
}

/// Snapshot segments (offset, bytes) and the pieces compared.
type Snapshot = (Vec<(usize, Vec<u8>)>, std::collections::HashSet<usize>);

/// One submission's ranges of a copy its shaders may write, until their
/// copy-backs: its epoch (`crate::overlap::epoch`), the ranges, and those
/// whose pages it armed ([`crate::watch::Tracked::arm`]). Two submissions'
/// ranges never share a page: one prepared early waits for the running one
/// before a snapshot over its pages (`crate::overlap::snapshot`).
struct Pending {
    epoch: u64,
    ranges: std::collections::HashSet<(usize, usize)>,
    armed: Vec<(usize, usize)>,
}

/// Snapshot memory kept for reuse (already touched, so no page faults).
static POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// An empty buffer with room for `n` bytes, from the pool if it has one.
fn pooled(n: usize) -> Vec<u8> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let fit = pool
        .iter()
        .enumerate()
        .filter(|(_, v)| v.capacity() >= n)
        .min_by_key(|(_, v)| v.capacity())
        .map(|(i, _)| i);
    let mut v = match fit {
        Some(i) => pool.swap_remove(i),
        None => Vec::with_capacity(n),
    };
    v.clear();
    v
}

/// Returns a snapshot buffer to the pool, which keeps the largest up to
/// [`POOL_BYTES`] in all: a world submission snapshots several copies, and
/// fresh buffers cost a page fault per 4 KiB touched (millions per frame).
fn give_back(v: Vec<u8>) {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    pool.push(v);
    pool.sort_by_key(|v| std::cmp::Reverse(v.capacity()));
    let mut total = 0;
    pool.retain(|v| {
        total += v.capacity();
        total <= POOL_BYTES
    });
    crate::ledger::set(crate::ledger::Owner::SnapshotPool, pool.iter().map(Vec::capacity).sum::<usize>() as i64);
}

/// Snapshot memory kept for reuse.
const POOL_BYTES: usize = 2 << 30;

// SAFETY: D3D12 resources are free-threaded; `data` is a persistent mapping
// written only on the submitting thread.
unsafe impl Send for Shadow {}
// SAFETY: as above.
unsafe impl Sync for Shadow {}

/// Lazy copy-back (`VICTORY_LAZY_BACK`): what pages shaders marked do after
/// a submission. Most of them are never read by the CPU (`docs/memory.md`
/// H0.3), so writing them back each time is mostly wasted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LazyBack {
    /// Written back at once (the default until runs show the others safe).
    Off,
    /// Left without access, owing the copy's bytes until touched
    /// ([`crate::watch::title_memory_owed`]).
    On,
    /// Written back at once, then left so all the same: the touches are
    /// counted (`OwedFilled`) and the fills put back equal bytes.
    Probe,
}

pub(crate) fn lazy_back() -> LazyBack {
    static MODE: std::sync::OnceLock<LazyBack> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| lazy_back_from(std::env::var("VICTORY_LAZY_BACK").ok().as_deref()))
}

fn lazy_back_from(value: Option<&str>) -> LazyBack {
    match value.map(str::trim) {
        Some("1") => LazyBack::On,
        Some("probe") => LazyBack::Probe,
        _ => LazyBack::Off,
    }
}

/// A page shaders marked, worked out before its write-back
/// ([`Shadow::marked_back`]): title memory `[from, to)` of the 64 KiB page
/// at `page` is to hold `merged` (or the copy's bytes, without it) where it
/// differs from `title`, what it held when read; nothing where `written` is
/// false.
struct MarkedBack {
    page: usize,
    from: usize,
    to: usize,
    title: Vec<u8>,
    merged: Option<Vec<u8>>,
    written: bool,
    /// Left owing as well once written (`LazyBack::Probe`).
    probe: bool,
}

/// A copy's bytes to read or change ([`Shadow::host_bytes`]): its mapping,
/// or what was read back of a copy in video memory.
enum HostBytes<'a> {
    Mapped(&'a mut [u8]),
    Read(Vec<u8>),
}

impl std::ops::Deref for HostBytes<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            HostBytes::Mapped(m) => m,
            HostBytes::Read(v) => v,
        }
    }
}

impl std::ops::DerefMut for HostBytes<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        match self {
            HostBytes::Mapped(m) => m,
            HostBytes::Read(v) => v,
        }
    }
}

/// What shaders wrote into a host copy, as title memory is to hold it until
/// it takes it: the bytes a page left owing reads (`crate::lazy`).
struct Owed(Arc<Shadow>);

impl crate::lazy::Source for Owed {
    fn size(&self) -> usize {
        self.0.len as usize
    }
    fn whole(&self) -> bool {
        false
    }
    fn read(&self, at: usize, out: &mut [u8]) -> bool {
        // Copies in video memory are never left owed (`Shadow::marked_back`).
        debug_assert!(!self.0.upload);
        // SAFETY: inside the mapping (`Load::bytes` checks the size); the
        // GPU may be writing it again, as it may title memory on the console.
        unsafe { std::ptr::copy_nonoverlapping(self.0.data.add(at), out.as_mut_ptr(), out.len()) };
        true
    }
    fn describe(&self) -> String {
        format!("shader writes in the host copy of {:#x}", self.0.start)
    }
    fn copy(&self) -> Option<usize> {
        Some(Arc::as_ptr(&self.0) as usize)
    }
}

impl Shadow {
    /// The host GPU address of a title address inside the buffer.
    pub(crate) fn gpu(&self, address: u64) -> u64 {
        self.gpu + (address - self.start)
    }

    /// Bytes from a title address to the buffer's end.
    pub(crate) fn left(&self, address: u64) -> u64 {
        (self.start + self.len).saturating_sub(address)
    }

    /// `out.len()` bytes of the copy from `at` (an offset in its buffer,
    /// the range inside the mapping): read through a GPU copy where the
    /// copy is in video memory ([`crate::upload::read`]; the GPU must be
    /// done writing them), from the mapping otherwise. False where the read
    /// back failed (`out` unchanged).
    fn host_read(&self, at: usize, out: &mut [u8]) -> bool {
        if self.upload {
            return crate::upload::read(&self.buffer, at as u64, out);
        }
        // SAFETY: inside the mapping (the caller's range).
        unsafe { std::ptr::copy_nonoverlapping(self.data.add(at), out.as_mut_ptr(), out.len()) };
        true
    }

    /// The copy's bytes at title address `address`, as the GPU left them
    /// (what a dump of a buffer shaders wrote shows; title memory holds
    /// only what was copied back): through [`Shadow::host_read`], so a copy
    /// in video memory reads back through a GPU copy. False if the range is
    /// not inside the copy or could not be read. Only buffer dumps read it,
    /// and only diagnostics builds make them.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn read_copy(&self, address: u64, out: &mut [u8]) -> bool {
        if self.home.is_some() {
            return false;
        }
        if address < self.start || address - self.start + out.len() as u64 > self.len {
            return false;
        }
        // The GPU is done with the submission this is called after.
        self.host_read((address - self.start) as usize, out)
    }

    /// [`Shadow::host_read`] of several parts (offsets in the buffer, inside
    /// the mapping): one GPU copy list and wait for all of them where the
    /// copy is in video memory ([`crate::upload::read_many`]). False where
    /// the read back failed (parts not yet filled unchanged).
    fn host_read_many(&self, parts: &mut [(usize, &mut [u8])]) -> bool {
        if self.upload {
            let mut reads: Vec<(&ID3D12Resource, u64, &mut [u8])> =
                parts.iter_mut().map(|(at, out)| (&self.buffer, *at as u64, &mut **out)).collect();
            return crate::upload::read_many(&mut reads);
        }
        parts.iter_mut().all(|(at, out)| self.host_read(*at, out))
    }

    /// The copy's bytes `[at, at + n)` (offsets in its buffer, inside the
    /// mapping) to change: borrowed from the mapping, or read back where
    /// the copy is in video memory (then [`Shadow::host_put`] writes the
    /// changes). `None` where the read back failed.
    fn host_bytes(&self, at: usize, n: usize) -> Option<HostBytes<'_>> {
        if self.upload {
            let mut v = vec![0u8; n];
            return self.host_read(at, &mut v).then_some(HostBytes::Read(v));
        }
        // SAFETY: inside the mapping (the caller's range); only the
        // submitting thread writes it (and the pool threads of its
        // copy-back, each its own pages).
        Some(HostBytes::Mapped(unsafe { std::slice::from_raw_parts_mut(self.data.add(at), n) }))
    }

    /// Writes `bytes` changed in a [`HostBytes::Read`] back into the copy at
    /// `at` (a write-combined mapping takes writes fast); nothing for a
    /// mapped one, changed in place.
    fn host_put(&self, at: usize, bytes: &HostBytes<'_>) {
        if let HostBytes::Read(v) = bytes {
            // SAFETY: inside the mapping (read from there).
            unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), self.data.add(at), v.len()) };
        }
    }

    /// Whether the copy is in video memory the CPU maps (`crate::upload`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn in_upload_heap(&self) -> bool {
        self.upload
    }

    /// `n` dwords of the copy at title address `address` (tests).
    #[cfg(test)]
    pub(crate) fn read_host(&self, address: u64, n: usize) -> Vec<u32> {
        let at = (address - self.start) as usize;
        assert!(at + 4 * n <= self.len as usize);
        let mut out = vec![0u8; 4 * n];
        assert!(self.host_read(at, &mut out));
        out.as_chunks::<4>().0.iter().map(|&w| u32::from_le_bytes(w)).collect()
    }

    /// Writes `bytes` into the copy at title address `address`, as shaders
    /// do (tests).
    #[cfg(test)]
    pub(crate) fn write_host(&self, address: u64, bytes: &[u8]) {
        let at = (address - self.start) as usize;
        assert!(at + bytes.len() <= self.len as usize);
        // SAFETY: inside the mapping (checked).
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data.add(at), bytes.len()) };
    }

    /// Up to 64 bytes of the copy at title address `address`, as floats, and
    /// which copy it is (diagnostics: what shaders see there).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn peek(&self, address: u64, len: u64) -> String {
        let at = address.saturating_sub(self.start) as usize;
        let n = (len.min(64) as usize).min((self.len as usize).saturating_sub(at)) / 4;
        // A racing GPU write only makes the logged value stale.
        let mut bytes = vec![0u8; 4 * n];
        self.host_read(at, &mut bytes);
        let v: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|&w| f32::from_le_bytes(w)).collect();
        format!("copy {:#x}+{:#x} {v:?}", self.start, self.len)
    }

    /// `len` bytes (up to 256) of the copy at title address `address`, zeros
    /// past its end; `None` before its start (diagnostics).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn peek_bytes(&self, address: u64, len: u64) -> Option<Vec<u8>> {
        self.peek_up_to(address, len, 256)
    }

    /// Up to 4 KiB of the copy at `address`, summed up to compare frames:
    /// its words that are not zero, a hash of them all, and the first 16 in
    /// hex (diagnostics, `VICTORY_PROBE_READS`).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn peek_summary(&self, address: u64, len: u64) -> String {
        let Some(bytes) = self.peek_up_to(address, len, 4096) else {
            return "before the copy".into();
        };
        let words: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| u32::from_le_bytes(c))
            .collect();
        let nonzero = words.iter().filter(|&&w| w != 0).count();
        let hash = words
            .iter()
            .fold(0xcbf2_9ce4_8422_2325u64, |h, &w| (h ^ u64::from(w)).wrapping_mul(0x100_0000_01b3));
        let first: Vec<String> = words.iter().take(16).map(|w| format!("{w:x}")).collect();
        format!("{} words, {nonzero} not zero, hash {hash:016x}, first [{}]", words.len(), first.join(" "))
    }

    /// As [`Shadow::peek_bytes`], up to `most` bytes.
    #[cfg(feature = "diagnostics")]
    fn peek_up_to(&self, address: u64, len: u64, most: u64) -> Option<Vec<u8>> {
        let at = address.checked_sub(self.start)? as usize;
        let mut out = vec![0u8; len.min(most) as usize];
        let n = out.len().min((self.len as usize).saturating_sub(at));
        if n > 0 {
            // `at + n` is inside the mapping (`n > 0` bounds `at`); a racing
            // GPU write only makes the logged value stale.
            self.host_read(at, &mut out[..n]);
        }
        Some(out)
    }

    /// Offset of a title address from the buffer's start.
    pub(crate) fn offset(&self, address: u64) -> u64 {
        address - self.start
    }

    /// Where the title memory it copies starts, and its length.
    pub(crate) fn range(&self) -> (u64, u64) {
        (self.start, self.len)
    }

    /// The bytes of its buffer host views may reach: a copy placed on a
    /// heap block reaches its own length rounded up to 256 (zeros past it),
    /// as a buffer of its own did, not the rest of the block (an older
    /// copy's bytes).
    pub(crate) fn host_len(&self) -> u64 {
        if self.block.is_some() {
            return self.len.next_multiple_of(256);
        }
        // SAFETY: a live buffer.
        unsafe { self.buffer.GetDesc() }.Width
    }

    /// After a submission whose shaders wrote title memory at addresses they
    /// computed (`crate::memory`), somewhere in the 64 KiB page at `page`:
    /// the bytes of the page (cut to the copy) that differ from title memory
    /// go back into it, when the title has not written the page since the
    /// copy took it (then title memory is the copy as it was before the
    /// submission, and what differs is what the GPU wrote). Returns the
    /// bytes written; a page the title wrote meanwhile keeps the title's
    /// bytes (logged once).
    // shortcut: a page the copy holds only in part (at its ends) has no
    // "copied" mark and is compared without the title-write check.
    pub(crate) fn copy_back_page(&self, page: usize) -> usize {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (page.max(start), (page + PAGE).min(end));
        if from >= to {
            return 0;
        }
        if self.in_place.is_some() {
            // The GPU wrote title memory itself: copies of the page
            // elsewhere (views, textures) take it again.
            drop(crate::watch::gpu_writing(from, to - from));
            #[cfg(feature = "diagnostics")]
            crate::trail::wrote(from, to - from, "written by the GPU in place (page table)", Some((self.start, self.len)));
            return 0;
        }
        #[cfg(feature = "diagnostics")]
        loose_use::wrote(page);
        self.written_where();
        self.bring_back(from, to - from, Back::Page);
        if let Some(t) = &self.tracked
            && t.changed(page / PAGE)
        {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(
                    page = format_args!("{page:#x}"),
                    "the title and translated shaders both wrote a page of title memory in one submission: the title's bytes kept (logged once)"
                )
            });
            return 0;
        }
        let n = to - from;
        let Some(host) = self.host_bytes(from - start, n) else {
            return 0;
        };
        let host: &[u8] = &host;
        let mut title = vec![0u8; n];
        let read = crate::host::read_into(from as *const u8, &mut title);
        // Again, after the read: a title write between the check above and
        // the read faulted on the guarded page and marked it, and the bytes
        // read are the title's, not the copy's from before.
        if self.tracked.as_ref().is_some_and(|t| t.changed(page / PAGE)) {
            return 0;
        }
        if !read || title == host {
            return 0;
        }
        // Title memory is the copy's bytes from before only where the copy
        // tracks the whole page (the check above).
        #[cfg(feature = "diagnostics")]
        if self.tracked.is_some() && from == page && to == page + PAGE {
            crate::trail::gpu_wrote_empty_bounds(from, host, &title, (self.start, self.len));
        }
        #[cfg(feature = "diagnostics")]
        let id = (std::ptr::from_ref(self) as usize, page);
        #[cfg(feature = "diagnostics")]
        if from == page && to == page + PAGE {
            stale_back::check(id, page, &title, host, (self.start, self.len));
        }
        {
            let _writing = crate::watch::gpu_writing(from, n);
            #[cfg(feature = "diagnostics")]
            crate::trail::copied_back(from, &title, host, "written back (memory page table)", (self.start, self.len));
            put_changed_into_title(from, &title, host);
        }
        // The copy holds the page as title memory now has it.
        #[cfg(feature = "diagnostics")]
        if from == page && to == page + PAGE {
            stale_back::took(id, host);
        }
        // Our write is not the title's: the copy holds the page as it is,
        // unless the title wrote it while it was open for the put.
        if let Some(t) = &self.tracked {
            t.taken(&[page / PAGE]);
            crate::watch::written_while_open(from, host);
        }
        n
    }

    /// Brings `len` bytes at `address` up to date when `list` is submitted,
    /// and keeps the copy alive until the list is reset.
    pub(crate) fn refresh(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
        if self.in_place.is_some() {
            // The GPU reads it where it lies: pages of this range disk
            // loads left without bytes take them first, and again at
            // submission (`Host::execute`) for loads since. Other pages of
            // the copy stay without until a submission reaches them
            // ([`Shadow::update`]: heap-indexed views, the page table, which
            // names every copy whole).
            crate::watch::fill_lazy(address as usize, len.min(self.left(address)) as usize);
            list.keep_in_place(self, address, len);
            return;
        }
        let len = len.min(self.start + self.len - address);
        list.defer_refresh(self, address as usize, len as usize);
    }

    /// A copy of `[start, start + len)` in `buffer`, memory that `data`
    /// maps: system memory, or video memory with `upload` (`crate::upload`).
    /// Where `twin` allows, the diagnostics probe moves a copy in system
    /// memory that shaders use to video memory (`crate::vramcopy`), whatever
    /// its size when it is made for shaders' writes ([`for_writes`]) or an
    /// earlier run saw shaders write a copy of the same range
    /// (`crate::vramcopy::remembered`).
    /// `missed_pages`: [`Shadow::missed_pages`].
    fn new(
        buffer: ID3D12Resource,
        data: *mut u8,
        (start, len): (u64, u64),
        missed_pages: bool,
        block: Option<Block>,
        (twin, upload): (bool, bool),
    ) -> Arc<Shadow> {
        let twin = twin && !upload;
        let written = WRITE_USE.get() || crate::vramcopy::remembered(start, len);
        // SAFETY: a live buffer.
        let (buffer, home) = match twin.then(|| crate::vramcopy::twin(unsafe { buffer.GetDesc() }.Width, written)).flatten() {
            Some(video) => (video, Some(buffer)),
            None => (buffer, None),
        };
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        crate::ledger::add(crate::ledger::Owner::BufferCopies, len as i64);
        #[cfg(feature = "diagnostics")]
        let at = std::time::Instant::now();
        let tracked = crate::watch::track(start as usize, len as usize, true);
        #[cfg(feature = "diagnostics")]
        let (at, _) = (std::time::Instant::now(), crate::copystat::part(crate::copystat::PART_NEW_TRACK, at.elapsed().as_nanos() as u64));
        let marks = tracked.as_ref().and_then(|_| marks().take(pages(start, len)));
        #[cfg(feature = "diagnostics")]
        crate::copystat::part(crate::copystat::PART_NEW_MARKS, at.elapsed().as_nanos() as u64);
        let shadow = Arc::new(Shadow {
            buffer,
            data,
            gpu,
            start,
            len,
            missed_pages,
            tracked,
            pending: Mutex::default(),
            before: Mutex::default(),
            marks,
            upload,
            block,
            in_place: None,
            pins: false,
            place: None,
            let_go: Default::default(),
            home,
            fetched: Mutex::default(),
            #[cfg(feature = "diagnostics")]
            refreshed: Default::default(),
            seen_written: Default::default(),
        });
        if let Some(base) = marks {
            self::marks().owners.insert(base, Arc::downgrade(&shadow));
        }
        shadow
    }

    /// Title memory the GPU uses in place: no copy, no watch.
    fn opened(o: crate::inplace::Opened) -> Arc<Shadow> {
        // SAFETY: a live buffer.
        let gpu = unsafe { o.buffer.GetGPUVirtualAddress() };
        Arc::new(Shadow {
            buffer: o.buffer,
            data: o.start as *mut u8,
            gpu,
            start: o.start,
            len: o.len,
            missed_pages: false,
            tracked: None,
            pending: Mutex::default(),
            before: Mutex::default(),
            marks: None,
            upload: false,
            block: None,
            in_place: Some(o.heap),
            pins: o.pins,
            place: o.place,
            let_go: Default::default(),
            home: None,
            fetched: Mutex::default(),
            #[cfg(feature = "diagnostics")]
            refreshed: Default::default(),
            seen_written: Default::default(),
        })
    }

    /// An in-place buffer placed in a section: the title addresses it
    /// showed when placed (start, bytes) and where it lies (section,
    /// offset).
    pub(crate) fn placed_run(&self) -> Option<(u64, u64, usize, u64)> {
        let (section, offset) = self.place?;
        Some((self.start, self.len, section, offset))
    }

    /// Whether the runtime let it go before remapping its memory
    /// ([`let_go`]): views made over it show memory the title no longer
    /// addresses there.
    pub(crate) fn is_let_go(&self) -> bool {
        self.let_go.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether it was made for missed pages alone ([`cover`]).
    pub(crate) fn holds_missed_pages(&self) -> bool {
        self.missed_pages
    }

    /// Whether the GPU uses its title memory in place.
    pub(crate) fn is_in_place(&self) -> bool {
        self.in_place.is_some()
    }

    /// Whether the GPU uses its title memory in place (tests).
    #[cfg(test)]
    pub(crate) fn in_place(&self) -> bool {
        self.in_place.is_some()
    }

    /// The view-mark entry (`victory_shader::emit`, "Write marks") of a
    /// view of this copy whose first byte is at title address `start`: the
    /// bit of that byte's page and its offset in the page. None where
    /// writes through it are not marked (memory not tracked, or no bits
    /// left): such views declare what they write ([`Shadow::gpu_writes`]).
    pub(crate) fn mark_entry(&self, start: u64) -> Option<(u32, u32)> {
        let base = self.marks?;
        let page = (start >> 16).checked_sub(self.start >> 16)?;
        Some((base + u32::try_from(page).ok()?, (start & 0xFFFF) as u32))
    }

    /// Whether writes through views of this copy are marked.
    pub(crate) fn marked(&self) -> bool {
        self.marks.is_some()
    }

    /// `[address, address + len)` cut to the buffer, as offsets in the copy.
    fn inside(&self, address: usize, len: usize) -> (usize, usize) {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let from = address.clamp(start, end);
        (from - start, (address + len).clamp(from, end) - start)
    }

    /// Shaders of `list` may write `[address, address + len)` of the copy
    /// (unordered access): after the list's submission has run, the range
    /// is copied back into title memory, where the title reads it; until
    /// then no refresh copies title memory over it. Call after the
    /// [`Shadow::refresh`] that gives the shaders the title's data.
    ///
    /// shortcut: what shaders wrote is found by keeping the range's bytes
    /// before the submission (a copy per declared range and submission);
    /// a GPU-side dirty mask would save that if big ranges make it slow.
    ///
    /// `marked`: the shaders mark the pages they write through this copy's
    /// views (`victory_shader::emit`, "Write marks"): no snapshot then, only
    /// the pages they marked are compared ([`Shadow::copy_back_marked`]).
    pub(crate) fn gpu_writes(self: &Arc<Self>, list: &HostList, address: u64, len: u64, marked: bool) {
        // Written in place: nothing to snapshot or copy back.
        if self.in_place.is_some() {
            // A GPU write lands past the guard: the load's bytes go in
            // first, or a later fill would cover what the GPU wrote.
            let n = len.min(self.left(address)) as usize;
            crate::watch::fill_lazy(address as usize, n);
            // Nor are they the load's bytes after (`crate::store`).
            crate::watch::gpu_writes(address as usize, n);
            list.keep_in_place_write(self, address, len);
            return;
        }
        let len = len.min(self.left(address));
        self.written_where();
        list.defer_gpu_write(self, address as usize, len as usize, marked && self.marked());
    }

    /// Shaders write this copy: counted by where it lies
    /// (`crate::vramcopy::written`), once per copy.
    fn written_where(&self) {
        if !self.upload && !self.seen_written.swap(true, std::sync::atomic::Ordering::Relaxed) {
            crate::vramcopy::written(self.home.is_some(), self.start, self.len);
        }
    }

    /// At submission, after the range's refresh: a submitted list's shaders
    /// write this range. Its bytes are kept to tell later what the GPU wrote:
    /// per copy and submission, segments covering the ranges the submission
    /// declares (the world declares overlapping views of its 174 MB heap
    /// dozens of times; one segment over all of them copied most of the
    /// heap), in reused memory (fresh snapshots cost ~2.3 million page
    /// faults per world frame).
    ///
    /// With `marked`, nothing is kept: the pages are armed instead, so that
    /// a title write there before the copy-back keeps the page's bytes from
    /// before it ([`crate::watch::Tracked::arm`]).
    pub(crate) fn writing(&self, address: usize, len: usize, marked: bool) {
        if self.in_place.is_some() {
            return;
        }
        let epoch = crate::overlap::epoch();
        let armed = marked && self.tracked.is_some();
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            let i = match pending.iter().position(|p| p.epoch == epoch) {
                Some(i) => i,
                None => {
                    pending.push(Pending {
                        epoch,
                        ranges: Default::default(),
                        armed: Vec::new(),
                    });
                    pending.len() - 1
                }
            };
            pending[i].ranges.insert((address, address + len));
            if armed {
                pending[i].armed.push((address, address + len));
            }
        }
        if armed && let Some(t) = &self.tracked {
            t.arm(address, address + len);
            return;
        }
        let (from, to) = self.inside(address, len);
        if from >= to {
            return;
        }
        let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let i = match before.iter().position(|(e, _)| *e == epoch) {
            Some(i) => i,
            None => {
                before.push((epoch, Snapshot::default()));
                before.len() - 1
            }
        };
        let segments = &mut before[i].1.0;
        // The segments the range overlaps or touches.
        let first = segments.partition_point(|(at, bytes)| at + bytes.len() < from);
        let last = first + segments[first..].iter().take_while(|(at, _)| *at <= to).count();
        if let [(at, bytes)] = &segments[first..last]
            && *at <= from
            && to <= at + bytes.len()
        {
            return;
        }
        let start = segments.get(first).filter(|_| first < last).map_or(from, |s| s.0.min(from));
        let end = segments[first..last].last().map_or(to, |(at, bytes)| (at + bytes.len()).max(to));
        #[cfg(feature = "diagnostics")]
        let _timed = crate::watch::Timed::new(crate::copystat::C::SnapshotUs);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::SnapshotBytes, (end - start) as u64);
        #[cfg(feature = "diagnostics")]
        crate::copystat::snapshot(self.start, self.len, (end - start) as u64);
        // Parts newly covered from the copy (the gaps, read in one go), the
        // rest as it was taken.
        let mut grown = pooled(end - start);
        grown.resize(end - start, 0);
        let mut gaps = Vec::new();
        let mut at = start;
        for (taken, bytes) in segments.drain(first..last) {
            gaps.push((at, taken));
            grown[taken - start..taken - start + bytes.len()].copy_from_slice(&bytes);
            at = taken + bytes.len();
            give_back(bytes);
        }
        gaps.push((at, end));
        {
            let mut parts: Vec<(usize, &mut [u8])> = Vec::new();
            let mut rest: &mut [u8] = &mut grown;
            let mut cut = start;
            for &(a, b) in &gaps {
                let (_, tail) = std::mem::take(&mut rest).split_at_mut(a - cut);
                let (gap, tail) = tail.split_at_mut(b - a);
                if !gap.is_empty() {
                    parts.push((a, gap));
                }
                rest = tail;
                cut = b;
            }
            self.host_read_many(&mut parts);
        }
        segments.insert(first, (start, grown));
    }

    /// After the submission ran: copies the bytes its shaders wrote back
    /// into title memory (unmapped pages left alone), and only those: the
    /// title's threads write the same buffers while the GPU runs (its
    /// command memory shares the big GPU heap with what shaders write), and
    /// putting back the copy's older bytes there broke the title's own
    /// records (a fence list read as -1, title+0x4e9b54a). Returns the bytes
    /// written.
    /// Where shaders use the copy in video memory (`crate::vramcopy`): its
    /// bytes in `[address, address + len)` (cut to the copy) into the system
    /// buffer the CPU side reads, before a copy-back compares them. Each
    /// byte once per copy-back: after the first, the system buffer holds
    /// what that copy-back gave it (the title's bytes it took), which a
    /// second fetch would cover with the GPU's older view.
    fn bring_back(&self, address: usize, len: usize, kind: Back) {
        if let Some(home) = &self.home {
            let parts: Vec<_> = self.due_back(address, len).into_iter().map(|(o, n)| (home, &self.buffer, o, n, kind)).collect();
            crate::vramcopy::fetch_all(&parts);
        }
    }

    /// The parts of `[address, address + len)` (cut to the copy; offsets
    /// and lengths) not brought back in this copy-back, taken as brought
    /// back from now on; none for a copy in system memory.
    fn due_back(&self, address: usize, len: usize) -> Parts {
        let (from, to) = self.inside(address, len);
        if self.home.is_none() || from >= to {
            return Vec::new();
        }
        let mut fetched = self.fetched.lock().unwrap_or_else(|e| e.into_inner());
        let now = crate::vramcopy::backs();
        if fetched.0 != now {
            *fetched = (now, Vec::new());
        }
        let (due, all) = gaps(&fetched.1, from, to);
        fetched.1 = all;
        due
    }

    /// Whether a copy-back of `[address, address + len)` compares it: a
    /// snapshot taken before the submission holds the range (a marked
    /// range keeps none: its marked pages are compared instead).
    fn compares(&self, epoch: Option<u64>, address: usize, len: usize) -> bool {
        let (from, to) = self.inside(address, len);
        let before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        from < to
            && before
                .iter()
                .filter(|(e, _)| Some(*e) == epoch)
                .any(|(_, s)| s.0.iter().any(|(at, bytes)| *at <= from && to <= at + bytes.len()))
    }

    /// The submission (epoch) whose copy-back `[address, address + len)` is:
    /// the one that declared it, else the oldest with ranges declared
    /// (submissions are copied back in order).
    fn back_epoch(&self, address: usize, len: usize) -> Option<u64> {
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending
            .iter()
            .find(|p| p.ranges.contains(&(address, address + len)))
            .or_else(|| pending.iter().min_by_key(|p| p.epoch))
            .map(|p| p.epoch)
    }

    pub(crate) fn copy_back(&self, address: usize, len: usize) -> usize {
        self.copy_back_or_not(address, len, true)
    }

    /// After the submission ran: what its shaders wrote in the range stays
    /// in the copy and does not go into title memory (they computed it
    /// from memory with no copy, `crate::memory`).
    pub(crate) fn keep_writes(&self, address: usize, len: usize) {
        self.copy_back_or_not(address, len, false);
    }

    fn copy_back_or_not(&self, address: usize, len: usize, back: bool) -> usize {
        if self.in_place.is_some() {
            // The GPU wrote title memory itself: copies of it elsewhere
            // (views, textures) take the range again. What it computed
            // from memory with no copy (`back` false) stays there too.
            drop(crate::watch::gpu_writing(address, len));
            #[cfg(feature = "diagnostics")]
            crate::trail::wrote(address, len, "written by the GPU in place", Some((self.start, self.len)));
            return 0;
        }
        // What stays in the copy comes back whole, as into a copy in
        // system memory; what goes back, only where it is compared.
        let epoch = self.back_epoch(address, len);
        if self.home.is_some() && (!back || self.compares(epoch, address, len)) {
            self.bring_back(address, len, Back::Range);
        }
        let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let mut none = Snapshot::default();
        let (segments, compared) = match before.iter_mut().find(|(e, _)| Some(*e) == epoch) {
            Some((_, s)) => s,
            None => &mut none,
        };
        let mut written = 0;
        #[cfg(feature = "diagnostics")]
        let mut first_written = None;
        let (from, to) = self.inside(address, len);
        let start = self.start as usize;
        if let Some((taken, before)) = segments.iter().find(|(at, bytes)| *at <= from && to <= at + bytes.len())
            && back
            && from < to
        {
            let before = &before[from - taken..to - taken];
            #[cfg(feature = "diagnostics")]
            let _timed = crate::watch::Timed::new(crate::copystat::C::CompareUs);
            // By 64 KiB piece: the copy compared with its bytes before the
            // submission, title memory read only where the GPU wrote.
            const PIECE: usize = 64 << 10;
            let mut title = vec![0u8; PIECE];
            let mut synced = Vec::new();
            // What title memory holds after each piece put back (the copy's
            // bytes), to find the title's writes while it was open.
            let mut expect: Vec<(usize, Vec<u8>)> = Vec::new();
            let piece = |at: usize| (PIECE - (start + at) % PIECE).min(to - at);
            // A copy in video memory: the pieces compared below are read
            // back first, in runs of adjacent pieces (a GPU copy and wait
            // per run, not per piece).
            let mut runs: Vec<(usize, Vec<u8>)> = Vec::new();
            if self.upload {
                let mut at = from;
                while at < to {
                    let n = piece(at);
                    if !(n == PIECE && compared.contains(&(start + at))) {
                        match runs.last_mut() {
                            Some((r, v)) if *r + v.len() == at => v.resize(v.len() + n, 0),
                            _ => runs.push((at, vec![0; n])),
                        }
                    }
                    at += n;
                }
                let mut parts: Vec<(usize, &mut [u8])> = runs.iter_mut().map(|(r, v)| (*r, &mut v[..])).collect();
                if !self.host_read_many(&mut parts) {
                    runs.clear();
                }
            }
            let mut at = from;
            while at < to {
                let n = piece(at);
                // A whole piece is compared once per submission, whichever
                // declared ranges overlap it: then what the GPU wrote there
                // went back.
                if n == PIECE && !compared.insert(start + at) {
                    at += n;
                    continue;
                }
                let host: &mut [u8] = if self.upload {
                    // A run that failed to read back is not compared.
                    let Some((r, v)) = runs.iter_mut().find(|(r, v)| *r <= at && at + n <= *r + v.len()) else {
                        at += n;
                        continue;
                    };
                    &mut v[at - *r..at - *r + n]
                } else {
                    // SAFETY: inside the mapping; only the submitting
                    // thread writes it.
                    unsafe { std::slice::from_raw_parts_mut(self.data.add(at), n) }
                };
                let old = &before[at - from..at - from + n];
                let title = &mut title[..n];
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::CompareBytes, n as u64);
                #[cfg(feature = "diagnostics")]
                let t0 = std::time::Instant::now();
                let differs = host != old;
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::BackCompareUs, t0.elapsed().as_micros() as u64);
                #[cfg(feature = "diagnostics")]
                let t1 = std::time::Instant::now();
                let readable = differs && crate::host::read_into((start + at) as *const u8, title);
                #[cfg(feature = "diagnostics")]
                if differs {
                    use crate::copystat::{C, add};
                    add(C::BackReadUs, t1.elapsed().as_micros() as u64);
                    add(C::BackDiffBytes, n as u64);
                }
                if readable {
                    #[cfg(feature = "diagnostics")]
                    crate::trail::gpu_wrote_empty_bounds(start + at, host, old, (self.start, self.len));
                    // Title memory with the GPU's bytes put in; the copy
                    // takes the title's bytes in turn.
                    #[cfg(feature = "diagnostics")]
                    let t2 = std::time::Instant::now();
                    let changed = merge_gpu(title, host, old);
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::BackMergeUs, t2.elapsed().as_micros() as u64);
                    if self.upload {
                        // SAFETY: inside the mapping (read back from there).
                        unsafe { std::ptr::copy_nonoverlapping(host.as_ptr(), self.data.add(at), n) };
                    }
                    if changed {
                        #[cfg(feature = "diagnostics")]
                        let t3 = std::time::Instant::now();
                        let writing = crate::watch::gpu_writing(start + at, n);
                        #[cfg(feature = "diagnostics")]
                        let t5 = std::time::Instant::now();
                        #[cfg(feature = "diagnostics")]
                        crate::copystat::add(crate::copystat::C::BackOpenUs, (t5 - t3).as_micros() as u64);
                        #[cfg(feature = "diagnostics")]
                        crate::trail::wrote(start + at, n, "written back", Some((self.start, self.len)));
                        #[cfg(feature = "diagnostics")]
                        let t6 = std::time::Instant::now();
                        put_changed_into_title(start + at, title, host);
                        #[cfg(feature = "diagnostics")]
                        let t7 = std::time::Instant::now();
                        drop(writing);
                        #[cfg(feature = "diagnostics")]
                        {
                            use crate::copystat::{C, add};
                            add(C::BackCopyUs, (t7 - t6).as_micros() as u64);
                            add(C::BackCloseUs, t7.elapsed().as_micros() as u64);
                            add(C::BackWriteUs, t3.elapsed().as_micros() as u64);
                        }
                        written += n;
                        #[cfg(feature = "diagnostics")]
                        first_written.get_or_insert((start + at) as u64);
                    }
                    if self.tracked.is_some() && n == PIECE {
                        expect.push((start + at, host.to_vec()));
                    }
                    synced.push((start + at) / PAGE);
                }
                at += n;
            }
            // Pages made equal to title memory are current in the copy, so
            // our own write is not taken for the title's; others keep what
            // they had (a title write there shows at the next refresh).
            let (first, last) = ((start + from).div_ceil(PAGE), (start + to) / PAGE);
            #[cfg(feature = "diagnostics")]
            let t4 = std::time::Instant::now();
            if let Some(t) = &self.tracked {
                let whole: Vec<usize> = synced.into_iter().filter(|p| (first..last).contains(p)).collect();
                t.taken(&whole);
                for (at, bytes) in expect.iter().filter(|(at, _)| whole.contains(&(at / PAGE))) {
                    crate::watch::written_while_open(*at, bytes);
                }
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::BackWatchUs, t4.elapsed().as_micros() as u64);
        }
        // Every step of the submission that declared the range is done with
        // it, and its snapshot with its last range. Once no submission
        // declares any, nothing is kept or armed.
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let mut ended = None;
        if let Some(i) = pending.iter().position(|p| Some(p.epoch) == epoch) {
            pending[i].ranges.remove(&(address, address + len));
            if pending[i].ranges.is_empty() {
                ended = Some(pending.swap_remove(i));
            }
        }
        let last = pending.is_empty();
        if last || ended.is_some() {
            before.retain_mut(|(e, s)| {
                let ends = last || Some(*e) == epoch;
                if ends {
                    for (_, bytes) in s.0.drain(..) {
                        give_back(bytes);
                    }
                }
                !ends
            });
            if let Some(t) = &self.tracked {
                if last {
                    t.disarm();
                } else if let Some(ended) = &ended {
                    t.disarm_ranges(&ended.armed);
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        {
            drop(pending);
            drop(before);
            if let Some(at) = first_written {
                note_write_back(self, at);
            }
        }
        written
    }

    /// After a submission whose shaders marked the 64 KiB title page at
    /// `page` as written through views of this copy: the bytes they changed
    /// go into title memory, and the copy takes the title's others. What
    /// they changed is what differs from the copy's bytes before the
    /// submission: title memory where the title has not written the page
    /// since the copy took it, else what the page held when the title first
    /// wrote it ([`crate::watch::Tracked::saved`], if the page was armed).
    /// Returns the bytes written.
    // shortcut: a page the title wrote that was not armed (a write through
    // the heap's views no list declared) keeps the title's bytes, losing
    // the shaders' there (counted).
    ///
    /// `alone`: no other copy of the page was marked with it; only then may
    /// the page be left owing the copy's bytes ([`lazy_back`]).
    ///
    /// `pre`: the copy's bytes of the page's range ([`Shadow::marked_range`])
    /// read back beforehand for a copy in video memory
    /// ([`copy_back_marked_pages`]), else read here.
    pub(crate) fn copy_back_marked(self: &Arc<Self>, page: usize, alone: bool, pre: Option<Vec<u8>>) -> usize {
        self.written_where();
        let Some(back) = self.marked_back(page, alone, pre) else {
            return 0;
        };
        if back.written {
            #[cfg(feature = "diagnostics")]
            let _writing_timed = crate::watch::Timed::new(crate::copystat::C::BackWriteUs);
            #[cfg(feature = "diagnostics")]
            {
                let _diag = crate::watch::Timed::new(crate::copystat::C::MarkedDiagUs);
                crate::writer::copy_of(back.from, back.to - back.from, self.start as usize, self.len as usize);
            }
            #[cfg(feature = "diagnostics")]
            let opening = crate::watch::Timed::new(crate::copystat::C::MarkedOpenUs);
            let _writing = crate::watch::gpu_writing(back.from, back.to - back.from);
            #[cfg(feature = "diagnostics")]
            drop(opening);
            self.put_back(&back);
        }
        self.end_back(&back)
    }

    /// The part `[from, to)` of title page `page` the copy covers; `None`
    /// where it covers none of it.
    fn marked_range(&self, page: usize) -> Option<(usize, usize)> {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (page.max(start), (page + PAGE).min(end));
        (from < to).then_some((from, to))
    }

    /// [`Shadow::copy_back_marked`] up to the write: what title memory is to
    /// hold, worked out; `None` where nothing is to be written (the page is
    /// not this copy's, kept the title's, left owing, or unreadable).
    fn marked_back(self: &Arc<Self>, page: usize, alone: bool, pre: Option<Vec<u8>>) -> Option<MarkedBack> {
        let t = self.tracked.as_ref()?;
        let start = self.start as usize;
        let (from, to) = self.marked_range(page)?;
        self.bring_back(from, to - from, Back::Marked);
        #[cfg(feature = "diagnostics")]
        let watching = crate::watch::Timed::new(crate::copystat::C::BackWatchUs);
        // Our own write below must not save the page for this copy again.
        t.unarm(page / PAGE);
        let saved = t.saved(page / PAGE);
        #[cfg(feature = "diagnostics")]
        drop(watching);
        if saved.is_none() && t.changed(page / PAGE) {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::MarkedKept, 1);
            return None;
        }
        // A copy in video memory is never left owing: a fault on title
        // memory would read it back through the GPU.
        let mode = if alone && !self.upload { lazy_back() } else { LazyBack::Off };
        // Nothing written now: whatever touches the page takes the copy's
        // bytes then. Not over the title's writes since (those merge now).
        if mode == LazyBack::On && saved.is_none() && self.owe(t, from, to) {
            return None;
        }
        let n = to - from;
        let mut host = match pre {
            Some(v) if self.upload && v.len() == n => HostBytes::Read(v),
            _ => self.host_bytes(from - start, n)?,
        };
        let mut title = vec![0u8; n];
        #[cfg(feature = "diagnostics")]
        let reading = crate::watch::Timed::new(crate::copystat::C::BackReadUs);
        let read = crate::host::read_into(from as *const u8, &mut title);
        #[cfg(feature = "diagnostics")]
        drop(reading);
        // Again, after the read: a title write between the check above and
        // the read marked the page, and the bytes read are not the copy's
        // from before.
        if !read || (saved.is_none() && t.changed(page / PAGE)) {
            return None;
        }
        #[cfg(feature = "diagnostics")]
        {
            let before = saved.as_ref().map_or(&title[..], |b| &b[from - page..to - page]);
            crate::trail::gpu_wrote_empty_bounds(from, &host, before, (self.start, self.len));
            if saved.is_some() {
                crate::copystat::add(crate::copystat::C::MarkedMerged, 1);
            }
            if crate::watch::is_pool(from) {
                crate::copystat::add(crate::copystat::C::MarkedPool, 1);
            }
        }
        #[cfg(feature = "diagnostics")]
        let comparing = crate::watch::Timed::new(crate::copystat::C::BackCompareUs);
        // What title memory is to hold: the copy, or with `saved` the
        // title's bytes with the shaders' put in (the copy takes the same).
        let mut merged = None;
        let written = match &saved {
            // The title's bytes are the copy's from before: what differs is
            // the shaders'.
            None => *host != title[..],
            Some(before) => {
                let before = &before[from - page..to - page];
                let mut now = title.clone();
                let mut changed = false;
                for ((t, h), b) in now.iter_mut().zip(host.iter_mut()).zip(before) {
                    if *h != *b && *t != *h {
                        *t = *h;
                        changed = true;
                    }
                    *h = *t;
                }
                merged = Some(now);
                changed
            }
        };
        if saved.is_some() {
            // The copy took the title's bytes.
            self.host_put(from - start, &host);
        } else if written && let HostBytes::Read(v) = host {
            // Title memory is to hold the copy's bytes, read back here
            // ([`Shadow::put_back`] does not read the mapping).
            merged = Some(v);
        }
        #[cfg(feature = "diagnostics")]
        drop(comparing);
        if !written {
            title = Vec::new();
        }
        Some(MarkedBack { page, from, to, title, merged, written, probe: mode == LazyBack::Probe })
    }

    /// Writes a worked-out page into title memory, within a
    /// [`crate::watch::gpu_writing`] of it.
    fn put_back(&self, back: &MarkedBack) {
        let (from, n) = (back.from, back.to - back.from);
        let now: &[u8] = match &back.merged {
            Some(m) => m,
            None => {
                // A copy in video memory always has `merged` (`marked_back`).
                debug_assert!(!self.upload);
                // SAFETY: inside the mapping; written by nothing meanwhile.
                unsafe { std::slice::from_raw_parts(self.data.add(from - self.start as usize), n) }
            }
        };
        let title = &back.title;
        #[cfg(feature = "diagnostics")]
        let putting = crate::watch::Timed::new(crate::copystat::C::MarkedPutUs);
        put_changed_into_title(from, title, now);
        #[cfg(feature = "diagnostics")]
        {
            drop(putting);
            let _diag = crate::watch::Timed::new(crate::copystat::C::MarkedDiagUs);
            crate::trail::wrote(from, n, "written back (marked page)", Some((self.start, self.len)));
            note_write_back(self, from as u64);
        }
    }

    /// After the write (if any): the copy takes the page, equal to title
    /// memory now; returns the bytes written.
    fn end_back(self: &Arc<Self>, back: &MarkedBack) -> usize {
        let Some(t) = &self.tracked else {
            return 0;
        };
        // Equal to title memory now: taken, unless it holds the page in part.
        if back.from == back.page && back.to == back.page + PAGE {
            t.taken(&[back.page / PAGE]);
        }
        if back.probe {
            self.owe(t, back.from, back.to);
        }
        if back.written { back.to - back.from } else { 0 }
    }

    /// Leaves title memory `[from, to)` (within one page) owing this copy's
    /// bytes ([`crate::watch::title_memory_owed`]); false where it cannot.
    fn owe(self: &Arc<Self>, t: &crate::watch::Tracked, from: usize, to: usize) -> bool {
        let load = crate::lazy::Load::new(Box::new(Owed(self.clone())));
        crate::watch::title_memory_owed(&load, from, to - from, from - self.start as usize, t)
    }

    /// Whether [`Shadow::update`] of `[address, address + len)` has anything
    /// to copy: a page there changed since it was taken, or the memory is not
    /// tracked (copied whole each time). Used in place: a page there that a
    /// disk load left without bytes (the GPU would read what the page held).
    pub(crate) fn stale(&self, address: usize, len: usize) -> bool {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if self.in_place.is_some() {
            return from < to && crate::watch::lazy_within(from, to - from);
        }
        from < to && self.tracked.as_ref().is_none_or(|t| t.any_changed(from, to))
    }

    /// At submission: copies what changed of `[address, address + len)`
    /// since it was last copied (all of it if the memory is not
    /// write-watched). Returns the bytes copied.
    #[cfg(test)]
    pub(crate) fn update(self: &Arc<Self>, address: usize, len: usize) -> usize {
        Shadow::update_many(&[(self, address, len)])[0]
    }

    /// [`Shadow::update`] of each `(copy, address, len)`, as one step: the
    /// changed pages of all of them are taken under one hold of the guard
    /// lock ([`crate::watch::Tracked::take_many`]), then copied, spread over
    /// [`crate::pool`] when there is enough to copy. Returns the bytes
    /// copied for each.
    pub(crate) fn update_many(refreshes: &[(&Arc<Shadow>, usize, usize)]) -> Vec<usize> {
        #[cfg(feature = "diagnostics")]
        let _timed = crate::watch::Timed::new(crate::copystat::C::UpdateFreeUs);
        // Pieces (refresh, from, to, under a range shaders write).
        let cut = |early: bool| {
            let mut pieces: Vec<(usize, usize, usize, bool)> = Vec::new();
            for (i, &(shadow, address, len)) in refreshes.iter().enumerate() {
                pieces.extend(shadow.pieces(address, len, early).into_iter().map(|(a, b, busy)| (i, a, b, busy)));
            }
            pieces
        };
        // Prepared early (`crate::overlap`): title bytes going over what the
        // submission left running writes wait for it to be complete.
        let early = crate::overlap::early();
        let mut pieces = cut(early);
        if early && Shadow::over_running(refreshes, &pieces) {
            crate::overlap::land(crate::overlap::Reason::Refresh);
            pieces = cut(false);
        }
        let requests: Vec<(&crate::watch::Tracked, usize, usize)> = pieces
            .iter()
            .filter_map(|&(i, a, b, _)| refreshes[i].0.tracked.as_ref().map(|t| (t, a, b)))
            .collect();
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        let mut taken = crate::watch::Tracked::take_many(&requests).into_iter();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::WatchUs, started.elapsed().as_micros() as u64);
        // Copies (refresh, from, to), and the pieces under shader writes
        // whose snapshot takes the copied bytes too.
        let mut copies: Vec<(usize, usize, usize)> = Vec::new();
        for &(i, a, b, busy) in &pieces {
            if refreshes[i].0.tracked.is_some() {
                let runs = taken.next().unwrap_or_default();
                #[cfg(feature = "diagnostics")]
                {
                    use crate::copystat::{C, add};
                    let copied: usize = runs.iter().map(|(x, y)| y - x).sum();
                    add(C::Watches, u64::from(!busy));
                    add(C::Checked, (b - a) as u64);
                    add(C::Unchanged, (b - a).saturating_sub(copied) as u64);
                }
                copies.extend(runs.into_iter().map(|(x, y)| (i, x, y)));
            } else if !busy {
                // Not tracked: all of it, but never over what shaders write
                // (nothing tells what the title wrote there).
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::WholeBytes, (b - a) as u64);
                copies.push((i, a, b));
            }
        }
        let mut bytes = vec![0; refreshes.len()];
        for &(i, a, b) in &copies {
            bytes[i] += b - a;
            #[cfg(feature = "diagnostics")]
            crate::overlapprobe::touch(crate::overlapprobe::Hit::Refresh, a, b);
        }
        #[cfg(feature = "diagnostics")]
        for (i, &n) in bytes.iter().enumerate() {
            let shadow = refreshes[i].0;
            if n != 0 {
                crate::copystat::range(shadow.start as usize, shadow.len as usize, n as u64, 0, 0);
            }
        }
        // Long copies in pieces, so the pool shares them.
        const PIECE: usize = 256 << 10;
        let total: usize = bytes.iter().sum();
        let spread = crate::pool::threads() > 0 && total >= 2 * PIECE;
        let cut: Vec<(usize, usize, usize)> = if spread {
            copies
                .iter()
                .flat_map(|&(i, a, b)| (a..b).step_by(PIECE).map(move |x| (i, x, (x + PIECE).min(b))))
                .collect()
        } else {
            Vec::new()
        };
        if spread {
            crate::pool::for_each(cut.len(), &|k| {
                let (i, a, b) = cut[k];
                refreshes[i].0.copy(a, b);
            });
        } else {
            for &(i, a, b) in &copies {
                refreshes[i].0.copy(a, b);
            }
        }
        // The snapshot `writing` took holds the refreshed bytes too, so
        // copy-back neither takes them for the GPU's nor puts them back over
        // a later title write (under shader writes; elsewhere only bytes of
        // ranges done with, which nothing compares).
        #[cfg(feature = "diagnostics")]
        let _snapshots = crate::watch::Timed::new(crate::copystat::C::UpdateBusyUs);
        if spread {
            crate::pool::for_each(cut.len(), &|k| {
                let (i, a, b) = cut[k];
                refreshes[i].0.to_snapshot(a, b);
            });
        } else {
            for &(i, a, b) in &copies {
                refreshes[i].0.to_snapshot(a, b);
            }
        }
        #[cfg(feature = "diagnostics")]
        if stale_back::on() {
            for &(i, a, b) in &copies {
                refreshes[i].0.stale_took(a, b);
            }
        }
        bytes
    }

    /// `VICTORY_PROBE_STALE_BACK`: the copy's whole pages in `[from, to)` as
    /// it now holds them.
    #[cfg(feature = "diagnostics")]
    fn stale_took(&self, from: usize, to: usize) {
        let start = self.start as usize;
        let (from, to) = (from.max(start), to.min(start + self.len as usize));
        for page in (from / PAGE * PAGE..to).step_by(PAGE) {
            let id = (std::ptr::from_ref(self) as usize, page);
            if page < from || page + PAGE > to {
                stale_back::forget(id);
                continue;
            }
            let mut bytes = vec![0u8; PAGE];
            if self.host_read(page - start, &mut bytes) {
                stale_back::took(id, &bytes);
            }
        }
    }

    /// Whether copying `pieces` (refresh, from, to, under a range shaders
    /// write) would put title bytes on pages the submission left running
    /// writes: a page the title changed there, or one copied whole.
    fn over_running(refreshes: &[(&Arc<Shadow>, usize, usize)], pieces: &[(usize, usize, usize, bool)]) -> bool {
        pieces.iter().any(|&(i, a, b, busy)| {
            crate::overlap::parts(a, b).into_iter().any(|(x, y)| match &refreshes[i].0.tracked {
                Some(t) => t.any_changed(x, y),
                None => !busy,
            })
        })
    }

    /// The pieces of a refresh of `[address, address + len)`: (from, to,
    /// under a range a list submitted earlier declared that shaders
    /// write). Around those ranges, the gaps (in the world most submissions
    /// have such ranges; copying the gaps whole cost ~1 s per frame). Under
    /// them, what the title wrote since it was taken: a submission waits
    /// for the one before it, so none of this submission's shaders has run
    /// yet. Skipped there, the title's constants stayed stale for the whole
    /// submission (a dispatch read its sizes as zeros and looped until the
    /// device was removed).
    ///
    /// A tracked piece at either end of the range goes on to its page's
    /// end (in the buffer) where no shader-write range touches that part:
    /// cut to the range, a page partly in it stayed changed and made every
    /// later refresh of the range copy again.
    ///
    /// `early`: prepared while a submission left running writes ranges of
    /// this copy (`crate::overlap`), which are not this submission's.
    fn pieces(&self, address: usize, len: usize, early: bool) -> Vec<(usize, usize, bool)> {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), address.saturating_add(len).min(end));
        // Used in place, nothing is copied: the pages there that disk loads
        // left without bytes take them, as a host copy's update reads them
        // from their loads (`host::read`). The GPU reads such a page through
        // the section without faulting, so it would see what the page held
        // before the load, and a later fill would cover what it wrote.
        if self.in_place.is_some() {
            if from < to {
                crate::watch::fill_lazy(from, to - from);
            }
            return Vec::new();
        }
        if from >= to {
            return Vec::new();
        }
        let (wide_from, wide_to) = if self.tracked.is_some() {
            ((from & !(PAGE - 1)).max(start), to.next_multiple_of(PAGE).min(end))
        } else {
            (from, to)
        };
        #[cfg(feature = "diagnostics")]
        let scanning = std::time::Instant::now();
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(
            crate::copystat::C::PendingScanned,
            pending.iter().map(|p| p.ranges.len() as u64).sum(),
        );
        let me = std::ptr::from_ref(self) as usize;
        let mut busy: Vec<(usize, usize)> = pending
            .iter()
            .flat_map(|p| p.ranges.iter().copied())
            .filter(|&(a, e)| a < wide_to && e > wide_from && !(early && crate::overlap::running_range(me, a, e)))
            .collect();
        drop(pending);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::PendingUs, scanning.elapsed().as_micros() as u64);
        let head = if busy.iter().any(|&(a, e)| a < from && e > wide_from) { from } else { wide_from };
        let tail = if busy.iter().any(|&(a, e)| a < wide_to && e > to) { to } else { wide_to };
        busy.retain(|&(a, e)| a < to && e > from);
        busy.sort_unstable();
        let mut pieces = Vec::new();
        let mut at = from;
        for (a, e) in busy {
            let (a, e) = (a.max(from), e.min(to));
            if a > at {
                pieces.push((at, a, false));
            }
            if e > a.max(at) {
                pieces.push((a.max(at), e, true));
            }
            at = at.max(e);
        }
        if at < to {
            pieces.push((at, to, false));
        }
        if let Some(first) = pieces.first_mut().filter(|p| !p.2 && p.0 == from) {
            first.0 = head;
        }
        if let Some(last) = pieces.last_mut().filter(|p| !p.2 && p.1 == to) {
            last.1 = tail;
        }
        pieces
    }

    /// Bytes `[from, to)` of title memory, just copied into the copy, into
    /// the snapshot `writing` took where it covers them.
    fn to_snapshot(&self, from: usize, to: usize) {
        let start = self.start as usize;
        let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let (a, b) = (from - start, to - start);
        let mut parts: Vec<(usize, &mut [u8])> = Vec::new();
        for (at, bytes) in before.iter_mut().flat_map(|(_, s)| s.0.iter_mut()) {
            let (s, e) = ((*at).max(a), (*at + bytes.len()).min(b));
            if s < e {
                parts.push((s, &mut bytes[s - *at..e - *at]));
            }
        }
        self.host_read_many(&mut parts);
    }

    /// Copies title memory `[from, to)`, cut to the buffer, into the copy.
    fn copy(&self, from: usize, to: usize) -> usize {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (from.max(start), to.min(end));
        // SAFETY: inside the mapping (`from` and `to` are within the buffer).
        let at = unsafe { self.data.add(from - start) };
        // Diagnostics: which side of the copy faults, title memory (each
        // 4 KiB page read first) or the host copy (the copy after). Only
        // with the probe: a kernel read per page costs preparing time.
        #[cfg(feature = "diagnostics")]
        let probe = crate::copystat::working_set_probe();
        #[cfg(feature = "diagnostics")]
        if probe {
            use crate::copystat::{C, add, pages_out};
            // Title pages seen in the working set at a refresh: one out of
            // it later has left it since.
            static SEEN: std::sync::LazyLock<Mutex<std::collections::HashSet<usize>>> = std::sync::LazyLock::new(Default::default);
            let out = crate::copystat::out_pages(from, to);
            let lazy = if out.is_empty() { Default::default() } else { crate::watch::lazy_pages(from, to - from) };
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            let (mut on_lazy, mut left) = (0, 0);
            for &page in &out {
                if lazy.contains(&(page & !(PAGE - 1))) {
                    on_lazy += 1;
                } else if seen.contains(&page) {
                    left += 1;
                }
            }
            add(C::CopyOutTitle, out.len() as u64);
            add(C::CopyOutLazy, on_lazy);
            add(C::CopyOutLeft, left);
            add(C::CopyOutNever, out.len() as u64 - on_lazy - left);
            let out: std::collections::HashSet<usize> = out.into_iter().collect();
            seen.extend((from & !0xfff..to).step_by(0x1000).filter(|p| !out.contains(p)));
            drop(seen);
            let first = !self.refreshed.swap(true, std::sync::atomic::Ordering::Relaxed);
            add(if first { C::CopyOutFirst } else { C::CopyOutLater }, pages_out(at as usize, at as usize + (to - from)));
        }
        #[cfg(feature = "diagnostics")]
        let faults = probe.then(|| {
            let before = crate::copystat::page_faults();
            let mut byte = 0u8;
            for page in (from & !0xfff..to).step_by(0x1000) {
                // As the copy reads: an unmapped page fails, not faults.
                crate::host::read_kernel(page.max(from) as *const u8, &mut byte, 1);
            }
            let read = crate::copystat::page_faults();
            crate::copystat::add(crate::copystat::C::CopyFaultsTitle, read.saturating_sub(before));
            read
        });
        // What the copy held, to count what the refresh changed.
        #[cfg(feature = "diagnostics")]
        let held = || {
            let mut v = vec![0u8; to - from];
            self.host_read(from - start, &mut v);
            v
        };
        #[cfg(feature = "diagnostics")]
        let was = crate::copystat::changed_probe().then(held);
        crate::host::copy_mapped(at, from as *const u8, to - from, false);
        #[cfg(feature = "diagnostics")]
        if let Some(was) = was {
            crate::copystat::count_changed(from, &was, &held());
        }
        #[cfg(feature = "diagnostics")]
        if let Some(faults) = faults {
            crate::copystat::add(crate::copystat::C::CopyFaultsCopy, crate::copystat::page_faults().saturating_sub(faults));
        }
        if let Some(home) = &self.home {
            crate::vramcopy::copied(&self.buffer, home, (from - start) as u64, (to - from) as u64);
        }
        to - from
    }
}

impl Drop for Shadow {
    fn drop(&mut self) {
        if self.in_place.is_none() {
            crate::ledger::add(crate::ledger::Owner::BufferCopies, -(self.len as i64));
        }
        if let Some(base) = self.marks {
            let mut m = marks();
            m.owners.remove(&base);
            m.give_back(base, pages(self.start, self.len));
        }
        if let Some(block) = self.block {
            blocks().put(block);
        }
    }
}

/// The 64 KiB title pages `[start, start + len)` touches.
fn pages(start: u64, len: u64) -> u32 {
    ((start + len.max(1) - 1) >> 16).saturating_sub(start >> 16) as u32 + 1
}

/// The bits of the buffer views' written-pages bitmap (`victory_shader::
/// emit`, "Write marks"): a run per tracked copy, a bit per title page it
/// touches, for as long as it lives.
#[derive(Default)]
struct Marks {
    /// Free runs below `end`, by first bit: their length.
    free: BTreeMap<u32, u32>,
    /// Bits handed out at some time: those past it are clear.
    end: u32,
    /// The copy holding each run, by its first bit.
    owners: BTreeMap<u32, std::sync::Weak<Shadow>>,
}

static MARKS: Mutex<Marks> = Mutex::new(Marks {
    free: BTreeMap::new(),
    end: 0,
    owners: BTreeMap::new(),
});

fn marks() -> std::sync::MutexGuard<'static, Marks> {
    MARKS.lock().unwrap_or_else(|e| e.into_inner())
}

impl Marks {
    /// A run of `n` bits: its first. None when the bitmap is full (the last
    /// bit takes the marks of offsets past it, so it is never handed out).
    fn take(&mut self, n: u32) -> Option<u32> {
        if let Some((&at, &len)) = self.free.iter().find(|&(_, &len)| len >= n) {
            self.free.remove(&at);
            if len > n {
                self.free.insert(at + n, len - n);
            }
            return Some(at);
        }
        if self.end + n < victory_shader::emit::VIEW_WRITE_BITS {
            self.end += n;
            return Some(self.end - n);
        }
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("no bits left in the views' written-pages bitmap: copies made now declare their shaders' writes"));
        None
    }

    /// The run of `n` bits at `at` is free again (joined to its neighbours).
    fn give_back(&mut self, mut at: u32, mut n: u32) {
        if let Some((&before, &len)) = self.free.range(..at).next_back()
            && before + len == at
        {
            self.free.remove(&before);
            (at, n) = (before, n + len);
        }
        if let Some(len) = self.free.remove(&(at + n)) {
            n += len;
        }
        self.free.insert(at, n);
    }
}

/// The buffer views' written-pages bitmap (in video memory), its marks read
/// back at `data` (bits as dwords), and its host GPU address.
struct Bitmap {
    bits: crate::host::MarkBits,
    data: usize,
    gpu: u64,
}

// SAFETY: D3D12 resources are free-threaded; the mapping is read and cleared
// only between submissions, which run one at a time.
unsafe impl Send for Bitmap {}
// SAFETY: as above.
unsafe impl Sync for Bitmap {}

/// The name of the buffer where shaders mark the pages they write through
/// heap views: work that binds it writes through views its data picks,
/// which no argument names.
pub const VIEW_MARKS_NAME: &str = "views' written pages";

fn bitmap() -> Option<&'static Bitmap> {
    static BITMAP: std::sync::OnceLock<Option<Bitmap>> = std::sync::OnceLock::new();
    BITMAP
        .get_or_init(|| {
            // Written-pages bits, then the read marks of heap slots.
            let bytes = u64::from(victory_shader::emit::VIEW_WRITE_BITS / 8 + victory_shader::emit::VIEW_READ_BITS / 8);
            let bits = host()?.mark_bits(bytes)?;
            crate::host::name(&bits.gpu, || VIEW_MARKS_NAME.into());
            // SAFETY: a live buffer.
            let gpu = unsafe { bits.gpu.GetGPUVirtualAddress() };
            Some(Bitmap {
                data: bits.data,
                bits,
                gpu,
            })
        })
        .as_ref()
}

/// The host GPU address of the buffer views' written-pages bitmap, for the
/// root UAV of shaders of `list` that mark their writes: it is read back
/// after the list's submissions.
pub(crate) fn view_writes(list: &crate::host::HostList) -> Option<u64> {
    let b = bitmap()?;
    list.read_marks(&b.bits);
    Some(b.gpu)
}

/// After a submission: the host view heap slots its shaders took from the
/// heap at computed indices (`victory_shader::emit`, "Read marks"), in
/// order; the marks are cleared. The last slot also stands for every slot
/// past the bits.
pub(crate) fn take_reads() -> Vec<u32> {
    let Some(b) = bitmap() else {
        return Vec::new();
    };
    let first = (victory_shader::emit::VIEW_WRITE_BITS / 32) as usize;
    let words = (victory_shader::emit::VIEW_READ_BITS / 32) as usize;
    // SAFETY: the mapped bitmap, past its written-pages bits; the GPU is
    // done with it (one submission runs at a time).
    let bits = unsafe { std::slice::from_raw_parts_mut((b.data as *mut u32).add(first), words) };
    let mut read = Vec::new();
    for (w, word) in bits.iter_mut().enumerate() {
        let mut x = std::mem::take(word);
        while x != 0 {
            read.push((w * 32) as u32 + x.trailing_zeros());
            x &= x - 1;
        }
    }
    read
}

/// After a submission: every page its shaders marked as written through
/// views goes back ([`Shadow::copy_back_marked`]), but for pages in
/// `withheld` (ranges of copies that lists whose writes stay out of title
/// memory declared); the bitmap is cleared. Before the copy-backs of
/// declared ranges, which disarm the copies.
// shortcut: marks do not tell lists apart: a page that a withheld list and
// another both wrote through views goes back unless the withheld list
// declared it.
/// `VICTORY_PROBE_STALE_BACK=1` (diagnostics): for every whole page a host
/// copy takes or puts back, a 32-bit hash of each 16-byte block as the copy then
/// holds it, so that a copy-back through the page table can tell the blocks
/// shaders changed (the copy's block hashes otherwise) from those only title
/// memory changed since (the copy's block is as it took it): a copy-back
/// writing the latter undoes title writes it did not see (a GPU write next
/// to a CPU object is told from stale bytes over it). Kept for the [`KEPT`]
/// pages taken last (16 KiB each).
#[cfg(feature = "diagnostics")]
mod stale_back {
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    use super::PAGE;

    const KEPT: usize = 4096;
    const BLOCK: usize = 16;

    type Id = (usize, usize);

    /// Pages a copy-back put stale blocks on.
    static PAGES: AtomicU64 = AtomicU64::new(0);

    static TAKEN: Mutex<Option<HashMap<Id, Vec<u32>>>> = Mutex::new(None);
    /// The kept pages, the one taken longest ago first.
    static ORDER: Mutex<VecDeque<Id>> = Mutex::new(VecDeque::new());

    pub(super) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| crate::switch::on("VICTORY_PROBE_STALE_BACK"))
    }

    /// 32 bits of a block's hash: a page of 4096 blocks all changed shows
    /// one unchanged by chance once in a million pages (16 bits did in 4%).
    fn hash(b: &[u8]) -> u32 {
        let h = b.chunks(8).fold(0xcbf2_9ce4_8422_2325u64, |h, w| {
            let w = u64::from_le_bytes(w.try_into().unwrap_or_default());
            (h ^ w).wrapping_mul(0x0100_0000_01b3).rotate_left(29)
        });
        (h ^ h >> 32) as u32
    }

    pub(super) fn forget(id: Id) {
        if let Some(m) = TAKEN.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            m.remove(&id);
        }
    }

    /// Copy `id.0` holds page `id.1` as `bytes`.
    pub(super) fn took(id: Id, bytes: &[u8]) {
        if !on() || bytes.len() < PAGE {
            return;
        }
        let hashes: Vec<u32> = bytes[..PAGE].chunks(BLOCK).map(hash).collect();
        let mut m = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
        let m = m.get_or_insert_with(HashMap::new);
        let mut order = ORDER.lock().unwrap_or_else(|e| e.into_inner());
        if m.insert(id, hashes).is_none() {
            order.push_back(id);
            // Full: the page taken longest ago goes.
            while m.len() > KEPT
                && let Some(old) = order.pop_front()
            {
                m.remove(&old);
            }
        }
    }

    /// Before copy-back puts `host` over `title` at `page`: the 16-byte
    /// blocks it would change that shaders did not change but title memory
    /// did since the copy took the page.
    pub(super) fn check(id: Id, page: usize, title: &[u8], host: &[u8], copy: (u64, u64)) {
        static CHECKED: AtomicU64 = AtomicU64::new(0);
        static LINES: AtomicU64 = AtomicU64::new(0);
        let m = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
        let Some(taken) = m.as_ref().and_then(|m| m.get(&id)) else { return };
        let checked = CHECKED.fetch_add(1, Ordering::Relaxed) + 1;
        if checked.is_power_of_two() {
            tracing::info!(checked, stale_pages = PAGES.load(Ordering::Relaxed), "stale write-backs (probe): copy-backs checked");
        }
        let (mut stale, mut gpu, mut first) = (0usize, 0usize, None);
        let n = PAGE.min(title.len()).min(host.len()) / BLOCK;
        for (k, &was) in taken.iter().enumerate().take(n) {
            let (t, h) = (&title[k * BLOCK..(k + 1) * BLOCK], &host[k * BLOCK..(k + 1) * BLOCK]);
            if t == h {
                continue;
            }
            if hash(h) == was {
                stale += 1;
                first.get_or_insert(k * BLOCK + t.iter().zip(h).position(|(a, b)| a != b).unwrap_or(0));
            } else {
                gpu += 1;
            }
        }
        // Pages shown at another address too (a CPU object's page in the
        // title's tiled heap): every copy-back logged, the first ones.
        static SHOWN: AtomicU64 = AtomicU64::new(0);
        if stale == 0 {
            let elsewhere = crate::watch::try_shown_elsewhere(page).unwrap_or_default();
            if !elsewhere.is_empty() && SHOWN.fetch_add(1, Ordering::Relaxed) < 256 {
                tracing::info!(
                    page = format_args!("{page:#x}"),
                    gpu_blocks = gpu,
                    elsewhere = ?elsewhere.iter().map(|a| format!("{a:#x}")).collect::<Vec<_>>(),
                    copy = format_args!("{:#x}+{:#x}", copy.0, copy.1),
                    writers = crate::memory::miss_probe::host_copy_writers(page),
                    "copy-back over a page shown elsewhere: only blocks shaders changed (probe)"
                );
            }
            return;
        }
        let pages = PAGES.fetch_add(1, Ordering::Relaxed) + 1;
        if LINES.fetch_add(1, Ordering::Relaxed) < 64 || pages.is_power_of_two() {
            let k = first.unwrap_or(0) & !3;
            let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
            tracing::warn!(
                page = format_args!("{page:#x}"),
                stale_blocks = stale,
                gpu_blocks = gpu,
                pages,
                first = format_args!("+{k:#x}: title {} copy {}", hex(&title[k..k + 8]), hex(&host[k..k + 8])),
                elsewhere = ?crate::watch::try_shown_elsewhere(page).unwrap_or_default().iter().map(|a| format!("{a:#x}")).collect::<Vec<_>>(),
                copy = format_args!("{:#x}+{:#x}", copy.0, copy.1),
                "copy-back puts stale blocks over title writes it did not see (probe)"
            );
        }
    }
}

#[cfg(test)]
pub(crate) fn copy_back_marks(withheld: &[(Arc<Shadow>, usize, usize)]) {
    copy_back_marked_pages(&take_marks(withheld));
}

/// The pages [`copy_back_marks`] copies back (copy, page), by page; the
/// bitmap is cleared.
pub(crate) fn take_marks(withheld: &[(Arc<Shadow>, usize, usize)]) -> Vec<(Arc<Shadow>, usize)> {
    let Some(b) = bitmap() else {
        return Vec::new();
    };
    #[cfg(feature = "diagnostics")]
    let _timed = crate::watch::Timed::new(crate::copystat::C::MarkedUs);
    let words = (victory_shader::emit::VIEW_WRITE_BITS / 32) as usize;
    // SAFETY: the mapped bitmap; the GPU is done with it (one submission
    // runs at a time).
    let bits = unsafe { std::slice::from_raw_parts_mut(b.data as *mut u32, words) };
    // Marks of offsets past the bitmap land in its last bit, no copy's.
    bits[words - 1] = 0;
    let mut marked = Vec::new();
    let used = (marks().end as usize).div_ceil(32).min(words);
    for (w, word) in bits[..used].iter_mut().enumerate() {
        let mut x = std::mem::take(word);
        while x != 0 {
            marked.push((w * 32) as u32 + x.trailing_zeros());
            x &= x - 1;
        }
    }
    if marked.is_empty() {
        return Vec::new();
    }
    let pages: Vec<(Arc<Shadow>, usize)> = {
        let m = marks();
        marked
            .iter()
            .filter_map(|&n| {
                let (&base, copy) = m.owners.range(..=n).next_back()?;
                let copy = copy.upgrade()?;
                let k = n - base;
                (k < pages(copy.start, copy.len)).then(|| {
                    let page = (((copy.start >> 16) + u64::from(k)) << 16) as usize;
                    (copy, page)
                })
            })
            .collect()
    };
    let mut pages: Vec<(Arc<Shadow>, usize)> = pages
        .into_iter()
        .filter(|&(ref copy, page)| {
            !withheld
                .iter()
                .any(|(c, a, n)| Arc::ptr_eq(c, copy) && *a < page + PAGE && page < a + n)
        })
        .collect();
    pages.sort_by_key(|(_, page)| *page);
    pages
}

/// [`copy_back_marks`] of pages [`take_marks`] gave.
pub(crate) fn copy_back_marked_pages(pages: &[(Arc<Shadow>, usize)]) {
    if pages.is_empty() {
        return;
    }
    #[cfg(feature = "diagnostics")]
    let _timed = crate::watch::Timed::new(crate::copystat::C::MarkedUs);
    // Pages are independent but for the copies of one title page (several
    // copies may show it): those go one after another, in one call.
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    for (i, (_, page)) in pages.iter().enumerate() {
        match groups.last_mut() {
            Some(g) if pages[g.start].1 == *page => g.end = i + 1,
            _ => groups.push(i..i + 1),
        }
    }
    let alone: Vec<bool> = groups.iter().map(|g| g.len() == 1).collect();
    #[cfg(feature = "diagnostics")]
    {
        crate::copystat::add(crate::copystat::C::MarkedPages, pages.len() as u64);
        let shared: usize = groups.iter().filter(|g| g.len() > 1).map(|g| g.len()).sum();
        crate::copystat::add(crate::copystat::C::MarkedShared, shared as u64);
    }
    // Each page read, written and taken in one go, not in a batch: from the
    // write's opening of the page to its take, a title write there lands
    // unseen and the take drops it from the copy, so that time must stay
    // one page's write. A batch (0abc8c2) made it the whole batch's; its
    // three runs (smoke-cb0, -cb-probe, -cb-lazy) crashed in their first
    // world lines.
    // Copies in video memory: the pages' bytes come back in one list and one
    // wait per readback buffer, not one per page. Only for pages one copy
    // shows: with several, one copy's write to title memory comes before
    // the next copy is read, as without this. Reading early widens no
    // window: the GPU is done with the copies, and only these copy-backs
    // write them.
    let pre: Vec<std::sync::Mutex<Option<Vec<u8>>>> = {
        let mut bytes: Vec<Option<Vec<u8>>> = pages
            .iter()
            .enumerate()
            .map(|(i, (copy, page))| {
                let g = groups.partition_point(|g| g.end <= i);
                (copy.upload && alone[g]).then(|| copy.marked_range(*page)).flatten().map(|(f, t)| vec![0u8; t - f])
            })
            .collect();
        let mut parts: Vec<(&ID3D12Resource, u64, &mut [u8])> = Vec::new();
        for ((copy, page), v) in pages.iter().zip(bytes.iter_mut()) {
            if let (Some(v), Some((from, _))) = (v.as_mut(), copy.marked_range(*page)) {
                parts.push((&copy.buffer, (from - copy.start as usize) as u64, v));
            }
        }
        // Failed: each page reads its own, as before.
        let read = parts.is_empty() || crate::upload::read_many(&mut parts);
        drop(parts);
        if !read {
            bytes.iter_mut().for_each(|v| *v = None);
        }
        bytes.into_iter().map(std::sync::Mutex::new).collect()
    };
    crate::pool::for_each(groups.len(), &|g| {
        for (i, (copy, page)) in pages[groups[g].clone()].iter().enumerate() {
            let taken = pre[groups[g].start + i].lock().unwrap_or_else(|e| e.into_inner()).take();
            let written = copy.copy_back_marked(*page, alone[g], taken);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::MarkedBytes, written as u64);
            #[cfg(not(feature = "diagnostics"))]
            let _ = written;
        }
    });
}

/// Before a submission's copy-backs, for copies shaders use in video
/// memory (`crate::vramcopy`): what the copy-backs will read from their
/// system buffers comes back in one list and one wait, not one per page or
/// range. `marked`: [`take_marks`]'s pages; `declared`: (copy, address,
/// bytes, whether it goes back), as [`Shadow::copy_back`] (where it
/// compares) and [`Shadow::keep_writes`] (whole) bring them back.
// shortcut: pages shaders marked through the page table (`crate::memory`)
// are found by each list's work after the run and come back one list and
// wait per list ([`bring_back_pages`]).
pub(crate) fn bring_back_due(marked: &[(Arc<Shadow>, usize)], declared: &[(Arc<Shadow>, usize, usize, bool)]) {
    let mut due: Vec<(&Shadow, u64, u64, Back)> = Vec::new();
    for (copy, page) in marked {
        due.extend(copy.due_back(*page, PAGE).into_iter().map(|(o, n)| (&**copy, o, n, Back::Marked)));
    }
    for (copy, address, len, back) in declared {
        if copy.home.is_some() && (!back || copy.compares(copy.back_epoch(*address, *len), *address, *len)) {
            due.extend(copy.due_back(*address, *len).into_iter().map(|(o, n)| (&**copy, o, n, Back::Range)));
        }
    }
    let parts: Vec<crate::vramcopy::Part<'_>> = due
        .iter()
        .filter_map(|&(copy, o, n, kind)| Some((copy.home.as_ref()?, &copy.buffer, o, n, kind)))
        .collect();
    crate::vramcopy::fetch_all(&parts);
}

/// Before [`Shadow::copy_back_page`] of each of `pages` (copy, page
/// address): what of them copies in video memory hold comes back in one
/// list and one wait, not one per page.
pub(crate) fn bring_back_pages<'a>(pages: impl Iterator<Item = (&'a Shadow, usize)>) {
    let due: Vec<(&Shadow, u64, u64)> = pages
        .filter(|(copy, _)| copy.home.is_some() && copy.in_place.is_none())
        .flat_map(|(copy, page)| {
            let (start, end) = (copy.start as usize, (copy.start + copy.len) as usize);
            let (from, to) = (page.max(start), (page + PAGE).min(end));
            let due = if from < to { copy.due_back(from, to - from) } else { Vec::new() };
            due.into_iter().map(move |(o, n)| (copy, o, n))
        })
        .collect();
    let parts: Vec<crate::vramcopy::Part<'_>> = due
        .iter()
        .filter_map(|&(copy, o, n)| Some((copy.home.as_ref()?, &copy.buffer, o, n, Back::Page)))
        .collect();
    crate::vramcopy::fetch_all(&parts);
}

/// Ranges as (start, length).
type Parts = Vec<(u64, u64)>;

/// The parts of `[from, to)` outside `have` (sorted, disjoint ranges), and
/// `have` with `[from, to)` added (merged).
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
fn gaps(have: &[(usize, usize)], from: usize, to: usize) -> (Parts, Vec<(usize, usize)>) {
    let mut due = Vec::new();
    let mut at = from;
    for &(a, b) in have {
        if b <= at || a >= to {
            continue;
        }
        if a > at {
            due.push((at as u64, (a - at) as u64));
        }
        at = at.max(b);
    }
    if at < to {
        due.push((at as u64, (to - at) as u64));
    }
    let i = have.partition_point(|&(a, _)| a < from);
    let mut all: Vec<(usize, usize)> = Vec::with_capacity(have.len() + 1);
    for &(a, b) in have[..i].iter().chain(std::iter::once(&(from, to))).chain(&have[i..]) {
        match all.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => all.push((a, b)),
        }
    }
    (due, all)
}

/// What a copy-back brings back from video memory for (`crate::vramcopy`):
/// a declared range, a page shaders marked through views, a page they
/// marked through the page table (`crate::memory`).
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) enum Back {
    Range,
    Marked,
    Page,
}

struct Entry {
    end: u64,
    shadow: Option<Arc<Shadow>>,
}

/// Title buffers by (start address, resource), with their copy once made.
/// Read far more often than changed: most lookups find a copy made already
/// ([`find_in`]), so they share the lock and only a change waits for it.
static BUFFERS: std::sync::RwLock<BTreeMap<(u64, usize), Entry>> = std::sync::RwLock::new(BTreeMap::new());

/// The title buffers, to change.
fn buffers() -> std::sync::RwLockWriteGuard<'static, BTreeMap<(u64, usize), Entry>> {
    #[cfg(feature = "diagnostics")]
    let asked = std::time::Instant::now();
    let map = BUFFERS.write().unwrap_or_else(|e| e.into_inner());
    #[cfg(feature = "diagnostics")]
    crate::copystat::part(crate::copystat::PART_BUFFERS_WAIT, asked.elapsed().as_nanos() as u64);
    map
}

/// The title buffers, to read.
fn buffers_read() -> std::sync::RwLockReadGuard<'static, BTreeMap<(u64, usize), Entry>> {
    #[cfg(feature = "diagnostics")]
    let asked = std::time::Instant::now();
    let map = BUFFERS.read().unwrap_or_else(|e| e.into_inner());
    #[cfg(feature = "diagnostics")]
    crate::copystat::part(crate::copystat::PART_BUFFERS_WAIT, asked.elapsed().as_nanos() as u64);
    map
}

/// Counts copies made and title buffers released: [`all`] may differ when
/// it changed.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The generation of [`all`]: read it before calling that.
pub(crate) fn generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn changed(why: Why) {
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::GEN_WHY[why as usize], 1);
    #[cfg(not(feature = "diagnostics"))]
    let _ = why;
    GENERATION.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// What changed the title copies [`all`] lists (counted, diagnostics).
#[derive(Clone, Copy)]
pub(crate) enum Why {
    Released,
    InPlace,
    LetGo,
    Found,
    Loose,
    Section,
    Forgotten,
    Covered,
}

impl Why {
    #[cfg(feature = "diagnostics")]
    pub(crate) const ALL: [Why; 8] =
        [Why::Released, Why::InPlace, Why::LetGo, Why::Found, Why::Loose, Why::Section, Why::Forgotten, Why::Covered];

    #[cfg(feature = "diagnostics")]
    pub(crate) fn name(self) -> &'static str {
        match self {
            Why::Released => "released",
            Why::InPlace => "in place",
            Why::LetGo => "let go",
            Why::Found => "found",
            Why::Loose => "loose",
            Why::Section => "section",
            Why::Forgotten => "forgotten",
            Why::Covered => "covered",
        }
    }
}

/// A title buffer exists at `start` (`len` bytes).
pub(crate) fn register(resource: usize, start: u64, len: u64) {
    #[cfg(feature = "diagnostics")]
    crate::writer::buffer(start as usize, len as usize);
    buffers().insert(
        (start, resource),
        Entry {
            end: start + len,
            shadow: None,
        },
    );
    crate::announce::buffer_registered(start as usize, (start + len) as usize);
}

/// The registered title buffer holding `address`: the lowest-starting, and
/// of those the largest, as `[start, end)`.
pub(crate) fn outermost_buffer_at(address: usize) -> Option<(usize, usize)> {
    let address = address as u64;
    buffers()
        .range(..=(address, usize::MAX))
        .filter(|(_, e)| e.end > address)
        .map(|(k, e)| (k.0, e.end))
        .min_by_key(|&(start, end)| (start, std::cmp::Reverse(end)))
        .map(|(a, b)| (a as usize, b as usize))
}

/// Every title buffer with no copy yet gets one, before page tables are
/// written (`crate::memory`): the console's GPU reaches every buffer at its
/// address, whether a view of it was made or not, and a copy made only
/// with its first view comes after shaders reached it by a pointer.
/// Returns the buffers and bytes copied.
pub(crate) fn copy_every_buffer() -> (u64, u64) {
    let wanted: Vec<(u64, u64)> =
        buffers_read().iter().filter(|(_, e)| e.shadow.is_none()).map(|(k, e)| (k.0, e.end - k.0)).collect();
    let mut done = (0, 0);
    for (start, len) in wanted {
        if len > 0 && find(start, len).is_some() {
            done.0 += 1;
            done.1 += len;
        }
    }
    done
}

/// The title released it; lists that still hold its copy keep it alive.
pub(crate) fn unregister(resource: usize, start: u64) {
    if buffers().remove(&(start, resource)).is_some_and(|e| e.shadow.is_some()) {
        changed(Why::Released);
    }
}

/// Diagnostics: what holds title address `at` here: the innermost title
/// buffer (start, bytes, whether it has a copy yet), the in-place copy
/// over it, loose copies over it.
#[cfg(feature = "diagnostics")]
pub(crate) fn holder(at: u64) -> String {
    let mut out = Vec::new();
    if let Ok(map) = BUFFERS.try_read() {
        let inner = map.range(..=(at, usize::MAX)).rev().take(64).find(|(_, e)| e.end > at);
        if let Some((k, e)) = inner {
            out.push(format!("buffer {:#x}+{:#x} copy {}", k.0, e.end - k.0, e.shadow.is_some()));
        }
    }
    if let Ok(map) = OPEN.try_lock()
        && let Some((_, s)) = map.range(..=at).next_back().filter(|(_, s)| at < s.start + s.len)
    {
        out.push(format!("in place {:#x}+{:#x} let go {}", s.start, s.len, s.is_let_go()));
    }
    if let Ok(map) = LOOSE.try_lock() {
        let n = map.values().filter(|s| s.start <= at && at < s.start + s.len).count();
        if n > 0 {
            out.push(format!("{n} loose"));
        }
    }
    if out.is_empty() { "nothing".into() } else { out.join(", ") }
}

/// Whether a copy of `size` bytes made now skips title memory used in
/// place for a copy of its own: made for shaders' writes ([`for_writes`])
/// and going to video memory (`crate::vramcopy::places_written`), within
/// `VICTORY_WRITE_COPIES_MB` MiB of such copies in all (default 256; 0:
/// none). The card stores into section memory tens of times slower than
/// into video memory (`docs/TODO/frame-100ms.md`); its pages take the
/// copy's place in the page table where it holds them whole
/// (`crate::memory`). Uncapped, such copies went far past a full budget
/// and pushed the textures shaders read out.
// shortcut: the cap counts copies made, not those still held: ring
// positions made afresh each frame use it up, and nothing gives it back.
fn copy_for_writes(size: u64) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static TAKEN: AtomicU64 = AtomicU64::new(0);
    if !WRITE_USE.get() {
        return false;
    }
    #[cfg(test)]
    if crate::vramcopy::tests::TWIN_HERE.get() {
        return true;
    }
    let cap = write_copies_cap();
    let mut was = TAKEN.load(Relaxed);
    loop {
        if was + size > cap {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::info!(cap_mb = cap >> 20, size, "copies for shaders' writes: cap reached, later ones stay in place"));
            return false;
        }
        if !crate::vramcopy::places_written(size) {
            static REFUSED: AtomicU64 = AtomicU64::new(0);
            let n = REFUSED.fetch_add(1, Relaxed);
            if n.is_power_of_two() {
                tracing::info!(refused = n + 1, size, "buffers viewed for shaders' writes left in place: no room in video memory");
            }
            return false;
        }
        match TAKEN.compare_exchange(was, was + size, Relaxed, Relaxed) {
            Ok(_) => return true,
            Err(now) => was = now,
        }
    }
}

/// `VICTORY_WRITE_COPIES_MB` in bytes ([`copy_for_writes`]).
fn write_copies_cap() -> u64 {
    static CAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("VICTORY_WRITE_COPIES_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(256) << 20
    })
}

/// Diagnostics: where the copy shaders use for title address `at` lives
/// now, without making one: a title buffer's, an in-place view's, a loose
/// window's. Slots made before may still show an older one.
#[cfg(feature = "diagnostics")]
pub(crate) fn placement(at: u64) -> &'static str {
    let kind = |s: &Arc<Shadow>| match (s.in_place.is_some(), s.home.is_some()) {
        (true, _) => "in place",
        (false, true) => "video copy",
        (false, false) => "system copy",
    };
    {
        let map = buffers_read();
        let entry = map.range(..=(at, usize::MAX)).rev().take(64).find(|(k, e)| k.0 <= at && at < e.end);
        if let Some((_, Entry { shadow: Some(s), .. })) = entry {
            return kind(s);
        }
    }
    let open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, s)) = open.range(..=at).next_back()
        && at < s.start + s.len
    {
        return "in place";
    }
    drop(open);
    let loose = LOOSE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, s)) = loose.range(..=(at, u64::MAX)).rev().take(64).find(|(_, s)| s.start <= at && at < s.start + s.len) {
        return kind(s);
    }
    "no copy"
}

/// Section views the GPU uses in place, by start: one copy serves every
/// buffer and loose range in the view ([`find`], [`loose`]).
static OPEN: Mutex<BTreeMap<u64, Arc<Shadow>>> = Mutex::new(BTreeMap::new());

/// [`in_place`] for memory the card driver's pools show, so GPU texture
/// detiling reads title memory where it lies, with no staging copy.
///
/// Not section-backed memory: since section views stay known to the GPU side, a
/// detile read from a section view gave zeros (the intro's video green,
/// the loading screen's picture missing); it is filled from an upload
/// buffer there, as before.
pub(crate) fn in_place_for_detile(at: u64, n: u64) -> Option<Arc<Shadow>> {
    let end = at.saturating_add(n.max(1) - 1);
    if crate::um::holds(at as usize) && crate::um::holds(end as usize) {
        return in_place(at, n);
    }
    None
}

/// [`in_place`] for memory the card driver's pools show, none elsewhere:
/// no host copy is made, on any device.
#[allow(dead_code)]
pub(crate) fn in_place_pooled(at: u64, n: u64) -> Option<Arc<Shadow>> {
    if !crate::um::holds(at as usize) || !crate::um::holds((at + n.max(1) - 1) as usize) {
        return None;
    }
    in_place(at, n)
}

/// The in-place copy of the view holding `[at, at + n)`, opened on first
/// use; none where it needs a host copy (`crate::inplace::open`).
fn in_place(at: u64, n: u64) -> Option<Arc<Shadow>> {
    let mut map = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, s)) = map.range(..=at).next_back()
        && at.saturating_add(n) <= s.start + s.len
    {
        return Some(s.clone());
    }
    let shadow = Shadow::opened(crate::inplace::open(at, n)?);
    #[cfg(feature = "diagnostics")]
    crate::inplace::history::placed(&shadow);
    tracing::info!(
        start = format_args!("{:#x}", shadow.start),
        len = shadow.len,
        "title memory used by the GPU in place"
    );
    map.insert(shadow.start, shadow.clone());
    changed(Why::InPlace);
    Some(shadow)
}

/// Counts calls of [`let_go`] that let a copy go: holders of copies check
/// theirs again when it changed.
static LET_GO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The count of [`let_go`] calls that let a copy go.
pub(crate) fn let_go_count() -> u64 {
    LET_GO.load(std::sync::atomic::Ordering::Acquire)
}

/// Before the runtime unmaps title memory `[at, at + len)`: the in-place
/// copies over it go: what those addresses show changes. A heap opened from
/// the view's address also pins its pages (Windows refuses the unmap while
/// one lives); one opened from its section does not. Buffers there are
/// opened or copied again on their next use. The section views there are
/// forgotten under the same lock as the copies go ([`in_place`] opens under
/// it): a buffer first used meanwhile on another thread found the view
/// still known and was placed on the page the address stops showing, in a
/// copy no later call let go.
pub(crate) fn let_go(at: u64, len: u64) {
    let end = at.saturating_add(len);
    // Memory the card driver's pools show now: host copies over it give
    // way too, and their buffers go in place on their next use instead of
    // being refreshed for good (a buffer first used before the runtime
    // mapped pool pages under it). Lists holding a copy keep it.
    if crate::um::holds(at as usize) {
        let mut dropped = false;
        for (&(start, _), entry) in buffers().iter_mut() {
            if start < end && entry.end > at && entry.shadow.as_ref().is_some_and(|s| !s.is_in_place()) {
                entry.shadow = None;
                dropped = true;
            }
        }
        LOOSE.lock().unwrap_or_else(|e| e.into_inner()).retain(|&(start, n), _| {
            let keep = start >= end || start + n <= at;
            dropped |= !keep;
            keep
        });
        if dropped {
            changed(Why::LetGo);
        }
    }
    let gone: Vec<Arc<Shadow>> = {
        let mut map = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        crate::inplace::forget(at, len);
        let hit: Vec<u64> = map.range(..end).filter(|(_, s)| s.start + s.len > at).map(|(&k, _)| k).collect();
        let mut gone: Vec<Arc<Shadow>> = hit.iter().filter_map(|k| map.remove(k)).collect();
        let mut on_element = ON_ELEMENT.lock().unwrap_or_else(|e| e.into_inner());
        let hit: Vec<u64> = on_element.range(..end).filter(|(_, s)| s.start + s.len > at).map(|(&k, _)| k).collect();
        gone.extend(hit.iter().filter_map(|k| on_element.remove(k)));
        gone
    };
    if gone.is_empty() {
        return;
    }
    for entry in buffers().values_mut() {
        if entry.shadow.as_ref().is_some_and(|s| gone.iter().any(|g| Arc::ptr_eq(s, g))) {
            entry.shadow = None;
        }
    }
    changed(Why::LetGo);
    // Heap slots made over these copies view the section's old pages: they
    // are made again from their records before the next submission
    // (`descriptor::sync_heaps`), as the console's GPU reads a view's
    // address through the page tables when it runs.
    // Lists recorded before the remap keep the copy (their root views and
    // the in-place copies they hold name its buffer): when one is submitted,
    // the old section pages it reaches lend it what the addresses show then
    // (`crate::inplace::lend`). A copy opened by address is not lent: it
    // pins the view (the warning below).
    for shadow in &gone {
        shadow.let_go.store(true, std::sync::atomic::Ordering::Release);
    }
    LET_GO.fetch_add(1, std::sync::atomic::Ordering::Release);
    for shadow in gone {
        let held = Arc::strong_count(&shadow) - 1;
        if held > 0 && shadow.pins {
            tracing::warn!(
                start = format_args!("{:#x}", shadow.start),
                len = shadow.len,
                held,
                "title memory unmapped while lists or slots still hold its in-place copy: Windows refuses the unmap"
            );
        }
    }
}

/// The copy of the innermost title buffer holding `[address, address +
/// len)`, made on first use.
pub(crate) fn find(address: u64, len: u64) -> Option<Arc<Shadow>> {
    find_in(address, len, WINDOW)
}

/// [`find`] for memory shaders reached through a page table with no copy
/// (`crate::memory`): outside title buffers, a copy of the 64 KiB pages
/// holding the range, not of 4 MiB windows.
pub(crate) fn cover(address: u64, len: u64) -> Option<Arc<Shadow>> {
    find_in(address, len, PAGE as u64)
}

/// [`find`], loose memory copied in aligned pieces of `window` bytes.
fn find_in(address: u64, len: u64, window: u64) -> Option<Arc<Shadow>> {
    let end = address.checked_add(len.max(1))?;
    // A buffer with its copy made: read under the shared lock. Anything
    // else is looked up again under the exclusive one below.
    {
        let map = buffers_read();
        match map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end) {
            None => {
                drop(map);
                return loose(address, end, window);
            }
            // In place and viewed for shaders' writes: [`copy_for_writes`]
            // below.
            Some((_, e))
                if e.shadow.as_ref().is_some_and(|s| s.in_place.is_none() || !WRITE_USE.get()) =>
            {
                return e.shadow.clone();
            }
            Some(_) => {}
        }
    }
    let mut map = buffers();
    let key = map
        .range(..=(address, usize::MAX))
        .rev()
        .take(64)
        .find(|(_, e)| e.end >= end)
        .map(|(k, _)| *k);
    let Some(key) = key else {
        drop(map);
        return loose(address, end, window);
    };
    let held = map.get(&key)?.shadow.is_none().then(|| holding_whole(&map, key)).flatten();
    let entry = map.get_mut(&key)?;
    // Viewed for shaders' writes: a copy of its own where the cap and video
    // memory take it ([`copy_for_writes`]), also once used in place.
    // shortcut: views made before keep the in-place copy until made again.
    let off = entry.shadow.as_ref().is_none_or(|s| s.in_place.is_some())
        && copy_for_writes((entry.end - key.0).next_multiple_of(1 << 16));
    if off {
        tracing::debug!(start = format_args!("{:#x}", key.0), len = entry.end - key.0, "buffer viewed for shaders' writes copied");
        entry.shadow = None;
    }
    if entry.shadow.is_none() {
        let len = entry.end - key.0;
        if !off
            && let Some(shadow) = in_place(key.0, len)
        {
            // Not in place where a host copy holds it whole already.
            let shadow = held.unwrap_or(shadow);
            entry.shadow = Some(shadow.clone());
            changed(Why::Found);
            return Some(shadow);
        }
        // Rounded up so that views ending in the buffer's last 256 bytes fit.
        // Shaders write some buffers (unordered access), so not an upload
        // heap; a GPU upload heap where the device has one (`crate::upload`).
        let (buffer, data, upload) = host_copy(len.next_multiple_of(1 << 16))?;
        crate::host::name(&buffer, || format!("title buffer {:#x}+{len:#x}", key.0));
        if len >= 16 << 20 {
            tracing::info!(
                start = format_args!("{:#x}", key.0),
                len,
                "large buffer copied to the host"
            );
        } else {
            tracing::debug!(
                start = format_args!("{:#x}", key.0),
                len,
                "buffer copied to the host"
            );
        }
        entry.shadow = Some(Shadow::new(buffer, data, (key.0, len), false, None, (true, upload)));
        changed(Why::Found);
    }
    entry.shadow.clone()
}

/// A host copy made before that holds title buffer `key` whole: an
/// enclosing buffer's or a loose window's. A buffer that would be used in
/// place takes it rather than a copy of its own in place: the page table gives a page held whole by a
/// host copy to that copy ([`crate::memory`]), so shaders reaching the
/// buffer by address and through its views see one memory. With its own
/// copy in place, a pass writing through a view (title memory) and the
/// next reading by address (the host copy) did not (a BVH builder's box
/// nodes read the level below stale: links stored over CPU objects,
/// problem `title-read-minus-one`).
fn holding_whole(map: &BTreeMap<(u64, usize), Entry>, key: (u64, usize)) -> Option<Arc<Shadow>> {
    let end = map.get(&key)?.end;
    let host = |s: &Arc<Shadow>| s.in_place.is_none() && s.start <= key.0 && end <= s.start + s.len;
    let enclosing = map
        .range(..=(key.0, usize::MAX))
        .rev()
        .take(64)
        .filter(|(k, e)| **k != key && e.end >= end)
        .find_map(|(_, e)| e.shadow.as_ref().filter(|s| host(s)).cloned());
    enclosing.or_else(|| {
        LOOSE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .range(..=(key.0, u64::MAX))
            .rev()
            .take(64)
            .find_map(|(_, s)| host(s).then(|| s.clone()))
    })
}

/// A mapped buffer of `size` bytes for a copy of a title buffer or window:
/// in a GPU upload heap where [`crate::upload::buffer`] gives one (`true`
/// with it), else in system memory.
fn host_copy(size: u64) -> Option<(ID3D12Resource, *mut u8, bool)> {
    if let Some((buffer, data)) = crate::upload::buffer(size) {
        return Some((buffer, data, true));
    }
    host()?.shared_buffer(size).map(|(b, d)| (b, d, false))
}

/// Titles also use memory outside any buffer object as GPU memory (Grand
/// Theft Auto VI's interface vertices, from its own allocator). Such memory
/// gets copies of the aligned windows it touches.
/// shortcut: copies of windows are never freed; key them to the title's
/// allocations if memory use grows.
const WINDOW: u64 = 4 << 20;

/// Copies of title memory outside buffers, by (start, length).
static LOOSE: Mutex<BTreeMap<(u64, u64), Arc<Shadow>>> = Mutex::new(BTreeMap::new());

/// Probe (diagnostics, `VICTORY_PROBE_LOOSE_USE=1`): what loose copies are
/// used for, to size their windows (`docs/memory.md`, step 4 item
/// 3): the title pages views asked of them and the pages shaders wrote
/// back through the page table (`crate::memory`).
// shortcut: pages shaders only read through the page table are not marked,
// so not counted.
#[cfg(feature = "diagnostics")]
pub(crate) mod loose_use {
    use std::collections::BTreeSet;
    use std::sync::{Mutex, OnceLock};

    use super::{LOOSE, PAGE};

    fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("VICTORY_PROBE_LOOSE_USE").is_ok_and(|v| v == "1"))
    }

    /// Title pages (address / 64 KiB) views asked of loose memory, and
    /// pages written back through the page table, since the start.
    static PAGES: Mutex<(BTreeSet<u64>, BTreeSet<u64>)> = Mutex::new((BTreeSet::new(), BTreeSet::new()));

    /// A view asked loose memory for `[address, end)`.
    pub(crate) fn asked(address: u64, end: u64) {
        if on() {
            let mut p = PAGES.lock().unwrap_or_else(|e| e.into_inner());
            p.0.extend(address / PAGE as u64..end.div_ceil(PAGE as u64));
        }
    }

    /// Shaders wrote the title page at `page` through the page table.
    pub(crate) fn wrote(page: usize) {
        if on() {
            PAGES.lock().unwrap_or_else(|e| e.into_inner()).1.insert((page / PAGE) as u64);
        }
    }

    /// Logs the loose copies' pages and what of them was used.
    pub(crate) fn log() {
        if !on() {
            return;
        }
        let (mut held, mut copies, mut bytes, mut video) = (BTreeSet::new(), 0u64, 0u64, 0u64);
        for ((start, len), copy) in LOOSE.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            held.extend(start / PAGE as u64..(start + len) / PAGE as u64);
            copies += 1;
            bytes += len;
            if copy.home.is_some() {
                video += len;
            }
        }
        let p = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        let asked = p.0.iter().filter(|q| held.contains(q)).count();
        let wrote = p.1.iter().filter(|q| held.contains(q)).count();
        let either = p.0.union(&p.1).filter(|q| held.contains(q)).count();
        let wrote_only = p.1.iter().filter(|q| held.contains(q) && !p.0.contains(q)).count();
        let mb = |pages: usize| (pages * PAGE) as f64 / 1e6;
        tracing::info!(
            "loose copies (probe): {copies} copies, {:.0} MB ({:.0} MB of distinct pages, {:.0} MB in video memory);              pages views asked {:.0} MB, written through the page table {:.0} MB ({:.0} MB not asked), either {:.0} MB",
            bytes as f64 / 1e6,
            mb(held.len()),
            video as f64 / 1e6,
            mb(asked),
            mb(wrote),
            mb(wrote_only),
            mb(either)
        );
    }
}

/// Diagnostics, for the crash report: the copies that hold title address
/// `at` now (title buffers', loose memory's, in-place ones): whether the
/// GPU could have written there. None where no copy holds it, or another
/// thread holds the copies (a crash on several threads at once).
#[cfg(feature = "diagnostics")]
pub(crate) fn holding(at: u64) -> Option<String> {
    let describe = |s: &Shadow| {
        let kind = match (&s.in_place, s.place) {
            (None, _) => "host copy",
            (Some(_), Some(_)) => "in place on its section",
            (Some(_), None) => "in place by address",
        };
        let gone = if s.is_let_go() { ", let go" } else { "" };
        let vram = if s.home.is_some() { ", in video memory (probe)" } else { "" };
        format!("{kind} of {:#x}+{:#x}{gone}{vram}", s.start, s.len)
    };
    let holds = |s: &Shadow| s.start <= at && at < s.start + s.len;
    let mut out = Vec::new();
    if let Ok(map) = BUFFERS.try_read() {
        for ((start, _), e) in map.range(..=(at, usize::MAX)).rev().take(64) {
            if at < e.end {
                let copy = e.shadow.as_deref().map_or("no copy".to_string(), describe);
                out.push(format!("buffer {start:#x}..{:#x}: {copy}", e.end));
            }
        }
    }
    if let Ok(map) = OPEN.try_lock() {
        out.extend(map.values().filter(|s| holds(s)).map(|s| describe(s)));
    }
    if let Ok(map) = LOOSE.try_lock() {
        out.extend(map.values().filter(|s| holds(s)).map(|s| describe(s)));
    }
    if let Ok(map) = EXACT.try_lock() {
        let live = map.1.values().filter_map(std::sync::Weak::upgrade);
        out.extend(live.filter(|s| holds(s)).map(|s| format!("{} (a single view's)", describe(&s))));
    }
    (!out.is_empty()).then(|| format!("held by: {}", out.join("; ")))
}

/// Diagnostics: each copy holding `[at, at + len)` (as [`holding`] names
/// them) and its first 256 bytes there, so that a probe tells which copy
/// serves what. Maps another thread holds are left out.
#[cfg(feature = "diagnostics")]
pub(crate) fn peek_every(at: u64, len: u64) -> Vec<(String, Vec<u8>)> {
    peek_every_up_to(at, len, 256)
}

/// As [`peek_every`], with all `len` bytes.
#[cfg(feature = "diagnostics")]
pub(crate) fn peek_every_whole(at: u64, len: u64) -> Vec<(String, Vec<u8>)> {
    peek_every_up_to(at, len, len)
}

#[cfg(feature = "diagnostics")]
fn peek_every_up_to(at: u64, len: u64, most: u64) -> Vec<(String, Vec<u8>)> {
    let kind = |s: &Shadow| match (&s.in_place, s.place) {
        (None, _) => "host copy",
        (Some(_), Some(_)) => "in place on its section",
        (Some(_), None) => "in place by address",
    };
    let mut copies: Vec<(String, Arc<Shadow>)> = Vec::new();
    let holds = |s: &Shadow| s.start <= at && at + len <= s.start + s.len;
    if let Ok(map) = BUFFERS.try_read() {
        for ((start, _), e) in map.range(..=(at, usize::MAX)).rev().take(64) {
            if at < e.end
                && let Some(s) = e.shadow.as_ref().filter(|s| holds(s))
            {
                copies.push((format!("buffer {start:#x}'s {}", kind(s)), s.clone()));
            }
        }
    }
    if let Ok(map) = OPEN.try_lock() {
        copies.extend(map.values().filter(|s| holds(s)).map(|s| (kind(s).to_owned(), s.clone())));
    }
    if let Ok(map) = LOOSE.try_lock() {
        copies.extend(map.values().filter(|s| holds(s)).map(|s| (format!("loose {}", kind(s)), s.clone())));
    }
    if let Ok(map) = EXACT.try_lock() {
        let live = map.1.values().filter_map(std::sync::Weak::upgrade);
        copies.extend(live.filter(|s| holds(s)).map(|s| (format!("a single view's {}", kind(&s)), s)));
    }
    copies
        .into_iter()
        .filter_map(|(what, s)| {
            let bytes = s.peek_up_to(at, len, most)?;
            Some((format!("{what} {:#x}+{:#x}", s.start, s.len), bytes))
        })
        .collect()
}

fn loose(address: u64, end: u64, window: u64) -> Option<Arc<Shadow>> {
    #[cfg(feature = "diagnostics")]
    loose_use::asked(address, end);
    let start = address & !(window - 1);
    let len = end.next_multiple_of(window) - start;
    let mut map = LOOSE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(shadow) = map.get(&(start, len)) {
        return Some(shadow.clone());
    }
    if !copy_for_writes(len)
        && let Some(shadow) = in_place(address, end - address)
    {
        // Not in place where a host copy holds the range whole already
        // (see [`holding_whole`]): another window's, or a buffer's.
        let host = |s: &Arc<Shadow>| s.in_place.is_none() && s.start <= address && end <= s.start + s.len;
        let window = map.range(..=(address, u64::MAX)).rev().take(64).find_map(|(_, s)| host(s).then(|| s.clone()));
        // Not waiting for the buffers' lock: [`find_in`] takes this one
        // while holding it.
        let buffer = || {
            BUFFERS.try_read().ok().and_then(|b| {
                b.range(..=(address, usize::MAX))
                    .rev()
                    .take(64)
                    .find_map(|(_, e)| e.shadow.as_ref().filter(|s| host(s)).cloned())
            })
        };
        return Some(window.or_else(buffer).unwrap_or(shadow));
    }
    // Diagnostics: a window over memory used in place already is two
    // memories for the same pages (the page table gives them to the
    // window): the first few logged.
    #[cfg(feature = "diagnostics")]
    {
        use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
        static LINES: AtomicU32 = AtomicU32::new(0);
        let open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        let under: Vec<String> = open
            .values()
            .filter(|s| s.start < start + len && start < s.start + s.len)
            .map(|s| format!("{:#x}+{:#x}", s.start, s.len))
            .collect();
        drop(open);
        if !under.is_empty() && LINES.fetch_add(1, Relaxed) < 16 {
            tracing::warn!(
                window = format_args!("{start:#x}+{len:#x}"),
                asked = format_args!("{address:#x}..{end:#x}"),
                in_place = under.join(", "),
                "a host window over memory used in place (probe)"
            );
        }
    }
    let (buffer, data, upload) = host_copy(len)?;
    crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x}"));
    tracing::debug!(
        start = format_args!("{start:#x}"),
        len,
        "loose memory copied to the host"
    );
    // Whole windows are what [`find`] looks up, whoever made them.
    let missed_pages = !(start.is_multiple_of(WINDOW) && len.is_multiple_of(WINDOW));
    let shadow = Shadow::new(buffer, data, (start, len), missed_pages, None, (true, upload));
    map.insert((start, len), shadow.clone());
    changed(Why::Loose);
    Some(shadow)
}

/// The copy a buffer view of `len` bytes at `address`, whose elements are
/// `element` bytes, reads: the innermost title buffer's ([`find`]), unless
/// the view does not start on an element of that copy. A host view counts
/// its first element from its buffer's start; a console view starts at any
/// address, and the title places structured views at ring positions inside
/// its big GPU heap (the meshlet culling's 456-byte constants, the colour
/// bakes' parameter blocks: refused, their slots read zeros, every meshlet
/// culled). Such a view gets a copy of its own bytes, starting at its
/// address (`true` with it), which lives while a heap slot made from the
/// view or a list holds it.
pub(crate) fn for_view(address: u64, len: u64, element: u64) -> Option<(Arc<Shadow>, bool)> {
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    #[cfg(feature = "diagnostics")]
    let _timed = crate::copystat::OnDrop(move || {
        crate::copystat::part(crate::copystat::PART_FOR_VIEW, started.elapsed().as_nanos() as u64)
    });
    let shadow = find(address, len)?;
    if element == 0 || shadow.offset(address).is_multiple_of(element) {
        if shadow.in_place.is_some() && WRITE_USE.get() {
            use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
            static LINES: AtomicU32 = AtomicU32::new(0);
            if LINES.fetch_add(1, Relaxed) < 32 {
                tracing::info!(address = format_args!("{address:#x}"), len, "a view for shaders' writes left in place (probe)");
            }
        }
        return Some((shadow, false));
    }
    #[cfg(feature = "diagnostics")]
    VIEWS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // For shaders' writes: a copy of its own in video memory where
    // [`copy_for_writes`] takes it, not the pools' memory in place.
    let own = copy_for_writes(len.next_multiple_of(256));
    if !own && let Some(shadow) = in_place_on_element(address, len, element) {
        return Some((shadow, true));
    }
    exact(address, len, own).map(|s| (s, true))
}

#[cfg(test)]
#[test]
fn a_page_a_whole_number_of_elements_below_is_found_where_one_is() {
    const PAGE: u64 = 1 << 16;
    let at = 0x1234_0000u64;
    assert_eq!(element_page(at + 0x30010, 24, PAGE), Some(at + 0x10000));
    assert_eq!(element_page(at + 0x30000 + 48, 24, PAGE), Some(at + 0x30000));
    // 12 off an 8-byte common divisor: no page lies so.
    assert_eq!(element_page(at + 0x3000c, 24, PAGE), None);
    assert_eq!(element_page(at + 0x30004, 0, PAGE), None);
    // Never below address 0.
    assert_eq!(element_page(0x10, 24, PAGE), None);
    for (address, element) in [(at + 0x30010, 24), (at + 0x7_7770, 48), (at + 0x5_0008, 12), (at + 0x5_0040, 456)] {
        let start = element_page(address, element, PAGE).expect("a page");
        assert!(start.is_multiple_of(PAGE) && start <= address && (address - start).is_multiple_of(element));
    }
}

/// [`in_place_on_element`] asked over pool memory, found no page, failed to
/// open (diagnostics); and the (element, address mod 64) of those with no
/// page.
#[cfg(feature = "diagnostics")]
static ON_ELEMENT_ASKS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
#[cfg(feature = "diagnostics")]
static ON_ELEMENT_ELEMENTS: Mutex<BTreeMap<(u64, u64), u64>> = Mutex::new(BTreeMap::new());

/// In-place copies that start where a view's elements fall, by start
/// ([`in_place_on_element`]).
static ON_ELEMENT: Mutex<BTreeMap<u64, Arc<Shadow>>> = Mutex::new(BTreeMap::new());

/// Memory the card driver's pools show, for a view of `len` bytes at
/// `address` off its copy's elements: an in-place copy from a 64 KiB page
/// at or below `address` a whole number of `element`s before it, so the
/// view reads the title's memory where it lies instead of a copy of its
/// own refreshed every frame. None where no page lies so (an address off
/// the common divisor of the element and the page) or the pools do not
/// show the whole range.
fn in_place_on_element(address: u64, len: u64, element: u64) -> Option<Arc<Shadow>> {
    const PAGE: u64 = 1 << 16;
    if !crate::um::holds(address as usize) {
        return None;
    }
    #[cfg(feature = "diagnostics")]
    ON_ELEMENT_ASKS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let Some(start) = element_page(address, element, PAGE) else {
        #[cfg(feature = "diagnostics")]
        {
            ON_ELEMENT_ASKS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            ON_ELEMENT_ELEMENTS.lock().unwrap_or_else(|e| e.into_inner()).entry((element, address % 64)).and_modify(|n| *n += 1).or_insert(1);
        }
        return None;
    };
    let end = address.checked_add(len.max(1))?;
    let mut map = ON_ELEMENT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(shadow) = map.get(&start)
        && end <= start + shadow.len
    {
        return Some(shadow.clone());
    }
    let Some(opened) = crate::inplace::open(start, end - start) else {
        #[cfg(feature = "diagnostics")]
        ON_ELEMENT_ASKS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return None;
    };
    let shadow = Shadow::opened(opened);
    if shadow.start != start {
        return None;
    }
    map.insert(start, shadow.clone());
    Some(shadow)
}

/// The highest multiple of `page` at or below `address` that lies a whole
/// number of `element`s before it, if any.
fn element_page(address: u64, element: u64, page: u64) -> Option<u64> {
    if element == 0 {
        return None;
    }
    let (mut a, mut b) = (element, page);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    if !address.is_multiple_of(a) {
        return None;
    }
    // Pages below `address` step its distance by `page` modulo `element`:
    // `element / a` steps cover every residue there is.
    let first = address - address % page;
    (0..element / a)
        .map_while(|i| first.checked_sub(i * page))
        .find(|start| (address - start).is_multiple_of(element))
}

/// Asks for, and copies made of, views off their copy's elements, the
/// copies' bytes and the largest (diagnostics).
#[cfg(feature = "diagnostics")]
static VIEWS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Logs [`VIEWS`] per frame over `frames`.
#[cfg(feature = "diagnostics")]
pub(crate) fn log_views(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    let [asks, made, bytes, largest] = [0, 1, 2, 3].map(|i| VIEWS[i].swap(0, Relaxed));
    let live = EXACT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .1
        .values()
        .filter(|w| w.strong_count() > 0)
        .count();
    let [pool, no_page, failed] = [0, 1, 2].map(|i| ON_ELEMENT_ASKS[i].swap(0, Relaxed));
    let mut kinds: Vec<((u64, u64), u64)> = std::mem::take(&mut *ON_ELEMENT_ELEMENTS.lock().unwrap_or_else(|e| e.into_inner())).into_iter().collect();
    kinds.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
    let kinds: Vec<String> = kinds.iter().take(6).map(|((e, m), n)| format!("{e} at {m} mod 64: {:.0}", *n as f64 / frames)).collect();
    if pool > 0 {
        tracing::info!(
            "  of them in pool memory: {:.0}/frame, {:.0} with no page on an element ({}), {:.0} not opened",
            pool as f64 / frames,
            no_page as f64 / frames,
            kinds.join(", "),
            failed as f64 / frames
        );
    }
    if asks > 0 {
        tracing::info!(
            "buffer views off their copy's elements: {:.0} asked for/frame, {:.0} copies made/frame ({:.1} KB), largest {largest} bytes, {live} live",
            asks as f64 / frames,
            made as f64 / frames,
            bytes as f64 / frames / 1e3
        );
    }
}

/// The (start, length) of the copy a root view at `address` reads, where
/// that is not the copy at `copy` covering `own` (start, length): what
/// [`find`] of one byte there picks, nothing made.
#[cfg(feature = "diagnostics")]
fn root_copy_elsewhere(copy: *const Shadow, own: (u64, u64), address: u64) -> Option<(u64, u64)> {
    let map = buffers_read();
    let buffer = map
        .range(..=(address, usize::MAX))
        .rev()
        .take(64)
        .find(|(_, e)| e.end > address);
    if let Some((&(start, _), e)) = buffer {
        let same = e.shadow.as_ref().is_some_and(|s| std::ptr::eq(Arc::as_ptr(s), copy));
        return (!same).then_some((start, e.end - start));
    }
    drop(map);
    let start = address & !(WINDOW - 1);
    let window = (start, (address + 1).next_multiple_of(WINDOW) - start);
    (own != window).then_some(window)
}

/// Write-backs into title memory, and those among them through a copy a
/// root view of the same bytes would not read.
#[cfg(feature = "diagnostics")]
static WRITE_BACKS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Counts shaders' bytes at `address` going back to title memory through
/// `copy`. Through another copy than a root view's, such a view reads the
/// older bytes until a later submission. Both counts are logged as either
/// reaches a power of two, so a run's log also shows that there were none.
// shortcut: judged at the first byte written back; a range spanning several
// buffers is not split.
#[cfg(feature = "diagnostics")]
fn note_write_back(copy: &Shadow, address: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let all = WRITE_BACKS[0].fetch_add(1, Relaxed) + 1;
    match root_copy_elsewhere(copy, (copy.start, copy.len), address) {
        Some((start, len)) => {
            let other = WRITE_BACKS[1].fetch_add(1, Relaxed) + 1;
            if other.is_power_of_two() {
                tracing::info!(
                    other,
                    all,
                    at = format_args!("{address:#x}"),
                    through = format_args!("{:#x}+{:#x}", copy.start, copy.len),
                    root_view_copy = format_args!("{start:#x}+{len:#x}"),
                    "shader write-back through a copy a root view there does not read"
                );
            }
        }
        None => {
            if all.is_power_of_two() {
                let other = WRITE_BACKS[1].load(Relaxed);
                tracing::info!(other, all, "shader write-backs so far");
            }
        }
    }
}

/// Copies of single views' bytes ([`for_view`]), by (start, length), held
/// by the heap slots made from them and the lists that use them: a copy is
/// found again for as long as a slot shows it, so draws refresh the copy
/// the GPU reads (a capped cache dropped copies slots still showed, and a
/// new copy of the same bytes took the refreshes). With the size the map
/// is next pruned of dead entries at.
#[allow(clippy::type_complexity)]
static EXACT: Mutex<(usize, BTreeMap<(u64, u64), std::sync::Weak<Shadow>>)> = Mutex::new((0, BTreeMap::new()));

/// `video`: made for shaders' writes, in video memory where it fits
/// ([`copy_for_writes`]), not on a block of a view-copy heap.
fn exact(address: u64, len: u64, video: bool) -> Option<Arc<Shadow>> {
    let mut guard = EXACT.lock().unwrap_or_else(|e| e.into_inner());
    let (prune_at, map) = &mut *guard;
    if let Some(shadow) = map.get(&(address, len)).and_then(std::sync::Weak::upgrade) {
        return Some(shadow);
    }
    // Ring positions change every frame: entries die by the hundred.
    if map.len() >= *prune_at {
        map.retain(|_, w| w.strong_count() > 0);
        *prune_at = (2 * map.len()).max(1024);
    }
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // Placed on a block of a view-copy heap: a buffer of its own cost 0.15
    // ms (0.56 in the world), ~58 per world frame (GTX 1070, run pcost-1).
    let placed = (len <= BLOCK && !video).then(placed_buffer).flatten();
    #[cfg(feature = "diagnostics")]
    crate::copystat::part(crate::copystat::PART_EXACT_PLACE, started.elapsed().as_nanos() as u64);
    let (buffer, data, block) = match placed {
        Some((buffer, data, block)) => {
            // Zeros where an older copy's bytes are, up to what views reach
            // ([`Shadow::host_len`]), as in a buffer of its own: views read
            // them before a refresh, and past its length.
            // SAFETY: the mapped block holds `BLOCK` bytes.
            unsafe { std::ptr::write_bytes(data, 0, len.next_multiple_of(256) as usize) };
            (buffer, data, Some(block))
        }
        None => {
            let (buffer, data) = host()?.shared_buffer(len.next_multiple_of(256))?;
            (buffer, data, None)
        }
    };
    crate::host::name(&buffer, || format!("title view {address:#x}+{len:#x}"));
    // A new copy takes every page (or the whole of untracked memory) at
    // its first refresh.
    #[cfg(feature = "diagnostics")]
    let making = std::time::Instant::now();
    let shadow = Shadow::new(buffer, data, (address, len), false, block, (video, false));
    #[cfg(feature = "diagnostics")]
    crate::copystat::part(crate::copystat::PART_EXACT_NEW, making.elapsed().as_nanos() as u64);
    map.insert((address, len), Arc::downgrade(&shadow));
    #[cfg(feature = "diagnostics")]
    {
        use std::sync::atomic::Ordering::Relaxed;
        crate::copystat::part(crate::copystat::PART_EXACT_N, 1);
        crate::copystat::part(crate::copystat::PART_EXACT, started.elapsed().as_nanos() as u64);
        VIEWS[1].fetch_add(1, Relaxed);
        VIEWS[2].fetch_add(len, Relaxed);
        VIEWS[3].fetch_max(len, Relaxed);
    }
    Some(shadow)
}

/// A view-copy heap's block: the host places a buffer on 64 KiB. Copies of
/// single views are at most 32 KiB in the world (runs pcost-1, -2).
const BLOCK: u64 = 64 << 10;
/// Blocks per view-copy heap (32 MiB, made in a few ms).
const HEAP_BLOCKS: u64 = 512;

/// A block: its heap (index) and its place there (in blocks).
type Block = (usize, u64);

/// Heaps that copies of single views ([`exact`]) are placed on, and their
/// blocks: free, and given back since the last submission ran (`cooling`:
/// one running may still read a dead copy through a descriptor written
/// before the title rewrote its slot).
/// shortcut: heaps are never freed; the world peaks at ~3,300 live copies
/// (~210 MB of blocks).
struct Blocks<H> {
    heaps: Vec<H>,
    free: Vec<Block>,
    cooling: Vec<Block>,
}

impl<H> Blocks<H> {
    const fn new() -> Self {
        Self {
            heaps: Vec::new(),
            free: Vec::new(),
            cooling: Vec::new(),
        }
    }

    /// A free block, from a new heap (`grow`) if none is.
    fn take(&mut self, grow: impl FnOnce() -> Option<H>) -> Option<Block> {
        if let Some(block) = self.free.pop() {
            return Some(block);
        }
        let heap = self.heaps.len();
        self.heaps.push(grow()?);
        self.free.extend((1..HEAP_BLOCKS).rev().map(|b| (heap, b)));
        Some((heap, 0))
    }

    fn put(&mut self, block: Block) {
        self.cooling.push(block);
    }

    /// A submission has run and none runs: the blocks given back are free.
    fn cooled(&mut self) {
        self.free.append(&mut self.cooling);
    }
}

static BLOCKS: Mutex<Blocks<ID3D12Heap>> = Mutex::new(Blocks::new());

fn blocks() -> std::sync::MutexGuard<'static, Blocks<ID3D12Heap>> {
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// After a submission has run, with none running (`host::release_retired`):
/// blocks of copies that died before are free for new copies.
pub(crate) fn blocks_cooled() {
    blocks().cooled();
}

/// The host refused a view-copy heap or a buffer placed on one: copies of
/// views get buffers of their own from then on, without asking again (a
/// 32 MiB heap per copy, under the blocks' lock).
static NOT_PLACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The host refused to place a view copy (see [`NOT_PLACED`]).
fn not_placed(error: Option<windows::core::Error>, what: &str) {
    if !NOT_PLACED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(error = ?error, "{what}: copies of views get buffers of their own");
    }
}

/// A mapped buffer of [`BLOCK`] bytes, which shaders may write, placed on a
/// free block of a view-copy heap (CPU memory, as
/// [`crate::host::Host::shared_buffer`]); none if the host refuses (and
/// from then on).
fn placed_buffer() -> Option<(ID3D12Resource, *mut u8, Block)> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    if NOT_PLACED.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let device = &host()?.device;
    let properties = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    };
    let mut blocks = blocks();
    let block = blocks.take(|| {
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: HEAP_BLOCKS * BLOCK,
            Properties: properties,
            Alignment: 0,
            // Resource heap tier 1 takes buffers only in such heaps.
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap = None;
        // SAFETY: plain creation.
        let made = crate::ledger::probe(|| unsafe { device.CreateHeap(&desc, &mut heap) });
        #[cfg(test)]
        let made = if tests::REFUSE_HEAP.load(std::sync::atomic::Ordering::Relaxed) {
            heap = None;
            Err(windows::core::Error::empty())
        } else {
            made
        };
        match made {
            Ok(()) => heap,
            Err(e) => {
                not_placed(Some(e), "no view-copy heap");
                None
            }
        }
    })?;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: BLOCK,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    let mut data = std::ptr::null_mut();
    // SAFETY: a block of a live heap, which no live copy uses; mapping a
    // buffer of CPU memory.
    let made = unsafe {
        device
            .CreatePlacedResource(&blocks.heaps[block.0], block.1 * BLOCK, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer)
            .and_then(|()| {
                let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                b.Map(0, None, Some(&mut data))
            })
    };
    #[cfg(test)]
    let made = if tests::REFUSE_PLACEMENT.load(std::sync::atomic::Ordering::Relaxed) {
        Err(windows::core::Error::empty())
    } else {
        made
    };
    match (made, buffer) {
        (Ok(()), Some(buffer)) => Some((buffer, data.cast(), block)),
        (made, _) => {
            not_placed(made.err(), "view copy not placed");
            blocks.free.push(block);
            None
        }
    }
}

/// Every host copy of title memory made so far (buffers and windows).
pub(crate) fn all() -> Vec<Arc<Shadow>> {
    let mut all: Vec<Arc<Shadow>> = buffers_read().values().filter_map(|e| e.shadow.clone()).collect();
    all.extend(LOOSE.lock().unwrap_or_else(|e| e.into_inner()).values().cloned());
    all
}

/// The copies page tables name (`crate::memory`): [`all`], and the section
/// views the GPU uses in place, which hold loose memory as well as title
/// buffers (memory in a view outside any buffer the title used is reached
/// only through them). No copy the runtime let go: a buffer's entry may
/// take one a lookup found just before [`let_go`] cleared the entries.
/// The loose windows' copies, by pointer ([`crate::memory::Kind`]).
pub(crate) fn loose_windows() -> std::collections::HashSet<usize> {
    LOOSE.lock().unwrap_or_else(|e| e.into_inner()).values().map(|s| Arc::as_ptr(s) as usize).collect()
}

pub(crate) fn for_tables() -> Vec<Arc<Shadow>> {
    let mut out = all();
    let named: std::collections::HashSet<usize> = out.iter().map(|s| Arc::as_ptr(s) as usize).collect();
    out.extend(
        OPEN.lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|s| !named.contains(&(Arc::as_ptr(s) as usize)))
            .cloned(),
    );
    out.retain(|s| !s.is_let_go());
    out
}

/// For the memory census (diagnostics): where buffer copies (not view
/// copies) are mapped, as (CPU address, bytes); and the view-copy heaps
/// made, with their blocks free and cooling.
#[cfg(feature = "diagnostics")]
pub(crate) fn census() -> (Vec<(usize, usize)>, [usize; 3]) {
    let mapped = all()
        .iter()
        .filter(|s| s.in_place.is_none() && s.block.is_none())
        .map(|s| (s.data as usize, s.host_len() as usize))
        .collect();
    let b = blocks();
    (mapped, [b.heaps.len(), b.free.len(), b.cooling.len()])
}

/// For device-removed reports: the copy of title memory whose host range
/// starts closest below host GPU address `va`, and where `va` is in it.
pub(crate) fn near(va: u64) -> String {
    let mut all: Vec<(u64, u64, u64)> = buffers_read()
        .values()
        .filter_map(|e| e.shadow.as_deref().map(|s| (s.gpu, s.start, s.len)))
        .collect();
    all.extend(
        LOOSE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|s| (s.gpu, s.start, s.len)),
    );
    let below = all.iter().filter(|c| c.0 <= va).max();
    let above = all.iter().filter(|c| c.0 > va).min();
    let mut text = match below {
        Some(&(gpu, start, len)) => format!(
            "; the nearest title memory copy below it: {start:#x}+{len:#x} at host {gpu:#x}, offset {:#x}",
            va - gpu
        ),
        None => "; no title memory copy below it".into(),
    };
    if let Some(&(gpu, start, len)) = above {
        text.push_str(&format!(
            "; the nearest above: {start:#x}+{len:#x} at host {gpu:#x} ({} copies in all)",
            all.len()
        ));
    }
    text
}

/// Writes `now` into title memory at `at`, where `was` is what was read
/// there: only the dwords that differ. The title's threads may write the
/// rest meanwhile (with `VICTORY_ASYNC` they run while copy-back does), and
/// a whole piece written back undid their writes: CPU objects sharing a
/// page with what shaders wrote took old bytes again (a pointer to freed
/// memory, `docs/TODO/title-read-minus-one.md`). A page it cannot write
/// (unmapped since): 4 KiB at a time, the others still go. Without safe
/// copies (`VICTORY_SAFE_COPY=0`), all of it through the kernel, as before.
fn put_changed_into_title(at: usize, was: &[u8], now: &[u8]) {
    let n = was.len().min(now.len());
    if !crate::safecopy::on() {
        crate::host::write_mapped(at as *mut u8, now.as_ptr(), n);
        return;
    }
    let put = |a: usize, b: usize| {
        // SAFETY: title memory; a page that faults fails the put.
        unsafe { crate::safecopy::put_changed((at + a) as *mut u8, &was[a..b], &now[a..b]) }
    };
    if !put(0, n) {
        let mut a = 0;
        while a < n {
            let b = ((at + a) / 4096 * 4096 + 4096 - at).min(n);
            put(a, b);
            a = b;
        }
    }
}

/// One piece after a submission: `host` is the copy now, `old` what it held
/// before, `title` title memory now. Makes `host` title memory with the
/// bytes the GPU changed (`host != old`) put in where the title has not
/// changed them too; `title` stays as read, for [`put_changed_into_title`].
/// Whether that differs from `title`.
fn merge_gpu(title: &[u8], host: &mut [u8], old: &[u8]) -> bool {
    // By 8 bytes, without branches: a byte the GPU changed (`host` differs
    // from `old`) takes the copy's, the others keep the title's, as
    // [`merge_bytes`] does byte by byte. The GPU writes whole runs, so most
    // words of a piece it wrote differ, and a branch per byte there cost
    // ~20-60 ms a frame of copy-back (`docs/TODO/card-keeps-writes.md`).
    let mut changed = 0u64;
    let words = title.len() / 8 * 8;
    let (tw, tr) = title.split_at(words);
    let (hw, hr) = host.split_at_mut(words);
    let (ow, or) = old.split_at(words);
    let (tw, hw, ow) = (tw.as_chunks::<8>().0, hw.as_chunks_mut::<8>().0, ow.as_chunks::<8>().0);
    for ((t, h), o) in tw.iter().zip(hw.iter_mut()).zip(ow.iter()) {
        let (tv, hv, ov) = (u64::from_ne_bytes(*t), u64::from_ne_bytes(*h), u64::from_ne_bytes(*o));
        let gpu = nonzero_bytes(hv ^ ov);
        let merged = (hv & gpu) | (tv & !gpu);
        changed |= merged ^ tv;
        *h = merged.to_ne_bytes();
    }
    merge_bytes(tr, hr, or) || changed != 0
}

/// 0xff in each byte of `x` that is not zero, 0 in the others.
fn nonzero_bytes(x: u64) -> u64 {
    const LOW: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    // The top bit of each byte: set by its own top bit, or by a carry from
    // its low seven bits (which cannot cross into the next byte).
    let top = (((x & LOW) + LOW) | x) & !LOW;
    (top >> 7) * 0xff
}

fn merge_bytes(title: &[u8], host: &mut [u8], old: &[u8]) -> bool {
    let mut changed = false;
    for ((t, h), o) in title.iter().zip(host.iter_mut()).zip(old.iter()) {
        if *h != *o && *t != *h {
            changed = true;
        } else {
            *h = *t;
        }
    }
    changed
}

/// The per-byte version, for comparison in tests.
#[cfg(test)]
fn merge_gpu_bytes(title: &[u8], host: &mut [u8], old: &[u8]) -> bool {
    merge_bytes(title, host, old)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn lazy_back_modes() {
        assert_eq!(lazy_back_from(None), LazyBack::Off);
        assert_eq!(lazy_back_from(Some("0")), LazyBack::Off);
        assert_eq!(lazy_back_from(Some(" 1")), LazyBack::On);
        assert_eq!(lazy_back_from(Some("probe")), LazyBack::Probe);
    }
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    /// The host refuses view-copy heaps, placed buffers (as if).
    pub(super) static REFUSE_HEAP: AtomicBool = AtomicBool::new(false);
    pub(super) static REFUSE_PLACEMENT: AtomicBool = AtomicBool::new(false);
    /// Tests that refuse placing view copies, and those that need it, one
    /// at a time.
    pub(crate) static PLACING: Mutex<()> = Mutex::new(());

    /// A host that refuses a view-copy heap or a buffer placed on one: the
    /// copy gets a buffer of its own, which its views reach as before, and
    /// the host is not asked again (a 32 MiB heap per copy, under a lock).
    #[test]
    fn refused_view_copy_heaps_and_placements_fall_back_to_buffers() {
        let _placing = PLACING.lock().unwrap_or_else(|e| e.into_inner());
        // A submission elsewhere cools freed blocks into `free` and copies
        // every registered buffer (`copy_every_buffer`): either would hand
        // the copies below a block, so they run before or after, never
        // beside this test.
        let _tables = crate::memory::tests::tables();
        let p = crate::watch::tests::pool(3);
        register(p, p as u64, 3 * PAGE as u64);
        if host().is_none() {
            unregister(p, p as u64);
            eprintln!("skipped: no host GPU");
            return;
        }
        let copy_at = |k: u64| for_view(p as u64 + 4 + 16 * k, 4000, 16).unwrap();
        for (refuse, k) in [(&REFUSE_PLACEMENT, 0), (&REFUSE_HEAP, 1)] {
            // No free block: a heap is asked for.
            let free = std::mem::take(&mut blocks().free);
            refuse.store(true, Relaxed);
            let (copy, own) = copy_at(k);
            refuse.store(false, Relaxed);
            blocks().free.extend(free);
            assert!(
                own && copy.block.is_none(),
                "a buffer of its own: own {own}, a block {}",
                copy.block.is_some()
            );
            assert!(NOT_PLACED.load(Relaxed), "the refusal is kept");
            assert_eq!(copy.host_len(), 4000u64.next_multiple_of(256));
            let start = p + 4 + 16 * k as usize;
            assert!(copy.update(start, 4000) > 0);
            // SAFETY: words of our pool.
            let title = (0..4).map(|w| unsafe { ((start + 4 * w) as *const u32).read_unaligned() });
            assert_eq!(copy.read_host(start as u64, 4), title.collect::<Vec<_>>());
            let (again, _) = copy_at(k + 2);
            assert!(again.block.is_none(), "not asked again, blocks free or not");
            NOT_PLACED.store(false, Relaxed);
        }
        unregister(p, p as u64);
    }

    /// A dump of a buffer shaders wrote reads the host copy, bytes included
    /// that title memory does not hold yet; a range outside the copy is
    /// refused.
    #[test]
    #[cfg(feature = "diagnostics")]
    fn read_copy_returns_the_hosts_bytes_inside_the_copy() {
        let _placing = PLACING.lock().unwrap_or_else(|e| e.into_inner());
        let p = crate::watch::tests::pool(3);
        register(p, p as u64, 3 * PAGE as u64);
        if host().is_none() {
            unregister(p, p as u64);
            eprintln!("skipped: no host GPU");
            return;
        }
        let (copy, _) = for_view(p as u64 + 4, 4000, 16).unwrap();
        let start = p + 4;
        assert!(copy.update(start, 4000) > 0);
        let mut out = [0u8; 16];
        assert!(copy.read_copy(start as u64, &mut out));
        let host: Vec<u8> = copy.read_host(start as u64, 4).iter().flat_map(|w| w.to_le_bytes()).collect();
        assert_eq!(out.to_vec(), host);
        assert!(!copy.read_copy(start as u64 - 8, &mut out), "before the copy");
        assert!(!copy.read_copy(start as u64 + 4000, &mut out), "past the copy");
        unregister(p, p as u64);
    }

    /// A dead view copy's block is free again only once a submission has
    /// run (one running may still read it); heaps are made as blocks run
    /// out.
    #[test]
    fn view_copy_blocks_wait_for_a_submission() {
        let mut blocks = Blocks::new();
        let mut grown = 0;
        let mut grow = || {
            grown += 1;
            Some(())
        };
        let first = blocks.take(&mut grow).unwrap();
        assert_eq!(first, (0, 0));
        blocks.put(first);
        let taken: Vec<Block> = (1..HEAP_BLOCKS).map(|_| blocks.take(&mut grow).unwrap()).collect();
        assert!(!taken.contains(&first), "cooling: a submission may read it");
        assert_eq!(blocks.take(&mut grow), Some((1, 0)), "a second heap");
        assert_eq!(grown, 2);
        blocks.cooled();
        assert_eq!(blocks.free.last(), Some(&first));
        assert_eq!(blocks.take(|| None), Some(first));
        let mut none = Blocks::<()>::new();
        assert_eq!(none.take(|| None), None, "no heap: none");
    }

    /// Ring positions change every world frame: copies of views off their
    /// buffer's elements are placed on heap blocks (a buffer of their own
    /// cost 0.56 ms, ~58 per frame), one over a block a dead copy used
    /// reads zeros as far as its views reach (its length rounded up to 256)
    /// and all of its own bytes after its first refresh; longer ones still
    /// get a buffer of their own.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_view_copy_of_its_own_is_not_a_root_views() {
        let _placing = PLACING.lock().unwrap_or_else(|e| e.into_inner());
        let p = crate::watch::tests::pool(3);
        register(p, p as u64, 3 * PAGE as u64);
        let Some((own, true)) = for_view(p as u64 + 4, 4000, 16) else {
            unregister(p, p as u64);
            eprintln!("skipped: no host GPU");
            return;
        };
        let whole = find(p as u64 + 4, 1).unwrap();
        let elsewhere = |copy: &Arc<Shadow>| root_copy_elsewhere(Arc::as_ptr(copy), (copy.start, copy.len), p as u64 + 4);
        assert_eq!(elsewhere(&whole), None);
        assert_eq!(elsewhere(&own), Some((p as u64, 3 * PAGE as u64)));
        unregister(p, p as u64);
    }

    #[test]
    fn view_copies_are_placed_on_heap_blocks() {
        let _placing = PLACING.lock().unwrap_or_else(|e| e.into_inner());
        let p = crate::watch::tests::pool(3);
        let size = 3 * PAGE;
        register(p, p as u64, size as u64);
        let Some((first, true)) = for_view(p as u64 + 4, 4000, 16) else {
            unregister(p, p as u64);
            eprintln!("skipped: no host GPU");
            return;
        };
        let block = first.block.expect("placed on a block");
        let words = |at: u64| -> Vec<u32> {
            // SAFETY: words of our pool.
            (0..4).map(|k| unsafe { ((at + 4 * k) as *const u32).read_unaligned() }).collect()
        };
        // SAFETY: bytes of our pool.
        unsafe { std::ptr::write_bytes(p as *mut u8, 0x11, size) };
        first.update(p + 4, 4000);
        drop(first);
        crate::host::release_retired();
        // SAFETY: a word of our pool.
        unsafe { ((p + 8) as *mut u32).write(0x2233_4455) };
        // Until one lands on the dead copy's block (other tests take blocks).
        let mut copies = Vec::new();
        let second = (0..HEAP_BLOCKS)
            .find_map(|k| {
                let (copy, own) = for_view(p as u64 + 8 + 16 * k, 3000, 16).unwrap();
                assert!(own);
                let hit = copy.block == Some(block);
                copies.push(copy.clone());
                hit.then_some(copy)
            })
            .expect("the dead copy's block is reused");
        assert_eq!(second.host_len(), 3072, "not the block's 64 KiB");
        // SAFETY: the mapped block's first bytes.
        let reach = unsafe { std::slice::from_raw_parts(second.data, 3072) };
        assert!(reach.iter().all(|&b| b == 0), "zeros, not the dead copy's bytes");
        assert!(second.update(p + 8, 3000) > 0, "its first refresh copies");
        assert_eq!(second.read_host(p as u64 + 8, 4), words(p as u64 + 8));
        let (long, own) = for_view(p as u64 + 4, BLOCK + 4096, 16).unwrap();
        assert!(own && long.block.is_none(), "longer than a block: a buffer of its own");
        drop((copies, second, long));
        unregister(p, p as u64);
    }

    /// The title writes a constant under a range an earlier list of the
    /// submission declared as written by shaders: the refresh before the
    /// submission runs still brings it to the copy, a shader's write still
    /// goes back, and a title write made after the refresh is not undone.
    #[test]
    fn title_writes_under_a_busy_range_are_copied() {
        // Other tests' submissions start epochs: these ranges are one
        // submission's.
        let _tables = crate::memory::tests::tables();
        let p = crate::watch::tests::pool(2);
        let len = 2 * PAGE;
        register(p, p as u64, len as u64);
        let Some(copy) = find(p as u64, len as u64) else {
            unregister(p, p as u64);
            return; // no host GPU here
        };
        let title = |at: usize| (p + at) as *mut u8;
        let host = |at: usize| copy.read_host((p + at) as u64 & !3, 1)[0].to_le_bytes()[at % 4];
        copy.update(p, len);
        // An earlier list declares all of it as written by shaders.
        copy.writing(p, len, false);
        // SAFETY: (all title reads and writes below) bytes of our pool.
        unsafe { title(PAGE + 20).write_volatile(0x55) };
        assert!(copy.update(p + PAGE + 16, 16) > 0, "the title's write is copied");
        assert_eq!(host(PAGE + 20), 0x55, "the title's constant reaches the copy");
        // The shaders run: one byte written. The title writes meanwhile.
        copy.write_host((p + 10) as u64, &[0xaa]);
        // SAFETY: a byte of our pool.
        unsafe { title(PAGE + 20).write_volatile(0x66) };
        copy.copy_back(p, len);
        // SAFETY: bytes of our pool.
        unsafe {
            assert_eq!(title(10).read_volatile(), 0xaa, "the shader's write goes back");
            assert_eq!(title(PAGE + 20).read_volatile(), 0x66, "the title's later write stays");
        }
        unregister(p, p as u64);
    }

    /// Prepared while a submission that writes the copy's second page runs
    /// (`crate::overlap`): a refresh of the first page goes on without
    /// waiting, the running one's declared range does not hold it back, and
    /// title bytes over its page wait for it first.
    #[test]
    fn an_early_refresh_waits_only_over_the_running_submissions_pages() {
        use std::sync::atomic::Ordering::Relaxed;
        let _tables = crate::memory::tests::tables();
        let p = crate::watch::tests::pool(3);
        let len = 3 * PAGE;
        register(p, p as u64, len as u64);
        let Some(copy) = find(p as u64, len as u64) else {
            unregister(p, p as u64);
            return; // no host GPU here
        };
        let title = |at: usize| (p + at) as *mut u8;
        let host = |at: usize| copy.read_host((p + at) as u64 & !3, 1)[0].to_le_bytes()[at % 4];
        copy.update(p, len);
        // The running submission declared a range of the second page.
        let (from, to) = (p + PAGE + 8, p + PAGE + 24);
        copy.writing(from, to - from, false);
        let writes = crate::overlap::Writes::new(
            [(Arc::as_ptr(&copy) as usize, from, to)].into_iter(),
            std::iter::empty(),
            std::iter::empty(),
            std::iter::empty(),
            None,
            |_| Vec::new(),
        );
        crate::overlap::running(Some(Arc::new(writes)));
        crate::overlap::tests::ON.store(true, Relaxed);
        assert!(crate::overlap::begin(true, &[]));
        // SAFETY: bytes of our pool.
        unsafe {
            title(4).write_volatile(0x11);
            title(PAGE + 40).write_volatile(0x22);
        }
        assert!(copy.update(p, PAGE) > 0, "the first page is copied");
        assert!(crate::overlap::early(), "without waiting");
        assert_eq!(host(4), 0x11);
        assert!(copy.update(p + PAGE, PAGE) > 0, "the second page is copied");
        assert!(!crate::overlap::early(), "after waiting");
        assert_eq!(host(PAGE + 40), 0x22);
        crate::overlap::tests::ON.store(false, Relaxed);
        crate::overlap::running(None);
        copy.copy_back(from, to - from);
        unregister(p, p as u64);
    }

    /// Prepared while a submission that writes the copy's second page runs
    /// (`crate::overlap`): a snapshot of the first page of the same copy
    /// goes on without waiting, and each submission's copy-back compares
    /// against its own snapshot and ends only its own.
    #[test]
    fn an_early_snapshot_of_the_same_copy_waits_only_over_the_running_submissions_pages() {
        use std::sync::atomic::Ordering::Relaxed;
        let _tables = crate::memory::tests::tables();
        let p = crate::watch::tests::pool(3);
        let len = 3 * PAGE;
        // SAFETY: our pool.
        unsafe { std::ptr::write_bytes(p as *mut u8, 0x5A, len) };
        register(p, p as u64, len as u64);
        let Some(copy) = find(p as u64, len as u64) else {
            unregister(p, p as u64);
            return; // no host GPU here
        };
        copy.update(p, len);
        let bytes = |s: &Shadow| {
            let before = s.before.lock().unwrap();
            before.iter().flat_map(|(_, s)| s.0.iter()).map(|(_, b)| b.len()).sum::<usize>()
        };
        // The running submission declared a range of the second page.
        crate::overlap::next_epoch();
        let (from, to) = (p + PAGE + 8, p + PAGE + 24);
        copy.writing(from, to - from, false);
        let writes = crate::overlap::Writes::new(
            [(Arc::as_ptr(&copy) as usize, from, to)].into_iter(),
            std::iter::empty(),
            std::iter::empty(),
            std::iter::empty(),
            None,
            |_| Vec::new(),
        );
        crate::overlap::running(Some(Arc::new(writes)));
        crate::overlap::tests::ON.store(true, Relaxed);
        crate::overlap::next_epoch();
        assert!(crate::overlap::begin(true, &[]));
        // The next one snapshots a range of the first page.
        let (a, b) = (p + 8, p + 24);
        crate::overlap::snapshot(a, b);
        copy.writing(a, b - a, false);
        assert!(crate::overlap::early(), "without waiting");
        assert_eq!(bytes(&copy), 32, "both snapshots");
        // Each one's shaders write its range.
        copy.write_host((p + PAGE + 12) as u64, &[1]);
        // SAFETY: bytes of our pool.
        let title = |at: usize| unsafe { ((p + at) as *const u8).read_volatile() };
        assert_eq!(copy.copy_back(from, to - from), 16, "the running one's range");
        assert_eq!(title(PAGE + 12), 1);
        assert_eq!(bytes(&copy), 16, "the next one's snapshot stays");
        crate::overlap::landed();
        copy.write_host((p + 12) as u64, &[2]);
        assert_eq!(copy.copy_back(a, b - a), 16, "the next one's range");
        assert_eq!([title(12), title(13), title(PAGE + 13)], [2, 0x5A, 0x5A]);
        assert_eq!(bytes(&copy), 0, "nothing kept");
        crate::overlap::tests::ON.store(false, Relaxed);
        crate::overlap::running(None);
        drop(copy);
        unregister(p, p as u64);
    }

    /// A refresh ending inside a page copies the whole page, which is then
    /// taken (the range is no longer stale), unless a range shaders write
    /// touches the rest of the page: then it is cut there and never copied
    /// over the shaders' bytes.
    #[test]
    fn end_pages_go_whole_unless_shaders_write_beside() {
        // Other tests' submissions start epochs: these ranges are one
        // submission's.
        let _tables = crate::memory::tests::tables();
        let p = crate::watch::tests::pool(3);
        let len = 3 * PAGE;
        register(p, p as u64, len as u64);
        let Some(copy) = find(p as u64, len as u64) else {
            unregister(p, p as u64);
            return; // no host GPU here
        };
        let title = |at: usize| (p + at) as *mut u8;
        let host = |at: usize| copy.read_host((p + at) as u64 & !3, 1)[0].to_le_bytes()[at % 4];
        copy.update(p, len);
        // SAFETY: (all title writes below) bytes of our pool.
        unsafe {
            title(PAGE + 10).write_volatile(1);
            title(PAGE + 5000).write_volatile(2);
        }
        assert!(copy.stale(p + PAGE, 16));
        copy.update(p + PAGE, 16);
        assert!(!copy.stale(p + PAGE, 16), "the page was copied whole and taken");
        assert_eq!((host(PAGE + 10), host(PAGE + 5000)), (1, 2), "the rest of the page too");
        // An earlier list declares bytes of page 2 as written by shaders,
        // and they write one.
        copy.writing(p + 2 * PAGE + 100, 100, false);
        copy.write_host((p + 2 * PAGE + 150) as u64, &[0xaa]);
        // SAFETY: a byte of our pool.
        unsafe { title(2 * PAGE + 10).write_volatile(3) };
        copy.update(p + 2 * PAGE, 16);
        assert_eq!(host(2 * PAGE + 10), 3, "the title's write is copied");
        assert_eq!(host(2 * PAGE + 150), 0xaa, "not over the shaders' byte");
        assert!(copy.stale(p + 2 * PAGE, 16), "cut at the range: the page stays changed");
        copy.copy_back(p + 2 * PAGE + 100, 100);
        unregister(p, p as u64);
    }

    /// A refresh large enough to be spread over the pool copies every byte.
    #[test]
    fn a_large_refresh_on_the_pool_copies_everything() {
        let pages = 24;
        let p = crate::watch::tests::pool(pages);
        let len = pages * PAGE;
        register(p, p as u64, len as u64);
        let Some(copy) = find(p as u64, len as u64) else {
            unregister(p, p as u64);
            return; // no host GPU here
        };
        copy.update(p, len);
        for i in (0..len).step_by(4093) {
            // SAFETY: bytes of our pool.
            unsafe { ((p + i) as *mut u8).write_volatile((i / 4093 % 251) as u8 + 1) };
        }
        assert_eq!(copy.update(p + 7, len - 9), len, "whole pages, all changed");
        for i in (0..len).step_by(4093) {
            let word = copy.read_host((p + i) as u64 & !3, 1)[0].to_le_bytes()[i % 4];
            assert_eq!(word, (i / 4093 % 251) as u8 + 1, "byte {i}");
        }
        unregister(p, p as u64);
    }

    /// Ranges shaders write far apart are kept apart (not the copy between
    /// them); what the GPU wrote goes back once, whichever overlapping
    /// ranges declared it, and nothing else does.
    #[test]
    fn snapshots_cover_the_declared_ranges_and_writes_go_back_once() {
        snapshots_and_writes_back(false);
    }

    /// The same for a copy in a GPU upload heap (`crate::upload`), whose
    /// snapshots and copy-backs read it back through the GPU.
    #[test]
    fn a_gpu_upload_copy_snapshots_and_writes_back_through_reads_back() {
        snapshots_and_writes_back(true);
    }

    fn snapshots_and_writes_back(upload: bool) {
        // Other tests' submissions start epochs: these ranges are one
        // submission's.
        let _tables = crate::memory::tests::tables();
        let p = crate::watch::tests::pool(4);
        let len = 4 * PAGE;
        // SAFETY: our pool.
        unsafe { std::ptr::write_bytes(p as *mut u8, 0x5A, len) };
        register(p, p as u64, len as u64);
        crate::upload::tests::HERE.set(upload);
        let copy = find(p as u64, len as u64);
        crate::upload::tests::HERE.set(false);
        let Some(copy) = copy else {
            unregister(p, p as u64);
            return; // no host GPU here
        };
        if copy.in_upload_heap() != upload {
            let offered = crate::host::host().is_some_and(|h| crate::caps::gpu_upload_copies(&h.caps));
            assert!(upload && !offered, "a copy in a GPU upload heap exactly where asked and offered");
            eprintln!("skipped: the host GPU offers no GPU upload heaps");
            drop(copy);
            unregister(p, p as u64);
            return;
        }
        copy.update(p, len);
        assert_eq!(copy.read_host((p + 4 * PAGE - 4) as u64, 1), [0x5A5A_5A5A], "the refresh reached the copy");
        let bytes = |s: &Shadow| {
            let before = s.before.lock().unwrap();
            before.iter().flat_map(|(_, s)| s.0.iter()).map(|(_, b)| b.len()).sum::<usize>()
        };
        copy.writing(p + 16, 64, false);
        copy.writing(p + 3 * PAGE, 100, false);
        assert_eq!(bytes(&copy), 164, "two segments");
        copy.writing(p + PAGE, 2 * PAGE, false);
        copy.writing(p + PAGE, PAGE, false);
        copy.writing(p + 80, 8, false);
        assert_eq!(bytes(&copy), 72 + 2 * PAGE + 100, "merged where they overlap or touch");
        // The GPU writes inside two ranges.
        copy.write_host((p + 20) as u64, &[1, 2, 3]);
        copy.write_host((p + PAGE + 5) as u64, &[9]);
        assert_eq!(copy.copy_back(p + 16, 64), 64, "the range's part of the piece");
        assert_eq!(copy.copy_back(p + PAGE, 2 * PAGE), PAGE, "the piece written");
        assert_eq!(copy.copy_back(p + PAGE, PAGE), 0, "compared once");
        assert_eq!(copy.copy_back(p + 3 * PAGE, 100), 0);
        assert_eq!(copy.copy_back(p + 80, 8), 0);
        // SAFETY: our pool.
        let title = |at: usize| unsafe { (at as *const u8).read_volatile() };
        assert_eq!([title(p + 20), title(p + 21), title(p + 22), title(p + PAGE + 5)], [1, 2, 3, 9]);
        assert_eq!([title(p + 19), title(p + 23), title(p + PAGE + 6)], [0x5A; 3], "the title's bytes elsewhere");
        assert_eq!(bytes(&copy), 0, "the snapshot goes with the last range");
        // A page-table write (no snapshot): what differs from title memory.
        copy.write_host((p + 3 * PAGE + 9) as u64, &[7, 7]);
        assert_eq!(copy.copy_back_page(p + 3 * PAGE), PAGE);
        assert_eq!([title(p + 3 * PAGE + 9), title(p + 3 * PAGE + 10), title(p + 3 * PAGE + 11)], [7, 7, 0x5A]);
        drop(copy);
        unregister(p, p as u64);
    }

    /// Snapshot and copy-back of 16 MiB that shaders wrote 1% of, in a copy
    /// in system memory and in a GPU upload heap, and a CPU read of the
    /// upload mapping for comparison:
    /// `cargo test -p victory-gpu --release --lib -- --ignored --nocapture copy_back_speed`
    #[test]
    #[ignore]
    fn copy_back_speed() {
        // Other tests' submissions start epochs: these ranges are one
        // submission's.
        let _tables = crate::memory::tests::tables();
        const PAGES: usize = 256;
        let len = PAGES * PAGE;
        for upload in [false, true] {
            let p = crate::watch::tests::pool(PAGES);
            register(p, p as u64, len as u64);
            crate::upload::tests::HERE.set(upload);
            let copy = find(p as u64, len as u64);
            crate::upload::tests::HERE.set(false);
            let Some(copy) = copy.filter(|c| c.in_upload_heap() == upload) else {
                eprintln!("skipped: no host GPU, or no GPU upload heaps");
                unregister(p, p as u64);
                continue;
            };
            copy.update(p, len);
            let mut ms = [0f64; 4];
            const ROUNDS: usize = 5;
            for round in 0..ROUNDS {
                let t = std::time::Instant::now();
                copy.writing(p, len, false);
                ms[0] += t.elapsed().as_secs_f64() * 1e3;
                for k in (0..len).step_by(100) {
                    copy.write_host((p + k) as u64, &[round as u8 + 1]);
                }
                let t = std::time::Instant::now();
                assert!(copy.copy_back(p, len) > 0);
                ms[1] += t.elapsed().as_secs_f64() * 1e3;
            }
            // The same pages marked by shaders (`copy_back_marks`), page by
            // page.
            if let (Some(base), Some(b)) = (copy.marks, bitmap()) {
                let base = base as usize;
                let bits = b.data as *mut u32;
                for round in 0..ROUNDS {
                    copy.writing(p, len, true);
                    for k in (0..len).step_by(100) {
                        copy.write_host((p + k) as u64, &[round as u8 + 101]);
                    }
                    for n in base..base + PAGES {
                        // SAFETY: a dword of the mapped bitmap.
                        unsafe { *bits.add(n / 32) |= 1 << (n % 32) };
                    }
                    let t = std::time::Instant::now();
                    copy_back_marks(&[]);
                    ms[3] += t.elapsed().as_secs_f64() * 1e3;
                }
            }
            let t = std::time::Instant::now();
            let mut out = vec![0u8; len];
            // SAFETY: the copy's mapping, `len` bytes; the GPU is idle.
            unsafe { std::ptr::copy_nonoverlapping(std::hint::black_box(copy.data), out.as_mut_ptr(), len) };
            std::hint::black_box(&out);
            ms[2] = t.elapsed().as_secs_f64() * 1e3;
            let r = ROUNDS as f64;
            println!(
                "{}: snapshot {:.1} ms, copy-back {:.1} ms, marked pages back {:.1} ms per 16 MiB; CPU read of the mapping {:.1} ms",
                if upload { "GPU upload copy" } else { "system-memory copy" },
                ms[0] / r,
                ms[1] / r,
                ms[3] / r,
                ms[2]
            );
            drop(copy);
            unregister(p, p as u64);
        }
    }

    /// A title write that went unseen (while a copy-back has the page open)
    /// stays in title memory, and the copy takes it.
    #[test]
    fn a_copy_back_leaves_an_unseen_title_write() {
        // Other tests' submissions start epochs: these ranges are one
        // submission's.
        let _tables = crate::memory::tests::tables();
        let p = crate::watch::tests::pool(1);
        register(p, p as u64, PAGE as u64);
        let Some(copy) = find(p as u64, PAGE as u64) else {
            unregister(p, p as u64);
            return; // no host GPU here
        };
        copy.update(p, PAGE);
        copy.writing(p, PAGE, false);
        copy.write_host(p as u64, &[5]);
        // SAFETY: a dword of our pool.
        unsafe { ((p + 0x8000) as *mut u32).write_volatile(0x1234) };
        // As a take right after the write leaves it.
        let t = copy.tracked.as_ref().expect("tracked");
        t.taken(&[p / PAGE]);
        assert!(!t.changed(p / PAGE));
        copy.copy_back(p, PAGE);
        // SAFETY: a dword and a byte of our pool.
        let title = unsafe { (((p + 0x8000) as *const u32).read_volatile(), (p as *const u8).read_volatile()) };
        assert_eq!(title, (0x1234, 5), "both writers' bytes");
        assert_eq!(copy.read_host((p + 0x8000) as u64, 1), [0x1234], "the copy's");
        unregister(p, p as u64);
    }

    /// A range brought back once per copy-back: only what is new comes
    /// back, and the record merges.
    #[test]
    fn bring_back_takes_only_what_is_new() {
        let (due, have) = gaps(&[], 10, 20);
        assert_eq!((due, have.clone()), (vec![(10, 10)], vec![(10, 20)]));
        let (due, have) = gaps(&have, 30, 40);
        assert_eq!((due, have.clone()), (vec![(30, 10)], vec![(10, 20), (30, 40)]));
        let (due, have) = gaps(&have, 5, 45);
        assert_eq!(due, vec![(5, 5), (20, 10), (40, 5)]);
        assert_eq!(have, vec![(5, 45)]);
        let (due, have) = gaps(&have, 12, 18);
        assert!(due.is_empty());
        assert_eq!(have, vec![(5, 45)]);
        let (due, have) = gaps(&have, 45, 50);
        assert_eq!((due, have), (vec![(45, 5)], vec![(5, 50)]));
    }

    /// A copy shaders use in video memory (`crate::vramcopy`): what they
    /// wrote there reaches title memory through both copy-backs, a declared
    /// range's and a marked page's; bytes they did not write keep the
    /// title's.
    #[test]
    fn copies_made_for_writes_say_so_while_they_are_made() {
        assert!(!WRITE_USE.get());
        let inner = for_writes(|| (WRITE_USE.get(), for_writes(|| WRITE_USE.get()), WRITE_USE.get()));
        assert_eq!(inner, (true, true, true));
        assert!(!WRITE_USE.get(), "taken back after");
    }

    #[test]
    fn shader_writes_in_video_memory_reach_title_memory() {
        video_memory_writes_back(Batch::None);
    }

    /// The same, brought back in one list before the copy-backs
    /// ([`bring_back_due`]): they then fetch nothing again.
    #[test]
    fn shader_writes_in_video_memory_come_back_in_one_list() {
        video_memory_writes_back(Batch::Due);
    }

    /// Pages written through the page table, brought back together before
    /// their copy-backs ([`bring_back_pages`]).
    #[test]
    fn page_table_writes_in_video_memory_come_back_in_one_list() {
        video_memory_writes_back(Batch::Pages);
    }

    /// How [`video_memory_writes_back`] brings the GPU's bytes back.
    enum Batch {
        /// Each copy-back fetches its own.
        None,
        /// [`bring_back_due`] first.
        Due,
        /// [`bring_back_pages`] first for the page.
        Pages,
    }

    fn video_memory_writes_back(batch: Batch) {
        use windows::Win32::Graphics::Direct3D12::*;
        // Its fetches run lists on the host queue, and its copy-back batch
        // (`crate::vramcopy::begin_back`) is the process's: not one of the
        // two tests at a time.
        let _tables = crate::memory::tests::tables();
        let p = crate::watch::tests::pool(2);
        let len = 2 * PAGE;
        // SAFETY: our pool.
        unsafe { std::ptr::write_bytes(p as *mut u8, 0x5A, len) };
        crate::vramcopy::tests::TWIN_HERE.set(true);
        register(p, p as u64, len as u64);
        let copy = find(p as u64, len as u64);
        crate::vramcopy::tests::TWIN_HERE.set(false);
        let (Some(copy), Some(host)) = (copy, crate::host::host()) else {
            unregister(p, p as u64);
            return; // no host GPU here
        };
        let home = copy.home.clone().expect("a copy in video memory");
        copy.update(p, len);
        // Video memory takes the title's bytes, as the probe's list does.
        assert!(crate::vramcopy::fetch(&copy.buffer, &home, 0, len as u64));
        copy.writing(p + 16, 64, false);
        // The GPU writes video memory only: from an upload buffer laid out
        // as the copy, at the same offsets.
        let mut upload: Option<ID3D12Resource> = None;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: len as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        // SAFETY: plain creation and a mapped write inside it.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut upload,
                )
                .expect("upload buffer");
            let upload = upload.as_ref().unwrap();
            let mut m = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut m)).expect("map");
            m.cast::<u8>().add(20).copy_from_nonoverlapping([1u8, 2, 3].as_ptr(), 3);
            m.cast::<u8>().add(PAGE + 7).write(9);
            upload.Unmap(0, None);
        }
        let upload = upload.unwrap();
        assert!(crate::vramcopy::fetch(&copy.buffer, &upload, 20, 3));
        assert!(crate::vramcopy::fetch(&copy.buffer, &upload, (PAGE + 7) as u64, 1));
        // The system buffer has not seen them: a copy-back brings them.
        crate::vramcopy::begin_back();
        match batch {
            Batch::None => {}
            Batch::Due => bring_back_due(&[(copy.clone(), p + PAGE)], &[(copy.clone(), p + 16, 64, true)]),
            Batch::Pages => bring_back_pages([(&*copy, p + PAGE)].into_iter()),
        }
        assert_eq!(copy.copy_back(p + 16, 64), 64, "the declared range");
        copy.copy_back_page(p + PAGE);
        // SAFETY: our pool.
        let title = |at: usize| unsafe { (at as *const u8).read_volatile() };
        assert_eq!([title(p + 20), title(p + 21), title(p + 22), title(p + PAGE + 7)], [1, 2, 3, 9]);
        assert_eq!([title(p + 16), title(p + 23), title(p + PAGE + 6)], [0x5A; 3], "the title's bytes elsewhere");
        drop(copy);
        unregister(p, p as u64);
    }

    fn sample(n: usize, seed: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut s = seed;
        let mut next = move || {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            (s >> 24) as u8
        };
        let old: Vec<u8> = (0..n).map(|_| next()).collect();
        // The GPU wrote ~1% of the bytes, the title ~1% (of other ones, mostly).
        let host = old.iter().map(|&b| if next() < 3 { b ^ 0x55 } else { b }).collect();
        let title = old.iter().map(|&b| if next() < 3 { b ^ 0xaa } else { b }).collect();
        (title, host, old)
    }

    /// The word-wise merge gives what the per-byte one does, for lengths
    /// that are not multiples of 8 too.
    #[test]
    fn word_merge_matches_bytes() {
        for n in [0, 1, 7, 8, 9, 100, 4099, 65536] {
            let (t, mut h, o) = sample(n, n as u32 + 1);
            // And runs the GPU wrote whole, some bytes of them to what
            // they held.
            for (i, b) in h.iter_mut().enumerate().skip(n / 3).take(n / 3) {
                *b = if i % 5 == 0 { o[i] } else { b.wrapping_add(3) };
            }
            let (t1, mut h1, o1) = (t.clone(), h.clone(), o.clone());
            let (t2, mut h2, o2) = (t, h, o);
            assert_eq!(merge_gpu(&t1, &mut h1, &o1), merge_gpu_bytes(&t2, &mut h2, &o2));
            assert_eq!((t1, h1, o1), (t2, h2, o2));
        }
    }

    /// `cargo test -p victory-gpu --release --lib -- --ignored --nocapture merge_speed`
    #[test]
    #[ignore]
    fn merge_speed() {
        let n = 64 << 20;
        let (t, h, o) = sample(n, 7);
        let time = |f: fn(&[u8], &mut [u8], &[u8]) -> bool| {
            let (t, mut h, o) = (t.clone(), h.clone(), o.clone());
            let at = std::time::Instant::now();
            f(&t, &mut h, &o);
            at.elapsed()
        };
        println!("per byte {:?}, per word {:?} for 64 MiB", time(merge_gpu_bytes), time(merge_gpu));
        // Pieces the GPU wrote in runs: most of their words differ.
        let (t, mut h, o) = sample(n, 9);
        for run in h.chunks_mut(4096).step_by(2) {
            for b in run.iter_mut() {
                *b = b.wrapping_add(1);
            }
        }
        let time = |f: fn(&[u8], &mut [u8], &[u8]) -> bool| {
            let (t, mut h, o) = (t.clone(), h.clone(), o.clone());
            let at = std::time::Instant::now();
            f(&t, &mut h, &o);
            at.elapsed()
        };
        println!("GPU runs: per byte {:?}, per word {:?} for 64 MiB", time(merge_gpu_bytes), time(merge_gpu));
    }

    /// A title write landing after copy-back read the piece (its threads
    /// run meanwhile) stays: only the dwords the GPU changed are put back,
    /// not the piece as read (which undid such writes: old pointers in CPU
    /// objects beside what shaders wrote).
    #[test]
    fn a_title_write_after_the_read_is_not_undone() {
        let p = crate::watch::tests::pool(1);
        let read = vec![0u8; 256];
        // The GPU wrote dwords 4..8 and 100..104.
        let mut now = read.clone();
        now[4..8].fill(0x11);
        now[100..104].fill(0x22);
        // The title, after the read, wrote bytes beside them.
        // SAFETY: our pool.
        unsafe {
            std::ptr::write_bytes((p + 8) as *mut u8, 0x5A, 8);
            std::ptr::write_bytes((p + 200) as *mut u8, 0x5A, 4);
        }
        put_changed_into_title(p, &read, &now);
        // SAFETY: our pool.
        let title = unsafe { std::slice::from_raw_parts(p as *const u8, 256) };
        assert_eq!(&title[4..8], &[0x11; 4]);
        assert_eq!(&title[100..104], &[0x22; 4]);
        assert_eq!(&title[8..16], &[0x5A; 8], "the title's write kept");
        assert_eq!(&title[200..204], &[0x5A; 4], "the title's write kept");
    }

    /// The GPU's bytes reach title memory unless the title changed them too,
    /// and the copy takes the title's bytes.
    #[test]
    fn gpu_bytes_merge() {
        let old = vec![1u8, 2, 3, 4];
        let mut host = vec![1u8, 9, 9, 4];
        let title = vec![7u8, 2, 8, 4];
        assert!(merge_gpu(&title, &mut host, &old));
        assert_eq!(host, [7, 9, 9, 4]);
        assert_eq!(title, [7, 2, 8, 4], "title memory as read, for the put");
    }

    /// Pages shaders marked (`copy_back_marks`, `victory_shader::emit`
    /// "Write marks") go back by the bytes the GPU changed. The title writes
    /// a marked page after the copy took it (the guard saves its bytes from
    /// before) and a page nobody marked: the shader's byte and the title's
    /// both stay in the first; the second keeps the title's, and the copy's
    /// byte there (no mark) is not put back. The bits are cleared.
    #[test]
    fn marked_pages_go_back_by_the_bytes_the_gpu_changed() {
        marked_pages_go_back(false);
    }

    /// The same with the copy in a GPU upload heap, where the device offers
    /// them: the marked pages are read back in one batch
    /// ([`crate::upload::read_many`]).
    #[test]
    fn marked_pages_of_a_gpu_upload_copy_go_back_by_the_bytes_the_gpu_changed() {
        marked_pages_go_back(true);
    }

    fn marked_pages_go_back(upload: bool) {
        // The bitmap's marks are process-wide, and another test's submission
        // takes them (and copies their pages back) between the bits being
        // set here and taken below.
        let _tables = crate::memory::tests::tables();
        let p = crate::watch::tests::pool(3);
        let len = 3 * PAGE;
        register(p, p as u64, len as u64);
        crate::upload::tests::HERE.set(upload);
        let copy = find(p as u64, len as u64);
        crate::upload::tests::HERE.set(false);
        let (Some(copy), Some(b)) = (copy, bitmap()) else {
            unregister(p, p as u64);
            return; // no host GPU here
        };
        let base = copy.marks.expect("tracked memory gets mark bits") as usize;
        assert_eq!(copy.mark_entry(p as u64 + PAGE as u64 + 8), Some((base as u32 + 1, 8)));
        copy.update(p, len);
        copy.writing(p, len, true);
        assert!(copy.before.lock().unwrap().iter().all(|(_, s)| s.0.is_empty()), "no snapshot");
        // The shaders write a byte in each page; the title writes pages 1
        // and 2 meanwhile.
        copy.write_host((p + 10) as u64, &[0xaa]);
        copy.write_host((p + PAGE + 20) as u64, &[0xbb]);
        copy.write_host((p + 2 * PAGE + 30) as u64, &[0xcc]);
        let title = |at: usize| (p + at) as *mut u8;
        // SAFETY: (title writes and reads below) bytes of our pool.
        unsafe {
            title(PAGE + 40).write_volatile(0x11);
            title(2 * PAGE + 50).write_volatile(0x22);
        }
        // The shaders marked pages 0 and 1.
        let bits = b.data as *mut u32;
        for n in [base, base + 1] {
            // SAFETY: a dword of the mapped bitmap.
            unsafe { *bits.add(n / 32) |= 1 << (n % 32) };
        }
        copy_back_marks(&[]);
        // SAFETY: bytes of our pool.
        let read = |at: usize| unsafe { title(at).read_volatile() };
        assert_eq!(read(10), 0xaa, "the shader's byte, page 0");
        assert_eq!((read(PAGE + 20), read(PAGE + 40)), (0xbb, 0x11), "both writers' bytes, page 1");
        assert_eq!((read(2 * PAGE + 30), read(2 * PAGE + 50)), (0, 0x22), "page 2 not marked");
        // SAFETY: dwords of the mapped bitmap.
        let left: u32 = [base, base + 1]
            .into_iter()
            .map(|n| {
                // SAFETY: a dword of the mapped bitmap; only this test's
                // bit of it: another test's copy has marks in the same
                // dword, set and cleared beside ours.
                unsafe { *bits.add(n / 32) & (1 << (n % 32)) }
            })
            .fold(0, |a, w| a | w);
        assert_eq!(left, 0, "our bits cleared");
        assert_eq!(copy.copy_back(p, len), 0, "nothing kept to compare");
        unregister(p, p as u64);
    }

    /// A page a copy's shaders marked goes back even when another list of
    /// the submission declares an in-place write over it: the declared
    /// ranges reach whole copies, and the copy-back would read the page as
    /// the title's write if they were marked first.
    #[test]
    fn a_marked_page_goes_back_beside_an_in_place_write_declared_over_it() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let p = crate::watch::tests::pool(1);
        register(p, p as u64, PAGE as u64);
        let (Some(copy), Some(b)) = (find(p as u64, PAGE as u64), bitmap()) else {
            unregister(p, p as u64);
            return;
        };
        let base = copy.marks.expect("tracked memory gets mark bits") as usize;
        copy.update(p, PAGE);
        copy.writing(p, PAGE, true);
        copy.write_host((p + 10) as u64, &[0xaa]);
        // SAFETY: a dword of the mapped bitmap.
        unsafe { *(b.data as *mut u32).add(base / 32) |= 1 << (base % 32) };
        let list = host.new_list().unwrap();
        list.declare_in_place_write(p as u64, PAGE as u64);
        list.close();
        host.execute(&[&list]);
        // SAFETY: a byte of our pool.
        assert_eq!(unsafe { ((p + 10) as *const u8).read_volatile() }, 0xaa, "the shader's byte went back");
        unregister(p, p as u64);
    }

    /// Mark bits are handed out in runs and come back joined.
    #[test]
    fn mark_runs_are_reused_and_joined() {
        let mut m = Marks::default();
        assert_eq!((m.take(3), m.take(2)), (Some(0), Some(3)));
        m.give_back(0, 3);
        assert_eq!(m.take(1), Some(0), "first fit");
        m.give_back(3, 2);
        assert_eq!(m.free.iter().collect::<Vec<_>>(), [(&1, &4)], "3-4 joins the free 1-2");
        m.give_back(0, 1);
        assert_eq!(m.free.iter().collect::<Vec<_>>(), [(&0, &5)], "and 0 joins them");
        assert_eq!(m.take(5), Some(0));
        assert_eq!(pages(0x1_fff0, 0x20), 2, "a range across a page boundary");
        assert_eq!(pages(0x2_0000, 0x1_0000), 1);
    }
}
