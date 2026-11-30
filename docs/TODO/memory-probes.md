# memory-probes

Not a ranked problem: the measurements `memory-model-choice` waits on.

**Status:** not started in code. Needs the Windows machine with the GPU: the
probe test is a real-device test, and the H0.3 run is a title run. Both are
blocked on this Linux box (the crate does not build for the host, and the
Windows target does not build here; see `series-s-picture.md`).

## Next

- [ ] `Caps`: the address bits a resource may span
      (`MaxGPUVirtualAddressBitsPerResource`), in the probe and the reference
      profiles (`caps::reference`, `docs/gpus.md`). Add the field; the fake
      profiles set it; a clean refusal where a device reports fewer bits.
- [ ] Probe test on the host GPU (`cargo xtask alone`): a reserved buffer
      over every title address below 2^40 is made; tiles map and unmap at
      what cost per call and per tile; an unmapped tile reads zeros. On this
      adapter under vkd3d-proton, and on the GTX 1070. Record the numbers as
      counts and times on the developer's machine only (rule #1).
- [ ] H0.3: a run with `VICTORY_LAZY_BACK=probe` (copy-back line: pages left
      owing, pages filled): how often the CPU touches what shaders wrote.
      Judge from the copy-back line of a stable scene run, not from logs.

## Done when

Each probe prints a number; the three numbers (buffer made, mapping cost,
unmapped read) and H0.3 go to `memory-model-choice.md`, which then chooses.
