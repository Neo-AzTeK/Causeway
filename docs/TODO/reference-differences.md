# reference-differences

Not a ranked problem: a task. Owner's rule: everything that differs from the
real game is a defect. This lists the differences found by putting a capture of
the interior shot next to the owner's reference pictures (kept outside the
repository), most damaging first, and which problem each belongs to. The
pictures and numbers stay on the developer's machine (rule #1).

**How sure:** the first five are plain in a pair with the same framing; the
rest are marked. One shot, one moment, one frame per run: temporal noise,
flicker and motion blur are not judged.

## Differences, by effect on the picture

1. [ ] Exposure of the whole room: walls, bunk, hair and shirt come out several
       stops darker than the reference and clip to black, while the sky outside
       is about right, so the sky-to-room contrast is far too large. The
       reference has no black: its shadows are lifted and soft. Same cause as
       the dark-surfaces item of `scene-blocker`.
2. [ ] The low warm sun through the window is missing: no key light on the hair
       edge, shirt, window frame, wall or bunk, no gradient across the wall, no
       bounce light. Only a small grey patch of light lands beside the head.
       Check which lights and shadow data the lighting pass gets (`scene-blocker`
       lighting items).
3. [ ] Base colour and detail missing on the room: no block courses or mortar on
       the wall, no paint on the window frame and bunk, no papers on the bunk,
       hair without strands or highlights, no cloth weave on the shirt
       (`placed-texture-slots`, the base-colour item of `scene-blocker`).
       Checked at world+125: the base-colour target already holds all of
       these (courses and mortar, painted frame and bunk, papers, stitching;
       the hair is a flat brown with dithered edges: its strands may come from
       lighting, not checked), and the slots shaders read are made. What is missing is
       the lit result: follow items 1, 2 and 5.
4. [ ] Colour cast: shadows are neutral to green-grey where the reference is
       warm rose; the sky is pinker and blotchier than the reference's smooth
       lavender-to-yellow; the yard is grey-brown where the reference's lawn is
       green and its people orange. After 1 and 2, compare white balance and
       the tone/exposure constants again (they differ between lit and dark runs).
5. [ ] Speckle: hashed dots along the edge of every lit area (wall near the
       head, shoulders, pillar, bunk metal); the reference has none. Look at
       what dithers or samples at the lit/unlit border.
6. [ ] Hard colour steps: with the picture brightened, the bunk panel and hair
       show flat polygons of a few levels, and the sky coarse bands; the lighting
       inputs are low-resolution or low-precision, or zero (`scene-blocker`).
7. [ ] Window glass: the reference has a strong warm veil, glare and bloom over
       the lower pane, with the lawn and people dissolving into it; ours is
       crisp, with posterised blocky edges on the blurred people. Check the
       bloom and depth-of-field passes and their inputs.
8. [ ] The wire fence is a high-contrast dark diamond grid with a pink fringe;
       the reference wire is fine and faint (partly video compression: unsure).
9. [ ] Sunlit faces of buildings seen through the window are dull, not bright
       (follows from 2). The reference's narrow lit slit left of the window is
       not seen (unsure).
10. [ ] Unknown: text on screen (subtitles, the title card) was not seen in any
        capture; shots after the window shot, and the boot and menu art, are
        not compared. Capture a subtitle moment and a later shot.

## Seen on a lit run with the sampler fix (one frame in ten captured)

The room is lit now (sun on shirt, hair edge and window), so these are what
is left, most damaging first:

11. [ ] The room arrives piece by piece over minutes, even with a warm
        pipeline cache: walls missing for the first world frames (the yard is
        seen through them), then bunk, poster and papers late. Draws dropped
        while their pipelines compile fall from about 450 to 50 a frame over
        three minutes, with pipelines made at about one a second
        (`compile-backlog`).
12. [ ] Saturated blue blocks sit exactly where the papers under the bunk
        should be, and fade to dark blue over later frames; the papers never
        show. The blocks came back on main (they were gone with the alias
        reverted), so the alias was not their only cause. The papers are in
        the base-colour target on this build (three late frames, two runs);
        the tiled lighting pass leaves the whole bunk corner, papers
        included, near zero. The blocks come and go per frame: none of the
        three dumped frames had them, so which pass writes the blue is still
        open. The per-tile light list is dumped (`scene-blocker`): the
        corner's tiles are 0 because both point lights' own shadow maps hide
        it. Offline replay of 207:583 (2026-12-03, `scene-blocker`) shows the
        lighting program has **no ambient or bounce term at all** (cluster
        light loop, sun via #2931, #16519): the room is lit by the two point
        lights only, so the loss is in their shadow test (205:51 reads the
        cached cube map at depth 0.51/0.43 where the receiver is 0.71/0.60,
        a smooth surface, ratio 0.72 at both lights), not a missing input.
        The cube cache is static data the frame does not write, and it agrees with the lookup where the receiver is the surface it saw (shirt, light B: stored 0.561 against reference 0.556), so the maps and their scale are right: the bunk corner is under the upper bunk and shadowed from both point lights in the real game too. The missing light is the sun (item 2): see `scene-blocker`. Offline (2026-12-04): the sun programs read no per-frame sun shadow map; at a left-wall pixel they sum three 56-byte records of #2915 and all three are zero (the record is not written by the frame), and #7708 is lit only inside the window opening; whether those records should be zero is the open question (`scene-blocker`). With the palette evaluated offline, a bunk base colour of orange-red instead of the white-grey in the target would be 1.9 stops brighter and warm (item 14).
13. [ ] Hair is black even brightened, where the reference is brown with
        highlights. The barycentric-reading programs once suspected are
        bloom and grid resampling, not the hair: no lead now.
14. [ ] Bunk and window frame lack their orange-red paint (the bunk region
        is about 25 times darker than the reference); walls are cool grey
        where the reference is warm rose. Items 3 and 4, re-measured lit.
        The bunk rails and window frame are blue-grey in the base-colour
        target itself: open whether the reference's orange-red is paint (a
        base-colour defect) or warm light on blue metal (the lighting loss of
        item 12). The two volume-writing compute programs that do not
        translate (`untranslated-shaders`) are a lead for the walls' colour,
        not tested.
15. [ ] The window frame's vertical bar and the frosted-glass distortion
        are drawn over the girl's head and ponytail for several frames once
        the room arrives (strong for about 20 frames, then a faint bright
        line through the hair): the glass and frame are behind her, so a
        later pass does not see her depth.

## Confirmed gone on main (do not chase)

- Bottom-edge triangles; missing
  frosted glass and yard people. No missing or extra mesh was found once the
  room has arrived (compare late).

## Method

Compare a capture taken after the room has arrived with the reference frame of
the same framing: align by the window, put reference, ours and ours brightened
side by side per region, and measure region medians. A later run that is lit
must repeat the measures, since 1, 2, 5 and 6 change when the room is lit.
