#!/usr/bin/env bash
# Cross-builds the Windows release on Linux and packs it into an installer:
#   dist/CiderLossless-<version>-windows-x64-setup.exe
#
# Builds the libhybris-win loader (libhybris-core.dll, hybris-linker/q.so) from a pinned commit,
# libdrm_client.dll from drm/, the engine for x86_64-pc-windows-gnu, and the plugin, then bundles
# VLC's runtime and the MinGW DLLs they import into build/windows/stage, and packs that with
# scripts/pack-windows-installer.sh. With --stage-only it stops after staging (CI packs the stage
# in another job, since the UCRT MinGW and NSIS live on different distributions).
#
# Needs: x86_64-w64-mingw32-gcc/g++ (a UCRT MinGW, as upstream's MSYS2 UCRT64 build uses; Arch's
# mingw-w64-gcc is one, Ubuntu's is not), gcc, rustup target x86_64-pc-windows-gnu, node/npm, 7z,
# curl, file, and makensis or docker.
# Node 22's npm; newer npm refuses the plugin's git dependency.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
work="$root/build/windows"
dist="$root/dist"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/engine/Cargo.toml" | head -1)"

HYBRIS_REPO=https://github.com/silentone12725/libhybris-win
HYBRIS_COMMIT=96125ef983874134deaa1cddd7b763f55f70c1b1
VLC_VERSION=3.0.21
VLC_SHA256=9d2b24d6bc4196b3da8d181a3878678ba272e2a7690321f8826da76a69b2fb9c
# VLC plugin groups an audio-only player needs; the rest (video, GUI, Lua, streaming out) is dropped.
VLC_PLUGINS=(access audio_filter audio_mixer audio_output codec demux logger misc packetizer stream_extractor stream_filter)
MINGW=x86_64-w64-mingw32
MINGW_BIN="$(dirname "$("$MINGW-gcc" -print-libgcc-file-name)")"
# MSYS2 keeps the runtime DLLs next to the compiler and ships objdump unprefixed.
MINGW_GCC_BIN="$(dirname "$(command -v "$MINGW-gcc")")"
OBJDUMP="$(command -v "$MINGW-objdump" || command -v objdump)" || {
    echo "build-windows: $MINGW-objdump not found; it lists the MinGW DLLs to bundle" >&2
    exit 1
}

"$MINGW-gcc" -dumpspecs | grep -q ucrt || {
    echo "build-windows: $MINGW-gcc does not target UCRT; the loader and DRM DLLs must share the C runtime" >&2
    exit 1
}

mkdir -p "$work" "$dist"

