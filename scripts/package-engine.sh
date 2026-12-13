#!/usr/bin/env bash
# Bundle the release engine with the native libraries it loads at runtime.
# Layout matches what engine/src/config.rs and the binary's $ORIGIN rpath expect.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
out="$(realpath -m "${1:-dist}")"
name=cider-lossless-engine-linux-x86_64
stage="$out/$name"

rm -rf "$stage"
mkdir -p "$stage/hybris-linker" "$stage/android-stubs"
install -m 755 "$root/engine/target/release/cider-lossless-engine" "$stage/"
install -m 755 "$root/drm/libdrm_client.so" "$stage/"
install -m 755 "$root/drm/hybris-linker/q.so" "$stage/hybris-linker/"
install -m 755 "$root"/drm/stubs/out/*.so "$stage/android-stubs/"
install -m 755 "$root/scripts/fetch-fairplay-libs.sh" "$stage/"
install -m 644 "$root/scripts/fairplay-libs.lock" "$root/LICENSE" "$stage/"
install -m 644 "$root/drm/LICENSE" "$stage/LICENSE.drm"

tar -C "$out" -czf "$out/$name.tar.gz" "$name"
rm -rf "$stage"
echo "$out/$name.tar.gz"
