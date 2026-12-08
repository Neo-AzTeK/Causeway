# overlap-submissions

Not a ranked problem: a task for `frame-100ms` (design step 6 in
`docs/memory.md`, H7.1).

**Goal:** prepare a submission while the GPU still runs the one before it,
so a frame costs about max(preparing, GPU) + copy-back instead of their sum.

**Today** (`host.rs`, `Host::submit`): one submission at a time from
preparation to copy-back. `VICTORY_ASYNC=1` lets the title's thread go on
once its lists are queued, but the next submission still waits for the last
one's completion before it prepares (`wait_landed`).

## What assumes one submission at a time

Two kinds: memory whose bytes the running submission's shaders still change
(a data order the next one's preparing must respect), and our own objects
reused from submission to submission (engineering: give each submission its
own, or wait for the one that holds it).

### Memory the running submission writes

- **Refreshes** (`shadow::Shadow::update_many`, from `Step::Refresh`,
  `Step::Heap`, `Step::Memory` through `Batch`): title bytes the title wrote
  since the last refresh, copied into the copy page by page. Over a range the
  running submission's shaders write, they would cover the GPU's bytes; and
  the title bytes there are not complete until its copy-back.
  `Shadow::pieces` relies on it: "a submission waits for the one before it".
- **Snapshots** (`Shadow::writing`, from `Step::GpuWrite`): the bytes of a
  range before the submission's shaders write it, which copy-back compares
  against. Taken while the last submission writes the range, they miss its
  bytes, and its copy-back's write goes back again.
- **`pending`, `before`, armed pages** (`Shadow`): one set per copy, cleared
  by the copy-back that empties `pending`. Two submissions' ranges would mix.
- **Title copies** (`Step::Copy`, `Step::Fill`, `Step::Run`): read or write
  title memory the last submission's copy-back has not written yet.
- **Mark bitmaps** (`shadow::Bitmap`, `Host::read_marks`): read and cleared
  between submissions.
- **In-place ranges** (`inplace::lend`, `written_in_place`): sections the GPU
  writes directly, lent per submission.
- **Descriptor heap sync** (`descriptor::sync_heaps`): host slots the title
  rewrote. The title only rewrites a slot no running work reads (it would
  race on the console too), so this one may run early.

### Objects reused between submissions

- The mark read-back list (`Host::read_marks`, `Tail`).
- The heap upload list (`bindless::UPLOAD_LIST`) and the copy queue's lists
  (`copyqueue::FREE`, two already).
- The video-memory copy list and its back batch (`vramcopy::list`,
  `begin_back`).
- The mesh scratch (`mesh::scratch`) and each list's scratch and budget words
  (`HostList::scratch`, `HostList::budget`; the list scratch already reuses
  only fenced chunks).
- Texture conversion lists (`texture::ConversionLists`): pooled and given
  back on drop, already safe for a completion on another thread.
- `Host::settle` callers (list reset and release, page remaps, present) wait
  for the running submission; they stay correct, but each one they add ends
  the overlap.

## Measures

- [x] `VICTORY_PROBE_OVERLAP=1` (`overlapprobe.rs`, diagnostics), with
      `VICTORY_ASYNC=1`, DRED off (2026-12-06, one 300 s world run; steady
      world lines): ~23 submissions a frame, preparing ~230-255 ms. Each
      waited for the last ~370-620 ms in all: the title has the next
      submission ready for most of the GPU's time. Preparing before the first
      step over the last one's shader writes: ~135-170 ms; of it within the
      wait (what overlapping until that step would save) ~70-105 ms, about a
      tenth of the frame. About 13 of the 23 submissions have such steps:
      ~2,300 refreshes (~14 MB, small) and 60-130 snapshots of the big
      shared ranges the world's passes declare.
- [ ] The bound with those steps put off rather than stopped at: the smaller
      of each submission's wait and its whole preparing (the probe has the
      parts; add the sum).

**What it says.** Overlap stopped at the first such step is worth ~100 ms a
frame; with those pieces put off, at most the whole preparing (~240 ms),
not measured yet. Neither reaches `frame-100ms`'s goal: the card's own time
(~480 ms) stays.

