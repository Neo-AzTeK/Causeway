# xmem-ports

Not a ranked problem: a task the owner asked for (2026-12-02). Take from the
fork `lobomfz/VIctory-xmem` (no shared history; ideas written as our own code,
or `cherry-pick -x` rewritten; its messages and comments can name the title)
what makes it faster and draw more correctly. Same driver patches as ours
(`tools/radv-um/patches` byte-identical); the difference is in `victory-gpu`.
Branch `xmem-ports` (from main). One step at a time, each with a test or
before/after run numbers.

**Baseline:** run raw-records-1 (branch `heap-image-size`, `VICTORY_UM=1`):
after compiling, frame 3172 ms = preparing 2516, GPU 242, copy-back 260;
1754 draws/frame. Earlier: refreshes 0.9-2.2 GB a frame, watches 4684 / 431
ms a frame (um-4); recording tables 2.4 s, indirect 2.4 s (s-base-on-2).

## Steps (in order)

0. [x] Run xmem itself on this laptop: its one run here (built at f7f0360,
       2026-12-02 01:06 UTC) ended 4 s after start, before any frame: the
       title wrote to address 0 (unhandled), too early for the hang watchdog
       of `title-null-write`. Not rebuilt at d044248: 2.2 GB disk free.
       Its start measured this laptop's CPU reads of card memory: `rep
       movsb` 41 MB/s, streaming loads 973 MB/s. Ours copy with `rep movsb`
       only (`safecopy::copy`), and heap texture fills run at 4-17 MB/s:
       step 3 first among the speed steps.
1. [x] Texture levels written by a host copy, per level (their `dbd059f`):
       (a) the CPU way records the staging copy into a list recorded before
       a copy into the texture and submitted after it, overwriting the
       copy; (b) the whole-texture `host_written` flag stops title-memory
       updates of the other levels for good (`texture.rs` upload shortcut).
       Done: `texture::HostWritten` (recorded / submitted
       masks, bit per subresource, set at submission by `defer_host`); GPU
       way and bindless leave out submitted levels; CPU way leaves out
       recorded ones (shortcut kept for a copy recorded later, submitted
       earlier). Test `a_host_copy_into_one_level_keeps_that_level_once_
       submitted` (list.rs) fails before (level 0 read 0), passes after.
       victory-gpu: 314 pass with `--skip inplace:: --skip memory:: --skip
       watch::` (those abort here on a rejected CS, as before); clippy clean.
       Not run in the title yet.
2. [ ] No refresh and no watch for memory the GPU uses in place (theirs:
       `shadow.in_place()` skips the refresh step; `Shadow::update` returns
       0). Then the 1.4 GB left: `XMemVirtualAlloc` above 4 GiB and
       `XMemAllocDefault` blocks from driver memory (`VICTORY_UM_BLOCKS`,
       device lost before the menu in um-3: find which block hangs).
3. [ ] CPU reads of card memory through a copy queue, and pages the CPU
       reads moved to system memory (their `e790442`, `f68c5c9`): first
       confirm that heap texture fills (4-17 MB/s) read card memory.
4. [ ] Submissions pipelined by default (theirs: a lane thread, 64 in
       flight, present sent ahead): measure our `VICTORY_ASYNC=1` first.
5. [ ] Recording off the title's threads (theirs: the title thread appends
       call words; 10 workers record in order; heap and constant reads
       deferred to when the list runs).
6. [ ] Smaller: texture uploads budgeted per frame by VRAM size; per-dword
       bound of scalar constant loads in records (`245c4a7`; check whether
       ours can read past a record at all).

## Found

- Readers' notes on their code are on the developer's machine
  (`~/victory-data/xmem-notes/`); file:line there is theirs at d044248.
