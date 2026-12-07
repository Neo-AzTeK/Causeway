//! Host textures backed only where the title holds their levels (problem
//! `placed-texture-slots`, `docs/memory.md`).
//!
//! The title places a texture's whole chain of levels in its address space
//! and maps only some of them (streaming): of the host textures made, about
//! three quarters of the bytes were levels it had not mapped, and of those
//! resident, about a third. A committed host texture takes all its levels.
//! A reserved one (tiled resources tier 2, `caps::planner::reserved_textures`)
//! takes 64 KiB tiles from heaps of its own, mapped per level once the title
//! holds that level's memory ([`held`]), the packed small levels always.
//! Reading a tile not mapped returns zeros there, and writing one does
//! nothing: the title does not sample levels it has not mapped.
// shortcut: no least-level clamp on the views: the title's own (its
// descriptors' and samplers') keeps it off the levels it streams in.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use victory_formats::texture::Layout;
use windows::Win32::Graphics::Direct3D12::*;

/// Byte spans `[start, end)` of each mip level inside one slice of
/// `layout`. Levels sharing a block (the mip tail) share its span.
pub(crate) fn spans(layout: &Layout) -> Vec<(u64, u64)> {
    let mut starts: Vec<u64> = layout.mips.iter().map(|m| m.offset).collect();
    starts.sort_unstable();
    starts.dedup();
    layout
        .mips
        .iter()
        .map(|m| {
            let end = starts.iter().copied().find(|&s| s > m.offset).unwrap_or(layout.slice_size);
            (m.offset, end.max(m.offset))
        })
        .collect()
}

/// Per level of `layout` placed at `memory`: whether the title holds its
/// memory in every slice: mapped and readable, or left without bytes by a
/// disk load (`crate::lazy`: no access until filled, but the load's bytes
/// are there).
pub(crate) fn held(memory: *const u8, layout: &Layout) -> Vec<bool> {
    spans(layout)
        .iter()
        .map(|&(start, end)| {
            (0..layout.slices.max(1)).all(|s| {
                let at = memory as usize + (s as u64 * layout.slice_size + start) as usize;
                holds(at, (end - start) as usize)
            })
        })
        .collect()
}

/// Whether `[at, at + len)` is readable memory or lazy pages
/// ([`crate::watch::lazy_pages`]) throughout.
fn holds(at: usize, len: usize) -> bool {
    let page = crate::watch::PAGE;
    let end = at.saturating_add(len);
    let mut lazy: Vec<usize> = crate::watch::lazy_pages(at, len).into_iter().collect();
    lazy.sort_unstable();
    let mut p = at;
    for from in lazy {
        if from > p && !crate::texture::committed(p as *const u8, from - p) {
            return false;
        }
        p = p.max(from + page);
    }
    p >= end || crate::texture::committed(p as *const u8, end - p)
}

/// Title memory mapped or unmapped so far (`crate::watch::title_memory_remapped`):
/// a reserved texture looks at its levels again when a remap since it last
/// looked touched its memory ([`Remaps`]). Looking reads the page table and
/// takes the guard lock title writes wait on, and the title remaps pages
/// somewhere all the time, which would have every partly backed texture
/// look on every reach (with this, ~15,000 looks in a run, 0.6 s in all).
static MAPS: AtomicU64 = AtomicU64::new(0);

/// The last remaps' spans, numbered as [`MAPS`] counts them; adjacent ones
/// merged under the last number. Remaps up to `lost` were dropped: a
/// texture that last looked before then looks again.
struct Remaps {
    spans: std::collections::VecDeque<(u64, usize, usize)>,
    lost: u64,
}

static REMAPS: std::sync::Mutex<Remaps> =
    std::sync::Mutex::new(Remaps { spans: std::collections::VecDeque::new(), lost: 0 });

/// Spans kept: enough for the remaps between two looks of a texture in
/// one submission's worth of streaming.
const KEPT_REMAPS: usize = 1024;

/// The title mapped or unmapped `[at, at + len)`.
pub(crate) fn remapped(at: usize, len: usize) {
    let end = at.saturating_add(len);
    let mut r = REMAPS.lock().unwrap_or_else(|e| e.into_inner());
    let n = MAPS.load(Relaxed) + 1;
    match r.spans.back_mut() {
        Some(last) if at <= last.2 && end >= last.1 => *last = (n, last.1.min(at), last.2.max(end)),
        _ => {
            r.spans.push_back((n, at, end));
            if r.spans.len() > KEPT_REMAPS {
                let (gone, _, _) = r.spans.pop_front().expect("kept spans");
                r.lost = gone;
            }
        }
    }
    // Under the lock: a reader that sees `n` finds its span.
    MAPS.store(n, Relaxed);
}

