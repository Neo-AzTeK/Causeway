# scene-library-gaps

Not a ranked problem: a task. Scenes the library (`cargo xtask scenes`)
should hold and cannot yet record here, because a 300 s run does not reach
them. Recording a scene needs the frame named, then a capture (~95 s with
the recorder that keeps the card's writes apart).

- [ ] The window shot (w95, the reference interior window, ~frame 1577 of
      the reference video): recorded 2026-12-03 in a 900 s run (`wrec-19`,
      `C:/Users/theod/causeway-captures/wrec-19/capture-1`), but its replay
      hangs the card or draws 6.5 dB (`fast-loop.md`, item 1), so it stays
      `missing` in the manifest until it replays.
- [ ] The intake scene: no frame number written down, and runs here reach
      only ~w74 within 300 s (the world slows to 7 s a frame).

Either needs a faster world (`gpu-frame-cost.md`, `frame-preparing-cost.md`)
or a run that starts nearer the scene.
