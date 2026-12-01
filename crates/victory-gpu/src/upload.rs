//! Host copies of title memory in video memory the CPU maps: GPU upload
//! heaps (`D3D12_HEAP_TYPE_GPU_UPLOAD`, over a resizable BAR).
//!
//! A host copy in system memory (`Host::shared_buffer`) is memory the GPU
//! holds outside its own: on a machine with little RAM that share runs out
//! before video memory does (the device is then lost). Where the device
//! offers the heap type ([`crate::caps::gpu_upload_copies`]) and the budget
//! has room for the copy ([`crate::vram::room_for_copy`]), a copy of a
//! title buffer or window ([`crate::shadow`]) gets a buffer here instead.
//! Refreshes write it through its mapping as before (CPU writes to it are
//! write-combined, about as fast as to system memory); shaders read it
//! from video memory.
//!
//! CPU reads of that mapping are uncached and slow. What the copy-back and
//! snapshots read of such a copy comes through [`read`]: a copy-queue copy
//! into a readback buffer, waited for.
//!
//! `VICTORY_OFF=gpu_upload` keeps every copy in system memory (to compare
//! on one build).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

/// Whether copies may go in GPU upload heaps on a device with `caps`: the
/// planner says so and `VICTORY_OFF` does not list `gpu_upload`.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn wanted(caps: &crate::caps::Caps) -> bool {
    crate::caps::gpu_upload_copies(caps) && crate::switch::kept("gpu_upload")
}

/// The host refused a GPU upload buffer once: copies stay in system memory
/// from then on, without asking again.
static REFUSED: AtomicBool = AtomicBool::new(false);

/// A mapped buffer of `size` bytes in a GPU upload heap, which shaders may
/// read and write, starting in the common state; none where copies do not
/// go there ([`wanted`]), the budget has no room for it, or the host
/// refuses (then never again).
pub(crate) fn buffer(size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    let host = crate::host::host()?;
    #[cfg(test)]
    let on = tests::HERE.get() && crate::caps::gpu_upload_copies(&host.caps);
    #[cfg(not(test))]
    let on = wanted(&host.caps);
    if !on || REFUSED.load(Relaxed) {
        return None;
    }
    if !crate::vram::room_for_copy(size) {
        let n = KEPT.fetch_add(1, Relaxed) + 1;
        let bytes = KEPT_BYTES.fetch_add(size, Relaxed) + size;
        if n.is_power_of_two() {
            tracing::info!("GPU upload copies: {n} kept in system memory by the budget, {} MB", bytes >> 20);
        }
        return None;
    }
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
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
    // SAFETY: plain creation and mapping of a CPU-visible buffer.
    let made = crate::ledger::probe(|| unsafe {
        host.device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer)
            .and_then(|()| {
                let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                b.Map(0, None, Some(&mut data))
            })
    });
    match (made, buffer) {
        (Ok(()), Some(buffer)) => {
            let n = MADE.fetch_add(1, Relaxed) + 1;
            let bytes = MADE_BYTES.fetch_add(size, Relaxed) + size;
            if n.is_power_of_two() {
                tracing::info!("GPU upload copies: {n} made, {} MB", bytes >> 20);
            }
            Some((buffer, data.cast()))
        }
        (made, _) => {
            if !REFUSED.swap(true, Relaxed) {
                tracing::warn!(error = ?made.err(), size, "no GPU upload buffer: copies stay in system memory");
            }
            None
        }
    }
}

/// Copies made in GPU upload heaps, and their bytes, since the start.
static MADE: AtomicU64 = AtomicU64::new(0);
static MADE_BYTES: AtomicU64 = AtomicU64::new(0);
/// Copies the budget kept in system memory, and their bytes.
static KEPT: AtomicU64 = AtomicU64::new(0);
static KEPT_BYTES: AtomicU64 = AtomicU64::new(0);

/// Bytes of the readback buffer: one copy brings back at most this much.
const STAGING: u64 = 16 << 20;

/// A copy queue, its list and fence, and the readback buffer for [`read`].
struct Reader {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    value: u64,
    event: HANDLE,
    staging: ID3D12Resource,
    mapped: *const u8,
}

// SAFETY: D3D12 objects, an event handle and a persistent mapping; used
// under the mutex only.
unsafe impl Send for Reader {}

