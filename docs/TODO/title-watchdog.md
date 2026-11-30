# The title's hang watchdog

Not a ranked problem. The title ends itself (a write to address 0) after about
30 one-second sleeps with no sign of life. Long host waits lengthen its long
sleeps (`victory_gpu::pause`), so they no longer do that: a frame that waited
over a minute for pipelines went on to the world.

- [ ] Boot crashes there on a machine nearly out of memory showed no host wait
      in their logs: nothing covers them. If one comes back, keep stacks
      (`VICTORY_STACKS`) to see what holds the title.
- [ ] Only the `Sleep` import is covered: a watchdog that waits another way,
      or compares clock readings (the title's has such a mode, not seen to
      end it), still sees the time the host took.
- [ ] GPU waits are held too, but no run has yet shown one long enough to
      matter with the change.
- [~] Submissions are held time too (`Host::submit`): on a machine short of
      memory, preparing one (title memory paged in through swap) took tens
      of seconds of each world frame, unheld, and the watchdog ended every
      laptop world run within a few frames (`title-null-write`). With it
      (s-held-1) the title's sleeps were lengthened by tens of seconds and
      it ran in the world until the window was closed.
