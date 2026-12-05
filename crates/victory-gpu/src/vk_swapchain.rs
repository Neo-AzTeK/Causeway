//! Native Vulkan swapchain (Stage 2 D3D12 eviction): the C-ABI structs/constants
//! and `present_render_target` that blits a render target to a Win32 swapchain.
#![allow(non_camel_case_types, dead_code)]

use std::os::raw::c_void;

pub(crate) const VK_STRUCTURE_TYPE_WIN32_SURFACE_CREATE_INFO_KHR: i32 = 1000009000;
pub(crate) const VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR: i32 = 1000001000;
pub(crate) const VK_STRUCTURE_TYPE_PRESENT_INFO_KHR: i32 = 1000001001;
pub(crate) const VK_IMAGE_LAYOUT_PRESENT_SRC_KHR: u32 = 1000001002;
pub(crate) const VK_SUBOPTIMAL_KHR: i32 = 1000001003;
pub(crate) const VK_ERROR_OUT_OF_DATE_KHR: i32 = -1000001004;

#[repr(C)]
pub(crate) struct VkWin32SurfaceCreateInfoKHR {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub hinstance: *mut c_void,
    pub hwnd: *mut c_void,
}
#[repr(C)]
pub(crate) struct VkSurfaceCapabilitiesKHR {
    pub min_image_count: u32,
    pub max_image_count: u32,
    pub current_extent: [u32; 2],
    pub min_image_extent: [u32; 2],
    pub max_image_extent: [u32; 2],
    pub max_image_array_layers: u32,
    pub supported_transforms: u32,
    pub current_transform: u32,
    pub supported_composite_alpha: u32,
    pub supported_usage_flags: u32,
}
#[derive(Clone)]
#[repr(C)]
pub(crate) struct VkSurfaceFormatKHR {
    pub format: u32,
    pub color_space: u32,
}
#[repr(C)]
pub(crate) struct VkSwapchainCreateInfoKHR {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub surface: u64,
    pub min_image_count: u32,
    pub image_format: u32,
    pub image_color_space: u32,
    pub image_extent: [u32; 2],
    pub image_array_layers: u32,
    pub image_usage: u32,
    pub image_sharing_mode: u32,
    pub queue_family_index_count: u32,
    pub p_queue_family_indices: *const u32,
    pub pre_transform: u32,
    pub composite_alpha: u32,
    pub present_mode: u32,
    pub clipped: u32,
    pub old_swapchain: u64,
}
#[repr(C)]
pub(crate) struct VkPresentInfoKHR {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub wait_semaphore_count: u32,
    pub p_wait_semaphores: *const u64,
    pub swapchain_count: u32,
    pub p_swapchains: *const u64,
    pub p_image_indices: *const u32,
    pub p_results: *mut i32,
}

#[repr(C)]
pub(crate) struct VkSemaphoreCreateInfo {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
}
#[repr(C)]
pub(crate) struct VkImageSubresourceLayers {
    pub aspect_mask: u32,
    pub mip_level: u32,
    pub base_array_layer: u32,
    pub layer_count: u32,
}
#[repr(C)]
pub(crate) struct VkImageBlit {
    pub src_subresource: VkImageSubresourceLayers,
    pub src_offsets: [[i32; 3]; 2],
    pub dst_subresource: VkImageSubresourceLayers,
    pub dst_offsets: [[i32; 3]; 2],
}

type FnCreateWin32 = unsafe extern "system" fn(*mut c_void, *const VkWin32SurfaceCreateInfoKHR, *const c_void, *mut u64) -> i32;
type FnDestroySurface = unsafe extern "system" fn(*mut c_void, u64, *const c_void) -> i32;
type FnGetCaps = unsafe extern "system" fn(*mut c_void, u64, *mut VkSurfaceCapabilitiesKHR) -> i32;
type FnGetFormats = unsafe extern "system" fn(*mut c_void, u64, *mut u32, *mut VkSurfaceFormatKHR) -> i32;
type FnCreateSwap = unsafe extern "system" fn(*mut c_void, *const VkSwapchainCreateInfoKHR, *const c_void, *mut u64) -> i32;
type FnDestroySwap = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnGetSwapImgs = unsafe extern "system" fn(*mut c_void, u64, *mut u32, *mut u64) -> i32;
type FnAcquire = unsafe extern "system" fn(*mut c_void, u64, u64, u64, *mut c_void, *mut u32) -> i32;
type FnQueuePresent = unsafe extern "system" fn(*mut c_void, *const VkPresentInfoKHR) -> i32;
type FnCreateSem = unsafe extern "system" fn(*mut c_void, *const VkSemaphoreCreateInfo, *const c_void, *mut u64) -> i32;
type FnCmdBlit = unsafe extern "system" fn(*mut c_void, u64, u32, u64, u32, u32, *const VkImageBlit, u32);

