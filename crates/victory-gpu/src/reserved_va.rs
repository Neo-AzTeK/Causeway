//! Tier 2 hardware GPU page table backed by a single `2^40`-byte D3D12
//! Reserved Buffer (`caps::reserved_address_space`).
//!
//! Any adapter with Tiled Resources Tier 2+ and at least 40 bits of GPU VA
//! per resource can map 64 KiB title pages directly into one sparse buffer via
//! batched `UpdateTileMappings`. Unmapped pages read zero and drop writes in
//! hardware without software page-table lookups or shader misses.

#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::sync::{Mutex, OnceLock};

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D12::*;
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};

use crate::caps::{Caps, TITLE_ADDRESS_BITS, memory_plan, reserved_address_space};
#[cfg(windows)]
use crate::vmm::{GpuMemoryBackend, PAGE_SIZE, PageHome};

/// Tile size of the reserved buffer (64 KiB, matching [`crate::vmm::PAGE_SIZE`]).
pub const TILE_SIZE: u64 = 64 * 1024;
/// Number of 64 KiB tiles per backing heap (64 MiB per heap).
pub const CHUNK_TILES: u32 = 1024;
/// Virtual address span covered by the single reserved buffer (`2^40` bytes).
pub const ADDRESS_SPAN: u64 = 1u64 << TITLE_ADDRESS_BITS;

/// Computes the maximum number of 64 MiB backing heaps for a given VRAM budget
/// (half the budget, at least one heap).
pub fn max_heaps_for_budget(budget: u64) -> usize {
    let heap_bytes = u64::from(CHUNK_TILES) * TILE_SIZE;
    ((budget / 2) / heap_bytes).max(1) as usize
}

/// Pure free-list allocator across up to `max_heaps` 64 MiB heaps.
#[derive(Debug, Default)]
struct FreeTiles {
    heaps: Vec<Vec<u32>>,
    max_heaps: usize,
}

impl FreeTiles {
    fn new(max_heaps: usize) -> Self {
        Self { heaps: Vec::new(), max_heaps: max_heaps.max(1) }
    }

    /// Allocates one tile: `(heap_idx, is_new_heap, tile_in_heap)`.
    fn take_one(&mut self) -> Option<(usize, bool, u32)> {
        if let Some(h) = self.heaps.iter().position(|f| !f.is_empty()) {
            let t = self.heaps[h].pop().unwrap();
            return Some((h, false, t));
        }
        if self.heaps.len() < self.max_heaps {
            // Push descending so pop() yields 0, 1, 2, ... in ascending order
            // for maximal run coalescing.
            let mut free: Vec<u32> = (1..CHUNK_TILES).rev().collect();
            free.shrink_to_fit();
            self.heaps.push(free);
            return Some((self.heaps.len() - 1, true, 0));
        }
        None
    }

    fn rollback_new_heap(&mut self) {
        self.heaps.pop();
        self.max_heaps = self.heaps.len();
    }

    fn give_one(&mut self, heap_idx: usize, tile: u32) {
        if let Some(f) = self.heaps.get_mut(heap_idx) {
            f.push(tile);
        }
    }

    fn allocated_heaps(&self) -> usize {
        self.heaps.len()
    }
}

/// Coalesces `(res_tile, heap_tile)` pairs sorted by `res_tile` into contiguous
/// `(res_start, heap_start, count)` runs so `UpdateTileMappings` submits
/// minimal region/range counts.
fn coalesce_map_runs(mut pairs: Vec<(u32, u32)>) -> Vec<(u32, u32, u32)> {
    pairs.sort_unstable_by_key(|&(r, _)| r);
    let mut out: Vec<(u32, u32, u32)> = Vec::new();
    for (r, h) in pairs {
        match out.last_mut() {
            Some((rs, hs, c)) if *rs + *c == r && *hs + *c == h => *c += 1,
            _ => out.push((r, h, 1)),
        }
    }
    out
}

