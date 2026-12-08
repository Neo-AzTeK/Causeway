# Causeway

Runs an Xbox Series X|S title natively on Windows, from files you supply: the
title's x86-64 code runs unchanged, Causeway supplies the platform under it and
recompiles its shaders for Direct3D 12. A fork of VIctory, whose name the
crates, binary (`victory`) and variables keep. No game files are included.

**Not playable.** Boot, menus, intro video, saves and input work; the world
loads very slowly and its 3D scene does not draw. Network is offline by design.
Live state: `docs/TODO/`.

## Frame cost

A world frame, median over world lines. Update this table after a measured run
(`cargo xtask smoke --quiet`; how to read it: `docs/memory.md`).

Measured 2026-12-07, `main` with emulated mesh calls in batches and their
converters run at once, Series S settings, GTX 1070, warm caches pre-built,
quiet machine, 23 steady world lines of a 300 s run (`VICTORY_ASYNC=1`).
Goal: under 100 ms (`docs/TODO/frame-100ms.md`).

| Part | ms per frame |
|------|-------------:|
| **Frame** | **~750** |
| Preparing (submitting thread) | ~205 |
| GPU | ~400 |
| Copy-back | ~70 |

The host waits for the GPU after each of ~22 submissions, so a frame is about
preparing + GPU + copy-back. Dropped work makes each part smaller than a full
frame would be.

> Entering the world can hang the GPU and make Windows reset the display
> driver.

## Requirements

- Windows 10/11 x64, a CPU with AVX2
- a Direct3D 12 GPU with shader model 6.6
- Rust (pinned in `rust-toolchain.toml`)
- several GiB of free commit (error 1455 in `crashes.log`: enlarge the paging
  file)

## Build and run

```powershell
copy victory.example.toml victory.toml   # set your paths, outside the repo
cargo build --release -p victory
target\release\victory.exe run <game dir>\<the title's exe> --execute
```

`victory --help` lists the other commands. Saves, settings and `crashes.log`
are in `%LOCALAPPDATA%\victory\data`. Optional:

- `victory translate --cache --pipelines` makes shaders and pipelines ahead of
  time, so draws do not wait for them.
- `VICTORY_D3D12_ADAPTER=<index|name>` picks a GPU other than the
  high-performance one.
- `VICTORY_FIDELITYFX_DIR` points at the
  [FidelityFX SDK](https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK)'s
  `Kits/FidelityFX/signedbin` to use its PC upscaler (Series S mode).
- `VICTORY_RAY_TRACING=off` trades the ray-traced shadowing for speed.
  Default: on.

## Controls

XInput pads. Without one, the keyboard is a pad while the window has focus:
WASD / IJKL sticks, arrows D-pad, Enter Backspace X Y for A B X Y, Q E
shoulders, Z C triggers, F H stick clicks, Esc Menu, Tab View.

## Development

`CONTRIBUTING.md` has the rules; `docs/` has architecture, debugging and the
asset policy. Agents also read `AGENTS.md`.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
