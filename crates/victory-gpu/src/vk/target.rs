//! Render and depth targets: creation, clears, copies, read-backs and dumps.

use super::*;

impl VkContext {
    /// Records and executes a Vulkan 1.3 dynamic-rendering draw pass into
    /// `color_view` using a compiled graphics pipeline.
    /// Returns or creates a sparse 2D render-target `VkImageView` + `(width, height)`
    /// keyed by the title's render-target resource handle.
    pub fn get_or_create_render_target(
        &self,
        key: usize,
        width: u32,
        height: u32,
        vk_format: u32,
    ) -> Option<(u64, u32, u32)> {
        if width == 0 || height == 0 {
            return None;
        }
        let mut rts = self.render_targets.lock();
        if let Some(&(_, _, view, w, h, fmt)) = rts.get(&key)
            && w == width
            && h == height
            && fmt == vk_format
        {
            return Some((view, w, h));
        }
        let usage = VK_IMAGE_USAGE_SAMPLED_BIT
            | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT
            | VK_IMAGE_USAGE_TRANSFER_SRC_BIT
            | VK_IMAGE_USAGE_TRANSFER_DST_BIT
            | if vk_format != 43 && vk_format != 50 { 0x8 } else { 0 };
        let (img, mem) = self.alloc_image_2d_with_usage(
            width,
            height,
            1,
            vk_format,
            usage,
        )?;
        let Some(view) = self.create_image_view_2d(img, vk_format) else {
            self.destroy_image(img);
            self.free_memory(mem);
            return None;
        };
        let _ = self.transition_image_layout(img, VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL);
        if let Some(old) = rts.insert(key, (img, mem, view, width, height, vk_format)) {
            // A recorded batch or pending one-shot may still reference the
            // old target: retire it until the next drain purges (as replaced
            // sampled images are), instead of destroying it in flight.
            self.retire_sampled_image(old);
        }
        drop(rts);
        let _ = self.clear_render_target(key, [0.0, 0.0, 0.0, 1.0]);
        Some((view, width, height))
    }

    /// The Vulkan format of an existing native render target.
    pub fn render_target_fmt(&self, key: usize) -> Option<u32> {
        let rts = self.render_targets.lock();
        rts.get(&key).map(|&(_, _, _, _, _, fmt)| fmt)
    }

    /// The size of an existing native render target.
    pub fn render_target_dims(&self, key: usize) -> Option<(u32, u32)> {
        let rts = self.render_targets.lock();
        rts.get(&key).map(|&(_, _, _, w, h, _)| (w, h))
    }

    /// Returns the `VkImageView` for an existing native Vulkan render target.
    pub fn render_target_view(&self, key: usize) -> Option<u64> {
        let rts = self.render_targets.lock();
        rts.get(&key).map(|&(_, _, view, _, _, _)| view)
    }

    /// Returns the `VkImage` behind an existing native Vulkan render target, so
    /// a compute dispatch can transition its layout around a UAV/SRV bind.
    pub fn render_target_image(&self, key: usize) -> Option<u64> {
        let rts = self.render_targets.lock();
        rts.get(&key).map(|&(img, _, _, _, _, _)| img)
    }

    /// Bumps the dirty generation of a render target (a clear/draw/compute wrote
    /// it), so `present()` knows to read it back.
    pub fn mark_render_target_dirty(&self, key: usize) {
        let mut d = self.rt_dirty.lock();
        *d.entry(key).or_insert(0) += 1;
    }

    /// Alias for [`mark_render_target_dirty`](Self::mark_render_target_dirty).
    pub fn bump_render_target_generation(&self, key: usize) {
        self.mark_render_target_dirty(key);
    }

    /// The current dirty generation of a render target (`0` if never written).
    pub fn render_target_generation(&self, key: usize) -> u64 {
        let d = self.rt_dirty.lock();
        d.get(&key).copied().unwrap_or(0)
    }

