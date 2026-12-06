//! Render and depth targets: creation, clears, copies, read-backs and dumps.

use super::submit::{Wait, ALL_STAGES, cmd_image_barriers, image_barrier, layers0, level0};
use super::*;

const COLOR: vk::ImageAspectFlags = vk::ImageAspectFlags::COLOR;
const ATTACHMENT: vk::ImageLayout = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;

impl VkContext {
    /// Returns or creates a sparse 2D render-target `VkImageView` + `(width, height)`
    /// keyed by the title's render-target resource handle.
    pub fn get_or_create_render_target(
        &self,
        key: usize,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> Option<(vk::ImageView, u32, u32)> {
        if width == 0 || height == 0 {
            return None;
        }
        let mut rts = self.render_targets.lock();
        if let Some(&(_, _, view, w, h, fmt)) = rts.get(&key)
            && w == width
            && h == height
            && fmt == format
        {
            return Some((view, w, h));
        }
        // sRGB formats cannot be storage images; every other target may be
        // bound as a UAV by a compute pass.
        let storage = if matches!(format, vk::Format::R8G8B8A8_SRGB | vk::Format::B8G8R8A8_SRGB) {
            vk::ImageUsageFlags::empty()
        } else {
            vk::ImageUsageFlags::STORAGE
        };
        let usage = vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST
            | storage;
        let (img, mem) = self.alloc_image_2d_with_usage(width, height, 1, format, usage)?;
        let Some(view) = self.create_image_view_2d(img, format) else {
            self.destroy_image(img);
            self.free_memory(mem);
            return None;
        };
        let _ = self.transition_image_layout(img, COLOR, vk::ImageLayout::UNDEFINED, ATTACHMENT);
        if let Some(old) = rts.insert(key, (img, mem, view, width, height, format)) {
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
    pub fn render_target_fmt(&self, key: usize) -> Option<vk::Format> {
        self.render_targets.lock().get(&key).map(|t| t.5)
    }

    /// The size of an existing native render target.
    pub fn render_target_dims(&self, key: usize) -> Option<(u32, u32)> {
        self.render_targets.lock().get(&key).map(|t| (t.3, t.4))
    }

    /// Returns the `VkImageView` for an existing native Vulkan render target.
    pub fn render_target_view(&self, key: usize) -> Option<vk::ImageView> {
        self.render_targets.lock().get(&key).map(|t| t.2)
    }

    /// Returns the `VkImage` behind an existing native Vulkan render target, so
    /// a compute dispatch can transition its layout around a UAV/SRV bind.
    pub fn render_target_image(&self, key: usize) -> Option<vk::Image> {
        self.render_targets.lock().get(&key).map(|t| t.0)
    }

    /// Bumps the dirty generation of a render target (a clear/draw/compute wrote
    /// it), so `present()` knows to read it back.
    pub fn mark_render_target_dirty(&self, key: usize) {
        *self.rt_dirty.lock().entry(key).or_insert(0) += 1;
    }

    /// Alias for [`mark_render_target_dirty`](Self::mark_render_target_dirty).
    pub fn bump_render_target_generation(&self, key: usize) {
        self.mark_render_target_dirty(key);
    }

    /// The current dirty generation of a render target (`0` if never written).
    pub fn render_target_generation(&self, key: usize) -> u64 {
        self.rt_dirty.lock().get(&key).copied().unwrap_or(0)
    }

    /// Clears a native Vulkan render target to `color` using dynamic rendering.
    pub fn clear_render_target(&self, key: usize, color: [f32; 4]) -> bool {
        let _ = self.flush_graphics_batch();
        let Some((view, width, height)) = self.render_targets.lock().get(&key).map(|t| (t.2, t.3, t.4)) else {
            return false;
        };
        self.mark_render_target_dirty(key);
        let att = [vk::RenderingAttachmentInfo::default()
            .image_view(view)
            .image_layout(ATTACHMENT)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: color } })];
        let ri = vk::RenderingInfo::default()
            .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width, height } })
            .layer_count(1)
            .color_attachments(&att);
        // Queue-ordered with the draws/copies recorded after it; a CPU
        // readback goes through `readback_render_target`, which flushes (and
        // waits) first. No queue drain here.
        self.oneshot(|| format!("clear rt {key:#x}"), Wait::Queued, |d, cmd| {
            // SAFETY: `cmd` is recording; `view` is a live color attachment
            // in `ATTACHMENT` layout.
            unsafe {
                d.cmd_begin_rendering(cmd, &ri);
                d.cmd_end_rendering(cmd);
            }
        })
        .is_ok()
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
        let Some(image) = self.depth_targets.lock().get(&key).map(|t| t.0) else {
            return false;
        };
        let aspect = vk::ImageAspectFlags::DEPTH;
        let ds_rw = vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE;
        let to_dst = image_barrier(
            image,
            aspect,
            (vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL, vk::ImageLayout::TRANSFER_DST_OPTIMAL),
            (vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE),
        );
        let to_att = image_barrier(
            image,
            aspect,
            (vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
            (vk::AccessFlags::TRANSFER_WRITE, ds_rw),
        );
        // Queue-ordered with later submits; no drain (see clear_render_target).
        self.oneshot(|| format!("clear depth {key:#x}"), Wait::Queued, |d, cmd| {
            // SAFETY: `cmd` is recording; `image` is a live depth target in
            // attachment layout.
            unsafe {
                cmd_image_barriers(d, cmd, ALL_STAGES, &[to_dst]);
                d.cmd_clear_depth_stencil_image(
                    cmd,
                    image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &vk::ClearDepthStencilValue { depth, stencil: 0 },
                    &[level0(aspect)],
                );
                cmd_image_barriers(d, cmd, ALL_STAGES, &[to_att]);
            }
        })
        .is_ok()
    }

    /// The `(key, width, height, format)` of every render target.
    fn render_target_list(&self) -> Vec<(usize, u32, u32, vk::Format)> {
        self.render_targets.lock().iter().map(|(&k, t)| (k, t.3, t.4, t.5)).collect()
    }

    /// One-shot diagnostic: logs every render target `(key, w, h, vk_format,
    /// readback_ok, non_zero_bytes, max_byte)`. The whole readback is scanned
    /// (a 4 KB cap is smaller than one row of a 1080p/4K target).
    pub fn dump_render_targets(&self) {
        for (key, w, h, fmt) in self.render_target_list() {
            let vk_format = fmt.as_raw();
            match self.readback_render_target(key) {
                Some((bytes, _, _)) => {
                    let non_zero = bytes.iter().filter(|&&b| b != 0).count();
                    let max_byte = bytes.iter().copied().max().unwrap_or(0);
                    tracing::info!(key, w, h, vk_format, readback_ok = true, non_zero_bytes = non_zero, max_byte, "native Vulkan render target dump");
                }
                None => {
                    tracing::info!(key, w, h, vk_format, readback_ok = false, "native Vulkan render target dump");
                }
            }
        }
    }

    /// Read back every render target, log stats, and write PPMs to `dir`.
    pub fn dump_render_targets_to_ppm(&self, dir: &str) {
        let _ = std::fs::create_dir_all(dir);
        for (idx, (key, w, h, fmt)) in self.render_target_list().into_iter().enumerate() {
            let vk_format = fmt.as_raw();
            match self.readback_render_target(key) {
                Some((rgba, _, _)) => {
                    let non_zero = rgba.iter().filter(|&&b| b != 0).count();
                    let colors: std::collections::HashSet<_> =
                        rgba.as_chunks::<4>().0.iter().map(|px| (px[0], px[1], px[2])).collect();
                    let sample = rgba.as_chunks::<4>().0.first().map(|p| (p[0], p[1], p[2], p[3])).unwrap_or((0, 0, 0, 0));
                    tracing::info!(key, w, h, vk_format, non_zero_bytes = non_zero, distinct_rgb_colors = colors.len(), ?sample, "native Vulkan render target dump");
                    let mut ppm = Vec::with_capacity((w * h * 3) as usize + 16);
                    ppm.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
                    for px in rgba.as_chunks::<4>().0 {
                        ppm.extend_from_slice(&px[..3]);
                    }
                    let _ = std::fs::write(format!("{dir}/rt_{idx}_{w}x{h}_fmt{vk_format}.ppm"), &ppm);
                }
                None => {
                    tracing::info!(key, w, h, vk_format, readback_ok = false, "native Vulkan render target dump");
                }
            }
        }
    }

    /// Blit `src_key` render target to `dst_key` (creating it), in Vulkan.
    pub fn copy_render_target(&self, src_key: usize, dst_key: usize, dst_w: u32, dst_h: u32, dst_fmt: vk::Format) -> bool {
        let Some(src_img) = self.render_target_image(src_key) else { return false };
        let _ = self.flush_graphics_batch();
        if !self.has_render_target(dst_key) {
            self.get_or_create_render_target(dst_key, dst_w, dst_h, dst_fmt);
        }
        let Some(dst_img) = self.render_target_image(dst_key) else { return false };
        let (sw, sh) = self.render_target_dims(src_key).unwrap_or((dst_w, dst_h));
        let (out, xfer) = (vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT, vk::PipelineStageFlags::TRANSFER);
        let (src_l, dst_l) = (vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let (cw, tr, tw) =
            (vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::AccessFlags::TRANSFER_READ, vk::AccessFlags::TRANSFER_WRITE);
        let before = [
            image_barrier(src_img, COLOR, (ATTACHMENT, src_l), (cw, tr)),
            image_barrier(dst_img, COLOR, (ATTACHMENT, dst_l), (cw, tw)),
        ];
        let after = [
            image_barrier(src_img, COLOR, (src_l, ATTACHMENT), (tr, cw)),
            image_barrier(dst_img, COLOR, (dst_l, ATTACHMENT), (tw, cw)),
        ];
        let corner = |w: u32, h: u32| [vk::Offset3D::default(), vk::Offset3D { x: w as i32, y: h as i32, z: 1 }];
        let blit = vk::ImageBlit::default()
            .src_subresource(layers0(COLOR))
            .src_offsets(corner(sw, sh))
            .dst_subresource(layers0(COLOR))
            .dst_offsets(corner(dst_w, dst_h));
        // Queue-ordered with later submits; no drain (see clear_render_target).
        let ok = self
            .oneshot(|| format!("blit rt {src_key:#x} -> rt {dst_key:#x}"), Wait::Queued, |d, cmd| {
                // SAFETY: `cmd` is recording; both targets are live, in
                // attachment layout between passes.
                unsafe {
                    cmd_image_barriers(d, cmd, (out, xfer), &before);
                    d.cmd_blit_image(cmd, src_img, src_l, dst_img, dst_l, &[blit], vk::Filter::LINEAR);
                    cmd_image_barriers(d, cmd, (xfer, out), &after);
                }
            })
            .is_ok();
        self.mark_render_target_dirty(dst_key);
        ok
    }

    pub fn readback_render_target(&self, key: usize) -> Option<(Vec<u8>, u32, u32)> {
        let _ = self.flush_graphics_batch();
        let Some((image, width, height, format)) = self.render_targets.lock().get(&key).map(|t| (t.0, t.3, t.4, t.5))
        else {
            tracing::warn!(key, step = "lookup", "readback_render_target: no such target");
            return None;
        };
        let vk_format = format.as_raw();
        // Bytes per pixel from the Vulkan format; refuse formats we cannot size
        // (unknown/compressed) so the staging buffer is never under-allocated.
        let Some(bpp) = image::vk_format_bytes_per_pixel(format) else {
            tracing::warn!(key, vk_format, step = "format", "readback_render_target: unsupported format");
            return None;
        };
        let row_bytes = (width as usize).checked_mul(bpp)?;
        // Vulkan buffer-to-image copies must respect the 4-byte row alignment.
        let row_pitch = row_bytes.next_multiple_of(4);
        let byte_len = row_pitch.checked_mul(height as usize)?;
        if byte_len == 0 {
            tracing::warn!(key, width, height, step = "size", "readback_render_target: zero size");
            return None;
        }
        // Persistent HOST_CACHED staging buffer (cached memcpy, not WC alloc).
        if self.readback_staging_ptr(byte_len as u64).is_none() {
            tracing::warn!(key, byte_len, step = "alloc", "readback_render_target: staging alloc failed");
            return None;
        }
        let (staging, staging_mem, staging_ptr, _, coherent) = (*self.readback_staging.lock())?;
        let to_src = image_barrier(
            image,
            COLOR,
            (ATTACHMENT, vk::ImageLayout::TRANSFER_SRC_OPTIMAL),
            (vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::AccessFlags::TRANSFER_READ),
        );
        let to_att = image_barrier(
            image,
            COLOR,
            (vk::ImageLayout::TRANSFER_SRC_OPTIMAL, ATTACHMENT),
            (vk::AccessFlags::TRANSFER_READ, vk::AccessFlags::COLOR_ATTACHMENT_WRITE),
        );
        let region = vk::BufferImageCopy::default()
            .buffer_row_length((row_pitch / bpp) as u32)
            .image_subresource(layers0(COLOR))
            .image_extent(vk::Extent3D { width, height, depth: 1 });
        // Drained: the CPU reads the staging buffer right after.
        let done = self.oneshot(|| format!("readback rt {key:#x}"), Wait::Drain, |d, cmd| {
            // SAFETY: `cmd` is recording; `image` is a live color target in
            // attachment layout; the staging buffer holds `byte_len` bytes.
            unsafe {
                cmd_image_barriers(d, cmd, ALL_STAGES, &[to_src]);
                d.cmd_copy_image_to_buffer(cmd, image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, staging, &[region]);
                cmd_image_barriers(d, cmd, ALL_STAGES, &[to_att]);
            }
        });
        if let Err(rc) = done {
            tracing::warn!(key, width, height, vk_format, bpp, byte_len, step = "submit", ?rc, "readback_render_target failed");
            return None;
        }
        // The drain above emptied the queue: replaced sampled images may go now.
        self.purge_retired_images();
        // Non-coherent memory must be invalidated after the GPU write.
        if !coherent {
            let range = vk::MappedMemoryRange::default().memory(staging_mem).size(vk::WHOLE_SIZE);
            // SAFETY: `staging_mem` is mapped (persistently) on this device.
            let _ = unsafe { self.device.invalidate_mapped_memory_ranges(&[range]) };
        }
        let mut bytes = vec![0u8; byte_len];
        // SAFETY: the staging buffer is persistently mapped, at least
        // `byte_len` long, and the GPU write to it completed (drained above).
        unsafe { std::ptr::copy_nonoverlapping(staging_ptr.cast::<u8>(), bytes.as_mut_ptr(), byte_len) };
        Some((bytes, width, height))
    }

    /// Returns or creates a sparse 2D depth-target `VkImageView` + `(width, height)`
    /// keyed by the title's depth-stencil resource handle.
    pub fn get_or_create_depth_target(
        &self,
        key: usize,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> Option<(vk::ImageView, u32, u32)> {
        if width == 0 || height == 0 {
            return None;
        }
        let mut dts = self.depth_targets.lock();
        if let Some(&(_, _, view, w, h, fmt)) = dts.get(&key)
            && w == width
            && h == height
            && fmt == format
        {
            return Some((view, w, h));
        }
        let (img, mem) = self.alloc_image_2d_with_usage(
            width,
            height,
            1,
            format,
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::SAMPLED,
        )?;
        let Some(view) = self.create_depth_image_view_2d(img, format) else {
            self.destroy_image(img);
            self.free_memory(mem);
            return None;
        };
        if let Some(old) = dts.insert(key, (img, mem, view, width, height, format)) {
            // Retired like a replaced render target: a recorded batch may
            // still reference the old depth view.
            self.retire_sampled_image(old);
        }
        Some((view, width, height))
    }
}
