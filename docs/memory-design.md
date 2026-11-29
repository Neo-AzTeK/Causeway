# Title memory on a PC: design

Agreed with the owner, 2026-11-27. Replaces the earlier proposal (host
copies moved to video memory). Nothing below is built yet except where it
says so. It rests on the measurements in `docs/frame-cost.md` (H0.1-H0.6).
Live work stays in `docs/problems.md`.

## The problem

The console gives a title about 13.5 GB that its CPU and GPU share. We run
the title's memory as host memory in our process, and add our own on top:
buffer copies the PC GPU reads, detiled textures, snapshots, pipeline
caches. Our process holds about 32 GB of private memory, and video memory
is full. The title's texture slots read empty because the textures they
name do not fit.

What the memory we track holds, by who writes it (H0.1, two minutes in one
world scene, 64 KiB pages):

| written by | share | likely contents |
|------------|-------|-----------------|
| disk loads (DirectStorage, file reads) | 52% | textures, meshes, other assets loaded for the GPU |
| nobody, for minutes | 44% | GPU-only memory (render targets, GPU outputs) and loaded data at rest |
| the title's CPU code | 3% | constants, command data, state the GPU reads |
| our write-backs of GPU results | 1% | |

So about 96% of what the GPU uses is never written by the title's CPU. That
memory needs to exist only on the GPU.

## Principles

1. **The console's budget is the target.** The title's own memory counts
   once. Everything we add has a stated budget and a reason.
2. **Each byte lives where its users are.** Data only the GPU uses lives
   only in video memory. Data the CPU writes lives in RAM, and the GPU gets
   it in place or as an upload per change.
3. **Assets come from disk, not from RAM.** Loaded data is streamed from
   its file to video memory when the GPU first uses it. The title's pages
   for it stay empty.
4. **The title never sees a difference.** Its pages that we leave empty are
   guarded; a CPU access fills them first (from disk, or from the GPU).
5. **Lazy, one frame late at most.** What shaders pick at run time is made
   when seen used and appears a frame later; what was not used for a while
   is evicted. PC games stream textures the same way.
6. **Every card works.** Placement follows `Caps` and the live budget
   (`vram.rs`). What does not fit in video memory goes to system memory:
   slower, never missing.
7. **Caches are bounded.** No cache grows with play time (the pipeline
   library reached 2.2 GB and was copied whole to save it).

## The design

### Disk loads keep their source

Our DirectStorage (`victory-hle` `dstorage`) knows, for each request, the
file, offset, size, compression and destination address. It records that
as the destination's **source**, per page. A load decodes into the
destination as today until step 2 lands; after it, a load into memory the
GPU will use writes nothing and only records the source.

### The GPU's copy is made from the source

When a texture or buffer is made over memory with a source, the bytes come
from the file: read, decompressed (BCPack, zlib, as `dstorage` does now),
detiled for textures, and uploaded to video memory. That copy is the only
one. The title's pages there stay unbacked and guarded.

### GPU-only memory lives only on the GPU

Memory the title allocates for its GPU (physical pages, GPU-flagged pools)
and that no CPU code writes, such as render targets and GPU outputs, has
its home in video memory. Its title pages stay unbacked and guarded.

### A CPU access fills the page first

Guarded pages fault on access (the guard machinery in `watch.rs`). The
handler fills the page and lets the access go on:

- a page with a source: read from the file again;
- a page the GPU wrote: copied back from video memory (a readback of that
  page, waited on);
- a page never written: zeros.

A CPU write afterwards makes the page CPU-written: it then stays in RAM, and
the GPU's copy takes the change as an upload. Pages that fault often are
kept backed (a share of frames, not a fixed time).

### Textures are made when used, evicted when not

Shaders pick most textures by index at run time, so the CPU cannot know
beforehand which a draw reads. Shaders mark what they read (read marks,
on by default, `VICTORY_READ_MARKS=0` turns them off; they must get cheaper, such as
one mark per draw and slot, not per pixel). A slot read empty is made for
the next frame from its source; a texture no shader read for a while is
evicted and its slot made empty again. Over budget, textures go to system
memory instead of being left out.

### Textures detiled once, kept on disk

