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
      The refit program writes at a negative 32-bit offset from a header
      buffer, which wraps to base + 4 GiB (as on the console) into the
      title's own linear view of its physical pages: its input is wrong,
      not the addressing.
- [ ] The bad input: the largest BVH builds have headers whose scene
      bounds are all zero (small builds have real ones). Their bounds pass
      (a direct dispatch) folds a wave reduction with float atomic min/max
      into a bounds record (its first root view, not the header), which
      stays exactly zero: every position it read was zero, from a copy, not
      a miss. Its geometry records point at vertex and index buffers in a
      title buffer used in place. Next: for one zero-bounds build, read those
      vertex bytes as title memory and as each copy holding them (a probe
      that follows the geometry records), to see which copy serves zeros.
- [ ] A pass dropped while its pipeline is made (cold cache, world entry)
      leaves its consumers running on what it did not write: the BVH bounds
      pass was dropped and the refit still ran on zero bounds. With in-place
      writes that garbage lands in title memory. Judge BVH runs on a warm
      cache only; consider waiting for (not dropping) a pipeline whose
      program writes title memory that later passes read.
- [x] Float atomic min/max stored a NaN operand (integer min/max on the
      bits); the hardware keeps the other operand. Fixed, with a GPU test.
      With the fix the crashing configuration reached the world once before
      the same overwrite: it was not the zero bounds' cause.
- [ ] The same dispatches read two diverging versions of their inputs: a
      header only in a host copy that GPU passes wrote (never copied back),
      and a large title buffer with data in title memory and zeros in its
      ordinary host copy (an in-place copy takes the pages in page tables;
      descriptor views get the zeros).
- [ ] Ruled out: freed physical pages reused by our allocator (never); the
      title's page-mapping copies (flags 0, no skip ranges, none at the
      overwritten address; `VICTORY_PROBE_PAGE_MAPPINGS=1`); a dropped
      (untranslated) pass, since none of the untranslated compute programs has
      the BVH builder's layout; indirect dispatch counts, since the BVH
      passes are direct.