/// Coalesces `res_tile` indices into contiguous `(res_start, count)` runs.
fn coalesce_unmap_runs(mut tiles: Vec<u32>) -> Vec<(u32, u32)> {
    tiles.sort_unstable();
    tiles.dedup();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for t in tiles {
        match out.last_mut() {
            Some((s, c)) if *s + *c == t => *c += 1,
            _ => out.push((t, 1)),
        }
    }
    out
}

#[cfg(windows)]
#[derive(Default)]
struct State {
    /// Mapped resource tile index -> `(heap_idx, heap_tile)`.
    mapped: HashMap<u32, (usize, u32)>,
    free: FreeTiles,
    heaps: Vec<ID3D12Heap>,
    /// Queued mappings: `(res_tile, heap_idx, heap_tile)`.
    pending_maps: Vec<(u32, usize, u32)>,
    /// Queued unmappings: `res_tile`.
    pending_unmaps: Vec<u32>,
}

// SAFETY: D3D12 heaps are free-threaded; all other fields are plain data.
#[cfg(windows)]
unsafe impl Send for State {}

/// Stock D3D12 Tier 2 `2^40` Reserved Buffer backend implementing
/// [`crate::vmm::GpuMemoryBackend`].
#[cfg(windows)]
pub struct ReservedBufferBackend {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    buffer: ID3D12Resource,
    gpu_va: u64,
    state: Mutex<State>,
}

// SAFETY: D3D12 device, queue, and resource interfaces are thread-safe when
// command queue mutations are serialized by `state`.
#[cfg(windows)]
// SAFETY: see the invariants above: the D3D12 objects are free-threaded and
// mutation is serialized by `state`.
unsafe impl Send for ReservedBufferBackend {}
#[cfg(windows)]
// SAFETY: as for `Send`.
unsafe impl Sync for ReservedBufferBackend {}

#[cfg(windows)]
impl ReservedBufferBackend {
    /// Creates a `2^40`-byte reserved buffer backend if `caps` allow
    /// [`reserved_address_space`] and the host accepts the reservation.
    pub fn new(device: ID3D12Device, queue: ID3D12CommandQueue, caps: &Caps) -> Option<Self> {
        if reserved_address_space(caps).is_err() {
            return None;
        }
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: ADDRESS_SPAN,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain D3D12 reserved buffer creation.
        let res = crate::ledger::probe(|| unsafe {
            device.CreateReservedResource(&desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer)
        });
        let buffer = match (res, buffer) {
            (Ok(()), Some(b)) => b,
            (err, _) => {
                tracing::warn!(error = ?err.err(), "tier-2 reserved address space refused by device");
                return None;
            }
        };
        // SAFETY: valid D3D12 buffer resource.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        let budget = memory_plan(caps).budget;
        let max_heaps = max_heaps_for_budget(budget);
        tracing::info!(
            span_gb = ADDRESS_SPAN >> 30,
            max_pool_mb = (max_heaps as u64 * u64::from(CHUNK_TILES) * TILE_SIZE) >> 20,
            gpu_va = format_args!("{gpu_va:#x}"),
            "tier-2 reserved buffer address space initialized"
        );
        Some(Self {
            device,
            queue,
            buffer,
            gpu_va,
            state: Mutex::new(State { free: FreeTiles::new(max_heaps), ..State::default() }),
        })
    }

    pub fn buffer(&self) -> &ID3D12Resource {
        &self.buffer
    }

    pub fn gpu_va(&self) -> u64 {
        self.gpu_va
    }

    pub fn is_mapped(&self, addr: u64) -> bool {
        if addr >= ADDRESS_SPAN {
            return false;
        }
        let tile = (addr / PAGE_SIZE) as u32;
        self.state.lock().unwrap_or_else(|e| e.into_inner()).mapped.contains_key(&tile)
    }

    pub fn mapped_bytes(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).mapped.len() as u64 * TILE_SIZE
    }

    pub fn pool_bytes(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).free.allocated_heaps() as u64
            * u64::from(CHUNK_TILES)
            * TILE_SIZE
    }

    fn create_backing_heap(&self) -> Option<ID3D12Heap> {
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: u64::from(CHUNK_TILES) * TILE_SIZE,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: TILE_SIZE,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain heap creation.
        let made = crate::ledger::probe(|| unsafe { self.device.CreateHeap(&desc, &mut heap) });
        if made.is_ok() { heap } else { None }
    }
}

