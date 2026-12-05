# frame-preparing-cost

rank: 11  
status: open

**Effect:** CPU preparation is a large share of each world frame.

**How sure:** measured.

## Next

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
