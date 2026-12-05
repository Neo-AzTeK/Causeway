# Visible intro on the native Vulkan swapchain

rank: 1
status: open

Milestone 1: the Bink intro visible on the presented `VkSwapchainKHR`
(`VICTORY_NATIVE_VK=1`, `_GRAPHICS=1`, `_COMPUTE=1`, `VICTORY_UM=1`), then
milestone 2: the 3D world at frame 1082+.

## Done (verified in `vk-render-14`)

- Vertex-attribute `Location` assignment fixed: `draw.rs` binds each
  `D3D12_INPUT_ELEMENT_DESC` to the VS signature row by semantic name
  (case-insensitive) + semantic index, read from the container's `ISG1` part
  (`victory_shader::emit::vs_input_semantics`, `Shader::vs_input_semantics`);
  elements the VS does not read are skipped. The index alone is not the row:
  POSITION0/COLOR0/TEXCOORD0 all have index 0 (`cbe7dd8`'s bug).
- `f7f331c8c5b3a0d8` logs `loc0=off0 fmt6`, `loc1=off16 fmt16`, `loc2=off12
  fmt28`; `fmt43` at frames 250/275 holds real Bink video (structured
  luminance, blue-rich, 180k colors downscaled; the old wrong-Location output
  was a `(c*u, c*v, 0)` gradient). PNGs: `/tmp/vk_pngs/r14/`.

## Next

1. **`fmt43` -> `fmt37` transfer**: both presented `fmt37` swapchain planes
   stay black while `fmt43` is lit (the `58d926`/`edc1cad8` RECTLIST PS has 0
   `OpImageSample`). Find the pass/copy/fallback meant to move `fmt43` into
   `fmt37` (frames 240-275, `list.rs` copies/resolves/dispatches) and run it
   natively.
2. **Dual-plane present**: Series S presents 2 planes (scene/video, UI);
   `queue.rs` blits only `max_by_key(render_target_generation)`. Composite
   both.
3. **3D world (frame 1082+)**: verify geometry + compute passes.

## Unverified / open observations

- `vk-render-14` ended with one GPUVM fault at ~72 s (address
  `0x8121dd403000`, radv "context is lost ... hard recovery"), during heavy
  world pipeline translation right after compute `6d7fe7745ab9c6d8`
  translated; `vk-render-12` had none. Past the intro (frame 275+), not
  reproduced yet; revisit when chasing the world.