/// Whether a remap after number `since` touched `[start, end)`, and the
/// last remap's number looked at.
fn remapped_since(since: u64, start: usize, end: usize) -> (bool, u64) {
    let r = REMAPS.lock().unwrap_or_else(|e| e.into_inner());
    let last = MAPS.load(Relaxed);
    let touched = since < r.lost
        || r.spans.iter().rev().take_while(|&&(n, _, _)| n > since).any(|&(_, a, b)| a < end && start < b);
    (touched, last)
}

/// Looks at a reserved texture's levels since the start, and microseconds
/// they took.
static LOOKS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Milliseconds after which a reserved texture reached looks at its levels
/// again though nothing was remapped (memory the title maps without the
/// runtime's notice).
const LOOK_AGAIN_MS: u64 = 5000;

/// Reserved textures made, the bytes they would have taken committed and
/// those backed when made, and bytes backed since as the title mapped more.
static MADE: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
static GROWN: AtomicU64 = AtomicU64::new(0);

/// A reserved texture of `whole` bytes committed was made, `backed` of them backed.
pub(crate) fn note_made(whole: u64, backed: u64) {
    MADE[0].fetch_add(1, Relaxed);
    MADE[1].fetch_add(whole, Relaxed);
    MADE[2].fetch_add(backed, Relaxed);
}

/// A reserved texture backed `bytes` more.
pub(crate) fn note_grown(bytes: u64) {
    GROWN.fetch_add(bytes, Relaxed);
}

/// For the host textures line: reserved textures made since the start, the
/// MB they would have taken committed, MB backed when made and since; looks
/// at their levels and the ms they took.
pub(crate) fn counts() -> (u64, u64, u64, u64, u64, u64) {
    let m = |i: usize| MADE[i].load(Relaxed);
    (m(0), m(1) >> 20, m(2) >> 20, GROWN.load(Relaxed) >> 20, LOOKS[0].load(Relaxed), LOOKS[1].load(Relaxed) / 1000)
}

/// Bytes of a tile.
const TILE: u64 = D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES as u64;
/// Tiles of a heap of the [`pool`]: 64 MiB.
const CHUNK: u32 = 1024;

/// Whether host textures may be reserved: the host's caps
/// (`caps::planner::reserved_textures`), unless `VICTORY_RESERVED_TEXTURES=0`
/// (every texture committed whole, for runs compared with ones before).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let off = std::env::var("VICTORY_RESERVED_TEXTURES").is_ok_and(|v| v == "0");
        let caps = crate::host::host().is_some_and(|h| crate::caps::reserved_textures(&h.caps));
        let on = caps && !off;
        tracing::info!(on, caps, "reserved host textures (levels backed once the title holds them)");
        on
    })
}

/// A reserved host texture's tiles: where each level's are, which levels
/// are backed, and the heaps backing them.
pub(crate) struct Tiles {
    /// The title memory and console layout of the texture's one plane.
    memory: usize,
    layout: Layout,
    /// Levels per slice, and slices.
    mips: u32,
    slices: u32,
    /// Per subresource of the standard levels (slice-major, then level):
    /// tiles it takes.
    standard: Vec<u32>,
    /// The first packed level (all from it share tiles), and the tiles the
    /// packed levels of one slice take.
    packed_first: u32,
    packed_tiles: u32,
    /// Every level backed: nothing more to look at.
    done: std::sync::atomic::AtomicBool,
    /// Lock-free mirror of `state.seen` for fast `Tiles::due` checks.
    seen_maps: AtomicU64,
    seen_ms: AtomicU64,
    state: std::sync::Mutex<State>,
}

struct State {
    /// Per standard level: backed.
    mapped: Vec<bool>,
    /// The packed levels backed.
    packed: bool,
    /// [`MAPS`] and the time ([`crate::resource`]'s clock, ms) last looked.
    seen: (u64, u64),
    /// Tiles taken from the [`pool`], by heap of the pool.
    pooled: Vec<(usize, Vec<u32>)>,
    /// Some tiles are in heaps of its own (the pool off, or short): it is
    /// not given back to the pool.
    own: bool,
}

