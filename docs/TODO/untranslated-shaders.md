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
      the unknown-stride refusals drop from 65 to 4. The 4 left were not
      stride questions: their programs read the descriptor's dword 0 (the
      entry's address) into the exec mask, and the load's stride error
      poisoned it — fixed 2026-12-06 with the address joins above. The
      non-idxen guard on `records = stride` stays (no program needs it
      loosened).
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
- [x] A descriptor's address or format read as data (6 compute programs,
      rtdirectional shadows), the 4 stride programs and the 1 constant
      buffer one below — all one pattern, fixed 2026-12-06: the program
      reads a descriptor's dword 0 (the entry's address in title memory),
      joins it with other values and restores it into EXEC behind a
      whole-wave section. A descriptor load no longer poisons all its
      words when one cannot be built: the size word keeps its reason, but
      the first dwords are named *materializable* (`Lower::materializable`)
      and built only where a read (`Lower::get`) or a join edge
      (`Lower::fill_phis`, at the edge's end, as `joined_heap_index`
      builds a heap index) needs them — from the host's view addresses,
      `t1`, as the BVH pattern serves. Not built at the load (that broke
      the marks and probe tests, which count what a program reads) and
      not kept from one site to another (a value built at one join can
      lay out after a read that needs it earlier: forward references).
      An image use names its dword 0 too (an image's dword 1 keeps its
      width's bits and stays built at the load, as before); a constant
      buffer's own address is served the same way (`write_address`,
      victory-gpu, now writes `View::Constant`'s). The value and store
      probes record a materializable word as nothing: building one reads
      a table the program itself does not. Regression test:
      `a_descriptor_word_read_behind_a_whole_wave_section_is_the_views_address`
      (hardware: entry 2's address 0x0BAD0002 joined and read past the
      section). Failing-set census (notes/tr-addrjoin.txt): compute 55 of
      60 emit (was 44), vertex and pixel 59 of 59, mesh 58 of 58; left:
      the 5 whole-wave programs below.
- [ ] A whole-wave section step the simulation does not follow (5 compute
      programs, the water_shading family, e.g. CS_TransmissionVolumetrics):
      each needs its pattern in `wave`'s simulation. Probed 2026-12-06
      (0xf6c0e2e Cs 6871d6e4b3ac9a10 at 0x7e0): a wave64 **f64** butterfly
      sum — `s_or_saveexec`, a `v_cndmask` select of the lanes' own values,
      the dpp8/row_mirror butterfly of `v_add_f64`, `v_permlanex16_b32`
      pairs, `v_readlane` of lanes 32 and 0, then `s_mov_b32` copies —
      whose total the program reads after the section (`v_cvt_f32_f64` of
      it). Missing: the simulation follows no 64-bit operation (the pair's
      low and high dwords are not independent), it does not follow the
      `s_mov` copies of a `v_readlane` result (the SOP arm writes
      `Sym::Unknown` for every scalar write), and there is no shape for an
      f64 total nor a `waveActiveOp.f64` lowering (whether hosts run it is
      unproven). The 5 also refuse at the same shape in the failing set.
- [x] A constant buffer's descriptor read as data (1, rtdirectional
      shadows compute): probed 2026-12-05 — the refused read is an
      `s_mov_b32` at 0x39378 (the exec-mask path) of a word a skipped
      `s_load_dwordx4` of the CB descriptor leaves missing, the same
      rtdirectional pattern as the 6 address joins: fixed with them
      (above) — the CB load's first dwords are materializable and
      `write_address` serves a constant buffer's own address. Not a CB
      size query; no size table needed.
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
- [ ] Left: the whole-wave section step (5, above), the only untranslated
      family. Counted on main, 2026-12-06, the whole pack (26503
      containers, notes/census-addrjoin.txt): 8765 of 8765 mesh, 14247 of
      14247 vertex and pixel, 2677 of 2682 compute emit; refused: 195
      geometry (census artifact) and the 5. The failing-set census
      (tr-addrjoin.txt): compute 55 of 60, vertex and pixel 59 of 59,
      mesh 58 of 58.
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
