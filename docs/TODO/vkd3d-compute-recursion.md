# vkd3d-compute-recursion

rank: 26  
status: open

**Effect:** making the host pipelines of a few large compute programs
(four so far) recurses without end inside vkd3d-proton's `d3d12core` on our
pipeline worker; every Series S run ended in the menus. Runs go on only
with `VICTORY_SKIP_PIPELINES=<hashes>` (hashes on the developer's machine),
which now keeps a listed pipeline from ever being made, and whose passes
are then missing.

**How sure:** the overflow line (`crash::report_overflow`) and the run's
`/proc/<pid>/maps` put both overflow sites in `d3d12core.dll` (runs
s-crash-8, s-crash-9). Not seen on native Windows yet.

## Next

- [ ] Dump those programs' DXIL (`VICTORY_EMIT_DUMP`) and compare with
      programs that make: what shape vkd3d-proton's DXIL to SPIR-V cannot
      take (control flow, a loop form, a resource pattern).
- [ ] Emit that shape otherwise, or refuse it cleanly under vkd3d-proton
      with a test; then runs need no skip list.
- [ ] Check native Windows drivers make them (other machine).
