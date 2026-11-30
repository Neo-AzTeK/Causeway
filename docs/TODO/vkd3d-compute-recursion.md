# vkd3d-compute-recursion

rank: 26  
status: open

**Effect:** making the host pipelines of a few large compute programs
(four so far) recurses without end inside vkd3d-proton's `d3d12core` on our
pipeline worker; every Series S run ended in the menus. Runs go on only
with `VICTORY_SKIP_PIPELINES=<hashes>` (hashes on the developer's machine),
which now keeps a listed pipeline from ever being made, and whose passes
are then missing. One of them likely makes the world white
(`world-white`): it looks like the scene's culling pass.

**How sure:** the overflow line (`crash::report_overflow`) and the run's
`/proc/<pid>/maps` put both overflow sites in `d3d12core.dll` (runs
s-crash-8, s-crash-9); a larger stack only ran into the memory cap, so it is
not a deep but finite recursion. Not seen on native Windows yet.

## Known

- Translation is not what fails: with `VICTORY_DUMP_SHADERS` the skipped
  programs are now translated and dumped at their first use, their pipeline
  never made (s-white-3: all four dumped, layout, decoded code and our DXIL,
  outside the repository).
- Their decoded code: three of the four (the two image writers and the one
  buffer writer) have an outer loop with several back-edges to one header,
  and an inner loop whose header is the outer loop's first latch block. The
  culling-shaped one is wave64 and has many small loops around atomics; it
  does not show that pattern as plainly.
- The `d3d12core.dll` in the prefix (vkd3d-proton 3.2) is stripped: a
  backtrace of the overflow gives addresses only.

## Next

- [ ] Run vkd3d-proton's DXIL to SPIR-V front end (dxil-spirv, its CLI,
      built with symbols, outside the repository) on the dumped DXIL: the
      recursing function names the construct it cannot take. Needs the
      owner's OK to build that third-party code here.
- [ ] Emit that construct otherwise (or refuse it cleanly under
      vkd3d-proton), with a test; then runs need no skip list.
- [ ] Check native Windows drivers make them (other machine).
