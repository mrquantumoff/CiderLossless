#!/usr/bin/env bash
# Packs a staged Windows build (scripts/build-windows.sh) into
#   <out>/CiderLossless-<version>-windows-x64-setup.exe
# with NSIS: makensis from PATH, or from an Ubuntu image in Docker when it isn't installed.
#
# Usage: pack-windows-installer.sh <stage-dir> <version> <out-dir>
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
stage="$(realpath "$1")"
version="$2"
mkdir -p "$3"
out="$(realpath "$3")"
setup="CiderLossless-$version-windows-x64-setup.exe"

if command -v makensis > /dev/null; then
    makensis -V2 -DVERSION="$version" -DSTAGE="$stage" -DOUTFILE="$out/$setup" "$root/installer/windows/cider-lossless.nsi"
else
    docker image inspect cider-lossless-nsis > /dev/null 2>&1 ||
        printf 'FROM ubuntu:24.04\nRUN apt-get update && apt-get install -y --no-install-recommends nsis && rm -rf /var/lib/apt/lists/*\n' |
        docker build -q -t cider-lossless-nsis - > /dev/null
    docker run --rm --user "$(id -u):$(id -g)" \
        -v "$root/installer/windows:/src:ro" -v "$stage:/stage:ro" -v "$out:/out" \
        cider-lossless-nsis makensis -V2 -DVERSION="$version" -DSTAGE=/stage -DOUTFILE="/out/$setup" /src/cider-lossless.nsi
fi
echo "$out/$setup"
