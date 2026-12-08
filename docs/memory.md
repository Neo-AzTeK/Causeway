# Title memory and frame cost: design

What a world frame spends its time on, what was learned, and the memory design
that follows. Conclusions only: figures, runs and dates stay on the
developer's machine. Live work is in `docs/TODO/`.

## Where a world frame's time goes

The host waits for the GPU after each submission, so a frame is about
preparing + GPU + copy-back. Dropped work makes each of them smaller than the
full frame would be.

- **Preparing** (submitting thread), about half the frame. Heap texture
  uploads are the largest part (every submission asks each texture whether its
  memory changed, and a changed texture is uploaded whole); then refresh
  batches, buffer copies and descriptor heap sync.
- **GPU**, about half. Three compute programs take nearly half of it: two
  near-identical wave-64 programs with cross-lane work, and a small buffer
  copy whose memory is in system memory. Draws are under 1% each.
- **Copy-back** of pages shaders marked: small next to the two above.
- **Recording draws** on title threads, in parallel: making host views of
  buffers (`for_view`) and bindless records, behind one heap lock.

Draws are not the cost: dispatches are on the GPU, and preparing is per
submission, not per draw.

## Hypotheses

Kind: **impl** (our implementation), **missing** (a feature we lack),
**design** (a choice several parts depend on). When one is settled, write its
result here in one line.

Settled:

- **H0.1 (design), confirmed:** the title's CPU writes very little of what we
  track (a few %). About half is disk loads, about half is written by nobody
  for minutes (GPU-only memory and loaded data at rest).
- **H0.2 (missing), partly confirmed:** heap kinds say little (most buffers
  sit at addresses the title maps itself). The console bits the title gives
  its own memory calls do: virtual memory with protection bit 0x800 is never
  written after allocation. The big GPU heap needs per-buffer classes.
  In the world (2026-12-08, run classes-1, 60-frame windows): of ~76,000
  64 KiB pages tracked a frame, ~25,000 are 0x800 memory, written by no one
  in the window but a few disk loads (no CPU, no GPU writes). Tracking them
  only through their loads looked like the model's first saving; timed
  apart (run classes-2, probe branch not kept), no buffer refresh check
  falls on a copy wholly in that memory (0 of ~165,000 a frame, which take
  ~20 ms in all): it reaches the GPU otherwise (textures), and leaving it
  to its loads saves nothing on that path.
- **H0.4:** the streaming volume is real: the title keeps loading in a still
  scene and reloads what it dropped, to other places. **H0.5** refuted: our
  memory answers never change during a run. **H0.6** (its streaming follows
  what the GPU reports) parked: it needs the title's streaming inputs found.
- **H1.2** refuted as a large cost: our write-backs are about 1% of tracked
  pages.
- **H6.1** mostly refuted: moving host copies to video memory does not change
  GPU time in general. The exception is the small buffer copy above: each
  access through system memory costs about 100 times more than in video
  memory. Forcing all copies into video memory overruns the budget; step 4
  places them within it.
- **H6.2** refuted: the copy counts are sane.
- **H6.6:** a one-off second-long command is device trouble (paging, a GPU
  fault, a device drifting toward removal) landing on whatever runs. Rank
  programs only from runs without a device removal, outliers apart.
- Sub-dword stores done as two atomics were not the main cost of the wave-64
  programs. They are a compare-exchange loop now, so that lanes racing for
  one byte leave one value, as on the console.
- **H6.3** parked: on `main` now the two wave-64 programs cost about a fifth
  of what they did per dispatch (why is not traced), about 2% of timed GPU
  work, so waves of 64 are not what a frame waits for on this card. An AMD
  run would still show what pairing waves costs (`other-machine-runs`).
- **H6.5:** idle gaps outside timed commands are about 5% of the GPU part
  (GPU-timing runs on `main`); one run where they were larger did not repeat.

Open, each with its test:

- **H0.3 (design), confirmed** (2026-12-08, `VICTORY_LAZY_BACK=probe`, run
  lazyprobe-1): of ~2,500 pages shaders write a world frame, the title's
  CPU touches ~27 after copy-back (~10 reads, ~17 writes), about 1%.
- **H1.1 (impl):** 64 KiB pages magnify small writes. Compare a copied page
  with its old bytes in 64-byte pieces.