#[cfg(windows)]
impl GpuMemoryBackend for ReservedBufferBackend {
    fn map_pages(&self, base_addr: u64, pages: usize, _home: PageHome) -> bool {
        if pages == 0 {
            return true;
        }
        let Some(end) = base_addr.checked_add(pages as u64 * PAGE_SIZE) else {
            return false;
        };
        if end > ADDRESS_SPAN {
            return false;
        }
        let first = (base_addr / PAGE_SIZE) as u32;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..pages as u32 {
            let tile = first + i;
            if s.mapped.contains_key(&tile) {
                continue;
            }
            let Some((heap_idx, is_new, heap_tile)) = s.free.take_one() else {
                return false;
            };
            if is_new {
                match self.create_backing_heap() {
                    Some(heap) => s.heaps.push(heap),
                    None => {
                        s.free.rollback_new_heap();
                        return false;
                    }
                }
            }
            s.mapped.insert(tile, (heap_idx, heap_tile));
            s.pending_maps.push((tile, heap_idx, heap_tile));
        }
        true
    }

    fn unmap_pages(&self, base_addr: u64, pages: usize) -> bool {
        if pages == 0 {
            return true;
        }
        let Some(end) = base_addr.checked_add(pages as u64 * PAGE_SIZE) else {
            return false;
        };
        if end > ADDRESS_SPAN {
            return false;
        }
        let first = (base_addr / PAGE_SIZE) as u32;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..pages as u32 {
            let tile = first + i;
            if let Some((heap_idx, heap_tile)) = s.mapped.remove(&tile) {
                s.free.give_one(heap_idx, heap_tile);
                s.pending_unmaps.push(tile);
            }
        }
        true
    }

    fn flush_mappings(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.pending_unmaps.is_empty() {
            let unmaps = std::mem::take(&mut s.pending_unmaps);
            let runs = coalesce_unmap_runs(unmaps);
            let coords: Vec<D3D12_TILED_RESOURCE_COORDINATE> = runs
                .iter()
                .map(|&(start, _)| D3D12_TILED_RESOURCE_COORDINATE { X: start, Y: 0, Z: 0, Subresource: 0 })
                .collect();
            let sizes: Vec<D3D12_TILE_REGION_SIZE> = runs
                .iter()
                .map(|&(_, count)| D3D12_TILE_REGION_SIZE { NumTiles: count, ..Default::default() })
                .collect();
            let total: u32 = runs.iter().map(|&(_, c)| c).sum();
            let flags = [D3D12_TILE_RANGE_FLAG_NULL];
            let counts = [total];
            // SAFETY: region/range counts match and `self.buffer` is a valid reserved buffer.
            unsafe {
                self.queue.UpdateTileMappings(
                    &self.buffer,
                    coords.len() as u32,
                    Some(coords.as_ptr()),
                    Some(sizes.as_ptr()),
                    None,
                    1,
                    Some(flags.as_ptr()),
                    None,
                    Some(counts.as_ptr()),
                    D3D12_TILE_MAPPING_FLAG_NONE,
                );
            }
        }
        if !s.pending_maps.is_empty() {
            let maps = std::mem::take(&mut s.pending_maps);
            let mut by_heap: HashMap<usize, Vec<(u32, u32)>> = HashMap::new();
            for (res_tile, heap_idx, heap_tile) in maps {
                // Skip if unmapped before flush.
                if s.mapped.get(&res_tile) == Some(&(heap_idx, heap_tile)) {
                    by_heap.entry(heap_idx).or_default().push((res_tile, heap_tile));
                }
            }
            for (heap_idx, pairs) in by_heap {
                let Some(heap) = s.heaps.get(heap_idx) else {
                    continue;
                };
                let runs = coalesce_map_runs(pairs);
                let coords: Vec<D3D12_TILED_RESOURCE_COORDINATE> = runs
                    .iter()
                    .map(|&(rs, _, _)| D3D12_TILED_RESOURCE_COORDINATE { X: rs, Y: 0, Z: 0, Subresource: 0 })
                    .collect();
                let sizes: Vec<D3D12_TILE_REGION_SIZE> = runs
                    .iter()
                    .map(|&(_, _, c)| D3D12_TILE_REGION_SIZE { NumTiles: c, ..Default::default() })
                    .collect();
                let flags = vec![D3D12_TILE_RANGE_FLAG_NONE; runs.len()];
                let starts: Vec<u32> = runs.iter().map(|&(_, hs, _)| hs).collect();
                let counts: Vec<u32> = runs.iter().map(|&(_, _, c)| c).collect();
                // SAFETY: all slices have length `runs.len()`, and `heap` holds every referenced tile.
                unsafe {
                    self.queue.UpdateTileMappings(
                        &self.buffer,
                        coords.len() as u32,
                        Some(coords.as_ptr()),
                        Some(sizes.as_ptr()),
                        heap,
                        runs.len() as u32,
                        Some(flags.as_ptr()),
                        Some(starts.as_ptr()),
                        Some(counts.as_ptr()),
                        D3D12_TILE_MAPPING_FLAG_NONE,
                    );
                }
            }
        }
    }
}

