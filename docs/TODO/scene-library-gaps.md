# scene-library-gaps

Not a ranked problem: a task. Scenes the library (`cargo xtask scenes`)
should hold and cannot yet record here, because a 300 s run does not reach
them. Recording a scene needs the frame named, then a capture (~95 s with
the recorder that keeps the card's writes apart).

- [ ] The intake scene: no frame number written down, no regions file or
      reference pictures (nor for the yard), and runs here reach
      only ~w74 within 300 s (the world slows to 7 s a frame).

It needs a faster world (`gpu-frame-cost.md`, `frame-preparing-cost.md`)
or a run that starts nearer the scene.

Region floors in the manifest are regression floors from a measured replay,
not the footage's values: tighten them as fixes move the stops towards 0.