build_hybris() {
    local src="$work/libhybris-win" out="$work/hybris"
    if [ ! -d "$src/.git" ]; then
        git clone -q "$HYBRIS_REPO" "$src"
    fi
    git -C "$src" fetch -q origin "$HYBRIS_COMMIT" 2>/dev/null || true
    git -C "$src" checkout -q --force "$HYBRIS_COMMIT"
    # Teach the guest TLS rewriter's instruction-length decoder the opcodes it was missing
    # (shifts, cdqe, group 3, ...): an unknown one desynced its sweep and left stack-guard
    # fs:0x28 reads unrewritten, which fault on the engine's threads during sign-in.
    git -C "$src" apply "$root/scripts/libhybris-win.patch"

    # Upstream's script builds natively under MSYS2 and writes to /tmp. Run a copy that keeps its
    # output in $out, skips the NDK fixture tests, and lets GCC 14+ accept the pointer-type
    # mismatches in windows_hook_table.c (as MSYS2's GCC 16 build of upstream does).
    local script="$src/.cider-build.sh"
    # shellcheck disable=SC2016 # the ${cflags[@]} below is text in upstream's script, not ours
    sed -e "s#/tmp/hybris-x86_64-build#$out/build#g" \
        -e "s#/tmp/hybris-linker#$out/hybris-linker#g" \
        -e 's/gcc -c "\${cflags\[@\]}" -x c/gcc -c "${cflags[@]}" -fpermissive -x c/' \
        "$src/build-and-test-x86_64.sh" > "$script"
    # The first mingw-only block builds Android NDK fixtures; turn it off.
    local fixture_line
    fixture_line=$(grep -n 'Building Android x86-64 runtime fixture' "$script" | cut -d: -f1)
    [ -n "$fixture_line" ] || { echo "build-windows: libhybris-win build script changed; update build_hybris" >&2; exit 1; }
    sed -i "$((fixture_line - 2))s/.*/if false; then/" "$script"
    grep -q -- '-fpermissive' "$script" || { echo "build-windows: could not patch libhybris-win build" >&2; exit 1; }

    local shims="$work/mingw-shims"
    mkdir -p "$shims" "$out/hybris-linker"
    printf '#!/bin/sh\nexec %s-gcc "$@"\n' "$MINGW" > "$shims/gcc"
    printf '#!/bin/sh\nexec %s-gcc "$@"\n' "$MINGW" > "$shims/cc"
    printf '#!/bin/sh\nexec %s-g++ "$@"\n' "$MINGW" > "$shims/g++"
    chmod +x "$shims"/*
    (cd "$src" && PATH="$shims:$PATH" bash "$script" > "$out/build.log" 2>&1) || {
        tail -30 "$out/build.log" >&2
        exit 1
    }
    cp "$out/build/libhybris-core.so" "$out/libhybris-core.dll"
    file "$out/libhybris-core.dll" "$out/hybris-linker/q.so" | grep -c 'PE32+' | grep -qx 2
}

fetch_vlc() {
    local archive="$work/vlc-$VLC_VERSION-win64.7z"
    if [ ! -f "$archive" ] || [ "$(sha256sum "$archive" | cut -d' ' -f1)" != "$VLC_SHA256" ]; then
        curl -fsSL -o "$archive" "https://get.videolan.org/vlc/$VLC_VERSION/win64/vlc-$VLC_VERSION-win64.7z"
    fi
    [ "$(sha256sum "$archive" | cut -d' ' -f1)" = "$VLC_SHA256" ] || { echo "build-windows: VLC checksum mismatch" >&2; exit 1; }
    rm -rf "$work/vlc"
    mkdir -p "$work/vlc"
    7z x -y -o"$work/vlc" "$archive" > /dev/null
}

# Copies every MinGW runtime DLL that the given binaries import, transitively.
bundle_mingw_runtime() {
    local stage="$1"; shift
    local -a queue=("$@")
    local -A seen=()
    while [ ${#queue[@]} -gt 0 ]; do
        local bin="${queue[0]}"
        queue=("${queue[@]:1}")
        local dll
        for dll in $("$OBJDUMP" -p "$bin" | sed -n 's/^\s*DLL Name: //p'); do
            [ -n "${seen[$dll]:-}" ] && continue
            seen[$dll]=1
            local candidate
            for candidate in "$MINGW_BIN/$dll" "/usr/$MINGW/bin/$dll" "$MINGW_GCC_BIN/$dll"; do
                if [ -f "$candidate" ]; then
                    cp "$candidate" "$stage/"
                    queue+=("$candidate")
                    break
                fi
            done
        done
    done
}

build_hybris
fetch_vlc

make -C "$root/drm" android-stubs > /dev/null
make -C "$root/drm" MINGW_CC="$MINGW-gcc" MINGW_CXX="$MINGW-g++" windows-build > /dev/null

(cd "$root/engine" &&
    VLC_SDK_LIB="$work/vlc/vlc-$VLC_VERSION/sdk/lib" \
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="$MINGW-gcc" \
    cargo build --release --locked --target x86_64-pc-windows-gnu)

(cd "$root/plugin" && npm ci && npm run build)

stage="$work/stage"
rm -rf "$stage"
mkdir -p "$stage/hybris-linker" "$stage/android-stubs" "$stage/plugins" "$stage/cider-plugin"
cp "$root/engine/target/x86_64-pc-windows-gnu/release/cider-lossless-engine.exe" "$stage/"
cp "$root/drm/build-windows/libdrm_client.dll" "$work/hybris/libhybris-core.dll" "$stage/"
cp "$work/hybris/hybris-linker/q.so" "$stage/hybris-linker/"
cp "$root"/drm/stubs/out/*.so "$stage/android-stubs/"
cp "$root/scripts/fairplay-libs.lock" "$stage/"
cp "$root/plugin/dist/plugin.js" "$root/plugin/dist/plugin.yml" "$stage/cider-plugin/"
vlc="$work/vlc/vlc-$VLC_VERSION"
cp "$vlc/libvlc.dll" "$vlc/libvlccore.dll" "$stage/"
for group in "${VLC_PLUGINS[@]}"; do
    cp -r "$vlc/plugins/$group" "$stage/plugins/"
done
cp "$root/LICENSE" "$stage/LICENSE.txt"
cp "$root/drm/LICENSE" "$stage/LICENSE.drm.txt"
cp "$work/libhybris-win/LICENSE.Apache2" "$stage/LICENSE.libhybris.txt"
cp "$vlc/COPYING.txt" "$stage/LICENSE.vlc.txt"
bundle_mingw_runtime "$stage" "$stage/libdrm_client.dll" "$stage/libhybris-core.dll" \
    "$stage/hybris-linker/q.so" "$stage/cider-lossless-engine.exe"

if [ "${1:-}" = "--stage-only" ]; then
    echo "$stage"
    exit 0
fi
"$root/scripts/pack-windows-installer.sh" "$stage" "$version" "$dist"
