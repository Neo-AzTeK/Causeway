# translate-hang

rank: 24  
status: open

**Effect:** two compute programs of the shader pack never finish
translating: their worker stays in `emit::lower::lower` (the retry loop,
`Lower::run`) for over ten minutes. In a run their pipeline worker would be
held for good; `victory translate --pipelines` stops at 84% on them.

**How sure:** seen in three offline passes (`VICTORY_TRANSLATE_TRACE=1` names
them: a start with no end), with backtraces of the stuck thread. Not yet
seen in a title run. Rank is a placeholder until the owner ranks it.

## Next

- [ ] Count the `Stop::Retry` rounds and time per round on one of them: a
      phi that keeps coming back, or rounds that each redo the whole
      program (quadratic).
- [x] Bound it: `lower_with` refuses a program after 256 lowerings ("joins
      that need too many lowerings"; test
      `a_program_past_the_round_limit_is_refused`). The 256 is not measured:
      not yet checked that it ends the two programs' passes (if one round is
      itself what takes minutes, it does not), nor that no program that
      translated before is now refused (census not run).
- [ ] Overflows in the same passes are on threads Rust did not create
      (`'<unknown>'`, driver or vkd3d-proton), the workers going on: see
      `series-s-picture` for the title's own.
