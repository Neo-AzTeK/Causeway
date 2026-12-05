# The title's hang watchdog

Not a ranked problem. The title ends itself (a write to address 0) after about
30 one-second sleeps with no sign of life. Long host waits lengthen its long
sleeps (`victory_gpu::pause`), so they no longer do that: a frame that waited
over a minute for pipelines went on to the world.

- [ ] Boot crashes there on a machine nearly out of memory showed no host wait
      in their logs: nothing covers them. If one comes back, keep stacks
      (`VICTORY_STACKS`) to see what holds the title.
- [ ] The intro crash of `native-vk-sync-cost` ("write 0x0",
      `victory-image+0x23cf683`) may be this watchdog: run crash-stacks-1
      (`VICTORY_STACKS=20,30,40,45,50,55`) has the profile. At +40 s about
      21 title worker threads (thread proc `victory-image+0x2215ea0`, the
      crashing thread's own proc region) all sit in a kernelbase wait from
      `victory-image+0x221c3c2`; about +10 s later one wakes and takes the
      fatal path (`+0x2215c35` -> `+0x23cf683`, write 0). The storm of
      pipeline translation runs the whole time; the runs that survive it
      (vk-sync-4, same 2165-probe storm) interleaved it with frames. The
      wait is not a lengthened `Sleep` (those are covered): either a
      `WaitForSingleObject` timeout or the clock-comparing mode below.
      Next: identify the wait (which kernelbase export +0x7753d is; what
      the workers wait on) and whether `pause` can cover it.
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
