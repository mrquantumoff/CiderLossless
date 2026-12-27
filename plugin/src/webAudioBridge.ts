import {
  asAudioElement,
  catalogIdFromItem,
  ciderArmedNextId,
  ciderAudioContext,
  ciderAudioFeatures,
  ciderAutomixInfo,
  ciderElementTrackTimeSec,
  ciderIsCrossfading,
  ciderNextTrackCandidate,
  ciderPlayer,
  ciderStorefront,
  ciderTrackTimeSec,
  findQueueTrackById,
  unwrapRaw,
} from "./cider";
import { CiderNextArmer } from "./ciderNextArm";
import { EngineClient, PreparedStreamInfo } from "./engineClient";
import { followSource, knownSource, unfollowSource } from "./sourceGraph";
import { emptyWebAudioState, losslessState } from "./state";

const SYNC_INTERVAL_MS = 50;
/** How far a playing deck may drift from Cider before its speed is adjusted, and before it seeks. */
interface DriftLimits {
  adjustSec: number;
  seekSec: number;
}
const PRIMARY_LIMITS: DriftLimits = { adjustSec: 0.04, seekSec: 0.25 };
const NEXT_LIMITS: DriftLimits = { adjustSec: 0.025, seekSec: 0.2 };
/** An adjustment ends once the deck is this close. */
const IN_STEP_SEC = 0.005;
const CATCH_UP_SPEED = 0.03;
/** Media clocks advance in steps of 10 ms and more, so drift is averaged over about five syncs. */
const DRIFT_SMOOTHING = 0.2;
const SEEK_COOLDOWN_MS = 450;
const PRELOAD_DELAY_MS = 3000;

interface LosslessDeck {
  el: HTMLAudioElement;
  source: MediaElementAudioSourceNode;
  gain: GainNode;
  trackId: string | null;
  info: PreparedStreamInfo | null;
  /** The exact MKLite input node `gain` is currently connected to (`primaryFilterNode` or `nextStagingGainNode`). */
  connectedNode: AudioNode | null;
  /** The downstream filter node (`primaryFilterNode` or `nextFilterNode`) so promotion is detected without double-wiring. */
  ownedFilterNode: AudioNode | null;
  connectedAnalyser: AnalyserNode | null;
  /** The Cider source whose connections `gain` mirrors, when they are known (Cider 4.1). */
  followedSource: AudioNode | null;
  lastSeekAt: number;
  /** Smoothed seconds ahead of Cider since the last start or seek. */
  drift: number;
  /** The running speed adjustment, as a fraction of Cider's rate; 0 when in step. */
  adjustment: number;
}

interface HijackedSourceInfo {
  target: AudioNode | null;
  analyser: AnalyserNode | null;
}

function copyPreservesPitch(from: HTMLAudioElement, to: HTMLAudioElement): void {
  const f = from as any;
  const t = to as any;
  if (typeof f.preservesPitch === "boolean" && t.preservesPitch !== f.preservesPitch) {
    t.preservesPitch = f.preservesPitch;
  }
}

/**
 * Where a deck joins MKLite's graph. Older Cider builds expose the per-track filter chain
 * (`primaryFilterNode`, `nextStagingGainNode`); newer ones only expose the gain nodes. Either
 * way the deck must enter at or before the gain node, which carries volume, Sound Check and
 * crossfade ramps: joining further down (occlusion bus, middleware) ignores the volume slider.
 */
function primaryInput(player: any): AudioNode | null {
  return primarySource(player) ?? unwrapRaw(player?.primaryFilterNode ?? player?.primaryGainNode ?? null);
}

/**
 * Cider 4.1's own source nodes, once their connections are known. Mirroring them puts the deck
 * ahead of everything Cider does to a track, including Sing and Automix's filters. Cider's
 * source stays connected but silent, because its element is muted.
 */
function primarySource(player: any): AudioNode | null {
  return player?.primaryMediaElementSource ? null : knownSource(asAudioElement(player?.audio));
}

function nextSource(player: any): AudioNode | null {
  return player?.nextMediaElementSource ? null : knownSource(asAudioElement(player?.nextAudio));
}

function nextInput(player: any): AudioNode | null {
  return nextSource(player) ?? unwrapRaw(player?.nextStagingGainNode ?? player?.nextFilterNode ?? player?.nextGainNode ?? null);
}

/** The node that becomes `primaryInput` once MKLite promotes the next pipeline. */
function nextPromotedInput(player: any): AudioNode | null {
  return nextSource(player) ?? unwrapRaw(player?.nextFilterNode ?? player?.nextGainNode ?? null);
}

/** The analyser behind Cider's playing bars; 4.1 names it differently. */
function primaryAnalyser(player: any): AnalyserNode | null {
  return player.primaryAnalyserNode ?? player.analyserNode ?? null;
}

/** Where the primary deck should be: in step with Cider's source if it mirrors it, else with the output. */
function deckTimeSec(player: any): number {
  return primarySource(player) ? ciderElementTrackTimeSec(player) : ciderTrackTimeSec(player);
}

