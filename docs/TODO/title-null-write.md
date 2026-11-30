# title-null-write

rank: 27  
status: open

**Effect:** a few minutes into the world, the title writes to address 0 in
its own code, first-chance then unhandled, and the run ends (runs
s-census-1, s-world-2, s-world-3, s-world-4, s-pool-w1). Every laptop world
run is cut short by it.

**How sure:** seen in every world run that lived that long; with and without
the census. Cause unknown. Rank is a placeholder for the owner.

## Next

- [ ] The faulting site's caller chain (crash report frames) and the
      pointer it wrote through: where the title read that null.
- [ ] Whether a program `vkd3d-compute-recursion` skips writes what the
      title reads there (its output never written); else an existing gap.
