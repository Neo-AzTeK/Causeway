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
use std::sync::{Mutex, OnceLock};

#[path = "vk_swapchain.rs"]
mod swapchain;

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

use crate::caps::{BackendKind, Caps, TITLE_ADDRESS_BITS, VulkanCaps, backend_plan, memory_plan};
use crate::vmm::{GpuMemoryBackend, PAGE_SIZE, PageHome};

pub const TILE_SIZE: u64 = 64 * 1024;
pub const CHUNK_TILES: u32 = 1024;
pub const ADDRESS_SPAN: u64 = 1u64 << TITLE_ADDRESS_BITS;

// Vulkan constants (ABI-stable across Vulkan 1.3 / 1.4).
const VK_SUCCESS: i32 = 0;
pub(crate) const VK_TIMEOUT: i32 = 2;
const VK_API_VERSION_1_3: u32 = (1 << 22) | (3 << 12);

/// How long the one-shot fence is waited on before draining the queue
/// instead: a submit that failed never signals it, and an unbounded wait
/// would hang the next one-shot op forever.
const ONESHOT_WAIT: u64 = 5 * 1_000_000_000;

/// The native Vulkan graphics descriptor set holds this many sampled images
/// (bindings `0..N-1`) and samplers (bindings `N..2N-1`), plus one storage
/// image at binding `2N`. A draw that references more distinct textures than
/// `min(N, maxPerStageDescriptorSampledImages)` falls back to D3D12.
pub const GRAPHICS_MAX_SAMPLED_IMAGES: u32 = 16;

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
const VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO: u32 = 19;
const VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO: u32 = 20;
const VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO: u32 = 22;
const VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO: u32 = 23;
const VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO: u32 = 24;
const VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO: u32 = 25;
const VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO: u32 = 26;
const VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO: u32 = 27;
const VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO: u32 = 28;
const VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO: u32 = 29;
const VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO: u32 = 14;
const VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO: u32 = 15;
const VK_STRUCTURE_TYPE_RENDERING_INFO: u32 = 1_000_044_000;
const VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO: u32 = 1_000_044_001;
const VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO: u32 = 1_000_044_002;
const VK_PIPELINE_BIND_POINT_GRAPHICS: u32 = 0;
const VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL: u32 = 2;
const VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL: u32 = 3;
const VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL: u32 = 5;
const VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL: u32 = 6;
const VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL: u32 = 7;
const VK_IMAGE_LAYOUT_GENERAL: u32 = 1;
const VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO: u32 = 31;
const VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER: u32 = 45;
const VK_PIPELINE_STAGE_ALL_COMMANDS_BIT: u32 = 0x10000;
const VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT: u32 = 0x400;
const VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT: u32 = 0x200;
const VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT: u32 = 0x100;
const VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_READ_BIT: u32 = 0x200;
const VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT: u32 = 0x400;
const VK_ACCESS_TRANSFER_READ_BIT: u32 = 0x800;
const VK_ACCESS_TRANSFER_WRITE_BIT: u32 = 0x1000;
const VK_ACCESS_SHADER_READ_BIT: u32 = 0x20;
const VK_ACCESS_SHADER_WRITE_BIT: u32 = 0x40;
const VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO: u32 = 32;
const VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO: u32 = 33;
const VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO: u32 = 34;
const VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET: u32 = 35;
const VK_DESCRIPTOR_TYPE_SAMPLER: u32 = 0;
const VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE: u32 = 2;
const VK_DESCRIPTOR_TYPE_STORAGE_IMAGE: u32 = 3;
const VK_SHADER_STAGE_ALL: u32 = 0x7fff_ffff;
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
const VK_STRUCTURE_TYPE_IMPORT_MEMORY_HOST_POINTER_INFO_EXT: u32 = 1_000_178_000;
const VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO: u32 = 1_000_072_000;
const VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO: u32 = 1_000_244_001;
const VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT: u32 = 0x80;

const VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU: u32 = 2;
const VK_QUEUE_COMPUTE_BIT: u32 = 0x2;
const VK_QUEUE_SPARSE_BINDING_BIT: u32 = 0x8;
const VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT: u32 = 0x1;
const VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT: u32 = 0x2;
const VK_MEMORY_PROPERTY_HOST_COHERENT_BIT: u32 = 0x4;
const VK_MEMORY_PROPERTY_HOST_CACHED_BIT: u32 = 0x8;
const VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT: u32 = 0x2;

const VK_BUFFER_CREATE_SPARSE_BINDING_BIT: u32 = 0x1;
const VK_BUFFER_CREATE_SPARSE_RESIDENCY_BIT: u32 = 0x2;
const VK_BUFFER_USAGE_TRANSFER_SRC_BIT: u32 = 0x1;
const VK_BUFFER_USAGE_TRANSFER_DST_BIT: u32 = 0x2;
const VK_BUFFER_USAGE_STORAGE_BUFFER_BIT: u32 = 0x20;
const VK_BUFFER_USAGE_INDEX_BUFFER_BIT: u32 = 0x40;
const VK_BUFFER_USAGE_VERTEX_BUFFER_BIT: u32 = 0x80;
const VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT: u32 = 0x0002_0000;
const VK_BUFFER_USAGE_RESOURCE_DESCRIPTOR_BUFFER_BIT_EXT: u32 = 0x0040_0000;
const VK_SHARING_MODE_EXCLUSIVE: u32 = 0;

const VK_SHADER_STAGE_VERTEX_BIT: u32 = 0x1;
const VK_SHADER_STAGE_FRAGMENT_BIT: u32 = 0x10;
const VK_SHADER_STAGE_COMPUTE_BIT: u32 = 0x20;
const VK_SHADER_STAGE_ALL_GRAPHICS: u32 = 0x1f;
const VK_IMAGE_CREATE_SPARSE_BINDING_BIT: u32 = 0x1;
const VK_IMAGE_CREATE_SPARSE_RESIDENCY_BIT: u32 = 0x2;
const VK_IMAGE_TYPE_2D: u32 = 1;
const VK_IMAGE_USAGE_TRANSFER_SRC_BIT: u32 = 0x1;
const VK_IMAGE_USAGE_TRANSFER_DST_BIT: u32 = 0x2;
const VK_IMAGE_USAGE_SAMPLED_BIT: u32 = 0x4;
const VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT: u32 = 0x10;
const VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT: u32 = 0x20;
const VK_IMAGE_ASPECT_COLOR_BIT: u32 = 0x1;
const VK_IMAGE_ASPECT_DEPTH_BIT: u32 = 0x2;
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

/// The prefix of `VkPhysicalDeviceLimits` up to `maxDescriptorSetSampledImages`,
/// read from the opaque `_limits_and_sparse` blob. Field order is the Vulkan
/// ABI: 11 `u32`, two `VkDeviceSize` (8 bytes each), then the descriptor counts.
#[repr(C)]
#[derive(Clone, Copy)]
struct VkPhysicalDeviceLimitsPrefix {
    _first: [u32; 11],
    buffer_image_granularity: u64,
    sparse_address_space_size: u64,
    max_bound_descriptor_sets: u32,
    max_per_stage_descriptor_samplers: u32,
    max_per_stage_descriptor_uniform_buffers: u32,
    max_per_stage_descriptor_storage_buffers: u32,
    max_per_stage_descriptor_sampled_images: u32,
    max_per_stage_descriptor_storage_images: u32,
    max_per_stage_descriptor_input_attachments: u32,
    max_per_stage_resources: u32,
    max_descriptor_set_samplers: u32,
    max_descriptor_set_uniform_buffers: u32,
    max_descriptor_set_uniform_buffers_dynamic: u32,
    max_descriptor_set_storage_buffers: u32,
    max_descriptor_set_storage_buffers_dynamic: u32,
    max_descriptor_set_sampled_images: u32,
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

/// Positions of the `VkBool32` members this file reads or sets in the
/// feature structs below, counted from the first member in the order of
/// `vulkan_core.h` (`feat_tests` checks them against that order).
mod feat {
    // `VkPhysicalDeviceFeatures`
    pub(super) const SHADER_INT64: usize = 40;
    pub(super) const SPARSE_BINDING: usize = 44;
    pub(super) const SPARSE_RESIDENCY_BUFFER: usize = 45;
    pub(super) const SPARSE_RESIDENCY_IMAGE_2D: usize = 46;
    // `VkPhysicalDeviceVulkan12Features`
    pub(super) const BUFFER_DEVICE_ADDRESS: usize = 38;
    // `VkPhysicalDeviceVulkan13Features`
    pub(super) const SUBGROUP_SIZE_CONTROL: usize = 7;
    pub(super) const DYNAMIC_RENDERING: usize = 12;
}

#[repr(C)]
struct VkPhysicalDeviceFeatures {
    /// The 55 `VkBool32` members; index with [`feat`].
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
    /// The 47 `VkBool32` members; index with [`feat`].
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
    /// The 15 `VkBool32` members; index with [`feat`].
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
pub struct VkMemoryRequirements {
    pub size: u64,
    pub alignment: u64,
    pub memory_type_bits: u32,
}

#[repr(C)]
struct VkMappedMemoryRange {
    s_type: u32,
    p_next: *const c_void,
    memory: u64,
    offset: u64,
    size: u64,
}

const VK_STRUCTURE_TYPE_MAPPED_MEMORY_RANGE: u32 = 6;
const VK_WHOLE_SIZE: u64 = u64::MAX;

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
struct VkExternalMemoryBufferCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
struct VkImportMemoryHostPointerInfoEXT {
    s_type: u32,
    p_next: *const c_void,
    handle_type: u32,
    host_pointer: *mut c_void,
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
struct VkSparseImageOpaqueMemoryBindInfo {
    image: u64,
    bind_count: u32,
    binds: *const VkSparseMemoryBind,
}

#[repr(C)]
struct VkImageViewCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    image: u64,
    view_type: u32,
    format: u32,
    components: [u32; 4],
    aspect_mask: u32,
    base_mip_level: u32,
    level_count: u32,
    base_array_layer: u32,
    layer_count: u32,
}

#[repr(C)]
struct VkViewport {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    min_depth: f32,
    max_depth: f32,
}

#[repr(C)]
struct VkRect2D {
    offset: [i32; 2],
    extent: [u32; 2],
}

#[repr(C)]
struct VkRenderingAttachmentInfo {
    s_type: u32,
    p_next: *const c_void,
    image_view: u64,
    image_layout: u32,
    resolve_mode: u32,
    resolve_image_view: u64,
    resolve_image_layout: u32,
    load_op: u32,
    store_op: u32,
    clear_value: [f32; 4],
}

#[repr(C)]
struct VkRenderingInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    render_area: VkRect2D,
    layer_count: u32,
    view_mask: u32,
    color_attachment_count: u32,
    color_attachments: *const VkRenderingAttachmentInfo,
    depth_attachment: *const c_void,
    stencil_attachment: *const c_void,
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
struct VkImageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    image_type: u32,
    format: u32,
    extent: [u32; 3],
    mip_levels: u32,
    array_layers: u32,
    samples: u32,
    tiling: u32,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    queue_family_indices: *const u32,
    initial_layout: u32,
}

#[repr(C)]
struct VkPipelineRenderingCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    view_mask: u32,
    color_attachment_count: u32,
    color_attachment_formats: *const u32,
    depth_attachment_format: u32,
    stencil_attachment_format: u32,
}

#[repr(C)]
struct VkPipelineVertexInputStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    vertex_binding_description_count: u32,
    vertex_binding_descriptions: *const c_void,
    vertex_attribute_description_count: u32,
    vertex_attribute_descriptions: *const c_void,
}

#[repr(C)]
struct VkPipelineInputAssemblyStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    topology: u32,
    primitive_restart_enable: u32,
}

#[repr(C)]
struct VkPipelineViewportStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    viewport_count: u32,
    viewports: *const c_void,
    scissor_count: u32,
    scissors: *const c_void,
}

#[repr(C)]
struct VkPipelineRasterizationStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    depth_clamp_enable: u32,
    rasterizer_discard_enable: u32,
    polygon_mode: u32,
    cull_mode: u32,
    front_face: u32,
    depth_bias_enable: u32,
    depth_bias_constant_factor: f32,
    depth_bias_clamp: f32,
    depth_bias_slope_factor: f32,
    line_width: f32,
}

#[repr(C)]
struct VkPipelineMultisampleStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    rasterization_samples: u32,
    sample_shading_enable: u32,
    min_sample_shading: f32,
    sample_mask: *const u32,
    alpha_to_coverage_enable: u32,
    alpha_to_one_enable: u32,
}

#[repr(C)]
#[derive(Default, Copy, Clone)]
struct VkStencilOpState {
    fail_op: u32,
    pass_op: u32,
    depth_fail_op: u32,
    compare_op: u32,
    compare_mask: u32,
    write_mask: u32,
    reference: u32,
}

#[repr(C)]
struct VkPipelineDepthStencilStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    depth_test_enable: u32,
    depth_write_enable: u32,
    depth_compare_op: u32,
    depth_bounds_test_enable: u32,
    stencil_test_enable: u32,
    front: VkStencilOpState,
    back: VkStencilOpState,
    min_depth_bounds: f32,
    max_depth_bounds: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkImageSubresourceRange {
    aspect_mask: u32,
    base_mip_level: u32,
    level_count: u32,
    base_array_layer: u32,
    layer_count: u32,
}

#[repr(C)]
struct VkImageMemoryBarrier {
    s_type: u32,
    p_next: *const c_void,
    src_access_mask: u32,
    dst_access_mask: u32,
    old_layout: u32,
    new_layout: u32,
    src_queue_family_index: u32,
    dst_queue_family_index: u32,
    image: u64,
    subresource_range: VkImageSubresourceRange,
}

#[repr(C)]
struct VkImageSubresourceLayers {
    aspect_mask: u32,
    mip_level: u32,
    base_array_layer: u32,
    layer_count: u32,
}

#[repr(C)]
struct VkBufferImageCopy {
    buffer_offset: u64,
    buffer_row_length: u32,
    buffer_image_height: u32,
    image_subresource: VkImageSubresourceLayers,
    image_offset: [i32; 3],
    image_extent: [u32; 3],
}

#[repr(C)]
struct VkClearDepthStencilValue {
    depth: f32,
    stencil: u32,
}

#[repr(C)]
struct VkSamplerCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    mag_filter: u32,
    min_filter: u32,
    mipmap_mode: u32,
    address_mode_u: u32,
    address_mode_v: u32,
    address_mode_w: u32,
    mip_lod_bias: f32,
    anisotropy_enable: u32,
    max_anisotropy: f32,
    compare_enable: u32,
    compare_op: u32,
    min_lod: f32,
    max_lod: f32,
    border_color: u32,
    unnormalized_coordinates: u32,
}

#[repr(C)]
struct VkPipelineColorBlendAttachmentState {
    blend_enable: u32,
    src_color_blend_factor: u32,
    dst_color_blend_factor: u32,
    color_blend_op: u32,
    src_alpha_blend_factor: u32,
    dst_alpha_blend_factor: u32,
    alpha_blend_op: u32,
    color_write_mask: u32,
}

#[repr(C)]
struct VkPipelineColorBlendStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    logic_op_enable: u32,
    logic_op: u32,
    attachment_count: u32,
    attachments: *const VkPipelineColorBlendAttachmentState,
    blend_constants: [f32; 4],
}

#[repr(C)]
struct VkPipelineDynamicStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    dynamic_state_count: u32,
    dynamic_states: *const u32,
}

#[repr(C)]
struct VkGraphicsPipelineCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage_count: u32,
    stages: *const VkPipelineShaderStageCreateInfo,
    vertex_input_state: *const VkPipelineVertexInputStateCreateInfo,
    input_assembly_state: *const VkPipelineInputAssemblyStateCreateInfo,
    tessellation_state: *const c_void,
    viewport_state: *const VkPipelineViewportStateCreateInfo,
    rasterization_state: *const VkPipelineRasterizationStateCreateInfo,
    multisample_state: *const VkPipelineMultisampleStateCreateInfo,
    depth_stencil_state: *const c_void,
    color_blend_state: *const VkPipelineColorBlendStateCreateInfo,
    dynamic_state: *const VkPipelineDynamicStateCreateInfo,
    layout: u64,
    render_pass: u64,
    subpass: u32,
    base_pipeline_handle: u64,
    base_pipeline_index: i32,
}

#[repr(C)]
struct VkDescriptorSetLayoutBinding {
    binding: u32,
    descriptor_type: u32,
    descriptor_count: u32,
    stage_flags: u32,
    immutable_samplers: *const u64,
}

#[repr(C)]
struct VkDescriptorSetLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    binding_count: u32,
    bindings: *const VkDescriptorSetLayoutBinding,
}

#[repr(C)]
struct VkDescriptorPoolSize {
    descriptor_type: u32,
    descriptor_count: u32,
}

#[repr(C)]
struct VkDescriptorPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    max_sets: u32,
    pool_size_count: u32,
    pool_sizes: *const VkDescriptorPoolSize,
}

#[repr(C)]
struct VkDescriptorSetAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    descriptor_pool: u64,
    descriptor_set_count: u32,
    set_layouts: *const u64,
}

#[repr(C)]
struct VkDescriptorImageInfo {
    sampler: u64,
    image_view: u64,
    image_layout: u32,
}

