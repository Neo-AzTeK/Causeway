# radv-unified-memory

Not a ranked problem: a task the owner asked for (2026-12-01), porting the
AMD memory model of the fork `lobomfz/VIctory-xmem` as an opt-in backend.
It answers `memory-model-choice` differently on one stack: on Linux with the
patched RADV, title memory is the card driver's own, shown to the title at
its addresses and to the card at the same ones, so no copy either way.
Everywhere else nothing changes (`caps::unified_memory` refuses).

**How it works:** `tools/radv-um/patches/mesa.patch` adds a private
structure to `vkMapMemory2`/`vkUnmapMemory2` (show driver memory at an
address of ours, take an address range as card addresses, page pools that
move between system and video memory). `crate::um::driver` reaches it
through Wine's Vulkan inside the process; D3D12 reaches the same memory by
opening the title's range as heaps (`inplace`). vkd3d-proton's patch allows
large descriptor heaps without a resizable BAR and fixes copies from
shader-visible heaps.

The fork shares no history with ours: each step is our own code, written
from what theirs does (`CONTRIBUTING.md`, related projects).

## Steps

| step | change | must show |
|------|--------|-----------|
| 1 | patches, `tools/radv-um/setup.sh`, `um::driver`, `Caps::unified_memory`, `caps::unified_memory` | the build applies; the probe fills the caps on the patched driver and `None` elsewhere |
| 2 | title pools: `XMemAllocatePhysicalPages`/maps/unmaps through the driver when the plan allows (`victory-hle` `xmem.rs`) | the title boots to the menu with `VICTORY_UM=1`; pools logged |
| 3 | the card uses title memory in place: views, copies and draws read the opened range, `shadow` copies and copy-back skipped where covered | copy-back and buffer copies fall to near zero on the stable scene |
| 4 | residency: pages move between system and video memory by use (their `um/residency.rs`), live budget | video memory under budget; frame time against step 3 |
| 5 | CPU reads of video-memory pages: `safecopy` calibrated on the card's memory, reads through card copies (their `pull.rs`) | texture refreshes no slower than step 4 |
| 6 | optional: the node test in hardware (their BVH64 patch to dxil-spirv) | ray-traced passes match the software test |

## Built

- Step 1, code: the patches (Mesa 26.3.1, vkd3d-proton 71cae09; wineserver
  optional), the setup script and `env.sh`, the driver interface and probe
  (`um/driver.rs`), the caps field, planner and fake profile
  (`amd_rdna2_radv_um`), tests of the planner. `.patch` added to the policy
  allowlist.
- Step 1, verified 2026-12-01 (RX 6650 XT/6800S class, 8 GiB, Wine 11.23):
  `setup.sh` applies and builds Mesa and vkd3d-proton; `um::driver`'s probe
  test (`VICTORY_UM=1`, `env.sh`) reports every alias feature, 2 GiB of
  video memory for title pools.

- Steps 2 and 3, code: `um::title` (driver pools shown at title
  addresses: the placeholder is committed in Wine's books first, then the
  driver covers it, so `VirtualProtect` guards still fault writes);
  `xmem.rs` physical pages from pools, address ranges ending at
  `um::SPACE`; `watch` takes shown ranges for views; `inplace::open`
  places buffers over wholly shown ranges in the heap mirroring their
  2 GiB-stride chunk of the range (opened once, kept, pins nothing).
  Tests on the patched driver: `um::title` (share, guard, hide),
  `inplace::tests::unified_*` (a GPU copy through the mirror).
- Steps 2 and 3, verified 2026-12-01, run `um-1` against `um-base-1`
  (both patched vkd3d, 240 s, default keys; RX 6800S): world reached, no
  crash or device loss; 11 chunk mirrors, 18857 in-place opens (4454);
  refreshes per frame 3289 / 1371 MB (12978 / 12112 MB); copy-back
  496 ms (635); frame 5800 ms (6003). Watches rose: 9623 / 823 ms per
  frame (2705 / 410 ms), so preparing barely moved (4930 ms, 4961).
- Run um-4 (HEAD a2d2e20, `VICTORY_UM=1` only): world reached, no device
  loss; copy-back 340 ms, refreshes 2211 / 880 MB per frame, watches
  4684 / 431 ms, frame 5699 ms. Frame time stays within run-to-run noise:
  preparing (about 4.9 s) is not memory movement.

## Next

- [ ] The 1.4 GB of refreshes left (um-1): committed `XMemVirtualAlloc`
      memory at 4 GiB and up (8 MiB ranges, 4-5 copies a frame each) and
      one `XMemAllocDefault` block in the host heap above 2^40 (20 MB, 7
      copies a frame, 147 MB). `VICTORY_IN_PLACE_POOLS=1` with UM (run
      um-2) opened none of them: refreshes unchanged. Built:
      `xmem::unified_block` serves both from pools (theirs: `back` and the
      unified block), behind `VICTORY_UM_BLOCKS=1`: run um-3 with it lost
      the device before the menu at submission 53, after submissions of
      2 and 5 s, with every refresh gone (0 MB) and no kernel GPU fault.
      Next: find which block the hanging lists use (the title's queue
      memory? the wait-on-memory probe at 0x198700000 was in one).
- [ ] Why watches doubled with pools shown (`watch`, guards over shown
      ranges that the GPU now uses in place).
- [ ] Unrelated, seen while testing: 14 `inplace`/`memory`/`watch` GPU
      tests fail on this machine with or without this branch and with
      either vkd3d (the GPU reads zeros from opened sections).

- [ ] Rest of their `xmem.rs`, not ported: reservations rounded to
      `um::CELL`; `XMemAllocDefault` blocks of a page or more from unified
      memory; write-combined reservations starting on the card (step 4);
      lazy pages reported committed by `XMemVirtualQuery` (their
      `um/lazy.rs`). Their comments name the title: never copy them.
- [ ] `um::driver` is made at the first title allocation, before D3D12
      has a device: shortcut taken, the first discrete card; revisit with
      two cards.
- [ ] Decide with the owner whether a title asking above `um::SPACE`
      (128 GiB) is refused or falls back to the current path.
