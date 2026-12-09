# frame-100ms

rank: 21  
status: open

**Effect:** a world frame takes about 1.8 s on the GTX 1070 (Series S
settings); the owner's goal for testing is under 100 ms, about eighteen
times less. The GPU is about three quarters of it, preparing about a sixth,
copy-back the rest (root `README.md`, frame cost).

**How sure:** frame parts from world lines of a quiet 300 s run; GPU parts
from per-command timestamps (`VICTORY_GPU_TIMING=1`, whose own waits make
every list run alone).

A frame is preparing + GPU + copy-back one after the other: the host waits
for each submission before preparing the next. So the goal needs both the
GPU part cut by about fifteen and the parts overlapped or cut.

## Next

- [x] Emulated mesh passes (2026-12-07): replaying wrec-42 without the
      mesh pipelines takes the frame from 588 to 389 ms on the card; the
      ~3,800 emulated indirect mesh calls a frame come in ~50 runs (mean
      ~70 calls), each call switching between compute and draw work and
      waiting for the scratch twice. Run in batches (`mesh::run_batch`):
      gate run GPU 440 against 488 ms (improvement), no group past the
      scratch, world frames alike. The converters then run at once after
      the batch's first (scratch by compare-exchange, budget by atomics):
      GPU 402 against 440 ms (within noise), no lost group. Left: direct
      mesh dispatches one by one. A fresh recording, wrec-44 (w60, on C:),
      replays at ~713 ms of command time: title compute ~295, mesh
      compute ~140 (~27 µs each, 4,100 calls), detiling ~39 ms; its
      `--compare` runs out of memory.
      Live share (2026-12-07, `VICTORY_PROBE_NO_MESH=1` drops every
      emulated call, run nomesh-1 against brw-1): GPU 295 against 388 ms,
      so the path still costs ~90 ms a frame. Its calls' times in
      `--timing detailed` (never under 17 µs, while the title's own
      indirect dispatches go down to 1 µs) are mostly the driver's: on
      the GTX 1070 an indirect compute call whose signature sets root
      arguments (views or one constant alike) costs ~20 µs after a
      barrier and ~2.5 µs back to back, against ~1.4 and ~0.2 µs for the
      same program dispatched directly; indirect draws with a root view
      cost as direct ones (`mesh` test `indirect_root_views_cost`, run by
      hand). Live, a batch pays the ~20 µs once: wrec-44 has 239 batches,
      mean ~19 calls, 73 of one call, so ~15 ms a frame of it. Most
      batches end with another starting at once in the same list:
      copystat's "emulated mesh batches per frame" line names what ended
      them. Live, ~208 batches a frame for ~3,400 calls, ~120 ended by
      the title's stencil reference; kept with each waiting call now
      (two gate runs against mf-2 and brw-1, no regression, frame within
      noise): ~101 batches. Left: draws, direct mesh dispatches and
      clears between mesh calls, and the 64-call cap (~26 a frame). The
      batch overheads together are likely ~10 ms; most of the path's
      ~90 ms is its programs' own work.