/**
 * Feeds decoded lossless audio from the local engine directly into Cider's MKLite Web Audio
 * graph (primary + next decks), bypassing only Cider's AAC `MediaElementAudioSourceNode`s.
 *
 * Because the lossless streams flow through `primaryFilterNode` / `nextStagingGainNode` ->
 * `primaryGainNode` / `nextGainNode` -> `occlusionBus` -> `middlewareNode` -> `CiderAudio`,
 * Cider's Listening Mode (Gaming / Unwind), Sing, AudioLab (CAP, Spatialization, Atmosphere Realizer),
 * Equalizer, Volume/Sound Check, Visualizer, Crossfade, Automix (beat/phrase alignment, BPM
 * matching, spectral/filter sweeps, reverb/delay/formant), and Seamless transitions all work
 * natively on the lossless audio.
 */
export class WebAudioBridge {
  private boundCtx: AudioContext | null = null;
  private silentSink: GainNode | null = null;
  private primaryDeck: LosslessDeck | null = null;
  private nextDeck: LosslessDeck | null = null;
  private hijackedSources = new WeakMap<AudioNode, HijackedSourceInfo>();
  private boundPlayerEvents: EventTarget | null = null;
  private boundPrimaryEl: HTMLAudioElement | null = null;
  private boundNextEl: HTMLAudioElement | null = null;

  private active = false;
  private syncTimer: number | null = null;
  private activateGen = 0;
  private preloadGen = 0;
  private preloadingTrackId: string | null = null;
  private trackStartedAt = 0;

  private transitionActive = false;
  private readonly nextArmer = new CiderNextArmer();
  private transitionMode: "automix" | "crossfade" | "gapless" | null = null;
  private transitionTargetTrackId: string | null = null;

  private readonly onCrossfadeStart = (ev: Event) => this.handleCrossfadeStart((ev as CustomEvent).detail);
  private readonly onAudioPromoted = () => this.handleAudioPromoted();
  private readonly onCrossfadeComplete = (ev: Event) => this.handleCrossfadeComplete((ev as CustomEvent).detail);
  private readonly onCrossfadeCancelled = () => this.handleCrossfadeCancelled();
  private readonly onAutomixInfo = (ev: Event) => this.handleAutomixInfo((ev as CustomEvent).detail);
  private readonly onPrimaryElEvent = () => {
    const player = ciderPlayer();
    if (this.active && player && this.primaryDeck?.trackId) {
      this.muteElement(player.audio);
      this.syncPrimaryDeck(player, this.primaryDeck);
    }
  };
  private readonly onPrimaryVolumeChange = () => {
    const player = ciderPlayer();
    if (this.active && player && this.primaryDeck?.trackId) {
      this.muteElement(player.audio);
    }
  };
  private readonly onNextElEvent = () => {
    const player = ciderPlayer();
    if (this.active && player && this.nextDeck?.trackId) {
      if (this.nextDeck.connectedNode) this.muteElement(player.nextAudio);
      this.syncNextDeck(player);
    }
  };
  private readonly onNextVolumeChange = () => {
    const player = ciderPlayer();
    if (this.active && player && this.nextDeck?.connectedNode) {
      this.muteElement(player.nextAudio);
    }
  };

  constructor(
    private readonly engine: EngineClient,
    private readonly canRouteTrackLossless: (item: any) => boolean,
    private readonly onStateChange: () => void
  ) {}

  /** True if Cider's MKLite Web Audio graph is initialized and ready to accept lossless decks. */
  canAttach(): boolean {
    const player = ciderPlayer();
    const ctx = ciderAudioContext();
    return Boolean(ctx && player && primaryInput(player));
  }

  isActive(): boolean {
    return this.active;
  }

  currentTrackId(): string | null {
    return this.active ? this.primaryDeck?.trackId ?? null : null;
  }

