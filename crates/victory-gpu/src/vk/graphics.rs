//! Graphics descriptor sets, passes and pipelines.

use super::*;

impl VkContext {
    /// Ensures the live `VK_EXT_descriptor_buffer` is allocated and returns its BDA.
    pub fn ensure_descriptor_heap_bda(&self, size: u64) -> Option<u64> {
        if !self.caps.descriptor_buffer {
            return None;
        }
        let mut guard = self.descriptor_heap_buf.lock();
        if let Some(buf) = guard.as_ref()
            && buf.size >= size
        {
            return Some(buf.bda);
        }
        let buf = self.alloc_descriptor_buffer(size)?;
        let bda = buf.bda;
        if let Some(old) = guard.replace(buf) {
            self.free_buffer(old);
        }
        Some(bda)
    }

    /// Updates binding `binding` (`0` = sampled image, `1` = sampler, `2` = storage image)
    /// on the shared `DescriptorSet 0`.
    pub fn update_descriptor_set_image(
        &self,
        binding: u32,
        descriptor_type: u32,
        image_view: u64,
        sampler: u64,
        image_layout: u32,
    ) {
        let info = VkDescriptorImageInfo {
            sampler,
            image_view,
            image_layout,
        };
        let write = VkWriteDescriptorSet {
            s_type: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
            p_next: std::ptr::null(),
            dst_set: *self.current_desc_set.lock(),
            dst_binding: binding,
            dst_array_element: 0,
            descriptor_count: 1,
            descriptor_type,
            image_info: &info,
            buffer_info: std::ptr::null(),
            texel_buffer_view: std::ptr::null(),
        };
        unsafe {
            (self.vk.update_descriptor_sets)(self.device, 1, &write, 0, std::ptr::null());
        }
    }

