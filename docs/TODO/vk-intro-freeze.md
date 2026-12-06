# Vulkan backend: the intro video freezes, and flashes for one frame

status: open

Not a ranked problem yet (the owner ranks): what run vkr-4 (2026-12-06,
`VICTORY_VULKAN=1 VICTORY_UM=1 VICTORY_D3D12_DRED=0
VICTORY_BOUND_PRESENT_WAITS=1`, 150 s, this branch after the CFG-check fix) showed, seen by the
owner on screen and read from the log. Menu not reached (nor in vkr-2/3);
the default D3D12 run vkr-d3d-1 reaches the menu and world.

## What was seen

- **Freeze during the intro video**, about 48 s in: frames 1 to 400 at
  vkr-2's pace (about 11 s per 100), then the kernel logs `ring gfx_0.0.0
  timeout` and a ring reset (10 s after frame 400); frame 500 came 73 s
  later. Around it: `vkAcquireNextImageKHR failed rc=TIMEOUT`, "a present
  wait kept timing out; the frame is dropped".
- **No compute ran when it hung**: the 2 dispatches that ran (of 431; the rest
  refused, `native-vulkan-renderer.md`) were before frame 200. The hung work
  is draws, copies, the offscreen-RT blit or the present composite, while
  the pipeline translation storm runs on the `victory-pipelines-N` workers.
  `frame-loop-stall.md` blames the storm's compute; this run says the
  graphics/present path hangs the ring without it.
- **One-frame color shifts in the intro** (owner, on screen). Candidates, none
  checked: each frame shows 2 planes but only one has a native RT (`queue.rs`
  "planes without a render target are left out of the composite", every
  frame), and the fallback `last_graphics_rt` alternates between two targets
  frame to frame; the video texture's detile reads title memory while Bink
  decodes into it (`vk-intro-present.md`, open observations); the sRGB
  encode dropped on the way to the window (same file).

## Next

1. Make the hang name its work: log each Vulkan submission's contents
   (draw/copy/blit/composite counts, targets) for the last N before a
   fence or acquire timeout, or bisect with `VICTORY_VK_VALIDATION` once it
   exists (`vk-checks.md`). Check whether turning off the offscreen-RT blit
   or the composite (one switch each) moves or removes the timeout.
2. Capture the flash: `VICTORY_CAPTURE_FRAMES` over the intro (every frame
   for ~60 frames around a flash; check `df` first: the laptop's disk is
   nearly full), then `cargo xtask dumps` to find the odd frame and
   whether its composite took the other RT, a stale RT, or a torn texture.
3. Log why each dispatch is refused (`draw.rs` `try_dispatch_native_vulkan`
   returns `false` silently in a dozen places): count by reason in the
   frame line, as for draws.
