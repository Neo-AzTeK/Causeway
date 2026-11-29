//! Host textures backed only where the title holds their levels (problem
//! `placed-texture-slots`, `docs/memory-design.md`).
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
    state: std::sync::Mutex<State>,
}

struct State {
    /// Per standard level: backed.
    mapped: Vec<bool>,
    /// [`MAPS`] and the time ([`crate::resource`]'s clock, ms) last looked.
    seen: (u64, u64),
}

/// What [`Tiles::grow`] backed: a heap of `bytes`.
pub(crate) struct Grown {
    pub(crate) heap: ID3D12Heap,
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
            state: std::sync::Mutex::new(State { mapped: vec![false; packed_first as usize], seen: (u64::MAX, 0) }),
        })
    }

    /// Whether [`Tiles::grow`] would look at the levels at `now_ms`: some
    /// not backed, and a remap since it last looked, or [`LOOK_AGAIN_MS`].
    pub(crate) fn due(&self, now_ms: u64) -> bool {
        if self.done.load(Relaxed) {
            return false;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if now_ms.saturating_sub(state.seen.1) >= LOOK_AGAIN_MS {
            return true;
        }
        if state.seen.0 == MAPS.load(Relaxed) {
            return false;
        }
        let start = self.memory;
        let end = start.saturating_add((u64::from(self.layout.slices.max(1)) * self.layout.slice_size) as usize);
        let (touched, last) = remapped_since(state.seen.0, start, end);
        // Remaps elsewhere: nothing to look at for them.
        if !touched {
            state.seen.0 = last;
        }
        touched
    }

    /// Backs the levels the title holds now and that are not backed yet,
    /// the packed ones too the first time, with a heap of their own mapped
    /// on `queue` (before anything it runs next): resident unless
    /// `not_resident`. `None` if nothing new, or nothing looked at: at most
    /// once per remap ([`remapped`]) or [`LOOK_AGAIN_MS`], unless `first`.
    pub(crate) fn grow(
        &self,
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        resource: &ID3D12Resource,
        now_ms: u64,
        first: bool,
        not_resident: bool,
    ) -> Option<Grown> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.mapped.iter().all(|&m| m) && !first {
            return None;
        }
        let maps = MAPS.load(Relaxed);
        if !first && state.seen.0 == maps && now_ms.saturating_sub(state.seen.1) < LOOK_AGAIN_MS {
            return None;
        }
        // Seen before looking: a remap after this is looked at next time.
        state.seen = (maps, now_ms);
        let looking = std::time::Instant::now();
        let held = held(self.memory as *const u8, &self.layout);
        LOOKS[0].fetch_add(1, Relaxed);
        LOOKS[1].fetch_add(looking.elapsed().as_micros() as u64, Relaxed);
        let new: Vec<u32> =
            (0..self.packed_first).filter(|&m| !state.mapped[m as usize] && held[m as usize]).collect();
        let packed = first && self.packed_tiles > 0;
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
        let heap = make_heap(device, bytes, not_resident)?;
        let flags = vec![D3D12_TILE_RANGE_FLAG_NONE; counts.len()];
        // SAFETY: as many regions as sizes, as many ranges as flags, starts
        // and counts; the heap holds every tile they name.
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
        if state.mapped.iter().all(|&m| m) {
            self.done.store(true, Relaxed);
        }
        Some(Grown { heap, bytes })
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
