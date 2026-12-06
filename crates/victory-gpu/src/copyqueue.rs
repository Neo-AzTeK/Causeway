//! `VICTORY_COPY_QUEUE=1`, off by default until a run shows it safe: the
//! copies of changed heap textures detiled by the CPU (`bindless::uploads`)
//! run on a copy queue of ours, which the main queue waits on in the GPU,
//! not in the CPU.
//!
//! Order, per submission that has such copies: the main queue runs the
//! upload list's prelude, which leaves those textures in the common state;
//! it signals our fence, the copy queue waits for that, copies (the
//! textures are promoted to copy destination and decay back to common when
//! it is done, as on any copy queue), and signals again; the main queue
//! waits for that, then runs the upload list, which moves them on to be
//! read by shaders. Nothing of a later submission starts before, so the
//! one-at-a-time rule of `crate::host` holds for the copy list too.
//!
//! A texture with a writable twin (`crate::twin`) keeps the main-queue way:
//! its states are moved in pairs a copy queue cannot record.

use std::sync::{Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D12::*;

/// Whether copies go to the copy queue.
pub(crate) fn on() -> bool {
    #[cfg(test)]
    if tests::ON.get() {
        return true;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_COPY_QUEUE").is_ok_and(|v| v == "1"))
}

/// The copy queue and the fence between it and the main queue.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Kind {
    /// The copy queue: the CPU way's copies.
    Copy,
    /// A compute queue: the GPU way's detiling and copies (`crate::detile`),
    /// built when loaded.
    Compute,
}

impl Kind {
    fn list_type(self) -> D3D12_COMMAND_LIST_TYPE {
        match self {
            Kind::Copy => D3D12_COMMAND_LIST_TYPE_COPY,
            Kind::Compute => D3D12_COMMAND_LIST_TYPE_COMPUTE,
        }
    }
}

/// Whether the GPU way's detiling runs on a compute queue of ours: on
/// unless `VICTORY_OFF` lists `detile_queue`.
pub(crate) fn compute_on() -> bool {
    crate::switch::kept("detile_queue")
}

struct Queue {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The fence's last value signalled.
    last: Mutex<u64>,
}
// SAFETY: D3D12 queues and fences are free-threaded.
unsafe impl Send for Queue {}
// SAFETY: as above; the fence value is behind its lock.
unsafe impl Sync for Queue {}

/// Made at first use; `None` if the device would not make one (copies then
/// stay on the main queue).
fn queue(device: &ID3D12Device, kind: Kind) -> Option<&'static Queue> {
    static QUEUES: [OnceLock<Option<Queue>>; 2] = [OnceLock::new(), OnceLock::new()];
    QUEUES[kind as usize]
        .get_or_init(|| {
            // SAFETY: plain object creation.
            let made = unsafe {
                device
                    .CreateCommandQueue::<ID3D12CommandQueue>(&D3D12_COMMAND_QUEUE_DESC {
                        Type: kind.list_type(),
                        ..Default::default()
                    })
                    .and_then(|queue| {
                        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                        Ok(Queue {
                            queue,
                            fence,
                            last: Mutex::new(0),
                        })
                    })
            };
            made.map_err(|e| tracing::warn!(error = %e, ?kind, "no queue of ours; texture work stays on the main queue"))
                .ok()
        })
        .as_ref()
}

/// A copy list of a submission, recorded while its uploads are, run by
/// [`Copies::run`] and given back for the next when dropped (once the
/// submission has run).
pub(crate) struct Copies {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    queue: &'static Queue,
    kind: Kind,
    /// Copies recorded.
    count: usize,
}
// SAFETY: D3D12 objects are free-threaded; the list is used by one
// submission at a time.
unsafe impl Send for Copies {}

/// Copy lists between submissions, by kind: one prepared while another
/// runs (`crate::overlap`) takes another.
static FREE: [Mutex<Vec<Copies>>; 2] = [Mutex::new(Vec::new()), Mutex::new(Vec::new())];

/// Lists of a kind kept between submissions, at most.
const KEPT: usize = 2;

