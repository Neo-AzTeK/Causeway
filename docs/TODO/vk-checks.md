# Checks and tools for the native Vulkan backend

Not a ranked problem: what the `vk/` rework (branch `vk-rework`) left to do
around it, and what was decided about libraries.

## Next

- [ ] `spirv-val` over emitted SPIR-V: an xtask step that runs the Linux
      binary on the emitter test corpus and on a run's dumped shaders, so the
      structurizer's failures (spirv-cfg-tail.md, the Vulkan backend's first
      refusal) name the broken rule and instruction.
- [ ] Vulkan validation layers in the Wine prefix (`VICTORY_VK_VALIDATION`),
      with synchronization validation for tests and short runs: catches API
      misuse such as the freed descriptor set; does not see BDA reads of
      title memory or CPU/D3D12 writes behind Vulkan.
- [ ] `VkPipelineCache` saved to disk next to the D3D12 one: native
      pipelines load instead of compiling at the world transition.
- [ ] `VK_EXT_debug_utils` object names and pass labels, behind
      `diagnostics`, for RenderDoc and validation messages.
- [ ] Debug code in `vk/` and the present's plane readback (logging only)
      behind `feature = "diagnostics"`.
- [ ] `vklock.rs`: a `CRITICAL_SECTION` must not move after it is
      initialized; check `NativeMutex` keeps it pinned.
- [ ] Bug fixes from the ash port have no failing test (descriptor-pool
      reset, empty or dropped `VkBatch`, depth target retire, pipeline
      cache race): add what can be made deterministic.

## Decided (2026-12-06)

- ash stays: a zero-cost binding; the copies and waits to remove come from
  our design (drains, readbacks, shadow copies, D3D12 paths).
- Control stays ours where the problem is ours: memory model, sync with
  the title, translation, submission. Tools check it; a library takes
  generic plumbing only once a run shows ours costing something.
- Not now: `gpu-allocator` (the memory that matters is sparse or
  imported; allocation counts not measured), `rspirv`, `naga`,
  `vk-sync-fork` (their models do not cover our hazards).
