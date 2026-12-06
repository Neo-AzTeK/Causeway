//! Compute pipelines, dispatches and their batching.

use super::graphics::bytemuck_words;
use super::submit::{Wait, cmd_image_barriers, image_barrier};
use super::*;

/// One image bound to a batched dispatch: `(binding, view, image, is_uav)`.
/// A null `image` is bound without a layout transition.
pub type DispatchImage = (u32, vk::ImageView, vk::Image, bool);

impl VkContext {
    /// The compute pipeline of `key` for this subgroup size and push size,
    /// compiled (under the cache lock, so once) on first use.
    fn cached_compute_pipeline(
        &self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_dwords: u32,
        required_subgroup_size: Option<u32>,
    ) -> Option<CachedComputePipeline> {
        let mut cache = self.pipeline_cache.lock();
        let cache_key = (key, required_subgroup_size, push_dwords);
        if let Some(&entry) = cache.get(&cache_key) {
            return Some(entry);
        }
        let entry = self.compile_compute_pipeline(spirv_words, push_dwords, required_subgroup_size)?;
        cache.insert(cache_key, entry);
        Some(entry)
    }

    /// Records a cached SPIR-V BDA compute dispatch into the pending batch
    /// (submitted together at [`Self::flush_compute_batch`]).
    pub fn queue_compute_dispatch(
        &self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
        uav_readbacks: &[(u64, usize)],
    ) -> bool {
        self.queue_compute_dispatch_images(
            key,
            spirv_words,
            push_constants,
            groups,
            required_subgroup_size,
            uav_readbacks,
            &[],
        )
        .is_ok()
    }