  /** Starts or updates lossless playback for `trackId` through Cider's Web Audio graph. */
  async activateTrack(trackId: string, startMs: number, onReadyToSwitch?: () => void): Promise<void> {
    const gen = ++this.activateGen;
    const player = ciderPlayer();
    const ctx = ciderAudioContext();
    if (!ctx || !player) {
      throw new Error("Cider Web Audio context is not ready");
    }

    this.ensureContext(ctx);
    this.bindPlayerEvents(player);

    // If this track was already promoted or preloaded on `primaryDeck`, keep playing seamlessly.
    if (this.active && this.primaryDeck?.trackId === trackId && this.primaryDeck.info) {
      onReadyToSwitch?.();
      this.attachDeckToPrimary(player, this.primaryDeck);
      this.publishState();
      this.startSyncLoop();
      return;
    }

    // If a crossfade/automix into `trackId` is currently in progress (e.g. Smooth Skip updates
    // `nowPlayingItem` before the fade finishes), let the active dual-deck transition finish;
    // `MKLite:audioPromoted` will promote `nextDeck` cleanly without cutting off the outgoing track.
    if (
      this.active &&
      (this.transitionActive || ciderIsCrossfading(player)) &&
      (this.nextDeck?.trackId === trackId || this.transitionTargetTrackId === trackId)
    ) {
      onReadyToSwitch?.();
      this.publishState();
      return;
    }

    // If `nextDeck` already preloaded this exact track (and no crossfade is in flight), promote it!
    if (this.nextDeck?.trackId === trackId && this.nextDeck.info && this.nextDeck.el.readyState >= 2) {
      onReadyToSwitch?.();
      this.promoteNextToPrimary(player, startMs / 1000);
      this.active = true;
      this.trackStartedAt = Date.now();
      this.startSyncLoop();
      this.publishState();
      return;
    }

    // Silence Cider's AAC source while preparing a fresh track (unless we're handing off from
    // Direct libVLC via `onReadyToSwitch`, which already has Cider muted until switchover).
    if (!onReadyToSwitch) {
      this.muteElement(player.audio);
      this.hijackSource(
        player.primaryMediaElementSource,
        primaryInput(player),
        primaryAnalyser(player)
      );
      if (this.primaryDeck) {
        try {
          this.primaryDeck.el.pause();
        } catch {
          // ignore
        }
      }
    }

    const prepared = await this.engine.prepareStream({
      track_id: trackId,
      storefront: ciderStorefront() ?? undefined,
    });
    if (gen !== this.activateGen) return;

    const latestPlayer = ciderPlayer();
    const latestCtx = ciderAudioContext();
    if (!latestPlayer || !latestCtx) {
      throw new Error("Cider Web Audio context closed while preparing track");
    }
    this.ensureContext(latestCtx);
    this.bindPlayerEvents(latestPlayer);

    const deck = this.primaryDeck!;
    this.disconnectDeck(deck);
    deck.trackId = trackId;
    deck.info = prepared;
    deck.lastSeekAt = 0;
    this.resetDrift(deck);

    const streamUrl = this.engine.resolveStreamUrl(prepared.stream_url);
    deck.el.src = streamUrl;
    deck.el.load();

    await this.waitForCanPlay(deck.el, 15_000, () => gen !== this.activateGen);
    if (gen !== this.activateGen) return;

    // Re-read the live clock right after loading so handoffs land on the exact beat.
    const liveSec = deckTimeSec(latestPlayer);
    const targetSec = onReadyToSwitch ? liveSec : startMs > 0 ? startMs / 1000 : liveSec;
    if (targetSec > 0.05 && Number.isFinite(targetSec)) {
      try {
        deck.el.currentTime = targetSec;
      } catch {
        // Seek will be applied by sync loop once seekable.
      }
    }

    const ciderEl = asAudioElement(latestPlayer.audio);
    if (ciderEl) {
      copyPreservesPitch(ciderEl, deck.el);
      if (Number.isFinite(ciderEl.playbackRate) && ciderEl.playbackRate > 0) {
        deck.el.playbackRate = ciderEl.playbackRate;
      }
    }

    onReadyToSwitch?.();
    this.active = true;
    this.trackStartedAt = Date.now();
    this.transitionActive = false;
    this.transitionMode = null;
    this.transitionTargetTrackId = null;

    this.attachDeckToPrimary(latestPlayer, deck);
    if (latestCtx.state === "suspended") {
      latestCtx.resume().catch(() => {});
    }

    if (ciderEl && !ciderEl.paused) {
      deck.el.play().catch(() => {});
    } else {
      deck.el.pause();
    }

    this.startSyncLoop();
    this.publishState();
    this.maybePreloadNext();
  }

  /** Cleanly detaches both lossless decks and restores Cider's native AAC audio graph. */
  deactivate(): void {
    this.activateGen++;
    this.preloadGen++;
    this.preloadingTrackId = null;
    this.active = false;
    this.transitionActive = false;
    this.transitionMode = null;
    this.transitionTargetTrackId = null;
    this.stopSyncLoop();
    this.bindMediaElements(null, null);

    if (this.primaryDeck) this.resetDeck(this.primaryDeck);
    if (this.nextDeck) this.resetDeck(this.nextDeck);

    const player = ciderPlayer();
    if (player) {
      this.restoreSource(player.primaryMediaElementSource);
      this.restoreSource(player.nextMediaElementSource);
      this.unmuteElement(player.audio);
      this.unmuteElement(player.nextAudio);
    }

    this.publishState();
  }

  dispose(): void {
    this.deactivate();
    this.unbindPlayerEvents();
    this.disposeDecks();
  }

  /** Called on each bridge tick while active to refresh active features and trigger preloading. */
  tick(): void {
    if (!this.active) return;
    const player = ciderPlayer();
    if (player) {
      this.bindPlayerEvents(player);
      this.maybePreloadNext();
      this.nextArmer.tick(this.primaryDeck?.trackId ?? null, this.transitionActive);
    }
    this.publishState();
  }

  private ensureContext(ctx: AudioContext): void {
    if (this.boundCtx === ctx && this.primaryDeck && this.nextDeck) return;
    this.disposeDecks();
    this.boundCtx = ctx;
    const sink = ctx.createGain();
    sink.gain.value = 0;
    sink.connect(ctx.destination);
    this.silentSink = sink;
    this.primaryDeck = this.createDeck(ctx);
    this.nextDeck = this.createDeck(ctx);
  }

  private createDeck(ctx: AudioContext): LosslessDeck {
    const el = new Audio();
    el.crossOrigin = "anonymous";
    el.preload = "auto";
    el.volume = 1;
    el.muted = false;
    const source = ctx.createMediaElementSource(el);
    const gain = ctx.createGain();
    gain.gain.value = 1;
    source.connect(gain);
    return {
      el,
      source,
      gain,
      trackId: null,
      info: null,
      connectedNode: null,
      ownedFilterNode: null,
      connectedAnalyser: null,
      followedSource: null,
      lastSeekAt: 0,
      drift: 0,
      adjustment: 0,
    };
  }

