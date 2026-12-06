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

mod compute;
mod context;
mod graphics;
mod image;
mod memory;
mod sparse;
mod submit;
mod swapchain;
mod target;
#[cfg(test)]
mod feat_tests;
#[cfg(test)]
mod tests;

pub use compute::VkBatch;
pub use sparse::VkSparseBackend;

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
