# Native Vulkan Renderer (Bypass D3D12 / vkd3d-proton)

status: open

Replace the D3D12 + `vkd3d-proton` + software `memory.rs` live execution loop
with native Vulkan 1.3+ (`Caps::vulkan_native` -> `BackendKind::VulkanNative`)
to eliminate per-frame view creation, software page-table rewrites, and shadow
buffer copies.

## Pillars

1. **Full GFX10 -> SPIR-V coverage (`crates/victory-shader/src/emit/spirv.rs`)** — `in progress`
   - Base compute/vertex/pixel SPIR-V emitters and tests exist (`translate_{compute,vertex,pixel}_spirv`, `Shader::spirv`).
   - Still needed: remaining SALU/VALU opcodes hit by live compute shaders and validating all emitted SPIR-V before pipeline creation.

2. **Native Vulkan graphics & compute submission (`crates/victory-gpu/src/vk.rs`)** — `in progress`
   - Primitives exist and are unit-tested: `VkBatch`, `alloc_descriptor_buffer`, `create_sparse_image_2d`, `bind_sparse_image_2d`, `compile_graphics_pipeline`, `get_or_compile_graphics_pipeline`, `execute_graphics_pass`.
   - Still needed:
     - Fix `vkCreateComputePipelines` access violation (`0xc0000005`) on live compute pipelines.
     - Support `RootType::Table` in `try_dispatch_native_vulkan`.
     - Wire `execute_graphics_pass` into the live draw path in `draw.rs` (instead of only preparing pipelines).
     - Wire `alloc_descriptor_buffer` and `create_sparse_image_2d` / `bind_sparse_image_2d` into live texture/descriptor management to eliminate D3D12 per-frame prep.

3. **Linux-side zero-copy & write tracking (`tools/linux-bridge`)** — `in progress`
   - `victory_unix_probe`, `victory_unix_discard`, `victory_unix_uffd_create`, `victory_unix_uffd_register`, `victory_unix_uffd_wp`, and `victory_unix_vk_available` are exported.
   - Still needed: wire `victory_unix_uffd_register` / `victory_unix_uffd_wp` into `victory-gpu` / `memory.rs` to replace software shadow-buffer tracking.
