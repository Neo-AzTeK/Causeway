//! Detiling on the host GPU (`crate::texture`): the tiled bytes go
//! unchanged into an upload buffer, a compute shader gathers them into
//! linear rows in a buffer in video memory, and that buffer is copied into
//! the texture. Both buffers are the list's until it is reset, then go back
//! to a pool. Only the subresources whose tiled bytes may have changed are
//! converted.
//!
//! The shader does no tiling arithmetic: `victory_formats` gives, for each
//! subresource, a table of row and column offsets
//! (`Layout::tables`), which follow the tiled bytes in the upload buffer.
//!
//! Only root descriptors: no descriptor heap. Recorded only into the
//! runtime's own lists, so no title list's bound state changes.
//!
//! shortcut: elements under 4 bytes (the shader moves whole dwords) are
//! detiled on the CPU, and so is everything if the shader is not made.

#[cfg(feature = "diagnostics")]
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
#[cfg(feature = "diagnostics")]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Graphics::Direct3D12::*;
#[cfg(feature = "diagnostics")]
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::core::s;

use crate::host::{HostList, host};
use crate::object::This;

const SOURCE: &str = r#"
#define SIGNATURE "RootConstants(num32BitConstants=8, b0), SRV(t0), UAV(u0)"
cbuffer Parameters : register(b0) {
    uint RowDwords;
    uint Height;
    uint ElementDwords;
    uint Out;
    uint Pitch;
    uint SlicePitch;
    uint Columns;
    uint Rows;
};
ByteAddressBuffer Tiled : register(t0);
RWByteAddressBuffer Linear : register(u0);

[RootSignature(SIGNATURE)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint row = Tiled.Load(Rows + (id.z * Height + id.y) * 4);
    uint at = Out + id.z * SlicePitch + id.y * Pitch;
    if (ElementDwords == 4u || ElementDwords == 2u) {
        // A thread an element (the dispatch is sized so): one load and
        // one store of its dwords, which lie together.
        if (id.x * ElementDwords >= RowDwords) return;
        uint from = row + Tiled.Load(Columns + id.x * 4);
        if (ElementDwords == 4u) {
            Linear.Store4(at + id.x * 16, Tiled.Load4(from));
        } else {
            Linear.Store2(at + id.x * 8, Tiled.Load2(from));
        }
        return;
    }
    if (id.x >= RowDwords) return;
    uint column = Tiled.Load(Columns + (id.x / ElementDwords) * 4);
    Linear.Store(at + id.x * 4, Tiled.Load(row + column + (id.x % ElementDwords) * 4));
}
"#;

/// [`SOURCE`] with the tables in a buffer of their own (`t1`), the tiled
/// bytes read where they lie: title memory the GPU uses in place
/// ([`Plan::record`]'s `source`).
const SOURCE_APART: &str = r#"
#define SIGNATURE "RootConstants(num32BitConstants=8, b0), SRV(t0), UAV(u0), SRV(t1)"
cbuffer Parameters : register(b0) {
    uint RowDwords;
    uint Height;
    uint ElementDwords;
    uint Out;
    uint Pitch;
    uint SlicePitch;
    uint Columns;
    uint Rows;
};
ByteAddressBuffer Tiled : register(t0);
RWByteAddressBuffer Linear : register(u0);
ByteAddressBuffer Tables : register(t1);

[RootSignature(SIGNATURE)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint row = Tables.Load(Rows + (id.z * Height + id.y) * 4);
    uint at = Out + id.z * SlicePitch + id.y * Pitch;
    if (ElementDwords == 4u || ElementDwords == 2u) {
        // A thread an element (the dispatch is sized so): one load and
        // one store of its dwords, which lie together.
        if (id.x * ElementDwords >= RowDwords) return;
        uint from = row + Tables.Load(Columns + id.x * 4);
        if (ElementDwords == 4u) {
            Linear.Store4(at + id.x * 16, Tiled.Load4(from));
        } else {
            Linear.Store2(at + id.x * 8, Tiled.Load2(from));
        }
        return;
    }
    if (id.x >= RowDwords) return;
    uint column = Tables.Load(Columns + (id.x / ElementDwords) * 4);
    Linear.Store(at + id.x * 4, Tiled.Load(row + column + (id.x % ElementDwords) * 4));
}
"#;

/// The body of the shaders for elements of 1 or 2 bytes (R8, R8G8, R16):
/// each thread writes one dword of the row, from the elements it holds,
/// each taken out of the tiled dword it lies in. `ElementInfo` is the row's
/// width in elements << 2 | the element's bytes; `TABLES` the buffer of
/// the tables (`Tiled` or `Tables`).
const SMALL_BODY: &str = r#"
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= RowDwords) return;
    uint bytes = ElementInfo & 3u;
    uint width = ElementInfo >> 2;
    uint per = 4u / bytes;
    uint mask = bytes == 1u ? 0xFFu : 0xFFFFu;
    uint row = TABLES.Load(Rows + (id.z * Height + id.y) * 4);
    uint value = 0;
    for (uint j = 0; j < per; j++) {
        uint k = id.x * per + j;
        if (k < width) {
            uint at = row + TABLES.Load(Columns + k * 4);
            value |= ((Tiled.Load(at & ~3u) >> ((at & 3u) * 8u)) & mask) << (j * bytes * 8u);
        }
    }
    Linear.Store(Out + id.z * SlicePitch + id.y * Pitch + id.x * 4, value);
}
"#;

/// [`SOURCE`] or [`SOURCE_APART`] for elements of 1 or 2 bytes
/// ([`SMALL_BODY`]): the same signature and constants, the third one
/// `ElementInfo`.
fn small_source(apart: bool) -> String {
    let base = if apart { SOURCE_APART } else { SOURCE };
    let head = &base[..base.find("void main").expect("a main")];
    head.replace("uint ElementDwords;", "uint ElementInfo;")
        + &SMALL_BODY.replace("TABLES", if apart { "Tables" } else { "Tiled" })
}

/// Of [`Plan::record`] (diagnostics): conversions that read the tiled
/// bytes in place, and their bytes; those filled from title memory.
#[cfg(feature = "diagnostics")]
static SOURCES: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// [`SOURCES`] since the last call: (in place, MB), (filled, MB).
#[cfg(feature = "diagnostics")]
pub(crate) fn take_sources() -> [(u64, f64); 2] {
    let s = SOURCES.each_ref().map(|c| c.swap(0, std::sync::atomic::Ordering::Relaxed));
    [(s[0], s[1] as f64 / 1e6), (s[2], s[3] as f64 / 1e6)]
}

