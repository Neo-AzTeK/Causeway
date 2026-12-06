# Checks and tools for the native Vulkan backend

status: shelved (2026-12-06, owner): the native Vulkan backend is set aside;
work goes to the D3D12 + vkd3d-proton path (see `larp-eval.md`). Reopen if a
profile shows vkd3d-proton or pipeline compiling taking a large share of the
frame, if the heap cap or null slots need a direct Vulkan path, or for an APU
target.

Not a ranked problem: what the `vk/` rework (branch `vk-rework`) left to do
around it, and what was decided about libraries.

## Next

- [x] `spirv-val` over emitted SPIR-V: `cargo xtask spirv-val` checks the
      `spirv_emit` tests' modules, and with `--run <dir>` a run's
      `frames/spirv/` (with `rejected/`: modules the in-process CFG check
      refused, emitted unchecked, diagnostics builds) and `frames/gfx10/`
      (`VICTORY_DUMP_GFX10=1`), translated again by this build. Example
      `cfg_reason` names the in-process check's rule, or prints a dumped
      container's block graph.
- [ ] Run `cargo xtask spirv-val --run` in CI-like checks before Vulkan runs:
      an emitted module spirv-val refuses must never reach the driver (run
      vkr-3-dump had 6 before the id-0 fix; 0 now).
- [ ] (tried 2026-12-06, no way found yet) Under Wine the layer never ran: the
      host loader finds the Linux layer (`VK_LAYER_PATH` with the flatpak
      SDK's `libVkLayer_khronos_validation.so` + json, `vulkaninfo` lists
      it), but with `VK_INSTANCE_LAYERS`, `VK_LAYER_PATH` and a settings
      file logging to a file, 3 runs wrote no log, and a layer named by the
      title fails: Wine logs "Loading explicit layers is not supported" and
      `vkCreateInstance` returns `ERROR_LAYER_NOT_PRESENT` (we retry without).
      Ideas: a Windows layer registered as implicit in the prefix registry
      (not tried), or running the same Vulkan calls natively on Linux
      (a replay, `docs/replay.md`).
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
