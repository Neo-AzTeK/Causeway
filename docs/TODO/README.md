# Todo

Goal: **one correct frame**.

One file per ranked problem (`<problem id>.md`, with its `rank:` and `status:`),
and one per task that is not a ranked problem. Separate files so that two
branches editing different problems do not conflict.

**Update it when a task ends:** edit the problem's file (drop what is done, add
what was found), or add a file. One to three lines per item: what to do and why.
Figures, run folders and shader hashes stay on the developer's machine (rule
#1); the frame cost table in the root `README.md` is the one place for figures.
A problem whose every item is done and proven moves to `fixed/`, with its
`status:` saying so; the ranking grep below does not reach it.

## Ranking

By effect on the picture, then stability, then speed. A rank changes only when
the owner re-ranks, or a diff adds, splits or closes a problem; keep ranks
unique, numbered from 1. Speed problems wait until one world frame is correct,
unless they keep runs from reaching the world. **No rank below 1 is proven:**
the order is a guess from dropped-work counts, which do not measure what the
picture loses.

List the problems in rank order:

```sh
grep -H '^rank:' docs/TODO/*.md | sort -t' ' -k2 -n
```
