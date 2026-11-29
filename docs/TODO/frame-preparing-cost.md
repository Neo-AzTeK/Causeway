# frame-preparing-cost

rank: 11  
status: open

**Effect:** CPU preparation is a large share of each world frame.

**How sure:** measured.

## Next

- [ ] Build textures from loads, tile by tile, in its order: events first
      (`docs/memory.md`).
- [ ] Find what holds idle host textures (CPU-only heap slots, retired lists),
      so eviction can free them (owner: later, not now).
- [ ] Open hypotheses in `docs/memory.md`, cheap tests first: H0.3, H1.3,
      H1.1, H3.1 / H3.2, H5.1, then H6.6.
