# scene-library-gaps

Not a ranked problem: a task. Scenes the library (`cargo xtask scenes`)
should hold and cannot yet record here, because a 300 s run does not reach
them. Recording a scene needs the frame named, then a capture (~95 s with
the recorder that keeps the card's writes apart).

- [ ] The window shot (w95, the reference interior window, ~frame 1577 of
      the reference video): a 300 s run on a warm cache reaches 31 to 42
      world lines at 0.3 to 0.6 fps, short of w95 plus a capture.
- [ ] The intake scene: no frame number written down, and runs here reach
      only ~w74 within 300 s (the world slows to 7 s a frame).

Either needs a faster world (`gpu-frame-cost.md`, `frame-preparing-cost.md`)
or a run that starts nearer the scene.
