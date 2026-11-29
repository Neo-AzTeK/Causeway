# Problem list and todo

What to do next, and the ranked problems behind it. **Update it whenever a task
ends:** tick or drop what is done, add what was found, and move what comes next
to the top. Measured figures, run folders and shader hashes stay on the
developer's machine, never here (rule #1).

Goal: **one correct frame** (`docs/agent-workflow.md`).

## Todo, next first

Each item names its problem in the ranked table below.

- [ ] GPU time per world frame under 100 ms (`gpu-frame-cost`, the owner's
      goal for testing). Runs and `victory run` now default to Series S: the
      title renders 720p and upscales to 1080p (Series X renders 3840x2160;
      1080p alone moved GPU time ~11%). The title's ray-traced shadows off in
      its settings file (`rtDynamicShadows`, in the data folder runs copy;
      machine-local) cut GPU time further. The title's console FSR4 upscaler
      cost ~180 ms a frame; the PC upscaler (`VICTORY_FIDELITYFX_DIR`) runs
      in its place since its output (R9G9B9E5, which NVIDIA cannot write)
      has a writable stand-in. Still ~1.3 s of timed GPU work a frame
      (`VICTORY_GPU_TIMING=1`, ranked in `docs/frame-cost.md`). Sub-dword
      buffer stores as two atomics are not the main cost of the two
      wave-64 programs: plain stores (probe, racy) took 23-32% off their
      time per dispatch, ~140 ms a frame. c42a3195 (~190 ms a frame) is
      a buffer copy at 0.74 ms per 64 KiB loop turn because its memory is
      in system memory: the same loop on the test host takes 0.0064 ms a
      turn in video memory, 0.76 in a write-back heap (`copy_loop_timing`).
      Its memory is loose 4 MiB windows and a 40 MiB buffer the budget
      left in system memory; forced into video memory it costs under ~12
      ms a frame, but 5.6 GB of copies overran the budget. Step 4's first
      part (`docs/memory-design.md`): copies in video memory now hand
      shader writes back (3cda037), in one list per submission and each
      byte once (8dcb8ba). Forced there, on one binary with `main`'s
      thread-count fix: timed GPU 716 ms a frame against 1,112, frame
      1,267 against 1,699 ms, copying back 68 against 41 ms (293 before
      the one list). Within the budget (3dfa789, `=1`): timed GPU 797 ms,
      frame 1,199 ms, video memory under the budget, 1.65 GB of copies
      kept in system memory. Next: smaller loose windows (so more fits),
      blocked by `memory-misses`; H6.3 for the wave-64 programs; later a
      correct sub-dword store
- [ ] Page-table misses withhold every list's writes (`memory-misses`).
      Fixed so far: misses of memory the title never committed no longer
      withhold (the console GPU reads unmapped pages without faulting);
      committed missed pages get copies of their runs for the next
      submission (on by default); page tables name in-place section views
      (they were left out: most committed misses). Writing those views
      through the page table broke the title (a program that still read
      zeros, one submission before its copy existed, wrote over a CPU
      object), so in-place views are read-only in tables and such a write
      withholds its list: stable, but 0 pages copied back. Next: memory
      the GPU may reach gets a copy or view before any list runs, so first
      reads are not zeros; then let in-place writes through
- [ ] `trail::tests::a_note_tells_the_steps_and_where_memory_and_load_differ`
      (diagnostics) fails about one run in four, alone or with the rest,
      on `0d5cede` too: shared trail state (guess)
- [ ] `shadow::tests::marked_pages_go_back_by_the_bytes_the_gpu_changed`
      fails about one run in five beside the other `shadow::` tests (a
      mark bit left set in the shared bitmap, never alone): another test's
      marks land in its words. Seen on the branch's base too

- [ ] Windows stops with 0x10E (`host-bugcheck`), on watch: all three
      stops came right after a GPU reset or stall, in the video memory
      manager's eviction (a failed page lock). Resets stopped: none in 56
      runs since 2026-11-27 17:50 (TdrDelay 10 s was set at 17:13), against
      a device removal in 60 of ~183 runs before. Guards over views the
      runtime did not report: none in the run that stopped (weak lead). The
      branch's cap on host copies is not merged (no way to show it helps
      without resets). On the next 0x10E or device removal: copy the dump
      and find which allocation the lock lacked before any fix. One removal
      since, 2026-11-28 22:43Z, a minute into a Series S run before the
      world: the NVIDIA driver logged event 153 twice; Windows kept no dump
