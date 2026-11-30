# gpu-long-lists

rank: 7  
status: open

**Effect:** emulated mesh draws and the BVH builder run for seconds and trip the
GPU timeout in about half the world runs.

**How sure:** lead: loops cut at the iteration limit.

Also seen on the GTX 1070 (Series S): early in the world, with `VICTORY_D3D12_DRED=0`,
frame after frame waits on one long compute submission, and one run ended in a
device removal. It happens with and without the R9G9B9E5 stand-in view fix.
Not seen in the few runs with DRED on. Which program is slow is not known, nor
whether it is the BVH builder or the mesh draws above.

## Next

- [ ] Run those settings with `VICTORY_GPU_TIMING=1` and name the slow command.
      The run can reset the GPU: read `host-bugcheck` first.
- [ ] With the program named, dump it (`VICTORY_DUMP_SHADERS`) and read its
      loops; `VICTORY_SHADER_LOOP_LIMIT` tells whether cut loops make it long.
- [ ] Until then, runs that must get past the early world keep DRED on (seen to
      get through, not shown to be safe).