struct Subresource {
    constants: [u32; 8],
    groups: [u32; 3],
    /// The tiled bytes it reads lie in this range (others may too).
    span: (usize, usize),
    /// Of a row's tiled bytes, from its row table entry: where the first
    /// lies and where the last ends.
    columns: (usize, usize),
    /// Texel rows a row of elements stands for (a block's height); 0 where
    /// the subresource is detiled whole only (several slices, or rows its
    /// footprint does not divide evenly).
    block_rows: u32,
}

/// Rows of untouched elements a run of changed ones takes in rather than
/// end ([`Plan::runs`]).
const GAP: u32 = 8;
/// Runs a subresource is detiled in at most; past it, one from its first
/// changed row to its last.
const RUNS: usize = 8;

/// Buffers kept for the next conversion, up to this many bytes of each kind.
const IDLE: u64 = 128 << 20;
/// Larger buffers are made for one use.
const POOLED: u64 = 64 << 20;

struct Buffer {
    resource: ID3D12Resource,
    /// The mapping of an upload buffer; 0 for one in video memory.
    data: usize,
    size: u64,
}

// SAFETY: D3D12 objects are free-threaded; one list uses a buffer at a time.
unsafe impl Send for Buffer {}

/// Idle buffers: in video memory, and upload.
static POOL: Mutex<[Vec<Buffer>; 2]> = Mutex::new([Vec::new(), Vec::new()]);

/// Who holds [`POOL`] (thread id; 0 = none), where (1 = `Pooled::get`,
/// 2 = `Pooled::drop`), and since when (unix ms); who waits for it and
/// since when. The frame-loop stall parks a draw on this lock with no
/// holder in any stack dump (`docs/TODO/frame-loop-stall.md`); the watcher
/// thread this data feeds names the holder the dumps miss, or proves there
/// is none. Diagnostics builds only: the probe costs a `try_lock` and two
/// `SeqCst` stores per take, which the default build does not pay.
#[cfg(feature = "diagnostics")]
static POOL_HOLDER: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diagnostics")]
static POOL_SITE: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "diagnostics")]
static POOL_HELD_SINCE: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diagnostics")]
static POOL_WAITER: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diagnostics")]
static POOL_WAITED_SINCE: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diagnostics")]
static POOL_WAITED_LOGGED: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "diagnostics")]
fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(feature = "diagnostics")]
fn thread_id() -> u64 {
    // SAFETY: `GetCurrentThreadId` cannot fail.
    unsafe { GetCurrentThreadId() as u64 }
}

/// [`POOL`], naming holder and waiter for the watcher. Several waiters
/// overwrite each other's record; the dumps say how many park here, and
/// the watcher says whether any of them has a holder to wait for.
#[cfg(feature = "diagnostics")]
fn pool_lock(site: u32) -> PoolGuard {
    watch_pool();
    let started = Instant::now();
    let guard = match POOL.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            POOL_WAITER.store(thread_id(), Ordering::SeqCst);
            POOL_WAITED_SINCE.store(unix_ms(), Ordering::SeqCst);
            let guard = POOL.lock().unwrap_or_else(|e| e.into_inner());
            POOL_WAITER.store(0, Ordering::SeqCst);
            let waited_ms = started.elapsed().as_millis() as u64;
            if waited_ms >= 1_000 {
                tracing::warn!(waited_ms, site, "detile pool slow to take");
            }
            guard
        }
    };
    POOL_HOLDER.store(thread_id(), Ordering::SeqCst);
    POOL_SITE.store(site, Ordering::SeqCst);
    POOL_HELD_SINCE.store(unix_ms(), Ordering::SeqCst);
    PoolGuard(Some(guard))
}

/// [`POOL`], plain: without the diagnostics feature there is no probe.
#[cfg(not(feature = "diagnostics"))]
fn pool_lock(_site: u32) -> PoolGuard {
    PoolGuard(Some(POOL.lock().unwrap_or_else(|e| e.into_inner())))
}

/// The watcher: logs a wait over `SLOW` (ms) once per waiter, with the
/// holder named — or the absence of one, which points past a deadlock at a
/// lost wake or a corrupted lock word.
#[cfg(feature = "diagnostics")]
fn watch_pool() {
    const SLOW: u64 = 5_000;
    static WATCH: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    WATCH.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("detile-pool-watch".into())
            .spawn(|| loop {
                std::thread::sleep(Duration::from_millis(500));
                let waiter = POOL_WAITER.load(Ordering::SeqCst);
                if waiter == 0 {
                    POOL_WAITED_LOGGED.store(0, Ordering::SeqCst);
                    continue;
                }
                let waited = unix_ms().saturating_sub(POOL_WAITED_SINCE.load(Ordering::SeqCst));
                if waited < SLOW {
                    continue;
                }
                if POOL_WAITED_LOGGED.swap(waiter, Ordering::SeqCst) == waiter {
                    continue;
                }
                let holder = POOL_HOLDER.load(Ordering::SeqCst);
                let site = POOL_SITE.load(Ordering::SeqCst);
                if holder == 0 {
                    tracing::warn!(waiter, waited_ms = waited, site,
                        "detile pool waited on with no holder: a lost wake or a corrupted lock word");
                } else {
                    let held_ms = unix_ms().saturating_sub(POOL_HELD_SINCE.load(Ordering::SeqCst));
                    tracing::warn!(waiter, waited_ms = waited, holder, site, held_ms,
                        "detile pool waited on");
                }
            });
    });
}

/// [`POOL`]'s guard: clears the holder when it goes.
struct PoolGuard(Option<std::sync::MutexGuard<'static, [Vec<Buffer>; 2]>>);

impl std::ops::Deref for PoolGuard {
    type Target = [Vec<Buffer>; 2];
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("held until dropped")
    }
}

impl std::ops::DerefMut for PoolGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("held until dropped")
    }
}

impl Drop for PoolGuard {
    fn drop(&mut self) {
        self.0.take();
        #[cfg(feature = "diagnostics")]
        POOL_HOLDER.store(0, Ordering::SeqCst);
    }
}

/// A buffer a list holds; back to the pool when the list is reset.
pub(crate) struct Pooled(Option<Buffer>);

