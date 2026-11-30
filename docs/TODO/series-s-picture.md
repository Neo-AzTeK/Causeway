# series-s-picture

Not a ranked problem: a task. Series S runs show the title's picture, so that
an 8 GB adapter runs the console whose memory budget the title sizes for it.

**Found:** in Series S mode the title presents two planes, its scene at
1920x1080 under its interface at 3840x2160, each over the whole screen. We
showed the first alone (black in the menus, where the interface covers it),
and made a window of the frame's size, larger than the screen.

**Status:** commit 8b35877 blends every plane (`planes.rs`, `queue::present`,
`Host::present`) and halves an oversized window. It is built and unit-tested
(`every_plane_is_shown_bottom_first`, `planes::tests`); on the title the
interface plane now shows in the menus and loading screens; the scene
under it in the world is not seen yet (see the blockers below).

## Next

What is left is tracked in its own files: `world-white` (the world draws
white), `vkd3d-compute-recursion` (the skip list), `title-null-write` (runs
end a few minutes in), `other-machine-runs`. The items below are this
task's history.

- [x] Composite every plane, bottom first, scaled to the largest, each above
      blended by its alpha (`queue::present`, `Host::present`); one plane is
      still copied as it is. (8b35877, unverified on the title)
- [~] **Blocker found:** making the host pipelines of a few compute
      programs (four so far) recurses without end inside vkd3d-proton's
      `d3d12core` on our pipeline worker: every Series S run ended in the
      menus with an overflow, or an OOM kill with a large stack. Found with
      the crash handler's overflow line (`crash::report_overflow`, run
      s-crash-9, mapped through `/proc/<pid>/maps`). Workaround for runs:
      `VICTORY_SKIP_PIPELINES=<hashes>` now keeps them from being made at
      all (hashes on the developer's machine); run s-skip-2 had no overflow
      and was loading the world (700 draws a frame) when the laptop's memory
      ran out.
- [ ] What those programs' DXIL shares that vkd3d-proton cannot compile
      (dump with `VICTORY_EMIT_DUMP`, compare with programs that make);
      emit them otherwise, or refuse them cleanly under vkd3d-proton. Check
      whether native Windows drivers make them.
- [ ] A run that reaches the world does not fit the laptop (15 GB RAM):
      with the skips, 8 GB zram and apps closed, run s-skip-6 entered the
      world (870 draws a frame, no overflow) and the machine's OOM killer
      took it at 5.6 GB resident + 5.7 GB swap, still growing. Run it on a
      machine with 32 GB, or cut what we hold. A census in the menus
      (s-census-1, `VICTORY_MEMORY_CENSUS=1`): the title's write-watched
      pools are the largest part; host texture copies, buffer copies and
      the process heaps (growing steadily, `host.rs` the top caller) are
      ours. No single cut makes the world fit 15 GB.
- [~] With 16 GB of disk swap the laptop holds the world (s-world-2: 5 GB
      resident + 10 GB swap, no OOM): world reached, at about 0.1 fps
      (preparing pages through swap), for about 3.5 min. The world frames
      saved are black; too few to tell a fade-in from a black scene
      (`scene-blocker`). It ends with the title fault below.
- [~] Every frame and target saved in the world (s-world-3,
      `VICTORY_DUMP_TARGETS=1`): the presented frame is black, and so are
      the scene-sized targets (all zero, a couple all 255): the scene
      itself is black, not hidden by the interface. That is
      `scene-blocker`'s question now. None of the skipped compute programs
      is the last writer of a dumped target (`by-compute` names); they may
      still feed buffers read later.
- [x] Why the world was black on the laptop: Wine's HLSL compiler built
      none of our startup passes (no `[RootSignature]`, no `Load` or
      `InterlockedAdd` on read-write byte buffers, no SM 5.1 resource
      arrays): no argument clamp (90% of world draws dropped), CPU
      detiling, no depth conversion, no plane blending. Fixed for both
      compilers (`rootsig.rs`; branch `shader-compat`, cherry-picked here).
- [ ] With the fix (s-world-4): world indirect drops 1%, 2460 draws a
      frame; the last world frame is near-white (a faint dot grid), the one
      before black. Next: is a skipped compute program the exposure (try
      without the skips once the vkd3d-proton recursion is avoided), or a
      target the dumps show saturated (`VICTORY_DUMP_TARGETS=1`).
- [x] Series S or not: a Series X run with the same skips (x-world-1)
      is black in the world too, after the same loading art. The black world
      is not Series S's: this task's part (planes, window) is done; the
      scene is `scene-blocker`'s (rank 1), on this laptop at least.
- [ ] The title writes to address 0 in its own code a few minutes into the
      world (s-census-1, and s-world-2 without the census: not the census
      mode). Likely a pass the skips leave out (its output never written),
      or an existing gap: compare a run without the skips on a machine
      that does not hit the vkd3d-proton recursion.
- [x] Run to the menus and the loading screen (s-skip-6): the window fits
      the screen and the interface plane shows (the menus were black before
      8b35877). The world's frames were not saved before the OOM kill.
- [ ] Measure whether the interface plane's alpha is premultiplied: the alpha
      census the diagnostics build logs on captured frames (commit 8b35877)
      gives partly transparent pixels against their alpha. Premultiplied means
      brighter than the alpha; then the blend is `dst = src + dst*(1-a)`, not
      `src*a + dst*(1-a)`. Change the blend only on that count.
- [ ] A Series S run that reaches the world shows the scene under the
      interface; compare its scene plane with a Series X run's frame (same
      scene, same frame index, dumps outside the repo).
- [ ] Then `series-s-device-removal`: the GPU removed before the world.

## Runs on the Linux laptop

- Recipe in `docs/debugging.md` (Smoke runs): `cargo xwin` diag build,
  `--exe-victory`, `WINEPREFIX=$PWD/wineprefix`.
- 15 GB RAM: launch in a capped scope (`systemd-run --user --scope -p
  MemoryMax=9G -p MemorySwapMax=3G -- ...`), or the OOM killer takes the
  editor. With the editor open the title gets ~5-6 GB before the
  machine-wide OOM killer takes it (s-stack-3: 5.4 GB + 1.9 GB swap, below
  its 9 GB cap), often before the world. Close the editor or add RAM for
  runs that must get far.

## Checks before a run

- `cargo xwin clippy -q -p victory-gpu --all-targets --locked --target
  x86_64-pc-windows-msvc -- -D warnings` (7 missing `// SAFETY:` comments
  already on `main`, in `host.rs` and `watch.rs` tests).
- Nothing else running: the process check in `CONTRIBUTING.md` must print
  nothing before a run.
