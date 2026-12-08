# list-close-efail

rank: 31  
status: open

**Effect:** now and then a host command list fails to close with E_FAIL
("a host command list did not close"), and the run ends on the GPU failure,
seconds to minutes into the world.

**How sure:** seen three times, never reproduced on demand: two runs before
emulated mesh calls were batched, one after (2026-12-07, a few seconds into
the world, with the batching and the title buffers' read/write lock in;
the same code had run a 300 s gate without it). Gate runs since show none.

## 2026-12-08

- [ ] Twice in a row on one translation change (`claude/bvh-branch`: the
      BVH node test as a box or a triangle form, one page walk a node),
      about a minute into the world, prebuilt and not, in
      `E:/Causeway-tools/gate-bvh1/bvh-rerun` and `bvh-rerun2`; main ran
      clean twice the same way (`main-baseline`, `main-control`). A shader
      change that only alters what a program computes moved the odds, so
      the refused command may follow from what a program wrote (an
      indirect argument, a count) rather than from our recording. The
      change was dropped; it can be brought back from that branch to
      reproduce this on demand.

## Next

- [ ] On WARP, Close fails with E_FAIL only for a list closed twice or an
      unmatched query (`E:/Causeway-tools/notes/list-close.md`). Find which
      command makes the driver refuse: a run with `VICTORY_D3D12_DEBUG=1`
      that reaches the world and keeps going until it happens.
- [ ] Rule out the emulated mesh batches (`mesh::run_batch`): `VICTORY_OFF=mesh_batch`
      runs, if it shows again with them on.
