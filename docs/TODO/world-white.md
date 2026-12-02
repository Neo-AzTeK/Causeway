# world-white

rank: 25  
status: open

**Effect:** on the Linux laptop (vkd3d-proton), once our passes build with
Wine's compiler (`rootsig.rs`), the world draws (indirect drops near zero)
but world frames present near-white (runs s-world-4, s-white-3).

**Not this laptop only:** the owner sees the same white on Windows with an
RTX 2060 Super (native D3D12, 2026-12-01): not vkd3d-proton, RADV, wave64
hosts or this laptop's memory (`laptop-memory`).

**How sure:** the earliest wrong step is measured on one run (s-white-3,
every target of two white frames dumped); with the program made, a world
frame's depth fills and it is not white (s-noskip-1), but later world frames
are not seen yet. Rank is a placeholder for the
owner.

## What the dumps show (s-white-3)

- The main scene depth (the 1280x720 depth-stencil target) holds nothing
  but a thin band at the bottom edge: no draw of the frame writes it (its
  dump names no writer). The scene's full-size float colour targets are
  black. So the world's geometry never reaches the scene: only sky, sun
  glare and full-screen passes do.
- Exposure works on what is there: the frame's average-luminance target
  holds ordinary values (tiny-target log lines), the light passes downstream
  of it are bright, and the tone-mapped full-size targets saturate. White
  is a sky-only scene tone-mapped, not a broken exposure pass.
- The skipped programs (`vkd3d-compute-recursion`) are dispatched every world
  frame. One of them is shaped like GPU culling: many atomic adds and stores
  into read-write buffers, one with a 16-byte stride (indirect arguments).
  Never run, its visible lists and draw arguments stay empty, and the
  scene's indirect draws draw nothing. Likely the earliest wrong step; the
  three others write images (two) and one buffer.
- After the white frames the device was removed (after a long stall while
  memory was paged through swap), and every later frame is black because
  nothing draws (`VICTORY_SURVIVE_REMOVAL`). That black is not this
  problem's; earlier runs' black world frames may share this cause.

## With the pass made (vkd3d-proton fixed, no skip list)

- s-noskip-1, a world frame: the main depth holds buildings, road and wires
  (about half the screen covered, against almost nothing before), and the
  presented frame is a dark fade-in with a subtitle, not white. The link
  from the culling-shaped pass to the empty depth is shown.
- s-emit-1 (the prefix's old vkd3d-proton, our emitter's single back
  edges, no skip list): the four pipelines made; its one world frame has
  the main depth partly covered and is not white.
- s-final-1 (vkd3d-proton master, a new build with a cold shader cache):
  the one world frame is black, nothing drawn yet while pipelines are
  made; not evidence either way.
- Not yet seen: later world frames (both runs ended on `title-null-write`
  within a few world frames, with many pipelines still being made).

- Not fixed: in s-rec-1 (no skips, no capture) the owner saw the world
  white again, later than the frames checked so far, which were only the
  world's first ones (a fade-in). The empty depth in s-white-3 was with
  the culling-shaped pass skipped; why it is white with the pass made is
  open.

## With every pass made (s-white-5, no skips)

- A captured white world frame has the same signature as before: main
  depth empty, scene colour targets black, tone-mapped output saturated.
- The depth pass is a run of indirect mesh dispatches whose arguments one
  pass resets each frame and a short chain of indirect compute passes
  fills (culling). In the white frame the chain runs with work, yet every
  mesh call of the depth pass gets zero groups; in a frame whose depth
  filled (s-noskip-1) some of them had work. The culling decides nothing
  is visible: its inputs (camera constants, an occlusion pyramid) or our
  translation of its atomics are the suspects.

## The camera cut (s-dxc-1, s-budget-1)

- The world's first shot draws geometry; the white starts at the first
  frame of the next shot: the culling's view data (planes, projection)
  changes wholly there, and from then on its two final passes find
  nothing visible although their candidate lists are full.
- Not the occlusion pyramid they gather: it is read before this frame's is
  built, and the one left by the frame before reads as far everywhere.
