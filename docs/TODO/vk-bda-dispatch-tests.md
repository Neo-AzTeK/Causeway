# Native Vulkan BDA dispatch tests read zeros

status: open

Not a ranked problem: found while fixing the Vulkan feature indices
(2026-12-06). Under Wine on the laptop's RADV, `vk::tests::
native_vulkan_dispatches_direct_spirv_bda_shader` and
`native_vulkan_executes_wave64_loop_smem_lds_and_atomic_shader` read 0 where
the shader should have written (lane 0 wants 101, lane 1 wants 5). Same result
before and after the feature-index fix, so the cause is elsewhere: the
dispatch, the write through the buffer address, or the read-back. The other 7
`vk::` tests pass.
