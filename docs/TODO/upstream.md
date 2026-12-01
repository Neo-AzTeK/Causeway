# Related projects

Not a ranked problem.

- [ ] Owner decides how the original project's later updates come in: one
      commit at a time or squashed; cleaned either way.
- [ ] Ideas left (ideas only, our own code; their docs and history name the
      title, never copy them): guard faults that open one view, draws' records
      left out of the heap sync, a range's partly covered end pages and
      unchanged runs skipped before the guard lock, preparing on its own
      thread, changed-bytes uploads on a copy queue.
- [ ] Taken from the forks foxhound and victory-amd (ideas, our own code),
      the empty pipeline library under Wine (`pipeline-library-wine`, seen
      working in runs); refusals of dynamic slots counted
      (`descriptor-slots`; none in two Wine runs); mesh records run as
      (x, 1, 1) whatever their other counts hold (`indirect.rs`, `mesh.rs`:
      a record stored as (n, 0, 0) ran nothing). The mesh change is not
      measured: no log line counts mesh groups or records with a zero count.
      Next: count them in the clamp (diagnostics), or compare captured
      world frames with and without it.
- [ ] Fork ideas left, speed or not yet applicable here: a DXIL clean-up pass
      before the driver (dead code, integer folding, reused results and
      loads); max/min/med3 and legacy products as single host operations on
      NVIDIA; one guard lock per submission for its refreshes; batched card
      compares; a texture without its largest levels when the card has no
      room, filled later; in the texture pool, the heap with the fewest
      free tiles that fit first; XOR swizzle addressing (`_X` modes) once
      textures are copied back to title memory.
