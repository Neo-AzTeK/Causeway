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
use std::sync::Mutex;

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

use crate::caps::{Caps, TITLE_ADDRESS_BITS, VulkanCaps, memory_plan};
use crate::vmm::{GpuMemoryBackend, PAGE_SIZE, PageHome};

pub const TILE_SIZE: u64 = 64 * 1024;
pub const CHUNK_TILES: u32 = 1024;
pub const ADDRESS_SPAN: u64 = 1u64 << TITLE_ADDRESS_BITS;

// Vulkan constants (ABI-stable across Vulkan 1.3 / 1.4).
const VK_SUCCESS: i32 = 0;
const VK_API_VERSION_1_3: u32 = (1 << 22) | (3 << 12);

const VK_STRUCTURE_TYPE_APPLICATION_INFO: u32 = 0;
const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: u32 = 1;
const VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO: u32 = 2;
const VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO: u32 = 3;
const VK_STRUCTURE_TYPE_SUBMIT_INFO: u32 = 4;
const VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO: u32 = 5;
const VK_STRUCTURE_TYPE_BIND_SPARSE_INFO: u32 = 7;
const VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO: u32 = 12;
const VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO: u32 = 16;
const VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO: u32 = 18;
const VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO: u32 = 29;
const VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO: u32 = 30;
const VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO: u32 = 39;
const VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO: u32 = 40;
const VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO: u32 = 42;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2: u32 = 1_000_059_000;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: u32 = 1_000_059_001;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES: u32 = 51;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES: u32 = 53;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_SIZE_CONTROL_PROPERTIES: u32 = 1_000_225_000;
const VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_REQUIRED_SUBGROUP_SIZE_CREATE_INFO: u32 = 1_000_225_001;
const VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO: u32 = 1_000_060_000;
const VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO: u32 = 1_000_244_001;

const VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU: u32 = 2;
const VK_QUEUE_COMPUTE_BIT: u32 = 0x2;
const VK_QUEUE_SPARSE_BINDING_BIT: u32 = 0x8;
const VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT: u32 = 0x1;
const VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT: u32 = 0x2;
const VK_MEMORY_PROPERTY_HOST_COHERENT_BIT: u32 = 0x4;
const VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT: u32 = 0x2;

const VK_BUFFER_CREATE_SPARSE_BINDING_BIT: u32 = 0x1;
const VK_BUFFER_CREATE_SPARSE_RESIDENCY_BIT: u32 = 0x2;
const VK_BUFFER_USAGE_TRANSFER_SRC_BIT: u32 = 0x1;
const VK_BUFFER_USAGE_TRANSFER_DST_BIT: u32 = 0x2;
const VK_BUFFER_USAGE_STORAGE_BUFFER_BIT: u32 = 0x20;
const VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT: u32 = 0x0002_0000;
const VK_SHARING_MODE_EXCLUSIVE: u32 = 0;

const VK_SHADER_STAGE_COMPUTE_BIT: u32 = 0x20;
const VK_PIPELINE_BIND_POINT_COMPUTE: u32 = 1;
const VK_COMMAND_BUFFER_LEVEL_PRIMARY: u32 = 0;
const VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT: u32 = 0x1;
const VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT: u32 = 0x2;

#[repr(C)]
struct VkApplicationInfo {
    s_type: u32,
    p_next: *const c_void,
    app_name: *const u8,
    app_ver: u32,
    engine_name: *const u8,
    engine_ver: u32,
    api_version: u32,
}

#[repr(C)]
struct VkInstanceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    app_info: *const VkApplicationInfo,
    layer_count: u32,
    layers: *const *const u8,
    ext_count: u32,
    exts: *const *const u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkExtensionProperties {
    name: [u8; 256],
    spec_version: u32,
}

#[repr(C)]
struct VkPhysicalDeviceProperties {
    api_version: u32,
    driver_version: u32,
    vendor_id: u32,
    device_id: u32,
    device_type: u32,
    device_name: [u8; 256],
    pipeline_cache_uuid: [u8; 16],
    _limits_and_sparse: [u8; 1024],
}

#[repr(C)]
struct VkPhysicalDeviceProperties2 {
    s_type: u32,
    p_next: *mut c_void,
    props: VkPhysicalDeviceProperties,
}

#[repr(C)]
struct VkPhysicalDeviceSubgroupSizeControlProperties {
    s_type: u32,
    p_next: *mut c_void,
    min_subgroup_size: u32,
    max_subgroup_size: u32,
    max_compute_workgroup_subgroups: u32,
    required_subgroup_size_stages: u32,
}

#[repr(C)]
struct VkPhysicalDeviceFeatures {
    // 55 VkBool32 fields; indices 40..42 are sparseBinding, sparseResidencyBuffer,
    // sparseResidencyImage2D, index 49 is shaderInt64.
    f: [u32; 55],
}

impl Default for VkPhysicalDeviceFeatures {
    fn default() -> Self {
        Self { f: [0; 55] }
    }
}

#[repr(C)]
struct VkPhysicalDeviceFeatures2 {
    s_type: u32,
    p_next: *mut c_void,
    features: VkPhysicalDeviceFeatures,
}

#[repr(C)]
struct VkPhysicalDeviceVulkan12Features {
    s_type: u32,
    p_next: *mut c_void,
    // 47 VkBool32 fields; index 39 = bufferDeviceAddress.
    f: [u32; 47],
}

impl Default for VkPhysicalDeviceVulkan12Features {
    fn default() -> Self {
        Self { s_type: 0, p_next: std::ptr::null_mut(), f: [0; 47] }
    }
}

