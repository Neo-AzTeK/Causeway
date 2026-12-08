# Native Vulkan Renderer (Bypass D3D12 / vkd3d-proton)

status: shelved (2026-12-06, owner; again 2026-12-08 for the GTX 1070, see
"Reopened for the GTX 1070"): the native Vulkan backend is set aside;
work goes to the D3D12 + vkd3d-proton path (see `larp-eval.md`). Reopen if a
profile shows vkd3d-proton or pipeline compiling taking a large share of the
frame, if the heap cap or null slots need a direct Vulkan path, or for an APU
target. Last status: open

Replace the D3D12 + `vkd3d-proton` + software `memory.rs` live execution loop
with native Vulkan 1.3+ (`Caps::vulkan_native` -> `BackendKind::VulkanNative`)
to eliminate per-frame view creation, software page-table rewrites, and shadow
buffer copies.

## Reopened for the GTX 1070 (2026-12-08, owner)

Asked after D3D12 trimming ran out (`frame-100ms.md`: release ~690 ms,
card ~440, preparing ~155, copy-back ~60). On this machine the title runs
on NVIDIA's own D3D12 driver: no vkd3d-proton in the path to remove, and
D3D12 and Vulkan share the driver's shader compiler.

What the 1070's Vulkan driver (1.4.312) gives, read with `vulkaninfo`:
subgroups of 32 only (`requiredSubgroupSize` 64 impossible, as in D3D12);
`shaderFloat16` false (RTE f16 rounding is there but needs f16 types, so
no cheaper narrowing than `f16_nearest_even`); no mesh shaders; ray
tracing pipelines but no ray queries; `descriptorBuffer` true;
`sparseAddressSpaceSize` and `maxBufferSize` 2^40.

Unit tests on the 1070 (`VICTORY_VULKAN=1 cargo test -p victory-gpu --lib
vk::`):
- The dispatch tests passed raw buffer addresses, but the emitter reads a
  title address as an offset into the title space (base in push constants
  16 and 17; offset 0 and the next page are the sinks): rewritten on one
  host buffer as the title space; `dispatches_direct_spirv_bda_shader`'s
  dispatch and the batch test pass.
- The title space itself cannot be made here: a sparse buffer of 2^40
  bytes fails with `ERROR_OUT_OF_DEVICE_MEMORY` (2^39 is made). Title
  addresses would need to fit 39 bits, or two buffers.
- `executes_wave64_loop_smem_lds_and_atomic_shader` reads 0 from lane 1
  on: the SPIR-V emitter has no wave64 on 32-lane subgroups (the DXIL
  backend's lockstep pairs, `emit/lockstep.rs`).

How far the path is from a title frame: the SPIR-V emitter is ~5,200 lines
beside the DXIL backend's ~17,000 (`emit/lower*`, bitcode), without its
wave64 pairs, f16 narrowing, page-table walks or the title-specific fixes;
146 of 164 compute programs of run vkr-5 had no SPIR-V (CFG); graphics,
copies, clears, indirect execution, mesh emulation and ray tracing are
not on the Vulkan path yet (above). Estimate: months before one world
frame, before any speed can be measured.

What it could save at most: the card's ~440 ms is the programs' own
instructions (`frame-100ms.md`), the same emulation on either API with
the same compiler, so not that. On the CPU side, title memory imported in
place exists on D3D12 already (`inplace.rs`, `OpenExistingHeapFromAddress`);
buffers read by address instead of views would remove buffer slot making
(heaps synced: ~5 ms left serial since the early sync) and part of the
page-table rewrites (~16-25 ms). Refreshes and copy-back exist because
the card's memory is not the title's, on either API. So at most a few tens
of ms of ~690: no path to 30 fps on this card.

Owner (2026-12-08): set aside again, on these findings.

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

## One backend per run (2026-12-06, branch vk-rework)

`VICTORY_VULKAN=1` with a device `caps::backend_plan` accepts makes the
Vulkan backend serve the run. A draw or dispatch it cannot run is refused
and counted (`vk::refused`; frame line `refused_draws`, `refused_dispatches`;
the first 10 draw reasons logged "native Vulkan draw refused"); the lazy D3D12
pipeline of native-only pipelines is gone. Dispatch reasons are counted in the
frame line (`refused_dispatch_reasons`), the first 10 logged "native Vulkan
dispatch refused".

- [ ] Still through D3D12 under the Vulkan backend: clears and copies whose
      target has no native image (`list.rs` runs both), indirect execution,
      mesh dispatches (refused at `prepare_for`, not counted apart), and the
      D3D12 pipeline build when `build_native` returns `None`.
- [ ] The present still reads back each changed plane (33 MB at 4K) only
      to log lit pixels and dump PPMs: move it behind `diagnostics`.
- [ ] Fix the largest refusal. Run vkr-2 (with the descriptor-pool fix, `VICTORY_VULKAN=1
      VICTORY_UM=1`, 150 s; af-6's settings): no crash, menu not reached
      (af-6 neither); every draw ran, every dispatch from frame 120 on was
      refused (44 to 72 per 100 frames): the first compute program the title
      binds (frame 120) has no SPIR-V, "unstructured SPIR-V CFG is not supported" (spirv-cfg-tail.md).
      In af-6 the same dispatches ran through D3D12. Run vkr-1, before
      that fix: access violation in `vkResetDescriptorPool`.
      Run vkr-3 (CFG check fix, same settings): frame 100's programs now
      translate (SPIR-V refusals 935 -> 245 lines), but dispatches are still
      refused (124 of 127; vkr-2 393 of 395) by a silent `return false` in
      `draw.rs` `try_dispatch_native_vulkan` (no "SPIR-V unsupported" or
      "unsupported root type" logged). Next: count dispatch refusals by
      reason, as for draws. vkr-3 reached frame 200 (vkr-2 512); 128 -> 200
      took 40 s (7 s in vkr-2), cause not measured; no GPU fault in the
      kernel log (vkr-2 had 8).
      Dispatch refusals now carry a reason (`vk::refused::dispatch`, frame
      line `refused_dispatch_reasons`, first 10 logged "native Vulkan
      dispatch refused"). Run vkr-5 (same settings, 60 s, frame 256): 194 of
      196 dispatches refused, **all "no SPIR-V"**; the vkr-3 reading of a
      silent `return false` was wrong (the `once!` line did not show it).
      The intro's compute `052a2316a03b9ba1` (first bound frame 63) is
      refused by the CFG check ("unstructured SPIR-V CFG"); in the run 164
      compute programs have no SPIR-V: 146 CFG, 18 "image sample with no
      sampler binding traced". So the largest refusal is the structurizer's
      (`spirv-cfg-tail.md`). Emitted modules: 12, all pass spirv-val; the
      139 invalid ones are all in `rejected/`.
- Default runs no longer touch Vulkan. Run vkr-d3d-1 (same build, no
  switches, 150 s): menu and world reached, no crash or device loss;
  memory plan `ReservedBuffer` (it was `UnifiedNative` whenever the Vulkan
  caps alone allowed it). Its frame cost is not compared with an earlier
  default run yet.
