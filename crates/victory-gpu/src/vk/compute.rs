//! Compute pipelines, dispatches and their batching.

use super::*;

impl VkContext {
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
    }

    /// Like [`queue_compute_dispatch`](Self::queue_compute_dispatch), but also
    /// binds 2D sampled-image SRVs and a storage-image UAV into the shared
    /// descriptor set (`bindings 0..15` SRVs, `16..31` samplers, `32` UAV),
    /// transitioning each image's layout for the dispatch and back afterward so
    /// `readback_render_target` and later graphics passes see valid layouts.
    /// `images` entries are `(binding, image_view, image, is_uav)`.
    #[allow(clippy::too_many_arguments)]
    pub fn queue_compute_dispatch_images(
        &self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
        uav_readbacks: &[(u64, usize)],
        images: &[(u32, u64, u64, bool)],
    ) -> bool {
        let push_dwords = push_constants.len() as u32;
        let cache_key = (key, required_subgroup_size, push_dwords);
        let compiled = {
            let mut cache = self.pipeline_cache.lock();
            if let Some(&entry) = cache.get(&cache_key) {
                entry
            } else {
                let Some(entry) = self.compile_compute_pipeline(spirv_words, push_dwords, required_subgroup_size) else {
                    return false;
                };
                cache.insert(cache_key, entry);
                entry
            }
        };
        // Bind SRVs (0..15) + samplers (16..31) + UAV (32) into the shared set.
        let n_samp = crate::vk::GRAPHICS_MAX_SAMPLED_IMAGES;
        for &(binding, view, _img, is_uav) in images {
            if is_uav {
                self.update_descriptor_set_image(binding, 3, view, 0, 1); // STORAGE_IMAGE, GENERAL
            } else {
                self.update_descriptor_set_image(binding, 2, view, self.default_sampler(), 5); // SAMPLED_IMAGE, SHADER_READ_ONLY
                self.update_descriptor_set_image(n_samp + binding, 0, 0, self.default_sampler(), 0); // SAMPLER
            }
        }
        let mut batch = self.pending_batch.lock();
        let cmd_guard = self.compute_cmd.lock();
        let cmd = *cmd_guard;
        unsafe {
            if !batch.recording {
                let bi = VkCommandBufferBeginInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                    p_next: std::ptr::null(),
                    flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                    inheritance_info: std::ptr::null(),
                };
                if (self.vk.begin_cmd_buf)(cmd, &bi) != VK_SUCCESS {
                    return false;
                }
                batch.recording = true;
            }
            // Transition bound images into the layouts the dispatch reads/writes.
            for &(_binding, _view, image, is_uav) in images.iter().filter(|e| e.2 != 0) {
                let (old, new) = if is_uav {
                    (VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL, VK_IMAGE_LAYOUT_GENERAL)
                } else {
                    (VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL)
                };
                let barrier = VkImageMemoryBarrier {
                    s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                    p_next: std::ptr::null(),
                    src_access_mask: VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                    dst_access_mask: if is_uav { VK_ACCESS_SHADER_WRITE_BIT } else { VK_ACCESS_SHADER_READ_BIT },
                    old_layout: old,
                    new_layout: new,
                    src_queue_family_index: u32::MAX,
                    dst_queue_family_index: u32::MAX,
                    image,
                    subresource_range: VkImageSubresourceRange {
                        aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                };
                (self.vk.cmd_pipeline_barrier)(
                    cmd,
                    VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                    VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    0,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    1,
                    &barrier,
                );
            }
            (self.vk.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, compiled.pipeline);
            if !images.is_empty() {
                let cur_set = *self.current_desc_set.lock();
                (self.vk.cmd_bind_descriptor_sets)(
                    cmd,
                    VK_PIPELINE_BIND_POINT_COMPUTE,
                    compiled.layout,
                    0,
                    1,
                    &cur_set,
                    0,
                    std::ptr::null(),
                );
            }
            if !push_constants.is_empty() {
                (self.vk.cmd_push_constants)(
                    cmd,
                    compiled.layout,
                    VK_SHADER_STAGE_COMPUTE_BIT,
                    0,
                    push_dwords * 4,
                    push_constants.as_ptr().cast(),
                );
            }
            (self.vk.cmd_dispatch)(cmd, groups[0], groups[1], groups[2]);
            // Transition UAVs back to COLOR_ATTACHMENT_OPTIMAL for readback/graphics.
            for &(_binding, _view, image, _is_uav) in images.iter().filter(|e| e.3) {
                let barrier = VkImageMemoryBarrier {
                    s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                    p_next: std::ptr::null(),
                    src_access_mask: VK_ACCESS_SHADER_WRITE_BIT,
                    dst_access_mask: VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                    old_layout: VK_IMAGE_LAYOUT_GENERAL,
                    new_layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                    src_queue_family_index: u32::MAX,
                    dst_queue_family_index: u32::MAX,
                    image,
                    subresource_range: VkImageSubresourceRange {
                        aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                };
                (self.vk.cmd_pipeline_barrier)(
                    cmd,
                    VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                    0,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    1,
                    &barrier,
                );
            }
        }
        batch.dispatches += 1;
        batch.uavs.extend_from_slice(uav_readbacks);
        true
    }

    /// Submits any pending batched compute dispatches in a single `vkQueueSubmit`
    /// and syncs recorded UAV ranges back to title memory.
    pub fn flush_compute_batch(&self, sparse: Option<&VkSparseBackend<'_>>) -> bool {
        let mut batch = self.pending_batch.lock();
        let cmd_guard = self.compute_cmd.lock();
        let cmd = *cmd_guard;
        if !batch.recording || batch.dispatches == 0 {
            batch.recording = false;
            batch.dispatches = 0;
            batch.uavs.clear();
            return true;
        }
        let ok = unsafe {
            let mut good = (self.vk.end_cmd_buf)(cmd) == VK_SUCCESS;
            if good {
                let _ql = self.queue_lock.lock();
                let si = VkSubmitInfo {
                    s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                    p_next: std::ptr::null(),
                    wait_sem_count: 0,
                    wait_sems: std::ptr::null(),
                    wait_dst_stage_mask: std::ptr::null(),
                    command_buffer_count: 1,
                    command_buffers: &cmd,
                    signal_sem_count: 0,
                    signal_sems: std::ptr::null(),
                };
                let reset_ok = (self.vk.reset_fences)(self.device, 1, &self.batch_fence) == VK_SUCCESS;
                let sub_ok = reset_ok && (self.vk.queue_submit)(self.queue, 1, &si, self.batch_fence) == VK_SUCCESS;
                let wait_rc = if sub_ok {
                    (self.vk.wait_for_fences)(self.device, 1, &self.batch_fence, 1, 5_000_000_000)
                } else {
                    -1
                };
                if sub_ok && wait_rc != VK_SUCCESS {
                    tracing::warn!(
                        rc = wait_rc,
                        "native Vulkan compute wait failed or timed out after 5s"
                    );
                }
                good = sub_ok && wait_rc == VK_SUCCESS;
            }
            good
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
        unsafe { (self.vk.reset_descriptor_pool)(self.device, self.default_desc_pool, 0) };
        *self.current_desc_set.lock() = self.default_desc_set;
        ok
    }

    pub(super) fn compile_compute_pipeline(
        &self,
        spirv_words: &[u32],
        push_dwords: u32,
        required_subgroup_size: Option<u32>,
    ) -> Option<CachedComputePipeline> {
        let smci = VkShaderModuleCreateInfo {
            s_type: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            code_size: spirv_words.len() * 4,
            code: spirv_words.as_ptr(),
        };
        let mut module = 0u64;
        if unsafe { (self.vk.create_shader_module)(self.device, &smci, std::ptr::null(), &mut module) } != VK_SUCCESS {
            return None;
        }
        let Some(layout) = self.create_pipeline_layout(VK_SHADER_STAGE_COMPUTE_BIT, push_dwords) else {
            unsafe { (self.vk.destroy_shader_module)(self.device, module, std::ptr::null()) };
            return None;
        };
        let sg_info = VkPipelineShaderStageRequiredSubgroupSizeCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_REQUIRED_SUBGROUP_SIZE_CREATE_INFO,
            p_next: std::ptr::null(),
            required_subgroup_size: required_subgroup_size.unwrap_or(32),
        };
        let stage_p_next = if required_subgroup_size.is_some() && self.caps.subgroup64 {
            (&raw const sg_info).cast()
        } else {
            std::ptr::null()
        };
        let cpci = VkComputePipelineCreateInfo {
            s_type: VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            stage: VkPipelineShaderStageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: stage_p_next,
                flags: 0,
                stage: VK_SHADER_STAGE_COMPUTE_BIT,
                module,
                name: c"main".as_ptr().cast(),
                specialization_info: std::ptr::null(),
            },
            layout,
            base_pipeline_handle: 0,
            base_pipeline_index: -1,
        };
        let mut pipeline = 0u64;
        tracing::info!(
            push_dwords,
            words = spirv_words.len(),
            ?required_subgroup_size,
            subgroup64 = self.caps.subgroup64,
            "compiling native Vulkan compute pipeline"
        );
        let ok = unsafe {
            (self.vk.create_compute_pipelines)(self.device, 0, 1, &cpci, std::ptr::null(), &mut pipeline) == VK_SUCCESS
        };
        unsafe { (self.vk.destroy_shader_module)(self.device, module, std::ptr::null()) };
        if !ok {
            unsafe { (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null()) };
            return None;
        }
        Some(CachedComputePipeline { layout, pipeline })
    }

    /// Dispatches a cached SPIR-V BDA compute pipeline using a reusable command buffer.
    pub fn dispatch_cached_spirv_bda(
        &self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
    ) -> bool {
        let push_dwords = push_constants.len() as u32;
        let cache_key = (key, required_subgroup_size, push_dwords);
        let compiled = {
            let mut cache = self.pipeline_cache.lock();
            if let Some(&entry) = cache.get(&cache_key) {
                entry
            } else {
                let Some(entry) = self.compile_compute_pipeline(spirv_words, push_dwords, required_subgroup_size) else {
                    return false;
                };
                cache.insert(cache_key, entry);
                entry
            }
        };
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        let rearmed = self.rearm_oneshot();
        unsafe {
            let bi = VkCommandBufferBeginInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                p_next: std::ptr::null(),
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                inheritance_info: std::ptr::null(),
            };
            let mut good = rearmed && (self.vk.begin_cmd_buf)(cmd, &bi) == VK_SUCCESS;
            if good {
                (self.vk.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, compiled.pipeline);
                if !push_constants.is_empty() {
                    (self.vk.cmd_push_constants)(
                        cmd,
                        compiled.layout,
                        VK_SHADER_STAGE_COMPUTE_BIT,
                        0,
                        push_dwords * 4,
                        push_constants.as_ptr().cast(),
                    );
                }
                (self.vk.cmd_dispatch)(cmd, groups[0], groups[1], groups[2]);
                good = (self.vk.end_cmd_buf)(cmd) == VK_SUCCESS;
            }
            if good {
                let _ql = self.queue_lock.lock();
                let si = VkSubmitInfo {
                    s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                    p_next: std::ptr::null(),
                    wait_sem_count: 0,
                    wait_sems: std::ptr::null(),
                    wait_dst_stage_mask: std::ptr::null(),
                    command_buffer_count: 1,
                    command_buffers: &cmd,
                    signal_sem_count: 0,
                    signal_sems: std::ptr::null(),
                };
                let reset_ok = (self.vk.reset_fences)(self.device, 1, &self.oneshot_fence) == VK_SUCCESS;
                let sub_ok = reset_ok && (self.vk.queue_submit)(self.queue, 1, &si, self.oneshot_fence) == VK_SUCCESS;
                let wait_rc = if sub_ok {
                    (self.vk.wait_for_fences)(self.device, 1, &self.oneshot_fence, 1, 5_000_000_000)
                } else {
                    -1
                };
                if sub_ok && wait_rc != VK_SUCCESS {
                    tracing::warn!(
                        rc = wait_rc,
                        "native Vulkan compute wait failed or timed out after 5s"
                    );
                }
                good = sub_ok && wait_rc == VK_SUCCESS;
            }
            good
        }
    }

    /// Allocates a host-visible `VK_EXT_descriptor_buffer` resource descriptor
    /// buffer with a 64-bit BDA pointer.
    pub fn alloc_descriptor_buffer(&self, size: u64) -> Option<VkBdaBuffer> {
        if !self.caps.descriptor_buffer || size == 0 {
            return None;
        }
        let bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            size,
            usage: VK_BUFFER_USAGE_RESOURCE_DESCRIPTOR_BUFFER_BIT_EXT
                | VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            queue_family_indices: std::ptr::null(),
        };
        let mut buffer = 0u64;
        if unsafe { (self.vk.create_buffer)(self.device, &bci, std::ptr::null(), &mut buffer) } != VK_SUCCESS {
            return None;
        }
        let mut reqs = VkMemoryRequirements::default();
        unsafe { (self.vk.get_buf_mem_reqs)(self.device, buffer, &mut reqs) };
        let mem_type = self.find_memory_type(
            reqs.memory_type_bits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
        )?;
        let flags_info = VkMemoryAllocateFlagsInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
            p_next: std::ptr::null(),
            flags: VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT,
            device_mask: 0,
        };
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&raw const flags_info).cast(),
            allocation_size: reqs.size,
            memory_type_index: mem_type,
        };
        let mut memory = 0u64;
        if unsafe { (self.vk.alloc_mem)(self.device, &mai, std::ptr::null(), &mut memory) } != VK_SUCCESS {
            unsafe { (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null()) };
            return None;
        }
        if unsafe { (self.vk.bind_buf_mem)(self.device, buffer, memory, 0) } != VK_SUCCESS {
            unsafe {
                (self.vk.free_mem)(self.device, memory, std::ptr::null());
                (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null());
            }
            return None;
        }
        let bdai = VkBufferDeviceAddressInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO,
            p_next: std::ptr::null(),
            buffer,
        };
        let bda = unsafe { (self.vk.get_bda)(self.device, &bdai) };
        Some(VkBdaBuffer { buffer, memory, size, bda })
    }

    /// Begins a batched native Vulkan command buffer for recording multiple
    /// compute dispatches in a single `vkQueueSubmit`.
    pub fn begin_batch(&self) -> Option<VkBatch<'_>> {
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        let rearmed = self.rearm_oneshot();
        let bi = VkCommandBufferBeginInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            p_next: std::ptr::null(),
            flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
            inheritance_info: std::ptr::null(),
        };
        if !rearmed {
            return None;
        }
        // SAFETY: `reusable_cmd`, re-armed above so nothing pending uses it.
        if unsafe { (self.vk.begin_cmd_buf)(cmd, &bi) } != VK_SUCCESS {
            return None;
        }
        Some(VkBatch { ctx: self, cmd_guard, dispatches: 0 })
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
        let smci = VkShaderModuleCreateInfo {
            s_type: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            code_size: spirv_words.len() * 4,
            code: spirv_words.as_ptr(),
        };
        let mut module = 0u64;
        if unsafe { (self.vk.create_shader_module)(self.device, &smci, std::ptr::null(), &mut module) } != VK_SUCCESS {
            return false;
        }
        let Some(layout) = self.create_pipeline_layout(VK_SHADER_STAGE_COMPUTE_BIT, push_constants.len() as u32) else {
            unsafe { (self.vk.destroy_shader_module)(self.device, module, std::ptr::null()) };
            return false;
        };
        let sg_info = VkPipelineShaderStageRequiredSubgroupSizeCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_REQUIRED_SUBGROUP_SIZE_CREATE_INFO,
            p_next: std::ptr::null(),
            required_subgroup_size: required_subgroup_size.unwrap_or(32),
        };
        let stage_p_next = if required_subgroup_size.is_some() && self.caps.subgroup64 {
            (&raw const sg_info).cast()
        } else {
            std::ptr::null()
        };
        let cpci = VkComputePipelineCreateInfo {
            s_type: VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            stage: VkPipelineShaderStageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: stage_p_next,
                flags: 0,
                stage: VK_SHADER_STAGE_COMPUTE_BIT,
                module,
                name: c"main".as_ptr().cast(),
                specialization_info: std::ptr::null(),
            },
            layout,
            base_pipeline_handle: 0,
            base_pipeline_index: -1,
        };
        let mut pipeline = 0u64;
        let ok = unsafe {
            (self.vk.create_compute_pipelines)(self.device, 0, 1, &cpci, std::ptr::null(), &mut pipeline) == VK_SUCCESS
        };
        if !ok {
            unsafe {
                (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null());
                (self.vk.destroy_shader_module)(self.device, module, std::ptr::null());
            }
            return false;
        }
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        let rearmed = self.rearm_oneshot();
        let ran = unsafe {
            let bi = VkCommandBufferBeginInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                p_next: std::ptr::null(),
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                inheritance_info: std::ptr::null(),
            };
            let mut good = rearmed && (self.vk.begin_cmd_buf)(cmd, &bi) == VK_SUCCESS;
            if good {
                (self.vk.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
                if !push_constants.is_empty() {
                    (self.vk.cmd_push_constants)(
                        cmd,
                        layout,
                        VK_SHADER_STAGE_COMPUTE_BIT,
                        0,
                        (push_constants.len() * 4) as u32,
                        push_constants.as_ptr().cast(),
                    );
                }
                (self.vk.cmd_dispatch)(cmd, groups[0], groups[1], groups[2]);
                good = (self.vk.end_cmd_buf)(cmd) == VK_SUCCESS;
            }
            if good {
                let _ql = self.queue_lock.lock();
                let si = VkSubmitInfo {
                    s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                    p_next: std::ptr::null(),
                    wait_sem_count: 0,
                    wait_sems: std::ptr::null(),
                    wait_dst_stage_mask: std::ptr::null(),
                    command_buffer_count: 1,
                    command_buffers: &cmd,
                    signal_sem_count: 0,
                    signal_sems: std::ptr::null(),
                };
                let reset_ok = (self.vk.reset_fences)(self.device, 1, &self.oneshot_fence) == VK_SUCCESS;
                let sub_ok = reset_ok && (self.vk.queue_submit)(self.queue, 1, &si, self.oneshot_fence) == VK_SUCCESS;
                let wait_rc = if sub_ok {
                    (self.vk.wait_for_fences)(self.device, 1, &self.oneshot_fence, 1, 5_000_000_000)
                } else {
                    -1
                };
                if sub_ok && wait_rc != VK_SUCCESS {
                    tracing::warn!(
                        rc = wait_rc,
                        "native Vulkan compute wait failed or timed out after 5s"
                    );
                }
                good = sub_ok && wait_rc == VK_SUCCESS;
            }
            (self.vk.destroy_pipeline)(self.device, pipeline, std::ptr::null());
            (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null());
            (self.vk.destroy_shader_module)(self.device, module, std::ptr::null());
            good
        };
        drop(cmd_guard);
        ran
    }
}

