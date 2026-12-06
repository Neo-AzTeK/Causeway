# Vulkan backend: the intro video freezes, and flashes for one frame

status: shelved (2026-12-06, owner): the native Vulkan backend is set aside;
work goes to the D3D12 + vkd3d-proton path (see `larp-eval.md`). Reopen if a
profile shows vkd3d-proton or pipeline compiling taking a large share of the
frame, if the heap cap or null slots need a direct Vulkan path, or for an APU
target. Last status: open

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
- **No compute ran when it hung** (vkr-8 confirms it: the hung job is a
  graphics batch; see below): the 2 dispatches that ran (of 431; the rest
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

## The hung work, named (runs vkr-6..8, 2026-12-06)

Diagnostics builds keep a journal of the last 32 queue operations
(`vk/journal.rs`: graphics and compute batches by their draws/dispatches
and targets, one-shots by name, sparse binds, the present composite, queue
present) and log it, each marked done or PENDING, when a wait fails or
takes over 2 s. Same settings as vkr-4 (vkr-6 100 s, vkr-7 and vkr-8 150 s):

- vkr-6 and vkr-7: no ring timeout, no wait over 2 s; vkr-7 reached frame
  512 (frame 400 at 73 s; vkr-4 reached it at 38 s and hung). Frames
  128 -> 200 took 49 s (vkr-6) and 15 s (vkr-7) with no slow GPU wait: that
  time is CPU-side.
- vkr-8: `ring gfx_0.0.0 timeout, signaled seq=686344, emitted
  seq=686345` (one job out), ring reset failed, MODE1 reset, "VRAM is lost",
  right after frame 128 (25 s in; vkr-4 hung after frame 400). The journal's
  one PENDING submission is **#806, a graphics batch of 3 intro draws into
  rt `0x68e7b4d5b0`**: 1 x `[vertex 58d926085fca4999, pixel edc1cad8ffb79bc9]`
  (the RECTLIST pass) and 2 x `[vertex d166c341988178de, pixel
  e370f602fa0db9b2]`. Every earlier submission had completed, including
  the present composites (#779..#800) and a `readback rt 0x68e7b4d650`
  (#805) just before. The same two pipelines ran 10-11 times a frame in
  each earlier batch, without trouble.
- **The offscreen-RT blit never ran in vkr-8** (0 "offscreen RT blitted"
  lines; vkr-4 and vkr-7 reached the 20-line cap), so the hang does not
  need it. The composite ran and completed before the hang.
- The hang is not every run: 2 of 4 runs with these settings (vkr-4, vkr-8).
  A switch run without a hang says little alone.

Switch runs (same settings, 150 s):

| run | switch | ring timeout | hung submission (journal) |
|---|---|---|---|
| vkr-9 | `VICTORY_VK_NO_COMPOSITE` | none (frame 400 at 106 s) | - |
| vkr-10 | `VICTORY_VK_NO_COMPOSE_BLIT` | yes, 36 s in, after frame 128; ring reset succeeded | #1055, graphics batch of 1 RECTLIST draw `[58d926085fca4999, edc1cad8ffb79bc9]` -> rt `0x6ebbb0d6f0`; an upload queued behind it (kernel: 2 jobs out) |
| vkr-11 | `VICTORY_VK_NO_COMPOSITE` | none (frame 300 at 90 s) | - |

- Turning off the offscreen-RT blit does not remove the hang (vkr-10; nor did
  vkr-8 run it).
- With the composite off, 0 of 2 runs hung; with it on, 3 of 5 (vkr-4, 8,
  10). Suggestive, not shown: those two runs were also the slowest (frame
  128 at 34 s and 44 s; the hung runs at 7, 23 and 31 s, but vkr-7 got
  there at 22 s and did not hang). More runs are needed before blaming the
  composite, and the composite itself was never the pending work.
- **Common to both named hangs: the RECTLIST draw `[vertex
  58d926085fca4999, pixel edc1cad8ffb79bc9]`** is in the pending batch
  (vkr-8 with 2 `e370f602` draws, vkr-10 alone). Its vertices are
  expanded on the CPU into a scratch ring at BDA offsets `0x2000..0xF000`
  (`draw.rs`, `RECT_SCRATCH_NEXT`), and every frame's journal shows two
  `bind sparse BDA buffer: 1 binds` before the batch: `sparse.rs` submits
  those binds with no semaphore and no wait ("ordered on the same queue"),
  which Vulkan does not promise for a later draw that reads the bound
  memory. Unchecked suspects: that ordering, the scratch ring reused while
  an earlier batch still reads it, the sampled RT the draw reads.
- spirv-val: 12 emitted modules in each of vkr-8/10/11, all pass.

## A lost device no longer stops the run (vkr-12, 2026-12-06)

Before: after the ring reset the title kept running, but every frame spent
~2 s in bounded acquire/fence retries on the dead device (vkr-10: frame
lines stop at 128, scripted keys still pressed at 144 s). Now each queue
submit, wait, bind and present goes through `vk::check`: the first
`ERROR_DEVICE_LOST` ends the run unless `VICTORY_SURVIVE_REMOVAL=1` (smoke
sets it), which logs it with the journal and sets `vk::lost()`. From then
on every `VkContext` entry point returns at once and draws and dispatches
are refused "device lost"; the context stays, so nothing falls back to
D3D12 (the owner's direction: the Vulkan path is to drop D3D12).

- vkr-12 (first form, which hid the context instead): ring timeout at
  ~frame 250, caught at "present submit"; the run went on to **frame
  1700** (vkr-10 stopped at 128), all draws and dispatches refused "device
  lost". The hung job, named a third time: **the RECTLIST draw
  `[58d926085fca4999, edc1cad8ffb79bc9]` alone** (#1539), an upload behind it.
- vkr-13 (this form, context kept): ring timeout, caught at "present
  submit", run went on to frame 1400, all work refused "device lost". Hung
  job #953: the same RECTLIST draw alone, an upload behind it.
- The RECTLIST draw is in all 4 named hangs (vkr-8, 10, 12, 13). Hang rate
  with these settings: 5 of 8 runs over 100 s.
- Left: after a loss nothing is drawn again, so a hang still ends the run's
  picture. Recreating the device (re-made targets, pipelines, the sparse BDA
  buffer under `VICTORY_UM`) would keep frames coming; not attempted.

Switches (diagnostics builds): `VICTORY_VK_NO_COMPOSE_BLIT` turns off the
post-draw blit of an offscreen RT into the shown plane (`draw.rs`);
`VICTORY_VK_NO_COMPOSITE` makes the present only clear the swapchain image,
no plane drawn (the window stays black).

## Next

1. ~~Make the hang name its work~~ done (above): a graphics batch holding
   the RECTLIST draw. Next: what that draw reads when it hangs. Journal
   each draw's vertex-buffer ranges, scratch offsets and sampled targets,
   and what each sparse bind maps; try waiting on the sparse binds (a
   semaphore into the next submit, or a drain) under a switch and count
   hangs over several runs; or run `VICTORY_VK_VALIDATION`.
2. Capture the flash: `VICTORY_CAPTURE_FRAMES` over the intro (every frame
   for ~60 frames around a flash; check `df` first: the laptop's disk is
   nearly full), then `cargo xtask dumps` to find the odd frame and
   whether its composite took the other RT, a stale RT, or a torn texture.
3. ~~Log why each dispatch is refused~~ done: vkr-5, every refusal is "no
   SPIR-V" (the CFG check; `native-vulkan-renderer.md`).

## Hang-rate runs hr-* (130 s, diag build, `--exe-victory`, same recipe as vkr)

A run counts only if it reached frame ~1000 (hr-R-1, R-2, S-1, S-3, S-4 stopped at
161..512 frames in the cap, so their zero timeouts say nothing).

| switch | runs that reached the intro | ring timeouts |
|---|---|---|
| none (hr-C) | 3 | 3 |
| `VICTORY_VK_BIND_WAIT=1` (hr-W2; drain after each sparse bind) | 2 of 3 (one ended at 700) | 2 (W2-2: 0) |
| `VICTORY_VK_RECT_BUFFER=1` (hr-R; RECTLIST vertices in a plain host-visible ring) | 1 | 1, same draw `58d92608/edc1cad8` |
| `VICTORY_VK_SKIP_DRAW=edc1cad8ffb79bc9` (hr-S) | 1 (S-2, frame 1810) | 1, **other draws pending** (`f7f331c8/3bfe730f`, `80cb958c/f9bf13c6`) |

- Neither the bind order nor the sparse vertex storage causes the hang.
- The shaders (`58d92608` vertex, `edc1cad8` pixel) have no loops; the pixel one chases a
  pointer through PSB loads from push-constant addresses, guarded by selects only.
- With the RECTLIST draw skipped, the ring still hangs on other draws: the draw named
  in the journal is whichever job is running when the ring stalls, not a proven cause.
  The cause may be general (queue, memory pressure) or a bad address read by several draws.
- Kernel log: no `gfxhub` page faults near the recent timeouts, only the ring timeout.
- Next: check whether the stalls follow VRAM/GTT pressure (the runs' pace varies 161..1810
  frames in 130 s), and run the Khronos validation layers (`vk-checks.md`) on the intro.
