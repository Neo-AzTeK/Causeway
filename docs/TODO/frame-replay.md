# Frame replay

Not a ranked problem. Tool: `docs/replay.md` (`VICTORY_RECORD`,
`victory replay`), ported from foxhound; it records the host D3D12 work, so
it replays our translation as it was and tests shader changes, not command
translation.

- [x] A pre-world frame restores exactly: `rec-6-capture` (f900), replay
      picture equal to the presented one. Reserved textures (the title's
      art, 862 of them) were recorded as back buffers with no contents until
      `CreateReservedResource`/`2` and `CreateCommittedResource3` were hooked.
- [ ] Record the stable world scene and check a replay's picture matches the
      presented one; the module's tests pass under Wine, no title capture is
      whole yet. On this laptop the capture starts (`w3`, ~1 GB of contents)
      and the machine runs out of memory while it is written (global OOM, the
      title at ~3.5 GB; ~8 GB stays used between runs with no process holding
      it, `laptop-memory`). Next: a run right after a reboot, or record on
      the 32 GB Windows machine and replay here.
- [ ] Lists live across frames here: without `VICTORY_RECORD_ALWAYS=1` no
      frame had all its lists recorded within 80 frames. Find which lists,
      or make ALWAYS the default if its cost stays small.
- [ ] The title-boundary recorder (branch `frame-record`) is lost: no ref or
      object left in this clone. It reran command translation too; rebuild
      it only if host-level replay cannot answer a question.
