//! One-shot command buffer fences and upload staging slots.

use super::*;

/// Mip 0, layer 0 of a 2D image, for `aspect`.
pub(super) fn level0(aspect: vk::ImageAspectFlags) -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange { aspect_mask: aspect, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 }
}

/// Mip 0, layer 0 of a 2D image, for `aspect`, as copy layers.
pub(super) fn layers0(aspect: vk::ImageAspectFlags) -> vk::ImageSubresourceLayers {
    vk::ImageSubresourceLayers { aspect_mask: aspect, mip_level: 0, base_array_layer: 0, layer_count: 1 }
}

/// A layout transition of mip 0 of `image`, no queue-family transfer.
pub(super) fn image_barrier(
    image: vk::Image,
    aspect: vk::ImageAspectFlags,
    layouts: (vk::ImageLayout, vk::ImageLayout),
    access: (vk::AccessFlags, vk::AccessFlags),
) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .src_access_mask(access.0)
        .dst_access_mask(access.1)
        .old_layout(layouts.0)
        .new_layout(layouts.1)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(level0(aspect))
}

/// `vkCmdPipelineBarrier` with image barriers only.
///
/// # Safety
/// `cmd` is recording on `device`; every image in `barriers` belongs to it.
pub(super) unsafe fn cmd_image_barriers(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    stages: (vk::PipelineStageFlags, vk::PipelineStageFlags),
    barriers: &[vk::ImageMemoryBarrier<'_>],
) {
    // SAFETY: as the caller promised.
    unsafe { device.cmd_pipeline_barrier(cmd, stages.0, stages.1, vk::DependencyFlags::empty(), &[], &[], barriers) }
}

/// Both ends of a barrier at `ALL_COMMANDS`: the coarse sync the one-shot
/// paths use.
pub(super) const ALL_STAGES: (vk::PipelineStageFlags, vk::PipelineStageFlags) =
    (vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS);

/// How long a one-shot waits for its own fence before giving up.
const FENCE_WAIT: u64 = 5_000_000_000;

/// What [`VkContext::oneshot`] waits for after its submit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Wait {
    /// Nothing: the submit is queue-ordered with later ones, and the next
    /// one-shot or staging rewrite waits on its fence.
    Queued,
    /// Its own fence, up to five seconds: the host reads what it wrote.
    Fence,
    /// The whole queue, under `queue_lock`: the host reads what it wrote,
    /// and retired images may be purged after.
    Drain,
}

