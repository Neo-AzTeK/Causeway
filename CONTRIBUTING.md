# Contributing to Causeway

Causeway runs an Xbox Series title's x86-64 code natively on Windows (Rust,
D3D12). Crates, binary and variables keep the name `victory` from the project
it was forked from.

## Rule #1: no game data

Nothing from the game, or derived from it, enters the repo: no files, dumps,
disassembly, screenshots or snapshots. No new exception without the owner's
decision. `cargo xtask policy` enforces it (`docs/assets.md`).

Allowed by the owner's decision (2026-12-08): title-specific optimizations
of one build of the executable, that is, load-time patches (where, what bytes
are expected there, what we put in their place) and our own replacements of
title functions, written or recompiled by us. Each is checked against the
build it was made for and stays off on any other (`docs/assets.md`).

The console GDK's documentation is under NDA: never copy, quote or summarise
it into the repository, commits or PRs; describe what code follows in your own
words.

## Setup

Once per clone, `cargo xtask setup --game-dir <folder>`: it installs the
pre-commit hook, makes `gh` target this repository, and writes the ignored
`victory.toml` (the title's folder) and `victory.hardware.toml` (this machine's
GPUs; run it again after a hardware or driver change).

## Flow

- One task per short branch off `main`; small diff, no drive-by refactors or
  formatting.
- Merge into `main` only on the owner's explicit yes, push only with their OK.
  Never force-push or rewrite `main`. PRs only when the owner asks.
- A bug fix has a test that fails without it; a performance claim has before
  and after numbers. Tests never need game files.
- Mark a deliberate simplification `// shortcut:` with its limit. A change that
  contradicts a comment updates the comment in the same diff. Keep
  `// SAFETY:` on `unsafe` blocks.
- A new dependency needs a measured gain or a correctness reason, and a
  GPL-3.0-compatible licence.
- From a related project (`Marvisak/VIctory` and its forks): one commit at a
  time with `cherry-pick -x`, its message and comments rewritten first, since
  they can name the title's shaders (rule #1). Never merge such a history.
- Before asking to merge, review your own diff: each changed function read
  whole, with its callers and tests. Report what was not verified and which
  GPU adapter ran.

## Checks

While iterating, only the crate you changed:

    cargo clippy -q -p <crate> --all-targets --locked -- -D warnings
    cargo xtask alone -- cargo test -q -p <crate> --locked <filter>

Before merging, the full chain (there is no CI):

    cargo clippy -q --workspace --all-targets --locked -- -D warnings
    cargo clippy -q --workspace --all-targets --all-features --locked -- -D warnings
    cargo xtask alone -- cargo test -q --workspace --locked
    cargo xtask policy

`cargo xtask alone` waits until no title or GPU test runs: several crates'
tests use the real GPU.

## Hardware range

A fix must hold on other GPUs, vendors and drivers, not only the dev GPU. Ask
`Caps`, keep a clean refusal where a device lacks a feature, and test both
paths (`caps::reference` gives fake caps). How: `docs/gpus.md`.

## Running the title

`cargo xtask smoke` (`docs/debugging.md`); it can reset the display driver.
`--accept-terms` needs the owner's OK for that launch. A plain build or test
during a run spoils its timings: before one, this must print nothing:

```powershell
Get-CimInstance Win32_Process -Filter "Name='victory.exe'" | Where-Object CommandLine -notmatch '^("[^"]*"|[^"\s]\S*)\s+(translate|census)(\s|$)'
```
