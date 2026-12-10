# redesigns-1070

Not a ranked problem: the redesigns and the idea list for 30 fps on the
owner's card (GTX 1070: 8 GB, no mesh shaders, no native 16-bit math, weak
async compute), after `frame-plan-1070.md`'s tuning. Each item says what it
attacks, what it could save, what it costs, and the first measure that
keeps or kills it. Every speed measure is live and in-run:
`VICTORY_ALTERNATE=<switch>` (`docs/debugging.md`), so each item lands
behind a `switch::kept` name read where it is used. Quality cuts are
settings, full quality by default.

## The arithmetic

A world frame (release, 2026-12-09) is a sum, not a maximum: preparing
~130 ms (CPU) + GPU ~210 + copy-back ~55 (+ waits) = ~435 ms, 2.3 fps.
30 fps is 33 ms. Tuning one part at a time gives ~10% a day and ends near
~300 ms (`frame-plan-1070.md`, "The ceiling"). What changes the order of
magnitude:

1. Make the frame a maximum: CPU work beside the GPU's, as the console
   does (R1). At best ~max(185, 210) = ~210-250 ms.
2. Make the card's work smaller: fewer instructions per program (R2, R6,
   ideas I1-I3), less emulation (R3), less work asked of it (R7).
3. Make the copies smaller (R4, R5), which also unblocks R1.

Even all together, guesses put the 1070 at ~100-150 ms (7-10 fps) at full
quality; 30 fps on this card needs R7's cuts on top. Every number below is
a guess until its measure runs.

## Redesigns, in order of gain over cost

### R1. Frames in flight: preparing beside the GPU

- **Attacks:** the sum. Today each submission is prepared, then run, then
  copied back, then the title's fence signals (`victory-gpu/CLAUDE.md`).
- **Known:** `overlap-submissions.md` prepared 31-65 ms ahead with no frame
  gain: page-table writers (~3 a frame) and the title's own waits on its
  fences block it. Those blockers are R5's and R4's work.
- **Design:** (a) find what the title thread waits on each frame (fence
  values it polls, which of our signals arrive late); (b) signal the title's
  fence as soon as the pages it will read are back (R4), not after all the
  copy-back; (c) keep the next submission's page-table and view changes off
  the running one's (R5), so preparing need not wait for it.
- **Could save:** up to ~150 ms (the smaller of CPU and GPU).
- **Cost:** weeks; coherence of title memory written while the GPU runs is
  the risk (the copy-back order rule stays).
- **First measure:** a diagnostics line of the title's waits per frame:
  what it waited for, how long, which of our steps ended the wait.
- **What blocks it (2026-12-09, from `overlap-submissions.md`):** the
  title has the next submission ready for most of the GPU's time;
  preparing it early stops at snapshots and refreshes over pages the
  running submission writes (the big shared ranges the world's passes
  declare again and again), so the CPU must wait for the GPU before it
  copies. R1 therefore means those copies done by the GPU, queued in order
  after the running submission (copy commands, not CPU copies after a
  wait), with title memory the GPU wrote staying on the card (R4). The
  page-table rewrites (R5) are ~20 ms of it (2026-12-09 diagnostics: two
  a frame, sections shown 10.6 ms, placing 5-6, copies' views 3); a memo
  of the sections shown was tried and parked (no gain).
- **(a) measured (2026-12-09 night, diagnostics, lines `title fence waits
  per frame` and `waits for the submission left running per frame`):**
  the title never waits on a fence through events (0 waits on a value not
  reached; 3 fence reads a frame). All its waits are in title list resets
  (`list.rs` reset settles): 23-31 a frame, 560-770 ms summed over its
  threads, 170-210 ms of it after the GPU was done (the copy-back); none
  before preparing (the reset already waited). Of ~80 resets a frame,
  ~68 are of lists the running submission does not name; letting those
  go on (`VICTORY_OFF=reset_unnamed`, branch `claude/r4-r1-662b11`,
  parked) gave 400.1 against 400.1 ms (release, in-run, 159/160 frames,
  `r4r1/reset-alt1`): the 12-14 resets a frame that still wait are of the
  very list the running submission names: the title resets a list right
  after submitting it (legal: only its allocator must wait). So the
  frame's sum is held by our host list keeping its submission's state.
  **Next for R1:** a host list whose recorded work and deferred steps move
  into the submission at submit (allocators rotated per list), so a reset
  never waits; then the next submission's own wait (`wait_landed` before
  preparing) is where preparing early (`VICTORY_OVERLAP`) and GPU-side
  copies can pay. What that is worth: the title's recording beside the
  GPU at once (frame ~400 = 131 preparing + 194 GPU + 52 copy-back + ~23
  else, so ~20 ms alone), preparing beside it only with (b)/(c).
