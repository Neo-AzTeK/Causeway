# fast-loop

Not a ranked problem: a task. Owner, 2026-12-02: results are too slow for the
time spent. Most of it goes to title runs: one question costs a five-minute
run, runs queue for the one GPU, a new build re-warms the pipeline cache, and
captures miss their frame because the world starts at a different frame per
run. Build the tools below so a question about one frame is answered offline
in seconds, then make sessions use them. Most useful first.

## Tools

1. [ ] World-frame replay (`frame-replay`): record the stable window shot,
       then the intake scene, on this machine, and check that the replay's
       picture equals the presented one. Blocked on memory while the capture
       is written (`laptop-memory`): stream it to disk, or record fewer
       resources (only those the frame reads).
2. [ ] Replay queries: for a buffer or target, which draw or dispatch last
       wrote it and which programs read it, with the range written. A mask
       that nothing writes cost several runs to find.
3. [ ] Replay with a pipeline-state or root-signature change, not only a
       retranslated shader (the sampler and depth fixes were both of that
       kind), and A/B two builds on one recording.
4. [ ] A scene library: one recording per scene we judge (window shot,
       intake, yard), each paired with its reference frames outside the
       repository; one command replays all of them and reports per scene.
5. [x] Reference compare in xtask (`cargo xtask refcmp`, `docs/debugging.md`):
       pick the closest reference frame, align it, and print brightness and
       colour per named region; the smoke digest gets a line per scene when
       `--refs`/`VICTORY_REF_DIR` names the reference folder. "Fixed" is a
       measured number. Not yet: the digest of a replay (item 1) calls it, and
       scenes other than the window shot have no regions file.
6. [x] Captures and target dumps counted from the world's first frame by
       default (world+N), so a run cannot miss its frame: smoke sets
       `VICTORY_CAPTURE_WORLD` (one in 10 for 2000 frames), the digest names
       the world's first frame. File names stay absolute.
7. [ ] A GPU queue (`cargo xtask queue`) in place of the lock folder:
       priorities, a quiet-machine check (other programs holding the GPU),
       and one gate pass that checks several branches against one main
       baseline.
8. [ ] An offline shader simulator kept in the repository: run one
       translated program on saved inputs (WARP or the GPU) and compare its
       output with the recorded one.

## Making sessions use them

- [x] `AGENTS.md` rule: a question about one frame starts with a replay or a
      library scene. A title run only for what replay cannot show (command
      translation, timing, memory, merge gates), with its reason in one line.
- [x] `cargo xtask smoke` refuses to start without `--why "<reason>"` and
      writes the reason into the digest; without `--gate` it ends the run
      120 s after the first world line (the world arrives ~70 s after launch
      and the window shot ~60 world frames later, so a two-minute cap from
      launch would never show it). `--world-lines` needs `--gate`.
- [ ] Session briefs name the scene recording, the replay commands and the
      reference-compare target a fix must reach.
- [ ] Each tool, once built, is documented in `docs/debugging.md` or
      `docs/replay.md` and named in the index of `AGENTS.md`.

## Order

1 first: everything else builds on a world recording. 5, 6 and the two
enforcement items are small and independent of it.
