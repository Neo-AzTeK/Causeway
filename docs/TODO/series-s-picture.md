# series-s-picture

Not a ranked problem: a task. Series S runs show the title's picture, so that
an 8 GB adapter runs the console whose memory budget the title sizes for it.

**Found:** in Series S mode the title presents two planes, its scene at
1920x1080 under its interface at 3840x2160, each over the whole screen. We
showed the first alone (black in the menus, where the interface covers it),
and made a window of the frame's size, larger than the screen.

**Status:** commit 8b35877 blends every plane (`planes.rs`, `queue::present`,
`Host::present`) and halves an oversized window. It is built and unit-tested
(`every_plane_is_shown_bottom_first`, `planes::tests`); it has **not** been run
on the title. The Windows target (`x86_64-pc-windows-msvc`) cannot be built on
the Linux dev box yet (`blake3` build script needs an MSVC C toolchain), and
the GPU run needs the Windows machine.

## Next

- [x] Composite every plane, bottom first, scaled to the largest, each above
      blended by its alpha (`queue::present`, `Host::present`); one plane is
      still copied as it is. (8b35877, unverified on the title)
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

## Checks before a run

- `cargo clippy -q -p victory-gpu --all-targets --locked -- -D warnings`
  (host build fails today: the `windows` crate is not gated in
  `pipeline/host.rs`; fix it in this branch, or check on the Windows box.)
- Nothing else running: the process check in `CONTRIBUTING.md` must print
  nothing before a run.
