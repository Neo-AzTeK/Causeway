# Agents

The rules are in `CONTRIBUTING.md`; this file adds only what agents need.

## Owner rules

- `cargo xtask smoke` runs are pre-approved; `--accept-terms` is not.
- The owner's quota is limited: hand easy work to subagents on a small model
  (`model: haiku`, or `sonnet` for a precise but bounded task) whenever it
  can be described in a few lines: searching the code or logs, summarizing
  a file, a run's log or a doc, a precise mechanical edit. Ask for a short
  report (what, `file:line`, a few quoted lines), not file dumps. Keep for
  yourself the design, the judging of runs and anything that needs this
  session's context; check a subagent's claim before building on it.
- Where a popular, well-supported library would make an implementation
  cleaner than writing it here (a parser, a container, a sync primitive, a
  format, a Vulkan helper), propose it to the owner with its name, what it
  replaces and its cost (dependency, build on `x86_64-pc-windows-msvc` under
  `cargo xwin`, licence) before writing the code by hand. Adding it is the
  owner's call; `CONTRIBUTING.md`'s dependency rule (a measured gain or a
  correctness reason, a GPL-3.0-compatible licence) still applies, and
  "less hand-written code to keep correct" counts as a correctness reason.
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
- [debugging](docs/debugging.md): debug variables, smoke runs
- [architecture](docs/architecture.md): cross-crate flow
- [gpus](docs/gpus.md): `Caps`, fakes, other GPUs