- **Lead (claims from commit messages, not checked):** a close relative of
  our tree (github.com/Chiuauaa/vi-raster, on top of a fork called
  Vice-Tay) has this design as `VICTORY_LATE_WAIT=2`: submissions stay in
  the air ("flights"); a CPU step waits only where a flight declared it
  writes the bytes the step reads (`blocked_by`), and shader writes in
  place are declared to the flights too (`Deferred::in_place_writes`).
  Claimed on a GTX 1070 (Linux, diagnostics): CPU 828 -> 374 ms a frame,
  card idle between submissions ~200 -> 67 ms, 2.6 -> 4.3 fps. Same fork:
  root constant views over shader-written bytes copied on the card at the
  draw's place instead of filled on the CPU after a wait (150-180 ms of
  waits a frame on one root view in their run, `VICTORY_PLACE_CONSTANTS`);
  a per-pass GPU meter (`VICTORY_PASS_SPANS`). Its code is GPL-3.0 like
  ours: read it for the flights' write sets and where readers block
  before designing the host-list hand-over above.

### R2. Translated programs optimized before the driver

- **Status:** closed by its measure (below).

- **Attacks:** the card's own time. `frame-100ms.md` found DXIL ~5x the
  console's instructions; our emitter writes DXIL straight, with no
  optimization pass (db87, a 60-instruction vertex transform, calls
  `groupId` 11 times and loads 60 raw dwords; ef54 342 loads). The
  driver's compiler does not merge raw-buffer loads across stores or
  blocks, nor fold our address arithmetic.
