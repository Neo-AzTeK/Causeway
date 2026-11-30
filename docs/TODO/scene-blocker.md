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

- [ ] Rooms differ between runs of one binary (parts missing, walls dark or lit).
      Lead, not proven: lit walls go with full-resolution room textures being
      present. Test by forcing full-resolution textures on one run.
- [ ] Walls can arrive during the shot instead of at its start. Find what loads
      them and when.
- [ ] Surfaces far too dark, even where lit; most surfaces have no base colour
      (empty texture slots). A missing ambient term on dark walls is inferred, not
      shown.
- [ ] Blue-white blocks on a tile grid appear in some captures. New; cause unknown.
- [ ] The lit-surface mask is a multiplier, 1 = lit (inferred from one reader; the
      other readers are not read). Confirm before relying on it.
- [ ] Old saved pipelines darken a shot: needs repeating. One-run brightness
      comparisons prove nothing.
- [ ] Dynamic descriptor slots run near their limit (see descriptor-slots).
- [ ] Reach one fixed test scene that every run can repeat.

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