static READER: Mutex<Option<Reader>> = Mutex::new(None);

fn reader(device: &ID3D12Device) -> windows::core::Result<Reader> {
    use windows::Win32::System::Threading::CreateEventW;
    let kind = D3D12_COMMAND_LIST_TYPE_COPY;
    // SAFETY: plain creation; the list is closed until recorded, the
    // readback buffer stays mapped while the reader lives.
    unsafe {
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: kind, ..Default::default() })?;
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(kind)?;
        let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, kind, &allocator, None)?;
        list.Close()?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: STAGING,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut staging: Option<ID3D12Resource> = None;
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut staging)?;
        let staging = staging.ok_or_else(windows::core::Error::empty)?;
        let mut mapped = std::ptr::null_mut();
        staging.Map(0, None, Some(&mut mapped))?;
        Ok(Reader { queue, allocator, list, fence, value: 0, event, staging, mapped: mapped.cast() })
    }
}

/// `out.len()` bytes of `buffer` (a GPU upload buffer) from `offset`, as
/// the GPU sees them now: [`read_many`] of one part.
pub(crate) fn read(buffer: &ID3D12Resource, offset: u64, out: &mut [u8]) -> bool {
    read_many(&mut [(buffer, offset, out)])
}

/// For each part, `out.len()` bytes of its buffer (a GPU upload buffer) from
/// its offset, as the GPU sees them now, through GPU copies into a readback
/// buffer that is waited for: the CPU never reads the upload mapping. Parts
/// share one list and one wait per [`STAGING`] bytes, not one per part. The
/// GPU must be done writing the ranges (copy-backs run after their
/// submission). False where it could not (no host, a copy failed): the
/// parts not yet filled are then unchanged.
pub(crate) fn read_many(parts: &mut [(&ID3D12Resource, u64, &mut [u8])]) -> bool {
    use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    let total: usize = parts.iter().map(|(_, _, out)| out.len()).sum();
    if total == 0 {
        return true;
    }
    let Some(host) = crate::host::host() else {
        return false;
    };
    let started = std::time::Instant::now();
    let mut guard = READER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        match reader(&host.device) {
            Ok(r) => *guard = Some(r),
            Err(e) => {
                tracing::warn!(error = %e, "no queue to read GPU upload copies back");
                return false;
            }
        }
    }
    let Some(r) = guard.as_mut() else {
        return false;
    };
    // Pieces (part, offset in its `out`, length) for one fill of the
    // staging buffer, laid out one after another in it.
    let mut pieces: Vec<(usize, usize, usize)> = Vec::new();
    let (mut part, mut done) = (0usize, 0usize);
    while part < parts.len() {
        pieces.clear();
        let mut used = 0usize;
        while part < parts.len() && used < STAGING as usize {
            let len = parts[part].2.len();
            let n = (len - done).min(STAGING as usize - used);
            if n > 0 {
                pieces.push((part, done, n));
                used += n;
                done += n;
            }
            if done == len {
                part += 1;
                done = 0;
            }
        }
        if pieces.is_empty() {
            break;
        }
        r.value += 1;
        // SAFETY: the last copy was waited for; each part's buffer is a
        // buffer in the common state between submissions (buffers decay to
        // it), its range inside it (the caller's copy); the staging buffer
        // stays in the copy-destination state readback buffers keep, each
        // piece at its own place in it.
        let copied = unsafe {
            r.allocator
                .Reset()
                .and_then(|()| r.list.Reset(&r.allocator, None))
                .and_then(|()| {
                    let mut at = 0u64;
                    for &(i, from, n) in &pieces {
                        let (buffer, offset, _) = &parts[i];
                        r.list.CopyBufferRegion(&r.staging, at, *buffer, offset + from as u64, n as u64);
                        at += n as u64;
                    }
                    r.list.Close()
                })
                .and_then(|()| windows::core::Interface::cast::<ID3D12CommandList>(&r.list))
                .and_then(|list| {
                    r.queue.ExecuteCommandLists(&[Some(list)]);
                    r.queue.Signal(&r.fence, r.value)
                })
                .and_then(|()| r.fence.SetEventOnCompletion(r.value, r.event))
                .map(|()| WaitForSingleObject(r.event, INFINITE))
        };
        if let Err(e) = copied {
            tracing::warn!(error = %e, used, "GPU upload copies not read back");
            return false;
        }
        let mut at = 0usize;
        for &(i, from, n) in &pieces {
            // SAFETY: the copies into the first `used` bytes of the mapping
            // are done; this piece is at `at`.
            unsafe { std::ptr::copy_nonoverlapping(r.mapped.add(at), parts[i].2[from..].as_mut_ptr(), n) };
            at += n;
        }
        WAITS.fetch_add(1, Relaxed);
    }
    READ.fetch_add(total as u64, Relaxed);
    READ_US.fetch_add(started.elapsed().as_micros() as u64, Relaxed);
    true
}

