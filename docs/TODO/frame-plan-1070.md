# frame-plan-1070

Not a ranked problem: the plan for `frame-100ms` on the owner's card (8 GB,
no mesh shaders, no native 16-bit math), after the quick tricks.

**Where a world frame goes** (release, rays off, merge-gate runs): about
445 ms = preparing ~125 + GPU ~235 + copy-back ~52 (+ waits). Video memory
over budget (~7.8 of 7.4 GB): textures lowered and made resident again
every frame.

## Tricks checked, not levers (do not retry)

- Render scale 0.5: no clear gain (`speed-dead-ends.md` 5): the card's time
  is compute passes and our copies, not pixels.
- 16-bit math: already widened to 32-bit (`emit/bitcode.rs` datalayout,
  `container.rs` `half`), so no slow half-rate math on this card.
- Emulated mesh calls: already batched (~3,500 calls in ~100 batches a
  frame, `mesh.rs`); direct dispatches still one by one (a shortcut there).
- Preparing during the GPU's run (`overlap-submissions.md`): built, no gain;
  preparations stop at snapshots of memory the running submission writes.
- Everything copied (`VICTORY_IN_PLACE=0`): faster, loses the interior
  window's glass (`frame-100ms.md`).
- A lower output resolution: the Series S profile already renders the world
  at 1280x720 (most targets in a run's log) and upscales; render scale is
  the row above.
- Software ray walk on cards without ray hardware: already ours
  (`emit/lower/bvh.rs`), on by default; `VICTORY_RAY_TRACING=off` is the
  quality cut (~75 ms on the GTX 1070).
- Page-table rewrites (two a frame, ~21 ms in diagnostics): hundreds of
  copy changes a frame cause them (sections opened 11-316 and closed
  75-167, buffers released 60-80, found 55-85: `title copies changed per
  frame, by cause`), so only an incremental table would skip them. The
  sections-shown part (~10 ms) with lookups cut: 8-11 ms, no gain
  (branch `claude/shown-memo-parked`).
- The instanced wire-mesh draws (vertex 43cf, pixel 0ce8, 23-100 ms each
  serially timed): their DXIL has no loops, waterfalls or local arrays;
  the pixel program's 12 atomics are read marks (one load, then an atomic
  only for a slot not yet marked), which cost ~0.6 ms on a whole frame
  (`frame-100ms.md`). Left: coverage and overdraw, which need a capture;
  a capture of such a frame (~9.7 GB) does not finish writing in a 300 s
  run: record it with `VICTORY_RECORD_LEAVE_OUT` of what they do not read.
  Measured live instead (2026-12-09, `VICTORY_PROBE_STATS`, run
  `gate-bvh1/stats-wire2`, diagnostics timing): 1.8-2.6 such draws a
  frame, 22-32 ms a frame; per draw ~100-130k vertices, ~56-118k
  triangles, 0.6-1.2 million pixel runs (one to one and a half 720p
  screens): not overdraw. That is ~15 ns per pixel run, ~60 times what
  ~820 instructions cost on this card: the draws stall on memory. The
  console program reads mostly through the scalar unit (54 scalar loads,
  8 vector buffer loads, 6 image ops); translated, 132 `rawBufferLoad`
  per pixel, because constant buffers reached through the heap or a table
  are read as raw views (module notes, "Constant buffers in the heap":
  the title aligns them to 16 bytes, host views need 256). This card has
  no uniform datapath, so each is a per-lane load behind the load of its
  descriptor; only `cbufferLoadLegacy` uses its constant cache. Step 6
  below probed that: not the cause.

## Plan, in order (each measured live, interleaved, before the next)

1. **Shaders' writes in video memory, complete.** Merged: buffers viewed
   for writes copied (`VICTORY_WRITE_COPIES_MB`). Next: views off their
   copy's elements (merged: live 444 and 434 ms against 483, GPU 214 and
   228 against 265, `gate-bvh1/g7-wv-*`), loose windows written by shaders,
   the cap counting copies held rather than made (it is reached in every
   run, during loading: later written views stay in place). Tried, not
   merged (`claude/write-cap-held`): the cap counting copies held was
   slower than main in both interleaved pairs (432/455 against 400/433 ms,
   GPU +18-26: more copies made after loading), and a 512 MB cap was no
   better than 256 (`gate-bvh1/g8-cap-*`, `g9-ch-*`). More written copies
   cost more than they save past this point.
