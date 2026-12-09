# Tests that fail from shared state

Not a ranked problem.

Fixed (2026-12-05): every test whose lists a submission runs, and every test
that lets a copy go and unmaps its view beside them — the `bindless::tests::`
heap and placed-texture tests included — holds
`crate::memory::tests::tables()` for its whole body (the
`heap_textures_are_current_with_*` wrappers call the locked tests and stay
lock-free, or the mutex would meet itself): a submission rewrites page tables
that name every copy there is, makes raised textures resident, clears the
views' written-pages bitmap and retries held pool releases, so a test
expecting any of that state to be its own needs the others' lists to run
before or after it, never beside it. The `trail::tests::` note tests read
their pages from `crate::watch::tests::pool` (a fresh allocation this test
alone owns, the maps' stale records for its pages dropped first) and keep
asking `note` while another test holds its maps; `shadow::tests::marked_pages_go_back`
reads only its own bits of the bitmap's dwords (another test's copy has marks
in the same dword). `inplace::tests::a_pool_is_used_in_place_and_released_after`
asks for its held release again after each settle, up to 500 times: the
driver may hand a released heap's pages to Windows only at its next quiet
point, and the one retry it had failed about one run in 125.
`shadow::tests::refused_view_copy_heaps_and_placements_fall_back_to_buffers`
holds `tables()` as well as `PLACING`: a submission elsewhere cools freed
blocks into `free` and copies every registered buffer, and either would hand
the copies it names a block where the test needs a refusal (once in 1000
runs). Proven by suite runs: 1000+ green with the old rates at one run in 8
(`trail::tests::`), 5 (`shadow::` marked, the in-place unmap pair), 20
(`resource::` residency) and 150 (the `shader_writes_in_video_memory_` pair,
which the bindless tests' submissions alone also break: 28 of 200 runs
beside them without the lock), and a 250-run proof after the bindless locks
went back in (`xtask alone`, nothing cut short): no hang, no regression; the
handful of other runs failed around the owner's concurrent victory-shader
edit and beside its builds on the GPU.

Fixed (2026-12-05, second round): the guard-open flake
(`bindless::tests::heap_views_follow_writes_through_another_mapping`, about
one suite run in 190) and with it the write-watch phantoms. Caught live with
a protection log of every `open()`/`set_protection()` call (thread, caller,
fault stack) and a log of every pool-reservation free: a test that frees a
watched pool through `crate::watch::tests::free` left the pages in
`Guards::protected` (and in `holders`, and its aliases), because the helper
freed without `title_memory_freed` — and even `release`'s call of it only
cleared pages disk loads left without bytes, not pages takes had guarded.
`protect` skips pages it finds in `protected`, on the strength that their
READONLY is real; after the reservation's death the entry is stale, so the
next allocation at those addresses — the fault backtrace shows
`host::batch::a_copy_is_refreshed_once_per_submission_by_the_pages_written`'s
own pool first, faulting on its own normal guards, then a twin section of the
bindless test mapped over the freed range — is never guarded for real. The
title's write through the other view then lands without faulting or a mark,
the refresh copies nothing, and the shader reads the round before's bytes
(left 1016 against 5016); a stale `holders` entry the same way collects the
next tenant's writes as marks (the part no test wrote shows changed in
`watch::tests::takes_copy_only_the_parts_written`). Fixed by
`title_memory_freed` clearing every guard record of the freed allocation —
`protected`, `whole`, `holders`, `alias_of` both ways, as
`title_memory_remapped` does — and by `crate::watch::tests::free` calling it
before `VirtualFree`. This closes the same latent bug in production: the
title's `XMemFreeDefault` path left take-guarded pages recorded too. Proven
by 500 suite runs with the old flake's tripwires still in: no guard open, no
phantom part, against the one-in-190 and one-in-300 old rates.

Still open:

- [ ] The stale-output family, about three suite runs in 500: at round 0
      `bindless::tests::heap_views_*` and the placed-texture wrappers fail
      "a refresh would copy over the output" two to four at a once (and
      `draw::tests::root_views_reach_their_copy_and_read_zeros_past_it`
      reads zeros beside them): the output pool page is still marked changed
      after the submission's refresh, as if the take never took it. The
      protection log proves no `open()` or other protection change touched
      the page — the mark was simply never taken. `protect` leaves pages
      inside a live `Writing`'s `busy` range changed on purpose (a kernel
      or GPU write is under way there); the prime suspect is
      `watch::tests::ranges_past_the_address_space_end_do_not_overflow`,
      whose saturated `writing` range may blanket every page above its `at`,
      skipping other tests' guards while it lives. Its comment "up there no
      test has guarded blocks" only holds for pages above `at`. Next: hammer
      that one test beside the bindless ones, then bound the busy range (or
      the test's `at`) to what it means to cover.
- [ ] A rare stall in `Host::complete`'s drop of
      `(uploads, lists, held, marks)` — releasing the submission's command
      lists and mark readbacks — that blocks every test queued behind it on
      `tables()` past libtest's 60-second line. Never once in 1250+ queued
      runs that nothing cut short; every occurrence — including one this
      round — was beside the owner's concurrent cargo builds or a test
      process left wedged on the GPU by a killed run (a `timeout` on
      `cargo xtask alone` frees the queue while its test binary lives on;
      the next run shares the GPU with a process mid-stall). With the device
      wedged any D3D call blocks; the drop is merely the first after
      `log_messages`. Closed as environment-caused unless it shows up in a
      clean window; hammers that must be cut short have to kill the test
      binary, not just the wrapper.
- [ ] Session state: the second round's diagnostics (protection and free
      logs, the fault handler's backtrace, the assert dumps) are stripped;
      the fixes they proved are committed alongside this file. The hammer
      logs that name the culprits stay in /tmp/vibeflake/ (go4_203 has the
      full fault backtrace of the guard-open mechanism; fx1_313 has the
      stale-output dump) and the session's notes in its scratchpad. To
      diagnose the stale-output family further, rebuild the dumps: a log of
      every `open()` and `set_protection()` call with thread, caller and
      fault stack, a log of every pool-reservation free, and the `Guards::busy`
      ranges printed at the failing assert.

Seen once (2026-12-09): `watch::tests::a_tracker_dropped_under_the_guard_lock_is_let_go_after`
failed (assert at `watch.rs` in the test) in a full `-p victory-gpu --lib`
run and passed three runs alone. Not yet looked at: next time it fails,
note what ran beside it.
