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

A texture takes only the levels the title holds. The title places a
texture's whole chain of levels and maps some (streaming): when host
textures are made, about three quarters of their bytes are levels it has
not mapped; of those resident, about a third. Where the host allows it
(tiled tier 2: a tile not mapped reads zeros), such a texture is reserved
and its levels are backed by heaps of its own as the title maps them
(`tiles.rs`); residency moves those heaps.

Nothing waits for a texture. Residency is asked for on the GPU's timeline
(`EnqueueMakeResident`; the lists that may reach it wait on the GPU), and
textures the slot queue makes are made on threads of their own: a slot
stays empty until its texture is made and resident, so a frame may draw
without a texture that the next has.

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

What this makes possible: a texture that can be made again cheaply can
have its video memory given up when idle, not only lowered in priority
(next step below).

### Textures built from loads, tile by tile (decided 2026-11-29)

The owner chose it on 2026-11-29 to replace the per-submission heap
texture uploads, which are about half of preparing, with PC DirectStorage
as a dependency and the store below.

**Built so far (2026-11-29, tested on the host GPU, not yet compared on a
title run):** the ready list (`texture::mark_ready`, `bindless::uploads`:
events list a texture, a submission looks only at those); a worker
(`texture::builder`, `Staging::build`) that reads the changed tiled pages
of GPU-way textures ahead, so a load's pages are decoded once there; the
GPU way's detile and copy on a compute queue of ours (`copyqueue::Kind`,
`detile::Plan::record`). Switches `VICTORY_OFF=ready,build,detile_queue`.
Not built: reserved tiles per block, sources kept per physical page, the
tile store through PC DirectStorage. The worker is woken by page events and
by the end of each DirectStorage request (`title_memory_loaded`); the
compute queue runs inside the submission's GPU timeline (it needs the
main queue's texture states, so it is recorded with the submission), not on
its own clock.

**Why textures cost time now** (smoke-tilesD/G, Series X, world):

- Every submission asks each texture its heaps view whether its memory
  changed: ~140,000 a frame (`bindless::uploads`).
- A changed texture is uploaded whole, even when one level arrived, and
  levels stream in one at a time: 500-1,200 MB uploaded per 5 s for
  160-430 MB changed.
- Reading its memory is the slow part, not detiling: the GPU way (the
  CPU copies tiled bytes, a shader detiles) took 52 s for 22 GB in a
  run (~0.4 GB/s), the CPU way 1.9 s for 5.9 GB. The memory is mostly
  lazy pages, so each read decodes the disk load again (8.5 GB read
  from sources in a run, through a 100 MB decode cache).

**How the console loads textures**, as we understand it: a DirectStorage
load is decompressed (zlib, then BCPack, then an optional shuffle) on
the way to memory and lands in the GPU's tiled layout; nothing touches
it afterwards. Textures are packaged so that 64 KiB pages, or whole
levels, load and drop on their own. In the 64 KiB swizzle modes each
64 KiB block is one rectangle of texels, sized by bytes per element, and
the levels smaller than a block share one block at offset 0. D3D12's
64 KiB tiles follow the same sizing, so one console block is one host
tile (checked per texture against `GetResourceTiling`).

**The design:**

1. **The unit is a 64 KiB block, one host tile.** Host textures are
   reserved (`tiles.rs`): a tile is backed when its block holds data.
2. **Built when loaded, not when drawn.** A finished DirectStorage
   request is decoded once on a worker, into an upload buffer; a compute
   queue of ours detiles each block into its tile. The title's pages
   stay lazy. Sources are kept per physical page, so a texture placed or
   mapped over those pages later finds them.
3. **Changes are events, not polls.** Texture bytes change only through a
   load, a title CPU write (the guard sees it), a copy on a title list,
   or a remap; each marks its tiles dirty. No scan of the heaps.
