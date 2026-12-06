//! Making and dropping the Vulkan device, and the small getters on it.

use super::*;

impl VkContext {
    pub fn new() -> Option<Self> {
        let Some(vk) = VkLoader::load() else {
            tracing::warn!("VkContext::new: VkLoader::load failed");
            return None;
        };
        let app = VkApplicationInfo {
            s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
            p_next: std::ptr::null(),
            app_name: c"victory".as_ptr().cast(),
            app_ver: 1,
            engine_name: c"victory".as_ptr().cast(),
            engine_ver: 1,
            api_version: VK_API_VERSION_1_3,
        };
        let swapchain_exts = [c"VK_KHR_surface".as_ptr(), c"VK_KHR_win32_surface".as_ptr()];
        // `VICTORY_VK_VALIDATION`: Khronos validation (or the named layers)
        // on the instance the title runs on — the instance the caps probe
        // makes is short-lived and stays without layers. Without a debug
        // messenger the layer prints to stdout, which the smoke run's log
        // keeps beside the tracing one.
        let layers = validation_layers();
        let layer_ptrs: Vec<*const std::os::raw::c_char> = layers.iter().map(|l| l.as_ptr()).collect();
        if !layers.is_empty() {
            tracing::info!(?layers, "native Vulkan instance layers on (VICTORY_VK_VALIDATION)");
        }
        let ici = VkInstanceCreateInfo {
            s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            app_info: &app,
            layer_count: layer_ptrs.len() as u32,
            layers: layer_ptrs.as_ptr().cast(),
            ext_count: swapchain_exts.len() as u32,
            exts: swapchain_exts.as_ptr().cast(),
        };
        let mut instance = std::ptr::null_mut();
        let mut rc = unsafe { (vk.create_instance)(&ici, std::ptr::null(), &mut instance) };
        if rc != VK_SUCCESS && !layers.is_empty() {
            // A missing layer must not cost the backend: retry without any.
            tracing::warn!(rc, "VkContext::new: vkCreateInstance failed with layers; retrying without");
            let bare = VkInstanceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
                p_next: std::ptr::null(),
                flags: 0,
                app_info: &app,
                layer_count: 0,
                layers: std::ptr::null(),
                ext_count: swapchain_exts.len() as u32,
                exts: swapchain_exts.as_ptr().cast(),
            };
            rc = unsafe { (vk.create_instance)(&bare, std::ptr::null(), &mut instance) };
        }
        if rc != VK_SUCCESS {
            tracing::warn!(rc, "VkContext::new: vkCreateInstance failed");
            return None;
        }
        let Some((pd, caps)) = probe_on_instance(&vk, instance) else {
            tracing::warn!("VkContext::new: probe_on_instance failed");
            unsafe { (vk.destroy_instance)(instance, std::ptr::null()) };
            return None;
        };
        if !caps.buffer_device_address {
            tracing::warn!("VkContext::new: missing bufferDeviceAddress");
            unsafe { (vk.destroy_instance)(instance, std::ptr::null()) };
            return None;
        }
        let mut qcount = 0u32;
        unsafe { (vk.get_queue_families)(pd, &mut qcount, std::ptr::null_mut()) };
        let mut qprops = vec![VkQueueFamilyProperties::default(); qcount as usize];
        unsafe { (vk.get_queue_families)(pd, &mut qcount, qprops.as_mut_ptr()) };
        let qfam = qprops
            .iter()
            .position(|q| (q.queue_flags & (0x1 | VK_QUEUE_COMPUTE_BIT | VK_QUEUE_SPARSE_BINDING_BIT)) == (0x1 | VK_QUEUE_COMPUTE_BIT | VK_QUEUE_SPARSE_BINDING_BIT))
            .or_else(|| qprops.iter().position(|q| (q.queue_flags & (VK_QUEUE_COMPUTE_BIT | VK_QUEUE_SPARSE_BINDING_BIT)) == (VK_QUEUE_COMPUTE_BIT | VK_QUEUE_SPARSE_BINDING_BIT)))
            .or_else(|| qprops.iter().position(|q| (q.queue_flags & VK_QUEUE_COMPUTE_BIT) != 0))? as u32;

        let mut mem_props: VkPhysicalDeviceMemoryProperties = unsafe { std::mem::zeroed() };
        unsafe { (vk.get_mem_props)(pd, &mut mem_props) };

