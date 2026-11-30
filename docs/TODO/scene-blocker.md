# scene-blocker

rank: 1  
status: open

**Effect:** which loss keeps the 3D scene from showing is unknown; the answer
ranks the rest.

**How sure:** unknown.

## Next

- [ ] Find the pass that should put lit people and ground into the scene's
      colour before tonemap: most surfaces have no base colour (empty texture
      slots), and lit surfaces come out far too dark.
- [ ] Find which old saved host pipelines darken an interior shot: in like runs
      it was lit with a fresh library, dark with the old (few runs, one GPU;
      lit may be wrong too). Compare pictures with fresh libraries.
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
