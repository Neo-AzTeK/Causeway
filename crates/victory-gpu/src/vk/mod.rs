//! Native Vulkan 1.3+ backend (`Caps::vulkan_native`, `BackendKind::NativeVulkan`).
//!
//! Talks directly to host Vulkan through Wine's `vulkan-1.dll` (zero
//! `vkd3d-proton`, zero DXIL):
//! - Probes real [`VulkanCaps`] (`bufferDeviceAddress`, `sparseBinding`,
//!   `sparseResidencyBuffer`, `sparseResidencyImage2D`, `subgroupSizeControl`,
//!   `VK_EXT_descriptor_buffer`, `VK_EXT_memory_budget`).
//! - Implements [`crate::vmm::GpuMemoryBackend`] over a `2^40`-byte Vulkan
//!   sparse buffer with a single 64-bit BDA base pointer and batched
//!   `vkQueueBindSparse`.
//! - Compiles and dispatches SPIR-V emitted directly by
//!   `victory_shader::emit::spirv` over `PhysicalStorageBuffer64`.

#![cfg(windows)]

use std::collections::HashMap;
use std::ffi::{CStr, c_void};

use ash::vk;
use std::sync::{Mutex, OnceLock};

mod compute;
mod context;
mod graphics;
mod image;
mod memory;
pub mod pso;
mod sparse;
mod submit;
mod swapchain;
mod target;
#[cfg(test)]
mod tests;

pub use compute::{DispatchImage, VkBatch};
pub use image::dxgi_to_vk_format;
pub use pso::{GraphicsPass, GraphicsPipelineDesc, PsoState, VertexAttr, VertexBinding, VkIndexedDraw};
pub use sparse::VkSparseBackend;

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

use crate::caps::{BackendKind, Caps, TITLE_ADDRESS_BITS, VulkanCaps, backend_plan, memory_plan};
use crate::vmm::{GpuMemoryBackend, PAGE_SIZE, PageHome};

pub const TILE_SIZE: u64 = 64 * 1024;
pub const CHUNK_TILES: u32 = 1024;
pub const ADDRESS_SPAN: u64 = 1u64 << TITLE_ADDRESS_BITS;

/// How long the one-shot fence is waited on before draining the queue
/// instead: a submit that failed never signals it, and an unbounded wait
/// would hang the next one-shot op forever.
const ONESHOT_WAIT: u64 = 5 * 1_000_000_000;

/// The native Vulkan graphics descriptor set holds this many sampled images
/// (bindings `0..N-1`) and samplers (bindings `N..2N-1`), plus one storage
/// image at binding `2N`. A draw that references more distinct textures than
/// `min(N, maxPerStageDescriptorSampledImages)` is refused.
pub const GRAPHICS_MAX_SAMPLED_IMAGES: u32 = 16;

/// Wine's Vulkan loader (`vulkan-1.dll`) as an [`ash::Entry`]. The module is
/// never freed, so the entry's function pointers stay valid for the process.
fn load_entry() -> Option<ash::Entry> {
    // SAFETY: loads a system DLL by a NUL-terminated name.
    let lib = unsafe { LoadLibraryA(c"vulkan-1.dll".as_ptr().cast()) };
    if lib.is_null() {
        return None;
    }
    // SAFETY: `lib` is a loaded module and the name is NUL-terminated.
    let gipa = unsafe { GetProcAddress(lib, c"vkGetInstanceProcAddr".as_ptr().cast()) }?;
    // SAFETY: the loader exports `vkGetInstanceProcAddr` with this signature
    // (Vulkan 1.0); both are `extern "system"` function pointers.
    let get_instance_proc_addr: vk::PFN_vkGetInstanceProcAddr = unsafe { std::mem::transmute(gipa) };
    // SAFETY: the pointer stays valid for the process (the module is never
    // unloaded), as `from_static_fn` requires.
    Some(unsafe { ash::Entry::from_static_fn(ash::StaticFn { get_instance_proc_addr }) })
}

fn app_info() -> vk::ApplicationInfo<'static> {
    vk::ApplicationInfo::default()
        .application_name(c"victory")
        .application_version(1)
        .engine_name(c"victory")
        .engine_version(1)
        .api_version(vk::API_VERSION_1_3)
}

/// The instance layers `VICTORY_VK_VALIDATION` asks for: off unless the
/// switch is on; `1` (or any other value that is not a list) is Khronos
/// validation, a comma-separated list names exactly those layers. The layers
/// exist on the machine or `vkCreateInstance` fails and the context falls back
/// to none (logged), so a wrong name never costs the backend.
fn validation_layers() -> Vec<std::ffi::CString> {
    if !crate::switch::on("VICTORY_VK_VALIDATION") {
        return Vec::new();
    }
    let named = std::env::var("VICTORY_VK_VALIDATION").unwrap_or_default();
    let list = if named == "1" || named.is_empty() {
        "VK_LAYER_KHRONOS_validation".to_owned()
    } else {
        named
    };
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| std::ffi::CString::new(s).unwrap_or_default())
        .collect()
}

