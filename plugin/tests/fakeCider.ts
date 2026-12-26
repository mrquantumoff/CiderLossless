import { vi } from "vitest";
import type { EngineClient, PreparedStreamInfo } from "../src/engineClient";
import { AudioFormatInfo, losslessState, PlaybackSnapshot, PluginSettings } from "../src/state";

/** An `<audio>` element whose clock and loading state the test sets by hand. */
export interface FakeAudio extends HTMLAudioElement {
  currentTime: number;
  paused: boolean;
  ended: boolean;
  seeking: boolean;
  readyState: number;
  duration: number;
  /** The rate audio really plays at, whatever `playbackRate` reports. */
  readonly realRate: number;
}

const nativeRate = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, "playbackRate")!;

export function fakeAudio(): FakeAudio {
  const el = document.createElement("audio");
  let muted = false;
  const fields: Record<string, unknown> = { currentTime: 0, paused: true, ended: false, seeking: false, readyState: 4, duration: 200 };
  for (const [key, value] of Object.entries(fields)) {
    Object.defineProperty(el, key, { value, writable: true, configurable: true });
  }
  Object.defineProperties(el, {
    muted: {
      get: () => muted,
      set: (v: boolean) => {
        if (v === muted) return;
        muted = v;
        el.dispatchEvent(new Event("volumechange"));
      },
    },
    realRate: { get: () => nativeRate.get!.call(el) },
  });
  const fake = el as unknown as FakeAudio;
  el.play = async () => {
    fake.paused = false;
    el.dispatchEvent(new Event("play"));
  };
  el.pause = () => {
    if (fake.paused) return;
    fake.paused = true;
    el.dispatchEvent(new Event("pause"));
  };
  el.load = () => {};
  return fake;
}

// The Web Audio graph, reduced to which node feeds which.
export class FakeAudioNode {
  readonly outputs = new Set<FakeAudioNode>();
  constructor(readonly name = "") {}
  connect(node: FakeAudioNode) {
    this.outputs.add(node);
    return node;
  }
  disconnect(node?: FakeAudioNode) {
    if (node) this.outputs.delete(node);
    else this.outputs.clear();
  }
  reaches(node: FakeAudioNode): boolean {
    return [...this.outputs].some((o) => o === node || o.reaches(node));
  }
}

class FakeParam {
  constructor(public value: number) {}
  cancelScheduledValues() {}
  setValueAtTime(v: number) {
    this.value = v;
  }
  linearRampToValueAtTime(v: number) {
    this.value = v;
  }
}

export class FakeGain extends FakeAudioNode {
  readonly gain: FakeParam;
  constructor(name = "", value = 1) {
    super(name);
    this.gain = new FakeParam(value);
  }
}

export class FakeElementSource extends FakeAudioNode {
  constructor(readonly mediaElement: HTMLAudioElement) {
    super("source");
  }
}

class FakeAnalyser extends FakeAudioNode {}

// The plugin looks these up while loading, so tests import this file before any plugin module.
vi.stubGlobal("AudioNode", FakeAudioNode);
vi.stubGlobal("MediaElementAudioSourceNode", FakeElementSource);
vi.stubGlobal("AnalyserNode", FakeAnalyser);

export class FakeAudioContext {
  state = "running";
  sampleRate = 44100;
  currentTime = 0;
  readonly destination = new FakeAudioNode("destination");
  /** Sources made with `createMediaElementSource`: the lossless decks. */
  readonly sources: FakeElementSource[] = [];
  createGain() {
    return new FakeGain();
  }
  createMediaElementSource(el: HTMLAudioElement) {
    const source = new FakeElementSource(el);
    this.sources.push(source);
    return source;
  }
  async resume() {
    this.state = "running";
  }
}

export interface FakeSong {
  id: string;
  type: string;
  attributes: { audioTraits: string[]; playParams: { id: string } };
}

export function song(id: string, audioTraits = ["lossless"]): FakeSong {
  return { id, type: "songs", attributes: { audioTraits, playParams: { id } } };
}

