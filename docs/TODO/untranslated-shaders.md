# untranslated-shaders

rank: 8  
status: open

**Effect:** some programs do not translate or are refused by the validator.

**How sure:** counted; picture effect a guess.

## Next

- [ ] Mesh programs whose outputs pass the host's size limit: choose mesh-as-
      compute per program; lowering the declared maxima does not help.
- [ ] Lane mask read as data: a select on the SCC a waterfall loop leaves is
      done (the large meshes' vertex programs translate). Other programs may
      refuse it for other patterns.
- [ ] A descriptor read as data: one refused program has a mesh-vertex-like
      output and may be the producer mid-size BVH builds miss
      (`memory-misses.md`).
- [ ] Refusal with a lead: `v_permlanex16_b32`.
- [ ] Without a lead yet: structured buffer of unknown stride, a descriptor
      read as data.
