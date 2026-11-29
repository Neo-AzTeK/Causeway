# memory-model-choice

Not a ranked problem: a decision, after `memory-probes`.

**Options:**

- **Reserved buffer:** one reserved buffer is the title's GPU address space,
  tiles from heaps of ours mapped as the title maps memory, one home per page
  (video memory for loaded and GPU-only pages, one copy for CPU-written ones).
- **In place:** title memory used where it is wherever the device opens it,
  hot ranges copied to video memory.
- **Mix:** in place where the device opens memory and the title never unmaps
  it, the reserved buffer for the rest.

**Known:** D3D12 refuses tiles over a heap opened from an address
(`inplace.rs`), so memory used in place cannot be a tile of the buffer. Opened
heaps pin their pages, and the title's unmaps then fail.

**Decides:** the probes (the buffer made, the cost of mapping tiles, unmapped
tiles reading zeros) and H0.3 (CPU reads of what shaders wrote).

## Next

- [ ] With the probes' results, write the choice and its steps into
      `docs/memory.md`.