/// Per-list conversion buffer arena: bump-allocates upload ranges (offset
/// tables and tiled bytes) out of shared 16 MiB pooled chunks, and reuses one
/// VRAM UAV linear scratch buffer per queue (`[main, compute]`) across all
/// textures in the submission.
#[derive(Default)]
pub(crate) struct Arena {
    upload: Option<(Pooled, u64, u64)>,
    scratch: [Option<(Pooled, u64, bool)>; 2],
    retired: Vec<Pooled>,
}

impl Arena {
    const UPLOAD_CHUNK: u64 = 16 << 20;
    const SCRATCH_MIN: u64 = 4 << 20;

    fn alloc_upload(&mut self, host: &crate::host::Host, size: u64) -> Option<(*mut u8, u64)> {
        let aligned = size.max(1).next_multiple_of(256);
        if aligned > Self::UPLOAD_CHUNK / 2 {
            let p = Pooled::get(host, aligned, true)?;
            let data = p.buffer().data as *mut u8;
            // SAFETY: valid D3D12 buffer resource.
            let gpu_va = unsafe { p.buffer().resource.GetGPUVirtualAddress() };
            self.retired.push(p);
            return Some((data, gpu_va));
        }
        let need_new = self
            .upload
            .as_ref()
            .is_none_or(|(p, _, used)| used.saturating_add(aligned) > p.buffer().size);
        if need_new {
            if let Some((old, _, _)) = self.upload.take() {
                self.retired.push(old);
            }
            let p = Pooled::get(host, Self::UPLOAD_CHUNK, true)?;
            // SAFETY: valid D3D12 buffer resource.
            let gpu_va = unsafe { p.buffer().resource.GetGPUVirtualAddress() };
            self.upload = Some((p, gpu_va, 0));
        }
        let (p, gpu_va, used) = self.upload.as_mut()?;
        let off = *used;
        *used += aligned;
        // SAFETY: `off + aligned <= p.buffer().size`.
        let ptr = unsafe { (p.buffer().data as *mut u8).add(off as usize) };
        Some((ptr, *gpu_va + off))
    }

    fn acquire_scratch(
        &mut self,
        host: &crate::host::Host,
        queue_idx: usize,
        min_size: u64,
    ) -> Option<(ID3D12Resource, u64, bool)> {
        if let Some((p, gpu_va, in_copy_src)) = self.scratch[queue_idx].as_mut()
            && p.buffer().size >= min_size
        {
            let needs_uav_barrier = *in_copy_src;
            *in_copy_src = true;
            return Some((p.buffer().resource.clone(), *gpu_va, needs_uav_barrier));
        }
        if let Some((old, _, _)) = self.scratch[queue_idx].take() {
            self.retired.push(old);
        }
        let p = Pooled::get(host, min_size.max(Self::SCRATCH_MIN), false)?;
        let res = p.buffer().resource.clone();
        // SAFETY: valid D3D12 buffer resource.
        let gpu_va = unsafe { res.GetGPUVirtualAddress() };
        self.scratch[queue_idx] = Some((p, gpu_va, true));
        Some((res, gpu_va, false))
    }
}

/// Of [`Plan::record`] (diagnostics): calls, buffers made (not from the
/// pool), microseconds making them, microseconds getting both buffers,
/// microseconds filling the upload one, microseconds in all.
#[cfg(feature = "diagnostics")]
static RECORDS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// [`RECORDS`] since the last call, times in ms.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_records() -> [f64; 6] {
    let mut out = [0.0; 6];
    for (i, o) in out.iter_mut().enumerate() {
        let v = RECORDS[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64;
        *o = if i >= 2 { v / 1e3 } else { v };
    }
    out
}

#[cfg(feature = "diagnostics")]
fn note_record(i: usize, v: u64) {
    RECORDS[i].fetch_add(v, std::sync::atomic::Ordering::Relaxed);
}

/// Counts one [`Plan::record`] call and its time when dropped.
#[cfg(feature = "diagnostics")]
struct Recording(std::time::Instant);

#[cfg(feature = "diagnostics")]
impl Drop for Recording {
    fn drop(&mut self) {
        note_record(0, 1);
        note_record(5, self.0.elapsed().as_micros() as u64);
    }
}

impl Pooled {
    fn get(host: &crate::host::Host, size: u64, upload: bool) -> Option<Pooled> {
        let size = if size > POOLED {
            size
        } else {
            size.max(1 << 16).next_power_of_two()
        };
        let mut pool = pool_lock(1);
        let idle = &mut pool[usize::from(upload)];
        if let Some((i, _)) = idle
            .iter()
            .enumerate()
            .filter(|(_, b)| b.size >= size && b.size <= size.saturating_mul(4))
            .min_by_key(|(_, b)| b.size)
        {
            return Some(Pooled(Some(idle.swap_remove(i))));
        }
        drop(pool);
        #[cfg(feature = "diagnostics")]
        let making = std::time::Instant::now();
        let made = if upload {
            let (resource, data) = host.upload_buffer(size)?;
            (resource, data as usize)
        } else {
            (host.unordered_buffer(size)?, 0)
        };
        #[cfg(feature = "diagnostics")]
        {
            note_record(1, 1);
            note_record(2, making.elapsed().as_micros() as u64);
        }
        let (resource, data) = made;
        Some(Pooled(Some(Buffer {
            resource,
            data,
            size,
        })))
    }

    fn buffer(&self) -> &Buffer {
        self.0.as_ref().expect("held until dropped")
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        let Some(buffer) = self.0.take() else {
            return;
        };
        if buffer.size > POOLED {
            return;
        }
        let mut pool = pool_lock(2);
        let idle = &mut pool[usize::from(buffer.data != 0)];
        if idle.iter().map(|b| b.size).sum::<u64>() + buffer.size <= IDLE {
            idle.push(buffer);
        }
    }
}

/// What a texture's conversion needs, computed once.
pub(crate) struct Plan {
    /// Bytes of tiled memory; the tables follow them.
    tiled: usize,
    /// Elements of 1 or 2 bytes: the converters of [`small_source`].
    small: bool,
    tables: Vec<u32>,
    subresources: Vec<Subresource>,
    /// Bytes of the linear buffer.
    linear: u64,
}

impl Plan {
    /// Bytes of tiled memory the conversion reads.
    pub(crate) fn tiled(&self) -> usize {
        self.tiled
    }

