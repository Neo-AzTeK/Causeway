# Visible intro on the native Vulkan swapchain

status: shelved (2026-12-06, owner): the native Vulkan backend is set aside;
work goes to the D3D12 + vkd3d-proton path (see `larp-eval.md`). Reopen if a
profile shows vkd3d-proton or pipeline compiling taking a large share of the
frame, if the heap cap or null slots need a direct Vulkan path, or for an APU
target. Last status: milestone 1 done (a7ada67), milestone 2 open

Milestone 1: the Bink intro visible on the presented `VkSwapchainKHR`
(`VICTORY_VULKAN=1`, `VICTORY_UM=1`; before 2026-12-06 `VICTORY_NATIVE_VK=1`,
`_GRAPHICS=1`, `_COMPUTE=1`), then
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
  runs 29/30/31/35 (after the frame-275 dumps), absent in 36. One candidate
  is gone: `get_or_create_render_target` used to destroy a replaced target
  while a pending batch or one-shot could still reference it (the same
  in-flight hazard sampled images were retired against); it now retires the
  old target until the next drain. Revisit when chasing the world.
- Frame 250's fmt43 dump (`/tmp/vk_rts/f250`, run vk-sync-6) holds a picture
  with no red (mean RGB (0.7, 184, 116) against the earlier "blue-rich"
  reading), and the composing target's distinct-color count swings by orders
  of magnitude frame to frame (10488 -> 473724 -> 357159 -> 508306): either
  the video texture's channels are wrong before the write, or the detile read
  races the title's Bink decode (detile reads title memory with only a
  `committed` check). `VICTORY_DUMP_VK_RTS=1` now also writes the detiled
  bytes each sampled texture was uploaded from (`/tmp/vk_tex/`, one PPM per
  resource, 4-byte RGBA-like formats) so the next dump run can tell a wrong
  source texture from a wrong write into the target.
- The compose chain drops the sRGB encode on the way to the window: the
  video RT is fmt43 (sRGB, hardware encodes on store), the sample and the
  compose blit decode it to linear, and the plane (fmt37) and the swapchain
  (B8G8R8A8_UNORM, `swapchain_ready`'s format pick) store linear values that
  the display reads as encoded — a dark video where the D3D12 host path
  uploads the plane bytes unchanged. `VICTORY_VK_SRGB_SWAPCHAIN` (off by
  default) takes the sRGB sibling of the swapchain format (50 for 44, 43 for
  37) when the surface offers it, so the composite's store re-encodes; a run
  has not judged the picture yet.
- The composing draw's own `OpImageSample` of a native render target reads
  black on the native path (PS `f9bf13c6c099ccec` is `encode(sample*tint)`,
  vertex/tint/UV data verified correct; the RECTLIST PS `edc1cad8` has no
  image instructions by design, so that is not the bug). Worked around by
  the post-draw `copy_render_target` blit; the shader-sample root cause is
  still open. `VICTORY_VK_VALIDATION` (off by default) now asks for
  Khronos validation on the context's instance (`=1`, or a comma-separated
  layer list) — the one-shot path's layout barriers and the fresh-RT layout
  assumptions were never validated; a missing layer falls back to none and
  logs.
- Per-frame `copy_render_target` readback sync makes intro frames ~1-2 fps;
  fine for verification, worth revisiting for perf.
- Every composite of vk-sync-6 presented only one of the two shown planes
  (the partner never got a native RT), and frames 1-2 composited nothing
  (`keys=[]`, `LAST_GRAPHICS_RT` still 0): the first screens show black while
  `present()` reports success. `present()` now warns, always on and throttled,
  when planes are left out of the composite (which planes, how many), so a
  plain run's log carries the black-screen state without `VICTORY_DUMP_VK_RTS`.
