# other-machine-runs

Not a ranked problem: the runs the 32 GB / GTX 1070 Windows machine must
make, for `memory-probes`, `texture-pool` and `memory-model-choice`.

## Next

- [ ] `caps::address_probe` (`cargo xtask alone -- cargo test -p victory-gpu
      caps::address_probe -- --nocapture`) on the GTX 1070 and on native
      Windows: the 2^40 reserved buffer, mapping costs, unmapped reads.
- [ ] H0.3 on a stable world scene (`VICTORY_LAZY_BACK=probe`), Series S
      and Series X: the copy-back line, owed vs filled.
- [ ] The texture pool (`VICTORY_TEXTURE_POOL=1`) where video memory is
      short: Series X settings, a long world run; textures given back,
      null reads, no device removal.
- [ ] A Series S world run with and without the skip list: does native
      Windows hit `vkd3d-compute-recursion` or `title-null-write`, and is
      the scene there?
- [ ] On a wave-64 adapter (AMD), a GPU-timing world run
      (`VICTORY_GPU_TIMING=1`): what the wave-64 programs cost run whole
      against two waves of 32 (H6.3 in `docs/memory.md`, parked here).
- [ ] Then the owner's yes or no on `memory-model-choice`.
