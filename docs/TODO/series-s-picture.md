# series-s-picture

Not a ranked problem: a task. Series S runs show the title's picture, so that
an 8 GB adapter runs the console whose memory budget the title sizes for it.

**Found:** in Series S mode the title presents two planes, its scene at
1920x1080 under its interface at 3840x2160, each over the whole screen. We
showed the first alone (black in the menus, where the interface covers it),
and made a window of the frame's size, larger than the screen.

## Next

- [ ] Composite every plane, bottom first, scaled to the largest, each above
      blended by its alpha (`queue::present`, `Host::present`); one plane is
      still copied as it is.
- [ ] Measure whether the interface plane's alpha is premultiplied (partly
      transparent pixels brighter than their alpha) and blend so.
- [ ] A Series S run that reaches the world shows the scene under the
      interface; compare its scene plane with a Series X run's frame.
- [ ] Then `series-s-device-removal`: the GPU removed before the world.
