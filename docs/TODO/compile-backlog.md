# compile-backlog

rank: 10  
status: open

**Effect:** on a cold shader cache, work is dropped while pipelines are made.

**How sure:** warm effect small: a cache left by a run that drained has none
being made in the world. A "warm" cache copied from a run that ended with
pipelines still being made lacks them, and the next run makes them in its
world: the biggest compute programs, seconds of driver compile each, so the
room arrives piece by piece for minutes. The digest's `caches:` line and its
warnings say which a run had and leaves.

## Next

- [ ] When shader changes stop: make pipelines ahead of time again, with the
      same build that plays.
- [ ] Seed a cache for comparisons from a run whose digest shows none being
      made at its end (a longer run, or a second one from its copy).
- [ ] Cold makes: the driver compile of the biggest compute programs dominates,
      all processor time; workers now use all but two processors. Next: smaller
      translated programs, or a pre-build of them.
