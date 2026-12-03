# memory-misses

rank: 23  
status: open

**Effect:** lists using the page table reach pages no copy holds, so none of
their writes go back.

**How sure:** measured; some missed pages are never committed.

## Next

- [x] Why the BVH lists missed memory and were withheld every frame: the
      pages they read and wrote were physical-page section views the GPU
      side did not know. Since the unified-memory change, xmem reported a
      new view before the remap it reports, and the remap forgot views
      there, the new one too: no section opened in place in a world run.
      Fixed (view reported after the remap; xmem test). Then their writes to
      section pages were dropped (page tables named in-place copies
      read-only) and withheld the lists all the same; now in-place writes
      land as on the console and page tables name every mapped section page
      (`VICTORY_INPLACE_WRITES=0`: as before). Warm run, 300 s: no line
      with withheld pages (main: some in nearly every line), committed misses
      only at world entry, no c42a dispatch at 100 ms or more (main: 51), no
      crash or removal. Gate against main (warm seed, 300 s): no regression,
      fps 0.75 vs 0.40, gpu_ms 922 vs 2317, detail_pct 4.9 vs 2.8; lines with
      withheld pages 0 of 161 (main 92 of 97), with committed misses 8 (86).
- [ ] Most first-read misses were section views (physical pages) no copy
      held: page tables name every mapped section page now (above). What
      misses remain at world entry: private memory first reached by a
      pointer (covered a frame later).
