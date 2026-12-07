# The frame loop stalls while the pipeline-translation storm runs

status: shelved (2026-12-06, owner): the native Vulkan backend is set aside;
work goes to the D3D12 + vkd3d-proton path (see `larp-eval.md`). Reopen if a
profile shows vkd3d-proton or pipeline compiling taking a large share of the
frame, if the heap cap or null slots need a direct Vulkan path, or for an APU
target. Last status: af-6 proved the root — the storm's compute hangs the gfx ring
(amdgpu: ring timeout, completer abort, driver ring reset; guilty pid the
title); every CPU-side cascade is now fixed, what remains is the GPU hang
itself (`gpu-long-dispatch`'s lane)

Vulkan backend (`VICTORY_VULKAN=1`, runs vkr-8 and vkr-10, 2026-12-06):
the ring also hangs with no compute at all. The journal names the hung job
as a graphics batch holding the intro's RECTLIST draw
(`vk-intro-freeze.md`), so "the storm's compute hangs the ring" is not the
only way it hangs.

Every run's frame lines (copystat "draws and dispatches", presents) stop
mid-storm while the ~2200-pipeline translation continues on the
`victory-pipelines-N` workers. The title's watchdog then ends the run ~30 s
after the storm drains (correct: the title really is hung by then — with the
pause fix, wd-off-1's watchdog slept through the whole storm in one
lengthened sleep and killed only after it). When the stall begins decides
the run: vk-sync-4 stalled at ~6.5 min (end of its window, run still valid);
t5-on-1 ~25 s in; wd-off-1 ~23 s in; wd-bound-1 (bounded present waits on)
~25 s in; ge-off-2 (GE-Proton11-16) ~23 s in.

## The two wait sites, pinned (same victory.exe build in wd-bound-1 and
## ge-off-2)

- A draw job parks on `Mutex::lock` at `victory.exe+0x36d0a3` (the detile
  buffer `POOL`'s lock stub in wd-bound-1's symbols), reached from
  `clear_render_target` (wd-bound-1) or the upload path at
  `victory.exe+0x3a0277` (ge-off-2) — inside
  `try_execute_native_vulkan_graphics`.
- The present job parks on a lock at `present_render_targets+0x1a3d`
  (`victory.exe+0x392e1d`), before its acquire (no
  `VICTORY_BOUND_PRESENT_WAITS` timeout fired in wd-bound-1).
- Both park through `WaitOnAddress` → `RtlWaitOnAddress` →
  `ZwWaitForAlertByThreadId` (offsets pinned against Wine 11.23's export
  tables; GE's kernelbase differs).
- **No thread in any dump holds either mutex**: no frame in either lock's
  region, no other `lock_contended`, every thread walked (none unwound
  badly), the translation workers deep in `victory_shader` every time.
  Two free-looking mutexes, two waiters parked for minutes.

## A Wine alert fix did not clear it

`cargo xtask smoke --wine` (this session) runs the title under another
Wine; GE-Proton11-16 (first alert fix: GE-Proton11-12, Nov 2026 —
proton-ge-custom#912, WineHQ bug 50448) stalls the same way: the same two
wait sites, no holder, ~23 s in (run ge-off-2; prefix
`~/victory-data/prefixes/ge-1`, a copy of the repo's with GE's
`libvkd3d-*.dll` added to its system32). So either the stall is another
variant of the alert races (bug 50448 is broader than the stale-alert fix),
or a stray write corrupts a lock word and the "owner" is fictional. The
earlier WineHQ-only reading is retired; the lost-wakeup class stays a
suspect, not the conclusion. Two synthetic hammer reproducers (32
threads/64M rounds; 100 threads with priorities/240M rounds) complete
cleanly under both wines: the race needs the real workload's interleaving.

## Bounded waits (VICTORY_BOUND_PRESENT_WAITS, off by default)

Both present paths' acquire and fence wait retry 10 × 200 ms under the
switch, log the first timeout, and drop the frame instead of hanging it.
wd-bound-1 confirms the acquire is not where the frame loop hangs in this
failure shape: no timeout fired; the waiters were in `WaitOnAddress` on our
mutexes.

The fence-timeout drop is an untested path (no run has fired it). Since the
ash port the present has no fence of its own: it rearms the shared
`oneshot_fence` (`rearm_oneshot`, which drains the queue when the wait times
out) before it records, so the old hazard of re-beginning a command buffer
still pending is gone. One remains, accepted while the queue is wedged
anyway: `present_sem` stays signaled with no present to consume it, and the
next present's submit signals it again, which Vulkan calls invalid. If a run
ever fires the timeout, judge that before trusting what follows
(recreating the swapchain's semaphores would clear it).

## The waiters rotate locks; the watched lock never sticks (wd-pool-1/2)

The detile `POOL` now carries a holder/waiter probe (this session: the
holder's thread id and site are recorded at take, a watcher thread logs any
wait over 5 s, and any acquisition over 1 s). Two stalled runs with the
probe live logged nothing: the pool is never the stuck lock while watched.
Their dumps show the same two roles parked elsewhere — a draw on a
`VecDeque` mutex inside `get_or_upload_sampled_image_fmt_ex+0xa77`
(wd-pool-2; the retire path), the present at `present_render_targets+0x188a`
(a different offset than the `+0x1a3d` of wd-bound-1/ge-off-2) — and
wd-pool-1 stalled with the probe silent and no park-on-pool at all. Across
seven stalled runs the waiters' locks rotate (POOL, clear's lock, the
upload's lock, present's `+0x1a3d`/`+0x188a`), no holder appears in any
dump, and the instrumented lock never sticks: the signature of waits whose
wakes are lost, not of a held lock. GE-Proton11-16's stale-alert fix does
not cover this variant (bug 50448's family is broader).

## A stall pinned in one place (af-3, VICTORY_STACKS=25..75, this series)

Run af-3 (native VK, TIMING, bounded presents) stalled at frame 11 and its
six stack dumps agree with each other, unlike the rotating waiters of
wd-pool-1/2:

- The draw thread waits on a lock inside `flush_graphics_batch` every
  dump that saw it (5 of 6), reached from `copy_render_target` (the
  composing draw's rescue blit) — the same position for 50+ s, the shape
  of one lost wakeup, not of rotation.
- The present thread sits in `bounded_wait` all six dumps: 179
  "a present wait timed out" lines and acquire failures — the acquire
  starves because the queue never drains behind the wedged draw thread
  (bounded presents drop the frames instead of hanging, as built).

## VICTORY_LOCKS=cs: the locks off the WaitOnAddress path (step 2, done)

`vklock.rs`'s `NativeMutex` now wraps the Vulkan context's every lock
(the 18 `VkContext` fields and the present's `BLIT_PSO`; `queue.rs`'s
statics and detile's POOL stay std — the POOL never stuck while watched).
Default waits stay `std::sync::Mutex`; `VICTORY_LOCKS=cs` takes them on
Win32 critical sections instead (`RtlpWaitForCriticalSection` waits on a
server semaphore, off the suspected `WaitOnAddress` path). The mode is
read once per process, so a run never mixes the two. shortcut: a critical
section is recursive, so a path locking twice on one thread would now
proceed where the std side would deadlock; no such path exists (the std
side would hang every run at once).

## The A/B falsified the lost-wakeup mechanism (af-4, VICTORY_LOCKS=cs)

Run af-4 (same recipe as af-3, plus `VICTORY_LOCKS=cs`) stalled all the
same: frames stopped at 256, quiet ~110 s, the watchdog's null-write
crash. The stacks moved, not cleared: at 25 s two threads wait on
`watch::fill_unlocked`'s std lock (a lock this series never touched);
from 35 s the draw thread parks in a `NativeMutex` CS wait inside
`get_or_upload_sampled_image_fmt_ex` and the present thread inside
`present_render_targets`; **zero** present-wait timeouts (af-3 had 179)
and no GPUVM fault or device removal in the log. A CS wait wedging the
same way a WaitOnAddress wait did means the mechanism was never the
cause: some thread holds the lock and never returns.

Where the holder is: `xtask stacks` tallies only threads whose stacks
carry our code's frames. A thread parked inside winevulkan — most
plausibly `vkQueueWaitIdle`, which has no timeout and is called by
`flush_graphics_batch` (holding `graphics_cmd` across the drain: the
`cmd_guard` lives to the function's end) and by
`wait_oneshot_signaled`'s drain fallback (holding `upload_staging`) —
has no such frames, so it is invisible to the tally and to the
"no thread holds the mutex" reading the earlier dumps rested on. The
wedge to chase is a submission the queue never completes (the
`gpu-long-dispatch` / `gpu-timing-stamps` lane), with every lock wait
downstream of the drain a symptom; the rotating waiters and the
"no holder" were the tool's blind spot, not a lost wake.

## af-6: the GPU itself hangs, and the driver already recovers it

Run af-6 (the chain's two links fixed) stalled at frame 256 with the
present spinning in acquire timeouts (116 x rc=2, zero fence timeouts —
no image was leaked) — and the kernel log names why, live:

- 05:07:14 local: `ring gfx_0.0.0 timeout, signaled seq=618152, emitted
  seq=618154`, guilty `Process main pid 1621222` (the title), a PCIe AER
  completer abort (uncorrectable, non-fatal), an amdgpu device coredump,
  `Starting gfx_0.0.0 ring reset` -> `Ring gfx_0.0.0 reset succeeded`
  -> `[drm] device wedged, but no recovery needed`; 05:11:34 the GPU's
  full re-initialization.

So the frame loop's stall is a GPU-side hang of the storm's own compute
(one ring never completes; everything CPU-side waits behind it), and
the "no holder" waiters of wd-pool-1/2 sat behind threads parked in
queue drains the whole time — the tool's blind spot, not a lost wake.
The CPU-side work of this series still stands (no lock held across a
drain, the present never parks on queue_lock, no leaked FIFO image):
they turned the stall from a cascade into what af-6 shows — one hung
ring — and the acquire timeouts after the driver's reset are the
process's dead VkDevice (no recreate path; `series-s-device-removal`).

## Next

1. **The chain af-5 named, both links fixed (run to confirm)**: the present
   thread held `queue_lock` (handed out by `swapchain_ready`) across its
   acquire and fence bounded waits — waits that spin for seconds behind a
   slow submission — and `flush_graphics_batch` needs that lock to submit,
   so every draw wedged behind a parking present (af-2..af-5's "waits lock
   in flush"); and each fence-timeout drop leaked the acquired FIFO image,
   so after image_count drops the acquire starves forever (af-3's 179
   timeouts) and the present parks permanently. Both presents now drop the
   lock at entry (taking it only around their own submit) and present
   through a fence timeout so the image returns. A run that keeps
   presenting through the storm confirms the chain; one that still stalls
   now parks where `xtask stacks` can name it.
2. Teach `xtask stacks` to list the threads it drops today (those inside
   winevulkan/wineserver frames): the run's dumps then name the holder
   sitting in `vkQueueWaitIdle` or `vkWaitForFences`, not just the
   waiters. af-3/af-4's logs already answer for the waiters.
3. Done (4d4a10e): no lock held across an unbounded drain —
   `flush_graphics_batch` and `acquire_upload_staging` submit (or wait)
   with their guards dropped. The one-shot sites keep `reusable_cmd`
   across `rearm_oneshot` on purpose: that hold is load-bearing (releasing
   it first would let a second thread rearm past an unsignaled fence and
   record over a pending command buffer).
4. If a run still stalls with the present's locks released: the root is a
   submission the queue never completes — `gpu-timing-stamps`' device
   timestamps around the storm, `gpu-long-dispatch`'s suspects first, and
   the watchdog's storm-adjacent compute (`6d7fe7745ab9c6d8` of
   vk-render-14's GPUVM fault among them).
5. Keep the `--wine` comparisons available: GE vs system on the same
   prefix recipe is one variable, and the vkd3d-proton stack stays
   identical (the prefix overrides d3d12/dxgi native).
6. Note: wd-on-1's GPU hang (amdgpu MODE1 reset) was a separate hardware
   flake, and that run had also started 27 s after the victory-gpu Wine
   test run faulted the GPU (texture-cache page faults, kernel log) — do
   not judge a smoke run that follows a test run.
