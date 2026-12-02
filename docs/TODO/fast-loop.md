# fast-loop

Not a ranked problem: a task. Owner, 2026-12-02: results are too slow for the
time spent. Most of it goes to title runs: one question costs a five-minute
run, runs queue for the one GPU, a new build re-warms the pipeline cache, and
captures miss their frame because the world starts at a different frame per
run. Build the tools below so a question about one frame is answered offline
in seconds, then make sessions use them. Most useful first.

## Tools

1. [ ] World-frame replay (`frame-replay`): a world frame (w12, an early
       world shot) is saved on the Windows machine and replays equal to the
       presented picture but for rounding (`docs/replay.md`, saved scenes):
       wrec-10 73.5 dB, wrec-12 75.6 dB. wrec-11 (27.8 dB) was a recording
       that lacked the compute-queue lists; recorded since. Cause
       **undecided** (2026-12-02): a replay with those 2 submissions left out
       (`--skip-submission`, captures now carry each list's queue kind) was
       tried on wrec-13 and wrec-14, which are not the stairs scene: no change
       beyond noise, and wrec-14 replays at ~26 dB although it has them, so the
       lists are not sufficient; see `frame-replay.md` for the numbers.
       Replay noise depends on the scene (wrec-13 loops 42-71 dB).
       Left: the stable window shot (w95) and the intake scene are past what
       a 300 s run reaches here; a capture takes ~52 s and 2 of 5 had the
       title end itself. A 300 s run on a warm cache now reaches 31 to 42
       world lines at 0.3 to 0.6 fps (no device removed): the compute loop
       limit of 512 took the 3 s dispatches that ended main's runs in a driver
       timeout (`memory-misses.md`); main's frame took 4.1 s on the card, the
       branch's 1.0 s.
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
       `queue gate` is unit-tested for its plan, not yet run end to end.
8. [x] An offline shader simulator kept in the repository: run one
       translated program on saved inputs (WARP or the GPU) and compare its
       output with the recorded one. `victory replay --extract <list>:<command>`
       and `victory sim <folder>` (docs/replay.md, "One command alone").
       Left: the extract walks what bindless shaders may pick only by slot
       distance (`--reach`), so a lighting dispatch needs 490 MB of inputs
       and the recorded output carries the replay's own noise (use
       `--make-baseline`); no pixel-level debugging of a draw (which
       primitive, which instance); one command per folder (no sequences).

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