    /// Like [`queue_compute_dispatch`](Self::queue_compute_dispatch), but also
    /// binds 2D sampled-image SRVs and a storage-image UAV into the shared
    /// descriptor set (`bindings 0..15` SRVs, `16..31` samplers, `32` UAV),
    /// transitioning each image's layout for the dispatch and back afterward so
    /// `readback_render_target` and later graphics passes see valid layouts.
    #[allow(clippy::too_many_arguments)]
    pub fn queue_compute_dispatch_images(
        &self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
        uav_readbacks: &[(u64, usize)],
        images: &[DispatchImage],
    ) -> Result<(), &'static str> {
        if lost() {
            return Err("device lost");
        }
        let push_dwords = push_constants.len() as u32;
        let Some(compiled) = self.cached_compute_pipeline(key, spirv_words, push_dwords, required_subgroup_size)
        else {
            return Err("compute pipeline not built");
        };
        for &(binding, view, _, is_uav) in images {
            if is_uav {
                self.bind_storage_image(binding, view);
            } else {
                self.bind_sampled_image(binding, view);
            }
        }
        let color = vk::ImageAspectFlags::COLOR;
        let att = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
        let cw = vk::AccessFlags::COLOR_ATTACHMENT_WRITE;
        // Bound images into the layouts the dispatch reads/writes, and UAVs
        // back to attachment layout for readback and graphics after it.
        let before: Vec<_> = images
            .iter()
            .filter(|e| e.2 != vk::Image::null())
            .map(|&(_, _, image, is_uav)| {
                let (layout, access) = if is_uav {
                    (vk::ImageLayout::GENERAL, vk::AccessFlags::SHADER_WRITE)
                } else {
                    (vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::AccessFlags::SHADER_READ)
                };
                image_barrier(image, color, (att, layout), (cw, access))
            })
            .collect();
        let after: Vec<_> = images
            .iter()
            .filter(|e| e.3)
            .map(|&(_, _, image, _)| {
                image_barrier(image, color, (vk::ImageLayout::GENERAL, att), (vk::AccessFlags::SHADER_WRITE, cw))
            })
            .collect();
        let (out, cs) = (vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT, vk::PipelineStageFlags::COMPUTE_SHADER);
        let mut batch = self.pending_batch.lock();
        let cmd_guard = self.compute_cmd.lock();
        let cmd = *cmd_guard;
        let d = &self.device;
        // SAFETY: `cmd` is ours under `cmd_guard`, begun here unless the
        // batch is already recording; every handle is live on this device.
        unsafe {
            if !batch.recording {
                let bi = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
                if d.begin_command_buffer(cmd, &bi).is_err() {
                    return Err("compute command buffer not begun");
                }
                batch.recording = true;
            }
            if !before.is_empty() {
                cmd_image_barriers(d, cmd, (out, cs), &before);
            }
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, compiled.pipeline);
            if !images.is_empty() {
                let cur_set = *self.current_desc_set.lock();
                d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::COMPUTE, compiled.layout, 0, &[cur_set], &[]);
            }
            if !push_constants.is_empty() {
                d.cmd_push_constants(
                    cmd,
                    compiled.layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    bytemuck_words(push_constants),
                );
            }
            d.cmd_dispatch(cmd, groups[0], groups[1], groups[2]);
            if !after.is_empty() {
                cmd_image_barriers(d, cmd, (cs, out), &after);
            }
        }
        batch.dispatches += 1;
        batch.uavs.extend_from_slice(uav_readbacks);
        journal::dispatch(&key, groups, images.len());
        Ok(())
    }

    /// Submits any pending batched compute dispatches in a single `vkQueueSubmit`
    /// and syncs recorded UAV ranges back to title memory.
    pub fn flush_compute_batch(&self, sparse: Option<&VkSparseBackend<'_>>) -> bool {
        if lost() {
            return false;
        }
        let mut batch = self.pending_batch.lock();
        let cmd_guard = self.compute_cmd.lock();
        let cmd = *cmd_guard;
        if !batch.recording {
            batch.dispatches = 0;
            batch.uavs.clear();
            return true;
        }
        // SAFETY: `cmd` is recording and ours under `cmd_guard`; the batch
        // fence is used only here, under `pending_batch`.
        #[allow(clippy::blocks_in_conditions)]
        let ok = unsafe {
            self.device.end_command_buffer(cmd).is_ok()
                && self.device.reset_fences(&[self.batch_fence]).is_ok()
                && {
                    let cmds = [cmd];
                    let si = vk::SubmitInfo::default().command_buffers(&cmds);
                    let _ql = self.queue_lock.lock();
                    check("compute batch submit", self.device.queue_submit(self.queue, &[si], self.batch_fence)).is_ok()
                }
                && match {
                    let seq = journal::submitted(Some(journal::Lane::Compute), String::new);
                    let t = std::time::Instant::now();
                    let waited = check("compute batch fence", self.device.wait_for_fences(&[self.batch_fence], true, 5_000_000_000));
                    journal::waited("compute batch fence", t, waited.is_ok(), Some(seq));
                    waited
                } {
                    Ok(()) => true,
                    Err(rc) => {
                        tracing::warn!(?rc, "native Vulkan compute wait failed or timed out after 5s");
                        false
                    }
                }
        };
        if ok && let Some(sparse) = sparse {
            for &(start, len) in &batch.uavs {
                if len > 0 {
                    // SAFETY: `start..start+len` came from a live `Shadow` range.
                    let dst = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
                    let _ = sparse.read_mapped(start, dst);
                }
            }
        }
        batch.recording = false;
        batch.dispatches = 0;
        batch.uavs.clear();
        ok
    }

    pub(super) fn compile_compute_pipeline(
        &self,
        spirv_words: &[u32],
        push_dwords: u32,
        required_subgroup_size: Option<u32>,
    ) -> Option<CachedComputePipeline> {
        let module = self.shader_module(spirv_words)?;
        let Some(layout) = self.create_pipeline_layout(vk::ShaderStageFlags::COMPUTE, push_dwords) else {
            // SAFETY: unused.
            unsafe { self.device.destroy_shader_module(module, None) };
            return None;
        };
        tracing::info!(
            push_dwords,
            words = spirv_words.len(),
            ?required_subgroup_size,
            subgroup64 = self.caps.subgroup64,
            "compiling native Vulkan compute pipeline"
        );
        let mut sg_info =
            vk::PipelineShaderStageRequiredSubgroupSizeCreateInfo::default().required_subgroup_size(
                required_subgroup_size.unwrap_or(32),
            );
        let mut stage =
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(module).name(c"main");
        if required_subgroup_size.is_some() && self.caps.subgroup64 {
            stage = stage.push_next(&mut sg_info);
        }
        let cpci = vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout).base_pipeline_index(-1);
        // SAFETY: the module and layout belong to this device; the chain
        // outlives the call.
        let made = unsafe { self.device.create_compute_pipelines(vk::PipelineCache::null(), &[cpci], None) };
        // SAFETY: the pipeline keeps what it needs of its module.
        unsafe { self.device.destroy_shader_module(module, None) };
        match made {
            Ok(p) => Some(CachedComputePipeline { layout, pipeline: p[0] }),
            Err((_, rc)) => {
                tracing::warn!(?rc, "native Vulkan compute: create_compute_pipelines failed");
                // SAFETY: unused.
                unsafe { self.device.destroy_pipeline_layout(layout, None) };
                None
            }
        }
    }

    /// Records a bind, push and dispatch of `p` into `cmd`.
    ///
    /// # Safety
    /// `cmd` is recording on this device.
    unsafe fn cmd_dispatch_pipeline(
        &self,
        cmd: vk::CommandBuffer,
        p: CachedComputePipeline,
        push_constants: &[u32],
        groups: [u32; 3],
    ) {
        let d = &self.device;
        // SAFETY: as the caller promised; `p` belongs to this device.
        unsafe {
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, p.pipeline);
            if !push_constants.is_empty() {
                d.cmd_push_constants(cmd, p.layout, vk::ShaderStageFlags::COMPUTE, 0, bytemuck_words(push_constants));
            }
            d.cmd_dispatch(cmd, groups[0], groups[1], groups[2]);
        }
    }

    /// Dispatches a cached SPIR-V BDA compute pipeline using a reusable
    /// command buffer, waiting for it.
    pub fn dispatch_cached_spirv_bda(
        &self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
    ) -> bool {
        let push_dwords = push_constants.len() as u32;
        let Some(p) = self.cached_compute_pipeline(key, spirv_words, push_dwords, required_subgroup_size) else {
            return false;
        };
        self.oneshot(|| "compute one-shot (cached)".into(), Wait::Fence, |_, cmd| {
            // SAFETY: `cmd` is recording.
            unsafe { self.cmd_dispatch_pipeline(cmd, p, push_constants, groups) }
        })
        .is_ok()
    }

    /// Allocates a host-visible `VK_EXT_descriptor_buffer` resource descriptor
    /// buffer with a 64-bit BDA pointer.
    pub fn alloc_descriptor_buffer(&self, size: u64) -> Option<VkBdaBuffer> {
        if !self.caps.descriptor_buffer || size == 0 {
            return None;
        }
        let bci = vk::BufferCreateInfo::default().size(size).usage(
            vk::BufferUsageFlags::RESOURCE_DESCRIPTOR_BUFFER_EXT | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        );
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let (buffer, memory, _) = self.make_buffer(&bci, &[host], |mai, n| {
            let mut flags = vk::MemoryAllocateFlagsInfo::default().flags(vk::MemoryAllocateFlags::DEVICE_ADDRESS);
            self.allocate(&mai.allocation_size(n).push_next(&mut flags))
        })?;
        // SAFETY: made with `SHADER_DEVICE_ADDRESS` on this device.
        let bda =
            unsafe { self.device.get_buffer_device_address(&vk::BufferDeviceAddressInfo::default().buffer(buffer)) };
        Some(VkBdaBuffer { buffer, memory, size, bda })
    }

    /// Begins a batched native Vulkan command buffer for recording multiple
    /// compute dispatches in a single `vkQueueSubmit`.
    pub fn begin_batch(&self) -> Option<VkBatch<'_>> {
        let cmd_guard = self.reusable_cmd.lock();
        if !self.rearm_oneshot() {
            return None;
        }
        let bi = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: `reusable_cmd`, re-armed above so nothing pending uses it.
        unsafe { self.device.begin_command_buffer(*cmd_guard, &bi) }.ok()?;
        Some(VkBatch { ctx: self, cmd_guard, dispatches: 0, ended: false })
    }

    /// Compiles and dispatches a direct SPIR-V compute shader with push constants
    /// on the native Vulkan queue, waiting for completion.
    pub fn dispatch_spirv_bda(&self, spirv_words: &[u32], push_constants: &[u32], groups: [u32; 3]) -> bool {
        self.dispatch_spirv_bda_with_subgroup(spirv_words, push_constants, groups, None)
    }

    /// Like [`Self::dispatch_spirv_bda`], pinning native subgroup size (e.g., 64)
    /// via Vulkan 1.3 `subgroupSizeControl` when supported.
    pub fn dispatch_spirv_bda_with_subgroup(
        &self,
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
    ) -> bool {
        let Some(p) = self.compile_compute_pipeline(spirv_words, push_constants.len() as u32, required_subgroup_size)
        else {
            return false;
        };
        let ran = self
            .oneshot(|| "compute one-shot".into(), Wait::Fence, |_, cmd| {
                // SAFETY: `cmd` is recording.
                unsafe { self.cmd_dispatch_pipeline(cmd, p, push_constants, groups) }
            })
            .is_ok();
        // A failed wait leaves the dispatch possibly running: keep the
        // pipeline (leaked) rather than destroy it under the GPU.
        if ran {
            self.destroy_graphics_pipeline(p.layout, p.pipeline);
        }
        ran
    }
}

