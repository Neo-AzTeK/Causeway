# vkd3d-compute-recursion

rank: 26  
status: fixed on the laptop by a vkd3d-proton update; open for other machines

**Effect:** making the host pipelines of a few large compute programs
(four so far) recursed without end inside vkd3d-proton's `d3d12core` on our
pipeline worker; every Series S run ended in the menus. Runs went on only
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

## Fixed on the laptop

The prefix now has vkd3d-proton master `74605aa` (official CI artifact; the
old DLLs kept outside the repository). With no skip list, a world run
(s-noskip-1) and a run to the loading screen (s-noskip-2): no overflow; in
the first all four pipelines made, and in a world frame the main scene depth holds the world's geometry
(`world-white`). `docs/debugging.md` names the minimum vkd3d-proton.

## Next

- [ ] Other Linux machines and Proton: until a vkd3d-proton release after
      v3.1, runs there overflow; whether to refuse those programs cleanly
      when the host is an older vkd3d-proton (the passes would still be
      missing), or only document it. Owner's call.
- [ ] Check native Windows drivers make them (other machine).
