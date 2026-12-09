# card-keeps-writes

status: open (task of `frame-100ms`, 2026-12-07)

**Idea:** what shaders write stays where they wrote it; title memory gets
it only when the CPU touches the page. Today every submission writes back
every page shaders marked (copy-back ~80 ms of a ~1 s world frame, and
copies in video memory bring their writes back first, ~110-120 MB a
frame), on the guess that the CPU may read any of it.

**Why it may work:** a sibling fork of the same upstream
(github.com/iceboerg00/larp-amd, `crates/larp-gpu/src/heapfeed.rs`) keeps
the title's graphics heap in one buffer on the card, sends up only the
ranges the title says it wrote, and never brings the card's writes back.
It learns the ranges from hooks in the title's own code, which this
project did not do then (title-specific patches are allowed since
2026-12-08, `docs/assets.md`). The generic form here:
pages shaders wrote are left without access, owing the copy's bytes, and
the first CPU access fills them. That is `VICTORY_LAZY_BACK`
(`shadow::LazyBack`, `watch::title_memory_owed`), built and off.

**What is known:** H0.3 (`docs/memory.md`, `memory-probes.md`): one run
with `VICTORY_LAZY_BACK=probe` on the laptop, an unstable scene, filled
about three quarters of the pages owed. Not measured on the GTX 1070 in
a stable world. A fill there counts every cause alike: a CPU read (needs
the GPU's bytes), a CPU write (needs them only for the bytes it leaves),
and our own code taking the page (an unmap, another copy of the same
page, a load's bytes).

## Steps, each with what it must show

- [x] Split the probe's fills by cause: the title reading, the title
      writing, our own code. Copy-back line, per frame (5a7eafdb).
- [x] One world run with `VICTORY_LAZY_BACK=probe` (DRED off, ASYNC and
      OVERLAP on, warm cache): pages owed and filled per frame by cause.
      Go on only if the title's reads fill well under half the pages owed
      (each fill is a fault and a copy on a title thread; a fault costs
      ~5-20 us, a page's write-back much less once batched).
      lazyprobe-1 (8 world lines, then a hang, cause not known yet): owed
      ~1,600-3,100 pages a frame, filled ~250-450 (~15%), of them by the
      title's reads 3-20 and its writes 6-16 (under 1% each); the rest by
      our own code. The title barely touches what shaders wrote.
      lazyprobe-2 (21 world lines, no hang): the same over 18 frames,
      owed ~1,500-4,700, filled ~15%, title reads 1-19, title writes
      5-17 a frame. The hang of lazyprobe-1 did not come again.
- [~] `VICTORY_LAZY_BACK=1` against the same commit off, two runs a side:
      copy-back ms, frame, no crash, hang or picture difference in the
      saved frames.
      lazyon-1 and lazyon-2 hung after 10-12 world lines (and lazyprobe-1):
      a thread under the watch's guard lock let go the last owner of a
      copy (an owed page's load holds its copy; the diagnostics trail kept
      loads alive and pushed one out under the lock), whose tracker asked
      for the same lock (stacks of lazyon-2: `fill_unlocked` ->
      `trail::step` -> `Tracked::drop`). Fixed: trackers dropped under the
      lock are let go by its next taker; the trail holds loads weakly.
      Copy-back figures of those runs are of the first world lines only
      (the same there off, probe and on: ~40-48 MB compared, ~20-25 ms
      merges), not judged.
      lazyon-3 (the deadlock fixed): no hang; the title read -1 after 11
      world lines (`title-read-minus-one`, at another address than
      stacks-bind-1's on unchanged code: not known whether lazy caused
      it). Copy-back line by line about as the probe run's: ~20-115 MB
      compared, merges ~10-60 ms. Most of copy-back is the declared
      ranges' compare and merge, which lazy copy-back leaves alone; it
      saves the marked pages' part (~20 ms a frame).
- [x] The declared ranges' merge without a branch per byte (the GPU
      writes whole runs, so most words of a piece it wrote differ):
      64 MiB of such pieces 27.6 -> 7.6 ms (`merge_speed`, release).
      merge-1 (crashed after 6 world lines, title-read-minus-one): merges
      a frame 0.2-3.6 ms for 18-44 MB compared, against ~10-25 ms for the
      same sizes before (lazyprobe-2, uplock-run2).
- [x] lazyon-4 (2026-12-07, 300 s, against gate-narrow1's run of the
      same commit): no crash or hang. Copy-back 66.2 -> 46.7 ms (its
      marked pages' work 50 -> 5.5 ms summed), preparing 234 -> 255 ms:
      the last batch 36.6 -> 58.9. Owed ~3,100 pages a frame, ~480 filled,
      ~30 of them by the title; the rest by in-place copies over the same
      memory (`Shadow::pieces`, `gpu_writes`, the submission's in-place
      ranges), which must fill since the GPU reads there where it lies,
      at ~50 us each. Frame within noise (881 against 867 ms). Lazy as
      built moves the time, it does not save it.
- [x] Pages filled once owed written back from then on (branch
      `claude/owe-unreached`, not merged), lazyon-5: still ~2,900 owed and
      ~370 filled a frame, preparing 259 ms (255 without it): the fills
      land on other pages each frame (memory that moves, such as rings of
      per-frame buffers), so learning by page does not reach them.
- [x] Release build, 300 s, three runs (2026-12-08, release-lazyback,
      -lazyback2, -lazyback3b): no crash, hang or device removal; frame
      750-800 ms (steady lines) against main's 670-800, copy-back 43-50
      against 60-70 ms. Safe on this scene, still no frame gain: stays
      off until the fills below are cheap.
- [x] Before it can pay: know at owe time that an in-place copy covers
      the page (an index of in-place ranges by page), or fill in one pass
      per submission (one protection change per run of pages, not per page
      and alias). The most it can give is copy-back's ~20 ms a frame.
      Built and measured (2026-12-09 night, branch `claude/r4-r1-662b11`,
      parked; numbers in `redesigns-1070.md`, R4): the index halves the
      pages owed and cuts in-place fills 540 -> 220 a frame; release,
      in-run: copy-back -4 ms, preparing +25. No gain.
- [ ] Copies in video memory: bring back only pages owed that are
      touched, not every marked page each submission (bring-back MB a
      frame down by the share never touched).

**Done when:** copy-back's share of the frame is down by at least half in
a merge gate, with no regression.
