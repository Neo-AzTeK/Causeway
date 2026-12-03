# fast-loop

Not a ranked problem: a task. Owner, 2026-12-02: results are too slow for the
time spent. Most of it goes to title runs: one question costs a five-minute
run, runs queue for the one GPU, a new build re-warms the pipeline cache, and
captures miss their frame because the world starts at a different frame per
run. Build the tools below so a question about one frame is answered offline
in seconds, then make sessions use them. Most useful first.

## Tools

1. [x] World-frame replay (`frame-replay`): a world frame (w12, an early
       world shot) is saved on the Windows machine and replays equal to the
       presented picture but for rounding (`docs/replay.md`, saved scenes):
       wrec-10 73.5 dB, wrec-12 75.6 dB, and since the recorder keeps the
       card's writes apart (`card.bin`, 2026-12-03) a moving shot too: wrec-15
       (the "NINE MONTHS AGO" fade, the shot wrec-13 was) 73.6 / 79.4 / 86.8 dB
       over 3 loops, where wrec-13 gave 42 to 70. Cause of the bad replays
       (wrec-14 ~26 dB, wrec-13's spread): title memory is the card's too
       (heaps opened over it), and the recorder compared it before each
       submission only, so a delta held the CPU's writes and the real card's
       results by page, and the replay's merge guessed which words were whose
       (`frame-replay.md`). Older captures (wrec-10 to 14) still merge.
       Left elsewhere: the window shot (w95) and the intake scene are past a
       300 s run (`scene-library-gaps.md`); what the card writes still
       differs from the recorded run in places (`frame-replay.md`).
   - [ ] The final test, the window shot live and replayed (2026-12-03): the
       shot is recorded (`wrec-19`, presents ~1469, 38041 resources, 5.7 GB
       of the card's memory, 0 submissions not waited for; picked by its
       picture: a watcher scores each saved world frame against an earlier
       window frame and writes the recorder's `go` file), but it does not
       replay. Recording it needed the capture to make what its copies read
       resident: the host makes textures not resident until a draw reaches
       them, and copying one hung the card (wrec-16 to 18, 0x887A0006). The
       replay hangs the card at `3:63`, a host detile dispatch (pipeline 8781,
       breadcrumb 33 of 144, no page fault), with or without restore copies
       and with buffers in the PC's memory; without that list
       (`--skip-submission 3`) it plays but draws 6.5 dB from the presented
       picture: at the left wall (`--pixel 400,900`) the G-buffer has the
       wall (albedo .12, draw `112:1292`) but the depth is 0 (far) after
       `105:8`, so the lighting gives it sky light. The replay does not fit
       the card with restore copies (17127 refused): `--no-restore`.
       Cause of the `3:63` hang found offline (2026-12-03, `--missing`, no
       GPU): the replay put the CPU's writes of pooled upload pages (detile
       tables of several textures in one buffer) in at the frame's start, so
       a later texture's tables stood under `3:63`'s; with the frame's last
       bytes `3:63` reads row word 25 = `0xffffffff` (to `0x1fffffa0e` in a
       `0x80000` buffer) and 6 more detile dispatches of submission 3 run
       past their input. Fixed in `99233c16` (each such write at its own
       submission, unit test): all 121 detile dispatches then stay inside
       (2 have column word 0 not in the capture, most likely an unchanged
       zero). Proven on the card the same day: `--no-restore --loops 3`
       plays all three loops (2.4 s a frame, 8124 MB of the card's memory
       for a budget of 7075, so the system moves some to the PC's), no
       dispatch run with no groups. The picture is still 6.5 dB, as with
       `--skip-submission 3`: the walls and the ceiling are not there (the
       sky shows through them), the hair and the back are in pieces, the
       window and the posters are right. Narrowed the same day (5 more
       card replays): the depth target `#2667` (f19, 1280x720) is cleared
       at `21:1540` and the depth prepass then writes only the yard, the
       people outside and spiky pieces of the girl (after list 21, 86%
       still zero; before `105:8`, 77%): no wall, no bunk, no body. `105:8`
       copies it to `#8005`, so the wall reads as sky. The wall's G-buffer
       draw `112:1292` does draw it. The prepass of list 21 is 463 indirect
       mesh draws (pso 11944, mesh `2cdb0c5a958f7384`, our mesh emulation:
       a converter dispatch, pso 15565, then ExecuteIndirect); lists 73-108
       are direct ones. Not the cause: missing memory (`--missing` finds
       nothing the prepass reads unrecorded once CPU-seen zero pages count),
       the replay's residency (it makes every resource resident), the CPU
       writes `card.bin` took for the card's (fixed, still 6.5 dB), this
       branch (wrec-12 replays at 72.6 dB with it). `--check-card` against
       wrec-15 as a baseline (ordering noise in the big title buffer):
       divergences proper to wrec-19 are at submission 23 (`#2806`, `#2807`,
       30,668 words), and maybe 19 (`#2686`).
       Cause found and fixed (2026-12-03, replay only): our mesh record
       converter (`mesh::convert`) takes the GPU addresses of the mesh
       scratch and the group base table as root constants. The capture
       kept the live addresses; the replay makes those buffers elsewhere,
       so the emulated mesh dispatches wrote their vertices wherever the
       old addresses fell, and the indirect prepass drew from garbage. The
       replay now rewrites them (`replay/play/rebase.rs`; host names the
       converter `victory: mesh records` and the table `mesh group bases`;
       older captures: the converter by its code, the table as the upload
       buffer of its size made next after the scratch). wrec-19 with
       restore, 3 loops: 73.3 / 74.3 / 73.6 dB from the presented picture
       (walls, ceiling, hair, back right), 1.17 s a frame on the card
       (was 2.3 s); `--no-restore`: first loop 72.1 dB, later loops drift
       (26 dB) since nothing is put back. Not the live game's problem: live
       the constants are right. Left: record wrec-19 in the scene library
       (`cargo xtask scenes`), and merge the branch through the gate.
2. [x] Replay queries (`docs/replay.md`, "What writes it, what reads it"):
       `--writers <res>[.<sub>][:<from>..<to>]` and `--readers`, `--before
       <list>:<command>` for the last one before a command, from the capture
       alone (copies, clears, resolves, CPU deltas exactly; draws and
       dispatches by root views, table ranges, targets, index/vertex/indirect
       buffers, with the view's range and a certainty tag), and `--measured`
       (a copy of the range around each candidate, says which changed bytes).
       "Nothing writes it" is answered with the views of it in the heaps.
       Tested on a small program (`tests/replay_state.rs`) and on a real
       world frame (wrec-11, 2026-12-02): `--writers` of a target listed
       exactly the draws the `--pixel` chain showed (plus one the texel did
       not hit); `--writers`/`--measured` of a buffer range named the last
       writer and showed no byte changed; correct, but coarse where a buffer
       is bound whole as a UAV root view (the answer is the view's range),
       and it answers "all zero at the start" for an input nothing writes
       (it cannot say whether the real frame had content). Static answers
       take ~0.1 s. Left: what a shader
       really touches inside a view's range is only known by `--measured`
       (reading the DXIL's handle indices would narrow bindless access);
       measured mode is of buffers (textures: `--pixel`, `--images`).
3. [x] Replay with state changed (`docs/replay.md`, "Experiments with state"):
       `--pso <pipeline>:<field>=<value>` (depth/stencil, blend, rasterizer,
       sample mask, DSV format), `--root` (flags, static samplers),
       `--sampler` (sampler descriptors by slot), applied where the replay
       makes the object; `--compare --diff-targets` reports each written
       target as a difference, also for two shader folders (`--shaders`,
       `--shaders-b`, i.e. two builds' `--retranslate` output). `--compare`
       now reports the first run's own picture (it used the second's).
       Left: root signature parameters (tables, root views) are not editable;
       an edit applies to every draw of a pipeline (not one draw); the
       newer depth/rasterizer forms are only partly editable; command
       translation differences still need a new recording.
4. [x] A scene library (`cargo xtask scenes`, `docs/replay.md`): a manifest
       outside the repository lists each scene (capture, presented picture,
       reference scene, PSNR floor, refcmp stops per region); one command
       replays them through the GPU queue and prints load time, ms on the
       card, PSNR, refcmp per region and pass/fail; exits non-zero below a
       floor; `--shaders` judges one change on all scenes. Scenes: wrec-12
       and wrec-10 (both paired with the `window` reference, closest picture
       t072, but they are an early world shot, not the window shot: ~4-5
       stops brighter than the footage, structure 0.67, so the pairing is the
       closest available, not proven the same shot). Left: `w95` (window
       shot) and `intake` are listed as `missing` (not reachable in 300 s
       here); no regions file or references for the intake or yard scenes;
       region floors are regression floors, not the footage's values.
5. [x] Reference compare in xtask (`cargo xtask refcmp`, `docs/debugging.md`):
       pick the closest reference frame, align it, and print brightness and
       colour per named region; the smoke digest gets a line per scene when
       `--refs`/`VICTORY_REF_DIR` names the reference folder. "Fixed" is a
       measured number. `cargo xtask refcmp <folder>/replay.png --refs ...` already
       takes a replay's picture (checked on wrec-12: matched the window scene,
       regions 4-5 stops brighter than the footage). `cargo xtask scenes` is the
       replay digest that calls it. Not yet: scenes other than the window shot have no regions file.
6. [x] Captures and target dumps counted from the world's first frame by
       default (world+N), so a run cannot miss its frame: smoke sets
       `VICTORY_CAPTURE_WORLD` (one in 10 for 2000 frames), the digest names
       the world's first frame. File names stay absolute. Limit found
       2026-12-02: the count names a frame, not a scene: `w12` was the stairs
       in wrec-10/11/12 but the "NINE MONTHS AGO" card in wrec-13 and a blurred
       hand shot in wrec-14 (game time runs with real time, and a run's frames
       are 0.2-0.8 fps), so a capture of a given scene needs a picture check.
7. [x] A GPU queue (`cargo xtask queue`, `docs/debugging.md`): smoke and
       alone queue by priority (gate, owner, experiment; FIFO within), the
       reason a request waits is shown by `queue`, dead requests are taken
       over, `queue gate` runs one baseline for several branches. Not yet:
       the outside runner does not pass priorities per request (it can set
       `CAUSEWAY_QUEUE_PRIORITY`); an older xtask can still take the lock
       between queued runs; the memory check only applies with `--quiet`;
       `queue gate` is unit-tested for its plan and has been run end to end
       (2026-12-02, `fast-loop-tests`) but has **not yet produced a verdict**.
       The first run found a defect in the command, fixed (499b7c16): the
       baseline commit's own `xtask smoke` had no `--gate`/`--why`, so the
       gate now builds each ref's diagnostics build in its worktree and runs
       the current checkout's `smoke --gate --exe-victory <that build>`; a
       `VICTORY_CACHE_DIR=<seed>` among the smoke arguments is copied per
       run. Attempts (main 4305a2e9/499b7c16 against `6a8d7d24`, 300 s, quiet
       machine each time: 25 GB free of 32 GB RAM, 51 GB virtual at launch):
       (1) 15:07, 7.5 min: baseline smoke refused (old xtask); main ran to
       the end (41 world lines, 0.8 fps, cold cache); `compare` had no
       baseline. (2) 15:20, 18 min (2 builds, 2 cache copies, 2 runs), seed
       cache `cache-check1`: **both runs ended in "host GPU device removed"
       0x887a0005**: baseline at 14:29:02Z after submission 4529 (5 warm-up
       lines), main at 14:38:27Z after submission 5743 (25 world lines, 0.3
       fps, 2190 ms GPU per frame against ~900 cold); `compare`: "cannot
       judge: no baseline has 3 steady world lines" (its `detail_pct`
       "REGRESSION" is the dead baseline). (3) 15:39, 4 min, empty cache per
       run: baseline again crashed 0x887a0005 at 14:41:48Z, 3 world lines in
       ("a host command list did not close: a command recorded into it was
       invalid", host GPU failure); main's smoke was then refused by
       `--quiet` ("the machine is busy: rustc.exe": another session built
       meanwhile, and the baseline run's own load line said MACHINE BUSY, 19%
       other processes). (4) a plain `cargo xtask smoke --gate` of main (no
       `queue gate`), 15:43: reached the world, 32 world lines, no device
       removal, ran its 300 s (0.4 fps, 2366 ms/frame, GPU 1715 ms). So main
       runs on this machine; the device removals were in the baseline
       `6a8d7d24` (attempts 2 and 3, a command-list fault in 3) and in main
       with the foreign seed cache (attempt 2), and no regression is shown or
       excluded by any of it. Known defects left: the digest/`run.txt` of a
       gate run names the commit of the checkout that ran `smoke`, not of the
       build it ran (a baseline run says `499b7c16`); other sessions' builds
       break `--quiet` runs (the queue only orders GPU runs, not builds).
       To get the verdict: a baseline that does not die (try a commit
       between `6a8d7d24` and today's merges), a seed cache made by the
       build under test or none, and no builds from other sessions meanwhile.
8. [x] An offline shader simulator kept in the repository: run one
       translated program on saved inputs (WARP or the GPU) and compare its
       output with the recorded one. `victory replay --extract <list>:<command>`
       and `victory sim <folder>` (docs/replay.md, "One command alone").
       Left: the extract walks what bindless shaders may pick only by slot
       distance (`--reach`), so a lighting dispatch needs 490 MB of inputs
       and the recorded output carries the replay's own noise (use
       `--make-baseline`); no pixel-level debugging of a draw (which
       primitive, which instance); one command per folder (no sequences).

9. [x] Missing memory and our passes' bounds, offline (`victory replay
       <folder> --missing`, docs/replay.md "What the capture lacks"), ~2 s:
       the reads whose bytes the capture never held (no contents, no CPU
       write, no earlier writer), by resource then in order; and every
       detile dispatch checked against its tables' bytes at its submission
       (`detile::outside`). A replay runs a detile dispatch that would reach
       outside its buffers with no groups instead of hanging the card
       (`--keep-outside`: as recorded). Also fixed: `--readers` over-counted
       a copy from a block-compressed layout (texel rows taken for block
       rows). Left: the read list is dominated by root views (to the
       buffer's end: 11,524 of 11,552 on wrec-19), so only the exact lines
       and the per-resource ranges are sharp; only the detile pass has a
       bounds contract so far (other passes of ours: give each one an
       `outside` next to its shader the same way); a word the CPU never
       changed from the recorder's first look is "not in the capture".

## Making sessions use them

- [x] `AGENTS.md` rule: a question about one frame starts with a replay or a
      library scene. A title run only for what replay cannot show (command
      translation, timing, memory, merge gates), with its reason in one line.
- [x] `cargo xtask smoke` refuses to start without `--why "<reason>"` and
      writes the reason into the digest; without `--gate` it ends the run
      120 s after the first world line (the world arrives ~70 s after launch
      and the window shot ~60 world frames later, so a two-minute cap from
      launch would never show it). `--world-lines` needs `--gate`.
- [x] Session briefs name the scene recording, the replay commands and the
      reference-compare target a fix must reach (`AGENTS.md` owner rules).
- [x] Each tool, once built, is documented in `docs/debugging.md` or
      `docs/replay.md` and named in the index of `AGENTS.md` (queue, replay,
      extract/sim, scenes, refcmp).

## Order

1 first: everything else builds on a world recording. 5, 6 and the two
enforcement items are small and independent of it.
