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
      Page faults while preparing (2026-12-08, ws1, diagnostics,
      `VICTORY_COPY_WORKING_SET=1`): ~13,000-16,000 a frame (every
      thread's); refreshes reading title memory ~3,000-5,800 and writing
      copies ~2,300-3,100. Title pages out of the working set: ~2,300-6,100
      never seen in it (the title wrote them through another mapping),
      ~230-1,100 trimmed since an earlier refresh: first touches, not the
      32 GB machine's memory pressure. Prefetching a refresh's source
      ranges in one call would save at most a few ms: not tried.
      Heaps synced beside the running submission (2026-12-08): the title
      rewrites no slot running work reads, so the submit thread syncs the
      written pages every 4 ms while it waits (slots over let-go copies
      only after the wait), then once more after it. One sync before the
      wait left ~25 ms after it (the title's threads write most heap pages
      while the GPU runs); synced through the wait, ~5 ms is left on the
      serial path and ~55-65 ms runs beside the GPU (~30% more slots made:
      pages caught half rewritten are made again). Release gate, five runs
      against four of main the same day (alternating pairs for the last
      four): preparing median 155 against 181 ms, frame 692 against 716,
      within the spread; no new crash (one branch run stopped at the known
      +0x4e8b4be, one main run at `list-close-efail`). Merged.

- [ ] Preparing split again (2026-12-09, diagnostics, `gate-bvh1/prep-parts2`,
      after the write copies): 208-305 ms a frame in diagnostics, of which
      the lists' deferred work 112-139 (steps 93-118: GPU writes 30, heaps
      25, title memory 24 with two page-table rewrites in 22, copy 16;
      about 20 ms of it untimed), last batch 29-38 (one frame 104), heap
      texture uploads 10-15, residency 6-11, the list to video-memory
      copies 2. The parts timed today (in-place written ranges, memory
      waits) cost nothing. Left unattributed: ~20 ms on most frames (73
      on one). Next: split the GPU-writes step (snapshots of written
      copies, 180 MB a frame in ~10 ms; marks), and time run_deferred's
      untimed ~20 ms.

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
