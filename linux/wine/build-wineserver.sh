#!/usr/bin/env bash
# Builds Proton Experimental's wineserver with 0001-server-view-tree.patch and installs it
# into a copy of Proton Experimental ("Proton - Experimental (victory)"), leaving Steam's untouched.
#
# Why: wineserver keeps each process's mapped views in a list. Every map call walks the whole
# list (is_valid_view_addr), every unmap walks it to the view (req_unmap_view). VIctory maps
# Xbox physical pages as one view each, so with tens of thousands of views wineserver sat on a
# full core (25% of all samples in a system-wide perf, 2026-11-28). The patch adds a tree.
#
# Needs: sudo dnf install autoconf   (flex and bison are not used by this path)
# Usage: linux/wine/build-wineserver.sh            (re-run after Steam updates Proton Experimental)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
XBOX="${XBOX:-$HOME/Games/Emulation/xbox}"
SRC="${WINE_SRC:-$XBOX/wine-proton}"
BUILD="${WINE_BUILD:-$XBOX/wine-proton-build}"
STEAM_COMMON="${STEAM_COMMON:-$HOME/.steam/steam/steamapps/common}"
PROTON_SRC="$STEAM_COMMON/Proton - Experimental"
PROTON_DST="${PROTON_DST:-$STEAM_COMMON/Proton - Experimental (victory)}"

for t in git gcc perl autoreconf; do
    command -v "$t" >/dev/null || { echo "missing $t: sudo dnf install autoconf" >&2; exit 1; }
done

# The Wine tag Proton was built from, e.g. "experimental-11.0-20261123b" -> experimental-wine-11.0-20261123b.
ver="$(awk '{print $2}' "$PROTON_SRC/version")"
tag="${ver%-x86_64}"; tag="${tag/experimental-/experimental-wine-}"
echo "Proton Experimental: $ver -> wine tag $tag"

if [[ ! -d "$SRC/.git" ]]; then
    git clone --depth 1 --branch "$tag" https://github.com/ValveSoftware/wine.git "$SRC"
fi
cd "$SRC"
if [[ "$(git describe --tags --exact-match HEAD~1 2>/dev/null || git describe --tags --exact-match HEAD 2>/dev/null)" != "$tag" ]]; then
    git fetch --depth 1 origin tag "$tag"
    git checkout -q -B victory-view-tree "$tag"
fi
if ! git log -1 --format=%s | grep -q 'Index each process.s views in a tree'; then
    git -c user.name="VIctory Linux" -c user.email="noreply@localhost" am -q "$HERE/0001-server-view-tree.patch"
fi
[[ -x configure ]] || autoreconf -fi

# Valve's tree lacks Wine's generated files (wine/vulkan.h, ntsyscalls.h, ...), so its Makefile
# cannot be made. configure still writes include/config.h before it fails, which is all
# wineserver needs; its sources are then compiled directly.
mkdir -p "$BUILD"; cd "$BUILD"
if [[ ! -f include/config.h ]]; then
    "$SRC/configure" --enable-win64 --without-mingw --without-x --without-freetype --without-wayland \
        --without-vulkan --without-gstreamer --without-pulse --without-alsa --without-cups --without-dbus \
        --without-gnutls --without-sane --without-krb5 --without-netapi --without-opencl --without-pcap \
        --without-sdl --without-udev --without-usb --without-v4l2 --without-xinerama --without-capi \
        --without-gphoto --without-inotify --without-ffmpeg --without-opengl --without-osmesa \
        --without-unwind --without-pcsclite --without-gssapi --without-oss >configure.log 2>&1 || true
    [[ -f include/config.h ]] || { tail -20 configure.log; exit 1; }
fi
# The checked-in protocol headers are older than server/protocol.def.
(cd "$SRC" && perl tools/make_requests)
OUT="$BUILD/server-direct"; rm -rf "$OUT"; mkdir -p "$OUT"
for f in $(sed -n '/^SOURCES/,/^$/p' "$SRC/server/Makefile.in" | grep -oE '[a-z0-9_]+\.c'); do
    extra=(); [[ $f == unicode.c ]] && extra=(-DBINDIR='"/proton/bin"' -DDATADIR='"/proton/share"')
    gcc -c -O2 -march=znver2 -g -D__WINESRC__ -D_REENTRANT -I"$BUILD/include" -I"$SRC/include" -I"$SRC/server" \
        "${extra[@]}" -o "$OUT/${f%.c}.o" "$SRC/server/$f" 2>>"$OUT/cc.log" || { grep error "$OUT/cc.log" | head; exit 1; }
done
gcc -o "$OUT/wineserver" "$OUT"/*.o -lm

# A copy of Proton Experimental with this wineserver (hard links: no extra space; a real file for wineserver).
if [[ ! -d "$PROTON_DST" || "$(cat "$PROTON_DST/version" 2>/dev/null)" != "$(cat "$PROTON_SRC/version")" ]]; then
    rm -rf "$PROTON_DST"
    cp -al "$PROTON_SRC" "$PROTON_DST"
fi
rm -f "$PROTON_DST/files/bin/wineserver"
install -m 755 "$OUT/wineserver" "$PROTON_DST/files/bin/wineserver"
echo "installed: $PROTON_DST/files/bin/wineserver"
echo "use it:    PROTON=\"$PROTON_DST/proton\" ./run-victory.sh dark"