    /// None: this texture is detiled on the CPU.
    pub(crate) fn new(
        layout: &victory_formats::texture::Layout,
        footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
        rows: &[u32],
        mips: u32,
        linear: u64,
    ) -> Option<Plan> {
        let element = layout.desc.element_bytes;
        let small = matches!(element, 1 | 2) && small_on();
        if !small && (element < 4 || !element.is_multiple_of(4)) {
            return None;
        }
        converter()?;
        if small {
            converter_small(false)?;
        }
        let tiled = usize::try_from(layout.size).ok()?.next_multiple_of(4);
        // The last row of the last subresource may end without its padding
        // (`texture::subresource_len`): whole dwords written past it.
        let linear = linear.next_multiple_of(4);
        let mut tables = Vec::new();
        let mut subresources = Vec::with_capacity(footprints.len());
        for (i, (footprint, &host_rows)) in footprints.iter().zip(rows).enumerate() {
            let (mip, slice) = (i as u32 % mips, i as u32 / mips);
            let t = layout.tables(mip, slice).ok()?;
            let f = footprint.Footprint;
            // Whole dwords written: a small element's row to its next one.
            let row_bytes = (u64::from(t.width) * u64::from(element)).next_multiple_of(4);
            let slice_pitch = u64::from(f.RowPitch) * u64::from(host_rows);
            let end = footprint.Offset
                + u64::from(t.depth - 1) * slice_pitch
                + u64::from(t.height - 1) * u64::from(f.RowPitch)
                + row_bytes;
            if t.height > host_rows || row_bytes > u64::from(f.RowPitch) || end > linear {
                return None;
            }
            let low = |v: &[u32]| v.iter().copied().min().unwrap_or(0) as usize;
            let high = |v: &[u32]| v.iter().copied().max().unwrap_or(0) as usize;
            let span = (
                low(&t.rows) + low(&t.columns),
                // A small element is read in its whole dword.
                (high(&t.rows) + high(&t.columns) + element.max(4) as usize).min(layout.size.next_multiple_of(4) as usize),
            );
            let columns = u32::try_from(tiled + tables.len() * 4).ok()?;
            tables.extend_from_slice(&t.columns);
            let row_table = u32::try_from(tiled + tables.len() * 4).ok()?;
            tables.extend_from_slice(&t.rows);
            let dwords = if small { (t.width * element).div_ceil(4) } else { t.width * (element / 4) };
            if small && t.width >= 1 << 30 {
                return None;
            }
            let rows_per = f.Height / t.height.max(1);
            let block_rows = if t.depth == 1 && t.height > 0 && f.Height == rows_per * t.height { rows_per } else { 0 };
            subresources.push(Subresource {
                columns: (low(&t.columns), high(&t.columns) + element.max(4) as usize),
                block_rows,
                constants: [
                    dwords,
                    t.height,
                    if small { t.width << 2 | element } else { element / 4 },
                    u32::try_from(footprint.Offset).ok()?,
                    f.RowPitch,
                    u32::try_from(slice_pitch).ok()?,
                    columns,
                    row_table,
                ],
                // A thread a dword, or an element of 2 or 4 dwords (`SOURCE`).
                groups: [if !small && matches!(element, 8 | 16) { t.width } else { dwords }.div_ceil(64), t.height, t.depth],
                span,
            });
        }
        Some(Plan {
            tiled,
            small,
            tables,
            subresources,
            linear,
        })
    }