#[repr(C)]
struct VkWriteDescriptorSet {
    s_type: u32,
    p_next: *const c_void,
    dst_set: u64,
    dst_binding: u32,
    dst_array_element: u32,
    descriptor_count: u32,
    descriptor_type: u32,
    image_info: *const VkDescriptorImageInfo,
    buffer_info: *const c_void,
    texel_buffer_view: *const u64,
}

#[repr(C)]
struct VkFenceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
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
type FnBindImgMem = unsafe extern "system" fn(*mut c_void, u64, u64, u64) -> i32;
type FnMapMem = unsafe extern "system" fn(*mut c_void, u64, u64, u64, u32, *mut *mut c_void) -> i32;
type FnUnmapMem = unsafe extern "system" fn(*mut c_void, u64);
type FnInvalidateMappedMemoryRanges =
    unsafe extern "system" fn(*mut c_void, u32, *const VkMappedMemoryRange) -> i32;
type FnGetBda = unsafe extern "system" fn(*mut c_void, *const VkBufferDeviceAddressInfo) -> u64;
type FnQueueBindSparse = unsafe extern "system" fn(*mut c_void, u32, *const VkBindSparseInfo, u64) -> i32;
type FnQueueWaitIdle = unsafe extern "system" fn(*mut c_void) -> i32;
type FnCreateFence = unsafe extern "system" fn(*mut c_void, *const VkFenceCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyFence = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnWaitForFences = unsafe extern "system" fn(*mut c_void, u32, *const u64, u32, u64) -> i32;
type FnResetFences = unsafe extern "system" fn(*mut c_void, u32, *const u64) -> i32;
type FnCreateShaderModule = unsafe extern "system" fn(*mut c_void, *const VkShaderModuleCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyShaderModule = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnCreateDescriptorSetLayout = unsafe extern "system" fn(*mut c_void, *const VkDescriptorSetLayoutCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyDescriptorSetLayout = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnCreateDescriptorPool = unsafe extern "system" fn(*mut c_void, *const VkDescriptorPoolCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyDescriptorPool = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnAllocateDescriptorSets = unsafe extern "system" fn(*mut c_void, *const VkDescriptorSetAllocateInfo, *mut u64) -> i32;
type FnResetDescriptorPool = unsafe extern "system" fn(*mut c_void, u64, u32) -> i32;
type FnUpdateDescriptorSets = unsafe extern "system" fn(*mut c_void, u32, *const VkWriteDescriptorSet, u32, *const c_void);
type FnCmdBindDescriptorSets = unsafe extern "system" fn(*mut c_void, u32, u64, u32, u32, *const u64, u32, *const u32);
type FnCreatePipelineLayout = unsafe extern "system" fn(*mut c_void, *const VkPipelineLayoutCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyPipelineLayout = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnCreateComputePipelines = unsafe extern "system" fn(*mut c_void, u64, u32, *const VkComputePipelineCreateInfo, *const c_void, *mut u64) -> i32;
type FnCreateGraphicsPipelines = unsafe extern "system" fn(*mut c_void, u64, u32, *const VkGraphicsPipelineCreateInfo, *const c_void, *mut u64) -> i32;
type FnCreateImage = unsafe extern "system" fn(*mut c_void, *const VkImageCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyImage = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnGetImgMemReqs = unsafe extern "system" fn(*mut c_void, u64, *mut VkMemoryRequirements);
type FnCreateImageView = unsafe extern "system" fn(*mut c_void, *const VkImageViewCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroyImageView = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
type FnCmdBeginRendering = unsafe extern "system" fn(*mut c_void, *const VkRenderingInfo);
type FnCmdEndRendering = unsafe extern "system" fn(*mut c_void);
type FnCmdSetViewport = unsafe extern "system" fn(*mut c_void, u32, u32, *const VkViewport);
type FnCmdSetScissor = unsafe extern "system" fn(*mut c_void, u32, u32, *const VkRect2D);
type FnCmdDraw = unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32);
type FnCmdDrawIndexed = unsafe extern "system" fn(*mut c_void, u32, u32, u32, i32, u32);
type FnCmdBindIndexBuffer = unsafe extern "system" fn(*mut c_void, u64, u64, u32);
type FnCmdBindVertexBuffers = unsafe extern "system" fn(*mut c_void, u32, u32, *const u64, *const u64);
type FnCmdPipelineBarrier = unsafe extern "system" fn(
    *mut c_void,
    u32,
    u32,
    u32,
    u32,
    *const c_void,
    u32,
    *const c_void,
    u32,
    *const VkImageMemoryBarrier,
);
type FnCmdCopyImageToBuffer = unsafe extern "system" fn(*mut c_void, u64, u32, u64, u32, *const VkBufferImageCopy);
type FnCmdClearDepthStencilImage = unsafe extern "system" fn(*mut c_void, u64, u32, *const VkClearDepthStencilValue, u32, *const VkImageSubresourceRange);
type FnCmdCopyBufferToImage = unsafe extern "system" fn(*mut c_void, u64, u64, u32, u32, *const VkBufferImageCopy);
type FnCreateSampler = unsafe extern "system" fn(*mut c_void, *const VkSamplerCreateInfo, *const c_void, *mut u64) -> i32;
type FnDestroySampler = unsafe extern "system" fn(*mut c_void, u64, *const c_void);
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
    get_instance_proc_addr: unsafe extern "system" fn(*mut c_void, *const i8) -> *const c_void,
    get_device_proc_addr: unsafe extern "system" fn(*mut c_void, *const i8) -> *const c_void,
    create_buffer: FnCreateBuffer,
    destroy_buffer: FnDestroyBuffer,
    get_buf_mem_reqs: FnGetBufMemReqs,
    alloc_mem: FnAllocMem,
    free_mem: FnFreeMem,
    bind_buf_mem: FnBindBufMem,
    bind_img_mem: FnBindImgMem,
    map_mem: FnMapMem,
    unmap_mem: FnUnmapMem,
    invalidate_mapped_memory_ranges: FnInvalidateMappedMemoryRanges,
    get_bda: FnGetBda,
    queue_bind_sparse: FnQueueBindSparse,
    queue_wait_idle: FnQueueWaitIdle,
    create_fence: FnCreateFence,
    destroy_fence: FnDestroyFence,
    wait_for_fences: FnWaitForFences,
    reset_fences: FnResetFences,
    create_shader_module: FnCreateShaderModule,
    destroy_shader_module: FnDestroyShaderModule,
    create_descriptor_set_layout: FnCreateDescriptorSetLayout,
    destroy_descriptor_set_layout: FnDestroyDescriptorSetLayout,
    create_descriptor_pool: FnCreateDescriptorPool,
    destroy_descriptor_pool: FnDestroyDescriptorPool,
    alloc_descriptor_sets: FnAllocateDescriptorSets,
    reset_descriptor_pool: FnResetDescriptorPool,
    update_descriptor_sets: FnUpdateDescriptorSets,
    cmd_bind_descriptor_sets: FnCmdBindDescriptorSets,
    create_pipeline_layout: FnCreatePipelineLayout,
    destroy_pipeline_layout: FnDestroyPipelineLayout,
    create_compute_pipelines: FnCreateComputePipelines,
    create_graphics_pipelines: FnCreateGraphicsPipelines,
    create_image: FnCreateImage,
    destroy_image: FnDestroyImage,
    get_img_mem_reqs: FnGetImgMemReqs,
    create_image_view: FnCreateImageView,
    destroy_image_view: FnDestroyImageView,
    cmd_begin_rendering: FnCmdBeginRendering,
    cmd_end_rendering: FnCmdEndRendering,
    cmd_set_viewport: FnCmdSetViewport,
    cmd_set_scissor: FnCmdSetScissor,
    cmd_draw: FnCmdDraw,
    cmd_draw_indexed: FnCmdDrawIndexed,
    cmd_bind_index_buffer: FnCmdBindIndexBuffer,
    cmd_bind_vertex_buffers: FnCmdBindVertexBuffers,
    cmd_pipeline_barrier: FnCmdPipelineBarrier,
    cmd_copy_image_to_buffer: FnCmdCopyImageToBuffer,
    cmd_blit_image: unsafe extern "system" fn(*mut c_void, u64, u32, u64, u32, u32, *const c_void, u32),
    cmd_copy_buffer_to_image: FnCmdCopyBufferToImage,
    cmd_clear_depth_stencil_image: FnCmdClearDepthStencilImage,
    create_sampler: FnCreateSampler,
    destroy_sampler: FnDestroySampler,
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
                get_instance_proc_addr: sym(lib, c"vkGetInstanceProcAddr")?,
                get_device_proc_addr: sym(lib, c"vkGetDeviceProcAddr")?,
                create_buffer: sym(lib, c"vkCreateBuffer")?,
                destroy_buffer: sym(lib, c"vkDestroyBuffer")?,
                get_buf_mem_reqs: sym(lib, c"vkGetBufferMemoryRequirements")?,
                alloc_mem: sym(lib, c"vkAllocateMemory")?,
                free_mem: sym(lib, c"vkFreeMemory")?,
                bind_buf_mem: sym(lib, c"vkBindBufferMemory")?,
                bind_img_mem: sym(lib, c"vkBindImageMemory")?,
                map_mem: sym(lib, c"vkMapMemory")?,
                unmap_mem: sym(lib, c"vkUnmapMemory")?,
                invalidate_mapped_memory_ranges: sym(lib, c"vkInvalidateMappedMemoryRanges")?,
                get_bda: sym(lib, c"vkGetBufferDeviceAddress")?,
                queue_bind_sparse: sym(lib, c"vkQueueBindSparse")?,
                queue_wait_idle: sym(lib, c"vkQueueWaitIdle")?,
                create_fence: sym(lib, c"vkCreateFence")?,
                destroy_fence: sym(lib, c"vkDestroyFence")?,
                wait_for_fences: sym(lib, c"vkWaitForFences")?,
                reset_fences: sym(lib, c"vkResetFences")?,
                create_shader_module: sym(lib, c"vkCreateShaderModule")?,
                destroy_shader_module: sym(lib, c"vkDestroyShaderModule")?,
                create_descriptor_set_layout: sym(lib, c"vkCreateDescriptorSetLayout")?,
                destroy_descriptor_set_layout: sym(lib, c"vkDestroyDescriptorSetLayout")?,
                create_descriptor_pool: sym(lib, c"vkCreateDescriptorPool")?,
                destroy_descriptor_pool: sym(lib, c"vkDestroyDescriptorPool")?,
                alloc_descriptor_sets: sym(lib, c"vkAllocateDescriptorSets")?,
                reset_descriptor_pool: sym(lib, c"vkResetDescriptorPool")?,
                update_descriptor_sets: sym(lib, c"vkUpdateDescriptorSets")?,
                cmd_bind_descriptor_sets: sym(lib, c"vkCmdBindDescriptorSets")?,
                create_pipeline_layout: sym(lib, c"vkCreatePipelineLayout")?,
                destroy_pipeline_layout: sym(lib, c"vkDestroyPipelineLayout")?,
                create_compute_pipelines: sym(lib, c"vkCreateComputePipelines")?,
                create_graphics_pipelines: sym(lib, c"vkCreateGraphicsPipelines")?,
                create_image: sym(lib, c"vkCreateImage")?,
                destroy_image: sym(lib, c"vkDestroyImage")?,
                get_img_mem_reqs: sym(lib, c"vkGetImageMemoryRequirements")?,
                create_image_view: sym(lib, c"vkCreateImageView")?,
                destroy_image_view: sym(lib, c"vkDestroyImageView")?,
                cmd_begin_rendering: sym(lib, c"vkCmdBeginRendering")?,
                cmd_end_rendering: sym(lib, c"vkCmdEndRendering")?,
                cmd_set_viewport: sym(lib, c"vkCmdSetViewport")?,
                cmd_set_scissor: sym(lib, c"vkCmdSetScissor")?,
                cmd_draw: sym(lib, c"vkCmdDraw")?,
                cmd_draw_indexed: sym(lib, c"vkCmdDrawIndexed")?,
                cmd_bind_index_buffer: sym(lib, c"vkCmdBindIndexBuffer")?,
                cmd_bind_vertex_buffers: sym(lib, c"vkCmdBindVertexBuffers")?,
                cmd_pipeline_barrier: sym(lib, c"vkCmdPipelineBarrier")?,
                cmd_copy_image_to_buffer: sym(lib, c"vkCmdCopyImageToBuffer")?,
                cmd_blit_image: sym(lib, c"vkCmdBlitImage")?,
                cmd_copy_buffer_to_image: sym(lib, c"vkCmdCopyBufferToImage")?,
                cmd_clear_depth_stencil_image: sym(lib, c"vkCmdClearDepthStencilImage")?,
                create_sampler: sym(lib, c"vkCreateSampler")?,
                destroy_sampler: sym(lib, c"vkDestroySampler")?,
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
            buffer_device_address: f12.f[feat::BUFFER_DEVICE_ADDRESS] != 0,
            sparse_residency_buffer: feats2.features.f[feat::SPARSE_BINDING] != 0
                && feats2.features.f[feat::SPARSE_RESIDENCY_BUFFER] != 0,
            sparse_residency_image_2d: feats2.features.f[feat::SPARSE_BINDING] != 0
                && feats2.features.f[feat::SPARSE_RESIDENCY_IMAGE_2D] != 0,
            descriptor_buffer: has_ext("VK_EXT_descriptor_buffer"),
            subgroup64: f13.f[feat::SUBGROUP_SIZE_CONTROL] != 0 && sg.min_subgroup_size <= 64 && sg.max_subgroup_size >= 64,
            memory_budget: has_ext("VK_EXT_memory_budget"),
            native_swizzle: false,
            external_memory_host: has_ext("VK_EXT_external_memory_host"),
            max_per_stage_descriptor_sampled_images: {
                // `_limits_and_sparse` starts at props+292; C's `limits` starts
                // at props+296 (4 bytes padding to align the 8-byte members).
                let lim: VkPhysicalDeviceLimitsPrefix = unsafe {
                    std::ptr::read_unaligned(props2.props._limits_and_sparse.as_ptr().add(4).cast())
                };
                lim.max_per_stage_descriptor_sampled_images
            },
            max_descriptor_set_sampled_images: {
                let lim: VkPhysicalDeviceLimitsPrefix = unsafe {
                    std::ptr::read_unaligned(props2.props._limits_and_sparse.as_ptr().add(4).cast())
                };
                lim.max_descriptor_set_sampled_images
            },
            max_per_stage_descriptor_storage_images: {
                let lim: VkPhysicalDeviceLimitsPrefix = unsafe {
                    std::ptr::read_unaligned(props2.props._limits_and_sparse.as_ptr().add(4).cast())
                };
                lim.max_per_stage_descriptor_storage_images
            },
        };
        let discrete = props2.props.device_type == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU;
        if best.is_none() || (discrete && !best.as_ref().unwrap().2) {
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
    layout: u64,
    pipeline: u64,
}

#[derive(Default)]
struct PendingBatch {
    recording: bool,
    dispatches: usize,
    uavs: Vec<(u64, usize)>,
}

/// Live native Vulkan 1.3+ compute + sparse-memory device context.
/// Native swapchain state (Stage 2 D3D12 eviction).
pub(crate) struct SwapchainState {
    surface: u64,
    swapchain: u64,
    width: u32,
    height: u32,
    format: u32,
    images: Vec<u64>,
    /// One image view per `images` entry, made at creation and kept for the
    /// swapchain's life: the composite allocates no view per present, and a
    /// wedged submission still finds its view alive (none is ever destroyed
    /// under it).
    views: Vec<u64>,
    acquire_sem: u64,
    present_sem: u64,
    fence: u64,
    hwnd: *mut c_void,
}

/// A cached native image: (image, memory, view, width, height, vk_format).
type NativeImage = (u64, u64, u64, u32, u32, u32);

pub struct VkContext {
    vk: VkLoader,
    instance: *mut c_void,
    phys_dev: *mut c_void,
    device: *mut c_void,
    queue: *mut c_void,
    cmd_pool: u64,
    graphics_cmd_pool: u64,
    compute_cmd_pool: u64,
    batch_fence: u64,
    /// Fence signaled by every one-shot submit that uses `reusable_cmd`;
    /// re-armed (waited + reset) before each re-begin of that command buffer so
    /// it is never re-recorded while pending, without draining the queue.
    oneshot_fence: u64,
    default_set_layout: u64,
    default_desc_pool: u64,
    default_desc_set: u64,
    /// The descriptor set bound for the current draw/dispatch in the batch;
    /// a fresh one is allocated per draw from `default_desc_pool` so per-draw
    /// image writes do not clobber each other.
    current_desc_set: crate::vklock::NativeMutex<u64>,
    default_sampler: u64,
    reusable_cmd: crate::vklock::NativeMutex<*mut c_void>,
    graphics_cmd: crate::vklock::NativeMutex<*mut c_void>,
    compute_cmd: crate::vklock::NativeMutex<*mut c_void>,
    queue_lock: crate::vklock::NativeMutex<()>,
    pending_graphics: crate::vklock::NativeMutex<bool>,
    pending_batch: crate::vklock::NativeMutex<PendingBatch>,
    /// Per-render-target dirty generation, bumped on every clear/graphics/compute
    /// write, so `present()` can skip the 4K readback on unchanged planes.
    rt_dirty: crate::vklock::NativeMutex<HashMap<usize, u64>>,
    /// Persistent HOST_CACHED readback staging buffer (buffer, memory, mapped
    /// ptr, capacity, coherent) reused across `readback_render_target` calls so
    /// the 33 MB 4K readback is a cached memcpy, not a fresh WC alloc each frame.
    readback_staging: crate::vklock::NativeMutex<Option<(u64, u64, *mut c_void, u64, bool)>>,
    /// Native Vulkan swapchain (Stage 2), created lazily on first present.
    swapchain: crate::vklock::NativeMutex<Option<SwapchainState>>,
    pipeline_cache: crate::vklock::NativeMutex<HashMap<([u8; 32], Option<u32>, u32), CachedComputePipeline>>,
    graphics_cache: crate::vklock::NativeMutex<HashMap<([u8; 32], [u8; 32], u32, u32, u32, u64), (u64, u64)>>,
    render_targets: crate::vklock::NativeMutex<HashMap<usize, NativeImage>>,
    depth_targets: crate::vklock::NativeMutex<HashMap<usize, NativeImage>>,
    /// Cached sampled images: (image, memory, view, width, height, vk_format).
    sampled_images: crate::vklock::NativeMutex<HashMap<usize, NativeImage>>,
    /// Replaced/invalidated sampled images (image, memory, view) waiting for a
    /// queue drain before destruction, so in-flight batches still referencing
    /// their views are not invalidated. Purged after every wait in
    /// `flush_graphics_batch`/`readback_render_target` and at `Drop`.
    retired_images: crate::vklock::NativeMutex<Vec<(u64, u64, u64)>>,
    /// Round-robin host-visible upload staging buffers, each with its own
    /// fence: a buffer->image copy is submitted queue-ordered without draining
    /// the queue, and a slot is rewritten by the host only after its fence
    /// signals (waited in `acquire_upload_staging`).
    upload_staging: crate::vklock::NativeMutex<UploadStaging>,
    descriptor_heap_buf: crate::vklock::NativeMutex<Option<VkBdaBuffer>>,
    mem_props: VkPhysicalDeviceMemoryProperties,
    pub caps: VulkanCaps,
}

// SAFETY: Vulkan handles are thread-safe when queue submissions are synchronized.
unsafe impl Send for VkContext {}
unsafe impl Sync for VkContext {}

#[repr(C)]
#[derive(Copy, Clone, Debug, Hash, PartialEq, Eq)]
pub struct VkVertexInputBindingDescription {
    pub binding: u32,
    pub stride: u32,
    pub input_rate: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Hash, PartialEq, Eq)]
pub struct VkVertexInputAttributeDescription {
    pub location: u32,
    pub binding: u32,
    pub format: u32,
    pub offset: u32,
}

/// Index-buffer binding parameters for [`VkContext::execute_graphics_pass_full`].
#[derive(Copy, Clone, Debug)]
pub struct VkIndexedDraw {
    pub buffer: u64,
    pub offset: u64,
    pub index_type: u32, // 0 = UINT16, 1 = UINT32
    pub first_index: u32,
    pub vertex_offset: i32,
    pub first_instance: u32,
}

/// A host-visible buffer with a 64-bit Vulkan `PhysicalStorageBuffer` device address.
pub struct VkBdaBuffer {
    pub buffer: u64,
    pub memory: u64,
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

    fn find_memory_type(&self, type_bits: u32, req_flags: u32) -> Option<u32> {
        for i in 0..self.mem_props.memory_type_count {
            if (type_bits & (1 << i)) != 0 && (self.mem_props.memory_types[i as usize].property_flags & req_flags) == req_flags {
                return Some(i);
            }
        }
        None
    }

    /// Returns a persistent HOST_CACHED (with COHERENT if available) mapped
    /// staging buffer of at least `size` bytes, creating it on first use. The
    /// mapped pointer is cached so readbacks avoid per-frame alloc/map/unmap.
    fn readback_staging_ptr(&self, size: u64) -> Option<*mut c_void> {
        let mut slot = self.readback_staging.lock();
        if let Some((_, _, ptr, cap, _)) = slot.as_ref()
            && *cap >= size
        {
            return Some(*ptr);
        }
        // (Re)create: prefer HOST_VISIBLE|HOST_CACHED (COHERENT when present).
        let bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            size,
            usage: VK_BUFFER_USAGE_TRANSFER_DST_BIT | VK_BUFFER_USAGE_TRANSFER_SRC_BIT,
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
        let coherent = self
            .find_memory_type(
                reqs.memory_type_bits,
                VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_CACHED_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
            )
            .is_some();
        let req_flags = if coherent {
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_CACHED_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT
        } else {
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_CACHED_BIT
        };
        let Some(mem_type) = self.find_memory_type(reqs.memory_type_bits, req_flags) else {
            unsafe { (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null()) };
            return None;
        };
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            allocation_size: reqs.size,
            memory_type_index: mem_type,
        };
        let mut memory = 0u64;
        if unsafe { (self.vk.alloc_mem)(self.device, &mai, std::ptr::null(), &mut memory) } != VK_SUCCESS
            || unsafe { (self.vk.bind_buf_mem)(self.device, buffer, memory, 0) } != VK_SUCCESS
        {
            unsafe {
                (self.vk.free_mem)(self.device, memory, std::ptr::null());
                (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null());
            }
            return None;
        }
        let mut ptr: *mut c_void = std::ptr::null_mut();
        if unsafe { (self.vk.map_mem)(self.device, memory, 0, reqs.size, 0, &mut ptr) } != VK_SUCCESS || ptr.is_null() {
            unsafe {
                (self.vk.free_mem)(self.device, memory, std::ptr::null());
                (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null());
            }
            return None;
        }
        if let Some((old_buf, old_mem, old_ptr, _, _)) = slot.replace((buffer, memory, ptr, reqs.size, coherent)) {
            unsafe {
                (self.vk.unmap_mem)(self.device, old_mem);
                (self.vk.destroy_buffer)(self.device, old_buf, std::ptr::null());
                (self.vk.free_mem)(self.device, old_mem, std::ptr::null());
            }
            let _ = old_ptr;
        }
        Some(ptr)
    }

    /// Allocates a host-visible coherent buffer with a 64-bit Vulkan BDA pointer.
    pub fn alloc_host_bda_buffer(&self, size: u64) -> Option<VkBdaBuffer> {
        let bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            size,
            usage: VK_BUFFER_USAGE_STORAGE_BUFFER_BIT
                | VK_BUFFER_USAGE_INDEX_BUFFER_BIT
                | VK_BUFFER_USAGE_VERTEX_BUFFER_BIT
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

    fn create_image_2d_with_flags(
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

    fn create_sparse_image_2d_with_usage(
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
    fn create_bound_image_2d_with_usage(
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

    fn alloc_image_2d_with_usage(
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

    fn create_image_view_2d_with_aspect(&self, image: u64, vk_format: u32, aspect_mask: u32) -> Option<u64> {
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

    /// Records and executes a Vulkan 1.3 dynamic-rendering draw pass into
    /// `color_view` using a compiled graphics pipeline.
    /// Returns or creates a sparse 2D render-target `VkImageView` + `(width, height)`
    /// keyed by the title's render-target resource handle.
    pub fn get_or_create_render_target(
        &self,
        key: usize,
        width: u32,
        height: u32,
        vk_format: u32,
    ) -> Option<(u64, u32, u32)> {
        if width == 0 || height == 0 {
            return None;
        }
        let mut rts = self.render_targets.lock();
        if let Some(&(_, _, view, w, h, fmt)) = rts.get(&key)
            && w == width
            && h == height
            && fmt == vk_format
        {
            return Some((view, w, h));
        }
        let usage = VK_IMAGE_USAGE_SAMPLED_BIT
            | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT
            | VK_IMAGE_USAGE_TRANSFER_SRC_BIT
            | VK_IMAGE_USAGE_TRANSFER_DST_BIT
            | if vk_format != 43 && vk_format != 50 { 0x8 } else { 0 };
        let (img, mem) = self.alloc_image_2d_with_usage(
            width,
            height,
            1,
            vk_format,
            usage,
        )?;
        let Some(view) = self.create_image_view_2d(img, vk_format) else {
            self.destroy_image(img);
            self.free_memory(mem);
            return None;
        };
        let _ = self.transition_image_layout(img, VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL);
        if let Some(old) = rts.insert(key, (img, mem, view, width, height, vk_format)) {
            // A recorded batch or pending one-shot may still reference the
            // old target: retire it until the next drain purges (as replaced
            // sampled images are), instead of destroying it in flight.
            self.retire_sampled_image(old);
        }
        drop(rts);
        let _ = self.clear_render_target(key, [0.0, 0.0, 0.0, 1.0]);
        Some((view, width, height))
    }

    /// The Vulkan format of an existing native render target.
    pub fn render_target_fmt(&self, key: usize) -> Option<u32> {
        let rts = self.render_targets.lock();
        rts.get(&key).map(|&(_, _, _, _, _, fmt)| fmt)
    }

    /// The size of an existing native render target.
    pub fn render_target_dims(&self, key: usize) -> Option<(u32, u32)> {
        let rts = self.render_targets.lock();
        rts.get(&key).map(|&(_, _, _, w, h, _)| (w, h))
    }

    /// Returns the `VkImageView` for an existing native Vulkan render target.
    pub fn render_target_view(&self, key: usize) -> Option<u64> {
        let rts = self.render_targets.lock();
        rts.get(&key).map(|&(_, _, view, _, _, _)| view)
    }

    /// Returns the `VkImage` behind an existing native Vulkan render target, so
    /// a compute dispatch can transition its layout around a UAV/SRV bind.
    pub fn render_target_image(&self, key: usize) -> Option<u64> {
        let rts = self.render_targets.lock();
        rts.get(&key).map(|&(img, _, _, _, _, _)| img)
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

    /// Bumps the dirty generation of a render target (a clear/draw/compute wrote
    /// it), so `present()` knows to read it back.
    pub fn mark_render_target_dirty(&self, key: usize) {
        let mut d = self.rt_dirty.lock();
        *d.entry(key).or_insert(0) += 1;
    }

    /// Alias for [`mark_render_target_dirty`](Self::mark_render_target_dirty).
    pub fn bump_render_target_generation(&self, key: usize) {
        self.mark_render_target_dirty(key);
    }

    /// The current dirty generation of a render target (`0` if never written).
    pub fn render_target_generation(&self, key: usize) -> u64 {
        let d = self.rt_dirty.lock();
        d.get(&key).copied().unwrap_or(0)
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

    /// Clears a native Vulkan render target to `color` using dynamic rendering.
    pub fn clear_render_target(&self, key: usize, color: [f32; 4]) -> bool {
        let _ = self.flush_graphics_batch();
        let Some((view, width, height)) = ({
            let rts = self.render_targets.lock();
            rts.get(&key).map(|&(_, _, view, w, h, _)| (view, w, h))
        }) else {
            return false;
        };
        self.mark_render_target_dirty(key);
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
            let att = VkRenderingAttachmentInfo {
                s_type: VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
                p_next: std::ptr::null(),
                image_view: view,
                image_layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                resolve_mode: 0,
                resolve_image_view: 0,
                resolve_image_layout: 0,
                load_op: 1,  // CLEAR
                store_op: 0, // STORE
                clear_value: color,
            };
            let ri = VkRenderingInfo {
                s_type: VK_STRUCTURE_TYPE_RENDERING_INFO,
                p_next: std::ptr::null(),
                flags: 0,
                render_area: VkRect2D { offset: [0, 0], extent: [width, height] },
                layer_count: 1,
                view_mask: 0,
                color_attachment_count: 1,
                color_attachments: &att,
                depth_attachment: std::ptr::null(),
                stencil_attachment: std::ptr::null(),
            };
            (self.vk.cmd_begin_rendering)(cmd, &ri);
            (self.vk.cmd_end_rendering)(cmd);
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
            // Queue-ordered with the draws/copies recorded after it; a CPU
            // readback goes through `readback_render_target`, which flushes
            // (and waits) first. No queue drain here.
            (self.vk.queue_submit)(self.queue, 1, &si, self.oneshot_fence) == VK_SUCCESS
        }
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
fn vk_format_bytes_per_pixel(vk_format: u32) -> Option<usize> {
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

    /// Returns true if a native Vulkan render target has been created for `key`.
    pub fn has_render_target(&self, key: usize) -> bool {
        self.render_targets.lock().contains_key(&key)
    }

    pub fn has_depth_target(&self, key: usize) -> bool {
        self.depth_targets.lock().contains_key(&key)
    }

    /// Clears a native Vulkan depth target to `depth` (1.0 = far) via
    /// `vkCmdClearDepthStencilImage`, mirroring `clear_render_target`.
    pub fn clear_depth_target(&self, key: usize, depth: f32) -> bool {
        let _ = self.flush_graphics_batch();
        let (image, width, height) = {
            let dts = self.depth_targets.lock();
            match dts.get(&key) {
                Some(&(img, _, _, w, h, _)) => (img, w, h),
                None => return false,
            }
        };
        let _ = (width, height);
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
            let range = VkImageSubresourceRange {
                aspect_mask: VK_IMAGE_ASPECT_DEPTH_BIT,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let to_gen = VkImageMemoryBarrier {
                s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                p_next: std::ptr::null(),
                src_access_mask: 0,
                dst_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT,
                old_layout: VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                new_layout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                src_queue_family_index: u32::MAX,
                dst_queue_family_index: u32::MAX,
                image,
                subresource_range: range,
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
                &to_gen,
            );
            let ds = VkClearDepthStencilValue { depth, stencil: 0 };
            (self.vk.cmd_clear_depth_stencil_image)(
                cmd,
                image,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                &ds,
                1,
                &range,
            );
            let to_att = VkImageMemoryBarrier {
                s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                p_next: std::ptr::null(),
                src_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT,
                dst_access_mask: VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_READ_BIT | VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT,
                old_layout: VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                new_layout: VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                src_queue_family_index: u32::MAX,
                dst_queue_family_index: u32::MAX,
                image,
                subresource_range: range,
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
                &to_att,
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

    fn transition_image_layout(&self, image: u64, aspect_mask: u32, old_layout: u32, new_layout: u32) -> bool {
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

    /// Reads back RGBA8 pixel data from a native Vulkan render target into a
    /// CPU `Vec<u8>` for presentation or capture.
    /// One-shot diagnostic: logs every render target `(key, w, h, vk_format,
    /// readback_ok, non_zero_bytes, max_byte)`. The whole readback is scanned
    /// (a 4 KB cap is smaller than one row of a 1080p/4K target).
    pub fn dump_render_targets(&self) {
        let keys: Vec<usize> = {
            let rts = self.render_targets.lock();
            rts.keys().copied().collect()
        };
        for key in keys {
            let (w, h, fmt) = {
                let rts = self.render_targets.lock();
                rts.get(&key).map(|&(_, _, _, w, h, fmt)| (w, h, fmt)).unwrap_or((0, 0, 0))
            };
            match self.readback_render_target(key) {
                Some((bytes, _, _)) => {
                    let non_zero = bytes.iter().filter(|&&b| b != 0).count();
                    let max_byte = bytes.iter().copied().max().unwrap_or(0);
                    tracing::info!(key, w, h, vk_format = fmt, readback_ok = true, non_zero_bytes = non_zero, max_byte, "native Vulkan render target dump");
                }
                None => {
                    tracing::info!(key, w, h, vk_format = fmt, readback_ok = false, "native Vulkan render target dump");
                }
            }
        }
    }

    /// Read back every render target, log stats, and write PPMs to `dir`.
    pub fn dump_render_targets_to_ppm(&self, dir: &str) {
        let keys: Vec<usize> = {
            let rts = self.render_targets.lock();
            rts.keys().copied().collect()
        };
        let _ = std::fs::create_dir_all(dir);
        for (idx, key) in keys.iter().enumerate() {
            let (w, h, fmt) = {
                let rts = self.render_targets.lock();
                rts.get(key).map(|&(_, _, _, w, h, fmt)| (w, h, fmt)).unwrap_or((0, 0, 0))
            };
            match self.readback_render_target(*key) {
                Some((rgba, _, _)) => {
                    let non_zero = rgba.iter().filter(|&&b| b != 0).count();
                    let mut colors = std::collections::HashSet::new();
                    for px in rgba.chunks_exact(4) {
                        colors.insert((px[0], px[1], px[2]));
                    }
                    let sample = rgba.chunks_exact(4).next().map(|p| (p[0], p[1], p[2], p[3])).unwrap_or((0, 0, 0, 0));
                    tracing::info!(key, w, h, vk_format = fmt, non_zero_bytes = non_zero, distinct_rgb_colors = colors.len(), ?sample, "native Vulkan render target dump");
                    let mut ppm = Vec::with_capacity((w * h * 3) as usize + 16);
                    ppm.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
                    for px in rgba.chunks_exact(4) {
                        ppm.extend_from_slice(&px[..3]);
                    }
                    let _ = std::fs::write(format!("{dir}/rt_{idx}_{w}x{h}_fmt{fmt}.ppm"), &ppm);
                }
                None => {
                    tracing::info!(key, w, h, vk_format = fmt, readback_ok = false, "native Vulkan render target dump");
                }
            }
        }
    }

    /// Blit `src_key` render target to `dst_key` (creating it), in Vulkan.
    pub fn copy_render_target(&self, src_key: usize, dst_key: usize, dst_w: u32, dst_h: u32, dst_fmt: u32) -> bool {
        let src_img = self.render_target_image(src_key);
        let Some(src_img) = src_img else { return false };
        let _ = self.flush_graphics_batch();
        if !self.render_targets.lock().contains_key(&dst_key) {
            self.get_or_create_render_target(dst_key, dst_w, dst_h, dst_fmt);
        }
        let Some(dst_img) = self.render_target_image(dst_key) else { return false };
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        if !self.rearm_oneshot() {
            return false;
        }
        let range = VkImageSubresourceRange { aspect_mask: 1, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
        let b = |old: u32, new: u32, img: u64, sa: u32, da: u32| VkImageMemoryBarrier {
            s_type: 45, p_next: std::ptr::null(), src_access_mask: sa, dst_access_mask: da,
            old_layout: old, new_layout: new, src_queue_family_index: u32::MAX, dst_queue_family_index: u32::MAX,
            image: img, subresource_range: range,
        };
        let (sw, sh) = self.render_targets.lock().get(&src_key).map(|&(_,_,_,w,h,_)| (w,h)).unwrap_or((dst_w, dst_h));
        let bi = VkCommandBufferBeginInfo { s_type: 42, p_next: std::ptr::null(), flags: 1, inheritance_info: std::ptr::null() };
        let ql = self.queue_lock.lock();
        unsafe {
            let _ = (self.vk.begin_cmd_buf)(cmd, &bi);
            (self.vk.cmd_pipeline_barrier)(cmd, 0x400, 0x1000, 0, 0, std::ptr::null(), 0, std::ptr::null(), 2, [b(2,6,src_img,0x100,0x800), b(2,7,dst_img,0x100,0x1000)].as_ptr());
            let blit = swapchain::VkImageBlit {
                src_subresource: swapchain::VkImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                src_offsets: [[0,0,0],[sw as i32, sh as i32, 1]],
                dst_subresource: swapchain::VkImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                dst_offsets: [[0,0,0],[dst_w as i32, dst_h as i32, 1]],
            };
            (self.vk.cmd_blit_image)(cmd, src_img, 6, dst_img, 7, 1, &blit as *const _ as *const c_void, 1);
            (self.vk.cmd_pipeline_barrier)(cmd, 0x1000, 0x400, 0, 0, std::ptr::null(), 0, std::ptr::null(), 2, [b(6,2,src_img,0x800,0x100), b(7,2,dst_img,0x1000,0x100)].as_ptr());
            let _ = (self.vk.end_cmd_buf)(cmd);
            // Queue-ordered with later submits; no drain (see clear_render_target).
            let _ = (self.vk.queue_submit)(self.queue, 1, &VkSubmitInfo { s_type: 4, p_next: std::ptr::null(), wait_sem_count: 0, wait_sems: std::ptr::null(), wait_dst_stage_mask: std::ptr::null(), command_buffer_count: 1, command_buffers: &cmd, signal_sem_count: 0, signal_sems: std::ptr::null() }, self.oneshot_fence);
        }
        drop(ql);
        self.mark_render_target_dirty(dst_key);
        true
    }

    pub fn readback_render_target(&self, key: usize) -> Option<(Vec<u8>, u32, u32)> {
        let mut step = "flush_graphics";
        let _ = self.flush_graphics_batch();
        let (image, width, height, vk_format) = {
            let rts = self.render_targets.lock();
            let &(img, _, _, w, h, fmt) = match rts.get(&key) {
                Some(v) => v,
                None => {
                    tracing::warn!(key, step = "lookup", "readback_render_target: no such target");
                    return None;
                }
            };
            (img, w, h, fmt)
        };
        // Bytes per pixel from the Vulkan format; refuse formats we cannot size
        // (unknown/compressed) so the staging buffer is never under-allocated.
        step = "format";
        let bpp = match Self::vk_format_bytes_per_pixel(vk_format) {
            Some(b) => b,
            None => {
                tracing::warn!(key, vk_format, step, "readback_render_target: unsupported format");
                return None;
            }
        };
        let row_bytes = (width as usize).checked_mul(bpp)?;
        // Vulkan buffer-to-image copies must respect the 4-byte row alignment.
        let row_pitch = row_bytes.next_multiple_of(4);
        let byte_len = row_pitch.checked_mul(height as usize)?;
        if byte_len == 0 {
            tracing::warn!(key, width, height, step = "size", "readback_render_target: zero size");
            return None;
        }
        step = "alloc";
        // Persistent HOST_CACHED staging buffer (cached memcpy, not WC alloc).
        let (staging_buffer, staging_ptr, staging_mem, staging_coherent) = {
            let slot = self.readback_staging.lock();
            match slot.as_ref() {
                Some((buf, mem, ptr, cap, coh)) if *cap >= byte_len as u64 => (*buf, *ptr, *mem, *coh),
                _ => (0, std::ptr::null_mut(), 0, true),
            }
        };
        let (staging_buffer, staging_ptr, staging_mem, staging_coherent) = if staging_buffer != 0 {
            (staging_buffer, staging_ptr, staging_mem, staging_coherent)
        } else {
            match self.readback_staging_ptr(byte_len as u64) {
                Some(ptr) => {
                    let slot = self.readback_staging.lock();
                    let (buf, mem, coh) = slot
                        .as_ref()
                        .map(|&(b, m, _, _, c)| (b, m, c))
                        .unwrap_or((0, 0, true));
                    (buf, ptr, mem, coh)
                }
                None => {
                    tracing::warn!(key, byte_len, step, "readback_render_target: staging alloc failed");
                    return None;
                }
            }
        };
        let mut rcs: [i32; 6] = [0; 6];
        let rearmed = self.rearm_oneshot();
        let ok = {
            let cmd_guard = self.reusable_cmd.lock();
            let cmd = *cmd_guard;
            if !rearmed {
                false
            } else {
            unsafe {
                let bi = VkCommandBufferBeginInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                    p_next: std::ptr::null(),
                    flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                    inheritance_info: std::ptr::null(),
                };
                rcs[0] = (self.vk.begin_cmd_buf)(cmd, &bi);
                if rcs[0] != VK_SUCCESS {
                    false
                } else {
                    let to_src = VkImageMemoryBarrier {
                        s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                        p_next: std::ptr::null(),
                        src_access_mask: VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                        dst_access_mask: VK_ACCESS_TRANSFER_READ_BIT,
                        old_layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                        new_layout: VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        src_queue_family_index: u32::MAX,
                        dst_queue_family_index: u32::MAX,
                        image,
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
                        &to_src,
                    );
                    let region = VkBufferImageCopy {
                        buffer_offset: 0,
                        buffer_row_length: (row_pitch / bpp) as u32,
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
                    (self.vk.cmd_copy_image_to_buffer)(
                        cmd,
                        image,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        staging_buffer,
                        1,
                        &region,
                    );
                    let to_att = VkImageMemoryBarrier {
                        s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                        p_next: std::ptr::null(),
                        src_access_mask: VK_ACCESS_TRANSFER_READ_BIT,
                        dst_access_mask: VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                        old_layout: VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        new_layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                        src_queue_family_index: u32::MAX,
                        dst_queue_family_index: u32::MAX,
                        image,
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
                        &to_att,
                    );
                    rcs[1] = (self.vk.end_cmd_buf)(cmd);
                    if rcs[1] != VK_SUCCESS {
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
                        // This submit signals `oneshot_fence` (the command
                        // buffer's pending state); the wait below is what the
                        // CPU readback of the staging buffer actually needs.
                        rcs[2] = (self.vk.queue_submit)(self.queue, 1, &si, self.oneshot_fence);
                        rcs[3] = if rcs[2] == VK_SUCCESS {
                            (self.vk.queue_wait_idle)(self.queue)
                        } else {
                            -1
                        };
                        rcs[2] == VK_SUCCESS && rcs[3] == VK_SUCCESS
                    }
                }
            }
            }
        };
        // The wait above drained the queue: replaced sampled images may go now.
        if ok {
            self.purge_retired_images();
        }
        let mut out = None;
        if ok {
            step = "map";
            // Non-coherent memory must be invalidated after the GPU write.
            if !staging_coherent && staging_mem != 0 {
                let range = VkMappedMemoryRange {
                    s_type: VK_STRUCTURE_TYPE_MAPPED_MEMORY_RANGE,
                    p_next: std::ptr::null(),
                    memory: staging_mem,
                    offset: 0,
                    size: VK_WHOLE_SIZE,
                };
                unsafe { (self.vk.invalidate_mapped_memory_ranges)(self.device, 1, &range) };
            }
            // The staging buffer is persistently mapped; copy out of it directly.
            let mut bytes = vec![0u8; byte_len];
            unsafe { std::ptr::copy_nonoverlapping(staging_ptr.cast::<u8>(), bytes.as_mut_ptr(), byte_len) };
            out = Some((bytes, width, height));
        }
        if out.is_none() {
            tracing::warn!(key, width, height, vk_format, bpp, byte_len, step, rcs = ?rcs, "readback_render_target failed");
        }
        out
    }

    /// Returns or creates a sparse 2D depth-target `VkImageView` + `(width, height)`
    /// keyed by the title's depth-stencil resource handle.
    pub fn get_or_create_depth_target(
        &self,
        key: usize,
        width: u32,
        height: u32,
        vk_format: u32,
    ) -> Option<(u64, u32, u32)> {
        if width == 0 || height == 0 {
            return None;
        }
        let mut dts = self.depth_targets.lock();
        if let Some(&(_, _, view, w, h, fmt)) = dts.get(&key)
            && w == width
            && h == height
            && fmt == vk_format
        {
            return Some((view, w, h));
        }
        let (img, mem) = self.alloc_image_2d_with_usage(
            width,
            height,
            1,
            vk_format,
            VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
        )?;
        let Some(view) = self.create_depth_image_view_2d(img, vk_format) else {
            self.destroy_image(img);
            self.free_memory(mem);
            return None;
        };
        if let Some((old_img, old_mem, old_view, _, _, _)) = dts.insert(key, (img, mem, view, width, height, vk_format)) {
            self.destroy_image_view(old_view);
            self.destroy_image(old_img);
            self.free_memory(old_mem);
        }
        Some((view, width, height))
    }

    /// Ensures the live `VK_EXT_descriptor_buffer` is allocated and returns its BDA.
    pub fn ensure_descriptor_heap_bda(&self, size: u64) -> Option<u64> {
        if !self.caps.descriptor_buffer {
            return None;
        }
        let mut guard = self.descriptor_heap_buf.lock();
        if let Some(buf) = guard.as_ref()
            && buf.size >= size
        {
            return Some(buf.bda);
        }
        let buf = self.alloc_descriptor_buffer(size)?;
        let bda = buf.bda;
        if let Some(old) = guard.replace(buf) {
            self.free_buffer(old);
        }
        Some(bda)
    }

    /// Updates binding `binding` (`0` = sampled image, `1` = sampler, `2` = storage image)
    /// on the shared `DescriptorSet 0`.
    pub fn update_descriptor_set_image(
        &self,
        binding: u32,
        descriptor_type: u32,
        image_view: u64,
        sampler: u64,
        image_layout: u32,
    ) {
        let info = VkDescriptorImageInfo {
            sampler,
            image_view,
            image_layout,
        };
        let write = VkWriteDescriptorSet {
            s_type: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
            p_next: std::ptr::null(),
            dst_set: *self.current_desc_set.lock(),
            dst_binding: binding,
            dst_array_element: 0,
            descriptor_count: 1,
            descriptor_type,
            image_info: &info,
            buffer_info: std::ptr::null(),
            texel_buffer_view: std::ptr::null(),
        };
        unsafe {
            (self.vk.update_descriptor_sets)(self.device, 1, &write, 0, std::ptr::null());
        }
    }

    pub fn execute_graphics_pass(
        &self,
        layout: u64,
        pipeline: u64,
        color_view: u64,
        width: u32,
        height: u32,
        push_constants: &[u32],
        vertex_count: u32,
        instance_count: u32,
    ) -> bool {
        self.execute_graphics_pass_with_depth(
            layout,
            pipeline,
            color_view,
            None,
            width,
            height,
            push_constants,
            vertex_count,
            instance_count,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_graphics_pass_with_depth(
        &self,
        layout: u64,
        pipeline: u64,
        color_view: u64,
        depth_view: Option<u64>,
        width: u32,
        height: u32,
        push_constants: &[u32],
        vertex_count: u32,
        instance_count: u32,
    ) -> bool {
        self.execute_graphics_pass_full(
            layout,
            pipeline,
            color_view,
            depth_view,
            width,
            height,
            push_constants,
            vertex_count,
            instance_count,
            None,
            &[],
            &[],
        )
    }

    /// Submits and waits on all batched native Vulkan graphics draws.
    pub fn flush_graphics_batch(&self) -> bool {
        let mut pending = self.pending_graphics.lock();
        if !*pending {
            return true;
        }
        let cmd_guard = self.graphics_cmd.lock();
        let cmd = *cmd_guard;
        *pending = false;
        // End and submit under the guards (nothing may re-record the command
        // buffer before it is submitted), then drop them: the wait below has
        // no timeout, and a drain that never returns must not sit on
        // `graphics_cmd`, `pending_graphics` or `queue_lock` (af-4's wedge
        // spread through exactly that hold).
        let submitted = unsafe {
            if (self.vk.end_cmd_buf)(cmd) != VK_SUCCESS {
                false
            } else {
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
                (self.vk.queue_submit)(self.queue, 1, &si, 0) == VK_SUCCESS
            }
        };
        drop(cmd_guard);
        drop(pending);
        if !submitted {
            return false;
        }
        // SAFETY: the queue handle is ours; the submit above is in flight.
        let drained = unsafe { (self.vk.queue_wait_idle)(self.queue) == VK_SUCCESS };
        if !drained {
            // Nothing may be purged or reset under a submission that may still
            // run: the retired images and the descriptor sets stay as they
            // are (purge's doc asks for a drained queue).
            return false;
        }
        // The wait above drained the queue: replaced sampled images may go now.
        self.purge_retired_images();
        // Reset the descriptor pool for the next batch and reuse set 0.
        unsafe { (self.vk.reset_descriptor_pool)(self.device, self.default_desc_pool, 0) };
        *self.current_desc_set.lock() = self.default_desc_set;
        true
    }

    /// Allocates a fresh descriptor set from the shared pool for the current
    /// draw/dispatch, so per-draw image writes do not clobber each other.
    pub fn alloc_current_desc_set(&self) -> u64 {
        let dsai = VkDescriptorSetAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            descriptor_pool: self.default_desc_pool,
            descriptor_set_count: 1,
            set_layouts: &self.default_set_layout,
        };
        let mut set = self.default_desc_set;
        let rc = unsafe { (self.vk.alloc_descriptor_sets)(self.device, &dsai, &mut set) };
        if rc == VK_SUCCESS {
            *self.current_desc_set.lock() = set;
        }
        set
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_graphics_pass_full(
        &self,
        layout: u64,
        pipeline: u64,
        color_view: u64,
        depth_view: Option<u64>,
        width: u32,
        height: u32,
        push_constants: &[u32],
        vertex_count: u32,
        instance_count: u32,
        indexed: Option<VkIndexedDraw>,
        vertex_buffers: &[(u32, u64, u64)],
        sampled_rt_images: &[u64],
    ) -> bool {
        let mut pending = self.pending_graphics.lock();
        let cmd_guard = self.graphics_cmd.lock();
        let cmd = *cmd_guard;
        unsafe {
            if !*pending {
                let bi = VkCommandBufferBeginInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                    p_next: std::ptr::null(),
                    flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                    inheritance_info: std::ptr::null(),
                };
                if (self.vk.begin_cmd_buf)(cmd, &bi) != VK_SUCCESS {
                    return false;
                }
                *pending = true;
            }
            let att = VkRenderingAttachmentInfo {
                s_type: VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
                p_next: std::ptr::null(),
                image_view: color_view,
                image_layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                resolve_mode: 0,
                resolve_image_view: 0,
                resolve_image_layout: 0,
                load_op: 0,  // LOAD (preserves prior draws; clears happen via clear_render_target)
                store_op: 0, // STORE
                clear_value: [0.0, 0.0, 0.0, 1.0],
            };
            let depth_att = VkRenderingAttachmentInfo {
                s_type: VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
                p_next: std::ptr::null(),
                image_view: depth_view.unwrap_or(0),
                image_layout: VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                resolve_mode: 0,
                resolve_image_view: 0,
                resolve_image_layout: 0,
                load_op: 0,  // LOAD
                store_op: 0, // STORE
                clear_value: [1.0, 0.0, 0.0, 0.0],
            };
            let ri = VkRenderingInfo {
                s_type: VK_STRUCTURE_TYPE_RENDERING_INFO,
                p_next: std::ptr::null(),
                flags: 0,
                render_area: VkRect2D { offset: [0, 0], extent: [width, height] },
                layer_count: 1,
                view_mask: 0,
                color_attachment_count: 1,
                color_attachments: &att,
                depth_attachment: if depth_view.is_some() { (&raw const depth_att).cast() } else { std::ptr::null() },
                stencil_attachment: std::ptr::null(),
            };
            if !sampled_rt_images.is_empty() {
                let range = VkImageSubresourceRange { aspect_mask: 1, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
                let barriers: Vec<VkImageMemoryBarrier> = sampled_rt_images.iter().map(|&img| VkImageMemoryBarrier {
                    s_type: 45, p_next: std::ptr::null(), src_access_mask: 0x100, dst_access_mask: 0x20,
                    old_layout: 2, new_layout: 5, src_queue_family_index: u32::MAX, dst_queue_family_index: u32::MAX,
                    image: img, subresource_range: range,
                }).collect();
                (self.vk.cmd_pipeline_barrier)(cmd, 0x400, 0xffffffff, 0, 0, std::ptr::null(), 0, std::ptr::null(), barriers.len() as u32, barriers.as_ptr());
            }
            (self.vk.cmd_begin_rendering)(cmd, &ri);
            (self.vk.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, pipeline);
            let cur_set = *self.current_desc_set.lock();
            (self.vk.cmd_bind_descriptor_sets)(
                cmd,
                VK_PIPELINE_BIND_POINT_GRAPHICS,
                layout,
                0,
                1,
                &cur_set,
                0,
                std::ptr::null(),
            );
            // Negative-height viewport flips Y so D3D12/Xbox (+Y up) NDC matches Vulkan.
            let vp = VkViewport {
                x: 0.0,
                y: height as f32,
                width: width as f32,
                height: -(height as f32),
                min_depth: 0.0,
                max_depth: 1.0,
            };
            let sc = VkRect2D { offset: [0, 0], extent: [width, height] };
            (self.vk.cmd_set_viewport)(cmd, 0, 1, &vp);
            (self.vk.cmd_set_scissor)(cmd, 0, 1, &sc);
            if !push_constants.is_empty() {
                (self.vk.cmd_push_constants)(
                    cmd,
                    layout,
                    VK_SHADER_STAGE_ALL_GRAPHICS,
                    0,
                    (push_constants.len() * 4) as u32,
                    push_constants.as_ptr().cast(),
                );
            }
            for &(slot, buf, off) in vertex_buffers {
                (self.vk.cmd_bind_vertex_buffers)(cmd, slot, 1, &buf, &off);
            }
            if let Some(idx) = indexed {
                (self.vk.cmd_bind_index_buffer)(cmd, idx.buffer, idx.offset, idx.index_type);
                (self.vk.cmd_draw_indexed)(
                    cmd,
                    vertex_count,
                    instance_count,
                    idx.first_index,
                    idx.vertex_offset,
                    idx.first_instance,
                );
            } else {
                (self.vk.cmd_draw)(cmd, vertex_count, instance_count, 0, 0);
            }
            (self.vk.cmd_end_rendering)(cmd);
            if !sampled_rt_images.is_empty() {
                let range = VkImageSubresourceRange { aspect_mask: 1, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
                let barriers: Vec<VkImageMemoryBarrier> = sampled_rt_images.iter().map(|&img| VkImageMemoryBarrier {
                    s_type: 45, p_next: std::ptr::null(), src_access_mask: 0x20, dst_access_mask: 0x100,
                    old_layout: 5, new_layout: 2, src_queue_family_index: u32::MAX, dst_queue_family_index: u32::MAX,
                    image: img, subresource_range: range,
                }).collect();
                (self.vk.cmd_pipeline_barrier)(cmd, 0x10000, 0x400, 0, 0, std::ptr::null(), 0, std::ptr::null(), barriers.len() as u32, barriers.as_ptr());
            }
            true
        }
    }

    fn create_pipeline_layout(&self, stage_flags: u32, push_dwords: u32) -> Option<u64> {
        let pc_range = VkPushConstantRange {
            stage_flags,
            offset: 0,
            size: push_dwords * 4,
        };
        let plci = VkPipelineLayoutCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            set_layout_count: 1,
            set_layouts: &self.default_set_layout,
            push_constant_range_count: if push_dwords == 0 { 0 } else { 1 },
            push_constant_ranges: &pc_range,
        };
        let mut layout = 0u64;
        if unsafe { (self.vk.create_pipeline_layout)(self.device, &plci, std::ptr::null(), &mut layout) } == VK_SUCCESS {
            Some(layout)
        } else {
            None
        }
    }

    /// Compiles a native Vulkan 1.3 dynamic-rendering graphics pipeline from
    /// direct Vertex + Pixel SPIR-V shaders.
    pub fn compile_graphics_pipeline(
        &self,
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
    ) -> Option<(u64, u64)> {
        self.compile_graphics_pipeline_with_depth(vs_words, ps_words, push_dwords, color_format, 0)
    }

    /// Compiles a native Vulkan 1.3 dynamic-rendering graphics pipeline with an
    /// optional depth attachment format (`0` = no depth attachment).
    pub fn compile_graphics_pipeline_with_depth(
        &self,
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
        depth_format: u32,
    ) -> Option<(u64, u64)> {
        self.compile_graphics_pipeline_full(vs_words, ps_words, push_dwords, color_format, depth_format, 3, &[], &[])
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compile_graphics_pipeline_full(
        &self,
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
        depth_format: u32,
        topology: u32,
        bindings: &[VkVertexInputBindingDescription],
        attrs: &[VkVertexInputAttributeDescription],
    ) -> Option<(u64, u64)> {
        // Defaults preserve the previous behavior (alpha blend, no cull, depth
        // write when a depth format is present).
        self.compile_graphics_pipeline_full_ex(
            vs_words, ps_words, push_dwords, color_format, depth_format,
            u32::from(depth_format != 0), 3,
            topology, bindings, attrs,
            1, 0, u32::from(depth_format != 0),
            6, 7, 0, 1, 7, 0, 0xf,
        )
    }

    /// Like [`compile_graphics_pipeline_full`](Self::compile_graphics_pipeline_full),
    /// but takes the D3D12-derived `blend_enable`, `cull_mode`, and
    /// `depth_write_enable` so the Vulkan PSO matches the title's state.
    #[allow(clippy::too_many_arguments)]
    pub fn compile_graphics_pipeline_full_ex(
        &self,
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
        depth_format: u32,
        depth_test_enable: u32,
        depth_compare_op: u32,
        topology: u32,
        bindings: &[VkVertexInputBindingDescription],
        attrs: &[VkVertexInputAttributeDescription],
        blend_enable: u32,
        cull_mode: u32,
        depth_write_enable: u32,
        src_blend: u32,
        dst_blend: u32,
        blend_op: u32,
        src_blend_alpha: u32,
        dst_blend_alpha: u32,
        blend_op_alpha: u32,
        write_mask: u32,
    ) -> Option<(u64, u64)> {
        let make_mod = |words: &[u32]| -> Option<u64> {
            let smci = VkShaderModuleCreateInfo {
                s_type: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
                p_next: std::ptr::null(),
                flags: 0,
                code_size: words.len() * 4,
                code: words.as_ptr(),
            };
            let mut m = 0u64;
            if unsafe { (self.vk.create_shader_module)(self.device, &smci, std::ptr::null(), &mut m) } == VK_SUCCESS {
                Some(m)
            } else {
                tracing::warn!(words = words.len(), "native Vulkan graphics: create_shader_module failed");
                None
            }
        };
        let vs_mod = make_mod(vs_words)?;
        let Some(ps_mod) = make_mod(ps_words) else {
            unsafe { (self.vk.destroy_shader_module)(self.device, vs_mod, std::ptr::null()) };
            return None;
        };
        let Some(layout) = self.create_pipeline_layout(VK_SHADER_STAGE_ALL_GRAPHICS, push_dwords) else {
            tracing::warn!("native Vulkan graphics: create_pipeline_layout failed");
            unsafe {
                (self.vk.destroy_shader_module)(self.device, ps_mod, std::ptr::null());
                (self.vk.destroy_shader_module)(self.device, vs_mod, std::ptr::null());
            }
            return None;
        };
        let stages = [
            VkPipelineShaderStageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: std::ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_VERTEX_BIT,
                module: vs_mod,
                name: c"main".as_ptr().cast(),
                specialization_info: std::ptr::null(),
            },
            VkPipelineShaderStageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: std::ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_FRAGMENT_BIT,
                module: ps_mod,
                name: c"main".as_ptr().cast(),
                specialization_info: std::ptr::null(),
            },
        ];
        let vi = VkPipelineVertexInputStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            vertex_binding_description_count: bindings.len() as u32,
            vertex_binding_descriptions: if bindings.is_empty() {
                std::ptr::null()
            } else {
                bindings.as_ptr().cast()
            },
            vertex_attribute_description_count: attrs.len() as u32,
            vertex_attribute_descriptions: if attrs.is_empty() {
                std::ptr::null()
            } else {
                attrs.as_ptr().cast()
            },
        };
        let ia = VkPipelineInputAssemblyStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            topology,
            primitive_restart_enable: 0,
        };
        let dummy_vp = VkViewport {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let dummy_sc = VkRect2D {
            offset: [0, 0],
            extent: [1, 1],
        };
        let vp = VkPipelineViewportStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            viewport_count: 1,
            viewports: (&raw const dummy_vp).cast(),
            scissor_count: 1,
            scissors: (&raw const dummy_sc).cast(),
        };
        let rs = VkPipelineRasterizationStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            depth_clamp_enable: 0,
            rasterizer_discard_enable: 0,
            polygon_mode: 0,
            cull_mode,
            front_face: 1, // VK_FRONT_FACE_CLOCKWISE (negative-height viewport flips winding)
            depth_bias_enable: 0,
            depth_bias_constant_factor: 0.0,
            depth_bias_clamp: 0.0,
            depth_bias_slope_factor: 0.0,
            line_width: 1.0,
        };
        let ms = VkPipelineMultisampleStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            rasterization_samples: 1,
            sample_shading_enable: 0,
            min_sample_shading: 0.0,
            sample_mask: std::ptr::null(),
            alpha_to_coverage_enable: 0,
            alpha_to_one_enable: 0,
        };
        let cba = VkPipelineColorBlendAttachmentState {
            blend_enable,
            src_color_blend_factor: src_blend,
            dst_color_blend_factor: dst_blend,
            color_blend_op: blend_op,
            src_alpha_blend_factor: src_blend_alpha,
            dst_alpha_blend_factor: dst_blend_alpha,
            alpha_blend_op: blend_op_alpha,
            color_write_mask: write_mask,
        };
        let cb = VkPipelineColorBlendStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            logic_op_enable: 0,
            logic_op: 0,
            attachment_count: 1,
            attachments: &cba,
            blend_constants: [0.0; 4],
        };
        let dyn_states = [0u32, 1u32]; // VIEWPORT, SCISSOR
        let ds = VkPipelineDynamicStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            dynamic_state_count: 2,
            dynamic_states: dyn_states.as_ptr(),
        };
        let rend = VkPipelineRenderingCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO,
            p_next: std::ptr::null(),
            view_mask: 0,
            color_attachment_count: 1,
            color_attachment_formats: &color_format,
            depth_attachment_format: depth_format,
            stencil_attachment_format: 0,
        };
        let depth_stencil = VkPipelineDepthStencilStateCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            // The title pipeline's depth test governs, not the mere presence
            // of a bound depth target; keep it off without an attachment.
            depth_test_enable: depth_test_enable.min(u32::from(depth_format != 0)),
            depth_write_enable,
            depth_compare_op,
            depth_bounds_test_enable: 0,
            stencil_test_enable: 0,
            front: VkStencilOpState::default(),
            back: VkStencilOpState::default(),
            min_depth_bounds: 0.0,
            max_depth_bounds: 1.0,
        };
        let gpci = VkGraphicsPipelineCreateInfo {
            s_type: VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO,
            p_next: (&raw const rend).cast(),
            flags: 0,
            stage_count: 2,
            stages: stages.as_ptr(),
            vertex_input_state: &vi,
            input_assembly_state: &ia,
            tessellation_state: std::ptr::null(),
            viewport_state: &vp,
            rasterization_state: &rs,
            multisample_state: &ms,
            depth_stencil_state: if depth_format != 0 {
                (&raw const depth_stencil).cast()
            } else {
                std::ptr::null()
            },
            color_blend_state: &cb,
            dynamic_state: &ds,
            layout,
            render_pass: 0,
            subpass: 0,
            base_pipeline_handle: 0,
            base_pipeline_index: -1,
        };
        let mut pipeline = 0u64;
        let rc = unsafe {
            (self.vk.create_graphics_pipelines)(self.device, 0, 1, &gpci, std::ptr::null(), &mut pipeline)
        };
        let ok = rc == VK_SUCCESS;
        if !ok {
            tracing::warn!(rc, color_format, depth_format, topology, bindings = bindings.len(), attrs = attrs.len(), "native Vulkan graphics: create_graphics_pipelines failed");
        }
        unsafe {
            (self.vk.destroy_shader_module)(self.device, ps_mod, std::ptr::null());
            (self.vk.destroy_shader_module)(self.device, vs_mod, std::ptr::null());
        }
        if ok {
            Some((layout, pipeline))
        } else {
            unsafe { (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null()) };
            None
        }
    }

    pub fn destroy_graphics_pipeline(&self, layout: u64, pipeline: u64) {
        unsafe {
            (self.vk.destroy_pipeline)(self.device, pipeline, std::ptr::null());
            (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null());
        }
    }

    /// Returns a cached native Vulkan graphics `(layout, pipeline)` for
    /// `(vs_key, ps_key, color_format)`.
    pub fn get_or_compile_graphics_pipeline(
        &self,
        vs_key: [u8; 32],
        ps_key: [u8; 32],
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
    ) -> Option<(u64, u64)> {
        self.get_or_compile_graphics_pipeline_with_depth(
            vs_key,
            ps_key,
            vs_words,
            ps_words,
            push_dwords,
            color_format,
            0,
        )
    }

    /// Returns a cached native Vulkan graphics `(layout, pipeline)` for
    /// `(vs_key, ps_key, color_format, depth_format)`.
    #[allow(clippy::too_many_arguments)]
    pub fn get_or_compile_graphics_pipeline_with_depth(
        &self,
        vs_key: [u8; 32],
        ps_key: [u8; 32],
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
        depth_format: u32,
    ) -> Option<(u64, u64)> {
        self.get_or_compile_graphics_pipeline_full(
            vs_key,
            ps_key,
            vs_words,
            ps_words,
            push_dwords,
            color_format,
            depth_format,
            u32::from(depth_format != 0),
            3,
            3,
            &[],
            &[],
            1,
            0,
            u32::from(depth_format != 0),
            6, 7, 0, 1, 7, 0, 0xf,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn get_or_compile_graphics_pipeline_full(
        &self,
        vs_key: [u8; 32],
        ps_key: [u8; 32],
        vs_words: &[u32],
        ps_words: &[u32],
        push_dwords: u32,
        color_format: u32,
        depth_format: u32,
        depth_test_enable: u32,
        depth_compare_op: u32,
        topology: u32,
        bindings: &[VkVertexInputBindingDescription],
        attrs: &[VkVertexInputAttributeDescription],
        blend_enable: u32,
        cull_mode: u32,
        depth_write_enable: u32,
        src_blend: u32,
        dst_blend: u32,
        blend_op: u32,
        src_blend_alpha: u32,
        dst_blend_alpha: u32,
        blend_op_alpha: u32,
        write_mask: u32,
    ) -> Option<(u64, u64)> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bindings.hash(&mut h);
        attrs.hash(&mut h);
        blend_enable.hash(&mut h);
        cull_mode.hash(&mut h);
        depth_write_enable.hash(&mut h);
        depth_test_enable.hash(&mut h);
        depth_compare_op.hash(&mut h);
        src_blend.hash(&mut h);
        dst_blend.hash(&mut h);
        blend_op.hash(&mut h);
        src_blend_alpha.hash(&mut h);
        dst_blend_alpha.hash(&mut h);
        blend_op_alpha.hash(&mut h);
        write_mask.hash(&mut h);
        let vi_hash = h.finish();
        let key = (vs_key, ps_key, color_format, depth_format, topology, vi_hash);
        {
            let cache = self.graphics_cache.lock();
            if let Some(&entry) = cache.get(&key) {
                return Some(entry);
            }
        }
        let compiled = self.compile_graphics_pipeline_full_ex(
            vs_words,
            ps_words,
            push_dwords,
            color_format,
            depth_format,
            depth_test_enable,
            depth_compare_op,
            topology,
            bindings,
            attrs,
            blend_enable,
            cull_mode,
            depth_write_enable,
            src_blend,
            dst_blend,
            blend_op,
            src_blend_alpha,
            dst_blend_alpha,
            blend_op_alpha,
            write_mask,
        )?;
        let mut cache = self.graphics_cache.lock();
        cache.insert(key, compiled);
        Some(compiled)
    }

    /// Records a cached SPIR-V BDA compute dispatch into the pending batch
    /// (submitted together at [`Self::flush_compute_batch`]).
    pub fn queue_compute_dispatch(
        &self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
        uav_readbacks: &[(u64, usize)],
    ) -> bool {
        self.queue_compute_dispatch_images(
            key,
            spirv_words,
            push_constants,
            groups,
            required_subgroup_size,
            uav_readbacks,
            &[],
        )
    }

    /// Like [`queue_compute_dispatch`](Self::queue_compute_dispatch), but also
    /// binds 2D sampled-image SRVs and a storage-image UAV into the shared
    /// descriptor set (`bindings 0..15` SRVs, `16..31` samplers, `32` UAV),
    /// transitioning each image's layout for the dispatch and back afterward so
    /// `readback_render_target` and later graphics passes see valid layouts.
    /// `images` entries are `(binding, image_view, image, is_uav)`.
    #[allow(clippy::too_many_arguments)]
    pub fn queue_compute_dispatch_images(
        &self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
        uav_readbacks: &[(u64, usize)],
        images: &[(u32, u64, u64, bool)],
    ) -> bool {
        let push_dwords = push_constants.len() as u32;
        let cache_key = (key, required_subgroup_size, push_dwords);
        let compiled = {
            let mut cache = self.pipeline_cache.lock();
            if let Some(&entry) = cache.get(&cache_key) {
                entry
            } else {
                let Some(entry) = self.compile_compute_pipeline(spirv_words, push_dwords, required_subgroup_size) else {
                    return false;
                };
                cache.insert(cache_key, entry);
                entry
            }
        };
        // Bind SRVs (0..15) + samplers (16..31) + UAV (32) into the shared set.
        let n_samp = crate::vk::GRAPHICS_MAX_SAMPLED_IMAGES;
        for &(binding, view, _img, is_uav) in images {
            if is_uav {
                self.update_descriptor_set_image(binding, 3, view, 0, 1); // STORAGE_IMAGE, GENERAL
            } else {
                self.update_descriptor_set_image(binding, 2, view, self.default_sampler(), 5); // SAMPLED_IMAGE, SHADER_READ_ONLY
                self.update_descriptor_set_image(n_samp + binding, 0, 0, self.default_sampler(), 0); // SAMPLER
            }
        }
        let mut batch = self.pending_batch.lock();
        let cmd_guard = self.compute_cmd.lock();
        let cmd = *cmd_guard;
        unsafe {
            if !batch.recording {
                let bi = VkCommandBufferBeginInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                    p_next: std::ptr::null(),
                    flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                    inheritance_info: std::ptr::null(),
                };
                if (self.vk.begin_cmd_buf)(cmd, &bi) != VK_SUCCESS {
                    return false;
                }
                batch.recording = true;
            }
            // Transition bound images into the layouts the dispatch reads/writes.
            for &(_binding, _view, image, is_uav) in images.iter().filter(|e| e.2 != 0) {
                let (old, new) = if is_uav {
                    (VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL, VK_IMAGE_LAYOUT_GENERAL)
                } else {
                    (VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL)
                };
                let barrier = VkImageMemoryBarrier {
                    s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                    p_next: std::ptr::null(),
                    src_access_mask: VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                    dst_access_mask: if is_uav { VK_ACCESS_SHADER_WRITE_BIT } else { VK_ACCESS_SHADER_READ_BIT },
                    old_layout: old,
                    new_layout: new,
                    src_queue_family_index: u32::MAX,
                    dst_queue_family_index: u32::MAX,
                    image,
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
                    VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                    VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    0,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    1,
                    &barrier,
                );
            }
            (self.vk.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, compiled.pipeline);
            if !images.is_empty() {
                let cur_set = *self.current_desc_set.lock();
                (self.vk.cmd_bind_descriptor_sets)(
                    cmd,
                    VK_PIPELINE_BIND_POINT_COMPUTE,
                    compiled.layout,
                    0,
                    1,
                    &cur_set,
                    0,
                    std::ptr::null(),
                );
            }
            if !push_constants.is_empty() {
                (self.vk.cmd_push_constants)(
                    cmd,
                    compiled.layout,
                    VK_SHADER_STAGE_COMPUTE_BIT,
                    0,
                    push_dwords * 4,
                    push_constants.as_ptr().cast(),
                );
            }
            (self.vk.cmd_dispatch)(cmd, groups[0], groups[1], groups[2]);
            // Transition UAVs back to COLOR_ATTACHMENT_OPTIMAL for readback/graphics.
            for &(_binding, _view, image, _is_uav) in images.iter().filter(|e| e.3) {
                let barrier = VkImageMemoryBarrier {
                    s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                    p_next: std::ptr::null(),
                    src_access_mask: VK_ACCESS_SHADER_WRITE_BIT,
                    dst_access_mask: VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                    old_layout: VK_IMAGE_LAYOUT_GENERAL,
                    new_layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                    src_queue_family_index: u32::MAX,
                    dst_queue_family_index: u32::MAX,
                    image,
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
                    VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                    0,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    1,
                    &barrier,
                );
            }
        }
        batch.dispatches += 1;
        batch.uavs.extend_from_slice(uav_readbacks);
        true
    }

    /// Submits any pending batched compute dispatches in a single `vkQueueSubmit`
    /// and syncs recorded UAV ranges back to title memory.
    pub fn flush_compute_batch(&self, sparse: Option<&VkSparseBackend<'_>>) -> bool {
        let mut batch = self.pending_batch.lock();
        let cmd_guard = self.compute_cmd.lock();
        let cmd = *cmd_guard;
        if !batch.recording || batch.dispatches == 0 {
            batch.recording = false;
            batch.dispatches = 0;
            batch.uavs.clear();
            return true;
        }
        let ok = unsafe {
            let mut good = (self.vk.end_cmd_buf)(cmd) == VK_SUCCESS;
            if good {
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
                let reset_ok = (self.vk.reset_fences)(self.device, 1, &self.batch_fence) == VK_SUCCESS;
                let sub_ok = reset_ok && (self.vk.queue_submit)(self.queue, 1, &si, self.batch_fence) == VK_SUCCESS;
                let wait_rc = if sub_ok {
                    (self.vk.wait_for_fences)(self.device, 1, &self.batch_fence, 1, 5_000_000_000)
                } else {
                    -1
                };
                if sub_ok && wait_rc != VK_SUCCESS {
                    tracing::warn!(
                        rc = wait_rc,
                        "native Vulkan compute wait failed or timed out after 5s"
                    );
                }
                good = sub_ok && wait_rc == VK_SUCCESS;
            }
            good
        };
        if ok && let Some(sparse) = sparse {
            for &(start, len) in &batch.uavs {
                if len > 0 {
                    // SAFETY: `start..start+len` came from a live `Shadow` range.
                    let dst = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
                    let _ = sparse.read_mapped(start, dst);
                }
            }
        }
        batch.recording = false;
        batch.dispatches = 0;
        batch.uavs.clear();
        unsafe { (self.vk.reset_descriptor_pool)(self.device, self.default_desc_pool, 0) };
        *self.current_desc_set.lock() = self.default_desc_set;
        ok
    }

    /// Zero-copy import of a 4 KiB-aligned host virtual allocation into a
    /// Vulkan BDA buffer via `VK_EXT_external_memory_host`.
    pub fn import_host_bda_buffer(&self, host_ptr: *mut c_void, size: u64) -> Option<VkBdaBuffer> {
        if !self.caps.external_memory_host || host_ptr.is_null() || size == 0 {
            return None;
        }
        let ext_buf = VkExternalMemoryBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT,
        };
        let bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: (&raw const ext_buf).cast(),
            flags: 0,
            size,
            usage: VK_BUFFER_USAGE_STORAGE_BUFFER_BIT
                | VK_BUFFER_USAGE_INDEX_BUFFER_BIT
                | VK_BUFFER_USAGE_VERTEX_BUFFER_BIT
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
        let Some(mem_type) = self.find_memory_type(
            reqs.memory_type_bits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
        ).or_else(|| self.find_memory_type(reqs.memory_type_bits, 0)) else {
            unsafe { (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null()) };
            return None;
        };
        let flags_info = VkMemoryAllocateFlagsInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
            p_next: std::ptr::null(),
            flags: VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT,
            device_mask: 0,
        };
        let import_info = VkImportMemoryHostPointerInfoEXT {
            s_type: VK_STRUCTURE_TYPE_IMPORT_MEMORY_HOST_POINTER_INFO_EXT,
            p_next: (&raw const flags_info).cast(),
            handle_type: VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT,
            host_pointer: host_ptr,
        };
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&raw const import_info).cast(),
            allocation_size: reqs.size.max(size),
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

    /// Waits for the last one-shot submit that used `reusable_cmd` and re-arms
    /// `oneshot_fence`, so that command buffer is never re-recorded while
    /// pending. The per-op `vkQueueWaitIdle` used to guarantee this; the fence
    /// waits only on that one submit, not on the whole queue. A submit that
    /// failed never signals the fence, so the wait is bounded: past it, the
    /// queue is drained (which also covers a wedged device by failing), and
    /// the failed submit queued nothing, leaving `reusable_cmd` free.
    fn rearm_oneshot(&self) -> bool {
        // SAFETY: `oneshot_fence` is a created fence; wait-then-reset leaves it
        // unsignaled for the submit that follows.
        unsafe {
            let waited = (self.vk.wait_for_fences)(self.device, 1, &self.oneshot_fence, 1, ONESHOT_WAIT);
            (waited == VK_SUCCESS
                || (waited == VK_TIMEOUT && (self.vk.queue_wait_idle)(self.queue) == VK_SUCCESS))
                && (self.vk.reset_fences)(self.device, 1, &self.oneshot_fence) == VK_SUCCESS
        }
    }

    /// Waits until every submit made so far has completed: `oneshot_fence` is
    /// signaled by the last one-shot submit, and queue order makes that imply
    /// all earlier submits (including the last use of an upload staging slot)
    /// completed. Used before the host rewrites a staging slot. Bounded as
    /// `rearm_oneshot`: a failed submit never signals, and the drain that
    /// takes over completes everything queued, so the slot is still safe.
    fn wait_oneshot_signaled(&self) -> bool {
        // SAFETY: `oneshot_fence` is a created fence.
        unsafe {
            let waited = (self.vk.wait_for_fences)(self.device, 1, &self.oneshot_fence, 1, ONESHOT_WAIT);
            waited == VK_SUCCESS
                || (waited == VK_TIMEOUT && (self.vk.queue_wait_idle)(self.queue) == VK_SUCCESS)
        }
    }

    /// A persistently-mapped upload staging slot of at least `size` bytes whose
    /// previous use has completed, so the host may rewrite it. The caller
    /// copies into `ptr` and submits the copy with `oneshot_fence`; the next
    /// acquire waits on that fence, so no queue drain is ever needed for
    /// uploads.
    fn acquire_upload_staging(&self, size: u64) -> Option<(u64, *mut c_void)> {
        const SLOT_COUNT: usize = 4;
        const INITIAL: u64 = 1 << 20;
        // Waited for before the lock, not under it: the wait falls back to an
        // unbounded queue drain, and a drain that never returns must not sit
        // on `upload_staging` (af-4's wedge spread through exactly that
        // hold). The wait covers this slot's previous copy the same way it
        // did under the lock: the round-robin hands a slot out again only
        // after SLOT_COUNT later acquires, each of which waited too.
        if !self.wait_oneshot_signaled() {
            return None;
        }
        let mut st = self.upload_staging.lock();
        while st.slots.len() < SLOT_COUNT {
            let buf = self.alloc_host_bda_buffer(INITIAL)?;
            let mut ptr: *mut c_void = std::ptr::null_mut();
            // SAFETY: `ptr` is a valid out pointer; the buffer is host-visible.
            let mapped = unsafe { (self.vk.map_mem)(self.device, buf.memory, 0, buf.size, 0, &mut ptr) } == VK_SUCCESS
                && !ptr.is_null();
            if !mapped {
                self.free_buffer(buf);
                return None;
            }
            st.slots.push(UploadSlot { buf, ptr });
        }
        let i = st.next;
        st.next = (st.next + 1) % st.slots.len();
        let slot = &mut st.slots[i];
        if slot.buf.size < size {
            // Grow: the wait above already covered this slot's last use, and
            // the replacement is made and mapped before the old slot goes —
            // a failure must leave the old slot usable, not half-destroyed
            // (that would unmap memory 0 on the next grow).
            let buf = self.alloc_host_bda_buffer(size.next_multiple_of(INITIAL))?;
            let mut ptr: *mut c_void = std::ptr::null_mut();
            // SAFETY: `ptr` is a valid out pointer; the buffer is host-visible.
            let mapped = unsafe { (self.vk.map_mem)(self.device, buf.memory, 0, buf.size, 0, &mut ptr) } == VK_SUCCESS
                && !ptr.is_null();
            if !mapped {
                self.free_buffer(buf);
                return None;
            }
            // SAFETY: the old slot's memory was mapped when made and is
            // unmapped only here.
            unsafe { (self.vk.unmap_mem)(self.device, slot.buf.memory) };
            self.free_buffer(std::mem::replace(&mut slot.buf, buf));
            slot.ptr = ptr;
        }
        Some((slot.buf.buffer, slot.ptr))
    }

    /// Defers destruction of a replaced sampled image (image, memory, view)
    /// until the next queue drain (`purge_retired_images`).
    fn retire_sampled_image(&self, old: NativeImage) {
        self.retired_images
            .lock()
            .push((old.0, old.1, old.2));
    }

    /// Destroys images retired since the last drain. Call only after the queue
    /// has been waited on (`flush_graphics_batch`, `readback_render_target`),
    /// so no in-flight command buffer still references their views. Holds
    /// `reusable_cmd` so an upload that read the cache entry before it was
    /// retired finishes its submit before the image is destroyed.
    fn purge_retired_images(&self) {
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

    fn compile_compute_pipeline(
        &self,
        spirv_words: &[u32],
        push_dwords: u32,
        required_subgroup_size: Option<u32>,
    ) -> Option<CachedComputePipeline> {
        let smci = VkShaderModuleCreateInfo {
            s_type: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            code_size: spirv_words.len() * 4,
            code: spirv_words.as_ptr(),
        };
        let mut module = 0u64;
        if unsafe { (self.vk.create_shader_module)(self.device, &smci, std::ptr::null(), &mut module) } != VK_SUCCESS {
            return None;
        }
        let Some(layout) = self.create_pipeline_layout(VK_SHADER_STAGE_COMPUTE_BIT, push_dwords) else {
            unsafe { (self.vk.destroy_shader_module)(self.device, module, std::ptr::null()) };
            return None;
        };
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
        tracing::info!(
            push_dwords,
            words = spirv_words.len(),
            ?required_subgroup_size,
            subgroup64 = self.caps.subgroup64,
            "compiling native Vulkan compute pipeline"
        );
        let ok = unsafe {
            (self.vk.create_compute_pipelines)(self.device, 0, 1, &cpci, std::ptr::null(), &mut pipeline) == VK_SUCCESS
        };
        unsafe { (self.vk.destroy_shader_module)(self.device, module, std::ptr::null()) };
        if !ok {
            unsafe { (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null()) };
            return None;
        }
        Some(CachedComputePipeline { layout, pipeline })
    }

    /// Dispatches a cached SPIR-V BDA compute pipeline using a reusable command buffer.
    pub fn dispatch_cached_spirv_bda(
        &self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
    ) -> bool {
        let push_dwords = push_constants.len() as u32;
        let cache_key = (key, required_subgroup_size, push_dwords);
        let compiled = {
            let mut cache = self.pipeline_cache.lock();
            if let Some(&entry) = cache.get(&cache_key) {
                entry
            } else {
                let Some(entry) = self.compile_compute_pipeline(spirv_words, push_dwords, required_subgroup_size) else {
                    return false;
                };
                cache.insert(cache_key, entry);
                entry
            }
        };
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        let rearmed = self.rearm_oneshot();
        unsafe {
            let bi = VkCommandBufferBeginInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                p_next: std::ptr::null(),
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                inheritance_info: std::ptr::null(),
            };
            let mut good = rearmed && (self.vk.begin_cmd_buf)(cmd, &bi) == VK_SUCCESS;
            if good {
                (self.vk.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, compiled.pipeline);
                if !push_constants.is_empty() {
                    (self.vk.cmd_push_constants)(
                        cmd,
                        compiled.layout,
                        VK_SHADER_STAGE_COMPUTE_BIT,
                        0,
                        push_dwords * 4,
                        push_constants.as_ptr().cast(),
                    );
                }
                (self.vk.cmd_dispatch)(cmd, groups[0], groups[1], groups[2]);
                good = (self.vk.end_cmd_buf)(cmd) == VK_SUCCESS;
            }
            if good {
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
                let reset_ok = (self.vk.reset_fences)(self.device, 1, &self.oneshot_fence) == VK_SUCCESS;
                let sub_ok = reset_ok && (self.vk.queue_submit)(self.queue, 1, &si, self.oneshot_fence) == VK_SUCCESS;
                let wait_rc = if sub_ok {
                    (self.vk.wait_for_fences)(self.device, 1, &self.oneshot_fence, 1, 5_000_000_000)
                } else {
                    -1
                };
                if sub_ok && wait_rc != VK_SUCCESS {
                    tracing::warn!(
                        rc = wait_rc,
                        "native Vulkan compute wait failed or timed out after 5s"
                    );
                }
                good = sub_ok && wait_rc == VK_SUCCESS;
            }
            good
        }
    }

    /// Allocates a host-visible `VK_EXT_descriptor_buffer` resource descriptor
    /// buffer with a 64-bit BDA pointer.
    pub fn alloc_descriptor_buffer(&self, size: u64) -> Option<VkBdaBuffer> {
        if !self.caps.descriptor_buffer || size == 0 {
            return None;
        }
        let bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            size,
            usage: VK_BUFFER_USAGE_RESOURCE_DESCRIPTOR_BUFFER_BIT_EXT
                | VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT,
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

    /// Begins a batched native Vulkan command buffer for recording multiple
    /// compute dispatches in a single `vkQueueSubmit`.
    pub fn begin_batch(&self) -> Option<VkBatch<'_>> {
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        let rearmed = self.rearm_oneshot();
        let bi = VkCommandBufferBeginInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            p_next: std::ptr::null(),
            flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
            inheritance_info: std::ptr::null(),
        };
        if !rearmed {
            return None;
        }
        // SAFETY: `reusable_cmd`, re-armed above so nothing pending uses it.
        if unsafe { (self.vk.begin_cmd_buf)(cmd, &bi) } != VK_SUCCESS {
            return None;
        }
        Some(VkBatch { ctx: self, cmd_guard, dispatches: 0 })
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
        let Some(layout) = self.create_pipeline_layout(VK_SHADER_STAGE_COMPUTE_BIT, push_constants.len() as u32) else {
            unsafe { (self.vk.destroy_shader_module)(self.device, module, std::ptr::null()) };
            return false;
        };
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
        let cmd_guard = self.reusable_cmd.lock();
        let cmd = *cmd_guard;
        let rearmed = self.rearm_oneshot();
        let ran = unsafe {
            let bi = VkCommandBufferBeginInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                p_next: std::ptr::null(),
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                inheritance_info: std::ptr::null(),
            };
            let mut good = rearmed && (self.vk.begin_cmd_buf)(cmd, &bi) == VK_SUCCESS;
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
                let reset_ok = (self.vk.reset_fences)(self.device, 1, &self.oneshot_fence) == VK_SUCCESS;
                let sub_ok = reset_ok && (self.vk.queue_submit)(self.queue, 1, &si, self.oneshot_fence) == VK_SUCCESS;
                let wait_rc = if sub_ok {
                    (self.vk.wait_for_fences)(self.device, 1, &self.oneshot_fence, 1, 5_000_000_000)
                } else {
                    -1
                };
                if sub_ok && wait_rc != VK_SUCCESS {
                    tracing::warn!(
                        rc = wait_rc,
                        "native Vulkan compute wait failed or timed out after 5s"
                    );
                }
                good = sub_ok && wait_rc == VK_SUCCESS;
            }
            (self.vk.destroy_pipeline)(self.device, pipeline, std::ptr::null());
            (self.vk.destroy_pipeline_layout)(self.device, layout, std::ptr::null());
            (self.vk.destroy_shader_module)(self.device, module, std::ptr::null());
            good
        };
        drop(cmd_guard);
        ran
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

/// Batched native Vulkan command buffer recording multiple compute dispatches
/// into a single `vkQueueSubmit`.
pub struct VkBatch<'a> {
    ctx: &'a VkContext,
    cmd_guard: crate::vklock::NativeGuard<'a, *mut c_void>,
    dispatches: usize,
}

impl VkBatch<'_> {
    pub fn dispatch_bda(
        &mut self,
        key: [u8; 32],
        spirv_words: &[u32],
        push_constants: &[u32],
        groups: [u32; 3],
        required_subgroup_size: Option<u32>,
    ) -> bool {
        let push_dwords = push_constants.len() as u32;
        let cache_key = (key, required_subgroup_size, push_dwords);
        let compiled = {
            let mut cache = self.ctx.pipeline_cache.lock();
            if let Some(&entry) = cache.get(&cache_key) {
                entry
            } else {
                let Some(entry) = self.ctx.compile_compute_pipeline(spirv_words, push_dwords, required_subgroup_size) else {
                    return false;
                };
                cache.insert(cache_key, entry);
                entry
            }
        };
        let cmd = *self.cmd_guard;
        unsafe {
            (self.ctx.vk.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, compiled.pipeline);
            if !push_constants.is_empty() {
                (self.ctx.vk.cmd_push_constants)(
                    cmd,
                    compiled.layout,
                    VK_SHADER_STAGE_COMPUTE_BIT,
                    0,
                    push_dwords * 4,
                    push_constants.as_ptr().cast(),
                );
            }
            (self.ctx.vk.cmd_dispatch)(cmd, groups[0], groups[1], groups[2]);
        }
        self.dispatches += 1;
        true
    }

    pub fn submit_and_wait(self) -> bool {
        let cmd = *self.cmd_guard;
        unsafe {
            if (self.ctx.vk.end_cmd_buf)(cmd) != VK_SUCCESS {
                return false;
            }
            if self.dispatches == 0 {
                return true;
            }
            let _ql = self.ctx.queue_lock.lock();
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
            (self.ctx.vk.queue_submit)(self.ctx.queue, 1, &si, self.ctx.oneshot_fence) == VK_SUCCESS
                && (self.ctx.vk.queue_wait_idle)(self.ctx.queue) == VK_SUCCESS
        }
    }
}

/// Native Vulkan `2^40`-byte sparse buffer implementing [`GpuMemoryBackend`]
/// with a single 64-bit BDA base pointer and batched `vkQueueBindSparse`.
pub struct VkSparseBackend<'a> {
    ctx: &'a VkContext,
    pub buffer: u64,
    pub bda_base: u64,
    mem_type: u32,
    host_visible: bool,
    state: Mutex<SparseState>,
}

struct SparseState {
    mapped: HashMap<u32, (usize, u32)>,
    host_imported: std::collections::HashSet<u32>,
    host_heaps: Vec<u64>,
    free: Vec<Vec<u32>>,
    heaps: Vec<u64>,
    heap_ptrs: Vec<*mut u8>,
    max_heaps: usize,
    pending: Vec<VkSparseMemoryBind>,
}

// SAFETY: `heap_ptrs` are persistent coherent host-visible mappings guarded by `state`.
unsafe impl Send for SparseState {}
unsafe impl Sync for SparseState {}

impl<'a> VkSparseBackend<'a> {
    pub fn new(ctx: &'a VkContext, caps: &Caps) -> Option<Self> {
        if !ctx.caps.sparse_residency_buffer || !ctx.caps.buffer_device_address {
            return None;
        }
        let ext_buf = VkExternalMemoryBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT,
        };
        let mut bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: if ctx.caps.external_memory_host {
                (&raw const ext_buf).cast()
            } else {
                std::ptr::null()
            },
            flags: VK_BUFFER_CREATE_SPARSE_BINDING_BIT | VK_BUFFER_CREATE_SPARSE_RESIDENCY_BIT,
            size: ADDRESS_SPAN,
            usage: VK_BUFFER_USAGE_STORAGE_BUFFER_BIT
                | VK_BUFFER_USAGE_INDEX_BUFFER_BIT
                | VK_BUFFER_USAGE_VERTEX_BUFFER_BIT
                | VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT
                | VK_BUFFER_USAGE_TRANSFER_SRC_BIT
                | VK_BUFFER_USAGE_TRANSFER_DST_BIT,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            queue_family_indices: std::ptr::null(),
        };
        let mut buffer = 0u64;
        if unsafe { (ctx.vk.create_buffer)(ctx.device, &bci, std::ptr::null(), &mut buffer) } != VK_SUCCESS {
            bci.p_next = std::ptr::null();
            if unsafe { (ctx.vk.create_buffer)(ctx.device, &bci, std::ptr::null(), &mut buffer) } != VK_SUCCESS {
                return None;
            }
        }
        let mut reqs = VkMemoryRequirements::default();
        unsafe { (ctx.vk.get_buf_mem_reqs)(ctx.device, buffer, &mut reqs) };
        let hv = VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
        let (mem_type, host_visible) = if let Some(t) = ctx.find_memory_type(reqs.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT | hv) {
            (t, true)
        } else if let Some(t) = ctx.find_memory_type(reqs.memory_type_bits, hv) {
            (t, true)
        } else {
            (ctx.find_memory_type(reqs.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)?, false)
        };
        let bdai = VkBufferDeviceAddressInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO,
            p_next: std::ptr::null(),
            buffer,
        };
        let bda_base = unsafe { (ctx.vk.get_bda)(ctx.device, &bdai) };
        tracing::info!(bda_base = format_args!("{bda_base:#x}"), bda_end = format_args!("{:#x}", bda_base + ADDRESS_SPAN), size = ADDRESS_SPAN, "native Vulkan sparse BDA buffer created");
        let budget = memory_plan(caps).budget;
        let max_heaps = ((budget / 2) / (u64::from(CHUNK_TILES) * TILE_SIZE)).max(1) as usize;
        let backend = Self {
            ctx,
            buffer,
            bda_base,
            mem_type,
            host_visible,
            state: Mutex::new(SparseState {
                mapped: HashMap::new(),
                host_imported: std::collections::HashSet::new(),
                host_heaps: Vec::new(),
                free: Vec::new(),
                heaps: Vec::new(),
                heap_ptrs: Vec::new(),
                max_heaps,
                pending: Vec::new(),
            }),
        };
        // Map BDA tile 0 (offset 0) to a shared zero page so the emitter's
        // bad-address guard (redirect to BDA offset 0) reads defined zeros
        // instead of faulting on an unmapped page.
        if GpuMemoryBackend::map_pages(&backend, 0, 1, PageHome::DeviceVram) {
            GpuMemoryBackend::flush_mappings(&backend);
            let zeros = vec![0u8; TILE_SIZE as usize];
            let _ = backend.write_mapped(0, &zeros);
        }
        Some(backend)
    }

    fn alloc_chunk(&self) -> Option<(u64, *mut u8)> {
        let flags_info = VkMemoryAllocateFlagsInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
            p_next: std::ptr::null(),
            flags: VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT,
            device_mask: 0,
        };
        let chunk_size = u64::from(CHUNK_TILES) * TILE_SIZE;
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&raw const flags_info).cast(),
            allocation_size: chunk_size,
            memory_type_index: self.mem_type,
        };
        let mut mem = 0u64;
        if unsafe { (self.ctx.vk.alloc_mem)(self.ctx.device, &mai, std::ptr::null(), &mut mem) } != VK_SUCCESS {
            return None;
        }
        let mut ptr = std::ptr::null_mut();
        if self.host_visible
            && unsafe { (self.ctx.vk.map_mem)(self.ctx.device, mem, 0, chunk_size, 0, &mut ptr) } != VK_SUCCESS
        {
            ptr = std::ptr::null_mut();
        }
        Some((mem, ptr.cast::<u8>()))
    }

    /// Zero-copy imports full 64 KiB tiles within `[addr, addr + len)` directly
    /// from host virtual memory via `VK_EXT_external_memory_host`, skipping copies
    /// in [`Self::write_mapped`] and [`Self::read_mapped`].
    pub fn ensure_host_imported(&self, _addr: u64, _len: usize) -> usize {
        // Zero-copy per-tile import is allowed only when the host exposes
        // `VK_EXT_external_memory_host` and the driver does NOT alias title
        // memory (no unified-memory alias): the patched RADV's
        // AMDGPU_VA_OP_REPLACE fails with -ENOENT when a title VA already has a
        // PTE from the UM alias. Otherwise fall through to ensure_mapped +
        // write_mapped (shared alloc_chunk tiles), which copies the title bytes
        // without a per-tile import.
        if !(self.ctx.caps.external_memory_host && !um_alias_active()) {
            return 0;
        }
        // Import path retained for the non-UM host-memory case; the per-tile
        // VkDeviceMemory import is not yet wired, so fall through.
        0
    }

    /// Ensures `[addr, addr + len)` is mapped in the `2^40` sparse buffer.
    pub fn ensure_mapped(&self, addr: u64, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = addr.checked_add(len as u64) else {
            return false;
        };
        if end > ADDRESS_SPAN {
            return false;
        }
        let first = addr & !(TILE_SIZE - 1);
        let last_tile = (end - 1) & !(TILE_SIZE - 1);
        let pages = ((last_tile - first) / TILE_SIZE + 1) as usize;
        if GpuMemoryBackend::map_pages(self, first, pages, PageHome::DeviceVram) {
            GpuMemoryBackend::flush_mappings(self);
            true
        } else {
            false
        }
    }

    /// Copies host bytes into already-mapped host-visible sparse tiles.
    pub fn write_mapped(&self, addr: u64, src: &[u8]) -> bool {
        if !self.host_visible || src.is_empty() {
            return src.is_empty();
        }
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut off = 0usize;
        while off < src.len() {
            let cur = addr + off as u64;
            let tile = (cur / TILE_SIZE) as u32;
            let in_tile = (cur % TILE_SIZE) as usize;
            let chunk = (src.len() - off).min(TILE_SIZE as usize - in_tile);
            if s.host_imported.contains(&tile) {
                off += chunk;
                continue;
            }
            let Some(&(heap_idx, heap_tile)) = s.mapped.get(&tile) else {
                return false;
            };
            let base = s.heap_ptrs[heap_idx];
            if base.is_null() {
                return false;
            }
            unsafe {
                let dst = base.add(heap_tile as usize * TILE_SIZE as usize + in_tile);
                std::ptr::copy_nonoverlapping(src.as_ptr().add(off), dst, chunk);
            }
            off += chunk;
        }
        true
    }

    /// Whether `[addr, addr + len)` is fully mapped in the sparse BDA buffer.
    pub fn is_mapped(&self, addr: u64, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let first = (addr / TILE_SIZE) as u32;
        let last = ((addr + len as u64 - 1) / TILE_SIZE) as u32;
        (first..=last).all(|t| s.mapped.contains_key(&t) || s.host_imported.contains(&t))
    }

    /// Reads bytes from already-mapped host-visible sparse tiles.
    pub fn read_mapped(&self, addr: u64, dst: &mut [u8]) -> bool {
        if !self.host_visible || dst.is_empty() {
            return dst.is_empty();
        }
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut off = 0usize;
        while off < dst.len() {
            let cur = addr + off as u64;
            let tile = (cur / TILE_SIZE) as u32;
            let in_tile = (cur % TILE_SIZE) as usize;
            let chunk = (dst.len() - off).min(TILE_SIZE as usize - in_tile);
            if s.host_imported.contains(&tile) {
                off += chunk;
                continue;
            }
            let Some(&(heap_idx, heap_tile)) = s.mapped.get(&tile) else {
                return false;
            };
            let base = s.heap_ptrs[heap_idx];
            if base.is_null() {
                return false;
            }
            unsafe {
                let src = base.add(heap_tile as usize * TILE_SIZE as usize + in_tile);
                std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr().add(off), chunk);
            }
            off += chunk;
        }
        true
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
            for &mem in &s.host_heaps {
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
            if s.mapped.contains_key(&tile) || s.host_imported.contains(&tile) {
                continue;
            }
            let (heap_idx, heap_tile) = if let Some(h) = s.free.iter().position(|f| !f.is_empty()) {
                (h, s.free[h].pop().unwrap())
            } else if s.heaps.len() < s.max_heaps {
                let Some((mem, ptr)) = self.alloc_chunk() else {
                    return false;
                };
                s.heaps.push(mem);
                s.heap_ptrs.push(ptr);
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
        // Bind in bounded batches: a single vkQueueBindSparse with thousands of
        // binds can fail (rc=-4) at the world transition, leaving the BDA buffer
        // unmapped and the title writing to a null pointer. Chunk to 256.
        let _ql = self.ctx.queue_lock.lock();
        for chunk in binds.chunks(256) {
            let buf_bind = VkSparseBufferMemoryBindInfo {
                buffer: self.buffer,
                bind_count: chunk.len() as u32,
                binds: chunk.as_ptr(),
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
                let rc = (self.ctx.vk.queue_bind_sparse)(self.ctx.queue, 1, &bsi, 0);
                if rc != VK_SUCCESS {
                    let first_bad = chunk.first().map(|b| (b.resource_offset, b.size, b.memory, b.memory_offset));
                    tracing::warn!(
                        rc,
                        bind_count = chunk.len(),
                        first = ?first_bad,
                        "native Vulkan: queue_bind_sparse (BDA buffer) failed"
                    );
                }
                // No queue_wait_idle per chunk: binds and later submits are
                // ordered on the same queue, and the bound tiles are written by
                // the host (host-visible memory), not read back by the CPU.
            }
        }
    }
}