/// What [`Tiles::grow`] backed: `bytes`, in a heap of its own (`None`:
/// tiles of the [`pool`], resident with it).
pub(crate) struct Grown {
    pub(crate) heap: Option<ID3D12Heap>,
    pub(crate) bytes: u64,
}

// SAFETY: plain data; the state is behind its lock.
unsafe impl Send for Tiles {}
// SAFETY: as above.
unsafe impl Sync for Tiles {}

impl Tiles {
    /// The tiling of `resource`, a reserved texture of `mips` levels and
    /// `slices` slices made for the title memory at `memory` of `layout`;
    /// `None` if the host reports a tiling this does not follow.
    pub(crate) fn new(
        device: &ID3D12Device,
        resource: &ID3D12Resource,
        mips: u32,
        slices: u32,
        memory: usize,
        layout: Layout,
    ) -> Option<Tiles> {
        let count = mips * slices;
        let mut total = 0u32;
        let mut packed = D3D12_PACKED_MIP_INFO::default();
        let mut shape = D3D12_TILE_SHAPE::default();
        let mut n = count;
        let mut tilings = vec![D3D12_SUBRESOURCE_TILING::default(); count as usize];
        // SAFETY: out pointers of ours, `n` tilings long.
        unsafe {
            device.GetResourceTiling(
                resource,
                Some(&mut total),
                Some(&mut packed),
                Some(&mut shape),
                Some(&mut n),
                0,
                tilings.as_mut_ptr(),
            )
        };
        let packed_first = u32::from(packed.NumStandardMips);
        if n != count || packed_first == 0 || packed_first > mips || layout.mips.len() != mips as usize {
            return None;
        }
        let standard = (0..slices)
            .flat_map(|s| (0..packed_first).map(move |m| (s * mips + m) as usize))
            .map(|i| {
                let t = &tilings[i];
                t.WidthInTiles * u32::from(t.HeightInTiles) * u32::from(t.DepthInTiles)
            })
            .collect();
        let packed_tiles = if u32::from(packed.NumPackedMips) > 0 { packed.NumTilesForPackedMips } else { 0 };
        Some(Tiles {
            memory,
            layout,
            mips,
            slices,
            standard,
            packed_first,
            packed_tiles,
            done: false.into(),
            seen_maps: AtomicU64::new(u64::MAX),
            seen_ms: AtomicU64::new(0),
            state: std::sync::Mutex::new(State {
                mapped: vec![false; packed_first as usize],
                packed: false,
                seen: (u64::MAX, 0),
                pooled: Vec::new(),
                own: false,
            }),
        })
    }

