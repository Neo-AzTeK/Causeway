# victory-hle: console API implementations

Import order: our modules, then the host if `HostPolicy` allows the DLL, then a
DLL the title ships, then a stub (see `docs/architecture.md`).

Add an API: write an `extern "system"` function named exactly like the import
in its area's module under `src/modules/`, and list it with `hle_export!` in
that module's `module()`. A new module also goes in `modules/mod.rs` (`all`).

- Pointers and sizes come from the title: check null, overflow and short
  buffers.
- Saves must survive a kill at any step.
