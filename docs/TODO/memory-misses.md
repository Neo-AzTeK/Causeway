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
      The refit program writes at a negative 32-bit offset from its header
      buffer, which wraps to base + 4 GiB (as on the console), into the
      title's own linear view of its physical pages. So its input data is
      wrong, not the addressing. Next: take the header's later fields and
      the node-index buffer for that dispatch (`VICTORY_PROBE_WINDOW`, or
      widen `VICTORY_PROBE_COUNT` past 16 bytes) and find which one goes
      negative.
- [ ] The same dispatch reads two diverging versions of its inputs: the
      header lives only in a host copy that GPU passes wrote (never copied
      back), while views into a large title buffer show data in title
      memory and zeros in its host copy. Find which side the page table
      gives the GPU for each, and why they differ. This is likely the bad
      input above.
- [ ] Ruled out: freed physical pages reused by our allocator (never), and
      the title's page-mapping copies (flags 0, no skip ranges, none at the
      overwritten address; `VICTORY_PROBE_PAGE_MAPPINGS=1`).
