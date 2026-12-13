import { useCiderAudio } from "@ciderapp/pluginkit";
import { decidePlaybackRoute } from "./atmosDetector";
import {
  appleMusicStore,
  ciderAudioElement,
  ciderNormalization,
  ciderOutputGain,
  isCiderAtmosEnabled,
  ciderPositionMs,
  ciderStorefront,
  ciderStreamFlavor,
  ciderVolume,
  isCiderPlaying,
  seekCider,
} from "./cider";
import { EngineClient } from "./engineClient";
import {
  DisplayQuality,
  emptyQuality,
  formatBitrate,
  formatSampleRate,
  losslessState,
  PluginSettings,
} from "./state";

const TICK_MS = 250;
/** Cider's clock may lead or trail the engine by this much before it is pulled back. */
const MAX_DRIFT_MS = 35;
const RESYNC_COOLDOWN_MS = 2000;
/** Bounds for the learned seek lead (Cider lands slightly behind where it is told to seek). */
const MAX_SEEK_LEAD_MS = 400;
/** Cider events caused by our own clock corrections are ignored for this long. */
const SELF_SEEK_GRACE_MS = 900;

/**
 * Where the engine should start. Cider keeps playing (muted) while the engine fetches and
 * decrypts, so near the start of a track its position is just that loading time: start the
 * engine at 0 to keep the intro, and the clock sync pulls Cider back. Further in, the user
 * resumed or seeked mid-song, so follow Cider.
 */
const INTRO_GRACE_MS = 5000;
function startPositionMs(): number {
  const pos = ciderPositionMs();
  return pos < INTRO_GRACE_MS ? 0 : Math.round(pos);
}

function catalogId(item: any): string | null {
  const params = item?.attributes?.playParams;
  const id = String(params?.catalogId ?? params?.id ?? "");
  // Library-only uploads ("i.…") have no catalog stream for the engine to fetch.
  return id && !id.startsWith("i.") ? id : null;
}

/**
 * Keeps Cider and the engine in lockstep. Cider stays the source of truth for the queue,
 * transport, volume and loudness settings; the engine is the source of truth for the audio
 * clock, so Cider's (muted) clock is nudged onto it to keep lyrics and the scrubber in sync.
 */
export class PlaybackBridge {
  private timer: number | null = null;
  private boundEl: HTMLAudioElement | null = null;
  private trackKey: string | null = null;
  private routeLossless = false;
  private mutedByUs = false;
  private savedGain: number | null = null;
  private sentVolume = -1;
  private sentNormalization = "";
  private lastRawGain: number | null = null;
  private acceptedGain: number | null = null;
  private selfSeekUntil = 0;
  private lastResyncAt = 0;
  /** Learned from each correction's residual so the next seek lands on the engine clock. */
  private seekLeadMs = 0;
  private pendingResidualCheck = false;
  private engineWasReady = false;

  private readonly onPlay = () => this.ciderTransport("play");
  private readonly onPause = () => this.ciderTransport("pause");
  private readonly onSeeked = () => this.ciderSeeked();

  constructor(
    private readonly engine: EngineClient,
    private readonly getSettings: () => PluginSettings,
    private readonly onQualityChange: () => void
  ) {}

  start() {
    this.timer = window.setInterval(() => this.tick(), TICK_MS);
    this.tick();
  }

  stop() {
    if (this.timer !== null) clearInterval(this.timer);
    this.timer = null;
    this.bindAudioElement(null);
    this.unmuteCider();
    this.engine.stop().catch(() => {});
  }

  /** Re-routes the current track, e.g. after sign-in or a routing setting change. */
  reevaluate() {
    this.trackKey = null;
    this.tick();
  }

  private tick() {
    this.bindAudioElement(ciderAudioElement());
    const item = appleMusicStore()?.nowPlayingItem;
    const id = catalogId(item);

    const engineReady = losslessState.connected && losslessState.drm.fairplay_ready;
    // Traits can arrive after the item itself (e.g. a restored queue), so they are part of the key.
    const traits = (item?.attributes?.audioTraits ?? []).join(",");
    const key = id ? `${id}|${traits}|${this.getSettings().atmosMode}|${isCiderAtmosEnabled()}|${engineReady}` : null;
    if (key !== this.trackKey) {
      this.trackKey = key;
      this.routeTrack(item, id).catch((e) => console.error("[CiderLossless] routing failed", e));
    } else if (this.routeLossless) {
      this.syncAudioLevel();
      this.syncClock();
    }
    if (engineReady && !this.engineWasReady) losslessState.lastBridgeError = null;
    this.engineWasReady = engineReady;
    this.updateQuality();
  }