/// Batched native Vulkan command buffer recording multiple compute dispatches
/// into a single `vkQueueSubmit`. Dropped unsubmitted, it still submits what
/// it recorded (without waiting), so `oneshot_fence` is signaled and the
/// command buffer leaves the recording state.
pub struct VkBatch<'a> {
    ctx: &'a VkContext,
    cmd_guard: crate::vklock::NativeGuard<'a, vk::CommandBuffer>,
    dispatches: usize,
    ended: bool,
}

impl VkBatch<'_> {
    pub fn dispatch_bda(
        &mut self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
    ) -> bool {
        let push_dwords = push_constants.len() as u32;
        let Some(p) = self.ctx.cached_compute_pipeline(key, spirv_words, push_dwords, required_subgroup_size) else {
            return false;
        };
        // SAFETY: the batch's command buffer is recording (begun in
        // `begin_batch`, ended only by `submit`).
        unsafe { self.ctx.cmd_dispatch_pipeline(*self.cmd_guard, p, push_constants, groups) };
        self.dispatches += 1;
        true
    }

    /// Ends and submits the batch signaling `oneshot_fence`, even when
    /// empty: the fence was reset by `begin_batch` and must signal again,
    /// or the next one-shot waits out its bound.
    fn submit(&mut self, drain: bool) -> bool {
        if lost() {
            return false;
        }
        self.ended = true;
        let ctx = self.ctx;
        let cmd = *self.cmd_guard;
        // SAFETY: `cmd` is recording and ours under `cmd_guard`.
        unsafe {
            if ctx.device.end_command_buffer(cmd).is_err() {
                return false;
            }
            let cmds = [cmd];
            let si = vk::SubmitInfo::default().command_buffers(&cmds);
            let _ql = ctx.queue_lock.lock();
            check("VkBatch submit", ctx.device.queue_submit(ctx.queue, &[si], ctx.oneshot_fence)).is_ok()
                && {
                    journal::set_last_oneshot(journal::submitted(None, || "compute batch (VkBatch)".into()));
                    true
                }
                && (!drain || {
                    let t = std::time::Instant::now();
                    let drained = check("VkBatch drain", ctx.device.queue_wait_idle(ctx.queue)).is_ok();
                    journal::waited("VkBatch drain", t, drained, None);
                    drained
                })
        }
    }

    pub fn submit_and_wait(mut self) -> bool {
        let drain = self.dispatches > 0;
        self.submit(drain)
    }
}

impl Drop for VkBatch<'_> {
    fn drop(&mut self) {
        if !self.ended {
            let _ = self.submit(false);
        }
    }
}