impl VkContext {
    /// Records `record` into `reusable_cmd` and submits it signaling
    /// `oneshot_fence`. Holds `reusable_cmd` from the re-arm to the submit,
    /// so no other one-shot re-records it while pending; then waits as
    /// `wait` says.
    pub(super) fn oneshot(
        &self,
        what: impl FnOnce() -> String,
        wait: Wait,
        record: impl FnOnce(&ash::Device, vk::CommandBuffer),
    ) -> Result<(), vk::Result> {
        if lost() {
            return Err(vk::Result::ERROR_DEVICE_LOST);
        }
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        if !self.rearm_oneshot() {
            return Err(vk::Result::TIMEOUT);
        }
        let bi = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: `cmd` is ours under `cmd_guard` and not pending (re-armed
        // above); its pool resets command buffers individually.
        unsafe {
            self.device.begin_command_buffer(cmd, &bi)?;
            record(&self.device, cmd);
            self.device.end_command_buffer(cmd)?;
            let cmds = [cmd];
            let si = vk::SubmitInfo::default().command_buffers(&cmds);
            let ql = self.queue_lock.lock();
            check("one-shot submit", self.device.queue_submit(self.queue, &[si], self.oneshot_fence))?;
            let seq = journal::submitted(None, what);
            journal::set_last_oneshot(seq);
            let t = std::time::Instant::now();
            match wait {
                Wait::Queued => {}
                // `vkQueueWaitIdle` needs the queue externally synchronized.
                Wait::Drain => {
                    let drained = check("one-shot drain", self.device.queue_wait_idle(self.queue));
                    journal::waited("one-shot drain", t, drained.is_ok(), None);
                    drained?
                }
                Wait::Fence => {
                    drop(ql);
                    let waited = check("one-shot fence", self.device.wait_for_fences(&[self.oneshot_fence], true, FENCE_WAIT));
                    journal::waited("one-shot fence", t, waited.is_ok(), Some(seq));
                    if let Err(rc) = waited {
                        tracing::warn!(?rc, "native Vulkan one-shot wait failed or timed out after 5s");
                    }
                    waited?;
                }
            }
        }
        Ok(())
    }

    /// Waits up to [`ONESHOT_WAIT`] for `oneshot_fence`, then drains the
    /// queue instead: a submit that failed never signals the fence.
    fn wait_oneshot_bounded(&self) -> bool {
        // SAFETY: `oneshot_fence` and `queue` belong to this device.
        unsafe {
            let t = std::time::Instant::now();
            let waited = check("one-shot re-arm fence", self.device.wait_for_fences(&[self.oneshot_fence], true, ONESHOT_WAIT));
            journal::waited("one-shot re-arm fence", t, waited.is_ok(), Some(journal::last_oneshot()));
            match waited {
                Ok(()) => true,
                Err(vk::Result::TIMEOUT) => {
                    let t = std::time::Instant::now();
                    let drained = check("one-shot re-arm drain", self.device.queue_wait_idle(self.queue)).is_ok();
                    journal::waited("one-shot re-arm drain", t, drained, None);
                    drained
                }
                Err(_) => false,
            }
        }
    }

    /// Waits for the last one-shot submit that used `reusable_cmd` and re-arms
    /// `oneshot_fence`, so that command buffer is never re-recorded while
    /// pending. The per-op `vkQueueWaitIdle` used to guarantee this; the fence
    /// waits only on that one submit, not on the whole queue. A submit that
    /// failed never signals the fence, so the wait is bounded: past it, the
    /// queue is drained (which also covers a wedged device by failing), and
    /// the failed submit queued nothing, leaving `reusable_cmd` free.
    pub(super) fn rearm_oneshot(&self) -> bool {
        // SAFETY: waited on just before; the reset leaves it unsignaled for
        // the submit that follows.
        self.wait_oneshot_bounded() && unsafe { self.device.reset_fences(&[self.oneshot_fence]) }.is_ok()
    }

    /// Waits until every submit made so far has completed: `oneshot_fence` is
    /// signaled by the last one-shot submit, and queue order makes that imply
    /// all earlier submits (including the last use of an upload staging slot)
    /// completed. Used before the host rewrites a staging slot. Bounded as
    /// `rearm_oneshot`: a failed submit never signals, and the drain that
    /// takes over completes everything queued, so the slot is still safe.
    pub(super) fn wait_oneshot_signaled(&self) -> bool {
        self.wait_oneshot_bounded()
    }

    /// A new mapped upload slot of `size` bytes, or `None` (nothing left over).
    fn mapped_slot(&self, size: u64) -> Option<UploadSlot> {
        let buf = self.alloc_host_bda_buffer(size)?;
        // SAFETY: host-visible memory just made, not mapped yet.
        match unsafe { self.device.map_memory(buf.memory, 0, buf.size, vk::MemoryMapFlags::empty()) } {
            Ok(ptr) if !ptr.is_null() => Some(UploadSlot { buf, ptr }),
            _ => {
                self.free_buffer(buf);
                None
            }
        }
    }

    /// A persistently-mapped upload staging slot of at least `size` bytes whose
    /// previous use has completed, so the host may rewrite it. The caller
    /// copies into `ptr` and submits the copy with `oneshot_fence`; the next
    /// acquire waits on that fence, so no queue drain is ever needed for
    /// uploads.
    pub(super) fn acquire_upload_staging(&self, size: u64) -> Option<(vk::Buffer, *mut c_void)> {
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
            let slot = self.mapped_slot(INITIAL)?;
            st.slots.push(slot);
        }
        let i = st.next;
        st.next = (st.next + 1) % st.slots.len();
        let slot = &mut st.slots[i];
        if slot.buf.size < size {
            // Grow: the wait above already covered this slot's last use, and
            // the replacement is made and mapped before the old slot goes —
            // a failure must leave the old slot usable, not half-destroyed.
            let new = self.mapped_slot(size.next_multiple_of(INITIAL))?;
            let old = std::mem::replace(slot, new);
            // SAFETY: the old slot's memory was mapped when made and is
            // unmapped only here.
            unsafe { self.device.unmap_memory(old.buf.memory) };
            self.free_buffer(old.buf);
        }
        Some((slot.buf.buffer, slot.ptr))
    }
}
