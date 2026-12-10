# title-read-minus-one

rank: 18  
status: open

**Effect:** the title reads a pointer of all ones from a loaded resource and
stops.

**How sure:** seven holes fixed; what is left is problem 20.

## 2026-12-10

- [ ] The breakpoint kind at another offset, 0x80000003 at +0x4da6315,
      on main (diagnostics build, `E:/Causeway-tools/gate-r1w/main-baseline`,
      a gate's baseline from a warm seed copy) after 16 world lines; the
      branch beside it ran its 300 s. Not seen before at this offset.

## 2026-12-08

- [ ] The breakpoint (0x80000003 at +0x3bf4) again, five minutes in, on
      `claude/bvh-branch` (`E:/Causeway-tools/gate-bvh1/claude_bvh-branch`),
      the branch whose next two runs ended in `list-close-efail`; main clean
      twice. Lead as in crash-4: what a BVH program computes reaching a
      write.

## 2026-12-07

- [ ] Again in streaks: on `claude/overlap` (ASYNC, OVERLAP, DRED off)
      about a dozen runs in a row clean (overlap-run1..inplace-run4,
      wfirst-run1), then 6 of the next 11 stopped: 3 reading through a
      non-canonical pointer (reported as -1), one breakpoint, one read of
      memory never committed; stacks-bind-1 on the very code of clean
      inplace-run1/2, from the same cache. Not the video-memory budget
      (same in clean and stopped runs), not the written list (every run
      since inplace-run2 started from the same one), not a commit leak
      (~4.8 GB outside processes, machine up 5 days).
- [ ] merge-1 (+0x4f9691f): the title builds a pointer as
      `table[i] + offset` from a packed word of a loaded object (type in
      the low 2 bits, table index, 12 bits of offset) and reads through
      it: the table entry held 0x4409_8000_0000_0xxx (a float, 550.0, in
      the high half). The object's page (0x65c970000) is a resource the
      title moved: its physical page shown at 0x8c1a80000 (in place,
      released), then 0x9b7020000, then mapped there 7 s before, still
      owing a disk load's bytes, then written whole by DirectStorage (a
      new load into the physical page; filled first, as it should). The
      table (0x65c91e700, kept on the caller's stack) was not in the
      report: the crash report now follows stack words too and saves
      their pages (`crash::stack_pointers`). Next stop: read that page's
      history.
- [ ] crash-4 (the fourth run with the stack-word report; crash-1..3 clean): the
      breakpoint kind (0x80000003 at +0x3bf4). The title's free asks each
      allocator whether it owns the pointer and stops when none does: a
      tree's teardown (+0x4f46cb0, recursive) freed `[node+0x18]` =
      0x0000_ec75_0000_0000. The node (0x38cb89960, saved) is one of a run
      of like objects (`[vtable][..][u32 n, cap][ptr][u32 n, cap][ptr]`)
      whose second array is empty (zeros) in every neighbour: one stray
      value in the high half of a word, like merge-1's float. The page's
      CPU writes do not reach +0x9978. Its physical page is also mapped at
      0x78cb80000 (+16 GiB, both 59.7 s before), where an in-place buffer
      (0x78cb80000+0x30000) is open, and 39.4 s before the stop a shader
      wrote that page through the page table (in place, so straight into
      the objects). The trail does not say which program (no
      `VICTORY_PROBE_MISSES`). Lead, as in `memory-misses` (the BVH
      programs once overwrote CPU objects in the title's linear view of its
      physical pages; a later run logged far stores from the leaf pass): a
      page-table store at a wrong address. Next: runs with
      `VICTORY_PROBE_MISSES=1` until one stops; the trail then names the
      program that wrote the object's page.
- [ ] crash-5..8 (three with `VICTORY_PROBE_MISSES=1`) ran clean; the
      byte-by-byte watch of in-place pages shown elsewhere engaged only
      once found through the section map (crash-9: 1024 pages, its cap,
      within a second of world entry) and logged no store beside code.
- [ ] crash-9: read -1 at +0x108665: a virtual call through an object
      whose first word is junk (0x4877_c1db_d0a1_c2b2, freed memory read
      as an object). The stack words point into page 0x39fcb0000, CPU
      objects the title writes there; its physical page is also mapped at
      0x79fcb0000, held by a host copy (0x79fc00000+0x400000), and 27 s
      before the stop copy-back through the page table wrote that page
      back whole from the copy (`Shadow::copy_back_page` writes all of a
      page where it differs, taking every difference for the GPU's).
      Lead: a stale host copy written back over newer title bytes (a
      pointer brought back to freed memory; merge-1's old float and
      crash-4's stray word fit too). Copy-back through the page table now
      records the runs it changed and logs runs beside a pointer into
      code, with their bytes.
- [~] The cause found: the declared ranges' merge and copy-back through the
      page table read a piece of title memory, merged the GPU's bytes in,
      and wrote the whole piece back; title threads run meanwhile
      (`VICTORY_ASYNC`), and a write of theirs landing between the read and
      the write was undone (old bytes in CPU objects sharing a page with
      what shaders wrote). The marked pages' copy-back had been fixed so
      already (`safecopy::put_changed`, only the dwords that differ); now
      all three use it (`shadow::put_changed_into_title`, test
      `a_title_write_after_the_read_is_not_undone`). Crash-10 and 11 (the
      copy-back probe, no stop) logged no run beside a pointer into code:
      the undone writes are too rare to catch so. Proof: runs with no stop
      where about one in four stopped.
- [ ] copyfix-1 (the put fixed): stopped all the same, at +0x4e8b4be, a
      virtual call through 0x0000_0000_4fd2_c5e0. The object is one of a
      run of 0xb8-byte records of one class on a page a disk load wrote
      17.3 s before (filled, no write tracked after it: no copy-back, no
      GPU work); every other record's table pointer is whole. In this one
      bytes +4..+0xf are zero: the pointer's high half and a hash at +8
      that the others repeat at +0x20. A write of zeros by dwords, the
      first kept; nothing we track wrote the page. Next: the same runs with
      `VICTORY_ASYNC=0` (do the stops need title threads running while we
      copy?).
- [ ] `VICTORY_ASYNC=0`: sync-1, sync-2 clean, sync-3 stopped (read of
      uncommitted 0x3_0000_74a5 at +0x4faff0a, a tree teardown as crash-9):
      the stops do not need title threads running during copy-back. The
      object (0x38cc63030, model data: names, small indices) holds the
      bad word at +8; its physical page is also mapped at 0x78cc60000
      (+16 GiB, both 9.2 s before), an in-place buffer is open there, and
      5.7 s before the stop a shader wrote that page through the page
      table: the shape of crash-4. The +16 GiB addresses may be the
      title's tiled heap (`CopyPageMappingsBatchX` maps pool pages there):
      a tiled-heap address still showing a page the title uses for CPU
      objects again. The report now names mappings a page-mapping copy
      made (map-1, with `VICTORY_PROBE_PAGE_MAPPINGS=1`).
- [ ] Not the BVH programs: far-1 (store probe on the refit, bounds, leaf
      and copy passes) logged no far store. map-1, map-2 (page-mapping
      probe): the title's page-mapping copies map single pool pages
      ("constant" ranges of one page) and unmap ranges, destinations
      0x50b400000..0x7b1c60000.
- [ ] Caught in the act (watch-1, no stop; the byte watch now keeps the
      pages written last): compute 28918b71 (8 user dwords, dispatches of
      6..1838 groups) wrote in place through the page table at
      0x526d37000.. over CPU objects the title keeps at 0x126d37000
      (-16 GiB, the same physical page): a table of functions, pointers to
      0x1_26d3xxxx and a hash became floats and zeros. It also reaches many
      reserved, uncommitted pages in 0x534..0x687 (tiled-heap addresses
      with no page: dropped). Either it computes addresses the console
      does not, or the tiled-heap page there should not show that physical
      page. Next: its program (watch-2 dumps it) and where its stores'
      addresses come from.
- [ ] watch-2 (stopped: read -1 at +0x50a8109, a lookup through a table of
      packed 16-bit words). Compute 28918b71 (dumped with
      `VICTORY_DUMP_SHADERS`) is a BVH builder pass, one of
      `XboxBvhBuilder.dll`'s run-time programs: each thread writes a
      128-byte box node at B + s8 + thread*128 and its children's parent
      links, B, s8 from the title's arguments. So its node stores go where
      the title asks; the fault is that the tiled-heap page there
      (0x526d37000) shows the physical page the title uses for CPU objects
      at 0x126d37000, which on the console it cannot. In watch-2's report
      another program, compute 5279ae36, wrote four object pages whole
      through a third address of theirs (0xa5e3x0000, a linear view of
      physical pages) 29 s before the stop. Next: how such a page came to
      be shown at both addresses (the store-beside-code line now logs the
      page's mappings: when, and whether a page-mapping copy made them):
      a mapping the console has undone or never made.
- [ ] watch-3 (no stop, 0.7 fps): no in-place store beside code this time,
      but four copy-back runs of 2-3 bytes landed beside code pointers
      ("written back (memory page table)", e.g. 0x7a739729c 0000 -> 4c80),
      from host copies of tiled-heap-range windows 0x688000000 and
      0x7a7000000/0x7a7800000 (+0x400000 each). The page-mappings line was
      only on the in-place path; the copy-back warning now logs it too.
      Next: watch-4 with the same probes.
- [ ] watch-4 (no stop): the pool view and the tiled heap are 16 GiB apart
      (pool 0x2xx, tiled 0x6xx; in watch-2 0x1xx and 0x5xx), each page
      mapped there by a page-mapping copy. One physical page went pool
      0x2533d0000 -> tiled 0x6533d0000 -> tiled 0x693680000 (copies) and
      then to 0x3916d0000 by the title's own mapping 16 s before: a page
      the title reuses after the tiled heap showed it. Physical pages are
      never reused across allocations here (each allocation a new
      section), so the reuse is the title's own. Compute 28918b71 again
      reached reserved tiled-heap pages scattered over 0x541..0x561: its
      parent-link stores go to s9 + ((child << 3 & ~63) - s10) >> 4 &
      0x0ffffffc, so scattered addresses mean child pointers (read from
      what an earlier pass wrote) or arguments that are not the console's.
      Next: watch-5 logs each dispatch's argument table
      (`VICTORY_PROBE_COUNT`, `table ...`).
- [ ] watch-5 (no stop): 7685 dispatches of the BVH box-node pass over 2262 BVHs, all
      in the tiled heap and used in place. Its arguments are root
      constants [node offset s8, link offset s9 (negative: the links lie
      just before the nodes' base), box base s10, flags s11 = 0] and root
      views u0 = u1 = the BVH. Of the 63 unbacked tiled-heap pages it
      reached, 61 lie outside every node span, within 256 MiB above a BVH:
      where parent-link stores of box children holding garbage go.
      Next: watch-6 reads the nodes back after the list
      (`VICTORY_PROBE_BVH_NODES`): are the children garbage as laid down?
- [ ] watch-6 (stopped: read of 0 at +0x4fafc5d). The node check counted
      children outside the BVH mostly in the last group of each dispatch
      counted in threads: slots past the thread count, never written (the
      check's mistake); 33 in whole groups, none on a page the pass
      reached. The pass's wave64 prefix sum runs right as two waves of 32,
      whole and last groups (`lane_tests`). The stop's report: the object
      (0x30e76e510) is on a physical page shown also at +16 GiB
      (0x70e760000, an in-place buffer open over it), where copy-back from
      the page-table copy of 0x70e400000+0x400000 put 2-4 byte runs 26 s
      before; the title's own writes to the page show only at its CPU
      address. Lead: a copy-back over a page the title wrote through
      another address since the copy took it puts the copy's stale bytes
      back. Next: watch-7 with `VICTORY_PROBE_STALE_BACK` counts it.
- [ ] watch-7, watch-8, map-3 (no stop). No copy-back beside code in
      watch-7/8, so the stale write-back probe had nothing to catch (it
      kept bytes only for pages shown elsewhere when taken). map-3: the
      page-mapping copies take pool pages from the title's linear view
      (0x9b6000000, 3.9 GiB), not from 16 GiB below; the CPU addresses
      16 GiB below tiled-heap pages are the title's own mappings, made at
      the same moment. watch-6's byte watch caught the stop's cause 26 s
      before: copy-back from the page-table copy of title buffer
      0x70e400000+0x400000 put 22 bytes of floats at 0x70e76e500 and zeros
      over 0x70e76e518..: the object at 0x30e76e510 (same physical page),
      whose bytes title memory held and the copy did not (the copy older
      than the object). An in-place copy was open over that page too, and
      a host copy of a buffer takes such pages from in-place ones in the
      page table (`memory::table_into`). Next: the probe now keeps block
      hashes of every page a copy takes (watch-9).
- [ ] watch-9, watch-10 (no stop, no copy-back beside code): the stale
      write-back probe over every page taken found pages with one 16-byte
      block "stale" among thousands the GPU changed (watch-10: 145 of
      4096 checked), what 16-bit block hashes give by chance; at 64-byte
      blocks (watch-9) 2 such pages. No sign yet of copy-backs undoing
      title writes outside the stop's event. Probe now at 32-bit hashes.
- [x] watch-11 (no stop): at 32-bit block hashes the stale write-back probe
      found 14 real cases, all in one 4 MiB copy (0x96a400000): title
      memory held floats in blocks the GPU never changed, and the copy
      (zeros) was about to be put over them. Cause, from the code: the
      page-table and declared-range copy-backs open the page for their put
      (`gpu_writing`) and take it again after (`Tracked::taken`, guarded,
      unchanged); a title write (or another copy's put) while it was open
      landed with no fault and was left out of the copy, and the next
      copy-back put the copy's old bytes over it. Also a write between the
      changed check and the title read was taken for the copy's bytes from
      before. Fixed: the page is read back after the take and marked
      changed where it differs (`watch::written_while_open`, counted in
      the "change checks" line), and the changed check runs again after
      the read (page-table and marked copy-backs).
      shortcut: a title write landing between that read and the put, on a
      dword the GPU changed too, still loses to the GPU's (a
      compare-exchange put would keep it).
- [ ] putrace-1 (stop, with the put-race fix): the title's object at
      0x290b8f3c0 had its code pointer's high dword made 0x000289c5 by a
      page-table copy-back 3 s before, through 0x690b8f3c0 (the copy of
      0x690800000+0x400000; the page shown at both, mapped by one
      page-mapping copy). Another dword nearby got 0x0002bcb5: small
      integers, 1-3 blocks a page over 0x690b8..0x690be (a scatter). The
      fix's counter (written while open) stayed 0; the stale probe had no
      take of that page. putrace-2 (no stop): no copy-back beside code; 7
      stale pages in another 4 MiB copy (0x96bc00000, shown nowhere else).
      Next: the miss probe now names the programs whose page-table writes
      marked the page (`writers=` on the mappings line).
- [ ] putrace-3 (no stop), putrace-4 (no stop; two copy-back runs beside
      code), putrace-5 (no stop; one). The writer probe names the program
      both times: the BVH box-node pass, 0.0-0.1 s before, through the
      page table into a host copy (putrace-4: 0x532334380, putrace-5:
      0x5480aada8; values like parent links). putrace-5's node probe (now
      as many nodes as the dispatch's threads): 11 of 7512 dispatches laid
      down box nodes whose children are floats (0x46efe00c, 0xc6c55ffd:
      bounds, not node pointers), and their parent-link stores reach up to
      256 MiB above the view (frame 1537, BVH 0x53d100100, links to
      0x5404..0x547; the event's page 0x5480a0000 is in reach). The
      program forms addresses as the console does (32-bit offset added
      unsigned to the root view, `raw_view`), so its inputs (the level
      below, read through the page table) are not the console's. 7 of the
      11 are views held twice (an in-place copy of 0x53d100000+0x20000 and
      the host copy of 0x53d000000+0x400000 in video memory, which takes
      the page table), 4 by a host copy alone. Next: the same count with
      ASYNC=0 and no OVERLAP (sync-4): gone means submissions overlapping
      (a refresh for the next submission over undeclared page-table
      writes of the one running).
- [x] sync-4 (ASYNC=0, no OVERLAP; no stop): 34 dispatches with float
      children, 10 copy-backs beside code, so not submissions
      overlapping. Their parent links were the very addresses copy-back
      put beside code pointers (0x73ce3fcfc, 0x73ce43d44: frame 1483, BVH
      held by an in-place copy of 0x739600000+0x10000 and the window
      0x739400000+0x400000). Cause: two memories for one page. Small
      section views were opened in place; an access spanning two of them
      made a 4 MiB loose window over them all (onecopy-2's probe: 16
      logged), and the page table gave the window those pages, so a BVH
      pass writing through a view in place and the next reading by
      address (the window) saw different bytes: box nodes from stale
      memory, floats as children, links over CPU objects. Fixed: the page
      table ranks copies (`memory::Kind`): a loose window yields pages
      used in place, a buffer's own copy still takes them; and a buffer
      or loose range that a host copy already holds whole takes it rather
      than opening in place. onecopy-3 (sequential): 0 copy-backs beside
      code, the bursts of float children gone (the 1-3 left are mostly the
      probe reading the window, not the copy the GPU used). Next: crash
      runs in the usual setup (ASYNC=1, OVERLAP=1), then the merge gate.
- [x] onecopy proofs: onecopy-async-1 (ASYNC=1) and onecopy-proof-1
      (300 s, ASYNC=1 OVERLAP=1, 1134 ms) clean, no copy-back beside code.
- [x] merge gate. gate-onecopy (branch with OVERLAP, so main refused the
      switch): branch clean, 978 ms. gate-onecopy2 (both without OVERLAP):
      REGRESSION, main 899 ms (GPU 598), branch 1495 ms (GPU 830). From
      2.5 min in, the branch's 15-25 list submissions took about 1 s each,
      every 2 s, where main's took 250-300 ms. Memory used was the same
      on both sides. regr-timing-1 (branch without OVERLAP, ONE_EXECUTE +
      GPU_TIMING, 300 s) did not reproduce it: 959 ms, GPU 552, no
      submission over 434 ms. So it was a stall in one run, not a lasting
      cost. gate-onecopy3 (rerun, both without OVERLAP): no regression,
      main 917 ms (GPU 555), branch 934 ms (GPU 589), no crash. Its slowest
      submission was 858 ms on main and 520 ms on the branch, so such stalls
      happen on both sides.
- [x] merge of origin/main (215 commits: VMM, Vulkan, xmem) into
      claude/overlap. Main alone loses the device at start on the GTX 1070:
      the backend plan made the 2^40-byte reserved address space the
      default, and creating it removes the device (omerge-1: no world
      frame). Fixed: opt-in with VICTORY_RESERVED_VA=1; write watch under
      tests only by the test's switch; Vulkan device tests only with
      VICTORY_VULKAN=1 (victory-gpu lib 553 passed, was aborting).
      omerge-2 (300 s, ASYNC=1): crash at a new address, a read of -1 from
      a CPU object (0x1302c6bf0) whose page is also shown at its +16 GiB
      alias, held in place there (0x5302c0000+0x10000). The branch alone
      had 4 clean 300 s runs. Suspects from main: section views now known
      to the GPU side (more in place), write watch on by default (takes
      copy only the 4 KiB parts the OS saw written). The bytes written
      over the object were fp16 bounds (+-65504, +-min normal): a box
      started empty, so a compute pass storing through a wrong address,
      as the BVH pass did. omerge-3 (probes): clean, 24 stale puts (the
      branch's probe runs had 0-65). omerge-4..6 plain: clean, 884, 908,
      1034 ms. So 1 crash in 5 merged runs, against 0 in 6 for the branch
      alone. Merged into main and pushed. Next: when it crashes again,
      the writer of the alias page (MISSES probe) and an A/B with
      VICTORY_WRITE_WATCH=0.
- [ ] A neighbour (2026-12-08, release build of branch claude/detile-wide,
      E:/Causeway-tools/gate-bvh1/release-detile): access violation at
      image+0x4f28df1 reading 0x500035c0 (unmapped), a minute into the
      world. The same site read -1 on 2026-11-29 (notes/mark-load-2).
      The branch only changes our detiling shader (host textures, no
      title memory); its rerun was clean, so an intermittent of this
      family: the title follows a pointer it read from memory that a
      GPU pass or copy-back left wrong.
      Again (2026-12-08, release build of claude/exact-split, `runtime_memory`
      answered from the allocation record): image+0x4f28e0f reading
      0x50000e28 (unmapped) after 6 world lines (gate-bvh1/release-by-alloc);
      two reruns clean. Two of ~18 release runs that day.
      Again during loading (2026-12-09, release, main defaults, before
      the world, gate-bvh1/g5-ip-def3 and g6-wc-def1): image+0x555caaf
      reading 0x500122d0 and image+0x555caa2 reading 0x500007c8; 2 of
      about 10 default runs that day. One load crash with everything
      copied (VICTORY_IN_PLACE=0, g5-ip-one2) read 0xf at image+0xf6349.
