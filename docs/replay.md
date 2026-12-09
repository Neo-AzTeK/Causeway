# Recording a frame and running it again

A diagnostics build can write down one frame's D3D12 work (what the host
layer sends to the card, and the memory it reads) and run it again without
the title, to see where the card's time goes and to try changes in seconds.
Code: `crates/victory-gpu/src/replay`.

## Recording

Off unless `VICTORY_RECORD` is set. Build with
`cargo build --locked --profile diag -p victory --features diagnostics`.

| variable | meaning |
|---|---|
| `VICTORY_RECORD=<folder>` | on; the capture goes to `<folder>\capture-<n>` (outside the repository) |
| `VICTORY_RECORD_AT=<seconds>`, `f<frame>` or `w<n>` | when: seconds after the device was made, a number of presents, or `n` frames after the world's first (the first with 500 draws, as `VICTORY_CAPTURE_WORLD` counts): the same scene whatever the menus and loading took. Unset: only the trigger file |
| `VICTORY_RECORD_WHEN=<condition>[,<condition>]` | when: the first time a condition holds ([below](#record-when-a-condition-holds)); with `VICTORY_RECORD_AT` too, whichever comes first |
| `VICTORY_RECORD_DISK=any` | no disk check: by default a capture whose contents would leave less than 2 GiB free on its disk fails (`failed.txt`) before writing them |
| file `<folder>\go` | when it appears, the capture starts (always watched) |
| `VICTORY_RECORD_FRAMES=<n>` | frames to capture (1) |
| `VICTORY_RECORD_LEAVE_OUT=<item>[,<item>]` | contents of these resources are left out of the capture (`notes.txt` says so): an item is a resource's number or its description (`d<dimension>:<w>x<h>x<depth>:f<format>:m<levels>`, the same in every run). Before each copy list of the card's memory the recorder writes `contents-progress.txt` (that list's resources): when a copy hangs the card, it names what to leave out |
| `VICTORY_RECORD_ALWAYS=0` | record lists only once a capture is near; by default they are recorded from the start (since 2026-12-03: lists here live across frames, and recorded late no frame had all its lists within 80 frames) |

At the time given, lists are recorded for a few frames, until a frame's lists
were all recorded; the next frame is captured: everything sent to the drawing
queue between two presents (the first may be the swap chain's own work for
the frame before). One capture per process. At the frame's first submission
the card is drained and its memory copied out, in copy lists of at most
32 MB, each made resident for its copy (the host keeps textures no draw has
reached not resident, and a copy reading one hangs the card); before each
later one what the CPU changed is written, and after each, once its work has
run (waited for past the system's GPU timeout, at least 5 s), what the card
wrote to memory the CPU sees (`card.bin`). A file named `go` in the
`VICTORY_RECORD` folder starts the recording at once: a script that watches
the saved frames can pick a shot by its picture (the window shot:
`E:/Causeway-tools/window-watch/watch_go.py`). The title stands
still meanwhile. `frame recorder: the frame is captured` in the log and `frame.bin`
in the folder mean it is done; `failed.txt` that it failed.

**Read `notes.txt`**: everything that could not be recorded is listed there
(and in every replay's report). Only the line with the totals, waits of the
drawing queue are expected; lists of other queues are listed there as
recorded submissions of their own.

Measured on a made-up frame of a title's size (12,000 resources, 1.5 million
views, 30 submissions, 40,000 calls): a frame takes 3-10 ms more with the
recorder on, the capture stands still for 5.4 s and is 9 GB (8 GB of the card's
memory at 2.3 GB/s, 1 GB the CPU wrote). The recorder holds a copy of the
memory both sides see that the frame reads, and 1 GB or more of read-back
buffers, until it is done.

In a real frame of the title the capture can be much slower (foxhound #18:
1.27 GB written in 30 s on an RTX 5060 Ti with `VICTORY_RELAY=2`). The
title's threads stand still meanwhile, and the recorder's work is held time
for the title's watchdog (`pause`), so the title waits for it. To bound a
run's wait on a slow disk, `VICTORY_RECORD_LIMIT_S=<seconds>` gives the
capture of the card's memory up after that long (unset or 0: no limit):
`failed.txt` says how far it got, the recorder stops, and the title goes
on.

## Record when a condition holds

A bug that shows later, in another frame each run, or only with a warm
cache, is not found by a frame number (`w12` is a different scene every run).
`VICTORY_RECORD_WHEN` records the frame where the bug shows instead: the
first time a condition holds, lists are recorded as `VICTORY_RECORD_AT` does,
and the next whole frame is captured. A condition is judged where the host
already knows the number, so the title runs as it does without the
recorder until then. One run gives the capture; what drew the bad pixel or
wrote the bad word is then answered offline (`--writers`, `--readers`,
`victory sim`).

| condition | holds when |
|---|---|
| `slow-submission>=<ms>` | a host submission took that long (the wait for the GPU, the number of `slow host submission` in the log) |
| `slow-dispatch:<program hash>>=<ms>` | a command of that program took that long on the GPU: needs `VICTORY_GPU_TIMING=1` (the hash as in the `GPU by program` lines) |
| `root-word:<program hash>:<where>:<dword>>=<value>` | dword `<dword>` of the buffer a dispatch of that program reads is at least `<value>` (decimal or `0x`), read from the buffer's host copy once the list ran. `<where>`: a number `n`: the address in root constants `n` and `n+1` (all the dispatch's constants roots as one run of words); or `v<n>`: the `n`th root view. Which one a program is handed its buffer by is read off one of its dispatches (`--extract` notes: the `Constants` and `RootView` lines); constants hold other numbers in other dispatches of a program, so an address that is not dword-aligned is skipped |
| `refused>=<n>` | `n` different pipelines were refused in one frame (a draw of each dropped; the `dropped by cause: refused` line) |
| `flat-picture` | the presented picture showed no spread for 3 frames: of the 16 pixels the host reads of every frame (4x4 grid), black ones are letterbox bars when four or more others are lit; then the lit ones are all equal, or if not, all 16 are |

Several conditions: the first to hold counts, once. `notes.txt` starts with
`recorded because ... held at frame <n> (value ...)` and the log says it when
it holds (`frame recorder: ... lists are recorded from now on`). A condition
that does not parse stops the title at once. The capture is of a frame
*after* the one the condition saw: use a condition whose cause lasts (the
same garbage word every frame, a slow program that repeats). A bug that is
gone in the next frame is not caught: lists are recorded from the start, so
those made before the condition held are in the capture, but the captured
frame is a later one all the same.

Example, the copy program of `docs/TODO/memory-misses.md` reading a garbage
size (its source is the address in root constants 16 and 17, the size word is
dword 1 of it; healthy sizes are far below `0x100000`):

    --env VICTORY_RECORD=C:/Users/theod/causeway-captures/<name> --env VICTORY_RECORD_WHEN=root-word:c42a31951201f9a0:16:1>=0x100000

Limits found on the title (`rec-when-1`, `rec-when-2`, 2026-12-02): the
conditions fire and the capture follows (notes first line, frame 1369 to 1442
in the two runs), but the captured frame is two to three frames after the one
that held, so a cause that is gone by then is not in it, and a static
`--writers` / `--readers` query does not follow an address in root constants
(a copy program's source reads as "never read by the frame"): name the buffer
by its address window (`"title memory 0x965000000":<from>..<to>`) and ask
what writes it, or `--extract` the dispatch.

then `victory replay <capture> --writers <that buffer>` names the pass that
wrote it. The code is `replay/when.rs`; diagnostics builds only, like the rest
of the recorder. Test: `tests/replay_when_submission.rs`,
`tests/replay_when_word.rs` (one recorder a process, so one file each).

## Save a scene once, replay it many times

On the Linux laptop (Wine; `.exe` files run through binfmt), with the
diagnostics build `target/x86_64-pc-windows-msvc/diag/victory.exe`
(`docs/debugging.md`, smoke runs):

    # once: a smoke run that records the frame 300 frames into the world
    WINEPREFIX=$PWD/wineprefix systemd-run --user --scope -p MemoryMax=9G -p MemorySwapMax=3G -- \
      cargo xtask smoke --exe <title exe> --out ~/Causeway-runs/<name> --why "record the scene" \
        --exe-victory target/x86_64-pc-windows-msvc/diag/victory.exe --data-from <data folder outside the repository> \
        --env VICTORY_RECORD=$HOME/Causeway-runs/<name>-capture --env VICTORY_RECORD_AT=w300
    # then, as often as wanted, without the title (seconds):
    WINEPREFIX=$PWD/wineprefix cargo xtask alone -- \
      target/x86_64-pc-windows-msvc/diag/victory.exe replay ~/Causeway-runs/<name>-capture [switches below]

Runs and captures stay outside the repository (`smoke` refuses one inside). Check `df -h ~` first: a capture holds the card
memory the frame reads (gigabytes). On Windows, the same without
`WINEPREFIX` and `systemd-run`.

Without `WINEPREFIX` the run uses Wine's own d3d12 (upstream vkd3d, no
feature level 12_0): every run then fails with "no host D3D12 device ...
0x80070057".

A saved scene on the laptop: `~/Causeway-runs/rec-6-capture`, frame 900 (the
intro's loading art, before the world; recorded with `VICTORY_RECORD_AT=f900
VICTORY_RECORD_ALWAYS=1`): 242 MB, loads in 2.4 s, and its replay's picture
is the presented one byte for byte.

A saved world scene on the Windows machine (GTX 1070, 32 GB):
`C:\Users\theod\causeway-captures\wrec-10\capture-1`, frame w12 (presents
1386, an early world shot; 224 submissions, 288 lists, 14,936 resources,
1098 pipelines), 6 GB. The first load takes 212 s, most of it making
pipelines; they are then kept in `pipelines.cache` beside the capture, and
the next load takes 72 s (pipelines 61 s). The replay's picture differs from
the presented one by one level in 23,684 pixels (PSNR 73.5 dB, none over 8);
the loops of one replay differ from each other as much (71-73.5 dB): the
card's own run-to-run variation. A frame takes ~665 ms on the card in the
replay. A second recording of the same command (`wrec-11`, presents 1442,
5.7 GB) does not replay equal: PSNR 27.8 dB, the character right but the
stairs and railing behind it elsewhere and darker (from before the recorder
kept the card's writes apart: a later capture of a shot like it, wrec-15,
replays at 73.6 to 86.8 dB). Recorded and replayed with (Git Bash):

    # once, ~4 min; a world frame's capture takes ~1 min (wrec-27: 62.9 s)
    cargo xtask smoke --why "record a world frame" --exe <title exe> --out E:/Causeway-tools/runs/wrec-10 \
      --seconds 200 --console series-s --data-from <data folder> --quiet \
      --exe-victory target/diag/victory.exe --env VICTORY_CACHE_DIR=<warm cache> \
      --env VICTORY_RECORD=C:/Users/theod/causeway-captures/wrec-10 --env VICTORY_RECORD_AT=w12
    # then, as often as wanted:
    cargo xtask alone -- target/diag/victory.exe replay C:/Users/theod/causeway-captures/wrec-10/capture-1 --loops 3

Pipeline libraries: `pipelines.cache` keeps the capture's pipelines as
recorded; `pipelines-marked.cache` (same folder) the same with the read
marks' view in their root signatures (`--picked`, `--values`); a shader
folder given with `done` in it (`picked-shaders`) keeps the pipelines made
with its shaders in its own `pipelines.cache`. A library is written every
30 s while pipelines are made, so a load stopped early keeps what it made.
Loads from a library run in parallel (on every logical processor); the load
note `pipelines on <n> threads in <s> s: ...` says how many came from a
library, how many were made and the threads' time in each. On wrec-19 (1390
pipelines, 2026-12-04), from a warm `pipelines.cache`: pipelines 82.9 s
before (loads one at a time under one lock, six threads), 32.3 s after on
six threads (twelve not measured for it); the whole load 93.9 s, then
44.0 s. With the marking shaders the driver's own cache keeps
nothing: 1133 pipelines took 1127 s of compiling on six threads, two runs
alike, until they were kept in `picked-shaders/pipelines.cache` (24.6 s
from it). Not a fault of ours or a setting to find: the driver (GTX 1070,
2026-12-04) reports `D3D12_FEATURE_SHADER_CACHE` flags 0x73 — cached-PSO
blobs, pipeline libraries, a driver-managed cache, session delete — and
neither `AUTOMATIC_INPROC_CACHE` nor `AUTOMATIC_DISK_CACHE`, so by its
own report it keeps no automatic cache of D3D12 compiles at all: what one
process compiles, another makes again (the title's own pipelines in a
run are the same; `docs/TODO/replay-tools.md`).

Record to a fast disk (C: is NVMe there; on E:, a hard disk at 87 MB/s, the
card-memory part was given up after the 20 s limit of then); a capture
replays from either. The world there reaches only ~w74 within a 300 s run
(it slows to 7 s a frame from ~120 s in), so later shots cannot be recorded
yet. 2 of 5 world captures had the title end itself during the capture
until the recorder's work was held (4 of 4 whole since).

`VICTORY_REPLAY_WHERE=<res>,...` on a replay prints where those resources'
bytes lie in the capture and how each was made; `VICTORY_REPLAY_WHERE=all`
counts resources by how they were made (a texture counted as `BackBuffer`
that is no back buffer was made by a call the recorder does not hook, and
has no contents in the capture).

What a replay tests: the host D3D12 work our layer made for that frame, run
again. A change to shader translation is tried with `--retranslate` then
`--shaders`; a change to command translation, copies or memory needs a new
recording.

## Running it

**Fidelity only (owner rule).** Replay checks what a frame draws. It is not a
speed benchmark: its memory placement is its own, not the running title's
(a program writing title memory in place cost about 50 us a dispatch here
and 1.3-2.2 ms live), so its timings rank programs wrongly. Judge speed by
live runs only: `VICTORY_GPU_TIMING_SERIAL=1` for a ranking, interleaved
runs of both builds for a gain (`docs/debugging.md`).

    victory replay <folder> [--loops 5] [--timing detailed] [experiments]

`<folder>` is the one given as `VICTORY_RECORD` (its last capture) or a
capture. Each loop puts back what the one before changed and sends the frame
without waiting between submissions. Reported, from timestamps on the card:
the frame (first list's start to last list's end), each submission, copies
that stand for what the CPU wrote between submissions (not the title's cost),
and gaps. With `--timing detailed`, each command: sums by kind, the
commands by their own time in bands (many short ones or a few long), and the
costliest pipelines with the names the runtime logs and their DXIL hashes
(blake3), and `command-times.txt` in the capture: the last loop's commands
one per line (`<list>:<command>` as in `--listing`, µs, kind, pipeline), to
find which commands of a pipeline carry its sum. A command's time is from the
end of the one before to its own end:
draws overlap, so it is a share of the list, not a cost alone; the extra
timestamps cost a little too. The picture goes to `replay.png` and is compared
with the presented one. Against the real game: `cargo xtask refcmp
<folder>/replay.png --refs E:/Causeway-tools/reference` (checked 2026-12-02 on
wrec-12: it matched the window scene and printed the regions). The scene
library below does both in one command.

| switch | does |
|---|---|
| `--compare` | runs the frame unchanged and with the experiments turn by turn, and prints the difference |
| `--skip-clamps` | no argument clamps and no barriers of their scratch buffers; draws read arguments kept from a first run. For the clamp form that writes a scratch buffer (foxhound's): ours clamps the arguments in place, so on our captures it stops with that reason (before 2026-12-03 it took the mesh converter's commands for a scratch and lost the card on wrec-19) |
| `--skip-hash-passes` | no compare/rehash passes over card buffers |
| `--no-barriers` | no unordered-access barriers |
| `--merge-barriers` | joins barrier calls with no work between them |
| `--buffers vram` / `sysmem` | all buffers in the card's / the PC's memory |
| `--only-buffers <what>` | with `--buffers`: only the buffers all of these match: `name=<text>`, `min=<bytes>`, `max=<bytes>`, `seen=No`, `Cached` or `Combined`, `id=<a>..<b>`, `written` (the recorded card wrote it: a capture with `card.bin`), or `!` and one of them (repeatable); a heap only buffers are placed in moves with a chosen buffer placed in it (a title memory section the runtime opened in place, with the title's buffers over it) |
| `--listing 3..7` | only writes the frame's buffers and those lists' commands |
| `--one-submit` | one `ExecuteCommandLists`, with a full wait between the former ones |
| `--only 3..7` | runs these lists; of the others only barriers |
| `--no-merge` | copies of what the CPU wrote also overwrite the card's own results (below) |
| `--skip-shader <text>` | leaves out what runs pipelines with the text in their name or DXIL hash (repeatable) |
| `--skip-submission <n>,<n>` | the lists of these submissions run their barriers alone (`--listing` prints each list's submission and kind: 0 direct, 2 compute, 3 copy); asks what a queue's lists contributed |
| `--shaders <folder>` | takes shaders from the folder where it has them: `<hash>.dxil`, by the hash the runtime names the title's shader by (a pass of ours: its own DXIL hash); with `--compare --shaders-b <folder>` a second set, turn by turn with the first |
| `--pso`, `--root`, `--sampler` | change pipeline state, root signatures or sampler descriptors where the replay makes them (below) |
| `--diff-targets` | with `--compare`: each texture and buffer the frame writes, as a difference between the two runs (below) |
| `--retranslate <folder>` | only writes that folder: the capture's shaders translated by this build, with write and read marks as the runtime makes them and this host's other choices at their defaults |
| `--no-restore` | leaves what a loop changed, and makes no copies to restore from (of a capture that does not fit in the card's memory with them) |
| `--keep-outside` | our passes' dispatches (detiling, argument clamp, mesh records) that would reach outside their buffers ([`--missing`](#what-the-capture-lacks---missing)) run as recorded, not with no groups |
| `--all-resources` | also makes the committed textures nothing of the frame names (no command, no view in a descriptor heap, no present): by default a replay leaves them out (`missing::unnamed_textures`; wrec-19: 6977 textures, ~3.2 GB, which brought it from 8.1 GB of the card's memory to 6.6 GB, under the budget) |
| `--pace <ms>` | a wait after each submission sent: the card stands idle between them, as in a game that prepares the next one |
| `--present` | presents to a small window after each loop: frame capture tools (Nsight Graphics, PIX) cut frames at presents |
| `--breadcrumbs` | the system's breadcrumbs (`VICTORY_D3D12_DRED=light`) |
| `--debug-layer` | D3D12's debug layer; its errors in the report |

Use the median of several loops; the first is slower. An experiment that
leaves out waits or work can draw another picture and, with wild data, lose
the device: save work in other programs first. Do not run the title at the
same time.

## The scene library: `cargo xtask scenes`

One command replays every saved scene and judges it, so a fix reads as
"scene X, region Y went from a to b". The library is a **manifest outside the
repository** (captures are gigabytes, the references are the owner's);
`CAUSEWAY_SCENES` or `--manifest` names it. Paths in it are absolute or
relative to the manifest. `xtask/src/scenes.rs` holds the format:

    refs = "<reference folder with regions.toml>"     # default for every scene
    victory = "<diagnostics victory.exe>"
    [wrec-12]
    capture = "<capture folder>"
    presented = "<the title's picture>"               # for the reader; PSNR is the replay's own
    ref_scene = "window"                              # the scene of <refs>/regions.toml
    floor_psnr = 70.0                                 # PSNR against the presented picture, median loop
    [wrec-12.regions]                                 # allowed refcmp stops per region, [low, high]
    wall = [-6.0, -3.0]                               # `whole` is the whole frame
    [w95]
    status = "missing"                                # not recorded yet
    how = "how to record it"

    cargo xtask scenes [names...] [--shaders <retranslate folder>] [--loops 3] [--priority experiment]

Each recorded scene runs `victory replay` under `cargo xtask alone` (the GPU
queue, one at a time), its log and picture in `runs/<time>` beside the
manifest (`--out`). The table has load time, ms on the card, PSNR (the median
loop: loops of one replay differ by the card's own variation, and on wrec-19
one loop of three fell to 68.0 dB where the others were 73-74; `--check-restore`
finds every subresource restored, and `--compare --diff-targets` of the frame
against itself names what varies: buffers of the culling's atomics, a 640x360
target of unordered UAV writes from converted mesh draws' pixel shaders, and
two 2048x1824 targets of the culling chain's compute; 2026-12-03), the closest reference and
the whole-frame stops, and ok/FAIL; below it, per scene, the reference
picture, every region's stops and tint, and each floor missed. The command
exits non-zero when a scene misses a floor, a replay fails, or a region of a
floor has no number. `missing` scenes are listed with how to record them and do
not fail. `--shaders <folder>` is passed to every replay: one shader change
judged on all scenes. The region floors are regression floors set from a
measured run (they say what we have, not what the footage shows: the
reference is the goal, and the stops column shows the distance); tighten them
as fixes land.

The replay itself (`apps/victory`, another crate) does not call `refcmp`: this
command is the replay digest that does.

## What draws a pixel

    victory replay <folder> --pixel 1234,567 [--of 1280x720] [--lists 40..80]

runs the frame once with copies of the texel under the point after every
command that can change it, and names each command that did with its pipeline
(id, name, DXIL hashes) and the values before and after: draws with their
targets (where the viewport has the picture's shape), dispatches and draws with
the textures of the picture's shape shaders may write at that time, copies,
resolves and clears. `--of` is the size of the picture the point was read from
(a screenshot's). The commands are numbered `<list>:<command>` as in
`--listing`, `--slots` and `--looks`.

| switch | does |
|---|---|
| `--pixel <id>[.<sub>]:<x>,<y>` | a texel of one texture instead (repeatable, both kinds) |
| `--depth` | depth targets too: the whole target is copied after each draw |
| `--targets-only` | no textures of unordered access: fewer copies |
| `--split <list>:<command>` | the draws of that indirect call one by one, each named |
| `--primitives <list>:<command>[:<n>]` | that draw in pieces of n primitives (1 when not given), each named by its first primitive, at most 65536 pieces: list topologies, triangle strips (n even, so each piece keeps its winding; not an indexed strip with cuts), and the records of an indirect call (patched records, `<i>` of the record); a draw without indices is drawn by indices of ours (SV_VertexID does not count the start vertex), and an indirect one of several pieces is refused for that reason. Checked on wrec-19: the strip 115:13 by 2 gives pieces 30..31, 38..39 and 42..43 at 7792:400,300 |
| `--lists 40..80` | only these lists are looked into |

A texture that was changed by what is not looked into is reported as "changed
unseen". Copies of 3D textures' targets are of the slice drawn to.

A run takes at most 1,048,576 texels (512 MiB of readback). A run that
reaches that does not look into the commands after it. Its first line then
says `INCOMPLETE`, and its last line names the first command left out and the
`--lists` that looks on from there. A few points over the whole frame can
reach it.

## What writes it, what reads it

    victory replay <folder> --writers <res>[.<sub>][:<from>..<to>] [--before <list>:<command>]
    victory replay <folder> --readers <res> ...

lists every command of the frame that writes (reads) a buffer or a texture,
from the capture alone (no device; seconds, as `--flow`). `<res>` is a number
or text in the name (every resource that has it); `.<sub>` a subresource;
`:<from>..<to>` bytes of a buffer (decimal or `0x`). Repeatable, both together.

Each line is `<list>:<command> <what> pso <id> '<name>' DXIL <hashes>: <how it
reaches it> <bytes or subresources> <certainty>`, in the frame's order; the CPU's
writes between submissions are lines too (`before submission <n>`). The head
line says how the resource starts: all zero, recorded contents, or none. What
it knows, by certainty:

| tag | meaning |
|---|---|
| (none) | the command's own bytes: copies, clears, resolves, discards, query resolves, immediate writes, indirect arguments, the CPU's deltas |
| `[view's range only]` | what a draw or dispatch's root view, table range or target names: its **view's** range, not what the shader touched (a view with unordered access is also listed as a reader, "may be read as well") |
| `[only if the shader picks it]` | a view an unbounded table range holds, or a heap slot a root constant (a multiple of 32, as in `--flow`) may lead to within `--reach <n>` slots (16); `--bound-only` leaves these out |

Render and depth targets are written by a draw only if the pipeline's blend
write mask and depth/stencil write masks allow (and the view is not read-only);
index and vertex buffers, indirect arguments and counts are reads. "Nothing in
the frame writes it" is the answer when none does, with the views of it in the
heaps (a view no command reaches is never used). `--before <list>:<command>`
prints only the last one before that command, and the last that is not
`only if the shader picks it`.

    victory replay <folder> --writers <buffer>[:<from>..<to>] --measured [--lists a..b]

runs the frame once with a copy of the range before and after each command that
may write it (512 MB at most: narrow the range or the lists) and says which
changed bytes, how many and where (`changed 64 bytes in 0x0..=0xfc`), and bytes
that changed between commands (changed by something that is not on the list).
The tracked buffer state is a guess for buffers promoted from the common state;
under the debug layer a copy may name a state the recorded commands did not.

    victory replay <folder> --writers <res> --picked [--lists a..b]
    victory replay <folder> --extract <list>:<command> --picked

measures which heap slots each draw and dispatch took instead of guessing
from root constants: the capture's shaders are translated once more so that
every handle made from the resource heap marks its slot (`Options::
view_reads_all`: whatever chose it, tables, loops, each lane's own; kept in
`picked-shaders` beside the capture; a build change makes its own
`picked-shaders-<build>` folder instead of translating over one another
build made, which is left as it is: a replay reading it may be running),
every root signature gets the read-marks
bitmap's root view where it lacks one and the bitmap is bound there as each
is set (the title binds it only for draws whose own shaders mark), and the
frame is run once with the bitmap's read bits cleared before each command and
copied out after (2 GB of copies at most: give `--lists`). Those slots replace
the `[only if the shader picks it]` lines (`[picked, measured]`). With
`--extract` that run is one of its own; the extract is then taken from a run
with the recorded shaders. wrec-12's lighting dispatch 187:39: 16 slots, 26 MB
kept against 490 MB with `--reach 4096`, `sim` 62.8 dB against 60.5 (the rest
is the replay's own spread from run to run). Reads of title memory by address
are not marked. Needs a capture whose bitmap exists (read marks on, the
default).

What a run measures is kept in `picked.txt` in the capture's folder (the
lists measured, then one line per command, `<list>:<command>` and its slots)
and later `--picked` questions of those lists are answered from it, with no
device: `--readers`/`--writers` in under a second, `--extract` with its one
run. Runs over other lists add to it, so a frame over 2 GB of copies is
measured in parts (`--lists 0..100`, then `--lists 101..300` on wrec-19) and
a question of the whole frame is then answered from the file. Its key is the
capture's `.bin` files (name, length, time of change), the `done` of the
marking shaders' folder (the build that made them and when) and the replay's
source (`src/replay`, hashed at build time): a file under
another key is measured again. A run with an experiment (`--pso`, `--root`,
`--skip-*`, `--until`, ...) neither reads nor keeps it. `--measure-again`
measures anyway and keeps the new result. The answers from the file are the
measured run's, line for line: `--readers`/`--writers` of #2913, #7813 and
#2915 on wrec-19, lists 0..100 (24 lines) and 101..300 (60 lines, 45 of
them `[picked, measured]`), 2026-12-04.

Times on wrec-19 (GTX 1070, 2026-12-04):

| question | before | after |
|---|---|---|
| `--readers`/`--writers` `--picked`, measured (lists 0..100 or 101..300) | over 300 s (pipelines compiled each run: 1213 with the marking shaders) | 80-90 s (pipelines 25 s from the libraries) |
| the same again, or the whole frame once both parts are kept | the same | 0.3 s, no device |
| `--extract 207:583 --picked` | two runs (a measuring one, then the extract's) | 56 s (one run; the slots from the file) |

## What the capture lacks: `--missing`

    victory replay <folder> --missing [--missing-lines 200]

From the capture alone (no device; ~2 s on wrec-19, 38,000 resources), two
answers that took hours of replays by hand:

- **Reads of memory the capture does not hold**: every read whose bytes had
  no contents at the frame's start, no CPU write before its submission and
  no earlier write by a command of the frame. First by resource (reads,
  first reader, the bytes not held, how the resource starts), then each read
  in the frame's order as `--readers` prints it. Draws and dispatches read
  what their arguments and tables name (`[view's range only]`): a root view
  reaches to its buffer's end, so such a read is counted near (missing
  bytes within a page of the view's address, listed first) or further on
  (most likely an over-estimate, listed after with how far past the
  address); the exact ones (copies, index, vertex and indirect buffers)
  are counted apart in the head line. A write through a heap slot a root
  constant may lead to (`--reach` 16) counts as holding what it may write.
  Our own passes are read as their shaders do: the clamp's budget and the
  converter's lost-groups word are the host's, not title memory
  (`Pass::host_words`), detiling's output is only stored to
  (`Pass::written_only`), and the clamp reaches as far as its constants say
  (`indirect::args_reach`). Every line wrec-11, 14 and 27 had before that
  was one of these; seven captures (wrec-10 to 31) now have none. A buffer the CPU writes counts as held whole from
  its first write (the recorder's first look keeps only pages that are not
  zero). Missing memory caused wrec-11, wrec-14 and c42a.
- **CPU writes `card.bin` took for the card's**: writes the look after a
  submission found that the card cannot have made: in memory it cannot
  write (an upload heap), after a submission none of whose commands
  writes (barriers alone), or in a 4 KiB page of a resource no command of
  the submission may write (by heap memory, as `--check-card` judges it;
  work that writes by title address or through views its data picks may
  write anything). They are the CPU's, made from other threads while the
  submission ran (the host's own tables, the title's memory). The replay,
  `--missing` and `--check-card` put them in as the CPU's, before that
  submission (wrec-19: `0x25000` bytes of the view-slot remap table and the
  view marks, in submission 5; wrec-22: 55 MB over 199 title memory
  sections after submission 1, two UAV barriers; wrec-27: 45K words in
  submissions 9 and 14, which run work, 5.2 MB in all). The recorder no
  longer looks after a submission that runs no shader, beyond its copies,
  clears and resolves: what the CPU writes then comes with the next look,
  to the word.
- **Our detiling dispatches** (`crate::detile`): the shader checks nothing
  and reads where its tables say, so a bad table word hangs the card. Each
  dispatch is checked against the bytes the capture gives its tables at its
  submission (`detile::outside`: tables inside the input, the largest row
  plus column word inside it, writes inside the output). `OUTSIDE` lines
  reach past a buffer: **a replay runs those with no groups** and says so in
  its notes (`--keep-outside`: as recorded). `unchecked` lines have table
  words the capture lacks (a word the CPU never changed from the recorder's
  first look is not in the deltas): run as recorded. The pipeline is known
  by its name (`detile::NAME`), or in a capture made before it was named by
  its code (the shader compiled again: the same compiler gives the same
  bytes).
- **Our other passes that read by their constants**: the argument clamp
  (`indirect::outside`: its records times their stride inside the
  arguments' view, its budget word) and the mesh record converter
  (`mesh::outside`: the records, the count word, the commands it writes and
  the lost-groups word inside their views). Their dispatches are listed and
  run with no groups the same way when they would reach outside. wrec-19,
  wrec-27 and wrec-31 (2026-12-03): 4652, 1295 and 1547 clamps and 3376, 502
  and 603 conversions, none outside.

Found with it on wrec-19 (2026-12-03): the hang at `3:63` is the replay's
order of CPU writes, not the capture. With the writes of the pooled upload
pages as they stand at the end of the frame (the order before `99233c16`),
`3:63` reads its row word 25 = `0xffffffff` and reaches `0x1fffffa0e` in a
buffer of `0x80000`, and 6 more detiling dispatches of submission 3 run
past their input; with each write at its own submission, none do, and the
replay on the card plays. Its picture was then still wrong (walls missing,
6.5 dB) for another reason, our mesh converter's address constants (see
Limits); with both fixed it replays at 73.6 dB.

## Experiments with state

State the experiments change is read where the replay makes the object, so a
sampler fix or a depth fix is tried in one replay: `<selector>:<field>=<value>[,...]`
(the selector is what lies before the last `:` before the first `=`).

| switch | selector | fields |
|---|---|---|
| `--pso` | `*`, a pipeline's number, or text in its name or DXIL hash | `depth.enable`, `depth.write` (`zero`, `all`), `depth.func` (`never`, `less`, ..., `always`), `stencil.enable`, `stencil.read_mask`, `stencil.write_mask`, `stencil.[front.\|back.]{fail,depth_fail,pass,func}`, `blend[N].{enable,src,dst,op,src_alpha,dst_alpha,op_alpha,logic,logic_op,write_mask}` (no `[N]`: all targets; another target than 0 turns independent blend on), `blend.independent`, `blend.alpha_to_coverage`, `raster.{fill,cull,front_ccw,depth_bias,depth_bias_f,depth_bias_clamp,slope_bias,depth_clip,multisample,line_aa,forced_samples,conservative}`, `sample_mask`, `dsv_format` |
| `--root` | `*`, a root signature's number, or text as for `--pso` (the root signatures of those pipelines) | `flags` (`flags+`, `flags-`: names such as `sampler_heap_directly_indexed` joined by `\|`, or a number), `sampler[N].<field>` (no `[N]`: all static samplers) |
| `--sampler` | `*`, a slot of the sampler heap, or `a..b` | `filter` (`point`, `linear`, `anisotropic`, `comparison_*`, or a number), `address`, `address_u`/`v`/`w` (`wrap`, `mirror`, `clamp`, `border`, `mirror_once`), `bias`, `aniso`, `compare`, `border` (`transparent`, `black`, `white`), `min_lod`, `max_lod` |

A `--pso` selector may end in `@<list>:<from>[..<to>]`: then only the draws
and dispatches of that list in that range (their recorded numbers,
`--listing`) bind an edited copy of the pipelines it names, made beside them,
and the next command binds the pipeline as recorded again; every other draw
keeps it (the notes count the draws). On wrec-19 (2026-12-03)
`8338@277:48:blend.write_mask=0` (one of two full-screen draws of that
pipeline) gave 57.1 dB, `8338:blend.write_mask=0` (both) 66.4 dB, and
`8338@277:39:...` (a draw of another pipeline: none edited) 73.5 dB, the
unchanged picture.

Numbers are decimal or `0x`. A pipeline whose state a field is not in (another
form of the structure, or a compute pipeline) is skipped and counted; a
selector that edits nothing is an error. A pipeline that lacks the structure
gets D3D12's default first. The report's notes say how many pipelines, root
signatures or descriptors were edited and the first changes (`depth.func 0x2 ->
0x8 x9`). A root signature goes through the host's versioned serializer
(version 1.1) and the pipelines are made with it. The picture is compared with
the presented one as always (PSNR), so `--pso <name>:depth.func=always` that
changes it shows the change at once; with `--compare` the unchanged and edited
runs go turn by turn.

    victory replay <folder> --compare --diff-targets --top 20 [--pso ...] [--shaders A --shaders-b B]

after the last loop prints, per texture (first subresource) and buffer the frame
writes, what differs between the two runs: percentage of texels (bytes), mean
and greatest difference of the channels, and the mean value of each side, the
largest differences first. The first run's contents go to `diff-a` in the
capture (removed after); the second's are compared as they are read. **Two
builds on one recording**: each build's `victory replay <capture> --retranslate
<A>` (and `<B>`, one folder for each build), then, with either exe,
`replay <capture> --compare --shaders <A> --shaders-b <B> --diff-targets`:
both runs use this exe's host layer and each build's shaders. Command
translation differences need a new recording.

### Root arguments of one draw

    victory replay <folder> --arg <list>:<command>[..<command>]:c<param>[<offset>]=<value>,t<param>=<slot>,v<param>+=<n>

sets root constants (`c`; no `[<offset>]`: 0), the heap slot a descriptor
table starts at (`t`, in the heap it was bound from) or a root view (`v`:
`v<param>=<resource>[+<offset>]` binds another resource by its capture id,
`v<param>+=<n>` and `-=<n>` move the bound address by bytes) for the draws and
dispatches of that list in the range alone, by their recorded numbers
(`--listing`): each value goes in right before each such command and the
list's own value right after, so the rest of the list runs as recorded. A
field the list sets nowhere before the command is refused. The side
(graphics or compute) is the command's; an indirect call takes the side of
the list's one root signature. Repeatable; it counts as an experiment for
`--compare`. A root view edit was checked with `--extract` (2026-12-03):
the same command's outputs differ from the unedited extract's with the same
inputs. Checked on wrec-19
(2026-12-03): `182:8:c0[1]=720` (its own value) left the picture at 73.9 dB
against 74.0 unchanged (the loops' spread), `=360` (half the rows) brought it
to 68.3 dB.

## Runs that differ

Shaders that give out places with atomics (the title's culling) give other
ones in every run. The host layer brings such results to title memory and
sends 64 KiB pieces of it up again, so the recorded copies hold the recorded
run's results. Put over a replay's own, lists and what points into them are of
two runs, and things are drawn from other things' lists. So, in a capture
without `card.bin`, copies of what the CPU wrote leave alone words the card
has written in this run (`merge.rs`; the report counts them), and drop a
CPU's write to such a word; `--no-merge` runs the copies as recorded. A
capture with `card.bin` has the CPU's changes alone and needs no merge.

| switch | does |
|---|---|
| `--wait-all` / `--wait-lists` | a full wait after every command / each list sent alone and waited for: if pictures still differ, waits are not what is missing |
| `--diverge [runs]` | runs each list this often from the very same memory, finds the first commands that make different memory of it, and says what differs (same values in another order: places given out); contents go to `diverge` in the capture |
| `--diverge-picture [runs]` | from each list on, runs the rest this often from the same memory: where the pictures start to agree, what lies before decides. `--lists 76 --commands 0..900 --step 8` goes into one list |
| `--diverge 10 --lists 76 --draws <text>` | each draw of the pipelines named, alone, this often: how many outcomes, and what it reads |
| `--watch <id>:<offset>:<bytes>` | which lists (with `--lists`: commands) change those words |
| `--slots <list>:<command>` | the heap slots its constants name |
| `--check-written` | that everything the frame changes is put back |
| `--check-card` | (a capture with `card.bin`) runs the frame once and compares, after each submission, what its card wrote to memory the CPU sees with what the recorded run's card wrote: the first submission that differs is the earliest step that went another way. Of the words that differ it counts those moved (the replay wrote their recorded values elsewhere in the buffer: an append through an atomic counter puts entries where the threads' order says, which differs from run to run; `--diverge` tells such work), those the replay's card left as they were before the submission (writes it did not make), and those no command of the submission may write (by heap memory, so placed resources over the same bytes count; work that binds the written-pages marks may write anything: title memory by address, views its data picks): the CPU's, taken as the card's |
| `--check-restore` | hashes every subresource a loop may change (the card writes it, the CPU's copies do, or the replay keeps a copy of it) as loaded, runs the frame once, restores, and names those that differ, with how each is restored (a copy, the capture's files, not at all) and whether the capture holds its contents: where a later loop starts elsewhere than the first. wrec-27 (2026-12-03): 765 subresources of textures made during the frame and restored from the files (no room for copies) kept the first loop's writes, and loops 2 on were 61.5 dB where the first was 83.7; fixed, the loops now spread as the card's own variation does (80.5 to 84.6 dB over 5) |
| `--upcopies` | runs the frame twice: which words the copies of the CPU's sides of card buffers bring that the card holds another value of (those the card wrote alike in both runs are the ones to look at), and which pieces shaders wrote that were not declared as written. The live check is `VICTORY_UPCOPY_CHECK=1` (`host/upcheck.rs`) |
| `--flow <lists>` | what the dispatches (`--flow-draws`: draws too) have bound: pipeline, root arguments, heap slots their constants lead to; no device is made |
| `--images <folder>` | runs the frame once and saves the textures its shaders write (or `--texture <id>[.<sub>]`, repeatable) as pictures, with least, mean and greatest values; `--raw`: the values too; of a buffer named, its bytes |
| `--until <list>:<command>` | nothing but barriers after that command |
| `--dump <text>` | the DXIL of the pipelines named, in `shaders` |

The `--diverge` family runs the recorded copies without the merge.

## One command alone: `--extract` and `victory sim`

Whether a translated shader computes the right value does not need the 5 GB
capture: it needs the one command's inputs.

    victory replay <capture> --extract <list>:<command> --out <folder>
    victory sim <folder> [--shaders <retranslated folder>] [--warp]

`--extract` plays the capture twice with `--until` (just before the command:
the inputs; through it: what it wrote) and saves a capture of its own, with
one submission and one list. The list holds the last setting of each kind
before the command (pipeline, root signature, heaps, tables, constants, root
views, targets, viewport ...) and the command. Resources keep their numbers
(placed ones become committed). The folder is a normal capture (`frame.bin`,
`contents.bin`, `shaders.bin`, empty `deltas.bin`, `notes.txt`) plus `sim.bin`
(the command, the outputs) and `expected.bin` (the outputs after the command).
What goes in comes from the `--readers/--writers` walk looked at one command
(`analyse_at`): what is bound, what a root view or table names (bytes a view
names, not the whole buffer), and, for a bindless shader, the heap slots its
root constants lead to. `notes.txt` lists each input and each access, with
"only if the shader picks it" for the second kind.

| switch | does |
|---|---|
| `--extract <list>:<command>` | repeatable; one folder each under `--out` when more than one |
| `--out <folder>` | where it goes (not on C:) |
| `--reach <n>` | slots after a root constant that leads into a heap that count (default 16): a bindless shader picks views by numbers read from data; raise it when `sim` gives zeros (4096 takes every view near; ~500 MB for a lighting dispatch) |
| `--max-mb <n>` | refuses to save more inputs than this (default 2048) |
| `--whole` | keeps buffers whole, not only what their views name |
| `--also <id>` | a resource kept whole with all its views (repeatable) |
| `--no-locals` | leaves out what the commands before it in its list wrote (copies, clears) |

A program that reaches title memory through the page table (its root views
in such a program, scalar and global loads at computed addresses) is not
extracted whole: the extract has the page table and the bitmaps, not the host
copies its entries name, so in `sim` those reads give 0 and writes are
dropped. Its outputs and its time there say nothing (checked 2026-12-06 on
wrec-35 `93:2539`, a BVH pass: 1.4 ms in `sim` whatever the translation, its
loops ending at once); judge such a program in the whole frame (`replay
--compare --shaders A --shaders-b B`).

`victory sim <folder>` makes only those resources, runs the command once
(`--warp`: on the software adapter) and compares each output with the
recorded one: per output the number of differing texels or bytes, the
greatest difference, PSNR (textures of numbers; peak is the largest value, at
least 1) and the first places with both values (`--show <n>`). Buffers are
compared by 32-bit word, floats within `--tolerance` (relative, at least 1;
default 0, with `--warp` 0.001). Exit code 1 when an output differs.
`--shaders <folder>` runs `<hash>.dxil` files from `--retranslate` in place of
the recorded ones, so a changed translation is judged on the one command in
about a second (load 0.3 to 0.8 s, command under 1 ms on the GTX 1070,
15 to 160 ms on WARP). `--inputs` also checks that each input is in its
resource as saved. `--repeat <n>` runs the command n more times, with what
each run changed put back, and reports the card's own time (timestamps): the
first run's, then the median and fastest of the others. Time a variant that
way, never by the wall clock around one submission, which is mostly the
submission's own cost (1.3 ms against 0.2 ms on the card for a one-group
dispatch).

The recorded output is not repeatable where earlier passes give out places
with atomics (see "Runs that differ"): replaying the frame twice makes
another input for the same command. `--extract` takes the inputs the command
only reads from the run that made the outputs, but the ones it also writes
(a target that is blended into) and everything the command reads that was
made by such a pass differ run to run. So `sim` of a lighting dispatch whose
inputs are made by culling shows about 11% of the texels one half-precision
step away from the recorded ones, which is the difference of two replays of
the same command (measured: 108069 texels between two extractions of wrec-12
`187:39`, 106938 between the sim and the recording). To judge a shader change
without that noise, `sim <folder> --make-baseline` runs the recorded program
and saves what it makes here (`baseline.bin`, `baseline-sim.bin`); `sim
<folder> --baseline [--shaders <folder>] [--warp]` then compares with that.
On the card the recorded program matches its baseline exactly; WARP matched
to 72 dB on the lighting dispatch (786 of 921600 texels off by a float's
last bits).

Checked on `C:/Users/theod/causeway-captures/wrec-12/capture-1`:

| command | extract | `sim` |
|---|---|---|
| `187:39` lighting dispatch 160x90 (pso 7990), `--reach 4096` | 490 MB inputs, 117 outputs, 6 s | card: output texture 60 dB against the recording (noise above), 0 off against its baseline; WARP 72 dB against the baseline; 1 s with load |
| `193:18` draw, pixel shader writing render target 0 | 76 MB inputs, 3 outputs, 3 s | 54 dB against the recording (target blended over the lighting output), baseline: 0 off on the card and WARP |

(In a capture numbered like wrec-10/11 the lighting dispatch is `215:39`; in
wrec-12 the compute-queue lists are submissions of their own, so list 215 is a
barrier and the dispatch is `187:39`.)

Limits: a shader that picks descriptors by numbers read from buffers can use a
view no walk reaches (`--reach`, `--also`); a view of a resource not kept is a
null view (reads give zeros, `sim` shows it as a difference). Only the
command is run: nothing it depends on from a command in another list.
Descriptors are by value (their heap slots keep their numbers); samplers all
stay. A later submission's CPU copies no longer run in a `--until` run.

## One lane's values: `--values`

    victory replay <folder> --values <list>:<command> --lane <x>,<y>
    victory replay <folder> --values <list>:<command> --lane <gx>,<gy>,<gz>,<thread>
    victory replay <folder> --values <list>:<command> --lane 1066,533 --lane 900,100   # or --lane "1066,533;900,100"

prints every register value one lane of that draw or dispatch wrote, in the
order its instructions ran: `<place> v<n> = <bits> <as f32> / <as i32>`
(`s<n>` a scalar register; `.<k>` the k-th register of one instruction). The
place is the instruction's byte offset in the console program, as `victory
shader-info --disasm <capture>/../containers/<hash>.cdxil` lists it. `<x>,<y>`
is the pixel shader's lane at that pixel of its target (whole pixels of
`SV_Position`); four numbers a compute lane: its group and the host thread's
flat index in it. Up to 16 lanes of the one command go in one run (repeat
`--lane`, or separate lanes with `;`): each prints its own block, headed
`<list>:<command> <lane>: <n> register values written by the lane`, in the
order given; a lane named twice is traced once, and a lane of the other kind
(a pixel in a dispatch) shows no instruction. The command's shaders are
translated once more with `Options::value_probe` (into `values-shaders` beside
the capture, made again each run): each lane's writes go to the read-marks
bitmap's root view past its bit ranges, to an area of its own (the shader
picks the area of the lane it is); the replay binds a buffer of its own there
for that command and another for every other command, and copies the records
out after it (65536 per lane at most; the count goes on).

`--values` also takes a one-command capture (`--extract`, see above): name the
command by the place it had in the frame (`--values 207:583`) or its own
(`0:<last>`). The extract has no bitmap, so the command's marks view is bound
as for a whole capture and nothing is moved to the sink; the extract keeps the
console containers of its shaders (`containers/`, copied from the capture's
when it is made; an older extract looks for them in the title's files) and the
translations go to its own `values-shaders`. The lane's values are the whole
capture's as long as the command's inputs are (the extract's note on inputs a
run does not repeat applies).

Times on wrec-19 (GTX 1070, nothing else on the card, 2026-12-04; a line
`--values: translated .. s, loaded .. s, traced .. s` goes to stderr):

| run | before | after |
|---|---|---|
| one lane of `207:583` on the capture | 266 s (load 259 s, trace 1.8 s) | the same; with the marked pipelines kept (`pipelines-marked.cache`, see above): load 84 s, the same 1957 values (207 s the run that keeps them) |
| three lanes of `207:583` on the capture | three runs, 3 x 260 s | 251 s (load 244 s, trace 1.7 s) |
| two lanes of `205:51` (a dispatch) on the capture | two runs | 256 s |
| one lane of `207:583` on its extract (72 MB of inputs, 5 s to make) | refused | 54 s (load 53 s, trace under 0.1 s) |
| one or two lanes of `205:51` on its extract | refused | 27 s (load 27 s) |

The load is the cost: the capture's 1390 pipelines and 2.9 GB of restores, or
on an extract the driver compiling the probed program (a `victory sim` of the
same extract loads in under a second with the recorded program). A lane
count costs nothing more (the trace is under 2 s). Lane values on an extract
equal the capture's, line for line: pixel 1066,533 and 1000,500 of `207:583`
(1957 values each; 1200,600, outside the draw, shows none) and lanes
133,66,0,19 and 133,66,0,20 of `205:51` (2484 each), on the capture and the
extract, one lane or several in the run. Making the extract is a separate
run (`--extract 207:583 --picked` runs the frame twice, one of them with
every read marked; its 5 s are the saving of the extract itself). A lane
whose program takes minutes to compile is the next cost to cut (the lane is
baked into the translation, so another lane compiles again). A value with no DXIL form (`Missing`, or a
descriptor's words, which become a handle) is not recorded, nor SCC: an
`s_load_dwordx4` of a descriptor may show one register of four. A pixel
shader whose signature has no `SV_Position` traces nothing. Checked on
wrec-19 (2026-12-03): `--values 115:23 --lane 400,300` gives 188 values,
`v_cvt_u32_f32 v6, v2` at 0x34 = 400 and `v7` at 0x38 = 300, the places
those of `shader-info --disasm`.

## Limits

- Not recorded, but reported when used: reserved (tiled) resources, bundles,
  ray tracing, render passes, enhanced barriers, predication, stream output,
  shading rate, newer creation methods (`CreateCommittedResource1`, `2`,
  `CreatePlacedResource1`, `2`, `CreateReservedResource1`),
  the queue's `UpdateTileMappings` (a world frame calls it 19 times).
- Not made: committed textures nothing of the frame names (`--all-resources` makes them), so a look at one of those needs that switch.
- Not kept: contents of multisampled textures, of textures in memory the CPU
  sees, and of texture levels over 256 MB.
- Lists of a compute or copy queue are recorded as submissions of their own
  and replayed on the drawing queue (the order of the queues' fences is
  kept by their waits; the real overlap is not). `notes.txt` says how many.
  Lists of other kinds (video) are not in the capture. The capture says each
  list's queue kind (`--listing`: 0 direct, 2 compute, 3 copy) and `--skip-submission`
  leaves submissions out. A copy-kind list on the drawing queue promotes a
  texture from the common state as a buffer (tested).
- Texture states come from the barriers seen. A resource that overlaps the
  one last used (aliasing) is taken as without contents.
- Addresses in memory are not rewritten: indirect arguments with addresses
  (vertex buffers, root views) are reported, and would be wrong. Descriptors
  and root arguments are. Root constants that hold an address of one of our
  own buffers are rewritten where the pass declares them
  (`replay/play/rebase.rs`; the mesh record converter's scratch and group
  base table, `mesh::CONVERTER_ADDRESSES`), and the notes count them. Before
  this the converter's mesh dispatches wrote wherever the live addresses
  fell in the replay: wrec-19 lost its depth prepass (6.5 dB, 2.4 s a
  frame; with the rewrite 73.6 dB, 1.2 s); smaller captures happened to get
  the same addresses back.
- Views replaced during the frame get a heap of their own per submission in
  the replay (64 MB for two million views). A heap whose versions add up to
  more than a million views (2048 samplers) is one heap, rewritten between
  submissions after a wait: NVIDIA removes the device when there are many
  big shader-visible heaps instead of failing to make one.
- Resources made with castable formats (`CreateCommittedResource3`,
  `CreateReservedResource2`) keep them (capture version 2; older captures do
  not load), so views in another format family are valid.
- Upload heaps become custom write-combined ones in the replay, as the card
  writes what the CPU wrote.
- What the CPU changes in memory both see is taken before each submission, of
  what that submission reads or copies to (the range of a buffer that a
  descriptor names), and what the card wrote there right after it, once its
  work has run. So the CPU's changes are its own, to the 4-byte word (the
  first look of a buffer: by pages of 4 KiB), and the card's are kept apart
  by page in `card.bin`: the replay puts the CPU's as recorded and its own
  card makes the rest; `--check-card` compares the two cards. A submission
  whose queue had not run its work within 5 s (it waits for a fence the
  title signals later) is listed in `card.bin`, and what its card wrote
  comes with the next look as the CPU's. Captures made before `card.bin`
  (wrec-10 to 14) hold the card's results in the CPU's changes, by page: the
  replay merges them ("Runs that differ"), which is right only where the
  scene does not change (wrec-14, a moving shot at a cut: 25 dB; wrec-15,
  recorded with `card.bin`, of the shot wrec-13 was: 73.6 to 86.8 dB where
  wrec-13 gave 42 to 70). The look after a submission compares all it
  read, without write watch: most of a capture's time (85 of 95 s). In the
  title's memory with the system's write watch (`VICTORY_IN_PLACE_POOLS=1`)
  a page is compared before a submission only after the watch saw it
  written, unless `VICTORY_WRITE_WATCH=1` has the host reset the watch
  itself: writes the watch does not see (a disk's straight into memory) are
  then not taken. `notes.txt` says what looking cost (`looks at what the
  CPU changed`) and how much each side wrote (`kept apart`).
- The card's clocks are the system's: other programs on the card change the
  times.
- Under vkd3d-proton (Wine), lists are recorded through method tables of
  their own and get their own tables back for `ExecuteCommandLists`
  (`hook::bare`): vkd3d-proton knows its objects by their table. An object
  of ours passed to another vkd3d-proton call would need the same.

Tests: `cargo xtask alone -- cargo test -p victory-gpu --features diagnostics` (under Wine as in `docs/debugging.md`) (`tests/replay.rs`
runs a small program and compares every byte; `VICTORY_TEST_D3D_DEBUG=1` adds
the debug layer) and `tests/replay_big.rs` (`--ignored`).