- **Design:** two routes, measured against each other on the census:
  (a) DXC's `dxopt` passes (GVN, instcombine, LICM, simplifycfg, DCE) over
  our DXIL before the driver (library: DirectXShaderCompiler, NCSA licence,
  GPL-3.0 compatible; `dxcompiler.dll` prebuilt for
  `x86_64-pc-windows-msvc`; the owner's call to add); (b) our own passes in
  `emit` for the patterns that dominate: one `groupId`/handle/page-table
  walk per block, loads of the same address merged, uniform values kept
  scalar.
- **Could save:** 10-30% of the GPU's ~210 ms, if the driver misses what
  the passes find; nothing if it already does.
- **Cost:** days for (a)'s probe, weeks for (b).
- **First measure:** offline: the census's top 20 programs by live serial
  time, instruction counts of the driver's output (`.cdxil`) with and
  without the passes. Live only if counts drop by more than ~10%.
- **Measured (2026-12-09): closed, no gain.** Offline, DXC's optimizer
  (`IDxcOptimizer` in the Windows SDK's `dxcompiler.dll`; passes mem2reg,
  instcombine, gvn, licm, simplifycfg, dce) cut db87 904 -> 518
  instructions (loads 68 -> 61) and ef54 5,697 -> 3,432 (loads 366 ->
  308): repeated address arithmetic and page-table walks. Live
  (`VICTORY_DXOPT=<dll>`, every translation optimized; release, three
  interleaved pairs `dxo-on/off1..3` in `gate-bvh1`, no pipeline refused):
  GPU medians on 271, 208, 220 against 211, 226, 198. The driver's
  compiler already removes what these passes do. Route (b), our own
  passes of the same kind, is closed with it; what is left on the GPU is
  work the program asks for (R6, I1, I2, R7).

### R3. Emulated mesh programs as vertex programs

- **Status:** demoted by its measure (below): ~15-25 ms, weeks.
- **Attacked:** the emulated mesh path (~3,400 calls a frame: converter,
  compute pass into scratch, indirect draw). Programs like db87 are a
  vertex fetch and a transform per thread with a fixed triangle pattern.
- **Design:** where a mesh program's lanes are its vertices and its
  triangles come from a pattern known at translation (or from an index
  buffer it reads), translate it to a vertex program drawn with an index
  buffer: no compute pass, no scratch, no converter.
- **Could save:** the compute pass and the scratch traffic; the alternation
  runs `alt-compute2` (compute twice) and `alt-nomesh` (no mesh) size it.
- **Cost:** a week for the common shape; the rest keep the emulation.
- **Measured (2026-12-09, in-run alternation, diagnostics, world frames,
  GPU medians):** compute twice 254.7 against once 257.0 ms: the compute
  pass costs nothing measurable. No mesh calls 141.4 against 226.9: the
  path costs ~85 ms, in its draws (or in what later passes do without
  their depth). db87's ~717 draws a frame run no pixel work (pipeline
  statistics): depth only, likely shadow maps. **R3 as designed saves
  ~nothing as a compute saving.** Then (same method): draws twice 260.8
  against 244.4 (the second is rejected by depth: vertex and raster work
  ~16 ms); barriers and conversions without compute or draws
  (`probe_mesh_work`) 154.4 against 203.4 (the work ~49 ms; the barriers
  ~13 over no mesh). So the ~85 ms is about: barriers ~13, vertex and
  raster ~16, the drawn geometry's pixel programs ~33 (R2's), the rest in
  later passes or noise. Vertex programs would save the barriers and part
  of the vertex work (~15-25 ms) for weeks of work: after R2, R5.

### R4. Title memory owned by the card, read back on demand

- **Attacks:** copy-back ~55 ms and the fills that made `VICTORY_LAZY_BACK`
  move time instead of saving it (`card-keeps-writes.md`: the title reads
  1-20 pages a frame; the fills come from our own in-place copies).
- **Design:** an index of in-place ranges by page (the next step
  `card-keeps-writes.md` names) so fills are one pass per submission; pages
  only the GPU touches never come back; the CPU's first touch of an owed
  page faults it back.
- **Could save:** ~20-40 ms; unblocks R1(b).
- **First measure:** `VICTORY_LAZY_BACK` alternated once the index lands.
- **Measured (2026-12-09 night): step 1 parked, no gain.** Built on
  branch `claude/r4-r1-662b11`: `lazy_back` alternates in-run, and the
  index (`inplace::used`: the ranges `watch::fill_lazy_many` was given this
  frame and the last, merged) keeps pages read in place written back.
  Where the fills come from (diagnostics, lazy on): of ~630 owed pages
  filled a frame, ~500-540 by in-place copies (whole copies refreshed
  through the page table, not only the submission's lent ranges: an index
  of lent ranges alone caught none), ~66 by reads of part of a page, ~35
  by the title. With the index: owed 3,900 -> 1,700 a frame, in-place
  fills 540 -> 220. Release, in-run, 300 s (`r4r1/lazy-alt2`, ~150 frames
  a side): lazy on 433.9 ms (163.4 preparing, 192.6 GPU, 46.3 copy-back)
  against off 400.3 (138.9, 189.0, 50.7). Copy-back saves ~4 ms, preparing
  pays ~25: what is left owed is still read back by our own refreshes.
  Most of copy-back is not the marked pages of host copies (declared
  ranges ~14-20 ms, the work after the run ~8-14, copies in video memory
  never owed), so lazy copy-back cannot reach ~20-40 ms; R1(b) does not
  need it first.

### R5. Incremental page table and lasting views

