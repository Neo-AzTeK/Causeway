# The frame loop stalls while the pipeline-translation storm runs

rank: 1 (blocks every native-path measurement: skip-empty A/B, T5's 250/275
re-check, milestone 2's world)
status: wait sites pinned; a Wine alert fix did not clear it; the holder is
still unseen — instrument the locks next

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

## Next

1. Instrument the two named locks (detile `POOL`, the lock at
   `present_render_targets+0x1a3d` — and the `vk.rs` locks it may be):
   record the holder's thread id and acquire site when taken, and log any
   lock held (or waited on) over a few seconds, under a diagnostics
   switch. That names the holder the dumps cannot — or proves the word is
   corrupt (no holder ever recorded), which points at a stray write.
2. If the word is corrupt: the prime suspects are the raw-pointer GPU
   writes of the native path (bad GPUVA → host write) and any
   `unsafe` slice write near the pools; a guard page around the lock word
   would catch the writer.
3. Keep the `--wine` comparisons available: GE vs system on the same
   prefix recipe is one variable, and the vkd3d-proton stack stays
   identical (the prefix overrides d3d12/dxgi native).
4. Note: wd-on-1's GPU hang (amdgpu MODE1 reset) was a separate hardware
   flake, and that run had also started 27 s after the victory-gpu Wine
   test run faulted the GPU (texture-cache page faults, kernel log) — do
   not judge a smoke run that follows a test run.
