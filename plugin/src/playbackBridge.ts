import { BusMute } from "./busMute";
import { useCiderAudio } from "@ciderapp/pluginkit";
import { decidePlaybackRoute } from "./atmosDetector";
import {
  appleMusicStore,
  ciderAudioElement,
  ciderAudioFeatures,
  ciderNextTrackCandidate,
  ciderNormalization,
  ciderOutputGain,
  isCiderAtmosEnabled,
  lastRemotePauseTime,
  lastUserSeekTime,
  ciderPlayer,
  ciderPositionMs,
  ciderStorefront,
  ciderStreamFlavor,
  ciderVolume,
  isCiderPlaying,
  seekCider,
} from "./cider";
import { EngineClient } from "./engineClient";
import {
  AudioFormatInfo,
  DisplayQuality,
  emptyQuality,
  formatBitrate,
  formatSampleRate,
  losslessState,
  PluginSettings,
} from "./state";
import { WebAudioBridge } from "./webAudioBridge";

const TICK_MS = 250;
/*
 * Clock sync. The engine is what you hear, so it is the master clock; Cider (muted) drives
 * lyrics and the scrubber and follows it. Small drift is corrected by nudging the muted audio
 * element's playbackRate, which is inaudible and, unlike seeking, doesn't make Cider rebuffer
 * and lose its place. Only large offsets (user seeks, a late start) are fixed with a seek.
 */
