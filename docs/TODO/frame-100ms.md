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
- [ ] Overlap preparing with the GPU (H7.1 in `docs/memory.md`):
      `VICTORY_ASYNC=1` leaves the title's submissions running. Judge it on
      a 300 s run against default: frame time, stability, picture.
- [ ] Copies in video memory (`VICTORY_PROBE_VRAM_COPIES=1`, step 4 of
      `docs/memory.md`): a third off the frame on 2026-11-29. Judge it again
      on `main` against default; if it holds, make it the default.
- [ ] The next programs by GPU time, after the three above: a BVH pass
      dispatched 100-160 times a frame, then a few at 10-20 ms a frame each.
      Rank them on a GPU-timing run once the first three are cut.
- [ ] Preparing: `frame-preparing-cost`.
