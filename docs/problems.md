# Problem list and todo

What to do next, and the ranked problems behind it. **Update it when a task
ends:** drop what is done, add what was found, move what comes next to the top.
One to three lines per item: what to do and why. Figures, run folders and
shader hashes stay on the developer's machine (rule #1).

Goal: **one correct frame**.

## Todo, next first

Each item names its problem in the table below.

- [ ] GPU time per world frame under 100 ms, the owner's goal for testing
      (`gpu-frame-cost`). Next: smaller loose windows so more copies fit video
      memory (`docs/design.md`, step 4), H6.3 for the wave-64 programs, then a
      correct sub-dword store.
- [ ] Page-table misses withhold every list's writes (`memory-misses`). In-place
      views are read-only in page tables, since writing them broke the title.
      Next: memory the GPU may reach gets a copy or view before any list runs,
      so first reads are not zeros; then let in-place writes through.
- [ ] Flaky tests from shared state, one run in four or five:
      `trail::tests::a_note_tells_the_steps_and_where_memory_and_load_differ`
      (diagnostics) and
      `shadow::tests::marked_pages_go_back_by_the_bytes_the_gpu_changed`.
- [ ] On the next 0x10E stop or device removal, keep the dump and find which
      allocation the failed lock lacked, before any fix (`host-bugcheck`).
- [ ] When the title writes past its interpreter's stack again, read the crash
      report (it names the reservation, the stack and what registers point at)
      and find where the bad index came from (`image-uncommitted-write`).
- [ ] Find the pass that should put lit people and ground into the scene's
      colour before tonemap (`scene-blocker`): most surfaces have no base colour
      (empty texture slots), and lit surfaces come out far too dark.
- [ ] Texture slots read empty for lack of memory (`placed-texture-slots`): goal
      at most 5% null reads. Next: why preparing rose with reserved textures.
- [ ] Owner decides how the original project's later updates come in: one
      commit at a time or squashed; cleaned either way.
- [ ] Run the `victory-gpu` tests with the new shader changes (`gpu-tests-hang`
      may get in the way).
- [ ] Mesh programs whose outputs pass the host's size limit: choose
      mesh-as-compute per program (`untranslated-shaders`); lowering the
      declared maxima does not help.
- [ ] Shader refusals with a lead (`untranslated-shaders`): lane mask read as
      data, `v_permlanex16_b32`. Without one yet: structured buffer of unknown
      stride, a descriptor read as data.
