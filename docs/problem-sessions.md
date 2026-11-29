# Problem sessions

How a problem from `docs/problems.md` is worked on until it is 100% fixed.
Problems are not owned or locked: any session may work on several at once, and
several sessions on one (owner, 2026-11-27). A session can be started on one
with:

    /problem-session <id>

## Life of a problem

| State | Meaning | Leaves it by |
|-------|---------|--------------|
| open | nobody has worked on it yet | `log` or any other working command |
| active | being worked on | `block`, `proven` |
| blocked | it waits for the owner | `unblock` with their answer |
| proven | fixed on its branch, with proof; waits for the owner's merge | `confirm`; `reopen` (back to active) |
| fixed | the proven commit is in `main` and "Done when" passed there | `reopen` |

All commands are `cargo xtask problem <command>` (`--help` lists them).

## Writing a problem down

`problem.md` has five sections, filled before any fix: **Symptom**, **Evidence**
(run folders, counted log lines, guesses marked), **Effect** on the picture or
stability (or "unknown"), **Scope** (every sub-cause and case in, and what is
out) and **Done when**.

"Done when" is measurable: which build, run or command, flags, scene, length and
adapter, what number or picture must come out, and which test. It stays the last
section, and `problem.md` has no other `## ` heading. The session quotes "Scope"
and "Done when" to the owner in its next report; only the owner changes them
afterwards (log their words).

None of these is "fixed": diagnostics, logging, a workaround, a skip or limit
switch, a refusal made cleaner, or some of the cases. A problem with several
sub-causes stays open until every one is closed; new ones found on the way are
added to the list in `notes.md`. If one turns out to belong to another problem,
or the test cannot be met, the session blocks and asks. Only the owner lets a
problem go unfixed (log their words).

## Until fixed

- No cap on game runs, reads or hours, and no early end because the context is
  long: compaction keeps the session going. Work on a problem ends only as
  proven, blocked (waiting for the owner), or dropped on the owner's word.
- Every run still needs a question it answers. Write the question in `notes.md`
  before launching. Three results in a row that change no hypothesis mean the
  method is wrong: write why, and change it (more instrumentation, an offline
  reproduction, the testbed, a bisect). Still no way forward: block.
- Blocked: `block --question "..."`, ask the owner, end the turn. One question,
  with what was tried. Do not carry on with a smaller goal.
- A different error met on the way is not this problem's: note it, tell the
  owner at the next report, do not chase it. If it prevents the work, block.
- The session debugs itself; no subagents unless the owner asks.
- GPU tests, smoke runs and the title check: `docs/debugging.md`, "Sharing the
  GPU". `smoke --problem <id>` writes the run folder into the problem's log;
  put each run in a new folder outside the repository, named for the problem,
  and keep those the proof cites.

## Notes

The registry is `%USERPROFILE%\.causeway\problems\<id>\` (override:
`CAUSEWAY_PROBLEMS_DIR`), shared by every worktree, outside the repository and
not backed up. Notes name runs, hashes and addresses of the title, so nothing in
it is ever copied into the repository, a commit message or a PR.

| File | Holds | Written |
|------|-------|---------|
| `problem.md` | the definition | at the start |
| `notes.md` | now, next step, sub-causes, hypotheses, ruled out with evidence, commits, runs, questions | after each step and run |
| `log.md` | dated history, append only; each line names its session | by the commands and `log` |
| `proof.md` | the proof | before `proven` |
| `state.txt` | state, branch, proven commit | by the commands only |

`notes.md` is the state now, at most 150 lines: move old detail out with `log`
or into other files of the folder (long findings, dumps of counts). "Next step"
is exact enough to run without this conversation: the command, the file and
symbol, what result means what. Update the notes **before** a long run or build,
not only after. The test: a fresh session given only this folder, the branch and
the repository can go on without redoing a ruled-out step.

These are a lab book written as the work goes, not handoff files: compaction is
how a session continues, and the notes are what it reads back to check its
summary, and what survives if the session dies. After a compaction, a restart or
a long wait: `problem resume <id>` first, then read the files it names, before
acting on memory. Where they disagree with the summary, check the evidence.

Before working on a problem, `resume` it and read the log: if another session
logged recently, build on its branch, or tell the owner. Whoever merges second
first merges `main` into its branch and redoes the check chain and the proof run.

A damaged `state.txt` stops every command on that problem until it is mended:
what it held is not guessed.

## Proof

`proven` refuses until `proof.md` is filled, the definition is whole, every
sub-cause is a ticked `- [x]` line (details indented under it), the tree is
clean and the branch is not `main` and changes something `main` lacks. So prove
before the merge. It cannot judge what the text says. The session writes:

- **Before and after**, same flags and adapter, from quiet runs, on the commit
  before and the commit with the fix. Same scene: say how it is known (same
  moment, comparable draw counts, frames side by side). If not, say so and what
  it leaves unproven. Timings need at least two runs each side, with the spread.
  A stability fix needs a stated number of runs of a stated length, chosen from
  how often the failure showed before.
- **A failing test** without the fix, for a bug. Say that you saw it fail.
- **The full check chain** of `CONTRIBUTING.md`, after the last change.
- **A review of your own final diff**: each changed function read whole with its
  callers and tests; every finding fixed or answered.
- **Portability**: `Caps` queried, the path without the capability tested,
  adapters verified and not verified (`docs/gpu-review-checklist.md`,
  `docs/adapters.md`).
- The "Done when" result line by line, with all workarounds for this problem
  off: no skip, limit or survive switch that hides it. (`smoke` sets
  `VICTORY_SURVIVE_REMOVAL=1` itself: read the removal line, not the exit.)

Then the session reports to the owner and asks for the merge. It never merges or
pushes without their explicit yes.

**After the merge**, "Done when" is run on `main` (`/problem-session confirm
<id>`, or the owner) and recorded with `confirm --evidence "..."`, which checks
that the proven commit is in `main`. If the test fails on `main` or the owner
rejects the proof, `reopen --evidence "..."`: the problem goes back to active.

**Regression.** Anyone who sees a fixed problem's symptom again `reopen`s it with
the run that shows it, and tells the owner. "Done when" stands, the old proof is
kept aside, and work starts again. Whoever reads a run's digest compares it with
the fixed problems of `problem list`.

## What code enforces and what only these rules do

| Enforced by `xtask` | Written rule only |
|---|---|
| nothing about who works on what (no locks) | that a session reads a problem's log before working on it, stays until fixed, and asks when blocked |
| `proven` needs a whole definition, filled proof, ticked sub-causes, a clean branch that changes something | that the test is a good one, the proof true, the runs quiet, the review done |
| `confirm` needs the proven commit in `main` | that "Done when" was really run on `main` |
| notes sections present, at most 150 lines | that notes are updated after each step |

GPU locks and run sampling: `docs/debugging.md`, "Sharing the GPU".