  private disposeDecks(): void {
    for (const deck of [this.primaryDeck, this.nextDeck]) {
      if (!deck) continue;
      this.resetDeck(deck);
      try {
        deck.source.disconnect();
      } catch {
        // ignore
      }
      try {
        deck.gain.disconnect();
      } catch {
        // ignore
      }
    }
    try {
      this.silentSink?.disconnect();
    } catch {
      // ignore
    }
    this.primaryDeck = null;
    this.nextDeck = null;
    this.silentSink = null;
    this.boundCtx = null;
  }

  private resetDeck(deck: LosslessDeck): void {
    this.disconnectDeck(deck);
    try {
      deck.el.pause();
      deck.el.removeAttribute("src");
      deck.el.load();
    } catch {
      // ignore
    }
    deck.trackId = null;
    deck.info = null;
    deck.lastSeekAt = 0;
    this.resetDrift(deck);
  }

  private disconnectDeck(deck: LosslessDeck): void {
    if (deck.followedSource) {
      unfollowSource(deck.followedSource, deck.gain);
      deck.followedSource = null;
      deck.connectedNode = null;
    }
    if (deck.connectedNode) {
      try {
        deck.gain.disconnect(deck.connectedNode);
      } catch {
        // ignore
      }
      deck.connectedNode = null;
    }
    if (deck.connectedAnalyser) {
      try {
        deck.gain.disconnect(deck.connectedAnalyser);
      } catch {
        // ignore
      }
      deck.connectedAnalyser = null;
    }
    deck.ownedFilterNode = null;
  }

  private muteElement(rawEl: unknown): void {
    const el = asAudioElement(rawEl);
    if (el && !el.muted) {
      el.muted = true;
    }
  }

  private unmuteElement(rawEl: unknown): void {
    const el = asAudioElement(rawEl);
    if (el && el.muted) {
      el.muted = false;
    }
  }

  private hijackSource(rawSrc: AudioNode | null | undefined, rawTarget: AudioNode | null, rawAnalyser: AnalyserNode | null): void {
    const src = unwrapRaw(rawSrc);
    const target = unwrapRaw(rawTarget);
    const analyser = unwrapRaw(rawAnalyser);
    if (!src || !this.silentSink) return;
    if (this.hijackedSources.has(src)) return;
    try {
      src.disconnect();
      src.connect(this.silentSink);
      this.hijackedSources.set(src, { target, analyser });
    } catch (e) {
      console.warn("[CiderLossless] Failed to silence Cider AAC source:", e);
    }
  }

  private restoreSource(rawSrc: AudioNode | null | undefined): void {
    const src = unwrapRaw(rawSrc);
    if (!src) return;
    const saved = this.hijackedSources.get(src);
    if (!saved) return;
    this.hijackedSources.delete(src);
    try {
      src.disconnect();
      if (saved.target) src.connect(saved.target);
      if (saved.analyser) src.connect(saved.analyser);
    } catch {
      // Graph may already have been torn down by MKLite.
    }
  }

  private attachDeckToPrimary(player: any, deck: LosslessDeck): void {
    const filter = primaryInput(player);
    if (!filter) return;
    const analyser: AnalyserNode | null = unwrapRaw(primaryAnalyser(player));

    // Belt-and-suspenders: both mute Cider's AAC element and disconnect its Web Audio source.
    this.muteElement(player.audio);
    this.hijackSource(player.primaryMediaElementSource, filter, analyser);

    // If this deck was promoted from `nextDeck`, it is already feeding `primaryFilterNode` via
    // MKLite's `nextStagingGainNode` (at unity gain). Do NOT double-connect to `primaryFilterNode`!
    if (deck.connectedNode && deck.ownedFilterNode === filter) {
      return;
    }

    this.disconnectDeck(deck);
    try {
      deck.gain.gain.value = 1;
      if (filter === primarySource(player)) {
        followSource(filter, deck.gain);
        deck.followedSource = filter;
      } else {
        deck.gain.connect(filter);
      }
      deck.connectedNode = filter;
      deck.ownedFilterNode = filter;
      if (analyser) {
        deck.gain.connect(analyser);
        deck.connectedAnalyser = analyser;
      }
    } catch (e) {
      console.warn("[CiderLossless] Failed to connect primary lossless deck:", e);
    }
  }

  private attachDeckToNext(player: any, deck: LosslessDeck, fadeInMs = 0): void {
    const staging = nextInput(player);
    const filter = nextPromotedInput(player);
    if (!staging || !filter) return;
    const analyser: AnalyserNode | null = unwrapRaw(player.nextAnalyserNode ?? null);

    this.muteElement(player.nextAudio);
    this.hijackSource(player.nextMediaElementSource, staging, analyser);

    if (deck.connectedNode === staging && deck.ownedFilterNode === filter) {
      return;
    }

    this.disconnectDeck(deck);
    try {
      if (fadeInMs > 0 && this.boundCtx) {
        const now = this.boundCtx.currentTime;
        deck.gain.gain.cancelScheduledValues(now);
        deck.gain.gain.setValueAtTime(0, now);
        deck.gain.gain.linearRampToValueAtTime(1, now + fadeInMs / 1000);
      } else {
        deck.gain.gain.value = 1;
      }
      if (staging === nextSource(player)) {
        followSource(staging, deck.gain);
        deck.followedSource = staging;
      } else {
        deck.gain.connect(staging);
      }
      deck.connectedNode = staging;
      deck.ownedFilterNode = filter;
      if (analyser) {
        deck.gain.connect(analyser);
        deck.connectedAnalyser = analyser;
      }
    } catch (e) {
      console.warn("[CiderLossless] Failed to connect next lossless deck:", e);
    }
  }

