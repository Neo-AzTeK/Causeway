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
