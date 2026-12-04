# gpu-long-dispatch

rank: 6  
status: fixed

**Effect:** evicting textures bindless shaders still write hung the GPU.

**How sure:** fixed: idle textures are lowered, not evicted.