A texture's host bytes depend only on where its tiled bytes come from and
how they are laid out, so they are made once and kept (`store.rs`, under
the cache folder's `textures`, never in the repository):

- **Recipe.** A texture whose memory is still, page for page, the
  untouched bytes of one disk load (`watch`'s lazy pages) has a recipe:
  the load's source (file path, size and time, offset, compression, which
  `dstorage` gives as the load's key), where in the load the texture
  starts, the console layout (`victory_formats::texture::Desc`) and the
  host's footprints. Its hash names the entry, so a changed file, layout,
  host GPU or store format never serves an old entry.
- **Entry.** The host's bytes in the footprints' layout, as an upload
  copies them, compressed losslessly (deflate). The GPU can only sample
  block formats, so this saves disk and reads, not video memory.
- **At run time** a texture with a recipe is uploaded from its entry: no
  decode of the load, no detiling, no read of title memory. Without an
  entry it goes the old way, and its recipe is added to the store's
  `wanted` list. Memory the title wrote is never served from the store
  (its pages are no longer lazy).
- **Before run time** `victory textures` makes the entries the `wanted`
  list names, from the game's files, in parallel, with no title running.
- **Lossy, optional** (`VICTORY_LOSSY=1`, `crate::lossy`): sampled 8-bit
  RGBA 2D textures are made in BC7 on the host, a quarter of the bytes in
  video memory, their texels encoded on upload (BC7 mode 6,
  `victory_formats::bc7`, on the CPU). It changes the picture, so it is off
  by default. Not yet from the store: entries hold uncompressed bytes, and
  `victory textures --lossy` is not built.

What this makes possible: a texture that can be made again cheaply can
have its video memory given up when idle, not only lowered in priority
(next step below).

### CPU-written memory stays in RAM

The ~3% the title's CPU writes keeps today's path: the GPU uses it in place
where the device opens its memory (sections, built), else a copy refreshed
per change.

## Steps, each with what it must show

| step | change | must show |
|------|--------|-----------|
| 0 | measure: bytes per class at one moment, process memory by owner, whether the title's CPU reads loaded data, and bytes the GPU uses per frame | the numbers below are known |
| 1 | record sources of disk loads, per page | every loaded page has a source; a re-read from it equals what was loaded |
| 2 | textures from sources, title pages left unbacked and guarded | the picture is not worse; process memory falls by the texture bytes |
| 3 | buffers from sources the same way | as step 2, for buffers |
| 4 | GPU-only memory in video memory only, filled back on CPU access | copy-back and snapshots fall; no title read sees stale bytes |
| 5 | textures made when read, evicted when not; system memory when over budget | no slot reads empty for more than a frame; video memory under budget |
| 6 | prepare the next submission while the GPU runs (H7.1) | frame time below preparing + GPU |

## Built so far

- **Physical-page sections used in place** (`inplace.rs`, `xmem.rs`): the
  device opens committed sections under 4 GiB only (probe
  `sections_the_device_opens`), so physical pages are committed sections of
  1 GiB at most. One world run: median frame 500 ms against ~880-980.
  **Conflicts with principle 1:** the sections' 6.1 GB are committed up
  front, and a boot met this machine's commit limit. To decide after step 0:
  keep them for CPU-written memory only, or reserved by default.
- **Pipeline library** saved less often when big, and never by aborting.
- **Read marks** in shaders, opt-in.
- **Idle host textures evicted** (`vram.rs`, `resource.rs`; `VICTORY_EVICT=0`
  lowers only): one idle 2 s or more that nothing else holds (no heap slot,
  no list) is evicted when over the pressure mark, the rest lowered; the
  next use makes it resident before its submission. One world run: 76 MB
  evicted while 2.3 GB of idle textures stayed held by other references;
  making textures resident cost 0.2-0.6 ms per frame.
- **Lossy textures**, opt-in (`VICTORY_LOSSY=1`, `lossy.rs`,
  `victory_formats::bc7`): sampled RGBA textures made in BC7 mode 6,
  encoded on the CPU when uploaded. One run: only 75 textures qualify
  (95 MB in RGBA made in 26 MB); the title's textures are mostly block
  formats already.

## Step 4, first part: copies shaders use in video memory, written back

Why first: one compute program (c42a3195, `docs/frame-cost.md`) costs
~190 ms a frame because its memory (loose 4 MiB windows, a 40 MiB title
buffer) is in system memory, ~170 ns per 16-byte access over the bus; in
video memory it costs under ~12 ms. The probe that moves copies there
(`VICTORY_PROBE_VRAM_COPIES`, `vramcopy.rs`) already copies what the CPU
wrote into video memory before each submission, but leaves what shaders
wrote there: the title never sees GPU results. This part keeps today's
model (a host copy per title range, compared and written back) and fixes
only where the GPU's bytes are:

1. **Written back.** After a submission, before any copy-back, the pages
   that will be copied back from copies in video memory (each list's
   page-table marks, the view-write marks, the declared `GpuWrite` ranges)
   are copied from video memory to the copy's system buffer in one list,
   waited for; copy-back then runs unchanged.
2. **Within the budget.** A copy goes to video memory only where the budget
   has room, first the copies shaders write, and host textures are lowered
   or evicted before buffers fall to system memory (principle 6).
3. **Smaller windows.** Loose copies are 4 MiB windows around any address
   shaders touch: 5.6 GB in one run when all went to video memory. They
   need to shrink to what shaders use before step 2 can hold them.

Must show: the picture is not worse (same frames, no new black or flat
frames), title memory sees GPU results (tests: a shader write to a copy in
video memory reaches title memory), and GPU time per world frame falls by
about c42a3195's share.

Item 1 built (3cda037, probe only: `VICTORY_PROBE_VRAM_COPIES`,
diagnostics builds). One 150 s run each on one binary, GTX 1070, Series S,
copies forced past the budget (`=force`) against none: timed GPU work 900
ms a frame against 1,374 (first 7 world windows 518 against 835),
c42a3195 out of the costliest; median frame 1,833 ms (247 preparing, 1,255
GPU, 293 copying back) against 1,967 (327, 1,571, 47); no black frames,
no device removal. Copying back grew because a declared range came back
whole from video memory (1.2-2.1 GB a frame), including ranges that keep
no snapshot (their marked pages are compared) and ranges overlapping ones
already brought back.

Then (8dcb8ba): what the copy-backs will read comes back in one list and
one wait before them (`shadow::bring_back_due`): the marked pages, and
the declared ranges only where a snapshot makes them compared; each copy
brings a byte back once per copy-back. 150 s runs on one binary (with
`main`'s thread-count fix), forced against none: 0.16-0.24 GB a frame
brought back (about 3/4 declared ranges, 1/4 marked pages, ~17 waits),
copying back 68 ms against 41 (293 before), timed GPU 716 ms a frame
against 1,112, median frame 1,267 against 1,699 ms; no device removal.
Pages marked through the page table still come back one by one (none in
these runs).

Item 2 (3dfa789): a copy goes to video memory while what is resident less
the lowered textures, with the copy, stays under 85% of the budget
(`vram::has_room_for_copy`): past the 75% where idle textures are
lowered, under the 90% textures shaders read may reach. 150 s on one
binary (`VICTORY_PROBE_VRAM_COPIES=1`): video memory 7.0-7.25 GB of a
7.46 GB budget (forced: 7.6, past it), host textures 3.6 GB resident
(forced 2.2, none 4.4); over 4,096 copies (1.9 GB) placed, over 4,096
(1.65 GB) kept in system memory. Timed GPU 797 ms a frame (forced 716,
none 1,112), median frame 1,199 ms (forced 1,267, none 1,699), copying
back 36 ms (none 41); c42a3195 109 ms a frame (none 190): part of its
memory is among the copies kept. One black frame, as with none. Copies
shaders write do not go first: placement is decided when a copy is made,
mostly by a read, and a copy never moves.

Item 3, measured first (`VICTORY_PROBE_LOOSE_USE=1`, run loose-use-1): at
the end of 150 s, 789 loose copies of 3.5 GB, 3.1 GB of distinct pages
(windows of different lengths copy the same memory twice), of which views
asked for 1.5 GB; no page went back through the page table. Not shrunk:
pages views do not ask for may be what page-table reads need (reads are
not marked, only misses), and every list already misses pages, so none
of its page-table writes go back (`memory-misses`, `docs/problems.md`).
Copies for missed committed pages (`VICTORY_COVER_MISSES=1`, e959ff4)
did not end the misses: up to ~2,900 missed pages a stats window are not
committed. Next: why shaders reach those, then smaller windows.

## Unknowns that decide the order

- How much of the 52% loaded memory is textures, and how much buffers.
- Whether the title's CPU reads loaded data (headers, CPU-side copies of
  meshes): if often, guarding it costs faults.
- Bytes the GPU uses in one frame: whether one frame fits in this card's
  ~7.2 GB budget, and how much falls to system memory.
- How much of the 6.1 GB of physical pages the title touches.

## Risks

- **Aliases.** The title maps one physical page at several addresses; a
  fill must reach every view (`xmem::aliases` knows them).
- **Data changed after loading.** The title may patch loaded data in place;
  the guard sees the write, and the page becomes CPU-written.
- **Disk throughput.** Re-reads from files cost time; a texture is read once
  per making, and eviction must not make the same texture again every frame.
- **Fault cost.** Each fill stops a title thread; pages that fault often
  stay backed.
