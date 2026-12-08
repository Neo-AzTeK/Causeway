# gpu-tests-hang

rank: 13  
status: open

**Effect:** `victory-gpu` tests can hang or read zeros on a real GPU.

**How sure:** may be mostly fixed.

## Next

- [x] The `victory-gpu` lib test binary aborted (STATUS_STACK_BUFFER_OVERRUN)
      on the GTX 1070. Cause, measured: `caps::address_probe` makes a 2^40-byte
      reserved buffer; the caps say 40 bits fit, but the driver loses the
      device (0x887A0005, then 0x887A0020) and every other device of the
      process with it, so the tests after it failed in a different set each
      run and one ended in the abort. With that test skipped all 358 pass.
      Fixed: the probe is `#[ignore]` (run it alone with `--ignored`).
      Also fixed: `loose_memory_of_a_view_is_in_page_tables` failed in about a
      third of parallel runs (view unmap refused until the heap is retired).
      Suite 25 of 25 passing in parallel, 3 of 3 serial.
- [ ] The GTX 1070 reports 40 address bits per resource but cannot hold a
      2^40 reserved buffer (at 2^39 it is made, but a mapped tile does not keep
      what is written; 2^38 works). Nothing outside the probe uses
      `reserved_address_space` yet; before the reserved-buffer memory model
      does, its limit must come from a measure, not from the caps bits.
      The title's addresses need less (2026-12-08, world run main-control,
      every title address its log names): 0x5_0000_0000 to 0xb_ffff_ffff,
      under 2^36. A buffer of 2^38 from address 0, which the 1070 holds,
      covers them; the span the model takes can be 2^38 where 2^40 fails.
- [ ] Run the `victory-gpu` tests with the new shader changes.
- [ ] Under Wine (vkd3d-proton, radv), on `main` at 9accf0d too: the
      `victory-gpu` lib suite run in parallel loses the device ("The CS has
      been rejected", exit 9); run with `--test-threads=1` it ends, but 14
      `inplace::`, `memory::` and `watch::` tests fail (in-place views and
      guards; first: `a_buffer_in_a_view_is_used_in_place` reads 0).
      2026-12-06, RX 6800S, vk-rework at 0928b4d5 and with the ash port on
      top: `draw::`, `memory::`, `host::batch::`, `bindless::` give the same
      15 failures and 21 passes both ways; the full parallel run aborts at
      about test 193 of 410.
