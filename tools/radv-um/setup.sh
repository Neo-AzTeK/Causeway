#!/bin/bash
# Builds the driver stack the unified-memory backend needs (Linux, AMD):
# RADV with the title-memory alias (patches/mesa.patch), vkd3d-proton with its
# descriptor and heap-size changes (patches/vkd3d*.patch), and optionally a
# wineserver with faster view lookups (patches/wine.patch). Then installs
# vkd3d-proton into the Wine prefix runs use.
#
# Usage: tools/radv-um/setup.sh [tools|mesa|vkd3d|wine|prefix]...
#        (no argument: all of them, in that order)
# Then:  source tools/radv-um/env.sh, and run with VICTORY_UM=1.
#
# The patches come from lobomfz/VIctory-xmem (GPL-3.0), commit f7f0360.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/env.sh"
deps=$here/deps
sys=$WINEPREFIX/drive_c/windows/system32

MESA=(https://gitlab.freedesktop.org/mesa/mesa.git mesa-26.3.1)
VKD3D=(https://github.com/HansKristian-Work/vkd3d-proton 71cae091b06571e51446cf2a937f0b04c237c04d)
WINE=(https://gitlab.winehq.org/wine/wine.git)

# Runs a build step with its output in deps/<name>.log; shows the tail if it fails.
logged() {
  local log=$deps/$1.log
  shift
  if ! "$@" >>"$log" 2>&1; then
    tail -n 30 "$log"
    exit 1
  fi
}

# Everything a checkout holds beyond its commit, submodules included.
patched() {
  git -C "$1" diff --full-index --ignore-submodules=dirty HEAD
  git -C "$1" submodule -q foreach --recursive 'git diff --full-index --ignore-submodules=dirty HEAD'
}

# The submodule path a `<name>.<submodule>.patch` file applies to.
submodule_of() {
  local name=${2##*/}
  name=${name#*.}
  git -C "$1" submodule -q foreach --recursive 'echo "$displaypath"' |
    awk -F/ -v name="${name%.patch}" '$NF == name && !found { print; found = 1 }'
}

# Fetches <ref> of <url> into deps/<name> and applies patches/<name>.patch and
# patches/<name>.<submodule>.patch. Done again only when the ref or a patch
# changed; refuses to throw away local edits to the checkout.
source_of() {
  local name=$1 url=$2 ref=$3 dir=$deps/$1 patch=$here/patches/$1.patch sub
  local subs=()
  for sub in "$here/patches/$name".*.patch; do
    if [ -f "$sub" ]; then subs+=("$sub"); fi
  done
  local stamp
  stamp="$ref $(cat "$patch" ${subs[@]+"${subs[@]}"} | sha256sum)"
  if [ ! -d "$dir/.git" ]; then git init -q "$dir"; fi
  if git -C "$dir" remote get-url origin >/dev/null 2>&1; then
    git -C "$dir" remote set-url origin "$url"
  else
    git -C "$dir" remote add origin "$url"
  fi
  if [ "$(cat "$dir/.git/um-stamp" 2>/dev/null)" = "$stamp" ]; then return; fi
  if [ -f "$dir/.git/um-patch" ] && [ "$(patched "$dir" | sha256sum)" != "$(sha256sum <"$dir/.git/um-patch")" ]; then
    echo "deps/$name has edits the patches do not: save them into patches/$name*.patch first"
    exit 1
  fi
  echo "fetching $name $ref"
  git -C "$dir" fetch -q --depth 1 origin "$ref"
  git -C "$dir" submodule -q foreach --recursive 'git reset -q --hard'
  git -C "$dir" reset -q --hard
  git -C "$dir" checkout -q --detach FETCH_HEAD
  git -C "$dir" submodule update -q --init --recursive --depth 1
  git -C "$dir" apply --index "$patch"
  for sub in ${subs[@]+"${subs[@]}"}; do
    git -C "$dir/$(submodule_of "$dir" "$sub")" apply --index "$sub"
  done
  patched "$dir" >"$dir/.git/um-patch"
  echo "$stamp" >"$dir/.git/um-stamp"
}

step_tools() {
  local missing=() pc=() t p
  for t in git python3 pkg-config ninja glslangValidator x86_64-w64-mingw32-gcc x86_64-w64-mingw32-g++ \
    x86_64-w64-mingw32-strip widl flex bison make wine; do
    command -v "$t" >/dev/null || missing+=("$t")
  done
  if ((${#missing[@]})); then echo "install first: ${missing[*]}"; exit 1; fi
  for p in "libdrm >= 2.4.133" "libdrm_amdgpu >= 2.4.133" xcb xcb-randr x11-xcb "xcb-dri3 >= 1.13" \
    "xcb-present >= 1.13" xcb-shm xcb-sync "xshmfence >= 1.1" xcb-xfixes "xrandr >= 1.3" \
    "wayland-client >= 1.18" "wayland-server >= 1.18" "wayland-protocols >= 1.49"; do
    pkg-config --exists "$p" 2>/dev/null || pc+=("$p")
  done
  if ((${#pc[@]})); then
    echo "install first: ${pc[*]}"
    echo "  Arch: libdrm libxcb libx11 libxrandr libxshmfence wayland wayland-protocols"
    echo "  Debian/Ubuntu: libdrm-dev libxcb1-dev libx11-dev libx11-xcb-dev libxrandr-dev libxshmfence-dev libwayland-dev wayland-protocols"
    exit 1
  fi
  if ! "$deps/venv/bin/meson" --version >/dev/null 2>&1; then
    python3 -m venv --clear "$deps/venv"
    "$deps/venv/bin/pip" install -q --disable-pip-version-check meson mako pyyaml packaging
  fi
}

step_mesa() {
  source_of mesa "${MESA[@]}"
  local b=$deps/mesa/build
  if [ ! -f "$b/build.ninja" ]; then
    logged mesa meson setup "$b" "$deps/mesa" --prefix "$deps/mesa-inst" --buildtype release -Db_ndebug=true \
      -Dvulkan-drivers=amd -Dgallium-drivers= -Dplatforms=x11,wayland -Dllvm=disabled \
      -Dgles1=disabled -Dgles2=disabled -Dopengl=false -Dgbm=disabled -Dglx=disabled -Degl=disabled \
      -Dvideo-codecs= -Dvulkan-layers= -Dtools=
  fi
  echo "building mesa (RADV)"
  logged mesa meson install -C "$b"
}

step_vkd3d() {
  source_of vkd3d "${VKD3D[@]}"
  local b=$deps/vkd3d/build
  if [ ! -f "$b/build.ninja" ]; then
    logged vkd3d meson setup "$b" "$deps/vkd3d" --cross-file "$deps/vkd3d/build-win64.txt" --buildtype release \
      -Denable_tests=false -Denable_extras=false
  fi
  echo "building vkd3d-proton"
  logged vkd3d meson compile -C "$b"
}

# Optional: a wineserver whose view lookups are a tree, not a list. The title
# maps many views; the system wineserver works, more slowly. Skipped when the
# patch does not apply to the installed Wine's version.
step_wine() {
  local ver ref dir=$deps/wine patch=$here/patches/wine.patch b=$deps/wineserver
  ver=$(wine --version)
  ref=${ver%% *}
  if [ ! -d "$dir/.git" ]; then
    git init -q "$dir"
    git -C "$dir" remote add origin "${WINE[0]}"
  fi
  local stamp
  stamp="$ref $(sha256sum <"$patch")"
  if [ "$(cat "$dir/.git/um-stamp" 2>/dev/null)" != "$stamp" ]; then
    echo "fetching wine $ref"
    git -C "$dir" fetch -q --depth 1 origin "$ref" || { echo "note: no tag $ref upstream; keeping the system wineserver"; return; }
    git -C "$dir" reset -q --hard
    git -C "$dir" checkout -q --detach FETCH_HEAD
    if ! git -C "$dir" apply --index "$patch" 2>/dev/null; then
      echo "note: patches/wine.patch does not apply to $ref; keeping the system wineserver"
      git -C "$dir" reset -q --hard
      rm -rf "$b"
      return
    fi
    echo "$stamp" >"$dir/.git/um-stamp"
  fi
  if [ "$(cat "$b/version" 2>/dev/null)" != "$ver" ]; then rm -rf "$b"; fi
  mkdir -p "$b"
  if [ ! -f "$b/Makefile" ]; then
    (cd "$b" && logged wineserver "$deps/wine/configure" --enable-win64 --without-x --without-wayland \
      --without-freetype --without-vulkan --disable-tests)
  fi
  echo "building wineserver"
  logged wineserver make -C "$b" -j"$(nproc)" server/wineserver
  echo "$ver" >"$b/version"
}

step_prefix() {
  if [ ! -f "$WINEPREFIX/system.reg" ]; then
    echo "no Wine prefix at $WINEPREFIX: make it as docs/debugging.md says, then run this step again"
    exit 1
  fi
  mkdir -p "$sys"
  x86_64-w64-mingw32-strip -o "$sys/d3d12.dll" "$deps/vkd3d/build/libs/d3d12/d3d12.dll"
  x86_64-w64-mingw32-strip -o "$sys/d3d12core.dll" "$deps/vkd3d/build/libs/d3d12core/d3d12core.dll"
  echo "vkd3d-proton (patched) installed into $sys"
}

mkdir -p "$deps"
export PATH=$deps/venv/bin:$PATH
if (($# == 0)); then set -- tools mesa vkd3d wine prefix; fi
case " $* " in *" tools "*) ;; *) step_tools ;; esac
for step in "$@"; do
  case "$step" in
  tools | mesa | vkd3d | wine | prefix) "step_$step" ;;
  *) echo "usage: setup.sh [tools|mesa|vkd3d|wine|prefix]..."; exit 1 ;;
  esac
done