/// Bytes [`read`] brought back, copies it waited for, and its time (µs),
/// since the last [`log`].
static READ: AtomicU64 = AtomicU64::new(0);
static WAITS: AtomicU64 = AtomicU64::new(0);
static READ_US: AtomicU64 = AtomicU64::new(0);

/// Logs, per frame over `frames`, what reads of GPU upload copies cost.
pub(crate) fn log(frames: f64) {
    let (bytes, waits, us) = (READ.swap(0, Relaxed), WAITS.swap(0, Relaxed), READ_US.swap(0, Relaxed));
    if frames > 0.0 && MADE.load(Relaxed) > 0 {
        tracing::info!(
            "GPU upload copies: {} made ({} MB), {} kept by the budget; per frame {:.1} MB read back in {:.1} waits, {:.1} ms",
            MADE.load(Relaxed),
            MADE_BYTES.load(Relaxed) >> 20,
            KEPT.load(Relaxed),
            bytes as f64 / frames / 1e6,
            waits as f64 / frames,
            us as f64 / frames / 1e3,
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

    thread_local! {
        /// Copies made on this thread go in GPU upload heaps where the
        /// device offers them (tests only: other tests' threads keep
        /// theirs in system memory).
        pub(crate) static HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Parts of GPU upload buffers come back whole and in place, several
    /// per list, one of them across two fills of the readback buffer.
    #[test]
    fn several_parts_come_back_in_place_across_readback_fills() {
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        if !crate::caps::gpu_upload_copies(&host.caps) {
            return; // no GPU upload heaps here
        }
        let len = 24usize << 20;
        HERE.set(true);
        let made = (super::buffer(len as u64), super::buffer(4096));
        HERE.set(false);
        let (Some((big, data)), Some((small, small_data))) = made else {
            return; // the budget kept them in system memory
        };
        let byte = |i: usize| (i.wrapping_mul(31) ^ (i >> 13)) as u8;
        // SAFETY: the buffers' mappings, `len` and 4096 bytes.
        unsafe {
            (0..len).for_each(|i| data.add(i).write(byte(i)));
            (0..4096).for_each(|i| small_data.add(i).write(!byte(i)));
        }
        let waits = super::WAITS.load(std::sync::atomic::Ordering::Relaxed);
        // 1 MiB, then 20 MiB from 3 MiB on (crosses 16 MiB of staging),
        // then 4000 bytes of the other buffer and an empty part.
        let (mut a, mut b, mut c, mut d) = (vec![0u8; 1 << 20], vec![0u8; 20 << 20], vec![0u8; 4000], vec![]);
        let mut parts: Vec<(&ID3D12Resource, u64, &mut [u8])> =
            vec![(&big, 5 << 20, &mut a), (&big, 3 << 20, &mut b), (&small, 96, &mut c), (&big, 0, &mut d)];
        assert!(super::read_many(&mut parts));
        drop(parts);
        assert!(a.iter().enumerate().all(|(i, v)| *v == byte((5 << 20) + i)), "first part");
        assert!(b.iter().enumerate().all(|(i, v)| *v == byte((3 << 20) + i)), "the part across fills");
        assert!(c.iter().enumerate().all(|(i, v)| *v == !byte(96 + i)), "the other buffer's part");
        let used = super::WAITS.load(std::sync::atomic::Ordering::Relaxed) - waits;
        // Other tests may read meanwhile: at least the 2 fills of ours.
        assert!(used >= 2, "{used} waits");
    }
}
