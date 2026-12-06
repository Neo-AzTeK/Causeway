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

/// A present's acquire or fence wait, which the driver would hold forever
/// (`frame-loop-stall`: the frame loop hangs behind it). Without
/// `VICTORY_BOUND_PRESENT_WAITS` the wait is exactly as asked (a `timeout`
/// of `u64::MAX`, the old behaviour); with it, a wait that keeps timing out
/// is retried `10` times `per_try` apart, logging the first, and its
/// [`VK_TIMEOUT`] result is returned so the caller can fail the frame
/// instead of hanging it.
///
/// A caller that drops its frame on `VK_TIMEOUT` after its submit leaves
/// two wedged-state hazards behind, accepted while the queue is wedged
/// anyway (the frame loop is meant to go on; the switch is off by default
/// and no run has fired it yet): `present_sem` stays signaled with no
/// present to consume it — the next submit signals it again, which Vulkan
/// calls invalid — and the next present resets `s.fence` and re-begins the
/// command buffer of a submission that may still be pending. Both are
/// listed in `docs/TODO/frame-loop-stall.md`.
fn bounded_wait(mut call: impl FnMut(u64) -> i32, per_try: u64) -> i32 {
    if !crate::switch::on("VICTORY_BOUND_PRESENT_WAITS") {
        return call(u64::MAX);
    }
    let mut rc = 0;
    for try_ in 0..10 {
        rc = call(per_try);
        if rc != super::VK_TIMEOUT {
            return rc;
        }
        if try_ == 0 {
            tracing::warn!(per_try_ms = per_try / 1_000_000, "a present wait timed out; retrying");
        }
    }
    tracing::warn!("a present wait kept timing out; the frame is dropped instead of hanging");
    rc
}

/// One bounded wait step: 200 ms.
const WAIT_TRY: u64 = 200 * 1_000_000;