## Built (branch `claude/overlap`, not merged)

`VICTORY_OVERLAP=1` (`overlap.rs`, needs `VICTORY_ASYNC=1`, off by default):
plan steps 1-3. A submission prepares while the one left running runs, and
waits for it at its first step over what that one may write (refresh over
its pages, snapshot of a copy it writes, title copy over its pages or work
of unknown memory, texture memory over its pages, a page table it reads to
be rewritten), and always before lending, residency, marks and the run.
What a running submission may write: its declared ranges (by copy and by
64 KiB page, with aliases), its in-place ranges, and for lists whose
shaders write through views taken from the heap, the heap's unordered
ranges (`Viewed::unordered`). Lists writing through the page table declare
nothing: nothing is prepared early beside them. Upload and copy-queue
lists are pooled. Tests: the write set, when nothing is early, a refresh
that waits only over the running one's pages. `copystat`'s "overlap per
frame" line says how many were early, why the rest were not, and where
each waited.

Three 300 s world runs (2026-12-06, ASYNC on, DRED off), no crash, hang or removal:

| run | early / frame | not early (page table, heap views) | prepared before waiting |
|---|---|---|---|
| any writes through views undeclared | ~6 of ~27 | ~20 | ~5 ms |
| heap's unordered ranges stand for view writes | ~10 | ~3, ~8 | ~15-40 ms |
| only heap-indexed writes undeclared | ~18 of ~21 | ~3, 0 | ~36-44 ms (then ~150-200 ms waited) |

**What it says.** About 40 ms a frame is prepared ahead of the GPU now,
within the frame's spread (world frames ~880-1,330 ms in each run; last-12
median 1,072 ms against 1,011 ms for the probe run with ASYNC alone): no
gain shows. Most early preparations stop at a snapshot: a copy the running
submission writes is waited for as a whole, because its snapshot
segments, pending ranges, compared pieces (64 KiB from the copy's start,
not title pages) and armed pages are one set per copy, cleared by the
copy-back that empties `pending`. The probe's ~100 ms needs those per
submission. Pictures: contact sheets like the ASYNC-only run (not judged
closer). Not gated.

## Per-submission snapshot state (built, branch `claude/overlap`)

Each submission's preparation starts an epoch (`overlap::epoch`, under
the host's submission lock); a copy keeps its declared ranges, armed
pages, snapshot segments and compared pieces by epoch (`Shadow::pending`,
`Shadow::before`), and a copy-back ends only its own submission's (the
last one ends everything, as before). A snapshot waits only where the
running one may write those pages (`overlap::snapshot`). Test:
`an_early_snapshot_of_the_same_copy_waits_only_over_the_running_submissions_pages`.

One run (`overlap-run4`, 2026-12-06, settings and warm cache as run3):
prepared ahead ~31-65 ms a frame (run3 ~36-44), snapshot waits still
~4-6 a frame, now over pages the running one writes (the big shared
ranges the world's passes declare over and over). `compare` against run3:
frame 966 against 920 ms, every timing within noise; `detail_pct` 3.0
against 5.8 flagged, from the white flashes of the cut after the world
starts (both sheets have them; steady yard frames alike). So the copy-level
rule was not what held the probe's ~100 ms back: the steps that stop are
over the running one's own pages.

On a release build (2026-12-08, one 300 s run, the default otherwise):
1167 ms median against 783 for the default, the steady lines 733 against
650. No gain on the build players run either. Again with heaps synced
beside the running submission (2026-12-08, release-overlap1, one 300 s
run): steady lines 841 ms against main's 700-764 the same day. Off stays.

## Next

1. Done: per-submission snapshot state (above). No frame gain.
2. Page-table writers (~3 a frame): their dirty bitmaps name the pages
   only after they run; a page table's copies as their write set would
   stop most refreshes anyway.
3. Whatever overlap gives, `frame-100ms`'s goal stays out of reach: the
   card's own ~480 ms.
