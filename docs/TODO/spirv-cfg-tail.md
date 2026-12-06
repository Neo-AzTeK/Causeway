# SPIR-V shared-epilogue CFG structurization

status: open

## Remaining work

- First blocker of the Vulkan backend (run vkr-2, 2026-12-06): the first compute program the title binds (frame 120, the first dispatches of the run) fails with `GFX10 code at 0x0: unstructured SPIR-V CFG is not supported`; with no D3D12 fallback each of its dispatches is refused.
- Shared multi-block epilogues entered from both arms of a selection (`exits the selection headed by X, but not via a structured exit`): add a relooper-style 1-bit dispatch flag at the enclosing selection merge so both arms branch to the merge with a `Phi` flag and the merge conditionally invokes the shared epilogue.
- Fix the remaining `OpPhi` parent-dominance mismatches produced when nested trampolines redirect edges across cloned tail blocks.
- Wire full `VK_EXT_mesh_shader` vertex/primitive output exports (`OpSetMeshOutputsEXT`, `BuiltIn Position`, `BuiltIn PrimitiveTriangleIndicesEXT`) in `SpirvStage::Mesh` once native Vulkan mesh pipelines are connected.