export type CiderVersion = "4.0" | "4.1";

/**
 * Cider's globals as the plugin sees them. The versions differ in how the player exposes the next
 * song and the audio graph: 4.0 has per-track filter nodes, 4.1 only gain nodes.
 */
export class FakeCider {
  readonly context = new FakeAudioContext();
  readonly config: Record<string, unknown> = {};
  readonly events = new EventTarget();
  /** Shared by both tracks, behind their gain nodes. */
  readonly bus = new FakeAudioNode("bus");
  readonly player: Record<string, any>;
  readonly store: Record<string, any>;
  private onAction: ((a: { name: string }) => void)[] = [];

  constructor(readonly version: CiderVersion = "4.1") {
    const primaryGainNode = new FakeGain("primaryGain");
    primaryGainNode.connect(this.bus);
    this.player = { audio: fakeAudio(), nextAudio: null, audioContext: this.context, events: this.events, primaryGainNode };
    if (version === "4.0") {
      this.player._currentTimestampOffset = 0;
      this.player.primaryFilterNode = this.filterInto(primaryGainNode);
      this.player.primaryMediaElementSource = new FakeElementSource(this.player.audio);
      this.player.primaryMediaElementSource.connect(this.player.primaryFilterNode);
    } else {
      this.player.getCurrentTrackTime = () => this.player.audio.currentTime;
    }
    this.store = {
      player: this.player,
      nowPlayingItem: null,
      isPlaying: false,
      volume: 1,
      queue: [],
      queuePosition: 0,
      repeatMode: "none",
      seekTo: (sec: number) => {
        this.onAction.forEach((f) => f({ name: "seekTo" }));
        this.audio.currentTime = sec;
        this.audio.dispatchEvent(new Event("seeked"));
      },
      play: async () => {
        this.store.isPlaying = true;
        await this.audio.play();
      },
      $onAction: (f: (a: { name: string }) => void) => this.onAction.push(f),
    };
    vi.stubGlobal("__PLUGINSYS__", { Stores: { appleMusicStore: this.store } });
    vi.stubGlobal("CiderApp", { config: { getValue: (path: string) => this.config[path] } });
  }

  /** Pauses Cider through one of its store's actions. */
  pause(action: "pause" | "playpause") {
    this.onAction.forEach((f) => f({ name: action }));
    if (action === "playpause") this.onAction.forEach((f) => f({ name: "pause" }));
    setTimeout(() => {
      this.store.isPlaying = false;
      this.audio.pause();
    }, 300); // the fade-out
  }

  get audio(): FakeAudio {
    return this.player.audio;
  }

  private filterInto(gain: FakeGain): FakeAudioNode {
    const filter = new FakeAudioNode("filter");
    filter.connect(gain);
    return filter;
  }

  /** Plays entry `index` of `queue`, as when the user picks a song. Leaves the clock alone. */
  playQueue(queue: FakeSong[], index = 0) {
    this.store.queue = queue.map((track) => ({ track }));
    this.store.queuePosition = index;
    this.store.nowPlayingItem = queue[index];
    this.store.isPlaying = true;
    this.audio.paused = false;
  }

  /** The player gets its next song ready on a second element, as for a crossfade. */
  armNext(id: string): FakeAudio {
    const el = fakeAudio();
    this.player.nextAudio = el;
    this.player.nextGainNode = new FakeGain("nextGain");
    this.player.nextGainNode.connect(this.bus);
    if (this.version === "4.0") {
      this.player.nextItemId = id;
      this.player.nextFilterNode = this.filterInto(this.player.nextGainNode);
      this.player.nextStagingGainNode = new FakeGain("nextStaging");
      this.player.nextStagingGainNode.connect(this.player.nextFilterNode);
      this.player.nextMediaElementSource = new FakeElementSource(el);
      this.player.nextMediaElementSource.connect(this.player.nextStagingGainNode);
    } else {
      this.player.armedNextItemId = id;
    }
    return el;
  }

