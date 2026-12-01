# scene-blocker

rank: 1  
status: open

**Effect:** the interior shot is still wrong: most lit surfaces come out far too
dark, and rooms differ between runs of one binary. Fixed losses are no longer the
blocker.

**How sure:** partly. The fixes below are measured on the window shot; the open
items are not explained.

## Fixed

- False colours and staircase tiles in the composite: fixed (merged).
- Bottom-edge triangles: fixed. They came from our rectangle completion, which
  took the fourth corner from the wrong vertex. One title run so far, not yet
  cleared of regressions.
- Frosted glass and yard people now show in the shot.

## Next

- [x] The sun's shadow mask was never written on hosts without unordered
      access to its format, so every light it gates gave nothing; it takes a
      stand-in now, and the girl, shirt and yard get the sun.
- [ ] Walls and bunk stay dark: they face away from the sun, so the missing
      part is bounce/indirect light. One of its low-resolution targets stays
      empty in dark runs; find what should fill it.
- [ ] Surfaces far too dark in most runs (also no warm sun light and no bounce
      on them, and no lifted shadows), lit in a few; this is not the room's
      arrival (it stays dark after). Lit and dark come in streaks by time of
      day, whatever the build: several builds were lit in the same half hour,
      then all dark for hours. So a state that one run leaves for the next
      decides it, not the code. The title's saves, its clock and the time of
      day are ruled out: lit and dark runs show the same sky and yard, and
      the dark room lacks both the sun inside it and the bounce on the walls.
      The first separating target is the sun shadow mask (written by the
      tiled cascade programs): lit .034-.046 mean, dark .003-.008. Their
      compares read 0 in dark runs, and their plain samples read with the
      wrong filter in lit runs too, so a lit run is not a correct one.
      Cause shown offline on this driver (ignored probe test on branch
      `claude/static-samplers`): a DXIL pipeline loaded from a pipeline
      library uses each static sampler by its position in the order the
      device first saw distinct static samplers; a process that saw them in
      another order samples with other samplers, and while the library and
      the loaded pipeline stay open, a plain remake returns the same wrong
      code. Root signatures are made from many threads, so the order and
      the picture change per run.
      Fixed on branch `claude/sampler-slots-f30f9d` (`pipeline::samplers`):
      title pipelines get no static samplers; each distinct sampler has a
      slot in a reserved part of every host sampler heap and a stage's
      samplers are one descriptor table, so the offsets sit in the root
      signature and a different layout can only miss the library. A
      two-process test reproduces the fault with static samplers (ignored
      control) and passes with the slots. In the title, with a reused cache
      folder (dark 5 of 6 before): lit 2 of 2 judged runs (a third never
      reached the frame), the mask at the lit level, and its tiled cascade
      program's compares and plain samples read as decoded, which no run
      before showed; the first run on an empty folder is lit as well.
      Open: one of those runs shows two thin dark streaks over the window,
      not judged.
- [x] Withdrawn as causes of the darkness: the commits of the fork-ideas
      merge (lit and dark on the same builds), and every input of the
      lighting programs held in title memory (no binding slot separates lit
      from dark runs).
- [ ] The room arrives during the early world frames, a few frames earlier or
      later per run, so a capture taken then shows walls missing or blurry. Our
      texture queue is ruled out (waiting for it changed nothing). Capture later,
      once draws per frame have settled, and compare draw counts, not brightness.
      Open: whether our load speed moves the arrival.
- [ ] Most surfaces have no base colour (empty texture slots). A missing
      ambient term on dark walls is inferred, not shown.
- [ ] Blue-white blocks on a tile grid came with the placed-view alias (a view
      that only reads reads the writer's image): gone with it reverted, so it is
      reverted on main. They are already in the lighting pass that reads
      per-tile light lists, come and go from frame to frame in the interior
      shot, and the wrong input is not known. Next: dump the light lists and
      lights of a frame with blocks and compare its tiles with their
      neighbours'. Restore the alias once that is settled. With the alias
      reverted the blocks still come in some late frames; in three late frames
      without them, the same pass leaves the bunk corner near zero while its
      base colour is bright, so an empty or wrong light list fits both.
- [ ] The lit-surface mask is a multiplier, 1 = lit: every reader multiplies by
      it (measured); the meaning is inferred.
- [ ] Old saved pipelines darken a shot: needs repeating. One-run brightness
      comparisons prove nothing.
- [ ] Dynamic descriptor slots: lists now have more room (see descriptor-slots);
      long runs not checked yet.
- [ ] Reach one fixed test scene that every run can repeat.
- [ ] Owner's rule: every difference from the real game is a defect. The
      differences seen against reference pictures, ranked, are in
      `reference-differences`: room exposure and the missing sun key light
      first, then base colour, colour cast, speckle at lit edges, stepped
      levels, window veil and bloom. Re-measure them on a lit run.

## Method

It is a question, so it is done when the owner accepts an answer, not when a
scene shows.

1. Name one reference frame that should show 3D geometry, and how a run reaches
   it: the intro or the playable world (geometry in one does not prove the
   other).
2. Capture it with all its render targets (`VICTORY_CAPTURE_FRAMES`,
   `VICTORY_DUMP_TARGETS=1`; dumps stay outside the repository).
3. Walk back from the presented image to the earliest target that is flat or
   wrong although the title writes it.
4. List what was dropped or substituted among its writers and their inputs;
   rule out clears, formats, copies, culling inputs, constants.
5. A candidate counts only with causal evidence: restoring it changes the
   target, or removing equivalent working work reproduces the loss.
6. Re-rank by what the chain shows; mark what is still a guess.