/// Batched native Vulkan command buffer recording multiple compute dispatches
/// into a single `vkQueueSubmit`.
pub struct VkBatch<'a> {
    ctx: &'a VkContext,
    cmd_guard: crate::vklock::NativeGuard<'a, *mut c_void>,
    dispatches: usize,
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
        let cache_key = (key, required_subgroup_size, push_dwords);
        let compiled = {
            let mut cache = self.ctx.pipeline_cache.lock();
            if let Some(&entry) = cache.get(&cache_key) {
                entry
            } else {
                let Some(entry) = self.ctx.compile_compute_pipeline(spirv_words, push_dwords, required_subgroup_size) else {
                    return false;
                };
                cache.insert(cache_key, entry);
                entry
            }
        };
        let cmd = *self.cmd_guard;
        unsafe {
            (self.ctx.vk.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, compiled.pipeline);
            if !push_constants.is_empty() {
                (self.ctx.vk.cmd_push_constants)(
                    cmd,
                    compiled.layout,
                    VK_SHADER_STAGE_COMPUTE_BIT,
                    0,
                    push_dwords * 4,
                    push_constants.as_ptr().cast(),
                );
            }
            (self.ctx.vk.cmd_dispatch)(cmd, groups[0], groups[1], groups[2]);
        }
        self.dispatches += 1;
        true
    }

    pub fn submit_and_wait(self) -> bool {
        let cmd = *self.cmd_guard;
        unsafe {
            if (self.ctx.vk.end_cmd_buf)(cmd) != VK_SUCCESS {
                return false;
            }
            if self.dispatches == 0 {
                return true;
            }
            let _ql = self.ctx.queue_lock.lock();
            let si = VkSubmitInfo {
                s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                p_next: std::ptr::null(),
                wait_sem_count: 0,
                wait_sems: std::ptr::null(),
                wait_dst_stage_mask: std::ptr::null(),
                command_buffer_count: 1,
                command_buffers: &cmd,
                signal_sem_count: 0,
                signal_sems: std::ptr::null(),
            };
            (self.ctx.vk.queue_submit)(self.ctx.queue, 1, &si, self.ctx.oneshot_fence) == VK_SUCCESS
                && (self.ctx.vk.queue_wait_idle)(self.ctx.queue) == VK_SUCCESS
        }
    }
}
