# Speed Dead Ends and Frame-Budget Model

status: reference

Record of optimization attempts that did not improve steady-scene frame time,
why each one failed to move the bottleneck, and the structural math required
to reach multi-FPS.

## What Did Not Work (Do Not Retry)

1. **Micro-batching `GetWriteWatch` / `ResetWriteWatch` in `watch.rs`**
   - *Attempted:* Coalescing contiguous 64 KiB page runs in `take_many` (`written_parts_many`, `reset_watches`) and parallelizing `Shadow::to_snapshot` across the worker pool.
   - *Why it failed:* The syscall count is only a small fraction of the submit-thread copy bucket. The dominant cost is moving hundreds of MB per frame through `Shadow::copy`, `VirtualProtect`/VEH guard faults, `um` page moves, and `vkd3d-proton` upload heaps.

2. **Title-thread `table_gen` / `table_entry` caching in `draw.rs`**
   - *Attempted:* Deferring `table_gen` invalidation until after `State::tables()` and gating it strictly on UAV/heap-write stages instead of `p.marks.is_some()`.
   - *Why it failed:* `State::bind` / `State::tables()` runs on title recording threads, which are already overlapped behind the submit thread's sequential `preparing` stall. Cutting title-thread CPU time does not reduce wall-clock frame time while the submit thread takes ~1 s+ sequentially.

3. **Constants-only / partial `RootType::Descriptor` native Vulkan compute routing (`vk.rs` + `draw.rs`)**
   - *Attempted:* Routing compute dispatches with only `RootType::Constants` (then `RootType::Descriptor`) onto a separate `VkContext` + `VkSparseBackend` without extending `spirv.rs` to full compute opcode coverage or sharing memory with D3D12.
   - *Why it failed:*
     - Constants-only matched zero live compute dispatches (every live compute shader binds buffers).
     - `RootType::Descriptor` matched live shaders, which then hit `SPIR-V unsupported` in `spirv.rs`, leaving 100% of dispatches on D3D12 + `memory.rs`.
     - Even if `spirv.rs` supported them, syncing `VkSparseBackend` by copying buffers in/out around D3D12 `Shadow` copies adds copy overhead rather than removing `Shadow::update_many`.

4. **Windows-side `VK_EXT_external_memory_host` in `vk.rs`**
   - *Attempted:* Importing 4 KiB-aligned host allocations (`VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT`) through Wine's `vulkan-1.dll` (`winevulkan`).
   - *Why it failed:* Host RADV supports it (`0x1000` alignment), but Wine's `win32u_vkCreateBuffer` rejects handle type `0x80` (`Unsupported handle types 0x80`). Zero-copy host-pointer import must either live on the Linux side (`tools/linux-bridge`) or use unified `TitleVmm` backing instead of `Shadow` copies.

5. **Rendering at half the output size (`[quality] render_scale = 0.5`)**
   - *Attempted:* The title's own upscaler at 0.5 of its output instead of
     2/3 (`victory_game::patches`), ray tracing off, release, 240 s
     (`gate-bvh1/scale-050b` against `close-who2`, 2026-12-08).
   - *Why it failed:* 650 ms a world frame (422 on the card) against 600
     (301); one earlier pair, ended early by a crash, gave 747 against
     1033. Runs of one setting ranged from 600 to 1033 ms that day, so a
     small gain hides in that, but not a large one: the card's time goes to
     work that does not shrink with the pixels drawn (compute passes, our
     copies). The picture is correct, only coarser (`scale-050-pics`). The
     setting stays, off by default, for cards where pixels cost.

## Structural Frame-Budget Math

Wall-clock frame time is bounded by the sequential critical path on the submit
thread plus GPU execution and copy-back:

`T_frame ≈ T_submit_seq + T_gpu + T_copy_back`

1. **Why single-bucket micro-optimizations cannot break the 1 s barrier:**
   `T_submit_seq` is the sum of five independent buckets (`steps -> title memory`
   page-table rewrites, `um` moves + VEH/copy batch, `heap texture uploads`,
   `heaps synced` D3D12 view creation, and `steps -> heaps` walking). Removing
   any single ~150–200 ms bucket still leaves the sum of the remaining buckets
   plus GPU and copy-back near or above 1 s.
2. **What is required for multi-FPS:**
   - Eliminate software `memory.rs` page-table rewrites, `Shadow` copies, and
     copy-back simultaneously via true zero-copy unified memory (`TitleVmm`
     shared directly with the GPU, e.g. Linux-side host import or native Vulkan
     compute/graphics over `PhysicalStorageBuffer64`).
   - Eliminate per-frame D3D12 view creation (`heaps synced`) via native Vulkan
     descriptor buffers (`VK_EXT_descriptor_buffer`) or persistent descriptor
     reuse.
   - Keep `heap texture uploads` asynchronous or pre-warmed off the submit
     critical path.
