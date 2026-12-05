# frame-100ms

rank: 21  
status: open

**Effect:** a world frame takes about 1.8 s on the GTX 1070 (Series S
settings); the owner's goal for testing is under 100 ms, about eighteen
times less. The GPU is about three quarters of it, preparing about a sixth,
copy-back the rest (root `README.md`, frame cost).

**How sure:** frame parts from world lines of a quiet 300 s run; GPU parts
from per-command timestamps (`VICTORY_GPU_TIMING=1`, whose own waits make
every list run alone).

A frame is preparing + GPU + copy-back one after the other: the host waits
for each submission before preparing the next. So the goal needs both the
GPU part cut by about fifteen and the parts overlapped or cut.

## Next

- [ ] The three slowest GPU programs (the BVH copy program sized by a header,
      the builder-shaped indirect, the loop-free texture-writing indirect)
      are worked in `gpu-long-lists`: not here.
- [x] `VICTORY_ASYNC=1` (2026-12-06, one 300 s run against default, same
      commit): frame unchanged; the wait for the GPU moves into preparing,
      since the next submission is still prepared only once the last is
      done. Overlap needs H7.1 itself: preparing while the GPU runs, which
      the code's one-submission-at-a-time users forbid today (`host.rs`).
- [x] Copies in video memory (`VICTORY_PROBE_VRAM_COPIES=1`, same pairing):
      frame unchanged now (a third off on 2026-11-29); GPU a little lower,
      copy-back and preparing higher. Stays a probe.
- [x] Where one frame's GPU time goes, on the card alone (scene wrec-35,
      `victory replay --timing detailed`, 2026-12-06): ~1.4 s, dispatches
      three quarters, indirect dispatches an eighth. The BVH copy program
      and a BVH pass lead (~0.16 and ~0.12 s), then a long tail; our own
      passes (argument clamps, mesh records) ~4%.
- [ ] Placement: on the same replay, six large buffers the CPU also uses
      (16 MB and up, ~370 MB) put in video memory take the frame from
      ~1.40 s to ~1.15 s, the gain spread over many programs; the largest
      of them alone gives nothing, the other five ~1.28 s. The runtime's
      video-memory copies win that GPU time but pay it back in uploads and
      bring-backs. Next: name those buffers (`--only-buffers id=`), see how
      the title's CPU uses them (H0.3: reads of what the GPU wrote), and
      keep them on the card without a round trip each frame
      (`docs/memory.md`, step 4).
- [ ] The next programs by GPU time, after the three in `gpu-long-lists`:
      a BVH pass dispatched 50-160 times a frame, a small program
      dispatched ~220 times, then a few at 10-60 ms a frame each.
- [ ] Preparing: `frame-preparing-cost`.
