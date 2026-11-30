# memory-probes

Not a ranked problem: the measurements `memory-model-choice` waits on.

**Status:** the `Caps` field and the device probe are in
(`caps::address_probe`, run with `cargo xwin test ... caps::address_probe
--nocapture`). On the RX 6800S under vkd3d-proton: a 2^40 reserved buffer is
made (slowly), unmapped tiles read zeros, and a mapping call's cost is almost
all per call, not per tile: a reserved buffer must batch its mappings. The
figures stay on the developer's machine. H0.3 has a first answer from a
world run on the laptop (16 GB disk swap, the vkd3d-proton skips).

## Next

- [x] `Caps::va_bits_per_resource`, probed; `planner::reserved_address_space`
      refuses by name below 40 bits, below tier 2, or unknown. Recorded for
      `amd_rdna2_vkd3d` only; the other profiles say unknown until probed.
- [~] Probe test on the host GPU (`cargo xtask alone`): a reserved buffer
      over every title address below 2^40 is made; tiles map and unmap at
      what cost per call and per tile; an unmapped tile reads zeros. Done on
      this adapter under vkd3d-proton; the GTX 1070 (Windows) is left, and
      native Windows on any adapter, since vkd3d-proton's per-call cost may
      be its own. Record the numbers as
      counts and times on the developer's machine only (rule #1).
- [~] H0.3: a run with `VICTORY_LAZY_BACK=probe` (copy-back line: pages left
      owing, pages filled): how often the CPU touches what shaders wrote.
      First answer (run s-h03-1, Series S world on the laptop, figures on
      the developer's machine): the CPU fills about three quarters of the
      pages owed, every world line; the pages owed per frame are few. So
      lazy copy-back saves little, and in place (no copy) or one home per
      page must still serve CPU reads of shader writes. Not a stable scene
      (about 0.1 fps through swap, four passes skipped): confirm on the
      32 GB machine.

## Done when

Each probe prints a number; the three numbers (buffer made, mapping cost,
unmapped read) and H0.3 go to `memory-model-choice.md`, which then chooses.
