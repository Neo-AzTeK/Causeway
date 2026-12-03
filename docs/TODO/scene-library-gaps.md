# scene-library-gaps

Not a ranked problem: a task. Scenes the library (`cargo xtask scenes`)
should hold and cannot yet record here.

- [ ] The intake: which shot it is was never written down. In the footage
      everything after the window shot is gameplay behind prompts (walk to a
      cellmate, follow the guard); runs send no input past the menus, so a run
      must first play those steps (`VICTORY_KEYS`). Then record it by seconds
      and add a `regions.toml` scene from the footage's frames.

How to aim a recording: the opening cinematic follows wall time, not frames,
and a run's world starts at a different frame each time (1338 to 1748), so
`VICTORY_RECORD_AT=w<N>` lands on different shots run to run. Seconds since
start pin a shot to within a few seconds; the capture (~80 s) does not stop
the cinematic. With a warm cache the world starts at ~60 s, the diner is at
~100-160 s, the yard by the fence at ~185-195 s and the window at ~205-250 s,
so each fits a 300 s run with its capture. Check a capture's `frame-0.png`
before replaying it: the recorder takes the frame after the trigger, which
can be past a cut.

Region floors in the manifest are regression floors from a measured replay,
not the footage's values: tighten them as fixes move the stops towards 0.
