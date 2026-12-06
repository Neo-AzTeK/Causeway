# gpu-frame-cost

rank: 21  
status: fixed (2026-12-05): every item done or closed with its reason

**Effect:** the GPU takes about a second per world frame on the GTX 1070; the
owner's goal for testing is under 100 ms. What remains of it is in the open
hypotheses of `docs/memory.md` and the problems that name programs
(`gpu-long-lists`).

**How sure:** per-command timestamps.

## Done

- [x] Smaller loose windows so more copies fit video memory: dropped. With
      video-memory copies (`VICTORY_PROBE_VRAM_COPIES=1`) nine tenths of the
      4 MiB windows' bytes sit in video memory already. On one build, 1 MiB
      windows nearly halved those bytes but nearly doubled preparing and
      multiplied bring-back waits by six, and that run crashed once (a title
      read of unmapped memory, not traced). Reverted (`docs/memory.md`,
      step 4).
- [x] H6.3 for the wave-64 programs: parked. On `main` they cost about a fifth
      per dispatch of what they did, about 2% of timed GPU work; the AMD run
      is in `other-machine-runs`. Then a correct sub-dword store: byte and
      half stores to buffers and LDS are a compare-exchange loop, so that
      lanes racing for one byte leave one lane's value (GPU tests; the old
      two atomics left their OR).
- [x] The longer wait outside timed commands after the texture and async
      residency merges: not seen again. In GPU-timing runs on `main` since,
      untimed GPU time is about 5% of the GPU part, under the run from before
      those merges; the one run that showed it larger did not repeat.
