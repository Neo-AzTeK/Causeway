# memory-misses

rank: 23  
status: open

**Effect:** lists using the page table reach pages no copy holds, so none of
their writes go back.

**How sure:** measured; some missed pages are never committed.

## Next

- [ ] In-place views are read-only in page tables, since writing them broke
      the title. Next: memory the GPU may reach gets a copy or view before any
      list runs, so first reads are not zeros; then let in-place writes
      through.
