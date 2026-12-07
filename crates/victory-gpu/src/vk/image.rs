//! Images, image views, sampled-image uploads and layout transitions.

use super::submit::{Wait, ALL_STAGES, cmd_image_barriers, image_barrier, layers0};
use super::*;

const COLOR: vk::ImageAspectFlags = vk::ImageAspectFlags::COLOR;

impl VkContext {
    /// Creates a `sparse_residency_image_2d` 2D image backed by sparse tiles.
    pub fn create_sparse_image_2d(
        &self,
        width: u32,
        height: u32,
        mip_levels: u32,
        format: vk::Format,
    ) -> Option<(vk::Image, vk::MemoryRequirements)> {
        self.create_sparse_image_2d_with_usage(
            width,
            height,
            mip_levels,
            format,
            vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST,
        )
    }

    /// Creates a `sparse_residency_image_2d` 2D depth image backed by sparse tiles.
    pub fn create_sparse_depth_image_2d(
        &self,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> Option<(vk::Image, vk::MemoryRequirements)> {
        self.create_sparse_image_2d_with_usage(
            width,
            height,
            1,
            format,
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::SAMPLED,
        )
    }

    pub(super) fn create_image_2d_with_flags(
        &self,
        width: u32,
        height: u32,
        mip_levels: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
        flags: vk::ImageCreateFlags,
    ) -> Option<(vk::Image, vk::MemoryRequirements)> {
        if width == 0 || height == 0 {
            return None;
        }
        let ici = vk::ImageCreateInfo::default()
            .flags(flags)
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width, height, depth: 1 })
            .mip_levels(mip_levels.max(1))
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: a valid create info on a live device.
        let image = unsafe { self.device.create_image(&ici, None) }.ok()?;
        // SAFETY: `image` was just made on this device.
        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        Some((image, reqs))
    }

    pub(super) fn create_sparse_image_2d_with_usage(
        &self,
        width: u32,
        height: u32,
        mip_levels: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> Option<(vk::Image, vk::MemoryRequirements)> {
        if !self.caps.sparse_residency_image_2d {
            return None;
        }
        self.create_image_2d_with_flags(
            width,
            height,
            mip_levels,
            format,
            usage,
            vk::ImageCreateFlags::SPARSE_BINDING | vk::ImageCreateFlags::SPARSE_RESIDENCY,
        )
    }

    /// Device-local memory sized for `reqs`, or `None`.
    fn alloc_device_local(&self, reqs: &vk::MemoryRequirements) -> Option<vk::DeviceMemory> {
        let ty = self.find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
        self.allocate(&vk::MemoryAllocateInfo::default().allocation_size(reqs.size).memory_type_index(ty))
    }

    /// Allocates and binds a regular (non-sparse) 2D `VkImage` when sparse
    /// residency is unsupported for `format` or on the host GPU.
    pub(super) fn create_bound_image_2d_with_usage(
        &self,
        width: u32,
        height: u32,
        mip_levels: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> Option<(vk::Image, vk::DeviceMemory)> {
        let (img, reqs) =
            self.create_image_2d_with_flags(width, height, mip_levels, format, usage, vk::ImageCreateFlags::empty())?;
        let Some(memory) = self.alloc_device_local(&reqs) else {
            self.destroy_image(img);
            return None;
        };
        // SAFETY: both made on this device; offset 0 meets the requirements.
        if unsafe { self.device.bind_image_memory(img, memory, 0) }.is_err() {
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
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> Option<(vk::Image, vk::DeviceMemory)> {
        // Sparse 2D images only when the probed caps report sparse residency
        // for 2D images AND the driver does not alias title memory (the UM
        // alias makes sparse tile binds at title VAs fail). This mirrors
        // `texture_storage_plan` picking `SparseTilePool` over `Committed`.
        // Otherwise bind an ordinary image.
        let use_sparse = self.caps.sparse_residency_image_2d && !um_alias_active();
        if use_sparse
            && let Some((img, reqs)) = self.create_sparse_image_2d_with_usage(width, height, mip_levels, format, usage)
        {
            if let Some(mem) = self.bind_sparse_image_2d(img, &reqs) {
                return Some((img, mem));
            }
            self.destroy_image(img);
        }
        self.create_bound_image_2d_with_usage(width, height, mip_levels, format, usage)
    }

    pub fn destroy_image(&self, image: vk::Image) {
        // SAFETY: the caller hands the image over; nothing pending uses it.
        unsafe { self.device.destroy_image(image, None) };
    }

    /// Allocates device-local memory and binds it to a sparse 2D image via
    /// `vkQueueBindSparse`.
    pub fn bind_sparse_image_2d(&self, image: vk::Image, reqs: &vk::MemoryRequirements) -> Option<vk::DeviceMemory> {
        if lost() {
            return None;
        }
        let memory = self.alloc_device_local(reqs)?;
        let binds = [vk::SparseMemoryBind::default().size(reqs.size).memory(memory)];
        let img_binds = [vk::SparseImageOpaqueMemoryBindInfo::default().image(image).binds(&binds)];
        let bsi = vk::BindSparseInfo::default().image_opaque_binds(&img_binds);
        let ok = {
            let _ql = self.queue_lock.lock();
            // SAFETY: `image` and `memory` belong to this device; the queue
            // has the sparse-binding capability (picked for it), and is used
            // under `queue_lock`.
            unsafe {
                match check("sparse image bind", self.device.queue_bind_sparse(self.queue, &[bsi], vk::Fence::null())) {
                    Ok(()) => {
                        journal::submitted(None, || format!("bind sparse image {} bytes", reqs.size));
                        let t = std::time::Instant::now();
                        let drained = check("sparse image bind drain", self.device.queue_wait_idle(self.queue)).is_ok();
                        journal::waited("sparse image bind drain", t, drained, None);
                        drained
                    }
                    Err(rc) => {
                        tracing::warn!(?rc, size = reqs.size, "native Vulkan: queue_bind_sparse (image) failed");
                        false
                    }
                }
            }
        };
        if ok {
            Some(memory)
        } else {
            self.free_memory(memory);
            None
        }
    }

    pub fn free_memory(&self, memory: vk::DeviceMemory) {
        // SAFETY: the caller hands the memory over; nothing bound to it is used.
        unsafe { self.device.free_memory(memory, None) };
    }

    pub fn create_image_view_2d(&self, image: vk::Image, format: vk::Format) -> Option<vk::ImageView> {
        self.create_image_view_2d_with_aspect(image, format, COLOR)
    }

    pub fn create_depth_image_view_2d(&self, image: vk::Image, format: vk::Format) -> Option<vk::ImageView> {
        self.create_image_view_2d_with_aspect(image, format, vk::ImageAspectFlags::DEPTH)
    }

    pub(super) fn create_image_view_2d_with_aspect(
        &self,
        image: vk::Image,
        format: vk::Format,
        aspect: vk::ImageAspectFlags,
    ) -> Option<vk::ImageView> {
        let ivci = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(submit::level0(aspect));
        // SAFETY: `image` belongs to this device.
        unsafe { self.device.create_image_view(&ivci, None) }.ok()
    }

    pub fn destroy_image_view(&self, view: vk::ImageView) {
        // SAFETY: the caller hands the view over; nothing pending uses it.
        unsafe { self.device.destroy_image_view(view, None) };
    }

    /// Drops any cached native Vulkan sampled image for `key` so the next bind
    /// re-detiles/re-uploads from title memory. Called after a D3D12 copy
    /// (CopyTextureRegion/CopyBufferRegion) writes the backing resource, so
    /// world textures streamed at the loading->world transition are not stale.
    pub fn invalidate_sampled_image(&self, key: usize) {
        let removed = self.sampled_images.lock().remove(&key);
        if let Some(old) = removed {
            // Retired, not destroyed now: a recorded-but-not-yet-submitted
            // batch may still reference the view. Purged after a queue drain.
            self.retire_sampled_image(old);
        }
    }

    /// A 1x1 black sampled-image view, bound into descriptor slots the title
    /// left null so a shader's `binding N` never reads an uninitialized slot.
    pub fn fallback_image_view(&self) -> vk::ImageView {
        use vk::Handle;
        // A handle of this context's device, not a planner result.
        static FALLBACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let cached = FALLBACK.load(std::sync::atomic::Ordering::Relaxed);
        if cached != 0 {
            return vk::ImageView::from_raw(cached);
        }
        let view = self
            .get_or_upload_sampled_image_fmt(usize::MAX, 1, 1, vk::Format::R8G8B8A8_UNORM, &[0u8; 4])
            .unwrap_or_default();
        FALLBACK.store(view.as_raw(), std::sync::atomic::Ordering::Relaxed);
        view
    }

    /// Uploads linear RGBA8 texture data into a cached sparse 2D `VkImage` and
    /// returns its `VkImageView` in `SHADER_READ_ONLY_OPTIMAL` layout.
    pub fn get_or_upload_sampled_image(&self, key: usize, width: u32, height: u32, rgba: &[u8]) -> Option<vk::ImageView> {
        self.get_or_upload_sampled_image_fmt(key, width, height, vk::Format::R8G8B8A8_UNORM, rgba)
    }

    /// Uploads detiled linear texture data with `format` into a cached
    /// sparse 2D `VkImage` and returns its `VkImageView` in
    /// `SHADER_READ_ONLY_OPTIMAL` layout.
    pub fn get_or_upload_sampled_image_fmt(
        &self,
        key: usize,
        width: u32,
        height: u32,
        format: vk::Format,
        data: &[u8],
    ) -> Option<vk::ImageView> {
        self.get_or_upload_sampled_image_fmt_ex(key, width, height, format, data, false)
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
        format: vk::Format,
        data: &[u8],
        force: bool,
    ) -> Option<vk::ImageView> {
        if let Some(rt_view) = self.render_target_view(key) {
            return Some(rt_view);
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
        let cached = self.sampled_images.lock().get(&key).copied();
        let same = |&(_, _, _, w, h, fmt): &NativeImage| w == width && h == height && fmt == format;
        if !force
            && let Some(c) = cached
            && same(&c)
        {
            return Some(c.2);
        }
        let reused = cached.filter(same).map(|(img, mem, view, ..)| (img, mem, view));
        let (img, mem, view) = match reused {
            Some(r) => r,
            None => {
                let (img, mem) = self.alloc_image_2d_with_usage(
                    width,
                    height,
                    1,
                    format,
                    vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
                )?;
                let Some(view) = self.create_image_view_2d(img, format) else {
                    self.destroy_image(img);
                    self.free_memory(mem);
                    return None;
                };
                (img, mem, view)
            }
        };
        let discard = || {
            if reused.is_none() {
                self.destroy_image_view(view);
                self.destroy_image(img);
                self.free_memory(mem);
            }
        };
        // Persistent staging slot (guarded by `oneshot_fence`, not a per-upload
        // alloc/map/submit/wait/free) instead of draining the queue.
        let Some((staging, ptr)) = self.acquire_upload_staging(byte_len as u64) else {
            discard();
            return None;
        };
        // SAFETY: `acquire_upload_staging` waited on the slot's fence, so the
        // GPU is done with the previous upload; the mapping is host-coherent
        // and at least `byte_len` long.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), byte_len) };
        // Queue-ordered with every later submit (draws sample the view from
        // the same queue), so no drain: this submit signals `oneshot_fence`,
        // which the next one-shot begin and the next staging-slot rewrite
        // wait on, and a CPU readback goes through `readback_render_target`,
        // which flushes and waits.
        let uploaded = self.oneshot(|| format!("upload sampled image {key:#x} {width}x{height}"), Wait::Queued, |d, cmd| {
            let to_dst = image_barrier(
                img,
                COLOR,
                (vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL),
                (vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE),
            );
            let region = vk::BufferImageCopy::default()
                .image_subresource(layers0(COLOR))
                .image_extent(vk::Extent3D { width, height, depth: 1 });
            let to_srv = image_barrier(
                img,
                COLOR,
                (vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
                (vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::empty()),
            );
            // SAFETY: `cmd` is recording; `img` and `staging` are live, the
            // staging slot holds `byte_len >= width * height * bpp` bytes.
            unsafe {
                cmd_image_barriers(d, cmd, ALL_STAGES, &[to_dst]);
                d.cmd_copy_buffer_to_image(cmd, staging, img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
                cmd_image_barriers(d, cmd, ALL_STAGES, &[to_srv]);
            }
        });
        if uploaded.is_err() {
            discard();
            return None;
        }
        if reused.is_none()
            && let Some(old) = self.sampled_images.lock().insert(key, (img, mem, view, width, height, format))
        {
            self.retire_sampled_image(old);
        }
        Some(view)
    }

    pub(super) fn transition_image_layout(
        &self,
        image: vk::Image,
        aspect: vk::ImageAspectFlags,
        old_layout: vk::ImageLayout,
        new_layout: vk::ImageLayout,
    ) -> bool {
        let barrier = image_barrier(
            image,
            aspect,
            (old_layout, new_layout),
            (
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::AccessFlags::TRANSFER_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            ),
        );
        // Queue-ordered with later submits; no drain (see clear_render_target).
        self.oneshot(|| "layout transition".into(), Wait::Queued, |d, cmd| {
            // SAFETY: `cmd` is recording; `image` is live.
            unsafe { cmd_image_barriers(d, cmd, ALL_STAGES, &[barrier]) }
        })
        .is_ok()
    }

    /// Defers destruction of a replaced sampled image (image, memory, view)
    /// until the next queue drain (`purge_retired_images`).
    pub(super) fn retire_sampled_image(&self, old: NativeImage) {
        self.retired_images.lock().push((old.0, old.1, old.2));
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

/// Maps common DXGI_FORMAT values to `(VkFormat, block_dim, block_bytes)`.
pub fn dxgi_to_vk_format(dxgi: u32) -> Option<(vk::Format, u32, u32)> {
    use vk::Format as F;
    Some(match dxgi {
        2 => (F::R32G32B32A32_SFLOAT, 1, 16),
        3 => (F::R32G32B32A32_UINT, 1, 16),
        6 => (F::R32G32B32_SFLOAT, 1, 12),
        10 => (F::R16G16B16A16_SFLOAT, 1, 8),
        11 => (F::R16G16B16A16_UNORM, 1, 8),
        16 => (F::R32G32_SFLOAT, 1, 8),
        24 => (F::A2B10G10R10_UNORM_PACK32, 1, 4), // R10G10B10A2_UNORM
        28 => (F::R8G8B8A8_UNORM, 1, 4),
        29 => (F::R8G8B8A8_SRGB, 1, 4),
        30 => (F::R8G8B8A8_UINT, 1, 4),
        34 => (F::R16G16_SFLOAT, 1, 4),
        35 => (F::R16G16_UNORM, 1, 4),
        41 => (F::R32_SFLOAT, 1, 4),
        42 => (F::R32_UINT, 1, 4),
        49 => (F::R8G8_UNORM, 1, 2),
        54 => (F::R16_SFLOAT, 1, 2),
        56 => (F::R16_UNORM, 1, 2),
        61 => (F::R8_UNORM, 1, 1),
        71 => (F::BC1_RGBA_UNORM_BLOCK, 4, 8),
        72 => (F::BC1_RGBA_SRGB_BLOCK, 4, 8),
        74 => (F::BC2_UNORM_BLOCK, 4, 16),
        75 => (F::BC2_SRGB_BLOCK, 4, 16),
        77 => (F::BC3_UNORM_BLOCK, 4, 16),
        78 => (F::BC3_SRGB_BLOCK, 4, 16),
        80 => (F::BC4_UNORM_BLOCK, 4, 8),
        81 => (F::BC4_SNORM_BLOCK, 4, 8),
        83 => (F::BC5_UNORM_BLOCK, 4, 16),
        84 => (F::BC5_SNORM_BLOCK, 4, 16),
        87 => (F::B8G8R8A8_UNORM, 1, 4),
        91 => (F::B8G8R8A8_SRGB, 1, 4),
        95 => (F::BC6H_UFLOAT_BLOCK, 4, 16),
        96 => (F::BC6H_SFLOAT_BLOCK, 4, 16),
        98 => (F::BC7_UNORM_BLOCK, 4, 16),
        99 => (F::BC7_SRGB_BLOCK, 4, 16),
        _ => return None,
    })
}

/// Bytes per pixel for a linear (non-compressed) Vulkan format, or `None` for
/// compressed/unknown formats whose texels do not map to whole bytes per pixel.
pub(super) fn vk_format_bytes_per_pixel(format: vk::Format) -> Option<usize> {
    use vk::Format as F;
    Some(match format {
        F::R32G32B32A32_SFLOAT | F::R32G32B32A32_UINT => 16,
        F::R32G32B32_SFLOAT => 12,
        F::R16G16B16A16_SFLOAT | F::R16G16B16A16_UNORM | F::R32G32_SFLOAT => 8,
        F::R8G8B8A8_UNORM
        | F::R8G8B8A8_SRGB
        | F::R8G8B8A8_UINT
        | F::B8G8R8A8_UNORM
        | F::B8G8R8A8_SRGB
        | F::B10G11R11_UFLOAT_PACK32
        | F::A2B10G10R10_UNORM_PACK32
        | F::R16G16_SFLOAT
        | F::R16G16_UNORM
        | F::R32_SFLOAT
        | F::R32_UINT => 4,
        F::R16_SFLOAT | F::R16_UNORM | F::R8G8_UNORM => 2,
        F::R8_UNORM => 1,
        _ => return None,
    })
}
