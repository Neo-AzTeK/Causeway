# Replay tool upkeep

Not a ranked problem.

- [ ] `picked-shaders` is translated once and never again: after a translator
      change it still holds the old translations (its `done` names the build
      that made it; an older one is empty). Translate again
      into a new folder when `done` names another build, without removing a
      folder that a running replay reads.
- [ ] The driver's own shader cache keeps none of the marking shaders'
      pipelines (two loads compiled them alike; `docs/replay.md`): only the
      replay's libraries save that. Why, and whether it holds for
      the title's own pipelines in a run, is not known.