    /// Records the conversion into `list`, one of the runtime's own, and
    /// the copy into `texture` (the host copy of `resource`), which is left
    /// in the copy destination state. Only what reads from the `dirty` byte
    /// ranges of the tiled memory (none: all of it). `fill(to, ranges)`
    /// writes those ranges of the tiled bytes at their offsets from `to`.
    /// False if the host gave no buffers.
    /// Copies `bytes`, the texture's host bytes in `footprints`' layout (a
    /// `crate::store` entry), into `texture` through a pooled upload
    /// buffer the list keeps until it is reset: no conversion. False if no
    /// buffer is had.
    pub(crate) fn upload_linear(
        list: &HostList,
        resource: This,
        texture: &ID3D12Resource,
        footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
        bytes: &[u8],
        kept: u64,
    ) -> bool {
        const COPY_DEST: u32 = 0x400;
        let Some(from) = host().and_then(|host| Pooled::get(host, bytes.len() as u64, true)) else {
            return false;
        };
        let buffer = from.buffer().resource.clone();
        // SAFETY: a mapped upload buffer at least `bytes.len()` long, the
        // list's alone until it is reset.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                from.buffer().data as *mut u8,
                bytes.len(),
            )
        };
        list.keep_pooled(from);
        crate::list::ensure_state(list, resource, COPY_DEST);
        for (i, footprint) in footprints.iter().enumerate() {
            if !crate::texture::is_kept(kept, i) {
                crate::texture::copy_region(list, texture, &buffer, i, footprint);
            }
        }
        true
    }

    // The list, the texture (title and host), its layout, what changed, the
    // queue to record on and the reader: one record each, passed as given.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &self,
        list: &HostList,
        resource: This,
        texture: &ID3D12Resource,
        footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
        dirty: Option<&[(usize, usize)]>,
        kept: u64,
        on: Option<&ID3D12GraphicsCommandList>,
        source: Option<u64>,
        fill: impl FnOnce(*mut u8, &[(usize, usize)]),
    ) -> bool {
        const COMMON: u32 = 0;
        const COPY_DEST: u32 = 0x400;
        #[cfg(feature = "diagnostics")]
        let _recording = Recording(std::time::Instant::now());
        let converter = if self.small { converter_small(false) } else { converter() };
        let (Some(host), Some(converter)) = (host(), converter) else {
            return false;
        };
        // In order, joined where they meet ([`Plan::runs`] looks them up).
        let dirty: Option<Vec<(usize, usize)>> = dirty.map(|d| {
            let mut d = d.to_vec();
            d.sort_unstable();
            d.dedup_by(|next, kept| {
                let joined = next.0 <= kept.1;
                if joined {
                    kept.1 = kept.1.max(next.1);
                }
                joined
            });
            d
        });
        // The subresources to detile, each with the runs of its rows.
        let chosen: Vec<(usize, Vec<(u32, u32)>)> = (0..self.subresources.len())
            .filter(|&i| {
                let (a, b) = self.subresources[i].span;
                !crate::texture::is_kept(kept, i)
                    && dirty.as_ref().is_none_or(|d| d.iter().any(|&(from, to)| from < b && a < to))
            })
            .map(|i| (i, self.runs(i, dirty.as_deref())))
            .filter(|(_, runs)| !runs.is_empty())
            .collect();
        if chosen.is_empty() {
            crate::list::ensure_state(list, resource, if on.is_some() { COMMON } else { COPY_DEST });
            return true;
        }
        // The ranges to read: the chosen runs' spans, merged.
        let mut ranges: Vec<(usize, usize)> = chosen
            .iter()
            .flat_map(|(i, runs)| runs.iter().map(|&run| self.run_span(*i, run)))
            .collect();
        ranges.sort_unstable();
        ranges.dedup_by(|next, kept| {
            let joined = next.0 <= kept.1;
            if joined {
                kept.1 = kept.1.max(next.1);
            }
            joined
        });
        // The tiled bytes where they lie, with the tables apart; else both
        // in one upload slice, the bytes filled from title memory.
        let apart = source.zip(if self.small { converter_small(true) } else { converter_apart() });
        let tables_at = if apart.is_some() { 0 } else { self.tiled };
        let size = (tables_at + self.tables.len() * 4) as u64;
        #[cfg(feature = "diagnostics")]
        let getting = std::time::Instant::now();
        let queue_idx = usize::from(on.is_some());
        let Some(((data, input_va), (output, output_va, needs_uav_barrier))) =
            list.with_detile_arena(|arena| {
                let up = arena.alloc_upload(host, size)?;
                let sc = arena.acquire_scratch(host, queue_idx, self.linear)?;
                Some((up, sc))
            })
        else {
            return false;
        };
        #[cfg(feature = "diagnostics")]
        let filling = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        note_record(3, filling.duration_since(getting).as_micros() as u64);
        #[cfg(feature = "diagnostics")]
        {
            let bytes: usize = ranges.iter().map(|&(a, b)| b - a).sum();
            let k = if apart.is_some() { 0 } else { 2 };
            SOURCES[k].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            SOURCES[k + 1].fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
        }
        if apart.is_none() {
            fill(data, &ranges);
        }
        #[cfg(feature = "diagnostics")]
        note_record(4, filling.elapsed().as_micros() as u64);
        // SAFETY: the upload slice holds the tables at `tables_at`, a
        // multiple of 4.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.tables.as_ptr(),
                data.add(tables_at).cast::<u32>(),
                self.tables.len(),
            );
        }
        // On a compute queue of ours (`crate::copyqueue`): the upload list's
        // prelude leaves the texture common, and it is common again after.
        let l = on.unwrap_or(&list.list);
        // SAFETY: an open list of the runtime's; live buffers, kept by the
        // list's arena (an in-place source by the caller's `Shadow::refresh`);
        // the constants and dispatches stay inside them (`new`).
        unsafe {
            if needs_uav_barrier {
                l.ResourceBarrier(&[crate::host::transition(
                    &output,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                )]);
            }
            match apart {
                Some((tiled, c)) => {
                    l.SetComputeRootSignature(&c.root);
                    l.SetPipelineState(&c.pso);
                    l.SetComputeRootShaderResourceView(1, tiled);
                    l.SetComputeRootShaderResourceView(3, input_va);
                }
                None => {
                    l.SetComputeRootSignature(&converter.root);
                    l.SetPipelineState(&converter.pso);
                    l.SetComputeRootShaderResourceView(1, input_va);
                }
            }
            l.SetComputeRootUnorderedAccessView(2, output_va);
            for (i, runs) in &chosen {
                let s = &self.subresources[*i];
                for &(from, to) in runs {
                    let mut constants = s.constants;
                    // The tables' offsets, from their own buffer's start.
                    constants[6] -= (self.tiled - tables_at) as u32;
                    constants[7] -= (self.tiled - tables_at) as u32;
                    // A run starts its output and its row table at its
                    // first row.
                    constants[3] += from * constants[4];
                    constants[7] += from * 4;
                    l.SetComputeRoot32BitConstants(0, 8, constants.as_ptr().cast(), 0);
                    let [x, _, z] = s.groups;
                    l.Dispatch(x, to - from, z);
                }
            }
            l.ResourceBarrier(&[crate::host::transition(
                &output,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
        }
        if on.is_some() {
            crate::list::ensure_state(list, resource, COMMON);
            // SAFETY: an open list; a live texture, common at this point.
            unsafe {
                l.ResourceBarrier(&[crate::host::transition(
                    texture,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )])
            };
        } else {
            crate::list::ensure_state(list, resource, COPY_DEST);
        }
        for (i, runs) in &chosen {
            let footprint = &footprints[*i];
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: *i as u32,
                },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(&output) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: *footprint,
                },
            };
            let s = &self.subresources[*i];
            let f = footprint.Footprint;
            for &(top, bottom) in runs {
                // A run of rows: the texel rows its blocks stand for, the
                // last one to the footprint's end as a whole copy goes.
                let rows = if (top, bottom) == (0, s.constants[1]) {
                    None
                } else {
                    let end = if bottom == s.constants[1] { f.Height } else { bottom * s.block_rows };
                    Some(D3D12_BOX { left: 0, top: top * s.block_rows, front: 0, right: f.Width, bottom: end, back: f.Depth })
                };
                let y = rows.map_or(0, |b| b.top);
                // SAFETY: an open list; both locations name live resources;
                // the box lies inside the footprint.
                unsafe { l.CopyTextureRegion(&to, 0, y, 0, &from, rows.as_ref().map(|b| b as *const _)) };
            }
        }
        if on.is_some() {
            // SAFETY: as above.
            unsafe {
                l.ResourceBarrier(&[crate::host::transition(
                    texture,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COMMON,
                )])
            };
        }
        true
    }
}

impl Plan {
    /// The runs of rows `[from, to)` of subresource `i` to detile: those
    /// whose tiled bytes reach a range of `dirty` (in order, apart), joined
    /// over gaps of up to [`GAP`] rows; all of them where `dirty` is `None`
    /// or the subresource is detiled whole only. None where no row's bytes
    /// changed.
    fn runs(&self, i: usize, dirty: Option<&[(usize, usize)]>) -> Vec<(u32, u32)> {
        let s = &self.subresources[i];
        let height = s.constants[1];
        let whole = vec![(0, height)];
        let Some(dirty) = dirty.filter(|_| s.block_rows != 0) else {
            return whole;
        };
        let at = (s.constants[7] as usize).wrapping_sub(self.tiled) / 4;
        let Some(rows) = self.tables.get(at..at.saturating_add(height as usize)) else {
            return whole;
        };
        let (low, high) = s.columns;
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for (y, &row) in (0u32..).zip(rows) {
            let (a, b) = (row as usize + low, row as usize + high);
            let k = dirty.partition_point(|&(_, end)| end <= a);
            if !dirty.get(k).is_some_and(|&(start, _)| start < b) {
                continue;
            }
            match runs.last_mut() {
                Some(run) if y <= run.1 + GAP => run.1 = y + 1,
                _ => runs.push((y, y + 1)),
            }
        }
        if runs.len() > RUNS {
            runs = vec![(runs[0].0, runs[runs.len() - 1].1)];
        }
        runs
    }

