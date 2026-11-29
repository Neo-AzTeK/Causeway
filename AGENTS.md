# Agents

The rules are in `CONTRIBUTING.md`; this file adds only what agents need.

## This machine

`victory.toml` has the title's folder, `victory.hardware.toml` this machine's
GPUs (both ignored by git). If either is missing, run `cargo xtask setup` and
ask the owner for the title's folder.

The console GDK's documentation is at
`E:\Causeway-tools\2026.10-GDKX-MarkdownDocsOnly` (`reference/` for API pages).
Grep it for an API's signature and behaviour before implementing or fixing it.
It is under NDA: never copy, quote or summarise it into the repository, commits
or PRs; say what an implementation follows in your own words.

## Owner rules

- `cargo xtask smoke` runs are pre-approved; `--accept-terms` is not.
- No subagents unless the owner asks.
- Fix the earliest missing or wrong step first, then speed. Judge a change by
  dumps and counts from a run of the stable scene, not by guesses from logs.
- Live state and todo only in `docs/problems.md`. A problem's notes only in
  `cargo xtask problem`: `resume <id>` before working on it, and again after
  compaction or a pause.
- Commit what is verified before a long step; say what is unverified.
- `target/**` reads are denied on purpose.

## Index

- [problems](docs/problems.md): todo, ranked problems
- [debugging](docs/debugging.md): debug variables, smoke runs
- [architecture](docs/architecture.md): cross-crate flow
- [hardware range](docs/hardware-range.md): `Caps`, fakes
- `crates/victory-{gpu,hle,shader}/CLAUDE.md`: read before working there