    /// Whether [`Tiles::grow`] would look at the levels at `now_ms`: some
    /// not backed, and a remap since it last looked, or [`LOOK_AGAIN_MS`].
    pub(crate) fn due(&self, now_ms: u64) -> bool {
        if self.done.load(Relaxed) {
            return false;
        }
        let maps = MAPS.load(Relaxed);
        if self.seen_maps.load(Relaxed) == maps
            && now_ms.saturating_sub(self.seen_ms.load(Relaxed)) < LOOK_AGAIN_MS
        {
            return false;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if now_ms.saturating_sub(state.seen.1) >= LOOK_AGAIN_MS {
            return true;
        }
        if state.seen.0 == maps {
            return false;
        }
        let start = self.memory;
        let end = start.saturating_add((u64::from(self.layout.slices.max(1)) * self.layout.slice_size) as usize);
        let (touched, last) = remapped_since(state.seen.0, start, end);
        // Remaps elsewhere: nothing to look at for them.
        if !touched {
            state.seen.0 = last;
            self.seen_maps.store(last, Relaxed);
        }
        touched
    }

    /// Backs the levels the title holds now and that are not backed yet,
    /// the packed ones too while they are not, mapped on `queue` (before
    /// anything it runs next): with tiles of the [`pool`] when it is on
    /// (`reclaim` asked to free the bytes short once), else with a heap of
    /// their own, resident unless `not_resident`. `None` if nothing new, or
    /// nothing looked at: at most once per remap ([`remapped`]) or
    /// [`LOOK_AGAIN_MS`], unless `first`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn grow(
        &self,
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        resource: &ID3D12Resource,
        now_ms: u64,
        first: bool,
        not_resident: bool,
        reclaim: impl FnOnce(u64),
    ) -> Option<Grown> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if backed(&state, self.packed_tiles) && !first {
            return None;
        }
        let maps = MAPS.load(Relaxed);
        if !first && state.seen.0 == maps && now_ms.saturating_sub(state.seen.1) < LOOK_AGAIN_MS {
            return None;
        }
        // Seen before looking: a remap after this is looked at next time.
        state.seen = (maps, now_ms);
        self.seen_maps.store(maps, Relaxed);
        self.seen_ms.store(now_ms, Relaxed);
        let looking = std::time::Instant::now();
        let held = held(self.memory as *const u8, &self.layout);
        LOOKS[0].fetch_add(1, Relaxed);
        LOOKS[1].fetch_add(looking.elapsed().as_micros() as u64, Relaxed);
        let clamp_mip0 = crate::vram::clamp_mip0();
        let new = select_mips(self.packed_first, &state.mapped, &held, clamp_mip0);
        let packed = !state.packed && self.packed_tiles > 0;
        if new.is_empty() && !packed {
            return None;
        }
        // One region per subresource, each its own range of the heap.
        let mut coordinates = Vec::new();
        let mut sizes = Vec::new();
        for s in 0..self.slices {
            for &m in &new {
                let tiles = self.standard[(s * self.packed_first + m) as usize];
                coordinates.push(D3D12_TILED_RESOURCE_COORDINATE { X: 0, Y: 0, Z: 0, Subresource: s * self.mips + m });
                sizes.push(D3D12_TILE_REGION_SIZE { NumTiles: tiles, UseBox: false.into(), ..Default::default() });
            }
            if packed {
                let subresource = s * self.mips + self.packed_first;
                coordinates.push(D3D12_TILED_RESOURCE_COORDINATE { X: 0, Y: 0, Z: 0, Subresource: subresource });
                sizes.push(D3D12_TILE_REGION_SIZE { NumTiles: self.packed_tiles, UseBox: false.into(), ..Default::default() });
            }
        }
        let counts: Vec<u32> = sizes.iter().map(|s| s.NumTiles).collect();
        let mut starts = Vec::with_capacity(counts.len());
        let mut tiles = 0u32;
        for &c in &counts {
            starts.push(tiles);
            tiles += c;
        }
        if tiles == 0 {
            return None;
        }
        let bytes = u64::from(tiles) * TILE;
        // From the pool, recycling idle tiles before growing a new pool heap
        // under VRAM pressure; else a heap of its own.
        let reclaim_first = crate::vram::pressure().shed_sparse_tiles;
        let mut from_pool = if reclaim_first {
            pool::take_existing(tiles)
        } else {
            pool::take(device, tiles)
        };
        if from_pool.is_none() && pool::on() {
            reclaim(bytes);
            from_pool = pool::take(device, tiles);
        }
        let (heap, starts, counts, own) = match from_pool {
            Some((index, heap, taken)) => {
                let (starts, counts) = runs(&taken).into_iter().unzip();
                state.pooled.push((index, taken));
                (heap, starts, counts, None)
            }
            None => {
                let heap = make_heap(device, bytes, not_resident)?;
                state.own = true;
                (heap.clone(), starts, counts, Some(heap))
            }
        };
        let flags = vec![D3D12_TILE_RANGE_FLAG_NONE; counts.len()];
        // SAFETY: as many regions as sizes, as many ranges as flags, starts
        // and counts; the heap holds every tile they name, the regions' as
        // many as the ranges'.
        unsafe {
            queue.UpdateTileMappings(
                resource,
                coordinates.len() as u32,
                Some(coordinates.as_ptr()),
                Some(sizes.as_ptr()),
                &heap,
                counts.len() as u32,
                Some(flags.as_ptr()),
                Some(starts.as_ptr()),
                Some(counts.as_ptr()),
                D3D12_TILE_MAPPING_FLAG_NONE,
            )
        };
        for &m in &new {
            state.mapped[m as usize] = true;
        }
        state.packed |= packed;
        if backed(&state, self.packed_tiles) {
            self.done.store(true, Relaxed);
        }
        Some(Grown { heap: own, bytes })
    }

    /// Gives every tile back to the [`pool`], unmapped on `queue` (before
    /// anything it runs next): reading the texture then returns zeros, and
    /// the levels are backed again, and filled, the next time it is grown.
    /// The bytes given back; 0 if its tiles are not all the pool's, or
    /// another thread holds its levels now.
    pub(crate) fn give_back(&self, queue: &ID3D12CommandQueue, resource: &ID3D12Resource) -> u64 {
        let Ok(mut state) = self.state.try_lock() else {
            return 0;
        };
        if state.own || state.pooled.is_empty() {
            return 0;
        }
        let flags = [D3D12_TILE_RANGE_FLAG_NULL];
        // SAFETY: one region, the whole resource (no coordinates or sizes),
        // one range of every tile in it, mapped to none.
        unsafe {
            queue.UpdateTileMappings(
                resource,
                1,
                None,
                None,
                None,
                1,
                Some(flags.as_ptr()),
                None,
                None,
                D3D12_TILE_MAPPING_FLAG_NONE,
            )
        };
        let mut tiles = 0u64;
        for (index, taken) in state.pooled.drain(..) {
            tiles += taken.len() as u64;
            pool::give(index, &taken);
        }
        state.mapped.iter_mut().for_each(|m| *m = false);
        state.packed = false;
        // Looked at again at the next grow.
        state.seen = (u64::MAX, 0);
        self.seen_maps.store(u64::MAX, Relaxed);
        self.seen_ms.store(0, Relaxed);
        self.done.store(false, Relaxed);
        tiles * TILE
    }

    /// Whether its tiles are the pool's alone, some taken.
    pub(crate) fn pooled(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !state.own && !state.pooled.is_empty()
    }
}

