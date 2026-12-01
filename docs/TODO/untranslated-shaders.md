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
- [x] Barycentrics read as numbers, on a host without `SV_Barycentrics`: the
      two pixel programs that did this (a bloom downsample and a grid
      sample, post-processing, not the hair) translate now when the host
      lacks it (`Options::no_barycentrics`, from `Lacks`). A register the
      program only joins is not loaded from the host; the proof that no lane
      reads it (`dead_on_edge`) follows the branch conditions a lane met and
      lets a write every such lane makes end the stale value. A program
      that does read a barycentric as a number there stays refused
      ("barycentrics read directly"). Census with
      `VICTORY_CENSUS_NO_BARYCENTRICS=1`: none refused for it.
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
