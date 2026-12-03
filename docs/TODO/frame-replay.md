# Frame replay

Not a ranked problem. Tool: `docs/replay.md` (`VICTORY_RECORD`,
`victory replay`), ported from foxhound; it records the host D3D12 work, so
it replays our translation as it was and tests shader changes, not command
translation.

- [x] A pre-world frame restores exactly: `rec-6-capture` (f900), replay
      picture equal to the presented one. Reserved textures (the title's
      art, 862 of them) were recorded as back buffers with no contents until
      `CreateReservedResource`/`2` and `CreateCommittedResource3` were hooked.
- [x] A world frame on the Windows machine (GTX 1070): `wrec-10` (w12),
      replay picture equal to the presented one but for rounding (23,684
      pixels off by one level, PSNR 73.5 dB; `docs/replay.md`). Needed: heaps
      found by NVIDIA's tagged CPU handles, a heap rewritten between
      submissions in place of many big shader-visible ones, castable formats
      kept (capture version 2), unordered access clears recorded.
- [x] `wrec-11` (same command, presents 1442) replayed at PSNR 27.8 dB: the
      character matched, the stairs, railing and left wall were lit by the
      sky only (dark blue-grey instead of white). Found offline (2026-12-02):
      deterministic (3 loops equal), not waits (`--wait-all`, `--wait-lists`),
      not the merge (`--no-merge`), not the write watch (0 MB watched in
      both, as in wrec-10); the G-buffer agrees, the lighting dispatch
      (215:39) got no sun: shadow cascades 0..2 empty in the replay, and a
      texture it reads (#15880, 1280x720) all zero that nothing in the frame
      writes. The recorder left out lists of the compute and copy queues (the
      title's async work; wrec-11 had 2 such lists, "not recorded").
      Recording them as submissions of their own (replayed on the drawing
      queue) gave `wrec-12` (w12): PSNR 75.6 dB (3 loops: 71.6, 75.4, 75.6).
      Proven: the capture with the change replays at ~70+ dB. Not proven: that
      the lists were *the* cause (one capture each, other data: wrec-11 was
      not re-recorded with the old recorder, so there is no controlled pair),
      and the 3 loops differ in rounding only. Lists of both kinds are replayed
      on one queue, so their real overlap is not. A copy-kind list on the
      drawing queue gets implicit texture promotion: tested 2026-12-02 (a
      texture only a copy-queue list writes, `tests/replay.rs`, also with the
      debug layer): works, no fix needed.
- [x] wrec-11's cause, **undecided** (2026-12-02, `fast-loop-tests`). Captures
      did not say which queue a list ran on (`List.kind` was always direct);
      now the recorder stores it (`--listing` prints `kind`, 0 direct, 2
      compute, 3 copy) and `--skip-submission <n>,<n>` runs those submissions'
      barriers alone. Two new world captures, both with the 2 compute lists as
      submissions 4 and 9, neither the stairs scene: **wrec-13**
      (w12 = the "NINE MONTHS AGO" title card, blurred): whole 43.0 / 58.1 /
      64.6 / 70.3 dB over 4 loops in 2 runs, with `--skip-submission 4,9`
      71.8 / 58.2 / 42.7 / 54.8 dB, the shadow atlas (#8934) byte-identical
      both ways. **wrec-14** (w12 = another blurred intro shot, a hand and a
      lamp post): whole 28.3 / 27.9 / 23.7 dB, skipped 22.7 / 27.0 / 21.9 dB.
      So: (a) skipping the compute submissions changes nothing outside the
      loop noise on these two scenes, (b) wrec-14 replays at ~26 dB although
      its compute lists are recorded: recording them is **not sufficient** for
      a good replay, so "the missing compute lists were the cause of wrec-11"
      is at best partial (wrec-12's 75.6 dB may be the scene), not proven and
      not the only cause; (c) w12 landed on the stairs in wrec-10/11/12 but on
      other shots in wrec-13/14, so `world+N` does not name one scene per run
      (`VICTORY_CAPTURE_WORLD` counts frames, not scenes); (d) replay repeatability depends on the scene:
      wrec-13's loops spread 42 to 71 dB, wrec-12's 71 to 75. To decide: a
      capture of the stairs scene made with this recorder (w12 hit it 3 times
      of 5; a run that reaches the scene by picture, not by count), then
      `--skip-submission` on it; and what makes wrec-14 replay at 26 dB.
      What made wrec-14 replay at 26 dB (2026-12-03): title memory is opened
      in place as heaps, so the CPU and the card share it, and the recorder
      compared it before each submission only. A delta was the CPU's writes
      plus the real card's results of the submission before, by page; the
      replay's merge kept words its own card wrote (dropping CPU writes such
      as resets) and put the real run's results elsewhere (two runs mixed).
      Merge against `--no-merge` moved the arm and the background; wrec-14
      had 3.28M merge conflicts (wrec-12, a static shot, 1.33M at 74.6 dB).
      Fixed: the recorder looks again once each submission's work has run and
      keeps the card's writes apart (`card.bin`); CPU deltas are then exact to
      the word, and the replay puts them without the merge. wrec-15 (same
      shot as wrec-13) replays at 73.6 to 86.8 dB. wrec-11's own cause stays
      unproven (no controlled pair); it is closed as superseded.
- [x] The window shot (`wrec-19`, in the scene library) replays at 73.3 to
      74.3 dB, its refcmp stops the live frame's (2026-12-03). Two replay
      defects fixed: the CPU's writes of pooled upload pages went in at the
      frame's start (detile tables read past their buffer, card hung at
      `3:63`; `99233c16`), and our mesh record converter's root constants
      kept the live addresses of its buffers (indirect depth prepass drew
      garbage, walls missing, 6.5 dB; `8706b8d4`, `replay/play/rebase.rs`).
- [x] What the card writes differs from the recorded run in places:
      `--check-card` on wrec-15 finds 26% of the 2.65M words the card wrote
      to memory the CPU sees differ, from submission 6 on, in the same
      submissions and nearly the same counts on two checks (so mostly not
      order noise), largest in a 174 MB title buffer and in submission 129.
      The picture is not hurt (>= 73.6 dB). Find whether these are CPU writes
      made while the submission ran (the look after it takes them as the
      card's, by page) or inputs the replay lacks.
      wrec-22 (2026-12-03; `--check-card` now counts the words the replay's
      card left as before): 4.59M of 25.7M words differ (18%). 2.72M the
      replay's card did not touch, 2.66M of them in submission 1 alone (all
      of its differences, over 199 title memory sections): most likely CPU
      writes made while the first submission ran, after the capture's first
      long look (5.8 s), kept as the card's; the replay then lacks them as
      CPU input. The other 1.87M (submissions 49, 135, 141; the same 229K
      words in three buffers in 49, a copy) the replay's card wrote with
      other values. Submission 1 (2026-12-03, `02ac892f`): two UAV
      barriers, no work: its 2.66M words were the CPU's, written while it
      ran. The replay now moves the card writes of a submission that writes
      nothing to the CPU's (55 MB; 102.5 dB), and the recorder no longer
      counts UAV views as written by a submission that runs no shader.
      After: 1.92M of 11.85M words differ, 56K left as before, and none that
      no command may write (`--check-card` checks by heap memory; work that
      binds the written-pages marks may write anything). Left: submission
      49's 1.1M words (title shaders writing by title address; the same
      229K words through three placed buffers over one heap), which its
      card writes with other values: find its first input that differs.
      Checked on a new capture, wrec-23 (w12, recorder with the fix):
      replay equal to the presented picture (inf dB, 3 loops alike, 360 ms
      a loop); card.bin 57 MB (wrec-22: 98); nothing differs before
      submission 6; 2.99M of 14.96M words differ, 115K left as before, none
      that no command may write; 2.19M of them in submission 48 (as 49 in
      wrec-22).
      Closed (2026-12-03): the rest is the title's appends through atomic
      counters. Submission 48's shaders (`5279ae36796c31fc`,
      `f6e47efa50226beb`) reserve output slots with `buffer_atomic_add` /
      `global_atomic_add` returning the slot; 136's (`aab1b3c7248ee5de`)
      packs (x, y, z) and appends it the same way (slot 0 holds z=6 in the
      recorded run, z=8 in the replay). `--diverge --lists 56`: identical
      runs from the same memory differ from command 294 on, on our card too;
      two `--check-card` runs give other counts in 26 of 28 submissions.
      `--check-card` now counts moved words (recorded values the replay wrote
      elsewhere in the buffer): 2.67M of 2.99M; ~312K of the 315K left are
      in submission 48 (values computed from the appended entries). Not a
      replay defect; the picture is equal (inf dB).