- **Attacks:** preparing (~130 ms, deferred work 112-139 in diagnostics):
  the page table is rewritten twice a frame for hundreds of copy changes,
  and views are made again each frame.
- **Design:** the page table as a GPU buffer patched by the entries that
  changed (a copy of a few dwords each); views kept by (resource, range,
  format) across frames; both off the running submission's path (R1).
- **Could save:** ~20-50 ms of preparing.
- **First measure:** the per-cause copy-change counts (`copystat`, merged)
  and the deferred work's split; then alternate.

### R6. Fewer page-table walks in pointer-chasing programs

- **Status:** closed by its measure (below).

- **Attacks:** every access at a computed address (pointers, BVH nodes)
  does two dependent table loads before its own (`emit` module notes,
  "Title memory"). The software ray walk (~75 ms) is made of these.
- **Design:** (a) a per-thread last-page cache: compare the address's page
  bits with the last walk's, reuse its view and base (a compare instead of
  two loads in loops over one structure); (b) for the BVH: its buffer bound
  as one view per dispatch when it lies in one host allocation, walked
  without the table.
- **Could save:** a large part of the rays' ~75 ms and of other pointer
  programs; fidelity unchanged.
- **Cost:** (a) days in `emit/lower.rs`; (b) a week.
- **First measure:** the BVH program's live serial time with
  `VICTORY_RAY_TRACING=off` alternated as a baseline; then (a) behind a
  translation switch, the census, and two runs.
- **Measured (2026-12-09): (b)'s bound, no gain.** Probe
  `VICTORY_PROBE_BVH_BASE=1` (branch `claude/bvh-base`, parked: right only
  where a BVH lies in one host copy): the node fetch looks the table up at
  the BVH's base, a lookup the traversal loop does not change. Release,
  interleaved, `bvb-on/off1..3` in `gate-bvh1`: GPU medians on 232, 248,
  211 against 233 (off1 stopped at the known +0x4e8b4be, off2 lost the
  device: both main's path). The per-node lookups are not the rays' cost;
  (a) would save less still. Closed with R2: the rays' ~75 ms is the
  traversal's own work (I7 is the setting for it).

### R7. The title asked for less (revertible settings)

- **Attacks:** all three parts at once: fewer draws prepare, run and copy
  back less. Title-specific patches are allowed (`title-hooks.md`).
- **Design:** find the title's own scalability values (the Series S
  profile's LOD distance, shadow cascades and resolution, crowd and traffic
  density, reflection and ray quality, volumetrics) and expose each as a
  setting; full quality by default.
- **Could save:** the most of any item for the least work if the title has
  them; this is how 30 fps on this card is reachable at all.
- **Cost:** finding the values (title code reading, `title-hooks.md`
  tooling); each setting is small after.
- **First measure:** the draws per frame and the GPU time with LOD and
  shadows lowered by one step, alternated.

### R8. Shown frames between real ones

- **What:** frame generation (FidelityFX frame generation, MIT, runs on
  this card) doubles frames shown, not frames made; input lag grows. larp's
  "six real, twelve shown" is this.
- **Status:** last, and only if the owner counts shown frames toward the
  goal; needs the title's depth and motion vectors at present time.

## Idea list (smaller; each one switch and one alternating run)

