# The frame loop stalls while the pipeline-translation storm runs

rank: 1 (blocks every native-path measurement: skip-empty A/B, T5's 250/275
re-check, milestone 2's world)
status: af-3 pinned one waiter (flush_graphics_batch's lock) for 50+ s;
VICTORY_LOCKS=cs takes the context's locks off WaitOnAddress — A/B next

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

The fence-timeout drop is an untested path (no run has fired it) and leaves
two wedged-state hazards behind, accepted while the queue is wedged anyway:
`present_sem` stays signaled with no present to consume it — the next
present's submit signals it again, which Vulkan calls invalid — and the next
present resets `s.fence` and re-begins the command buffer of a submission
that may still be pending. If a run ever fires the timeout, judge those two
before trusting what follows (recreating the swapchain's semaphores and
fence would clear both).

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
side would hang every run at once). Unverified: the A/B run with it.

## Next

1. ~~A generic lock watcher~~ (superseded: the locks are switchable off the
   suspect path now; a run under `VICTORY_LOCKS=cs` that does not stall is
   the experiment, and the af-3 stacks already pinned the wait in one place).
2. ~~take those locks off the `WaitOnAddress` path~~ done behind
   `VICTORY_LOCKS=cs`; **A/B it**: same recipe as af-2/af-3, plus
   `--env VICTORY_LOCKS=cs`. If the storm passes without the stall, the
   lost-wakeup class is settled and the switch can become the default.
3. Keep the `--wine` comparisons available: GE vs system on the same
   prefix recipe is one variable, and the vkd3d-proton stack stays
   identical (the prefix overrides d3d12/dxgi native).
4. Note: wd-on-1's GPU hang (amdgpu MODE1 reset) was a separate hardware
   flake, and that run had also started 27 s after the victory-gpu Wine
   test run faulted the GPU (texture-cache page faults, kernel log) — do
   not judge a smoke run that follows a test run.
