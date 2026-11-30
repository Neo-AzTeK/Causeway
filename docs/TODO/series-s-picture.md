# series-s-picture

Not a ranked problem: a task. Series S runs show the title's picture, so that
an 8 GB adapter runs the console whose memory budget the title sizes for it.

**Found:** in Series S mode the title presents two planes, its scene at
1920x1080 under its interface at 3840x2160, each over the whole screen. We
showed the first alone (black in the menus, where the interface covers it),
and made a window of the frame's size, larger than the screen.

**Status:** commit 8b35877 blends every plane (`planes.rs`, `queue::present`,
`Host::present`) and halves an oversized window. It is built and unit-tested
(`every_plane_is_shown_bottom_first`, `planes::tests`); no run has reached
the world with it yet (see the blocker below).

## Next

- [x] Composite every plane, bottom first, scaled to the largest, each above
      blended by its alpha (`queue::present`, `Host::present`); one plane is
      still copied as it is. (8b35877, unverified on the title)
- [ ] **Blocker:** every Series S run ends in the menus when one large
      compute program's host pipeline is made, under a second after it
      translates: unbounded recursion on the pipeline worker. A 2 or 32 MiB
      stack overflows (`victory-pipelines-N`), 512 MiB grows until the run
      is OOM-killed (runs s-stack-1, s-stack-2); e06dd84, reverted.
      The overflow is in our code: always the same address of `victory.exe`
      (Wine's `virtual_setup_exception stack overflow` line, mapped through
      the run's `/proc/<pid>/maps`; runs s-crash-1..4), not vkd3d-proton or
      the driver. With a large stack it also eats heap per level (5 GB, OOM).
      Next: symbolize that address with the diag build's PDB (the owner's
      step: `target/` is not read by agents), then bound or refuse that
      recursion, with a test.
- [ ] Run: `cargo xtask smoke` to the menus, then to the world. Confirm the
      window is the screen size and the interface plane is on top. Count the
      frames presented as black. Figures stay on the developer's machine.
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
- 14 GB RAM: launch in a capped scope (`systemd-run --user --scope -p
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
