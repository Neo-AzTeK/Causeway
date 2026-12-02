# xmem-ports

Not a ranked problem: a task the owner asked for (2026-12-02). Take from the
fork `lobomfz/VIctory-xmem` (no shared history; ideas written as our own code,
or `cherry-pick -x` rewritten; its messages and comments can name the title)
what makes it faster and draw more correctly. Same driver patches as ours
(`tools/radv-um/patches` byte-identical); the difference is in `victory-gpu`.
Branch `xmem-ports` (from main). One step at a time, each with a test or
before/after run numbers.

**Baseline:** run raw-records-1 (branch `heap-image-size`, `VICTORY_UM=1`):
after compiling, frame 3172 ms = preparing 2516, GPU 242, copy-back 260;
1754 draws/frame. Earlier: refreshes 0.9-2.2 GB a frame, watches 4684 / 431
ms a frame (um-4); recording tables 2.4 s, indirect 2.4 s (s-base-on-2).

## Steps (in order)

0. [x] Run xmem itself on this laptop: its one run here (built at f7f0360,
       2026-12-02 01:06 UTC) ended 4 s after start, before any frame: the
       title wrote to address 0 (unhandled), too early for the hang watchdog
       of `title-null-write`. Not rebuilt at d044248: 2.2 GB disk free.
       Its start measured this laptop's CPU reads of card memory: `rep
       movsb` 41 MB/s, streaming loads 973 MB/s. Ours copy with `rep movsb`
       only (`safecopy::copy`), and heap texture fills run at 4-17 MB/s:
       step 3 first among the speed steps.
1. [x] Texture levels written by a host copy, per level (their `dbd059f`):
       (a) the CPU way records the staging copy into a list recorded before
       a copy into the texture and submitted after it, overwriting the
       copy; (b) the whole-texture `host_written` flag stops title-memory
       updates of the other levels for good (`texture.rs` upload shortcut).
       Done: `texture::HostWritten` (recorded / submitted
       masks, bit per subresource, set at submission by `defer_host`); GPU
       way and bindless leave out submitted levels; CPU way leaves out
       recorded ones (shortcut kept for a copy recorded later, submitted
       earlier). Test `a_host_copy_into_one_level_keeps_that_level_once_
       submitted` (list.rs) fails before (level 0 read 0), passes after.
       victory-gpu: 314 pass with `--skip inplace:: --skip memory:: --skip
       watch::` (those abort here on a rejected CS, as before); clippy clean.
       Not run in the title yet.
2. [ ] No refresh and no watch for memory the GPU uses in place (theirs:
       `shadow.in_place()` skips the refresh step; `Shadow::update` returns
       0). Then the 1.4 GB left: `XMemVirtualAlloc` above 4 GiB and
       `XMemAllocDefault` blocks from driver memory (`VICTORY_UM_BLOCKS`,
       device lost before the menu in um-3: find which block hangs).
3. [ ] WRONG, reopened 2026-12-02: residency is the missing step (radv-unified-memory step 4). Was: "Not ours": CPU reads of card memory (their `e790442`, `f68c5c9`,
       `82d0777`) matter because xmem moves title pages to video memory.
       Ours never does: title pools are host-cached system memory
       (`um/driver.rs` `ram` kind), and nothing calls `paged(.., true)` or
       `place`. The 4-17 MB/s fills were s-fill-2, without `VICTORY_UM`, on
       the "in pieces" path (copies that fault). Under `VICTORY_UM`
       (raw-records-1) fills run 161 MB in 381 ms and heap texture uploads
       take 256 ms of the 2516 ms preparing; the frame goes to 3044
       refreshes (926 MB), moves 427 ms and watches 460 ms: step 2.
   Found (2026-12-02, `VICTORY_UM_BLOCKS=virtual@<mask>` bisect, runs
   umb-*): the device loss is GTT room, not a wrong block. The kernel
   logs `Not enough memory for command submission!`. GTT is 7.6 GB here
   (`mem_info_gtt_total`, half of RAM); the 8 `XMemVirtualAlloc` blocks
   total 2.9 GB, the first two 1.16 + 1.28 GB back to back. Each alone
   reaches the world, blocks 2+3 too; 0+1 hang, 0-3 and all-but-5 lose
   the device. Block 0 alone peaks at 6371 MB GTT used (pools 1162 MB).
   Bound added (title pools at most a quarter of the GTT heap): umb-on-1
   (`VICTORY_UM_BLOCKS=1`, 240 s) reaches the world, GTT peak 7215 of
   7600 MB, but refreshes are unchanged against umb-off-1 (1.3-2.1 GB a
   frame both): the bound served blocks 0, 2-4 and refused the rest.
   umb-asked-1 logs what each block asked (`asked=(kind, flags,
   protect)`) and refreshes per host copy (`refreshed copy of`):
   - Block 0 (1.16 GB, protect 0x22004) is hardly refreshed; block 1
     (1.28 GB, 0x2404: `PAGE_WRITECOMBINE`, CPU-written for the GPU)
     held most refreshed ranges in umb-on-1. Serve by that bit, not by
     order.
   - The biggest refresh, ~116-147 MB a frame, is the 20 MB
     `XMemAllocDefault` block (attributes 0x30808000), asked after the
     other pools grew from 2.3 to 6.3 GB: refused for room.
   - Pools without any block reach ~4.7 GB; other GTT users ~1.2 GB.
     Room left for blocks on this laptop: ~1.4 GB. A share of the heap
     is the wrong rule: the pools that come later need their room.
   - 27% of refreshed bytes (top lines) are memory already in driver
     pools (`driver pool true`, e.g. 0xb1ff384+0x3037c0, 20 MB a frame):
     their host copies are not opened in place. Find why first: no GTT
     cost.
   - Fixed one cause (`shadow::let_go`: host copies over a range the
     pools now show give way; test `a_buffer_copied_before_pool_pages_
     are_mapped_under_it_goes_in_place`, `VICTORY_UM=1` only). umb-off-2
     against umb-off-1: refreshes 1.19-1.66 GB a frame (1.27-1.82 before),
     frame times within noise; pool memory still 24% of the top copies'
     bytes: another cause left (next: which buffers, made how).
4. [ ] Submissions pipelined by default (theirs: a lane thread, 64 in
       flight, present sent ahead): measure our `VICTORY_ASYNC=1` first.
5. [ ] Recording off the title's threads (theirs: the title thread appends
       call words; 10 workers record in order; heap and constant reads
       deferred to when the list runs).
6. [ ] Smaller: texture uploads budgeted per frame by VRAM size; per-dword
       bound of scalar constant loads in records (`245c4a7`; check whether
       ours can read past a record at all).

## Frame time goal (owner, 2026-12-02, replaces the plan below)

Order: 1 `VICTORY_ASYNC=1` A/B; 2 the emulation unneeded under UM (card
pools for the write-combined block, the 20 MB `XMemAllocDefault` block from
a pool, view copies in pool memory); 3 detile from in-place memory on the
GPU; 4 account for all of preparing; 5 per-call recording cost.

- 1 [x] measured, no gain: async-off-1 / async-on-1 (same build 4f0f0d6;
  both ended ~8 min in on the same title breakpoint 0x80000003, so not
  from the switch). With `VICTORY_ASYNC=1` the frame is still preparing +
  GPU + copy-back (11:38:48: 2579 + 242 + 228 = 3064 ms): `Host::submit`
  starts with `wait_landed`, so the next preparing waits for the GPU and
  copy-back anyway; only title recording overlaps, and it is not the
  bound. Steady windows within scene noise (off 2164-3312, on 2099-3665
  ms). Same loading-screen frames; no device loss. A gain needs preparing
  of N+1 during N on the GPU (xmem's lane; old step 4): copies N reads
  must not be refreshed under it. Keep off; later.
- 2c (views off their elements in pool memory): `in_place_on_element`
  (83b226a) reads them in place from a 64 KiB page a whole number of
  elements below; test fails before, passes after. umb-elem-1 against
  umb-alloc-1: pool refreshes 0x2610000 still ~5200-6300 a frame
  (from ~6100-6800), frame times within noise. Why the rest are not opened
  (async-off-1): all ~1200 a frame are raw views of 16-byte elements at 4,
  8, 20, 24, 40, 56 mod 64; host raw views start on 16 bytes
  (`RAW_ALIGNMENT`), so no placed buffer can show them. Needs a per-view
  byte offset in translated shaders; 38 KB of copies a frame, fixed cost
  per refresh: after the larger items.
- 4: umb-alloc-1, preparing 4237 ms a frame = last batch 1228, heaps
  synced 1106 (11.8 M slots checked, 58 k made), heap texture uploads 740,
  steps 787, the rest 37; 338 unattributed. 770a6d8 times journal,
  conversion lists, lending and logs "preparing per frame, adding up";
  d61d82e tallies heap syncs per heap (pages taken a sync, in pools,
  take vs slot time). Not run yet.
- 2b: `VICTORY_TRACKED_DEFAULT=1` (140e156, off by default): page blocks
  of `XMemAllocDefault` as watched virtual memory, not the host heap.
  tracked-off-1 / tracked-on-1 (300 s, build e40f5c3, medians of 32 / 35
  world windows): the 20 MB block's whole copies (126-147 MB a frame)
  gone; last batch 1150 -> 973 ms, preparing 4435 -> 4257, frame 5184 ->
  5037. Both reached the world, no device loss.
- Measuring the measurer: `copystat::page_faults` (K32GetProcessMemoryInfo)
  costs 36.5 us under Wine and returns 0; each `watch::Timed` asked twice,
  ~11,500 Timed a frame in heap syncs alone. Diag-build preparing times
  before 7aa8534 are inflated (heap syncs: 1143 ms = scan 380 + make 260
  + ~500 of timing). Compare only runs on the same side of 7aa8534.
- 3: 3853f5c detiles textures in pool memory where they lie (second
  shader, tables apart; test fails with wrong table offsets).
  `VICTORY_OFF=detile_in_place` for the A/B: detile-on-1 / detile-off-1
  (300 s, build 45ffed0, `VICTORY_TRACKED_DEFAULT=1`): ~55% of GPU detiles
  (25-30% of bytes) read in place; heap texture uploads 303 -> 279 ms;
  frame 2181 -> 2064 within scene noise. Small: the rest is memory not
  in pools.
- After 7aa8534 the diag build measures for real (detile-on-1 medians):
  frame 2064 = preparing 1444 + GPU 282 + copy-back 152. Preparing: heap
  texture uploads 279, title-memory steps 251, heaps synced 222, last
  batch 183, heap steps 162, copy steps 93, GPU writes 52; unattributed
  4 ms (goal 4 done). Watches 32 ms, moves 104 ms. Refreshes copy only
  ~135-160 MB a frame (70 MB from three host `XMemVirtualAlloc` blocks,
  ~50 MB pool memory), 60-80 ms; ~300 k unchanged copies checked a
  frame. So goal 2a (blocks into card pools) would save little now: the
  cost is per-copy bookkeeping (title-memory steps add every copy, ~7000,
  each submission), not bytes. Not done; GTT risk for little.
- `VICTORY_TRACKED_DEFAULT` on by default since c3f1546.
- Title-memory steps (mem-split-1/2): almost all page-table rewrites
  (`memory::Shared::rewrite`), 3-5 a frame at ~68 ms each (200-340 ms a
  frame): placing (`table_and_places`) ~35 ms, writing the table 0.3 ms
  (up to 4.3 M dwords), the rest (pairing copies, `entries`, sections)
  ~33 ms. Adding ~100-140 k copies to batches a frame: ~20 ms. A rewrite
  follows every `shadow::generation` change (any copy made or let go).
  Next: rewrite only the blocks of copies that changed, with a test
  that the result equals a full rewrite (a wrong table reads wrong
  values).
- Goal 1's check: test `title_memory_holds_a_left_submissions_writes_when_its_fence_shows`
  (a thread spinning on the queue fence reads title memory the moment it
  shows the value; fails with the copy-back turned off). Bottom-of-pipe
  writes keep the same order (after copy-back). So `VICTORY_ASYNC=1` is
  safe, but gains nothing until preparing overlaps the GPU.
- Goal 2a done, behind `VICTORY_UM_CARD=1` (b078b98): `XMemVirtualAlloc`
  commits asked `PAGE_WRITECOMBINE` come from title pools in video memory
  (`um::title::Pool::on_card`, `um::card_room`, 2044 MB here). Run
  card-on-1 (300 s, `VICTORY_UM_BLOCKS` unset): the 1.28 GB block went
  to the card (1277 MB), no GTT taken, world reached, no device loss.
  Against mem-split-1 (same build without it), medians: frame 2182 ->
  1782, preparing 1480 -> 1087, copy-back 147 -> 72, refreshes 3733 ->
  174 a frame; report's world rate 2071.8 -> 1542.1 ms. Cost: CPU reads
  of that memory are uncached (11 MB/s plain, 14 MB/s streaming on this
  laptop): textures of 1- and 2-byte elements (CPU-detiled) cost
  ~1.4-1.5 s per window in ten windows (4-10 MB each). Fix in 2aa25bb:
  `VICTORY_SMALL_DETILE=1` detiles them on the GPU (in place in pools);
  streaming loads for what the CPU still reads there. Run card-small-1
  (both switches, 300 s): no CPU detiles left in any window (the load
  windows held ~1.7 GB of them before); medians frame 1782 -> 1692,
  preparing 1087 -> 981, GPU 259 -> 228, heap texture uploads 368 -> 170;
  no device loss, no hang; frames drawn as before. Left refreshed:
  ~66-117 MB a frame, 40 MB of it the 1.16 GB host block at
  0x100000000 (block 0), 13-22 MB pool memory (0x5510000, the views off
  16 bytes). Next: block 0 in a system memory pool with the card block
  (`VICTORY_UM_BLOCKS=virtual@1`; the mask no longer refuses card blocks).
- card-b0-1 (that, 300 s): block 0's refreshes gone, but worse: frame
  1922 (1692 without), heap texture uploads 299 (170), and it hung after
  22 world lines (card-small-1: 41, no hang). Block 0 stays on the host.
- card-small-600 (both switches, 600 s): fine for ~4.5 min (medians
  frame 1959, preparing 1226), then video memory passes its budget
  (9316 of 8573 MB used, DXGI; 3.3 GB of textures lowered; system memory
  the GPU uses 7.09 GB) and submissions take 5-35 s, frames up to 46 s
  (29-40 s "on the GPU": eviction). Runs without card pools climb too
  (fsr-2: 9045 of 8573 MB; raw-records-1 7954 at its end): video memory
  grows through a run; the card block's 1.28 GB reaches the wall sooner.
  So `VICTORY_UM_CARD` stays off by default. Before it can be on: find
  what grows video memory over a run (host textures and copies), or let
  the card block's pages move to system memory under pressure (the
  driver's paged pools, `Driver::paged` / `place`, instead of
  `memory_of`). `VICTORY_SMALL_DETILE` is independent of this; on its
  own (no card pools) not measured yet.
- UM-only in-place tests failing before and after these commits (same
  six): `a_buffer_in_a_view_is_used_in_place`,
  `a_list_recorded_before_a_remap_sees_the_new_page`,
  `a_list_recorded_before_pages_swap_sees_each_new_page`,
  `a_new_section_is_not_taken_for_a_closed_one`,
  `a_page_loaded_after_the_list_was_recorded_is_filled_before_it_runs`,
  `a_physical_page_view_is_opened_or_refused`. Not looked into yet.
- Goal 5 (per-call recording cost): waits, by its own condition, until
  preparing is small; it is still ~70% of the frame.
- Heap syncs (tracked-off-1): one heap of 1.2 M slots, 40 syncs a frame,
  ~5700 pages of 64 KiB taken a frame, all in pools; 0.5% of checked
  slots changed. Next: skip slots whose bytes match a saved copy of the
  page before any record lookup (stale views: `descriptor::forget`
  bumps generations; today an unwritten page is not looked at either).
  - Lead: `descriptor::sync_heaps` checks ~131 heap pages (64 KiB) a
    submission, 44 submissions; 0.5% of checked slots changed. Find if
    those pages are really written each time or stay changed (816-1212
    pages a frame "not guarded" in the change checks). Concerns every
    device, not only UM.

## Series S frame time plan (owner, 2026-12-02)

Steady frame (raw-records-1): preparing 1725-2516 ms of 2170-3172, mostly
refreshes, watches and moves; GPU ~200 ms. In order:

- [ ] A1. Why copies of driver-pool memory are still refreshed (24% of
      refreshed bytes after the `let_go` fix, umb-off-2).
- [ ] A2. Serve `XMemVirtualAlloc` blocks the title marks write-combined
      (`PAGE_WRITECOMBINE` 0x400, CPU-written for the GPU) and small
      `XMemAllocDefault` blocks from the driver, ahead of the rest, within
      GTT room; default on only once a 600 s run shows it holds.
- [ ] A3. Measure: 600 s runs, refreshes, watches, preparing, GTT peak.
- [ ] B. `VICTORY_ASYNC=1` measured against off (600 s, same tree).
- [ ] C. Per-call recording cost (binds 0.43 ms, indirect 0.83 ms).
- [ ] D. Heap texture uploads.
- Owner's machine: `ttm.pages_limit` would lift the 7.6 GB GTT ceiling;
  never changed by us.

**Compatibility rule:** every change keeps other devices as they are.
Unified-memory paths run only where `um::title::active()` (VICTORY_UM,
patched RADV, caps checked by `caps::unified_memory`); `um::holds` is
false elsewhere. New behaviour stays behind the existing caps checks or a
switch whose default is the old behaviour until measured; tests skip
(`skipped: ...`) where the device lacks the capability.

## Found

- Readers' notes on their code are on the developer's machine
  (`~/victory-data/xmem-notes/`); file:line there is theirs at d044248.

## Why we are behind (2026-12-02, run mem-base-1 with a memory monitor)

- Menu: 33 ms a frame. World: 2.0-2.3 s from its first frames (preparing
  1.1-1.6 s), 2-4 s later.
- Memory: VRAM full (8.16 of 8.57 GB) a minute into the world; textures
  spill to GTT (4.7 -> 6.9 GB), which the run's cgroup does not count; the
  machine runs out (1.5 GB available), the process is pushed to swap
  (resident 5.4 -> 2.4 GB, 2.6 GB swapped, swap-out up to 48 MB/s, major
  faults 2 k -> 49 k in 170 s). The 9 GB cap is never reached.
- xmem: 44 fps on 32 GB RAM / 16 GB VRAM (README); says the game needs
  12 GiB of RAM or "it swaps and stutters". All title memory is the
  driver's, paged between RAM and VRAM by use (`VICTORY_PAGES`); CPU reads
  of card memory go through GPU copies; submissions in a lane, recording
  on worker threads. We keep host copies of non-pool memory (buffer
  copies 2.6 GB, host textures 6.8 GB made), serial submissions.

## NEXT (owner, 2026-12-02): residency, radv-unified-memory step 4

Port plan (behind `VICTORY_PAGES=1` + `caps::unified_memory` + `moves_pages` until a 600 s run holds):
1. `um/residency.rs`: track `Paged` pools (`driver.paged`, `driver.place`, `driver.usage`), page states (`ON_CARD`, `TOUCHED`, `RETIRED`, `STRUCK`), `heat(at, len)` from GPU use (`inplace`), and `read_through(at, len)` from CPU reads (`host::read`). Background `govern()` thread promotes warm pages (`WARM = 2` hits) to VRAM within `card_room` and live VRAM budget (`vram` / `QueryVideoMemoryInfo`), and demotes cold/pressed/CPU-touched pages back to RAM.
2. `um/title.rs`: `Pool::paged(len, card, combined)` uses `driver.paged` + `show_as(0, window, ...)`, notifies `residency::opened`/`shown`/`hidden`/`closed`, and `on_card_covers` checks `residency::window_on_card` / `any_on_card`.
3. `pull.rs` (step 5, behind `VICTORY_CARD_PULL=1` when `VICTORY_PAGES=1`): dedicated `D3D12_COMMAND_LIST_TYPE_COPY` queue copies `>= 32 KiB` reads of card-resident title memory from the chunk mirror into a 4 MiB thread-local readback buffer instead of 11-14 MB/s uncached BAR reads.
4. Tests: unit tests for `residency` page selection/runs/strikes + GPU test on patched RADV moving a paged pool between RAM and VRAM and reading via `pull`, then 600 s smoke run against `card-small-600`.