- [x] The look after each submission compares all the parts the submission
      read, by page, without write watch: wrec-15's capture took 95 s, 85 s
      of it comparing (1.7 TB over 209 looks). Compare only what a
      submission can write (its UAV views, copy destinations): done in
      `f5bc3405`; it saves nothing on a world frame. wrec-21 (w12, the look
      line now gives the looks after submissions apart, `1e8070eb`): each
      look, before and after, compares ~7.6 GB, almost all the title's
      memory, 0.67 s a look pair: the UAV descriptors of the bindless heaps
      count as writable for every submission and cover nearly all of it.
      Narrowing needs what each submission's shaders can reach (its root
      tables and the DXIL's handle ranges, as `--reach` does offline).
      `VICTORY_IN_PLACE_POOLS=1` gave 0 MB under write watch: the memory
      compared is not in those pools. wrec-20 and wrec-21 were cut by
      smoke's 120 s world cap mid-capture (fixed: a run with
      `VICTORY_RECORD` gets all of `--seconds`, `36539d3d`). With it,
      wrec-22 (w12) was captured in 153.7 s: 227 looks, 148 s comparing
      (70.5 s of it after submissions); replay 101.8 dB, 325 ms a loop.
      With no look after a submission that runs no shader (`02ac892f`),
      wrec-23 took 107.2 s: 224 looks, 102 s comparing, 22.7 s after
      submissions. The look before each submission (~79 s, ~7.6 GB each)
      is what is left.
      Tried (2026-12-03, reverted `c40ff305`): `crate::watch` trackers over
      the title memory the recorder compares, to compare only blocks the
      CPU wrote. Those sections are physical-page views: `VirtualProtect`
      fails on them, so `protect` falls back to a `VirtualQuery` per 64 KiB
      block, over 20 s for 7.6 GB, and the title's watchdog ended the
      capture (wrec-24, 25, 26; `VICTORY_STACKS` put the recorder in
      `watch::protect` < `VirtualQuery` in all 5 dumps). Neither guards nor
      the system's write watch see CPU writes there. The look is at memory
      bandwidth: 1,714 GB in 79.4 s on wrec-23, read twice (live and kept),
      ~43 GB/s with 6 threads on dual-channel DDR5-4800. Left, if capture
      time matters: a 64-bit hash per 4 KiB page of what is kept (xxh3, not
      a linear sum: two top-bit flips cancel in one), reading the kept copy
      only where the live page's hash differs; about half the traffic,
      perhaps ~107 s to ~75 s a world frame.
      Done (`e7e7e6b6`): offline 1 GiB, 1% changed, 25.9 GB/s compared
      without, 50.2 with hashes on 12 threads (`compare_speed`). wrec-27
      (w12): captured in 62.9 s (wrec-23: 107.2), 55.9 s comparing at 38
      GB/s; replay 83.5 / 61.5 / 61.5 dB (the loops differ among themselves:
      the card's), `--check-card` 2.09M of 2.36M differing words moved.
      Seen there, not from the hashes: 45K words no command of their
      submission may write (submissions 9 and 14, which run work), left as
      before by the replay's card: CPU writes the look after took for the
      card's. Done: the replay moves any page of a card write no command of
      its submission may write (by heap memory, `card::writable`); wrec-27
      `--check-card`: no command may write 45.5K → 0 words, left as before
      222K → 180K; replay 83.7 / 61.5 / 61.5 dB; load time unchanged.
      Closed (2026-12-03): captures take ~63 s a world frame, and the hold
      (watchdog item below) lets them take what they need: 4 of 4 whole.
      What is left, the look before each submission over ~7.6 GB, needs
      what each submission's shaders can reach; translated shaders pick
      heap views by indices computed at run time (page-table loads:
      `createHandleFromHeap(%31)`, 898 such handles against 149 fixed
      bindings in a ped garment compute shader under `dxc -dumpbin`), so
      no reading of the DXIL narrows it.
- [x] 2 of 5 captures (wrec-7, wrec-9; also wrec-13, wrec-24..26) had the
      title end itself (+0x23cf683, its watchdog) ~30 s after the capture
      began. Found (2026-12-03): the capture's first submission (card
      contents and the first look, 9 to 12 s on good runs, over 20 s on the
      failed ones) came with no hold in force: wrec-28 logged "0 holds" as
      it started, right at the present, not through `Host::submit`. On the
      good runs the one lengthened sleep began exactly when that first look
      ended. "No sleep lengthened" was no evidence: a sleep is logged when
      it ends, and the title ended mid-sleep. Fixed: the recorder's own work
      (`snap::submit`, its look after, `present`) holds, whoever submits;
      a sleep is logged as it starts being lengthened too. wrec-28 (w12):
      the sleep lengthened from 6 s in (the 5 s grace), 59.6 s in all,
      capture whole in 65.3 s. wrec-29, 30, 31 (w12) alike: 4 of 4 whole
      (62.4 to 65.4 s, sleeps lengthened 56.6 to 59.8 s), each starting
      with 0 holds 0.0 s after a present. Which path sends that first
      submission is not known: in wrec-31 it is one recorded list of one
      global UAV barrier (`--listing 0..1`), sent outside `Host::submit`.
      Found (2026-12-03): the swap chain's `Present` sends it. The "capture
      starts" line now carries our frames of the stack; on pre-1 (f900) and
      wrec-32 (w12), both whole: `snap::submit < record::execute <
      Host::present < queue::present`, the rest D3D and driver frames.
      `VICTORY_RECORD_LIMIT_S` now has no limit when unset (was 20 s, to beat
      the watchdog); smoke's disk check runs only when it is set.
