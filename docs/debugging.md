# Debugging

Reference for diagnostics builds; [README](../README.md) covers basics. Release builds omit debugging aids; compile with:

```powershell
cargo build --profile diag -p victory --features diagnostics   # target\diag\victory.exe
```

| Variable | Effect |
| --- | --- |
| `VICTORY_LOG=<target>=debug,...` | debug and trace output |
| `VICTORY_STACKS=20,60` | every thread's stack at those seconds, with function names (diagnostics build); `cargo xtask stacks <run>` lists the title's threads in our code and tallies where they ran or waited |
| `VICTORY_WATCH=<rva>,...` | logs a title u32 when it changes |
| `VICTORY_MEMORY_CENSUS=1` | every 30 s, private memory by allocation size and by owner: buffer copies, CPU buffers by the code that made them, host textures made, and private commit across each host call that may make the driver take memory (diagnostics build; probed calls then run one at a time, so frame times are not comparable) |
| `VICTORY_OFF=a2` | speed changes switched off, to compare with the old path on one build (`switch::kept`): `a2` heap textures with nothing changed skipped before their lookups; `found` a slot's view and its bindless entry share one copy lookup |
| `VICTORY_LAZY_BACK=1` / `probe` | lazy copy-back (`shadow::LazyBack`, off by default until a run shows it safe): pages shaders marked are left without access, owing the host copy's bytes until touched (`watch::title_memory_owed`); `probe` writes back as before and leaves them so all the same, to count touches (copy-back line: owed, filled) |
| `VICTORY_ASYNC=1` | the title's submissions are left running (`host::Host::execute_title`, off by default until a run shows it safe): its thread goes on once they are queued; a completer thread does copy-back, bottom-of-pipe writes, then the title's queue fence signals given meanwhile. The next submission, list resets and releases, present and page remaps wait for it first (`Host::settle`). Timed lists and listed frames still wait |
| `VICTORY_COUNT_CHANGED=1` | diagnostics: each refresh compares what it copies with what the host copy held; the line "refresh changes per frame" gives the bytes compared and those in changed 64-byte chunks, 4 KiB and 64 KiB pages (how much finer tracking would leave to move). Copies each refreshed range first: preparing is slower |
| `VICTORY_WRITE_WATCH=1` | a take copies of a changed 64 KiB page only the 4 KiB parts the system's write watch saw written since every copy was last clean (`watch::write_watch`, off by default until a run shows it safe); pages marked by anything but a title write fault (loads, kernel and GPU writes, unmaps, new copies) go whole |
| `VICTORY_SPREAD_UPLOADS=1` | heap texture uploads (`bindless::uploads`) copy title memory into upload buffers together on the pool after recording, and detile the CPU way's textures together, instead of one texture after another (off by default until a run shows it safe) |
| `VICTORY_MERGE=1` | title lists nothing waits on (no bottom-of-pipe writes, read-backs or work after them) are held back and run with the next as one submission (`host::Host::execute_title`, off by default until a run shows it safe). They run at the latest at a queue fence signal, present, list reset or release, page remap, one of our own submissions, or 16 held. Line "merging per frame" |
| `VICTORY_COPY_QUEUE=1` | the copies of changed heap textures the CPU detiles run on a copy queue of ours, which the main queue waits on in the GPU (`copyqueue`, off by default until a run shows it safe); textures with a writable twin stay on the main queue |
| `VICTORY_IN_PLACE_POOLS=1` | the runtime's write-watched pools (memory the title's CPU writes) are opened by address and used by the GPU in place, without a host copy (`inplace::open`, off by default until a run shows it safe). The title's release of such a pool (`XMemFreeDefault`) lets the copies go first and, if Windows refuses it while a list still holds the heap, is held and done at a later settle (`inplace::retry_releases`) |
| `VICTORY_POOL_THREADS=n` | threads that share a submission's refresh copies with the submitting thread (`pool.rs`); 0: all on the submitting thread; default a quarter of the logical processors, 1 to 4 |
| `VICTORY_SAFE_COPY=0` | title memory is copied by the kernel (`ReadProcessMemory`) as before, not by `safecopy.rs`'s copy that fails on a fault (to tell a copy problem from the rest) |
| `VICTORY_COPY_WORKING_SET=1` | refresh copies log their pages out of the working set: title memory (loads left without bytes, left since an earlier refresh, never seen in) and the copies (first refresh, later), in the copies line (diagnostics build; preparing about doubles). The line "page faults per frame while our timers ran" is always on: faults are every thread's, so a long step collects others' |
| `VICTORY_WS_FAULTS=1` | every frame-rate line, the page faults that brought pages into our working set (the system's working-set watch, no rights needed), while preparing and otherwise: by thread (the submitting one named), by code (module offset; our functions by name) and by memory (title or host, allocation); the submitting thread's own code apart (diagnostics build) |
| `VICTORY_DRAW_BUDGET_MS=33` | test mode: skips draws past what should fit in that many ms (small draws, compute and copies run); H in the game window draws one whole frame in full (a few more while pipelines are being made) and holds the game at it until H is pressed again |
| `VICTORY_PROFILE=<file>` | writes a CSV line of times and draw counts for each presented frame (outside the repository) |
| `VICTORY_KEYS=30:Enter,12-280/4:Enter,285-300:W` | presses keys at those seconds, every 4 s in a range, or holds them through one, focus or not |
| `VICTORY_CRASH_SAVE=<rva>:<len>,...` | saves title memory to the cache folder on a crash |
| `VICTORY_CAPTURE=<dir>` | saves presented frames (powers of two, or `VICTORY_CAPTURE_FRAMES=<list>`) |
| `VICTORY_DUMP_TARGETS=1` | with the two above, saves every render target of those frames; read them with `cargo xtask dumps <run> --frame <n>` (list, `--only <part of a name>`), or measure one dump split by another under masks (`--measure <part> --by <part> --mask <part>:<min>`) |
| `VICTORY_D3D12_DEBUG=1` | host debug layer |
| `VICTORY_D3D12_GBV=1` | with the above, GPU-based validation (bad descriptor use reported, not faulted; slow) |
| `VICTORY_D3D12_DRED=1` | on a GPU failure, the allocation hit and the commands in flight; on by default in smoke runs, it formats a note per draw (about 1.5x the draw cost): `--env VICTORY_D3D12_DRED=0` for timing runs |
| `VICTORY_IN_PLACE=0` or `=1` | default: the GPU uses title memory from physical-page sections in place, no host copies (log "section opened for the GPU in place"). `=0` copies all of it; `=1` also opens other views by address, which crashed the title in a world run (warning "refuses the unmap") |
| `VICTORY_LAZY_LOADS=0` | default: DirectStorage loads leave whole 64 KiB pages unfilled and guarded, filled from the file on first access (`crate::lazy`, `watch`; line "memory: private ..."). `=0` writes every load |
| `VICTORY_FILL_BESIDE=0` | default: a page of a section view a load left unfilled gets its bytes through a view of ours before it opens (`inplace::write_beside`; line "copy-back per frame: ... load fills"). `=0` opens it first and fills it then, as before (a thread touching it meanwhile reads it unfilled, its writes copied over) |
| `VICTORY_PROBE_FILL_WINDOW_US=<n>` | diagnostics: where a fill opens the page first, waits `n` µs before filling it (widens that window, to show what it does) |
| `VICTORY_LAZY_PARTS=1` | a load also leaves the pages it covers only in part (off the page grid) unfilled, their other bytes in memory (`crate::lazy::Page`); `=pools` only in write-watched pools. Off by default: the title crashes in its own code with them (cause not found yet) |
| `VICTORY_COVER_MISSES=0` | default: a page shaders reached through the page table with no copy, if the title committed it, gets a copy of its run of missed pages before the next submission's table, and a 256 MiB region they missed a block of its own, so its next miss names the page (`memory::cover_missed`); `=0`: they stay missed. A missed page the title has not committed withholds nothing (the console GPU reads unmapped pages without faulting). The `title memory this frame` line counts all of them |
| `VICTORY_EVICT=0` | idle host textures are only lowered in residency priority, never evicted (`crate::vram::evicting`). By default those no heap slot holds are evicted when video memory nears the budget |
| `VICTORY_TEXTURES_WAIT=1` | making host textures resident waits until they are, and the texture queue makes its textures on its own thread, as before both were asynchronous (`resource::residency_waits`). By default residency is asked for with `EnqueueMakeResident` (lists wait for it on the GPU) and the queue's textures are made by two texture-maker threads, their heap slots written on a later frame, null until then |
| `VICTORY_RESERVED_TEXTURES=0` | every host texture committed whole. By default, on tiled tier 2 or better, a sampled 2D texture of 1 MiB or more made while the title holds only some of its levels is reserved, its levels backed as the title maps them (`crate::tiles`; line "reserved host textures since the start: ...") |
| `VICTORY_TEXTURE_STORE=0` | default: a texture still holding one disk load's bytes is uploaded from the texture store (`crate::store`), or its recipe goes to `wanted.bin` for `victory textures` to make offline (line "host textures: ..."). `=0` does not open the store |
| `VICTORY_SURVIVE_REMOVAL=1` | a device removal after a submission is logged and the run goes on without the GPU (nothing draws after it); `cargo xtask smoke` sets it |
| `VICTORY_SKIP_PIPELINES=<hash>,...` | omit draws and dispatches, including indirect ones, whose pipeline contains a listed 16-digit shader hash |
| `VICTORY_DUMP_SHADERS=<dir>` | writes each translated program's layout, resources and decoded instructions to `<dir>\<hash>.txt` and its translated DXIL to `<dir>\<hash>.dxil` (`dxc -dumpbin`); `<dir>` must exist (only the hashes in `VICTORY_DUMP_HASHES=<h>,...` when set); derived from the title: keep `<dir>` outside the repository |
| `VICTORY_PROBE_WINDOW=<hash>:<user data index>[:big]` | in listed frames, for dispatches of that program, logs the words of each table buffer over 64 bytes (title memory and host copy) at the byte offset that user data holds; with `:big` in every frame, only where the loop counts at +4 / +0x374 exceed 4096 or the window lies past the view |
| `VICTORY_PROBE_COUNT=<hash>[,<hash>…]` | for every dispatch of those programs, logs (`count …`) the group count, root constants and the first 16 bytes of each root view: title memory when recorded, title memory and host copy after the list ran, and the copies holding it (kind, whether in video memory). For programs that loop over a count read from memory (`docs/frame-cost.md` H6.2) |
| `VICTORY_PROBE_CLASSES=1` | keeps the console bits the title allocated each range with (virtual protection above the host's, physical-page flags, `XMemAlloc` attributes) and every 60 frames logs (`classes, …`) tracked and CPU-written 64 KiB pages per frame by them (`docs/frame-cost.md` H0.2); every 100 frames also `writers …`: MB of title memory tracked or written in the window, by class and by who wrote it (w1 the title's code, w2 the kernel, w4 GPU work, w0 nobody; H0.1), and `loads …`: per load path (DirectStorage, `ReadFile`, `fread`) calls, bytes asked and got, pages, loads repeated to the same destination or of the same data (H0.4); and `memory asked`: the title's `XMemGetWorkingSetStatistics` calls and our answers, one line per 10 s (H0.5) |
| `VICTORY_PROBE_VRAM_COPIES=1` | host copies of title buffers (not of single views) go in video memory while the budget has room for them (`vram::has_room_for_copy`: idle textures lowered first; `=force`: past the budget too, the system paging host textures out); refreshes still write the system copy, and one list per submission copies what they wrote to video memory. Before the copy-backs, what they will read of such copies comes back from video memory in one waited list (`shadow::bring_back_due`), each byte once per copy-back. Logs `video-memory copies (probe): …` (copies made and kept in system memory by the budget; MB per frame copied there and brought back, by kind, and waits) |
| `VICTORY_PROBE_MISSES=1` | which programs' lists miss title memory through the page table (`memory::miss_probe`): every stats window, per program (most missing first), lists that ran it, lists that missed, lists that missed pages the title never committed or a 256 MiB region, and page counts; lists that ran one program alone keep the first uncommitted addresses. Logs `misses (probe): …` |
| `VICTORY_PROBE_WITHHOLD_ALL=1`, `VICTORY_PROBE_INPLACE_WRITES=1` | diagnostics (problem `memory-misses`): every list's page-table writes and declared ranges stay out of title memory as if it missed; page tables let shaders write in-place copies (by default their UAV is null: such writes are dropped and the list's writes withheld, since writing them broke the title in 2 of 2 runs) |
| `VICTORY_PROBE_LOOSE_USE=1` | what copies of title memory outside buffers (4 MiB windows, `shadow::loose`) are used for: logs `loose copies (probe): …` every stats window (copies, MB, distinct pages, MB in video memory; pages views asked, pages written back through the page table). Pages shaders only read through the page table are not counted |
| `VICTORY_PROBE_LEVELS=1` | with each host textures line: of the resident host textures made for title memory, the host bytes in mip levels the title has not mapped now, and how many hold no level (`levels.rs`; problem `placed-texture-slots`). Also, with the texture queue line, the distinct textures its slots wait for and the host bytes making them would add (`texture queue (probe)`), then the same for the slots shaders read alone (`texture queue (probe, read slots)`). Diagnostics builds always log `levels not mapped (probe), at made / at first upload` |
| `VICTORY_PROBE_EMPTY_BOUNDS=1` | diagnostics: writes the guards do not see (kernel reads into title memory, DirectStorage, copy-backs) are scanned for a quadword of -1 beside infinities (empty bounds) and a hit goes into the page's trail; also, before and after each submission, the ranges lists declare they write in place are scanned for a quadword of -1 beside infinities (empty bounds); those found after and not before go into the page's trail, which crash reports print ("appeared while GPU work wrote in place": the GPU, or a title thread meanwhile); slow (reads up to 1 MiB per range twice a submission) |
| `VICTORY_GPU_TIMING=1` | with the above, each list of a submission run and timed on its own; slow lists logged with their slowest commands; every 5 s, `GPU by program` lines: the 15 command kinds and programs with the most GPU time per frame, over every timed command (totals inflated by the wait after each list; compare shares) |
| `VICTORY_PROBE_PLAIN_SUBSTORES=1` | translated byte and half stores to buffers become a plain load, merge and store of their dword instead of two atomics on it: wrong where lanes write one dword at once; measures what the atomics cost (`docs/frame-cost.md`). Part of the shader cache key: a cold cache the first time |
| `VICTORY_D3D12_WARP=1` | host device on the software adapter (slow; cannot reset the driver) |
| `VICTORY_READ_MARKS=0` | translated shaders do not mark the heap slots they read by index (on by default; own shader cache entries either way); with marks, the texture queue makes only slots shaders read, up to 90% of the budget (`vram::READ_PCT`), and gives back slots of placed textures no shader or table read for 30 frames; "read marks since the last queue line" counts them. The queue line (`texture queue`) comes every 64th frame or every 5 s; with it, "made for being read, by kind" names the textures it made. Marks cost GPU work on every heap read; without them the queue makes slots newest write first, up to 75% of the budget |
| `VICTORY_READ_MAKE_DIMS=<d>,...` | diagnostics: the texture queue makes only read slots whose resource dimension is listed (D3D12: 2 one, 3 two, 4 three dimensions); the others wait. The queue line then names the kinds it made ("made for being read, by kind"): bisects which textures a GPU hang follows (problem `placed-texture-slots`) |
| `VICTORY_SHADER_LOOP_LIMIT=<n>` | translated shader loops of every stage stop after `n` iterations per lane (own shader cache entries) instead of the stage limits: pixel 128, vertex and mesh 256, compute 4,096, lower in deeply nested loops; 2^20 itself means the stage limits; if a lower `n` makes world frames much faster, loops hitting the limit are what makes them slow |
| `VICTORY_AUDIO_CAPTURE=<file.wav>` | records what the title plays (our process only) |
| `VICTORY_XMA_DUMP=<dir>` | saves the first 32 XMA voices' context and input |

