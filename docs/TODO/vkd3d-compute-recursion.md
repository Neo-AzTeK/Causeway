# vkd3d-compute-recursion

rank: 26  
status: fixed in our emitter (any vkd3d-proton) and by vkd3d-proton master; one other overflow open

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
too. What it trips on (dxil-spirv's own asserts, debug build): a loop header
with several back edges (three of the programs) and a block with back edges
to two headers (the culling-shaped one). DXC never emits either.

## Fix in our emitter

`emit/bitcode.rs`, `Module::single_back_edges`: a header with several
latches gets one latch, whose phis take the header's values from them (as
DXC's loops continued from several places); a block's second back edge goes
through a latch of its own, and empty-latch folding never makes a block
branch back twice. Tests: `two_latches_become_one`,
`block_branching_back_twice_keeps_one`,
`latches_never_fold_into_a_second_back_edge` (all three fail without it);
the crate's tests pass under Wine and vkd3d-proton but for
`stub_pipeline_is_created`, which fails the same without the change
(vkd3d-proton does not check container digests).

Checked with the prefix's vkd3d-proton (`2576c0b`, the bug's dxil-spirv):

- every program in this build's shader cache (one run's worth) converts
  with that dxil-spirv; the build before had exactly these four fail;
- run s-emit-1, no skip list: the four pipelines are made, no overflow at
  the old sites, world reached.

## Another overflow, open

Runs with vkd3d-proton `2576c0b` also show a second, rarer stack overflow on
a pipeline worker at another site (s-white-3 with the skip list, s-emit-1
without): the run goes on, that pipeline is lost. A compute program not of
the four comes before it on that worker both times. Not seen with
vkd3d-proton master (s-noskip-1 to 3). That dxil-spirv converts that
program's cached DXIL with default options, so the site may be elsewhere
in vkd3d-proton.

## vkd3d-proton master on the laptop

The prefix now has vkd3d-proton master `74605aa` (official CI artifact; the
old DLLs kept outside the repository). With no skip list, a world run
(s-noskip-1) and a run to the loading screen (s-noskip-2): no overflow; in
the first all four pipelines made, and in a world frame the main scene
depth holds the world's geometry (`world-white`). `docs/debugging.md`
prefers it.

## Next

- [ ] The second overflow: which module (the run's `/proc/<pid>/maps`) and
      which program; with vkd3d-proton master it is not seen.
- [ ] v3.1's dxil-spirv still crashes on two of the four after the fix
      (another bug, older than the prefix's): if Proton users matter, find
      what (its debug build's asserts).
- [ ] Check native Windows drivers make them (other machine).
