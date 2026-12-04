# untranslated-shaders

rank: 8  
status: open

**Effect:** some programs do not translate or are refused by the validator.

**How sure:** counted; picture effect a guess.

## Next

- [x] Mesh programs whose outputs pass the host's size limit: the choice is
      per program now (`MeshIo::beyond_host`): a program past what a host's
      mesh stage takes (D3D12 mesh tier 1: 128 threads, 256 vertices and
      primitives) is made as compute whatever the host has — and the
      compute path no longer takes those limits (it did, so both forms
      refused: lowering the declared maxima could not help). Its
      translation says `Cs`, and the pipeline host emulates it. Measured:
      every mesh program of the pack declares 128/128/128, so no title
      program changes form; nothing newly runs. Tests: a synthetic
      program past the limit translates only as compute and draws (GPU
      test, 288 and 576 primitive slots).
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
      is no root parameter (many programs). Counted on main, 2026-12-04, the
      372 formerly failing containers: 195 SGPR address, 65 unknown stride
      (61 of the 65 translate on the unmerged `claude/untranslated-5a0f47`
      handover, `E:/Causeway-tools/notes/untranslated-shaders.md`), 36
      descriptor as data, 6 descriptor address, 5 whole-wave step, 1
      constant-buffer descriptor.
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
