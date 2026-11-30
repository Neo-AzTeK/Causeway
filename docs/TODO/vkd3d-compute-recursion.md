# vkd3d-compute-recursion

rank: 26  
status: cause found; fix is a vkd3d-proton update (unverified in a run)

**Effect:** making the host pipelines of a few large compute programs
(four so far) recursed without end inside vkd3d-proton's `d3d12core` on our
pipeline worker; every Series S run ended in the menus. Runs go on only
with `VICTORY_SKIP_PIPELINES=<hashes>` (hashes on the developer's machine),
which keeps a listed pipeline from ever being made, and whose passes are
then missing. One of them likely makes the world white (`world-white`): it
looks like the scene's culling pass.

## Cause

A bug in dxil-spirv (vkd3d-proton's DXIL to SPIR-V front end), not in our
DXIL. Until dxil-spirv `694cc67` ("Only run fixup passes after structurizer
has run", 2026-11-25), a shader using `WaveReadLaneAt` or quad reads ran
`CFGStructurizer::flatten_subgroup_shuffles` on the CFG *before*
structurization; on ours, its dominator update (`find_common_dominator` and
`recompute_immediate_dominator` calling each other over four blocks) never
ends. Shown on the four dumped programs with dxil-spirv's CLI built outside
the repository:

- the dxil-spirv vkd3d-proton build `2576c0b` pins (the prefix's until now)
  and the one release v3.1 pins: all four overflow the stack;
- `694cc67` and later, including the one vkd3d-proton master pins since
  2026-11-25: all four convert (bisected).

Every vkd3d-proton release up to v3.1 has the bug, so Proton users hit it
too. Our emitter reads lanes with `waveReadLaneAt`/`quadReadLaneAt`
(`emit/lower.rs`, `read_lane`, `quad_pick`); not emitting those would mean
moving every lane read through LDS: not worth it for a bug fixed upstream.

## Next

- [ ] Install a vkd3d-proton built from master at or after 2026-11-25 in
      the laptop's prefix (the official CI artifact of `74605aa` was
      downloaded outside the repository; the old DLLs to be kept aside),
      then a world run without `VICTORY_SKIP_PIPELINES`: no overflow, and
      `world-white`'s main depth filled.
- [ ] `docs/debugging.md`: name that minimum vkd3d-proton once the run
      confirms it.
- [ ] Check native Windows drivers make them (other machine).
