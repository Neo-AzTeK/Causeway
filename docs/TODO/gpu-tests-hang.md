# gpu-tests-hang

rank: 13  
status: open

**Effect:** `victory-gpu` tests can hang or read zeros on a real GPU.

**How sure:** may be mostly fixed.

## Next

- [ ] The `victory-gpu` lib test binary aborts with a stack buffer overrun
      part way through on the GTX 1070, on main as well, with a different set
      of failing tests each time. Every other test binary passes. Find the
      first test that aborts (run them one at a time).
- [ ] Run the `victory-gpu` tests with the new shader changes.
- [ ] Under Wine (vkd3d-proton, radv), on `main` at 9accf0d too: the
      `victory-gpu` lib suite run in parallel loses the device ("The CS has
      been rejected", exit 9); run with `--test-threads=1` it ends, but 14
      `inplace::`, `memory::` and `watch::` tests fail (in-place views and
      guards; first: `a_buffer_in_a_view_is_used_in_place` reads 0).