/** Drift within this band leaves Cider at normal speed. */
const DEADBAND_MS = 10;
/** Rate change per ms of drift (100 ms ahead → 8% slower), capped at ±MAX_RATE_DELTA. */
const RATE_GAIN = 0.0008;
const MAX_RATE_DELTA = 0.08;
/** Beyond this, seek Cider instead of slewing it. */
const HARD_SEEK_MS = 300;
const SEEK_COOLDOWN_MS = 3000;
/** Cider events caused by our own seeks are ignored for this long. */
const SELF_SEEK_GRACE_MS = 900;
/** After a song change, don't steer Cider until its clock belongs to the new song. */
const NEW_SONG_SYNC_HOLD_MS = 5000;
/** A Cider "seeked" event counts as the user's if a seek action ran this recently. */
const USER_SEEK_WINDOW_MS = 3000;
/** How long the engine may take to reach the position it was started at. */
const PENDING_START_MS = 4000;
/** How far behind the ended engine Cider must be to count as playing the song again. */
const REPLAY_BEHIND_MS = 3000;
/** Skipping through songs shouldn't download the one after each, so wait this long into a song. */
const QUEUE_NEXT_DELAY_MS = 2000;
/** How long Cider must sit paused and ready before an engine that plays on is paused too. */
const MISSED_PAUSE_MS = 1000;
/** How long after the sound card changes hands WirePlumber may still pause Cider for it. */
const CARD_HANDOVER_MS = 2500;
const PAUSE_FADE_MS = 1500;
const NATIVE_RATE = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, "playbackRate")!;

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
  if (!item || typeof item !== "object") return null;
  if (typeof item.type === "string" && item.type.includes("music-video")) return null;
  const params = item?.attributes?.playParams;
  const id = String(params?.catalogId ?? item?.relationships?.catalog?.data?.[0]?.id ?? params?.id ?? item?.id ?? "").trim();
  // Library-only uploads ("i.…") and live radio ("ra.…") have no catalog ALAC stream.
  return id && !id.startsWith("i.") && !id.startsWith("ra.") ? id : null;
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
  private useWebAudio = false;
  private routeGen = 0;
  private mutedByUs = false;
  private readonly bus = new BusMute();
  private sentVolume = -1;
  private sentNormalization = "";
  private lastRawGain: number | null = null;
  private acceptedGain: number | null = null;
  private selfSeekUntil = 0;
  private lastSeekAt = 0;
  private holdSyncUntil = 0;
  /** Where the engine was last told to start, until its clock gets there. */
  private pendingStart: { ms: number; until: number } | null = null;
  private rateShadowEl: HTMLAudioElement | null = null;
  private lastCiderTime = -1;
  private currentId: string | null = null;
  private engineWasReady = false;
  private replaying = false;
  private restartEngine = false;
  /** While the engine takes the sound card for itself or gives it back. */
  private cardHandover = { from: 0, until: 0 };
  private undonePauseAt = 0;
  private trackStartedAt = 0;
  private pausedSince = 0;
  /** `current>next` as last seen in Cider's queue, and as last sent to the engine. */
  private seenNext = "";
  private sentNext = "";
  private readonly webAudio: WebAudioBridge;

  private readonly onPlay = () => this.ciderTransport("play");
  private readonly onPause = () => this.ciderTransport("pause");
  private readonly onSeeked = () => this.ciderSeeked();
  // Cider's player unmutes its element itself (cold-start fade-in, crossfades).
  private readonly onVolumeChange = () => {
    if (this.mutedByUs) this.muteCider();
  };

  constructor(
    private readonly engine: EngineClient,
    private readonly getSettings: () => PluginSettings,
    private readonly onQualityChange: () => void
  ) {
    this.webAudio = new WebAudioBridge(
      engine,
      (item) => decidePlaybackRoute(item, this.getSettings().atmosMode).route === "lossless",
      () => this.updateQuality()
    );
  }

  start() {
    this.timer = window.setInterval(() => this.tick(), TICK_MS);
    this.tick();
  }

  stop() {
    if (this.timer !== null) clearInterval(this.timer);
    this.timer = null;
    this.bindAudioElement(null);
    this.webAudio.dispose();
    this.useWebAudio = false;
    this.unmuteCider();
    this.engine.stop().catch(() => {});
  }

  /**
   * Re-routes the current track, e.g. after sign-in or a routing setting change. With `restart`,
   * a song the engine is already playing starts over from its position, to reopen the output.
   */
  reevaluate(restart = false) {
    this.trackKey = null;
    this.restartEngine ||= restart;
    this.tick();
  }

  private wantCiderAudioPipeline(): boolean {
    const mode = this.getSettings().audioPipeline ?? "auto";
    if (!this.webAudio.canAttach()) return false;
    // Cider's own exclusive renderer holds the device: play through it rather than not at all.
    if (losslessState.playback?.output_busy) losslessState.outputBusy = true;
    if (losslessState.outputBusy) return true;
    if (mode === "direct") return false;
    if (mode === "cider-audio") return true;
    return ciderAudioFeatures().anyActive;
  }

  private tick() {
    this.bindAudioElement(ciderAudioElement());
    this.undoHandoverPause(); // also installs the seek watcher early
    const item = appleMusicStore()?.nowPlayingItem;
    const id = catalogId(item);

    const engineReady = losslessState.connected && losslessState.drm.fairplay_ready;
    // Traits can arrive after the item itself (e.g. a restored queue), so they are part of the key.
    const traits = (item?.attributes?.audioTraits ?? []).join(",");
    const wantWebAudio = this.wantCiderAudioPipeline();
    const key = id
      ? `${id}|${traits}|${this.getSettings().atmosMode}|${isCiderAtmosEnabled()}|${engineReady}|${wantWebAudio}`
      : null;
    if (key !== this.trackKey) {
      this.trackKey = key;
      this.routeTrack(item, id, wantWebAudio).catch((e) => console.error("[CiderLossless] routing failed", e));
    } else if (this.routeLossless) {
      if (this.useWebAudio) {
        this.webAudio.tick();
      } else if (this.ciderIsReplaying()) {
        this.replaying = true;
        this.routeTrack(item, id, wantWebAudio)
          .catch((e) => console.error("[CiderLossless] replay failed", e))
          .finally(() => (this.replaying = false));
      } else {
        this.muteCider();
        this.syncAudioLevel();
        this.syncClock();
        this.followMissedPause();
        this.queueNext();
      }
    }
    if (engineReady && !this.engineWasReady) losslessState.lastBridgeError = null;
    this.engineWasReady = engineReady;
    this.updateQuality();
  }

  /**
   * WirePlumber pauses players whose sound card goes away, which is what ALSA exclusive output
   * looks like to it, both when the engine takes the card and when it hands it back.
   */
  private undoHandoverPause() {
    const pausedAt = lastRemotePauseTime();
    const { from, until } = this.cardHandover;
    if (pausedAt === this.undonePauseAt || pausedAt < from || pausedAt > until) return;
    // Cider fades out before it is really paused.
    if (isCiderPlaying() && Date.now() - pausedAt < PAUSE_FADE_MS) return;
    this.undonePauseAt = pausedAt;
    if (!isCiderPlaying()) appleMusicStore()?.play?.();
  }

  private async routeTrack(item: any, id: string | null, wantWebAudio: boolean) {
    const gen = ++this.routeGen;
    const prevId = this.currentId;
    const prevWebAudio = this.useWebAudio;
    const wasLossless = this.routeLossless;
    this.currentId = id;
    this.trackStartedAt = Date.now();
    this.sentNext = "";
    const cardMoves = this.restartEngine || losslessState.engineSettings?.output_mode === "alsa_exclusive";
    if (cardMoves) this.cardHandover = { from: Date.now(), until: Date.now() + CARD_HANDOVER_MS };
    // A different song than before: Cider's clock may still hold the previous song's position
    // for a moment, so never take the start position from it.
    const newSong = prevId !== null && prevId !== id;
    if (newSong) this.holdSyncUntil = Date.now() + NEW_SONG_SYNC_HOLD_MS;
    if (!id) {
      this.useCider();
      return;
    }
    const decision = decidePlaybackRoute(item, this.getSettings().atmosMode);
    if (decision.route === "cider") {
      losslessState.routing = decision;
      this.useCider();
      return;
    }

    if (wantWebAudio) {
      const features = ciderAudioFeatures().activeLabels;
      losslessState.routing = {
        route: "lossless",
        reason: features.length
          ? `Playing lossless through Cider Audio (${features.join(", ")})`
          : "Playing lossless through Cider Audio",
      };

      // Switching from Direct (libVLC) -> Cider Audio on the same song: keep libVLC playing
      // until the lossless WAV deck is buffered and ready, then hand off in one microtask.
      const handoffFromDirect = !newSong && wasLossless && !prevWebAudio;
      const handoffMs = handoffFromDirect
        ? Math.round(this.engineClockMs() ?? ciderPositionMs())
        : newSong
        ? 0
        : Math.round(ciderPositionMs());

      const completeSwitch = () => {
        if (gen !== this.routeGen) return;
        if (wasLossless && !prevWebAudio) {
          this.engine.stop().catch(() => {});
        }
        // Restore CiderAudio's shared gainNode (so our lossless deck is audible), while
        // keeping Cider's own AAC <audio> element muted.
        this.unmuteCiderAudioBus();
        this.routeLossless = true;
        this.useWebAudio = true;
        losslessState.ciderLoudness = null;
      };

      if (!handoffFromDirect) {
        completeSwitch();
      }
      try {
        await this.webAudio.activateTrack(id, handoffMs, handoffFromDirect ? completeSwitch : undefined);
        if (gen !== this.routeGen) return;
        losslessState.lastBridgeError = null;
      } catch (err: any) {
        if (gen !== this.routeGen) return;
        console.warn("[CiderLossless] Cider Audio bridge failed, falling back to Cider:", err);
        losslessState.lastBridgeError = err?.message ?? String(err);
        losslessState.routing = { route: "cider", reason: `Engine error: ${losslessState.lastBridgeError}` };
        this.useCider();
      }
      return;
    }

    losslessState.routing = decision;

    // Switching from Cider Audio -> Direct (libVLC): detach Web Audio decks cleanly first.
    const switchingFromWebAudio = !newSong && wasLossless && prevWebAudio;
    const directStartMs = switchingFromWebAudio ? Math.round(ciderPositionMs()) : newSong ? 0 : startPositionMs();
    if (prevWebAudio || this.webAudio.isActive()) {
      this.webAudio.deactivate();
    }
    this.useWebAudio = false;

    // Same song re-routed (engine reconnect, setting change) and the engine already has it:
    // keep playing instead of restarting it.
    const pb = losslessState.playback;
    const restart = this.restartEngine;
    this.restartEngine = false;
    if (!restart && !newSong && !switchingFromWebAudio && this.routeLossless && pb?.track_id === id && ["playing", "paused", "loading"].includes(pb.state)) {
      this.muteCider();
      await this.syncAudioLevel();
      return;
    }

    this.routeLossless = true;
    this.muteCider();
    this.sentVolume = -1;
    this.sentNormalization = "";
    try {
      await this.syncAudioLevel();
      if (gen !== this.routeGen) return;
      this.pendingStart = directStartMs > 0 ? { ms: directStartMs, until: Infinity } : null;
      const started = await this.engine.playTrack({
        track_id: id,
        storefront: ciderStorefront() ?? undefined,
        start_ms: directStartMs,
      });
      if (gen !== this.routeGen) {
        this.engine.stop().catch(() => {});
        return;
      }
      if (cardMoves) this.cardHandover.until = Date.now() + CARD_HANDOVER_MS;
      if (this.pendingStart) this.pendingStart.until = Date.now() + PENDING_START_MS;
      // Cider may still be loading a song the engine has already flowed into; that isn't a pause.
      if (!started.continued && !isCiderPlaying()) await this.engine.pause();
      losslessState.lastBridgeError = null;
    } catch (err: any) {
      if (gen !== this.routeGen) return;
      // Fall back to Cider so music never stops silently.
      console.warn("[CiderLossless] falling back to Cider:", err);
      losslessState.lastBridgeError = err?.message ?? String(err);
      losslessState.routing = { route: "cider", reason: `Engine error: ${losslessState.lastBridgeError}` };
      this.useCider();
    }
  }

  /** Tells the engine which song follows, so it can join it to the current one without a gap. */
  private queueNext() {
    const pb = losslessState.playback;
    if (!pb || pb.track_id !== this.currentId || !["playing", "paused"].includes(pb.state)) return;
    if (Date.now() - this.trackStartedAt < QUEUE_NEXT_DELAY_MS) return;
    const item = ciderNextTrackCandidate()?.item;
    const id = catalogId(item);
    // Repeat One restarts the song through Cider; see ciderIsReplaying.
    const next = id !== this.currentId && decidePlaybackRoute(item, this.getSettings().atmosMode).route === "lossless" ? id : null;
    const key = `${this.currentId}>${next}`;
    // Cider's queue passes through half-updated states; act on what holds for two ticks.
    const settled = key === this.seenNext;
    this.seenNext = key;
    if (!settled || key === this.sentNext) return;
    this.sentNext = key;
    if ((pb.next_track_id ?? null) === next) return;
    this.engine
      .setNextTrack(next ? { track_id: next, storefront: ciderStorefront() ?? undefined } : null)
      .catch((e) => console.warn("[CiderLossless] could not queue the next song; it will start with a gap", e));
  }

  private useCider() {
    const wasDirectLossless = this.routeLossless && !this.useWebAudio;
    this.routeLossless = false;
    this.useWebAudio = false;
    this.webAudio.deactivate();
    this.unmuteCider();
    if (wasDirectLossless) this.engine.stop().catch(() => {});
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
    // Only read Cider's primaryGainNode when Sound Check is enabled; when Sound Check is off,
    // Cider's userVolume already applies its curve/cap, whereas primaryGainNode can carry
    // fade transients or float32 rounding (< 1.0) that break bit-perfect unity gain.
    const norm = ciderNormalization();
    const userVolume = ciderVolume();
    let output: number | null = null;
    if (norm.enabled) {
      output = this.stableOutputGain(userVolume);
    } else {
      this.lastRawGain = null;
      this.acceptedGain = null;
    }
    losslessState.ciderLoudness =
      norm.enabled && output !== null && userVolume > 0
        ? { enabled: true, targetLufs: norm.targetLufs, gainDb: 20 * Math.log10(Math.max(output, 1e-6) / userVolume) }
        : null;
    let volume = output ?? userVolume;
    if (Math.abs(volume - 1) < 0.001) volume = 1;
    if (output !== null) norm.enabled = false;
    const crossedUnity = (volume === 1) !== (this.sentVolume === 1);
    if (crossedUnity || Math.abs(volume - this.sentVolume) > 0.0005) {
      this.sentVolume = volume;
      await this.engine.setVolume(volume).catch(() => {});
    }
    const normKey = `${norm.enabled}|${norm.targetLufs}`;
    if (normKey !== this.sentNormalization) {
      this.sentNormalization = normKey;
      await this.engine.setNormalization(norm.enabled, norm.targetLufs).catch(() => {});
    }
  }

  /**
   * Whether Cider went back into a song the engine has already finished: Repeat One, or a seek
   * just after the end. The song's ID stays the same, and an ended engine ignores seeks and
   * resumes, so it has to be started again.
   */
  private ciderIsReplaying(): boolean {
    const pb = losslessState.playback;
    if (this.replaying || pb?.state !== "ended" || pb.track_id !== this.currentId) return false;
    const el = ciderAudioElement();
    if (!el || el.paused || el.seeking || el.readyState < 3) return false;
    return ciderPositionMs() < pb.position_ms - REPLAY_BEHIND_MS;
  }

  /** The engine's position for the track Cider is on, or null if it is playing something else. */
  private engineClockMs(): number | null {
    const pb = losslessState.playback;
    if (!pb || pb.state !== "playing" || !pb.sampled_at_ms || pb.track_id !== this.currentId) return null;
    return pb.position_ms + Math.max(0, Date.now() - pb.sampled_at_ms);
  }

  /**
   * Steers the muted audio element's real playback rate. Cider treats any outside change of
   * `playbackRate` as the user picking a playback speed (and shows it), so while we steer, the
   * element gets an own `playbackRate` property that keeps reporting Cider's value and takes
   * Cider's writes; the real rate is set through the native setter.
   */
  private setCiderRate(rate: number) {
    const el = ciderAudioElement();
    if (!el) return;
    if (rate === 1 && this.rateShadowEl !== el) return;
    this.shadowRate(el);
    if (Math.abs(NATIVE_RATE.get!.call(el) - rate) > 0.002) NATIVE_RATE.set!.call(el, rate);
  }

  private shadowRate(el: HTMLAudioElement) {
    if (this.rateShadowEl === el) return;
    this.unshadowRate();
    let reported = NATIVE_RATE.get!.call(el) as number;
    Object.defineProperty(el, "playbackRate", {
      configurable: true,
      get: () => reported,
      set: (v: number) => {
        reported = v;
      },
    });
    this.rateShadowEl = el;
  }

  /** Hands the rate back to Cider, restoring whatever speed it last set. */
  private unshadowRate() {
    const el = this.rateShadowEl;
    if (!el) return;
    const reported = el.playbackRate;
    delete (el as any).playbackRate;
    try {
      NATIVE_RATE.set!.call(el, reported);
    } catch {
      // ignore
    }
    this.rateShadowEl = null;
  }

  private syncClock() {
    const now = Date.now();
    const el = ciderAudioElement();
    const engineMs = this.engineClockMs();
    // What Cider's lyrics and scrubber show, not the raw element: Sing keeps the two apart.
    const ciderTime = el ? ciderPositionMs() / 1000 : -1;
    // Only steer a Cider clock that is actually running (not loading, stalled or seeking).
    const advancing = ciderTime !== this.lastCiderTime;
    this.lastCiderTime = ciderTime;
    if (!el || engineMs === null || el.paused || el.seeking || el.readyState < 3 || !advancing || appleMusicStore()?.isSeeking) {
      this.setCiderRate(1);
      return;
    }
    if (this.pendingStart) {
      // A track started part-way reports a position near 0 until the engine's own seek lands;
      // following that would rewind Cider.
      if (now < this.pendingStart.until && engineMs < this.pendingStart.ms - HARD_SEEK_MS) {
        this.setCiderRate(1);
        return;
      }
      this.pendingStart = null;
    }
    const drift = ciderTime * 1000 - engineMs;
    if (now < this.holdSyncUntil) {
      // Cider still reports the previous song's time; wait until it has reset near the start.
      if (ciderTime * 1000 > engineMs + 5000) {
        this.setCiderRate(1);
        return;
      }
      this.holdSyncUntil = 0;
    }
    if (Math.abs(drift) > HARD_SEEK_MS) {
      this.setCiderRate(1);
      if (now - this.lastSeekAt < SEEK_COOLDOWN_MS) return;
      // Never push Cider to (or past) the end of its track; that would skip the song.
      const durationMs = el.duration * 1000;
      if (Number.isFinite(durationMs) && engineMs > durationMs - 1500) return;
      this.lastSeekAt = now;
      this.selfSeekUntil = now + SELF_SEEK_GRACE_MS;
      seekCider(engineMs);
      return;
    }
    const delta = Math.abs(drift) <= DEADBAND_MS ? 0 : Math.max(-MAX_RATE_DELTA, Math.min(MAX_RATE_DELTA, drift * RATE_GAIN));
    this.setCiderRate(1 - delta);
  }

  private ciderTransport(kind: "play" | "pause") {
    if (!this.routeLossless || this.useWebAudio || Date.now() < this.selfSeekUntil) return;
    if (kind === "play") {
      this.muteCider();
      this.engine.resume().catch(() => {});
    } else if (!this.isSongChangePause()) {
      this.engine.pause().catch(() => {});
    }
  }

  /**
   * Cider's element also pauses when its song ends, or when Cider switches to another element
   * for the next song. The engine plays on through both.
   */
  private isSongChangePause(): boolean {
    return this.boundEl?.ended === true || this.boundEl !== ciderAudioElement();
  }

  /**
   * Pauses the engine if Cider was paused without a pause event reaching us: while its element
   * for the next song was still loading, there was nothing playing to pause.
   */
  private followMissedPause() {
    const el = ciderAudioElement();
    const paused = !!el && el.paused && !el.ended && el.readyState >= 3 && !isCiderPlaying();
    if (!paused || losslessState.playback?.state !== "playing") {
      this.pausedSince = 0;
      return;
    }
    this.pausedSince ||= Date.now();
    if (Date.now() - this.pausedSince < MISSED_PAUSE_MS) return;
    this.pausedSince = 0;
    this.engine.pause().catch(() => {});
  }

  private ciderSeeked() {
    if (!this.routeLossless || this.useWebAudio || Date.now() < this.selfSeekUntil) return;
    // Only the user's seeks move the engine; Cider's own clock jumps are undone by syncClock.
    if (Date.now() - lastUserSeekTime() > USER_SEEK_WINDOW_MS) return;
    this.lastSeekAt = Date.now();
    this.pendingStart = null;
    this.engine.seek(ciderPositionMs()).catch(() => {});
  }

  private bindAudioElement(el: HTMLAudioElement | null) {
    if (el === this.boundEl) return;
    if (this.rateShadowEl && this.rateShadowEl !== el) this.unshadowRate();
    if (this.boundEl) {
      this.boundEl.removeEventListener("play", this.onPlay);
      this.boundEl.removeEventListener("pause", this.onPause);
      this.boundEl.removeEventListener("seeked", this.onSeeked);
      this.boundEl.removeEventListener("volumechange", this.onVolumeChange);
    }
    this.boundEl = el;
    if (el) {
      el.addEventListener("play", this.onPlay);
      el.addEventListener("pause", this.onPause);
      el.addEventListener("seeked", this.onSeeked);
      el.addEventListener("volumechange", this.onVolumeChange);
      if (this.mutedByUs) this.muteCider();
    }
  }

  /** Idempotent: runs every tick while routed to the engine, since Cider undoes it. */
  private muteCider() {
    this.mutedByUs = true;
    const el = ciderAudioElement();
    const held = this.holdBus();
    // A muted element feeds silence to Cider's analyser too, which leaves its playing bars flat.
    if (el && el.muted === held) el.muted = !held;
  }

  /** Silences Cider behind its analyser. False if the element doesn't play through that graph. */
  private holdBus(): boolean {
    let node: GainNode | null | undefined;
    try {
      node = useCiderAudio()?.audioNodes?.gainNode;
    } catch {
      // CiderAudio not initialised yet
    }
    if (!node) return false;
    this.bus.hold(node);
    const player = ciderPlayer();
    return !player?.passthroughMode && player?.analyserNode?.context === node.context;
  }

  /**
   * Restores CiderAudio's shared master gain node (and playbackRate shadow) so our Web Audio
   * lossless decks are audible through Cider's pipeline, while keeping Cider's own AAC
   * `<audio>` element muted.
   */
  private unmuteCiderAudioBus() {
    this.unshadowRate();
    this.mutedByUs = false;
    const el = ciderAudioElement();
    if (el && !el.muted) el.muted = true;
    this.bus.release();
  }

  private unmuteCider() {
    this.unshadowRate();
    if (!this.mutedByUs) return;
    this.mutedByUs = false;
    const el = ciderAudioElement();
    if (el) el.muted = false;
    this.bus.release();
  }

  private updateQuality() {
    const next = this.computeQuality();
    const prev = losslessState.quality;
    if (next.kind === prev.kind && next.detail === prev.detail && next.label === prev.label) return;
    losslessState.quality = next;
    this.onQualityChange();
  }

  private formatToQuality(fmt: AudioFormatInfo): DisplayQuality {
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
      localFile: fmt.local_file === true,
    };
  }

  private computeQuality(): DisplayQuality {
    if (this.routeLossless && this.useWebAudio && losslessState.webAudio.format) {
      return this.formatToQuality(losslessState.webAudio.format);
    }
    const fmt = losslessState.playback?.format;
    if (this.routeLossless && !this.useWebAudio && fmt) {
      return this.formatToQuality(fmt);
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