  private bindPlayerEvents(player: any): void {
    const events: EventTarget | null = unwrapRaw(player?.events ?? null);
    if (events === this.boundPlayerEvents) return;
    this.unbindPlayerEvents();
    this.boundPlayerEvents = events;
    if (!events) return;
    events.addEventListener("MKLite:crossfadeStart", this.onCrossfadeStart);
    events.addEventListener("MKLite:audioPromoted", this.onAudioPromoted);
    events.addEventListener("MKLite:crossfadeComplete", this.onCrossfadeComplete);
    events.addEventListener("MKLite:crossfadeCancelled", this.onCrossfadeCancelled);
    events.addEventListener("MKLite:automixInfo", this.onAutomixInfo);
  }

  private unbindPlayerEvents(): void {
    const events = this.boundPlayerEvents;
    if (!events) return;
    events.removeEventListener("MKLite:crossfadeStart", this.onCrossfadeStart);
    events.removeEventListener("MKLite:audioPromoted", this.onAudioPromoted);
    events.removeEventListener("MKLite:crossfadeComplete", this.onCrossfadeComplete);
    events.removeEventListener("MKLite:crossfadeCancelled", this.onCrossfadeCancelled);
    events.removeEventListener("MKLite:automixInfo", this.onAutomixInfo);
    this.boundPlayerEvents = null;
  }

  private handleCrossfadeStart(detail: any): void {
    if (!this.active) return;
    const player = ciderPlayer();
    if (!player) return;

    const rawTo = typeof detail?.to === "string" ? detail.to : ciderArmedNextId(player);
    const mode = detail?.mode === "automix" || detail?.mode === "crossfade" || detail?.mode === "gapless"
      ? detail.mode
      : "crossfade";
    this.transitionActive = true;
    this.transitionMode = mode;

    const toItem = findQueueTrackById(rawTo);
    const toCatId =
      catalogIdFromItem(toItem) ??
      (typeof rawTo === "string" && rawTo && !rawTo.startsWith("i.") && !rawTo.startsWith("ra.") ? rawTo : null);
    this.transitionTargetTrackId = toCatId;

    if (!toCatId || !this.canRouteTrackLossless(toItem)) {
      // Incoming track should be played by Cider (e.g. Dolby Atmos): ensure next AAC/Atmos is audible.
      this.restoreSource(player.nextMediaElementSource);
      this.unmuteElement(player.nextAudio);
      if (this.nextDeck) this.disconnectDeck(this.nextDeck);
      this.publishState();
      return;
    }

    if (this.nextDeck && this.nextDeck.trackId === toCatId && this.nextDeck.el.readyState >= 2) {
      this.attachDeckToNext(player, this.nextDeck);
      this.syncNextDeck(player);
    } else {
      // Not preloaded yet (e.g. Smooth Skip to a random track): prepare right away and fade in smoothly.
      this.preloadNextTrack(toCatId, toItem, true);
    }
    this.publishState();
  }

  private handleAudioPromoted(): void {
    if (!this.active) return;
    const player = ciderPlayer();
    if (!player || !this.primaryDeck || !this.nextDeck) return;

    const promotedIsOurNext =
      this.nextDeck.trackId !== null &&
      this.nextDeck.connectedNode !== null &&
      this.nextDeck.ownedFilterNode === primaryInput(player);

    this.transitionActive = false;
    this.transitionMode = null;
    this.transitionTargetTrackId = null;

    if (promotedIsOurNext) {
      const oldPrimary = this.primaryDeck;
      this.primaryDeck = this.nextDeck;
      this.nextDeck = oldPrimary;
      this.resetDeck(this.nextDeck);
      this.trackStartedAt = Date.now();
      this.publishState();
      this.maybePreloadNext();
    } else {
      // Promoted track was played natively by Cider (e.g. Atmos) or wasn't preloaded yet.
      this.resetDeck(this.primaryDeck);
      this.publishState();
    }
  }

  private handleCrossfadeComplete(detail: any): void {
    if (!this.active) return;
    this.transitionActive = false;
    this.transitionMode = null;
    this.transitionTargetTrackId = null;

    // Handle MKLite seamless MSE handoff (same <audio> element, no audioPromoted event).
    if (detail?.mode === "seamless") {
      const player = ciderPlayer();
      const rawTo = typeof detail?.to === "string" ? detail.to : null;
      const toItem = findQueueTrackById(rawTo);
      const toCatId =
        catalogIdFromItem(toItem) ??
        (typeof rawTo === "string" && rawTo && !rawTo.startsWith("i.") && !rawTo.startsWith("ra.") ? rawTo : null);
      if (player && toCatId && this.nextDeck?.trackId === toCatId && this.nextDeck.el.readyState >= 2) {
        this.promoteNextToPrimary(player, deckTimeSec(player));
        this.trackStartedAt = Date.now();
        this.maybePreloadNext();
      }
    }
    this.publishState();
  }

