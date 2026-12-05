# The frame loop stalls while the pipeline-translation storm runs

rank: 1 (blocks every native-path measurement: skip-empty A/B, T5's 250/275
re-check, milestone 2's world)
status: identified from crash-stacks-1 and wd-on/off-1; no fix yet

Every run's frame lines (copystat "draws and dispatches", presents) stop
mid-storm while the ~2200-pipeline translation continues on the
`victory-pipelines-N` workers. The title's watchdog then ends the run ~30 s
after the storm drains (correct: the title really is hung by then — with the
pause fix, wd-off-1's watchdog slept through the whole storm in one
lengthened sleep and killed only after it). When the stall begins decides the
run: vk-sync-4 stalled at ~6.5 min (end of its window, run still valid);
t5-on-1 ~25 s in; wd-off-1 ~23 s in.

## Evidence (crash-stacks-1 dump 1, +40 s, already stalled)

- Title worker 448 (priority 15) is inside `present_render_targets`
  (`vk_swapchain.rs`) in a `winevulkan` call — the candidates there that can
  block: `vkAcquireNextImageKHR` with a `u64::MAX` timeout, `wait_for_fences`
  with `u64::MAX`, or `queue_present` — an unbounded wait either way.
- Title worker 444 (priority 9) runs a draw (via the job pool) whose
  post-composing `copy_render_target` → `flush_graphics_batch` is blocked on
  a `vk.rs` mutex (`lock_contended`, flush+0x340; which of
  `pending_graphics`/`graphics_cmd`/`queue_lock` is not pinned down yet).
  `flush_graphics_batch` holds all three across `vkQueueSubmit` +
  `vkQueueWaitIdle`, so any blocked Vulkan call inside a flush starves every
  later native draw.
- ~21 workers idle in the job-pool wait; the storm keeps the translation
  workers busy; no GPU fault in wd-off-1 (kernel log clean) — the stall is
  host/driver-side, not a GPU crash. wd-on-1's stall was cut short by a real
  GPU hang (amdgpu ring reset failed → MODE1 reset) — that run had also
  started 27 s after the GPU recovered from texture-cache page faults that
  the victory-gpu Wine test run caused (kernel log 21:58; do not judge a
  smoke run that follows a test run that faulted the GPU).

## Next

1. Pin the blocked mutex (flush+0x340) and the blocking `winevulkan` call in
   448's stack (a deeper `VICTORY_STACKS` run while stalled, or disassembly
   of the diag exe if target reads ever allow it).
2. Suspect the two swapchains: the mirrored D3D12 (vkd3d-proton) swapchain
   and the native one present to the same window every frame; if the D3D12
   present starves the native `vkAcquireNextImageKHR`, the fix may be to
   stop presenting the D3D12 side on the native path (a step-3 item anyway).
3. Bound the unbounded waits (`vkAcquireNextImageKHR`, `wait_for_fences` in
   present) behind a switch with a retry+log, to tell a transient starvation
   from a permanent one.