  private async routeTrack(item: any, id: string | null) {
    if (!id) {
      this.useCider();
      return;
    }
    const decision = decidePlaybackRoute(item, this.getSettings().atmosMode);
    losslessState.routing = decision;
    if (decision.route === "cider") {
      this.useCider();
      return;
    }

    this.routeLossless = true;
    this.muteCider();
    this.sentVolume = -1;
    this.sentNormalization = "";
    try {
      await this.syncAudioLevel();
      await this.engine.playTrack({
        track_id: id,
        storefront: ciderStorefront() ?? undefined,
        start_ms: startPositionMs(),
      });
      if (!isCiderPlaying()) await this.engine.pause();
      losslessState.lastBridgeError = null;
    } catch (err: any) {
      // Fall back to Cider so music never stops silently.
      console.warn("[CiderLossless] falling back to Cider:", err);
      losslessState.lastBridgeError = err?.message ?? String(err);
      losslessState.routing = { route: "cider", reason: `Engine error: ${losslessState.lastBridgeError}` };
      this.useCider();
    }
  }

  private useCider() {
    const wasLossless = this.routeLossless;
    this.routeLossless = false;
    this.unmuteCider();
    if (wasLossless) this.engine.stop().catch(() => {});
  }

  /**
   * Cider's output gain, ignoring its transients: the gain node sits at 0 while a track loads
   * and ramps during fades, which must not silence the engine. A reading is accepted once it
   * holds for two ticks; until then the last accepted value is kept.
   */
  private stableOutputGain(userVolume: number): number | null {
    const raw = ciderOutputGain();
    if (raw === null) return null;
    const settled = this.lastRawGain !== null && Math.abs(raw - this.lastRawGain) < 1e-4;
    this.lastRawGain = raw;
    const silent = raw < 1e-3 && userVolume >= 1e-3;
    if (settled && !silent) this.acceptedGain = raw;
    return this.acceptedGain;
  }

  /** Mirrors Cider's effective volume and Sound Check settings (incl. its target LUFS). */
  private async syncAudioLevel() {
    // Prefer Cider's own output gain (volume × its normalization gain) so both paths are
    // equally loud; the engine's Sound Check estimate is only a fallback.
    const norm = ciderNormalization();
    const userVolume = ciderVolume();
    const output = this.stableOutputGain(userVolume);
    losslessState.ciderLoudness =
      output !== null && userVolume > 0
        ? { enabled: norm.enabled, targetLufs: norm.targetLufs, gainDb: 20 * Math.log10(Math.max(output, 1e-6) / userVolume) }
        : null;
    const volume = output ?? userVolume;
    if (output !== null) norm.enabled = false;
    if (Math.abs(volume - this.sentVolume) > 0.0005) {
      this.sentVolume = volume;
      await this.engine.setVolume(volume).catch(() => {});
    }
    const normKey = `${norm.enabled}|${norm.targetLufs}`;
    if (normKey !== this.sentNormalization) {
      this.sentNormalization = normKey;
      await this.engine.setNormalization(norm.enabled, norm.targetLufs).catch(() => {});
    }
  }

  private engineClockMs(): number | null {
    const pb = losslessState.playback;
    if (!pb || pb.state !== "playing" || !pb.sampled_at_ms) return null;
    return pb.position_ms + Math.max(0, Date.now() - pb.sampled_at_ms);
  }

  private syncClock() {
    const now = Date.now();
    const engineMs = this.engineClockMs();
    if (engineMs === null || !isCiderPlaying() || appleMusicStore()?.isSeeking) return;
    if (now - this.lastResyncAt < RESYNC_COOLDOWN_MS) return;
    const drift = ciderPositionMs() - engineMs;
    if (this.pendingResidualCheck) {
      // Whatever is left after the previous correction is seek latency; lead by it next time.
      this.pendingResidualCheck = false;
      this.seekLeadMs = Math.max(0, Math.min(MAX_SEEK_LEAD_MS, this.seekLeadMs - drift * 0.7));
    }
    if (Math.abs(drift) <= MAX_DRIFT_MS) return;
    this.lastResyncAt = now;
    this.selfSeekUntil = now + SELF_SEEK_GRACE_MS;
    this.pendingResidualCheck = true;
    seekCider(engineMs + this.seekLeadMs);
  }