#[cfg(test)]
mod feat_tests {
    use super::*;

    /// `VkBool32` members of `VkPhysicalDeviceFeatures`, in header order.
    const CORE: [&str; 55] = [
        "robustBufferAccess", "fullDrawIndexUint32", "imageCubeArray", "independentBlend", "geometryShader",
        "tessellationShader", "sampleRateShading", "dualSrcBlend", "logicOp", "multiDrawIndirect",
        "drawIndirectFirstInstance", "depthClamp", "depthBiasClamp", "fillModeNonSolid", "depthBounds", "wideLines",
        "largePoints", "alphaToOne", "multiViewport", "samplerAnisotropy", "textureCompressionETC2",
        "textureCompressionASTC_LDR", "textureCompressionBC", "occlusionQueryPrecise", "pipelineStatisticsQuery",
        "vertexPipelineStoresAndAtomics", "fragmentStoresAndAtomics", "shaderTessellationAndGeometryPointSize",
        "shaderImageGatherExtended", "shaderStorageImageExtendedFormats", "shaderStorageImageMultisample",
        "shaderStorageImageReadWithoutFormat", "shaderStorageImageWriteWithoutFormat",
        "shaderUniformBufferArrayDynamicIndexing", "shaderSampledImageArrayDynamicIndexing",
        "shaderStorageBufferArrayDynamicIndexing", "shaderStorageImageArrayDynamicIndexing", "shaderClipDistance",
        "shaderCullDistance", "shaderFloat64", "shaderInt64", "shaderInt16", "shaderResourceResidency",
        "shaderResourceMinLod", "sparseBinding", "sparseResidencyBuffer", "sparseResidencyImage2D",
        "sparseResidencyImage3D", "sparseResidency2Samples", "sparseResidency4Samples", "sparseResidency8Samples",
        "sparseResidency16Samples", "sparseResidencyAliased", "variableMultisampleRate", "inheritedQueries",
    ];

