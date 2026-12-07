# The title's hang watchdog

Not a ranked problem. The title ends itself (a write to address 0) after about
30 one-second sleeps with no sign of life. Long host waits lengthen its long
sleeps (`victory_gpu::pause`), so they no longer do that: a frame that waited
over a minute for pipelines went on to the world.

## The watchdog, identified (title build b99f876b74d4a77f, RVAs)

- The workers of `crash-stacks-1` sit in `WaitForSingleObject(handle,
  INFINITE)` (`kernelbase+0x7753d` is `WaitForSingleObject+0x4d`): the title's
  job pool (`+0x221c1f0..3ea`), not a timeout wait. One of them runs the
  watchdog loop (`+0x2215a60..e09`): `Sleep(1000)` through the covered
  `Sleep` import (`+0x92eca0`), timed by `QueryPerformanceCounter`.
  - A sleep that measured over 10 s resets its 30-count and updates the
    progress timestamp `[+0x71b6338]` — the "must have been suspended" reset
    `pause` targets. A live-kick flag `[+0x71b6330]` does the same;
    `[+0x71b6340]` disables the watchdog; `[+0x71b6334]` switches it to a
    heartbeat mode: 64 groups of timestamps at `[+0x6844a20]`, any one over
    ~25.7 s stale (after a `0x89aee1d6` flag lookup) kills at once.
  - The count reaching 0, or a stale heartbeat, calls a dump helper then the
    fatal callback at `[+0x71b6348]`, whose `+0x23cf620..692` writes
    `0x4d8bd421` to address 0 — the crash PC `+0x23cf683` ("write 0x0").
- Why the storm killed every run: the 2100-pipeline translation runs on the
  `victory-pipelines-N` workers, which took no `pause` hold — only the frame
  path (`ready`/`counted`) held — so `crash-stacks-1` has no lengthened sleep
  at all; the watchdog counted 30 real no-progress seconds once the last
  present was over (its 5 s grace) and ended the run.
- Fix (1197000): the workers' makes hold too (`pipeline/make.rs`). Verified in
  wd-off-1: the watchdog slept through the whole storm in one lengthened
  sleep (logged as the storm ended) and killed only ~30 s later, after the
  storm drained and the title stayed hung — which is the watchdog working as
  designed. What kills runs now is the frame-loop stall that precedes it
  (`frame-loop-stall`), not the watchdog. The heartbeat mode above stays
  uncovered, but no run has shown it firing.

- [ ] Boot crashes there on a machine nearly out of memory showed no host wait
      in their logs: nothing covers them. If one comes back, keep stacks
      (`VICTORY_STACKS`) to see what holds the title.
- [ ] The heartbeat mode (`[+0x71b6334]`, ~25.7 s staleness) and any wait with
      a timeout are still uncovered by `pause` (its shortcut: only the `Sleep`
      import). Whether this title ever runs the heartbeat mode is unknown.
- [ ] GPU waits are held too, but no run has yet shown one long enough to
      matter with the change.
- [~] Submissions are held time too (`Host::submit`): on a machine short of
      memory, preparing one (title memory paged in through swap) took tens of
      seconds of each world frame, unheld, and the watchdog ended every
      laptop world run within a few frames (`title-null-write`). With it
      (s-held-1) the title's sleeps were lengthened by tens of seconds and
      it ran in the world until the window was closed.