        let prio = 1.0f32;
        let qci = VkDeviceQueueCreateInfo {
            s_type: VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            queue_family_index: qfam,
            queue_count: 1,
            queue_priorities: &prio,
        };
        let mut qf13 = VkPhysicalDeviceVulkan13Features {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES,
            ..Default::default()
        };
        let mut qf12 = VkPhysicalDeviceVulkan12Features {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
            p_next: (&raw mut qf13).cast(),
            ..Default::default()
        };
        let mut qfeats2 = VkPhysicalDeviceFeatures2 {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
            p_next: (&raw mut qf12).cast(),
            features: VkPhysicalDeviceFeatures::default(),
        };
        unsafe { (vk.get_feats2)(pd, &mut qfeats2) };

        let mut f13 = VkPhysicalDeviceVulkan13Features {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES,
            ..Default::default()
        };
        if caps.subgroup64 && qf13.f[feat::SUBGROUP_SIZE_CONTROL] != 0 {
            f13.f[feat::SUBGROUP_SIZE_CONTROL] = 1;
        }
        if qf13.f[feat::DYNAMIC_RENDERING] != 0 {
            f13.f[feat::DYNAMIC_RENDERING] = 1;
        }
        let mut f12 = VkPhysicalDeviceVulkan12Features {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
            p_next: (&raw mut f13).cast(),
            ..Default::default()
        };
        if qf12.f[feat::BUFFER_DEVICE_ADDRESS] != 0 {
            f12.f[feat::BUFFER_DEVICE_ADDRESS] = 1;
        }
        let mut core_feats = VkPhysicalDeviceFeatures::default();
        // The emitted SPIR-V declares `Int64`.
        if qfeats2.features.f[feat::SHADER_INT64] != 0 {
            core_feats.f[feat::SHADER_INT64] = 1;
        }
        // `caps` was read from these same bits, so each flag implies its
        // features are there.
        if caps.sparse_residency_buffer {
            core_feats.f[feat::SPARSE_BINDING] = 1;
            core_feats.f[feat::SPARSE_RESIDENCY_BUFFER] = 1;
        }
        if caps.sparse_residency_image_2d {
            core_feats.f[feat::SPARSE_BINDING] = 1;
            core_feats.f[feat::SPARSE_RESIDENCY_IMAGE_2D] = 1;
        }
        let mut exts: Vec<*const i8> = Vec::new();
        if caps.external_memory_host {
            exts.push(c"VK_EXT_external_memory_host".as_ptr());
        }
        if caps.descriptor_buffer {
            exts.push(c"VK_EXT_descriptor_buffer".as_ptr());
        }
        exts.push(c"VK_KHR_swapchain".as_ptr());
        let dci = VkDeviceCreateInfo {
            s_type: VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
            p_next: (&raw const f12).cast(),
            flags: 0,
            queue_create_info_count: 1,
            queue_create_infos: &qci,
            enabled_layer_count: 0,
            enabled_layer_names: std::ptr::null(),
            enabled_extension_count: exts.len() as u32,
            enabled_extension_names: if exts.is_empty() { std::ptr::null() } else { exts.as_ptr().cast() },
            enabled_features: &core_feats,
        };
        let mut device = std::ptr::null_mut();
        let dev_rc = unsafe { (vk.create_device)(pd, &dci, std::ptr::null(), &mut device) };
        if dev_rc != VK_SUCCESS {
            tracing::warn!(rc = dev_rc, "VkContext::new: vkCreateDevice failed");
            unsafe { (vk.destroy_instance)(instance, std::ptr::null()) };
            return None;
        }
        let mut queue = std::ptr::null_mut();
        unsafe { (vk.get_device_queue)(device, qfam, 0, &mut queue) };
        let cpci = VkCommandPoolCreateInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
            queue_family_index: qfam,
        };
        let mut cmd_pool = 0u64;
        let pool_rc = unsafe { (vk.create_cmd_pool)(device, &cpci, std::ptr::null(), &mut cmd_pool) };
        if pool_rc != VK_SUCCESS {
            tracing::warn!(rc = pool_rc, "VkContext::new: vkCreateCommandPool failed");
            unsafe {
                (vk.destroy_device)(device, std::ptr::null());
                (vk.destroy_instance)(instance, std::ptr::null());
            }
            return None;
        }
        let mut graphics_cmd_pool = 0u64;
        let gpool_rc = unsafe { (vk.create_cmd_pool)(device, &cpci, std::ptr::null(), &mut graphics_cmd_pool) };
        if gpool_rc != VK_SUCCESS {
            tracing::warn!(rc = gpool_rc, "VkContext::new: vkCreateCommandPool (graphics) failed");
            unsafe {
                (vk.destroy_cmd_pool)(device, cmd_pool, std::ptr::null());
                (vk.destroy_device)(device, std::ptr::null());
                (vk.destroy_instance)(instance, std::ptr::null());
            }
            return None;
        }
        let mut compute_cmd_pool = 0u64;
        let cpool_rc = unsafe { (vk.create_cmd_pool)(device, &cpci, std::ptr::null(), &mut compute_cmd_pool) };
        if cpool_rc != VK_SUCCESS {
            tracing::warn!(rc = cpool_rc, "VkContext::new: vkCreateCommandPool (compute) failed");
            unsafe {
                (vk.destroy_cmd_pool)(device, graphics_cmd_pool, std::ptr::null());
                (vk.destroy_cmd_pool)(device, cmd_pool, std::ptr::null());
                (vk.destroy_device)(device, std::ptr::null());
                (vk.destroy_instance)(instance, std::ptr::null());
            }
            return None;
        }
        let cbai = VkCommandBufferAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            command_pool: cmd_pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            command_buffer_count: 1,
        };
        let gcbai = VkCommandBufferAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            command_pool: graphics_cmd_pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            command_buffer_count: 1,
        };
        let ccbai = VkCommandBufferAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            command_pool: compute_cmd_pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            command_buffer_count: 1,
        };
        let mut reusable_cmd = std::ptr::null_mut();
        let mut graphics_cmd = std::ptr::null_mut();
        let mut compute_cmd = std::ptr::null_mut();
        let cb_rc = unsafe { (vk.alloc_cmd_bufs)(device, &cbai, &mut reusable_cmd) };
        let gcb_rc = unsafe { (vk.alloc_cmd_bufs)(device, &gcbai, &mut graphics_cmd) };
        let ccb_rc = unsafe { (vk.alloc_cmd_bufs)(device, &ccbai, &mut compute_cmd) };
        if cb_rc != VK_SUCCESS || gcb_rc != VK_SUCCESS || ccb_rc != VK_SUCCESS {
            tracing::warn!(rc = cb_rc, grc = gcb_rc, crc = ccb_rc, "VkContext::new: vkAllocateCommandBuffers failed");
            unsafe {
                (vk.destroy_cmd_pool)(device, compute_cmd_pool, std::ptr::null());
                (vk.destroy_cmd_pool)(device, graphics_cmd_pool, std::ptr::null());
                (vk.destroy_cmd_pool)(device, cmd_pool, std::ptr::null());
                (vk.destroy_device)(device, std::ptr::null());
                (vk.destroy_instance)(instance, std::ptr::null());
            }
            return None;
        }
        let fci = VkFenceCreateInfo {
            s_type: 8, // VK_STRUCTURE_TYPE_FENCE_CREATE_INFO
            p_next: std::ptr::null(),
            flags: 0,
        };
        let mut batch_fence = 0u64;
        let fence_rc = unsafe { (vk.create_fence)(device, &fci, std::ptr::null(), &mut batch_fence) };
        if fence_rc != VK_SUCCESS {
            tracing::warn!(rc = fence_rc, "VkContext::new: vkCreateFence failed");
            unsafe {
                (vk.destroy_cmd_pool)(device, cmd_pool, std::ptr::null());
                (vk.destroy_device)(device, std::ptr::null());
                (vk.destroy_instance)(instance, std::ptr::null());
            }
            return None;
        }
        // Signaled initially so the first `rearm_oneshot` wait succeeds.
        let oneshot_fci = VkFenceCreateInfo {
            s_type: 8, // VK_STRUCTURE_TYPE_FENCE_CREATE_INFO
            p_next: std::ptr::null(),
            flags: 1, // VK_FENCE_CREATE_SIGNALED_BIT
        };
        let mut oneshot_fence = 0u64;
        // SAFETY: a plain create with a valid out pointer.
        let oneshot_rc = unsafe { (vk.create_fence)(device, &oneshot_fci, std::ptr::null(), &mut oneshot_fence) };
        if oneshot_rc != VK_SUCCESS {
            tracing::warn!(rc = oneshot_rc, "VkContext::new: vkCreateFence (oneshot) failed");
            // SAFETY: cleanup of the objects this constructor made so far.
            unsafe {
                (vk.destroy_fence)(device, batch_fence, std::ptr::null());
                (vk.destroy_cmd_pool)(device, cmd_pool, std::ptr::null());
                (vk.destroy_device)(device, std::ptr::null());
                (vk.destroy_instance)(instance, std::ptr::null());
            }
            return None;
        }
        let n = GRAPHICS_MAX_SAMPLED_IMAGES;
        let mut dsl_bindings: Vec<VkDescriptorSetLayoutBinding> = Vec::with_capacity((2 * n + 1) as usize);
        for i in 0..n {
            dsl_bindings.push(VkDescriptorSetLayoutBinding {
                binding: i,
                descriptor_type: VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE,
                descriptor_count: 1,
                stage_flags: VK_SHADER_STAGE_ALL,
                immutable_samplers: std::ptr::null(),
            });
        }
        for i in 0..n {
            dsl_bindings.push(VkDescriptorSetLayoutBinding {
                binding: n + i,
                descriptor_type: VK_DESCRIPTOR_TYPE_SAMPLER,
                descriptor_count: 1,
                stage_flags: VK_SHADER_STAGE_ALL,
                immutable_samplers: std::ptr::null(),
            });
        }
        dsl_bindings.push(VkDescriptorSetLayoutBinding {
            binding: 2 * n,
            descriptor_type: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
            descriptor_count: 1,
            stage_flags: VK_SHADER_STAGE_ALL,
            immutable_samplers: std::ptr::null(),
        });
        let dslci = VkDescriptorSetLayoutCreateInfo {
            s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            binding_count: dsl_bindings.len() as u32,
            bindings: dsl_bindings.as_ptr(),
        };
        let mut default_set_layout = 0u64;
        let dsl_rc = unsafe {
            (vk.create_descriptor_set_layout)(device, &dslci, std::ptr::null(), &mut default_set_layout)
        };
        if dsl_rc != VK_SUCCESS {
            tracing::warn!(rc = dsl_rc, "VkContext::new: vkCreateDescriptorSetLayout failed");
            unsafe {
                (vk.destroy_fence)(device, batch_fence, std::ptr::null());
                (vk.destroy_cmd_pool)(device, cmd_pool, std::ptr::null());
                (vk.destroy_device)(device, std::ptr::null());
                (vk.destroy_instance)(instance, std::ptr::null());
            }
            return None;
        }
        let pool_sizes = [
            VkDescriptorPoolSize {
                descriptor_type: VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE,
                descriptor_count: n * 4096,
            },
            VkDescriptorPoolSize {
                descriptor_type: VK_DESCRIPTOR_TYPE_SAMPLER,
                descriptor_count: n * 4096,
            },
            VkDescriptorPoolSize {
                descriptor_type: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
                descriptor_count: 4096,
            },
        ];
        let dpci = VkDescriptorPoolCreateInfo {
            s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            max_sets: 4096,
            pool_size_count: pool_sizes.len() as u32,
            pool_sizes: pool_sizes.as_ptr(),
        };
        let mut default_desc_pool = 0u64;
        let dp_rc = unsafe { (vk.create_descriptor_pool)(device, &dpci, std::ptr::null(), &mut default_desc_pool) };
        if dp_rc != VK_SUCCESS {
            tracing::warn!(rc = dp_rc, "VkContext::new: vkCreateDescriptorPool failed");
            unsafe {
                (vk.destroy_descriptor_set_layout)(device, default_set_layout, std::ptr::null());
                (vk.destroy_fence)(device, batch_fence, std::ptr::null());
                (vk.destroy_cmd_pool)(device, cmd_pool, std::ptr::null());
                (vk.destroy_device)(device, std::ptr::null());
                (vk.destroy_instance)(instance, std::ptr::null());
            }
            return None;
        }
        let dsai = VkDescriptorSetAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            descriptor_pool: default_desc_pool,
            descriptor_set_count: 1,
            set_layouts: &default_set_layout,
        };
        let mut default_desc_set = 0u64;
        let ds_rc = unsafe { (vk.alloc_descriptor_sets)(device, &dsai, &mut default_desc_set) };
        if ds_rc != VK_SUCCESS {
            tracing::warn!(rc = ds_rc, "VkContext::new: vkAllocateDescriptorSets failed");
            unsafe {
                (vk.destroy_descriptor_pool)(device, default_desc_pool, std::ptr::null());
                (vk.destroy_descriptor_set_layout)(device, default_set_layout, std::ptr::null());
                (vk.destroy_fence)(device, batch_fence, std::ptr::null());
                (vk.destroy_cmd_pool)(device, cmd_pool, std::ptr::null());
                (vk.destroy_device)(device, std::ptr::null());
                (vk.destroy_instance)(instance, std::ptr::null());
            }
            return None;
        }
        let sci = VkSamplerCreateInfo {
            s_type: VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            mag_filter: 1, // VK_FILTER_LINEAR
            min_filter: 1,
            mipmap_mode: 1,
            address_mode_u: 0, // VK_SAMPLER_ADDRESS_MODE_REPEAT
            address_mode_v: 0,
            address_mode_w: 0,
            mip_lod_bias: 0.0,
            anisotropy_enable: 0,
            max_anisotropy: 1.0,
            compare_enable: 0,
            compare_op: 0,
            min_lod: 0.0,
            max_lod: 16.0,
            border_color: 0,
            unnormalized_coordinates: 0,
        };
        let mut default_sampler = 0u64;
        if unsafe { (vk.create_sampler)(device, &sci, std::ptr::null(), &mut default_sampler) } == VK_SUCCESS {
            let img_info = VkDescriptorImageInfo {
                sampler: default_sampler,
                image_view: 0,
                image_layout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
            };
            let w = VkWriteDescriptorSet {
                s_type: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                p_next: std::ptr::null(),
                dst_set: default_desc_set,
                dst_binding: n,
                dst_array_element: 0,
                descriptor_count: 1,
                descriptor_type: VK_DESCRIPTOR_TYPE_SAMPLER,
                image_info: &img_info,
                buffer_info: std::ptr::null(),
                texel_buffer_view: std::ptr::null(),
            };
            unsafe { (vk.update_descriptor_sets)(device, 1, &w, 0, std::ptr::null()) };
        }
        Some(Self {
            vk,
            instance,
            phys_dev: pd,
            device,
            queue,
            cmd_pool,
            graphics_cmd_pool,
            compute_cmd_pool,
            batch_fence,
            oneshot_fence,
            default_set_layout,
            default_desc_pool,
            default_desc_set,
            current_desc_set: crate::vklock::NativeMutex::new(default_desc_set),
            default_sampler,
            reusable_cmd: crate::vklock::NativeMutex::new(reusable_cmd),
            graphics_cmd: crate::vklock::NativeMutex::new(graphics_cmd),
            compute_cmd: crate::vklock::NativeMutex::new(compute_cmd),
            queue_lock: crate::vklock::NativeMutex::new(()),
            pending_graphics: crate::vklock::NativeMutex::new(false),
            pending_batch: crate::vklock::NativeMutex::new(PendingBatch::default()),
            rt_dirty: crate::vklock::NativeMutex::new(HashMap::new()),
            readback_staging: crate::vklock::NativeMutex::new(None),
            swapchain: crate::vklock::NativeMutex::new(None),
            pipeline_cache: crate::vklock::NativeMutex::new(HashMap::new()),
            graphics_cache: crate::vklock::NativeMutex::new(HashMap::new()),
            render_targets: crate::vklock::NativeMutex::new(HashMap::new()),
            depth_targets: crate::vklock::NativeMutex::new(HashMap::new()),
            sampled_images: crate::vklock::NativeMutex::new(HashMap::new()),
            retired_images: crate::vklock::NativeMutex::new(Vec::new()),
            upload_staging: crate::vklock::NativeMutex::new(UploadStaging::default()),
            descriptor_heap_buf: crate::vklock::NativeMutex::new(None),
            mem_props,
            caps,
        })
    }

    /// Whether the native Vulkan graphics path is enabled by the planner
    /// (backend is `VulkanNative` and `VICTORY_NATIVE_VK_GRAPHICS` is not 0).
    pub fn graphics_enabled(&self) -> bool {
        !crate::caps::graphics_disabled()
    }

    /// `maxPerStageDescriptorSampledImages`, or 0 when unknown.
    pub fn graphics_max_per_stage_sampled_images(&self) -> u32 {
        self.caps.max_per_stage_descriptor_sampled_images
    }

    /// `maxDescriptorSetSampledImages`, or 0 when unknown.
    pub fn graphics_max_descriptor_set_sampled_images(&self) -> u32 {
        self.caps.max_descriptor_set_sampled_images
    }

    /// The shared default sampler (bound into the sampler array).
    pub fn default_sampler(&self) -> u64 {
        self.default_sampler
    }

    pub(super) fn find_memory_type(&self, type_bits: u32, req_flags: u32) -> Option<u32> {
        for i in 0..self.mem_props.memory_type_count {
            if (type_bits & (1 << i)) != 0 && (self.mem_props.memory_types[i as usize].property_flags & req_flags) == req_flags {
                return Some(i);
            }
        }
        None
    }

}

