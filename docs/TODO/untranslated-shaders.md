# untranslated-shaders

rank: 8  
status: open

**Effect:** some programs do not translate or are refused by the validator.

**How sure:** counted; picture effect a guess.

## Next

- [ ] Mesh programs whose outputs pass the host's size limit: choose mesh-as-
      compute per program; lowering the declared maxima does not help.
- [ ] Lane mask read as data: first. Two mesh-vertex programs refused for it
      leave the large meshes' unpacked vertices unwritten, so BVH builds get
      zero bounds and the refit writes title memory (`memory-misses.md`).
      Their pattern: a register holds `exec`, then a constant read as data,
      then a lane mask again (`s_cselect` / `s_or` with `vcc`).
- [ ] Refusal with a lead: `v_permlanex16_b32`.
- [ ] Without a lead yet: structured buffer of unknown stride, a descriptor
      read as data.
