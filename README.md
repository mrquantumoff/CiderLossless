# CiderLossless

A custom Rust clone of [Adam-desktop](https://github.com/silentone12725/Adam-desktop)'s FairPlay/ALAC lossless playback engine paired with a **Cider PluginKit v4** plugin.

## How it works

1. **`drm/` (`libdrm_client.so`)** — The C/C++ `libhybris` + Android FairPlay bridge (from Adam-desktop, MIT) that loads Apple's Android FairPlay libraries in-process without needing an emulator.
2. **`engine/` (`cider-lossless-engine`)** — A Rust daemon that:
   - Fetches Apple Music song metadata and `enhancedHls` ALAC playlists (`src/apple/`).
   - Selects Lossless (up to 24-bit / 48 kHz) or Hi-Res Lossless (up to 24-bit / 192 kHz) ALAC variants.
   - Parses and decrypts FairPlay CBCS-encrypted fMP4 ALAC streams in pure Rust (`src/alac/`) via `libdrm_client.so` FFI (`src/drm/`).
   - Streams decrypted fragments progressively to a local disk cache (`src/cache.rs`) and plays them natively through `libVLC` (`src/vlc.rs`).
   - Downloads and transcodes lossless tracks in pure Rust (`src/download.rs`, `src/transcode.rs`) to tagged FLAC (compression levels 0–8) or WAV with embedded artwork, metadata, and synced `.lrc` / plain-text lyrics (`src/apple/lyrics.rs`), plus full-library scanning (`src/apple/library.rs`).
   - Exposes a local HTTP + SSE API on `http://127.0.0.1:10769` (`src/server.rs`) with live codec, bit depth, sample rate, measured bitrate (kbps), and download progress.
3. **`plugin/` (`cider-lossless-plugin`)** — A Cider PluginKit v4 plugin that:
   - **Routes playback**: Dolby Atmos tracks play in Cider while its Atmos is on (Auto mode); everything else mutes Cider and plays through the engine, with Cider's queue, transport, scrubber and lyrics kept in sync (adaptive clock sync, typically within ~10–30 ms).
   - **Follows Cider's audio settings**: its volume and Sound Check, including the Sound Check target loudness (e.g. -9 LUFS).
   - **Quality badge in Cider's own badge row**: Lossless / Hi-Res / Atmos / AAC next to the Cider Audio badge, with bit depth and sample rate (e.g. `24/44.1`, can be hidden). Click it for codec, bitrate, Sound Check gain, routing details, and quick song download.
   - **Lossless Downloads** (main menu → *Cider Lossless Downloads…*, Settings → *Downloads*, or context menu → *Download Lossless*): download single songs, albums, playlists, or your **entire library** to a user-chosen folder as **FLAC** (compression level 0–8) or **WAV** with synced `.lrc` lyrics and full tags/cover art (prompts once before the first download with a Terms of Service notice).
   - **Settings inside Cider** (main menu → *Cider Lossless…*, or Settings → Plugins): Apple ID sign-in/out with 2FA, FairPlay library download, Hi-Res, Atmos routing, download format/compression/folder/lyrics, cache size and clearing, engine address.
   - **Update notifications** when a new release is published.
   - Playback stops automatically when Cider quits.

## Quick Start

### 1. Build everything
```bash
git clone https://github.com/mrquantumoff/CiderLossless
cd CiderLossless
make all
```

### 2. Download Apple's Android FairPlay libraries (one-time, ~68 MB)
```bash
make fetch-fairplay
```
This downloads the checksum-verified libraries into `~/.config/cider-lossless/drm/rootfs/system/lib64` alongside the built Android stubs.

### 3. Run the Rust lossless engine
```bash
make run
# or directly:
./engine/target/release/cider-lossless-engine --port 10769
```

### 4. Load the plugin in Cider
Copy or symlink `plugin/dist` (`plugin.js` and `plugin.yml`) into your Cider plugins directory (e.g. `~/.config/sh.cider.genten/plugins/dev.ciderlossless.plugin/`), restart Cider, open **Cider Lossless…** from the main menu, and sign in with your Apple ID to enable FairPlay ALAC decryption.

## API Endpoints (Engine)
- `GET /api/v1/health` — Engine version, DRM status, and current playback snapshot
- `GET /api/v1/events` — Server-Sent Events (SSE) stream of live DRM + playback/bitrate state
- `POST /api/v1/drm/login` — `{ "username": "...", "password": "..." }`
- `POST /api/v1/drm/challenge` — `{ "answer": "123456" }` (2FA verification code)
- `POST /api/v1/drm/logout` — Clear FairPlay session
- `GET /api/v1/track/{id}/info` — Catalog metadata & lossless/hi-res/atmos capability flags
- `POST /api/v1/playback/play` — `{ "track_id": "...", "storefront": "us", "hi_res": true, "start_ms": 0 }`
- `POST /api/v1/playback/{pause,resume,stop,seek,volume,mute}`
- `PUT /api/v1/playback/normalization` — `{ "enabled": true, "target_lufs": -9 }`
- `GET /api/v1/playback/status`
- `POST /api/v1/drm/fetch-libs` — Download Apple's FairPlay libraries in the background
- `GET`/`PUT /api/v1/settings` — `{ "storefront", "language", "hi_res", "max_cache_mb", "download_dir", "download_format", "flac_compression_level", "download_lyrics", "download_tos_acknowledged" }`, saved to `~/.config/cider-lossless/settings.json`
- `GET /api/v1/cache`, `POST /api/v1/cache/clear`
- `GET /api/v1/downloads` — Queue summary and paginated items (`?status=&offset=&limit=`)
- `POST /api/v1/downloads/acknowledge-tos` — Acknowledge first-download Terms of Service warning
- `POST /api/v1/downloads/{enqueue,album,playlist,library}` — Queue tracks, albums, playlists, or the entire library (returns `412` with `code: "tos_required"` until acknowledged)
- `POST /api/v1/downloads/{pause,resume,cancel,clear,retry}` and `POST /api/v1/downloads/item/{id}/cancel`
- `POST /api/v1/downloads/{pick-folder,open-folder}` — Open native directory chooser (`zenity`/`kdialog`/`yad`) or open download folder (`xdg-open`)

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/mrquantumoff/CiderLossless/main/install.sh | bash
```

The installer downloads the latest release, verifies checksums, installs the engine to `~/.local/share/cider-lossless`, fetches Apple's FairPlay libraries, installs the plugin into Cider (native and Flatpak), and starts a `cider-lossless-engine` systemd user service. Pass options after `bash -s --`: `--install-deps`, `--version vX.Y.Z`, `--skip-fairplay`, `--no-service`, `--no-plugin`, `--force`, `--uninstall`.

Run the same command again to update: it replaces the engine and plugin in place (keeping your sign-in, settings and cache) and does nothing if you're already on the latest version.

## Releases

Pushing a `v*` tag runs `.github/workflows/release.yml`, which builds everything and publishes the engine bundle, plugin, `install.sh` and `SHA256SUMS` as a GitHub release. Every push and PR runs `.github/workflows/ci.yml`.

## License

BSD-2-Clause, see [LICENSE](LICENSE).

`drm/` is vendored from [Adam-desktop](https://github.com/silentone12725/Adam-desktop) and stays under its MIT license ([drm/LICENSE](drm/LICENSE)). `drm/native/cJSON.*` is MIT (Dave Gamble and cJSON contributors). `drm/libhybris-core.so` and `drm/hybris-linker/q.so` are prebuilt libhybris binaries (Apache-2.0). Apple's FairPlay libraries are not in this repository; `scripts/fetch-fairplay-libs.sh` downloads them on the user's machine.
