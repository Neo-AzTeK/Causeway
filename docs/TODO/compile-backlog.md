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

- [x] The last drops of cb-pre1 were one compute program of the BVH
      builder library beside the title (not a pack record): 74 KB of
      container, 1.4 MB of DXIL, 13-28 s in the driver. The pre-build now
      also makes every compute container no pack record names (a compute
      pipeline is its container alone): 81 found, 34 on the early list.
- [x] Cold run cb-pre2 (a fresh copy of cache-cs-branch10, `--prebuild`):
      pre-build 332 s (1720 made); being made at the world's first line 0.
      Draws dropped as still compiling 13 per frame for about 12 s: 7 pack
      pipelines the seed's early list lacked (that run's title went where
      the seed's had not). Machine not quiet (another session's build), and
      the run crashed later (`image-uncommitted-write`, not this change).
- [x] Gates and comparisons (2026-12-05): `queue gate` gives every smoke
      `--prebuild` unless `--no-prebuild`; `compare` cannot judge a run
      against a baseline that differs in it (`run.txt`'s `prebuild` line).
      Unit tests only; no gate pass run with it yet.
- [x] Merged constant loads (`s_buffer_load` four dwords a call instead of
      one) on the 29-program sample: DXIL -6%, driver time 210.7 s ->
      207.2 s (-2%, noise). Not kept: the driver's time is not in those
      calls. What fills the BVH builder program is the exact float
      min/max/med3 (signed zeros, denormals read as zero, about 9 and 50
      instructions each), kept for bit-exact results.

## Next

- [ ] Use `--prebuild` on both sides of comparisons whose translator
      differs from the seed cache's (`docs/debugging.md`, smoke
      "Pre-build"). Not the default of `smoke`: it costs minutes when the
      translator changed (278-332 s here), and the pre-built list is tagged
      by the build (profile and features too), so a release-built pre-build
      does not spare a diagnostics run's. Not yet measured: the pre-build's
      seconds in a gate pass whose sides share the seed's translator.
- [ ] The early list knows only what earlier runs drew: a run that goes
      elsewhere still makes some in its world (cb-pre2: 7). It grows with
      each run (`EARLY_MAX` 8192); `cache-cb-pre2` holds cs-branch10's and
      cb-pre2's.
- [ ] Seed a cache for comparisons from a run whose digest shows none being
      made at its end: `cache-cb-pre1` (0 at its last line; the translator
      of a58536fd, diagnostics build). Not yet used as one.
- [ ] Driver time per program, bounded (2026-12-05): with plain host
      min/max and no denormal flush (wrong results, timing only) the BVH
      builder program takes 7.6 s instead of 12.8 s (DXIL 0.71 MB instead
      of 1.38 MB) and the 29-program sample 187.5 s instead of 210.7 s
      (-11%). The exact forms are spread thin: ~900 med3 (~4,500 of the
      8,256 min/max), a zero fix-up on every min/max (~58k instructions)
      and a flush on ~10k operands (~50k). A shorter exact med3 saves ~6%
      of that program; the rest would cost host-independent results. Not
      done: the pre-build already makes these before the world. Worth it
      only if runs without the pre-build matter again.