#[repr(C)]
#[derive(Default)]
struct VkPhysicalDeviceVulkan13Features {
    s_type: u32,
    p_next: *mut c_void,
    // 15 VkBool32 fields; index 4 = subgroupSizeControl.
    f: [u32; 15],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkQueueFamilyProperties {
    queue_flags: u32,
    queue_count: u32,
    timestamp_valid_bits: u32,
    min_image_transfer_granularity: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkMemoryType {
    property_flags: u32,
    heap_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkMemoryHeap {
    size: u64,
    flags: u32,
}

#[repr(C)]
struct VkPhysicalDeviceMemoryProperties {
    memory_type_count: u32,
    memory_types: [VkMemoryType; 32],
    memory_heap_count: u32,
    memory_heaps: [VkMemoryHeap; 16],
}

#[repr(C)]
struct VkDeviceQueueCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    queue_family_index: u32,
    queue_count: u32,
    queue_priorities: *const f32,
}

#[repr(C)]
struct VkDeviceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    queue_create_info_count: u32,
    queue_create_infos: *const VkDeviceQueueCreateInfo,
    enabled_layer_count: u32,
    enabled_layer_names: *const *const u8,
    enabled_extension_count: u32,
    enabled_extension_names: *const *const u8,
    enabled_features: *const VkPhysicalDeviceFeatures,
}

#[repr(C)]
struct VkBufferCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    size: u64,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    queue_family_indices: *const u32,
}

#[repr(C)]
#[derive(Default)]
struct VkMemoryRequirements {
    size: u64,
    alignment: u64,
    memory_type_bits: u32,
}

#[repr(C)]
struct VkMemoryAllocateFlagsInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    device_mask: u32,
}

#[repr(C)]
struct VkMemoryAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    allocation_size: u64,
    memory_type_index: u32,
}

#[repr(C)]
struct VkBufferDeviceAddressInfo {
    s_type: u32,
    p_next: *const c_void,
    buffer: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkSparseMemoryBind {
    resource_offset: u64,
    size: u64,
    memory: u64,
    memory_offset: u64,
    flags: u32,
}

#[repr(C)]
struct VkSparseBufferMemoryBindInfo {
    buffer: u64,
    bind_count: u32,
    binds: *const VkSparseMemoryBind,
}

#[repr(C)]
struct VkBindSparseInfo {
    s_type: u32,
    p_next: *const c_void,
    wait_sem_count: u32,
    wait_sems: *const u64,
    buffer_bind_count: u32,
    buffer_binds: *const VkSparseBufferMemoryBindInfo,
    image_opaque_bind_count: u32,
    image_opaque_binds: *const c_void,
    image_bind_count: u32,
    image_binds: *const c_void,
    signal_sem_count: u32,
    signal_sems: *const u64,
}

#[repr(C)]
struct VkShaderModuleCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    code_size: usize,
    code: *const u32,
}

#[repr(C)]
struct VkPushConstantRange {
    stage_flags: u32,
    offset: u32,
    size: u32,
}

#[repr(C)]
struct VkPipelineLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    set_layout_count: u32,
    set_layouts: *const u64,
    push_constant_range_count: u32,
    push_constant_ranges: *const VkPushConstantRange,
}

#[repr(C)]
struct VkPipelineShaderStageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage: u32,
    module: u64,
    name: *const u8,
    specialization_info: *const c_void,
}

#[repr(C)]
struct VkPipelineShaderStageRequiredSubgroupSizeCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    required_subgroup_size: u32,
}

#[repr(C)]
struct VkComputePipelineCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage: VkPipelineShaderStageCreateInfo,
    layout: u64,
    base_pipeline_handle: u64,
    base_pipeline_index: i32,
}

#[repr(C)]
struct VkCommandPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    queue_family_index: u32,
}

#[repr(C)]
struct VkCommandBufferAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    command_pool: u64,
    level: u32,
    command_buffer_count: u32,
}

#[repr(C)]
struct VkCommandBufferBeginInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    inheritance_info: *const c_void,
}

#[repr(C)]
struct VkSubmitInfo {
    s_type: u32,
    p_next: *const c_void,
    wait_sem_count: u32,
    wait_sems: *const u64,
    wait_dst_stage_mask: *const u32,
    command_buffer_count: u32,
    command_buffers: *const *mut c_void,
    signal_sem_count: u32,
    signal_sems: *const u64,
}