impl super::VkContext {
    /// Locks the queue and the swapchain, creating or recreating the
    /// swapchain for `hwnd` when needed, and returns the guards with the
    /// swapchain state. `src_w`/`src_h` size the swapchain when the surface
    /// does not report an extent.
    fn swapchain_ready(
        &self,
        hwnd: *mut c_void,
        src_w: u32,
        src_h: u32,
    ) -> Option<(
        crate::vklock::NativeGuard<'_, ()>,
        crate::vklock::NativeGuard<'_, Option<super::SwapchainState>>,
    )> {
        let vk = &self.vk;
        let gi = vk.get_instance_proc_addr;
        let gd = vk.get_device_proc_addr;
        let create_win32: FnCreateWin32 = unsafe { std::mem::transmute(gi(self.instance, c"vkCreateWin32SurfaceKHR".as_ptr())) };
        let destroy_surface: FnDestroySurface = unsafe { std::mem::transmute(gi(self.instance, c"vkDestroySurfaceKHR".as_ptr())) };
        let get_caps: FnGetCaps = unsafe { std::mem::transmute(gi(self.instance, c"vkGetPhysicalDeviceSurfaceCapabilitiesKHR".as_ptr())) };
        let get_formats: FnGetFormats = unsafe { std::mem::transmute(gi(self.instance, c"vkGetPhysicalDeviceSurfaceFormatsKHR".as_ptr())) };
        let create_swap: FnCreateSwap = unsafe { std::mem::transmute(gd(self.device, c"vkCreateSwapchainKHR".as_ptr())) };
        let destroy_swap: FnDestroySwap = unsafe { std::mem::transmute(gd(self.device, c"vkDestroySwapchainKHR".as_ptr())) };
        let get_swap_imgs: FnGetSwapImgs = unsafe { std::mem::transmute(gd(self.device, c"vkGetSwapchainImagesKHR".as_ptr())) };
        let create_sem: FnCreateSem = unsafe { std::mem::transmute(gd(self.device, c"vkCreateSemaphore".as_ptr())) };
        let lock = self.queue_lock.lock();

        let mut sc = self.swapchain.lock();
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
                for view in old.views {
                    self.destroy_image_view(view);
                }
            }
            let mut ci = VkWin32SurfaceCreateInfoKHR {
                s_type: VK_STRUCTURE_TYPE_WIN32_SURFACE_CREATE_INFO_KHR,
                p_next: std::ptr::null(), flags: 0,
                hinstance: unsafe { GetModuleHandleW(std::ptr::null()) },
                hwnd,
            };
            let mut surface = 0u64;
            let rc = unsafe { create_win32(self.instance, &mut ci, std::ptr::null(), &mut surface) };
            if rc != 0 { tracing::warn!(rc, "vkCreateWin32SurfaceKHR failed"); return None; }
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
            // The 8-bit format the surface offers, preferring B8G8R8A8 (44)
            // over R8G8B8A8 (37). VICTORY_VK_SRGB_SWAPCHAIN takes its sRGB
            // sibling (50 for 44, 43 for 37) when the surface offers it: the
            // composite's store then re-encodes the linear values the planes
            // hold (the fmt43 video is decoded to linear by the sample and by
            // the compose blit), which is what the console's scanout does with
            // an 8-bit plane. Off by default until a run shows the picture
            // right (docs/TODO/vk-intro-present.md).
            let unorm = fmts.iter().find(|f| f.format == 44 || f.format == 37).map(|f| f.format).unwrap_or(44);
            let fmt = if crate::switch::on("VICTORY_VK_SRGB_SWAPCHAIN") {
                let sibling = match unorm { 44 => 50, 37 => 43, _ => 0 };
                if sibling != 0 && fmts.iter().any(|f| f.format == sibling) {
                    sibling
                } else {
                    tracing::warn!(unorm, sibling, "no sRGB sibling offered for the swapchain format; using the UNORM one");
                    unorm
                }
            } else {
                unorm
            };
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
            if rc != 0 { tracing::warn!(rc, "vkCreateSwapchainKHR failed"); unsafe { destroy_surface(self.instance, surface, std::ptr::null()) }; return None; }
            let mut nimg = 0u32;
            unsafe { get_swap_imgs(self.device, swapchain, &mut nimg, std::ptr::null_mut()) };
            let mut images = vec![0u64; nimg as usize];
            unsafe { get_swap_imgs(self.device, swapchain, &mut nimg, images.as_mut_ptr()) };
            // One view per swapchain image, kept for the swapchain's life
            // (destroyed only with it): no view is made or destroyed per
            // present, and a wedged submission still finds its view alive.
            let views: Vec<u64> = images
                .iter()
                .map(|&img| self.create_image_view_2d(img, fmt).unwrap_or(0))
                .collect();
            if views.iter().any(|&v| v == 0) {
                tracing::warn!(count = views.iter().filter(|&&v| v == 0).count(), "native Vulkan swapchain: some image views failed");
            }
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
            *sc = Some(super::SwapchainState { surface, swapchain, width: w, height: h, format: fmt, images, views, acquire_sem: a, present_sem: p, fence, hwnd });
        }
        if sc.as_ref().is_none() { return None; }
        Some((lock, sc))
    }

    pub fn present_render_target(&self, hwnd: *mut c_void, rt_key: usize) -> bool {
        if hwnd.is_null() { return false; }
        let (src_image, _, _, _, src_w, src_h) = {
            let rts = self.render_targets.lock();
            match rts.get(&rt_key) { Some(&t) => t, None => return false }
        };
        let vk = &self.vk;
        // Flush any pending graphics/compute batch so the present command does
        // not race the reusable command buffer (fixes the GPUVM fault trigger).
        let _ = self.flush_graphics_batch();
        let _ = self.flush_compute_batch(None);
        let hwnd = if hwnd.is_null() {
            let h = crate::host::TITLE_HWND.load(std::sync::atomic::Ordering::Relaxed);
            if h == 0 { return false; }
            h as *mut c_void
        } else { hwnd };
        // The queue lock comes from `swapchain_ready` and would be held across
        // the acquire and fence waits below — waits that can spin for seconds
        // behind a slow submission. `flush_graphics_batch` and the one-shot
        // submits need that lock to submit, so a present parking on it wedges
        // every draw (af-2..af-5's stall): it is dropped here and taken only
        // around this present's own submit.
        let (_, mut sc) = match self.swapchain_ready(hwnd, src_w, src_h) {
            Some(x) => x,
            None => return false,
        };
        let s = sc.as_ref().unwrap();
        let gd = vk.get_device_proc_addr;
        let acquire: FnAcquire = unsafe { std::mem::transmute(gd(self.device, c"vkAcquireNextImageKHR".as_ptr())) };
        let queue_present: FnQueuePresent = unsafe { std::mem::transmute(gd(self.device, c"vkQueuePresentKHR".as_ptr())) };
        let cmd_blit: FnCmdBlit = unsafe { std::mem::transmute(gd(self.device, c"vkCmdBlitImage".as_ptr())) };
        let cmd_barrier = vk.cmd_pipeline_barrier;
        let submit = vk.queue_submit;
        let mut image_idx = 0u32;
        let ar = bounded_wait(
            // SAFETY: a plain acquire: the swapchain, semaphore and out
            // pointer are live; only the timeout varies.
            |timeout| unsafe { acquire(self.device, s.swapchain, timeout, s.acquire_sem, std::ptr::null_mut(), &mut image_idx) },
            WAIT_TRY,
        );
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
        let cmd_guard = self.reusable_cmd.lock();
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
        // SAFETY: a closed command buffer; the swapchain's semaphore and
        // fence are ours. The queue lock is held only across the submit.
        {
            let _ql = self.queue_lock.lock();
            if unsafe { submit(self.queue, 1, &si, s.fence) } != 0 {
                tracing::warn!("the present's submit failed; its acquired image is lost");
                return false;
            }
        }
        // A fence that never signals must not hang the frame loop either —
        // but dropping the frame here would leak the acquired FIFO image, and
        // after image_count leaks no image is ever free again (af-2..af-5's
        // stall: the acquire then times out forever while the present holds
        // its locks). So the image goes back: the present waits the composite
        // submission's semaphore, and whatever the wedged frame left in the
        // image shows late instead of starving the swapchain.
        // SAFETY: a plain fence wait; only the timeout varies.
        if bounded_wait(|timeout| unsafe { wait(self.device, 1, &s.fence, 1, timeout) }, WAIT_TRY) == super::VK_TIMEOUT {
            tracing::warn!("the present's fence timed out; presenting anyway so the acquired image returns");
        }
        let pi = VkPresentInfoKHR {
            s_type: VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, p_next: std::ptr::null(),
            wait_semaphore_count: 1, p_wait_semaphores: &s.present_sem,
            swapchain_count: 1, p_swapchains: &s.swapchain, p_image_indices: &image_idx, p_results: std::ptr::null_mut(),
        };
        let pr = unsafe { queue_present(self.queue, &pi) };
        if pr != 0 && pr != VK_SUBOPTIMAL_KHR { tracing::warn!(rc = pr, "vkQueuePresentKHR failed"); return false; }
        true
    }

    /// Presents several render targets as one image, bottom plane first:
    /// each plane is drawn fullscreen over the acquired swapchain image, the
    /// bottom one opaque and the planes above it alpha-blended, mirroring the
    /// host's `planes` blend pass on D3D12. `keys` are the shown planes'
    /// resources, bottom first; those without a native render target are
    /// skipped.
    pub fn present_render_targets(&self, hwnd: *mut c_void, keys: &[usize]) -> bool {
        if hwnd.is_null() || keys.is_empty() { return false; }
        // The planes' images and views, bottom first.
        let planes: Vec<(u64, u64)> = {
            let rts = self.render_targets.lock();
            keys.iter()
                .filter_map(|&k| rts.get(&k).map(|&(img, _, view, _, _, _)| (img, view)))
                .collect()
        };
        if planes.is_empty() { return false; }
        let vk = &self.vk;
        let _ = self.flush_graphics_batch();
        let _ = self.flush_compute_batch(None);
        let hwnd = if hwnd.is_null() {
            let h = crate::host::TITLE_HWND.load(std::sync::atomic::Ordering::Relaxed);
            if h == 0 { return false; }
            h as *mut c_void
        } else { hwnd };
        // As the single-plane present: the queue lock is not held across the
        // acquire and fence waits (a present parking on it wedges every
        // draw's flush), only around this present's own submit.
        let (_, mut sc) = match self.swapchain_ready(hwnd, 3840, 2160) {
            Some(x) => x,
            None => return false,
        };
        let s = sc.as_ref().unwrap();
        // Fullscreen-blit pipelines for the swapchain's format, compiled once:
        // one opaque for the bottom plane, one alpha-blending for the rest.
        struct BlitPso { fmt: u32, layout: u64, opaque: u64, blend: u64 }
        // A critical-section lock like the context's (`VICTORY_LOCKS=cs`):
        // the present thread parks here when a wakeup is lost, and a static
        // cannot take `NativeMutex::new`, so it goes through a `OnceLock`.
        static BLIT_PSO: std::sync::OnceLock<crate::vklock::NativeMutex<Option<BlitPso>>> =
            std::sync::OnceLock::new();
        static BLIT_VERT: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
        static BLIT_FRAG: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
        let (vs, ps) = (
            BLIT_VERT.get_or_init(build_blit_vert),
            BLIT_FRAG.get_or_init(build_blit_frag),
        );
        let (layout, pso_opaque, pso_blend) = {
            let mut g = BLIT_PSO.get_or_init(|| crate::vklock::NativeMutex::new(None)).lock();
            if g.as_ref().is_none_or(|b| b.fmt != s.format) {
                let opaque = self.compile_graphics_pipeline_full_ex(
                    vs, ps, 0, s.format, 0, 0, 0, 3, &[], &[],
                    0, 0, 0, 6, 7, 0, 1, 7, 0, 0xf,
                );
                let blend = self.compile_graphics_pipeline_full_ex(
                    vs, ps, 0, s.format, 0, 0, 0, 3, &[], &[],
                    1, 0, 0, 6, 7, 0, 1, 7, 0, 0xf,
                );
                match (opaque, blend) {
                    (Some((l, po)), Some((_, pb))) => {
                        *g = Some(BlitPso { fmt: s.format, layout: l, opaque: po, blend: pb });
                    }
                    _ => {
                        tracing::warn!("native Vulkan present: blit pipeline failed");
                        return false;
                    }
                }
            }
            let b = g.as_ref().unwrap();
            (b.layout, b.opaque, b.blend)
        };
        let gd = vk.get_device_proc_addr;
        let acquire: FnAcquire = unsafe { std::mem::transmute(gd(self.device, c"vkAcquireNextImageKHR".as_ptr())) };
        let queue_present: FnQueuePresent = unsafe { std::mem::transmute(gd(self.device, c"vkQueuePresentKHR".as_ptr())) };
        let cmd_barrier = vk.cmd_pipeline_barrier;
        let submit = vk.queue_submit;
        let mut image_idx = 0u32;
        let ar = bounded_wait(
            // SAFETY: a plain acquire: the swapchain, semaphore and out
            // pointer are live; only the timeout varies.
            |timeout| unsafe { acquire(self.device, s.swapchain, timeout, s.acquire_sem, std::ptr::null_mut(), &mut image_idx) },
            WAIT_TRY,
        );
        if ar != 0 && ar != VK_SUBOPTIMAL_KHR { tracing::warn!(rc = ar, "vkAcquireNextImageKHR failed"); return false; }
        let swap_image = s.images[image_idx as usize];
        let (sw, sh) = (s.width, s.height);
        let color = super::VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
        let shader_read = super::VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
        let present = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR;
        let range = super::VkImageSubresourceRange { aspect_mask: 1, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
        let b = |old: u32, new: u32, img: u64, src_a: u32, dst_a: u32| super::VkImageMemoryBarrier {
            s_type: 45, p_next: std::ptr::null(), src_access_mask: src_a, dst_access_mask: dst_a,
            old_layout: old, new_layout: new, src_queue_family_index: u32::MAX, dst_queue_family_index: u32::MAX,
            image: img, subresource_range: range,
        };
        // The view kept for this swapchain image since creation; `0` marks a
        // view that failed to make (warned then), so the frame is dropped.
        let Some(&swap_view) = s.views.get(image_idx as usize).filter(|&&v| v != 0) else {
            tracing::warn!(image_idx, "native Vulkan present: no view for the swapchain image");
            return false;
        };
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        let bi = super::VkCommandBufferBeginInfo {
            s_type: 42, p_next: std::ptr::null(), flags: 1, inheritance_info: std::ptr::null(),
        };
        unsafe {
            let _ = (vk.reset_fences)(self.device, 1, &s.fence);
            let _ = (vk.begin_cmd_buf)(cmd, &bi);
            // The swapchain image to color attachment, the planes to shader read.
            let mut pre: Vec<super::VkImageMemoryBarrier> = Vec::with_capacity(planes.len() + 1);
            pre.push(b(0, color, swap_image, 0, 0x100));
            for &(img, _) in &planes {
                pre.push(b(color, shader_read, img, 0x100, 0x20));
            }
            cmd_barrier(cmd, 0x1000, 0x1000, 0, 0, std::ptr::null(), 0, std::ptr::null(), pre.len() as u32, pre.as_ptr());
            let att = super::VkRenderingAttachmentInfo {
                s_type: 1_000_044_001, p_next: std::ptr::null(),
                image_view: swap_view, image_layout: color,
                resolve_mode: 0, resolve_image_view: 0, resolve_image_layout: 0,
                load_op: 1, store_op: 0, clear_value: [0.0, 0.0, 0.0, 1.0],
            };
            let ri = super::VkRenderingInfo {
                s_type: 1_000_044_000, p_next: std::ptr::null(), flags: 0,
                render_area: super::VkRect2D { offset: [0, 0], extent: [sw, sh] },
                layer_count: 1, view_mask: 0,
                color_attachment_count: 1, color_attachments: &att,
                depth_attachment: std::ptr::null(), stencil_attachment: std::ptr::null(),
            };
            (vk.cmd_begin_rendering)(cmd, &ri);
            // A positive-height viewport samples each plane 1:1, like the
            // vkCmdBlitImage the single-plane present uses.
            let vp = super::VkViewport { x: 0.0, y: 0.0, width: sw as f32, height: sh as f32, min_depth: 0.0, max_depth: 1.0 };
            let sciss = super::VkRect2D { offset: [0, 0], extent: [sw, sh] };
            (vk.cmd_set_viewport)(cmd, 0, 1, &vp);
            (vk.cmd_set_scissor)(cmd, 0, 1, &sciss);
            for (i, &(_, view)) in planes.iter().enumerate() {
                let pso = if i == 0 { pso_opaque } else { pso_blend };
                (vk.cmd_bind_pipeline)(cmd, super::VK_PIPELINE_BIND_POINT_GRAPHICS, pso);
                let set = self.alloc_current_desc_set();
                self.update_descriptor_set_image(0, 2, view, 0, shader_read);
                self.update_descriptor_set_image(
                    super::GRAPHICS_MAX_SAMPLED_IMAGES, 0, 0, self.default_sampler(), 0,
                );
                (vk.cmd_bind_descriptor_sets)(cmd, super::VK_PIPELINE_BIND_POINT_GRAPHICS, layout, 0, 1, &set, 0, std::ptr::null());
                (vk.cmd_draw)(cmd, 3, 1, 0, 0);
            }
            (vk.cmd_end_rendering)(cmd);
            let mut post: Vec<super::VkImageMemoryBarrier> = Vec::with_capacity(planes.len() + 1);
            for &(img, _) in &planes {
                post.push(b(shader_read, color, img, 0x20, 0x100));
            }
            post.push(b(color, present, swap_image, 0x100, 0));
            cmd_barrier(cmd, 0x1000, 0x1000, 0, 0, std::ptr::null(), 0, std::ptr::null(), post.len() as u32, post.as_ptr());
            let _ = (vk.end_cmd_buf)(cmd);
        }
        drop(cmd_guard);
        let si = super::VkSubmitInfo {
            s_type: 4, p_next: std::ptr::null(), wait_sem_count: 1, wait_sems: &s.acquire_sem,
            wait_dst_stage_mask: &super::VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
            command_buffer_count: 1, command_buffers: &cmd, signal_sem_count: 1, signal_sems: &s.present_sem,
        };
        // SAFETY: a closed command buffer; the swapchain's semaphore and
        // fence are ours. The queue lock is held only across the submit.
        {
            let _ql = self.queue_lock.lock();
            if unsafe { submit(self.queue, 1, &si, s.fence) } != 0 {
                tracing::warn!("the present's submit failed; its acquired image is lost");
                return false;
            }
        }
        // As above: a fence that times out must not drop the frame — the
        // acquired FIFO image would be leaked, and after image_count leaks
        // the acquire starves forever (af-2..af-5's stall). The present goes
        // through and waits the composite submission's semaphore; the views
        // live with the swapchain, so a late frame leaves nothing to clean up
        // under a running submission.
        // SAFETY: a plain fence wait; only the timeout varies.
        if bounded_wait(|timeout| unsafe { (vk.wait_for_fences)(self.device, 1, &s.fence, 1, timeout) }, WAIT_TRY) == super::VK_TIMEOUT {
            tracing::warn!("the present's fence timed out; presenting anyway so the acquired image returns");
        }
        let pi = VkPresentInfoKHR {
            s_type: VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, p_next: std::ptr::null(),
            wait_semaphore_count: 1, p_wait_semaphores: &s.present_sem,
            swapchain_count: 1, p_swapchains: &s.swapchain, p_image_indices: &image_idx, p_results: std::ptr::null_mut(),
        };
        let pr = unsafe { queue_present(self.queue, &pi) };
        if pr != 0 && pr != VK_SUBOPTIMAL_KHR { tracing::warn!(rc = pr, "vkQueuePresentKHR failed"); return false; }
        true
    }

}

