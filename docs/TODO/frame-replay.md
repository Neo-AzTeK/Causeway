# Frame replay

Not a ranked problem. Tool: `docs/replay.md` (`VICTORY_RECORD`,
`victory replay`), ported from foxhound; it records the host D3D12 work, so
it replays our translation as it was and tests shader changes, not command
translation.

- [ ] Record the stable world scene on this laptop (`VICTORY_RECORD_AT=w<n>`)
      and check a replay's picture matches the presented one; the module's
      tests pass under Wine, a title capture is not seen yet.
- [ ] The title-boundary recorder (branch `frame-record`) is lost: no ref or
      object left in this clone. It reran command translation too; rebuild
      it only if host-level replay cannot answer a question.