  private handleCrossfadeCancelled(): void {
    this.transitionActive = false;
    this.transitionMode = null;
    this.transitionTargetTrackId = null;
    if (this.nextDeck) {
      try {
        this.nextDeck.el.pause();
      } catch {
        // ignore
      }
    }
    this.publishState();
  }

  private handleAutomixInfo(detail: any): void {
    if (!this.active || this.transitionActive) return;
    const nextStartMs = Number(detail?.nextStartMs ?? detail?.nextStart);
    if (this.nextDeck && this.nextDeck.trackId && Number.isFinite(nextStartMs) && nextStartMs >= 0) {
      if (this.nextDeck.el.paused && this.nextDeck.el.readyState >= 1) {
        const target = nextStartMs / 1000;
        if (Math.abs(this.nextDeck.el.currentTime - target) > 0.25) {
          try {
            this.nextDeck.el.currentTime = target;
          } catch {
            // ignore
          }
        }
      }
    }
    this.maybePreloadNext();
  }

  private promoteNextToPrimary(player: any, targetSec: number): void {
    if (!this.primaryDeck || !this.nextDeck) return;
    const oldPrimary = this.primaryDeck;
    this.primaryDeck = this.nextDeck;
    this.nextDeck = oldPrimary;
    this.resetDeck(this.nextDeck);

    const deck = this.primaryDeck;
    this.attachDeckToPrimary(player, deck);
    if (Number.isFinite(targetSec) && Math.abs(deck.el.currentTime - targetSec) > 0.08) {
      try {
        deck.el.currentTime = Math.max(0, targetSec);
      } catch {
        // ignore
      }
    }
    const ciderEl = asAudioElement(player.audio);
    if (ciderEl) {
      copyPreservesPitch(ciderEl, deck.el);
      if (Number.isFinite(ciderEl.playbackRate) && ciderEl.playbackRate > 0) {
        deck.el.playbackRate = ciderEl.playbackRate;
      }
      if (!ciderEl.paused) deck.el.play().catch(() => {});
      else deck.el.pause();
    }
  }

  private bindMediaElements(rawPrimaryEl: unknown, rawNextEl: unknown): void {
    const primaryEl = asAudioElement(rawPrimaryEl);
    const nextEl = asAudioElement(rawNextEl);
    if (primaryEl !== this.boundPrimaryEl) {
      if (this.boundPrimaryEl) {
        this.boundPrimaryEl.removeEventListener("play", this.onPrimaryElEvent);
        this.boundPrimaryEl.removeEventListener("pause", this.onPrimaryElEvent);
        this.boundPrimaryEl.removeEventListener("seeked", this.onPrimaryElEvent);
        this.boundPrimaryEl.removeEventListener("ratechange", this.onPrimaryElEvent);
        this.boundPrimaryEl.removeEventListener("volumechange", this.onPrimaryVolumeChange);
      }
      this.boundPrimaryEl = primaryEl;
      if (primaryEl) {
        primaryEl.addEventListener("play", this.onPrimaryElEvent);
        primaryEl.addEventListener("pause", this.onPrimaryElEvent);
        primaryEl.addEventListener("seeked", this.onPrimaryElEvent);
        primaryEl.addEventListener("ratechange", this.onPrimaryElEvent);
        primaryEl.addEventListener("volumechange", this.onPrimaryVolumeChange);
      }
    }
    if (nextEl !== this.boundNextEl) {
      if (this.boundNextEl) {
        this.boundNextEl.removeEventListener("play", this.onNextElEvent);
        this.boundNextEl.removeEventListener("pause", this.onNextElEvent);
        this.boundNextEl.removeEventListener("ratechange", this.onNextElEvent);
        this.boundNextEl.removeEventListener("volumechange", this.onNextVolumeChange);
      }
      this.boundNextEl = nextEl;
      if (nextEl) {
        nextEl.addEventListener("play", this.onNextElEvent);
        nextEl.addEventListener("pause", this.onNextElEvent);
        nextEl.addEventListener("ratechange", this.onNextElEvent);
        nextEl.addEventListener("volumechange", this.onNextVolumeChange);
      }
    }
  }

  private maybePreloadNext(): void {
    if (!this.active || !this.nextDeck) return;
    const player = ciderPlayer();
    if (!player) return;

    const cand = ciderNextTrackCandidate();
    if (!cand) {
      if (!this.transitionActive && this.nextDeck.trackId !== null) {
        this.resetDeck(this.nextDeck);
        this.publishState();
      }
      return;
    }
    if (this.nextDeck.trackId === cand.catalogId || this.preloadingTrackId === cand.catalogId) {
      // Even if already preloaded, wire into nextStagingGainNode as soon as MKLite creates it.
      if (
        this.nextDeck.trackId === cand.catalogId &&
        this.nextDeck.el.readyState >= 2 &&
        nextInput(player) &&
        this.canRouteTrackLossless(cand.item)
      ) {
        this.attachDeckToNext(player, this.nextDeck);
      }
      return;
    }

    if (!this.canRouteTrackLossless(cand.item)) {
      this.restoreSource(player.nextMediaElementSource);
      return;
    }

    // Wait briefly after a fresh track start unless MKLite itself already armed the next track.
    const mkPreloading = Boolean(ciderArmedNextId(player) || player.nextAudio);
    if (!mkPreloading && Date.now() - this.trackStartedAt < PRELOAD_DELAY_MS) return;

    this.preloadNextTrack(cand.catalogId, cand.item, false);
  }

