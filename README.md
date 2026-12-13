# CiderLossless

A custom Rust clone of [Adam-desktop](https://github.com/silentone12725/Adam-desktop)'s FairPlay/ALAC lossless playback engine paired with a **Cider PluginKit v4** plugin.

## How it works

1. **`drm/` (`libdrm_client.so`)** — The C/C++ `libhybris` + Android FairPlay bridge (from Adam-desktop, MIT) that loads Apple's Android FairPlay libraries in-process without needing an emulator.
2. **`engine/` (`cider-lossless-engine`)** — A Rust daemon that:
   - Fetches Apple Music song metadata and `enhancedHls` ALAC playlists (`src/apple/`).
   - Selects Lossless (up to 24-bit / 48 kHz) or Hi-Res Lossless (up to 24-bit / 192 kHz) ALAC variants.
   - Parses and decrypts FairPlay CBCS-encrypted fMP4 ALAC streams in pure Rust (`src/alac/`) via `libdrm_client.so` FFI (`src/drm/`).
   - Streams decrypted fragments progressively to a local disk cache (`src/cache.rs`) and plays them natively through `libVLC` (`src/vlc.rs`).
   - Exposes a local HTTP + SSE API on `http://127.0.0.1:10769` (`src/server.rs`) with live codec, bit depth, sample rate, and measured bitrate (kbps).
3. **`plugin/` (`cider-lossless-plugin`)** — A Cider PluginKit v4 plugin that:
   - **Automatic Dolby Atmos routing**: If Cider has Atmos/Spatial Audio enabled (and the track has Dolby Atmos in Auto mode, or for all tracks in Always-Cider mode), plays the track natively from Cider; otherwise mutes Cider's AAC audio and routes playback to the Rust Lossless engine while keeping Cider's scrubber, queue, lyrics, and volume slider in sync.
   - **Live UI quality badge & popover**: Updates Cider's player UI with real-time `LOSSLESS` / `HI-RES LOSSLESS` / `DOLBY ATMOS` / `AAC` badge, codec, bit depth, sample rate, and live bitrate (kbps).
   - **Built-in Settings & FairPlay Sign-In**: Configure engine URL, storefront, Hi-Res toggle, Atmos routing mode, and Apple ID FairPlay sign-in (with 2FA support) directly inside Cider Settings.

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
./engine/target/release/cider-lossless-engine --port 10769 --storefront us --hi-res
```

### 4. Load the plugin in Cider
Copy or symlink `plugin/dist` (`plugin.js` and `plugin.yml`) into your Cider plugins directory (e.g. `~/.config/sh.cider.genten/plugins/dev.ciderlossless.plugin/`), restart Cider, open **Settings → Plugins → Cider Lossless**, and sign in with your Apple ID to enable FairPlay ALAC decryption.

## API Endpoints (Engine)
- `GET /api/v1/health` — Engine version, DRM status, and current playback snapshot
- `GET /api/v1/events` — Server-Sent Events (SSE) stream of live DRM + playback/bitrate state
- `POST /api/v1/drm/login` — `{ "username": "...", "password": "..." }`
- `POST /api/v1/drm/challenge` — `{ "answer": "123456" }` (2FA verification code)
- `POST /api/v1/drm/logout` — Clear FairPlay session
- `GET /api/v1/track/{id}/info` — Catalog metadata & lossless/hi-res/atmos capability flags
- `POST /api/v1/playback/play` — `{ "track_id": "...", "storefront": "us", "hi_res": true, "start_ms": 0 }`
- `POST /api/v1/playback/{pause,resume,stop,seek,volume,mute}`
- `GET /api/v1/playback/status`

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/mrquantumoff/CiderLossless/main/install.sh | bash
```

While the repository is private, authenticate both requests with a GitHub token:

```sh
curl -fsSL -H "Authorization: Bearer $(gh auth token)" \
  https://raw.githubusercontent.com/mrquantumoff/CiderLossless/main/install.sh \
  | GITHUB_TOKEN="$(gh auth token)" bash
```

The installer downloads the latest release, verifies checksums, installs the engine to `~/.local/share/cider-lossless`, fetches Apple's FairPlay libraries, installs the plugin into Cider (native and Flatpak), and starts a `cider-lossless-engine` systemd user service. Pass options after `bash -s --`: `--install-deps`, `--version vX.Y.Z`, `--skip-fairplay`, `--no-service`, `--no-plugin`, `--uninstall`.

## Releases

Pushing a `v*` tag runs `.github/workflows/release.yml`, which builds everything and publishes the engine bundle, plugin, `install.sh` and `SHA256SUMS` as a GitHub release. Every push and PR runs `.github/workflows/ci.yml`.

## License

BSD-2-Clause, see [LICENSE](LICENSE).

`drm/` is vendored from [Adam-desktop](https://github.com/silentone12725/Adam-desktop) and stays under its MIT license ([drm/LICENSE](drm/LICENSE)). `drm/native/cJSON.*` is MIT (Dave Gamble and cJSON contributors). `drm/libhybris-core.so` and `drm/hybris-linker/q.so` are prebuilt libhybris binaries (Apache-2.0). Apple's FairPlay libraries are not in this repository; `scripts/fetch-fairplay-libs.sh` downloads them on the user's machine.
