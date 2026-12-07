# title-read-minus-one

rank: 18  
status: open

**Effect:** the title reads a pointer of all ones from a loaded resource and
stops.

**How sure:** seven holes fixed; what is left is problem 20.

## 2026-12-07

- [ ] Again in streaks: on `claude/overlap` (ASYNC, OVERLAP, DRED off)
      about a dozen runs in a row clean (overlap-run1..inplace-run4,
      wfirst-run1), then 6 of the next 11 stopped: 3 reading through a
      non-canonical pointer (reported as -1), one breakpoint, one read of
      memory never committed; stacks-bind-1 on the very code of clean
      inplace-run1/2, from the same cache. Not the video-memory budget
      (same in clean and stopped runs), not the written list (every run
      since inplace-run2 started from the same one), not a commit leak
      (~4.8 GB outside processes, machine up 5 days).
- [ ] merge-1 (+0x4f9691f): the title builds a pointer as
      `table[i] + offset` from a packed word of a loaded object (type in
      the low 2 bits, table index, 12 bits of offset) and reads through
      it: the table entry held 0x4409_8000_0000_0xxx (a float, 550.0, in
      the high half). The object's page (0x65c970000) is a resource the
      title moved: its physical page shown at 0x8c1a80000 (in place,
      released), then 0x9b7020000, then mapped there 7 s before, still
      owing a disk load's bytes, then written whole by DirectStorage (a
      new load into the physical page; filled first, as it should). The
      table (0x65c91e700, kept on the caller's stack) was not in the
      report: the crash report now follows stack words too and saves
      their pages (`crash::stack_pointers`). Next stop: read that page's
      history.
