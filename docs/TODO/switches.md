# Off-by-default switches to judge

Not a ranked problem.

- [ ] On runs that stay in the world, each against a default run of the stable
      scene: `VICTORY_LAZY_BACK`, `VICTORY_WRITE_WATCH`,
      `VICTORY_SPREAD_UPLOADS`, `VICTORY_MERGE`, `VICTORY_COPY_QUEUE`,
      `VICTORY_IN_PLACE_POOLS`.
- [x] `VICTORY_MERGE=1` on a release build (2026-12-08, one 300 s run):
      the frame went 783 -> 1534 ms (preparing and copy-back both up) and
      the run stopped at the title-read-minus-one breakpoint. Stays off.
- [x] `VICTORY_IN_PLACE_POOLS=1`, the same way: 783 -> 967 ms (median),
      the steady lines 650 -> 750, preparing higher. Stays off.
- [x] `VICTORY_WRITE_WATCH=1`, the same way: 783 -> 1017 ms (median),
      the steady lines 650 -> 700. No gain; stays off.
- [x] `VICTORY_LAZY_BACK=1`, the same way: 783 -> 867 ms (median),
      copy-back 61 -> 47 ms, the rest within the spread. No frame gain.
- [x] `VICTORY_SPREAD_UPLOADS=1`, the same way: 783 -> 1066 ms (median),
      the steady lines 650 -> 767. No gain; stays off.
- [x] `VICTORY_COPY_QUEUE=1`, the same way: 783 -> 933 ms (median), the
      steady lines 650 -> 700. No gain; stays off. Of the six, none beat
      the default on a release build. A second default run gave 867 ms
      (steady 767): the default spans 783-867, so lazy-back is equal and
      the rest are no better; gains under ~10% would not show.
