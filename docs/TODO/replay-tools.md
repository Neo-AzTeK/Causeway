# Replay tool upkeep

Not a ranked problem.

- [x] `picked-shaders` is translated once and never again: after a
      translator change it still holds the old translations. Done
      (2026-12-04): a build whose hash is not the folder's `done` translates
      into its own `picked-shaders-<build>` beside the capture and leaves
      the other build's folder as it is (`picked::folder`, followed by
      `picked.txt`'s key). Old folders stay beside the capture; the new
      one's `pipelines.cache` starts empty, so the first `--picked` of a
      build pays the marking pipelines again. Not tried on a capture yet
      (the retranslation path; the folder choice is unit-tested).
      Captures with an empty `done` (wrec-12, 19, 35, 38) retranslate.
- [x] Why the driver's own shader cache keeps none of the marking shaders'
      pipelines, and whether it holds for the title's own pipelines.
      Answered (2026-12-04, GTX 1070): the driver reports
      `D3D12_FEATURE_SHADER_CACHE` `SupportFlags` 0x73 — cached-PSO
      blobs, pipeline libraries, a driver-managed cache and session
      delete — and **not** `AUTOMATIC_INPROC_CACHE` (0x4) or
      `AUTOMATIC_DISK_CACHE` (0x8): by its own report it keeps no
      automatic cache of D3D12 compiles, in the process or on disk, so
      what one process compiles no other gets back (its DXCache store
      grows anyway, 8 GiB in `%LOCALAPPDATA%\NVIDIA\DXCache`, and served
      none of it: two marking loads compiled 1133 pipelines alike,
      1127 s each). The title is the same: the `cs-*` runs of
      2026-12-01 (`compile-stall` note) each made the same big
      pipelines at the full ~6 s driver-create cost, run after run —
      only the host's own library makes a warm run warm (made=0,
      loaded≈3050 in every warm run since). Nothing to fix: both sides
      already keep their own libraries; a driver cache session
      (`ID3D12Device9::CreateShaderCacheSession`, present here) is the
      one untried alternative.