- The white lasts until the device is lost, minutes later: every black
  frame after it starts with the loss (amdgpu: not enough memory for a
  command submission), never a next shot. Through the white our buffer
  copies and the GPU's share of system memory grow steadily: the title is
  loading. On a 32 GB machine (Windows, NVIDIA) the intro went on.
- Open: whether the new shot's surroundings are not streamed in yet (the
  laptop runs at a fraction of a frame per second, paging through swap),
  or the culling's test fails on its data.

## Copies in video memory (s-gpuup-1)

- Buffer copies in GPU upload heaps (`crate::upload`): the GPU's share of
  system memory stayed well under the kernel's limit through the white,
  and the device was not lost (no amdgpu error in the kernel log). The
  device loss after the white was memory, as thought.
- The white is unchanged: the world's first shot drew, the next frames
  captured were white. Later, from a frame that bound many pipelines for
  the first time, a captured frame was black, and the last frames drew
  far fewer draws, then none, before the title's watchdog ended the run
  (`title-null-write`, same site as before). Whether that black is a cut,
  a fade or a new failure is not known: no target dumps were taken.

## Whole culling buffers (s-cullbuf-2..5, 2026-12-01)

- `VICTORY_DUMP_BUFFERS=*:<bytes>` missed the culling chain's buffers: it
  noted only heap views, and the chain binds them through tables. It notes
  table buffers of listed frames now (`probe_small`); s-cullbuf-5 dumped
  them.
- The final passes' 26 MB output is not empty in a white frame: about 400k
  words set, in its second to sixth MB, and it changes between world frames
  3 and 5. The 4 KiB `VICTORY_PROBE_READS` window saw only its zero start,
  so "find nothing visible" read from those lines is not shown. Its first
  records repeat one 3-word pattern (packed bounds?), meaning not known.
- In s-cullbuf-5 world frames 3 and 5 were both white (the cut came before
  frame 3), so no good frame to compare yet: capture world frames 1 and 2.
- Runs on this laptop fail half the time before the frames needed: a GPU
  page fault in compute work in the world's first frames (s-cullbuf-3,
  kernel: UTCL2 permission fault, TCP), the smoke's early stop on a slow
  story load (s-cullbuf-4), the known breakpoint and null-write crashes.
- Wildcard dumps are too big here: s-cullbuf-7 wrote 10 GB for one frame
  and filled the disk. Use exact `<address>:<bytes>`, one or two frames.

## The culling's two paths (s-noskip-1, s-white-5, s-cullbuf-7, s-cullcount-1)

- The depth pass's mesh records live in `9146`'s 32 KiB UAV; `9146` fills
  them from what `fc5e` and `0452` (indirect compute) leave. The title
  sizes `fc5e` and `0452` through records in its per-frame low-memory ring
  (no earlier pass in the list writes them).
- Good frames (three runs): `fc5e` 662 groups, `0452` none. White frames:
  `fc5e` 3 to 168, `0452` about 378, and the main mesh programs
  (`7972997d`, `b7a81f5b`, `30332cf8`) get zero groups. So the title
  switches paths at the cut, and the `0452` path yields no visible work.
- The records are not stale on our side (`VICTORY_PROBE_COUNT`,
  s-cullcount-1): zero when recorded, then title memory and our host copy
  agree when the GPU reads them. Who fills them after recording (title CPU
  before submit, or a GPU pass through the page table) is not shown.
- `0452` is a wave64 program; this card's caps (32 to 64) leave
  `wave64_native` off, so it runs as on NVIDIA. Which form it got (halves,
  waves of 32) is not checked.
- In s-cullbuf-7's listed frames `24f9` and `ebe4` never ran; in s-cull-2's
  white frames they did. Not explained.

## The counts frame by frame (s-cullcount-1)

- Each world frame runs the chain twice in one list: `9146` (16 groups,
  reset), `fc5e`, `0452`, `9146` (indirect), then `fc5e`, `0452`, `9146`
  again. The second `fc5e`/`0452` records are zero in every frame.