/// A minimal SPIR-V assembler: writes the module header, appends one
/// instruction per `inst` call, and pads literal strings. It assembles our
/// own fullscreen-blit present shaders in code, so no shader blob is stored
/// in the repository (asset policy, docs/assets.md).
struct Asm {
    words: Vec<u32>,
}

impl Asm {
    /// Starts a module with the given `bound` (the highest result id + 1).
    fn new(bound: u32) -> Self {
        // Magic, version 1.5, generator 0, bound, schema 0.
        Asm { words: vec![0x0723_0203, 0x0001_0500, 0, bound, 0] }
    }

    /// Appends the instruction `opcode` with `operands`.
    fn inst(&mut self, opcode: u16, operands: &[u32]) {
        self.words.push(((operands.len() as u32 + 1) << 16) | u32::from(opcode));
        self.words.extend_from_slice(operands);
    }

    /// The words of the NUL-terminated literal string `s`, padded to 4 bytes.
    fn strs(&self, s: &str) -> Vec<u32> {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        while b.len() % 4 != 0 {
            b.push(0);
        }
        b.chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    fn finish(self) -> Vec<u32> {
        self.words
    }
}

/// Assembles the SPIR-V module of our fullscreen-blit blit_vert shader,
/// instruction by instruction, in code (no embedded shader blob).
fn build_blit_vert() -> Vec<u32> {
    let mut a = Asm::new(50);
    a.inst(17, &[1]);
    a.inst(11, &[&[1u32][..], &a.strs("GLSL.std.450")[..], &[][..]].concat());
    a.inst(14, &[0, 1]);
    a.inst(15, &[&[0, 4u32][..], &a.strs("main")[..], &[21, 32, 43u32][..]].concat());
    a.inst(71, &[21, 11, 42]);
    a.inst(71, &[24, 24]);
    a.inst(71, &[30, 2]);
    a.inst(72, &[30, 0, 11, 0]);
    a.inst(72, &[30, 1, 11, 1]);
    a.inst(72, &[30, 2, 11, 3]);
    a.inst(72, &[30, 3, 11, 4]);
    a.inst(71, &[43, 30, 0]);
    a.inst(19, &[2]);
    a.inst(33, &[3, 2]);
    a.inst(22, &[6, 32]);
    a.inst(23, &[7, 6, 2]);
    a.inst(32, &[8, 7, 7]);
    a.inst(21, &[10, 32, 0]);
    a.inst(43, &[10, 11, 3]);
    a.inst(28, &[12, 7, 11]);
    a.inst(43, &[6, 13, 3212836864]);
    a.inst(44, &[7, 14, 13, 13]);
    a.inst(43, &[6, 15, 1077936128]);
    a.inst(44, &[7, 16, 15, 13]);
    a.inst(44, &[7, 17, 13, 15]);
    a.inst(44, &[12, 18, 14, 16, 17]);
    a.inst(21, &[19, 32, 1]);
    a.inst(32, &[20, 1, 19]);
    a.inst(59, &[20, 21, 1]);
    a.inst(32, &[23, 7, 12]);
    a.inst(23, &[27, 6, 4]);
    a.inst(43, &[10, 28, 1]);
    a.inst(28, &[29, 6, 28]);
    a.inst(30, &[30, 27, 6, 29, 29]);
    a.inst(32, &[31, 3, 30]);
    a.inst(59, &[31, 32, 3]);
    a.inst(43, &[19, 33, 0]);
    a.inst(43, &[6, 35, 0]);
    a.inst(43, &[6, 36, 1065353216]);
    a.inst(32, &[40, 3, 27]);
    a.inst(32, &[42, 3, 7]);
    a.inst(59, &[42, 43, 3]);
    a.inst(43, &[6, 45, 1056964608]);
    a.inst(44, &[7, 49, 45, 45]);
    a.inst(54, &[2, 4, 0, 3]);
    a.inst(248, &[5]);
    a.inst(59, &[23, 24, 7, 18]);
    a.inst(61, &[19, 22, 21]);
    a.inst(65, &[8, 25, 24, 22]);
    a.inst(61, &[7, 26, 25]);
    a.inst(81, &[6, 37, 26, 0]);
    a.inst(81, &[6, 38, 26, 1]);
    a.inst(80, &[27, 39, 37, 38, 35, 36]);
    a.inst(65, &[40, 41, 32, 33]);
    a.inst(62, &[41, 39]);
    a.inst(142, &[7, 46, 26, 45]);
    a.inst(129, &[7, 48, 46, 49]);
    a.inst(62, &[43, 48]);
    a.inst(253, &[]);
    a.inst(56, &[]);
    a.finish()
}

/// Assembles the SPIR-V module of our fullscreen-blit blit_frag shader,
/// instruction by instruction, in code (no embedded shader blob).
fn build_blit_frag() -> Vec<u32> {
    let mut a = Asm::new(25);
    a.inst(17, &[1]);
    a.inst(11, &[&[1u32][..], &a.strs("GLSL.std.450")[..], &[][..]].concat());
    a.inst(14, &[0, 1]);
    a.inst(15, &[&[4, 4u32][..], &a.strs("main")[..], &[9, 12, 16, 22u32][..]].concat());
    a.inst(16, &[4, 7]);
    a.inst(71, &[9, 30, 0]);
    a.inst(71, &[12, 33, 0]);
    a.inst(71, &[12, 34, 0]);
    a.inst(71, &[16, 33, 16]);
    a.inst(71, &[16, 34, 0]);
    a.inst(71, &[22, 30, 0]);
    a.inst(19, &[2]);
    a.inst(33, &[3, 2]);
    a.inst(22, &[6, 32]);
    a.inst(23, &[7, 6, 4]);
    a.inst(32, &[8, 3, 7]);
    a.inst(59, &[8, 9, 3]);
    a.inst(25, &[10, 6, 1, 0, 0, 0, 1, 0]);
    a.inst(32, &[11, 0, 10]);
    a.inst(59, &[11, 12, 0]);
    a.inst(26, &[14]);
    a.inst(32, &[15, 0, 14]);
    a.inst(59, &[15, 16, 0]);
    a.inst(27, &[18, 10]);
    a.inst(23, &[20, 6, 2]);
    a.inst(32, &[21, 1, 20]);
    a.inst(59, &[21, 22, 1]);
    a.inst(54, &[2, 4, 0, 3]);
    a.inst(248, &[5]);
    a.inst(61, &[10, 13, 12]);
    a.inst(61, &[14, 17, 16]);
    a.inst(86, &[18, 19, 13, 17]);
    a.inst(61, &[20, 23, 22]);
    a.inst(87, &[7, 24, 19, 23]);
    a.inst(62, &[9, 24]);
    a.inst(253, &[]);
    a.inst(56, &[]);
    a.finish()
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}
