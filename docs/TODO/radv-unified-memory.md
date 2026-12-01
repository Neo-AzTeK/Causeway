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

## Next

- [ ] Step 1, verify: free disk space (the dev laptop had 4 GB) and install
      mingw-w64, run `tools/radv-um/setup.sh`, then a run with
      `VICTORY_UM=1` must log the driver's caps with all of
      `shows_at_address`, `takes_title_space`, `moves_pages` true.
- [ ] Step 2: `xmem.rs` pools and maps through `um` (theirs: `um::pool`,
      `alias`, `unalias`, `span`); the address range clamped to `um::SPACE`.
      What their `xmem.rs` changes, all to be gated on the plan here:
      physical pages are driver pools, not file-mapping sections (so
      `inplace` sections are off for them); committed read-write graphics
      memory of `XMemVirtualAlloc` is shown from a pool (`back`/`unback`);
      reservations are rounded to `um::CELL`; `XMemAllocDefault` takes
      blocks of a page or more from unified memory; write-combined
      reservations start on the card; `XMemVirtualQuery` reports pages the
      driver maps on first touch as committed (their `um/lazy.rs`).
      Their comments name the title: never copy them (rule #1).
- [ ] `um::driver` is made at the first title allocation in step 2, before
      the D3D12 device exists: it cannot match D3D12's adapter by ids then.
      shortcut to take: the first discrete device; revisit with two cards.
- [ ] Decide with the owner whether a title asking above `um::SPACE`
      (128 GiB) is refused or falls back to the current path.