    /// `VkBool32` members of `VkPhysicalDeviceVulkan12Features`, in header order.
    const V12: [&str; 47] = [
        "samplerMirrorClampToEdge", "drawIndirectCount", "storageBuffer8BitAccess",
        "uniformAndStorageBuffer8BitAccess", "storagePushConstant8", "shaderBufferInt64Atomics",
        "shaderSharedInt64Atomics", "shaderFloat16", "shaderInt8", "descriptorIndexing",
        "shaderInputAttachmentArrayDynamicIndexing", "shaderUniformTexelBufferArrayDynamicIndexing",
        "shaderStorageTexelBufferArrayDynamicIndexing", "shaderUniformBufferArrayNonUniformIndexing",
        "shaderSampledImageArrayNonUniformIndexing", "shaderStorageBufferArrayNonUniformIndexing",
        "shaderStorageImageArrayNonUniformIndexing", "shaderInputAttachmentArrayNonUniformIndexing",
        "shaderUniformTexelBufferArrayNonUniformIndexing", "shaderStorageTexelBufferArrayNonUniformIndexing",
        "descriptorBindingUniformBufferUpdateAfterBind", "descriptorBindingSampledImageUpdateAfterBind",
        "descriptorBindingStorageImageUpdateAfterBind", "descriptorBindingStorageBufferUpdateAfterBind",
        "descriptorBindingUniformTexelBufferUpdateAfterBind", "descriptorBindingStorageTexelBufferUpdateAfterBind",
        "descriptorBindingUpdateUnusedWhilePending", "descriptorBindingPartiallyBound",
        "descriptorBindingVariableDescriptorCount", "runtimeDescriptorArray", "samplerFilterMinmax",
        "scalarBlockLayout", "imagelessFramebuffer", "uniformBufferStandardLayout", "shaderSubgroupExtendedTypes",
        "separateDepthStencilLayouts", "hostQueryReset", "timelineSemaphore", "bufferDeviceAddress",
        "bufferDeviceAddressCaptureReplay", "bufferDeviceAddressMultiDevice", "vulkanMemoryModel",
        "vulkanMemoryModelDeviceScope", "vulkanMemoryModelAvailabilityVisibilityChains",
        "shaderOutputViewportIndex", "shaderOutputLayer", "subgroupBroadcastDynamicId",
    ];