impl Drop for VkContext {
    fn drop(&mut self) {
        {
            let mut cache = self.pipeline_cache.lock();
            for (_, entry) in cache.drain() {
                unsafe {
                    (self.vk.destroy_pipeline)(self.device, entry.pipeline, std::ptr::null());
                    (self.vk.destroy_pipeline_layout)(self.device, entry.layout, std::ptr::null());
                }
            }
        }
        {
            let mut gcache = self.graphics_cache.lock();
            for (_, (layout, pso)) in gcache.drain() {
                unsafe {
                    (self.vk.destroy_pipeline)(self.device, pso, std::ptr::null());
                    (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null());
                }
            }
        }
        {
            let mut rts = self.render_targets.lock();
            for (_, (img, mem, view, _, _, _)) in rts.drain() {
                self.destroy_image_view(view);
                self.destroy_image(img);
                self.free_memory(mem);
            }
        }
        {
            let mut dts = self.depth_targets.lock();
            for (_, (img, mem, view, _, _, _)) in dts.drain() {
                self.destroy_image_view(view);
                self.destroy_image(img);
                self.free_memory(mem);
            }
        }
        {
            let mut imgs = self.sampled_images.lock();
            for (_, (img, mem, view, _, _, _)) in imgs.drain() {
                self.destroy_image_view(view);
                self.destroy_image(img);
                self.free_memory(mem);
            }
        }
        {
            let mut retired = self.retired_images.lock();
            for (img, mem, view) in retired.drain(..) {
                self.destroy_image_view(view);
                self.destroy_image(img);
                self.free_memory(mem);
            }
        }
        {
            let mut st = self.upload_staging.lock();
            for slot in st.slots.drain(..) {
                // SAFETY: the slot's memory is mapped.
                unsafe {
                    (self.vk.unmap_mem)(self.device, slot.buf.memory);
                }
                self.free_buffer(slot.buf);
            }
        }
        {
            let mut dbuf = self.descriptor_heap_buf.lock();
            if let Some(buf) = dbuf.take() {
                self.free_buffer(buf);
            }
        }
        unsafe {
            if self.default_sampler != 0 {
                (self.vk.destroy_sampler)(self.device, self.default_sampler, std::ptr::null());
            }
            (self.vk.destroy_descriptor_pool)(self.device, self.default_desc_pool, std::ptr::null());
            (self.vk.destroy_descriptor_set_layout)(self.device, self.default_set_layout, std::ptr::null());
            (self.vk.destroy_fence)(self.device, self.batch_fence, std::ptr::null());
            (self.vk.destroy_fence)(self.device, self.oneshot_fence, std::ptr::null());
            (self.vk.destroy_cmd_pool)(self.device, self.compute_cmd_pool, std::ptr::null());
            (self.vk.destroy_cmd_pool)(self.device, self.graphics_cmd_pool, std::ptr::null());
            (self.vk.destroy_cmd_pool)(self.device, self.cmd_pool, std::ptr::null());
            (self.vk.destroy_device)(self.device, std::ptr::null());
            (self.vk.destroy_instance)(self.instance, std::ptr::null());
        }
    }
}
