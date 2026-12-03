# scene-blocker

rank: 1  
status: open

**Effect:** the interior shot is still wrong: most lit surfaces come out far too
dark, and rooms differ between runs of one binary. Fixed losses are no longer the
blocker.

**How sure:** partly. The fixes below are measured on the window shot; the open
items are not explained.

## Fixed

- False colours and staircase tiles in the composite: fixed (merged).
- Bottom-edge triangles: fixed. They came from our rectangle completion, which
  took the fourth corner from the wrong vertex. One title run so far, not yet
  cleared of regressions.
- Frosted glass and yard people now show in the shot.

## Next

- [x] The sun's shadow mask was never written on hosts without unordered
      access to its format, so every light it gates gave nothing; it takes a
      stand-in now, and the girl, shirt and yard get the sun.
- [ ] Walls and bunk stay dark: they face away from the sun, so the missing
      part is bounce/indirect light. One of its low-resolution targets stays
      empty in dark runs; find what should fill it.
- [ ] Surfaces far too dark in most runs (also no warm sun light and no bounce
      on them, and no lifted shadows), lit in a few; this is not the room's
      arrival (it stays dark after). Lit and dark come in streaks by time of
      day, whatever the build: several builds were lit in the same half hour,
      then all dark for hours. So a state that one run leaves for the next
      decides it, not the code. The title's saves, its clock and the time of
      day are ruled out: lit and dark runs show the same sky and yard, and
      the dark room lacks both the sun inside it and the bounce on the walls.
      The first separating target is the sun shadow mask (written by the
      tiled cascade programs): lit .034-.046 mean, dark .003-.008. Their
      compares read 0 in dark runs, and their plain samples read with the
      wrong filter in lit runs too, so a lit run is not a correct one.
      Cause shown offline on this driver (ignored probe test on branch
      `claude/static-samplers`): a DXIL pipeline loaded from a pipeline
      library uses each static sampler by its position in the order the
      device first saw distinct static samplers; a process that saw them in
      another order samples with other samplers, and while the library and
      the loaded pipeline stay open, a plain remake returns the same wrong
      code. Root signatures are made from many threads, so the order and
      the picture change per run.
      Fixed on branch `claude/sampler-slots-f30f9d` (`pipeline::samplers`):
      title pipelines get no static samplers; each distinct sampler has a
      slot in a reserved part of every host sampler heap and a stage's
      samplers are one descriptor table, so the offsets sit in the root
      signature and a different layout can only miss the library. A
      two-process test reproduces the fault with static samplers (ignored
      control) and passes with the slots. In the title, with a reused cache
      folder (dark 5 of 6 before): lit 2 of 2 judged runs (a third never
      reached the frame), the mask at the lit level, and its tiled cascade
      program's compares and plain samples read as decoded, which no run
      before showed; the first run on an empty folder is lit as well.
      Open: one of those runs shows two thin dark streaks over the window,
      not judged.
- [x] Withdrawn as causes of the darkness: the commits of the fork-ideas
      merge (lit and dark on the same builds), and every input of the
      lighting programs held in title memory (no binding slot separates lit
      from dark runs).
- [ ] The room arrives during the early world frames, a few frames earlier or
      later per run, so a capture taken then shows walls missing or blurry. Our
      texture queue is ruled out (waiting for it changed nothing). Capture later,
      once draws per frame have settled, and compare draw counts, not brightness.
      Open: whether our load speed moves the arrival.
- [ ] Most surfaces have no base colour (empty texture slots). A missing
      ambient term on dark walls is inferred, not shown.
