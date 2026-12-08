# frame-preparing-cost

rank: 11  
status: open

**Effect:** CPU preparation is a large share of each world frame.

**How sure:** measured.

## Next

- [x] Page-table rewrites (2026-12-06): a world rewrites one a frame; its
      step took ~36 ms with ~15,000 page faults (the build's vectors and a
      map of ~125,000 section pages made afresh each time). Built in kept
      memory, the map only for the misses probe: ~16 ms and ~4,200 faults
      (merge gate; preparing as a whole within its noise).
- [x] In-place lending (2026-12-07): ~32 ms a frame with nothing lent,
      all of it the pass over every mapped view (`inplace::lend`, made at
      every submission whatever was wanted). Skipped when no page is
      wanted: ~0.5 ms; gate run preparing 206 against 234 ms (improvement),
      frame within noise. Lazy fills and range collection were already
      under 1 ms.
- [x] Pool size (2026-12-07): `VICTORY_POOL_THREADS=6` (default 3 on 12
      logical processors) against the default, same build, 300 s each:
      preparing 220 against 206 ms, within noise. Not a lever.
- [ ] Page-table rewrites again: two a frame in ~25 ms, placing and writing
      the table ~6 ms of it; the copystat line now splits off collecting
      copies (and making their views) and the sections shown: measure.
- [ ] Preparing's other parts, per frame (copy stats, gate runs): refresh
      batches ~55 ms, the last batch ~39 ms, heaps ~30 ms and heaps synced
      ~28 ms (~344,000 slots checked, ~31,000 made), GPU writes ~24 ms. The
      copy stats' "refreshes … MB" (~12.5 GB a frame) sums the ranges asked
      for, not bytes copied: ~5,400 refreshes run, in ~28 ms.
      Heaps synced, split (2026-12-08, sync-split1, diagnostics, 180 s):
      of ~35,000 slots made a frame, the submit thread's syncs make
      ~7,000 in ~34 ms (~5 us each) and wait for the made-slot lock
      1-4 ms of it; title threads make the rest. The cost is making the
      slots (placed buffer views and their copy lookup), not the lock;
      slot contents repeat under 1% (views are interned by content), so
      only making them faster or off the submit thread is left.

- [ ] Indirect calls: um-4 records about 2,800 a frame at about 2 ms each
      (5.5 s summed over title threads, binding included). The copystat
      line now splits off records refreshed and clamped (unrun): measure.

- [ ] Reserved textures: preparing rose with them on (2026-11-29, measured
      with residency without waiting switched on together). The per-texture
      look it was traced to is gone with the ready list; confirm by A/B,
      `VICTORY_RESERVED_TEXTURES=0` alone, same commit, 3 runs a side.
- [ ] Build textures from loads, tile by tile, in its order: events first
      (`docs/memory.md`).
- [ ] Find what holds idle host textures (CPU-only heap slots, retired lists),
      so eviction can free them (owner: later, not now).
- [ ] Open hypotheses in `docs/memory.md`, cheap tests first: H0.3, H1.3,
      H1.1, H3.1 / H3.2, H5.1, then H6.6.
