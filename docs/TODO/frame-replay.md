# Frame replay

Not a ranked problem. Tool: `docs/replay.md` (`VICTORY_RECORD`,
`victory replay`), ported from foxhound; it records the host D3D12 work, so
it replays our translation as it was and tests shader changes, not command
translation.

- [x] A pre-world frame restores exactly: `rec-6-capture` (f900), replay
      picture equal to the presented one. Reserved textures (the title's
      art, 862 of them) were recorded as back buffers with no contents until
      `CreateReservedResource`/`2` and `CreateCommittedResource3` were hooked.
- [x] A world frame on the Windows machine (GTX 1070): `wrec-10` (w12),
      replay picture equal to the presented one but for rounding (23,684
      pixels off by one level, PSNR 73.5 dB; `docs/replay.md`). Needed: heaps
      found by NVIDIA's tagged CPU handles, a heap rewritten between
      submissions in place of many big shader-visible ones, castable formats
      kept (capture version 2), unordered access clears recorded.
- [ ] `wrec-11` (same command, presents 1442) replays at PSNR 27.8 dB: the
      character matches, the stairs and railing behind it are elsewhere and
      darker. Next: `--diverge-picture` and `--images` on it, to find the
      first pass whose output differs.
- [ ] The capture of a world frame takes ~52 s, 44 s of it comparing 4.2 GB
      of title memory before each of 224 submissions; 2 of 5 captures had the
      title end itself (+0x23cf683, its watchdog) though the capture runs
      under the host's hold (`pause`): in those two no title sleep was
      lengthened. The recorder uses the system's write watch where title
      memory has it (runtime pools opened in place with
      `VICTORY_IN_PLACE_POOLS=1`; not tried); the views opened in place by
      default do not. Next: why the hold did not count in those two, or
      compare only pages the frame's tables can reach.
- [ ] The intake scene: no frame number written down, and runs here reach
      only ~w74 within 300 s (the world slows to 7 s a frame).
- [ ] `UpdateTileMappings` on the queue is not recorded (19 calls in a world
      frame); not seen in the picture yet.
- [ ] Lists live across frames here: without `VICTORY_RECORD_ALWAYS=1` no
      frame had all its lists recorded within 80 frames. Find which lists,
      or make ALWAYS the default if its cost stays small.
- [ ] The title-boundary recorder (branch `frame-record`) is lost: no ref or
      object left in this clone. It reran command translation too; rebuild
      it only if host-level replay cannot answer a question.
