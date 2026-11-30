# texture-pool

Not a ranked problem: a task toward `placed-texture-slots` and the video
memory budget (`docs/memory.md`, step 5).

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

**Status:** code is in this worktree, **uncommitted**: `tiles::pool` (heaps
of a fixed size, `on`, `counts`), `Tiles::give_back` / `pooled`,
`resource::reclaim` (least lately read, not held by a heap slot, not written
by the host, idle for `vram::IDLE_MS`), `Reserved` on `Live`, the
`reclaimed()` count, and one pool line in the meter (`host.rs`). Not compiled
for the Windows target, not unit-tested, not run. Open shortcut: with
`VICTORY_ASYNC=1` a reclaimed tile may still be read by a running submission
(`resource.rs`, `reclaim`).

## Next

- [x] Map how `tiles.rs` backs levels today (heaps per texture, `held`) and
      where residency acts on them (`resource.rs`: `lower_idle`, `evict`).
- [~] The pool: tile heaps of a size from `vram` (a share of the budget),
      tiles handed out per level and given back when a texture is released.
      (written, uncommitted; the pool's size from `vram` is to check.)
- [~] Reclaim: least lately read textures' tiles unmapped (`last_used`, read
      marks), the texture marked to be filled again when read. (written,
      uncommitted; "marked to be filled again" = the `grow` path, to verify.)
- [ ] Commit only after it builds for `x86_64-pc-windows-msvc` (today the
      `blake3` build script fails there on the Linux box: needs the Windows
      machine or an MSVC C toolchain).
- [ ] Tests: fake caps for adapters without tier 2 (unchanged path); the real
      device: unmapped reads are zero, a reclaimed texture reads its bytes
      again once filled.
- [ ] Run: video memory under budget, null reads toward the 5% goal of
      `placed-texture-slots`, no device removal. Compare the pool line with
      the reserved-texture line of the same run.