- Frame 2299 (first world frame): `fc5e` 662, `0452` 0, then a second pass
  in the same frame `fc5e` 662, `0452` 678; 2300 the same (662/678). From
  2301 on: `fc5e` 26 to 172, `0452` 245 to 802. Captures 2300 and 2301 are
  the dark title card ("Vice City, two years ago"), 2304 and later white:
  no world frame of this run drew, so its "good" frames are a title card.
- `0452` is the only program of the chain that has work only in the white
  path; with 0 groups in good frames its translation was never checked in
  a frame that drew. It is a per-cluster cull, one group per cluster:
  lanes load vertices, LDS tree reductions build bounds, a group-wide
  `ds_or` tests facing, a pyramid gather tests occlusion, and one lane
  appends the cluster (`buffer_atomic_add`, `buffer_store_format_xyzw`).
  Under `wave64_native` off it gets two halves of 32.
- Test of the halves form: `VICTORY_PROBE_WAVE64=0452…,fc5e…` asks both for
  native waves of 64. No result yet: s-wave64-1 stopped on the slow story
  load; s-wave64-2 and -3 ended in a whole-machine reboot from a fatal PCIe
  error of the discrete GPU (kernel: `amdgpu … pci_channel_io_perm_failure`,
  `AER: device recovery failed`, 13:14 and 14:58 on 2026-12-01; the first
  before the title logged anything, the second still loading). The first
  reboot left `world-white`'s new commit as empty git objects (moved to
  `~/victory-data/git-empty-objects-20261201`, branch reset to its parent).
- `17af85f1`, `477b52e7`, `8b437ab6` (untranslated, whole-wave section) are
  dropped every world frame, in s-noskip-1 too; they are not in the chain.

## `0452`'s translation read (2026-12-01, from its dump)

- Its DXIL (PSV0): 128 threads, no wave size pin. It has no lane exchanges
  (no DPP, swizzle, permute, `mbcnt`, lane reads but first-lane), so it
  never takes the halves form; `VICTORY_PROBE_WAVE64` tests nothing here.
- Its branches before barriers test values every lane reads from one LDS
  address (frustum flag `ds_or` at 0x4f8, bounds at 1548 and 260..), so
  they agree across host waves of any size; every LDS step of its tree
  reductions has its `s_barrier`. Its append (`buffer_atomic_add` by
  `soffset`, then `buffer_store_format_xyzw` by index) is word for word
  `fc5e`'s, which works in good frames.
- Its three exits: frustum (0x51c, none of its 128 vertices inside), the
  pyramid (0x1028, goes on if bound depth `v5` >= the min of up to 16
  gathered texels `v18`, 1.0 where none is taken), facing (0x1178, no
  front triangle). No translation fault found by reading; which exit ends
  its groups in a white frame is not measured.

## `0452`'s exits measured (exits-2, 2026-12-02)

- `VICTORY_PROBE_PLACES=0452…:518:1020:116c:11c0`: in every world frame,
  white ones too, most of its groups pass the frustum and the pyramid, and
  each run appends 50 to 590 clusters (place `11c0`). It does not find
  nothing visible: the loss is after its append (`9146`, the mesh records).
- Its append's atomic returns 0, 1, 2, … per base (`0x7e0`, `0x7f0`, …),
  so the atomic is right. A place on the atomic itself (`11b4`) makes the
  program refuse to translate ("structured buffer of unknown stride").
- With `0452` refused (exits-1) the world is white from the same frame:
  its output is not what makes or breaks the picture by itself.

## The scene is drawn; the white comes after it (exits-5, exits-6, 2026-12-02)

- `9146` only resets mesh records to `(0, 1, 1, 0)`; `0452`'s atomic is
  what counts their groups. With `VICTORY_PROBE_COUNT` now on indirect
  mesh calls (exits-5), white frames have 70 to 400 mesh calls with work,
  host copy equal to title memory after the list.
- Target dumps of a white frame (exits-6, world frame 12): main depth and
  G-buffer hold the characters, street, palms; the lit scene colour (640x360
  and 1280x720 float) is a normal dusk picture. The 1920x1080 output
  `fdce2a0a…` writes is white.
- Not exposure (an earlier reading here was wrong): `c3ed…` and `4996…` are
  a per-tile depth min/max (`4996…` reads an 80x45 R32G32 target: 16x16
  tiles of 1280x720); their large values are far depths.
