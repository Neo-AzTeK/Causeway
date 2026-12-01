# GPU range gaps in descriptor and heap code

Not a ranked problem.

- [ ] `typed_store` (`descriptor/host.rs`) caches `caps::per_resource` answers
      across devices. Moot while `host()` makes one device per process (a
      `OnceLock`); key its cache by device when a device loss makes a new
      `Host` (the last item).
- [ ] Heaps are not sized by `binding_plan`; `format_choice` and
      `Caps::formats` have no caller.
- [ ] Nothing replaces the `Host`'s `Caps` after a device loss.