- **H1.3 (design):** one title page lives in several host copies (buffer,
  loose window, single-view, page-table copies), each refreshed apart.
  Compare bytes refreshed with distinct title bytes refreshed.
- **H1.4 (impl):** kernel reads are slower than a plain copy; the safe copy
  (`safecopy.rs`) replaced them for title copies.
- **H1.5 (impl):** checking costs more than copying, and diagnostics timers
  sit on that path. Compare with a release build.
- **H2.1 (impl):** each forced flush before a snapshot ends a refresh batch
  early. Compare refresh time per byte with and without shader writes.
- **H3.1 / H3.2 (impl):** heap sync rechecks every slot of a written page, and
  the title rewrites equal descriptors. Count changed slots per written page,
  and rewrites with unchanged bytes.
- **H5.1 (impl):** the same buffer views are made again every frame. Count
  views whose key (address, length, stride, format) was seen the frame
  before. **H5.2:** one heap lock serialises recording threads. **H5.3
  (missing):** buffer descriptors read as addresses through the page table
  would remove most views.
- **H6.4 (impl):** translated code does more per access (page-table lookups,
  bounds). Compare instruction counts for the top programs.
- **H7.1 (design):** the wait after every submission exists for copy-back and
  snapshots; memory with a single home needs neither, so the next submission
  could be prepared while the GPU runs (keeping the order in
  `crates/victory-gpu/CLAUDE.md`).

Missing functionality also hides cost: dropped draws (descriptor slots),
untranslated programs, shader writes to memory with no host copy, two device
methods. Once added, each brings more recording, refreshes and GPU time.

## Principles

1. **The console's budget is the target.** The title's own memory counts once;
   everything we add has a stated budget and a reason.
2. **Each byte lives where its users are.** GPU-only data lives only in video
   memory. CPU-written data lives in RAM; the GPU uses it in place or as an
   upload per change.
3. **Assets come from disk, not from RAM.** Loaded data is streamed from its
   file to video memory when the GPU first uses it; the title's pages for it
   stay empty.
4. **The title never sees a difference.** Pages we leave empty are guarded; a
   CPU access fills them first (from disk, or from the GPU).
5. **Lazy, one frame late at most.** What shaders pick at run time is made when
   seen used and appears a frame later; what is unused for a while is evicted.
6. **Every card works.** Placement follows `Caps` and the live budget
   (`vram.rs`). What does not fit in video memory goes to system memory:
   slower, never missing.
7. **Caches are bounded.** No cache grows with play time.

## The design

- **Disk loads keep their source.** Our DirectStorage (`dstorage`) records each
  load's file, offset, size, compression and destination as the destination
  pages' source.
- **The GPU's copy is made from the source:** read, decompressed, detiled for
  textures, uploaded. That copy is the only one; the title's pages stay
  unbacked and guarded.
- **GPU-only memory lives only on the GPU**, its title pages unbacked and
  guarded.
- **A CPU access fills the page first** (the guard in `watch.rs`): from its
  source, from video memory if the GPU wrote it, else zeros. A CPU write makes
  the page CPU-written: it stays in RAM and the GPU takes the change as an
  upload. Pages that fault often stay backed.
- **Textures are made when used, evicted when not.** Shaders mark what they
  read; a slot read empty is made for the next frame; a texture unread for a
  while is evicted. A texture takes only the levels the title maps (reserved,
  `tiles.rs`). Nothing waits for a texture: residency is asked for on the GPU's
  timeline.
- **Textures detiled once, kept on disk** (`store.rs`, under the cache folder):
  entries named by a recipe (the load's source, where the texture starts, the
  console layout, the host footprints). Replaced by the tile store below.
- **CPU-written memory stays in RAM**, used in place where the device opens it
  (sections), else a copy refreshed per change.

### Multi-tier `Caps` VMM and backend architecture

Every 64 KiB title page has one authoritative home (`DiskLazy`, `HostRam`,
`DeviceVram`, or `DriverUnified`) tracked by a central Title VMM (`vmm.rs`).
Pure `&Caps -> Plan` planners (`caps.rs`) choose the backing tier and OS/driver
fast paths without branching on vendor or driver:

