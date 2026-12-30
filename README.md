# CiderLossless

Lossless and Hi-Res Lossless Apple Music playback and downloads for [Cider](https://cider.sh) on Linux.

CiderLossless pairs a Cider plugin with a small local engine. The engine decrypts Apple Music's ALAC streams with Apple's own Android FairPlay libraries and plays them through libVLC, so you hear the real lossless files instead of Cider's AAC.

## Features

- **Lossless playback in Cider.** Songs play as ALAC up to 24-bit/192 kHz while Cider's queue, controls, scrubber, lyrics, volume and Sound Check keep working. Dolby Atmos tracks can stay in Cider.
- **Gapless playback.** The next song is prepared while the current one plays and joined to it sample for sample, so live albums and mixes play without a break. This works with direct output when both songs have the same sample rate; a change of sample rate reopens the output, which takes about a tenth of a second. Through Cider Audio, Cider decides when songs change, and a short gap can remain.
- **Listening Mode, Cider Audio, Automix & Crossfade.** When Cider's Listening Mode (Gaming / Unwind), Automix, Crossfade, Equalizer, or Sing (Cider 4.1) are enabled, CiderLossless automatically feeds decoded lossless PCM directly into Cider's Web Audio pipeline (with dual-deck preloading for Automix and Crossfade). Cider Audio Lab alone doesn't trigger this; pick *Cider Audio* as the pipeline to use it with lossless. Turn them off (or pick *Direct engine* in Settings → Audio pipeline) to return to native Hi-Res / bit-perfect libVLC output.
- **Quality badge.** Cider's badge row shows Lossless, Hi-Res or Atmos with bit depth and sample rate (e.g. `24/96`). Click the badge, or *Lossless* in Cider's volume menu, for codec, bitrate, output, the audio pipeline and downloads. Cider 4.0 shows the details in a dialog instead.
- **Downloads.** Save songs, albums, playlists or your whole library as tagged FLAC or WAV with cover art and synced lyrics.
  - Download buttons sit on album and playlist headers and on every song row; albums also get a Lossless or Hi-Res chip.
  - *Downloads → Clean Up* lists the downloads that are in none of your playlists and not in your library, and deletes them once you agree. *Clean Automatically* does it once a day. It keeps songs saved to a folder of their own, files it may not have downloaded itself, songs that are playing, and everything when Apple Music doesn't list your whole library.
  - Right-click a song, album or playlist, in your library or not, and choose *Plugins → Download Lossless*. *Download Lossless to Folder…* asks where to save it, with its lyrics, and leaves the download folder in the settings alone.
  - Progress rings and a downloads card show what is running, several tracks download at once, and failed downloads say why.
  - Songs you already have are never downloaded twice; one you want in another folder is copied there. The queue survives restarts, and Cider plays your downloaded files instead of streaming them.
- **Word-by-word lyrics for songs without them.** If [Soloveyko](https://github.com/mrquantumoff/soloveyko) is installed, it can time lyrics that Apple Music only has as plain text or line by line. It can also mark which of two rappers performs each line. See [Sync lyrics with Soloveyko](#sync-lyrics-with-soloveyko).
- **Settings inside Cider.** Apple ID sign-in, Hi-Res, Atmos routing, download folder, format, FLAC level, parallel downloads, lyrics and cache size.

## Requirements

- Linux (x86_64) with Cider 4.0 or 4.1, or Windows 10 1709+ / 11 (x64, preview)
- An Apple Music subscription
- VLC (libvlc), alsa-lib, libcurl and OpenSSL 3
- FFmpeg (recommended): encodes FLAC downloads, and is required for Hi-Res tracks above 96 kHz

Downloading music from Apple Music may break its Terms of Service. The plugin warns you before your first download.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/mrquantumoff/CiderLossless/main/install.sh | bash
```

The installer downloads the latest release, verifies its checksums, installs the engine to `~/.local/share/cider-lossless`, fetches Apple's FairPlay libraries, installs the plugin into Cider (native and Flatpak), and starts the `cider-lossless-engine` systemd user service.

Then restart Cider, open **Cider Lossless…** from the main menu, and sign in with your Apple ID. On Cider 4.1, first turn the plugin on in *Settings → Plugins*.

Run the same command again to update. Your sign-in, settings, downloads and cache are kept.

Options go after `bash -s --`:

| Option | Effect |
| --- | --- |
| `--install-deps` | Install libvlc, alsa-lib, libcurl and OpenSSL with your package manager (sudo) |
| `--version vX.Y.Z` | Install a specific release |
| `--skip-fairplay` | Don't download the FairPlay libraries |
| `--no-service` | Don't install the systemd user service |
| `--no-plugin` | Install the engine only |
| `--force` | Reinstall even if already up to date |
| `--uninstall` | Remove CiderLossless |

### Bit-perfect output on Linux

Direct playback goes through PipeWire or PulseAudio by default. PipeWire resamples everything to 48 kHz unless you allow other rates, and the quality badge then says *Resampled from 44.1 to 48 kHz*. There are two ways to avoid that:

- **ALSA exclusive** (under *Output* in the volume menu of Cider 4.1, or *Settings → Playback → Output*) opens the sound card directly and plays each track at its own sample rate. PipeWire hands the card over while music plays or is paused, and takes it back when playback stops. Other apps are silent on that card meanwhile. The system volume may not apply, so set the level in Cider before you switch. If the card can't be opened or doesn't support a track's sample rate, that track plays through the system output and the volume menu says why.
- **Let PipeWire switch rates.** This keeps other apps audible. Create `~/.config/pipewire/pipewire.conf.d/rates.conf` with the rates your DAC supports, then run `systemctl --user restart pipewire`:

  ```
  context.properties = {
      default.clock.allowed-rates = [ 44100 48000 88200 96000 176400 192000 ]
  }
  ```

  PipeWire only switches rates while no other app is playing.

### Windows (preview)

Download `CiderLossless-<version>-windows-x64-setup.exe` from the latest release and run it. No admin rights are needed. Windows SmartScreen may warn about an unrecognised app; choose **More info → Run anyway**.

The installer puts the engine in `%LOCALAPPDATA%\Programs\CiderLossless`, starts it now and at every logon, and copies the plugin into Cider's plugins folder. Restart Cider, open **Cider Lossless…** from the main menu, download the FairPlay libraries and sign in.

The engine log is at `%APPDATA%\cider-lossless\engine.log` (Start menu → *Cider Lossless engine log*). Uninstall from *Settings → Apps*; your sign-in and settings in `%APPDATA%\cider-lossless` are kept. For FLAC downloads, *Settings → Download FFmpeg* in the plugin fetches a pinned FFmpeg build (about 120 MB); downloads are otherwise untested on Windows.

**Output device and bit-perfect output on Windows.** *Settings → Playback → Output* picks where direct playback goes:

- **Follow Cider** (default) plays on the device picked in Cider's volume menu. When Cider's own output is set to WASAPI exclusive, it asks for WASAPI exclusive on that device too.
- **WASAPI exclusive** takes the chosen device and plays each track at its own sample rate and bit depth.
- **ASIO** plays through the chosen ASIO driver at each track's sample rate.
- **Shared** goes through the Windows mixer on the chosen device.

The quality badge shows Bit-perfect while Cider's volume is at 100% and Sound Check is off. If the device can't play a track's sample rate, that track falls back to shared output and the volume menu says why. If another app already holds the device in exclusive mode (for example Cider's own WASAPI exclusive output), lossless plays through Cider's audio pipeline instead.

`scripts/build-windows.sh` cross-builds the installer on Linux.

## Sync lyrics with Soloveyko

Some songs only have plain-text lyrics, or lyrics that are timed line by line. [Soloveyko](https://github.com/mrquantumoff/soloveyko) listens to the song on your computer and times each word. Install it, open it once and download the models it recommends. Then:

- **For the song that is playing**, choose *Sync lyrics* on the volume menu's Lossless page (Cider 4.0: in the quality badge's dialog). The word-by-word lyrics replace the others in Cider when they are ready.
- **In Cider's lyrics editor**, choose *Sync with Soloveyko* next to *Open a TTML file*. It times the words in the editor, or the song's Apple Music lyrics if the editor is empty, and opens the result there. Nothing is saved or submitted until you do it.
- **For your downloads**, choose *Settings → Word-by-word lyrics → Sync*. Every downloaded song that only has a `.txt` lyrics file gets an `.lrc` file. The `.txt` files and the lyrics inside the audio files stay as they are.

*Settings → Word-by-word lyrics* also has the models: the one that times the words, others to ask for a second opinion (Soloveyko 0.9 or newer), and the one that separates the vocals, which you can turn off. Automatic uses the best models you have downloaded for your computer. Download more in Soloveyko.

### Identify rappers

When two rappers or singers share a song, Soloveyko can tell their voices apart, and Cider then shows one on the left and the other on the right. This needs a version of Soloveyko newer than 0.10, a vocal separator, and ReDimNet-M (20 MB) from its Models panel.

- **For the song that is playing**, choose *Identify rappers* on the volume menu's Lossless page. Lyrics that already have a time for each word keep their times, except those from Musixmatch; others are timed first.
- **For every song by two artists** whose lyrics are being timed, turn on *Settings → Word-by-word lyrics → Identify rappers automatically*.

Use it on songs with two performers. Soloveyko splits the lines of a solo song too, and gets about 1 line in 12 wrong. Whoever is heard first is on the left; names aren't shown. To go back, pick another lyrics source in Cider. `.lrc` files can't say who performs a line, so they stay the same.

### Good to know

If the lyrics have a time for each line, Soloveyko 0.7 or newer uses them to place the words more accurately.

A song takes a few seconds on a recent GPU and longer on a CPU. Cider keeps using word-by-word lyrics from Apple Music or the community when a song has them, unless you had its rappers identified. The results are yours only and are never uploaded or submitted for you. `.lrc` files only have line times, so songs that Apple Music timed line by line keep Apple's times in them.

The engine looks for `soloveyko` or `soloveyko-cli` on its `PATH`, and in the default install folder on Windows. For an AppImage, set `SOLOVEYKO_BIN` to its path in the engine's environment (`systemctl --user edit cider-lossless-engine`).

## Reporting a problem

Open **Cider Lossless…** and choose *Advanced → Diagnostics → Copy*, then paste the report into your issue. It has versions, settings, audio devices and recent log lines. Your Apple ID, home folder name and sign-in tokens are removed.

## Build from source

```sh
git clone https://github.com/mrquantumoff/CiderLossless
cd CiderLossless
make all             # DRM bridge, engine and plugin
make fetch-fairplay  # Apple's Android FairPlay libraries (~68 MB, one time)
make run             # start the engine on http://127.0.0.1:10769
```

Copy `plugin/dist/plugin.js` and `plugin/dist/plugin.yml` into `~/.config/cider/plugins/dev.ciderlossless.plugin/` (Cider 4.1; `~/.config/sh.cider.genten/plugins/` on Cider 4.0) and restart Cider.

`make test` runs the engine and plugin tests. CI also checks formatting (`cargo fmt`) and lints (`cargo clippy`) for Linux and Windows. Pushing a `v*` tag runs all of these, then builds and publishes a GitHub release.

## Files

| Path | Contents |
| --- | --- |
| `~/.config/cider-lossless/settings.json` | Engine settings |
| `~/.config/cider-lossless/downloads-index.json` | Which songs are downloaded, and where |
| `~/.config/cider-lossless/downloads-queue.json` | The download list, restored on restart |
| `~/.config/cider-lossless/lyrics/` | Lyrics synced with Soloveyko, as Apple Music TTML |
| `CiderLossless` in your Music folder | Default download folder (change it in Settings) |

## License

BSD-2-Clause, see [LICENSE](LICENSE).

`drm/` comes from [Adam-desktop](https://github.com/silentone12725/Adam-desktop) and stays under its MIT license ([drm/LICENSE](drm/LICENSE)). `drm/native/cJSON.*` is MIT (Dave Gamble and cJSON contributors). `drm/libhybris-core.so` and `drm/hybris-linker/q.so` are prebuilt libhybris binaries (Apache-2.0). Apple's FairPlay libraries are not in this repository; the installer and `make fetch-fairplay` download them on your machine.
