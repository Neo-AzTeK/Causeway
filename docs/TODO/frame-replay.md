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
- [x] `wrec-11` (same command, presents 1442) replayed at PSNR 27.8 dB: the
      character matched, the stairs, railing and left wall were lit by the
      sky only (dark blue-grey instead of white). Found offline (2026-12-02):
      deterministic (3 loops equal), not waits (`--wait-all`, `--wait-lists`),
      not the merge (`--no-merge`), not the write watch (0 MB watched in
      both, as in wrec-10); the G-buffer agrees, the lighting dispatch
      (215:39) got no sun: shadow cascades 0..2 empty in the replay, and a
      texture it reads (#15880, 1280x720) all zero that nothing in the frame
      writes. The recorder left out lists of the compute and copy queues (the
      title's async work; wrec-11 had 2 such lists, "not recorded").
      Recording them as submissions of their own (replayed on the drawing
      queue) gave `wrec-12` (w12): PSNR 75.6 dB (3 loops: 71.6, 75.4, 75.6).
      Proven: the capture with the change replays at ~70+ dB. Not proven: that
      the lists were *the* cause (one capture each, other data: wrec-11 was
      not re-recorded with the old recorder, so there is no controlled pair),
      and the 3 loops differ in rounding only. Left: a copy-kind list on the
      drawing queue gets no implicit texture promotion (tested for a buffer
      copy only); lists of both kinds are replayed on one queue, so their
      real overlap is not.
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
- [ ] `UpdateTileMappings` on the queue is not recorded (6 to 19 calls in a
      world frame; 11 in wrec-12); not seen in the picture (wrec-12 at 75.6 dB).
- [ ] Lists live across frames here: without `VICTORY_RECORD_ALWAYS=1` no
      frame had all its lists recorded within 80 frames. Find which lists,
      or make ALWAYS the default if its cost stays small.
- [ ] The title-boundary recorder (branch `frame-record`) is lost: no ref or
      object left in this clone. It reran command translation too; rebuild
      it only if host-level replay cannot answer a question.
