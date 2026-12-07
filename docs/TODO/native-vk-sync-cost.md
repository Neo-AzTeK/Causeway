# Native-Vulkan per-op GPU drains and re-uploads (intro 500-1700 ms/frame)

status: shelved (2026-12-06, owner): the native Vulkan backend is set aside;
work goes to the D3D12 + vkd3d-proton path (see `larp-eval.md`). Reopen if a
profile shows vkd3d-proton or pipeline compiling taking a large share of the
frame, if the heap cap or null slots need a direct Vulkan path, or for an APU
target. Last status: T1-T4 done and verified (vk-sync-4/6); ~4-10x on the intro line

Baseline run vk-render-36 (VICTORY_DUMP_VK_RTS=1, frames to 300): copystat
"draws and dispatches 5 in 597-1712 ms" per frame, host meter 1.0-1.5 fps
(650-1017 ms/frame). Causes: per-op `vkQueueWaitIdle`/fence waits in `vk.rs`,
video textures re-created + re-uploaded per draw
(`get_or_upload_sampled_image_fmt_ex` with `force`), whole-shadow-region
copies in the compute path, per-draw 64 KiB root-table re-uploads in the
graphics path.

## Fixes (commits ea4151d, 57d09a8, 1342492)

- T1 (vk.rs): one-shot submits (clear, depth clear, layout transition, RT
  blit, texture upload) no longer `vkQueueWaitIdle` — queue-ordered with
  later batch submits; `reusable_cmd` is protected by a new `oneshot_fence`
  waited/reset before each re-begin (re-recording a pending cb is invalid).
  Upload uses a round-robin of persistent host-visible staging slots guarded
  by that fence (no alloc/map/submit/wait/free per upload). `flush_mappings`
  drops the per-256-chunk wait (binds are queue-ordered with later submits).
  Readbacks/present keep their waits; replaced images are retired until after
  a drain (purged in flush/readback under `reusable_cmd`).
- T2 (vk.rs): forced refresh REUSES the cached VkImage (same dims/format) and
  re-uploads into it batched; only dims/format changes re-create.
- T3 (draw.rs): compute path maps the whole shadow region but copies only a
  64 KiB window around each used descriptor/CBV (or exactly the view's
  addr+size); observed 182 MB region -> ~196 KB per dispatch. Graphics path
  skips a 64 KiB root table already uploaded this presented frame.
- T4 (draw.rs): VICTORY_DUMP_VK_RTS composing-draw readback sampled at most
  once per 25 frames (250/275 stay covered).
- VICTORY_VK_TIMING=1: env-gated section stopwatch in the native hot path
  (draw.rs `vk_mark`): per draw ~4 ms bind-srvs-prep, ~5 ms tables (first draw
  of the frame), ~0.05 ms execute.

## Measured (copystat "draws and dispatches N in X ms" / host meter fps)

- r36 baseline (DUMP=1): 5 in 597-1712 ms; 1.0-1.5 fps.
- vk-sync-4 (perf, no dump, TIMING=1, frames to 400+): 5 in 55-79 ms; 10-22 fps.
- vk-sync-6 (DUMP=1, frames to 300): 5 in 165-303 ms; 2.9-6.0 fps (dump-mode
  readbacks still sampled only at 250/275+25k frames).
- Correctness vk-sync-6: "target after composing draw" frame=250 lit=8294400
  colors=10488, frame=275 lit=8294400 colors=473724 (r36: frame=275 lit=8294400
  colors=13739 — the colors count differs 34x from r36 and no run since has
  said whether that difference is expected; unjudged, see "Remaining");
  one-shot dumps: fmt43 24.9-33.2M non-zero bytes, fmt37 planes
  24.9-33.2M non-zero; 353 present_render_targets composite; 0 GPUVM faults,
  0 Vulkan validation errors. Intro presents lit — milestone 1 not regressed.
- vk-sync-1: INVALID (launched while the wineprefix registry was corrupted by
  a killed run: "no host D3D12 device 0x80070057", no BDA context) — numbers
  not used. Valid runs require: "host D3D12 device ready"=1, "BDA context
  ready"=1, "native Vulkan graphics draw">0, and for dump runs
  "present_render_targets composite">0.

## Remaining

- Present-path per-frame work trimmed (unjudged by a run): `present()` no
  longer flushes the graphics batch itself (each readback and
  `present_render_targets` flush, and an idle flush is a no-op, so the queue
  was drained twice per frame), and the composite no longer makes and
  destroys a swapchain image view per present (one view per swapchain image,
  kept for the swapchain's life, so a wedged frame also has nothing to clean
  up). `VICTORY_VK_TIMING` still shows the intro line's cost in
  `bind-srvs-prep` and the first draw's tables.
