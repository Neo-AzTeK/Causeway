# texture-pool

Not a ranked problem: a task toward the video memory budget
(`fixed/placed-texture-slots` keeps its null reads) (`docs/memory.md`, step 5).

**Why:** host textures made exceed the adapter's video memory. Idle ones are
lowered, and evicted only when no heap slot holds them, since the GPU reaching
an evicted texture through the heap hangs (`gpu-long-dispatch`); most stay
held, so eviction frees little and residency pages textures in and out.

**Idea:** reserved host textures (`tiles.rs`) take their 64 KiB tiles from one
pool of heaps of a fixed size under the budget, not from heaps of their own.
When the pool is full, tiles of the textures read least lately are unmapped
and handed on. A heap slot keeps its view: reading an unmapped tile returns
zeros (tiled resources tier 2) and nothing hangs, so held textures give their
memory back too. A texture read again gets tiles and its bytes the next frame.

**Status:** committed behind `VICTORY_TEXTURE_POOL` (off by default):
`tiles::pool`, `Tiles::give_back` / `pooled`, `resource::reclaim`. Builds for
`x86_64-pc-windows-msvc`; the `tiles` unit tests pass under Wine. Not run on
the title yet. Open shortcut: with `VICTORY_ASYNC=1` a reclaimed tile may
still be read by a running submission (`resource.rs`, `reclaim`). A grow
whose tiles are spread over the pool's heaps after a reclaim falls back to a
heap of its own (`take` wants one heap).

## Next

- [x] Map how `tiles.rs` backs levels today (heaps per texture, `held`) and
      where residency acts on them (`resource.rs`: `lower_idle`, `evict`).
- [~] The pool: tile heaps of a size from `vram` (a share of the budget),
      tiles handed out per level and given back when a texture is released.
      (written, uncommitted; the pool's size from `vram` is to check.)
- [~] Reclaim: least lately read textures' tiles unmapped (`last_used`, read
      marks), the texture marked to be filled again when read. (filled again by `grow`, whole from title memory; to see on a run.)
- [ ] Tests: fake caps for adapters without tier 2 (unchanged path); the real
      device: unmapped reads are zero, a reclaimed texture reads its bytes
      again once filled.
- [~] First title runs (pool-1, pool-2, Series S, menus only: the
      `series-s-picture` crash ends them): the pool is made (half the
      budget), no device removal, but it serves almost nothing. In the menus
      only 7-8 of ~3900 host textures pass `resource::reserves` (2D, no
      target or UAV use, two levels or more, 1 MiB or more); the rest are
      committed whole whatever the pool does. Reserving textures the title
      holds whole when the pool is on moved 7 to 8: not kept. Judge it in
      the world, where the large mipmapped surfaces are.
- [~] First world run (s-pool-w1: Series S on the laptop, with the
      `series-s-picture` skips; about 0.1 fps through swap): the pool works
      and nothing breaks (no device removal), but it has nothing to do: a
      hundred-odd textures reserved, a sliver of the first heap used, video
      memory far under budget, nothing given back. Judge it where video
      memory is short: a long world run, Series X settings, or a 4 GB
      profile (`caps::reference`).
- [ ] Under vkd3d-proton a tile mapping call costs a fixed amount far above
      its per-tile cost (`memory-probes`): grow and give back once per
      texture each, so count calls per frame on a world run.
- [ ] Run: video memory under budget, null reads no higher than
      without the pool (`fixed/placed-texture-slots`), no device removal. Compare the pool line with
      the reserved-texture line of the same run.
