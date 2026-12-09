# title-hooks

Not a ranked problem: a task the owner asked for (2026-12-06). Bring in what
makes `iceboerg00/larp-amd` (GPL-3.0, a VIctory-derived layer for the same
title build) fast, without making the project title-specific: our detection
(`watch`, `shadow`, `inplace`, `um`, `vmm`) stays the path every title takes;
announcements from the title's own code only let it skip work.

## Why

larp prepares a frame in milliseconds where we take seconds, because the
title tells it what changed: ~80 hook sites at ~240 per-build addresses feed
its graphics heap, write-combined heap, stream pager, texture and copy-back
paths. Its generic fallback (write watch + 64 KiB guards + host copies) is
the same design as ours. See `larp-eval.md`.

## Shape

- **Title logic in `victory-game`, nothing title-specific anywhere else:**
  `crates/victory-game/src/hooks/` (one file per hooked area), keyed by
  `KnownBuild`. For the graphics heap: `heap.rs` is the table (per-build
  function offsets with their prologue bytes, the structure layouts, under
  names we chose, allowed by `docs/assets.md`); `heap_events.rs` is what each
  function means: `HeapEvents` (layout + image base + the per-event state:
  write-back marks, the transient pool's page marks, setters in flight) with
  one method per event over a `ReadMem` trait, returning the byte ranges the
  function wrote (`Vec<Range<usize>>`) or a note/guard that lives across the
  title's function (`KeepNote`, `Setting`). It does not depend on `victory-gpu`
  and its tests run on fake memory (a sparse byte map), no game files.
- **The app is glue:** `apps/victory/src/title_hooks.rs` verifies each site's
  bytes against the table, installs all or none through `victory-loader`
  detours (`hook_replace`); `title_hooks/heap.rs` holds the 17 detours, each
  calling the matching `HeapEvents` method around the title's function and
  handing the ranges to `victory_gpu::announce::written`, plus `Raw` (the
  `ReadMem` over the process's memory). No layouts, no title logic.
- **Generic interface in `victory-gpu`:** a small `announce` module that any
  title (or none) may call, by meaning, not by title function:
  - `written(range)`: these bytes changed (mark changed, no fault needed);
  - `final_until_freed(range)`: copy once, stop watching until freed/remapped;
  - `released(range)`: memory gone (as `title_memory_freed`);
  - `texture_ready(memory, levels)`: a texture's bytes are complete;
  - `will_read(range)`: the CPU is about to read GPU results (copy back now);
  - `announce_only_buffer_at(address)`: the registered title buffer holding
    that address (lowest-starting, largest: the rule of larp's `heap_buffer`)
    is the one the announcements feed; fed from its registration on, in
    announce-only mode behind `VICTORY_ANNOUNCE_ONLY=1`; every other buffer
    stays on detection. The address is the transient pool's first page, read by
    the glue once the title has made the pool. No reservation flags anywhere
    in `victory-gpu`.
  Each is a hint: with no hooks (another title, unknown build, switch off)
  the detection path does the same work, slower. A wrong or missed hint must
  degrade to detection, never to stale data where avoidable.
- **Switch:** `VICTORY_TITLE_HOOKS` (`switch::kept` style, `VICTORY_OFF=title_hooks`
  to compare on one build); hooks install only on a matching `KnownBuild`.

## Rules for the port

- No shared history with larp: rewrite as our own code, one step per
  commit; the commit message names the larp file and commit it follows
  (`larp-amd a02f916, crates/larp-gpu/src/heapfeed.rs`). Rename larp's
  title-function names to our own. No title shader names or hashes (rule #1).
- No new dependency (e.g. a detour crate) without the owner's yes: write the
  proposal (name, what it replaces, cost under `cargo xwin`, licence) here
  and stop that step.
- Each step: tests that need no game files; `CONTRIBUTING.md` checks on the
  Windows target (`cargo xwin clippy/test --target x86_64-pc-windows-msvc`);
  an A/B smoke run of the stable scene with the step on and off, numbers
  (preparing ms, copies, world reached) noted below. A step that does not
  help is kept off or dropped, and says so here.

## Steps

0. **Map.** From larp's `apps/larp/src/{hooks.rs,heap_events.rs}`,
   `larp-game/src/hooks.rs` and `larp-gpu/src/{heapfeed,wcheap,wcdemand,
   finals,streamed,pager,texevents,copyback}.rs`: a table here of each hook
   group → our `announce` call → which of our costs it removes (by our
   copystat names). Addresses stay out of this file.
1. **Generic finals, no hooks.** `final_until_freed` driven by what we already
   see (free/remap events, pages copied once and not written since): a range
   copied whole once is not guarded again until freed. Measured alone.
2. **`announce` module** in `victory-gpu` with tests (synthetic memory: an
   announced write is copied without a fault; a final range is not
   re-guarded; `released` drops it).
3. **Detour mechanism** in `victory-game` (or `victory-loader`): install a
   detour at a per-build offset, call ours, then the original. Port larp's,
   or propose a crate (above). Test on our own test binary
   (`victory-loader`'s `patches_own_test_binary` shows the pattern).
4. **Graphics heap writes** (larp `heapfeed`): hooks → `written`.
5. **Write-combined heap** (larp `wcheap`, `finals`): lock/unlock →
   `final_until_freed`; on-demand commit (`wcdemand`) only if measured.
6. **Textures** (larp `texevents`): `texture_ready`.
7. **Stream pager** (larp `pager`, `streamed`): only after 4-6 are measured;
   it replaces title code paths, the largest step.
8. **Copy-back** (larp `copyback`): `will_read`.
9. **Descriptor staging** (larp `descriptor/stage.rs`, generic): one host view
   per distinct record; its own step, may come earlier.

## Map (step 0)

Hook group (larp file) -> our `announce` call -> our cost it removes
(`copystat` names). Counts are approximate sites; no addresses here.

| Group (larp-amd a02f916) | Sites | `announce` call | Our cost removed |
|---|---|---|---|
| Graphics heap writes: cache writeback, frame-heap flip, transient pool retire/kick/release, materials, record pool, draw records, instance lists (`apps/larp/src/heap_events.rs`, `larp-gpu/heapfeed.rs`) | ~12 | `written` | `GuardFaults`, `ProtectCalls`/`ProtectUs`, `Watches`/`WatchUs`, `WholeBytes`: the changed bytes are known, nothing is guarded or walked |
| Write-combined heap lock/unlock (`apps/larp/src/hooks.rs` wcheap, `larp-gpu/wcheap.rs`, `finals.rs`) | ~6-8 | `written` on unlock, `final_until_freed`, `released` | `Refreshes`/`RefreshBytes` of buffers copied again each frame, guards on the heap |
| Write-combined heap on-demand commit (`wcdemand.rs`) | 3 | none (memory policy, not a hint); only if measured | worst-case commit up front, faults on freed pages |
| Texture complete / placed views (`larp-gpu/texevents.rs`) | ~5 | `texture_ready`, `written` | `TexWatched`, `TexHashed`, `TexChanged`: detile after a watched write or a hash |
| Stream pager and streamed chunks (`pager.rs`, `streamed.rs`, `finals.rs`) | ~8 | `final_until_freed` on placement, `released` on free | repeated copies of streamed chunks, window guards; replaces title paths (step 7) |
| Copy-back (`copyback.rs`) | ~7 | `will_read` | `BackDiffBytes`, `BackCompareUs`, `BackReadUs`, `BackWatchUs`: comparing every piece instead of reading what the GPU wrote |
| Descriptor staging (`descriptor/stage.rs`, generic, no hook) | - | none | heap sync (`HeapWalkUs`, `HeapRanges`) |

`finals.rs` is the shared mechanism for "final range" groups (streamed,
write-combined heap); heap events feed `heapfeed::written`; textures and
copy-back feed their own modules.

## Found

- Step 1 (generic finals, no hooks): dropped, no run made. From the last
  stable-scene log on the commit before this branch (copystat lines): a page taken and not written
  costs one atomic count check per frame, no fault, no protect, so not
  guarding it again saves nothing; on a page that is not final it would lose
  the only thing noticing the next write (and the header of `watch.rs` admits
  memory freed and reallocated under a tracker is not seen). The preparing
  time sits elsewhere: steps ~0.6-0.9 s, last batch ~0.4-0.7 s, heap texture
  uploads ~0.4-0.5 s, heaps synced ~0.13-0.16 s of ~1.7-2.4 s; copy-back
  title writes ~0.55 s; 1326 guard faults, 1385-1630 pages "not guarded"
  (plain memory, copied whole), 5800 watches. Finality only pays where the
  title announces it, so it comes with step 5.
- Step 2 (`announce`): done, `victory-gpu/src/announce.rs` + `watch.rs`
  (`Guards::finals`; a take copies final pages and does not guard them; a
  fault, `written`, `released`, a free or a remap ends finality). 4 new
  tests pass under Wine; clippy clean (default and `diagnostics`). The two
  `watch` tests failing under Wine (plain-memory guards) fail the same on
  the branch point. No A/B: nothing calls it yet. `texture_ready` = `written` +
  `texture::loaded`; `will_read` only records ranges (`take_will_read`),
  no copy-back consumer until step 8.
- Step 3 (detour mechanism): done, no dependency. larp's needs none either:
  its entry hook takes the per-build prologue bytes as data (verified before
  writing) and copies them into the thunk, so no instruction decoder is
  needed (its `iced-x86` is used elsewhere). `victory-loader/src/detour.rs`:
  `hook_entry`, `redirect_call`, `after_stub`, `Regs`; 3 tests on code pages
  of our own test binary pass under Wine (registers and flags kept, original
  runs after, wrong bytes refused, taken return). Not run on the title; the
  three `crash` tests failing under Wine fail the same before the change.
  Next: step 4 needs per-build offsets and prologues from the owner's
  analysis of the build (`victory-game/src/hooks/`), which cannot be taken
  from larp's addresses without checking them against the image.
- Step 4 (graphics heap writes), first hook only (the cache flush of a heap
  range -> `announce::written`; the other heap-event hooks need the title's
  structure layouts and were not ported): installed 1 of 1 (prologue
  matched), draws fine (intro and loading frames fine). Stable scene,
  median of the world lines, one run each: hook on 0.3 fps, preparing
  1977 ms, copying back 1215 ms; off (`VICTORY_OFF=title_hooks`) 0.4 fps,
  preparing 1200 ms, copying back 559 ms. Run-to-run noise is large (the
  earlier baseline ran 1.6-2.4 s), but the direction is wrong, and the cause
  is plausible: the flushed ranges are whole heap spans, so `written` marks
  pages changed that no title write touched. Kept off unless
  `VICTORY_TITLE_HOOKS=1`. Step 5 not started (the rule: stop when a step
  makes things worse). A narrower hook (the title's own dirty ranges, not
  flushes) or a second run would be the next measure.
- Full `victory-gpu` lib tests under Wine: 33 fail before and after (the same
  33); 384 pass before, 388 after (the 4 announce tests).
- Owner decision 2026-12-06: port larp's whole heap-event group and give the
  graphics heap an announce-only mode. Done so far: `detour::hook_replace`
  (replacement detour, RIP-relative prologues, trampoline; `Site` has
  `rip_relative`) and `announce::announce_only(range)` / `detection(range)`
  (victory-gpu: never guarded, never scanned, copies exactly the announced
  bytes; an unannounced change, a load or a remap copies the page whole; a
  free or a remap ends the mode). Both tested on synthetic memory/code; the
  victory-gpu Wine failures are the same 33 as before. Not done: the 17
  title hooks (~1400 lines in larp's `heap_events.rs` reading the title's
  frame-heap, transient-page, material and draw-record structures, plus the
  `HeapEvents` table in `larp-game/src/hooks.rs`), the heap's extent
  (larp's feed takes it from its title-buffer setup, not from the hooks),
  and the A/B. Plan for whoever continues: (1) port the table and handlers
  into `victory-game/src/hooks/heap.rs` and `apps/victory/src/title_hooks.rs`
  as `hook_replace` detours, all or none; (2) with detection still on,
  count heap pages marked by a fault that no announcement covered since
  their last take (the coverage check; near zero outside the card-only
  ranges, else stop and report which group misses); (3) then switch the heap
  to announce-only and A/B twice each side, with a pixel diff of a late
  world frame. Announcements in announce-only mode should use a lock of
  their own, not the guard lock, which showed ~400 ms unattributed in the
  step 4 on-run.

- Heap-event port (2026-12-06, branch `title-hooks`), steps 1-3 of the plan
  done, step 4 (announce-only, A/B) NOT done: stopped at the coverage check.
  - Commits: the 17 hooks (`hooks/heap.rs` table and layouts,
    `apps/victory/src/title_hooks/heap.rs` handlers, from larp-amd a02f916
    `apps/larp/src/heap_events.rs`); announce-only announcements under their
    own lock (`watch::ONLY`) with the coverage check (one commit, the hunks
    in `watch.rs` interleave); XMem reservations recorded wherever the title
    places them. Install is all or none (verified on the stable build: 17 of
    17 hooked), opt-in by `VICTORY_TITLE_HOOKS=1`.
  - Heap extent: larp takes it from the XMem reservations with flags 0x27
    (`regions::with_flags`), not from the hooks. Ours: `XMemVirtualAlloc`
    calls `announce::reserved(range, flags)`; `announce::claim(flags, ..)`
    applies to those ranges (`Coverage` now, `AnnounceOnly` for step 4).
  - Not ported on purpose: `without_unheld` (a view-finish list rewrite, a
    hang workaround, not an announcement), `reflex::frame_built()` in the
    flip hook, the diagnostics-only `hit_record` hook.
  - Coverage run (diagnostics build, detection on, stable scene, 300 s, world
    reached, no crash/hang; 0.3 fps, preparing 2066 ms, copying back 893 ms,
    median of 17 lines): 900 frames in all, 3146 heap pages marked by a
    fault, 1132 fully announced, 2014 not announced at the take, 1376 still
    unannounced at the frame's end (44% of the faulted pages, ~1.5 pages =
    ~96 KiB per frame). 0 pages taken unguarded, 0 faults in card-only
    ranges. The misses: "other" (heap pages in no named region) 1339 of the
    1376, ~85 MB; the frame heaps' buffers ~35 pages (frame heap 1 buffers
    0/1 most). The transient pool and the write-back pool: 0 missed.
    Announce-only would leave those pages stale, so the heap stays on
    detection. Next: name the "other" pages (which reservation, which
    offsets) and find the title writer (`VICTORY_WRITER`), then hook or
    exempt it; only then step 4.
  - Wine tests: victory 22, victory-game 21 pass; victory-gpu announce+watch
    27 pass, the same 2 plain-memory failures as the baseline.

- Naming the "other" pages (2026-12-07), done.
  - larp's fed range is not the XMem reservations: it is one title buffer,
    `shadow.rs` `heap_buffer` (the lowest-starting, largest registered title
    buffer in the graphics heap; `Plan::Fed` -> `fed_for`, `heapfeed.rs:428`
    `holds`); title buffers outside it fall back to ordinary write-watched
    host copies (`mirrored`, with `heapfeed::beside` logging them). Its
    announcements are never expected to cover the rest of the reservations.
  - Diagnostics added: the coverage check logs every 300 frames the top 8
    ranges of missed unnamed pages (reservation, length, offsets, pages),
    the heap's own title buffer (same rule as larp's) and the missed pages
    inside and outside it; `VICTORY_WRITER_RANGE=<start>,<len>` (hex,
    `docs/debugging.md`) watches an address range like a buffer, and the
    writer's stack now also lists executable return addresses in other
    allocations when the writing code is a library routine (`allocation+off`).
  - Evidence (stable scene, hooks on, detection on, world reached, smoke with
    `WINEPREFIX=$PWD/wineprefix`; the earlier "never reached the world" runs
    lacked that prefix, so the builtin d3d12 refused the device: not swap, not
    the hooks). The heap buffer is `0xb10000+0xae00000` (the last three of
    the five reservations, `0xb10000..0xb910000`). Of the pages missed at the
    frame's end, 1260 lie outside it and 51 inside (cumulative at the last
    300-frame line); of those in no named region 1260 outside and 9
    inside. So the 1339 "other" pages are almost all in the two reservations
    below the buffer (`0x10000..0xa10000`, `0xa10000..0xb10000`), which a
    feed of the heap buffer never covers. Top ranges: reservation `0xa10000`
    (1 MiB), offsets `0x10000..0x70000`: 817 of 1496 pages over 900 frames
    (about 6 pages, one page per frame); reservation `0x10000` (10 MiB),
    spread over the first 4 MiB: ~640.
  - Writer of the top range (`VICTORY_WRITER_RANGE=a20000,60000`, one
    instruction in 2700 faults, offsets `+0xde00..+0x56000`): a fill routine
    of a library allocation (code `+0x17209`, zero value, destination in rcx,
    a size that counts down by 0x20 per 0x200 step), called from our
    executable's image at `+0x6f13bf`, itself from the title image
    (preferred base 0x140000000) at RVAs `0x4fd2bdd`, `0x123bcb`,
    `0x4fd2a3f`, `0x4e315bb`, `0x4d5a1c`, `0x12224f`, `0x4fd1c3e`. These
    RVAs are for this build only.
  - Proposal: do not hook that writer. The range is outside the heap's own
    title buffer, so announce-only (which in larp covers only that buffer)
    must claim the buffer, not the reservations: change `announce::claim`
    to take the registered heap title buffer (lowest-starting, largest in the
    heap, as `heap_buffer` in larp) and leave the rest of the reservations on
    detection. Then the coverage check's own number is the 51 pages inside
    (frame heap 1/2/3/5 buffers ~42, 9 unnamed): the next thing to name.
    Not implemented: `claim` applies at reservation time, before the buffer
    is registered, so it needs the registration hook (`shadow::register`) to
    decide; the owner's call with the A/B.

- Refactor and buffer feed (2026-12-07, branch `title-hooks`).
  - Commits: the heap events moved into `victory-game/src/hooks/heap_events.rs`
    (21 tests on fake memory, one or more per event kind: flush, flip, the
    three enqueues, discard, both kicks, phase end, material create/set/copy/
    slots, bind (incl. the wait for a setter), record, draw record, view
    lists); the app's `heap.rs` shrank to detours + `Raw`. Then announce by
    buffer: `announce::claim/reserved/reservations` and the reservation list
    are gone (XMem tells `announce::reservation_made`, diagnostics only, for
    the writer watch); `announce_only_buffer_at(address)` + `shadow::register`
    decide the buffer; the coverage check uses it. Wine: victory-game 42 and
    victory 15 pass; victory-gpu lib 392 pass, 32 fail (the baseline set:
    plain-memory watch tests; was 33).
  - Behaviour run (diag build, hooks on, detection on, stable scene, world
    reached, no hang/crash, `RX 6800S`): 17 of 17 hooked; `fed buffer
    0xb10000..0xb910000` (the same heap buffer as before, found by the pool
    address, no reservations). World lines: 0.3 fps, preparing 1351-1880 ms,
    copying back 531-1038 ms over three runs (noise as ever).
  - The earlier "inside misses 51" was a count over 900 frames of which almost
    none were world frames (that run reached the world at its very end). In
    world frames the misses inside the buffer are about 22-29 pages per frame
    of ~380 faulted (~6%): transient pool 0 (all announced), frame heap 1
    (the bottom-up write-back heap): 10-15 pages per frame, a third to a half
    of each page (~330-730 KiB), nearly all in the top tenth of each of its
    buffers (1040 of 1400 over 450 frames), heaps 2 and 3: ~1 each per frame
    at the start and the end of the buffer, heap 5 (instance lists): 1 per
    frame at the top tenth (62 KiB), the write-back pool region ~0.3 per
    frame, and ~7 per frame in no named region (~350 KiB). The previous
    commit gave the same per-frame picture in its last world frames, so the
    refactor changes nothing.
  - What larp does with frame heaps (`heap_events.rs` flip, `heapfeed`
    `cards_own`): the flip tells only the bottom-up range of heaps 1-3 (from
    the job's mark or the base to the bottom cursor, as ours); heap 4 only is
    `cards_own` (card-only, never a copy's destination, as our `card_only`);
    heap 5 is fed by the view-lists hook. So larp does not announce the top
    of heap 1 either; its own check (`LARP_HEAP_CHECK=1`, a model of every
    queued byte compared at each flip) is what would show it. Tried: also
    announcing `[base + top cursor, base + size)` at the flip (the state's
    high dword, taken as an offset from the base) for heaps 1-3 and 5: no
    change in the misses (10-15 per frame for heap 1), so either the cursor
    means something else or an unhooked writer lives there; reverted.
  - Announce-only on that buffer (`VICTORY_ANNOUNCE_ONLY=1`, one run, pages
    missed stay stale so not a result): world reached, no hang, 0.4 fps,
    preparing 1407 ms, copying back 659 ms (same build, detection on: 0.3
    fps, 1351 ms, 1038 ms). No A/B twice and no pixel diff: the inside misses
    are neither closed nor card-only, so by the plan this stops here.
  - Next: find the writer of the top tenth of frame heap 1's buffers
    (`VICTORY_WRITER_RANGE` on one buffer's top, a world frame) and what the
    ~7 unnamed pages per frame are (`log_other` by offset in the buffer); then
    hook it or exempt it, then the A/B.
  - Diagnostics added: every 100 frames the coverage check logs the missed
    pages by named region and tenth of its length.

## Native measure (2026-12-09, GTX 1070, release, rays off, 240 s)

The port is ours since 2026-12-09. Merged onto main (`claude/title-hooks`);
the hooks place and run natively (a release build needs
`--features scripted-keys` for smoke to pass the menus; without it every
run waits at the title's selector, hooks or not).

| run | frame | preparing | GPU | copy-back (ms, median of the last 8 lines) |
|---|---|---|---|---|
| hooks off (`n-hooks-off`) | 500 | 129 | 298 | 44.0 |
| `VICTORY_TITLE_HOOKS=1 VICTORY_ANNOUNCE_ONLY=1` | 533 | 129 | 337 | 45.6 |
| `VICTORY_TITLE_HOOKS=1` | 503 | 127 | 302 | 43.7 |

No gain here: refresh copies are 32-38 ms of the 129 ms preparing, and
announce-only only trims them (~32 against ~36). What the rest of
preparing is on this card decides the next port step.
