//! The native Vulkan probe: what the host's Vulkan 1.3 device supports, for
//! [`Caps::vulkan_native`](super::Caps::vulkan_native). `vk/` makes its
//! device from the same pick ([`pick_device`]) and reads only these caps.

use std::ffi::CStr;

use ash::vk;

use super::VulkanCaps;

/// Native Vulkan capabilities of the host GPU, or `None` without a Vulkan
/// 1.3 device.
pub(crate) fn probe() -> Option<VulkanCaps> {
    let entry = crate::vk::load_entry()?;
    let app = crate::vk::app_info();
    let ici = vk::InstanceCreateInfo::default().application_info(&app);
    // SAFETY: a valid create info with no layers or extensions.
    let instance = unsafe { entry.create_instance(&ici, None) }.ok()?;
    let out = pick_device(&instance);
    // SAFETY: nothing made from `instance` outlives this call.
    unsafe { instance.destroy_instance(None) };
    out.map(|(_, c)| c)
}

/// The physical device the backend uses (a discrete GPU first) and its caps.
pub(crate) fn pick_device(instance: &ash::Instance) -> Option<(vk::PhysicalDevice, VulkanCaps)> {
    // SAFETY: `instance` is live.
    let devs = unsafe { instance.enumerate_physical_devices() }.ok()?;
    let mut best: Option<(vk::PhysicalDevice, VulkanCaps, bool)> = None;
    for pd in devs {
        // SAFETY: `pd` came from the live `instance`.
        let Some((caps, discrete)) = (unsafe { device_caps(instance, pd) }) else {
            continue;
        };
        if best.as_ref().is_none_or(|b| discrete && !b.2) {
            best = Some((pd, caps, discrete));
        }
    }
    best.map(|(pd, caps, _)| (pd, caps))
}

/// `pd`'s caps and whether it is a discrete GPU; `None` below Vulkan 1.3.
///
/// # Safety
/// `pd` came from `instance`, which is live.
unsafe fn device_caps(instance: &ash::Instance, pd: vk::PhysicalDevice) -> Option<(VulkanCaps, bool)> {
    let mut sg = vk::PhysicalDeviceSubgroupSizeControlProperties::default();
    let props = {
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut sg);
        // SAFETY: per the caller; the chain holds live structs.
        unsafe { instance.get_physical_device_properties2(pd, &mut props2) };
        props2.properties
    };
    if props.api_version < vk::API_VERSION_1_3 {
        return None;
    }
    let mut f12 = vk::PhysicalDeviceVulkan12Features::default();
    let mut f13 = vk::PhysicalDeviceVulkan13Features::default();
    let core = {
        let mut feats2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut f12).push_next(&mut f13);
        // SAFETY: as above.
        unsafe { instance.get_physical_device_features2(pd, &mut feats2) };
        feats2.features
    };
    // SAFETY: as above.
    let exts = unsafe { instance.enumerate_device_extension_properties(pd) }.unwrap_or_default();
    let has_ext = |name: &CStr| exts.iter().any(|e| e.extension_name_as_c_str() == Ok(name));
    let lim = &props.limits;
    let caps = VulkanCaps {
        buffer_device_address: f12.buffer_device_address != 0,
        sparse_residency_buffer: core.sparse_binding != 0 && core.sparse_residency_buffer != 0,
        sparse_residency_image_2d: core.sparse_binding != 0 && core.sparse_residency_image2_d != 0,
        descriptor_buffer: has_ext(ash::ext::descriptor_buffer::NAME),
        subgroup64: f13.subgroup_size_control != 0 && sg.min_subgroup_size <= 64 && sg.max_subgroup_size >= 64,
        memory_budget: has_ext(ash::ext::memory_budget::NAME),
        native_swizzle: false,
        external_memory_host: has_ext(ash::ext::external_memory_host::NAME),
        shader_int64: core.shader_int64 != 0,
        dynamic_rendering: f13.dynamic_rendering != 0,
        max_per_stage_descriptor_sampled_images: lim.max_per_stage_descriptor_sampled_images,
        max_descriptor_set_sampled_images: lim.max_descriptor_set_sampled_images,
        max_per_stage_descriptor_storage_images: lim.max_per_stage_descriptor_storage_images,
    };
    Some((caps, props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU))
}
