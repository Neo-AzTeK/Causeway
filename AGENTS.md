# Agents

The rules are in `CONTRIBUTING.md`; this file adds only what agents need.

## Owner rules

- `cargo xtask smoke` runs are pre-approved; `--accept-terms` is not.
- No subagents unless the owner asks.
- Fix the earliest missing or wrong step first, then speed. Judge a change by
  dumps and counts from a run of the stable scene, not by guesses from logs.
- Live state and todo only in `docs/problems.md`.
- Commit what is verified before a long step; say what is unverified.
- `target/**` reads are denied on purpose.

## Index

- [problems](docs/problems.md): todo, ranked problems
- [debugging](docs/debugging.md): debug variables, smoke runs
- [architecture](docs/architecture.md): cross-crate flow
- [hardware range](docs/hardware-range.md): `Caps`, fakes
- `crates/victory-{gpu,hle,shader}/CLAUDE.md`: read before working there