Every diagnostics build also logs `evicted N idle host textures no heap slot holds` when lowered textures (`vram`), idle for 10 s and held by no heap slot, leave video memory.

### Reading a GPU hang (device removed)

The `device removed` line of a run's log (and its report area) carries what DRED and the breadcrumbs saw: `no page fault reported` or the address hit, then `a list stopped at command N of M (op k)` with the commands between its barriers, each with its program hash and the heap slots its root constants name (`u4=... [heap i: view]`, `null` for an empty slot). The command named is where the GPU stood when the timeout hit, not always the long one: check the same family of programs across hangs, and what the run did just before (the texture queue line, `video memory`, `evicted`). Then:

1. Timing: rerun with `VICTORY_GPU_TIMING=1`; a list near the timeout (`TdrDelay`, logged at start as `GPU timeout detection`) means long work, lists far below it mean the GPU waited on something else (a resource not resident, say).
2. Programs: `VICTORY_DUMP_SHADERS=<dir>` with `VICTORY_DUMP_HASHES=<the hashes>` on a run that does not hang (dumps come from the title's code at first use, cached or not). Each dump ends with its loops (`loops:`: the backward branches, their length, and the image and scalar loads inside), which tells data-driven loops from bounded ones.
3. Bisect what the run does differently with switches (for the texture queue, `VICTORY_READ_MAKE_DIMS`), a few runs each: one hang in a few runs is already far above the base rate (count `device removed` across recent runs' `report.txt`).

Each such run may reset the GPU: on the GTX 1070 a reset has been followed by a Windows stop (`host-bugcheck`).

Crashes and host GPU failures append to `crashes.log` in the title's data folder after the title's crash filter returns, followed by latest debug output and report path if saved. An access violation's report names the reservation an uncommitted address lies in and the faulting thread's stack range. On `int3` breakpoints and access violations in diagnostics builds, unhandled reports also log up to eight quadwords at each register target except `rsp` (excluding loaded images; title memory in log/console—do not copy into repo).

## Smoke runs

```powershell
cargo xtask smoke --exe <title exe> --out <folder outside the repository>
```

Runs a title unattended (`--seconds`, default `300`; `--console`, default `series-s`, where the title picks its 1080p settings: compare only runs of the same console), drives menus via `VICTORY_KEYS` (`--keys` overrides; ineffective with XInput connected), and judges graphics areas in `report.txt` and `report.json` (`--log <file>` judges an existing log). Exits non-zero on failed areas; missing log data is `"unknown"`.

- `--world-lines <n>` stops one poll after `n` **steady world lines** (logged every ~5 s, >= 90 s after the first), capped by `--seconds`; fewer fails "steady world lines". A run with default keys and no world line 150 s after the `story000` pack opened stops early.
- Before launching, it waits up to `--quiet-wait` (default `600` s; `0` starts now) for 20 s with no compiler or linker, total CPU < 30%, free commit >= `--quiet-commit-gb` (12) and free RAM >= `--quiet-ram-gb` (4).
- A memory-starved boot is reported **STARVED machine, rerun on a quiet machine** (in "world reached" and first in the digest's "Next"): rerun, do not debug. `load.txt` samples CPU every 2 s; "machine load" warns **MACHINE BUSY** when other processes often took > 20% of all cores.
- `digest.md` (<= 60 lines): switches the game saw, the `--baseline <report.json>` delta, frame cost, draws lost by cause, refusals ranked by draws lost, contact sheet, top 3 next items.
- The title reads `VICTORY_CONFIG`, else `victory.toml` in the folder `cargo xtask smoke` runs from. Without that file the title still runs, on defaults (no PC upscaler), and takes another path that `compare` reports as a regression, so a run whose config is missing or has no `[paths]` is refused. A git worktree has neither `victory.toml` nor `victory.hardware.toml` (git ignores both): copy them from the main checkout, or set `VICTORY_CONFIG` to its `victory.toml`; the refusal names it. `run.txt` and the digest's build line say which config a run used; compare only runs with the same one.
- `--env NAME=VALUE` forwards `VICTORY_*` variables only (all others are cleared). `--problem <id>` writes the run folder into that problem's log.
- Scripted keys can accept first-run legal terms, so `--data-from <folder>` (copies) or `--data-dir <folder>` (in place) is required, unless `--keys ""` (manual) or `--accept-terms` (owner's OK for that launch).

### Sharing the GPU, and judging a run: `compare`

One title or GPU test at a time on the machine. `cargo xtask smoke` and `cargo xtask alone -- <command>` take the same machine-wide lock, and neither starts while another `victory.exe`, the testbed or a cargo test binary runs (`victory census`, and `victory translate` without `--pipelines`, apart). They wait instead of failing, logging `waiting (N s so far): <holder>` every 60 s, and give up after 60 minutes. Run every test that may use the GPU through `alone` (`victory-gpu`, `victory-shader`, `victory-hle`, the whole workspace, testbed `--hardware`):

```powershell
cargo xtask alone -- cargo test -q -p victory-gpu --locked
```

A plain build or `cargo test` still starts during a run and spoils its timings (a compile during the boot can starve it into a long black screen). Before one, or before an offline scan, check that no title runs; this must print nothing:

```powershell
Get-CimInstance Win32_Process -Filter "Name='victory.exe'" | Where-Object CommandLine -notmatch '^("[^"]*"|[^"\s]\S*)\s+(translate|census)(\s|$)'
```

**Quiet machine.** Pass `--quiet` to every run whose timings matter: it also waits while a compiler, linker, test binary or GPU scan runs. Every run is sampled every 5 s, and `run.txt` and the digest header say `machine: quiet`, `NOT QUIET: ...` or `unknown` (by process name; short builds and other load are not seen). Timings from a run that is not `quiet` are not evidence, for or against.

```powershell
cargo xtask compare E:\Causeway-tools\runs\mesh-9 --baseline E:\Causeway-tools\runs\smoke-16 --baseline E:\Causeway-tools\runs\smoke-15
```

`compare` reads `log.txt`, `report.json` (non-flat pixel share), and `load.txt`, evaluating **steady world lines** (>= 90 s after first world line) on both run and baselines (warm-up FPS is informational only). It reports median and `[q1..q3]` per metric plus per-baseline and overall verdicts (`regression` / `improvement` / `within noise`). Speed (`fps`, `ms`, `preparing`, `gpu`, `copy-back`) and per-frame drawn/dropped draws (by cause and named-reason `kind_*`) regress when median is worse by > max IQR of the two runs, subject to floors (`5%` of baseline, and `0.05 fps`, `1 ms`, or `1 draw`); < 3 steady lines produce no verdict. Whole-run counts (refused pipelines, untranslated shaders, black frames) regress on any increase; non-flat share on a drop > 20%; failure to reach world is a regression. Regression against any baseline triggers overall regression (`--all` requires every baseline); improvement requires beating every baseline. Exits non-zero on regression or when unjudgeable (< 3 steady lines in run or no baseline with >= 3, or run missing a metric present in baseline such as `report.json` non-flat share, black frames, or drop lines). If the machine was busy during the run or during every baseline, verdict reports **MACHINE BUSY** with post-busy metrics and fails (rerun, as load inflates spread). A busy baseline alongside a quiet one is displayed without counting; missing `load.txt` is `"load not recorded"`, not busy. Renamed drop reasons shift draws among `kind_*` rows—compare against `dropped_*` cause totals.

## Testbed (no game, no title run)

`victory-testbed` tests the translation layer headlessly:

```powershell
cargo run -q -p victory-testbed -- hle list
cargo run -q -p victory-testbed -- hle call xmem.dll XMemIsToolsMemAvailable
cargo run -q -p victory-testbed -- alu 4a000302 --in 40,2,0,0 [--hardware]
```

`alu` runs GFX10 hex dwords for one thread after copying four `--in` dwords to `v1..v4`, returning result in `v0`. Defaults to WARP; `--hardware` targets real GPU (ask owner first per `CLAUDE.md`). `hle call` takes up to four integers—call only exports that do not require a running title.
