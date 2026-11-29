# placed-texture-slots

rank: 2  
status: open

**Effect:** heap-indexing shaders read empty slots where the title placed
textures: most 3D surfaces have no base colour.

**How sure:** causal (white substitution); memory-bound on 8 GB.

## Next

- [ ] Goal: at most 5% null reads. Next: why preparing rose with reserved
      textures.
