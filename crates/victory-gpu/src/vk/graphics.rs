//! Graphics descriptor sets, passes and pipelines.

use super::pso::{GraphicsPass, GraphicsPipelineDesc};
use super::submit::{cmd_image_barriers, image_barrier};
use super::*;

/// Graphics pipelines are cached by both shaders' hashes and the rest of
/// what they are built from.
pub(super) type GraphicsKey = ([u8; 32], [u8; 32], GraphicsPipelineDesc);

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

    /// Writes one image or sampler descriptor at `binding` of the current set.
    pub fn update_descriptor_set_image(
        &self,
        binding: u32,
        descriptor_type: vk::DescriptorType,
        image_view: vk::ImageView,
        sampler: vk::Sampler,
        image_layout: vk::ImageLayout,
    ) {
        let info = [vk::DescriptorImageInfo { sampler, image_view, image_layout }];
        let write = vk::WriteDescriptorSet::default()
            .dst_set(*self.current_desc_set.lock())
            .dst_binding(binding)
            .descriptor_type(descriptor_type)
            .image_info(&info);
        // SAFETY: the set is live (from `default_desc_pool`, not reset under
        // a recorded batch: resets follow a drained flush), and the view or
        // sampler belongs to this device.
        unsafe { self.device.update_descriptor_sets(&[write], &[]) };
    }

    /// Binds `view` as sampled image `slot` (shader-read layout) and the
    /// default sampler as sampler `slot` of the current set.
    pub fn bind_sampled_image(&self, slot: u32, view: vk::ImageView) {
        let read = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        self.update_descriptor_set_image(slot, vk::DescriptorType::SAMPLED_IMAGE, view, vk::Sampler::null(), read);
        self.update_descriptor_set_image(
            GRAPHICS_MAX_SAMPLED_IMAGES + slot,
            vk::DescriptorType::SAMPLER,
            vk::ImageView::null(),
            self.default_sampler(),
            read,
        );
    }

    /// Binds `view` as the storage image at `binding` (`GENERAL` layout).
    pub fn bind_storage_image(&self, binding: u32, view: vk::ImageView) {
        self.update_descriptor_set_image(
            binding,
            vk::DescriptorType::STORAGE_IMAGE,
            view,
            vk::Sampler::null(),
            vk::ImageLayout::GENERAL,
        );
    }

    /// Submits and waits on all batched native Vulkan graphics draws.
    pub fn flush_graphics_batch(&self) -> bool {
        if lost() {
            return false;
        }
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
        // SAFETY: `cmd` is recording (pending) and ours under `cmd_guard`.
        let submitted = unsafe {
            self.device.end_command_buffer(cmd).is_ok() && {
                let cmds = [cmd];
                let si = vk::SubmitInfo::default().command_buffers(&cmds);
                let _ql = self.queue_lock.lock();
                let ok = check("graphics batch submit", self.device.queue_submit(self.queue, &[si], vk::Fence::null())).is_ok();
                if ok {
                    journal::submitted(Some(journal::Lane::Graphics), String::new);
                }
                ok
            }
        };
        drop(cmd_guard);
        drop(pending);
        if !submitted {
            return false;
        }
        // SAFETY: the queue handle is ours; the submit above is in flight.
        let t = std::time::Instant::now();
        let drained = check("graphics batch drain", unsafe { self.device.queue_wait_idle(self.queue) }).is_ok();
        journal::waited("graphics batch drain", t, drained, None);
        if !drained {
            // Nothing may be purged or reset under a submission that may still
            // run: the retired images and the descriptor sets stay as they
            // are (purge's doc asks for a drained queue).
            return false;
        }
        // The wait above drained the queue: replaced sampled images may go now.
        self.purge_retired_images();
        self.reset_desc_pool_if_idle();
        true
    }

    /// Frees every descriptor set of the pool for reuse, when nothing can
    /// still use one: no graphics or compute batch is recording (they bind
    /// the current set), and the last one-shot (the present's sets) has
    /// completed. Else the pool keeps its sets until a later flush. The
    /// reset frees the current set too, so a new one takes its place.
    fn reset_desc_pool_if_idle(&self) {
        // Order: pending_graphics, pending_batch, reusable_cmd,
        // current_desc_set, as the batches and the present take them.
        let pending = self.pending_graphics.lock();
        let batch = self.pending_batch.lock();
        if *pending || batch.recording {
            return;
        }
        let _cmd = self.reusable_cmd.lock();
        if !self.wait_oneshot_signaled() {
            return;
        }
        let mut current = self.current_desc_set.lock();
        let layouts = [self.default_set_layout];
        let dsai = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.default_desc_pool)
            .set_layouts(&layouts);
        // SAFETY: no recorded or pending command buffer holds a set from
        // the pool (checked above, under the locks that record them).
        let fresh = unsafe {
            self.device.reset_descriptor_pool(self.default_desc_pool, vk::DescriptorPoolResetFlags::empty()).is_ok()
        }
        .then(|| {
            // SAFETY: the pool and layout belong to this device.
            unsafe { self.device.allocate_descriptor_sets(&dsai) }.ok().map(|s| s[0])
        })
        .flatten();
        match fresh {
            Some(set) => *current = set,
            None => {
                *current = vk::DescriptorSet::null();
                tracing::warn!("native Vulkan: no descriptor set after the pool reset");
            }
        }
    }

    /// Allocates a fresh descriptor set from the shared pool for the current
    /// draw/dispatch, so per-draw image writes do not clobber each other.
    /// On an exhausted pool the current set stays (and is returned).
    pub fn alloc_current_desc_set(&self) -> vk::DescriptorSet {
        let layouts = [self.default_set_layout];
        let dsai = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.default_desc_pool)
            .set_layouts(&layouts);
        let mut current = self.current_desc_set.lock();
        // SAFETY: the pool and layout belong to this device; the pool is
        // reset only after a drain, never during this call (`current` held).
        if let Ok(sets) = unsafe { self.device.allocate_descriptor_sets(&dsai) } {
            *current = sets[0];
        }
        *current
    }

    /// Records one draw into the pending graphics batch, begun if none is.
    pub fn execute_graphics_pass(&self, pass: &GraphicsPass<'_>) -> bool {
        if lost() {
            return false;
        }
        let mut pending = self.pending_graphics.lock();
        let cmd_guard = self.graphics_cmd.lock();
        let cmd = *cmd_guard;
        let d = &self.device;
        let extent = vk::Extent2D { width: pass.width, height: pass.height };
        let att = [vk::RenderingAttachmentInfo::default()
            .image_view(pass.color_view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            // LOAD preserves prior draws; clears go through clear_render_target.
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let depth_att = pass.depth_view.map(|view| {
            vk::RenderingAttachmentInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::LOAD)
                .store_op(vk::AttachmentStoreOp::STORE)
        });
        let mut ri = vk::RenderingInfo::default()
            .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent })
            .layer_count(1)
            .color_attachments(&att);
        if let Some(depth) = depth_att.as_ref() {
            ri = ri.depth_attachment(depth);
        }
        let color = vk::ImageAspectFlags::COLOR;
        let (att_l, read_l) = (vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let (cw, sr) = (vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::AccessFlags::SHADER_READ);
        let to_read: Vec<_> =
            pass.sampled_rt_images.iter().map(|&img| image_barrier(img, color, (att_l, read_l), (cw, sr))).collect();
        let to_att: Vec<_> =
            pass.sampled_rt_images.iter().map(|&img| image_barrier(img, color, (read_l, att_l), (sr, cw))).collect();
        // Negative-height viewport flips Y so D3D12/Xbox (+Y up) NDC matches Vulkan.
        let vp = vk::Viewport {
            x: 0.0,
            y: pass.height as f32,
            width: pass.width as f32,
            height: -(pass.height as f32),
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let cur_set = *self.current_desc_set.lock();
        // SAFETY: `cmd` is ours under `cmd_guard`; it is begun here unless a
        // batch is already recording (`pending`). Every handle in `pass` is
        // live on this device and the views are in the layouts named.
        unsafe {
            if !*pending {
                let bi = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
                if d.begin_command_buffer(cmd, &bi).is_err() {
                    return false;
                }
                *pending = true;
            }
            if !to_read.is_empty() {
                let stages = (vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT, vk::PipelineStageFlags::ALL_COMMANDS);
                cmd_image_barriers(d, cmd, stages, &to_read);
            }
            d.cmd_begin_rendering(cmd, &ri);
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pass.pipeline);
            d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::GRAPHICS, pass.layout, 0, &[cur_set], &[]);
            d.cmd_set_viewport(cmd, 0, &[vp]);
            d.cmd_set_scissor(cmd, 0, &[vk::Rect2D { offset: vk::Offset2D::default(), extent }]);
            if !pass.push_constants.is_empty() {
                d.cmd_push_constants(
                    cmd,
                    pass.layout,
                    vk::ShaderStageFlags::ALL_GRAPHICS,
                    0,
                    bytemuck_words(pass.push_constants),
                );
            }
            for &(slot, buf, off) in pass.vertex_buffers {
                d.cmd_bind_vertex_buffers(cmd, slot, &[buf], &[off]);
            }
            match pass.indexed {
                Some(idx) => {
                    d.cmd_bind_index_buffer(cmd, idx.buffer, idx.offset, idx.index_type);
                    d.cmd_draw_indexed(
                        cmd,
                        pass.vertex_count,
                        pass.instance_count,
                        idx.first_index,
                        idx.vertex_offset,
                        idx.first_instance,
                    );
                }
                None => d.cmd_draw(cmd, pass.vertex_count, pass.instance_count, 0, 0),
            }
            d.cmd_end_rendering(cmd);
            if !to_att.is_empty() {
                let stages = (vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT);
                cmd_image_barriers(d, cmd, stages, &to_att);
            }
        }
        true
    }

    pub(super) fn create_pipeline_layout(
        &self,
        stages: vk::ShaderStageFlags,
        push_dwords: u32,
    ) -> Option<vk::PipelineLayout> {
        let set_layouts = [self.default_set_layout];
        let ranges = [vk::PushConstantRange { stage_flags: stages, offset: 0, size: push_dwords * 4 }];
        let plci = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&set_layouts)
            .push_constant_ranges(if push_dwords == 0 { &[] } else { &ranges });
        // SAFETY: the set layout belongs to this device.
        unsafe { self.device.create_pipeline_layout(&plci, None) }.ok()
    }

    /// A shader module of `words`, or `None` (logged).
    pub(super) fn shader_module(&self, words: &[u32]) -> Option<vk::ShaderModule> {
        let smci = vk::ShaderModuleCreateInfo::default().code(words);
        // SAFETY: `words` is a whole SPIR-V module; the driver copies it.
        match unsafe { self.device.create_shader_module(&smci, None) } {
            Ok(m) => Some(m),
            Err(rc) => {
                tracing::warn!(words = words.len(), ?rc, "native Vulkan: create_shader_module failed");
                None
            }
        }
    }

    /// Compiles a native Vulkan 1.3 dynamic-rendering graphics pipeline from
    /// direct Vertex + Pixel SPIR-V shaders, returning `(layout, pipeline)`.
    pub fn compile_graphics_pipeline(
        &self,
        vs_words: &[u32],
        ps_words: &[u32],
        desc: &GraphicsPipelineDesc,
    ) -> Option<(vk::PipelineLayout, vk::Pipeline)> {
        let vs_mod = self.shader_module(vs_words)?;
        let Some(ps_mod) = self.shader_module(ps_words) else {
            // SAFETY: unused.
            unsafe { self.device.destroy_shader_module(vs_mod, None) };
            return None;
        };
        let compiled = self
            .create_pipeline_layout(vk::ShaderStageFlags::ALL_GRAPHICS, desc.push_dwords)
            .and_then(|layout| match self.graphics_pipeline(vs_mod, ps_mod, layout, desc) {
                Some(pipeline) => Some((layout, pipeline)),
                None => {
                    // SAFETY: unused.
                    unsafe { self.device.destroy_pipeline_layout(layout, None) };
                    None
                }
            });
        // SAFETY: pipelines keep what they need of their modules.
        unsafe {
            self.device.destroy_shader_module(ps_mod, None);
            self.device.destroy_shader_module(vs_mod, None);
        }
        compiled
    }

    fn graphics_pipeline(
        &self,
        vs_mod: vk::ShaderModule,
        ps_mod: vk::ShaderModule,
        layout: vk::PipelineLayout,
        desc: &GraphicsPipelineDesc,
    ) -> Option<vk::Pipeline> {
        let stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs_mod).name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(ps_mod)
                .name(c"main"),
        ];
        let bindings: Vec<_> = desc
            .bindings
            .iter()
            .map(|b| vk::VertexInputBindingDescription {
                binding: b.binding,
                stride: b.stride,
                input_rate: if b.per_instance { vk::VertexInputRate::INSTANCE } else { vk::VertexInputRate::VERTEX },
            })
            .collect();
        let attrs: Vec<_> = desc
            .attrs
            .iter()
            .map(|a| vk::VertexInputAttributeDescription {
                location: a.location,
                binding: a.binding,
                format: a.format,
                offset: a.offset,
            })
            .collect();
        let vi = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(&bindings)
            .vertex_attribute_descriptions(&attrs);
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(desc.topology);
        // Viewport and scissor are dynamic; only their counts matter here.
        let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let s = &desc.state;
        let rs = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(s.cull)
            // Clockwise: the negative-height viewport flips the winding.
            .front_face(vk::FrontFace::CLOCKWISE)
            .line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let b = &s.blend;
        let cba = [vk::PipelineColorBlendAttachmentState {
            blend_enable: b.enable.into(),
            src_color_blend_factor: b.src_color,
            dst_color_blend_factor: b.dst_color,
            color_blend_op: b.color_op,
            src_alpha_blend_factor: b.src_alpha,
            dst_alpha_blend_factor: b.dst_alpha,
            alpha_blend_op: b.alpha_op,
            color_write_mask: b.write_mask,
        }];
        let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
        let color_formats = [desc.color_format];
        let mut rendering = vk::PipelineRenderingCreateInfo::default()
            .color_attachment_formats(&color_formats)
            .depth_attachment_format(desc.depth_format);
        // The title pipeline's depth test governs, not the mere presence of a
        // bound depth target; there is no depth state without an attachment.
        let depth = vk::PipelineDepthStencilStateCreateInfo::default()
            .depth_test_enable(s.depth_test)
            .depth_write_enable(s.depth_write)
            .depth_compare_op(s.depth_compare)
            .max_depth_bounds(1.0);
        let mut gpci = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vp)
            .rasterization_state(&rs)
            .multisample_state(&ms)
            .color_blend_state(&cb)
            .dynamic_state(&dynamic)
            .layout(layout)
            .base_pipeline_index(-1)
            .push_next(&mut rendering);
        if desc.has_depth() {
            gpci = gpci.depth_stencil_state(&depth);
        }
        // SAFETY: every state struct above outlives the call; the modules
        // and layout belong to this device.
        match unsafe { self.device.create_graphics_pipelines(vk::PipelineCache::null(), &[gpci], None) } {
            Ok(p) => Some(p[0]),
            Err((_, rc)) => {
                tracing::warn!(
                    ?rc,
                    color_format = desc.color_format.as_raw(),
                    depth_format = desc.depth_format.as_raw(),
                    topology = desc.topology.as_raw(),
                    bindings = desc.bindings.len(),
                    attrs = desc.attrs.len(),
                    "native Vulkan graphics: create_graphics_pipelines failed"
                );
                None
            }
        }
    }

    pub fn destroy_graphics_pipeline(&self, layout: vk::PipelineLayout, pipeline: vk::Pipeline) {
        // SAFETY: the caller hands both over; no submission uses them any more.
        unsafe {
            self.device.destroy_pipeline(pipeline, None);
            self.device.destroy_pipeline_layout(layout, None);
        }
    }

    /// A cached native Vulkan graphics `(layout, pipeline)` for both shader
    /// hashes and `desc`, compiled on first use.
    pub fn get_or_compile_graphics_pipeline(
        &self,
        vs_key: [u8; 32],
        ps_key: [u8; 32],
        vs_words: &[u32],
        ps_words: &[u32],
        desc: &GraphicsPipelineDesc,
    ) -> Option<(vk::PipelineLayout, vk::Pipeline)> {
        let key = (vs_key, ps_key, desc.clone());
        if let Some(&entry) = self.graphics_cache.lock().get(&key) {
            return Some(entry);
        }
        let compiled = self.compile_graphics_pipeline(vs_words, ps_words, desc)?;
        // Another thread may have compiled the same pipeline meanwhile: keep
        // the first, destroy ours rather than leak it.
        let kept = *self.graphics_cache.lock().entry(key).or_insert(compiled);
        if kept != compiled {
            self.destroy_graphics_pipeline(compiled.0, compiled.1);
        }
        Some(kept)
    }
}

/// `words` as the bytes `vkCmdPushConstants` takes.
pub(super) fn bytemuck_words(words: &[u32]) -> &[u8] {
    // SAFETY: u32 has no padding and u8 has alignment 1; the length covers
    // exactly the words.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), std::mem::size_of_val(words)) }
}