- [ ] The title's code wrote to memory reserved but never committed and the
      run stopped (0xc0000005 in the title's image, one quiet run of `main`
      before the `descriptor-slots` merge; `image-uncommitted-write`). Not a
      missing commit: a bytecode interpreter in the title stored through an
      out-of-range operand index into a register file on its own stack, past
      the stack's top. Find where the bad index came from; the crash report
      now names the reservation, the thread's stack and what the registers
      point at, for the next time it happens

- [ ] Find the pass that should put lit people and ground into the scene's
      colour before tonemap (`scene-blocker`). Traced on the newest build:
      most surfaces have no base colour in the main pass, the earliest wrong
      step, as before (empty texture slots, the descriptor side). Surfaces
      that do have colour stay near black in the scene's colour before
      tonemap, while one lighting pass draws them lit: on near geometry that
      pass lights, the scene's colour is hundreds of times darker, almost
      everywhere. Tonemap and upscale keep the picture they get, so this
      second loss is in lighting or composition. Measured in one frame of
      one shot; not pinned to one pass, no causal test yet
- [ ] Texture slots shaders pick by index stay empty because memory runs
      out (`placed-texture-slots`). On the problem's branch (not merged):
      textures shaders read are made first (read marks, on by default) and
      made resident before their slots are written (writing a slot of a
      non-resident texture into the heap the GPU runs from hung it); slots
      holding any host texture that shaders and tables stopped reading are
      given back (~2.8 GB of unread heap-held textures before); the read line
      discounts only textures lowering took down, and stays under the
      budget. GTX 1070, 300 s, steady world lines (owner: "Steady lines
      only"): null reads ~40% before, 4.3-11.6% after (sums over the lines;
      memory-bound: what shaders and tables read fills 90% of the budget the
      OS gives, 7.3-7.6 GB), no regression against the branch before. Not
      met yet: at most 5%. Branch `texture-levels-async` (2026-11-29,
      Series X): textures back only the levels the title maps (reserved,
      `tiles.rs`), residency and the queue's texture making no longer
      block. A/B on one build: null reads 12.0% against 14.8%, video memory
      5.9 of 7.0 GB against 7.2 of 7.3 GB (figures in
      `docs/memory-design.md`). Next: why preparing rose ~90 ms; the store
      had no entry in these runs (`victory textures` not run for this data)
- [ ] Owner decides how the original project's later updates come in: one
      commit at a time, or squashed; cleaned either way
- [ ] Game run that includes the newest shader fix (lane mask joined with data)
      and shows the picture: ran on 2026-11-27 with dumps; surfaces still
      black (item above); its own effect not separated
- [ ] Run the `victory-gpu` tests with the new shader changes (`gpu-tests-hang`
      may get in the way)
- [ ] Mesh programs whose outputs pass the host's size limit: see whether
      mesh-as-compute, which has no such limit, can be chosen per program
      (`untranslated-shaders`). Lowering the declared maxima was tried and
      does not help
- [ ] Remaining shader refusals with a lead (`untranslated-shaders`): lane mask
      read as data (the AMD fork's `d1f883e`; its switch must be in the shader
      cache key, or go), `v_permlanex16_b32` (`fxceless/victory-fork`)