/// Probes native Vulkan 1.3+ capabilities on the host GPU for [`Caps::vulkan_native`].
pub fn probe_vulkan_caps() -> Option<VulkanCaps> {
    let entry = load_entry()?;
    let app = app_info();
    let ici = vk::InstanceCreateInfo::default().application_info(&app);
    // SAFETY: a valid create info with no layers or extensions.
    let instance = unsafe { entry.create_instance(&ici, None) }.ok()?;
    let out = probe_on_instance(&instance);
    // SAFETY: nothing made from `instance` outlives this call.
    unsafe { instance.destroy_instance(None) };
    out.map(|(_, c)| c)
}

/// The physical device the backend uses (a discrete GPU first) and its caps.
fn probe_on_instance(instance: &ash::Instance) -> Option<(vk::PhysicalDevice, VulkanCaps)> {
    // SAFETY: `instance` is live.
    let devs = unsafe { instance.enumerate_physical_devices() }.ok()?;
    let mut best: Option<(vk::PhysicalDevice, VulkanCaps, bool)> = None;
    for pd in devs {
        let mut sg = vk::PhysicalDeviceSubgroupSizeControlProperties::default();
        let props = {
            let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut sg);
            // SAFETY: `pd` came from `instance`; the chain holds live structs.
            unsafe { instance.get_physical_device_properties2(pd, &mut props2) };
            props2.properties
        };
        if props.api_version < vk::API_VERSION_1_3 {
            continue;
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
            max_per_stage_descriptor_sampled_images: lim.max_per_stage_descriptor_sampled_images,
            max_descriptor_set_sampled_images: lim.max_descriptor_set_sampled_images,
            max_per_stage_descriptor_storage_images: lim.max_per_stage_descriptor_storage_images,
        };
        let discrete = props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU;
        if best.as_ref().is_none_or(|b| discrete && !b.2) {
            best = Some((pd, caps, discrete));
        }
    }
    best.map(|(pd, caps, _)| (pd, caps))
}

/// Process-wide native Vulkan context when [`backend_plan`] selects
/// [`BackendKind::VulkanNative`].
static GLOBAL_VK: OnceLock<Option<VkContext>> = OnceLock::new();
static GLOBAL_SPARSE: OnceLock<Option<VkSparseBackend<'static>>> = OnceLock::new();

/// Initializes the process-wide native Vulkan context when `caps` plans
/// [`BackendKind::VulkanNative`] (unless `VICTORY_NATIVE_VK=0`).
pub fn init(caps: &Caps) -> Option<&'static VkContext> {
    if backend_plan(caps) != BackendKind::VulkanNative {
        return None;
    }
    if std::env::var_os("VICTORY_NATIVE_VK").as_deref() == Some(std::ffi::OsStr::new("0")) {
        return None;
    }
    let ctx = GLOBAL_VK
        .get_or_init(|| {
            let ctx = VkContext::new();
            if ctx.is_some() {
                tracing::info!("native Vulkan 1.3 compute + BDA context ready");
            }
            ctx
        })
        .as_ref()?;
    GLOBAL_SPARSE.get_or_init(|| VkSparseBackend::new(ctx, caps));
    Some(ctx)
}

/// Returns the initialized process-wide native Vulkan context, if any.
pub fn global() -> Option<&'static VkContext> {
    GLOBAL_VK.get().and_then(|v| v.as_ref())
}

/// Returns the process-wide `2^40`-byte native Vulkan sparse backend, if any.
pub fn sparse() -> Option<&'static VkSparseBackend<'static>> {
    GLOBAL_SPARSE.get().and_then(|s| s.as_ref())
}

/// Whether the card driver aliases title memory at the title's own addresses
/// (`VICTORY_UM=1` with a driver that takes the title space). When it does, a
/// per-tile `VK_EXT_external_memory_host` import at a title VA that already has
/// a PTE makes the patched RADV's `AMDGPU_VA_OP_REPLACE` fail with `-ENOENT`.
#[cfg(windows)]
fn um_alias_active() -> bool {
    crate::um::title::active()
}
#[cfg(not(windows))]
fn um_alias_active() -> bool {
    false
}

