# SPIR-V shared-epilogue CFG structurization

status: open

## Remaining work

- Shared multi-block epilogues entered from both arms of a selection (`exits the selection headed by X, but not via a structured exit`): add a relooper-style 1-bit dispatch flag at the enclosing selection merge so both arms branch to the merge with a `Phi` flag and the merge conditionally invokes the shared epilogue.
- Fix the remaining `OpPhi` parent-dominance mismatches produced when nested trampolines redirect edges across cloned tail blocks.
- Wire full `VK_EXT_mesh_shader` vertex/primitive output exports (`OpSetMeshOutputsEXT`, `BuiltIn Position`, `BuiltIn PrimitiveTriangleIndicesEXT`) in `SpirvStage::Mesh` once native Vulkan mesh pipelines are connected.
