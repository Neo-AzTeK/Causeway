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
