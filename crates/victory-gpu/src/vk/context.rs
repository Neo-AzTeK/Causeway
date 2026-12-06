//! Making and dropping the Vulkan device, and the small getters on it.

use super::*;

/// What `VkContext::new` has made so far, destroyed in reverse on a failure.
/// Destroying a null handle is a no-op in Vulkan, so every field starts null.
#[derive(Default)]
struct Made {
    cmd_pools: Vec<vk::CommandPool>,
    fences: Vec<vk::Fence>,
    set_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    /// Freed with `desc_pool`.
    default_desc_set: vk::DescriptorSet,
    sampler: vk::Sampler,
}

impl Made {
    /// # Safety
    /// Every handle was made on `device`, and nothing uses it any more.
    unsafe fn destroy(&self, device: &ash::Device) {
        // SAFETY: the caller's contract; null handles are ignored by Vulkan.
        unsafe {
            device.destroy_sampler(self.sampler, None);
            device.destroy_descriptor_pool(self.desc_pool, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            for &f in &self.fences {
                device.destroy_fence(f, None);
            }
            for &p in &self.cmd_pools {
                device.destroy_command_pool(p, None);
            }
        }
    }
}

/// A queue family that can do graphics, compute and sparse binding, else
/// compute and sparse binding, else compute.
fn pick_queue_family(families: &[vk::QueueFamilyProperties]) -> Option<u32> {
    let has = |q: &vk::QueueFamilyProperties, f: vk::QueueFlags| q.queue_flags.contains(f);
    let all = vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE | vk::QueueFlags::SPARSE_BINDING;
    let cs = vk::QueueFlags::COMPUTE | vk::QueueFlags::SPARSE_BINDING;
    families
        .iter()
        .position(|q| has(q, all))
        .or_else(|| families.iter().position(|q| has(q, cs)))
        .or_else(|| families.iter().position(|q| has(q, vk::QueueFlags::COMPUTE)))
        .map(|i| i as u32)
}

impl VkContext {
    pub fn new() -> Option<Self> {
        let Some(entry) = load_entry() else {
            tracing::warn!("VkContext::new: vulkan-1.dll not loaded");
            return None;
        };
        let app = app_info();
        let instance_exts = [ash::khr::surface::NAME.as_ptr(), ash::khr::win32_surface::NAME.as_ptr()];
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
        let ici = vk::InstanceCreateInfo::default()
            .application_info(&app)
            .enabled_layer_names(&layer_ptrs)
            .enabled_extension_names(&instance_exts);
        // SAFETY: the create info and the arrays it points to are live.
        let mut made = unsafe { entry.create_instance(&ici, None) };
        if let Err(rc) = made
            && !layers.is_empty()
        {
            // A missing layer must not cost the backend: retry without any.
            tracing::warn!(?rc, "VkContext::new: vkCreateInstance failed with layers; retrying without");
            let bare = vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(&instance_exts);
            // SAFETY: as above.
            made = unsafe { entry.create_instance(&bare, None) };
        }
        let instance = match made {
            Ok(i) => i,
            Err(rc) => {
                tracing::warn!(?rc, "VkContext::new: vkCreateInstance failed");
                return None;
            }
        };
        // SAFETY: nothing made from `instance` is alive when `new` gives up.
        let fail = |instance: &ash::Instance| unsafe { instance.destroy_instance(None) };

        let Some((pd, caps)) = probe_on_instance(&instance) else {
            tracing::warn!("VkContext::new: no Vulkan 1.3 device");
            fail(&instance);
            return None;
        };
        if !caps.buffer_device_address {
            tracing::warn!("VkContext::new: missing bufferDeviceAddress");
            fail(&instance);
            return None;
        }
        // SAFETY: `pd` came from `instance`.
        let families = unsafe { instance.get_physical_device_queue_family_properties(pd) };
        let Some(qfam) = pick_queue_family(&families) else {
            tracing::warn!("VkContext::new: no compute queue");
            fail(&instance);
            return None;
        };
        // SAFETY: as above.
        let mem_props = unsafe { instance.get_physical_device_memory_properties(pd) };

        // Ask again for what the device has, then turn on what the backend
        // uses among it.
        let mut has12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut has13 = vk::PhysicalDeviceVulkan13Features::default();
        let has_core = {
            let mut has = vk::PhysicalDeviceFeatures2::default().push_next(&mut has12).push_next(&mut has13);
            // SAFETY: as above; the chain holds live structs.
            unsafe { instance.get_physical_device_features2(pd, &mut has) };
            has.features
        };
        let mut f13 = vk::PhysicalDeviceVulkan13Features::default()
            .subgroup_size_control(caps.subgroup64 && has13.subgroup_size_control != 0)
            .dynamic_rendering(has13.dynamic_rendering != 0);
        let mut f12 = vk::PhysicalDeviceVulkan12Features::default().buffer_device_address(true);
        // The emitted SPIR-V declares `Int64`. `caps` was read from these
        // same feature bits, so each sparse flag implies its features.
        let core = vk::PhysicalDeviceFeatures::default()
            .shader_int64(has_core.shader_int64 != 0)
            .sparse_binding(caps.sparse_residency_buffer || caps.sparse_residency_image_2d)
            .sparse_residency_buffer(caps.sparse_residency_buffer)
            .sparse_residency_image2_d(caps.sparse_residency_image_2d);
        let mut device_exts = vec![ash::khr::swapchain::NAME.as_ptr()];
        if caps.external_memory_host {
            device_exts.push(ash::ext::external_memory_host::NAME.as_ptr());
        }
        if caps.descriptor_buffer {
            device_exts.push(ash::ext::descriptor_buffer::NAME.as_ptr());
        }
        let prio = [1.0f32];
        let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qfam).queue_priorities(&prio)];
        let dci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&qci)
            .enabled_extension_names(&device_exts)
            .enabled_features(&core)
            .push_next(&mut f12)
            .push_next(&mut f13);
        // SAFETY: the create info and everything it points to are live.
        let device = match unsafe { instance.create_device(pd, &dci, None) } {
            Ok(d) => d,
            Err(rc) => {
                tracing::warn!(?rc, "VkContext::new: vkCreateDevice failed");
                fail(&instance);
                return None;
            }
        };
        // SAFETY: the queue family was asked for with one queue.
        let queue = unsafe { device.get_device_queue(qfam, 0) };

        let mut m = Made::default();
        match Self::make_objects(&device, qfam, &mut m) {
            Ok(objects) => {
                let surface_fn = ash::khr::surface::Instance::new(&entry, &instance);
                let win32_surface_fn = ash::khr::win32_surface::Instance::new(&entry, &instance);
                let swapchain_fn = ash::khr::swapchain::Device::new(&instance, &device);
                let Objects { cmd_pool, graphics_cmd_pool, compute_cmd_pool, cmds, batch_fence, oneshot_fence } = objects;
                Some(Self {
                    instance,
                    phys_dev: pd,
                    device,
                    surface_fn,
                    win32_surface_fn,
                    swapchain_fn,
                    queue,
                    cmd_pool,
                    graphics_cmd_pool,
                    compute_cmd_pool,
                    batch_fence,
                    oneshot_fence,
                    default_set_layout: m.set_layout,
                    default_desc_pool: m.desc_pool,
                    default_desc_set: m.default_desc_set,
                    current_desc_set: crate::vklock::NativeMutex::new(m.default_desc_set),
                    default_sampler: m.sampler,
                    reusable_cmd: crate::vklock::NativeMutex::new(cmds[0]),
                    graphics_cmd: crate::vklock::NativeMutex::new(cmds[1]),
                    compute_cmd: crate::vklock::NativeMutex::new(cmds[2]),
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
            Err((what, rc)) => {
                tracing::warn!(?rc, "VkContext::new: {what} failed");
                // SAFETY: everything in `m` was made on `device`, and nothing
                // else uses the device yet.
                unsafe {
                    m.destroy(&device);
                    device.destroy_device(None);
                }
                fail(&instance);
                None
            }
        }
    }

    /// The command pools, command buffers, fences, the default descriptor set
    /// (sampled images, samplers, one storage image) and the default sampler.
    /// Each handle goes into `m` as soon as it exists, for the caller's cleanup.
    fn make_objects(device: &ash::Device, qfam: u32, m: &mut Made) -> Result<Objects, (&'static str, vk::Result)> {
        let cpci = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(qfam);
        let mut pools = [vk::CommandPool::null(); 3];
        let mut cmds = [vk::CommandBuffer::null(); 3];
        for (pool, cmd) in pools.iter_mut().zip(&mut cmds) {
            // SAFETY: a valid create info on a live device.
            *pool = unsafe { device.create_command_pool(&cpci, None) }.map_err(|rc| ("vkCreateCommandPool", rc))?;
            m.cmd_pools.push(*pool);
            let cbai = vk::CommandBufferAllocateInfo::default()
                .command_pool(*pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1);
            // SAFETY: `pool` was just made on `device`.
            *cmd = unsafe { device.allocate_command_buffers(&cbai) }.map_err(|rc| ("vkAllocateCommandBuffers", rc))?[0];
        }
        // SAFETY: plain create infos on a live device.
        let batch_fence =
            unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }.map_err(|rc| ("vkCreateFence", rc))?;
        m.fences.push(batch_fence);
        // Signaled at first so the first `rearm_oneshot` wait succeeds.
        let signaled = vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED);
        // SAFETY: as above.
        let oneshot_fence = unsafe { device.create_fence(&signaled, None) }.map_err(|rc| ("vkCreateFence (oneshot)", rc))?;
        m.fences.push(oneshot_fence);

        let n = GRAPHICS_MAX_SAMPLED_IMAGES;
        let binding = |i: u32, ty: vk::DescriptorType| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(i)
                .descriptor_type(ty)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::ALL)
        };
        let bindings: Vec<_> = (0..n)
            .map(|i| binding(i, vk::DescriptorType::SAMPLED_IMAGE))
            .chain((0..n).map(|i| binding(n + i, vk::DescriptorType::SAMPLER)))
            .chain([binding(2 * n, vk::DescriptorType::STORAGE_IMAGE)])
            .collect();
        let dslci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: as above.
        m.set_layout =
            unsafe { device.create_descriptor_set_layout(&dslci, None) }.map_err(|rc| ("vkCreateDescriptorSetLayout", rc))?;
        let pool_sizes = [
            vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: n * 4096 },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLER, descriptor_count: n * 4096 },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_IMAGE, descriptor_count: 4096 },
        ];
        let dpci = vk::DescriptorPoolCreateInfo::default().max_sets(4096).pool_sizes(&pool_sizes);
        // SAFETY: as above.
        m.desc_pool = unsafe { device.create_descriptor_pool(&dpci, None) }.map_err(|rc| ("vkCreateDescriptorPool", rc))?;
        let layouts = [m.set_layout];
        let dsai = vk::DescriptorSetAllocateInfo::default().descriptor_pool(m.desc_pool).set_layouts(&layouts);
        // SAFETY: the pool and layout were just made on `device`.
        let set = unsafe { device.allocate_descriptor_sets(&dsai) }.map_err(|rc| ("vkAllocateDescriptorSets", rc))?[0];
        m.default_desc_set = set;

        let sci = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::LINEAR)
            .min_filter(vk::Filter::LINEAR)
            .mipmap_mode(vk::SamplerMipmapMode::LINEAR)
            .address_mode_u(vk::SamplerAddressMode::REPEAT)
            .address_mode_v(vk::SamplerAddressMode::REPEAT)
            .address_mode_w(vk::SamplerAddressMode::REPEAT)
            .max_anisotropy(1.0)
            .max_lod(16.0);
        // A missing default sampler is not fatal: binding `n` stays unwritten.
        // SAFETY: as above.
        if let Ok(sampler) = unsafe { device.create_sampler(&sci, None) } {
            m.sampler = sampler;
            let info = [vk::DescriptorImageInfo::default()
                .sampler(sampler)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let w = vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(n)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .image_info(&info);
            // SAFETY: `set` and `sampler` are live; no submission uses the set yet.
            unsafe { device.update_descriptor_sets(&[w], &[]) };
        }
        Ok(Objects {
            cmd_pool: pools[0],
            graphics_cmd_pool: pools[1],
            compute_cmd_pool: pools[2],
            cmds,
            batch_fence,
            oneshot_fence,
        })
    }

    /// Whether the native Vulkan graphics path is enabled by the planner.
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
    pub fn default_sampler(&self) -> vk::Sampler {
        self.default_sampler
    }

    pub(super) fn find_memory_type(&self, type_bits: u32, req: vk::MemoryPropertyFlags) -> Option<u32> {
        (0..self.mem_props.memory_type_count).find(|&i| {
            type_bits & (1 << i) != 0 && self.mem_props.memory_types[i as usize].property_flags.contains(req)
        })
    }
}

