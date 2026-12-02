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
| `VICTORY_RECORD_DISK=any` | no disk check: by default a capture whose contents would leave less than 2 GiB free on its disk fails (`failed.txt`) before writing them |
| file `<folder>\go` | when it appears, the capture starts (always watched) |
| `VICTORY_RECORD_FRAMES=<n>` | frames to capture (1) |
| `VICTORY_RECORD_ALWAYS=1` | record lists from the start: needed only if notes say lists were not recorded (a title that submits old lists again) |

At the time given, lists are recorded for a few frames, until a frame's lists
were all recorded; the next frame is captured: everything sent to the drawing
queue between two presents (the first may be the swap chain's own work for
the frame before). One capture per process. At the frame's first submission
the card is drained and its memory copied out; before each later one the card
is drained again and what the CPU changed is written. The title stands still
meanwhile. `frame recorder: the frame is captured` in the log and `frame.bin`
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
1.27 GB written in 30 s on an RTX 5060 Ti with `VICTORY_RELAY=2`), and the
title ends itself when one of its threads has not moved for 30 s. So the
capture of the card's memory is given up after `VICTORY_RECORD_LIMIT_S`
seconds (20 when unset; 0: no limit): `failed.txt` says how far it got, the
recorder stops, and the title goes on.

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
stairs and railing behind it elsewhere and darker (`docs/TODO/frame-replay.md`). Recorded and replayed with (Git Bash):

    # once, ~4 min; the capture stands the title still for ~52 s
    cargo xtask smoke --why "record a world frame" --exe <title exe> --out E:/Causeway-tools/runs/wrec-10 \
      --seconds 200 --console series-s --data-from <data folder> --quiet \
      --exe-victory target/diag/victory.exe --env VICTORY_CACHE_DIR=<warm cache> \
      --env VICTORY_RECORD=C:/Users/theod/causeway-captures/wrec-10 --env VICTORY_RECORD_AT=w12 \
      --env VICTORY_RECORD_ALWAYS=1 --env VICTORY_RECORD_LIMIT_S=25
    # then, as often as wanted:
    cargo xtask alone -- target/diag/victory.exe replay C:/Users/theod/causeway-captures/wrec-10/capture-1 --loops 3

Record to a fast disk (C: is NVMe there; on E:, a hard disk at 87 MB/s, the
card-memory part was given up after `VICTORY_RECORD_LIMIT_S`); a capture
replays from either. The world there reaches only ~w74 within a 300 s run
(it slows to 7 s a frame from ~120 s in), so later shots cannot be recorded
yet. 2 of 5 world captures had the title end itself during the capture
(`docs/TODO/frame-replay.md`).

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

    victory replay <folder> [--loops 5] [--timing detailed] [experiments]

