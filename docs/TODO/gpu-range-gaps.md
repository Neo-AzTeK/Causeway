# GPU range gaps in descriptor and heap code

Not a ranked problem.

- [ ] `typed_store` (`descriptor/host.rs`) caches `caps::per_resource` answers
      across devices. Moot while `host()` makes one device per process (a
      `OnceLock`); key its cache by device when a device loss makes a new
      `Host` (the last item).
- [ ] Heaps are not sized by `binding_plan`; `format_choice` and
      `Caps::formats` have no caller.
- [ ] Nothing replaces the `Host`'s `Caps` after a device loss.

## Native Vulkan path (`vk.rs`, behind `VICTORY_NATIVE_VK*`)

The VK path has its own probe (`VulkanCaps`, `probe_on_instance`) that cleanly
refuses devices below Vulkan 1.3 or without `bufferDeviceAddress` (dynamic
rendering and binary fences ride the 1.3 gate), but these have no
planner/refusal story — a device that lacks them is refused only by the call
failing at runtime, not by a query:

- [ ] No format-support query: `VkContext::dxgi_to_vk_format` maps each DXGI
      format to a Vulkan one and image creation assumes it is supported;
      nothing asks `vkGetPhysicalDeviceFormatProperties`/`VK_FORMAT_FEATURE`
      the way the D3D12 side's `Caps::formats` + `format_choice` would.
- [ ] The upload staging slots (`acquire_upload_staging`) grow to the
      upload's size without checking a device buffer-size limit
      (`maxBufferSize`); an over-limit upload fails the allocation instead.
- [ ] The swapchain asks for a 3840x2160 extent whenever the surface reports
      none (pre-existing, a7ada67): a device whose `maxImageDimension2D` is
      below 2160 fails the swapchain creation, not a refusal.
