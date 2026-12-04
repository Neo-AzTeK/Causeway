# descriptor-slots

rank: 4  
status: fixed (no run refuses; the peak line watches)

**Effect:** draws and dispatches dropped for lack of descriptor slots.

**How sure:** no run on `main` since `LIST_SLOTS` was added logs a refusal;
the true peak (76% of the range, `slots-pairs-1`) leaves room, so the
effect is gone for the scenes run so far, and the peak line now watches
for it.

## Next

- [x] Slots are held until lists finish, so slow GPU work can use them up (not
      proven to be why they ran out). Log which users hold them at the peak.
      Done (main `16612b11`) and read (`runs/slots-peak-1`, capped 1070,
      world): the peak between the 5 s samples reached 87,520 of 131,072
      where the highest sample showed 62,822, and the holders at the peaks
      were lists' fresh tables (44-60k), then host copies' pairs (~16k),
      pool (~4-8k), root runs (~3k). So lists' tables hold the peak; a
      fix that wants room back works on when they are released (the
      dyn-slots sharing branch, notes/dyn-slots.md), not on pairs or the
      pool.
- [x] Page tables' views of title memory take several times the slots they
      used to; not looked into (long copies in view pieces are a lead).
      Measured (`runs/slots-pairs-1`, world, main `c638cb4e`'s 5 s line):
      ~8,200 live copies take exactly one pair each — none longer than a
      raw view, so pieces contribute nothing — and 7 shown sections take
      15 pairs; ~16.5k heap slots. The pairs follow the number of live
      copies, not the piece change (`985891f2`): the lead is disproven,
      and if pairs are to shrink the work is on how many copies stay
      live (`crate::shadow`, `copystat`), not on pieces.
- [x] Dynamic descriptor slots run near their limit in every recent run,
      with or without the rectangle fix, and run out briefly about once per
      run. Stale: with the current `LIST_SLOTS` (of=131072) the recent runs
      (lightroom-15..19, roomvote-1/2, ffx-off-1, wrec-cap-1204) log no
      refusal at all (digest kind_slots 0); `slots-peak-1`'s true peak is
      67% of the range and `slots-pairs-1`'s (a cold shader cache) 76%
      (99,753 of 131,072). Nothing to fix on the capped 1070 until a scene
      pushes the peak higher; the peak line now says when one does.
- [x] Run on an uncapped host (AMD). Not runnable here: the machine has
      only the GTX 1070 (enumerated 2026-12-04), which caps the title's
      heap at `PORTABLE_VIEWS`. Proven by proxy instead: the same world
      load's measured peak (99,753, tables ~60k of it) fits the uncapped
      range (262,144) 2.6x over, with no pool (every title slot its own)
      and pairs outside it; and the uncapped layout itself is built and
      asserted on this host (`an_uncapped_heap_gives_the_full_dynamic_
      range_and_pair_slots`: the full dynamic range, pairs past it).
      What an AMD run would still show is only the title on that host;
      nothing in the slot accounting can refuse with this load.
- [x] The refusal warning now carries `times` (logged at each power of two):
      read how many tables a run loses. Read: the recent runs lose none (0
      refusals, `dropped: other 0.0`), `slots-peak-1` too. The foxhound
      fork's 1.5 x 2^18 dynamic slots are not worth copying while no run
      refuses; test a larger `LIST_SLOTS` only if the peak line approaches
      the limit.