2. **Copy-back only what the CPU reads.** Written copies' bytes come back
   every submission (~52 ms, +10 since step 1). Most GPU-written ranges
   (BVH, culling output, textures drawn by compute) are only read by the
   GPU again. Instead of copying back, protect the written title pages and
   copy back on the CPU's first touch (the guard-fault machinery exists:
   `watch.rs`, VEH). Copy-back order rules (`victory-gpu/CLAUDE.md`) stay:
   a fault waits for the submission's completion. Expect most of the
   52 ms; risk: title threads faulting on hot pages (measure the faults).
   The guard exists: pages disk loads left without bytes are guarded
   without access and filled on first touch (`watch.rs`, `crate::lazy`).
   Two more readers to cover: system calls into a guarded page fail (the
   known `watch.rs` shortcut), and GPU work reading the same pages in place
   later reads title memory, not the copy, so a range read in place by any
   view must still come back at once. First measure: the bytes brought back
   (~110-150 MB a frame, `vramcopy` probe line) split by whether any
   in-place view covers them and whether the CPU touches them before the
   GPU writes them again. That split says little: written copies lie
   inside section views used in place, so nearly all of them are
   "covered". The hazard is narrower: heap slots made before from the
   in-place copy read title memory, so which slots read which bytes
   decides it. Fetch waits are not the cost (about 20 a frame for 28
   submissions, already one list per submission): the volume is
   (120-135 MB a frame, mostly whole marked pages).
3. **Under the video-memory budget.** A quality setting (off = full
   quality) that drops the top mip of the largest title textures, plus
   copies released when idle; frees ~0.5-1 GB so nothing is lowered and
   made resident again each frame (11-20 ms a frame of making textures
   resident, and GPU time varying ±35 ms). Then step 1's cap can grow.
4. **Preparing, by bucket.** Profile with `copystat` on the stable scene;
   the known buckets: heap views made per frame ("heaps synced"), refreshes
   of copies, page-table rewrites. After step 2 fewer snapshots stop an
   early preparation: re-run the overlap branch then.
5. **The top programs themselves**, ranked live by serial stamps (never by
   replay timings). After step 1 (`gate-bvh1/pic-wc5`, ms a frame): an
   instanced draw (vertex 43cf, pixel 0ce8; 10 vertices x 54,220
   instances, up to 51 ms a draw, 2.6 draws) 21.5; mesh ef54 14.9; mesh
   db87 13.1; indirect be6c 12.4 (one dispatch); b22a 12.2; 5124 11.3;
   mesh 6016 7.6. The instanced draw reads its instances from a 64 KB
   copy (cache-sized). Not caused by the write copies: off on the same
   main (`pic-wc0`) it costs 29.8 ms a frame (one draw 55 ms). It only
   appears in some shots of the cutscene, which runs on time, so runs at
   different speeds see it differently: compare rankings of runs at the
   same build and setting only, several runs. Its programs are small (the
   console's: vertex ~310 instructions, 5 buffer and 2 image loads; pixel
   ~820, 9 buffer loads, 4 image loads, 2 samples, no stores), so the cost
   is pixels (overdraw of 54,220 instances) or the loads' memory: next, its
   pixel shader's buffers and where they live (`VICTORY_PROBE_READS`), and
   the pixels it covers (`replay --pixel` on a frame with it, fidelity
   only).
   Found (`draw-notes1`, `VICTORY_SLOW_NOTE_CHARS=6000`): the same programs
   draw 52x13242 (103 ms), 10x54219 (54), 6x62507 (54), 80x2611 (26) in one
   frame, into 6 targets. The pixel program reads, per pixel, views of
   title memory (placed buffers of 960,000 and 998,400 elements, of 2044,
   7392, 23856) and a 47 MB buffer. With everything copied (`serial-ip0`)
   they cost ~1.6 ms a draw against 26-103 in place. Not the reads: the
   notes' placement probe (`draw-notes2`) shows every buffer view they read
   is a copy in video memory already (one 2048-element view in system
   memory, none in place). The run with everything copied lost the
   interior window's glass and wire mesh, so these draws (thousands of
   small instanced pieces, 6 targets) likely drew little there: they cost
   what they draw. Next, fidelity tools only: which pixels they cover
   (`replay --pixel` on a frame with them) and how many times (overdraw,
   discard defeating early depth); then a cheaper equivalent if one keeps
   the picture. `victory sim` only to check a change
   keeps the output; the gain from a live A/B.