- [ ] Waves of 64 (`wave64-refusals`): no program is refused any more; see the
      last two (the triangle clipper's, which borrow their own LDS) run as
      halves, and agree with the owner when it is done.
- [ ] Ideas left from related projects (ideas only, our own code; their docs
      and history name the title, never copy them): guard faults that open one
      view, draws' records left out of the heap sync, a range's partly covered
      end pages and unchanged runs skipped before the guard lock, preparing on
      its own thread, changed-bytes uploads on a copy queue.
- [ ] Reach one fixed test scene that every run can repeat (`scene-blocker`).
- [ ] When shader changes stop: make pipelines ahead of time again, with the
      same build that plays (`compile-backlog`).
- [ ] Frame replay (branch `frame-record`, not on origin): no world geometry
      reaches depth on the replay. Find the first dispatch whose reads leave
      the run's copies.
- [ ] Judge the off-by-default switches on runs that stay in the world, each
      against a default run of the stable scene: `VICTORY_LAZY_BACK`,
      `VICTORY_ASYNC`, `VICTORY_WRITE_WATCH`, `VICTORY_SPREAD_UPLOADS`,
      `VICTORY_MERGE`, `VICTORY_COPY_QUEUE`, `VICTORY_IN_PLACE_POOLS`.
- [ ] Build textures from loads, tile by tile, in its order: events first
      (`docs/design.md`).
- [ ] Find what holds idle host textures (CPU-only heap slots, retired lists),
      so eviction can free them (owner: later, not now).
- [ ] Hardware range gaps in descriptor and heap code: `typed_store`
      (`descriptor/host.rs`) caches `caps::per_resource` answers across
      devices; heaps are not sized by `binding_plan`; `format_choice` and
      `Caps::formats` have no caller; nothing replaces the `Host`'s `Caps`
      after a device loss.
- [ ] Open hypotheses in `docs/design.md`, cheap tests first: H0.3, H1.3, H1.1,
      H3.1 / H3.2, H5.1, then H6.6.

## Ranked problems

Ranked by effect on the picture, then stability, then speed. Ids and ranks
change only when the owner re-ranks, or a diff adds, splits or closes a
problem. Speed problems wait until one world frame is correct, unless they keep
runs from reaching the world.

**No rank below 1 is proven:** the order is a guess from dropped-work counts,
which do not measure what the picture loses.

| rank | id | effect | how sure |
|------|----|--------|----------|
| 1 | `scene-blocker` | which loss keeps the 3D scene from showing is unknown; the answer ranks the rest | unknown |
| 2 | `placed-texture-slots` | heap-indexing shaders read empty slots where the title placed textures: most 3D surfaces have no base colour | causal (white substitution); memory-bound on 8 GB |
| 3 | `wave64-refusals` | compute needing waves of 64 was refused | no program refused now; picture effect not seen |
| 4 | `descriptor-slots` | draws and dispatches dropped for lack of descriptor slots | fixed on a capped heap; an uncapped host (AMD) not run |
| 5 | `mesh-pipeline-invalid` | a mesh pipeline the host rejects loses many indirect draws in some runs | cause unknown |
| 6 | `gpu-long-dispatch` | evicting textures bindless shaders still write hung the GPU | fixed: idle textures are lowered, not evicted |
| 7 | `gpu-long-lists` | emulated mesh draws and the BVH builder run for seconds and trip the GPU timeout in about half the world runs | lead: loops cut at the iteration limit |
| 8 | `untranslated-shaders` | some programs do not translate or are refused by the validator | counted; picture effect a guess |
| 9 | `title-crash-breakpoint` | the title stopped on a failed internal check once | not reproduced |
| 10 | `compile-backlog` | on a cold shader cache, work is dropped while pipelines are made | warm effect small |
| 11 | `frame-preparing-cost` | CPU preparation is a large share of each world frame | measured |
| 12 | `texture-refresh-menus` | slow texture refresh stalls the menus on the GTX 1070 | older build |
| 13 | `gpu-tests-hang` | `victory-gpu` tests can hang or read zeros on a real GPU | may be mostly fixed |
| 14 | `device-methods-missing` | the title calls device methods we lack; what it loses is unknown | effect unknown |
| 15 | `gpu-timing-stamps` | `VICTORY_GPU_TIMING` charged long lists' rest to their last timed command | fixed; not yet seen in a title run |
| 16 | `host-bugcheck` | Windows stops with 0x10E (video memory manager) after a GPU reset or stall | on watch: none since resets stopped |
| 17 | `image-uncommitted-write` | the title wrote past its interpreter's stack and the run stopped | seen once |
| 18 | `title-read-minus-one` | the title reads a pointer of all ones from a loaded resource and stops | seven holes fixed; what is left is problem 20 |
| 19 | `inplace-commit-leak` | in-place sections stayed charged to commit after exit | fixed |
| 20 | `inplace-float-overwrite` | a group's lanes past the thread count wrote the title's objects | fixed on `main` |
| 21 | `gpu-frame-cost` | the GPU takes about a second per world frame on the GTX 1070; goal under 100 ms | per-command timestamps |
| 22 | `series-s-device-removal` | in Series S runs the GPU is removed before the world, after the same list | 2 of 5 runs |
| 23 | `memory-misses` | lists using the page table reach pages no copy holds, so none of their writes go back | measured; some missed pages are never committed |

## Finding what keeps the 3D scene from showing

The method for `scene-blocker`. It is a question, so it is done when the owner
accepts an answer, not when a scene shows.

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
6. Re-rank the table by what the chain shows; mark what is still a guess.
