# placed-texture-slots

rank: 2  
status: open

**Effect:** heap-indexing shaders read empty slots for the world's first
~50 frames (15-53% of slots read null per queue line), then under 2%.

**How sure:** measured (read-mark lines of runs dmm-base-1, dmm-branch-1,
cb-pre1, psa-1); memory-bound on 8 GB.

## Next

- [ ] Goal: at most 5% null reads, from the world's first frame. Steady world
      meets it; the first ~50 world frames do not (13% over the first 60).
- [x] Where serving the queue spends its time (psa-2, world start, per 5 s
      line, all title threads): writing slots whose batch became resident
      (`write_resident`, slot making included) 145-1,680 ms, asking for
      residency 67-584 ms, host texture lookups 110-355 ms; lock, picking
      and memory line under 35 ms. 7,500-15,000 calls a line, all but a few
      after the frame's first; no slot waits for its texture's maker.
- [ ] Next: why `write_resident` costs that much (it runs on every call:
      the lock and a partition of every residing batch each time; time
      `make_slot` within it apart), then the cost of `make_resident_now` per
      batch of 32. Cut those before raising `SERVED_PER_FRAME`.
- [ ] Then raise `SERVED_PER_FRAME` for read slots, or cut the part that
      costs: the 256-a-frame cap binds at the world's start (700-1,024 read
      slots made per line, 1,700-3,200 read ones waiting).
- [x] Tried: with read marks, unread slots made ahead (newest write first)
      under the 75% line (psa-1 vs dmm-base-1, gate length). No gain (12.7%
      against 13.1% over the first 60 world frames); the ~5,500 made ahead
      filled memory as the world began, the budget fell to 6.2 GB, give-back
      returned thousands unread, GPU median 1405 against 1149 ms. Reverted
      (96ba3546). The queue is served only from heap-indexing draws, so
      loading frames leave it idle.
- [x] Picture check (world+125): the base-colour target holds the room's
      textures; the room's missing colour there is lighting, not slots
      (`reference-differences`, items 1, 2).
- [ ] "Why preparing rose with reserved textures" (+90 ms, 2026-11-29):
      speed, belongs in `frame-preparing-cost` once a frame is correct.
