# GPU range gaps in descriptor and heap code

Not a ranked problem.

- [ ] `typed_store` (`descriptor/host.rs`) caches `caps::per_resource` answers
      across devices.
- [ ] Heaps are not sized by `binding_plan`; `format_choice` and
      `Caps::formats` have no caller.
- [ ] Nothing replaces the `Host`'s `Caps` after a device loss.
