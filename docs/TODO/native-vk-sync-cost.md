# Native-Vulkan per-op GPU drains and re-uploads (intro 500-1700 ms/frame)

rank: 1 (with vk-intro-present.md milestone 2)
status: in progress (T1-T3)

Baseline run vk-render-36 (VICTORY_DUMP_VK_RTS=1): copystat "draws and
dispatches 5 in 597-954 ms" per frame, host meter 1.2-1.5 fps. Causes (see
commit message of the fixing series): per-op `vkQueueWaitIdle`/fence waits in
`vk.rs`, video textures re-created + re-uploaded per draw
(`get_or_upload_sampled_image_fmt_ex` with `force`), whole-shadow-region
copies in the compute path, per-draw 64 KiB root-table re-uploads in the
graphics path.

## Log

- T1 (vk.rs): drop queue_wait_idle where no CPU readback follows
  (flush_mappings per-chunk, clear_render_target, clear_depth_target,
  transition_image_layout, copy_render_target, sampled-image upload);
  uploads now submit with a per-staging-slot fence instead of a queue drain.
  Result: pending.
- T2 (vk.rs): forced refresh reuses the cached VkImage (same dims/format)
  and re-uploads into it; replaced images are retired until after a queue
  drain. Result: pending.
- T3 (draw.rs): compute path copies a 64 KiB window around each used
  descriptor/CBV instead of the whole shadow region; graphics path skips
  root-table 64 KiB ranges already uploaded this frame. Result: pending.
- T4 (draw.rs): VICTORY_DUMP_VK_RTS composing-draw readback sampled at most
  once per N frames. Result: pending.