- [ ] Waves of 64 (`wave64-refusals`): census 0 programs require them
      (2026-11-28). The last 2 (the triangle clipper's `CollectTriangles`,
      whose LDS fills the host's 32 KiB) borrow the top of their own LDS for
      the halves' slots, kept and put back around each exchange (3 more
      barriers each). Their run as halves is not seen yet: neither was bound
      in the gate run. Not shown by a test: that a wave that is on gets a
      load's result after the code guarded for off waves (the new test's
      load is unused). Left: "Done when" to agree with the owner. The
      unmerged branch with several console waves per group is superseded by
      `linear` on `main` (owner's call to drop it)
- [ ] Refusals with no fix found yet (`untranslated-shaders`): structured
      buffer of unknown stride; a descriptor read as data (may need the
      descriptor heap's contents; that work is ours too)
- [ ] trustno1-coder/VIctory-NVIDIA (fxceless lineage, same upstream base,
      GPL-3.0; read 2026-11-28 at 63b902f): its docs give 28 ms frames,
      preparing ~21 ms, on an RTX 5080 (~400 ms on a 12 GB laptop), against
      our ~1070 ms. Same design as ours (watch, shadow, host copies), 114k
      lines in victory-gpu against our 41k. Measured levers there that map to
      our run-A costs: guard faults rest and open one view (`7bc7c07`,
      `3f55056`; our handler 57 ms), draws' own records left to the draws in
      the heap sync (`1f1a433`; our heaps 27 + 30 ms), lighter refreshes
      (`2aa8134`; our refresh batches 181 ms), preparing on its own thread,
      list calls translated on threads (`VICTORY_THIN`). Shaders:
      `descriptor_data` also sizes views nothing uses (`sized_view`,
      `unused_descriptor_kind`, lane-copied descriptors), our largest
      untranslated loss; it comes from fxceless's 32k-line squash `6fa814f`,
      so it does not port as one function. Checked 2026-11-28: none of these
      ports as a diff. Our draws read tables through the mirrored host slots
      (only tables past the host heap are made fresh), so `1f1a433` would be
      a redesign of `draw.rs` `tables`; their `shadow.rs` keeps an asking
      number per page, worker threads and copies in video memory, so `2aa8134`
      is ideas only. Ported (owner chose piece by piece, 2026-11-28): its
      safe copy (`7fa0128`, `safecopy.rs`, `rep movsb` that fails where
      `ReadProcessMemory` does) for every title copy; `VICTORY_SAFE_COPY=0`
      goes back. A/B on one build (smoke-safecopy1 vs smoke-kernelcopy2):
      preparing median 359 against 414 ms, refresh moves ~57 against
      ~106 ms a frame (within noise by `compare`). Left of a refresh run
      (~35 µs, ~4.5-6.4k a frame): the watch's take (~12 µs: guard lock
      wait, protect calls, aliases), moves that spike to 140-340 ms on some
      lines with both copies (faults, not the copy). Next from `2aa8134`:
      a range's partly covered end pages copied at every refresh, and
      runs of nothing changed skipped before the guard lock.
      Done since (d7418bf, c83d1cf): one guard take per flush, end pages
      whole, refreshes and copy-back on `crate::pool`, copy-back puts only
      changed dwords. Refresh batches ~45 ms a frame, watches ~14-28 ms
      (was ~50), guard wait 1-4 ms (was ~36). The pool gives nothing
      measurable (smoke-nopool1, `VICTORY_POOL_THREADS=0`: preparing 269
      against 279 ms); its summed thread time is 5-10x the serial time.
      Preparing is now spread (world, pool off, ms a frame): GPU-write
      snapshots 38, heaps synced 30-45 (slots made ~20, checked ~10),
      heap texture uploads 18-36 (1198 textures checked per submission),
      heap step 25, last batch 17-40, refresh batches ~50.
      Tried next, A/B on one build (smoke-cutsoff1 against smoke-cutsA4,
      within noise): heap textures with nothing changed skipped before their
      lookups (kept, `VICTORY_OFF=a2`); copy-back's page buffer kept per
      thread (kept). Dropped: heaps' ranges added once per batch (not
      exactly the old path where a later range of the same copy replaced the
      current one; the two runs with it crashed, +0x4da6315 int3 new and
      +0x27c195d read -1), copy lookups cached per thread (87% hits, no
      gain: ~230k lookups a frame at ~0.5 µs, mostly on title threads, not
      the lock), snapshots before GPU writes (only ~8 ms of the 38 ms step;
      the rest is the refresh flush the step runs first). GPU, timed per
      command (smoke-gputime2): 420 of 504 ms in dispatches, our texture
      uploads ~10 ms, so the GPU cost is shaders; one 1x1x1 dispatch took
      120 ms reading a null heap slot. Preparing while the GPU runs without
      more memory gains at most the title's own time between submissions,
      ~37 ms a frame; the rest needs two versions of the busiest copies.
      A run ending itself ("did not finish suspending in time") shows in
      5 runs since smoke-noparts1, with and without these changes.
      Its docs and history name the
      title: never copy them.
      xcl-dev/xcl (GPL-2.0-only, ideas only), 1729 commits since the last
      look: split wave64 groups on wave32 hosts, descriptors published
      outside heap locks, title texture uploads on the submitting queue
      without a CPU wait
- [ ] Reach one fixed test scene that every run can repeat (`scene-blocker`)
- [ ] When shader changes stop: make pipelines ahead of time again, with the
      same build that plays (`compile-backlog`)