impl Drop for Tiles {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        for (index, taken) in state.pooled.drain(..) {
            pool::give(index, &taken);
        }
    }
}

/// Whether every level is backed: the standard ones, and the packed ones if
/// there are any (`packed_tiles`; without them `packed` is never set).
fn backed(state: &State, packed_tiles: u32) -> bool {
    state.mapped.iter().all(|&m| m) && (state.packed || packed_tiles == 0)
}

/// Standard mip levels to map now: held in title memory and not yet mapped,
/// deferring mip 0 when VRAM is under critical pressure (`clamp_mip0`) and
/// coarser standard mips exist so textures stay visible at lower cost until
/// headroom returns.
fn select_mips(packed_first: u32, mapped: &[bool], held: &[bool], clamp_mip0: bool) -> Vec<u32> {
    let skip_zero = clamp_mip0 && packed_first > 1;
    (0..packed_first)
        .filter(|&m| (!skip_zero || m > 0) && !mapped[m as usize] && held[m as usize])
        .collect()
}

/// Runs of consecutive tiles in `tiles` (in order): starts and counts.
fn runs(tiles: &[u32]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &t in tiles {
        match out.last_mut() {
            Some((start, count)) if *start + *count == t => *count += 1,
            _ => out.push((t, 1)),
        }
    }
    out
}

/// One pool of heaps, of a size set once, that reserved host textures take
/// their tiles from (`VICTORY_TEXTURE_POOL`: `1` half the video memory
/// budget, a number of MB, off by default). Its heaps are resident; when
/// they are full, the textures read least lately give their tiles back
/// (`crate::resource`'s reclaim): a heap view of one reads zeros instead of
/// hanging the GPU, as an evicted texture does, so textures heap slots hold
/// give their memory back too.
pub(crate) mod pool {
    use super::{CHUNK, TILE};
    use windows::Win32::Graphics::Direct3D12::*;

    /// Free tiles of the pool's heaps, by heap; heaps made at most.
    #[derive(Default)]
    pub(super) struct Free {
        pub(super) heaps: Vec<Vec<u32>>,
        pub(super) most: usize,
    }

    impl Free {
        /// `n` tiles of one heap, the lowest free: of a heap with room, or
        /// of a new one while under [`Free::most`]. The heap, whether it is
        /// new, and the tiles.
        pub(super) fn take(&mut self, n: u32) -> Option<(usize, bool, Vec<u32>)> {
            self.take_with_growth(n, true)
        }

        /// Like [`Self::take`], optionally refusing to grow a new heap so the
        /// caller can reclaim idle tiles from existing heaps first.
        pub(super) fn take_with_growth(&mut self, n: u32, allow_new: bool) -> Option<(usize, bool, Vec<u32>)> {
            if n == 0 || n > CHUNK {
                return None;
            }
            if let Some(h) = self.heaps.iter().position(|f| f.len() >= n as usize) {
                return Some((h, false, self.heaps[h].drain(..n as usize).collect()));
            }
            if allow_new && self.heaps.len() < self.most {
                self.heaps.push((n..CHUNK).collect());
                return Some((self.heaps.len() - 1, true, (0..n).collect()));
            }
            None
        }

        /// Takes back the newest heap, which could not be made.
        pub(super) fn unmade(&mut self) {
            self.heaps.pop();
            self.most = self.heaps.len();
        }

