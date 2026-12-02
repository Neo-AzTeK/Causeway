# Agents

The rules are in `CONTRIBUTING.md`; this file adds only what agents need.

## Owner rules

- `cargo xtask smoke` runs are pre-approved; `--accept-terms` is not.
- No subagents unless the owner asks.
- A question about one frame (which draw wrote a pixel, what a pass had
  bound, would a shader or state change fix it) starts with a frame replay
  or a saved scene (`docs/replay.md`). A title run only for what replay
  cannot show (command translation, timing, memory, merge gates), with its
  reason in `smoke --why`; `--gate` only for gates, crash proofs and
  measures.
- A brief for work on a frame names the library scene (`cargo xtask scenes`
  manifest name), the replay or `victory sim` commands that show the
  problem, and the number a fix must reach (a refcmp region's stops, a PSNR,
  a `sim` difference). A scene the library lacks is recorded first.
- Fix the earliest missing or wrong step first, then speed. Judge a change by
  dumps and counts from a run of the stable scene, not by guesses from logs.
- Live state and todo only in `docs/TODO/`, one file per problem or task.
- Commit what is verified before a long step; say what is unverified.
- `target/**` reads are denied on purpose.

## Context budget

- Pipe long command output through `tail -n 50`, `grep` or `head`; never
  dump a full log.
- `cargo xtask smoke`: redirect output to a log file in the session
  scratchpad, then grep or tail it.
- Read large files with `offset`/`limit`; `grep -n` first to find the lines.
- Don't re-read a file already read this session unless it changed.

## Index

- [todo](docs/TODO/README.md): ranked problems, one file each
- [debugging](docs/debugging.md): debug variables, smoke runs, `cargo xtask refcmp` (our picture against the reference per region)
- [gpu queue](docs/debugging.md#sharing-the-gpu-and-judging-a-run-compare): `cargo xtask queue` (status), `queue gate`; smoke and alone queue by priority
- [replay](docs/replay.md): record a frame, replay it, ask what drew a pixel; `replay --extract` + `victory sim`: one command alone, offline shader check
- [scenes](docs/replay.md#the-scene-library-cargo-xtask-scenes): `cargo xtask scenes`, every saved scene replayed and judged against floors
- [architecture](docs/architecture.md): cross-crate flow
- [gpus](docs/gpus.md): `Caps`, fakes, other GPUs
