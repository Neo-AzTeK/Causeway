# Visible intro on the native Vulkan swapchain

rank: 1
status: milestone 1 done (a7ada67), milestone 2 open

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

1. ~~**`fmt43` -> `fmt37` transfer**~~ DONE (a7ada67, runs vk-render-35/36):
   the composing draw `80cb958c`/`f9bf13c6c099ccec` binds the fmt43 RT view
   into its descriptor set but its native sampled-image read returns black
   (root cause still open), so `draw.rs` now blits the sampled offscreen RT
   into the shown plane with `vk.copy_render_target` after such draws
   ("native Vulkan offscreen RT blitted into the shown plane"). Dumps at
   frames 250/275: both fmt37 planes lit with video (run 35: 349k-489k
   colors; run 36: fmt43 15075 -> plane 16994 colors), 0 present failures.
2. ~~**Dual-plane present**~~ DONE (a7ada67): `queue.rs` present collects all
   shown planes with RTs (bottom first, fallback LAST_GRAPHICS_RT) and calls
   the new `vk.present_render_targets`, which composites them into the
   acquired swapchain image with a fullscreen-blit pipeline (bottom opaque,
   upper SRC_ALPHA blend, runtime-assembled SPIR-V, no blob in repo). Only
   one of the two planes currently ever gets a native RT, so the alpha-blend
   branch is implemented but not exercised by this title.
3. **3D world (frame 1082+)**: verify geometry + compute passes.

## Unverified / open observations

- `vk-render-14` ended with one GPUVM fault at ~72 s (address
  `0x8121dd403000`, radv "context is lost ... hard recovery"), during heavy
  world pipeline translation right after compute `6d7fe7745ab9c6d8`
  translated; `vk-render-12` had none. Still flaky past the intro: seen in
  runs 29/30/31/35 (after the frame-275 dumps), absent in 36. Revisit when
  chasing the world.
- The composing draw's own `OpImageSample` of a native render target reads
  black on the native path (PS `f9bf13c6c099ccec` is `encode(sample*tint)`,
  vertex/tint/UV data verified correct; the RECTLIST PS `edc1cad8` has no
  image instructions by design, so that is not the bug). Worked around by
  the post-draw `copy_render_target` blit; the shader-sample root cause is
  still open.
- Per-frame `copy_render_target` readback sync makes intro frames ~1-2 fps;
  fine for verification, worth revisiting for perf.
