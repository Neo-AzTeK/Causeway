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
- [ ] With writes let through the title still crashes reading -1. Copying
      every title buffer before tables are written (on with that switch)
      does not change it. The byte probe shows what lands on the title's
      object: a reset record (indices -1, empty bounds) a program writes
      through the title's own GPU alias of that physical page. Like
      `inplace-float-overwrite`, but not its cause: that program runs no
      thread-count dispatch, and it bounds its lanes by a count it loads
      from memory. Next: where that count and its record addresses come
      from, and whether a pass that should fill the records is missing
      (untranslated programs).
