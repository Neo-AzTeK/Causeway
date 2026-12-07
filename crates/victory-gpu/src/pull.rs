//! Title memory on the card, read by a copy the card makes ([`read`]).
//!
//! CPU reads of video memory through the BAR run at ~11–100 MB/s. For reads
//! of [`LEAST`] bytes or more from card-resident title pages, a dedicated
//! `D3D12_COMMAND_LIST_TYPE_COPY` queue copies from the chunk mirror into a
//! thread-local readback buffer at bus speed.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// Reads shorter than this use the CPU streaming path (`um::title::read_streaming`).
pub(crate) const LEAST: usize = 32 << 10;

/// Maximum bytes copied per command list submission (thread-local readback buffer size).
const PIECE: usize = 4 << 20;

/// Timeout in milliseconds before disabling card pull for the rest of the run.
const LONGEST_MS: u32 = 2000;

static OFF: AtomicBool = AtomicBool::new(false);
pub(crate) static PULLED_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static PULLED_US: AtomicU64 = AtomicU64::new(0);

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_PULL").is_none_or(|v| v != "0"))
        && !OFF.load(Ordering::Relaxed)
}

struct Queue {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    sent: Mutex<u64>,
}

// SAFETY: D3D12 queues and fences are free-threaded.
unsafe impl Send for Queue {}
// SAFETY: as above.
unsafe impl Sync for Queue {}

fn queue(device: &ID3D12Device) -> Option<&'static Queue> {
    static QUEUE: OnceLock<Option<Queue>> = OnceLock::new();
    QUEUE
        .get_or_init(|| {
            // SAFETY: plain object creation.
            let made = unsafe {
                (|| -> windows::core::Result<Queue> {
                    let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COPY,
                        ..Default::default()
                    })?;
                    let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                    Ok(Queue { queue, fence, sent: Mutex::new(0) })
                })()
            };
            match made {
                Ok(q) => {
                    tracing::info!(least_kib = LEAST >> 10, "card pull copy queue ready");
                    Some(q)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "card pull copy queue failed; using CPU reads");
                    None
                }
            }
        })
        .as_ref()
}

struct Reader {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    buffer: ID3D12Resource,
    data: *const u8,
    event: HANDLE,
}

impl Reader {
    fn new(device: &ID3D12Device) -> Option<Reader> {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: PIECE as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut mapped = std::ptr::null_mut();
        // SAFETY: plain D3D12 readback buffer, command allocator, list, and event creation.
        unsafe {
            device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut buffer).ok()?;
            let buffer = buffer?;
            buffer.Map(0, None, Some(&mut mapped)).ok()?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).ok()?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None).ok()?;
            list.Close().ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            Some(Reader { allocator, list, buffer, data: mapped.cast(), event })
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // SAFETY: owned buffer mapping and Win32 event handle.
        unsafe {
            self.buffer.Unmap(0, None);
            let _ = CloseHandle(self.event);
        }
    }
}

thread_local! {
    static READER: RefCell<Option<Reader>> = const { RefCell::new(None) };
}

/// Copies `len` bytes from card-resident title memory at `src` into `dst`.
/// Returns `false` if card pull is disabled, `src` is not in a chunk mirror, or
/// the copy fails/times out (caller falls back to CPU read).
///
/// # Safety
/// `dst` must be writable for `len` bytes.
pub(crate) unsafe fn read(host: &crate::host::Host, src: usize, dst: *mut u8, len: usize) -> bool {
    if !enabled() || len < LEAST {
        return false;
    }
    let Some(q) = queue(&host.device) else {
        return false;
    };
    let started = std::time::Instant::now();
    let ok = READER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Reader::new(&host.device);
        }
        let Some(reader) = slot.as_ref() else {
            return false;
        };
        let mut done = 0usize;
        while done < len {
            let chunk = (len - done).min(PIECE);
            let piece_addr = (src + done) as u64;
            let Some((src_buf, start)) = crate::inplace::unified_buffer(host, piece_addr, chunk as u64) else {
                return false;
            };
            let src_offset = piece_addr - start;
            // SAFETY: `reader`'s allocator, list, buffer and event are ours and idle
            // (reset here, waited on below); `dst` is writable for `len` bytes (this
            // fn's contract) and `done + chunk <= len`.
            let copied = unsafe {
                if reader.allocator.Reset().is_err() || reader.list.Reset(&reader.allocator, None).is_err() {
                    return false;
                }
                reader.list.CopyBufferRegion(&reader.buffer, 0, &src_buf, src_offset, chunk as u64);
                if reader.list.Close().is_err() {
                    return false;
                }
                let list_base: ID3D12CommandList = windows::core::Interface::cast(&reader.list).unwrap();
                let mut sent = q.sent.lock().unwrap_or_else(|e| e.into_inner());
                let value = *sent + 1;
                *sent = value;
                q.queue.ExecuteCommandLists(&[Some(list_base)]);
                if q.queue.Signal(&q.fence, value).is_err() {
                    return false;
                }
                drop(sent);
                if q.fence.GetCompletedValue() < value {
                    if q.fence.SetEventOnCompletion(value, reader.event).is_err() {
                        return false;
                    }
                    if WaitForSingleObject(reader.event, LONGEST_MS) != WAIT_OBJECT_0 {
                        OFF.store(true, Ordering::Release);
                        tracing::warn!("card pull timed out; disabling for this run");
                        return false;
                    }
                }
                std::ptr::copy_nonoverlapping(reader.data, dst.add(done), chunk);
                true
            };
            if !copied {
                return false;
            }
            done += chunk;
        }
        true
    });
    if ok {
        PULLED_BYTES.fetch_add(len as u64, Ordering::Relaxed);
        PULLED_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
    ok
}
