# SPIR-V shared-epilogue CFG structurization

status: open

## Remaining work

- Done (2026-12-06): the first blocker of the Vulkan backend (frame 120's
  compute program) was the in-process CFG check, not the structurizer: it
  took a loop latch's back-edge for an exit from the selection its merge block
  heads (`spirv_emit` test `..._if_merge_is_the_latch_...`). On run
  vkr-3-dump's containers: 1972 -> 3116 emitted of 3788.
- Still refused by the CFG check, all also invalid to spirv-val (622, run
  vkr-3-dump, `cargo xtask spirv-val --run`): selection exits not via a
  structured exit (401), `OpPhi` definitions not dominating their parent
  (139), back-edges to non-headers (19), a branch into a selection past its
  header (1). 62 more are refused by the check but valid: find which rule.
- `image_*` with no texture or sampler variable traced is refused (50
  programs, "no sampler binding traced"); was emitted with id 0. Also
  wrong values to remove: an untraced slot falls back to slot 0, and a phi
  argument with no value becomes constant 0 (`unwrap_or(c_zero)`).
- Shared multi-block epilogues entered from both arms of a selection (`exits the selection headed by X, but not via a structured exit`): add a relooper-style 1-bit dispatch flag at the enclosing selection merge so both arms branch to the merge with a `Phi` flag and the merge conditionally invokes the shared epilogue.
- Fix the remaining `OpPhi` parent-dominance mismatches produced when nested trampolines redirect edges across cloned tail blocks.
- Wire full `VK_EXT_mesh_shader` vertex/primitive output exports (`OpSetMeshOutputsEXT`, `BuiltIn Position`, `BuiltIn PrimitiveTriangleIndicesEXT`) in `SpirvStage::Mesh` once native Vulkan mesh pipelines are connected.
