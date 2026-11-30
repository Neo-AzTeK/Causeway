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
- [ ] Barycentrics read as numbers, on a host without `SV_Barycentrics`: a
      post-processing pixel program reads those registers only after a loop of
      relative moves has written over them. The translator cannot tell that
      the loop writes each of them, so the barycentrics stay possible values.
      It needs a proof from the loop's counter and limit that every register
      read afterwards was written (`range.rs` bounds the index only).
- [ ] Without a lead yet: structured buffer of unknown stride, a descriptor
      read as data in other programs, a lane mask read as data, a whole-wave
      section step the simulation does not follow, an address in an SGPR that
      is no root parameter (many programs).
- [x] The lighting stage's compute programs that did not translate do now,
      checked offline with the validator, not yet in a title run (one of them
      has a mesh-vertex-like output and may be the producer mid-size BVH
      builds miss, `memory-misses.md`). What stopped them: a descriptor
      chosen through joins of joins; a descriptor, or half of a heap address,
      set up only inside a branch that every lane using it takes; a
      descriptor's word left in a register that only reads guarded by a path
      flag could reach; `v_permlanex16_b32`.
- [x] A group of several console waves joined descriptors with a host phi,
      which the validator refuses: such joins are filled like data joins now.