    /// The tiled bytes rows `[from, to)` of subresource `i` read lie in
    /// this range (others may too).
    fn run_span(&self, i: usize, (from, to): (u32, u32)) -> (usize, usize) {
        let s = &self.subresources[i];
        if (from, to) == (0, s.constants[1]) {
            return s.span;
        }
        let at = (s.constants[7] as usize).wrapping_sub(self.tiled) / 4;
        let rows = &self.tables[at + from as usize..at + to as usize];
        let low = rows.iter().copied().min().unwrap_or(0) as usize;
        let high = rows.iter().copied().max().unwrap_or(0) as usize;
        (low + s.columns.0, (high + s.columns.1).min(self.tiled))
    }
}

struct Converter {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Converter {}
// SAFETY: as above.
unsafe impl Sync for Converter {}

fn converter() -> Option<&'static Converter> {
    static MADE: std::sync::OnceLock<Option<Converter>> = std::sync::OnceLock::new();
    MADE.get_or_init(|| match compile() {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!(error = %e, "textures are detiled on the CPU: no detiling shader");
            None
        }
    })
    .as_ref()
}

/// The converter of [`SOURCE_APART`]: made on first use (only where title
/// memory is used in place).
fn converter_apart() -> Option<&'static Converter> {
    static MADE: std::sync::OnceLock<Option<Converter>> = std::sync::OnceLock::new();
    MADE.get_or_init(|| {
        let device = &host()?.device;
        match crate::rootsig::compute_pipeline(device, SOURCE_APART, s!("detile apart"), 0, "detiling shader, tables apart") {
            Ok((root, pso)) => Some(Converter { root, pso }),
            Err(e) => {
                tracing::warn!(error = %e, "textures in place are detiled from a copy: no detiling shader with tables apart");
                None
            }
        }
    })
    .as_ref()
}

/// Whether elements of 1 or 2 bytes are detiled on the GPU: enabled by
/// default on compute-capable hosts unless `VICTORY_SMALL_DETILE=0`.
/// Always in tests, which compare both ways.
fn small_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(test) || *ON.get_or_init(|| std::env::var("VICTORY_SMALL_DETILE").ok().as_deref() != Some("0"))
}

/// The converters of [`small_source`] (`apart`: tables in their own
/// buffer), made on first use.
fn converter_small(apart: bool) -> Option<&'static Converter> {
    static MADE: [std::sync::OnceLock<Option<Converter>>; 2] = [const { std::sync::OnceLock::new() }; 2];
    MADE[usize::from(apart)]
        .get_or_init(|| {
            let device = &host()?.device;
            let source = small_source(apart);
            match crate::rootsig::compute_pipeline(device, &source, s!("detile small"), 0, "detiling shader, small elements") {
                Ok((root, pso)) => Some(Converter { root, pso }),
                Err(e) => {
                    tracing::warn!(error = %e, apart, "textures of 1- and 2-byte elements are detiled on the CPU: no shader for them");
                    None
                }
            }
        })
        .as_ref()
}

fn compile() -> windows::core::Result<Converter> {
    let device = &host().ok_or_else(windows::core::Error::empty)?.device;
    let (root, pso) = crate::rootsig::compute_pipeline(device, SOURCE, s!("detile"), 0, "detiling shader")?;
    crate::host::name(&pso, || NAME.into());
    Ok(Converter { root, pso })
}

/// The detiling pipeline's name in a frame capture (`crate::replay`).
pub(crate) const NAME: &str = "victory: detiling";

/// The detiling shader's code, as its pipeline is made from it: a capture
/// made before pipelines were named knows it by these bytes.
#[cfg(feature = "diagnostics")]
pub(crate) fn code() -> Option<Vec<u8>> {
    crate::rootsig::compile_compute(SOURCE, s!("detile"), 0, "detiling shader").ok()
}

/// Of one dispatch of the detiling shader: what it reads or writes outside
/// its buffers (the shader checks nothing, so any of these hangs or faults
/// the card), and table words that could not be checked.
#[cfg(any(test, feature = "diagnostics"))]
#[derive(Debug, Default)]
pub(crate) struct Reach {
    pub(crate) outside: Vec<String>,
    pub(crate) unknown: Vec<String>,
}

/// [`Reach`] of one dispatch: `constants` and `groups` as dispatched,
/// `input` and `output` the bytes its two root views reach (from their
/// address to their buffer's end), `word(at)` the input's dword at byte `at`
/// (None: not known).
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn outside(
    constants: &[u32; 8],
    groups: [u32; 3],
    input: u64,
    output: u64,
    mut word: impl FnMut(u64) -> Option<u32>,
) -> Reach {
    let [row_dwords, height, element, out, pitch, slice_pitch, columns, rows] = constants.map(u64::from);
    let [_, gy, gz] = groups.map(u64::from);
    let mut bad = Vec::new();
    if element == 0 {
        bad.push("ElementDwords is 0".into());
        return Reach { outside: bad, unknown: Vec::new() };
    }
    let column_words = row_dwords.div_ceil(element);
    let row_words = gz * gy.min(height);
    for (what, at, n) in [("column table", columns, column_words), ("row table", rows, row_words)] {
        if at + 4 * n > input {
            bad.push(format!("the {what} ({n} words at {at:#x}) runs past the input's end ({input:#x})"));
        }
    }
    if gy > height {
        bad.push(format!("{gy} groups down for {height} rows: rows past the table are read"));
    }
    if row_dwords > 0 && gy > 0 && gz > 0 {
        let end = out + (gz - 1) * slice_pitch + (gy - 1) * pitch + row_dwords * 4;
        if end > output {
            bad.push(format!("writes up to {end:#x}, past the output's end ({output:#x})"));
        }
    }
    if !bad.is_empty() {
        return Reach { outside: bad, unknown: Vec::new() };
    }
    // Every read is row + column + a dword of the element: the largest of
    // each table bounds them all.
    let mut unknown = Vec::new();
    let mut most = |what: &str, at: u64, n: u64, lost: &mut Vec<String>| {
        let mut high: Option<(u64, u32)> = None;
        let mut lost_words = Vec::new();
        for i in 0..n {
            match word(at + 4 * i) {
                Some(w) if high.is_none_or(|h| w > h.1) => high = Some((i, w)),
                Some(_) => {}
                None => lost_words.push(i),
            }
        }
        if !lost_words.is_empty() {
            let first: Vec<String> = lost_words.iter().take(4).map(u64::to_string).collect();
            lost.push(format!(
                "{} of the {n} words of the {what} at {at:#x} are not in the capture (word {})",
                lost_words.len(),
                first.join(", ")
            ));
        }
        high
    };
    let column = most("column table", columns, column_words, &mut unknown);
    let row = most("row table", rows, row_words, &mut unknown);
    if let (Some((ci, c)), Some((ri, r))) = (column, row) {
        let end = u64::from(r) + u64::from(c) + element * 4;
        if end > input {
            bad.push(format!(
                "row word {ri} ({r:#x}) + column word {ci} ({c:#x}) reads up to {end:#x}, past the input's end ({input:#x})"
            ));
        }
    }
    Reach { outside: bad, unknown }
}