- The output's chain is the title's upscaler DLL: `6a6c7b7f…` reads history,
  scene, depth and motion, then `ba578b59…`, `17af85f1…`, `477b52e7…`,
  `8b437ab6…` were dropped (not translated), then `fdce2a0a…` writes white.
  `victory translate --list` on the DLL: 25 of 29 programs emitted.
- Fixed in the translator (d26195c): the three whole-wave ones read a wave
  OR back from lane 63 after the section; `ba578b59…` stores one channel.
  29 of 29 emit now.
- fsr-1 (d26195c): the world is no longer white. Frame 1140 presents the
  dusk street (palms, wires, buildings); the upscaler's 1920x1080 output
  holds the scene in frames 1138 and 1140 (white in exits-6). 1138 is a
  grey fade, but the last 1920x1080 target dumped in it (`0xc30cca4410`)
  is white. Only two world frames were captured (0.1 fps).
- Left: geometry missing or blocky (the main-depth gap below); three other
  whole-wave refusals (`5dc3…`, `6f22…`, `926c…`, also in exits-6).
- Speed as the cause is not supported: in long-1 the world's 3D frames stay
  white for 120 frames (then the known `int3`), while a 2D credits card in
  between draws right; a per-frame adaptation would have settled by then.
- Not all world geometry reaches the main depth: other targets (the
  `34fb51…` and `f0c91b…` passes) show a car and buildings it lacks. Second
  problem, after the white.

## Another tree checked (lobomfz/VIctory-xmem, 2026-12-01)

- No fix for a white world there, and no issue about one; its users reach
  the world. Its history is one squashed commit, so when it was fixed, if
  it ever had the problem, does not show.
- Its culling-related fixes are already in ours or do not apply: level
  gathers read as four texel loads at the level (our `gather_at_level`
  since 2026-11-24, same texels and offsets); grouped `s_buffer_load`
  bounds (its #59: ours reads one dword per load through host views).
  Its texture read-back to title memory (`texback`) is for the ocean's
  maps only.

## Next

- [ ] Which of `0452`'s three exits ends its groups in a white frame,
      with `v5` and `v18` (no probe does this yet: a per-exit counter in
      the translation, like `VICTORY_PROBE_STORES`). Frustum points at its
      matrix (the 456-byte view record), pyramid at the texture or depth
      convention, facing at its vertex reads.

- [x] A no-skip run capturing sparse frames well into the world (with
      target dumps): walk back from a white frame again (s-white-5).
- [ ] What the culling chain reads in a white frame against a good one:
      its candidate lists and constant buffers (`VICTORY_PROBE_READS`, now
      on indirect calls too). Next: in s-cullcount-1's `count` lines,
      `fc5e`/`0452` sizes in good and white frames; then what `0452`
      writes for `9146` (its UAVs, exact-address dumps) in a white frame,
      and whether its translated form (halves or 32) is right.
- [x] Ruled out: our indirect clamp's list budget (`VICTORY_OFF=budget`,
      s-budget-1: the same white, the culling's records still empty);
      Wine's HLSL compiler for our own passes (Microsoft's
      `d3dcompiler_47` beside the binary, s-dxc-1: the same white);
      the host's wave size (RADV forced to waves of 32: still
      white, owner-observed); the occlusion pyramid (in a white frame its
      tiles hold the far distance: it hides nothing); the culling reading
      depth metadata we lack (its pyramid pass reads the depth buffer
      through ordinary views).
- [ ] s-white-4 (no skips): the device was removed in the world, right
      after a submission running the culling-shaped pass among others; the
      window kept showing the last frame (white, interface text fine), and
      every capture after it is black. Next run: DRED on, captures from
      the world's first frames.

- [ ] With copies in video memory, a run with target dumps of the frames
      after the white (from the frame that binds many new pipelines on):
      is the black frame a cut or a failure?
- [ ] A world run that outlives `title-null-write`: world frames neither
      white nor black once pipelines are made; then close this problem.
- [ ] Which draws write the main depth on Windows (other machine), and
      whether they are indirect with arguments that pass writes.
