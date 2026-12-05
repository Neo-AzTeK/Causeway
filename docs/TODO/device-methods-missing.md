# device-methods-missing

rank: 14  
status: open

**Effect:** the title calls device methods we lack; what it loses is unknown.

**How sure:** effect unknown.

## Next

- [ ] Two console device slots we lack (`0x1c8`, `0x218`) are each called
      once with (description, `IID_ID3D12PipelineState`, out): the shape of
      `DeserializeComputePipelineStateX` / `DeserializeGraphicsPipelineStateX`.
      The title checks the result and goes on without that pipeline. Next:
      check whether it then creates the pipeline another way or drops that work.

## Found (runs deser-diag-1/2, dumps behind the slots, commit after this change)

Both slots log their arguments once (device.rs `deserialize_pipeline_x`,
safecopy-guarded). Both calls ask for the console pipeline IID
(`765a30f3-...`, our `PIPELINE_IIDS[0]`), and both descriptions have the
same shape:

```text
0x218 (compute): desc = { A = 0x1ec53c1ac0, (0x1e04d141d0, 0x1c),
                          (0x1e04d141ec, 0x14), (0x1e04d14200?, 0x180), ... }
0x1c8 (graphics): desc = { A' = 0x1ec53c1ca0, (0x1e04d18104, 0x184),
                           (0x1e04d18288, 0xbc), (0x1e04d18344?, 0x200), ... }
```

- The description is a pointer to `{ A, then (ptr, size) pairs }`: consecutive
  memory chunks (each `ptr + size` is the next `ptr`), four or more of them.
- `A` is an object whose first qword is a vtable pointer (0x7ff6..., a PE
  module region under Wine — could be the title's own, not one of ours: our
  pipelines keep a zero `packet`, root signatures a `Vec` at +0x10, and `A`'s
  +0x10 is 0x518). Not identified yet.
- The first chunk of both starts with a `0x4005xxxx` magic
  (0x4005cf00 compute, 0x4005d808 graphics): the console's serialized
  pipeline state format, not the subobject stream `read_stream` parses
  (its subobject kinds are small numbers). Implementing the slots means
  reading that format; dumping whole chunks (sizes are in the description)
  is the next step.

Not the cause of the intro crash (`native-vk-sync-cost`): both calls happen
~51 s before it and the title keeps creating pipelines after.