- [x] `UpdateTileMappings` on the queue is not recorded (6 to 19 calls in a
      world frame; 11 in wrec-12). Known limit, not a defect (2026-12-03):
      the recorder makes every reserved resource again as a committed one
      and fills it from the capture, so a mapping changed during the frame
      has nothing to change in the replay; not seen in any picture (wrec-12
      75.6 dB, wrec-19 73.6 dB). It would matter only for a question about
      tile mapping itself, or a frame that reads a tile it maps mid-frame
      before writing it: record it then.
- [x] Lists live across frames here: without `VICTORY_RECORD_ALWAYS=1` no
      frame had all its lists recorded within 80 frames. It is the default
      now (2026-12-03; `VICTORY_RECORD_ALWAYS=0` turns it off): every world
      capture since wrec-10 used it, and only runs that record pay for it.
      Its cost on the frame rate before a capture is not measured.
- [x] The title-boundary recorder (branch `frame-record`) is lost: no ref or
      object left in this clone. Closed as not needed (2026-12-03): every
      frame question so far was answered at the host level; rebuild it only
      if one needs command translation rerun.
- [x] The window shot's replay (wrec-19) needed 8.1 GB of the card's memory
      for a 7 GB budget. Fixed (`173f92f6`): committed textures that no
      command, heap view or present names are not made (6977, ~3.2 GB);
      6628 MB now, loops 1.12 s, 73.2 to 74.2 dB (`--all-resources` makes
      them all, as a control). Left: with restore copies 18,365 resources are
      read from the capture's files each loop (restore only what a loop
      changes, if loop time matters).
