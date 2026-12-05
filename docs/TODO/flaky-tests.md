# Tests that fail from shared state

Not a ranked problem.

Fixed (2026-12-05): every test whose lists a submission runs, and every test
that lets a copy go and unmaps its view beside them — the `bindless::tests::`
heap and placed-texture tests included — holds
`crate::memory::tests::tables()` for its whole body (the
`heap_textures_are_current_with_*` wrappers call the locked tests and stay
unlock-free, or the mutex would meet itself): a submission rewrites
page tables that name every copy there is, makes raised textures resident,
clears the views' written-pages bitmap and retries held pool releases, so a
test expecting any of that state to be its own needs the others' lists to run
before or after it, never beside it. The `trail::tests::` note tests read
their pages from `crate::watch::tests::pool` (a fresh allocation this test
alone owns, the maps' stale records for its pages dropped first) and keep
asking `note` while another test holds its maps; `shadow::tests::marked_pages_go_back`
reads only its own bits of the bitmap's dwords (another test's copy has marks
in the same dword). `inplace::tests::a_pool_is_used_in_place_and_released_after`
asks for its held release again after each settle, up to 500 times: the
driver may hand a released heap's pages to Windows only at its next quiet
point, and the one retry it had failed about one run in 125. Proven by
suite runs: 1000+ green with the old rates at one run in 8 (`trail::tests::`),
5 (`shadow::` marked, the in-place unmap pair), 20 (`resource::` residency)
and 150 (the `shader_writes_in_video_memory_` pair, which the bindless
tests' submissions alone also break: 28 of 200 runs beside them without
the lock), and a further 250-run proof after the bindless locks were put
back (proof3, `xtask alone`, nothing cut short: 244 green, no hang, no
regression of the items above; the other six runs failed around the owner's
concurrent victory-shader edit — five on its broken intermediate state, one
beside its build on the GPU — and the heap_views_follow flake below fired
once).

Still open, each rarer than one suite run in 150:

- [ ] `bindless::tests::heap_views_follow_writes_through_another_mapping`,
      about one suite run in 190, never alone (400 runs): at round 1 the twin
      views' first page is READWRITE where the guards should hold it, so the
      title's write through the other view lands unseen and the shader reads
      the round before's bytes. The page is armed by the take of the round
      before's refresh; only `crate::watch`'s `changed` paths open it, and
      which one runs between the submission and the write is not found.
- [ ] A rare stall in `Host::complete`'s drop of
      `(uploads, lists, held, marks)` — releasing the submission's command
      lists and mark readbacks — that blocks every test queued behind it on
      `tables()` past libtest's 60-second line. It is *not* caused by the
      bindless lock (it stayed at one run in 8 to 50 with the lock removed),
      and every epidemic of it traced to wedged test binaries left on the
      GPU by force-killed runs: a `timeout` on `cargo xtask alone` kills the
      wrapper and frees the queue while its test binary lives on, so the
      next run shares the GPU with a process mid-stall — 0 hangs in 1250+
      queued runs that nothing cut short, one in 8 once orphans piled up.
      What that drop waits for, when it does stall, is still not found; a
      run beside wedged orphans also once failed
      `host::batch::a_copy_is_refreshed_once_per_submission_by_the_pages_written`
      (once in 430 runs, host.rs:5301, with the tables lock's timing) —
      both are put down to the sharing until either shows up in a clean
      window.
- [ ] Write-watch phantoms, about one suite run in 300: a part no test wrote
      shows changed (`watch::tests::takes_copy_only_the_parts_written`, once)
      and a test's own output buffer turns stale right after its submission
      (`bindless::tests::heap_views_*`, three at once, once). Something
      outside the tests writes watched pool pages; production would copy the
      page whole and never notice.
- [ ] `shadow::tests::refused_view_copy_heaps_and_placements_fall_back_to_buffers`,
      once in 1000 runs: the exact copy came back not a buffer of its own
      (own false, or a block where none may be). Not looked into.
