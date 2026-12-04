# Replay tool upkeep

Not a ranked problem.

- [x] `picked-shaders` is translated once and never again: after a
      translator change it still holds the old translations. Done
      (2026-12-04): a build whose hash is not the folder's `done` translates
      into its own `picked-shaders-<build>` beside the capture and leaves
      the other build's folder as it is (`picked::folder`, followed by
      `picked.txt`'s key). Old folders stay beside the capture; the new
      one's `pipelines.cache` starts empty, so the first `--picked` of a
      build pays the marking pipelines again. Not tried on a capture yet
      (the retranslation path; the folder choice is unit-tested).
      Captures with an empty `done` (wrec-12, 19, 35, 38) retranslate.
- [ ] The driver's own shader cache keeps none of the marking shaders'
      pipelines (two loads compiled them alike; `docs/replay.md`): only the
      replay's libraries save that. Why, and whether it holds for
      the title's own pipelines in a run, is not known.