#[cfg(test)]
mod tests {
    /// A dispatch whose tables stay inside its input passes; a table word
    /// past the input's end, or one the capture lacks, is named.
    #[test]
    fn a_dispatch_reading_outside_its_input_is_named() {
        // 2 elements of 2 dwords a row, 3 rows, 1 slice; tables after 64 bytes.
        let constants = [4, 3, 2, 0, 16, 48, 64, 72];
        let mut words = std::collections::HashMap::from([(64, 0), (68, 8), (72, 0), (76, 16), (80, 32)]);
        let ok = super::outside(&constants, [1, 3, 1], 84, 48, |at| words.get(&at).copied());
        assert!(ok.outside.is_empty() && ok.unknown.is_empty(), "{ok:?}");
        words.insert(80, 0x4000);
        let far = super::outside(&constants, [1, 3, 1], 84, 48, |at| words.get(&at).copied());
        assert!(far.outside.iter().any(|b| b.contains("row word 2 (0x4000)")), "{far:?}");
        words.remove(&76);
        let lost = super::outside(&constants, [1, 3, 1], 84, 48, |at| words.get(&at).copied());
        assert!(lost.unknown.iter().any(|b| b.contains("1 of the 3 words of the row table") && b.contains("(word 1)")), "{lost:?}");
        let short = super::outside(&constants, [1, 3, 1], 76, 48, |_| Some(0));
        assert!(short.outside.iter().any(|b| b.contains("row table")), "{short:?}");
        let wide = super::outside(&constants, [1, 3, 1], 84, 40, |_| Some(0));
        assert!(wide.outside.iter().any(|b| b.contains("past the output's end")), "{wide:?}");
    }

    /// The detiling shader builds with whichever compiler the host has
    /// (under Wine's, textures were detiled on the CPU).
    #[test]
    fn detiling_shader_builds() {
        if super::host().is_none() {
            return; // no host GPU here
        }
        assert!(super::converter().is_some());
    }

    /// The same tiled bytes detile to the same texels read where they lie
    /// (`source`, tables apart) as filled into the upload buffer, and both
    /// as the CPU detiles them.
    #[test]
    fn tiled_bytes_read_where_they_lie_detile_as_filled_ones_do() {
        gpu_detile_as_the_cpu(windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT, 4, 64, 64);
    }