- [ ] Frame replay matches the run (branch `frame-record`, not merged;
      `docs/frame-replay.md`). Now on the replay: descriptors translated,
      compute-written textures and base colour on people come through,
      GPU-written counters start as in the run, the run's host copies of
      title memory are made. Still wrong: no world geometry (emulated mesh
      draws) reaches depth. Two replay lists read ~43,000 pages of tiled
      memory (where the title maps page-pool pages) that no host copy of the
      run covered, so they read zeros and withhold all their writes: the
      replay computes addresses the run never read. Next: find the first
      dispatch whose reads leave the run's copies, and which input differs
- [ ] Recording runs crash the title at `+0x23cf683` (write to 0), most
      likely when a snapshot stalls the submitting thread for seconds
      (9 recordings, no other run); being fixed on its own branch. The
      address is the title crashing itself after ~30 s with its threads
      stalled: the memory-move runs below that hit it logged nothing for
      31 s first, and their thread stacks showed the stall
      (`VICTORY_STACKS`).
- [ ] Memory moves (`mem_opti.md`, plan and results): built 2026-11-28.
      The switch crash is fixed (47c66be): with spread uploads or the copy
      queue, `bindless::uploads` keeps every heap's lock to the end, and a
      heap two lists bound came twice, so the submitting thread waited on
      its own lock; ~31 s later the title crashed at `+0x23cf683`. Seen in
      smoke-mem1..3 and smoke-x-spread / -copyq, pinned by thread stacks;
      unit test. After the fix both ran past it (smoke-x-spread2,
      -copyq2, to frame 2808), then crashed at other title addresses, as
      default runs do (smoke-x1, -x3: the title-crash family, problem
      18). After the 2026-11-29 merges the default Series X frame is
      ~2,175 ms against ~1,000 (smoke-x4, `docs/frame-cost.md`), textures
      ~455 ms a frame (was ~30): that is new picture work, not lost speed.
      Before, the texture queue served no slot while video memory was
      short (smoke-mem0: served 0, ~3 textures uploaded a frame, 3,600
      host textures), so shaders read those slots null. Now read slots
      are served past the budget line (`vram::room_for_read`): ~256 a
      frame, ~400 uploads a frame, host textures growing to ~14,000,
      ~135 ms a frame making them resident and ~40 ms making them. Give-back
      also returns up to ~265 slots a frame then, which are made again
      once read. Series S shows a black frame from the first on the RTX
      2060 SUPER on every build, so runs here use Series X. Next: judge the
      switches' speed on runs that last in the world (copyq2 had 2 world
      lines). Runs to make, each against a default run
      of the stable scene: `VICTORY_LAZY_BACK=probe` (copy-back line: owed
      pages and how many get read), then `=1`; `VICTORY_OFF=found` (one
      copy lookup per slot made, on by default); `VICTORY_ASYNC=1` (title
      submissions left running, off by default; judge by dumps and frame
      medians, fence reads and waits on the copies line); one with
      `VICTORY_COUNT_CHANGED=1` for the bytes refreshes really change.
      Also `VICTORY_WRITE_WATCH=1` (copies only the 4 KiB parts written) and
      `VICTORY_SPREAD_UPLOADS=1` (heap texture uploads spread on the pool),
      `VICTORY_MERGE=1` (title lists nothing waits on run with the next),
      `VICTORY_COPY_QUEUE=1` (CPU-way texture copies on a copy queue) and
      `VICTORY_IN_PLACE_POOLS=1` (CPU-written pools used in place; watch
      the log for "pool release held" and for pools refused), all off by
      default.
      Spread uploads, 2026-11-29 (build c24bc64, Series X, world lines
      only, median ms/frame of heap texture uploading, line "heap texture
      uploads per frame"): smoke-tilesD 547 (default) against
      smoke-tilesF 125 and -F2 240 (spread); preparing 1359 against 959
      and 1125. F crashed at a title address not seen before
      (`+0x469627`) after 16 world lines, F2 ran through: two runs, not
      yet "safe". Heap texture uploads are ~half of preparing: ~250 MB of
      changed textures a frame, ~140,000 textures looked at a frame. The
      slow part is reading title memory (likely lazy pages decoded again: 8.5 GB in G), not
      detiling (smoke-tilesG: GPU way 52 s for 22 GB, CPU way 1.9 s for
      5.9 GB). The store serves none: no page is a load's any more, with
      title code writing only 4 MB of those pages (why: open). Next: the
      design the owner chose on 2026-11-29, `docs/memory-design.md`,
      "Textures built from loads, tile by tile", in its order (events
      first); its measurements (smoke-tilesH2) are there.
- [ ] Speed and memory (`frame-preparing-cost`): the design agreed with the
      owner is `docs/memory-design.md` (rewritten 2026-11-27): each byte
      lives where its users are; assets stream from disk to video memory,
      GPU-only memory lives only there, the title's pages for both stay
      unbacked and guarded, and textures are made when read and evicted
      when not. Built 2026-11-28: the texture store (textures detiled once
      and kept on disk, `victory textures` makes them offline; design
      section "Textures detiled once"); idle host textures nothing else
      holds are evicted (one run: 42-76 MB, while 2.3 GB of idle ones stay
      held: every idle resident texture has 1-4+ references beyond its
      own, diagnostics line "idle resident host textures by references"). Potential upgrade, not now (owner
      2026-11-28): find what holds idle textures
      (heap slots of CPU-only heaps, retired lists, kept references), so
      eviction can free them. Eviction alone frees no RAM: the driver
      commits each host texture's size whether resident or not (memory
      census, 2026-11-28: 9.3 GB live, lists use 2.9 GB, 5 GB resident), so
      only releasing a texture frees its commit. Host textures are now made
      on first reach (2026-11-28): ~4.0-4.7 GB of them never are; private
      25.8 -> 22.8 GB in plain runs (smoke-merged2 vs smoke-lazytex4), making
      them 0.5-1 ms/frame; page faults not fewer (37-43k preparing). Those faults are not on host copies (2026-11-28, `VICTORY_COPY_WORKING_SET=1`, smoke-wsout2/4): copies' pages are in the working set before each refresh writes them (0-30 out a frame); faults during the copy are other threads', at the same rate (~50-65 per ms) in every preparing step, ~10x the rate outside preparing. Refreshes read 4-31k title pages a frame out of the working set, most never in it at an earlier refresh. Which threads (2026-11-28, `VICTORY_WS_FAULTS=1`, smoke-wsfaults1/3): the title's, preparing or not: DirectStorage workers writing loads into title pages touched first (memcpy, and our zlib inflate in `dstorage.rs`), and title code filling fresh memory; our own code is a small share. Faults are not a preparing lever: they run on other threads at the same time. Next: a run to fill the store's `wanted` list, then
      `victory textures`. Also: after a crashed run ~45 GB of
      commit stayed held with no process owning it (reboot clears it).
      Draws are not the cost (2026-11-28, quiet, `VICTORY_PROFILE` world
      medians): default 1067 ms (preparing 338, GPU 398, ~3400 draws, ~3700
      dispatches); with `VICTORY_DRAW_BUDGET_MS=33` (32 draws drawn) 834 ms,
      preparing 361, GPU 352. GPU time is the
      dispatches, preparing is per submission, not per draw. With the budget
      the smoke judge counts only drawn draws and stops the run at 150 s.
      Built before: sections
      used in place (median frame 500 ms against ~880-980, but 6.1 GB
      committed up front, to decide after step 0). Remaining hypotheses in
      `docs/frame-cost.md`, one at a time, results written there only. Next
      (cheap tests first): H0.3 CPU reads of pages the GPU writes, H1.3 one
      title page in several host copies, H1.1, H3.1 / H3.2, H5.1, then H6.6
      second-long one-off stalls
