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
/// the GPU sees them now, through a GPU copy into a readback buffer that is
/// waited for: the CPU never reads the upload mapping. The GPU must be done
/// writing the range (copy-backs run after their submission). False where
/// it could not (no host, the copy failed): `out` is then unchanged.
pub(crate) fn read(buffer: &ID3D12Resource, offset: u64, out: &mut [u8]) -> bool {
    use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    if out.is_empty() {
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
    let mut done = 0usize;
    while done < out.len() {
        let n = (out.len() - done).min(STAGING as usize);
        r.value += 1;
        // SAFETY: the last copy was waited for; `buffer` is a buffer in the
        // common state between submissions (buffers decay to it), the range
        // inside it (the caller's copy); the staging buffer stays in the
        // copy-destination state readback buffers keep.
        let copied = unsafe {
            r.allocator
                .Reset()
                .and_then(|()| r.list.Reset(&r.allocator, None))
                .and_then(|()| {
                    r.list.CopyBufferRegion(&r.staging, 0, buffer, offset + done as u64, n as u64);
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
            tracing::warn!(error = %e, n, "a GPU upload copy not read back");
            return false;
        }
        // SAFETY: the copy into the first `n` bytes of the mapping is done.
        unsafe { std::ptr::copy_nonoverlapping(r.mapped, out[done..].as_mut_ptr(), n) };
        done += n;
        WAITS.fetch_add(1, Relaxed);
    }
    READ.fetch_add(out.len() as u64, Relaxed);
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
    thread_local! {
        /// Copies made on this thread go in GPU upload heaps where the
        /// device offers them (tests only: other tests' threads keep
        /// theirs in system memory).
        pub(crate) static HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
}
