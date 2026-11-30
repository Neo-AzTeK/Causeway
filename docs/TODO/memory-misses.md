# memory-misses

rank: 23  
status: open

**Effect:** lists using the page table reach pages no copy holds, so none of
their writes go back.

**How sure:** measured; some missed pages are never committed.

## Next

- [ ] Most first-read misses were section views (physical pages) no copy
      held. Page tables can name every mapped section page at its place in a
      buffer over the whole section, as the console's page table does, but
      only with `VICTORY_PROBE_INPLACE_WRITES=1`: with writes there dropped,
      reads are real but stale and a copy program loops for seconds a frame.
- [ ] With writes let through, the title crashes on a CPU object the BVH
      programs overwrite; with those two skipped
      (`VICTORY_SKIP_PIPELINES`) it reaches the world and runs to the end.
      The writes land near base + 4 GiB of a header buffer, in the title's
      own linear view of its physical pages. Crash reports name the refit
      program or the leaf pass; a fix must explain both. The write trail
      keeps 64 KiB pages, not the store: next, log the store itself (its
      place in the program, its index or offset) when it lands in that view.
      The title asks for that view with GPU write access, so leaving out
      the GPU access bits of its protection does not explain the writes.
- [ ] The bad input: BVH builds whose leaf pass reads unpacked vertices
      nobody wrote (zero bounds). For the large meshes the writers did not
      translate (a select on a waterfall loop's SCC): fixed, those builds
      now get their vertices. Mid-size builds at world entry still read
      zeros; next: name their producer with `VICTORY_PROBE_WRITERS` on
      their vertex range (one of the untranslated compute programs with a
      12-byte-stride output is the lead), then rerun the crashing
      configuration (`VICTORY_PROBE_INPLACE_WRITES=1`), which still has the
      refit writing title memory. Count zero vertices in title memory and
      every copy: these vertices live in a host copy only.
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
- [ ] Tried, the crash stays (one run each): coherent buffers with fences
      where the code waits for its stores and after atomics that return a
      value (unmerged branch; a GPU test of the refit's pattern read nothing
      stale even without them); shader writes ordered before every direct
      dispatch (indirect ones not). Few builds of a frame may share scratch
      memory, and the pair looked at ran seconds apart.
- [ ] Ruled out: freed physical pages reused by our allocator (never); the
      title's page-mapping copies (flags 0, no skip ranges, none at the
      overwritten address; `VICTORY_PROBE_PAGE_MAPPINGS=1`); indirect
      dispatch counts, since the BVH passes are direct. (A dropped pass was
      ruled out too early: only the BVH builder's layout was compared, not
      its producers'.)
      `VICTORY_PROBE_WRITERS` names the programs that change a range.