type FnCreateInstance = unsafe extern "system" fn(*const VkInstanceCreateInfo, *const c_void, *mut *mut c_void) -> i32;
type FnDestroyInstance = unsafe extern "system" fn(*mut c_void, *const c_void);
type FnEnumPhys = unsafe extern "system" fn(*mut c_void, *mut u32, *mut *mut c_void) -> i32;
type FnGetProps2 = unsafe extern "system" fn(*mut c_void, *mut VkPhysicalDeviceProperties2);
type FnGetFeats2 = unsafe extern "system" fn(*mut c_void, *mut VkPhysicalDeviceFeatures2);
type FnEnumDevExts = unsafe extern "system" fn(*mut c_void, *const u8, *mut u32, *mut VkExtensionProperties) -> i32;
type FnGetQueueFamilies = unsafe extern "system" fn(*mut c_void, *mut u32, *mut VkQueueFamilyProperties);
type FnGetMemProps = unsafe extern "system" fn(*mut c_void, *mut VkPhysicalDeviceMemoryProperties);
type FnCreateDevice = unsafe extern "system" fn(*mut c_void, *const VkDeviceCreateInfo, *const c_void, *mut *mut c_void) -> i32;
type FnDestroyDevice = unsafe extern "system" fn(*mut c_void, *const c_void);
type FnGetDeviceQueue = unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void);
type FnCreateBuffer = unsafe extern "system" fn(*mut c_void, *const VkBufferCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyBuffer = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnGetBufMemReqs = unsafe extern "system" fn(*mut c_void, u64, *mut VkMemoryRequirements);
type FnAllocMem = unsafe extern "system" fn(*mut c_void, *const VkMemoryAllocateInfo, *const c_void, *mut u64) -> i32;
type FnFreeMem = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnBindBufMem = unsafe extern "system" fn(*mut c_void, u64, u64, u64) -> i32;
type FnMapMem = unsafe extern "system" fn(*mut c_void, u64, u64, u64, u32, *mut *mut c_void) -> i32;
type FnUnmapMem = unsafe extern "system" fn(*mut c_void, u64);
type FnGetBda = unsafe extern "system" fn(*mut c_void, *const VkBufferDeviceAddressInfo) -> u64;
type FnQueueBindSparse = unsafe extern "system" fn(*mut c_void, u32, *const VkBindSparseInfo, u64) -> i32;
type FnQueueWaitIdle = unsafe extern "system" fn(*mut c_void) -> i32;
type FnCreateShaderModule = unsafe extern "system" fn(*mut c_void, *const VkShaderModuleCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyShaderModule = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnCreatePipelineLayout = unsafe extern "system" fn(*mut c_void, *const VkPipelineLayoutCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyPipelineLayout = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnCreateComputePipelines = unsafe extern "system" fn(*mut c_void, u64, u32, *const VkComputePipelineCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyPipeline = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnCreateCmdPool = unsafe extern "system" fn(*mut c_void, *const VkCommandPoolCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyCmdPool = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnAllocCmdBufs = unsafe extern "system" fn(*mut c_void, *const VkCommandBufferAllocateInfo, *mut *mut c_void) -> i32;
type FnBeginCmdBuf = unsafe extern "system" fn(*mut c_void, *const VkCommandBufferBeginInfo) -> i32;
type FnEndCmdBuf = unsafe extern "system" fn(*mut c_void) -> i32;
type FnCmdBindPipeline = unsafe extern "system" fn(*mut c_void, u32, u64);
type FnCmdPushConstants = unsafe extern "system" fn(*mut c_void, u64, u32, u32, u32, *const c_void);
type FnCmdDispatch = unsafe extern "system" fn(*mut c_void, u32, u32, u32);
type FnQueueSubmit = unsafe extern "system" fn(*mut c_void, u32, *const VkSubmitInfo, u64) -> i32;

unsafe fn sym<T: Copy>(lib: *mut c_void, name: &CStr) -> Option<T> {
    let p = unsafe { GetProcAddress(lib, name.as_ptr().cast()) }?;
    Some(unsafe { std::mem::transmute_copy::<_, T>(&p) })
}

struct VkLoader {
    create_instance: FnCreateInstance,
    destroy_instance: FnDestroyInstance,
    enum_phys: FnEnumPhys,
    get_props2: FnGetProps2,
    get_feats2: FnGetFeats2,
    enum_dev_exts: FnEnumDevExts,
    get_queue_families: FnGetQueueFamilies,
    get_mem_props: FnGetMemProps,
    create_device: FnCreateDevice,
    destroy_device: FnDestroyDevice,
    get_device_queue: FnGetDeviceQueue,
    create_buffer: FnCreateBuffer,
    destroy_buffer: FnDestroyBuffer,
    get_buf_mem_reqs: FnGetBufMemReqs,
    alloc_mem: FnAllocMem,
    free_mem: FnFreeMem,
    bind_buf_mem: FnBindBufMem,
    map_mem: FnMapMem,
    unmap_mem: FnUnmapMem,
    get_bda: FnGetBda,
    queue_bind_sparse: FnQueueBindSparse,
    queue_wait_idle: FnQueueWaitIdle,
    create_shader_module: FnCreateShaderModule,
    destroy_shader_module: FnDestroyShaderModule,
    create_pipeline_layout: FnCreatePipelineLayout,
    destroy_pipeline_layout: FnDestroyPipelineLayout,
    create_compute_pipelines: FnCreateComputePipelines,
    destroy_pipeline: FnDestroyPipeline,
    create_cmd_pool: FnCreateCmdPool,
    destroy_cmd_pool: FnDestroyCmdPool,
    alloc_cmd_bufs: FnAllocCmdBufs,
    begin_cmd_buf: FnBeginCmdBuf,
    end_cmd_buf: FnEndCmdBuf,
    cmd_bind_pipeline: FnCmdBindPipeline,
    cmd_push_constants: FnCmdPushConstants,
    cmd_dispatch: FnCmdDispatch,
    queue_submit: FnQueueSubmit,
}

impl VkLoader {
    fn load() -> Option<Self> {
        // SAFETY: loading standard Vulkan ICD loader through Wine.
        let lib = unsafe { LoadLibraryA(c"vulkan-1.dll".as_ptr().cast()) };
        if lib.is_null() {
            return None;
        }
        unsafe {
            Some(Self {
                create_instance: sym(lib, c"vkCreateInstance")?,
                destroy_instance: sym(lib, c"vkDestroyInstance")?,
                enum_phys: sym(lib, c"vkEnumeratePhysicalDevices")?,
                get_props2: sym(lib, c"vkGetPhysicalDeviceProperties2")?,
                get_feats2: sym(lib, c"vkGetPhysicalDeviceFeatures2")?,
                enum_dev_exts: sym(lib, c"vkEnumerateDeviceExtensionProperties")?,
                get_queue_families: sym(lib, c"vkGetPhysicalDeviceQueueFamilyProperties")?,
                get_mem_props: sym(lib, c"vkGetPhysicalDeviceMemoryProperties")?,
                create_device: sym(lib, c"vkCreateDevice")?,
                destroy_device: sym(lib, c"vkDestroyDevice")?,
                get_device_queue: sym(lib, c"vkGetDeviceQueue")?,
                create_buffer: sym(lib, c"vkCreateBuffer")?,
                destroy_buffer: sym(lib, c"vkDestroyBuffer")?,
                get_buf_mem_reqs: sym(lib, c"vkGetBufferMemoryRequirements")?,
                alloc_mem: sym(lib, c"vkAllocateMemory")?,
                free_mem: sym(lib, c"vkFreeMemory")?,
                bind_buf_mem: sym(lib, c"vkBindBufferMemory")?,
                map_mem: sym(lib, c"vkMapMemory")?,
                unmap_mem: sym(lib, c"vkUnmapMemory")?,
                get_bda: sym(lib, c"vkGetBufferDeviceAddress")?,
                queue_bind_sparse: sym(lib, c"vkQueueBindSparse")?,
                queue_wait_idle: sym(lib, c"vkQueueWaitIdle")?,
                create_shader_module: sym(lib, c"vkCreateShaderModule")?,
                destroy_shader_module: sym(lib, c"vkDestroyShaderModule")?,
                create_pipeline_layout: sym(lib, c"vkCreatePipelineLayout")?,
                destroy_pipeline_layout: sym(lib, c"vkDestroyPipelineLayout")?,
                create_compute_pipelines: sym(lib, c"vkCreateComputePipelines")?,
                destroy_pipeline: sym(lib, c"vkDestroyPipeline")?,
                create_cmd_pool: sym(lib, c"vkCreateCommandPool")?,
                destroy_cmd_pool: sym(lib, c"vkDestroyCommandPool")?,
                alloc_cmd_bufs: sym(lib, c"vkAllocateCommandBuffers")?,
                begin_cmd_buf: sym(lib, c"vkBeginCommandBuffer")?,
                end_cmd_buf: sym(lib, c"vkEndCommandBuffer")?,
                cmd_bind_pipeline: sym(lib, c"vkCmdBindPipeline")?,
                cmd_push_constants: sym(lib, c"vkCmdPushConstants")?,
                cmd_dispatch: sym(lib, c"vkCmdDispatch")?,
                queue_submit: sym(lib, c"vkQueueSubmit")?,
            })
        }
    }
}

/// Probes native Vulkan 1.3+ capabilities on the host GPU for [`Caps::vulkan_native`].
pub fn probe_vulkan_caps() -> Option<VulkanCaps> {
    let vk = VkLoader::load()?;
    let app = VkApplicationInfo {
        s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
        p_next: std::ptr::null(),
        app_name: c"victory".as_ptr().cast(),
        app_ver: 1,
        engine_name: c"victory".as_ptr().cast(),
        engine_ver: 1,
        api_version: VK_API_VERSION_1_3,
    };
    let ici = VkInstanceCreateInfo {
        s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        p_next: std::ptr::null(),
        flags: 0,
        app_info: &app,
        layer_count: 0,
        layers: std::ptr::null(),
        ext_count: 0,
        exts: std::ptr::null(),
    };
    let mut inst = std::ptr::null_mut();
    if unsafe { (vk.create_instance)(&ici, std::ptr::null(), &mut inst) } != VK_SUCCESS || inst.is_null() {
        return None;
    }
    let out = probe_on_instance(&vk, inst);
    unsafe { (vk.destroy_instance)(inst, std::ptr::null()) };
    out.map(|(_, c)| c)
}

fn probe_on_instance(vk: &VkLoader, inst: *mut c_void) -> Option<(*mut c_void, VulkanCaps)> {
    let mut count = 0u32;
    if unsafe { (vk.enum_phys)(inst, &mut count, std::ptr::null_mut()) } != VK_SUCCESS || count == 0 {
        return None;
    }
    let mut devs = vec![std::ptr::null_mut(); count as usize];
    if unsafe { (vk.enum_phys)(inst, &mut count, devs.as_mut_ptr()) } != VK_SUCCESS {
        return None;
    }
    // Prefer discrete GPU when multiple Vulkan physical devices exist.
    let mut best: Option<(*mut c_void, VulkanCaps, bool)> = None;
    for pd in devs {
        let mut sg = VkPhysicalDeviceSubgroupSizeControlProperties {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_SIZE_CONTROL_PROPERTIES,
            p_next: std::ptr::null_mut(),
            min_subgroup_size: 0,
            max_subgroup_size: 0,
            max_compute_workgroup_subgroups: 0,
            required_subgroup_size_stages: 0,
        };
        let mut props2 = VkPhysicalDeviceProperties2 {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
            p_next: (&raw mut sg).cast(),
            props: unsafe { std::mem::zeroed() },
        };
        unsafe { (vk.get_props2)(pd, &mut props2) };
        if props2.props.api_version < VK_API_VERSION_1_3 {
            continue;
        }
        let mut f13 = VkPhysicalDeviceVulkan13Features {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES,
            ..Default::default()
        };
        let mut f12 = VkPhysicalDeviceVulkan12Features {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
            p_next: (&raw mut f13).cast(),
            ..Default::default()
        };
        let mut feats2 = VkPhysicalDeviceFeatures2 {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
            p_next: (&raw mut f12).cast(),
            features: VkPhysicalDeviceFeatures::default(),
        };
        unsafe { (vk.get_feats2)(pd, &mut feats2) };

        let mut ext_count = 0u32;
        unsafe { (vk.enum_dev_exts)(pd, std::ptr::null(), &mut ext_count, std::ptr::null_mut()) };
        let mut exts = vec![unsafe { std::mem::zeroed::<VkExtensionProperties>() }; ext_count as usize];
        if ext_count > 0 {
            unsafe { (vk.enum_dev_exts)(pd, std::ptr::null(), &mut ext_count, exts.as_mut_ptr()) };
        }
        let has_ext = |needle: &str| {
            exts.iter().any(|e| {
                let len = e.name.iter().position(|&b| b == 0).unwrap_or(e.name.len());
                &e.name[..len] == needle.as_bytes()
            })
        };

        let caps = VulkanCaps {
            buffer_device_address: f12.f[39] != 0,
            sparse_residency_buffer: feats2.features.f[40] != 0 && feats2.features.f[41] != 0,
            sparse_residency_image_2d: feats2.features.f[42] != 0,
            descriptor_buffer: has_ext("VK_EXT_descriptor_buffer"),
            subgroup64: f13.f[4] != 0 && sg.min_subgroup_size <= 64 && sg.max_subgroup_size >= 64,
            memory_budget: has_ext("VK_EXT_memory_budget"),
            native_swizzle: false,
        };
        let discrete = props2.props.device_type == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU;
        if best.is_none() || (discrete && !best.as_ref().unwrap().2) {
            best = Some((pd, caps, discrete));
        }
    }
    best.map(|(pd, caps, _)| (pd, caps))
}

/// Live native Vulkan 1.3+ compute + sparse-memory device context.
pub struct VkContext {
    vk: VkLoader,
    instance: *mut c_void,
    device: *mut c_void,
    queue: *mut c_void,
    cmd_pool: u64,
    mem_props: VkPhysicalDeviceMemoryProperties,
    pub caps: VulkanCaps,
}

// SAFETY: Vulkan handles are thread-safe when queue submissions are synchronized.
unsafe impl Send for VkContext {}
unsafe impl Sync for VkContext {}

/// A host-visible buffer with a 64-bit Vulkan `PhysicalStorageBuffer` device address.
pub struct VkBdaBuffer {
    pub buffer: u64,
    pub memory: u64,
    pub size: u64,
    pub bda: u64,
}

impl VkContext {
    pub fn new() -> Option<Self> {
        let vk = VkLoader::load()?;
        let app = VkApplicationInfo {
            s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
            p_next: std::ptr::null(),
            app_name: c"victory".as_ptr().cast(),
            app_ver: 1,
            engine_name: c"victory".as_ptr().cast(),
            engine_ver: 1,
            api_version: VK_API_VERSION_1_3,
        };
        let ici = VkInstanceCreateInfo {
            s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            app_info: &app,
            layer_count: 0,
            layers: std::ptr::null(),
            ext_count: 0,
            exts: std::ptr::null(),
        };
        let mut instance = std::ptr::null_mut();
        if unsafe { (vk.create_instance)(&ici, std::ptr::null(), &mut instance) } != VK_SUCCESS {
            return None;
        }
        let Some((pd, caps)) = probe_on_instance(&vk, instance) else {
            unsafe { (vk.destroy_instance)(instance, std::ptr::null()) };
            return None;
        };
        if !caps.buffer_device_address {
            unsafe { (vk.destroy_instance)(instance, std::ptr::null()) };
            return None;
        }
        let mut qcount = 0u32;
        unsafe { (vk.get_queue_families)(pd, &mut qcount, std::ptr::null_mut()) };
        let mut qprops = vec![VkQueueFamilyProperties::default(); qcount as usize];
        unsafe { (vk.get_queue_families)(pd, &mut qcount, qprops.as_mut_ptr()) };
        let qfam = qprops
            .iter()
            .position(|q| (q.queue_flags & (VK_QUEUE_COMPUTE_BIT | VK_QUEUE_SPARSE_BINDING_BIT)) == (VK_QUEUE_COMPUTE_BIT | VK_QUEUE_SPARSE_BINDING_BIT))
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
        let mut f13 = VkPhysicalDeviceVulkan13Features {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES,
            ..Default::default()
        };
        if caps.subgroup64 {
            f13.f[4] = 1; // subgroupSizeControl
        }
        let mut f12 = VkPhysicalDeviceVulkan12Features {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
            p_next: (&raw mut f13).cast(),
            ..Default::default()
        };
        f12.f[39] = 1; // bufferDeviceAddress
        let mut core_feats = VkPhysicalDeviceFeatures::default();
        core_feats.f[49] = 1; // shaderInt64
        if caps.sparse_residency_buffer {
            core_feats.f[40] = 1; // sparseBinding
            core_feats.f[41] = 1; // sparseResidencyBuffer
        }
        let dci = VkDeviceCreateInfo {
            s_type: VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
            p_next: (&raw const f12).cast(),
            flags: 0,
            queue_create_info_count: 1,
            queue_create_infos: &qci,
            enabled_layer_count: 0,
            enabled_layer_names: std::ptr::null(),
            enabled_extension_count: 0,
            enabled_extension_names: std::ptr::null(),
            enabled_features: &core_feats,
        };
        let mut device = std::ptr::null_mut();
        if unsafe { (vk.create_device)(pd, &dci, std::ptr::null(), &mut device) } != VK_SUCCESS {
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
        if unsafe { (vk.create_cmd_pool)(device, &cpci, std::ptr::null(), &mut cmd_pool) } != VK_SUCCESS {
            unsafe {
                (vk.destroy_device)(device, std::ptr::null());
                (vk.destroy_instance)(instance, std::ptr::null());
            }
            return None;
        }
        Some(Self { vk, instance, device, queue, cmd_pool, mem_props, caps })
    }

    fn find_memory_type(&self, type_bits: u32, req_flags: u32) -> Option<u32> {
        for i in 0..self.mem_props.memory_type_count {
            if (type_bits & (1 << i)) != 0 && (self.mem_props.memory_types[i as usize].property_flags & req_flags) == req_flags {
                return Some(i);
            }
        }
        None
    }

    /// Allocates a host-visible coherent buffer with a 64-bit Vulkan BDA pointer.
    pub fn alloc_host_bda_buffer(&self, size: u64) -> Option<VkBdaBuffer> {
        let bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            size,
            usage: VK_BUFFER_USAGE_STORAGE_BUFFER_BIT
                | VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT
                | VK_BUFFER_USAGE_TRANSFER_SRC_BIT
                | VK_BUFFER_USAGE_TRANSFER_DST_BIT,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            queue_family_indices: std::ptr::null(),
        };
        let mut buffer = 0u64;
        if unsafe { (self.vk.create_buffer)(self.device, &bci, std::ptr::null(), &mut buffer) } != VK_SUCCESS {
            return None;
        }
        let mut reqs = VkMemoryRequirements::default();
        unsafe { (self.vk.get_buf_mem_reqs)(self.device, buffer, &mut reqs) };
        let mem_type = self.find_memory_type(
            reqs.memory_type_bits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
        )?;
        let flags_info = VkMemoryAllocateFlagsInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
            p_next: std::ptr::null(),
            flags: VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT,
            device_mask: 0,
        };
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&raw const flags_info).cast(),
            allocation_size: reqs.size,
            memory_type_index: mem_type,
        };
        let mut memory = 0u64;
        if unsafe { (self.vk.alloc_mem)(self.device, &mai, std::ptr::null(), &mut memory) } != VK_SUCCESS {
            unsafe { (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null()) };
            return None;
        }
        if unsafe { (self.vk.bind_buf_mem)(self.device, buffer, memory, 0) } != VK_SUCCESS {
            unsafe {
                (self.vk.free_mem)(self.device, memory, std::ptr::null());
                (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null());
            }
            return None;
        }
        let bdai = VkBufferDeviceAddressInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO,
            p_next: std::ptr::null(),
            buffer,
        };
        let bda = unsafe { (self.vk.get_bda)(self.device, &bdai) };
        Some(VkBdaBuffer { buffer, memory, size, bda })
    }

    pub fn write_buffer(&self, buf: &VkBdaBuffer, data: &[u8]) -> bool {
        let mut ptr = std::ptr::null_mut();
        if unsafe { (self.vk.map_mem)(self.device, buf.memory, 0, buf.size, 0, &mut ptr) } != VK_SUCCESS {
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len().min(buf.size as usize));
            (self.vk.unmap_mem)(self.device, buf.memory);
        }
        true
    }

    pub fn read_buffer(&self, buf: &VkBdaBuffer, out: &mut [u8]) -> bool {
        let mut ptr = std::ptr::null_mut();
        if unsafe { (self.vk.map_mem)(self.device, buf.memory, 0, buf.size, 0, &mut ptr) } != VK_SUCCESS {
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), out.as_mut_ptr(), out.len().min(buf.size as usize));
            (self.vk.unmap_mem)(self.device, buf.memory);
        }
        true
    }

    pub fn free_buffer(&self, buf: VkBdaBuffer) {
        unsafe {
            (self.vk.destroy_buffer)(self.device, buf.buffer, std::ptr::null());
            (self.vk.free_mem)(self.device, buf.memory, std::ptr::null());
        }
    }

    /// Compiles and dispatches a direct SPIR-V compute shader with push constants
    /// on the native Vulkan queue, waiting for completion.
    pub fn dispatch_spirv_bda(&self, spirv_words: &[u32], push_constants: &[u32], groups: [u32; 3]) -> bool {
        self.dispatch_spirv_bda_with_subgroup(spirv_words, push_constants, groups, None)
    }

    /// Like [`Self::dispatch_spirv_bda`], pinning native subgroup size (e.g., 64)
    /// via Vulkan 1.3 `subgroupSizeControl` when supported.
    pub fn dispatch_spirv_bda_with_subgroup(
        &self,
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
    ) -> bool {
        let smci = VkShaderModuleCreateInfo {
            s_type: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            code_size: spirv_words.len() * 4,
            code: spirv_words.as_ptr(),
        };
        let mut module = 0u64;
        if unsafe { (self.vk.create_shader_module)(self.device, &smci, std::ptr::null(), &mut module) } != VK_SUCCESS {
            return false;
        }
        let pc_range = VkPushConstantRange {
            stage_flags: VK_SHADER_STAGE_COMPUTE_BIT,
            offset: 0,
            size: (push_constants.len() * 4) as u32,
        };
        let plci = VkPipelineLayoutCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            set_layout_count: 0,
            set_layouts: std::ptr::null(),
            push_constant_range_count: if push_constants.is_empty() { 0 } else { 1 },
            push_constant_ranges: &pc_range,
        };
        let mut layout = 0u64;
        if unsafe { (self.vk.create_pipeline_layout)(self.device, &plci, std::ptr::null(), &mut layout) } != VK_SUCCESS {
            unsafe { (self.vk.destroy_shader_module)(self.device, module, std::ptr::null()) };
            return false;
        }
        let sg_info = VkPipelineShaderStageRequiredSubgroupSizeCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_REQUIRED_SUBGROUP_SIZE_CREATE_INFO,
            p_next: std::ptr::null(),
            required_subgroup_size: required_subgroup_size.unwrap_or(32),
        };
        let stage_p_next = if required_subgroup_size.is_some() && self.caps.subgroup64 {
            (&raw const sg_info).cast()
        } else {
            std::ptr::null()
        };
        let cpci = VkComputePipelineCreateInfo {
            s_type: VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            stage: VkPipelineShaderStageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: stage_p_next,
                flags: 0,
                stage: VK_SHADER_STAGE_COMPUTE_BIT,
                module,
                name: c"main".as_ptr().cast(),
                specialization_info: std::ptr::null(),
            },
            layout,
            base_pipeline_handle: 0,
            base_pipeline_index: -1,
        };
        let mut pipeline = 0u64;
        let ok = unsafe {
            (self.vk.create_compute_pipelines)(self.device, 0, 1, &cpci, std::ptr::null(), &mut pipeline) == VK_SUCCESS
        };
        if !ok {
            unsafe {
                (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null());
                (self.vk.destroy_shader_module)(self.device, module, std::ptr::null());
            }
            return false;
        }
        let cbai = VkCommandBufferAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            command_pool: self.cmd_pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            command_buffer_count: 1,
        };
        let mut cmd = std::ptr::null_mut();
        let ran = unsafe {
            let mut good = (self.vk.alloc_cmd_bufs)(self.device, &cbai, &mut cmd) == VK_SUCCESS;
            if good {
                let bi = VkCommandBufferBeginInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                    p_next: std::ptr::null(),
                    flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                    inheritance_info: std::ptr::null(),
                };
                good = (self.vk.begin_cmd_buf)(cmd, &bi) == VK_SUCCESS;
            }
            if good {
                (self.vk.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
                if !push_constants.is_empty() {
                    (self.vk.cmd_push_constants)(
                        cmd,
                        layout,
                        VK_SHADER_STAGE_COMPUTE_BIT,
                        0,
                        (push_constants.len() * 4) as u32,
                        push_constants.as_ptr().cast(),
                    );
                }
                (self.vk.cmd_dispatch)(cmd, groups[0], groups[1], groups[2]);
                good = (self.vk.end_cmd_buf)(cmd) == VK_SUCCESS;
            }
            if good {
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
                good = (self.vk.queue_submit)(self.queue, 1, &si, 0) == VK_SUCCESS
                    && (self.vk.queue_wait_idle)(self.queue) == VK_SUCCESS;
            }
            (self.vk.destroy_pipeline)(self.device, pipeline, std::ptr::null());
            (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null());
            (self.vk.destroy_shader_module)(self.device, module, std::ptr::null());
            good
        };
        ran
    }
}

