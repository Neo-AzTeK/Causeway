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

**Status:** provisional, for the owner to confirm. The rules below, applied
to what `memory-probes` has (RX 6800S under vkd3d-proton; H0.3 from one
slow Series S world run):

- In place alone is out: H0.3 shows the CPU fills most pages shaders wrote.
- Reserved buffer passes on the RX 6800S (2^40 buffer made, unmapped tiles
  read zeros), not yet tried on the GTX 1070 or native Windows.
- So: **reserved buffer, if the GTX 1070 makes it too**, its tile mappings
  batched (a call costs far more than a tile there); the mix if it does
  not. Not written into `docs/memory.md` until those runs and the owner's
  yes.

## Decision rules (set before the numbers, so they are not fitted after)

- Reserved buffer if the buffer is made over all title addresses below 2^40
  on the dev adapter and on the GTX 1070, and unmapped tiles read zeros on
  both.
- Otherwise in place for memory the title never unmaps, and the reserved
  buffer for the rest (the mix), if the opened heaps' unmaps do not fail.
- In place alone only if H0.3 shows the CPU rarely touches shader-written
  pages (the copy-back line, owed vs filled), so the copy-back can be lazy.
- If none holds, report it; do not pick by cost alone.

## Copies in GPU upload heaps

Where the device offers GPU upload heaps (`caps::gpu_upload_copies`), host
copies of title buffers and windows live in video memory the CPU maps
(`crate::upload`), not in system memory: on the 15 GB laptop that kept the
GPU's share of system memory under the kernel's limit (s-gpuup-1). The
CPU never reads that mapping (a direct read is orders of magnitude slower
than from system memory, `shadow::tests::copy_back_speed`): snapshots and
copy-backs read through a GPU copy into a readback buffer. Whichever model
is chosen, its home for loaded and GPU-only pages can be such a heap where
offered. Copies of single views (`shadow::exact`) stay in system memory.

## Next

- [ ] The probe on the GTX 1070 and on native Windows
      (`caps::address_probe`), and H0.3 on a stable scene there.
- [ ] With them and the owner's yes, write the choice and its steps into
      `docs/memory.md`.
- [ ] Each step of the chosen model gets its own branch off `main`, one
      problem per branch, its test failing without it.