  private ciderTransport(kind: "play" | "pause") {
    if (!this.routeLossless || Date.now() < this.selfSeekUntil) return;
    if (kind === "play") {
      this.muteCider();
      this.engine.resume().catch(() => {});
    } else {
      this.engine.pause().catch(() => {});
    }
  }

  private ciderSeeked() {
    if (!this.routeLossless || Date.now() < this.selfSeekUntil) return;
    this.lastResyncAt = Date.now();
    this.engine.seek(ciderPositionMs()).catch(() => {});
  }

  private bindAudioElement(el: HTMLAudioElement | null) {
    if (el === this.boundEl) return;
    if (this.boundEl) {
      this.boundEl.removeEventListener("play", this.onPlay);
      this.boundEl.removeEventListener("pause", this.onPause);
      this.boundEl.removeEventListener("seeked", this.onSeeked);
    }
    this.boundEl = el;
    if (el) {
      el.addEventListener("play", this.onPlay);
      el.addEventListener("pause", this.onPause);
      el.addEventListener("seeked", this.onSeeked);
      if (this.mutedByUs) el.muted = true;
    }
  }

  private muteCider() {
    const el = ciderAudioElement();
    if (el) el.muted = true;
    if (!this.mutedByUs) {
      try {
        const gain = useCiderAudio()?.audioNodes?.gainNode;
        if (gain) {
          this.savedGain = gain.gain.value;
          gain.gain.value = 0;
        }
      } catch {
        // CiderAudio not initialised yet
      }
    }
    this.mutedByUs = true;
  }

  private unmuteCider() {
    if (!this.mutedByUs) return;
    const el = ciderAudioElement();
    if (el) el.muted = false;
    try {
      const gain = useCiderAudio()?.audioNodes?.gainNode;
      if (gain && this.savedGain !== null) gain.gain.value = this.savedGain;
    } catch {
      // ignore
    }
    this.savedGain = null;
    this.mutedByUs = false;
  }

  private updateQuality() {
    const next = this.computeQuality();
    const prev = losslessState.quality;
    if (next.kind === prev.kind && next.detail === prev.detail && next.label === prev.label) return;
    losslessState.quality = next;
    this.onQualityChange();
  }

  private computeQuality(): DisplayQuality {
    const fmt = losslessState.playback?.format;
    if (this.routeLossless && fmt) {
      const detail = [
        fmt.codec,
        fmt.bit_depth ? `${fmt.bit_depth}-bit` : "",
        formatSampleRate(fmt.sample_rate),
        formatBitrate(fmt.bitrate_kbps),
      ]
        .filter(Boolean)
        .join(" · ");
      return {
        kind: fmt.is_hi_res ? "hi-res" : "lossless",
        label: fmt.is_hi_res ? "Hi-Res Lossless" : "Lossless",
        detail,
        source: "engine",
        codec: fmt.codec,
        sampleRateHz: fmt.sample_rate || null,
        bitDepth: fmt.bit_depth || null,
        bitrateKbps: fmt.bitrate_kbps || null,
        channels: fmt.channels || 2,
        isAppleDigitalMaster: fmt.is_apple_digital_master,
        cached: fmt.cached,
      };
    }

    const stream = ciderStreamFlavor();
    if (!stream || !appleMusicStore()?.nowPlayingItem) return { ...emptyQuality };
    const { flavor, bitrate } = stream;
    if (flavor.startsWith("bin_") || flavor.includes("atmos")) {
      const binaural = flavor.startsWith("bin_");
      return {
        ...emptyQuality,
        kind: "atmos",
        label: "Dolby Atmos",
        detail: binaural ? `Spatial Audio · binaural${bitrate ? ` · ${bitrate} kbps` : ""}` : `Dolby Atmos · E-AC-3 JOC${bitrate ? ` · ${bitrate} kbps` : ""}`,
        codec: binaural ? "AAC (binaural)" : "E-AC-3 JOC",
        bitrateKbps: bitrate || null,
      };
    }
    if (flavor.includes("lossless")) {
      return { ...emptyQuality, kind: "lossless", label: "Lossless", detail: `ALAC · ${formatBitrate(bitrate)}`, codec: "ALAC", bitrateKbps: bitrate || null };
    }
    if (!bitrate) return { ...emptyQuality };
    return {
      ...emptyQuality,
      kind: "aac",
      label: bitrate >= 256 ? "High Quality" : "Low Quality",
      detail: `AAC · ${formatBitrate(bitrate)}`,
      codec: "AAC",
      bitrateKbps: bitrate,
      channels: 2,
    };
  }
}