impl Drop for VkContext {
    fn drop(&mut self) {
        unsafe {
            (self.vk.destroy_cmd_pool)(self.device, self.cmd_pool, std::ptr::null());
            (self.vk.destroy_device)(self.device, std::ptr::null());
            (self.vk.destroy_instance)(self.instance, std::ptr::null());
        }
    }
}

/// Native Vulkan `2^40`-byte sparse buffer implementing [`GpuMemoryBackend`]
/// with a single 64-bit BDA base pointer and batched `vkQueueBindSparse`.
pub struct VkSparseBackend<'a> {
    ctx: &'a VkContext,
    buffer: u64,
    pub bda_base: u64,
    mem_type: u32,
    state: Mutex<SparseState>,
}

struct SparseState {
    mapped: HashMap<u32, (usize, u32)>,
    free: Vec<Vec<u32>>,
    heaps: Vec<u64>,
    max_heaps: usize,
    pending: Vec<VkSparseMemoryBind>,
}

impl<'a> VkSparseBackend<'a> {
    pub fn new(ctx: &'a VkContext, caps: &Caps) -> Option<Self> {
        if !ctx.caps.sparse_residency_buffer || !ctx.caps.buffer_device_address {
            return None;
        }
        let bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: VK_BUFFER_CREATE_SPARSE_BINDING_BIT | VK_BUFFER_CREATE_SPARSE_RESIDENCY_BIT,
            size: ADDRESS_SPAN,
            usage: VK_BUFFER_USAGE_STORAGE_BUFFER_BIT
                | VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT
                | VK_BUFFER_USAGE_TRANSFER_SRC_BIT
                | VK_BUFFER_USAGE_TRANSFER_DST_BIT,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            queue_family_indices: std::ptr::null(),
        };
        let mut buffer = 0u64;
        if unsafe { (ctx.vk.create_buffer)(ctx.device, &bci, std::ptr::null(), &mut buffer) } != VK_SUCCESS {
            return None;
        }
        let mut reqs = VkMemoryRequirements::default();
        unsafe { (ctx.vk.get_buf_mem_reqs)(ctx.device, buffer, &mut reqs) };
        let mem_type = ctx.find_memory_type(reqs.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)?;
        let bdai = VkBufferDeviceAddressInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO,
            p_next: std::ptr::null(),
            buffer,
        };
        let bda_base = unsafe { (ctx.vk.get_bda)(ctx.device, &bdai) };
        let budget = memory_plan(caps).budget;
        let max_heaps = ((budget / 2) / (u64::from(CHUNK_TILES) * TILE_SIZE)).max(1) as usize;
        Some(Self {
            ctx,
            buffer,
            bda_base,
            mem_type,
            state: Mutex::new(SparseState {
                mapped: HashMap::new(),
                free: Vec::new(),
                heaps: Vec::new(),
                max_heaps,
                pending: Vec::new(),
            }),
        })
    }

    fn alloc_chunk(&self) -> Option<u64> {
        let flags_info = VkMemoryAllocateFlagsInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
            p_next: std::ptr::null(),
            flags: VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT,
            device_mask: 0,
        };
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&raw const flags_info).cast(),
            allocation_size: u64::from(CHUNK_TILES) * TILE_SIZE,
            memory_type_index: self.mem_type,
        };
        let mut mem = 0u64;
        if unsafe { (self.ctx.vk.alloc_mem)(self.ctx.device, &mai, std::ptr::null(), &mut mem) } == VK_SUCCESS {
            Some(mem)
        } else {
            None
        }
    }
}

