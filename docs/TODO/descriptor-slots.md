# descriptor-slots

rank: 4  
status: open

**Effect:** draws and dispatches dropped for lack of descriptor slots.

**How sure:** rare on the GTX 1070 (capped heap) now, not gone: slots still
ran out in some runs, on `main` too.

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
- [ ] Page tables' views of title memory take several times the slots they
      used to; not looked into (long copies in view pieces are a lead). The
      usage line's `pairs` count covers the slots; read how many pieces a
      long copy takes before guessing. `slots-peak-1` holds ~16k pair slots
      at every peak, second only to tables.
- [x] Dynamic descriptor slots run near their limit in every recent run,
      with or without the rectangle fix, and run out briefly about once per
      run. Stale: with the current `LIST_SLOTS` (of=131072) the recent runs
      (lightroom-15..19, roomvote-1/2, ffx-off-1, wrec-cap-1204) log no
      refusal at all (digest kind_slots 0), and `slots-peak-1`'s true peak
      is 67% of the range. Nothing to fix on the capped 1070 until a scene
      pushes the peak higher; the peak line now says when one does.
- [ ] Run on an uncapped host (AMD).
- [x] The refusal warning now carries `times` (logged at each power of two):
      read how many tables a run loses. Read: the recent runs lose none (0
      refusals, `dropped: other 0.0`), `slots-peak-1` too. The foxhound
      fork's 1.5 x 2^18 dynamic slots are not worth copying while no run
      refuses; test a larger `LIST_SLOTS` only if the peak line approaches
      the limit.