    pub fn execute_graphics_pass(
        &self,
        layout: u64,
        pipeline: u64,
        color_view: u64,
        width: u32,
        height: u32,
        push_constants: &[u32],
        vertex_count: u32,
        instance_count: u32,
    ) -> bool {
        self.execute_graphics_pass_with_depth(
            layout,
            pipeline,
            color_view,
            None,
            width,
            height,
            push_constants,
            vertex_count,
            instance_count,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_graphics_pass_with_depth(
        &self,
        layout: u64,
        pipeline: u64,
        color_view: u64,
        depth_view: Option<u64>,
        width: u32,
        height: u32,
        push_constants: &[u32],
        vertex_count: u32,
        instance_count: u32,
    ) -> bool {
        self.execute_graphics_pass_full(
            layout,
            pipeline,
            color_view,
            depth_view,
            width,
            height,
            push_constants,
            vertex_count,
            instance_count,
            None,
            &[],
            &[],
        )
    }

    /// Submits and waits on all batched native Vulkan graphics draws.
    pub fn flush_graphics_batch(&self) -> bool {
        let mut pending = self.pending_graphics.lock();
        if !*pending {
            return true;
        }
        let cmd_guard = self.graphics_cmd.lock();
        let cmd = *cmd_guard;
        *pending = false;
        // End and submit under the guards (nothing may re-record the command
        // buffer before it is submitted), then drop them: the wait below has
        // no timeout, and a drain that never returns must not sit on
        // `graphics_cmd`, `pending_graphics` or `queue_lock` (af-4's wedge
        // spread through exactly that hold).
        let submitted = unsafe {
            if (self.vk.end_cmd_buf)(cmd) != VK_SUCCESS {
                false
            } else {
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
                (self.vk.queue_submit)(self.queue, 1, &si, 0) == VK_SUCCESS
            }
        };
        drop(cmd_guard);
        drop(pending);
        if !submitted {
            return false;
        }
        // SAFETY: the queue handle is ours; the submit above is in flight.
        let drained = unsafe { (self.vk.queue_wait_idle)(self.queue) == VK_SUCCESS };
        if !drained {
            // Nothing may be purged or reset under a submission that may still
            // run: the retired images and the descriptor sets stay as they
            // are (purge's doc asks for a drained queue).
            return false;
        }
        // The wait above drained the queue: replaced sampled images may go now.
        self.purge_retired_images();
        // Reset the descriptor pool for the next batch and reuse set 0.
        unsafe { (self.vk.reset_descriptor_pool)(self.device, self.default_desc_pool, 0) };
        *self.current_desc_set.lock() = self.default_desc_set;
        true
    }

    /// Allocates a fresh descriptor set from the shared pool for the current
    /// draw/dispatch, so per-draw image writes do not clobber each other.
    pub fn alloc_current_desc_set(&self) -> u64 {
        let dsai = VkDescriptorSetAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            descriptor_pool: self.default_desc_pool,
            descriptor_set_count: 1,
            set_layouts: &self.default_set_layout,
        };
        let mut set = self.default_desc_set;
        let rc = unsafe { (self.vk.alloc_descriptor_sets)(self.device, &dsai, &mut set) };
        if rc == VK_SUCCESS {
            *self.current_desc_set.lock() = set;
        }
        set
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_graphics_pass_full(
        &self,
        layout: u64,
        pipeline: u64,
        color_view: u64,
        depth_view: Option<u64>,
        width: u32,
        height: u32,
        push_constants: &[u32],
        vertex_count: u32,
        instance_count: u32,
        indexed: Option<VkIndexedDraw>,
        vertex_buffers: &[(u32, u64, u64)],
        sampled_rt_images: &[u64],
    ) -> bool {
        let mut pending = self.pending_graphics.lock();
        let cmd_guard = self.graphics_cmd.lock();
        let cmd = *cmd_guard;
        unsafe {
            if !*pending {
                let bi = VkCommandBufferBeginInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                    p_next: std::ptr::null(),
                    flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                    inheritance_info: std::ptr::null(),
                };
                if (self.vk.begin_cmd_buf)(cmd, &bi) != VK_SUCCESS {
                    return false;
                }
                *pending = true;
            }
            let att = VkRenderingAttachmentInfo {
                s_type: VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
                p_next: std::ptr::null(),
                image_view: color_view,
                image_layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                resolve_mode: 0,
                resolve_image_view: 0,
                resolve_image_layout: 0,
                load_op: 0,  // LOAD (preserves prior draws; clears happen via clear_render_target)
                store_op: 0, // STORE
                clear_value: [0.0, 0.0, 0.0, 1.0],
            };
            let depth_att = VkRenderingAttachmentInfo {
                s_type: VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
                p_next: std::ptr::null(),
                image_view: depth_view.unwrap_or(0),
                image_layout: VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                resolve_mode: 0,
                resolve_image_view: 0,
                resolve_image_layout: 0,
                load_op: 0,  // LOAD
                store_op: 0, // STORE
                clear_value: [1.0, 0.0, 0.0, 0.0],
            };
            let ri = VkRenderingInfo {
                s_type: VK_STRUCTURE_TYPE_RENDERING_INFO,
                p_next: std::ptr::null(),
                flags: 0,
                render_area: VkRect2D { offset: [0, 0], extent: [width, height] },
                layer_count: 1,
                view_mask: 0,
                color_attachment_count: 1,
                color_attachments: &att,
                depth_attachment: if depth_view.is_some() { (&raw const depth_att).cast() } else { std::ptr::null() },
                stencil_attachment: std::ptr::null(),
            };
            if !sampled_rt_images.is_empty() {
                let range = VkImageSubresourceRange { aspect_mask: 1, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
                let barriers: Vec<VkImageMemoryBarrier> = sampled_rt_images.iter().map(|&img| VkImageMemoryBarrier {
                    s_type: 45, p_next: std::ptr::null(), src_access_mask: 0x100, dst_access_mask: 0x20,
                    old_layout: 2, new_layout: 5, src_queue_family_index: u32::MAX, dst_queue_family_index: u32::MAX,
                    image: img, subresource_range: range,
                }).collect();
                (self.vk.cmd_pipeline_barrier)(cmd, 0x400, 0xffffffff, 0, 0, std::ptr::null(), 0, std::ptr::null(), barriers.len() as u32, barriers.as_ptr());
            }
            (self.vk.cmd_begin_rendering)(cmd, &ri);
            (self.vk.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, pipeline);
            let cur_set = *self.current_desc_set.lock();
            (self.vk.cmd_bind_descriptor_sets)(
                cmd,
                VK_PIPELINE_BIND_POINT_GRAPHICS,
                layout,
                0,
                1,
                &cur_set,
                0,
                std::ptr::null(),
            );
            // Negative-height viewport flips Y so D3D12/Xbox (+Y up) NDC matches Vulkan.
            let vp = VkViewport {
                x: 0.0,
                y: height as f32,
                width: width as f32,
                height: -(height as f32),
                min_depth: 0.0,
                max_depth: 1.0,
            };
            let sc = VkRect2D { offset: [0, 0], extent: [width, height] };
            (self.vk.cmd_set_viewport)(cmd, 0, 1, &vp);
            (self.vk.cmd_set_scissor)(cmd, 0, 1, &sc);
            if !push_constants.is_empty() {
                (self.vk.cmd_push_constants)(
                    cmd,
                    layout,
                    VK_SHADER_STAGE_ALL_GRAPHICS,
                    0,
                    (push_constants.len() * 4) as u32,
                    push_constants.as_ptr().cast(),
                );
            }
            for &(slot, buf, off) in vertex_buffers {
                (self.vk.cmd_bind_vertex_buffers)(cmd, slot, 1, &buf, &off);
            }
            if let Some(idx) = indexed {
                (self.vk.cmd_bind_index_buffer)(cmd, idx.buffer, idx.offset, idx.index_type);
                (self.vk.cmd_draw_indexed)(
                    cmd,
                    vertex_count,
                    instance_count,
                    idx.first_index,
                    idx.vertex_offset,
                    idx.first_instance,
                );
            } else {
                (self.vk.cmd_draw)(cmd, vertex_count, instance_count, 0, 0);
            }
            (self.vk.cmd_end_rendering)(cmd);
            if !sampled_rt_images.is_empty() {
                let range = VkImageSubresourceRange { aspect_mask: 1, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
                let barriers: Vec<VkImageMemoryBarrier> = sampled_rt_images.iter().map(|&img| VkImageMemoryBarrier {
                    s_type: 45, p_next: std::ptr::null(), src_access_mask: 0x20, dst_access_mask: 0x100,
                    old_layout: 5, new_layout: 2, src_queue_family_index: u32::MAX, dst_queue_family_index: u32::MAX,
                    image: img, subresource_range: range,
                }).collect();
                (self.vk.cmd_pipeline_barrier)(cmd, 0x10000, 0x400, 0, 0, std::ptr::null(), 0, std::ptr::null(), barriers.len() as u32, barriers.as_ptr());
            }
            true
        }
    }

    pub(super) fn create_pipeline_layout(&self, stage_flags: u32, push_dwords: u32) -> Option<u64> {
        let pc_range = VkPushConstantRange {
            stage_flags,
            offset: 0,
            size: push_dwords * 4,
        };
        let plci = VkPipelineLayoutCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            set_layout_count: 1,
            set_layouts: &self.default_set_layout,
            push_constant_range_count: if push_dwords == 0 { 0 } else { 1 },
            push_constant_ranges: &pc_range,
        };
        let mut layout = 0u64;
        if unsafe { (self.vk.create_pipeline_layout)(self.device, &plci, std::ptr::null(), &mut layout) } == VK_SUCCESS {
            Some(layout)
        } else {
            None
        }
    }

    /// Compiles a native Vulkan 1.3 dynamic-rendering graphics pipeline from
    /// direct Vertex + Pixel SPIR-V shaders.
    pub fn compile_graphics_pipeline(
        &self,
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
    ) -> Option<(u64, u64)> {
        self.compile_graphics_pipeline_with_depth(vs_words, ps_words, push_dwords, color_format, 0)
    }

    /// Compiles a native Vulkan 1.3 dynamic-rendering graphics pipeline with an
    /// optional depth attachment format (`0` = no depth attachment).
    pub fn compile_graphics_pipeline_with_depth(
        &self,
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
        depth_format: u32,
    ) -> Option<(u64, u64)> {
        self.compile_graphics_pipeline_full(vs_words, ps_words, push_dwords, color_format, depth_format, 3, &[], &[])
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compile_graphics_pipeline_full(
        &self,
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
        depth_format: u32,
        topology: u32,
        bindings: &[VkVertexInputBindingDescription],
        attrs: &[VkVertexInputAttributeDescription],
    ) -> Option<(u64, u64)> {
        // Defaults preserve the previous behavior (alpha blend, no cull, depth
        // write when a depth format is present).
        self.compile_graphics_pipeline_full_ex(
            vs_words, ps_words, push_dwords, color_format, depth_format,
            u32::from(depth_format != 0), 3,
            topology, bindings, attrs,
            1, 0, u32::from(depth_format != 0),
            6, 7, 0, 1, 7, 0, 0xf,
        )
    }

    /// Like [`compile_graphics_pipeline_full`](Self::compile_graphics_pipeline_full),
    /// but takes the D3D12-derived `blend_enable`, `cull_mode`, and
    /// `depth_write_enable` so the Vulkan PSO matches the title's state.
    #[allow(clippy::too_many_arguments)]
    pub fn compile_graphics_pipeline_full_ex(
        &self,
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
        depth_format: u32,
        depth_test_enable: u32,
        depth_compare_op: u32,
        topology: u32,
        bindings: &[VkVertexInputBindingDescription],
        attrs: &[VkVertexInputAttributeDescription],
        blend_enable: u32,
        cull_mode: u32,
        depth_write_enable: u32,
        src_blend: u32,
        dst_blend: u32,
        blend_op: u32,
        src_blend_alpha: u32,
        dst_blend_alpha: u32,
        blend_op_alpha: u32,
        write_mask: u32,
    ) -> Option<(u64, u64)> {
        let make_mod = |words: &[u32]| -> Option<u64> {
            let smci = VkShaderModuleCreateInfo {
                s_type: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
                p_next: std::ptr::null(),
                flags: 0,
                code_size: words.len() * 4,
                code: words.as_ptr(),
            };
            let mut m = 0u64;
            if unsafe { (self.vk.create_shader_module)(self.device, &smci, std::ptr::null(), &mut m) } == VK_SUCCESS {
                Some(m)
            } else {
                tracing::warn!(words = words.len(), "native Vulkan graphics: create_shader_module failed");
                None
            }
        };
        let vs_mod = make_mod(vs_words)?;
        let Some(ps_mod) = make_mod(ps_words) else {
            unsafe { (self.vk.destroy_shader_module)(self.device, vs_mod, std::ptr::null()) };
            return None;
        };
        let Some(layout) = self.create_pipeline_layout(VK_SHADER_STAGE_ALL_GRAPHICS, push_dwords) else {
            tracing::warn!("native Vulkan graphics: create_pipeline_layout failed");
            unsafe {
                (self.vk.destroy_shader_module)(self.device, ps_mod, std::ptr::null());
                (self.vk.destroy_shader_module)(self.device, vs_mod, std::ptr::null());
            }
            return None;
        };
        let stages = [
            VkPipelineShaderStageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: std::ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_VERTEX_BIT,
                module: vs_mod,
                name: c"main".as_ptr().cast(),
                specialization_info: std::ptr::null(),
            },
            VkPipelineShaderStageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: std::ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_FRAGMENT_BIT,
                module: ps_mod,
                name: c"main".as_ptr().cast(),
                specialization_info: std::ptr::null(),
            },
        ];
        let vi = VkPipelineVertexInputStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            vertex_binding_description_count: bindings.len() as u32,
            vertex_binding_descriptions: if bindings.is_empty() {
                std::ptr::null()
            } else {
                bindings.as_ptr().cast()
            },
            vertex_attribute_description_count: attrs.len() as u32,
            vertex_attribute_descriptions: if attrs.is_empty() {
                std::ptr::null()
            } else {
                attrs.as_ptr().cast()
            },
        };
        let ia = VkPipelineInputAssemblyStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            topology,
            primitive_restart_enable: 0,
        };
        let dummy_vp = VkViewport {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let dummy_sc = VkRect2D {
            offset: [0, 0],
            extent: [1, 1],
        };
        let vp = VkPipelineViewportStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            viewport_count: 1,
            viewports: (&raw const dummy_vp).cast(),
            scissor_count: 1,
            scissors: (&raw const dummy_sc).cast(),
        };
        let rs = VkPipelineRasterizationStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            depth_clamp_enable: 0,
            rasterizer_discard_enable: 0,
            polygon_mode: 0,
            cull_mode,
            front_face: 1, // VK_FRONT_FACE_CLOCKWISE (negative-height viewport flips winding)
            depth_bias_enable: 0,
            depth_bias_constant_factor: 0.0,
            depth_bias_clamp: 0.0,
            depth_bias_slope_factor: 0.0,
            line_width: 1.0,
        };
        let ms = VkPipelineMultisampleStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            rasterization_samples: 1,
            sample_shading_enable: 0,
            min_sample_shading: 0.0,
            sample_mask: std::ptr::null(),
            alpha_to_coverage_enable: 0,
            alpha_to_one_enable: 0,
        };
        let cba = VkPipelineColorBlendAttachmentState {
            blend_enable,
            src_color_blend_factor: src_blend,
            dst_color_blend_factor: dst_blend,
            color_blend_op: blend_op,
            src_alpha_blend_factor: src_blend_alpha,
            dst_alpha_blend_factor: dst_blend_alpha,
            alpha_blend_op: blend_op_alpha,
            color_write_mask: write_mask,
        };
        let cb = VkPipelineColorBlendStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            logic_op_enable: 0,
            logic_op: 0,
            attachment_count: 1,
            attachments: &cba,
            blend_constants: [0.0; 4],
        };
        let dyn_states = [0u32, 1u32]; // VIEWPORT, SCISSOR
        let ds = VkPipelineDynamicStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            dynamic_state_count: 2,
            dynamic_states: dyn_states.as_ptr(),
        };
        let rend = VkPipelineRenderingCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO,
            p_next: std::ptr::null(),
            view_mask: 0,
            color_attachment_count: 1,
            color_attachment_formats: &color_format,
            depth_attachment_format: depth_format,
            stencil_attachment_format: 0,
        };
        let depth_stencil = VkPipelineDepthStencilStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            // The title pipeline's depth test governs, not the mere presence
            // of a bound depth target; keep it off without an attachment.
            depth_test_enable: depth_test_enable.min(u32::from(depth_format != 0)),
            depth_write_enable,
            depth_compare_op,
            depth_bounds_test_enable: 0,
            stencil_test_enable: 0,
            front: VkStencilOpState::default(),
            back: VkStencilOpState::default(),
            min_depth_bounds: 0.0,
            max_depth_bounds: 1.0,
        };
        let gpci = VkGraphicsPipelineCreateInfo {
            s_type: VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO,
            p_next: (&raw const rend).cast(),
            flags: 0,
            stage_count: 2,
            stages: stages.as_ptr(),
            vertex_input_state: &vi,
            input_assembly_state: &ia,
            tessellation_state: std::ptr::null(),
            viewport_state: &vp,
            rasterization_state: &rs,
            multisample_state: &ms,
            depth_stencil_state: if depth_format != 0 {
                (&raw const depth_stencil).cast()
            } else {
                std::ptr::null()
            },
            color_blend_state: &cb,
            dynamic_state: &ds,
            layout,
            render_pass: 0,
            subpass: 0,
            base_pipeline_handle: 0,
            base_pipeline_index: -1,
        };
        let mut pipeline = 0u64;
        let rc = unsafe {
            (self.vk.create_graphics_pipelines)(self.device, 0, 1, &gpci, std::ptr::null(), &mut pipeline)
        };
        let ok = rc == VK_SUCCESS;
        if !ok {
            tracing::warn!(rc, color_format, depth_format, topology, bindings = bindings.len(), attrs = attrs.len(), "native Vulkan graphics: create_graphics_pipelines failed");
        }
        unsafe {
            (self.vk.destroy_shader_module)(self.device, ps_mod, std::ptr::null());
            (self.vk.destroy_shader_module)(self.device, vs_mod, std::ptr::null());
        }
        if ok {
            Some((layout, pipeline))
        } else {
            unsafe { (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null()) };
            None
        }
    }

    pub fn destroy_graphics_pipeline(&self, layout: u64, pipeline: u64) {
        unsafe {
            (self.vk.destroy_pipeline)(self.device, pipeline, std::ptr::null());
            (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null());
        }
    }

    /// Returns a cached native Vulkan graphics `(layout, pipeline)` for
    /// `(vs_key, ps_key, color_format)`.
    pub fn get_or_compile_graphics_pipeline(
        &self,
        vs_key: [u8; 32],
        ps_key: [u8; 32],
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
    ) -> Option<(u64, u64)> {
        self.get_or_compile_graphics_pipeline_with_depth(
            vs_key,
            ps_key,
            vs_words,
            ps_words,
            push_dwords,
            color_format,
            0,
        )
    }

    /// Returns a cached native Vulkan graphics `(layout, pipeline)` for
    /// `(vs_key, ps_key, color_format, depth_format)`.
    #[allow(clippy::too_many_arguments)]
    pub fn get_or_compile_graphics_pipeline_with_depth(
        &self,
        vs_key: [u8; 32],
        ps_key: [u8; 32],
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
        depth_format: u32,
    ) -> Option<(u64, u64)> {
        self.get_or_compile_graphics_pipeline_full(
            vs_key,
            ps_key,
            vs_words,
            ps_words,
            push_dwords,
            color_format,
            depth_format,
            u32::from(depth_format != 0),
            3,
            3,
            &[],
            &[],
            1,
            0,
            u32::from(depth_format != 0),
            6, 7, 0, 1, 7, 0, 0xf,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn get_or_compile_graphics_pipeline_full(
        &self,
        vs_key: [u8; 32],
        ps_key: [u8; 32],
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
        depth_format: u32,
        depth_test_enable: u32,
        depth_compare_op: u32,
        topology: u32,
        bindings: &[VkVertexInputBindingDescription],
        attrs: &[VkVertexInputAttributeDescription],
        blend_enable: u32,
        cull_mode: u32,
        depth_write_enable: u32,
        src_blend: u32,
        dst_blend: u32,
        blend_op: u32,
        src_blend_alpha: u32,
        dst_blend_alpha: u32,
        blend_op_alpha: u32,
        write_mask: u32,
    ) -> Option<(u64, u64)> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bindings.hash(&mut h);
        attrs.hash(&mut h);
        blend_enable.hash(&mut h);
        cull_mode.hash(&mut h);
        depth_write_enable.hash(&mut h);
        depth_test_enable.hash(&mut h);
        depth_compare_op.hash(&mut h);
        src_blend.hash(&mut h);
        dst_blend.hash(&mut h);
        blend_op.hash(&mut h);
        src_blend_alpha.hash(&mut h);
        dst_blend_alpha.hash(&mut h);
        blend_op_alpha.hash(&mut h);
        write_mask.hash(&mut h);
        let vi_hash = h.finish();
        let key = (vs_key, ps_key, color_format, depth_format, topology, vi_hash);
        {
            let cache = self.graphics_cache.lock();
            if let Some(&entry) = cache.get(&key) {
                return Some(entry);
            }
        }
        let compiled = self.compile_graphics_pipeline_full_ex(
            vs_words,
            ps_words,
            push_dwords,
            color_format,
            depth_format,
            depth_test_enable,
            depth_compare_op,
            topology,
            bindings,
            attrs,
            blend_enable,
            cull_mode,
            depth_write_enable,
            src_blend,
            dst_blend,
            blend_op,
            src_blend_alpha,
            dst_blend_alpha,
            blend_op_alpha,
            write_mask,
        )?;
        let mut cache = self.graphics_cache.lock();
        cache.insert(key, compiled);
        Some(compiled)
    }

}
