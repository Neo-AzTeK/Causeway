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
       presented picture but for rounding (`docs/replay.md`, saved scenes);
       a second recording of it does not yet (27.8 dB).
       Left: the stable window shot (w95) and the intake scene are past what
       a 300 s run reaches here; a capture takes ~52 s and 2 of 5 had the
       title end itself.
2. [ ] Replay queries: for a buffer or target, which draw or dispatch last
       wrote it and which programs read it, with the range written. A mask
       that nothing writes cost several runs to find.
3. [ ] Replay with a pipeline-state or root-signature change, not only a
       retranslated shader (the sampler and depth fixes were both of that
       kind), and A/B two builds on one recording.
4. [ ] A scene library: one recording per scene we judge (window shot,
       intake, yard), each paired with its reference frames outside the
       repository; one command replays all of them and reports per scene.
5. [ ] Reference compare in xtask: pick the closest reference frame, align
       it, and print brightness and colour per named region in the digest of
       every run and replay. "Fixed" becomes a measured number. Today it is a
       script run by hand outside the repository.
6. [ ] Captures and target dumps counted from the world's first frame by
       default (world+N), so a run cannot miss its frame.
7. [ ] A GPU queue (`cargo xtask queue`) in place of the lock folder:
       priorities, a quiet-machine check (other programs holding the GPU),
       and one gate pass that checks several branches against one main
       baseline.
8. [ ] An offline shader simulator kept in the repository: run one
       translated program on saved inputs (WARP or the GPU) and compare its
       output with the recorded one.

## Making sessions use them

- [ ] `AGENTS.md` rule: a question about one frame starts with a replay or a
      library scene. A title run only for what replay cannot show (command
      translation, timing, memory, merge gates), with its reason in one line.
- [ ] `cargo xtask smoke` refuses to start without `--why "<reason>"` and
      writes the reason into the digest; without `--gate` it refuses runs
      longer than two minutes.
- [ ] Session briefs name the scene recording, the replay commands and the
      reference-compare target a fix must reach.
- [ ] Each tool, once built, is documented in `docs/debugging.md` or
      `docs/replay.md` and named in the index of `AGENTS.md`.

## Order

1 first: everything else builds on a world recording. 5, 6 and the two
enforcement items are small and independent of it.
