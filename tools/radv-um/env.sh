# Source this before a run that uses the unified-memory backend:
#   source tools/radv-um/env.sh
#   VICTORY_UM=1 cargo xtask smoke ... (as docs/debugging.md, "On Linux (Wine)")
# Wine's Vulkan then loads the patched RADV that setup.sh built.
_um_here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
_um_root=$(cd "$_um_here/../.." && pwd)
export WINEPREFIX=${WINEPREFIX:-$_um_root/wineprefix}
export VK_DRIVER_FILES=$_um_here/deps/mesa-inst/share/vulkan/icd.d/radeon_icd.x86_64.json
export WINEDLLOVERRIDES=${WINEDLLOVERRIDES:-d3d12,d3d12core,dxgi=n;d3dcompiler_47=n,b;winemenubuilder.exe=d}
if [ -x "$_um_here/deps/wineserver/server/wineserver" ]; then
  export WINESERVER=$_um_here/deps/wineserver/server/wineserver
fi
unset _um_here _um_root
