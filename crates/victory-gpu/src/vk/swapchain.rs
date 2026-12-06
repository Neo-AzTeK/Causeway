//! Native Vulkan swapchain: composes the shown planes (native render
//! targets) into a Win32 swapchain image and presents it.

use std::os::raw::c_void;

use super::pso::{Blend, GraphicsPipelineDesc};
use super::submit::{ALL_STAGES, cmd_image_barriers, image_barrier};
use super::*;

/// Native swapchain state, made for one window.
pub(super) struct SwapchainState {
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    width: u32,
    height: u32,
    format: vk::Format,
    images: Vec<vk::Image>,
    /// One image view per `images` entry, made at creation and kept for the
    /// swapchain's life: the composite allocates no view per present, and a
    /// wedged submission still finds its view alive (none is ever destroyed
    /// under it).
    views: Vec<vk::ImageView>,
    acquire_sem: vk::Semaphore,
    present_sem: vk::Semaphore,
    hwnd: *mut c_void,
}

/// A present's acquire or fence wait, which the driver would hold forever
/// (`frame-loop-stall`: the frame loop hangs behind it). Without
/// `VICTORY_BOUND_PRESENT_WAITS` the wait is exactly as asked (a `timeout`
/// of `u64::MAX`, the old behaviour); with it, a wait that keeps timing out
/// is retried `10` times `per_try` apart, logging the first, and its
/// `TIMEOUT` result is returned so the caller can fail the frame instead of
/// hanging it.
///
/// A caller that goes on after a timed-out fence leaves one wedged-state
/// hazard behind, accepted while the queue is wedged anyway (the switch is
/// off by default and no run has fired it yet): `present_sem` stays
/// signaled with no present to consume it, and the next submit signals it
/// again, which Vulkan calls invalid. Listed in
/// `docs/TODO/frame-loop-stall.md`. (The other one it listed, re-recording a
/// command buffer that may still be pending, is gone: the present submits on
/// `oneshot_fence`, which the next one-shot waits for.)
fn bounded_wait<T>(mut call: impl FnMut(u64) -> Result<T, vk::Result>, per_try: u64) -> Result<T, vk::Result> {
    if !crate::switch::on("VICTORY_BOUND_PRESENT_WAITS") {
        return call(u64::MAX);
    }
    for try_ in 0..10 {
        match call(per_try) {
            Err(vk::Result::TIMEOUT | vk::Result::NOT_READY) => {}
            done => return done,
        }
        if try_ == 0 {
            tracing::warn!(per_try_ms = per_try / 1_000_000, "a present wait timed out; retrying");
        }
    }
    tracing::warn!("a present wait kept timing out; the frame is dropped instead of hanging");
    Err(vk::Result::TIMEOUT)
}

/// One bounded wait step: 200 ms.
const WAIT_TRY: u64 = 200 * 1_000_000;

/// The pipeline-cache keys of the composite's two shaders.
const BLIT_VS_KEY: [u8; 32] = *b"victory/present/blit.vert\0\0\0\0\0\0\0";
const BLIT_PS_KEY: [u8; 32] = *b"victory/present/blit.frag\0\0\0\0\0\0\0";

impl VkContext {
    fn destroy_swapchain_state(&self, s: SwapchainState) {
        // SAFETY: every handle is this context's; callers drain the queue
        // first, so no submission or present uses them.
        unsafe {
            for view in s.views {
                self.device.destroy_image_view(view, None);
            }
            self.swapchain_fn.destroy_swapchain(s.swapchain, None);
            self.surface_fn.destroy_surface(s.surface, None);
            self.device.destroy_semaphore(s.acquire_sem, None);
            self.device.destroy_semaphore(s.present_sem, None);
        }
    }

    /// Destroys the swapchain, if any, after draining the queue.
    pub(super) fn destroy_swapchain(&self) {
        let mut sc = self.swapchain.lock();
        if let Some(old) = sc.take() {
            let _ql = self.queue_lock.lock();
            // SAFETY: the queue is used under `queue_lock`.
            let _ = unsafe { self.device.queue_wait_idle(self.queue) };
            self.destroy_swapchain_state(old);
        }
    }