- [ ] Blue-white blocks on a tile grid came with the placed-view alias (a view
      that only reads reads the writer's image): gone with it reverted, so it is
      reverted on main. They are already in the lighting pass that reads
      per-tile light lists, come and go from frame to frame in the interior
      shot, and the wrong input is not known. With the alias reverted the
      blocks still come in some late frames.
      Measured offline (scene `wrec-19`, and capture wrec-38 of the alias
      branch `claude/placed-alias-ambient`, kept unmerged):
      - The placed view the lighting draw reads as a shared-exponent colour
        image (zero on main) is filled, with the alias, from a 32-bit integer
        image that one tile program writes only for tiles its classifier
        lists by four material ids (characters). The alias makes that
        program's tiles the cool-blue blocks at the bunk and changes no room
        region (wrec-38 against wrec-35: bunk corner -3.5, papers -4.0, whole
        -2.3 stops, as before). So that image is a character term, its zero
        on walls is the title's, and it does not explain the dark room.
      - The per-tile light list (7680x90, 32-bit): light i of 8x8 tile x is
        at column i*160+x, one row per tile row; only lights 0 and 1 hold
        data. The bunk corner's tiles hold 0 for both. Its writer for tiles
        without flag bit 6 multiplies by two compares against the lights'
        cube shadow maps (768x768x3, 16-bit depth, title sampler
        less-or-equal); at a bunk tile the stored depth is well in front of
        the reference (0.51 against 0.71, 0.43 against 0.60), so both lights
        are shadowed there by the title's own maps: the zero list is right.
      - At a bunk pixel the lighting draw's whole sum is 0 up to its output
        (sun shadowed, both point lights shadowed); nothing ambient enters.
        Its 256x16 four-channel input (16 tiles of 16x16, asset texture)
        reads red 0 and green/blue ~0.03 there: what it is, not known.
      Open: which input gives these surfaces their ambient or bounce light
      in the real game, and why ours gives none. Restore the alias only once
      its blocks are explained.
      Measured offline 2026-12-03 (wrec-19, lane values of 207:583 at the
      bunk pixel joined with `shader-info --disasm` of 1702071f810bed34):
      - **The program has no ambient, probe or bounce term.** Its colour sum
        is three things: (1) the cluster-light loop (the 3D image at 0x1680
        gives a light bitmask, 6 = lights 1 and 2 at this tile; each light's
        visibility is `image_load #7801` at 0x1ca8, which is 0 here, so the
        loop stops at 0x3b60); (2) `#2931` at screen uv (0x3f34), times
        (1 - F), times the 1/pi albedo; (3) `#16519` at screen uv (0x3f18),
        times F. #2931 and #16519 are 0 here. The other reads are not light:
        0x060c-0x0630 (four 2D samples at uv about 0.54,0.56) are fog
        extinction colours that go into exp(-k*distance) at 0x39a8; 0x07fc
        (the 256x16 asset #16524) gives the surface's diffuse reflectance
        (see below); 0x0afc is the sun shadow mask, 0 here.
      - **#2931 is the sun, and it is the tile programs' result, not
        ambient.** 195:58 (compute 34fb51b8a0312e82, 8x4) loads #7709 at
        0x2a4 (`s[40:47]` = table offset 0x1e0 = slot 881055), scales it by
        the exposure (147.29), denoises it with gather4s of its neighbours
        and stores it packed as R9G9B9E5 into #2931 (UAV slot 881063).
        #7709 holds the sun's lit colour: 88.5% zero, white on the yard and
        the girl is not in it (she is lit by another term of #2931). The
        room is black in it; its mean is 0.11 only because of the yard.
        #7709 is written by 195:17 (compute 2dc364df5d3278b8, 17640 groups)
        and 195:32 (940c2635dc1312f4, 11160 groups), the two classes of 28800
        groups of 8x4; the 7200-entry tile list #7715 (R32_UINT, y<<16|x of
        a 16x8 or 16x16 pixel tile) is filled by atomics, so **its order
        differs every run** (3489 of 7200 entries moved between two runs;
        the set of each class does not). So a lane of 195:17/195:32 cannot be
        aimed at a pixel: the bunk tile (1056,528) is in the second class
        (index 3600 + n, mode 16x16). A lane of 195:58 can (group = pixel/8,
        pixel/4).
      - **Where the room gets its light in our picture.** The wall pixel
        (200,300) is drawn by another pixel-shader variant (207:43,
        48e74d16cbfa45e3) and ends non-zero (0.054, 0.044, 0.036) from the
        same cluster-light loop (accumulators 17.6, 15.1, 13.1 before the
        exposure); its #2931 and #16519 are 0 as well. The shirt is drawn by
        207:783 (78a7a69c077ecfdc). So the room is lit by the two point
        lights alone, and the bunk corner has none because #7801's
        visibility word is 0 there. Over the whole picture lights 0 and 1 of
        #7801 hold partial words in the upper-left walls and ceiling and 0 in
        a large lower-right block (floor, bunk corner, papers); the
        lower-right is exactly where our regions are darkest (bunk -3.6,
        papers -4.0 against walls -2.2).
      - **The zero is made by 205:51** (compute 5cf00dc39042edaf, 4x8, 160x90
        groups, deterministic lanes: `--values 205:51 --lane 133,66,0,0`
        gives 2590 values): three `image_sample_c_lz` of the 2D-array
        shadow maps at 0x573c, 0x57c4, 0x5950 return 0. First light: cube
        face 2 (+y), slice `face >> 1` = 1, uv (0.141, 0.708), reference
        depth 0.711; second: slice 1, uv (0.427, 0.710), reference 0.600
        (the stored depths 0.51 and 0.43 are the earlier session's).
        The shadow maps (#3054, #3057, D16, 768x768x3) hold a static part
        (slices 1 and 2) and a dynamic part (slice 0, the draws of list
        130 and 133). **Correction of an earlier note here: the frame does
        not build the static part.** Its sources (#3063, #3060, #3105) have
        no writer in the frame (`--writers`: "recorded contents at the
        frame's start"); 130:63/67/71 (ec982aaadc623a49, 58 instructions)
        copy them one to one into the twins (#3385, #3387, #3511: gather4,
        unorm stores, no scale), the twins go through staging (129:21-27,
        132:1-7) as same-format D16 copies into #3054/#3057. So the static
        depth the lookup reads is **what the recording run had built before
        this frame**, not something list 130 draws; nothing in the replay
        of this frame can be wrong for it except the lookup.
      - The 256x16 asset (#16524, BGRA8, 22.7% zero) is not a colour grade
        (not close to identity under any channel order): a palette of warm
        oranges and dark reds in its rows (tile 8, row 0: 229,79,2 as bytes).
        It is sampled with the three channels of the image at 0x920
        (0.578, 0.609, 0.598 at the bunk) as x, y and tile, gives (0, 0.026,
        0.026) at the bunk and, divided by pi, the albedo that multiplies
        every light of the loop. So the bunk's reflectance is nearly black
        and has no red whatever the light is. Which of the byte order or the
        lookup coordinates is wrong is **not** established (the texel at the
        sampled place is dark in both channel orders).
      Checked at the end (`--until 132:0 --texture 3385.1 --raw`, the .bin
      read as u16/65535): the cache's texels at the two lookups are 108,543
      = 0.512 (3x3 neighbourhood 0.5117-0.5128) and 327,545 = 0.430
      (0.4249-0.4307), a smooth gradient with no edge; the receiver's
      reference depths are 0.711 and 0.600 (the earlier session's values;
      the two lookups' uv and depths are not re-derived in this run).
      The ratio 0.72 at both lights is **not** a depth scale of ours:
      - the encodings agree in form: the shadow pixel shader (7d85c9cab3c80721)
        writes `k * (radial distance + c)` (one `exp mrtz`), and 205:51 builds
        its reference as `k' * (radial distance - bias) - c'` from the same
        kind of per-light constants; both radial and linear;
      - the draw (130:108, extracted with `--extract`) has viewport depth
        0..1 and the copies keep the bits (D16 to D16), the twin program
        scales nothing;
      - **the same texel differs between recordings of the same shot**: in
        wrec-35 (as wrec-19, ref t071-t080; its twin #4045, `--until 132:0
        --texture 4045.1 --raw`) the L0 texel holds 0.715, which is the
        receiver's own depth (0.711) and would pass, while the L1 texel
        holds 0.430 as in wrec-19. So the static cache is a product of
        the recording run and varies with it; the lit/shadowed words of
        #7801 (wrec-19 #7801 after 205:52; wrec-35 #9068 after 202:52, the
        same program at 202:51) vary too: the bunk tile (133,66) lights 0
        and 1 are 0 in both, a floor tile (100,60) has 0xffffffff for
        lights 0 and 1 in wrec-19 and 0 in wrec-35, a wall tile (25,37)
        is partial in both.
      Not shown: that wrec-35's L0 lookup lands on the same texel (the
      camera and animation may differ a little), and why its bunk tile is
      0 for light 0 although that texel passes; the constant ratio at two
      lights fits two lights standing close together with one nearer
      surface between them and the bunk (k scales both sides alike), not
      checked.
      Next: (a) which draws built the static map in the recording run and
      when (the room arrives piece by piece, `reference-differences` 11: a
      cache built while the room's meshes or pipelines were not yet right
      stays so until the title invalidates it): a capture at the moment the
      cache is made (list 130's neighbours differ per run) or the recorder
      noting the first frame the twins were written; (b) `--values` of
      205:51 at the thread of the bunk pixel (thread 0 of group 133,66 does
      not enter the cube path: the group's 32 threads are 4x8 pixels with
      lanes of their own) to get the uv, face and reference depth of both
      recordings and compare texels exactly; (c) the palette (0x07fc): what
      makes its three coordinates, and whether a lit pixel (shirt) reads a
      bright row. Nothing here is a code fix; no title run; `cargo xtask
      scenes` not run (nothing changed in the code). A copy of the 5cf00dc39042edaf container
      was put into wrec-35's `containers` folder (outside the repository)
      so `--values` runs on that capture.
- [ ] The lit-surface mask is a multiplier, 1 = lit: every reader multiplies by
      it (measured); the meaning is inferred.
- [ ] Old saved pipelines darken a shot: needs repeating. One-run brightness
      comparisons prove nothing.
- [ ] Dynamic descriptor slots: lists now have more room (see descriptor-slots);
      long runs not checked yet.
- [ ] Reach one fixed test scene that every run can repeat.
- [ ] Owner's rule: every difference from the real game is a defect. The
      differences seen against reference pictures, ranked, are in
      `reference-differences`: room exposure and the missing sun key light
      first, then base colour, colour cast, speckle at lit edges, stepped
      levels, window veil and bloom. Re-measure them on a lit run.

## Method

It is a question, so it is done when the owner accepts an answer, not when a
scene shows.

1. Name one reference frame that should show 3D geometry, and how a run reaches
   it: the intro or the playable world (geometry in one does not prove the
   other).
2. Capture it with all its render targets (`VICTORY_CAPTURE_FRAMES`,
   `VICTORY_DUMP_TARGETS=1`; dumps stay outside the repository).
3. Walk back from the presented image to the earliest target that is flat or
   wrong although the title writes it.
4. List what was dropped or substituted among its writers and their inputs;
   rule out clears, formats, copies, culling inputs, constants.
5. A candidate counts only with causal evidence: restoring it changes the
   target, or removing equivalent working work reproduces the loss.
6. Re-rank by what the chain shows; mark what is still a guess.
