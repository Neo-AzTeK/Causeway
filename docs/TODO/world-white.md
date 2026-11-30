# world-white

rank: 25  
status: open

**Effect:** on the Linux laptop (vkd3d-proton), once our passes build with
Wine's compiler (`rootsig.rs`), the world draws (indirect drops near zero)
but the last world frame presented is near-white with a faint dot grid,
the one before black (run s-world-4). Likely the "white screen" seen before.

**How sure:** one frame, at about 0.1 fps; the run ended on
`title-null-write`. Rank is a placeholder for the owner.

## Next

- [ ] A world run with `VICTORY_CAPTURE_FRAMES` dense around the world's
      entry and `VICTORY_DUMP_TARGETS=1`: walk back from the presented
      frame to the first target that saturates (`cargo xtask dumps`).
- [ ] Check whether a program `vkd3d-compute-recursion` skips is the
      exposure or luminance pass (its outputs never written); if so, that
      fix is this one's.
