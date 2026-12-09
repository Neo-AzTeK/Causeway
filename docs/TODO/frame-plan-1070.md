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

## Plan, in order (each measured live, interleaved, before the next)

1. **Shaders' writes in video memory, complete.** Merged: buffers viewed
   for writes copied (`VICTORY_WRITE_COPIES_MB`). Next: views off their
   copy's elements (merged: live 444 and 434 ms against 483, GPU 214 and
   228 against 265, `gate-bvh1/g7-wv-*`), loose windows written by shaders,
   the cap counting copies held rather than made (it is reached in every
   run: later written views stay in place).
2. **Copy-back only what the CPU reads.** Written copies' bytes come back
   every submission (~52 ms, +10 since step 1). Most GPU-written ranges
   (BVH, culling output, textures drawn by compute) are only read by the
   GPU again. Instead of copying back, protect the written title pages and
   copy back on the CPU's first touch (the guard-fault machinery exists:
   `watch.rs`, VEH). Copy-back order rules (`victory-gpu/CLAUDE.md`) stay:
   a fault waits for the submission's completion. Expect most of the
   52 ms; risk: title threads faulting on hot pages (measure the faults).
3. **Under the video-memory budget.** A quality setting (off = full
   quality) that drops the top mip of the largest title textures, plus
   copies released when idle; frees ~0.5-1 GB so nothing is lowered and
   made resident again each frame (11-20 ms a frame of making textures
   resident, and GPU time varying ±35 ms). Then step 1's cap can grow.
4. **Preparing, by bucket.** Profile with `copystat` on the stable scene;
   the known buckets: heap views made per frame ("heaps synced"), refreshes
   of copies, page-table rewrites. After step 2 fewer snapshots stop an
   early preparation: re-run the overlap branch then.
5. **The top programs themselves** (serial stamps): mesh ef54 / db87 /
   6016, compute 5124, indirect be6c, 5552. Each with `replay --extract` +
   `victory sim` and its own A/B; b22a is done by step 1.

Expected if 1-3 land: ~360-380 ms (2.6-2.8 fps); with 4-5, ~3-3.5 fps.

## The ceiling

The card's own time after these is still ~150-200 ms. 30 fps (33 ms)
needs the title's memory to be GPU memory without copies (`speed-dead-ends.md`,
"Structural Frame-Budget Math"): on this OS's D3D12, title memory the GPU
uses in place is system memory, which the card writes slowly (step 1's
finding), so the copies cannot simply go. Not planned on this card.
