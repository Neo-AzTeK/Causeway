# Memory moves: cutting preparing and copy-back

Goal: preparing + copy-back (about 1,180 ms a world frame on main 43d4751,
Series X, run smoke-x4; 311 ms before the 2026-11-29 merges, smoke-cutsA4)
under 33 ms, and frame time toward the GPU's own (~855 ms; ~520 before) until GPU work
takes over. Builds on `docs/memory-design.md` (steps) and
`docs/frame-cost.md` (hypotheses); results go there, state in
`docs/problems.md`.

Each phase: behind a switch (`switch::kept`, `VICTORY_OFF=<name>`), unit
tests on `watch::tests::pool` memory, 2 runs of the stable scene judged by
frame medians first, committed once verified.

Facts from the code that shape it:

- Host copies already live in system memory (`Shadow::data`): a lazy
  copy-back needs no GPU readback.
- No-access guards filled on fault already exist for lazy disk loads
  (`watch::fill`, `read_lazy`).
- Heap slots are keyed by view id (generation << 32 | index), not by what
  the view describes; ~20k made a frame are likely new but equal views (H5.1).
- `list.rs` `reset` assumes every submission has run: the main cost of
  asynchronous submission.

## Phase 0: counts (diagnostics only)

1. `BackRead`: guard a sample (1 in 16) of copied-back pages against reads;
   faults per frame (H0.3).
2. `SlotsEqual`: slots `sync` remakes whose new view equals the old one by
   description (H5.1/H3.2).
3. Title waits per frame (`fence::completed`, `set_event_on_completion`,
   present) against submissions: what merging could combine.
4. Heaps step split: walking slots vs adding ranges.
5. `ChangedBytes`: bytes that differ in `put_changed` against bytes copied
   (H1.1).

## Phase 1: lazy copy-back

`shadow.rs` (`copy_back_marked`, `copy_back_or_not`), `watch.rs` (handler,
`fill_from`), `host.rs` (copy-back block). At copy-back each marked page goes
no-access and is recorded as owed (page → copy, saved before-bytes); the
fault handler's new fill runs today's compare and merge for that page.
Our own reads settle owed pages first (as `read_lazy`); system-call writes,
remaps, frees and a second marking settle them too. Pages nobody reads are
never written back and stop coming back as CPU writes (H1.2).
Check mode `VICTORY_LAZY_CHECK=1`. Target: copy-back 49 → under 5 ms.

## Phase 2: slots keyed by what the view describes

`descriptor/host.rs` (`sync`, `made.keys`, `make_slot`), `descriptor.rs`.
A hash of each view's description (made with the view) next to its key;
an equal new view keeps its host slot, no `for_view`. The description holds
the copy it resolves to, so remaps and let-go still remake.
Target: heap sync 54 → 5–15 ms.

## Phase 3: asynchronous submission with merging

`host.rs` (`execute` split into prepare, run, complete; a submit thread),
`queue.rs`, `fence.rs`, `list.rs` (`reset` takes a fresh host list while the
old one is queued). One thread prepares all that is queued at once; a
completion stage does copy-back, `after`/`read_back`, bottom-of-pipe writes,
then title fence signals, in order. Our own submissions go through the same
queue. Risk: prepare reads title memory later than the console GPU would;
A/B by dumps with `VICTORY_OFF=async`. Target: frame toward max(CPU, GPU).

## Phase 4: fewer flushed bytes

`watch.rs`, `shadow.rs` (`update_many`), `inplace.rs`/`xmem.rs`.
`GetWriteWatch` for the runtime's write-watched pools instead of guard
faults (4 KiB where count 5 shows inflation); in-place sections for
CPU-written memory only. Target: flushes 90 → 10–15 ms.

## Phase 5: textures off the submission path

`texture.rs` (`upload_changed`), `bindless.rs` (`uploads`): staging writes
on a copy queue the main queue waits on in the GPU, detiling by compute.
Target: uploads 22 → 1–3 ms on the path.

## Estimates

| after | preparing + copy-back | frame |
|-------|-----------------------|-------|
| 2026-11-28 (smoke-cutsA4) | ~311 ms | ~833 ms |
| 2026-11-29, after the merges (smoke-x4) | ~1,180 ms | ~2,175 ms |
| 1 | ~250 | ~780 |
| 2 | ~200 | ~740 |
| 3 | behind the GPU | ~540–600 |
| 4 | ~30–60 | ~530–560 |
| 5 | ~10–40 | ~520–550 |

## Results

- Phase 1 built (`VICTORY_LAZY_BACK`, off by default): marked pages left
  owing the copy's bytes as lazy-load pages (`watch::title_memory_owed`,
  source `shadow::Owed`); `probe` mode is phase 0 count 1 (copy-back line:
  owed, filled). Unit tests pass; not yet run on the title.
- Phase 2 premise was wrong: views are deduplicated (`descriptor::Views`),
  so an equal view keeps its key and is never made again; the ~20k slots a
  frame really change. From smoke-cutsA4's parts line, placed-buffer slots
  (~5.8k a frame) cost make 15-46 ms and bindless 18-36 ms, the bindless
  part mostly a second `for_view` of the same view. Built: one lookup per
  slot made (`descriptor::host::Found`, `VICTORY_OFF=found`). Not yet run.
- Phase 3 built without merging (`VICTORY_ASYNC=1`, off by default): the
  title's submissions return once queued; the completer thread waits for
  the host fence, then copy-back, `after`/`read_back`, bottom-of-pipe writes
  and the title's queue fence signals held meanwhile (`Host::defer_signal`).
  Still one submission at a time: the next prepares only after the last is
  complete (`Host::settle`, also on list reset/release, present, page
  remaps), so preparing finds the GPU idle as before and the mesh scratch,
  `vramcopy`, upload and conversion lists keep their one-at-a-time rule.
  What overlaps is the title's own CPU work with the GPU and copy-back.
  Merging queued submissions and preparing ahead are not built (preparing
  reads title memory, which must wait for the last copy-back). Unit test:
  completion before the held signal, three rounds. Not yet run.
