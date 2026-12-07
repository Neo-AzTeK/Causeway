# series-s-device-removal

rank: 22  
status: open

**Effect:** in Series S runs the GPU is removed before the world, after the same
list.

**How sure:** 2 of 5 runs.

## af-6: the driver's reset, and why the run does not come back (2026-12-06)

The kernel reset the GPU under af-6 and re-attached it by itself:
`ring gfx_0.0.0 timeout` with the guilty pid the title, PCIe completer
abort, `Ring gfx_0.0.0 reset succeeded`, `device wedged, but no
recovery needed` — the AMD/Linux analogue of NVIDIA's reset exists and
fired. What never came back is the process's `VkDevice`: after the
reset the acquire returns VK_TIMEOUT forever (RADV does not surface
VK_ERROR_DEVICE_LOST on that path), and the codebase has no recreate
path — `VICTORY_SURVIVE_REMOVAL`'s design is to log a D3D12-side
removal and run on without the GPU, and `tdr.rs` only reads Windows'
TDR registry to warn. A "reattach" is app-side work, not driver-side:
detect the all-waits-timeout shape, tear the VkContext down, rebuild
instance -> device -> swapchain from the caches, and go on. Worth
building only once the GPU hang itself (`frame-loop-stall`, af-6's
ring timeout) is understood — the picture is lost either way today.