        pub(super) fn give(&mut self, heap: usize, tiles: &[u32]) {
            if let Some(f) = self.heaps.get_mut(heap) {
                f.extend_from_slice(tiles);
                f.sort_unstable();
            }
        }

        /// Free tiles, and tiles of heaps made.
        pub(super) fn counts(&self) -> (u64, u64) {
            let free = self.heaps.iter().map(|f| f.len() as u64).sum();
            (free, self.heaps.len() as u64 * u64::from(CHUNK))
        }
    }

    struct Pool {
        free: Free,
        heaps: Vec<ID3D12Heap>,
    }

    // SAFETY: D3D12 heaps are free-threaded; the rest is plain data.
    unsafe impl Send for Pool {}

    static POOL: std::sync::Mutex<Option<Pool>> = std::sync::Mutex::new(None);

    /// The pool's size in bytes for `setting` (`VICTORY_TEXTURE_POOL`) and
    /// a video memory budget of `budget` bytes: whole heaps, at least one;
    /// `None` if off.
    #[cfg(test)]
    pub(super) fn size(setting: Option<&str>, budget: u64) -> Option<u64> {
        size_for(setting, budget, false)
    }

    /// Like [`size`], defaulting on at half the budget when `default_on`
    /// (`caps::texture_storage_plan` selects `SparseTilePool`) unless
    /// `VICTORY_TEXTURE_POOL=0`.
    pub(super) fn size_for(setting: Option<&str>, budget: u64, default_on: bool) -> Option<u64> {
        let bytes = match setting {
            Some("0") => return None,
            Some("1") => budget / 2,
            Some(mb) => mb.parse::<u64>().ok().filter(|&m| m > 1)? << 20,
            None if default_on => budget / 2,
            None => return None,
        };
        let heap = u64::from(CHUNK) * TILE;
        Some((bytes / heap).max(1) * heap)
    }

    /// Heaps the pool may make; 0 if it is off.
    fn heaps_wanted() -> usize {
        static WANTED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *WANTED.get_or_init(|| {
            let Some(host) = crate::host::host() else {
                return 0;
            };
            let budget = crate::caps::memory_plan(&host.caps).budget;
            let default_on = matches!(
                crate::caps::texture_storage_plan(&host.caps),
                crate::caps::TextureStoragePlan::SparseTilePool
                    | crate::caps::TextureStoragePlan::NativeSwizzle
            );
            let setting = std::env::var("VICTORY_TEXTURE_POOL").ok();
            let Some(bytes) = size_for(setting.as_deref(), budget, default_on) else {
                return 0;
            };
            let heaps = (bytes / (u64::from(CHUNK) * TILE)) as usize;
            tracing::info!(
                mb = bytes >> 20,
                heaps,
                budget_mb = budget >> 20,
                default_on,
                "texture pool: reserved textures take their tiles from it"
            );
            heaps
        })
    }

    /// Whether the pool is on.
    pub(crate) fn on() -> bool {
        heaps_wanted() > 0
    }

    /// `n` tiles from an already-allocated pool heap without growing a new one.
    pub(super) fn take_existing(n: u32) -> Option<(usize, ID3D12Heap, Vec<u32>)> {
        if heaps_wanted() == 0 {
            return None;
        }
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let pool = pool.as_mut()?;
        let (index, _, tiles) = pool.free.take_with_growth(n, false)?;
        Some((index, pool.heaps[index].clone(), tiles))
    }

    /// `n` tiles of one heap of the pool: the heap's index, the heap and
    /// the tiles; `None` if the pool is off or has no room.
    pub(super) fn take(device: &ID3D12Device, n: u32) -> Option<(usize, ID3D12Heap, Vec<u32>)> {
        let most = heaps_wanted();
        if most == 0 {
            return None;
        }
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let pool = pool.get_or_insert_with(|| Pool { free: Free { most, ..Free::default() }, heaps: Vec::new() });
        let (index, new, tiles) = pool.free.take(n)?;
        if new {
            match super::make_heap(device, u64::from(CHUNK) * TILE, false) {
                Some(heap) => pool.heaps.push(heap),
                None => {
                    pool.free.unmade();
                    return None;
                }
            }
        }
        Some((index, pool.heaps[index].clone(), tiles))
    }

    pub(super) fn give(index: usize, tiles: &[u32]) {
        if let Some(pool) = POOL.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            pool.free.give(index, tiles);
        }
    }

    /// Free and made bytes.
    pub(crate) fn counts() -> (u64, u64) {
        POOL.lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or((0, 0), |p| {
                let (free, made) = p.free.counts();
                (free * TILE, made * TILE)
            })
    }
}

