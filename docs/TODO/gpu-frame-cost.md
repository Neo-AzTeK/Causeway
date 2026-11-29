# gpu-frame-cost

rank: 21  
status: open

**Effect:** the GPU takes about a second per world frame on the GTX 1070; the
owner's goal for testing is under 100 ms.

**How sure:** per-command timestamps.

## Next

- [ ] Smaller loose windows so more copies fit video memory (`docs/memory.md`,
      step 4).
- [ ] H6.3 for the wave-64 programs, then a correct sub-dword store.
- [ ] Since main took the texture and async residency merges, a world frame
      waits longer on the GPU outside timed commands (timed work unchanged):
      find what it waits for.