    /// `VkBool32` members of `VkPhysicalDeviceVulkan13Features`, in header order.
    const V13: [&str; 15] = [
        "robustImageAccess", "inlineUniformBlock", "descriptorBindingInlineUniformBlockUpdateAfterBind",
        "pipelineCreationCacheControl", "privateData", "shaderDemoteToHelperInvocation",
        "shaderTerminateInvocation", "subgroupSizeControl", "computeFullSubgroups", "synchronization2",
        "textureCompressionASTC_HDR", "shaderZeroInitializeWorkgroupMemory", "dynamicRendering",
        "shaderIntegerDotProduct", "maintenance4",
    ];

    fn at(list: &[&str], name: &str) -> usize {
        list.iter().position(|n| *n == name).unwrap_or_else(|| panic!("{name} not in list"))
    }

    #[test]
    fn feature_indices_follow_the_header_order() {
        assert_eq!(feat::SHADER_INT64, at(&CORE, "shaderInt64"));
        assert_eq!(feat::SPARSE_BINDING, at(&CORE, "sparseBinding"));
        assert_eq!(feat::SPARSE_RESIDENCY_BUFFER, at(&CORE, "sparseResidencyBuffer"));
        assert_eq!(feat::SPARSE_RESIDENCY_IMAGE_2D, at(&CORE, "sparseResidencyImage2D"));
        assert_eq!(feat::BUFFER_DEVICE_ADDRESS, at(&V12, "bufferDeviceAddress"));
        assert_eq!(feat::SUBGROUP_SIZE_CONTROL, at(&V13, "subgroupSizeControl"));
        assert_eq!(feat::DYNAMIC_RENDERING, at(&V13, "dynamicRendering"));
    }

