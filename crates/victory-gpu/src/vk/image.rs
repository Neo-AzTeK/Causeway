//! Images, image views, sampled-image uploads and layout transitions.

use super::*;

impl VkContext {
    /// Creates a `sparse_residency_image_2d` 2D image backed by sparse tiles.
    pub fn create_sparse_image_2d(&self, width: u32, height: u32, mip_levels: u32, vk_format: u32) -> Option<(u64, VkMemoryRequirements)> {
        self.create_sparse_image_2d_with_usage(
            width,
            height,
            mip_levels,
            vk_format,
            VK_IMAGE_USAGE_SAMPLED_BIT
                | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT
                | VK_IMAGE_USAGE_TRANSFER_SRC_BIT
                | VK_IMAGE_USAGE_TRANSFER_DST_BIT,
        )
    }

    /// Creates a `sparse_residency_image_2d` 2D depth image backed by sparse tiles.
    pub fn create_sparse_depth_image_2d(&self, width: u32, height: u32, vk_format: u32) -> Option<(u64, VkMemoryRequirements)> {
        self.create_sparse_image_2d_with_usage(
            width,
            height,
            1,
            vk_format,
            VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
        )
    }

    pub(super) fn create_image_2d_with_flags(
        &self,
        width: u32,
        height: u32,
        mip_levels: u32,
        vk_format: u32,
        usage: u32,
        flags: u32,
    ) -> Option<(u64, VkMemoryRequirements)> {
        if width == 0 || height == 0 {
            return None;
        }
        let ici = VkImageCreateInfo {
            s_type: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags,
            image_type: VK_IMAGE_TYPE_2D,
            format: vk_format,
            extent: [width, height, 1],
            mip_levels: mip_levels.max(1),
            array_layers: 1,
            samples: 1,
            tiling: 0, // VK_IMAGE_TILING_OPTIMAL
            usage,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            queue_family_indices: std::ptr::null(),
            initial_layout: 0, // VK_IMAGE_LAYOUT_UNDEFINED
        };
        let mut image = 0u64;
        if unsafe { (self.vk.create_image)(self.device, &ici, std::ptr::null(), &mut image) } != VK_SUCCESS {
            return None;
        }
        let mut reqs = VkMemoryRequirements::default();
        unsafe { (self.vk.get_img_mem_reqs)(self.device, image, &mut reqs) };
        Some((image, reqs))
    }

    pub(super) fn create_sparse_image_2d_with_usage(
        &self,
        width: u32,
        height: u32,
        mip_levels: u32,
        vk_format: u32,
        usage: u32,
    ) -> Option<(u64, VkMemoryRequirements)> {
        if !self.caps.sparse_residency_image_2d {
            return None;
        }
        self.create_image_2d_with_flags(
            width,
            height,
            mip_levels,
            vk_format,
            usage,
            VK_IMAGE_CREATE_SPARSE_BINDING_BIT | VK_IMAGE_CREATE_SPARSE_RESIDENCY_BIT,
        )
    }

