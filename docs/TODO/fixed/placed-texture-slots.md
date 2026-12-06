# placed-texture-slots

rank: 2  
status: fixed (2026-12-05): a slot shaders read is null for about one frame,
the floor when the queue makes slots on their first read

**Effect:** heap-indexing shaders read empty slots for the world's first
~50 frames, then under 2%.

**How sure:** measured (read-mark lines; gate pair main against
`claude/slots-serve`, same length, warm seed cache; three more runs of the
branch and three earlier baselines).

## Done

- [x] Null reads over the first 60 world frames: about 8% against 13-22%
      before (gate pair: 8.3% against 20.9%), under 1% after. Null frames per
      read slot made: 1.0 against 2.4. A slot is made one frame after
      shaders first read it, so each texture the world shows for the first
      time reads null once: the 5% goal from the first frame needs slots
      made before any read, which was tried (below) and dropped.
- [x] The queue's lookups raised each texture, which made a missing one on
      the serving thread: the makers never had one. Lookups now leave it to
      the makers, past the frame's share; a slot left for its maker goes to
      residency on the first call after it is made, not a frame later.
- [x] Serving's cost at the world's start: calls after a frame's first leave
      on atomics (the frame served, the lowest residing fence value) instead
      of the heap's lock every heap-indexing draw took; the share is 1024
      slots a frame.
- [x] Heap views of a texture sharing its host copy with another title
      texture kept old texels (a GPU test showed it): every sharer hears of
      changes, and a growth lists them all.
- [x] Tried: unread slots made ahead under the 75% line. No gain; memory
      filled as the world began. Reverted (96ba3546).
- [x] Picture check (world+125): the base-colour target holds the room's
      textures; the missing colour is lighting (`reference-differences`).
- [x] "Why preparing rose with reserved textures": moved to
      `frame-preparing-cost`.