`<folder>` is the one given as `VICTORY_RECORD` (its last capture) or a
capture. Each loop puts back what the one before changed and sends the frame
without waiting between submissions. Reported, from timestamps on the card:
the frame (first list's start to last list's end), each submission, copies
that stand for what the CPU wrote between submissions (not the title's cost),
and gaps. With `--timing detailed`, each command: sums by kind and the
costliest pipelines with the names the runtime logs and their DXIL hashes
(blake3). A command's time is from the end of the one before to its own end:
draws overlap, so it is a share of the list, not a cost alone; the extra
timestamps cost a little too. The picture goes to `replay.png` and is compared
with the presented one. Against the real game: `cargo xtask refcmp
<folder>/replay.png --refs E:/Causeway-tools/reference` (checked 2026-12-02 on
wrec-12: it matched the window scene and printed the regions). The scene
library below does both in one command.

| switch | does |
|---|---|
| `--compare` | runs the frame unchanged and with the experiments turn by turn, and prints the difference |
| `--skip-clamps` | no argument clamps and no barriers of their scratch buffers; draws read arguments kept from a first run |
| `--skip-hash-passes` | no compare/rehash passes over card buffers |
| `--no-barriers` | no unordered-access barriers |
| `--merge-barriers` | joins barrier calls with no work between them |
| `--buffers vram` / `sysmem` | all buffers in the card's / the PC's memory |
| `--only-buffers <what>` | with `--buffers`: only the buffers all of these match: `name=<text>`, `min=<bytes>`, `max=<bytes>`, `seen=No`, `Cached` or `Combined`, `id=<a>..<b>`, or `!` and one of them (repeatable) |
| `--listing 3..7` | only writes the frame's buffers and those lists' commands |
| `--one-submit` | one `ExecuteCommandLists`, with a full wait between the former ones |
| `--only 3..7` | runs these lists; of the others only barriers |
| `--no-merge` | copies of what the CPU wrote also overwrite the card's own results (below) |
| `--skip-shader <text>` | leaves out what runs pipelines with the text in their name or DXIL hash (repeatable) |
| `--shaders <folder>` | takes shaders from the folder where it has them: `<hash>.dxil`, by the hash the runtime names the title's shader by (a pass of ours: its own DXIL hash); with `--compare --shaders-b <folder>` a second set, turn by turn with the first |
| `--pso`, `--root`, `--sampler` | change pipeline state, root signatures or sampler descriptors where the replay makes them (below) |
| `--diff-targets` | with `--compare`: each texture and buffer the frame writes, as a difference between the two runs (below) |
| `--retranslate <folder>` | only writes that folder: the capture's shaders translated by this build, with write and read marks as the runtime makes them and this host's other choices at their defaults |
| `--no-restore` | leaves what a loop changed, and makes no copies to restore from (of a capture that does not fit in the card's memory with them) |
| `--pace <ms>` | a wait after each submission sent: the card stands idle between them, as in a game that prepares the next one |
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
    floor_psnr = 70.0                                 # PSNR against the presented picture, worst loop
    [wrec-12.regions]                                 # allowed refcmp stops per region, [low, high]
    wall = [-6.0, -3.0]                               # `whole` is the whole frame
    [w95]
    status = "missing"                                # not recorded yet
    how = "how to record it"

    cargo xtask scenes [names...] [--shaders <retranslate folder>] [--loops 3] [--priority experiment]

Each recorded scene runs `victory replay` under `cargo xtask alone` (the GPU
queue, one at a time), its log and picture in `runs/<time>` beside the
manifest (`--out`). The table has load time, ms on the card, PSNR (the worst
loop; loops of one replay differ by up to 4 dB), the closest reference and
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
| `--lists 40..80` | only these lists are looked into |

A texture that was changed by what is not looked into is reported as "changed
unseen". Copies of 3D textures' targets are of the slice drawn to.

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

## Experiments with state

State the experiments change is read where the replay makes the object, so a
sampler fix or a depth fix is tried in one replay: `<selector>:<field>=<value>[,...]`
(the selector is what lies before the last `:` before the first `=`).

| switch | selector | fields |
|---|---|---|
| `--pso` | `*`, a pipeline's number, or text in its name or DXIL hash | `depth.enable`, `depth.write` (`zero`, `all`), `depth.func` (`never`, `less`, ..., `always`), `stencil.enable`, `stencil.read_mask`, `stencil.write_mask`, `stencil.[front.\|back.]{fail,depth_fail,pass,func}`, `blend[N].{enable,src,dst,op,src_alpha,dst_alpha,op_alpha,logic,logic_op,write_mask}` (no `[N]`: all targets; another target than 0 turns independent blend on), `blend.independent`, `blend.alpha_to_coverage`, `raster.{fill,cull,front_ccw,depth_bias,depth_bias_f,depth_bias_clamp,slope_bias,depth_clip,multisample,line_aa,forced_samples,conservative}`, `sample_mask`, `dsv_format` |
| `--root` | `*`, a root signature's number, or text as for `--pso` (the root signatures of those pipelines) | `flags` (`flags+`, `flags-`: names such as `sampler_heap_directly_indexed` joined by `\|`, or a number), `sampler[N].<field>` (no `[N]`: all static samplers) |
| `--sampler` | `*`, a slot of the sampler heap, or `a..b` | `filter` (`point`, `linear`, `anisotropic`, `comparison_*`, or a number), `address`, `address_u`/`v`/`w` (`wrap`, `mirror`, `clamp`, `border`, `mirror_once`), `bias`, `aniso`, `compare`, `border` (`transparent`, `black`, `white`), `min_lod`, `max_lod` |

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

## Runs that differ

Shaders that give out places with atomics (the title's culling) give other
ones in every run. The host layer brings such results to title memory and
sends 64 KiB pieces of it up again, so the recorded copies hold the recorded
run's results. Put over a replay's own, lists and what points into them are of
two runs, and things are drawn from other things' lists. So copies of what the
CPU wrote leave alone words the card has written in this run (`merge.rs`; the
report counts them). `--no-merge` runs the copies as recorded.

| switch | does |
|---|---|
| `--wait-all` / `--wait-lists` | a full wait after every command / each list sent alone and waited for: if pictures still differ, waits are not what is missing |
| `--diverge [runs]` | runs each list this often from the very same memory, finds the first commands that make different memory of it, and says what differs (same values in another order: places given out); contents go to `diverge` in the capture |
| `--diverge-picture [runs]` | from each list on, runs the rest this often from the same memory: where the pictures start to agree, what lies before decides. `--lists 76 --commands 0..900 --step 8` goes into one list |
| `--diverge 10 --lists 76 --draws <text>` | each draw of the pipelines named, alone, this often: how many outcomes, and what it reads |
| `--watch <id>:<offset>:<bytes>` | which lists (with `--lists`: commands) change those words |
| `--slots <list>:<command>` | the heap slots its constants name |
| `--check-written` | that everything the frame changes is put back |
| `--upcopies` | runs the frame twice: which words the copies of the CPU's sides of card buffers bring that the card holds another value of (those the card wrote alike in both runs are the ones to look at), and which pieces shaders wrote that were not declared as written. The live check is `VICTORY_UPCOPY_CHECK=1` (`host/upcheck.rs`) |
| `--flow <lists>` | what the dispatches (`--flow-draws`: draws too) have bound: pipeline, root arguments, heap slots their constants lead to; no device is made |
| `--images <folder>` | runs the frame once and saves the textures its shaders write (or `--texture <id>[.<sub>]`, repeatable) as pictures, with least, mean and greatest values; `--raw`: the values too; of a buffer named, its bytes |
| `--until <list>:<command>` | nothing but barriers after that command |
| `--dump <text>` | the DXIL of the pipelines named, in `shaders` |

The `--diverge` family runs the recorded copies without the merge.

## Limits

- Not recorded, but reported when used: reserved (tiled) resources, bundles,
  ray tracing, render passes, enhanced barriers, predication, stream output,
  shading rate, newer creation methods (`CreateCommittedResource1`, `2`,
  `CreatePlacedResource1`, `2`, `CreateReservedResource1`),
  the queue's `UpdateTileMappings` (a world frame calls it 19 times).
- Not kept: contents of multisampled textures, of textures in memory the CPU
  sees, and of texture levels over 256 MB.
- Lists of a compute or copy queue are recorded as submissions of their own
  and replayed on the drawing queue (the order of the queues' fences is
  kept by their waits; the real overlap is not). `notes.txt` says how many.
  Lists of other kinds (video) are not in the capture. A copy-kind list on
  the drawing queue gets no implicit texture state promotion: untested for
  textures.
- Texture states come from the barriers seen. A resource that overlaps the
  one last used (aliasing) is taken as without contents.
- Addresses in memory are not rewritten: indirect arguments with addresses
  (vertex buffers, root views) are reported, and would be wrong. Descriptors
  and root arguments are.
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
- What the CPU changes in memory both see is taken before each submission, by
  pages of 4 KiB, of what that submission reads of it (the range of a buffer
  that a descriptor names). In the title's memory (allocated with the
  system's write watch) a page is compared again only after the watch saw it
  written, unless `VICTORY_WRITE_WATCH=1` has the host reset the watch
  itself: writes the watch does not see (the card's, a disk's straight into
  memory) are then not taken. Elsewhere pages the card wrote are part of it:
  they count as copies, and set the card's own results to the recorded ones.
  `notes.txt` says what looking cost (`looks at what the CPU changed`).
- The card's clocks are the system's: other programs on the card change the
  times.
- Under vkd3d-proton (Wine), lists are recorded through method tables of
  their own and get their own tables back for `ExecuteCommandLists`
  (`hook::bare`): vkd3d-proton knows its objects by their table. An object
  of ours passed to another vkd3d-proton call would need the same.

Tests: `cargo xtask alone -- cargo test -p victory-gpu --features diagnostics` (under Wine as in `docs/debugging.md`) (`tests/replay.rs`
runs a small program and compares every byte; `VICTORY_TEST_D3D_DEBUG=1` adds
the debug layer) and `tests/replay_big.rs` (`--ignored`).