- [x] Loops of one replay differed: wrec-27 83.7 / 61.5 / 61.5 dB, loops
      2 on always 61.5. `--check-restore` (2026-12-03) named 765
      subresources that a run and the restore did not put back, all of
      committed textures made during the frame, with no contents in the
      capture, written by the frame's copies, and restored from the
      capture's files (172 resources had no room for copies): the files
      put back what they hold and left the rest as the first loop wrote
      it. Fixed: such subresources are zeroed, as made. 0 differ on
      wrec-27, wrec-12, wrec-19; wrec-27 loops 82.9 / 84.6 / 84.5 / 80.5 /
      83.3 dB. What is left is the card's: `--diverge 3` from the same
      memory finds the title's appends through atomic counters first
      (submission 6, list 6, command 28, compute `1c4b3c0547e3e6fa`: the
      same values in another order), as on wrec-10.
- [x] Limits of the replay's tools, each worth fixing when a question hits it:
      `--writers`/`--readers` answer a whole buffer bound as a root view by
      the view's range (`--measured` says which bytes changed; reading the
      DXIL's handle indices would narrow bindless access); `--extract` takes what bindless shaders may pick by slot
      distance (`--reach`; a lighting dispatch needs 490 MB) and one command
      per folder.
      Closed (2026-12-03): the DXIL cannot narrow either. Translated
      shaders reach memory through the page table and pick heap views by
      indices loaded at run time (see the capture-time item), and root-view
      offsets are computed in registers; `--measured` (bytes a run changed)
      and `--reach` stay the answers. `--extract` takes several commands in
      one run (`--extract` is repeatable, one folder each, by design: each
      is its own `sim` input).
      Done (2026-12-03): `--missing` was dominated by our own passes' root
      views (clamp budget, detiling output, converter lost word, clamp
      arguments written through bindless slots): each is now read as its
      shader does, and reads of a view's range are split near / further on.
      wrec-10, 11, 12, 14, 19, 22, 27, 28, 31: 0 reads missing (were 54 on
      wrec-11, 96 on wrec-14, 89 on wrec-27, all ours).
      Done (2026-12-03): `--pixel ... --primitives <list>:<command>[:<n>]`
      runs a direct draw of a list topology in pieces of n primitives, each
      named. wrec-19 point 640,400 of 1280x720: 244:957 changes it through
      primitive 423 alone, 241:135 through primitives 256..511; the values
      are those of the uncut run.
      Done (2026-12-03): experiments for some draws alone. `--arg
      <list>:<from>[..<to>]:c<param>[<offset>]=<v>,t<param>=<slot>` sets root
      constants or a table's slot for those commands and puts the list's back
      after; `--pso <sel>@<list>:<from>[..<to>]:...` binds an edited copy of
      the pipeline for those draws. Checked on wrec-19 (docs/replay.md). Root
      views (addresses) are still not editable.
      Done (2026-12-03): the argument clamp and the mesh record converter
      have bounds checks next to their shaders (`indirect::outside`,
      `mesh::outside`), which `--missing` lists and the replay applies as
      for detiling; wrec-19, 27, 31: none outside. Found meanwhile:
      `--skip-clamps` (foxhound's, for a clamp writing a scratch buffer)
      took the mesh converter's commands view for a clamp's scratch and
      lost the card on wrec-19; it now finds no clamp on our captures (ours
      clamps in place) and stops with that reason. Skipping an in-place
      clamp is not offered.
      Seen meanwhile: `cargo xtask scenes` failed wrec-19 once on its floor
      (loops 74.6 / 68.3 / 74.1 dB); 5 loops on the build before the change
      gave 71.7 to 74.1, after it 73.5 to 74.4: the loops' spread, which
      can reach under the 70 dB floor.