1. **GPU addressing tiers (`caps::memory_backend`):**
   - **Tier 1 (Native Vulkan / Unified / UMA / Patched RADV):** hardware GPU
     virtual addresses (`VK_KHR_buffer_device_address` + sparse binding /
     `VK_EXT_external_memory_host` / driver VA alias); no software page table.
   - **Tier 2 (Stock D3D12, 40-bit VA & Tiled Tier 2+):** one `2^40` reserved
     buffer (`CreateReservedResource` + batched `UpdateTileMappings`) mapping
     each page directly to its single VRAM or upload/RAM heap tile.
   - **Tier 3 (Fallback):** bounded software page table (`memory.rs`) over
     single-home heaps.
2. **Sparse VRAM tile pool + `DiskLazy` + optional native swizzle:**
   - Disk-loaded texture pages stay unbacked (`DiskLazy`); host textures are
     reserved/sparse images backed by one budgeted VRAM tile pool (`tiles.rs`).
     Cold tiles unmap to `NULL` (safely reading zero on Tiled Tier 2+ / Vulkan
     sparse without hanging heap-indexed shaders).
   - Where `caps::native_swizzle` holds, sample console 64 KiB layouts in place
     without detiling.
3. **Allocation-class coherency & dirty tracking (`caps::dirty_tracking_plan`):**
   - `DiskLazy` / GPU-only (`0x800`): zero dirty tracking (guarded only for
     rare CPU faults).
   - `PAGE_WRITECOMBINE`: direct CPU-mapped VRAM via ReBAR / `GPUUploadHeap` or
     Tier 1 pools.
   - General RW: ranked OS dirty tracking (`userfaultfd-wp` -> `GetWriteWatch`
     -> `VirtualProtect`/VEH), paired with an async pipelined submission lane.
4. **Dual-pool live governor (`vram.rs`):**
   - Samples `LOCAL` VRAM, `NON_LOCAL` GTT/shared memory, and OS free RAM.
   - Sheds memory proportionally: unmaps cold sparse tiles -> demotes cold VMM
     pages (only while GTT/RAM headroom holds) -> discards clean `DiskLazy`
     pages back to disk (`DiscardVirtualMemory` / `madvise(MADV_DONTNEED)`) ->
     clamps mip-0 under extreme pressure.
5. **Native Linux/Vulkan backend + direct SPIR-V emitter (`caps::backend_plan`):**
   - On Linux (under Wine for PE loading), a Unix-side bridge exposes native
     `userfaultfd`, `madvise`, `io_uring`, and host Vulkan alongside a direct
     `victory-shader::ir -> SPIR-V` emitter (`PhysicalStorageBuffer64`,
     native `SubgroupSize = 64`, `VK_EXT_descriptor_buffer`).

Rollout order: (1) shared Title VMM + sparse tile pool + dual-pool governor +
`Caps` planners on existing D3D12; (2) D3D12 Tier 2 (`2^40` reserved buffer +
`GetWriteWatch` + async lane); (3) native Vulkan backend + direct SPIR-V
emitter + Linux Unix bridge; (4) `Caps`-gated hardware/driver extensions
(native swizzle, HMM/SVM, GPU DirectStorage decompression).

### Textures built from loads, tile by tile

Replaces the per-submission heap texture uploads, with PC DirectStorage as a
dependency. Why: the slow part is reading title memory (lazy pages decoded
again), not detiling.

1. **The unit is a 64 KiB block, one host tile** (64 KiB swizzle modes); a
   4 KiB-mode page is backed per level. Linear textures stay on the CPU way.
2. **Built when loaded, not when drawn:** a finished request is decoded once on
   a worker; a compute queue of ours detiles each block into its tile.
3. **Changes are events, not polls:** a load, a title CPU write, a copy on a
   title list or a remap marks tiles dirty.
4. **A submission drains a ready list:** it writes the heap slots whose tiles
   are done, in proportion to what changed.
5. **The store holds detiled tiles**, compressed with GDeflate and named by what
   makes their bytes; later runs read them through PC DirectStorage.
6. **Eviction is cheap:** a tile is made again from its entry.

Kept on the current path: textures the GPU writes, depth, 3D and MSAA.

Built: the ready list (`texture::mark_ready`), the worker that reads changed
tiled pages ahead (`texture::builder`), detile on our compute queue
(`copyqueue::Kind`); off with `VICTORY_OFF=ready,build,detile_queue`. Not built:
reserved tiles per block, sources per physical page, the tile store.