  startCrossfade(to: string) {
    this.player.nextAudio.paused = false;
    this.emit("crossfadeStart", { to, mode: "crossfade" });
  }

  /** The next element becomes the player's main one, midway through a crossfade. */
  promoteNext() {
    const p = this.player;
    this.audio.pause();
    p.audio = p.nextAudio;
    p.primaryGainNode = p.nextGainNode;
    p.primaryFilterNode = p.nextFilterNode;
    p.primaryMediaElementSource = p.nextMediaElementSource;
    for (const key of ["nextAudio", "nextGainNode", "nextFilterNode", "nextStagingGainNode", "nextMediaElementSource"]) p[key] = null;
    p.armedNextItemId = p.nextItemId = undefined;
    this.store.queuePosition += 1;
    this.store.nowPlayingItem = this.store.queue[this.store.queuePosition].track;
    this.emit("audioPromoted", {});
  }

  emit(name: string, detail: unknown) {
    this.events.dispatchEvent(new CustomEvent(`MKLite:${name}`, { detail }));
  }
}

const FORMAT: AudioFormatInfo = {
  codec: "ALAC",
  sample_rate: 44100,
  bit_depth: 16,
  channels: 2,
  bitrate_kbps: 900,
  is_hi_res: false,
  is_apple_digital_master: false,
  cached: false,
} as AudioFormatInfo;

/** Records what the plugin asks of the engine and answers like it. */
export class FakeEngine {
  readonly calls: [string, ...unknown[]][] = [];
  playError: Error | null = null;
  continued = false;
  /** Runs while the engine opens its output. */
  onPlay: () => void = () => {};

  constructor() {
    losslessState.connected = true;
    losslessState.drm.fairplay_ready = true;
    losslessState.playback = null;
    losslessState.outputBusy = false;
    losslessState.lastBridgeError = null;
  }

  get client(): EngineClient {
    return this as unknown as EngineClient;
  }

  count(name: string) {
    return this.calls.filter(([n]) => n === name).length;
  }

  last(name: string) {
    return this.calls.filter(([n]) => n === name).at(-1)?.slice(1);
  }

  /** The engine reports `state` at `positionMs` right now. */
  report(trackId: string, state: string, positionMs: number, extra: Partial<PlaybackSnapshot> = {}) {
    losslessState.playback = {
      track_id: trackId,
      state,
      position_ms: positionMs,
      sampled_at_ms: Date.now(),
      format: FORMAT,
      ...extra,
    } as PlaybackSnapshot;
  }

  async playTrack(req: { track_id: string; start_ms: number }) {
    this.calls.push(["play", req.track_id, req.start_ms]);
    this.onPlay();
    await new Promise((r) => setTimeout(r, 50));
    if (this.playError) throw this.playError;
    this.report(req.track_id, "playing", req.start_ms);
    return { ...losslessState.playback!, continued: this.continued };
  }
  async setNextTrack(next: { track_id: string } | null) {
    this.calls.push(["next", next?.track_id ?? null]);
  }
  async pause() {
    this.calls.push(["pause"]);
  }
  async resume() {
    this.calls.push(["resume"]);
  }
  async stop() {
    this.calls.push(["stop"]);
  }
  async seek(ms: number) {
    this.calls.push(["seek", ms]);
  }
  async setVolume(v: number) {
    this.calls.push(["volume", v]);
  }
  async setNormalization(enabled: boolean, lufs: number) {
    this.calls.push(["normalization", enabled, lufs]);
  }
  async prepareStream(req: { track_id: string }) {
    this.calls.push(["prepare", req.track_id]);
    return { stream_url: `/stream/${req.track_id}`, format: FORMAT } as PreparedStreamInfo;
  }
  resolveStreamUrl(url: string) {
    return `http://127.0.0.1:10769${url}`;
  }
}

export function settings(overrides: Partial<PluginSettings> = {}): PluginSettings {
  return { atmosMode: "auto", audioPipeline: "direct", outputMode: "cider", outputDevice: "", ...overrides } as PluginSettings;
}
