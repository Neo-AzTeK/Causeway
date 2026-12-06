# wave64-refusals

rank: 3  
status: fixed (2026-12-05): no program refused; the last two run as halves where the world binds them

**Effect:** compute needing waves of 64 was refused.

**How sure:** census 42 -> 0 programs requiring waves of 64; world runs
show no refused pipeline and no untranslated compute. Picture effect not
seen (the 3D scene is not shown yet).

## Done

- [x] The last two, the triangle clipper's `CS_CollectTriangles` and
      `CS_CollectTriangles_Meshlets` (1024 threads, 32 KiB of LDS), run as
      two halves that borrow the top of their own LDS. The Meshlets one is
      dispatched in the world about 65 s after it starts (w38-w40 in three
      runs of 2026-12-05): 0.3 ms on the GPU, no refusal, no device removal,
      the run goes on. The other one is never bound in the scenes runs
      reach.
- [x] Agreed with the owner: closed on their word (2026-12-05).

## Not shown

- Whether the clipper computes what the console does. No capture holds
  one of its dispatches: it runs on an event, not at a set frame or time
  (recorded at its frame with `VICTORY_RECORD_AT=w36` it did not run at
  all), and one capture of several frames does not end within a 300 s run.
  No reference exists on this machine either: the GTX 1070 has waves of
  32 only, and WARP runs no fixed wave size.
- That a wave that is on gets a load's result after the code guarded for
  off waves (the test's load is unused).