Open: more than half of uploaded texture bytes have no writer seen, so loads
may not cover them.

## Steps, each with what it must show

| step | change | must show |
|------|--------|-----------|
| 0 | measure bytes per class, process memory by owner (`ledger.rs`), CPU reads of loaded data, bytes the GPU uses per frame | the unknowns below are known |
| 1 | record sources of disk loads, per page | every loaded page has a source; a re-read equals what was loaded |
| 2 | textures from sources, title pages unbacked and guarded | the picture is not worse; process memory falls by the texture bytes |
| 3 | buffers from sources the same way | as step 2, for buffers |
| 4 | GPU-only memory in video memory only, filled back on CPU access | copy-back and snapshots fall; no title read sees stale bytes |
| 5 | textures made when read, evicted when not; system memory over budget | no slot reads empty for more than a frame; video memory under budget |
| 6 | prepare the next submission while the GPU runs (H7.1) | frame time below preparing + GPU |

**Step 4, first part** (`VICTORY_VRAM_COPIES`; on by default since
2026-12-06 for copies of 16 MiB and more, `docs/TODO/frame-100ms.md`): copies
shaders use go to video memory, and what shaders wrote there is brought back
before copy-back.

1. **Written back:** in one list and one wait per submission, each byte once
   (`shadow::bring_back_due`). Built.
2. **Within the budget** (`vram::has_room_for_copy`): host textures are lowered
   or evicted before buffers fall to system memory. Built; a copy's place is
   fixed when it is made: copies made for shaders' writes, or whose range an
   earlier run saw shaders write (`written-copies.txt` in the cache), go
   there whatever their size (frame ~1,400 -> ~1,100 ms,
   `docs/TODO/frame-100ms.md`).
3. **Smaller windows**, dropped: loose copies are 4 MiB windows, about twice
   what views ask for, but nine tenths of them sit in video memory already.
   1 MiB windows nearly halved their bytes, all in video memory, but nearly
   doubled preparing and multiplied bring-back waits by six (more copies,
   more pages held by two of them); that run also crashed once.

## Built so far

- **Physical-page sections used in place** (`inplace.rs`, `xmem.rs`): sections
  of at most 1 GiB, which the device opens. Frames about halved, but their
  commit is taken up front (conflicts with principle 1): decide after step 0.
- **Idle host textures evicted** (`VICTORY_EVICT=0` only lowers them). Most
  idle textures stay held by other references, and eviction frees no RAM: only
  releasing a texture frees its commit.
- **Reserved textures and residency without waiting** (`tiles.rs`; off with
  `VICTORY_RESERVED_TEXTURES=0 VICTORY_TEXTURES_WAIT=1`): fewer slots read
  empty, less video memory.
- **Host textures made on first reach**, read marks, the pipeline library saved
  less often when big.

## Tried and dropped

- Lossy host textures (BC7 on the CPU): the title's textures are block formats
  already.
- Opening the runtime's 64 KiB views in place: pins them, so the title's
  unmaps fail and it crashes. Sections opened whole replaced it.
- Heap slot search as a bitmap: recording fell, frame time did not.
- A load before each written-page mark's atomic; one atomic per wave: no change.
- 1 MiB loose windows (step 4, item 3): fewer bytes, a slower frame.

## Unknowns that decide the order

- How much loaded memory is textures and how much buffers.
- Whether the title's CPU reads loaded data (guarding it would cost faults).
- Whether one frame's GPU bytes fit this card's budget.
- How much of the physical pages the title touches.

## Risks

- **Aliases:** one physical page mapped at several addresses; a fill must reach
  every view (`xmem::aliases`).
- **Data changed after loading:** the guard sees the write; the page becomes
  CPU-written.
- **Disk throughput:** eviction must not remake the same texture every frame.
- **Fault cost:** each fill stops a title thread; pages that fault often stay
  backed.

## Where the evidence comes from

- Preparing parts: `copystat` lines of a smoke run, world frames only.
- GPU ranking: `VICTORY_GPU_TIMING=1`, `GPU by program` and `slow list command`
  lines.
- A program's console code: `VICTORY_DUMP_SHADERS` (outside the repository).
- Title-thread waits: `VICTORY_STACKS`, `cargo xtask stacks --tally`.