- Accepted shortcuts of T3/T4 (marked `// shortcut:` in draw.rs): the compute
  path copies a 64 KiB window per used root descriptor/CBV, so a root CBV
  larger than 64 KiB reads the sparse mirror past the window (stale unless an
  earlier copy covered it); the graphics path uploads each 64 KiB root table
  once per presented frame, so a table the title rewrites mid-frame is read
  stale by the frame's later draws. Neither case is known to occur in the
  intro; both would show as a wrong bind or a GPUVM fault. Unjudged: the
  frame-275 colors difference from r36 above.
- The crash 0xc0000005 write 0x0 ("host copy of 0x0+0x400000",
  `victory-image+0x23cf683`) is the title's hang watchdog finishing off a run
  whose frame loop already stalled (`frame-loop-stall`, now rank 1): the
  stall stops every run's frames mid-storm (t5-on/off-1, t5-dump-1/2 at
  ~25-60 s, wd-off-1 at ~23 s; vk-sync-4 only at ~6.5 min, so its numbers
  stand), the watchdog waits out the translation storm (the workers' makes
  now hold, 1197000 — wd-off-1's watchdog slept through the whole storm in
  one lengthened sleep) and ends the hung title ~30 s after it drains. The
  watchdog itself is understood and covered (`title-watchdog`); the stall is
  the blocker for the skip-empty A/B below, T5's 250/275 readback re-check,
  and milestone 2's world. Separate hardware flake: wd-on-1's GPU hung for
  real (amdgpu MODE1 reset), and that run had started right after the Wine
  test suite faulted the GPU — do not judge a smoke run that follows a test
  run.
- Skip submitting lists that recorded no D3D12 work (`VICTORY_SKIP_EMPTY_SUBMITS`,
  off by default until measured; commit c1712a2): HostList carries `gpu_ops`,
  set at every record of real D3D12 work (draws, dispatches, indirect, mesh,
  copies, clears, resolves, immediate barriers — `HostList::transition` marks
  when its caller records one or the twin route ran; `indirect::bound/done`
  and the title's barrier sync mark too); submit leaves a clear list out of
  `ExecuteCommandLists` and still signals the fence, and groups of skipped
  lists drop out (run indices kept beside groups; `run_of_group` gone).
  victory-gpu under Wine: 324 pass, the known environmental 14 fail, with the
  switch off and on alike. The first switch-on run had 12 more failures —
  real misses: `indirect::bound/done` unmarked, and tests that record
  directly on `list.list` (marks, merge, title-memory copy-back, detile,
  reserved-VA, resource) now mark too; also a submission of no lists must
  not signal (only with the switch on does an all-skipped submission
  signal once, on an empty group). Intro A/B not measured: every run dies in
  the frame-loop stall above before enough intro lines (t5-on/off-1,
  t5-dump-1/2, t5-skip-on-1/2 at frames ~60-512; wd-on/off-1 at ~25 s).
- Perf-run intro line is 55-79 ms, above the 50 ms target: remaining cost is
  per-draw `bind-srvs-prep` (~4 ms) and first-draw-of-frame table upload
  (~5 ms), plus the per-frame present flush/readback; the per-draw video
  texture re-upload (force=true for title-written textures on every draw)
  still detiles+memcpys per draw — keying the sampled-image cache on a real
  write-generation would remove it.
- T5 (skip mirrored D3D12 clears/copies in list.rs when the native mirror ran)
  done, behind `skip_mirrored_ops` (off with `VICTORY_OFF=skip_mirrored_ops`;
  the native mirror itself always runs, as before). `clear_rtv`/`clear_dsv`
  run the native clear first and skip the D3D12 barrier, view and record when
  there are no rectangles (and no stencil); `copy_resource` and a
  whole-resource `copy_texture_region` (no box, mip 0 both sides) skip the
  D3D12 upload, state barriers and record when the native blit ran. The
  D3D12 copies go stale — as they already do at the first native draw into
  the target; readbacks re-upload what they read. victory-gpu under Wine:
  325 pass, 14 fail — the same 14 with the change stashed (0x80004005 at
  device/texture calls, two native-VK BDA tests, a page-size assert;
  environmental here). Runs t5-on-1 (T5) / t5-off-1 (`VICTORY_OFF=` it) /
  t5-dump-1,2 (dump mode), all judged against vk-sync-4/6: intro line and
  drawn/dispatched counts per presented frame unchanged against baseline
  (draws/dispatches line 65-100 ms, both sides of the switch within noise;
  frame 300: 176/44 vs 175/44), 0 present failures, no new validation
  errors. The D3D12-side slice the skip can reach is 2-3 ms of a 76-133 ms
  intro frame (host meter: preparing 0.7-1.2, GPU 1.2-2.0, copy-back
  0.1-0.3), so no measurable intro gain, as the remaining-cost note above
  says. Unverified: the composing-draw readback colors at frames 250/275
  (vk-sync-6's lit evidence) — every dump run died in the flaky
  pre-existing crash below before frame 250 (t5-dump-1 at 200,
  t5-dump-2 at ~60, another `victory-image` write-0x0 rva).
