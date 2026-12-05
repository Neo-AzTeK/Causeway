# device-methods-missing

rank: 14  
status: fixed (nothing lost: both calls fail by design and the title creates
the pipelines from their containers)

**Effect:** none on the picture. The title asks for its saved pipelines
(device slots 0x1c8 graphics, 0x218 compute) at boot; when that fails it
makes the same pipelines through creates we have, at run time instead of
from the saved form.

**How sure:** compute measured, graphics read in the title's code.

## Done

- [x] Which slot is which, and what the title does on failure (read in its
      code): 0x218 is the compute one, followed on failure by a compute
      create from the container (device 0x1f0). 0x1c8 is the graphics one,
      called once per entry of a preload list that fills a table of
      pipelines; a failed entry is left out of the table, and the title's
      graphics create looks there first and on a miss makes the pipeline
      from a stream (device 0x2b0).
- [x] Counted (`VICTORY_PROBE_DESERIALIZE`, runs `deserialize-probe-1/2`):
      25,450 graphics and 2,689 compute calls a run (the old log showed one
      of each); all 2,689 compute calls were followed by a compute create
      on their thread.
- [x] The saved code is the console driver's final program, not the
      container's code (other user-data registers and prologue, padded):
      no byte match links the two, and translating it would need where the
      root parameters arrive, which is in metadata whose layout is not
      known. Handlers in `pipeline/deserialize.rs` fail with `E_NOTIMPL`.

## If it comes back

- Making these work would only save creation time at boot (about 28,000
  pipelines asked for, created later from containers). Start from the
  probe's saved descriptions (`VICTORY_PROBE_DESERIALIZE=<dir>`).
