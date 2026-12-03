# queue-gate

Not a ranked problem: a task. `cargo xtask queue gate` (`docs/debugging.md`,
"Gate pass") checks branches against one baseline run, but it has never
given a verdict: merges still rest on review, tests and replays.

- [ ] Get one verdict end to end. The runs of 2026-12-02 ended in device
      removal (0x887a0005) in the baseline `6a8d7d24` twice (one a command
      list that did not close) and in main once with a foreign seed cache;
      a plain `smoke --gate` of main ran its 300 s. Next: a baseline that
      does not die (a commit between `6a8d7d24` and today), a seed cache
      made by the build under test or none, no other session building.
- [ ] A gate run's digest and `run.txt` name the commit of the checkout
      that ran `smoke`, not of the build it ran.
- [ ] Other sessions' builds make `--quiet` runs refuse to start: the queue
      orders GPU runs, not builds.
- [ ] The outside runner (`E:\Causeway-tools`) does not pass a priority per
      request (only `CAUSEWAY_QUEUE_PRIORITY`); an xtask from before the
      queue can still take the lock between queued runs; the memory check
      applies only with `--quiet`.