  private preloadNextTrack(catalogId: string, item: any, urgentFadeIn: boolean): void {
    const gen = ++this.preloadGen;
    this.preloadingTrackId = catalogId;

    this.engine
      .prepareStream({
        track_id: catalogId,
        storefront: ciderStorefront() ?? undefined,
      })
      .then(async (prepared) => {
        if (gen !== this.preloadGen || !this.active || !this.nextDeck) return;
        const deck = this.nextDeck;
        this.disconnectDeck(deck);
        deck.trackId = catalogId;
        deck.info = prepared;
        deck.lastSeekAt = 0;
        this.resetDrift(deck);

        const streamUrl = this.engine.resolveStreamUrl(prepared.stream_url);
        deck.el.src = streamUrl;
        deck.el.pause();
        deck.el.load();

        await this.waitForCanPlay(deck.el, 15_000, () => gen !== this.preloadGen || !this.active);
        if (gen !== this.preloadGen || !this.active || deck.trackId !== catalogId) return;

        // Pre-seek to Automix's planned entry point if known.
        const am = ciderAutomixInfo();
        const player = ciderPlayer();
        const nextStartMs =
          am && am.nextStartMs !== null && (am.nextItemId === catalogId || am.nextItemId === ciderArmedNextId(player))
            ? am.nextStartMs
            : null;
        if (nextStartMs !== null && nextStartMs > 0 && !this.transitionActive) {
          try {
            deck.el.currentTime = nextStartMs / 1000;
          } catch {
            // ignore
          }
        }

        if (player && this.canRouteTrackLossless(item)) {
          if (nextInput(player)) {
            this.attachDeckToNext(player, deck, urgentFadeIn ? 15 : 0);
          }
          if (this.transitionActive && this.transitionTargetTrackId === catalogId) {
            this.syncNextDeck(player);
          }
        }
        this.publishState();
      })
      .catch((err) => {
        if (gen === this.preloadGen) {
          console.warn("[CiderLossless] Next track preload failed (Cider will handle transition):", err);
        }
      })
      .finally(() => {
        if (this.preloadingTrackId === catalogId) this.preloadingTrackId = null;
      });
  }

  private startSyncLoop(): void {
    if (this.syncTimer !== null) return;
    this.syncTimer = window.setInterval(() => this.sync(), SYNC_INTERVAL_MS);
  }

  private stopSyncLoop(): void {
    if (this.syncTimer !== null) {
      clearInterval(this.syncTimer);
      this.syncTimer = null;
    }
  }

  private sync(): void {
    if (!this.active) return;
    const player = ciderPlayer();
    if (!player) return;

    const ctx = ciderAudioContext();
    if (ctx && ctx !== this.boundCtx) {
      this.ensureContext(ctx);
    }

    this.bindMediaElements(player.audio, player.nextAudio);

    if (this.primaryDeck && this.primaryDeck.trackId) {
      this.attachDeckToPrimary(player, this.primaryDeck);
      this.syncPrimaryDeck(player, this.primaryDeck);
    }

    if (this.nextDeck && this.nextDeck.trackId) {
      this.syncNextDeck(player);
    }
  }

  private syncPrimaryDeck(player: any, deck: LosslessDeck): void {
    const ciderEl = asAudioElement(player.audio);
    if (!ciderEl) return;
    this.muteElement(ciderEl);

    const targetTime = deckTimeSec(player);
    const targetRate = Number.isFinite(ciderEl.playbackRate) && ciderEl.playbackRate > 0 ? ciderEl.playbackRate : 1;
    copyPreservesPitch(ciderEl, deck.el);

    if (ciderEl.paused) {
      if (!deck.el.paused) deck.el.pause();
      if (deck.el.readyState >= 1 && Math.abs(deck.el.currentTime - targetTime) > 0.25 && Date.now() - deck.lastSeekAt > SEEK_COOLDOWN_MS) {
        deck.lastSeekAt = Date.now();
        try {
          deck.el.currentTime = targetTime;
        } catch {
          // ignore
        }
      }
      return;
    }

    if (this.boundCtx?.state === "suspended") {
      this.boundCtx.resume().catch(() => {});
    }

    if (deck.el.readyState < 2) return;

    if (deck.el.paused) {
      if (Math.abs(deck.el.currentTime - targetTime) > 0.08) {
        try {
          deck.el.currentTime = targetTime;
        } catch {
          // ignore
        }
      }
      this.resetDrift(deck);
      deck.el.playbackRate = targetRate;
      deck.el.play().catch(() => {});
      return;
    }

    this.keepInStep(deck, targetTime, targetRate, PRIMARY_LIMITS);
  }