/// Whether the process should initialize the Tier 2 reserved buffer backend:
/// only when asked (`VICTORY_RESERVED_VA=1`) and `caps` allow
/// [`reserved_address_space`]. Not by default where
/// `caps::memory_backend` selects `ReservedBuffer`: a device whose caps
/// allow the `2^40`-byte reservation can still be lost creating it, with
/// no error before that to fall back on, and every later list of the run
/// fails.
pub fn wanted(caps: &Caps) -> bool {
    std::env::var("VICTORY_RESERVED_VA").ok().as_deref() == Some("1") && reserved_address_space(caps).is_ok()
}

#[cfg(windows)]
static GLOBAL: OnceLock<Option<ReservedBufferBackend>> = OnceLock::new();

#[cfg(windows)]
pub fn init(device: &ID3D12Device, queue: &ID3D12CommandQueue, caps: &Caps) -> Option<&'static ReservedBufferBackend> {
    GLOBAL
        .get_or_init(|| {
            if !wanted(caps) {
                return None;
            }
            ReservedBufferBackend::new(device.clone(), queue.clone(), caps)
        })
        .as_ref()
}

#[cfg(windows)]
pub fn global() -> Option<&'static ReservedBufferBackend> {
    GLOBAL.get().and_then(Option::as_ref)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesce_and_tile_pool_recycle_without_growing() {
        let mut pool = FreeTiles::new(2);
        let mut taken = Vec::new();
        for _ in 0..CHUNK_TILES {
            let (h, _, t) = pool.take_one().unwrap();
            assert_eq!(h, 0);
            taken.push(t);
        }
        assert_eq!(pool.allocated_heaps(), 1);
        // Return 4 tiles and re-allocate them without growing heap 1.
        for &t in &taken[0..4] {
            pool.give_one(0, t);
        }
        for _ in 0..4 {
            let (h, is_new, _) = pool.take_one().unwrap();
            assert_eq!((h, is_new), (0, false));
        }
        assert_eq!(pool.allocated_heaps(), 1);
        // Next tile grows heap 1.
        let (h, is_new, t) = pool.take_one().unwrap();
        assert_eq!((h, is_new, t), (1, true, 0));

        // Contiguous runs coalesce cleanly.
        assert_eq!(
            coalesce_map_runs(vec![(10, 0), (11, 1), (12, 2), (20, 5), (21, 7)]),
            vec![(10, 0, 3), (20, 5, 1), (21, 7, 1)]
        );
        assert_eq!(coalesce_unmap_runs(vec![5, 3, 4, 3, 10]), vec![(3, 3), (10, 1)]);
    }

    #[cfg(windows)]
    #[test]
    fn reserved_buffer_backend_maps_recycles_and_zeros_unmapped_tiles() {
        let Some(host) = crate::host::host() else {
            return;
        };
        // Only where asked: a device it loses is the one every test shares.
        if !wanted(&host.caps) {
            eprintln!("skipped: VICTORY_RESERVED_VA=1 not set");
            return;
        }
        let backend = ReservedBufferBackend::new(host.device.clone(), host.queue.clone(), &host.caps)
            .expect("device with 40-bit VA + tiled tier 2 must create reserved buffer");

        // Map a 2-page run at 8 GiB and a 1-page tile at 64 GiB.
        let a = 8u64 << 30;
        let b = 64u64 << 30;
        assert!(backend.map_pages(a, 2, PageHome::DeviceVram));
        assert!(backend.map_pages(b, 1, PageHome::DeviceVram));
        backend.flush_mappings();
        assert_eq!(backend.mapped_bytes(), 3 * TILE_SIZE);
        assert_eq!(backend.pool_bytes(), u64::from(CHUNK_TILES) * TILE_SIZE);
        assert!(backend.is_mapped(a));
        assert!(backend.is_mapped(a + TILE_SIZE));
        assert!(backend.is_mapped(b));
        assert!(!backend.is_mapped(b + TILE_SIZE));

        // Write 0xCD into tile `b`, read it back, then unmap and confirm it reads zero.
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: TILE_SIZE,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
            ..Default::default()
        };
        let make = |kind, state| {
            let mut r: Option<ID3D12Resource> = None;
            // SAFETY: `desc`, the heap properties and `r` outlive the call.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        state,
                        None,
                        &mut r,
                    )
                    .unwrap();
            }
            r.unwrap()
        };
        let upload = make(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
        let readback = make(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        // SAFETY: `upload` is a live upload buffer of `TILE_SIZE` bytes; the mapping is
        // written and unmapped here.
        unsafe {
            let mut ptr = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut ptr)).unwrap();
            std::ptr::write_bytes(ptr as *mut u8, 0xcd, TILE_SIZE as usize);
            upload.Unmap(0, None);
        }
        let list = host.new_list().unwrap();
        // SAFETY: `list` is open and its buffers are live and sized for `TILE_SIZE`.
        unsafe {
            list.gpu_op();
            list.list.CopyBufferRegion(backend.buffer(), b, &upload, 0, TILE_SIZE);
            list.list.CopyBufferRegion(&readback, 0, backend.buffer(), b, TILE_SIZE);
        }
        list.close();
        host.execute(&[&list]);
        // SAFETY: `readback` is a live readback buffer of `TILE_SIZE` bytes, idle after `execute`.
        let bytes = unsafe {
            let mut ptr = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut ptr)).unwrap();
            let v = std::slice::from_raw_parts(ptr as *const u8, TILE_SIZE as usize).to_vec();
            readback.Unmap(0, None);
            v
        };
        assert!(bytes.iter().all(|&x| x == 0xcd), "mapped tile preserves written data");

        // Unmap `b`: tiles return to pool and hardware reads zeros.
        assert!(backend.unmap_pages(b, 1));
        backend.flush_mappings();
        assert_eq!(backend.mapped_bytes(), 2 * TILE_SIZE);
        let list = host.new_list().unwrap();
        // SAFETY: `list` is open and its buffers are live and sized for `TILE_SIZE`.
        unsafe {
            list.gpu_op();
            list.list.CopyBufferRegion(&readback, 0, backend.buffer(), b, TILE_SIZE);
        }
        list.close();
        host.execute(&[&list]);
        // SAFETY: `readback` is a live readback buffer of `TILE_SIZE` bytes, idle after `execute`.
        let zeros = unsafe {
            let mut ptr = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut ptr)).unwrap();
            let v = std::slice::from_raw_parts(ptr as *const u8, TILE_SIZE as usize).to_vec();
            readback.Unmap(0, None);
            v
        };
        assert!(zeros.iter().all(|&x| x == 0), "unmapped tile reads zeros in hardware");
    }
}