impl Drop for VkSparseBackend<'_> {
    fn drop(&mut self) {
        let s = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        unsafe {
            (self.ctx.vk.destroy_buffer)(self.ctx.device, self.buffer, std::ptr::null());
            for &mem in &s.heaps {
                (self.ctx.vk.free_mem)(self.ctx.device, mem, std::ptr::null());
            }
        }
    }
}

impl GpuMemoryBackend for VkSparseBackend<'_> {
    fn map_pages(&self, base_addr: u64, pages: usize, _home: PageHome) -> bool {
        if pages == 0 {
            return true;
        }
        let Some(end) = base_addr.checked_add(pages as u64 * PAGE_SIZE) else {
            return false;
        };
        if end > ADDRESS_SPAN {
            return false;
        }
        let first = (base_addr / PAGE_SIZE) as u32;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..pages as u32 {
            let tile = first + i;
            if s.mapped.contains_key(&tile) {
                continue;
            }
            let (heap_idx, heap_tile) = if let Some(h) = s.free.iter().position(|f| !f.is_empty()) {
                (h, s.free[h].pop().unwrap())
            } else if s.heaps.len() < s.max_heaps {
                let Some(mem) = self.alloc_chunk() else {
                    return false;
                };
                s.heaps.push(mem);
                s.free.push((1..CHUNK_TILES).rev().collect());
                (s.heaps.len() - 1, 0)
            } else {
                return false;
            };
            let mem = s.heaps[heap_idx];
            s.mapped.insert(tile, (heap_idx, heap_tile));
            s.pending.push(VkSparseMemoryBind {
                resource_offset: u64::from(tile) * TILE_SIZE,
                size: TILE_SIZE,
                memory: mem,
                memory_offset: u64::from(heap_tile) * TILE_SIZE,
                flags: 0,
            });
        }
        true
    }

    fn unmap_pages(&self, base_addr: u64, pages: usize) -> bool {
        if pages == 0 {
            return true;
        }
        let Some(end) = base_addr.checked_add(pages as u64 * PAGE_SIZE) else {
            return false;
        };
        if end > ADDRESS_SPAN {
            return false;
        }
        let first = (base_addr / PAGE_SIZE) as u32;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..pages as u32 {
            let tile = first + i;
            if let Some((heap_idx, heap_tile)) = s.mapped.remove(&tile) {
                s.free[heap_idx].push(heap_tile);
                s.pending.push(VkSparseMemoryBind {
                    resource_offset: u64::from(tile) * TILE_SIZE,
                    size: TILE_SIZE,
                    memory: 0,
                    memory_offset: 0,
                    flags: 0,
                });
            }
        }
        true
    }

    fn flush_mappings(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.pending.is_empty() {
            return;
        }
        let binds = std::mem::take(&mut s.pending);
        let buf_bind = VkSparseBufferMemoryBindInfo {
            buffer: self.buffer,
            bind_count: binds.len() as u32,
            binds: binds.as_ptr(),
        };
        let bsi = VkBindSparseInfo {
            s_type: VK_STRUCTURE_TYPE_BIND_SPARSE_INFO,
            p_next: std::ptr::null(),
            wait_sem_count: 0,
            wait_sems: std::ptr::null(),
            buffer_bind_count: 1,
            buffer_binds: &buf_bind,
            image_opaque_bind_count: 0,
            image_opaque_binds: std::ptr::null(),
            image_bind_count: 0,
            image_binds: std::ptr::null(),
            signal_sem_count: 0,
            signal_sems: std::ptr::null(),
        };
        unsafe {
            let _ = (self.ctx.vk.queue_bind_sparse)(self.ctx.queue, 1, &bsi, 0);
            let _ = (self.ctx.vk.queue_wait_idle)(self.ctx.queue);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_vulkan_dispatches_direct_spirv_bda_shader() {
        let Some(ctx) = VkContext::new() else {
            return; // no native Vulkan 1.3+ GPU here
        };
        assert!(ctx.caps.buffer_device_address);

        // Compile GFX10 `dst[tid] = src[tid] + 1` straight to SPIR-V 1.5 (zero DXIL).
        let gfx10_words: &[u32] = &[
            (0x1a << 25) | (1 << 17) | (0 << 9) | 130,
            (0b110111 << 26) | (0x0c << 18) | (2 << 14),
            (2 << 24) | (0 << 16) | 1,
            (0x25 << 25) | (2 << 17) | (2 << 9) | 129,
            (0b110111 << 26) | (0x1c << 18) | (2 << 14),
            (2 << 16) | (2 << 8) | 1,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        let mut code = Vec::with_capacity(gfx10_words.len() * 4);
        for &w in gfx10_words {
            code.extend_from_slice(&w.to_le_bytes());
        }
        let prog = victory_shader::ir::build(&code, false, 16).expect("valid SSA IR");
        let spv = victory_shader::emit::spirv::emit_compute_bda(&prog, [64, 1, 1]).expect("valid SPIR-V");

        let src = ctx.alloc_host_bda_buffer(256).expect("src BDA buffer");
        let dst = ctx.alloc_host_bda_buffer(256).expect("dst BDA buffer");
        let input: Vec<u32> = (0..64).map(|i| 100 + i).collect();
        let input_bytes: Vec<u8> = input.iter().flat_map(|x| x.to_le_bytes()).collect();
        assert!(ctx.write_buffer(&src, &input_bytes));
        assert!(ctx.write_buffer(&dst, &[0u8; 256]));

        let mut push = [0u32; 16];
        push[0] = src.bda as u32;
        push[1] = (src.bda >> 32) as u32;
        push[2] = dst.bda as u32;
        push[3] = (dst.bda >> 32) as u32;

        assert!(ctx.dispatch_spirv_bda(&spv.words, &push, [1, 1, 1]));

        let mut out_bytes = [0u8; 256];
        assert!(ctx.read_buffer(&dst, &mut out_bytes));
        for i in 0..64 {
            let got = u32::from_le_bytes(out_bytes[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(got, 101 + i as u32, "lane {i} mismatch");
        }
        ctx.free_buffer(src);
        ctx.free_buffer(dst);

        // Also exercise the 2^40 native Vulkan sparse buffer if supported.
        if ctx.caps.sparse_residency_buffer {
            let dummy_caps = crate::caps::reference::amd_rdna2_vkd3d();
            let sparse = VkSparseBackend::new(&ctx, &dummy_caps).expect("sparse 2^40 buffer");
            assert!(sparse.bda_base != 0);
            assert!(sparse.map_pages(8u64 << 30, 2, PageHome::DeviceVram));
            sparse.flush_mappings();
            assert!(sparse.unmap_pages(8u64 << 30, 2));
            sparse.flush_mappings();
        }
    }

    #[test]
    fn native_vulkan_executes_wave64_loop_smem_lds_and_atomic_shader() {
        let Some(ctx) = VkContext::new() else {
            return;
        };
        let words: &[u32] = &[
            (0b111101 << 26) | (0x00 << 18) | (6 << 6) | 2,
            125 << 25,
            (0b0111111 << 25) | (2 << 17) | (0x01 << 9) | 128,
            (0x25 << 25) | (2 << 17) | (2 << 9) | 256,
            (0b10 << 30) | (0x01 << 23) | (6 << 16) | (129 << 8) | 6,
            (0b1011_1111_0 << 23) | (0x08 << 16) | (128 << 8) | 6,
            (0b1011_1111_1 << 23) | (0x05 << 16) | 0xfffc,
            (0x1a << 25) | (1 << 17) | (0 << 9) | 130,
            (0b110110 << 26) | (0x0d << 18),
            (2 << 8) | 1,
            (0b1011_1111_1 << 23) | (0x0a << 16),
            (0b110110 << 26) | (0x36 << 18),
            (3 << 24) | 1,
            (0b110111 << 26) | (0x1c << 18) | (2 << 14),
            (0 << 16) | (3 << 8) | 1,
            (0b0111111 << 25) | (4 << 17) | (0x01 << 9) | 128,
            (0b110111 << 26) | (0x32 << 18) | (2 << 14),
            (2 << 16) | (3 << 8) | 4,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        let mut code = Vec::with_capacity(words.len() * 4);
        for &w in words {
            code.extend_from_slice(&w.to_le_bytes());
        }
        let prog = victory_shader::ir::build(&code, true, 16).expect("valid wave64 SSA IR");
        let spv = victory_shader::emit::spirv::emit_compute_bda(&prog, [64, 1, 1]).expect("valid SPIR-V");

        let dst = ctx.alloc_host_bda_buffer(256).expect("dst BDA buffer");
        let counter = ctx.alloc_host_bda_buffer(16).expect("counter BDA buffer");
        let params = ctx.alloc_host_bda_buffer(16).expect("params BDA buffer");
        assert!(ctx.write_buffer(&dst, &[0u8; 256]));
        assert!(ctx.write_buffer(&counter, &[0u8; 16]));
        assert!(ctx.write_buffer(&params, &5u32.to_le_bytes()));

        let mut push = [0u32; 16];
        push[0] = dst.bda as u32;
        push[1] = (dst.bda >> 32) as u32;
        push[2] = counter.bda as u32;
        push[3] = (counter.bda >> 32) as u32;
        push[4] = params.bda as u32;
        push[5] = (params.bda >> 32) as u32;

        assert!(ctx.dispatch_spirv_bda_with_subgroup(&spv.words, &push, [1, 1, 1], spv.required_subgroup_size));

        let mut out_dst = [0u8; 256];
        let mut out_cnt = [0u8; 16];
        assert!(ctx.read_buffer(&dst, &mut out_dst));
        assert!(ctx.read_buffer(&counter, &mut out_cnt));
        for i in 0..64 {
            let got = u32::from_le_bytes(out_dst[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(got, 5 * i as u32, "lane {i} loop+LDS result mismatch");
        }
        let total = u32::from_le_bytes(out_cnt[0..4].try_into().unwrap());
        assert_eq!(total, 5 * (63 * 64 / 2), "global_atomic_add sum mismatch");

        ctx.free_buffer(dst);
        ctx.free_buffer(counter);
        ctx.free_buffer(params);
    }
}