    /// The same for elements of 8 and 16 bytes, which a thread moves whole.
    #[test]
    fn wide_elements_detile_on_the_gpu_as_the_cpu_does() {
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32G32_UINT, DXGI_FORMAT_R32G32B32A32_UINT};
        gpu_detile_as_the_cpu(DXGI_FORMAT_R32G32_UINT, 8, 70, 33);
        gpu_detile_as_the_cpu(DXGI_FORMAT_R32G32B32A32_UINT, 16, 65, 20);
    }

    /// The same for elements of 1 and 2 bytes, rows not a whole number of
    /// dwords long (the CPU detiled these before).
    #[test]
    fn small_elements_detile_on_the_gpu_as_the_cpu_does() {
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8_UINT, DXGI_FORMAT_R16_UINT};
        gpu_detile_as_the_cpu(DXGI_FORMAT_R8_UINT, 1, 62, 40);
        gpu_detile_as_the_cpu(DXGI_FORMAT_R16_UINT, 2, 61, 33);
        gpu_detile_as_the_cpu(DXGI_FORMAT_R8_UINT, 1, 256, 128);
    }

    /// A texture detiled whole, then with a few of its tiled bytes changed:
    /// only the rows those bytes reach are filled, detiled and copied, and
    /// the texture ends as the CPU detiles the new bytes.
    #[test]
    fn changed_rows_detile_alone() {
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32B32A32_UINT};
        changed_rows_as_the_cpu(DXGI_FORMAT_R32_UINT, 4, 256, 256);
        changed_rows_as_the_cpu(DXGI_FORMAT_R32G32B32A32_UINT, 16, 200, 300);
    }

    fn changed_rows_as_the_cpu(format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT, element: u32, w: u32, h: u32) {
        use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
        let Some(host) = super::host() else {
            println!("skipped: no host GPU");
            return;
        };
        if super::converter().is_none() {
            println!("skipped: no detiling shader");
            return;
        }
        let layout = Layout::new(&Desc {
            dimension: Dimension::Tex2d,
            width: w,
            height: h,
            depth: 1,
            mips: 1,
            element_bytes: element,
            block: 1,
            samples: 1,
            swizzle: Swizzle::SW_64KB_D,
        })
        .unwrap();
        let before: Vec<u8> = (0..layout.size as u32 / 4).flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes()).collect();
        // A page's worth of bytes in the middle changes.
        let middle = (before.len() / 2) & !0xfff;
        let changed = (middle, middle + 0x1000);
        let mut after = before.clone();
        for b in &mut after[changed.0..changed.1] {
            *b = !*b;
        }
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(w),
            Height: h,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let mut footprints = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default()];
        let (mut rows, mut total) = ([0u32], 0u64);
        // SAFETY: outputs for one subresource.
        unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, Some(footprints.as_mut_ptr()), Some(rows.as_mut_ptr()), None, Some(&mut total)) };
        let plan = super::Plan::new(&layout, &footprints, &rows, 1, total).expect("a GPU plan");
        let pitch = footprints[0].Footprint.RowPitch as usize;
        let made = |heap: D3D12_HEAP_TYPE, d: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES| {
            let mut r: Option<ID3D12Resource> = None;
            let props = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
            // SAFETY: plain creation.
            unsafe { host.device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, d, state, None, &mut r) }.unwrap();
            r.unwrap()
        };
        let texture = made(D3D12_HEAP_TYPE_DEFAULT, &desc, D3D12_RESOURCE_STATE_COPY_DEST);
        let back_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: total,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let back = made(D3D12_HEAP_TYPE_READBACK, &back_desc, D3D12_RESOURCE_STATE_COPY_DEST);
        let mut filled = 0;
        for (tiled, dirty) in [(&before, None), (&after, Some(vec![changed]))] {
            filled = 0;
            let list = host.new_list().unwrap();
            let recorded = plan.record(&list, std::ptr::null(), &texture, &footprints, dirty.as_deref(), 0, None, None, |to, ranges| {
                for &(a, b) in ranges {
                    filled += b - a;
                    // SAFETY: the upload buffer holds the layout's bytes.
                    unsafe { std::ptr::copy_nonoverlapping(tiled[a..b].as_ptr(), to.add(a), b - a) };
                }
            });
            assert!(recorded);
            list.close();
            host.execute(&[&list]);
            host.settle();
        }
        assert!(filled < before.len() / 2, "{format:?}: {filled} of {} bytes filled for a page changed", before.len());
        let list = host.new_list().unwrap();
        // SAFETY: an open list; live resources in the states named.
        unsafe {
            list.list.ResourceBarrier(&[crate::host::transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&back),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprints[0] },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.gpu_op();
            list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        }
        list.close();
        host.execute(&[&list]);
        host.settle();
        let mut got = std::ptr::null_mut();
        // SAFETY: a read-back buffer the GPU finished writing.
        unsafe { back.Map(0, None, Some(&mut got)) }.unwrap();
        // SAFETY: the mapping holds `total` bytes.
        let got = unsafe { std::slice::from_raw_parts(got.cast::<u8>(), total as usize) }.to_vec();
        let mut expected = vec![0u8; total as usize];
        layout.detile(&after, 0, 0, &mut expected, pitch, pitch * h as usize).unwrap();
        let row = w as usize * element as usize;
        let rows_of = |b: &[u8]| (0..h as usize).flat_map(|y| b[y * pitch..][..row].to_vec()).collect::<Vec<u8>>();
        assert_eq!(rows_of(&got), rows_of(&expected), "{format:?} {w}x{h}: as the CPU detiles the changed bytes");
    }

    fn gpu_detile_as_the_cpu(format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT, element: u32, w: u32, h: u32) {
        use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
        let Some(host) = super::host() else {
            println!("skipped: no host GPU");
            return;
        };
        if super::converter().is_none() || super::converter_apart().is_none() {
            println!("skipped: no detiling shader");
            return;
        }
        let layout = Layout::new(&Desc {
            dimension: Dimension::Tex2d,
            width: w,
            height: h,
            depth: 1,
            mips: 1,
            element_bytes: element,
            block: 1,
            samples: 1,
            swizzle: Swizzle::SW_64KB_D,
        })
        .unwrap();
        let tiled: Vec<u8> = (0..layout.size as u32 / 4).flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes()).collect();
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(w),
            Height: h,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let mut footprints = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default()];
        let (mut rows, mut total) = ([0u32], 0u64);
        // SAFETY: outputs for one subresource.
        unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, Some(footprints.as_mut_ptr()), Some(rows.as_mut_ptr()), None, Some(&mut total)) };
        let plan = super::Plan::new(&layout, &footprints, &rows, 1, total).expect("a GPU plan");
        let pitch = footprints[0].Footprint.RowPitch as usize;

        let run = |apart: bool| -> Vec<u8> {
            let made = |heap: D3D12_HEAP_TYPE, d: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES| {
                let mut r: Option<ID3D12Resource> = None;
                let props = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
                // SAFETY: plain creation.
                unsafe { host.device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, d, state, None, &mut r) }.unwrap();
                r.unwrap()
            };
            let texture = made(D3D12_HEAP_TYPE_DEFAULT, &desc, D3D12_RESOURCE_STATE_COPY_DEST);
            let buffer = |size: u64| D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: size,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let back = made(D3D12_HEAP_TYPE_READBACK, &buffer(total), D3D12_RESOURCE_STATE_COPY_DEST);
            let (lying, data) = host.upload_buffer(tiled.len() as u64).unwrap();
            // SAFETY: the upload buffer holds the tiled bytes.
            unsafe { std::ptr::copy_nonoverlapping(tiled.as_ptr(), data, tiled.len()) };
            let list = host.new_list().unwrap();
            // SAFETY: a live buffer.
            let source = apart.then(|| unsafe { lying.GetGPUVirtualAddress() });
            let recorded = plan.record(&list, std::ptr::null(), &texture, &footprints, None, 0, None, source, |to, ranges| {
                assert!(!apart, "bytes read where they lie are not filled");
                for &(a, b) in ranges {
                    // SAFETY: the upload buffer holds the tiled bytes.
                    unsafe { std::ptr::copy_nonoverlapping(tiled[a..b].as_ptr(), to.add(a), b - a) };
                }
            });
            assert!(recorded);
            // SAFETY: an open list; live resources in the states named.
            unsafe {
                list.list.ResourceBarrier(&[crate::host::transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&back),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprints[0] },
                };
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                list.gpu_op();
                list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            }
            list.close();
            host.execute(&[&list]);
            host.settle();
            let mut got = std::ptr::null_mut();
            // SAFETY: a read-back buffer the GPU finished writing.
            unsafe { back.Map(0, None, Some(&mut got)) }.unwrap();
            // SAFETY: the mapping holds `total` bytes.
            let bytes = unsafe { std::slice::from_raw_parts(got.cast::<u8>(), total as usize) }.to_vec();
            drop(list);
            bytes
        };
        let mut expected = vec![0u8; total as usize];
        layout.detile(&tiled, 0, 0, &mut expected, pitch, pitch * h as usize).unwrap();
        let row = w as usize * element as usize;
        let rows_of = |b: &[u8]| (0..h as usize).flat_map(|y| b[y * pitch..][..row].to_vec()).collect::<Vec<u8>>();
        let (filled, apart) = (run(false), run(true));
        assert_eq!(rows_of(&filled), rows_of(&expected), "{format:?} {w}x{h}, filled: as the CPU detiles");
        assert_eq!(rows_of(&apart), rows_of(&expected), "{format:?} {w}x{h}, read where they lie: as the CPU detiles");
    }
}
