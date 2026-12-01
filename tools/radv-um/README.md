# radv-um: the driver stack of the unified-memory backend

Linux and an AMD card with resizable BAR. Builds RADV and vkd3d-proton with
the patches in `patches/` (from `lobomfz/VIctory-xmem`, GPL-3.0, commit
f7f0360) and installs vkd3d-proton into the Wine prefix
(`docs/debugging.md`, "On Linux (Wine)").

    tools/radv-um/setup.sh            # tools, mesa, vkd3d, wine, prefix
    source tools/radv-um/env.sh
    VICTORY_UM=1 cargo xtask smoke ...

Needs several GB free for the Mesa and vkd3d-proton checkouts and builds
(`deps/`, git-ignored) and mingw-w64 for vkd3d-proton. The wineserver step
is optional and skipped when its patch does not fit the installed Wine.

What the backend does and its steps: `docs/TODO/radv-unified-memory.md`.
