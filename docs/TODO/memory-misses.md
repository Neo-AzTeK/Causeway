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
      (a direct dispatch that folds a wave reduction into the header with
      float atomic min/max) runs, yet the header stays zero; its scratch
      holds NaN. Our float atomic min/max is integer min/max on the bits, so
      a NaN value wins where the hardware keeps the other operand. Next: a
      GPU test of that reduction and of `global_atomic_fmin/fmax` with NaN
      and mixed signs against hardware semantics; then why the header stays
      zero (atomics landing on another copy, or the build pass overwriting
      bounds from position views that read zero).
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