    /// Allocates and binds a regular (non-sparse) 2D `VkImage` when sparse
    /// residency is unsupported for `vk_format` or on the host GPU.
    pub(super) fn create_bound_image_2d_with_usage(
        &self,
        width: u32,
        height: u32,
        mip_levels: u32,
        vk_format: u32,
        usage: u32,
    ) -> Option<(u64, u64)> {
        let (img, reqs) = self.create_image_2d_with_flags(width, height, mip_levels, vk_format, usage, 0)?;
        let Some(mem_type) = self.find_memory_type(reqs.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT) else {
            self.destroy_image(img);
            return None;
        };
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            allocation_size: reqs.size,
            memory_type_index: mem_type,
        };
        let mut memory = 0u64;
        if unsafe { (self.vk.alloc_mem)(self.device, &mai, std::ptr::null(), &mut memory) } != VK_SUCCESS {
            self.destroy_image(img);
            return None;
        }
        if unsafe { (self.vk.bind_img_mem)(self.device, img, memory, 0) } != VK_SUCCESS {
            self.destroy_image(img);
            self.free_memory(memory);
            return None;
        }
        Some((img, memory))
    }

    pub(super) fn alloc_image_2d_with_usage(
        &self,
        width: u32,
        height: u32,
        mip_levels: u32,
        vk_format: u32,
        usage: u32,
    ) -> Option<(u64, u64)> {
        // Sparse 2D images only when the probed caps report sparse residency
        // for 2D images AND the driver does not alias title memory (the UM
        // alias makes sparse tile binds at title VAs fail). This mirrors
        // `texture_storage_plan` picking `SparseTilePool` over `Committed`.
        // Otherwise bind an ordinary image.
        let use_sparse = self.caps.sparse_residency_image_2d && !um_alias_active();
        if use_sparse {
            if let Some((img, reqs)) =
                self.create_sparse_image_2d_with_usage(width, height, mip_levels, vk_format, usage)
            {
                if let Some(mem) = self.bind_sparse_image_2d(img, &reqs) {
                    return Some((img, mem));
                }
                self.destroy_image(img);
            }
        }
        self.create_bound_image_2d_with_usage(width, height, mip_levels, vk_format, usage)
    }

    pub fn destroy_image(&self, image: u64) {
        unsafe { (self.vk.destroy_image)(self.device, image, std::ptr::null()) };
    }

    /// Allocates device-local memory and binds it to a sparse 2D image via
    /// `vkQueueBindSparse`.
    pub fn bind_sparse_image_2d(&self, image: u64, reqs: &VkMemoryRequirements) -> Option<u64> {
        let mem_type = self.find_memory_type(reqs.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)?;
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            allocation_size: reqs.size,
            memory_type_index: mem_type,
        };
        let mut memory = 0u64;
        if unsafe { (self.vk.alloc_mem)(self.device, &mai, std::ptr::null(), &mut memory) } != VK_SUCCESS {
            return None;
        }
        let bind = VkSparseMemoryBind {
            resource_offset: 0,
            size: reqs.size,
            memory,
            memory_offset: 0,
            flags: 0,
        };
        let img_bind = VkSparseImageOpaqueMemoryBindInfo {
            image,
            bind_count: 1,
            binds: &bind,
        };
        let bsi = VkBindSparseInfo {
            s_type: VK_STRUCTURE_TYPE_BIND_SPARSE_INFO,
            p_next: std::ptr::null(),
            wait_sem_count: 0,
            wait_sems: std::ptr::null(),
            buffer_bind_count: 0,
            buffer_binds: std::ptr::null(),
            image_opaque_bind_count: 1,
            image_opaque_binds: (&raw const img_bind).cast(),
            image_bind_count: 0,
            image_binds: std::ptr::null(),
            signal_sem_count: 0,
            signal_sems: std::ptr::null(),
        };
        let ok = unsafe {
            let _ql = self.queue_lock.lock();
            let rc = (self.vk.queue_bind_sparse)(self.queue, 1, &bsi, 0);
            if rc != VK_SUCCESS {
                tracing::warn!(
                    rc,
                    bind_count = 1,
                    resource_offset = bind.resource_offset,
                    size = bind.size,
                    memory,
                    memory_offset = bind.memory_offset,
                    "native Vulkan: queue_bind_sparse (image) failed"
                );
                return None;
            }
            (self.vk.queue_wait_idle)(self.queue) == VK_SUCCESS
        };
        if ok {
            Some(memory)
        } else {
            unsafe { (self.vk.free_mem)(self.device, memory, std::ptr::null()) };
            None
        }
    }

    pub fn free_memory(&self, memory: u64) {
        unsafe { (self.vk.free_mem)(self.device, memory, std::ptr::null()) };
    }

    pub fn create_image_view_2d(&self, image: u64, vk_format: u32) -> Option<u64> {
        self.create_image_view_2d_with_aspect(image, vk_format, VK_IMAGE_ASPECT_COLOR_BIT)
    }

    pub fn create_depth_image_view_2d(&self, image: u64, vk_format: u32) -> Option<u64> {
        self.create_image_view_2d_with_aspect(image, vk_format, VK_IMAGE_ASPECT_DEPTH_BIT)
    }

    pub(super) fn create_image_view_2d_with_aspect(&self, image: u64, vk_format: u32, aspect_mask: u32) -> Option<u64> {
        let ivci = VkImageViewCreateInfo {
            s_type: VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            image,
            view_type: 1, // VK_IMAGE_VIEW_TYPE_2D
            format: vk_format,
            components: [0, 0, 0, 0],
            aspect_mask,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let mut view = 0u64;
        if unsafe { (self.vk.create_image_view)(self.device, &ivci, std::ptr::null(), &mut view) } == VK_SUCCESS {
            Some(view)
        } else {
            None
        }
    }

    pub fn destroy_image_view(&self, view: u64) {
        unsafe { (self.vk.destroy_image_view)(self.device, view, std::ptr::null()) };
    }

    /// Drops any cached native Vulkan sampled image for `key` so the next bind
    /// re-detiles/re-uploads from title memory. Called after a D3D12 copy
    /// (CopyTextureRegion/CopyBufferRegion) writes the backing resource, so
    /// world textures streamed at the loading->world transition are not stale.
    pub fn invalidate_sampled_image(&self, key: usize) {
        let removed = {
            let mut cache = self.sampled_images.lock();
            cache.remove(&key)
        };
        if let Some(old) = removed {
            // Retired, not destroyed now: a recorded-but-not-yet-submitted
            // batch may still reference the view. Purged after a queue drain.
            self.retire_sampled_image(old);
        }
    }

    /// A 1x1 black sampled-image view, bound into descriptor slots the title
    /// left null so a shader's `binding N` never reads an uninitialized slot.
    pub fn fallback_image_view(&self) -> u64 {
        static FALLBACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let cached = FALLBACK.load(std::sync::atomic::Ordering::Relaxed);
        if cached != 0 {
            return cached;
        }
        let view = self
            .get_or_upload_sampled_image_fmt(usize::MAX, 1, 1, 37, &[0u8; 4])
            .unwrap_or(0);
        FALLBACK.store(view, std::sync::atomic::Ordering::Relaxed);
        view
    }

/// Maps common DXGI_FORMAT values to `(VkFormat, block_dim, block_bytes)`.
pub fn dxgi_to_vk_format(dxgi: u32) -> Option<(u32, u32, u32)> {
    Some(match dxgi {
        2 => (109, 1, 16),  // R32G32B32A32_FLOAT
        3 => (107, 1, 16),  // R32G32B32A32_UINT
        6 => (106, 1, 12),  // R32G32B32_FLOAT
        10 => (97, 1, 8),   // R16G16B16A16_FLOAT
        11 => (91, 1, 8),   // R16G16B16A16_UNORM
        16 => (103, 1, 8),  // R32G32_FLOAT
        24 => (64, 1, 4),   // R10G10B10A2_UNORM
        28 => (37, 1, 4),   // R8G8B8A8_UNORM
        29 => (43, 1, 4),   // R8G8B8A8_UNORM_SRGB
        30 => (41, 1, 4),   // R8G8B8A8_UINT
        34 => (83, 1, 4),   // R16G16_FLOAT
        35 => (77, 1, 4),   // R16G16_UNORM
        41 => (100, 1, 4),  // R32_FLOAT
        42 => (98, 1, 4),   // R32_UINT
        49 => (16, 1, 2),   // R8G8_UNORM
        54 => (76, 1, 2),   // R16_FLOAT
        56 => (70, 1, 2),   // R16_UNORM
        61 => (9, 1, 1),    // R8_UNORM
        71 => (133, 4, 8),  // BC1_UNORM -> BC1_RGBA_UNORM_BLOCK
        72 => (134, 4, 8),  // BC1_UNORM_SRGB -> BC1_RGBA_SRGB_BLOCK
        74 => (135, 4, 16), // BC2_UNORM
        75 => (136, 4, 16), // BC2_UNORM_SRGB
        77 => (137, 4, 16), // BC3_UNORM
        78 => (138, 4, 16), // BC3_UNORM_SRGB
        80 => (139, 4, 8),  // BC4_UNORM
        81 => (140, 4, 8),  // BC4_SNORM
        83 => (141, 4, 16), // BC5_UNORM
        84 => (142, 4, 16), // BC5_SNORM
        87 => (44, 1, 4),   // B8G8R8A8_UNORM
        91 => (50, 1, 4),   // B8G8R8A8_UNORM_SRGB
        95 => (143, 4, 16), // BC6H_UF16
        96 => (144, 4, 16), // BC6H_SF16
        98 => (145, 4, 16), // BC7_UNORM
        99 => (146, 4, 16), // BC7_UNORM_SRGB
        _ => return None,
    })
}

/// Bytes per pixel for a linear (non-compressed) Vulkan format, or `None` for
/// compressed/unknown formats whose texels do not map to whole bytes per pixel.
pub(super) fn vk_format_bytes_per_pixel(vk_format: u32) -> Option<usize> {
    Some(match vk_format {
        // 16 bpp (128-bit): RGBA32 float (109) / uint (107).
        109 | 107 => 16,
        // 12 bpp (96-bit): RGB32 float.
        106 => 12,
        // 8 bpp (64-bit): RGBA16 float (97) / unorm (91), 2x32 float (103).
        97 | 91 | 103 => 8,
        // 4 bpp (32-bit): RGBA8/BGRA8 (37/43/44/50/122), 2x16 (64/83/77), R32 (100/98/41).
        37 | 43 | 44 | 50 | 122 | 64 | 83 | 77 | 41 | 100 | 98 => 4,
        // 2 bpp (16-bit): R16 float (76) / unorm (70), R8G8 (16).
        76 | 70 | 16 => 2,
        // 1 bpp (8-bit): R8 unorm (9).
        9 => 1,
        _ => return None,
    })
}

/// Uploads linear RGBA8 texture data into a cached sparse 2D `VkImage` and
    /// returns its `VkImageView` in `SHADER_READ_ONLY_OPTIMAL` layout.
    pub fn get_or_upload_sampled_image(&self, key: usize, width: u32, height: u32, rgba: &[u8]) -> Option<u64> {
        self.get_or_upload_sampled_image_fmt(key, width, height, 37, rgba)
    }

    /// Uploads detiled linear texture data with `vk_format` into a cached
    /// sparse 2D `VkImage` and returns its `VkImageView` in
    /// `SHADER_READ_ONLY_OPTIMAL` layout.
    pub fn get_or_upload_sampled_image_fmt(
        &self,
        key: usize,
        width: u32,
        height: u32,
        vk_format: u32,
        data: &[u8],
    ) -> Option<u64> {
        self.get_or_upload_sampled_image_fmt_ex(key, width, height, vk_format, data, false)
    }

    /// Like [`get_or_upload_sampled_image_fmt`](Self::get_or_upload_sampled_image_fmt),
    /// but when `force` is true the cached `VkImage` is re-filled from `data`
    /// (the title wrote a new frame into memory) instead of returning the
    /// stale view. The image is recreated only if dimensions/format changed.
    pub fn get_or_upload_sampled_image_fmt_ex(
        &self,
        key: usize,
        width: u32,
        height: u32,
        vk_format: u32,
        data: &[u8],
        force: bool,
    ) -> Option<u64> {
        if let Some(rt_view) = self.render_target_view(key) {
            return Some(rt_view);
        }
        if !self.caps.sparse_residency_image_2d && width == 0 {
            return None;
        }
        if width == 0 || height == 0 || data.is_empty() {
            return None;
        }
        let byte_len = data.len();
        // Cache is keyed by `key`; on a forced refresh (the title rewrote the
        // texture) a cached image of the same dims/format is REUSED and simply
        // re-filled below — only a dims/format change falls through to a full
        // (re)create. The old entry of a re-created image is retired until the
        // next queue drain instead of destroyed in flight.
        let cached = self
            .sampled_images
            .lock()
            .get(&key)
            .copied();
        if !force
            && let Some((_, _, view, w, h, fmt)) = cached
            && w == width
            && h == height
            && fmt == vk_format
        {
            return Some(view);
        }
        let reusable = matches!(cached, Some((_, _, _, w, h, fmt)) if w == width && h == height && fmt == vk_format);
        let (img, mem, view) = if reusable {
            let (img, mem, view, _, _, _) = cached.unwrap();
            (img, mem, view)
        } else {
            let (img, mem) = self.alloc_image_2d_with_usage(
                width,
                height,
                1,
                vk_format,
                VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT,
            )?;
            let Some(view) = self.create_image_view_2d(img, vk_format) else {
                self.destroy_image(img);
                self.free_memory(mem);
                return None;
            };
            (img, mem, view)
        };
        // Persistent staging slot (guarded by `oneshot_fence`, not a per-upload
        // alloc/map/submit/wait/free) instead of draining the queue.
        let Some((staging, ptr)) = self.acquire_upload_staging(byte_len as u64) else {
            if !reusable {
                self.destroy_image_view(view);
                self.destroy_image(img);
                self.free_memory(mem);
            }
            return None;
        };
        // SAFETY: `acquire_upload_staging` waited on the slot's fence, so the
        // GPU is done with the previous upload; the mapping is host-coherent.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), byte_len);
        }
        let uploaded = {
            let cmd_guard = self.reusable_cmd.lock();
            let cmd = *cmd_guard;
            // Re-arm the one-shot fence so `reusable_cmd` is not re-recorded
            // while the previous one-shot submit is still pending.
            let rearmed = self.rearm_oneshot();
            unsafe {
                let bi = VkCommandBufferBeginInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                    p_next: std::ptr::null(),
                    flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                    inheritance_info: std::ptr::null(),
                };
                if !rearmed || (self.vk.begin_cmd_buf)(cmd, &bi) != VK_SUCCESS {
                    false
                } else {
                    let to_dst = VkImageMemoryBarrier {
                        s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                        p_next: std::ptr::null(),
                        src_access_mask: 0,
                        dst_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT,
                        old_layout: 0,
                        new_layout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        src_queue_family_index: u32::MAX,
                        dst_queue_family_index: u32::MAX,
                        image: img,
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
                        &to_dst,
                    );
                    let region = VkBufferImageCopy {
                        buffer_offset: 0,
                        buffer_row_length: 0,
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
                    (self.vk.cmd_copy_buffer_to_image)(
                        cmd,
                        staging,
                        img,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        1,
                        &region,
                    );
                    let to_srv = VkImageMemoryBarrier {
                        s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                        p_next: std::ptr::null(),
                        src_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT,
                        dst_access_mask: 0,
                        old_layout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        new_layout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                        src_queue_family_index: u32::MAX,
                        dst_queue_family_index: u32::MAX,
                        image: img,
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
                        &to_srv,
                    );
                    if (self.vk.end_cmd_buf)(cmd) != VK_SUCCESS {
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
                        // Queue-ordered with every later submit (draws sample
                        // the view from the same queue), so no drain: this
                        // submit signals `oneshot_fence`, which the next
                        // one-shot begin and the next staging-slot rewrite
                        // wait on, and a CPU readback goes through
                        // `readback_render_target`, which flushes and waits.
                        (self.vk.queue_submit)(self.queue, 1, &si, self.oneshot_fence) == VK_SUCCESS
                    }
                }
            }
        };
        if !uploaded {
            if !reusable {
                self.destroy_image_view(view);
                self.destroy_image(img);
                self.free_memory(mem);
            }
            return None;
        }
        if !reusable {
            let mut cache = self.sampled_images.lock();
            if let Some(old) = cache.insert(key, (img, mem, view, width, height, vk_format)) {
                self.retire_sampled_image(old);
            }
        }
        Some(view)
    }

    pub(super) fn transition_image_layout(&self, image: u64, aspect_mask: u32, old_layout: u32, new_layout: u32) -> bool {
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
            let barrier = VkImageMemoryBarrier {
                s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                p_next: std::ptr::null(),
                src_access_mask: VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                dst_access_mask: VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                old_layout,
                new_layout,
                src_queue_family_index: u32::MAX,
                dst_queue_family_index: u32::MAX,
                image,
                subresource_range: VkImageSubresourceRange {
                    aspect_mask,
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
                &barrier,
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

    /// Defers destruction of a replaced sampled image (image, memory, view)
    /// until the next queue drain (`purge_retired_images`).
    pub(super) fn retire_sampled_image(&self, old: NativeImage) {
        self.retired_images
            .lock()
            .push((old.0, old.1, old.2));
    }

    /// Destroys images retired since the last drain. Call only after the queue
    /// has been waited on (`flush_graphics_batch`, `readback_render_target`),
    /// so no in-flight command buffer still references their views. Holds
    /// `reusable_cmd` so an upload that read the cache entry before it was
    /// retired finishes its submit before the image is destroyed.
    pub(super) fn purge_retired_images(&self) {
        let retired = std::mem::take(&mut *self.retired_images.lock());
        if retired.is_empty() {
            return;
        }
        let _guard = self.reusable_cmd.lock();
        for (img, mem, view) in retired {
            self.destroy_image_view(view);
            self.destroy_image(img);
            self.free_memory(mem);
        }
    }

}
