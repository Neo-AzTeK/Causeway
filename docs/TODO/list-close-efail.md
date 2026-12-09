# list-close-efail

rank: 31  
status: open

**Effect:** now and then a host command list fails to close with E_FAIL
("a host command list did not close"), and the run ends on the GPU failure,
seconds to minutes into the world.

**How sure:** seen three times, never reproduced on demand: two runs before
emulated mesh calls were batched, one after (2026-12-07, a few seconds into
the world, with the batching and the title buffers' read/write lock in;
the same code had run a 300 s gate without it). Gate runs since show none.

## 2026-12-08

- [ ] Twice in a row on one translation change (`claude/bvh-branch`: the
      BVH node test as a box or a triangle form, one page walk a node),
      about a minute into the world, prebuilt and not, in
      `E:/Causeway-tools/gate-bvh1/bvh-rerun` and `bvh-rerun2`; main ran
      clean twice the same way (`main-baseline`, `main-control`). A shader
      change that only alters what a program computes moved the odds, so
      the refused command may follow from what a program wrote (an
      indirect argument, a count) rather than from our recording. The
      change was dropped; it can be brought back from that branch to
      reproduce this on demand.

- [ ] With ray tracing off (`[quality] ray_tracing = false`) and a warm
      shader cache, three release runs in three ended on it 15 to 30 s
      into the world, once the full scene drew (about 9,300 draws a frame):
      `gate-bvh1/scale-base1`, `scale-050a` (render scale 0.5 on top),
      `close-nobatch1` (`VICTORY_OFF=mesh_batch`, so not the mesh batches).
      Not a device removal: `GetDeviceRemovedReason` was clean. A cold-cache
      rays-off run that never drew the full scene (`rays-off-setting1`) and
      a diagnostics run under the debug layer (`close-dbg1`, full scene,
      240 s) ran clean. Rays off only makes the BVH node test return a miss
      without reading the node, the same kind of change as the BVH branch
      above: the title's processor reads what programs wrote and records
      other work. The same release build and cache with rays on ran the
      full scene clean for 240 s (`close-rayson1`); so did rays off with
      submissions waited (`VICTORY_ASYNC=0`, `close-sync1`). Then two more
      rays-off release runs, from a rebuild whose release code differs only
      in the failure message, ran clean (`close-who1`, `close-who2`): all
      three failures came from the first exe. Pipelines made during play
      (about 1,400 to 1,600 a run) do not tell the runs apart.
- [ ] Ray tracing off is what brings it out (2026-12-08 evening, release,
      240 s): rays off, 9 of 14 runs ended on it (main, the LDS branch, a
      counting-hooks branch alike; once a device removal instead), rays on
      3 of 3 clean (`close-rayson1`, `main-rayson1`, `main-rayson2`).
      Waiting for each submission (`VICTORY_ASYNC=0`) did not avoid it (one
      clean, one failed, one removal). Diagnostics builds with rays off ran
      clean three times, so their timing hides it. Rays off saves ~200 ms
      a frame (clean runs 600-716 ms against 850-916): fixing this is worth
      it. Rays off only makes the BVH node test return a miss without
      reading the node (`emit/lower/bvh.rs`); what the title then records
      differently is the lead.
- [x] Cause (2026-12-09): a mesh call while its emulated pipeline was
      still being made found no ready pipeline (`pipeline::host_pipeline`,
      `make::ready`), took the native branch, and `prepare_for` then bound
      the pipeline, ready by then: `DispatchMesh` on a host without mesh
      shaders spoils the list. Both failed lists with notes held a native
      `mesh 1`. Fixed in `draw.rs` (only a bound native mesh pipeline takes
      `DispatchMesh`); in the no-marker setup 4 of 4 runs clean (`fix1`-`fix4`)
      against 3 of 6 failed. Compile timing explains why markers, the debug
      layer and ray tracing changed its rate.
- [ ] What hides it (2026-12-09, diagnostics, rays off, 240 s): with
      `VICTORY_D3D12_DRED=1` (a marker before every command) 0 of 5 runs
      failed; with `VICTORY_D3D12_DRED=0 VICTORY_LIST_NOTES=1` the first run
      failed at once (`rays-off-nomark1`); with the debug layer added, 0 of 2
      (its only complaint: our timing queries resolved unwritten, a separate
      matter). The failed list (13 commands) ended on two direct emulated
      mesh chunks (`mesh.rs` `run_direct`: compute 4 groups, draw 4 groups),
      after a draw, an 80x45 dispatch, a mesh call and four indirect draws.
      Next: in that setup, turn one suspect off at a time (direct mesh
      chunks through the indirect path; a closing barrier) and count runs.
- [x] The failure now names the closing site (`#[track_caller]`), the list
      and the thread, and whether a submission was left running; a
      diagnostics build with `VICTORY_D3D12_DRED=1` also logs the list's
      last 40 noted commands.
- [ ] The debug layer run (`close-dbg1`) names errors in our recording,
      perhaps unrelated: an unnamed buffer first used as a vertex or
      constant buffer, then transitioned from UAV; a 1280x720 depth texture
      transitioned between depth and shader-read states out of order across
      lists; depth twins transitioned from UAV while in copy source; a
      render target format in slot 1 that does not match the pipeline's.

## Next

- [ ] On WARP, Close fails with E_FAIL only for a list closed twice or an
      unmatched query (`E:/Causeway-tools/notes/list-close.md`). Find which
      command makes the driver refuse: a run with `VICTORY_D3D12_DEBUG=1`
      that reaches the world and keeps going until it happens.
- [ ] Rule out the emulated mesh batches (`mesh::run_batch`): `VICTORY_OFF=mesh_batch`
      runs, if it shows again with them on.
