# memory-probes

Not a ranked problem: the measurements `memory-model-choice` waits on.

## Next

- [ ] `Caps`: the address bits a resource may span
      (`MaxGPUVirtualAddressBitsPerResource`), in the probe and the reference
      profiles.
- [ ] Probe test on the host GPU (`cargo xtask alone`): a reserved buffer
      over every title address below 2^40 is made; tiles map and unmap at
      what cost per call and per tile; an unmapped tile reads zeros. On this
      adapter under vkd3d-proton, and on the GTX 1070.
- [ ] H0.3: a run with `VICTORY_LAZY_BACK=probe` (copy-back line: pages left
      owing, pages filled): how often the CPU touches what shaders wrote.
