//! One-shot command buffer fences and upload staging slots.

use super::*;

impl VkContext {
    /// Waits for the last one-shot submit that used `reusable_cmd` and re-arms
    /// `oneshot_fence`, so that command buffer is never re-recorded while
    /// pending. The per-op `vkQueueWaitIdle` used to guarantee this; the fence
    /// waits only on that one submit, not on the whole queue. A submit that
    /// failed never signals the fence, so the wait is bounded: past it, the
    /// queue is drained (which also covers a wedged device by failing), and
    /// the failed submit queued nothing, leaving `reusable_cmd` free.
    pub(super) fn rearm_oneshot(&self) -> bool {
        // SAFETY: `oneshot_fence` is a created fence; wait-then-reset leaves it
        // unsignaled for the submit that follows.
        unsafe {
            let waited = (self.vk.wait_for_fences)(self.device, 1, &self.oneshot_fence, 1, ONESHOT_WAIT);
            (waited == VK_SUCCESS
                || (waited == VK_TIMEOUT && (self.vk.queue_wait_idle)(self.queue) == VK_SUCCESS))
                && (self.vk.reset_fences)(self.device, 1, &self.oneshot_fence) == VK_SUCCESS
        }
    }

    /// Waits until every submit made so far has completed: `oneshot_fence` is
    /// signaled by the last one-shot submit, and queue order makes that imply
    /// all earlier submits (including the last use of an upload staging slot)
    /// completed. Used before the host rewrites a staging slot. Bounded as
    /// `rearm_oneshot`: a failed submit never signals, and the drain that
    /// takes over completes everything queued, so the slot is still safe.
    pub(super) fn wait_oneshot_signaled(&self) -> bool {
        // SAFETY: `oneshot_fence` is a created fence.
        unsafe {
            let waited = (self.vk.wait_for_fences)(self.device, 1, &self.oneshot_fence, 1, ONESHOT_WAIT);
            waited == VK_SUCCESS
                || (waited == VK_TIMEOUT && (self.vk.queue_wait_idle)(self.queue) == VK_SUCCESS)
        }
    }

    /// A persistently-mapped upload staging slot of at least `size` bytes whose
    /// previous use has completed, so the host may rewrite it. The caller
    /// copies into `ptr` and submits the copy with `oneshot_fence`; the next
    /// acquire waits on that fence, so no queue drain is ever needed for
    /// uploads.
    pub(super) fn acquire_upload_staging(&self, size: u64) -> Option<(u64, *mut c_void)> {
        const SLOT_COUNT: usize = 4;
        const INITIAL: u64 = 1 << 20;
        // Waited for before the lock, not under it: the wait falls back to an
        // unbounded queue drain, and a drain that never returns must not sit
        // on `upload_staging` (af-4's wedge spread through exactly that
        // hold). The wait covers this slot's previous copy the same way it
        // did under the lock: the round-robin hands a slot out again only
        // after SLOT_COUNT later acquires, each of which waited too.
        if !self.wait_oneshot_signaled() {
            return None;
        }
        let mut st = self.upload_staging.lock();
        while st.slots.len() < SLOT_COUNT {
            let buf = self.alloc_host_bda_buffer(INITIAL)?;
            let mut ptr: *mut c_void = std::ptr::null_mut();
            // SAFETY: `ptr` is a valid out pointer; the buffer is host-visible.
            let mapped = unsafe { (self.vk.map_mem)(self.device, buf.memory, 0, buf.size, 0, &mut ptr) } == VK_SUCCESS
                && !ptr.is_null();
            if !mapped {
                self.free_buffer(buf);
                return None;
            }
            st.slots.push(UploadSlot { buf, ptr });
        }
        let i = st.next;
        st.next = (st.next + 1) % st.slots.len();
        let slot = &mut st.slots[i];
        if slot.buf.size < size {
            // Grow: the wait above already covered this slot's last use, and
            // the replacement is made and mapped before the old slot goes —
            // a failure must leave the old slot usable, not half-destroyed
            // (that would unmap memory 0 on the next grow).
            let buf = self.alloc_host_bda_buffer(size.next_multiple_of(INITIAL))?;
            let mut ptr: *mut c_void = std::ptr::null_mut();
            // SAFETY: `ptr` is a valid out pointer; the buffer is host-visible.
            let mapped = unsafe { (self.vk.map_mem)(self.device, buf.memory, 0, buf.size, 0, &mut ptr) } == VK_SUCCESS
                && !ptr.is_null();
            if !mapped {
                self.free_buffer(buf);
                return None;
            }
            // SAFETY: the old slot's memory was mapped when made and is
            // unmapped only here.
            unsafe { (self.vk.unmap_mem)(self.device, slot.buf.memory) };
            self.free_buffer(std::mem::replace(&mut slot.buf, buf));
            slot.ptr = ptr;
        }
        Some((slot.buf.buffer, slot.ptr))
    }

}