#[derive(Clone, Copy)]
struct CachedComputePipeline {
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

#[derive(Default)]
struct PendingBatch {
    recording: bool,
    dispatches: usize,
    uavs: Vec<(u64, usize)>,
}

/// The readback staging buffer: (buffer, memory, mapped pointer, capacity, coherent).
type ReadbackStaging = (vk::Buffer, vk::DeviceMemory, *mut c_void, u64, bool);

/// A compute pipeline cache key: (shader hash, required subgroup size, push dwords).
type ComputeKey = ([u8; 32], Option<u32>, u32);

/// A cached native image: (image, memory, view, width, height, format).
type NativeImage = (vk::Image, vk::DeviceMemory, vk::ImageView, u32, u32, vk::Format);

/// Live native Vulkan 1.3+ compute + sparse-memory device context.
pub struct VkContext {
    instance: ash::Instance,
    phys_dev: vk::PhysicalDevice,
    device: ash::Device,
    surface_fn: ash::khr::surface::Instance,
    win32_surface_fn: ash::khr::win32_surface::Instance,
    swapchain_fn: ash::khr::swapchain::Device,
    queue: vk::Queue,
    cmd_pool: vk::CommandPool,
    graphics_cmd_pool: vk::CommandPool,
    compute_cmd_pool: vk::CommandPool,
    batch_fence: vk::Fence,
    /// Fence signaled by every one-shot submit that uses `reusable_cmd`;
    /// re-armed (waited + reset) before each re-begin of that command buffer so
    /// it is never re-recorded while pending, without draining the queue.
    oneshot_fence: vk::Fence,
    default_set_layout: vk::DescriptorSetLayout,
    default_desc_pool: vk::DescriptorPool,
    default_desc_set: vk::DescriptorSet,
    /// The descriptor set bound for the current draw/dispatch in the batch;
    /// a fresh one is allocated per draw from `default_desc_pool` so per-draw
    /// image writes do not clobber each other.
    current_desc_set: crate::vklock::NativeMutex<vk::DescriptorSet>,
    default_sampler: vk::Sampler,
    reusable_cmd: crate::vklock::NativeMutex<vk::CommandBuffer>,
    graphics_cmd: crate::vklock::NativeMutex<vk::CommandBuffer>,
    compute_cmd: crate::vklock::NativeMutex<vk::CommandBuffer>,
    queue_lock: crate::vklock::NativeMutex<()>,
    pending_graphics: crate::vklock::NativeMutex<bool>,
    pending_batch: crate::vklock::NativeMutex<PendingBatch>,
    /// Per-render-target dirty generation, bumped on every clear/graphics/compute
    /// write, so `present()` can skip the 4K readback on unchanged planes.
    rt_dirty: crate::vklock::NativeMutex<HashMap<usize, u64>>,
    /// Persistent HOST_CACHED readback staging buffer (buffer, memory, mapped
    /// ptr, capacity, coherent) reused across `readback_render_target` calls so
    /// the 33 MB 4K readback is a cached memcpy, not a fresh WC alloc each frame.
    readback_staging: crate::vklock::NativeMutex<Option<ReadbackStaging>>,
    /// Native Vulkan swapchain (Stage 2), created lazily on first present.
    swapchain: crate::vklock::NativeMutex<Option<swapchain::SwapchainState>>,
    pipeline_cache: crate::vklock::NativeMutex<HashMap<ComputeKey, CachedComputePipeline>>,
    graphics_cache: crate::vklock::NativeMutex<HashMap<graphics::GraphicsKey, (vk::PipelineLayout, vk::Pipeline)>>,
    render_targets: crate::vklock::NativeMutex<HashMap<usize, NativeImage>>,
    depth_targets: crate::vklock::NativeMutex<HashMap<usize, NativeImage>>,
    /// Cached sampled images: (image, memory, view, width, height, vk_format).
    sampled_images: crate::vklock::NativeMutex<HashMap<usize, NativeImage>>,
    /// Replaced/invalidated sampled images (image, memory, view) waiting for a
    /// queue drain before destruction, so in-flight batches still referencing
    /// their views are not invalidated. Purged after every wait in
    /// `flush_graphics_batch`/`readback_render_target` and at `Drop`.
    retired_images: crate::vklock::NativeMutex<Vec<(vk::Image, vk::DeviceMemory, vk::ImageView)>>,
    /// Round-robin host-visible upload staging buffers, each with its own
    /// fence: a buffer->image copy is submitted queue-ordered without draining
    /// the queue, and a slot is rewritten by the host only after its fence
    /// signals (waited in `acquire_upload_staging`).
    upload_staging: crate::vklock::NativeMutex<UploadStaging>,
    descriptor_heap_buf: crate::vklock::NativeMutex<Option<VkBdaBuffer>>,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    pub caps: VulkanCaps,
}

// SAFETY: the raw pointers (mapped memory) are only touched under the
// locks that hold them, and queue use is serialized by `queue_lock`.
unsafe impl Send for VkContext {}
// SAFETY: as for `Send`; every shared field is behind a lock.
unsafe impl Sync for VkContext {}




/// A host-visible buffer with a 64-bit Vulkan `PhysicalStorageBuffer` device address.
pub struct VkBdaBuffer {
    pub buffer: vk::Buffer,
    pub memory: vk::DeviceMemory,
    pub size: u64,
    pub bda: u64,
}

/// One host-visible upload staging buffer with a persistent mapping. Its last
/// use is covered by `oneshot_fence` (every one-shot submit signals it, and
/// queue order means it being signaled implies all earlier submits done).
struct UploadSlot {
    buf: VkBdaBuffer,
    ptr: *mut c_void,
}

/// Round-robin pool of [`UploadSlot`]s, grown to the largest upload so far.
/// shortcut: the round-robin's depth is what keeps concurrent acquisitions
/// apart — the fence only covers a slot whose copy was already submitted, so
/// more uploads in flight between acquire and submit than there are slots
/// would rewrite a slot under its copier. Four slots cover the two uploaders
/// the dumps have shown.
#[derive(Default)]
struct UploadStaging {
    slots: Vec<UploadSlot>,
    next: usize,
}