- I1. **16-bit math as 32-bit** (quality setting): the card has no native
  16-bit math; exact 16-bit rounding costs conversions per operation. Keep
  values 32-bit where the program allows, behind a setting.
  Measured (2026-12-09): probe `VICTORY_PROBE_F16_HOST=1` (branch
  `claude/f16-host`): the host's conversion alone (2 operations) for the
  exact narrowing (~25). On the GTX 1070 it is not exact (five f16
  semantics tests fail): a quality setting at best. Release, six
  interleaved pairs (`f16-on/off1..6`): GPU medians on 212, 199, 193
  (mean 201) against off 246, 215, 205, 239, 199, 192 (mean 216); ~15 ms,
  1.4 standard errors, not proven. Three of the six on runs stopped at the
  known +0x4e8b4be (main's runs today: about a third). Needs an in-run
  measure: translation-level switches cannot alternate yet (one pipeline
  per program); a second pipeline per program, picked per draw, would
  make every translation probe measurable in one run.
  Closed (2026-12-09 night): built on branch `claude/alternate-translations`
  (`VICTORY_ALTERNATE=f16_exact`: a second pipeline per program from the
  probed translation, stored in the pipeline library, picked per draw).
  Four in-run measures, GPU exact against host conversion: 164/156,
  150/181, 179/163, 160/106 (the last 20 frames, a crash): no steady sign,
  and every run still made 400-750 pipelines in its world, because the
  pre-build skips a program whose first pipeline is stored and so never
  makes the second (`apps/victory/src/prebuild.rs`, "already in the
  library"). Fix that first if translation probes come back; on this card
  no other is planned (I2 is for 64-wide waves; the GTX 1070 runs 32).
  The host conversion is not console-exact anyway: not worth a setting.
- I2. **Whole-wave sections** (`emit/wave.rs`): wave64 programs on 32-lane
  hardware pay groupshared round trips for cross-lane work; count them per
  program, keep the costly ones only where the program needs wave64
  results.
- I3. **Constants and descriptors loaded once per program**, not per use
  (part of R2(b), measurable alone).
- I4. **Under the video-memory budget**: ~7.8 of 7.4 GB, textures lowered
  and made resident each frame (`frame-plan-1070.md` step 3, 11-20 ms):
  a setting dropping the top mip of large textures.
- I5. **Copy-back compared on the GPU**: the card marks the pages it
  changed; the CPU copies only those (today the CPU compares).
- I6. **Snapshots** (~180 MB, ~10 ms a frame): taken only for pages the
  title can write during the submission (write-watch), not whole ranges.
- I7. **Rays at half resolution or fewer per pixel** (quality setting),
  between rays on and `VICTORY_RAY_TRACING=off`'s 75 ms.
- I8. **Async compute** for the mesh compute and the BVH walk: weak on this
  card (preemption); try only after R3 and R6.
- I9. **Root arguments per draw**: the title's programs carry up to ~60
  table parameters; count root changes per frame and skip unchanged ones.

## Next (2026-12-09 evening), one session each

Closed today by live measures: R2 (DXC's optimizer), R3 (as a compute
saving), R6 (BVH base lookup). Open, in order:

1. **Translation probes in-run.** Make the translation probes
   (`VICTORY_PROBE_F16_HOST`, `VICTORY_PROBE_BVH_BASE` on their branches,
   later I2's) fields of `victory_shader::emit::Options` instead of
   environment globals; under `VICTORY_ALTERNATE=<probe>` make each
   pipeline twice (`pipeline/host.rs`: compute, graphics, mesh stream
   creation) and pick per draw where the title's pipelines are set
   (`draw.rs`), by `switch::kept`. Done when `VICTORY_ALTERNATE=f16_host`
   gives the `alternating` line with both sides' GPU medians in one run.
   Then I1's answer (~15 ms or nothing) in one 300 s run.
2. **R7, the title's own settings.** Find the title's scalability values
   (LOD distance, shadow cascades and resolution, crowd and traffic
   density, volumetrics, the Series S profile's choices) with
   `title-hooks.md`'s tooling; expose each as a setting, full quality by
   default; measure one step down with `VICTORY_ALTERNATE` where the value
   can change at run time. The largest lever left for 30 fps on this card.
3. **R4 then R1** (CPU side): R4's index done and parked (no gain, R4
   above); R1(a) measured: the title waits in list resets for the list it
   just submitted (R1 above). Next: host lists that hand their
   submission's state over at submit, so resets never wait; then
   preparing beside the GPU.
4. **The mesh barriers** (~13 ms): done and parked (branch
   `claude/mesh-states`, `VICTORY_OFF=mesh_states`): batches leave their
   buffers in read states for the list's next batch. In-run, release:
   GPU 202.3 in use against 204.2 (`alt-states2`); `alt-states1` lost the
   device (main does too, about one run in six today). ~2 ms is not worth
   the doubt: the barriers' cost is the wait at each batch's start (the
   title's record passes, the previous draws), which only vertex programs
   (R3) remove.

## Order

1. Tonight's alternation runs size R3 (`alt-compute2`, `alt-nomesh`).
2. Cheap measures first, in parallel offline: R2's census probe, R6(a),
   I1's census of 16-bit conversions, R7's search for the title's values.
3. Then the host chain R5 then R4 then R1, which only pays together.

## Not on this card

Native mesh shaders, native 16-bit math, fast async compute: a newer NVIDIA
card has them, and the same build runs several times faster there
(`gpus.md`). The native Vulkan renderer stays shelved on this card
(`native-vulkan-renderer.md`: at most a few tens of ms here).

## Residency priority (2026-12-09)

larp's fix for cards under 10 GB (their issue 4650): video-memory copies of
shaders' writes at high residency priority (`VICTORY_RESIDENCY_HIGH=1`,
branch `claude/alternate-translations`). Release, last eight windows: frame
434, 434, 400 on against 422, 433 off; GPU 208, 212, 178 against 204, 218.
No gain on the stable scene (still ~0.4 GB over budget either way); larp's
collapse showed while driving, minutes on, which this scene does not do.
Parked.

## Measured 2026-12-09 night (release, GTX 1070, last-8 medians unless said)

- **How to read a run:** a log line's "ms/frame" divides a short window by
  the 2-3 frames in it, so totals land on steps (400.0, 433.3, 466.7):
  judge by the parts (preparing, GPU, copy-back) or by `VICTORY_ALTERNATE`
  lines, which time every frame.
- **R7, the title's own settings** (branch `claude/title-settings`,
  `VICTORY_TITLE_SETTINGS=<name>=<value>,...`, a hook at the settings
  apply; places from LarpCity's table, the same title build). The Series S
  profile's own values are mostly low already (sun shadows 1, local
  shadows 0, global illumination 1, reflections 0, ray structures 0,
  volumetrics 4, water 4). Halving object and grass distance: no gain (422,
  472 against 428, 467). Lowering the quality fields: the cell's interior
  is gone (world+100), and both halves of the fields crash the title
  within 30 world frames. Parked.
- **Ray-only passes skipped with rays off** (VIctory-LITE's 48-hash list in
  `VICTORY_SKIP_PIPELINES`, now in every build on the same branch): one
  valid pair, GPU 208 against 218, frame 433 both. Rays off alone: 433,
  434, no faster than rays on today (the "~75 ms" of earlier notes no
  longer holds). Not worth a setting alone.
- **Late frames flipping at once** (branch `claude/late-flips`,
  `late_flips`): in-run 507.2 against 510.0 ms. The title's 33.3 ms frame
  clock costs nothing measurable. Parked.
- **Other forks** (2026-12-09 survey): every fork for cards without mesh
  shaders reports 2-10 fps, from quality cuts (render scale 0.4, shadow
  casters, volumetrics, screen-space reflections and bloom skipped, 512 px
  textures, flat ambient light) or frame generation; merged barrier calls
  were already measured here (nothing, `frame-100ms.md`).
- **A "low" preset of whole passes skipped** (branch `claude/title-settings`:
  `VICTORY_SKIP_PIPELINES=@<file>`, alternated in-run as `skip_pipelines`).
  The list is the pass names another fork cuts for 6 GB Pascal cards
  (mirror, puddles, trail maps, clouds, volumetrics and fog, screen-space
  reflections, bloom, depth-of-field tiles, projected decals, weathering,
  every shadow pass), found in the shader pack by `shader-info --effects`:
  5,741 shader hashes. Two 300 s runs: GPU 206-220 against 210-227 ms
  (3-7 ms), frame within noise. In the standing scene almost none of the
  GPU time is in those passes: it is ours (emulated mesh calls, page-table
  lookups, copies). Parked; no picture check made.

