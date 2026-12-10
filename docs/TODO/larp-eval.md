# larp-eval

Not a ranked problem: a task the owner asked for (2026-12-06). Decide whether
to build on `iceboerg00/larp-amd` (a VIctory-derived layer, GPL-3.0) or keep
porting into Causeway. Its runs and notes stay on the developer's machine.

## Found

- Same title build as ours (`victory-game::KnownBuild`'s hash); its patch
  bytes match. Its speed comes from about 240 title hooks: the graphics heap,
  the write-combined heap, the stream pager and texture events are fed when
  the title announces a write, not watched. That removes the preparing costs
  `xmem-ports` measures.
- Builds here with `cargo xwin` and Arch's `directx-shader-compiler`. Runs
  under Wine (our `wineprefix`, vkd3d-proton) on the RX 6800S, Series S,
  with a stream budget: it reaches the world, with frame preparing in
  milliseconds against our seconds.
- No 3D in that run: no PC upscaler (DLSS, or FSR from `LARP_FSR_PATH`) was
  given, so the title takes its own FidelityFX path. larp refuses those
  compute programs ("no DXIL part": they carry an `ACCC` part). We
  translate them (`native::fspx_program`, plus the world-white-exits fixes).
- Ray tracing is off under Wine: one of larp's own HLSL passes fails in
  Wine's d3dcompiler (`RWByteAddressBuffer.Load4`). Try Microsoft's
  `d3dcompiler_47` in the prefix.
- Memory under Series S: video memory full, the process partly swapped, and
  its pipeline cache takes several GB of disk on the first start.

- With FSR 3.1 (`LARP_FSR_PATH`, AMD's signed DLLs from FidelityFX-SDK
  v2.4.0), larp's hook answers the title's upscaler: draws dropped for a
  missing pipeline fall to about one a frame, and the frame rate holds.
  About ten minutes in, no frame begins for 20 s and the title's watchdog
  writes to address 0 (the same site as `title-null-write`). Memory had room
  left, so the cause of the stall is unknown.
- The title's crash reporter tries to upload its report over HTTP under Wine.

- Owner, FSR run: the world draws, but lighting is far too dark and faces
  are wrong (jaws down).
- Ray tracing is on with Microsoft's `d3dcompiler_47` beside `larp.exe`
  (`WINEDLLOVERRIDES=d3dcompiler_47=n`, prefix unchanged): no draws or
  indirect dispatches dropped any more. Runs without network (`unshare -cn`)
  start fine.
- Both FSR runs ended about ten minutes in, with the title's crash log
  showing its streaming tile heap full (`--stream-budget 2000`, used to the
  last MB) and thousands of streaming requests queued. Try a bigger budget.

- 2026-12-07, what is left to port for speed (larp main at its 4.5.1
  release): its preparing is fast through the title hooks above, which this
  project does not do; their generic form here is `card-keeps-writes`.
  Descriptor staging (step 1 below) was measured here instead: slots get
  the view they held before under 1% of the time (`frame-100ms`, run
  same-1), so it saves nothing. Its f16 narrowing is the integer one main
  had before the host conversion. Of its recent speed commits, buffer
  objects sent once a submission is already ours (refreshes merged per
  submission, unchanged ones skipped), AVX2 diffing we have in the
  copy-back; the rest are index widths and borrowed range lists, with no
  numbers.
- larp on the GTX 1070 (Windows, built from source): no D3D12 device
  without its runtime package's `D3D12\D3D12Core.dll` (Agility SDK 1.620,
  error 0x887E0003, also with `LARP_AGILITY=0`), then the title's ray
  tracing helper fails its first root signature and the process ends. Its
  docs list Pascal as unsupported (DXR 1.1, mesh shaders). Owner: skip the
  run. Its network module refuses every connection that is not loopback,
  so the title's crash reporter cannot upload.

- LarpCity v1.3.0 (`larpcity/larp`, the release package) on the GTX 1070,
  2026-12-10: stops when it makes its device ("unsupported GPU: it does not
  support SV_Barycentrics and mesh shaders (SM 6.6)"). No switch passes it
  (`LARP_ALLOW_NO_RT` is for ray tracing only); its docs list GTX 10, RX
  5000 and Vega as unsupported.

## Next

1. Owner decision (2026-12-06): shelve the native Vulkan backend, keep the
   D3D12 + vkd3d-proton path, and port larp's generic pieces one at a time.
   Its descriptor staging was measured instead and saves nothing here
   (above); nothing else generic is left to port for speed.
2. larp runs: try `--stream-budget 2500`; find what stalls for 20 s.
3. Port our `ACCC`/FSPX support into larp-shader, so the title's own
   upscaler path works without PC DLLs. That is a natural upstream PR.
