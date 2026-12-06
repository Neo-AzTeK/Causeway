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
      - **The 256x16 asset (#16524) is a 16x16x16 colour lookup of the
        base colour, and its content is non-neutral** (measured 2026-12-03,
        207:583 at 0x07fc and 0x0814, 207:43 at 0x07d8 and 0x07ec). The
        input is the image at table offset 0x920 (`image_load` at 0x00d0):
        **#7830, the base-colour target (f27), through its sRGB view**
        (bunk (1066,533): 0.784, 0.804, 0.796 stored, 0.578, 0.609, 0.598
        loaded; alpha 5/255 as stored). The coordinates are plain: tile =
        floor(16 * blue), x in the strip = tile/16 + red * 15/256 + 1/512,
        y = green * 15/16 + 1/32, blended with the next tile by fract(16 *
        blue): a trilinear 3D lookup, so the coordinates are right. The
        result times 1/pi is v34-v36, and **it is read only after the light
        loop ends (0x3bec on): it multiplies the later terms (the sun's
        #2931 among them), not the cluster-light loop**.
        The asset has no writer (created once, "recorded contents at the
        frame's start"; 22.7% zero), the picture of it is smooth and
        structured, and no byte permutation or R10G10B10A2/R11G11B10 reading
        makes its neutral diagonal grey, so it is not a plain decode slip.
        Along r = g = b: black up to 0.5, then green-blue, white (255,255,
        255) -> (0, 205, 227) with red 0 all along. So **a neutral base
        colour gives (nearly) black through it: bunk, and the wall variant
        (207:43: (0, 0, 0) and (0, 0.003, 0.004))**, while the orange shirt
        base (0.61, 0.10, 0.03 linear) gives about (0.16, 0.025, 0.01). With
        any sun term present, a grey wall or bunk would stay black here,
        which the reference's warm sunlit wall contradicts. Either the
        lookup is not an albedo (its other use is not found), or its input
        (the base colour of these surfaces: blue-grey in the target, orange
        in the reference, `reference-differences` 14) is wrong: the LUT's
        orange-red lies at high blue and low green, so a base-colour defect
        of the bunk (item 3: texture decode, a red/blue swap would turn
        orange into blue-grey) is the cheapest explanation. **Not
        established**; test: swap or correct the base colour of the bunk in
        the replay and see the LUT's output.
      Measured on the pixel's own threads (2026-12-03; thread index of a
      4x8 group is Morton order: x0,y0,x1,y1,y2; a thread's pixel is x =
      2*(4*gx+tx)+parity, y = 8*gy+ty; the bunk pixel is thread 19 of group
      133,66, the shirt (580,540) thread 20 of 72,67). The compare samples
      are at 0x573c, 0x57c4, 0x5950, 0x598c, 0x59b0, 0x59bc; the reference
      depth is exactly `distance to the light / 6` (4.2765 and 3.6056 m give
      0.7122 and 0.6004). Light A reads #3054 (heap slot 1314), light B
      #3057 (slot 1327):
      | pixel | light | distance | reference | map, slice, uv | stored | result |
      | bunk (wrec-19) | A | 4.28 m | 0.711 | #3054, 1, (0.148,0.710) | 0.508 | 0 |
      | bunk (wrec-19) | B | 3.61 m | 0.600 | #3057, 1, (0.432,0.709) | 0.432 | 0 |
      | bunk (wrec-35) | A, B | 4.2, 3.6 m | 0.700, 0.585 | slice 1, same uv +-0.005 | 0.50, 0.43 | 0, 0 |
      | shirt (wrec-19) | A | 4.32 m | 0.719 | #3054, 0, (0.716,0.004) | 0.564 | 0 |
      | shirt (wrec-19) | B | 3.34 m | 0.556 | #3057, 1, (0.319,0.719) | 0.561 | 1 |
      So the stored/reference ratio is **1.009 at the shirt for light B**:
      encoding, scale, copies and lookup agree where the receiver is the
      surface the map saw. The 0.72 of the bunk is therefore not a scale of
      ours (retracted: the earlier note here that the cache differs between
      recordings was wrong; it came from reading the wrong twin, 4045; the
      two recordings agree to 2%). The maps say a surface stands 3.05 m
      (A) and 2.59 m (B) from the lights on the bunk's rays, nearer than
      the bunk by 1.2 and 1.0 m: the bunk corner is under the upper bunk,
      so the point lights are shadowed there as they would be in the real
      game. (Shirt, light A: slice 0 is the dynamic slice, 0.564 against
      0.719 at v = 0.004, an edge texel, not judged.)
      **Consequence: the missing light of the bunk corner, papers and walls
      is not the point lights' shadow test. Next lead: the sun.** The
      room's sun term is #2931 from #7709 (195:17/195:32), black in the
      room, and the bunk's own sun mask (0x1400 / 0x0afc) is 0; the
      reference has a low warm sun through the window on the wall, bunk,
      hair and shirt (`reference-differences` 2). Find the sun's shadow
      input of 195:17/195:32 (a static cached map like these, a cascade,
      or a volume) and compare it with the window opening; `--readers` of
      the maps those programs bind, then the same texel measurement.
      The sun, measured 2026-12-03 (`--extract` notes name each slot's
      resource; `--writers` the frame's writers):
      - 195:17 (2dc364df5d3278b8) and 195:32 (940c2635dc1312f4) **contain
        no shadow-compare sample** (no `image_sample_c`): the sun's
        visibility is not tested there; it must arrive in an input they load.
        Their inputs by slot (table [5], base 881013): depth #7812, packed
        normals #2971 (1280x720 BGRA8, noise-like pictures: an encoding),
        linear depth #2920 (-9200..10000), #2924, #7714, #7706-#7709 (the
        stages' own targets), #16521, #7668/#7666/#7664 and many buffers;
        the unaimable tile order (see above) keeps a lane from showing which
        one carries the sun's shadow. Not found.
      - 207:583's table offset 0x1400 (and 0x0afc, the earlier "sun shadow
        mask" label) is **#7813** (1280x720 f61 render target): its only
        writer in the frame is `ClearRenderTarget` at 183:450, no draw or
        dispatch writes it (`--writers 7813`; `--flow 183..207` shows no draw
        bound to it), zero at the frame's start too. The program only does
        `v45 = max(v45, mask)` with it (v45 is already 1 at the bunk), so it
        is not what darkens the bunk; whether a pass should fill it is
        answered in the next bullet.
      - **#7813 is not shown to be a missing pass** (2026-12-04). The
        capture is the title's own command stream: `--flow 1..300
        --flow-draws` names #7813 nowhere (no target, no table entry), the
        clear 183:450 is its only writer, the replay refuses no pipeline
        ("0 refused"), and no other resource has its bytes (the only
        neighbour, #7814, is 160x90x13). The draws right after the clear
        (183:474, 183:483: 36 and 42 indices, viewport 40x23, no render
        target) write unordered views, not it. The reader is the 207
        variants only: `v45 = max(v45, mask)`, where v45 is 1.0 when a
        per-pixel condition (0x0258) holds, then `v75 = v71 * v45` and
        `1 - v45` blend a per-light factor (0x1a7c-0x1ac8). So the mask
        matters only for pixels whose condition is false, and at the bunk
        v45 is already 1: written or not, the bunk would not change.
        Which pixels have v45 = 0 is not measured.
      - **The "sun shadow mask" of the older notes is #2932** (wrec-19 mean
        0.0343: the lit level, `.034-.046`; so this capture is a lit one, the
        sampler fix is in). Decoded (R9G9B9E5) at the pixels, after 195:59:
        bunk, papers, wall (200,300), wall (900,150) and window are 0 in
        #2931 and #2932; the shirt has #2931 (0.069, 0.030, 0.027) and #2932
        (0.115, 0.048, 0.040); the girl and the yard only #2931 (0.057 and
        0.053 red). Only the shirt, girl and yard get sun in the room's
        picture, no wall or bunk does.
      - **195:58 picks its source by a per-pixel class that is the
        stencil plane of #7812** (`image_load` at 0x11ec, table offset 0x100
        = slot 881048 = #7812's stencil view). Aimed at the pixels (195:58 is
        deterministic: group = (x/8, y/4), thread = (y%4)*8 + x%8; 8x4 groups
        in plain row order, unlike 205:51's Morton order): **bunk and wall
        have stencil 4 and read #7708 (0x1474; 0 at both) and never reach
        the #7707 read at 0x1830; the shirt has stencil 28 and reads both
        (0)**. #7707, written by the tile programs 195:17/195:32, is
        **(0.859, 0.508, 0.531) at the bunk pixel**, the only non-zero value
        of these targets in the room, a warm rose like the reference's
        shadows, and nothing reads it for stencil 4. #7708 is 0 at bunk and
        wall; at the window pixel (500,150) #7708 is (8.1, 2.1, 0.7) (warm
        sun) and #7700 (0.16, 0.04, 0.01). Open: what #7707 is (it is read
        by 195:39/195:45/195:58), why the tile program wrote a rose value
        for a pixel whose class does not read it, and whether stencil 4 is
        right for walls and the bunk (the stencil is written by the
        geometry draws; compare with the pixels that do read #7707).
        Measured next (2026-12-04, wrec-19, offline): see the next bullets.
      - **The stencil classes (#7812, 1280x720 stencil plane, dumped)**:
        4 on 73% of the picture (walls, bunk, papers, floor, the girl's hair,
        furniture), 28 on 19% (the girl's shirt and skin, the people in the
        yard, the large foreground shape on the right), 0 on 8% (sky seen
        through the window), 1 (0.6%), and a few of 57/60/129. So the
        195:58 choice is: static world (4) reads #7708 only, characters
        (28) read #7708 and #7707. Both samples in the room (bunk, wall) are
        class 4; the shirt is 28.
      - **What the sun programs 195:17/195:32 read** (`--extract 195:17
        --picked`, slots from table offset: slot = 338832 + offset/32):
        the main depth (#2667, `image_load` at 0xac0: zero = no geometry,
        the gate writes zeros), its stencil (0x740), the normals (#7729: a
        valid picture of the whole scene), a terrain height map (#15539
        1536x1748, the island, copied from staging by 22 commands,
        `image_sample_lz`), two static assets (#15550 1024x2048 with 12 mips,
        #15994 2048x2048), #2913 (2048x120), and buffers #2915 (3680
        records of 56 bytes: 14 half-floats), #2916, #2923, #7238 and the tile
        lists #7715/#7722. **None is a per-frame sun shadow map**: no
        cascade depth and no texture the shadow passes write is bound, which
        agrees with the shaders having no compare. (#2932, mean 0.034, is the
        later denoise of #7707/#7708, not an input.) The two programs
        together dispatch 17640 + 11160 = 28800 groups of 8x4 pixels =
        3600 tiles of 16x16: every tile of the screen is covered. The tile
        list #7715 (atomic append, so its order differs between runs) names
        3599 distinct tiles; the bunk's tile, the wall's and the shirt's are
        all in it.
      - **A wall pixel through 195:17** (`--values 195:17 --lane 8000,0,0,5`:
        pixel (5,240), left wall, depth 0.048, stencil raw 8 in #2667): it
        passes the depth gate and the sun term comes out **0** (the `R9G9B9E5`
        store at 0x1eec is 0). Why: (1) the far-field terms are ramps over
        the distance (clamp(d*0.000667 - 0.333), clamp(d*0.002 - 5.6)) and d
        is 1.04, so they are 0 for any near pixel; (2) the near term sums
        up to three records (cell indices 280 and two more, weights 0.08,
        0.0074...) of **#2915 (56 bytes each, 14 half-floats, a 3x4 matrix
        applied to the pixel's position and normal, then clamped and
        square-rooted)**, and **every record it reads is all zero**. So the
        zeros come from the data, not from the arithmetic (next bullet).
      - **#2915 is a screen-placed GI probe cache, and every probe in the
        room is black because no light reaches it: the lights carry room 0,
        the room's surfaces room 75** (2026-12-04, wrec-19 extracts of
        192:5891/5901/5912/5937 and 183:53 in
        `E:/Causeway-tools/extracts/wrec19-sh2915`, wrec-35 of 189:5901/5937
        in `.../wrec35-sh`). The chain, per probe (3680; record = probe;
        #2916 holds its screen pixel, a flag word that is negative when
        unused, and 6 class bits): 192:5891 (b48d48f8304e5bd3, indirect)
        traces 128 rays into #7720/#7718 → 192:5901 (6bb493a39685ddcc) into
        atlas #7724 → 192:5912 (8cb27ccf2d50c606, history weight 0.995) into
        atlas #2913 (8x8 per probe) → 192:5937 projects each tile to the 14
        halves of #2915. #2915 is zero exactly where #2913's tile is (3680 of
        3680 agree); 192:5937 recomputes all 1333 used probes each frame and
        only 64 change because the history moves 0.5% a frame (by design).
        Record 280 is the probe at pixel (7,246), used (flag 1.04), black.
        In both recordings every used probe in the room is black and only
        those seeing out of the window are lit (map of the screen: wrec-19
        and wrec-35 alike). **Why**: probes with class bit 8 (1026 of 1333,
        all the room's) are not ray traced (weight saturate(20(v-0.95)), v=0
        inside a volume box); their light comes only from the local lights
        found through the 32³ grid #2834 (built each frame by 183:53,
        715da27a0501263f, from #2869, which GPU work of the frame before
        writes: next bullet), and a light counts only if its room (entry bits
        17..28) equals the surface's room (from the instance data: 75 for
        the room). All 93 entries of #2869 and 95 of #2834 have room 0;
        no light-side input (#2825, #2871-#2873) holds a 75. **Causal
        check**: in a copy of the 192:5891 extract with the 95 entries of
        #2834 set to room 75 (`VICTORY_REPLAY_WHERE=2834` gives the bytes in
        `contents.bin`), the used room probes with light go from 213 to 994
        of 1026; probe 280 gets 73 of 128 rays lit, mean (1.42, 0.55, 0.43),
        warm like the reference. So the zeros are not a capture artefact.
        Ours or the game's: almost surely ours (a design where a room's own
        lights never reach its probes leaves every interior black), but not
        yet shown.
      - **#2869's room 0 is the lights' own: no light is ever voted into a
        room** (2026-12-04; replay of wrec-19, runs `lightroom-1`..`-9` in
        `E:/Causeway-tools/runs` with `VICTORY_WRITER=a0000`). The title's
        CPU never writes the grid (its pages kept read-only for 240 s, no
        fault); GPU work does, and our copy-back of marked pages puts it in
        title memory (the capture's "before submission 0 the CPU wrote it").
        The grids are ping-pong pairs, -1 or `light | room << 17 | flags <<
        29` in 32x32x160 cells: this frame clears #2834/#2841 (126:14,
        ba4e20a2fd348338) and builds them from last frame's #2869/#2874
        (183:53 715da27a0501263f, 183:683 5ff1c28eb25904c0; `--watch
        2841:0:a0000` shows the 8 lights, all room 0); next frame swaps.
        Those builders copy the room from the old grid's cell
        (`old & 0x1ffe0000`), so they never make one. Rooms are made only by
        fb351395fc26d2d8 (189:2060) and efc24eb5fd16cf7a (189:2076):
        `room = #7750[light] << 17` (title buffer 0x6ed800000, holding 0 or
        -1 per light), and only for a light whose vote count #7749[light]
        passes a threshold (> 31, or half a constant). Votes come from
        38b8a084895dbeae (189:1427): an `atomic_add` on #7749 and an
        `atomic_umin` of distance and room per light, for hits whose room is
        not 0x1ffd/0x1ffe. It never runs: its indirect arguments (#2905
        +0xd60, record 107) are [0, 0, 1] in wrec-19 and in all 82 frames
        of `lightroom-10` (`VICTORY_PROBE_COUNT=38b8a084895dbeae`, three
        dispatches a frame), while fb351395/efc24eb5 do run (1-6 groups),
        so #7749 stays 0 and every light keeps room 0.
      - **Why the vote never runs: no material is ever given its hit shader**
        (2026-12-04; capture `wrec-39`, the yard shot at 200 s recorded with
        28a89060, and wrec-19). The pass is a ray caster and per-record hit
        shaders. b58eb3ca6ee46427 (201:105 in wrec-39) walks the title's
        acceleration structure itself (root from its view's words, t356) and
        queues each hit into #2924 (wrec-19: #2906) by hit group (instance
        word +52 plus geometry offset); 8dd8d739047fe557 maps each queued
        hit group to a record through t340, a 116-byte-per-hit-group
        material table whose first word is `record << 22`, and writes that
        record's arguments (32 bytes each, 361 records). The vote is record
        107 (+0xd60) in all three passes. Two causes, in order:
        1. **Ours, fixed in 28a89060**: the view addresses gave an
           acceleration structure view 0, so the root was 0, every ray
           missed and the queue stayed empty. Since then (`--values 201:105`
           on wrec-39) lanes walk the structure (~10k values against 812),
           hit, pass the table test and queue (lane 0: hit group 0x1b0).
        2. **Then the title's data**: of the 45 records the title dispatches,
           107 is the only one no hit group points at: 0 of 16384 entries
           in both copies of wrec-39's table (title memory 0x97396b300 and
           0x973883130), and 0 in wrec-19's window shot (290 is missing
           there too), while 104 has 209-421 and 278 569-1572. The table is
           written by the title's CPU only (`--writers`: before submission
           0, no command); its entries are material records (texture
           indices, flags, 1.0s), so the record number is the title's own
           shader index, not an identifier of ours. The device feature
           queries the title makes are all answered. The live probe agrees:
           lightroom-13 (`VICTORY_PROBE_COUNT`, fix on) gives [0, 0, 1] for
           record 107 in all 79 frames.
        3. **What decides record 107: the title's shader files, by design**
           (2026-12-04; `VICTORY_WRITER_STRIDE=74` in `lightroom-18`,
           `VICTORY_WATCH` in `lightroom-19`, static reading of the title's
           code; offsets are from the title image). The table's words are
           copied from material records built by title+0x4ee0570: word 0 is
           `record << 22 | flags`, the record taken from a per-shader table
           (title+0x8420a48, 48 bytes per shader, the shader's index at
           shader+0xd14). At shader registration (title+0x325d7c2) a shader
           gets the next record only if its file says it has ray-tracing
           programs (shader+0xcfc, a count read from the file plus one, set
           at title+0x247b7a4) and it has the technique 0xb7ab1f82; else
           its record stays 0x3ff. A run registers 361 such shaders of 934,
           one per argument record. Four shaders are registered whatever
           their file says, and their records are kept in globals:
           title+0x6adb3dc = 107 (shader 0xeefa3297), +0x6adb3d4 = 84,
           +0x6adb3d8 = 118, +0x6adb3e0 = 174. Record 107 is the builder's
           fallback: a material whose shader has no record (0x3ff), whose
           shader-table flags miss 0xb8000 and whose kind is not 0x10, gets
           107 (title+0x4ee0c55); title+0xb47aa0 marks 107 for dispatch
           every frame. In wrec-39 one material (entry 83/87, word
           0xffc08041) has no record, and its flag 0x20000 keeps it at none.
           No HLE call, import or feature query is on this path: the
           ray-tracing count and the technique come from the title's shader
           files. So the vote's empty queue follows from the structure's
           contents: no geometry in it has a shader without its own
           ray-tracing programs. Shader 0xeefa3297 is the name hash of
           `shader_binning_utils` (118's is `billboard_nobump`): a utility
           shader, not a material.
        4. **The structure, the passes and the premise, checked** (wrec-39,
           `--picked` index for lists 195..210 kept in the capture).
           - The title builds the structure itself: its CPU writes the
             instance descriptions into list-owned upload memory
             (`list.rs` `allocate_upload`), and its compute passes write
             nodes in the GPU's own format. Three casters walk it with
             `image_bvh64_intersect_ray`, which we emulate
             (`lower/bvh.rs`): 3592426e3e9142d8 (198:373, pass 0, counts
             #2916), b58eb3ca6ee46427 (201:105, pass 1, #2924) and
             36f04a4ed0ad1d9b (201:51, pass 2, rays from aab1b3c7 at 201:23,
             #2920). Rays hit: pass 0 gives 514 hits in 40 hit groups,
             pass 2 473 in 40 (`--watch <counts>:0:0x8004`). Every one maps
             through the table to a material's own record (pass 0: 81, 325,
             98, 276, …), none to 107. Nothing suggests the structure lacks
             geometry the title gave it.
           - The args writer 8dd8d739047fe557 takes a hit group's record
             only from the table (+0x16b300 copy, its table slot +36). The
             last two hit groups go to records `s6-1`/`s6-2` = 360/359
             (constants 0x169 records, 0x2001 hit groups); no constant
             selects 107.
           - The lights' room vote is **pass 0's** dispatch of 38b8a084
             (204:361, args #2915 +0xd60, constants `6b, 0`). It binds the
             vote counts (#8029 +0x40000) and rooms (#8029 +0x50000) that
             fb351395 (204:1622) reads. Pass 1 (204:1123) binds other #8029
             ranges, and pass 2 (207:3082) binds null views there. With
             `--picked`, only 321cc098721d9ca3 (198:89, resets count 0 and
             room -1 per light) writes those ranges. So the premise holds:
             only the vote adds counts, and fb351395 needs at least half of
             N² (N from the constants) to give a light its room.
           - So the vote can only count pass-0 hits on geometry whose
             material falls back to `shader_binning_utils`. The title's CPU
             never builds such a material in wrec-19 or wrec-39. Most of the
             material builder's 19 callers pass a computed fallback flag;
             two (title+0x52ed52d, +0x52ed5e6) pass 0.
           **Blocker / next**: nothing of ours is found on this path. What
           is left is which geometry the console gives the fallback (a
           room's portals or proxy volumes, added only when the title's CPU
           decides the camera or lights are in an interior?). Next, read
           title+0x52ed4xx (the callers that pass 0) and what feeds them;
           check whether an interior's portal or room geometry is ever
           built in our runs. A capture inside the room once it has settled
           would show whether such materials appear later. Not measured:
           the picture with the room fixed.
        5. **The fallback's exact condition** (2026-12-04, static reading;
           offsets from the title image). The builder (title+0x4ee0570)
           takes the record from the shader table entry's word +4 and its
           flags from word 0 (entry = 0x8420a48 table + 48 × shader+0xd14);
           it gives 107 only when, together: the byte stack argument
           (caller's `[rsp+0x28]`) is 0 (non-zero skips the record
           entirely, title+0x4ee0981), the record is 0x3ff, flags & 0x1c
           is not 0x10, and flags & 0xb8000 is 0 (title+0x4ee0c55..0c7e).
           Registration (title+0x325d7c2) makes a table entry, with record
           0x3ff, only for a shader whose file has ray-tracing programs
           (shader+0xcfc non-zero) or whose name hash is 0xeefa3297
           (`shader_binning_utils`) or 0xc0cd1376: a shader without either
           gets no entry. So 107 is for geometry in the ray-traced scene
           whose shader has ray-tracing programs but never got its own
           record (no technique 0xb7ab1f82). The two callers that pass 0
           (title+0x52ed52d, +0x52ed5e6) are one loop over a drawable's
           geometries, kept only when the geometry's shader flags
           (shader object +0x3c) hold all of 0x2001 or all of 0x2008; the
           second call adds a second material (word +0x8c = 0x40) when the
           shader table's flag 0x800 is set (title+0x536f4c0) and a test of
           the drawable passes (title+0x4d9db40). Still nothing of ours on
           the path: which shaders have ray-tracing programs and the
           technique is in the title's shader files. Cheapest next proof:
           count, in one title run, table entries (title+0x8420a44) against
           entries given a record; an entry left at 0x3ff without 0xb8000
           flags is a fallback candidate, and its shader's geometry would
           be the vote's target.
           **Measured** (run `shadertable-1`, `VICTORY_WATCH_TABLE=
           8420a48:8420a44:30`): the table has an entry for every shader
           (934; capacity 0x42a), 361 with their own record and 573 left
           at 0x3ff, of which **533 meet the fallback condition**; the four
           globals end at 84, 118, 107, 174. So fallback shaders are
           plentiful: what keeps 107 out of the material table is that no
           geometry put in the ray-traced scene uses one. The step that
           decides it is the geometry filter before the builder (shader
           object +0x3c must hold all of 0x2001 or all of 0x2008, title+
           0x52ed41f); the static reading above suggested 0x2000 marks
           "in the ray-traced scene". Next: which shaders carry those bits
           (where +0x3c is set from the shader file), and whether any
           fallback-eligible shader does; if one does, its geometry is the
           vote's target and should be in the scene.
      - **#7707 at the bunk is not this frame's**: #7707 and #7708 hold the
        same bits before 195:17 and after 195:32 at the bunk (0x709c0bae), at
        the girl (#7707) and at the window (#7708); the two programs change
        2.5% of #7707's pixels, 11% of #7708's and 12.7% of #7706's. The
        pictures show what #7707 is: stale shapes of the people with sheared
        blocks (it is a history target), and #7708 is lit only inside the
        window opening (yard, buildings, people) and black in the whole
        room. So the rose value at the bunk is a leftover or an unchanged
        result, and no class-4 pixel of the room has sun in #7708.
      - **Base-colour swap, done offline on the palette** (not a replay):
        evaluating the 256x16 LUT (#16524) as the shader does, the bunk's
        base colour (0.78, 0.80, 0.80, near white-grey) gives (0.000, 0.041,
        0.045) (dark teal), the papers' (0.83, 0.82, 0.86) give (0.000, 0.129,
        0.147), the wall's (0.69, 0.68, 0.66) give (0.000, 0.002, 0.003); an
        orange-red paint colour such as (0.80, 0.35, 0.10) gives (0.253,
        0.098, 0.010) and the shirt's own (0.80, 0.36, 0.20) gives (0.168,
        0.026, 0.010). So a bunk whose base colour were the reference's
        orange-red would come out about 3.8 times brighter (1.9 stops) and
        warm, against the 3.6 stops missing; the rest is the light. The
        lighting arithmetic is fine; whether the base colour at the bunk is
        wrong is the thing to check (item 3 of `reference-differences`: the
        bunk's base-colour target is white-grey/blue-grey, the reference's
        bunk is orange-red). Unverified: a replay with the bunk's base
        colour replaced (needs a way to change a texture's contents in
        `replay`).
      Also open: the palette (0x07fc), which gives the bunk its near-black,
      red-less albedo. Nothing here is a code fix; no title run;
      `cargo xtask scenes` not run. wrec-19's console containers were
      copied into wrec-35's `containers` folder (outside the repository) so
      `--values` and `--extract` run on that capture; an extract also needs
      the title's files (`victory.toml` paths) for the containers neither
      folder has.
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