- [ ] The bad input: BVH builds whose leaf pass reads unpacked vertices
      nobody wrote (zero bounds). For the large meshes the writers did not
      translate (a select on a waterfall loop's SCC): fixed, those builds
      now get their vertices. Mid-size builds at world entry still read
      zeros; next: name their producer with `VICTORY_PROBE_WRITERS` on
      their vertex range (one of the untranslated compute programs with a
      12-byte-stride output is the lead), then rerun with
      in-place writes and the store probe. Count zero
      vertices in title memory and
      every copy: these vertices live in a host copy only.
- [x] Guard: warm-cache world runs ended in a driver timeout: a copy program
      sized by a header the host copy holds as other data ran every lane to
      the compute loop limit. The limit is 512 (was 4,096). Judged by: gate
      with warm caches on both sides (no regression; fps, ms, gpu_ms better),
      four scenes replayed with main's shaders and this build's (no more
      differing targets than two replays of one build), scenes within floors.
      Loops over 512 are cut short and not counted: `VICTORY_PROBE_LOOPS=all`
      works (it reports lanes a limit stops) but recompiles every compute
      pipeline, which this machine refuses for memory, so no world count
      exists. Count the loops over 255 of a warm probe cache when memory allows.
- [x] The header: no GPU pass wrote it. The BVH lists are withheld (they
      miss committed memory), so what their shaders wrote (header by
      3cea4534 / f6e47efa / 5552dac6, nodes) lives only in the host copies;
      a title write anywhere in the 64 KiB page made the next refresh copy
      the page whole from title memory, which holds zeros or old title data
      there, and c42a read a size from that. Capture: when-2 capture-1, 60:347
      (`replay --watch 15541:ca000:1800 --lists 60`: the source holds an
      internal node at frame start, no command of the frame writes it).
      A fix, NOT merged (branch claude/busy-dirac-70bd65): pages withheld
      lists wrote are held (`Tracked::hold`); a refresh after a title write
      merges what the title changed. Loop limit 4,096, warm cache: 0 of 820
      c42a size words >= 0x100000 (were 3 s dispatches), slowest 154 ms (a
      healthy 7.4 MB header; main had 34 at 100-200 ms). Gate against main
      (E:/Causeway-tools/gate-c42a, seed cache-512): REGRESSION, gpu_ms 2014
      vs 755, fps 0.4 vs 0.9, detail_pct 3.2 vs 5.7; page-table dispatches per
      frame 653 vs 384 (median), withheld pages 2592 vs 14, views kept 442 vs
      208 MB: the BVH data kept is computed from memory with no copy, and
      keeping it grows the BVH work. The real fix is the lists' missed
      memory (above), so that their writes go back as on the console.
- [ ] A pass dropped while its pipeline is made (cold cache, world entry)
      leaves its consumers running on what it did not write: the BVH bounds
      pass was dropped and the refit still ran on zero bounds. With in-place
      writes that garbage lands in title memory. Judge BVH runs on a warm
      cache only. (Not the zero bounds' cause: they stay with every
      pipeline waited for.)
- [x] Float atomic min/max stored a NaN operand (integer min/max on the
      bits); the hardware keeps the other operand. Fixed, with a GPU test.
      With the fix the crashing configuration reached the world once before
      the same overwrite: it was not the zero bounds' cause.
- [ ] The same dispatches read two diverging versions of their inputs: a
      header only in a host copy that GPU passes wrote (never copied back),
      and a large title buffer with data in title memory and zeros in its
      ordinary host copy (an in-place copy takes the pages in page tables;
      descriptor views get the zeros).
- [ ] Open: the refit's link store takes its index from a reference. Where
      that still held a parent's index the index would be negative and land
      in that view; in one run an overwritten object lay inside that narrow
      window, in others the nearest one did not. Zero bounds are not
      needed: builds with normal bounds match too. Some headers hold what
      looks like node data after their list, but the probe reads after
      scratch memory is reused: values read then are not evidence.
- [ ] Open, not verified: an indexed access to a root buffer multiplies index
      by stride in 32 bits (`emit/lower.rs`, `buffer`). If the hardware keeps
      the whole product, a negative index lands elsewhere on the console.
      Find that in AMD's ISA manual before changing it; the leaf pass uses
      byte offsets only, so it cannot be the whole cause.
- [ ] With writes let through, the title crashed on CPU objects the BVH
      programs (refit and leaf pass) had overwritten, near base + 4 GiB of a
      header buffer, in the title's own linear view of its physical pages.
      It no longer does (next item); how the kept-back writes led there is
      not traced. The title asks for that view with GPU write access, so
      leaving out those bits of its protection does not explain it.
- [x] Keeping a list's writes back while its in-place ones had landed left
      half of them in title memory. With in-place writes let through, nothing
      is kept back now. No run has crashed since; the runs compared with
      them under the old rule all did (few of each, on one GPU).
- [ ] One run since still logged a burst of far stores from the leaf pass,
      with nothing kept back and no crash: another source of bad BVH data.
      Name what wrote its inputs if it comes back (`VICTORY_PROBE_STORES`).
- [x] Page tables and root views could use two copies of the same page
      (a missed pages' copy across a 4 MiB window): views' copies come first
      now. Not shown to cause the bad BVH headers.
- [ ] A structure could still tear if lists that are withheld and lists that
      are not came to share its memory (normal setup; not seen).
- [x] Loads could miss what the program or other groups wrote: they go
      through the UAV where something may put them after a write
      (`emit/ordering.rs`), and loads past the caches (glc) make a compute
      program's UAVs globally coherent. Neither alone stopped the crash.
- [ ] What those leave out (marked `shortcut:`): a load before a store can
      alias it through another view; plain LDS polling orders nothing; an
      ordered pixel section makes all its program's loads UAV ones. Title
      memory's UAVs are not rasterizer-ordered in such programs either.
- [ ] Why UAV loads cost one large compute pass several times as much is not
      known. The comment on `buffer_gl0_inv` in `emit/lower.rs` says D3D12
      keeps UAVs coherent between waves by itself: not so, correct it.
- [ ] Tried, the crash stayed (one run): shader writes ordered before every
      direct dispatch (indirect ones not). Few builds of a frame may share
      scratch memory, and the pair looked at ran seconds apart.
- [ ] Ruled out: freed physical pages reused by our allocator (never); the
      title's page-mapping copies (flags 0, no skip ranges, none at the
      overwritten address; `VICTORY_PROBE_PAGE_MAPPINGS=1`); indirect
      dispatch counts, since the BVH passes are direct. (A dropped pass was
      ruled out too early: only the BVH builder's layout was compared, not
      its producers'.)
      `VICTORY_PROBE_WRITERS` names the programs that change a range.