/// A heap of `bytes` for texture tiles, made not resident if `not_resident`
/// and the host takes that (else resident).
fn make_heap(device: &ID3D12Device, bytes: u64, not_resident: bool) -> Option<ID3D12Heap> {
    let desc = |flags: D3D12_HEAP_FLAGS| D3D12_HEAP_DESC {
        SizeInBytes: bytes,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
        Alignment: TILE,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | flags,
    };
    let mut heap: Option<ID3D12Heap> = None;
    if not_resident {
        // SAFETY: a plain description and our out pointer.
        let made = crate::ledger::probe(|| unsafe { device.CreateHeap(&desc(D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT), &mut heap) });
        if made.is_ok() {
            return heap;
        }
    }
    // SAFETY: as above.
    match crate::ledger::probe(|| unsafe { device.CreateHeap(&desc(D3D12_HEAP_FLAG_NONE), &mut heap) }) {
        Ok(()) => heap,
        Err(e) => {
            tracing::warn!(error = %e, bytes, "no heap for a reserved host texture's tiles");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    /// A texture without packed levels is backed once its standard levels
    /// are: `grow` returns before looking at its levels again.
    #[test]
    fn backed_needs_packed_levels_only_where_there_are_some() {
        let state = |mapped: Vec<bool>, packed| super::State {
            mapped,
            packed,
            seen: (u64::MAX, 0),
            pooled: Vec::new(),
            own: false,
        };
        assert!(super::backed(&state(vec![true, true], false), 0), "no packed levels");
        assert!(!super::backed(&state(vec![true, true], false), 3), "packed levels not backed");
        assert!(super::backed(&state(vec![true, true], true), 3));
        assert!(!super::backed(&state(vec![true, false], true), 3));
    }

    #[test]
    fn tiles_in_order_make_runs() {
        assert_eq!(super::runs(&[]), vec![]);
        assert_eq!(super::runs(&[4, 5, 6, 9, 10, 2]), vec![(4, 3), (9, 2), (2, 1)]);
    }

    #[test]
    fn the_pool_hands_out_tiles_of_one_heap_and_takes_them_back() {
        use super::pool::Free;
        let mut free = Free { most: 2, ..Free::default() };
        assert_eq!(free.take(0), None);
        assert_eq!(free.take(super::CHUNK + 1), None, "more than a heap");
        let (h, new, a) = free.take(1000).unwrap();
        assert_eq!((h, new, a.len(), a[0]), (0, true, 1000, 0));
        // The first heap has 24 left: a second heap is made.
        let (h, new, b) = free.take(100).unwrap();
        assert_eq!((h, new, b[0]), (1, true, 0));
        let (h, new, c) = free.take(24).unwrap();
        assert_eq!((h, new, c[0]), (0, false, 1000));
        // Full: no third heap.
        assert_eq!(free.take(1000), None);
        free.give(0, &a[10..20]);
        let (h, _, d) = free.take(10).unwrap();
        assert_eq!((h, d[0], d[9]), (0, 10, 19), "the lowest free first");
        assert_eq!(free.counts(), (super::CHUNK as u64 - 100, 2 * super::CHUNK as u64));
        free.unmade();
        assert_eq!(free.most, 1);
    }

    #[test]
    fn the_pool_size_is_whole_heaps_of_the_setting() {
        use super::pool::{size, size_for};
        let heap = 64 << 20;
        let gb = 1u64 << 30;
        assert_eq!(size(None, 8 * gb), None);
        assert_eq!(size(Some("0"), 8 * gb), None);
        assert_eq!(size(Some("yes"), 8 * gb), None);
        assert_eq!(size(Some("1"), 8 * gb), Some(4 * gb));
        assert_eq!(size(Some("100"), 8 * gb), Some(heap), "rounded down to whole heaps");
        assert_eq!(size(Some("2"), 8 * gb), Some(heap), "at least one");
        assert_eq!(size_for(None, 8 * gb, true), Some(4 * gb), "caps default enables pool");
        assert_eq!(size_for(Some("0"), 8 * gb, true), None, "explicit 0 overrides caps default");
    }

    #[test]
    fn mip0_clamps_under_critical_vram_pressure() {
        let mapped = [false, false, false];
        let held = [true, true, true];
        assert_eq!(select_mips(3, &mapped, &held, false), vec![0, 1, 2]);
        assert_eq!(select_mips(3, &mapped, &held, true), vec![1, 2]);
        // Single standard mip is never dropped (otherwise nothing maps).
        assert_eq!(select_mips(1, &[false], &[true], true), vec![0]);
        // Once pressure clears, mip 0 maps on the next grow.
        let after = [false, true, true];
        assert_eq!(select_mips(3, &after, &held, false), vec![0]);
    }
    use super::*;
    use victory_formats::texture::{Desc, Dimension, Swizzle};

    fn layout(swizzle: u32, mips: u32) -> Layout {
        Layout::new(&Desc {
            dimension: Dimension::Tex2d,
            width: 512,
            height: 512,
            depth: 1,
            mips,
            element_bytes: 4,
            block: 1,
            samples: 1,
            swizzle: Swizzle(swizzle),
        })
        .expect("a valid layout")
    }

    /// A texture looks again only for remaps of its own memory; adjacent
    /// remaps merge and still count. Addresses far from any other test's.
    #[test]
    fn only_remaps_of_its_memory_are_looked_at() {
        let base = 0x7ff0_0000_0000usize;
        let since = MAPS.load(Relaxed);
        remapped(base, 0x10000);
        remapped(base + 0x10000, 0x10000);
        assert!(remapped_since(since, base + 0x8000, base + 0x9000).0);
        assert!(remapped_since(since, base + 0x18000, base + 0x19000).0);
        assert!(!remapped_since(since, base + 0x40000, base + 0x50000).0);
        let (_, last) = remapped_since(since, base + 0x40000, base + 0x50000);
        assert!(!remapped_since(last, base, base + 0x20000).0);
    }

    #[test]
    fn level_spans_cover_the_slice_without_overlap() {
        // 64 KiB standard swizzle (mode 9) and 4 KiB (mode 5).
        for swizzle in [9, 5] {
            let l = layout(swizzle, 10);
            let spans = spans(&l);
            assert_eq!(spans.len(), 10);
            let mut distinct: Vec<_> = spans.clone();
            distinct.sort_unstable();
            distinct.dedup();
            let covered: u64 = distinct.iter().map(|(s, e)| e - s).sum();
            assert_eq!(covered, l.slice_size, "mode {swizzle}");
            for w in distinct.windows(2) {
                assert!(w[0].1 <= w[1].0, "mode {swizzle}: {w:?}");
            }
            // The largest level is the largest span.
            let biggest = spans.iter().map(|(s, e)| e - s).max();
            assert_eq!(Some(spans[0].1 - spans[0].0), biggest, "mode {swizzle}");
        }
    }

    #[test]
    fn a_level_counts_held_only_where_its_memory_is_mapped() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        let l = layout(9, 10);
        let spans = spans(&l);
        // SAFETY: a reserved range for the test, freed below.
        let base = unsafe { VirtualAlloc(std::ptr::null(), l.slice_size as usize, MEM_RESERVE, PAGE_READWRITE) };
        assert!(!base.is_null());
        // Commit everything but the largest level.
        // SAFETY: inside the reservation.
        let c = unsafe { VirtualAlloc(base, spans[0].0 as usize, MEM_COMMIT, PAGE_READWRITE) };
        assert!(!c.is_null());
        let held = held(base.cast(), &l);
        assert!(!held[0]);
        assert!(held[1..].iter().all(|&h| h), "{held:?}");
        // SAFETY: freeing the reservation above.
        unsafe { VirtualFree(base, 0, MEM_RELEASE) };
    }

    #[test]
    fn levels_a_disk_load_left_without_bytes_are_held() {
        use crate::watch::PAGE;
        struct Zeros(usize);
        impl crate::lazy::Source for Zeros {
            fn size(&self) -> usize {
                self.0
            }
            fn whole(&self) -> bool {
                false
            }
            fn read(&self, _: usize, out: &mut [u8]) -> bool {
                out.fill(0);
                true
            }
        }
        let l = layout(9, 10);
        let pages = (l.slice_size as usize).div_ceil(PAGE);
        let p = crate::watch::tests::pool(pages);
        let load = crate::lazy::Load::new(Box::new(Zeros(pages * PAGE)));
        assert_eq!(crate::watch::title_memory_lazy_run(&load, p, pages, 0), pages);
        // No access reaches them now, yet they hold the load's bytes.
        assert!(!crate::texture::committed(p as *const u8, PAGE));
        let held = held(p as *const u8, &l);
        assert!(held.iter().all(|&h| h), "{held:?}");
    }
}
