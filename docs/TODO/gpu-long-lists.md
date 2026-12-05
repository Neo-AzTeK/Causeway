# gpu-long-lists

rank: 7  
status: open

**Effect:** emulated mesh draws and the BVH builder run for seconds and trip the
GPU timeout in about half the world runs.

**How sure:** the slow commands are named (2026-12-05, GTX 1070, series-s,
`VICTORY_GPU_TIMING=1` with `VICTORY_D3D12_DRED=1`; DRED off times the lists
but names no command — `keys=0`). At world entry three compute programs hold
the frame (about 1.6 s GPU with DRED's notes, 0.4 fps):

- the copy program of `memory-misses` (c42a): up to 54 dispatches a frame,
  4-26 ms each, about 0.2-0.3 s a frame. After the in-place-writes fix no
  dispatch reaches 100 ms (main before it: 3 s, driver timeouts), so what is
  left may be real copies, not garbage headers.
- one indirect dispatch a frame of the BVH-builder-shaped program
  (ByteAddressBuffer-heavy; 7-362 ms): 11 data-driven loops, bodies of
  370-526 instructions, every loop capped at 512 iterations.
- one indirect dispatch a frame of a loop-free program that writes
  textures and typed buffers (7-215 ms): no loop at all and records of
  8-12 groups, so its charge is the GPU waiting, not work. Both indirects
  read their records from the same run of words (hashes in the
  developer's note, 2026-12-05).

Emulated mesh draws are 19 ms a frame: no longer the main cost. Dumps:
`E:\Causeway-tools\dumps\gll-indirect` (decoded, with `loops:` sections);
runs `gll-timing-1/2`, `gll-loops-1` under `E:\Causeway-tools\runs`.

The loop-count probe run crashed 13 frames into the world: a title thread
read a page a load had left unfilled and dereferenced -1 (the lazy-fill
window; once, under the probes' memory pressure — 3 pipelines refused
0x8007000E). Loop counts are still unmeasured.

## Next

- [ ] Count the loop-heavy builder program's live loop iterations
      (`VICTORY_PROBE_LOOPS` on it alone, with `VICTORY_PROBE_MISSES=1`,
      machine otherwise idle): lanes stopped by the 512 cap mean bad input
      like c42a's was; none means the builder's real cost on this GPU.
- [ ] The loop-free texture-writing indirect: its dispatch is charged a
      wait (no loops, 8-12 groups): name what it waits for — the list's
      place and residency of what it reads (texture queue lines around
      it), or time it in a replay.
- [ ] The lazy-fill crash above: once; keep an eye out for it in later runs
      before it earns its own file.
