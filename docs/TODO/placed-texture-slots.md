# placed-texture-slots

rank: 2  
status: open

**Effect:** heap-indexing shaders read empty slots where the title placed
textures: most 3D surfaces have no base colour.

**How sure:** causal (white substitution); memory-bound on 8 GB.

## Next

- [ ] Goal: at most 5% null reads. Next: why preparing rose with reserved
      textures.
- [x] Picture check (world+125, main plus read-mark counts): the base-colour
      target holds the wall's block courses, the painted frame and bunk, the
      papers and the shirt's print; every slot a shader read held a view (none
      without a record), and waiting ones were about 0.1% of reads. The room's
      missing colour in the final picture is lighting, not slots
      (`reference-differences`, items 1, 2). The effect line above is stale.