    #[test]
    fn feature_structs_hold_every_member() {
        assert_eq!(VkPhysicalDeviceFeatures::default().f.len(), CORE.len());
        assert_eq!(VkPhysicalDeviceVulkan12Features::default().f.len(), V12.len());
        assert_eq!(VkPhysicalDeviceVulkan13Features::default().f.len(), V13.len());
        assert_eq!(std::mem::offset_of!(VkPhysicalDeviceVulkan12Features, f), 2 * std::mem::size_of::<usize>());
        assert_eq!(std::mem::offset_of!(VkPhysicalDeviceVulkan13Features, f), 2 * std::mem::size_of::<usize>());
        assert_eq!(std::mem::offset_of!(VkPhysicalDeviceFeatures2, features), 2 * std::mem::size_of::<usize>());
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

    #[test]
    fn native_vulkan_imports_host_pointer_zero_copy_bda() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        let Some(ctx) = VkContext::new() else {
            return;
        };
        if !ctx.caps.external_memory_host {
            return;
        }
        let size = 65536u64;
        let host_ptr = unsafe { VirtualAlloc(std::ptr::null(), size as usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        assert!(!host_ptr.is_null());
        let imported = ctx.import_host_bda_buffer(host_ptr, size);
        if let Some(buf) = imported {
            assert_ne!(buf.bda, 0);
            ctx.free_buffer(buf);
        }
        unsafe { VirtualFree(host_ptr, 0, MEM_RELEASE) };
    }

    #[test]
    fn native_vulkan_batches_dispatches_and_allocates_descriptor_buffer() {
        let Some(ctx) = VkContext::new() else {
            return;
        };
        if ctx.caps.descriptor_buffer {
            let db = ctx.alloc_descriptor_buffer(4096).expect("descriptor buffer");
            assert_ne!(db.bda, 0);
            ctx.free_buffer(db);
        }
        let words: &[u32] = &[
            (0b111101 << 26) | (0x00 << 18) | (6 << 6) | 2,
            125 << 25,
            (0b110111 << 26) | (0x32 << 18) | (2 << 14),
            (0 << 16) | (0 << 8) | 0,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        let mut code = Vec::with_capacity(words.len() * 4);
        for &w in words {
            code.extend_from_slice(&w.to_le_bytes());
        }
        let prog = victory_shader::ir::build(&code, true, 8).expect("valid IR");
        let spv = victory_shader::emit::spirv::emit_compute_bda(&prog, [1, 1, 1]).expect("SPIR-V");

        let b1 = ctx.alloc_host_bda_buffer(16).expect("b1");
        let b2 = ctx.alloc_host_bda_buffer(16).expect("b2");
        assert!(ctx.write_buffer(&b1, &[0u8; 16]));
        assert!(ctx.write_buffer(&b2, &[0u8; 16]));

        let key = [0x42u8; 32];
        let mut batch = ctx.begin_batch().expect("begin_batch");
        let mut p1 = [0u32; 18];
        p1[0] = b1.bda as u32;
        p1[1] = (b1.bda >> 32) as u32;
        let mut p2 = [0u32; 18];
        p2[0] = b2.bda as u32;
        p2[1] = (b2.bda >> 32) as u32;
        assert!(batch.dispatch_bda(key, &spv.words, &p1, [1, 1, 1], spv.required_subgroup_size));
        assert!(batch.dispatch_bda(key, &spv.words, &p2, [1, 1, 1], spv.required_subgroup_size));
        assert!(batch.submit_and_wait());

        ctx.free_buffer(b1);
        ctx.free_buffer(b2);
    }

    #[test]
    fn native_vulkan_creates_sparse_image_2d_and_graphics_pipeline() {
        let Some(ctx) = VkContext::new() else {
            return;
        };
        if ctx.caps.sparse_residency_image_2d {
            let (img, reqs) = ctx.create_sparse_image_2d(1024, 1024, 1, 37).expect("sparse 2D image");
            assert_ne!(img, 0);
            assert!(reqs.size > 0);
            ctx.destroy_image(img);
        }
        let vs_words: &[u32] = &[
            (0b0111111 << 25) | (1 << 17) | (0x06 << 9) | 256,
            (0b111110 << 26) | (1 << 11) | (12 << 4) | 0xf,
            (1 << 24) | (1 << 16) | (1 << 8) | 1,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        let ps_words: &[u32] = &[
            (0b0111111 << 25) | (0 << 17) | (0x01 << 9) | 242,
            (0b111110 << 26) | (1 << 11) | (0 << 4) | 0xf,
            0,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        let to_bytes = |ws: &[u32]| {
            let mut out = Vec::with_capacity(ws.len() * 4);
            for &w in ws {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };
        let vs_prog = victory_shader::ir::build(&to_bytes(vs_words), true, 8).expect("VS IR");
        let ps_prog = victory_shader::ir::build(&to_bytes(ps_words), true, 8).expect("PS IR");
        let vs_spv = victory_shader::emit::spirv::emit_vertex_bda(&vs_prog).expect("VS SPIR-V");
        let ps_spv = victory_shader::emit::spirv::emit_pixel_bda(&ps_prog).expect("PS SPIR-V");
        let (layout, pso) = ctx
            .compile_graphics_pipeline(&vs_spv.words, &ps_spv.words, 32, 37)
            .expect("dynamic rendering graphics pipeline");
        assert_ne!(layout, 0);
        assert_ne!(pso, 0);
        ctx.destroy_graphics_pipeline(layout, pso);
    }

    #[test]
    fn native_vulkan_executes_dynamic_rendering_draw_on_sparse_image() {
        let Some(ctx) = VkContext::new() else {
            return;
        };
        if !ctx.caps.sparse_residency_image_2d {
            return;
        }
        let (img, reqs) = ctx.create_sparse_image_2d(64, 64, 1, 37).expect("sparse 2D image");
        let mem = ctx.bind_sparse_image_2d(img, &reqs).expect("bind sparse 2D image");
        let view = ctx.create_image_view_2d(img, 37).expect("image view");

        let vs_words: &[u32] = &[
            (0b0111111 << 25) | (1 << 17) | (0x06 << 9) | 256,
            (0b111110 << 26) | (1 << 11) | (12 << 4) | 0xf,
            (1 << 24) | (1 << 16) | (1 << 8) | 1,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        let ps_words: &[u32] = &[
            (0b0111111 << 25) | (0 << 17) | (0x01 << 9) | 242,
            (0b111110 << 26) | (1 << 11) | (0 << 4) | 0xf,
            0,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        let to_bytes = |ws: &[u32]| {
            let mut out = Vec::with_capacity(ws.len() * 4);
            for &w in ws {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };
        let vs_prog = victory_shader::ir::build(&to_bytes(vs_words), true, 8).expect("VS IR");
        let ps_prog = victory_shader::ir::build(&to_bytes(ps_words), true, 8).expect("PS IR");
        let vs_spv = victory_shader::emit::spirv::emit_vertex_bda(&vs_prog).expect("VS SPIR-V");
        let ps_spv = victory_shader::emit::spirv::emit_pixel_bda(&ps_prog).expect("PS SPIR-V");
        let (layout, pso) = ctx
            .compile_graphics_pipeline(&vs_spv.words, &ps_spv.words, 32, 37)
            .expect("dynamic rendering graphics pipeline");

        let push = [0u32; 18];
        assert!(ctx.execute_graphics_pass(layout, pso, view, 64, 64, &push, 3, 1));

        ctx.destroy_graphics_pipeline(layout, pso);
        ctx.destroy_image_view(view);
        ctx.destroy_image(img);
        ctx.free_memory(mem);
    }

    #[test]
    fn native_vulkan_sparse_zero_copy_host_import() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        let Some(ctx) = VkContext::new() else {
            return;
        };
        let caps = crate::caps::Caps::unknown();
        let Some(sparse) = VkSparseBackend::new(&ctx, &caps) else {
            return;
        };
        let host_ptr = unsafe { VirtualAlloc(std::ptr::null(), 65536, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        assert!(!host_ptr.is_null());
        let addr = host_ptr as u64;
        if addr < ADDRESS_SPAN {
            let n = sparse.ensure_host_imported(addr, 65536);
            assert!(n <= 1);
            assert!(sparse.ensure_mapped(addr, 65536));
        }
        unsafe { VirtualFree(host_ptr, 0, MEM_RELEASE) };
    }

    #[test]
    fn native_vulkan_compiles_graphics_pipeline_with_descriptor_set_0() {
        let Some(ctx) = VkContext::new() else {
            return;
        };
        let to_bytes = |ws: &[u32]| {
            let mut out = Vec::with_capacity(ws.len() * 4);
            for &w in ws {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };
        let vs_words: &[u32] = &[
            (0b0111111 << 25) | (1 << 17) | (0x06 << 9) | 256,
            (0b111110 << 26) | (1 << 11) | (12 << 4) | 0xf,
            (1 << 24) | (1 << 16) | (1 << 8) | 1,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        // PS with MIMG image_sample so SPIR-V declares DescriptorSet 0 bindings 0/1/2.
        let ps_words: &[u32] = &[
            (0b111100 << 26) | (0x20 << 18) | (0xf << 8),
            0,
            (0b111110 << 26) | (1 << 11) | (0 << 4) | 0xf,
            0,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        let vs_prog = victory_shader::ir::build(&to_bytes(vs_words), true, 8).expect("VS IR");
        let ps_prog = victory_shader::ir::build(&to_bytes(ps_words), true, 8).expect("PS IR");
        let vs_spv = victory_shader::emit::spirv::emit_vertex_bda(&vs_prog).expect("VS SPIR-V");
        let ps_spv = victory_shader::emit::spirv::emit_pixel_bda(&ps_prog).expect("PS SPIR-V");
        let (layout, pso) = ctx
            .compile_graphics_pipeline(&vs_spv.words, &ps_spv.words, 32, 37)
            .expect("graphics pipeline with DescriptorSet 0");
        ctx.destroy_graphics_pipeline(layout, pso);
    }

    #[test]
    fn native_vulkan_executes_graphics_pass_with_depth_and_descriptor_image() {
        let Some(ctx) = VkContext::new() else {
            return;
        };
        if !ctx.caps.sparse_residency_image_2d {
            return;
        }
        let (color_view, cw, ch) = ctx
            .get_or_create_render_target(1, 64, 64, 37)
            .expect("sparse color target");
        let (depth_view, dw, dh) = ctx
            .get_or_create_depth_target(2, 64, 64, 126)
            .expect("sparse depth target");
        assert_eq!((cw, ch), (64, 64));
        assert_eq!((dw, dh), (64, 64));

        // Also exercise update_descriptor_set_image for binding 0 (sampled image).
        ctx.update_descriptor_set_image(0, 2, color_view, 0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL);

        let vs_words: &[u32] = &[
            (0b0111111 << 25) | (1 << 17) | (0x06 << 9) | 256,
            (0b111110 << 26) | (1 << 11) | (12 << 4) | 0xf,
            (1 << 24) | (1 << 16) | (1 << 8) | 1,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        let ps_words: &[u32] = &[
            (0b0111111 << 25) | (0 << 17) | (0x01 << 9) | 242,
            (0b111110 << 26) | (1 << 11) | (0 << 4) | 0xf,
            0,
            (0b1011_1111_1 << 23) | (0x01 << 16),
        ];
        let to_bytes = |ws: &[u32]| {
            let mut out = Vec::with_capacity(ws.len() * 4);
            for &w in ws {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };
        let vs_prog = victory_shader::ir::build(&to_bytes(vs_words), true, 8).expect("VS IR");
        let ps_prog = victory_shader::ir::build(&to_bytes(ps_words), true, 8).expect("PS IR");
        let vs_spv = victory_shader::emit::spirv::emit_vertex_bda(&vs_prog).expect("VS SPIR-V");
        let ps_spv = victory_shader::emit::spirv::emit_pixel_bda(&ps_prog).expect("PS SPIR-V");
        let (layout, pso) = ctx
            .compile_graphics_pipeline_with_depth(&vs_spv.words, &ps_spv.words, 32, 37, 126)
            .expect("graphics pipeline with D32_SFLOAT depth");

        let push = [0u32; 32];
        assert!(ctx.execute_graphics_pass_with_depth(layout, pso, color_view, Some(depth_view), 64, 64, &push, 3, 1));
        assert!(ctx.has_render_target(1));
        let (rgba, rw, rh) = ctx.readback_render_target(1).expect("readback RGBA8 render target");
        assert_eq!((rw, rh), (64, 64));
        assert_eq!(rgba.len(), 64 * 64 * 4);
        // Clear value is (0, 0, 0, 1.0) -> alpha channel must be 255.
        assert_eq!(rgba[3], 255);
        ctx.destroy_graphics_pipeline(layout, pso);
    }
}