Expected if 1-3 land: ~360-380 ms (2.6-2.8 fps); with 4-5, ~3-3.5 fps.

6. **Constants through the constant cache.** Make a host constant buffer
   view per heap constant buffer at its address rounded down to 256 (size
   up to 64 KiB), with the remainder in a per-slot side table (as the
   view-stride table), and lower uniform scalar loads of constant buffers
   to `cbufferLoadLegacy` at row `remainder/16 + offset/16`; raw views
   stay for per-lane and out-of-range reads. First a GPU test on this card
   comparing a draw reading N uniform constants by raw view against by
   constant buffer view (a probe of the lever, not a frame replay); then
   the census, then a live interleaved A/B on the stable scene.
   Probed (2026-12-09, `constprobe` test, run by hand on the GTX 1070,
   1280x720 threads, 264 uniform dword loads each, one dependent load a
   loop): raw view in a descriptor table 1.37 ms, constant buffer view
   1.59 ms, root raw view 3.09 ms. Table raw views (what translated
   programs use) are as fast as the constant cache here: not a lever,
   not built. At that rate the wire-mesh pixel program's 132 loads cost
   about 1 ms a draw, not 12-15: its stall is elsewhere. Note that the
   per-command times of non-serial timing take the tail of the work
   before them (no barrier between), and serial timing (a barrier before
   each command) gave 26-103 ms for the same draws: neither isolates the
   draw. Their own time (2026-12-09, `gate-bvh1/stats-wire3`: the probe
   now makes the commands it names wait for the work before them): 18.3
   ms a frame for 2.2 draws (~8 ms each), of ~400-450 ms of timed
   commands, about 4%. Not the frame's lever; closed. The card's time is
   spread over every program (`frame-100ms.md`, "Where the card's ~430
   ms go").
   Rankings from `VICTORY_GPU_TIMING=1` without serial timing charge a
   command with the unfinished work before it: compute 07f4 (a downsample
   chain, ~410k threads, 4 gathers and 7 image stores each) ranked first
   there at ~31 ms a frame (`stats-wire3`), and alone (`stats-07f4`, the
   probe's wait before it) fell out of the top 15. Rank by serial timing
   or check a candidate with `VICTORY_PROBE_STATS` before working on it.
   Serial ranking (2026-12-09, `gate-bvh1/serial-rank1`, diagnostics,
   rays on, 457 ms of timed commands a frame): wire-mesh draw 0ce8 19.8,
   mesh ef54 14.0 (444 calls), compute b22a 12.7 (26), compute 5124 12.2
   (251), mesh db87 12.0 (987), indirect be6c 8.8, mesh 6016 7.7 (609),
   compute f7c4 7.3, 8080 6.7, caa7 6.5, mesh b7a8 6.3, 6937 6.3, cf9e
   5.1, 4ee6 5.0, cf43 5.0. The top 15 hold ~150 ms; emulated mesh calls
   ~61 ms of it in thousands of calls of ~10-30 us each, so per-call
   cost (their compute pass, barrier and draw) is the family to look at
   next.
   Mesh db87 probed (2026-12-09, `gate-bvh1/stats-db87`): ~700 calls a
   frame of ~700 compute threads, ~400 triangles and no pixel runs each
   (depth only), 17-18 ms a frame, ~17 us a call. But emulated mesh calls
   already run in batches (~3,500 calls in ~100 batches a frame, compute
   passes together then draws, `mesh.rs` notes), and serial timing and the
   probe both put a wait before every call, undoing the batching: per-call
   times overstate this family. Its real share needs a stamp around each
   batch (`mesh::run_batch`), with no wait inside; not measured yet.
   Non-serial timing sums to the frame's GPU time and only moves time
   between neighbours, so the family's share holds there: emulated mesh
   programs ~50-60 ms of ~400 (`stats-wire3`, `serial-rank1`). A batch is
   per call three commands (a record conversion dispatch of the one
   converter pipeline, an indirect compute pass, an indirect draw), with a
   pipeline switch before each pass. Next: stamps at the batch's phase
   boundaries (conversions, compute passes, draws; diagnostics) to see
   which phase holds the time, before changing the batch (one conversion
   dispatch for the whole batch; calls of one program next to each other).
   Measured by kind (2026-12-09, `gate-bvh1/kinds1`, `GPU by kind`, 376
   ms of timed commands a frame): emulated mesh indirect compute passes
   104 ms (3,482 a frame, ~30 us each), their indirect draws 18.6, direct
   mesh passes 7.4 + 10.7, record conversions 4.2: the emulated mesh path
   is ~145 ms, ~38% of the card's time, far more than the per-program
   rows showed. Other dispatches 131, the title's indirect calls 86.
   Why a call costs (`constprobe::one_record_indirect_dispatches`, run by
   hand on the GTX 1070, 1,000 calls of 11 groups alternating two
   pipelines): a one-record `ExecuteIndirect` whose signature sets root
   arguments costs ~2.6 us, root views or root constants alike; one that
   only dispatches, ~0.2 us, as a direct dispatch with root views set by
   the CPU before it. The CPU knows each call's record slot: set it as a
   root constant from the CPU, keep records dispatch-only (draws:
   draw-only, a base vertex and start index into one index buffer), and
   let the translated mesh program read its scratch offsets from its
   record. Saves ~2.4 us on each of ~7,000 calls, ~17 ms (~4.5%). The
   other ~25 us a call is the mesh programs' own work: their translation
   is the next question (programs db87, ef54, 6016, 8ded, cf9e).
   With work in the calls (`VICTORY_PROBE_CHAIN=200` / `1000`, dependent
   loads per thread): root-setting records still add ~2.6 us a call over
   dispatch-only ones (5.6 against 3.0-3.4 us; 15.0 against 13.6), and one
   dispatch of all the calls' groups costs about what the calls do apart
   (3.1, 12.6 us a call): calls overlap on this card, so merging calls
   into fewer dispatches is not a lever; the ~25 us a mesh call is its
   program's own work.
   Correction (read before acting on the numbers above): this repeats
   `frame-100ms.md` (2026-12-07): live, `VICTORY_PROBE_NO_MESH=1` took
   the GPU from 388 to 295 ms, so the mesh path costs ~90 ms a frame (the
   timed kinds' 145 ms are inflated: timed sums exceed the frame's GPU
   wait); the hand-run `mesh` test `indirect_root_views_cost` found the
   root-argument cost first (~20 us after a barrier, ~2.5 back to back),
   and indirect draws with a root view cost as direct ones. So
   dispatch-only compute records save ~2.5 us on ~3,400 compute calls
   plus ~20 us on ~100 batches: ~10 ms a frame, not 17. The rest of the
   ~90 ms is the mesh programs' own work.
   Built (`mesh::run_batch`, one-record calls; `VICTORY_OFF=mesh_only`
   for the old records): the program adds byte offsets from dwords 1-2 of
   `t1` to its scratch addresses, the CPU binds the views to the scratch's
   start and `t1` to the slot's entry the converter writes. Live release,
   same exe, interleaved on/off, runs `mo-on1..6` / `mo-off1..6` in
   `gate-bvh1` (240 s then 300 s): GPU medians on 213, 210, 223, 187, 208
   (mean 208), off 228, 180, 214, 233 (mean 214): ~6 ms less, inside one
   run's ~15 ms spread but in line with the probe. Diagnostics timing
   (`mo-kind-on/off`): indirect compute 43 against 110 ms a frame
   (inflated by the timestamps; the direction holds). Pictures right.
   Failures: off3, off5, mo-kind-off at `victory-image` +0x4e8b4be (main's
   known crash); on5 lost the device 80 s in (3 of 212 runs here did, one
   on main). Unchecked: a replay of a frame recorded with it.
   In-run (`VICTORY_ALTERNATE=mesh_only`, release, world frames): GPU
   227.0 in use against 229.5: ~2.5 ms. The mesh path's split is in
   `redesigns-1070.md`, R3.

## The ceiling

The card's own time after these is still ~150-200 ms. 30 fps (33 ms)
needs the title's memory to be GPU memory without copies (`speed-dead-ends.md`,
"Structural Frame-Budget Math"): on this OS's D3D12, title memory the GPU
uses in place is system memory, which the card writes slowly (step 1's
finding), so the copies cannot simply go. Not planned on this card.
