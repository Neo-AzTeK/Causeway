# The frame loop stalls while the pipeline-translation storm runs

rank: 1 (blocks every native-path measurement: skip-empty A/B, T5's 250/275
re-check, milestone 2's world)
status: root cause identified: Wine's RtlWaitOnAddress loses wakeups

Every run's frame lines (copystat "draws and dispatches", presents) stop
mid-storm while the ~2200-pipeline translation continues on the
`victory-pipelines-N` workers. The title's watchdog then ends the run ~30 s
after the storm drains (correct: the title really is hung by then — with the
pause fix, wd-off-1's watchdog slept through the whole storm in one
lengthened sleep and killed only after it). When the stall begins decides
the run: vk-sync-4 stalled at ~6.5 min (end of its window, run still valid);
t5-on-1 ~25 s in; wd-off-1 ~23 s in; wd-bound-1 (bounded present waits on)
~25 s in.

## Root cause: lost wakeups in Wine's RtlWaitOnAddress

wd-bound-1 stalled with `VICTORY_STACKS=25,40,55,70,85,100`: six dumps over
75 s of stall, 102 threads each, and in every one:

- Title worker 444 (a draw job) parks on the detile buffer `POOL`
  (`Mutex::lock<[Vec<detile::Buffer>; 2]>` from `clear_render_target` — a
  video-format RT clear goes through the detile machinery) via
  `WaitOnAddress` (`kernelbase+0x77a19` = `WaitOnAddress+0x49` →
  `ntdll+0x3ef2d` = `RtlWaitOnAddress+0x14d` →
  `ntdll+0x10cb4` = `ZwWaitForAlertByThreadId+0x14`).
- Title worker 448 (the present job) parks the same way on a lock inside
  `present_render_targets` (Rust's futex mutex again).
- **No thread in any dump holds either mutex** — no frame in the pool
  region, no other `lock_contended`, the translation workers deep in
  `victory_shader` all six times. Two free mutexes, two waiters parked
  forever: a lost wake.

That is Wine's known alert bug: the wake an `RtlWakeAddress*` leaves pending
when it races a waiter (WineHQ bug 50448, "intermittent temporary hangs";
the fix and its conformance test are in Proton-GE/JE since 2026-10 —
GloriousEggroll/proton-ge-custom#912 — but not in this machine's Wine 11.23).
Rust std's `Mutex` parks through `WaitOnAddress`, so every lock we take is
exposed. The earlier crash-stacks-1 picture (a draw blocked on a `vk.rs`
mutex, the present in the unbounded acquire) is the same bug: the mutexes
were free, the wakes lost; the acquire starved behind them. Two synthetic
hammer reproducers (32 threads/2M rounds; 100 threads with priorities and
sleeps/240M rounds) complete cleanly under this Wine, so the race needs the
real workload's interleaving — the diagnosis is by the dumps plus the known
bug, not by a reproducer.

## Bounded waits (VICTORY_BOUND_PRESENT_WAITS, off by default)

Both present paths' acquire and fence wait retry 10 × 200 ms under the
switch, log the first timeout, and drop the frame instead of hanging it.
wd-bound-1 confirms the acquire is not where the frame loop hangs in this
failure shape: no timeout fired; the waiters were in `WaitOnAddress` on our
mutexes.

## Next

1. Get a Wine with the `RtlWaitOnAddress` fix and run under it: the machine's
   options are out (system Wine 11.23 and the local Steam Protons predate the
   2026-10 fix — Proton 10.0 is a Sept 2025 build), so fetch a GE-Proton
   release that includes proton-ge-custom#912, and teach the smoke harness
   to launch under a chosen wine (`smoke.rs` runs `victory.exe` directly, so
   the OS's binfmt wine is what runs today; it needs a `--wine` path that
   wraps the launch — with the machine-lock and GPU-process watching kept
   intact). The stall should then go away, unblocking every measurement.
2. Alternatively, or if a patched Wine still stalls: take the hottest locks
   off the alert path — a critical section (Wine's
   `RtlpWaitForCriticalSection` waits on a server semaphore, not the alert)
   or a spin-with-backoff, behind a switch; the dumps name the two that hung
   (detile `POOL`, the lock inside `present_render_targets`), but any
   `std::sync::Mutex` under contention can hit it.
3. Note: wd-on-1's GPU hang (amdgpu MODE1 reset) was a separate hardware
   flake, and that run had also started 27 s after the victory-gpu Wine
   test run faulted the GPU (texture-cache page faults, kernel log) — do
   not judge a smoke run that follows a test run.
