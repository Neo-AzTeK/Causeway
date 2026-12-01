# laptop-memory

rank: 30  
status: open

**Effect:** on the Linux laptop (vkd3d-proton, 8 GB card, title runs capped
by the owner's memory scope) world frames take seconds each, mostly CPU
preparation, while memory is paged through swap; the device is later lost
for want of memory (`world-white`, "The camera cut"). If the title culls
what is not streamed in yet, `world-white` may be this problem, not a
translation bug.

**How sure:** a hypothesis. Slow frames and paging are measured; that the
title waits on streaming at the cut is not. Rank is a placeholder for the
owner.

**Against:** the owner sees `world-white` on Windows with an RTX 2060
Super too (2026-12-01), so the white is not this laptop's memory; what
stays here is the slow frames and the later device loss.

## What points here

- `world-white`: the world's first shot (loaded before the world) draws;
  from the first cut on, nothing passes the culling, while the title keeps
  loading and our copies and the GPU's share of system memory grow.
- On the 32 GB Windows machine the intro went on past the cut.
- Runs on this laptop fail before the world about half the time (slow story
  load, GPU page faults); the discrete GPU also drops off PCIe under load
  (thermal, owner), rebooting the machine.

## Next

- [ ] Show whether the cut waits on loading: `VICTORY_PROBE_CLASSES=1`
      (`loads …` per path) in a white run; do requests made after the cut
      complete, and when? If not, why (our DirectStorage, `ReadFile`).
- [ ] Where the memory goes on this hardware: our host copies, host
      textures, shader caches, Wine; what of it the title needs per frame.
- [ ] Then cut it: what `frame-preparing-cost` and `texture-pool` already
      list, ranked by what this laptop spends, until a white run's loads
      keep up.