impl Copies {
    /// An open, empty copy list, if copies go to the copy queue.
    pub(crate) fn take(device: &ID3D12Device) -> Option<Copies> {
        on().then(|| Copies::take_kind(device, Kind::Copy)).flatten()
    }

    /// An open, empty list for the compute queue, if detiling goes there.
    pub(crate) fn take_compute(device: &ID3D12Device) -> Option<Copies> {
        compute_on().then(|| Copies::take_kind(device, Kind::Compute)).flatten()
    }

    fn take_kind(device: &ID3D12Device, kind: Kind) -> Option<Copies> {
        if let Some(copies) = FREE[kind as usize].lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(copies);
        }
        let queue = queue(device, kind)?;
        // SAFETY: plain object creation; the list is made open.
        unsafe {
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(kind.list_type())
                .ok()?;
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, kind.list_type(), &allocator, None)
                .ok()?;
            Some(Copies {
                allocator,
                list,
                queue,
                kind,
                count: 0,
            })
        }
    }

    /// The open list to record a copy into; counted as one.
    pub(crate) fn list(&mut self) -> &ID3D12GraphicsCommandList {
        self.count += 1;
        &self.list
    }

    /// Copies recorded.
    pub(crate) fn count(&self) -> usize {
        self.count
    }

    /// Closes the list; false if it would not close (nothing of it runs).
    pub(crate) fn close(&mut self) -> bool {
        // SAFETY: an open list.
        let closed = unsafe { self.list.Close() };
        if let Err(e) = &closed {
            tracing::warn!(error = %e, "a copy list did not close; its copies are not run");
            self.count = 0;
        }
        closed.is_ok()
    }

    /// On `main`, after what it was given so far: the copy queue runs the
    /// list once `main` gets there, and `main` goes on once it is done.
    pub(crate) fn run(&self, main: &ID3D12CommandQueue) {
        if self.count == 0 {
            return;
        }
        let q = self.queue;
        let mut last = q.last.lock().unwrap_or_else(|e| e.into_inner());
        let (ready, done) = (*last + 1, *last + 2);
        *last = done;
        let list: Option<ID3D12CommandList> = windows::core::Interface::cast(&self.list).ok();
        // SAFETY: a closed list; the fence and queues are live.
        let ran = unsafe {
            main.Signal(&q.fence, ready)
                .and_then(|()| q.queue.Wait(&q.fence, ready))
                .map(|()| q.queue.ExecuteCommandLists(&[list]))
                .and_then(|()| q.queue.Signal(&q.fence, done))
                .and_then(|()| main.Wait(&q.fence, done))
        };
        #[cfg(test)]
        tests::RAN.set(tests::RAN.get() + self.count);
        if let Err(e) = ran {
            crate::host::fail(format_args!("the copy queue did not run its copies ({e})"));
        }
    }
}

/// The submission has run: reset and given back for the next.
impl Drop for Copies {
    fn drop(&mut self) {
        // SAFETY: the list is not executing (its submission has completed,
        // or it never ran).
        let reset = unsafe {
            if self.count == 0 {
                // Possibly still open: closed first, so it can be reset.
                let _ = self.list.Close();
            }
            self.allocator
                .Reset()
                .and_then(|()| self.list.Reset(&self.allocator, None))
        };
        if let Err(e) = reset {
            tracing::warn!(error = %e, "a copy list did not reset; a new one is made next time");
            return;
        }
        self.count = 0;
        let mut free = FREE[self.kind as usize].lock().unwrap_or_else(|e| e.into_inner());
        // Past the kept ones it goes (made before the check, its own drop
        // would come back here).
        if free.len() < KEPT {
            free.push(Copies {
                allocator: self.allocator.clone(),
                list: self.list.clone(),
                queue: self.queue,
                kind: self.kind,
                count: 0,
            });
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;

    thread_local! {
        /// Copies go to the copy queue on this thread's test.
        pub(crate) static ON: Cell<bool> = const { Cell::new(false) };
        /// Copies run on the copy queue from this thread.
        pub(crate) static RAN: Cell<usize> = const { Cell::new(0) };
    }
}