  /**
   * Keeps a playing deck on Cider's clock. Chromium drops audio at every rate change while it
   * preserves pitch, so one adjustment runs until the deck has caught up instead of following
   * each clock reading.
   */
  private keepInStep(deck: LosslessDeck, targetTime: number, targetRate: number, limits: DriftLimits): void {
    const reading = deck.el.currentTime - targetTime;
    if (Math.abs(reading) > limits.seekSec) {
      this.resetDrift(deck);
      deck.el.playbackRate = targetRate;
      if (Date.now() - deck.lastSeekAt > SEEK_COOLDOWN_MS) {
        deck.lastSeekAt = Date.now();
        try {
          deck.el.currentTime = targetTime;
        } catch {
          // ignore
        }
      }
      return;
    }

    deck.drift += (reading - deck.drift) * DRIFT_SMOOTHING;
    if (deck.adjustment === 0) {
      if (Math.abs(deck.drift) > limits.adjustSec) deck.adjustment = -Math.sign(deck.drift) * CATCH_UP_SPEED;
    } else if (deck.drift * -Math.sign(deck.adjustment) < IN_STEP_SEC) {
      deck.adjustment = 0;
    }

    const rate = targetRate * (1 + deck.adjustment);
    if (Math.abs(deck.el.playbackRate - rate) > 0.002) deck.el.playbackRate = rate;
  }

  private resetDrift(deck: LosslessDeck): void {
    deck.drift = 0;
    deck.adjustment = 0;
  }

  private syncNextDeck(player: any): void {
    const deck = this.nextDeck;
    if (!deck || !deck.trackId) return;
    const nextEl = asAudioElement(player.nextAudio);
    if (!nextEl) return;

    if (deck.el.readyState >= 2 && nextInput(player)) {
      const nextItem = findQueueTrackById(ciderArmedNextId(player) ?? deck.trackId);
      if (this.canRouteTrackLossless(nextItem)) {
        this.attachDeckToNext(player, deck);
      }
    }

    if (deck.connectedNode) {
      this.muteElement(nextEl);
    }

    copyPreservesPitch(nextEl, deck.el);

    // Only play `nextDeck` during an actual crossfade/automix/gapless transition!
    // MKLite may briefly call `nextAudio.play()` during background preload warmup.
    const inTransition = this.transitionActive || ciderIsCrossfading(player);
    if (!inTransition || nextEl.paused) {
      if (!deck.el.paused) deck.el.pause();
      return;
    }

    // MKLite's `nextAudio` is actively playing (crossfade, automix, or gapless transition!).
    if (deck.el.readyState < 2) return;
    const targetTime = Number.isFinite(nextEl.currentTime) ? nextEl.currentTime : 0;
    const targetRate = Number.isFinite(nextEl.playbackRate) && nextEl.playbackRate > 0 ? nextEl.playbackRate : 1;

    if (deck.el.paused) {
      if (Math.abs(deck.el.currentTime - targetTime) > 0.04) {
        try {
          deck.el.currentTime = targetTime;
        } catch {
          // ignore
        }
      }
      this.resetDrift(deck);
      deck.el.playbackRate = targetRate;
      deck.el.play().catch(() => {});
      return;
    }

    this.keepInStep(deck, targetTime, targetRate, NEXT_LIMITS);
  }

  private waitForCanPlay(el: HTMLAudioElement, timeoutMs: number, cancelled: () => boolean): Promise<void> {
    if (el.readyState >= 2) return Promise.resolve();
    return new Promise((resolve, reject) => {
      let settled = false;
      const cleanup = () => {
        el.removeEventListener("canplay", onReady);
        el.removeEventListener("loadeddata", onReady);
        el.removeEventListener("error", onError);
        clearTimeout(timer);
        clearInterval(poll);
      };
      const done = (err?: Error) => {
        if (settled) return;
        settled = true;
        cleanup();
        if (err) reject(err);
        else resolve();
      };
      const onReady = () => done();
      const onError = () => done(new Error(el.error?.message || "Failed to load lossless audio stream"));
      const timer = window.setTimeout(() => done(new Error("Timed out loading lossless audio stream")), timeoutMs);
      const poll = window.setInterval(() => {
        if (cancelled()) done();
        else if (el.readyState >= 2) done();
      }, 60);
      el.addEventListener("canplay", onReady);
      el.addEventListener("loadeddata", onReady);
      el.addEventListener("error", onError);
    });
  }

  private publishState(): void {
    const features = ciderAudioFeatures();
    const ctx = ciderAudioContext();
    const prev = losslessState.webAudio;
    const next = this.active
      ? {
          active: true,
          trackId: this.primaryDeck?.trackId ?? null,
          format: this.primaryDeck?.info?.format ?? null,
          contextSampleRateHz: ctx?.sampleRate ?? null,
          activeFeatures: features.activeLabels,
          nextTrackId: this.nextDeck?.trackId ?? null,
          nextReady: Boolean(this.nextDeck?.trackId && this.nextDeck.el.readyState >= 2),
          transitionMode: this.transitionMode,
        }
      : { ...emptyWebAudioState };

    const changed =
      prev.active !== next.active ||
      prev.trackId !== next.trackId ||
      prev.format?.bitrate_kbps !== next.format?.bitrate_kbps ||
      prev.format?.sample_rate !== next.format?.sample_rate ||
      prev.format?.bit_depth !== next.format?.bit_depth ||
      prev.contextSampleRateHz !== next.contextSampleRateHz ||
      prev.nextTrackId !== next.nextTrackId ||
      prev.nextReady !== next.nextReady ||
      prev.transitionMode !== next.transitionMode ||
      prev.activeFeatures.join("|") !== next.activeFeatures.join("|");

    if (changed) {
      losslessState.webAudio = next;
      this.onStateChange();
    }
  }
}
