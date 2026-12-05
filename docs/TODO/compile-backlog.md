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

What they are (2026-12-05, run cs-branch10 and an offline census of a
sample): 205 makes of 2 s or more, 2414 worker-seconds; 186 are one
ray-tracing resolve compute program per material, the rest shadow and
probe programs. Each is about 20k GFX10 instructions and 550-750 KB of
DXIL (100k lines); the driver takes 5-9 s each on the GTX 1070, the
translator 1-6 s. A smaller translation would cut a part, not the minutes:
the console programs themselves are that large. All 204 of them that the
pack holds are on the early list.

## Done

- [x] `victory translate --cache --pipelines --early`: the pack's pipelines
      the cache's early list names, nothing else (1771 of 28164 records).
      On a copy of cache-cs-branch10 (built by an older translator): 791
      made in 278 s on 12 threads; again with the same build: 38 s, 1803
      found by the pre-built list.
- [x] `cargo xtask smoke --prebuild` runs it with the title's build and
      cache before the quiet wait (`prebuild.txt`, seconds in the digest).
      Run cb-pre1 (120 s of world): being made at the world's first line 0
      (cs-branch10: 158, drained in about 200 s); draws dropped as still
      compiling 3.2 per frame, one program (cs-branch10: median 54.5).
- [x] Census with `--pipelines` times each host pipeline (`ms=`, `dxil=` on
      `--list` lines, `slowest pipeline` lines); `VICTORY_CENSUS_NAMES`
      keeps only containers whose label holds one of the names.

## Next

- [ ] Use `--prebuild` on both sides of gates and comparisons whose
      translator differs from the seed cache's. Not yet the default: it
      costs minutes when the translator changed, and the pre-built list is
      tagged by the build (profile and features too), so a release-built
      pre-build does not spare a diagnostics run's.
- [ ] The 60 pipelines cb-pre1 still made are not pack records the early
      list names (made in the run, 3.2 draws per frame dropped while one
      was being made): name them from its log.
- [ ] Seed a cache for comparisons from a run whose digest shows none being
      made at its end: `cache-cb-pre1` (cb-pre1: 0 at its last line; the
      translator of a58536fd, diagnostics build). Not yet used as one.
- [ ] Cold makes stay CPU-bound: the census's `slowest pipeline` lines on
      the whole pack would show whether any translator change (merged
      loads: the programs read memory one dword at a time, about 4000
      loads each) shortens the driver's compile.
