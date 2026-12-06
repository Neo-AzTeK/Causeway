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

## Plan

1. A submission's declared shader writes (`Step::GpuWrite` ranges, marked
   ones included) are known at its submission: keep them for the next one's
   preparing, per 64 KiB page (`watch` tracks pages; byte ranges miss
   shared pages). A submission whose shaders write through a page table
   (undeclared pages) is waited for before the next one prepares.
2. Each object in "Objects reused between submissions" made per submission
   (a pool or two of each), so preparing never touches what the running one
   holds.
3. Preparing runs until its first step over the running one's pages, then
   waits (`wait_landed`) and goes on as today. The completion of the last
   one (copy-back, on the completer thread) runs beside it: audit the locks
   both take (`Shadow` state, the guard lock, `Tracked::taken`).
4. Then put off instead of waiting: refresh pieces and snapshots over the
   running one's pages queued until it lands, the rest prepared early.