4. **A submission drains a ready list:** it writes the heap slots whose
   tiles are done (by our queue's fence), work in proportion to what
   changed. A list binding a texture not ready yet waits for it on the
   GPU, not the CPU.
5. **The store holds detiled tiles**, compressed with GDeflate. An entry
   is named before anything is decoded, by what makes its bytes: the
   load's source, where in the load the block starts, the swizzle mode
   and the host format (bytes per element follow from it); the block of
   small levels at offset 0 also by the texture's size. Modes detiled
   per level keep one entry per level, named the same way with the
   level's layout. Loads from memory, with no file, are named by a hash
   of their bytes. The worker that decodes a load writes the entries for
   it during the run; later runs read them through PC DirectStorage,
   decompressed on the GPU into an upload buffer and copied into the
   tile: no CPU work per byte, no detile. Per-tile names fit textures
   that stream in over many loads, which per-texture recipes (above) do
   not; this store replaces them, the `wanted` list and
   `victory textures`.
6. **Eviction is cheap:** a tile is made again from its entry (a read and
   a GPU decompress), so idle tiles can be dropped and video memory stays
   bounded.

What it should show: heap texture uploads near 0 ms of preparing (~550
by default, 125-240 with `VICTORY_SPREAD_UPLOADS=1`); each load decoded
once per run, none with an entry; textures ready before their first
read in most cases, since titles load ahead of drawing.

**Kept on the current path:** swizzle modes whose pipe XOR spans blocks
(not uploaded today); the 256 B, 4 KiB and linear modes, detiled per level
but still by events; textures the GPU writes, depth, 3D and MSAA.

**To measure before building:**

- Which swizzle modes sampled textures use, by bytes: the share the
  block-per-tile path covers (a count where textures are made).
- Where the pages of uploaded textures with no writer seen come from
  (19.8 GB of upload pages in smoke-tilesG, against 9.7 GB written by
  the kernel and 4 MB by title code): DirectStorage into physical pages,
  or in-place sections whose writes we do not see. It decides whether
  loads cover nearly all texture bytes.
- PC DirectStorage as a dependency (redistributable; GPU decompression on
  any D3D12 GPU, with a CPU fallback): accepted by the owner, 2026-11-29.

**Measured** (smoke-tilesH2, Series X, 20 world lines, line "tracked
texture uploads by origin"; bytes of tracked uploads, a page counted
each time it is uploaded, 32.5 GB in all):

- Swizzle modes: 4 KiB S 15.2 GB (51%), 64 KiB D 8.8 GB (30%), linear
  5.9 GB (20%), no pipe-XOR mode. Block-per-tile covers the 30%; a
  4 KiB-mode page is 16 blocks of a level, so the unit becomes a page
  (the texels its blocks hold), backed per level. Linear textures are
  the CPU way (6.0 GB in 2.2 s), already cheap.
- Origin: 19.4 GB of the pages are shown by in-place sections, 9.3 GB
  are other memory, 3.8 GB lazy pages, nearly none filled from a load.
  By writer: the kernel (loads, file reads) 10.7 GB, plus the lazy
  3.8 GB; nobody seen 17.1 GB (8.6 GB in sections, 8.5 GB elsewhere);
  GPU work ~1 GB; title code 12 MB.
- First page (the mip tail): neither lazy nor filled for 50,483 of
  53,027 uploads, so the store cannot name them.

So the title's code does not write textures, loads explain under half
of the bytes uploaded, and more than half have no writer seen. Loads
into physical pages skip `kernel_will_write` and show no writer, but
they were 339 MB against 4,047 MB of loads to addresses. The byte
counts in this section take each upload at its texture's whole size,
while the GPU way reads only the subresources over changed ranges
(`detile::Plan::record`), so they overstate what is read. Open, not
blocking the build: whether the unwritten pages are memory never loaded
(a page never written is uploaded once, so this moves little) and how
many distinct pages the 32.5 GB are.

**Order:** dirty tiles by events with no scan (reuses `detile::Plan`,
one dispatch per tile); building at load time on workers and our queue;
the tile store read through PC DirectStorage.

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
- **Reserved textures and residency without waiting** (`tiles.rs`,
  `resource.rs`, `descriptor/host.rs`; off with
  `VICTORY_RESERVED_TEXTURES=0 VICTORY_TEXTURES_WAIT=1`). A/B on one build,
  Series X, 20 steady world lines each (smoke-tilesA against
  smoke-tilesB2): 952 textures reserved, 530 MB backed of 1995 MB whole;
  host textures resident 4.9 GB against 6.0 GB, video memory 5.9 of 7.0 GB
  against 7.2 of 7.3 GB; residency 6 ms per frame against 81; slots read
  null 12.0% against 14.8%; median world frame 2066 ms against 2164 (GPU
  874 against 1032, preparing 1038 against 947: the rise is ~17% more
  heap textures looked at a frame, at the same ~4 µs each, smoke-tilesD/E).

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
