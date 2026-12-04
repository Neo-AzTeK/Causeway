# trail-test-pollution

status: open

**Effect:** one of the `trail::tests::a_note_tells_*` tests fails
intermittently in the parallel `victory-gpu` suite (about 1 run in 4 here);
it passes alone and with `--test-threads 1`.

**How sure:** proven by a caught failure and by reproduction before the
recent descriptor work (see below).

## Evidence (2026-12-04)

- Caught: `a_note_tells_the_steps_and_where_memory_and_load_differ` failed
  at `assert!(note((page + PAGE)).is_none())`; its vec (`base
  0x25a06ce8e20`, second page `0x25a06d00000`) carried the note
  `test: empty bounds +0x108..+0x118` — a write only the sibling test
  `a_write_of_empty_bounds_is_noted` makes, on a page of its own.
- Mechanism: the trail tests round their heap vecs' unaligned bases up
  (`next_multiple_of(PAGE)`) to pages they do not solely own, and the
  global registries `note` reads (`trail::wrote`'s map, and the duplicate
  write `watch::shown_elsewhere` aliases carry) are keyed by those page
  numbers; when the allocator puts another test's vec so that a rounded
  page or an alias target falls inside it, one test's write shows in the
  other's note.
- Not new: at `37dd44fe` (before the descriptor-slots work)
  `a_note_tells_the_last_writes_of_any_page` failed 2 of 8 runs; with the
  descriptor-slots changes the same family fails at the same rate, and
  the two trail tests pass alone (`-- trail::`), together with the new
  tests (`-- an_uncapped trail::`), and single-threaded (494 passed).

## Next

- [ ] Give the trail tests memory they own at page granularity (a
      page-aligned reservation instead of rounding a heap vec), or make
      their `is_none` assertions read only what the test itself stepped
      (`loaded`, not `note`), so another test's writes on a shared page
      number cannot fail them.
