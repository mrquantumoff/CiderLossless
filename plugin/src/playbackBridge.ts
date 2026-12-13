import { useCiderAudio } from "@ciderapp/pluginkit";
import { decidePlaybackRoute, doesTrackHaveAtmos } from "./atmosDetector";
import { EngineClient } from "./engineClient";
import {
  formatBitrate,
  formatSampleRate,
  losslessState,
  PluginSettings,
} from "./state";

function getAppleMusicStore(): any {
  return (globalThis as any)?.__PLUGINSYS__?.Stores?.appleMusicStore ?? null;
}

function extractCatalogId(item: any): string | null {
  if (!item) return null;
  const playParams = item?.attributes?.playParams ?? item?.playParams;
  const candidate = playParams?.catalogId ?? playParams?.id ?? item?.id;
  if (!candidate) return null;
  const str = String(candidate).trim();
  // Strip any library prefix if catalogId was unavailable; catalog IDs are numeric
  return str.length > 0 ? str : null;
}

export class PlaybackBridge {
  private engine: EngineClient;
  private getSettings: () => PluginSettings;
  private onUiUpdate: () => void;

  private pollTimer: number | null = null;
  private boundAudioEl: HTMLAudioElement | null = null;
  private currentTrackId: string | null = null;
  private ciderMutedByUs = false;
  private savedGainValue: number | null = null;
  private activeRoute: "lossless" | "cider" = "cider";
  private lastSeekSyncAt = 0;

  private onPlayBound = () => this.handleCiderPlay();
  private onPauseBound = () => this.handleCiderPause();
  private onSeekedBound = () => this.handleCiderSeeked();
  private onVolumeBound = () => this.handleCiderVolume();
  private onEndedBound = () => this.handleCiderEnded();

  constructor(
    engine: EngineClient,
    getSettings: () => PluginSettings,
    onUiUpdate: () => void
  ) {
    this.engine = engine;
    this.getSettings = getSettings;
    this.onUiUpdate = onUiUpdate;
  }

  start() {
    this.attachAudioElementIfNeeded();
    this.pollTimer = window.setInterval(() => {
      this.tick();
    }, 500);
  }

