# gpu-tests-hang

rank: 13  
status: open

**Effect:** `victory-gpu` tests can hang or read zeros on a real GPU.

**How sure:** may be mostly fixed.

## Next

- [ ] Run the `victory-gpu` tests with the new shader changes.
- [ ] Under Wine (vkd3d-proton, radv), on `main` at 9accf0d too: the
      `victory-gpu` lib suite run in parallel loses the device ("The CS has
      been rejected", exit 9); run with `--test-threads=1` it ends, but 14
      `inplace::`, `memory::` and `watch::` tests fail (in-place views and
      guards; first: `a_buffer_in_a_view_is_used_in_place` reads 0).
