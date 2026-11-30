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

**Status:** waiting on `memory-probes`, which has no numbers yet. Nothing to
choose today.

## Decision rules (set before the numbers, so they are not fitted after)

- Reserved buffer if the buffer is made over all title addresses below 2^40
  on the dev adapter and on the GTX 1070, and unmapped tiles read zeros on
  both.
- Otherwise in place for memory the title never unmaps, and the reserved
  buffer for the rest (the mix), if the opened heaps' unmaps do not fail.
- In place alone only if H0.3 shows the CPU rarely touches shader-written
  pages (the copy-back line, owed vs filled), so the copy-back can be lazy.
- If none holds, report it; do not pick by cost alone.

## Next

- [ ] With the probes' results, write the choice and its steps into
      `docs/memory.md`.
- [ ] Each step of the chosen model gets its own branch off `main`, one
      problem per branch, its test failing without it.