- [ ] Ideas from xcl-dev/xcl (GPL-2.0-only: ideas only, our own code), by
      measured cost (world frame ~1.3 s: 709 ms preparing on the submitting
      thread, 550 ms GPU): (1) changed-bytes upload: copy only 64-byte chunks
      that differ from what was last sent, on a copy queue the title's queue
      waits on in the GPU, so preparing leaves the submitting thread; (2)
      buffer descriptors read as their title address through the page table,
      not one host view each (23-28k placed-buffer slots a frame, 190-645 ms,
      `for_view` up to 1.1 s, on title threads, all behind one heap lock);
      (3) title memory the GPU uses in place (`OpenExistingHeapFromAddress`):
      host copies of buffers are system memory already, so the GPU reads at
      today's cost and refresh, snapshot and copy-back go. Probes
      (`inplace.rs`, RTX 2060 SUPER) open committed pools and physical-page
      section views in placeholders, GPU writes land in place; the sized form
      opens part of an allocation. Tried (`VICTORY_IN_PLACE=1`, off by
      default): the runtime maps title memory as 64 KiB views, so the big GPU
      heap never opened whole; and an open heap pins its view, so the
      title's unmaps were refused while lists or slots held the copy (167 in
      one world run), then the title crashed. Next lead: open the section
      itself (`OpenExistingHeapFromFileMapping`), which pins no addresses;
      title addresses then need their section offset, contiguous only where
      the title maps pages in order