/// The objects [`VkContext::make_objects`] hands back besides those in [`Made`].
struct Objects {
    cmd_pool: vk::CommandPool,
    graphics_cmd_pool: vk::CommandPool,
    compute_cmd_pool: vk::CommandPool,
    /// Reusable (one-shot), graphics and compute command buffers.
    cmds: [vk::CommandBuffer; 3],
    batch_fence: vk::Fence,
    oneshot_fence: vk::Fence,
}

impl Drop for VkContext {
    fn drop(&mut self) {
        // SAFETY: `Drop` has the device to itself; wait for its work first so
        // nothing below is still in use.
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        for (_, entry) in self.pipeline_cache.lock().drain() {
            // SAFETY: made on this device, idle.
            unsafe {
                self.device.destroy_pipeline(entry.pipeline, None);
                self.device.destroy_pipeline_layout(entry.layout, None);
            }
        }
        for (_, (layout, pso)) in self.graphics_cache.lock().drain() {
            // SAFETY: as above.
            unsafe {
                self.device.destroy_pipeline(pso, None);
                self.device.destroy_pipeline_layout(layout, None);
            }
        }
        let images: Vec<_> = [&self.render_targets, &self.depth_targets, &self.sampled_images]
            .into_iter()
            .flat_map(|m| m.lock().drain().map(|(_, (img, mem, view, ..))| (img, mem, view)).collect::<Vec<_>>())
            .chain(self.retired_images.lock().drain(..))
            .collect();
        for (img, mem, view) in images {
            self.destroy_image_view(view);
            self.destroy_image(img);
            self.free_memory(mem);
        }
        for slot in self.upload_staging.lock().slots.drain(..) {
            // SAFETY: the slot's memory is mapped and idle.
            unsafe { self.device.unmap_memory(slot.buf.memory) };
            self.free_buffer(slot.buf);
        }
        if let Some((buf, mem, ..)) = self.readback_staging.lock().take() {
            // SAFETY: made on this device, idle; freeing mapped memory unmaps it.
            unsafe {
                self.device.destroy_buffer(buf, None);
                self.device.free_memory(mem, None);
            }
        }
        if let Some(buf) = self.descriptor_heap_buf.lock().take() {
            self.free_buffer(buf);
        }
        self.destroy_swapchain();
        // SAFETY: made on this device, idle; null handles are ignored.
        unsafe {
            self.device.destroy_sampler(self.default_sampler, None);
            self.device.destroy_descriptor_pool(self.default_desc_pool, None);
            self.device.destroy_descriptor_set_layout(self.default_set_layout, None);
            self.device.destroy_fence(self.batch_fence, None);
            self.device.destroy_fence(self.oneshot_fence, None);
            self.device.destroy_command_pool(self.compute_cmd_pool, None);
            self.device.destroy_command_pool(self.graphics_cmd_pool, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}