impl super::VkContext {
    pub fn present_render_target(&self, hwnd: *mut c_void, rt_key: usize) -> bool {
        if hwnd.is_null() { return false; }
        let (src_image, _, _, _, src_w, src_h) = {
            let rts = self.render_targets.lock().unwrap_or_else(|e| e.into_inner());
            match rts.get(&rt_key) { Some(&t) => t, None => return false }
        };
        let vk = &self.vk;
        // Flush any pending graphics/compute batch so the present command does
        // not race the reusable command buffer (fixes the GPUVM fault trigger).
        let _ = self.flush_graphics_batch();
        let _ = self.flush_compute_batch(None);
        // Populate TITLE_HWND early if the presenter has not run yet.
        let hwnd = if hwnd.is_null() {
            let h = crate::host::TITLE_HWND.load(std::sync::atomic::Ordering::Relaxed);
            if h == 0 { return false; }
            h as *mut c_void
        } else { hwnd };
        let gi = vk.get_instance_proc_addr;
        let gd = vk.get_device_proc_addr;
        let create_win32: FnCreateWin32 = unsafe { std::mem::transmute(gi(self.instance, c"vkCreateWin32SurfaceKHR".as_ptr())) };
        let destroy_surface: FnDestroySurface = unsafe { std::mem::transmute(gi(self.instance, c"vkDestroySurfaceKHR".as_ptr())) };
        let get_caps: FnGetCaps = unsafe { std::mem::transmute(gi(self.instance, c"vkGetPhysicalDeviceSurfaceCapabilitiesKHR".as_ptr())) };
        let get_formats: FnGetFormats = unsafe { std::mem::transmute(gi(self.instance, c"vkGetPhysicalDeviceSurfaceFormatsKHR".as_ptr())) };
        let create_swap: FnCreateSwap = unsafe { std::mem::transmute(gd(self.device, c"vkCreateSwapchainKHR".as_ptr())) };
        let destroy_swap: FnDestroySwap = unsafe { std::mem::transmute(gd(self.device, c"vkDestroySwapchainKHR".as_ptr())) };
        let get_swap_imgs: FnGetSwapImgs = unsafe { std::mem::transmute(gd(self.device, c"vkGetSwapchainImagesKHR".as_ptr())) };
        let acquire: FnAcquire = unsafe { std::mem::transmute(gd(self.device, c"vkAcquireNextImageKHR".as_ptr())) };
        let queue_present: FnQueuePresent = unsafe { std::mem::transmute(gd(self.device, c"vkQueuePresentKHR".as_ptr())) };
        let create_sem: FnCreateSem = unsafe { std::mem::transmute(gd(self.device, c"vkCreateSemaphore".as_ptr())) };
        let cmd_blit: FnCmdBlit = unsafe { std::mem::transmute(gd(self.device, c"vkCmdBlitImage".as_ptr())) };
        let cmd_barrier = vk.cmd_pipeline_barrier;
        let submit = vk.queue_submit;
        let lock = self.queue_lock.lock().unwrap_or_else(|e| e.into_inner());

        let mut sc = self.swapchain.lock().unwrap_or_else(|e| e.into_inner());
        let need_recreate = match sc.as_ref() {
            None => true,
            Some(s) => s.hwnd != hwnd,
        };
        if need_recreate {
            if let Some(old) = sc.take() {
                unsafe { destroy_swap(self.device, old.swapchain, std::ptr::null()) };
                unsafe { destroy_surface(self.instance, old.surface, std::ptr::null()) };
                unsafe { (vk.destroy_fence)(self.device, old.fence, std::ptr::null()) };
                let destroy_sem: FnDestroySurface = unsafe { std::mem::transmute(gd(self.device, c"vkDestroySemaphore".as_ptr())) };
                unsafe { destroy_sem(self.device, old.acquire_sem, std::ptr::null()) };
                unsafe { destroy_sem(self.device, old.present_sem, std::ptr::null()) };
            }
            let mut ci = VkWin32SurfaceCreateInfoKHR {
                s_type: VK_STRUCTURE_TYPE_WIN32_SURFACE_CREATE_INFO_KHR,
                p_next: std::ptr::null(), flags: 0,
                hinstance: unsafe { GetModuleHandleW(std::ptr::null()) },
                hwnd,
            };
            let mut surface = 0u64;
            let rc = unsafe { create_win32(self.instance, &mut ci, std::ptr::null(), &mut surface) };
            if rc != 0 { tracing::warn!(rc, "vkCreateWin32SurfaceKHR failed"); return false; }
            let mut caps: VkSurfaceCapabilitiesKHR = unsafe { std::mem::zeroed() };
            unsafe { get_caps(self.phys_dev, surface, &mut caps) };
            // Guard against 0x0 extents; clamp to [min, max].
            let (mut w, mut h) = if caps.current_extent[0] != 0xffffffff && caps.current_extent[0] != 0 && caps.current_extent[1] != 0 {
                (caps.current_extent[0], caps.current_extent[1])
            } else { (src_w, src_h) };
            w = w.clamp(caps.min_image_extent[0].max(1), caps.max_image_extent[0]);
            h = h.clamp(caps.min_image_extent[1].max(1), caps.max_image_extent[1]);
            let mut nfmt = 0u32;
            unsafe { get_formats(self.phys_dev, surface, &mut nfmt, std::ptr::null_mut()) };
            let mut fmts = vec![VkSurfaceFormatKHR { format: 0, color_space: 0 }; nfmt as usize];
            unsafe { get_formats(self.phys_dev, surface, &mut nfmt, fmts.as_mut_ptr()) };
            let fmt = fmts.iter().find(|f| f.format == 44 || f.format == 37).map(|f| f.format).unwrap_or(44);
            type FnGetModes = unsafe extern "system" fn(*mut c_void, u64, *mut u32, *mut u32) -> i32;
            let get_modes: FnGetModes = unsafe { std::mem::transmute(gi(self.instance, c"vkGetPhysicalDeviceSurfacePresentModesKHR".as_ptr())) };
            let mut nmodes = 0u32;
            unsafe { get_modes(self.phys_dev, surface, &mut nmodes, std::ptr::null_mut()) };
            let mut modes = vec![0u32; nmodes as usize];
            unsafe { get_modes(self.phys_dev, surface, &mut nmodes, modes.as_mut_ptr()) };
            let present_mode = if modes.contains(&1) { 1 } else if modes.contains(&0) { 0 } else { 2 };
            let mut sci = VkSwapchainCreateInfoKHR {
                s_type: VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR,
                p_next: std::ptr::null(), flags: 0, surface,
                min_image_count: caps.min_image_count.max(1), image_format: fmt,
                image_color_space: 0, image_extent: [w, h], image_array_layers: 1,
                image_usage: 0x12, image_sharing_mode: 0, queue_family_index_count: 0,
                p_queue_family_indices: std::ptr::null(), pre_transform: caps.current_transform,
                composite_alpha: 0x1, present_mode, clipped: 1, old_swapchain: 0,
            };
            let mut swapchain = 0u64;
            let rc = unsafe { create_swap(self.device, &mut sci, std::ptr::null(), &mut swapchain) };
            if rc != 0 { tracing::warn!(rc, "vkCreateSwapchainKHR failed"); unsafe { destroy_surface(self.instance, surface, std::ptr::null()) }; return false; }
            let mut nimg = 0u32;
            unsafe { get_swap_imgs(self.device, swapchain, &mut nimg, std::ptr::null_mut()) };
            let mut images = vec![0u64; nimg as usize];
            unsafe { get_swap_imgs(self.device, swapchain, &mut nimg, images.as_mut_ptr()) };
            let sci2 = VkSemaphoreCreateInfo { s_type: 9, p_next: std::ptr::null(), flags: 0 };
            let mut a = 0u64; let mut p = 0u64;
            unsafe { create_sem(self.device, &sci2, std::ptr::null(), &mut a) };
            unsafe { create_sem(self.device, &sci2, std::ptr::null(), &mut p) };
            let fci = super::VkFenceCreateInfo { s_type: 8, p_next: std::ptr::null(), flags: 1 };
            let mut fence = 0u64;
            unsafe { (vk.create_fence)(self.device, &fci, std::ptr::null(), &mut fence) };
            static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::info!(format = fmt, w, h, image_count = nimg, "native Vulkan swapchain created");
            }
            *sc = Some(super::SwapchainState { surface, swapchain, width: w, height: h, format: fmt, images, acquire_sem: a, present_sem: p, fence, hwnd });
        }
        let s = sc.as_ref().unwrap();
        let mut image_idx = 0u32;
        let ar = unsafe { acquire(self.device, s.swapchain, u64::MAX, s.acquire_sem, std::ptr::null_mut(), &mut image_idx) };
        if ar != 0 && ar != VK_SUBOPTIMAL_KHR { tracing::warn!(rc = ar, "vkAcquireNextImageKHR failed"); return false; }
        let swap_image = s.images[image_idx as usize];
        let (sw, sh) = (s.width, s.height);
        let genl = super::VK_IMAGE_LAYOUT_GENERAL;
        let color = super::VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
        let src_opt = super::VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
        let dst_opt = super::VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
        let present = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR;
        let range = super::VkImageSubresourceRange { aspect_mask: 1, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
        let b = |old: u32, new: u32, img: u64, src_a: u32, dst_a: u32| super::VkImageMemoryBarrier {
            s_type: 45, p_next: std::ptr::null(), src_access_mask: src_a, dst_access_mask: dst_a,
            old_layout: old, new_layout: new, src_queue_family_index: u32::MAX, dst_queue_family_index: u32::MAX,
            image: img, subresource_range: range,
        };
        let cmd_guard = self.reusable_cmd.lock().unwrap_or_else(|e| e.into_inner());
        let cmd = *cmd_guard;
        let begin = vk.begin_cmd_buf;
        let end = vk.end_cmd_buf;
        let reset = vk.reset_fences;
        let wait = vk.wait_for_fences;
        let bi = super::VkCommandBufferBeginInfo {
            s_type: 42, p_next: std::ptr::null(), flags: 1, inheritance_info: std::ptr::null(),
        };
        unsafe {
            let _ = reset(self.device, 1, &s.fence);
            let _ = begin(cmd, &bi);
            cmd_barrier(cmd, 0x1000, 0x1000, 0, 0, std::ptr::null(), 0, std::ptr::null(), 2, [b(color, src_opt, src_image, 0x100, 0x800), b(0, dst_opt, swap_image, 0, 0x400)].as_ptr());
            let blit = VkImageBlit {
                src_subresource: VkImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                src_offsets: [[0, 0, 0], [src_w as i32, src_h as i32, 1]],
                dst_subresource: VkImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                dst_offsets: [[0, 0, 0], [sw as i32, sh as i32, 1]],
            };
            cmd_blit(cmd, src_image, src_opt, swap_image, dst_opt, 1, &blit, 1);
            cmd_barrier(cmd, 0x1000, 0x1000, 0, 0, std::ptr::null(), 0, std::ptr::null(), 2, [b(src_opt, color, src_image, 0x800, 0x100), b(dst_opt, present, swap_image, 0x400, 0)].as_ptr());
            let _ = end(cmd);
        }
        let si = super::VkSubmitInfo {
            s_type: 4, p_next: std::ptr::null(), wait_sem_count: 1, wait_sems: &s.acquire_sem,
            wait_dst_stage_mask: &super::VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
            command_buffer_count: 1, command_buffers: &cmd, signal_sem_count: 1, signal_sems: &s.present_sem,
        };
        if unsafe { submit(self.queue, 1, &si, s.fence) } != 0 { return false; }
        let _ = unsafe { wait(self.device, 1, &s.fence, 1, u64::MAX) };
        let pi = VkPresentInfoKHR {
            s_type: VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, p_next: std::ptr::null(),
            wait_semaphore_count: 1, p_wait_semaphores: &s.present_sem,
            swapchain_count: 1, p_swapchains: &s.swapchain, p_image_indices: &image_idx, p_results: std::ptr::null_mut(),
        };
        let pr = unsafe { queue_present(self.queue, &pi) };
        drop(lock);
        if pr != 0 && pr != VK_SUBOPTIMAL_KHR { tracing::warn!(rc = pr, "vkQueuePresentKHR failed"); return false; }
        true
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}