    /// Clears a native Vulkan render target to `color` using dynamic rendering.
    pub fn clear_render_target(&self, key: usize, color: [f32; 4]) -> bool {
        let _ = self.flush_graphics_batch();
        let Some((view, width, height)) = ({
            let rts = self.render_targets.lock();
            rts.get(&key).map(|&(_, _, view, w, h, _)| (view, w, h))
        }) else {
            return false;
        };
        self.mark_render_target_dirty(key);
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        // Re-arm the one-shot fence so `reusable_cmd` is not re-recorded while
        // the previous one-shot submit is pending.
        let rearmed = self.rearm_oneshot();
        unsafe {
            let bi = VkCommandBufferBeginInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                p_next: std::ptr::null(),
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                inheritance_info: std::ptr::null(),
            };
            if !rearmed || (self.vk.begin_cmd_buf)(cmd, &bi) != VK_SUCCESS {
                return false;
            }
            let att = VkRenderingAttachmentInfo {
                s_type: VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
                p_next: std::ptr::null(),
                image_view: view,
                image_layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                resolve_mode: 0,
                resolve_image_view: 0,
                resolve_image_layout: 0,
                load_op: 1,  // CLEAR
                store_op: 0, // STORE
                clear_value: color,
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
                depth_attachment: std::ptr::null(),
                stencil_attachment: std::ptr::null(),
            };
            (self.vk.cmd_begin_rendering)(cmd, &ri);
            (self.vk.cmd_end_rendering)(cmd);
            if (self.vk.end_cmd_buf)(cmd) != VK_SUCCESS {
                return false;
            }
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
            // Queue-ordered with the draws/copies recorded after it; a CPU
            // readback goes through `readback_render_target`, which flushes
            // (and waits) first. No queue drain here.
            (self.vk.queue_submit)(self.queue, 1, &si, self.oneshot_fence) == VK_SUCCESS
        }
    }

    /// Returns true if a native Vulkan render target has been created for `key`.
    pub fn has_render_target(&self, key: usize) -> bool {
        self.render_targets.lock().contains_key(&key)
    }

    pub fn has_depth_target(&self, key: usize) -> bool {
        self.depth_targets.lock().contains_key(&key)
    }

    /// Clears a native Vulkan depth target to `depth` (1.0 = far) via
    /// `vkCmdClearDepthStencilImage`, mirroring `clear_render_target`.
    pub fn clear_depth_target(&self, key: usize, depth: f32) -> bool {
        let _ = self.flush_graphics_batch();
        let (image, width, height) = {
            let dts = self.depth_targets.lock();
            match dts.get(&key) {
                Some(&(img, _, _, w, h, _)) => (img, w, h),
                None => return false,
            }
        };
        let _ = (width, height);
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        // Re-arm the one-shot fence so `reusable_cmd` is not re-recorded while
        // the previous one-shot submit is pending.
        let rearmed = self.rearm_oneshot();
        unsafe {
            let bi = VkCommandBufferBeginInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                p_next: std::ptr::null(),
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                inheritance_info: std::ptr::null(),
            };
            if !rearmed || (self.vk.begin_cmd_buf)(cmd, &bi) != VK_SUCCESS {
                return false;
            }
            let range = VkImageSubresourceRange {
                aspect_mask: VK_IMAGE_ASPECT_DEPTH_BIT,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let to_gen = VkImageMemoryBarrier {
                s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                p_next: std::ptr::null(),
                src_access_mask: 0,
                dst_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT,
                old_layout: VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                new_layout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                src_queue_family_index: u32::MAX,
                dst_queue_family_index: u32::MAX,
                image,
                subresource_range: range,
            };
            (self.vk.cmd_pipeline_barrier)(
                cmd,
                VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                0,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                1,
                &to_gen,
            );
            let ds = VkClearDepthStencilValue { depth, stencil: 0 };
            (self.vk.cmd_clear_depth_stencil_image)(
                cmd,
                image,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                &ds,
                1,
                &range,
            );
            let to_att = VkImageMemoryBarrier {
                s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                p_next: std::ptr::null(),
                src_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT,
                dst_access_mask: VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_READ_BIT | VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT,
                old_layout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                new_layout: VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                src_queue_family_index: u32::MAX,
                dst_queue_family_index: u32::MAX,
                image,
                subresource_range: range,
            };
            (self.vk.cmd_pipeline_barrier)(
                cmd,
                VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                0,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                1,
                &to_att,
            );
            if (self.vk.end_cmd_buf)(cmd) != VK_SUCCESS {
                return false;
            }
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
            // Queue-ordered with later submits; no drain (see clear_render_target).
            (self.vk.queue_submit)(self.queue, 1, &si, self.oneshot_fence) == VK_SUCCESS
        }
    }

    /// Reads back RGBA8 pixel data from a native Vulkan render target into a
    /// CPU `Vec<u8>` for presentation or capture.
    /// One-shot diagnostic: logs every render target `(key, w, h, vk_format,
    /// readback_ok, non_zero_bytes, max_byte)`. The whole readback is scanned
    /// (a 4 KB cap is smaller than one row of a 1080p/4K target).
    pub fn dump_render_targets(&self) {
        let keys: Vec<usize> = {
            let rts = self.render_targets.lock();
            rts.keys().copied().collect()
        };
        for key in keys {
            let (w, h, fmt) = {
                let rts = self.render_targets.lock();
                rts.get(&key).map(|&(_, _, _, w, h, fmt)| (w, h, fmt)).unwrap_or((0, 0, 0))
            };
            match self.readback_render_target(key) {
                Some((bytes, _, _)) => {
                    let non_zero = bytes.iter().filter(|&&b| b != 0).count();
                    let max_byte = bytes.iter().copied().max().unwrap_or(0);
                    tracing::info!(key, w, h, vk_format = fmt, readback_ok = true, non_zero_bytes = non_zero, max_byte, "native Vulkan render target dump");
                }
                None => {
                    tracing::info!(key, w, h, vk_format = fmt, readback_ok = false, "native Vulkan render target dump");
                }
            }
        }
    }

    /// Read back every render target, log stats, and write PPMs to `dir`.
    pub fn dump_render_targets_to_ppm(&self, dir: &str) {
        let keys: Vec<usize> = {
            let rts = self.render_targets.lock();
            rts.keys().copied().collect()
        };
        let _ = std::fs::create_dir_all(dir);
        for (idx, key) in keys.iter().enumerate() {
            let (w, h, fmt) = {
                let rts = self.render_targets.lock();
                rts.get(key).map(|&(_, _, _, w, h, fmt)| (w, h, fmt)).unwrap_or((0, 0, 0))
            };
            match self.readback_render_target(*key) {
                Some((rgba, _, _)) => {
                    let non_zero = rgba.iter().filter(|&&b| b != 0).count();
                    let mut colors = std::collections::HashSet::new();
                    for px in rgba.chunks_exact(4) {
                        colors.insert((px[0], px[1], px[2]));
                    }
                    let sample = rgba.chunks_exact(4).next().map(|p| (p[0], p[1], p[2], p[3])).unwrap_or((0, 0, 0, 0));
                    tracing::info!(key, w, h, vk_format = fmt, non_zero_bytes = non_zero, distinct_rgb_colors = colors.len(), ?sample, "native Vulkan render target dump");
                    let mut ppm = Vec::with_capacity((w * h * 3) as usize + 16);
                    ppm.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
                    for px in rgba.chunks_exact(4) {
                        ppm.extend_from_slice(&px[..3]);
                    }
                    let _ = std::fs::write(format!("{dir}/rt_{idx}_{w}x{h}_fmt{fmt}.ppm"), &ppm);
                }
                None => {
                    tracing::info!(key, w, h, vk_format = fmt, readback_ok = false, "native Vulkan render target dump");
                }
            }
        }
    }

    /// Blit `src_key` render target to `dst_key` (creating it), in Vulkan.
    pub fn copy_render_target(&self, src_key: usize, dst_key: usize, dst_w: u32, dst_h: u32, dst_fmt: u32) -> bool {
        let src_img = self.render_target_image(src_key);
        let Some(src_img) = src_img else { return false };
        let _ = self.flush_graphics_batch();
        if !self.render_targets.lock().contains_key(&dst_key) {
            self.get_or_create_render_target(dst_key, dst_w, dst_h, dst_fmt);
        }
        let Some(dst_img) = self.render_target_image(dst_key) else { return false };
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        if !self.rearm_oneshot() {
            return false;
        }
        let range = VkImageSubresourceRange { aspect_mask: 1, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
        let b = |old: u32, new: u32, img: u64, sa: u32, da: u32| VkImageMemoryBarrier {
            s_type: 45, p_next: std::ptr::null(), src_access_mask: sa, dst_access_mask: da,
            old_layout: old, new_layout: new, src_queue_family_index: u32::MAX, dst_queue_family_index: u32::MAX,
            image: img, subresource_range: range,
        };
        let (sw, sh) = self.render_targets.lock().get(&src_key).map(|&(_,_,_,w,h,_)| (w,h)).unwrap_or((dst_w, dst_h));
        let bi = VkCommandBufferBeginInfo { s_type: 42, p_next: std::ptr::null(), flags: 1, inheritance_info: std::ptr::null() };
        let ql = self.queue_lock.lock();
        unsafe {
            let _ = (self.vk.begin_cmd_buf)(cmd, &bi);
            (self.vk.cmd_pipeline_barrier)(cmd, 0x400, 0x1000, 0, 0, std::ptr::null(), 0, std::ptr::null(), 2, [b(2,6,src_img,0x100,0x800), b(2,7,dst_img,0x100,0x1000)].as_ptr());
            let blit = swapchain::VkImageBlit {
                src_subresource: swapchain::VkImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                src_offsets: [[0,0,0],[sw as i32, sh as i32, 1]],
                dst_subresource: swapchain::VkImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                dst_offsets: [[0,0,0],[dst_w as i32, dst_h as i32, 1]],
            };
            (self.vk.cmd_blit_image)(cmd, src_img, 6, dst_img, 7, 1, &blit as *const _ as *const c_void, 1);
            (self.vk.cmd_pipeline_barrier)(cmd, 0x1000, 0x400, 0, 0, std::ptr::null(), 0, std::ptr::null(), 2, [b(6,2,src_img,0x800,0x100), b(7,2,dst_img,0x1000,0x100)].as_ptr());
            let _ = (self.vk.end_cmd_buf)(cmd);
            // Queue-ordered with later submits; no drain (see clear_render_target).
            let _ = (self.vk.queue_submit)(self.queue, 1, &VkSubmitInfo { s_type: 4, p_next: std::ptr::null(), wait_sem_count: 0, wait_sems: std::ptr::null(), wait_dst_stage_mask: std::ptr::null(), command_buffer_count: 1, command_buffers: &cmd, signal_sem_count: 0, signal_sems: std::ptr::null() }, self.oneshot_fence);
        }
        drop(ql);
        self.mark_render_target_dirty(dst_key);
        true
    }

    pub fn readback_render_target(&self, key: usize) -> Option<(Vec<u8>, u32, u32)> {
        let mut step = "flush_graphics";
        let _ = self.flush_graphics_batch();
        let (image, width, height, vk_format) = {
            let rts = self.render_targets.lock();
            let &(img, _, _, w, h, fmt) = match rts.get(&key) {
                Some(v) => v,
                None => {
                    tracing::warn!(key, step = "lookup", "readback_render_target: no such target");
                    return None;
                }
            };
            (img, w, h, fmt)
        };
        // Bytes per pixel from the Vulkan format; refuse formats we cannot size
        // (unknown/compressed) so the staging buffer is never under-allocated.
        step = "format";
        let bpp = match Self::vk_format_bytes_per_pixel(vk_format) {
            Some(b) => b,
            None => {
                tracing::warn!(key, vk_format, step, "readback_render_target: unsupported format");
                return None;
            }
        };
        let row_bytes = (width as usize).checked_mul(bpp)?;
        // Vulkan buffer-to-image copies must respect the 4-byte row alignment.
        let row_pitch = row_bytes.next_multiple_of(4);
        let byte_len = row_pitch.checked_mul(height as usize)?;
        if byte_len == 0 {
            tracing::warn!(key, width, height, step = "size", "readback_render_target: zero size");
            return None;
        }
        step = "alloc";
        // Persistent HOST_CACHED staging buffer (cached memcpy, not WC alloc).
        let (staging_buffer, staging_ptr, staging_mem, staging_coherent) = {
            let slot = self.readback_staging.lock();
            match slot.as_ref() {
                Some((buf, mem, ptr, cap, coh)) if *cap >= byte_len as u64 => (*buf, *ptr, *mem, *coh),
                _ => (0, std::ptr::null_mut(), 0, true),
            }
        };
        let (staging_buffer, staging_ptr, staging_mem, staging_coherent) = if staging_buffer != 0 {
            (staging_buffer, staging_ptr, staging_mem, staging_coherent)
        } else {
            match self.readback_staging_ptr(byte_len as u64) {
                Some(ptr) => {
                    let slot = self.readback_staging.lock();
                    let (buf, mem, coh) = slot
                        .as_ref()
                        .map(|&(b, m, _, _, c)| (b, m, c))
                        .unwrap_or((0, 0, true));
                    (buf, ptr, mem, coh)
                }
                None => {
                    tracing::warn!(key, byte_len, step, "readback_render_target: staging alloc failed");
                    return None;
                }
            }
        };
        let mut rcs: [i32; 6] = [0; 6];
        let rearmed = self.rearm_oneshot();
        let ok = {
            let cmd_guard = self.reusable_cmd.lock();
            let cmd = *cmd_guard;
            if !rearmed {
                false
            } else {
            unsafe {
                let bi = VkCommandBufferBeginInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                    p_next: std::ptr::null(),
                    flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                    inheritance_info: std::ptr::null(),
                };
                rcs[0] = (self.vk.begin_cmd_buf)(cmd, &bi);
                if rcs[0] != VK_SUCCESS {
                    false
                } else {
                    let to_src = VkImageMemoryBarrier {
                        s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                        p_next: std::ptr::null(),
                        src_access_mask: VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                        dst_access_mask: VK_ACCESS_TRANSFER_READ_BIT,
                        old_layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                        new_layout: VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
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
                        VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                        VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                        0,
                        0,
                        std::ptr::null(),
                        0,
                        std::ptr::null(),
                        1,
                        &to_src,
                    );
                    let region = VkBufferImageCopy {
                        buffer_offset: 0,
                        buffer_row_length: (row_pitch / bpp) as u32,
                        buffer_image_height: 0,
                        image_subresource: VkImageSubresourceLayers {
                            aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        },
                        image_offset: [0, 0, 0],
                        image_extent: [width, height, 1],
                    };
                    (self.vk.cmd_copy_image_to_buffer)(
                        cmd,
                        image,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        staging_buffer,
                        1,
                        &region,
                    );
                    let to_att = VkImageMemoryBarrier {
                        s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                        p_next: std::ptr::null(),
                        src_access_mask: VK_ACCESS_TRANSFER_READ_BIT,
                        dst_access_mask: VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                        old_layout: VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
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
                        VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                        VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                        0,
                        0,
                        std::ptr::null(),
                        0,
                        std::ptr::null(),
                        1,
                        &to_att,
                    );
                    rcs[1] = (self.vk.end_cmd_buf)(cmd);
                    if rcs[1] != VK_SUCCESS {
                        false
                    } else {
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
                        let _ql = self.queue_lock.lock();
                        // This submit signals `oneshot_fence` (the command
                        // buffer's pending state); the wait below is what the
                        // CPU readback of the staging buffer actually needs.
                        rcs[2] = (self.vk.queue_submit)(self.queue, 1, &si, self.oneshot_fence);
                        rcs[3] = if rcs[2] == VK_SUCCESS {
                            (self.vk.queue_wait_idle)(self.queue)
                        } else {
                            -1
                        };
                        rcs[2] == VK_SUCCESS && rcs[3] == VK_SUCCESS
                    }
                }
            }
            }
        };
        // The wait above drained the queue: replaced sampled images may go now.
        if ok {
            self.purge_retired_images();
        }
        let mut out = None;
        if ok {
            step = "map";
            // Non-coherent memory must be invalidated after the GPU write.
            if !staging_coherent && staging_mem != 0 {
                let range = VkMappedMemoryRange {
                    s_type: VK_STRUCTURE_TYPE_MAPPED_MEMORY_RANGE,
                    p_next: std::ptr::null(),
                    memory: staging_mem,
                    offset: 0,
                    size: VK_WHOLE_SIZE,
                };
                unsafe { (self.vk.invalidate_mapped_memory_ranges)(self.device, 1, &range) };
            }
            // The staging buffer is persistently mapped; copy out of it directly.
            let mut bytes = vec![0u8; byte_len];
            unsafe { std::ptr::copy_nonoverlapping(staging_ptr.cast::<u8>(), bytes.as_mut_ptr(), byte_len) };
            out = Some((bytes, width, height));
        }
        if out.is_none() {
            tracing::warn!(key, width, height, vk_format, bpp, byte_len, step, rcs = ?rcs, "readback_render_target failed");
        }
        out
    }

    /// Returns or creates a sparse 2D depth-target `VkImageView` + `(width, height)`
    /// keyed by the title's depth-stencil resource handle.
    pub fn get_or_create_depth_target(
        &self,
        key: usize,
        width: u32,
        height: u32,
        vk_format: u32,
    ) -> Option<(u64, u32, u32)> {
        if width == 0 || height == 0 {
            return None;
        }
        let mut dts = self.depth_targets.lock();
        if let Some(&(_, _, view, w, h, fmt)) = dts.get(&key)
            && w == width
            && h == height
            && fmt == vk_format
        {
            return Some((view, w, h));
        }
        let (img, mem) = self.alloc_image_2d_with_usage(
            width,
            height,
            1,
            vk_format,
            VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
        )?;
        let Some(view) = self.create_depth_image_view_2d(img, vk_format) else {
            self.destroy_image(img);
            self.free_memory(mem);
            return None;
        };
        if let Some((old_img, old_mem, old_view, _, _, _)) = dts.insert(key, (img, mem, view, width, height, vk_format)) {
            self.destroy_image_view(old_view);
            self.destroy_image(old_img);
            self.free_memory(old_mem);
        }
        Some((view, width, height))
    }

}
