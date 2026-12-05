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
- [x] Lane mask read as data: a select on the SCC a waterfall loop leaves is
      done (the large meshes' vertex programs translate). Other patterns:
      none left — the pack census of 2026-12-04 (after the stride fix) finds
      no refusal for a lane mask read as data; the whole pack emits all
      8765 mesh programs and 14212 of 14247 vertex and pixel.
- [x] Structured buffer of unknown stride, the bulk: a byte-address buffer
      (stride 1) counts the raw host view's bytes as its records. Ported
      from the unmerged `claude/untranslated-5a0f47` (whose UAVsAtEveryStage
      fix was already on main); the pack census: all mesh programs emit,
      the unknown-stride refusals drop from 65 to 4. Left, not seen in
      runs: a record query through a non-idxen load (4, rtdirectional
      shadows compute).
- [x] A descriptor read only as data (36 pixel programs, e.g.
      PS_PuddleDetect): they read a descriptor's size dwords (dword 1 bits
      30-31 and dword 2's width and height packing, dwords 3 and 4) that
      `descriptor_data` can rebuild — but only when a resource use names the
      view's kind, and these loads have none: the program samples other
      descriptors of the same table at other dynamic indices (a small
      buffer's data dwords are the indices), so the "same address, loaded
      again" link finds no use. Done: with no use of the load, the kind now
      comes from the table itself — an image use of another entry of the
      same table (or heap) names the view's kind, and the sizes come from
      the queried entry's own view (`getDimensions` on its handle). The
      words before the sizes are that entry's address in title memory (the
      host's view addresses), dword 1 keeping the width's bits at 30-31
      under the address high, as the console descriptor holds them: some
      compute programs read the same load as a pointer (the BVH pattern),
      and the first cut (sizes only) broke 24 of them. The test host now
      binds the view-address table with synthetic addresses (it bound only
      the stride table before, so reads were undefined). Census of
      2026-12-05, the whole pack (26084 containers): 14247 of 14247 vertex
      and pixel (was 14212), 2666 of 2682 compute (was 2665), 8765 of 8765
      mesh; refused: 195 geometry (census artifact), 6, 5, 4 stride, 1.
- [ ] A descriptor's address or format read as data (6 compute programs,
      rtdirectional shadows): buffer dwords 0 and 1 (the base address)
      read as data, then joined with other values and read behind a
      whole-wave section into an exec mask. The value exists (the host's
      view addresses, as the BVH pattern serves); serving it eagerly
      breaks the proof machinery — which today keeps a provable
      `Missing` correct — and the join lowering (three proof tests
      miscompile or fail). Lead: carry a materializable value through
      the join and unread proofs, not only a provable `Missing`.
- [ ] A whole-wave section step the simulation does not follow (5 compute
      programs, e.g. water_shading CS_TransmissionVolumetrics): each needs
      its pattern in `wave`'s simulation.
- [ ] A constant buffer's descriptor read as data (1, rtdirectional
      shadows compute): probed 2026-12-05 — the refused read is an
      `s_mov_b32` at 0x39378 (the exec-mask path) of a word a skipped
      `s_load_dwordx4` of the CB descriptor leaves missing, the same
      rtdirectional pattern as the 6 address joins below: it needs the
      same materializable-through-joins machinery, not a CB size table.
- [x] An address in an SGPR that is no root parameter: all 195 are the
      geometry stage, which no host pipeline runs (only vertex, mesh,
      pixel and compute translate) — a census artifact, not an
      untranslated program. If a title pipeline ever binds a geometry
      stage, that is a new problem.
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
- [ ] Without a lead yet: the descriptor address joins (6, above), a
      whole-wave section step (5, above), a constant buffer's descriptor
      (1, above). Counted on main, 2026-12-05, the whole pack (26084
      containers): 8765 of 8765 mesh, 14247 of 14247 vertex and pixel, 2666
      of 2682 compute emit; refused: 195 geometry (census artifact), 6, 5,
      4 stride, 1. The 372 formerly failing containers: mesh 58 of 58 emit
      (was 0).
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