## Done lately

Not seen to change the picture yet. Where each ran: `docs/adapters.md`.

- [x] A smoke run from a git worktree had no `victory.toml` (git ignores
      it), ran on defaults without the PC upscaler and took another path
      (untranslated compute 15 not 10, GPU ~1300 ms not ~960 ms a frame:
      `plib-control-1`, `plib-fix-3`; likely `series-s-nort-1`,
      `gpu-timing-1080p-1` too). `cargo xtask smoke` now refuses a run
      whose config is missing or has no `[paths]`, naming the main
      checkout's file, and `run.txt` and the digest say which config a
      run used (`docs/debugging.md`, smoke runs).
- [x] The title's code read a pointer or index from its own object holding
      floats, -1 or empty bounds (`inplace-float-overwrite`, fixed:
      confirmed on `main` 6bb6418 by rb-main-1..6, 6 of 6 quiet 300 s runs
      clean): the ray-tracing builder's
      `DispatchX` counts threads (flag 0x20); taken as groups, its refit
      programs wrote empty nodes megabytes past each structure, and in a
      part last group the lanes past the count still counted themselves
      and wrote. Now the groups covering the threads run and those lanes
      write nothing (a counted translation and pipeline; 1a8631f, 54ce36c,
      1e85977), with three smaller fixes (pipeline syncs as barriers, lazy
      fills before the page opens, late DirectStorage page lists). 6 of 6
      quiet 300 s runs clean (rb-pg-2..7); `origin/main` crashed in the
      family on the same command (rb-pg-base-1). Watch: one black frame at
      world arrival in 4 of those 6 and 5 of the 6 on `main`. The counted
      pipelines, and every host pipeline made after a run's first
      seconds, were compiled again every run (a save waited a second per
      MiB of the 1.7 GB library; smoke kills runs before their end's
      save): the library is now kept in layers, and only the pipelines
      stored since the newest are saved during play. Runs then made 0-1
      instead of ~155, the counted ones loading in 3-137 ms (plib-fix-4,
      5; 300 s within noise of rb-main-1..6)

- [x] Series S's final colour shows on NVIDIA: textures the title renders to
      or writes in R9G9B9E5 are made in R11G11B10 where the host cannot
      write R9G9B9E5 (before: every write lost, a flat frame; the PC
      upscaler refused to run). The frame now shows the street, washed out

- [x] Pointers of all ones read from loaded resources (`title-read-minus-one`):
      seven holes fixed, each with a test (lazy pages opened before their
      bytes were written, DirectStorage reads started on unwritten page
      lists, heap slots over in-place memory kept after a remap, lists
      recorded before a remap or an unmap, a copy opened during an unmap,
      undeclared writes to remapped pages); all merged into main (273d94d),
      7 of 9 default 300 s runs clean on them (1 of 8 before). The crash
      left is problem 20 (`inplace-float-overwrite`)
- [x] In-place sections left their size charged to system commit after
      exit (`inplace-commit-leak`): a section opened for the GPU by handle
      stays charged (probe `inplace::tests::section_commit_after_exit`);
      section heaps are opened by address over a view of our own (e28cfd7,
      merged); two title runs left system commit flat
- [x] `descriptor-slots` confirmed on `main`: two quiet world runs lose no
      draw for lack of slots, and the merge did not raise refusals (problem
      notes, "Confirm: refusal shift")
- [x] `victory-shader` barycentrics test skips on a host without them
      (5ce24f1, `Host::has_barycentrics`)
- [x] Forks `avatarmanz/VIctory-7900XTX` and `DexNom/VIctory` scanned
      (2026-11-27): leads in the developer's `fork-scan.md`; x7900's
      `431cab5` ported and merged into `main` (`wave64-refusals`)
- [x] GPU timing times every command of long lists (`gpu-timing-stamps`):
      timestamps in chunks of 4,096 made as a list notes more commands; a
      command left without an end stamp is counted as not timed, never
      charged with the rest of the list
- [x] With `VICTORY_PROBE_VRAM_COPIES=1`, slow-list warnings and "removed
      while list N ran alone" named the list before the one that ran: the
      probe's copy is submission group 0 (`host::run_of_group`, unit test)
- [x] Loop limits by shader stage (`gpu-long-dispatch`)
- [x] Shader flag for UAVs outside pixel and compute (validator refusals)
- [x] Compute shaders with implicit derivatives pass the validator
- [x] Lane mask joined with data at a uniform join
- [x] Render-target dumps no longer stop the game: a submission kept the
      lock of the GPU detiling's lists while the dumps at its end submitted
      again (it stopped the title at the first captured frame since
      `a69a361`); one game run with dumps ran its full time

