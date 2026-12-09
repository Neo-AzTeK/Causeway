# gpu-long-lists

rank: 7  
status: on watch (2026-12-06): the three programs are small with written copies in video memory; no device removal since

2026-12-09: one removal again, DXGI_ERROR_DEVICE_HUNG after 12 world lines
(`gate-bvh1/g4-vc-def2`, release, main of that morning, rays off, defaults; five
other runs of the same build that day were clean). No DRED in release: the
command is not named. Watch whether it repeats.
Again the same day (`gate-bvh1/g7-wv-main2`, release, main with copies for
shaders' writes merged): the device suspended after a one-list submission
of 44 compute programs, after 16 world lines. About 1 in 9 runs since that
merge against 1 in 6 before it: not told apart yet; watch.

**Effect:** emulated mesh draws and the BVH builder run for seconds and trip the
GPU timeout in about half the world runs.

**How sure:** the slow commands are named and one is proven real work
(2026-12-05, GTX 1070, series-s, `VICTORY_GPU_TIMING=1` with
`VICTORY_D3D12_DRED=1`; DRED off times the lists but names no command —
`keys=0`). A world frame recorded when the heaviest dispatch passed 100 ms
(`VICTORY_RECORD_WHEN=slow-dispatch:...`; capture `gll-f22a`, notes
2026-12-05) replays the disease offline; its two heaviest dispatches were
extracted and run alone with `victory sim`. At world entry the frame
(about 1.3-1.6 s GPU, 0.4-0.6 fps) is held by:

- the copy program of `memory-misses` (c42a): about 40 dispatches a frame,
  6 ms each, about 0.24 s a frame in the recorded frame. After the
  in-place-writes fix no dispatch reaches 100 ms (main before it: 3 s,
  driver timeouts), so what is left may be real copies, not garbage
  headers.
- one indirect dispatch a frame of a loop-free program that writes
  textures, typed buffers and view pages (150-215 ms live): `sim` of the
  extracted dispatch runs it in 152-168 ms alone, so the charge is real
  work, not a wait. It has no loop, threads of 64 and records of 8-12
  groups — a few hundred lanes doing 150 ms — and its code is 29 dynamic
  descriptor-heap handle creations (createHandleFromHeap with indexes
  computed from memory). The per-lane cost is what needs explaining, most
  likely the host's or driver's path for dynamic descriptor-heap indexing
  (the GTX 1070 has no native bindless).
- one indirect dispatch a frame of the BVH-builder-shaped program
  (ByteAddressBuffer-heavy; 7-362 ms live): 11 data-driven loops, bodies
  of 370-526 instructions, all capped at 512. The recorded frame's
  dispatch is light (18-20 ms alone in `sim`, 33 ms in the replay), so its
  worst dispatches are either heavier data or a wait; the live
  loop-iteration count is still unmeasured (the probe variant of its
  pipeline is refused for memory on this machine).

Emulated mesh draws are 19 ms a frame: no longer the main cost. Dumps:
`E:\Causeway-tools\dumps\gll-indirect` (decoded, with `loops:` sections);
capture and extracts under `E:\Causeway-tools\captures\gll-f22a` and
`E:\Causeway-tools\extracts\gll-f22a`; runs `gll-timing-1/2`,
`gll-loops-1/2`, `gll-rec-1..4` under `E:\Causeway-tools\runs`.

The loop-count probe run crashed 13 frames into the world: a title thread
read a page a load had left unfilled and dereferenced -1 (the lazy-fill
window; once, under the probes' memory pressure — 3 pipelines refused
0x8007000E).

## Next

- [x] 2026-12-06: with copies shaders write in video memory
      (`frame-100ms`, the written list), a new world recording at the same
      shot replays the BVH copy program at ~1.4 ms a frame (from ~240), the
      loop-free texture-writing indirect at ~10 ms (from 150-215 live) and
      the builder-shaped one under 1 ms: their cost was the card's stores
      into copies in system memory. No device removal in the six world
      runs since. Close after a few more world runs without one; the items
      below stand only if the slow dispatches come back.
- [ ] The loop-free texture-writing indirect above: why do a few hundred
      lanes cost 150 ms — count the dispatch's groups off the saved record
      (its words are in the extract), then try the sim with `--warp` and a
      retranslate that hoists or bounds its dynamic handle creations; the
      cost should fall if descriptor-heap indexing is the cause.
- [ ] The loop-heavy builder program: record when its dispatch passes
      300 ms (the 100 ms capture caught a lighter frame — the capture is
      two to three frames after the trigger) and `sim` that dispatch;
      its loops' live iteration count is still unmeasured (the probe
      variant is refused for memory on this machine).
- [ ] The lazy-fill crash above: once; keep an eye out for it in later runs
      before it earns its own file.