  stop() {
    if (this.pollTimer !== null) {
      clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
    this.detachAudioElement();
    this.restoreCiderAudio();
    this.engine.stop().catch(() => {});
  }

  /** Re-evaluates routing for the current track (e.g. when user changes Atmos/Hi-Res settings). */
  async reevaluateCurrentTrack() {
    const store = getAppleMusicStore();
    if (!store?.nowPlayingItem) return;
    this.currentTrackId = null;
    await this.handleTrackChange(store.nowPlayingItem, store);
  }

  refreshQualityDisplay() {
    const store = getAppleMusicStore();
    const item = store?.nowPlayingItem;
    const snap = losslessState.playback;

    if (this.activeRoute === "lossless" && snap.format) {
      const fmt = snap.format;
      const srStr = formatSampleRate(fmt.sample_rate);
      const brStr = formatBitrate(fmt.bitrate_kbps);
      const parts = [
        fmt.codec,
        fmt.bit_depth ? `${fmt.bit_depth}-bit` : "",
        srStr,
        brStr,
      ].filter(Boolean);

      losslessState.quality = {
        source: "lossless",
        badgeLabel: fmt.is_hi_res ? "HI-RES LOSSLESS" : "LOSSLESS",
        detailLine: parts.join(" · "),
        codec: fmt.codec,
        tier: fmt.tier,
        sampleRateHz: fmt.sample_rate || null,
        bitDepth: fmt.bit_depth || null,
        bitrateKbps: fmt.bitrate_kbps || null,
        channels: fmt.channels || 2,
        isHiRes: fmt.is_hi_res,
        isAtmos: false,
        isAppleDigitalMaster: fmt.is_apple_digital_master,
        cached: fmt.cached,
      };
    } else if (item) {
      const isAtmos = losslessState.routing.atmosEnabled && doesTrackHaveAtmos(item);
      if (isAtmos) {
        losslessState.quality = {
          source: "cider-atmos",
          badgeLabel: "DOLBY ATMOS",
          detailLine: "EC-3 · 768 kbps · Cider",
          codec: "EC-3",
          tier: "Dolby Atmos",
          sampleRateHz: 48000,
          bitDepth: null,
          bitrateKbps: 768,
          channels: 8,
          isHiRes: false,
          isAtmos: true,
          isAppleDigitalMaster: Boolean(item?.attributes?.isAppleDigitalMaster),
          cached: false,
        };
      } else {
        losslessState.quality = {
          source: "cider-aac",
          badgeLabel: "AAC",
          detailLine: "AAC · 256 kbps · Cider",
          codec: "AAC",
          tier: "High Quality",
          sampleRateHz: 44100,
          bitDepth: null,
          bitrateKbps: 256,
          channels: 2,
          isHiRes: false,
          isAtmos: false,
          isAppleDigitalMaster: Boolean(item?.attributes?.isAppleDigitalMaster),
          cached: false,
        };
      }
    } else {
      losslessState.quality = {
        source: "idle",
        badgeLabel: "LOSSLESS",
        detailLine: losslessState.connected
          ? losslessState.drm.fairplay_ready
            ? "Engine ready"
            : "Sign in to FairPlay"
          : "Engine offline",
        codec: "",
        tier: "",
        sampleRateHz: null,
        bitDepth: null,
        bitrateKbps: null,
        channels: null,
        isHiRes: false,
        isAtmos: false,
        isAppleDigitalMaster: false,
        cached: false,
      };
    }

    this.onUiUpdate();
  }

  private tick() {
    this.attachAudioElementIfNeeded();
    const store = getAppleMusicStore();
    if (!store) return;

    const item = store.nowPlayingItem;
    const trackId = extractCatalogId(item);

    if (trackId && trackId !== this.currentTrackId) {
      this.handleTrackChange(item, store).catch((e) => {
        console.error("[CiderLossless] track change error:", e);
      });
    } else if (!trackId && this.currentTrackId !== null) {
      this.currentTrackId = null;
      this.activeRoute = "cider";
      this.restoreCiderAudio();
      this.engine.stop().catch(() => {});
      this.refreshQualityDisplay();
    } else if (this.activeRoute === "lossless" && this.boundAudioEl) {
      // Periodic drift correction between Cider's silent scrubber and VLC
      const ciderMs = this.boundAudioEl.currentTime * 1000;
      const engineMs = losslessState.playback.position_ms;
      const now = Date.now();
      if (
        !this.boundAudioEl.paused &&
        losslessState.playback.state === "playing" &&
        Math.abs(ciderMs - engineMs) > 2000 &&
        now - this.lastSeekSyncAt > 4000
      ) {
        this.lastSeekSyncAt = now;
        this.engine.seek(ciderMs).catch(() => {});
      }
    }

    this.refreshQualityDisplay();
  }

  private async handleTrackChange(item: any, store: any) {
    const trackId = extractCatalogId(item);
    if (!trackId) return;
    this.currentTrackId = trackId;
    losslessState.lastBridgeError = null;

    const settings = this.getSettings();
    const engineReady = losslessState.connected && losslessState.drm.fairplay_ready;
    const decision = decidePlaybackRoute(item, settings.atmosMode, engineReady);
    losslessState.routing = decision;

    if (decision.route === "cider") {
      this.activeRoute = "cider";
      this.restoreCiderAudio();
      await this.engine.stop().catch(() => {});
      this.refreshQualityDisplay();
      return;
    }

    // Route to Lossless engine
    this.activeRoute = "lossless";
    this.muteCiderAudio();

    const audioEl = store?.audioElement as HTMLAudioElement | undefined;
    const startMs = audioEl && audioEl.currentTime > 1 ? Math.round(audioEl.currentTime * 1000) : 0;
    const vol = audioEl ? Math.round(audioEl.volume * 100) : 100;

    try {
      await this.engine.setVolume(vol);
      await this.engine.playTrack({
        track_id: trackId,
        storefront: settings.storefront || "us",
        hi_res: settings.hiRes,
        start_ms: startMs,
      });
      if (audioEl?.paused) {
        await this.engine.pause();
      }
    } catch (err: any) {
      // Automatic fallback to Cider so playback never stops silently
      console.warn("[CiderLossless] Falling back to Cider playback:", err);
      losslessState.lastBridgeError = err?.message ?? String(err);
      this.activeRoute = "cider";
      this.restoreCiderAudio();
    }

    this.refreshQualityDisplay();
  }

  private attachAudioElementIfNeeded() {
    const store = getAppleMusicStore();
    const el = store?.audioElement as HTMLAudioElement | undefined;
    if (!el || el === this.boundAudioEl) return;

    this.detachAudioElement();
    this.boundAudioEl = el;
    el.addEventListener("play", this.onPlayBound);
    el.addEventListener("pause", this.onPauseBound);
    el.addEventListener("seeked", this.onSeekedBound);
    el.addEventListener("volumechange", this.onVolumeBound);
    el.addEventListener("ended", this.onEndedBound);
  }

  private detachAudioElement() {
    if (!this.boundAudioEl) return;
    this.boundAudioEl.removeEventListener("play", this.onPlayBound);
    this.boundAudioEl.removeEventListener("pause", this.onPauseBound);
    this.boundAudioEl.removeEventListener("seeked", this.onSeekedBound);
    this.boundAudioEl.removeEventListener("volumechange", this.onVolumeBound);
    this.boundAudioEl.removeEventListener("ended", this.onEndedBound);
    this.boundAudioEl = null;
  }

  private muteCiderAudio() {
    const store = getAppleMusicStore();
    const el = store?.audioElement as HTMLAudioElement | undefined;
    if (el) {
      el.muted = true;
    }
    try {
      const audio = useCiderAudio();
      const gain = audio?.audioNodes?.gainNode;
      if (gain && !this.ciderMutedByUs) {
        this.savedGainValue = gain.gain.value;
        gain.gain.value = 0;
      }
    } catch {
      // CiderAudio may not be initialized
    }
    this.ciderMutedByUs = true;
  }

  private restoreCiderAudio() {
    if (!this.ciderMutedByUs) return;
    const store = getAppleMusicStore();
    const el = store?.audioElement as HTMLAudioElement | undefined;
    if (el) {
      el.muted = false;
    }
    try {
      const audio = useCiderAudio();
      const gain = audio?.audioNodes?.gainNode;
      if (gain && this.savedGainValue !== null) {
        gain.gain.value = this.savedGainValue;
      }
    } catch {
      // ignore
    }
    this.savedGainValue = null;
    this.ciderMutedByUs = false;
  }

  private handleCiderPlay() {
    if (this.activeRoute !== "lossless") return;
    this.muteCiderAudio();
    this.engine.resume().catch(() => {});
  }

  private handleCiderPause() {
    if (this.activeRoute !== "lossless") return;
    this.engine.pause().catch(() => {});
  }

  private handleCiderSeeked() {
    if (this.activeRoute !== "lossless" || !this.boundAudioEl) return;
    this.lastSeekSyncAt = Date.now();
    this.engine.seek(this.boundAudioEl.currentTime * 1000).catch(() => {});
  }

  private handleCiderVolume() {
    if (this.activeRoute !== "lossless" || !this.boundAudioEl) return;
    // Keep Cider muted while mirroring slider volume to the Lossless engine
    if (!this.boundAudioEl.muted) {
      this.boundAudioEl.muted = true;
    }
    const vol = Math.round(this.boundAudioEl.volume * 100);
    this.engine.setVolume(vol).catch(() => {});
  }

  private handleCiderEnded() {
    if (this.activeRoute !== "lossless") return;
    this.engine.stop().catch(() => {});
  }
}