    /// A swapchain for `hwnd`, its extent the surface's or `src_w`x`src_h`
    /// when the surface reports none.
    fn create_swapchain(&self, hwnd: *mut c_void, src_w: u32, src_h: u32) -> Option<SwapchainState> {
        // SAFETY: plain module lookup of the running executable.
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let ci = vk::Win32SurfaceCreateInfoKHR::default()
            .hinstance(hinstance as vk::HINSTANCE)
            .hwnd(hwnd as vk::HWND);
        // SAFETY: `hwnd` is the title's live window.
        let surface = match unsafe { self.win32_surface_fn.create_win32_surface(&ci, None) } {
            Ok(s) => s,
            Err(rc) => {
                tracing::warn!(?rc, "vkCreateWin32SurfaceKHR failed");
                return None;
            }
        };
        let made = self.swapchain_on(surface, hwnd, src_w, src_h);
        if made.is_none() {
            // SAFETY: nothing else uses the surface.
            unsafe { self.surface_fn.destroy_surface(surface, None) };
        }
        made
    }

    fn swapchain_on(&self, surface: vk::SurfaceKHR, hwnd: *mut c_void, src_w: u32, src_h: u32) -> Option<SwapchainState> {
        let (pd, sf) = (self.phys_dev, &self.surface_fn);
        // SAFETY: `surface` was made on this instance; `pd` is its device.
        let (caps, fmts, modes) = unsafe {
            (
                sf.get_physical_device_surface_capabilities(pd, surface).ok()?,
                sf.get_physical_device_surface_formats(pd, surface).ok()?,
                sf.get_physical_device_surface_present_modes(pd, surface).unwrap_or_default(),
            )
        };
        // Guard against 0x0 extents; clamp to [min, max].
        let cur = caps.current_extent;
        let (w, h) = if cur.width != u32::MAX && cur.width != 0 && cur.height != 0 {
            (cur.width, cur.height)
        } else {
            (src_w, src_h)
        };
        let w = w.clamp(caps.min_image_extent.width.max(1), caps.max_image_extent.width.max(1));
        let h = h.clamp(caps.min_image_extent.height.max(1), caps.max_image_extent.height.max(1));
        // The 8-bit format the surface offers, preferring B8G8R8A8 over
        // R8G8B8A8. VICTORY_VK_SRGB_SWAPCHAIN takes its sRGB sibling when the
        // surface offers it: the composite's store then re-encodes the linear
        // values the planes hold (the fmt43 video is decoded to linear by the
        // sample and by the compose blit), which is what the console's
        // scanout does with an 8-bit plane. Off by default until a run shows
        // the picture right (docs/TODO/vk-intro-present.md).
        use vk::Format as F;
        let offered = |f: F| fmts.iter().any(|s| s.format == f);
        let unorm = [F::B8G8R8A8_UNORM, F::R8G8B8A8_UNORM].into_iter().find(|&f| offered(f)).unwrap_or(F::B8G8R8A8_UNORM);
        let format = if crate::switch::on("VICTORY_VK_SRGB_SWAPCHAIN") {
            let sibling = if unorm == F::B8G8R8A8_UNORM { F::B8G8R8A8_SRGB } else { F::R8G8B8A8_SRGB };
            if offered(sibling) {
                sibling
            } else {
                tracing::warn!(unorm = unorm.as_raw(), sibling = sibling.as_raw(), "no sRGB sibling offered for the swapchain format; using the UNORM one");
                unorm
            }
        } else {
            unorm
        };
        let present_mode = [vk::PresentModeKHR::MAILBOX, vk::PresentModeKHR::IMMEDIATE]
            .into_iter()
            .find(|m| modes.contains(m))
            .unwrap_or(vk::PresentModeKHR::FIFO);
        let sci = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count(caps.min_image_count.max(1))
            .image_format(format)
            .image_color_space(vk::ColorSpaceKHR::SRGB_NONLINEAR)
            .image_extent(vk::Extent2D { width: w, height: h })
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(present_mode)
            .clipped(true);
        // SAFETY: `surface` is live and supported by the queue family.
        let swapchain = match unsafe { self.swapchain_fn.create_swapchain(&sci, None) } {
            Ok(s) => s,
            Err(rc) => {
                tracing::warn!(?rc, "vkCreateSwapchainKHR failed");
                return None;
            }
        };
        // SAFETY: `swapchain` was just made on this device.
        let images = unsafe { self.swapchain_fn.get_swapchain_images(swapchain) }.unwrap_or_default();
        // One view per swapchain image, kept for the swapchain's life
        // (destroyed only with it): no view is made or destroyed per
        // present, and a wedged submission still finds its view alive.
        let views: Vec<vk::ImageView> =
            images.iter().map(|&img| self.create_image_view_2d(img, format).unwrap_or_default()).collect();
        let failed = views.iter().filter(|v| **v == vk::ImageView::null()).count();
        if failed != 0 {
            tracing::warn!(count = failed, "native Vulkan swapchain: some image views failed");
        }
        let sem = || {
            // SAFETY: a plain semaphore on a live device.
            unsafe { self.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }.unwrap_or_default()
        };
        let (acquire_sem, present_sem) = (sem(), sem());
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(format = format.as_raw(), w, h, image_count = images.len(), "native Vulkan swapchain created");
        }
        Some(SwapchainState {
            surface,
            swapchain,
            width: w,
            height: h,
            format,
            images,
            views,
            acquire_sem,
            present_sem,
            hwnd,
        })
    }

    /// Locks the swapchain, creating or recreating it for `hwnd` when
    /// needed. The queue is drained (under `queue_lock`) before an old
    /// swapchain goes; the lock is not held past this call: a present
    /// parking on it across its waits wedges every draw (af-2..af-5).
    fn swapchain_ready(
        &self,
        hwnd: *mut c_void,
        src_w: u32,
        src_h: u32,
    ) -> Option<crate::vklock::NativeGuard<'_, Option<SwapchainState>>> {
        let mut sc = self.swapchain.lock();
        if sc.as_ref().is_none_or(|s| s.hwnd != hwnd) {
            if let Some(old) = sc.take() {
                let _ql = self.queue_lock.lock();
                // SAFETY: the queue is used under `queue_lock`.
                let _ = unsafe { self.device.queue_wait_idle(self.queue) };
                self.destroy_swapchain_state(old);
            }
            *sc = Some(self.create_swapchain(hwnd, src_w, src_h)?);
        }
        Some(sc)
    }

    /// The composite's opaque and alpha-blending fullscreen pipelines for
    /// `format`, from the pipeline cache.
    fn blit_pipelines(&self, format: vk::Format) -> Option<[(vk::PipelineLayout, vk::Pipeline); 2]> {
        static BLIT_VERT: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
        static BLIT_FRAG: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
        let (vs, ps) = (BLIT_VERT.get_or_init(build_blit_vert), BLIT_FRAG.get_or_init(build_blit_frag));
        let pipeline = |blend: Blend| {
            let mut desc = GraphicsPipelineDesc::new(format, 0);
            desc.state.blend = blend;
            desc.state.depth_test = false;
            desc.state.depth_write = false;
            self.get_or_compile_graphics_pipeline(BLIT_VS_KEY, BLIT_PS_KEY, vs, ps, &desc)
        };
        Some([pipeline(Blend::OPAQUE)?, pipeline(Blend::ALPHA)?])
    }

    /// Presents several render targets as one image, bottom plane first:
    /// each plane is drawn fullscreen over the acquired swapchain image, the
    /// bottom one opaque and the planes above it alpha-blended, mirroring the
    /// host's `planes` blend pass on D3D12. `keys` are the shown planes'
    /// resources, bottom first; those without a native render target are
    /// skipped.
    pub fn present_render_targets(&self, hwnd: *mut c_void, keys: &[usize]) -> bool {
        if lost() || hwnd.is_null() || keys.is_empty() {
            return false;
        }
        // The planes' images and views, bottom first.
        let planes: Vec<(vk::Image, vk::ImageView)> = {
            let rts = self.render_targets.lock();
            keys.iter().filter_map(|k| rts.get(k).map(|t| (t.0, t.2))).collect()
        };
        if planes.is_empty() {
            return false;
        }
        let _ = self.flush_graphics_batch();
        let _ = self.flush_compute_batch(None);
        let Some(mut sc) = self.swapchain_ready(hwnd, 3840, 2160) else {
            return false;
        };
        let Some(s) = sc.as_ref() else { return false };
        let Some([opaque, blend]) = self.blit_pipelines(s.format) else {
            tracing::warn!("native Vulkan present: blit pipeline failed");
            return false;
        };
        let t = std::time::Instant::now();
        let acquired = bounded_wait(
            // SAFETY: a plain acquire: the swapchain and semaphore are live;
            // only the timeout varies.
            |timeout| unsafe {
                self.swapchain_fn.acquire_next_image(s.swapchain, timeout, s.acquire_sem, vk::Fence::null())
            },
            WAIT_TRY,
        );
        let acquired = check("present acquire", acquired);
        journal::waited("present acquire", t, acquired.is_ok(), Some(0));
        let image_idx = match acquired {
            Ok((i, _suboptimal)) => i,
            Err(rc) => {
                tracing::warn!(?rc, "vkAcquireNextImageKHR failed");
                if rc == vk::Result::ERROR_OUT_OF_DATE_KHR {
                    self.drop_swapchain(&mut sc);
                }
                return false;
            }
        };
        let swap_image = s.images[image_idx as usize];
        let (sw, sh) = (s.width, s.height);
        // The view kept for this swapchain image since creation; a null view
        // failed to make (warned then), so the frame is dropped.
        let Some(&swap_view) = s.views.get(image_idx as usize).filter(|v| **v != vk::ImageView::null()) else {
            tracing::warn!(image_idx, "native Vulkan present: no view for the swapchain image");
            return false;
        };
        let color = vk::ImageAspectFlags::COLOR;
        let att = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
        let read = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        let (cw, sr) = (vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::AccessFlags::SHADER_READ);
        // The swapchain image to color attachment, the planes to shader read;
        // after, the planes back and the swapchain image to present. All at
        // ALL_COMMANDS: the planes are read by fragment shaders and the image
        // is written as an attachment, which a transfer-stage barrier (the
        // old one) does not order.
        let mut pre = vec![image_barrier(swap_image, color, (vk::ImageLayout::UNDEFINED, att), (vk::AccessFlags::empty(), cw))];
        pre.extend(planes.iter().map(|&(img, _)| image_barrier(img, color, (att, read), (cw, sr))));
        let mut post: Vec<_> = planes.iter().map(|&(img, _)| image_barrier(img, color, (read, att), (sr, cw))).collect();
        post.push(image_barrier(swap_image, color, (att, vk::ImageLayout::PRESENT_SRC_KHR), (cw, vk::AccessFlags::empty())));
        let extent = vk::Extent2D { width: sw, height: sh };
        let area = vk::Rect2D { offset: vk::Offset2D::default(), extent };
        let target = [vk::RenderingAttachmentInfo::default()
            .image_view(swap_view)
            .image_layout(att)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } })];
        let ri = vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&target);
        // A positive-height viewport samples each plane 1:1.
        let vp = vk::Viewport { x: 0.0, y: 0.0, width: sw as f32, height: sh as f32, min_depth: 0.0, max_depth: 1.0 };
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        // The present records `reusable_cmd` like any one-shot, so it waits
        // for the last one-shot first and signals `oneshot_fence` itself.
        if !self.rearm_oneshot() {
            return false;
        }
        let d = &self.device;
        let bi = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: `cmd` is ours under `cmd_guard`, not pending (re-armed
        // above). Every image and view is live; each plane's set is written
        // before it is bound.
        let recorded = unsafe {
            d.begin_command_buffer(cmd, &bi).is_ok() && {
                cmd_image_barriers(d, cmd, ALL_STAGES, &pre);
                d.cmd_begin_rendering(cmd, &ri);
                d.cmd_set_viewport(cmd, 0, &[vp]);
                d.cmd_set_scissor(cmd, 0, &[area]);
                // `VICTORY_VK_NO_COMPOSITE` (diagnostics): the swapchain
                // image is only cleared, no plane is drawn into it.
                let composite = !(cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_VK_NO_COMPOSITE"));
                for (i, &(_, view)) in planes.iter().enumerate().filter(|_| composite) {
                    let (layout, pso) = if i == 0 { opaque } else { blend };
                    d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pso);
                    let set = self.alloc_current_desc_set();
                    self.bind_sampled_image(0, view);
                    d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::GRAPHICS, layout, 0, &[set], &[]);
                    d.cmd_draw(cmd, 3, 1, 0, 0);
                }
                d.cmd_end_rendering(cmd);
                cmd_image_barriers(d, cmd, ALL_STAGES, &post);
                d.end_command_buffer(cmd).is_ok()
            }
        };
        if !recorded {
            return false;
        }
        let (waits, signals, cmds) = ([s.acquire_sem], [s.present_sem], [cmd]);
        let stages = [vk::PipelineStageFlags::ALL_COMMANDS];
        let si = vk::SubmitInfo::default()
            .wait_semaphores(&waits)
            .wait_dst_stage_mask(&stages)
            .command_buffers(&cmds)
            .signal_semaphores(&signals);
        {
            let _ql = self.queue_lock.lock();
            // SAFETY: a closed command buffer; the semaphores and fence are
            // ours. The queue lock is held only across the submit.
            if check("present submit", unsafe { d.queue_submit(self.queue, &[si], self.oneshot_fence) }).is_err() {
                tracing::warn!("the present's submit failed; its acquired image is lost");
                return false;
            }
        }
        let seq = journal::submitted(None, || format!("present composite: planes {keys:?} -> swapchain image {image_idx}"));
        journal::set_last_oneshot(seq);
        drop(cmd_guard);
        // A fence that never signals must not hang the frame loop either —
        // but dropping the frame here would leak the acquired FIFO image, and
        // after image_count leaks no image is ever free again (af-2..af-5's
        // stall: the acquire then times out forever while the present holds
        // its locks). So the image goes back: the present waits the composite
        // submission's semaphore, and whatever the wedged frame left in the
        // image shows late instead of starving the swapchain. The views live
        // with the swapchain, so a late frame leaves nothing to clean up
        // under a running submission.
        // SAFETY: a plain fence wait; only the timeout varies.
        let t = std::time::Instant::now();
        let fenced = bounded_wait(|timeout| unsafe { d.wait_for_fences(&[self.oneshot_fence], true, timeout) }, WAIT_TRY);
        let fenced = check("present fence", fenced);
        journal::waited("present fence", t, fenced.is_ok(), Some(seq));
        if fenced.is_err() {
            tracing::warn!("the present's fence timed out; presenting anyway so the acquired image returns");
        }
        let (swapchains, indices) = ([s.swapchain], [image_idx]);
        let pi = vk::PresentInfoKHR::default()
            .wait_semaphores(&signals)
            .swapchains(&swapchains)
            .image_indices(&indices);
        let presented = {
            let _ql = self.queue_lock.lock();
            // SAFETY: the queue is used under `queue_lock`; the image was
            // acquired above and its semaphore is signaled by the submit.
            check("queue present", unsafe { self.swapchain_fn.queue_present(self.queue, &pi) })
        };
        journal::submitted(None, || format!("queue present: swapchain image {image_idx}"));
        match presented {
            Ok(_suboptimal) => true,
            Err(rc) => {
                tracing::warn!(?rc, "vkQueuePresentKHR failed");
                if rc == vk::Result::ERROR_OUT_OF_DATE_KHR {
                    self.drop_swapchain(&mut sc);
                }
                false
            }
        }
    }

    /// Destroys an out-of-date swapchain so the next present makes a new one.
    fn drop_swapchain(&self, sc: &mut Option<SwapchainState>) {
        if let Some(old) = sc.take() {
            let _ql = self.queue_lock.lock();
            // SAFETY: the queue is used under `queue_lock`.
            let _ = unsafe { self.device.queue_wait_idle(self.queue) };
            self.destroy_swapchain_state(old);
        }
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
        while !b.len().is_multiple_of(4) {
            b.push(0);
        }
        b.as_chunks::<4>().0.iter().map(|&c| u32::from_le_bytes(c)).collect()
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