- [ ] Live cost by program (2026-12-09, GTX 1070, diagnostics,
      `VICTORY_GPU_TIMING=1`, rays off; totals inflated by lists run
      alone, the order holds): replays of wrec-44 put the card over its
      memory budget (4.2 GB restored a loop, 1409 ms) and run mesh draws
      the live title drops, so they mislead here. Leading computes: b22a
      ~33 ms (a 64-lane f16 reduction run as two waves of 32 in groups of
      256: 17 barriers a run), 8f9e ~35, caa7 ~26, 5552 ~21, aaf7 ~17,
      5124 ~15, f22a and 3cf3 ~11. Write marks cost a few ms of it: with
      them off in translation (an experiment, never merged; copy-back then
      misses writes) aaf7 16.9 -> 14.4, 3cf3 10.9 -> 6.2, b22a 32.5 ->
      29.6, the rest within noise. Each store reads its view's mark base
      and phase from the table again: one read per view per block would
      save part of it. But b22a's 28 commands take 45-60 us each in the
      wrec-44 replay (`command-times.txt`, ~1.3 ms a frame) against ~33
      ms live: the live totals charge a list's waits to its commands, so
      they rank nothing either. The replay inflates the other way (mesh
      draws ef54 0.7 ms each there, ~11 ms a frame live; only 5 draws a
      frame are dropped live, so those draw). Neither tool ranks programs
      on this card today; a replay inside the card's memory budget (a
      smaller scene, or `--buffers sysmem` for the big copies) would.
      wrec-32 (2026-12-09, inside the budget: 8188 MB is wrec-44's) does,
      once `--shaders` takes each old pipeline's own form (e1ab9803; before
      it, plain programs ran counted and wrote nothing: 16.2 dB, 364 ms).
      Main's and the recorded shaders: 634-637 ms, the same per program:
      4a05 97 ms and 1ea7 85 (133 dispatches each, ~9 us a group of 64,
      a loop over 80-byte records of ~1,000 console instructions: 705
      selects, 346 compares of ~4,200 DXIL operations in its body, the
      legacy products and guarded writes, both already judged no lever
      above), 5552 54, 3b90 35, 4115 28. Read marks from one lane
      (d7a675ef, merged: gate no regression, live GPU 350 against 349)
      and write marks from one lane (branch `claude/write-mark-once`, not
      merged): 603/639 and 636/633 ms against 637: a replay process lands
      anywhere in ~600-640 ms, so neither is a measured gain. An A/B on
      a replay needs several processes, alternated. Turn by turn in one
      process (`--compare --shaders A --shaders-b B`, 9 loops, spread
      ~+-15 ms): read marks -0.6 ms, write marks -2.5: neither a gain.
      Every guarded register write left unguarded (a timing-only probe,
      not kept): 4a05 97 ms either way, so its loop is not instruction
      bound. Placement is: wrec-32 was recorded (2026-12-03) before copies
      went to video memory in every build (2ea9cb93), so its title buffers
      sit in system memory. All title buffers on the card: 634 -> 395 ms;
      only those under 16 MiB: 419 ms (4a05 97 -> 15, 1ea7 85 -> under 14);
      #2664 (174 MB) or #2819 alone: nothing. Live, though,
      `VICTORY_VRAM_COPIES=1` (every copy on the card within the budget)
      against the default, interleaved, release, 240 s (`gate-bvh1/g4-vc-*`):
      frame 500 against 500 ms, GPU 292-307 against 302-305, preparing
      +7 ms: the live frame already has what it reads in video memory, and
      wrec-32's ranking is of its own placement. A scene for ranking must be
      recorded with the current runtime and fit the budget.
      wrec-44 (that runtime) does not fit: `--compare` runs out of memory
      re-recording its lists. Live with `VICTORY_GPU_TIMING_SERIAL=1`
      (a UAV barrier before each stamp, so commands no barrier separates
      are no longer charged together; diagnostics, DRED on, 240 s,
      `gate-bvh1/serial-timing1`): b22a 37 ms a frame (28 dispatches of
      121 groups, ~1.3-2.2 ms each), mesh ef54 14, 5124 14, mesh db87 11,
      caa7 8, f22a 8, be6c 7. b22a's replay time (~50 us a dispatch) is not
      its live one: it writes two views (4.5 MB of 16-bit texels and a
      25 MB buffer) of title memory used in place, the section in system
      memory (wrec-44 places those buffers on the sections' heaps), so its
      stores cross the bus. The reverted copy-for-writes rule, again with a
      cap (`claude/write-copies-capped`, `VICTORY_WRITE_COPIES_MB=256`):
      b22a 36 ms, unchanged: its range is first made in place by a read,
      and a view for writes takes that copy (placement is decided when a
      copy is made). Next: decide at the first use whether shaders write
      it (the views a list's programs write, known as it binds them), or
      move a written range off the section between submissions with every
      view of it remade.
      `VICTORY_IN_PLACE=0` (everything copied) live, release, 240 s,
      interleaved (`gate-bvh1/g5-ip-*`): frames 473, 414, 400 ms against
      533 (GPU 232, 180, 222 against 290); serial stamps: b22a out of the
      top 15 (under 4.4 ms). Load-time crashes in both modes (in place off
      1 of 4, default 1 of 2, at different addresses, before the world).
      But the pictures (`pic-ip-off`/`pic-ip-def`, diagnostics, matched by
      content: the cutscene runs on time, so frame numbers differ) lose
      the interior window's frosted glass and wire mesh with everything
      copied, which the reference shows and the default draws: not a
      setting to turn on, and part of its gain may be work lost. A written
      range moved off its section must keep that window.
      Done instead: a buffer used in place that a heap view is made for
      shaders' writes takes a copy of its own in video memory, within
      `VICTORY_WRITE_COPIES_MB` (default 256; merged). The shared-lock fast
      path had kept the in-place copy (the first try's no change). Live
      serial stamps: b22a 36 to 15.5 ms; 187 buffers, 182 MB, none refused;
      the window keeps its glass (`pic-wc3`). Release, interleaved: 423 and
      433 ms against 478; merge gate (`g6-wc-merge` against `g6-wc-def2`):
      444 against 472 ms, GPU 235 against 280, copy-back 52 against 42,
      same draws. Left of b22a: views not through a title buffer (loose
      windows, copies of single views) and slots made before stay in place.
      Next: the same for loose windows and `exact` copies written by
      shaders, then the copy-back of written copies (10 ms more).
- [ ] The three slowest GPU programs (the BVH copy program sized by a header,
      the builder-shaped indirect, the loop-free texture-writing indirect)
      are worked in `gpu-long-lists`: not here.
- [x] `VICTORY_ASYNC=1` (2026-12-06, one 300 s run against default, same
      commit): frame unchanged; the wait for the GPU moves into preparing,
      since the next submission is still prepared only once the last is
      done. Overlap needs H7.1 itself: preparing while the GPU runs, which
      the code's one-submission-at-a-time users forbid today (`host.rs`).
      Default on since 2026-12-08 (`VICTORY_ASYNC=0` turns it off): every
      gate since 2026-12-06 ran with it, and a release-build pair (300 s
      each) gave 783 ms against 867 off; a second default run gave 867
      too, so the frame is unchanged, as before. Kept for the tested path.
      Measured and planned in `overlap-submissions` (2026-12-06): ~100 ms a
      frame overlapped up to the first step over the running submission's
      writes; at most the whole preparing (~240 ms) beyond. Built
      (`VICTORY_OVERLAP`, branch `claude/overlap`, with per-submission
      snapshot state): ~30-65 ms a frame prepared ahead, the frame within
      noise; most early preparations stop at a step over the running
      one's own pages.
- [x] Copies in video memory (`VICTORY_VRAM_COPIES=1`, same pairing):
      frame unchanged now (a third off on 2026-11-29); GPU a little lower,
      copy-back and preparing higher. Stays a probe.
- [x] Where one frame's GPU time goes, on the card alone (scene wrec-35,
      `victory replay --timing detailed`, 2026-12-06): ~1.4 s, dispatches
      three quarters, indirect dispatches an eighth. The BVH copy program
      and a BVH pass lead (~0.16 and ~0.12 s), then a long tail; our own
      passes (argument clamps, mesh records) ~4%.
- [x] Placement: on the same replay, the title's six buffers of 16 MB and
      more (~370 MB; the replay names what `--buffers` moves) in video
      memory take the frame ~13% down (alternated twice against the
      unchanged frame; one at a time or in pairs the replay's spread
      between loads, ~100 ms, hides it). The CPU finds each changed two or
      three times a frame and shaders write them too, so on the card they
      cost uploads and bring-backs. `VICTORY_VRAM_COPIES=large` puts
      only those on the card: one 300 s run against default, GPU 1,279
      against 1,363 ms, frame 1,733 against 1,768 (within noise), transfers
      a half and waits a fifth of `=1`'s. A second pair (its `large` side
      on a busy machine): GPU 1,330 against 1,447 ms, frame equal. The
      copystat split of preparing is alike in both (~380-400 ms), so the
      world lines' higher preparing there was the load. The uploads run on
      the GPU (one list first in each submission), ~77 MB a frame, a few
      ms over the bus: fewer upload bytes would save little. What it saves
      is ~80-120 ms of GPU a frame, under the frame's run-to-run spread
      (~150 ms), so no frame gain is shown yet. Made the default
      (2026-12-06, `=0` turns it off): merge gate against main, GPU 1,216
      against 1,443 ms, frame 1,634 against 1,832 (within noise). Its
      `detail_pct` flag (4.8 against 7.0) is which saved frames fall in the
      white flashes of the cut after the world starts: every run, either
      placement, has them; the steady frames after match, and against four
      main-like runs (`compare --all`) it is within noise.
- [ ] The next programs by GPU time, after the three in `gpu-long-lists`:
      a BVH pass dispatched 50-160 times a frame, a small program
      dispatched ~220 times, then a few at 10-60 ms a frame each.
      Judged on wrec-35 (2026-12-06), whole frame, `replay --compare
      --shaders A --shaders-b B`. Their containers come from no title file
      (`XboxBvhBuilder.dll`'s programs are made at run time), so they were
      dumped in a run (`VICTORY_DUMP_SHADERS` now writes `<hash>.cdxil`) and
      copied into the capture's `containers/`; all seven now retranslate.
      The BVH pass 5552 (58 dispatches, ~110 ms) is a bottom-up refit: each
      lane climbs the tree with an atomic counter and coherent loads per
      node, so it waits on memory. What our translation adds is small, by
      timing-only hacks against the same frame (loop spread ~20 ms):
      page marks loaded before their atomic: no change (dropped; again
      2026-12-07, wrec-42 whole frame +0.05 ms, and it broke the
      store-to-count handshake tests);
      one page walk per root view instead of per lane: frame -45 ms, the
      BVH copy program c42a 142 -> 113 ms, the rest unchanged; no UAV
      fences on top: nothing more; no page marks at all on top: frame
      -72 ms, 5552, 3df6 and f6e4 -8 to -13%. Placement (every buffer of
      16 MB and more on the card): 5552 124 -> 106 ms. So neither the
      walk, the marks, the fences nor placement makes these programs tens
      of times slower than the console's whole frame; what does is not
      measured yet (no D3D12 profiler with stall reasons on this machine).
      Per-wave forms, measured the same way, gain nothing: the walk at the
      first lane's address (no fallback, timing only) +47 ms (5552
      117 -> 150, 3df6 61 -> 82; f6e4 36 -> 25), one mark atomic per wave
      and word 1,310 against 1,314 ms. The per-view gain is the walk being
      the same on every loop pass, so the compiler lifts it out of the
      loop, or so it seemed. Built correctly (branch `claude/page-runs`,
      not merged): page-table entries count their runs (bits 20-30), a
      root view looks its base up once in the entry block, lanes past the
      run look up their own; GPU and host tests pass. On a capture recorded
      with it (wrec-40, yard shot at 180 s), runs used against ignored:
      1,430 against 1,425 ms, c42a 130 against 126 ms: nothing. So hack
      C's gain was lanes past the base's copy reading zeros (out of the
      view) and the copy program doing less, not a faster walk. The first
      recording run of that branch crashed at 150 s (a title memcpy from
      a pointer of -FLT_MAX floats, the `title-read-minus-one` shape, run
      `wrec-40-crash`); the second ran clean; not known whether the
      branch played a part. Marks cost their code, not their atomics:
      they cannot go. `sim` cannot time
      such programs (`docs/replay.md`, extract).
- [ ] The gap (2026-12-06, wrec-35, whole-frame replays): the card's
      stores into copies in system memory. The BVH copy program c42a copies
      at most ~2.3 MB a dispatch (its header's node count × 64 bytes, in
      place; ~25 MB a frame over 44 dispatches) in ~3.5 ms, ~0.7 GB/s.
      Left out, the frame is 148 ms shorter, so the time is its own. Its
      stores sent to the null view (loads, walk and marks kept): c42a
      153 -> under 14 ms. Its loads alone are cheap; marks alone were
      ~nothing (above). The 54 title memory copies at 0x96... (4 MiB each,
      221 MB; `--buffers vram --only-buffers "name=title memory 0x96"`)
      in video memory: c42a 153 -> 37 ms, 5552 ~120 -> 89 ms, frame
      ~1,375 -> 1,183 ms. These copies are made before shaders write
      them and are 4 MiB, so `large` (16 MiB and more, decided when a
      copy is made, never moved: `vramcopy.rs`) leaves them in system
      memory. Every buffer the recorded card wrote (228, 550 MB;
      `--only-buffers written`) on the card: frame ~1,375 -> 908 ms, the
      ceiling of this lever.
- [ ] Shaders' writes to title buffers the runtime uses in place, inside a
      section (2026-12-06, wrec-41, whole-frame replays with
      `command-times.txt`). The costliest title program, 3b90 (28 ms, 110
      dispatches), is a 22-instruction fill: 16 bytes of zeros a lane, 2.2 MB
      a frame in all. Six of its dispatches carry ~16 ms (79:371, 280 KB in
      3.5 ms, ~80 MB/s); the rest ~120-370 µs each. Not its marks: the same
      program in HLSL (dxc, `--shaders` with only it) runs as recorded,
      27.6 ms; without its two atomics 27.9; without its store 79:371 takes
      25 µs; storing into a buffer in video memory 28 µs. The page table
      names its page in a copy from 0xaf1530000 (decoded from the
      extract): no host copy of a title buffer (moving #20278, the title
      buffer at 0xaf1630000, changed nothing), but the section view the
      runtime uses in place (`shadow::in_place`), cacheable system memory.
      The three small sections (736 MB) in video memory (`--buffers vram
      --only-buffers "name=title memory section" --only-buffers
      max=400000000`, heaps moving with their buffers now): 79:371 3.5 ms
      -> 32 µs; 3b90, aaf7 (9 ms) and 90a0 (6 ms) leave the top list;
      dispatches 273 -> 213 ms (indirect ones 176 -> 202, the card over
      its budget in that run). Each 1 GB section alone: nothing (over
      budget). World runs log ~0 section pages written in place a frame:
      these writes go through in-place copies (`Holder::Copy`), which the
      written list never sees (it moves only host copies). Lever: a title
      buffer or window inside a section that shaders write gets a host
      copy in video memory instead of the in-place view (remembered as the
      written list is), brought back before copy-back. Worth ~45-60 ms of
      the card's ~600 ms in the replay.
      Built (`claude/overlap`, 848e55ad): in-place copies come first in a
      page table, so a host copy holding a page whole takes it (the copy
      views of the buffer use). Two world runs (2026-12-06, ASYNC and
      OVERLAP on, DRED off, warm cache of `overlap-run4`): the first
      learned 603 new written ranges (1.36 GB; the title's addresses
      differed from the list's, so only 153 copies shaders wrote sat in
      video memory against 512: GPU 866 against 611 ms); the second, with
      them learned, 512 in video memory again: GPU 537 [529..616] against
      611 [601..692], frame 980 against 966 ms, copy-back 87 against 71,
      all within noise; no crash, hang or removal. Pages copied back by
      page tables ~45 a frame either way. Not gated. A capture made with
      it and that learned list (wrec-42, 30 frames into the world, still
      streaming: detiling 70 ms, so frames do not compare with wrec-41):
      3b90's 113 fills take 0.65 ms in all (longest 31 µs) against 28 ms.
      Recording onto E: does not finish within a 300 s run (the recorder
      held the title 180 s and more); C: does (~150 s).
      Next in wrec-42: aaf7 (14 ms, 37 dispatches of ~380 µs), a wave-64
      program of 16-bit typed loads and stores through views, into title
      buffers used in place. Tried and reverted (aa5a2af3, fd06cccd):
      ranges views wrote in place kept in `written-in-place.txt`, and a
      buffer or window over one copied in video memory instead. Learning
      run GPU 803 ms, measuring run 910 against 537 (both regressions):
      video memory 8,108 MB used of a 7,422 MB budget (6,926 of 7,063
      before), and the list grew from 517 to 1,032 ranges, the title's
      addresses moving from run to run. Such a move needs the budget kept
      and a key that survives runs (the buffer's place in its section, not
      its address).
      Tried and reverted (d27b08dc, 05e76847; 2026-12-07): no list, the
      choice made as the copy is made: a copy made for shaders' writes
      (`for_writes`) skips the in-place view where video memory has room
      (`vramcopy::twin`'s budget check). With loose windows too
      (wfirst-run1): 705 copies in video memory (2,484 MB) against 512
      (1,394), 7,987 MB of a 7,422 MB budget; steady GPU 884 against 537 ms
      (regression; the budget check counts lowered host textures as room,
      so such copies push textures out). Title buffers only (wfirst-run2):
      the title's known breakpoint (`title-crash-breakpoint`) after one
      steady line, GPU 680. And in wrec-42 aaf7's 26 MB target (#12316,
      R16 views at 1 MiB) with its 311 MB heap in video memory: aaf7 16
      against 14 ms, unchanged; its slow stores land elsewhere (its
      0.8 MB targets #45352/#22895 sit in a heap whose move ran the replay
      out of memory: a 1 GB section). In wrec-41 the three small sections
      in video memory took it off the top list. aaf7 is ~2% of the card's
      frame: left for the long tail.
      Binding on the title's threads (2026-12-07): ~12,000 binds a frame
      take ~800-1,100 ms of their CPU (~70 us each, nearly all "tables").
      Stack dumps (stacks-bind-1, 2 of 6 dumps): six or seven recording
      threads wait on locks (`make_slot`, `descriptor::mirror`,
      `Viewed::set`, `serve_textures`) while the submitter detiles inside
      `bindless::uploads`, which holds each heap's slots lock. Split
      (b5e444cc: uploads hold a lock of their own, `forget` waits for it,
      `set` does not): uplock-run2 against inplace-run2 within noise
      (frame 1,027 against 980, GPU 588 against 537), binds unchanged
      (~65-75 us each). Reverted. Next for binding: time `tables`' parts
      (`host.mirror`, `read_through_table`, fresh tables) rather than
      guess from two dumps.
      Also measured, dropped again: page marks loaded before their atomic
      (3b90 25.1 -> 25.3 ms), as before. Retranslating with containers
      copied from wrec-35 makes caa7 303 ms and 2891 86 ms against
      6.5 ms recorded: those containers retranslate unlike the run; use a
      `--shaders` folder holding only the programs under test.
- [ ] Copies made for shaders' writes (root UAVs, unordered views) go to
      video memory whatever their size (2026-12-06, the default;
      `VICTORY_VRAM_COPIES=size` for the size rule alone), and
      page-table writes there come back in one list per list. Merge gate
      against main: GPU 994 against 1,138 ms (improvement), frame 1,367
      against 1,566 (within noise). It catches a part: by the run's end
      shaders had written 119 copies in video memory (569 MB) and 512 in
      system memory (1,056 MB), made first for a read, whose place is
      then fixed (`copies shaders write (probe)` lines).
- [x] The written list (2026-12-06): the title's addresses repeat from
      run to run (c42a's 44 alike in wrec-35, 38 and 39), so a run
      appends each copy shaders write in system memory to
      `written-copies.txt` in the cache, and later runs make copies of
      those ranges in video memory. A learning run wrote 613 ranges
      (1,409 MB). Merge gate (seed with that list): frame 1,102 against
      1,400 ms, GPU 727 against 1,011 (both improvements), copy-back and
      the picture within noise. Uploads ~125 MB and bring-backs ~133 MB a
      frame (in ~18 waits). The run saw 594 MB more written in system
      memory and grew the list to 1,024 ranges (the gate seed holds it):
      a cache gains over its first runs, within the budget.
- [x] The frame's parts again (2026-12-06, a recording of the same shot
      with the written list): ~490 ms on the card (replay without
      per-command timestamps, which add ~150 ms; ~1,375 before). The BVH
      programs and the three of `gpu-long-lists` are a few ms each; what
      is left is a long tail, about a hundred programs over 1 ms, none
      over ~30 ms; our own passes (argument clamps, mesh records,
      detiling) ~10%. Every written buffer on the card on top: no change
      (placement is used up). No unordered-access barriers: -31 ms;
      merged barriers: nothing. Uploads and bring-backs: ~26 ms of the
      card's time, preparing and copy-back within noise in the gate.
- [ ] Next, by size: (1) preparing (~266 ms live): its parts in
      `frame-preparing-cost` (the ~12.5 GB a frame of refreshes is ranges
      asked for, not copied; page-table rewrites cut from ~36 to ~16 ms);
      (2) the live GPU part (below); (3) the GPU's long tail: per-program
      translation cost, judged program by program against `sim`.
- [ ] The live GPU part (~700 ms) against the replay's ~490 (2026-12-06):
      the frame line's "GPU" is now split by GPU stamps around each group
      of a submission (copystat's "on the GPU per frame" and "upload list
      on the GPU per frame" lines). Recording our lists, the wait for the
      card to start and the wake are ~7 ms a frame together; the upload
      list (each submission's first, ~300-700 texture state changes a
      frame) under 1 ms, the other queues' copies and detiling ~2-25 ms,
      the copies to video memory ~13 ms. The rest is the title's runs:
      ~520-850 ms by run (runs of one commit differ that much). Per
      command (`VICTORY_GPU_TIMING=1`) the live frame sums ~600-660 ms
      against the replay's ~645 with the same stamps: the title's
      commands are not slower one by one; untimed, the replay gains
      ~150 ms and the live run nothing. Ruled out: the card's clock
      dropping while idle between submissions (`replay --pace` 25 and
      60 ms: busy time unchanged), video memory pressure (~3.9 of
      7.6 GB), the calls between runs (`VICTORY_ONE_EXECUTE=1`, ~210 calls
      a frame down to ~45: unchanged). Tried, no gain in a merge gate, not
      merged: detiling from a copy in video memory (branch
      `claude/detile-near`), the CPU way's copies on the copy queue by
      default (branch `claude/copy-queue-default`; one hang in 27
      parallel runs of the unit tests, not seen again). Found: CPU memory
      traffic slows the card. The same replay while four processes copy
      memory: busy 430 -> 521 ms, frame ~480 -> ~600. The card reads the
      copies of title memory in system memory over the bus; live, the
      title's threads run while it works. One copying process alone:
      busy 435 -> 493 ms, frame ~488 -> ~556. Live, from the launch to
      the wake (copystat's `CPU while the card works`, one 240 s run):
      this process ~0.6-1.3 cores busy (~1 on most lines), other
      processes ~0.3-0.5. So the CPU's traffic can be up to about one
      copying process's worth, ~60 ms of the ~250 gap if it were all
      copying; not the whole gap. By thread (two more 240 s runs, ten
      stack dumps): nearly all of it is the title's threads (~700-950 ms
      a frame), spread over many: one at ~20% of a core decodes Opus
      audio in our code, the others are the title's workers recording
      the next lists through ours (`execute_indirect`, binding, views,
      shadow lookups, and in diagnostics builds the commands' texts);
      our own threads a few ms (`dstorage` ~20-45). That is lookups and
      formatting, not streams of copies, so its traffic is likely well
      under one copying process's: the CPU explains a part of the gap,
      likely small. Copies the card only reads, on the card (replay,
      `--buffers vram --only-buffers '!written'` by size band): 64 KiB to
      1 MiB (~185 MB the CPU sees) busy 428 -> 411 ms, over 4 MiB -> 421,
      under 64 KiB no change; 1-4 MiB and all at once do not fit. Small.
      Found (2026-12-06): most of the gap is device-removed data, on by
      default in smoke runs (`VICTORY_D3D12_DRED`, diagnostics builds):
      its breadcrumbs keep the card from overlapping commands, as
      per-command stamps do. Title runs, median of the last six world
      lines: four runs with it on 682-801 ms, two with it off 516 and
      566 (world medians 737-868 against 611 and 670); preparing 377
      and 440 off against 427-1,059 on (its notes are formatted on the
      recording threads). Release builds have none of it. So frame
      figures here, taken with it on, overstate the GPU part by ~150-
      250 ms: timing runs for this goal pass `--env VICTORY_D3D12_DRED=0`.
      Left against the replay's ~430 busy: ~50-100 ms.
- [ ] Where the card's ~430 ms go (2026-12-06, wrec-41, `--timing
      detailed`, ~17,000 commands and ~39,000 barriers): by their own
      time, under 20 us ~21,000 commands ~115 ms, 20-200 us ~5,600
      ~266 ms, over 200 us ~310 ~200 ms; the costliest program 28 ms. No
      one lever: every program costs. Ruled out on the whole frame:
      two waves of 32 kept in step for one of 64
      (`VICTORY_PROBE_NO_LOCKSTEP=1`, 58 programs: 474 against 486 ms,
      within the spread); the sub-dword store probe and read marks off
      (`VICTORY_READ_MARKS=0`) change no program of this frame. Perfect
      overlap of preparing with the card would give about max(preparing,
      GPU) + copy-back, ~750-850 ms: the card's own time decides the goal.
      Not the bus nor video memory (2026-12-07, `nvidia-smi dmon -s tu`
      each second beside a settled world, run pcie-1, frames ~900 ms,
      GPU ~500): PCIe in ~0.8 GB/s and out ~0.3 GB/s on average (under
      1 GB a frame; NVML samples short windows, so single seconds swing
      0-2.5 GB/s), the memory controller ~2% busy while kernels run
      ~50-60% of the time. The card spends its time in the programs'
      instructions, or stalls it cannot hide at their occupancy (H6.4
      in `docs/memory.md`). Instruction counts (wrec-42, the top ~40
      programs by time, console instructions from `shader-info --disasm`
      against `dxc -dumpbin` of `--retranslate`): DXIL is ~5x the console
      program as a rule; f842, 0709 (555 -> ~15,000) and e457 (937 ->
      17,500) are 16-bit math whose results are narrowed to f16 on the
      bits (`narrow16`, ~50 integer ops each). The host's own conversion
      in their place (a timing probe, whole-frame `--compare`, 10 loops
      each): 590 -> 584 ms, and the picture 55 -> 42 dB (the GTX 1070
      does not round as the console either). Not a lever; instruction
      count alone does not set a program's time.
      f842 alone (extract `wrec42-f842` of 98:1731, its frame's longest,
      1.3 ms there): 1.11 ms in `sim`, 0.98 with the host's conversion
      (outputs equal on this dispatch). A tiled f16 matrix product: 8
      groups of 16x16 (8 of the card's 15 SMs busy, 8 warps each), 4
      steps of 64 along the shared side, each a loop of 16 whose body is
      one DXIL block of ~12,600 instructions (~250 console ones: 32 LDS
      reads, 64 f32 FMAs, 448 half-to-float conversions, the rest
      narrowing and packing); ~6,000 with the host's conversion, yet
      only 12% faster. ~25,000 cycles an iteration at 2 warps a
      scheduler: issue would explain it if DXIL counted the card's
      instructions, which it does not (conversions run at a fraction of
      the ALU rate on Pascal, the driver folds integer chains). The
      console would take ~20 us for it. What sets such programs' time
      needs the card's own code (SASS) or registers per program
      (Nsight 2025.4, below); without them, variants timed in `sim`.
      Corrected (2026-12-07): the "12%" and "not a lever" above came from
      `sim`'s wall clock around one submission. On the card's timestamps
      (`sim --repeat 50`, median) the host's conversion makes e457 3.4x
      faster: narrowing was most of these programs' time. Now exact on
      the host (`f16_nearest_even`: `|f|` rounded in f32 to the halves'
      step at its size, then the host's conversion of that exact value,
      plus overflow, NaN and sign): e457 0.199 -> 0.124 ms, 0709 0.168 ->
      0.105, f842 0.478 -> 0.287, outputs equal to the recorded ones;
      whole frame (`--compare`, 10 loops) 611.2 -> 604.8 ms. The integer
      path is kept for round-toward-zero only. Left: e457 at 0.124 ms
      against 0.059 with the bare conversion (the correction's adds and
      selects).
      Widths kept (2026-12-08): these programs are chains of
      `v_pk_mul_f16`, `v_pk_fma_f16` and `v_add_f16` through
      `v_pack_b32_f16` and `v_perm_b32`, each result narrowed and widened
      again by the next. The narrowing now also gives the half's exact f32
      (`lower/f16.rs`, `wide16`), carried per VGPR half through moves,
      packs and half-moving permutes, and 16-bit reads take it. `sim
      --repeat 50`, outputs equal: 0709 0.097 -> 0.067 ms, e457 0.103 ->
      0.073, f842 0.281 -> 0.121. wrec-34 by pipeline (`--timing
      detailed`, one loop each): f842 -5.4, e457 -2.1, 0709 -2.1 ms; 421
      of its programs changed; the whole frame within the loops' spread
      (`--compare`, 10 loops), the picture too. Release gate, three pairs
      alternating: 783/901/780 against 741/900/792 ms (an afternoon of
      slower runs, both sides); one branch run stopped at a title memcpy
      reading memory never committed (`title-read-minus-one`'s shape)
      while its new pipelines were still being made, the other three
      clean, main's three clean. Merged.
      Left after it (2026-12-08, wrec-34's top 45 programs, `dxc
      -dumpbin` of the retranslation): the widenings that remain read
      halves from memory (d16 loads, LDS round trips, `v_fma_mix_f32`
      scaling loaded halves), with no f32 to keep; keeping the f32 of
      16-bit float d16 buffer loads changed no program of the scene (not
      kept). By time, float math is ~7% of the programs' DXIL (82a2:
      50,749 instructions for 10,308 console ones, its float ops one to
      one); the rest is selects (9%, legacy products and guards), integer
      address math and compares, which the driver folds (legacy products
      and float forms: above). Integer products are no lever either (82a2:
      697 of 1,109 by powers of two, 367 by other constants, 45 of two
      values).
      Registers of the frame's 19 costliest title programs (2026-12-07,
      Nsight 2025.4 attached to the whole-frame replay of wrec-42, Linked
      Programs filtered `pipeline <pso>`; extracts of each one's longest
      command in `E:/Causeway-tools/extracts/wrec42-top`). ms a frame,
      registers, host group, shared bytes, groups of the longest call;
      warps an SM at most on Pascal (64K registers, 32 groups, 64 warps):
      f22a 40 / 128 / 32 / 2.8K / indirect: 16 (25%); c42a 34 / 27 /
      32 / 0 / 128: 32 (the group cap); f842 17 / 80 / 16x16 / 16K / 8;
      aaf7 13 / 31 / 64 / 0 / 74; 82a2 11 / 72 / 32 / 3.5K / 921: 28;
      e457 10 / 72 / 8x8 / 5.9K / 1; 0709 9 / 80 / 8x8 / 7.9K / 1; 5552
      8 / 96 / 32 / 3.5K / 780: 21; 904e 6 / 72 / 32 / 3.5K / 815: 28;
      b58e 5.5 / 128 / 32 / 5.4K / indirect: 16; 5b6e 5 / 128 / 32 /
      4K / 2; caa7 5 / 56 / 64 / 5.4K / 1; 72f5 5 / 32 / 64 / 0 / 1110;
      3592 4.4 / 128 / 8x4 / 5.4K / indirect: 16; 8f9e 4.4 / 64 / 32 /
      2.5K / 822: 32; the emulated mesh programs (824d, b7a8, 7972, bcf6,
      f0db) 31-64 in groups of 128. None at the 255 cap (be6c's spill
      is not the rule); a few dozen programs of the frame are, all small
      in time. Two shapes carry the top: (1) single-group or few-group
      calls (e457, 0709, caa7, 5b6e, f842: ~47 ms), one SM working
      through one group's serial path; (2) the BVH-shaped programs on
      root signature 22932 (f22a, b58e, 3592: ~50 ms, with c42a ~84)
      at 128 registers, 25% occupancy, reading title memory through
      the page table (a dependent load before each access), the shape
      latency hurts most. Groups of 32 threads cap any program at 32
      warps an SM (half the card) whatever its registers.
      The page table is not their cost (2026-12-07): each access walks
      two levels (`lower/memory.rs`: level 1, the two-dword entry, the
      null entry, then the heap descriptor), ~60% of these programs'
      raw loads (f22a 500 of 818, b58e and 3592 916 of ~1,650). A timing
      probe walking every access twice, the second after the first
      (an always-false compare on the first's block feeding the second's
      address: results unchanged), whole-frame `--compare` on wrec-42,
      10 loops each: 596 -> 603 ms (+6.5), picture within the loops'
      spread. One walk costs ~6 ms of the frame over every program
      that reads title memory: not a lever.
      No NVIDIA tool gives per-dispatch throughputs on this card (Pascal):
      Nsight Compute is CUDA only, Systems has no Pascal GPU metrics,
      Graphics 2026.x counts Volta and later, and Graphics 2025.4's Frame
      Debugger attaches to the replay but answers "Profiling functionality
      is not supported on the detected GPU" (no Range Profiler); its frame
      capture of this frame pages (~30 GB private) and had not finished
      after 6 minutes. What it does show, per program: SASS registers
      22-58 in the programs seen (full occupancy on Pascal needs 32 or
      fewer), groups of 8x8, 32 and 1 threads. Why a program is slow is
      left to our own measures: one command alone (`replay --extract`,
      `victory sim`) against variants of it.
      f22a (2026-12-08, wrec-42, ~40 ms, one indirect dispatch) is a
      ray-traced pass: its loops walk a BVH with an LDS stack, each step an
      `image_bvh64_intersect_ray` (RDNA2 hardware, emulated in
      `lower/bvh.rs`). Loops cut at 32 passes (`VICTORY_SHADER_LOOP_LIMIT`,
      f22a only): frame 592 -> 538 ms, picture broken (rays cut short), so
      the traversal is its time. Branch `claude/bvh-branch`: each node runs
      the box or the triangle test, not both; f16 boxes widened only for
      box16 nodes; a box32 node's tail read through its first page's
      lookup (one walk a node). Frame -4.2, then -1.9, then all three -4.8
      ms (612 -> 608): the emulation's arithmetic and its walks are not what
      holds it; a step is a chain of dependent reads (stack, walk, node) at
      25% occupancy. Dropped after its gate (2026-12-08, gate-bvh1): its
      three runs stopped early (the title-read-minus-one breakpoint, then
      twice list-close-efail a minute into the world) while main ran clean
      twice the same way. Cause not found (the forms read as the old ones;
      the BVH tests pass), and -4.8 ms is not worth finding it.
      Ray tracing off (2026-12-08, `VICTORY_RAY_TRACING=off`, every ray
      node test misses): wrec-42 593 -> 518 ms on the card (-75). The
      picture changes hard (14 dB): the interior loses its ray-traced
      shadowing and brightens; against the reference (refcmp, t036) the
      room is +3.0 stops with rays and +4.0 without, so the rays darken it
      the right way. A quality setting worth ~75 ms, with a large look
      change; now the setting `VICTORY_RAY_TRACING=off` (full by default).
      The ray-traced work is four submissions: 108 ms with rays, 34 ms
      without. A ray budget (2026-12-08: each ray tests at most n nodes,
      then misses; per-thread counter kept in a private global and reset
      when the ray's origin or direction changes) is no cheaper mode:
      n = 64 saves nothing (PSNR 37.5 dB against the presented picture);
      32 saves ~5 ms and its picture swings 15-37 dB between loops; 16
      saves ~17 ms at 14-16 dB; 8 and 4 save 54 and 71 ms at 14 dB, the
      rays-off picture. The rays need more than 32 nodes to find their
      hits; cutting them anywhere earlier is rays off. Dropped (not kept
      as a setting). A cheaper ray costs less per node test, not fewer
      nodes.
      The title's own settings file (`storage/settings/settings.xml` in the
      run's data folder; 2026-12-08, one 300 s world run each against two
      of main): `graphicsQualityPreset` 0 -> 1 and `fsrQuality` 2 -> 1 or
      3 left the frame within the runs' spread (window shot, GPU 305-440
      ms on main, 379-460 at 1, 406-487 at 3; the same sharpness in the
      captures). The console build sizes its scene by its own rules, not
      by these values: not a quality lever.
      wrec-44 by command (2026-12-08, `--timing detailed`): our passes
      lead the list (detiling 39.6 ms in 2,092 commands, recorded before
      changed rows; mesh records 19.2 in 4,482; argument clamps 9.7 in
      1,320), then 5552 27.7, f842 19.2, 82a2 16.0, f6e4 16.0, mesh 9b1c
      15.9, f22a 15.2; c42a is out of the top 20. Timestamps between
      commands overstate short ones: plain replays (5 loops each; the card
      over budget, 4.2 GB restored from files a loop, `--compare` out of
      memory) gave 686 and 784 ms for two runs of the frame as recorded and
      698 without detiling (within them); without the mesh records the card
      is lost (draws read stale records). Every costly title program runs
      on the drawing queue (the compute queue has 7 lists a frame): the
      console's async compute overlap is no lever here.
      Series S (`--console series-s`, 2026-12-08, one 300 s release run):
      743 ms against main's ~700-730, GPU 463. Both consoles make the same
      upscaler context, render 1280x720 to 1920x1080 output (the world's
      scene size does not follow the console model here): not a lever.
      Release builds (what players run; 2026-12-08, 300 s world runs,
      `cargo build --release -p victory --features scripted-keys`) had
      no copies in video memory: `vramcopy` was diagnostics-only, and
      every copy shaders use sat in system memory. With it in every
      build the release world frame went 1500 -> 917 ms (median of 21
      lines; the steady last eight 1234 -> 733, GPU 950 -> 458). Measure
      speed on release builds from here: diagnostics numbers carry their
      instrumentation.
      Detiling (our costliest program in w44, 38.8 ms in 2,092
      dispatches): elements of 8 and 16 bytes (compressed blocks) moved
      a thread an element in one load and store, not a thread a dword
      reading both tables for each (2026-12-08). Release run 934 ms
      median against the default's 783-867: within the spread; a replay
      plays the recorded dispatches, so it cannot time our own shader.
      One dispatch a texture instead of one a subresource (2026-12-08,
      wrec-42 `--timing detailed`: detiling 70.6 ms in 6,323 dispatches,
      most in runs of 5-16 behind one barrier, 3,590 under 5 us; each
      subresource a record the group found by binary search): 300
      textures of 256x256 with 9 mips in one list, 20.5 ms against 14.2
      ms for main (median of 7, release, by-hand timing test). Dispatches
      back to back with no barrier between them already overlap on the
      card; the per-thread record lookup costs more than they did. The
      detailed timing overstates short commands (a timestamp between
      each keeps them apart). Not kept. The test's bytes come from an
      upload heap (~7.5 GB/s of texels): detiling is the bus's time.
      Programs left out of wrec-42 one at a time (2026-12-08, replay
      `--compare --skip-shader`, the card over its memory budget so times
      are rough): 5552 (BVH refit) -76 ms at the rays-off picture (14 dB);
      aaf7 -16 ms at 55 dB, within the loops' own 50-62 dB; f6e4 -6.5;
      0709, 82a2, e457, f842 and mesh 9b1c within noise. With rays off,
      also leaving out the BVH builder's 5552, c42a and 3df6: 508 -> 474
      ms, faces lit evenly instead of the rays-off dark smear (30 dB
      between the two). Live (VICTORY_SKIP_PIPELINES, rays off) both runs
      crashed in the world's first lines (title reads of -1 and of an
      unmapped address): the title's CPU reads what the builder writes.
      Dropped. aaf7 on two more scenes: diner -26 ms, wrec-39 -4 ms; it
      shades the characters (wrec-39: the player's shirt, 36 dB between
      the two pictures). Not worth a quality setting: no costly program
      but the ray-traced ones is cheap to lose.
      Float forms (2026-12-08, after longroad's NVIDIA forms): the
      console's max/min, median and legacy product as the host's bare
      operations (inexact, timing only) take wrec-42 601 -> 574 ms. The
      exact share is not a lever: the GTX 1070's own FMax/FMin give the
      console's results on every edge case (signed zeros, denormals;
      checked against the model tables on the card, WARP's differ), and
      with them, plus the median of a value and two constants as a clamp
      and the legacy product by a constant of size at least 1 as a plain
      one plus +0 (both exact on the card and WARP), the frame moved
      -5.9, +8.4 and (order reversed) -4.4 ms: within the loops' spread.
      The rest of the 27 ms is the median's NaN rule and the product's
      zero test on values, which have no cheaper exact form. Dropped.
      Our own passes in the detailed run: argument clamps 28.7 ms (4,675
      commands), mesh records 13.3 (3,535), detiling 12.4 (594). The two
      longest single commands are indirect dispatches: be6c (214:349,
      2,223 groups of 8x16, 13.1 ms in the frame, 17.9 ms alone in `sim`)
      and f22a (211:399, 10.1 ms; it reaches title memory through the page
      table, so `sim` cannot time it). be6c has 431 exchanges between host
      waves, 862 group barriers; without them
      (`VICTORY_PROBE_EXCHANGE_BARRIERS=0`, checked 863 -> 5 barriers) it
      runs 16.3-17.0 ms alone: the barriers cost ~6%. 75 programs of the
      frame have more than 20 such barriers (up to 1,706).
      be6c is made in the form where both host halves follow the console
      wave through every branch (`structure::wave_flow`): ~400 branches on
      the 64-lane mask each need an exchange, and 8,293 of its ~11,600
      vector instructions are guarded by raw EXEC, each register write a
      `select(guard, new, old)` (24k selects, 23k ands, 24k bitcasts of its
      113k DXIL instructions). Without those selects (a timing-only probe,
      2026-12-06, not kept) be6c alone runs in ~8.8 ms against ~17.5 (three
      pairs). But no other costly program is made so: without the selects
      the next ones' DXIL shrinks 0-1.4% (be6c 5.4%), and over the whole
      frame wrong values change the work (+12 ms, picture 15 dB). So the
      form costs ~7 ms of the frame: not a lever.
      be6c is register-bound: Nsight 2025.4 (attached, no profiling)
      gives it 255 registers and 34,048 bytes of shared memory a group
      (the DXIL declares 536: the rest is the driver's spill, ~66 dwords a
      thread), so 8 warps an SM (12.5%); the console program uses 72
      VGPRs and ~100 SGPRs in 12,638 instructions, which become ~124k
      lines of DXIL. Loads 4 dwords wide in place of one (3,023 -> 1,100)
      change nothing (the driver joins them). The other costly programs
      are not register-bound: 3b90 22 registers (groups of 32), f842 80
      (16x16, 16 KB), e457 72, 0709 80, 5124 80, 90a0 64, caa7 56, aaf7
      31, mesh 7c7f 32; f22a 128 (groups of 32, 25%). So register
      pressure explains be6c (13 ms) and part of f22a (10 ms), not the
      frame's spread. Registers of a program: Nsight Graphics 2025.4's
      Frame Debugger on `replay <extract> --loops 100000 --present`
      (environment `NSIGHT_SUGGEST_GRAPHICS_CAPTURE=0`), Linked Programs,
      filter `pipeline <pso>`.
      Argument clamps: on wrec-41 leaving out their 4,675 dispatches
      (`--compare --skip-shader "argument clamp"`, barriers kept) takes
      the card from 486 to 461 ms (median of 5). 3,535 of them were
      emulated mesh calls, whose records the mesh converter now bounds and
      charges itself (merged 2026-12-06, gate `gate-mcf`, DRED off: frame
      902 against 916 ms, GPU 568 against 563, within noise; no
      regression). The other ~1,140 (indirect dispatches and draws) still
      clamp one call at a time: each indirect dispatch here follows a
      dispatch of the title's (its record pass), so they cannot be joined
      in a list as recorded.
- [ ] The frame's serial path, DRED off: ~28 waited submissions a frame,
      each prepared, run and copied back in turn. Copy-back's "title
      writes" ~85 ms; preparing's moves ~97 ms. The title's recording
      threads spend ~1.3 s of CPU a frame in our layer (binding tables
      ~930 ms, indirect calls ~880 ms) beside the GPU, not on that path.
- [ ] Lazy reads (pages disk loads left without bytes, read when a
      submission needs them): ~100-630 ms a frame while the world streams
      in, ~1.6-2.0 s on the first world frame, a few ms once settled;
      ~45,000-54,000 pages a 240 s run at ~0.16-0.18 ms each. Reading
      each load ahead into the system's file cache when the title asks
      for it (tried, one run against three): -15% at most, so not the
      disk. Next: split a page's time into file read, decode (compressed
      loads decode whole) and our own steps.
- [ ] Preparing: `frame-preparing-cost`.
- [ ] Recording (2026-12-07, GTX 1070, DRED off): the title's threads spend
      ~700-800 ms of CPU a frame in our layer on ~9,000 draws and
      dispatches (~84 us each), beside the card today but a floor once the
      card is fast; its memory traffic also slows the card (above). Of
      bind (~650 ms), `State::tables` ~600 ms: table entries ~115,000 a
      frame ~430 ms, fresh tables ~150 ms. Entries waited 170-290 ms a
      frame for the heap's made-slot lock (one per heap, every recording
      thread). Slots made from the record they hold are now read without
      it (`HostHeap::ready`, ~55,000 a frame), and table stamps are
      atomics (the slots step 60-90 -> 3 ms; merge gate gate-tables1:
      tables 643 against 685 ms a frame, frame within noise, no
      regression). Left under the lock a
      frame: ~35,000 slots made (the title writes new view records every
      frame; ~160 ms held, ~4.5 us each), ~25,000 table slots past the
      host's and ~22,000 of released views. Next: make the descriptor
      outside the lock, or keep host descriptors by the record's words
      across generations (`recording-cost` step 3, views created per
      frame). Ruled out (run same-1, 2026-12-07): of the ~35,000 made a
      frame, 160-330 get the view they held before (under 1%): the
      title writes other views into those slots, not the same ones
      again, so keeping descriptors by view saves nothing. Of the made
      ones' time, placed buffer views lead (~16,000 at ~5.4 us, its
      copy lookup `shadow::for_view` ~110 ms a frame over all buffer
      views, ~40 ms of it ~350 single-view copies); constants ~9,700 at
      ~2.3 us. All of it is on the title's threads, beside the card.
      Title buffers' lock (2026-12-07): lookups waited 58-88 ms a frame
      for it (copystat, summed over threads), most of them finding a copy
      made already. Read/write now, lookups shared (merge gate brw-1
      against conv-1, no regression): made-slot locks held 123-132
      against 190-290 ms a frame, waited 170-226 against 290-480,
      `for_view` ~98 against ~120; the frame within noise (title
      threads). Its lock still waits ~50-60 ms: writers (buffers
      registered and released, copies made, `let_go` walking every
      buffer) hold it; not timed apart.
- [x] Buffer refresh checks (2026-12-08): ~165,000 stale checks a frame,
      timed apart at ~20 ms (diagnostics, timer per check). A lock-free
      pre-check (the changed set's first and past-last page beside its
      count, `Tracked::any_changed` skipping the lock outside them):
      the last batch 35 and 34 ms against 30 ms on main (diag-bounds2/3
      against diag-main, 180 s), preparing alike. Most of the timed
      ~20 ms was the timer, or the asked ranges fall inside the bounds;
      not kept. The 0x800 (GPU-only) memory gets none of these checks.
- [x] Copies of single views (2026-12-08, `shadow::exact`, ~300 a
      frame at ~115 us each, ~35-40 ms): timed apart (runs exact-split1,
      -2, track-query1), placing the buffer ~10 us, the rest the new
      copy's watch, and of it `VirtualQuery` in `watch::runtime_memory`
      (~100 us a call: it sizes the region by walking the title's views'
      pages). The guard lock was not it (queuing registration changed
      nothing; reverted). Now the allocation's record answers where it
      settles it (`QueryVirtualMemoryInformation`, ~0.3 us; a view,
      private memory reserved or all committed), the query the rest:
      view copies ~40 -> ~5 ms a frame (by-alloc1, diagnostics). Release
      gate: one run hit the image+0x4f28e0f crash (`title-read-minus-one`
      family) after 6 lines, two reruns clean at 792 and 800 ms, preparing
      193 and 171: no regression; the gain is under the runs' spread.
      Commit checks (`texture::committed`, ~25-45 ms a frame in
      diagnostics): timed by the line that asked, nearly all of it is
      `draw::describe` (diagnostics only), so release builds never paid it.
      Title memory-to-memory copies now record buffer copies' step (the
      guarded copy, no kernel query first; lazy pages are copied where the
      check skipped the copy). Release gate: 774, 842 and 690 ms against
      733-767, no crash in three runs: no regression, no gain. One
      diagnostics run crashed once on a title read of never-committed
      memory at a new site (image+0xc3a70e, 7 lines into the world).
      Barriers and clamps (wrec-45, recorded from main: replays on the
      GTX 1070 run out of memory as recorded and lose the card without
      restoring, so timed on wrec-44): of ~4,300 unordered-access
      barriers a frame ~3,200 are the argument clamps' (one before, one
      after each of ~1,650); the mesh path's are ~300 since its batches.
      wrec-44 replay 674.6 ms; without the clamps' commands 675.4; without
      the barrier before a clamp that follows a lone indirect call (1,178
      of them, a timing edit) 674.4: neither costs anything now.
      Detiling changed rows only (2026-12-08): a subresource changed in
      part was filled, detiled and copied whole (~600 MB a log interval for
      ~170 MB changed). Now only the runs of rows its changed bytes reach:
      filled bytes ~70% -> ~22% of the uploaded textures' size (147 MB for
      123 MB changed; rows1, diagnostics). Release gate: one run hit the
      image+0x4f28e0f crash after 6 lines (`title-read-minus-one`), two
      reruns 700.0 and 699.9 ms (GPU 438 both) against 690-842 (GPU
      431-497): no regression.