## Ranked problems

Ranked by effect on the picture, then stability, then speed. One row is one
overall problem; any session may work on any number of them
(`docs/problem-sessions.md`). `cargo xtask problem list` adds each one's state
and branch on this machine. Ids and ranks change only when the owner re-ranks, or a diff adds,
splits or closes a problem; `cargo xtask problem` reads this table, so keep its
first two columns and number the rows from 1.

Picture before speed: speed problems (`compile-backlog`,
`frame-preparing-cost`, `texture-refresh-menus`) wait until one world frame is
correct, unless they keep runs from reaching the world at all.

**No rank below 1 is proven.** Nothing yet shows which loss keeps the 3D scene
from showing; the order is a guess from dropped-work counts, which do not
measure what the picture loses.

| rank | id | effect | how sure |
|------|----|--------|----------|
| 1 | `scene-blocker` | which loss keeps the 3D scene from showing is unknown; the answer ranks the rest | unknown |
| 2 | `placed-texture-slots` | heap-indexing shaders read an empty slot where the title placed a texture: most 3D surfaces have no base colour | causal by white substitution (main-pass black 65% to 39%, 49% to 10%); on the problem's branch, read slots are made first and resident before written, unread heap-held textures given back: steady null reads ~40% to 4-12% (memory-bound on 8 GB) |
| 3 | `wave64-refusals` | compute needing waves of 64 is refused: most refused pipelines in world runs | census 42 -> 0 programs (first-lane reads of console-wave-alike values; groups of several console waves run memory accesses where a wave is off; slots borrowed from a full LDS); world run: 25 refused pipelines -> 0, no dispatch dropped as refused (was 24 per frame), most of them the tiled shadow renderer; picture effect not seen (3D scene not shown yet) |
| 4 | `descriptor-slots` | draws and dispatches dropped for lack of descriptor slots; a large share of drops | fixed in `main`, confirmed on the GTX 1070 (capped heap); an uncapped host (AMD) not run; picture effect a guess |
| 5 | `mesh-pipeline-invalid` | a mesh pipeline the host rejects loses many indirect draws in some runs, almost none in others | cause unknown |
| 6 | `gpu-long-dispatch` | evicting idle host textures that bindless shaders still write hung the GPU seconds into most world runs (fixed on main by fdc72fc: idle textures are lowered in priority, not evicted) | shown by 600 s runs: no such hang in 11 fix runs; main 0 of 2 past 11 s |
| 7 | `gpu-long-lists` | emulated mesh draws and the ray-tracing BVH builder's compute run for seconds in one list and trip the GPU timeout, in about half the world runs once the eviction hang is gone | GPU times and pixel counts measured; lead: loops cut at the 64-iteration limit make layered full-screen draws (one run without the cap had none) |
| 8 | `untranslated-shaders` | some programs do not translate or are refused by the validator (several reasons); one reason may need data only the descriptor heap has | refusals counted; picture effect a guess |
| 9 | `title-crash-breakpoint` | the title stopped itself on a failed internal check once, during a long world run | seen once, not reproduced since |
| 10 | `compile-backlog` | on a cold shader cache, work is dropped for a long stretch while pipelines are made | measured on cold cache only; warm effect small |
| 11 | `frame-preparing-cost` | CPU preparation is a large share of each world frame | measured, some runs not on a quiet machine |
| 12 | `texture-refresh-menus` | on the GTX 1070 slow texture refresh stalls the menus, so unattended runs miss the world | measured on that adapter, older build |
| 13 | `gpu-tests-hang` | `victory-gpu` tests can hang or read zeros on a real GPU, which weakens every proof | may be mostly fixed (guess) |
| 14 | `device-methods-missing` | the title calls device methods that are not implemented; what it loses is unknown (rank not confirmed by the owner) | seen in run reports, effect unknown |
| 15 | `gpu-timing-stamps` | with `VICTORY_GPU_TIMING`, a list of more than 4,095 noted commands charged the rest of the list to its last timed command, so slow-command lines misled on long lists (rank not confirmed by the owner) | seen once: a dropped dispatch charged 4.9 s of a 5 s list; fixed in `main` (timestamps in chunks made on demand, each command timed; tests), not yet seen in a title run |
| 16 | `host-bugcheck` | Windows itself stops (bug check 0x10E, VIDEO_MEMORY_MANAGEMENT_INTERNAL, first parameter 0x37: the video memory manager's own check) during GPU runs, ending every session on the machine; seen during a game run and during a frame replay (rank not confirmed by the owner) | seen three times on 2026-11-27 on the GTX 1070, each right after a GPU reset or stall; dumps: `dxgmms2!VIDMM_GLOBAL::EnsureLockedPages` after a failed lock of our process's pages, during an eviction from a system-memory segment; which pages, not known; no reset and no stop in 56 runs since 2026-11-27 17:50 (on watch) |
| 17 | `image-uncommitted-write` | the title's code wrote to an address reserved but never committed and the run stopped with an access violation (rank not confirmed by the owner) | seen once on 2026-11-27, in a quiet run of `main`; a wild index in the title's interpreter, its source unknown; crash report extended to catch it |
| 18 | `title-read-minus-one` | the title's code reads a pointer of all ones (or zero) from a loaded resource's memory and the run stops; most world runs on `main` since lazy disk loads (rank not confirmed by the owner) | seven holes fixed (lazy fill order, stale page lists, slots over in-place memory after a remap, lists recorded before a remap or an unmap, a copy opened during an unmap, undeclared writes to remapped pages); the first three merged into main, then crashes again in 7 of 8 runs; the last four merged into main (273d94d): 7 of 9 default 300 s runs clean on them (1 of 8 before), the crash left is problem 20; in-place off 7 of 8 clean |
| 19 | `inplace-commit-leak` | each run with in-place sections leaves the sections' size charged to system commit after it exits, so a session's later runs fail to allocate (rank not confirmed by the owner) | cause shown by a probe (a section opened for the GPU by handle stays charged after exit); fixed by opening a view of it by address (e28cfd7, merged); two title runs left commit flat |
| 20 | `inplace-float-overwrite` | the title's code read a pointer or index from its own object holding floats, -1 or empty bounds and faulted | fixed: confirmed on `main` 6bb6418 (rb-main-1..6, 6 of 6 quiet 300 s runs clean; `origin/main` 35cb281 crashed in the family): `DispatchX` thread counts were run as groups, and a part last group's lanes past the count wrote nodes |
| 21 | `gpu-frame-cost` | the GPU takes about a second per world frame at 1080p (Series S) on the GTX 1070; the owner's goal for testing is under 100 ms (rank not confirmed by the owner) | per-command GPU timestamps; most time in compute programs, ranked only by each slow list's six slowest so far |
| 22 | `series-s-device-removal` | in Series S runs the host GPU is removed before the world, after one list of the same six compute programs each time (rank not confirmed by the owner) | 2 of 5 Series S runs on the GTX 1070 (2026-11-28); the list ran for half a second, not the timeout; the NVIDIA driver logged event 153; the same list runs cleanly in the other runs |
| 23 | `memory-misses` | every list using title memory through the page table reaches pages no copy holds, so none of its page-table writes and none of its declared ranges go back into title memory (rank not confirmed by the owner) | measured, Series S world runs on the GTX 1070 (2026-11-29): 0 pages copied back in 150 s, tens to ~16,000 pages and up to ~90 256 MiB regions missed a frame, 0.2-1.9 GB a frame of views kept; with copies made for missed pages (`VICTORY_COVER_MISSES=1`) up to ~2,900 a window are pages the title never committed, mostly in one address band, some far off (bad pointers?) |

## Finding what keeps the 3D scene from showing

The method for `scene-blocker`. It is a question, so its "Done when" is an answer
the owner accepts, not a visible scene.

1. Name one reference frame or moment that should show 3D geometry, and how a
   run reaches it. Say whether it is the intro or the playable world: geometry
   in one does not prove the other.
2. Capture it with all its render targets (`VICTORY_CAPTURE_FRAMES`,
   `VICTORY_DUMP_TARGETS=1`; dumps stay outside the repository). Once the
   frame replay exists (`docs/frame-replay.md`), record it once and do steps
   3 to 5 on the replay.
3. Walk back from the presented image to the earliest target that is flat or
   wrong although the title writes it. Whether the log can say which draws and
   dispatches write each target is not verified; adding that is part of the work.
4. List what was dropped or substituted among those writers and their inputs.
   Rule out the others: clears, formats, copies, culling inputs, constants.
5. A candidate counts only with causal evidence: restoring it changes the
   target, or removing equivalent working work reproduces the loss. A large
   dropped-draw count is not evidence.
6. Re-rank this table by what the chain shows, and mark what is still a guess.
