# mesh-pipeline-invalid

rank: 5  
status: open

**Effect:** a mesh pipeline the host rejects loses many indirect draws in some
runs.

**How sure:** cause unknown.

- On a host with mesh shaders, 71 title mesh programs (ped fire, decal and
  skin) would have been rejected: their outputs passed D3D12's 32768-byte
  mesh budget. Fixed 2026-12-05 (`fixed/untranslated-shaders.md`): made as
  compute. Not that cause on a host without mesh shaders (all emulated).
