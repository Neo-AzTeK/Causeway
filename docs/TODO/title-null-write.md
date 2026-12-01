# title-null-write

rank: 27  
status: open

**Effect:** a few minutes into the world, the title writes to address 0 in
its own code, first-chance then unhandled, and the run ends (runs
s-census-1, s-world-2, s-world-3, s-world-4, s-pool-w1). Every laptop world
run is cut short by it.

**Cause (found):** it is the title's hang watchdog (`title-watchdog`), not a
bug: the faulting code reports a fatal error of its own and then writes to
address 0 on purpose; the second site is inside that report. Every crashing
world run had frames of tens of seconds just before, of which only the
pipeline waits were held time (`pause`); preparing submissions was not.
Fix: submissions are held time (`Host::submit`); s-held-1 ran in the world
without it until the window was closed.

**How sure:** seen in most world runs that lived that long; with and without
the census (also s-white-1, s-white-2, a few world frames in). Not every
run: s-white-3 ran to its time limit without it (its device was removed
first, so nothing drew after). Cause unknown. Rank is a placeholder for the
owner.

## Next

- [ ] The faulting site's caller chain (crash report frames) and the
      pointer it wrote through: where the title read that null.
- [x] Not the skipped programs: with none skipped (vkd3d-proton fixed,
      s-noskip-1, -2, -3) it still happens, once at the loading screen,
      and in s-noskip-3 at a second site of the title's code (also a write
      to 0). Now the blocker for every laptop world run.