- Phase 0 counts 4 and 5 built (diagnostics): the line "heaps step per
  frame" (heaps walked again, their time, ranges and bytes added; the rest
  of the step is the batch it flushes) and, with `VICTORY_COUNT_CHANGED=1`,
  "refresh changes per frame" (bytes compared, changed by 64 B chunk, 4 KiB
  and 64 KiB page). Count 2 is moot (views are deduplicated).
- Phase 4 built, write-watch half (`VICTORY_WRITE_WATCH=1`, off by
  default): the runtime's pools are already write-watched and nothing else
  resets them. A take reads, once the page is guarded, which 4 KiB parts
  were written and copies only those; the watch is reset when no copy
  holds the page changed. Pages marked by anything but a title write fault
  go whole (`Guards::whole`). Unit test: parts per copy, reset once both
  are clean, a kernel write whole. The in-place half is the existing
  `VICTORY_IN_PLACE` work in `docs/problems.md` (next lead: open the
  section itself). Not yet run.
- Phase 5 built as spreading (`VICTORY_SPREAD_UPLOADS=1`, off by
  default): the 22 ms of heap texture uploads is CPU time, copying title
  memory into upload buffers one texture after another. While uploads
  record, the GPU way's copies are queued (`texture::Deferred`) and run
  together on the pool once all are recorded, and the CPU way's (unplanned
  layouts) detiling is spread the same way; heaps stay locked
  until then. Not built: a copy queue. It would move GPU copy time, which
  no count shows as a cost, and a second queue breaks the one-queue order
  the mesh scratch and `vramcopy` rely on. Unit test: heap textures read
  the same with uploads spread. Not yet run.
- Phase 3 merging built (`VICTORY_MERGE=1`, off by default, combines with
  `VICTORY_ASYNC`): title lists nothing waits on are held back and run
  with the next as one submission, prepared once, one wait. A list with
  bottom-of-pipe writes, read-backs or work after it runs at once with
  those held; a queue fence signal, present, list reset or release, page
  remap or one of our own submissions runs them first (`Host::flush`), and
  at most 16 are held. Line "merging per frame" counts them. Unit test:
  held until flushed, then run before a list the title waits on, in one
  submission. Not yet run.
- Phase 5 copy queue built (`VICTORY_COPY_QUEUE=1`, off by default,
  combines with spreading): the CPU way's copies of changed heap textures
  (layouts with no detile plan) go into a copy list of
  ours (`copyqueue`). The upload list's prelude leaves those textures
  common; the main queue signals, the copy queue waits, copies, signals,
  and the main queue waits in the GPU before the upload list moves them
  on to be read. Textures with a writable twin stay on the main queue.
  The GPU way (compute detiling, most textures) cannot run on a copy
  queue and is unchanged. Unit test: heap textures read the same with
  the CPU way forced and its copies on the copy queue, spread or not.
  Not yet run.
- Phase 4 in-place half: the runtime's section views are already used in
  place, opened whole from their sections (`inplace::open_section`, on by
  default). Built for CPU-written memory (`VICTORY_IN_PLACE_POOLS=1`, off
  by default): the runtime's write-watched pools are opened by address,
  the whole allocation (at most 1 GiB), and the GPU uses them without a
  host copy. The earlier crash came from views the title unmapped and
  mapped again while a heap pinned them; a pool is only ever freed, so its
  release (`XMemFreeDefault`, `inplace::release`) lets the copies go and,
  if Windows refuses while a list still holds the heap, is held and done
  at a later settle. A pool the device refuses is copied and not asked
  again. Unit tests: a pool opened whole and pinned, its release held
  while the copy lives and done once it is gone; the pool window. Not yet
  run.
- Runs 2026-11-29, Series X (Series S is black on this adapter). Every
  run with spread uploads or the copy queue crashed at `+0x23cf683` near
  world entry: `bindless::uploads` keeps each heap's lock to the end on
  those paths, and a heap two lists of a submission bind came twice, so
  the submitting thread waited on its own lock; after ~31 s with no log
  line the title crashed itself. Thread stacks of a hung run
  (`VICTORY_STACKS`) showed the submitter in `uploads`, waiting on a
  mutex, and title threads waiting on the heaps. Fixed in 47c66be (each
  heap once, in address order; unit test). After it, spread uploads and
  the copy queue each ran past that point and then crashed at other title
  addresses, as default runs also do (title-crash family). Their speed
  is not judged yet: too few world lines.
- The default frame after the merges (~2,175 ms, textures ~455 ms) is
  mostly textures that were never made before: the texture queue used to
  serve nothing while video memory was short, so shaders read null slots.
  Now read slots are served past the budget line: ~256 a frame, ~400
  uploads a frame, ~135 ms a frame making them resident. Cutting that
  cost (residency in batches, fewer slots given back and made again) is
  the next texture step.
- The ~135 ms a frame of residency is `MakeResident` paging: ~13 GB of
  host textures made for an 8 GB adapter, so each one made resident
  pushes another out. Lossy BC7 (smoke-x-lossy) did not help and is removed:
  it covered 0.6% of the bytes; that run's residency (~520 ms) came with
  a lower, moving budget (likely the cause, not shown). The cut needs less
  texture memory per frame
  (the Series S build this adapter should run, black here so far; or
  `docs/memory-design.md` streaming), not a faster call.
