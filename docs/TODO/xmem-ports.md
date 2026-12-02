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
3. [x] Not ours: CPU reads of card memory (their `e790442`, `f68c5c9`,
       `82d0777`) matter because xmem moves title pages to video memory.
       Ours never does: title pools are host-cached system memory
       (`um/driver.rs` `ram` kind), and nothing calls `paged(.., true)` or
       `place`. The 4-17 MB/s fills were s-fill-2, without `VICTORY_UM`, on
       the "in pieces" path (copies that fault). Under `VICTORY_UM`
       (raw-records-1) fills run 161 MB in 381 ms and heap texture uploads
       take 256 ms of the 2516 ms preparing; the frame goes to 3044
       refreshes (926 MB), moves 427 ms and watches 460 ms: step 2.
   Found (2026-12-02, `VICTORY_UM_BLOCKS=virtual@<mask>` bisect, runs
   umb-*): the device loss is GTT room, not a wrong block. The kernel
   logs `Not enough memory for command submission!`. GTT is 7.6 GB here
   (`mem_info_gtt_total`, half of RAM); the 8 `XMemVirtualAlloc` blocks
   total 2.9 GB, the first two 1.16 + 1.28 GB back to back. Each alone
   reaches the world, blocks 2+3 too; 0+1 hang, 0-3 and all-but-5 lose
   the device. Block 0 alone peaks at 6371 MB GTT used (pools 1162 MB).
   Next: serve a block only while the GTT has room for it, the rest from
   the host as before; then measure refreshes against raw-records-1.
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
