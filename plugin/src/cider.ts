// The one place that touches Cider internals. Everything here was checked against Cider
// 4.0.x and 4.1.0 at runtime; keep host lookups in this file so a Cider update breaks one module.

import { v3 } from "@ciderapp/pluginkit";
import type { EnqueueTrackPayload } from "./engineClient";

type AnyRecord = Record<string, any>;

function ciderApp(): AnyRecord | null {
  return (globalThis as any).CiderApp ?? null;
}

/** Cider's Pinia store that owns playback (`nowPlayingItem`, `volume`, `currentTime`, `seekTo`). */
export function appleMusicStore(): AnyRecord | null {
  return (globalThis as any).__PLUGINSYS__?.Stores?.appleMusicStore ?? null;
}

function piniaStore(id: string): AnyRecord | null {
  return ciderApp()?.store?._s?.get(id) ?? null;
}

export function ciderSetting<T = unknown>(path: string): T | undefined {
  try {
    return ciderApp()?.config?.getValue(path) as T;
  } catch {
    return undefined;
  }
}

/** The stream Cider itself is playing: `player.flavor` ("256", "64", "lossless", "atmos", "bin_…") and kbps. */
export function ciderStreamFlavor(): { flavor: string; bitrate: number } | null {
  const player = piniaStore("playback-facade")?.player;
  if (!player || typeof player.flavor !== "string") return null;
  return { flavor: player.flavor, bitrate: Number(player.bitrate) || 0 };
}

export function ciderStorefront(): string | null {
  const id = piniaStore("storefronts")?.storefrontId;
  return typeof id === "string" && /^[a-z]{2}$/.test(id) ? id : null;
}

/**
 * Whether Cider would play Dolby Atmos right now. Besides the global switch, Cider keeps a
 * per-output-device choice (`audio.atmos.devicePreferences[deviceId]`: "off", "binaural", ...)
 * for the device in `audio.deviceOutput`, falling back to the "default" entry.
 */
export function isCiderAtmosEnabled(): boolean {
  if (ciderSetting<boolean>("audio.atmos.enabled") !== true) return false;
  const prefs = ciderSetting<Record<string, string>>("audio.atmos.devicePreferences") ?? {};
  const device = ciderSetting<string>("audio.deviceOutput") || "default";
  const pref = prefs[device] ?? prefs.default;
  return pref !== "off";
}

export interface CiderNormalization {
  enabled: boolean;
  targetLufs: number;
}

export function ciderNormalization(): CiderNormalization {
  const target = Number(ciderSetting("audio.normalizationTargetLufs"));
  return {
    enabled: ciderSetting<boolean>("audio.normalization") === true,
    targetLufs: Number.isFinite(target) ? target : -14,
  };
}

/** Cider's effective output volume, already through its exponential curve and max-volume cap. */
export function ciderVolume(): number {
  const v = Number(appleMusicStore()?.volume);
  return Number.isFinite(v) ? Math.min(1, Math.max(0, v)) : 1;
}

/**
 * The amplitude Cider itself would play the current track at: its player's primary gain node
 * carries volume × loudness-normalization gain, with Cider's own loudness source (Apple's
 * audio analysis when available), caps and target LUFS. Null if the node isn't available.
 */
export function ciderOutputGain(): number | null {
  const v = Number(appleMusicStore()?.player?.primaryGainNode?.gain?.value);
  return Number.isFinite(v) && v >= 0 ? v : null;
}

/** Unwraps Vue 3 reactive/ref proxies (including across separate Vue copies via `__v_raw`). */
export function unwrapRaw<T>(value: T): T {
  let cur: any = value;
  while (cur && typeof cur === "object" && "__v_raw" in cur) {
    const next = cur.__v_raw;
    if (!next || next === cur) break;
    cur = next;
  }
  return cur as T;
}

/**
 * `value` as an `<audio>` element, or null. Cider 4.1 creates its audio elements inside iframes,
 * whose `HTMLAudioElement` is not this window's, so `instanceof` can't be used.
 */
export function asAudioElement(value: unknown): HTMLAudioElement | null {
  const el: any = unwrapRaw(value);
  return el && typeof el === "object" && el.nodeType === 1 && el.tagName === "AUDIO" ? (el as HTMLAudioElement) : null;
}

/** The track MKLite has queued up next: `armedNextItemId` in Cider 4.1, `nextItemId` before. */
export function ciderArmedNextId(player: AnyRecord | null | undefined): string | null {
  const id = player?.armedNextItemId ?? player?.nextItemId;
  return typeof id === "string" && id ? id : null;
}

/** Whether MKLite is mid-crossfade: `isCrossfading` in Cider 4.1, `_isCrossfading` before. */
export function ciderIsCrossfading(player: AnyRecord | null | undefined): boolean {
  return (player?.isCrossfading ?? player?._isCrossfading) === true;
}

/** Cider's raw MKLite player instance (owns audio elements, Web Audio graph, crossfade & automix). */
export function ciderPlayer(): AnyRecord | null {
  return unwrapRaw(appleMusicStore()?.player ?? null);
}

/** Cider's shared Web Audio context (44.1 kHz). */
export function ciderAudioContext(): AudioContext | null {
  const ctx = unwrapRaw(
    ciderPlayer()?.audioContext ??
      (globalThis as any).ciderAudioContext ??
      (globalThis as any).CiderAudio?.context ??
      null
  );
  return ctx && typeof ctx.createGain === "function" && ctx.state !== "closed" ? (ctx as AudioContext) : null;
}

/** "off", "game", "antifatigue", "cozy", or whatever mode a newer Cider adds. */
export type CiderListeningMode = string;

export function ciderListeningMode(): CiderListeningMode {
  const mode = ciderSetting<string>("audio.occlusion.mode");
  return typeof mode === "string" && mode ? mode : "off";
}

export function listeningModeLabel(mode: CiderListeningMode): string {
  const labels: Record<string, string> = { off: "Off", game: "Gaming", antifatigue: "Unwind", cozy: "Cozy" };
  return labels[mode] ?? mode.charAt(0).toUpperCase() + mode.slice(1);
}

/** Cider's "Radio Sound" effect (audio.radio.mode), or null when off. */
export function ciderRadioSound(): string | null {
  const mode = ciderSetting<string>("audio.radio.mode");
  return typeof mode === "string" && mode && mode !== "off" ? mode : null;
}

export interface CiderSingState {
  /** The user has Sing (vocal removal, Cider 4.1) on, or it is starting. */
  active: boolean;
  /** Seconds by which Cider's audible output trails its audio element while Sing is in the path. */
  latencySec: number;
}

export function ciderSingState(): CiderSingState {
  try {
    const s = ciderPlayer()?.getVocalCancellationState?.();
    return {
      active: s?.status === "on" || s?.status === "starting",
      latencySec: s?.holdActive === true ? Math.max(0, Number(s.holdLatencySec) || 0) : 0,
    };
  } catch {
    return { active: false, latencySec: 0 };
  }
}

export interface CiderAudioFeatures {
  listeningMode: CiderListeningMode;
  crossfade: boolean;
  crossfadeDurationSec: number;
  smoothSkip: boolean;
  automix: boolean;
  equalizer: boolean;
  sing: boolean;
  playbackRate: number;
  activeLabels: string[];
  anyActive: boolean;
  signature: string;
}

/**
 * Snapshot of Cider's active Web Audio DSP and transition features. Used by `auto` pipeline
 * mode to decide whether lossless audio should flow through Cider's Web Audio graph (so
 * Listening Mode, EQ, Sing, Crossfade and Automix work) or bypass it directly to the engine for
 * native Hi-Res and bit-perfect output. Cider Audio Lab is deliberately not among them: it is an
 * enhancer for lossy audio, not a reason to give up direct output.
 */
export function ciderAudioFeatures(): CiderAudioFeatures {
  const listeningMode = ciderListeningMode();
  const radioSound = ciderRadioSound();
  const crossfadeDurationSec = Math.max(0, Number(ciderSetting("audio.crossfade.durationSec")) || 0);
  const crossfade = ciderSetting<boolean>("audio.crossfade.enabled") === true && crossfadeDurationSec > 0;
  const smoothSkip = crossfade && ciderSetting<boolean>("audio.crossfade.skipEnabled") === true;
  const automix = ciderSetting<boolean>("audio.automix.enabled") === true;
  const equalizer = ciderSetting<boolean>("audio.equalizer.enabled") === true;
  const sing = ciderSingState().active;

  const el = ciderAudioElement();
  const rawRate = el && Number.isFinite(el.playbackRate) && el.playbackRate > 0 ? el.playbackRate : 1;
  const playbackRate = Math.abs(rawRate - 1) > 0.01 ? rawRate : 1;

  const activeLabels: string[] = [];
  if (listeningMode !== "off") activeLabels.push(`Listening Mode (${listeningModeLabel(listeningMode)})`);
  if (radioSound) activeLabels.push("Radio Sound");
  if (automix) activeLabels.push("Automix");
  if (crossfade) activeLabels.push(`Crossfade (${crossfadeDurationSec}s)`);
  if (equalizer) activeLabels.push("Equalizer");
  if (sing) activeLabels.push("Sing");
  if (playbackRate !== 1) activeLabels.push(`Speed (${playbackRate.toFixed(2)}×)`);

  const anyActive = activeLabels.length > 0;
  const signature = `${listeningMode}|${radioSound ?? ""}|${crossfade ? crossfadeDurationSec : 0}|${automix ? 1 : 0}|${
    equalizer ? 1 : 0
  }|${sing ? 1 : 0}|${playbackRate.toFixed(2)}`;

  return {
    listeningMode,
    crossfade,
    crossfadeDurationSec,
    smoothSkip,
    automix,
    equalizer,
    sing,
    playbackRate,
    activeLabels,
    anyActive,
    signature,
  };
}

/**
 * Current track playback time in seconds, accounting for MKLite's seamless transition
 * timestamp offset (when track 2 is appended into the same MSE buffer as track 1).
 */
export function ciderTrackTimeSec(player?: AnyRecord | null): number {
  const p = player ?? ciderPlayer();
  // Cider 4.1 drops `_currentTimestampOffset` and does the offset math itself.
  if (p?._currentTimestampOffset === undefined && typeof p?.getCurrentTrackTime === "function") {
    const t = Number(p.getCurrentTrackTime());
    if (Number.isFinite(t)) return Math.max(0, t);
  }
  const el = asAudioElement(p?.audio) ?? ciderAudioElement();
  if (el && Number.isFinite(el.currentTime)) {
    const offset = Number(p?._currentTimestampOffset) || 0;
    if (offset > 1 && el.currentTime < offset - 1) return Math.max(0, el.currentTime);
    return Math.max(0, el.currentTime - offset);
  }
  const t = Number(appleMusicStore()?.currentTime);
  return Number.isFinite(t) ? Math.max(0, t) : 0;
}

const timestampOffsets = new WeakMap<HTMLAudioElement, number>();

/**
 * Where Cider's audio element is in the current track, i.e. what it feeds into the audio graph.
 * Ahead of `ciderTrackTimeSec` (what is audible) by Sing's latency while Sing is in the path.
 */
export function ciderElementTrackTimeSec(player: AnyRecord): number {
  const audible = ciderTrackTimeSec(player);
  const el = asAudioElement(player.audio);
  if (!el || player.trackClockHeld) return audible;
  const { latencySec } = ciderSingState();
  if (latencySec === 0) {
    timestampOffsets.set(el, el.currentTime - audible);
    return audible;
  }
  const lag = latencySec * (el.playbackRate > 0 ? el.playbackRate : 1);
  const offset = el.currentTime - audible - lag;
  const known = timestampOffsets.get(el) ?? 0;
  // Right after a start or seek Cider holds the audible clock still until Sing's buffer has
  // filled, which makes the offset look smaller than it is.
  const held = known - offset > 0.02 && known - offset <= lag + 0.05;
  if (!held) timestampOffsets.set(el, offset);
  return Math.max(0, el.currentTime - (held ? known : offset));
}

/**
 * Cider's playback clock in ms; lyrics and the scrubber follow it. The audio element's
 * clock is precise, while the store's `currentTime` only updates a few times a second.
 */
export function ciderPositionMs(): number {
  return ciderTrackTimeSec() * 1000;
}

/** Seconds left in the current track by Cider's own clock, or null if unknown. */
export function ciderRemainingSec(): number | null {
  const store = appleMusicStore();
  const dur = Number(store?.duration);
  const t = Number(store?.currentTime);
  return Number.isFinite(dur) && dur > 0 && Number.isFinite(t) ? Math.max(0, dur - t) : null;
}

/** Whether Cider's player holds a separate next-track element (needed for crossfade and Automix). */
export function ciderHasNextElement(): boolean {
  return asAudioElement(ciderPlayer()?.nextAudio) !== null;
}

/**
 * Asks Cider's player to (re)load the next track. It picks the handoff itself: a seamless
 * append when crossfade and Automix are off, a second element when either is on.
 */
export function preloadCiderNext(catalogId: string, item: AnyRecord | null): Promise<void> {
  const player = ciderPlayer();
  if (typeof player?.preloadNextByID !== "function") return Promise.resolve();
  return Promise.resolve(player.preloadNextByID(catalogId, item ?? null));
}

export function isCiderPlaying(): boolean {
  return appleMusicStore()?.isPlaying === true;
}

let internalSeek = false;
let lastUserSeekAt = 0;
let lastPlayPauseAt = 0;
let lastRemotePauseAt = 0;
const watchedStores = new WeakSet<object>();

/** Seeks Cider for clock sync; not counted as a user seek. */
export function seekCider(ms: number): void {
  internalSeek = true;
  try {
    appleMusicStore()?.seekTo?.(Math.max(0, ms) / 1000);
  } finally {
    internalSeek = false;
  }
}

function watchStoreActions(): void {
  const store = appleMusicStore();
  if (!store || typeof store.$onAction !== "function" || watchedStores.has(store)) return;
  watchedStores.add(store);
  store.$onAction(({ name }: { name: string }) => {
    if (!internalSeek && /seek/i.test(name)) lastUserSeekAt = Date.now();
    if (name === "playpause") lastPlayPauseAt = Date.now();
    if (name === "pause" && Date.now() - lastPlayPauseAt > 500) lastRemotePauseAt = Date.now();
  });
}

/**
 * When the user last seeked through Cider (scrubber, lyrics, remote API). Cider's player also
 * moves its own clock (e.g. skipping ahead after a stall); those don't go through the store's
 * seek actions, so they are not counted and the engine doesn't follow them.
 */
export function lastUserSeekTime(): number {
  watchStoreActions();
  return lastUserSeekAt;
}

/** When Cider was last told to pause from outside; its own buttons and keys toggle instead. */
export function lastRemotePauseTime(): number {
  watchStoreActions();
  return lastRemotePauseAt;
}

export function ciderAudioElement(): HTMLAudioElement | null {
  return asAudioElement(ciderPlayer()?.audio ?? appleMusicStore()?.audioElement);
}

export function catalogIdFromItem(item: AnyRecord | null | undefined): string | null {
  if (!item || typeof item !== "object") return null;
  const params = item.attributes?.playParams;
  const relCatalogId = item.relationships?.catalog?.data?.[0]?.id;
  const id = String(params?.catalogId ?? relCatalogId ?? params?.id ?? item.id ?? "").trim();
  return id && !id.startsWith("i.") ? id : null;
}

export interface NextTrackCandidate {
  /** Raw ID used by MKLite (its armed next item or queue item ID). */
  rawId: string;
  /** Catalog song ID for the lossless engine. */
  catalogId: string;
  /** Full MusicKit track item when found in Cider's queue (carries `audioTraits`). */
  item: AnyRecord | null;
}

/** Looks up a queue item matching an ID (catalog ID, playParams ID, or library ID). */
export function findQueueTrackById(id: string | null | undefined): AnyRecord | null {
  if (!id) return null;
  const store = appleMusicStore();
  const queue: AnyRecord[] = Array.isArray(store?.queue) ? store.queue : [];
  for (const entry of queue) {
    const track = entry?.track ?? entry;
    if (!track) continue;
    const params = track.attributes?.playParams;
    if (
      track.id === id ||
      params?.id === id ||
      params?.catalogId === id ||
      track.relationships?.catalog?.data?.[0]?.id === id
    ) {
      return track;
    }
  }
  return null;
}

/**
 * The upcoming track Cider will crossfade/automix/transition into, with its catalog ID
 * and MusicKit item (for Atmos checks). Prefers MKLite's armed next item when present, falling
 * back to the next entry in Cider's queue.
 */
export function ciderNextTrackCandidate(): NextTrackCandidate | null {
  const store = appleMusicStore();
  const player = ciderPlayer();
  const rawNext = ciderArmedNextId(player);

  if (rawNext) {
    const item = findQueueTrackById(rawNext);
    const cat = catalogIdFromItem(item) ?? (!rawNext.startsWith("i.") && !rawNext.startsWith("ra.") ? rawNext : null);
    if (cat) return { rawId: rawNext, catalogId: cat, item };
  }

  const queue: AnyRecord[] = Array.isArray(store?.queue) ? store.queue : [];
  const pos = Number(store?.queuePosition);
  if (!Number.isInteger(pos) || pos < 0 || queue.length === 0) return null;
  const repeat = String(store?.repeatMode ?? player?._repeatMode ?? "none");
  let nextIdx = -1;
  if (repeat === "one") nextIdx = pos;
  else if (pos + 1 < queue.length) nextIdx = pos + 1;
  else if (repeat === "all") nextIdx = 0;

  if (nextIdx < 0 || nextIdx >= queue.length) return null;
  const item = queue[nextIdx]?.track ?? queue[nextIdx] ?? null;
  const cat = catalogIdFromItem(item);
  if (!cat) return null;
  return { rawId: String(item?.id ?? cat), catalogId: cat, item };
}

export interface CiderAutomixInfo {
  itemId: string;
  nextItemId: string;
  currentStartMs: number | null;
  nextStartMs: number | null;
  bpmMatchRequired: boolean;
}

export function ciderAutomixInfo(): CiderAutomixInfo | null {
  const storeInfo = appleMusicStore()?.automixInfo;
  if (storeInfo && typeof storeInfo === "object") {
    return {
      itemId: String(storeInfo.itemId ?? storeInfo.itemID ?? ""),
      nextItemId: String(storeInfo.nextItemId ?? storeInfo.nextItemID ?? ""),
      currentStartMs: Number.isFinite(Number(storeInfo.currentStartMs ?? storeInfo.currentStart))
        ? Number(storeInfo.currentStartMs ?? storeInfo.currentStart)
        : null,
      nextStartMs: Number.isFinite(Number(storeInfo.nextStartMs ?? storeInfo.nextStart))
        ? Number(storeInfo.nextStartMs ?? storeInfo.nextStart)
        : null,
      bpmMatchRequired: Boolean(storeInfo.bpmMatchRequired),
    };
  }
  const pInfo = ciderPlayer()?.autoMixInfo;
  if (pInfo && typeof pInfo === "object") {
    return {
      itemId: String(pInfo.itemID ?? pInfo.itemId ?? ""),
      nextItemId: String(pInfo.nextItemID ?? pInfo.nextItemId ?? ""),
      currentStartMs: Number.isFinite(Number(pInfo.currentStart)) ? Number(pInfo.currentStart) : null,
      nextStartMs: Number.isFinite(Number(pInfo.nextStart)) ? Number(pInfo.nextStart) : null,
      bpmMatchRequired: Boolean(pInfo.bpmMatchRequired),
    };
  }
  return null;
}

export function notify(title: string, subtitle?: string): void {
  try {
    (globalThis as any).__PLUGINSYS__?.Notifications?.notify?.({ title, subtitle });
  } catch {
    // Notifications are best-effort.
  }
}

/**
 * Where Cider sends its audio, as chosen in its volume menu's Output list.
 * - `host`: Cider 4 for Windows renders through its own WASAPI host (`audio.hostAudioCapture.mode`
 *   "capture" or "exclusive"); `endpointId` is a WASAPI endpoint ID, "" for the default device.
 * - `browser`: Chromium plays it; `deviceId` is a Chromium media device ID ("default" or a hash).
 */
export type CiderOutput =
  | { kind: "host"; exclusive: boolean; endpointId: string }
  | { kind: "browser"; deviceId: string };

export function ciderOutput(): CiderOutput {
  const mode = ciderSetting<string>("audio.hostAudioCapture.mode") ?? "off";
  if (mode !== "off") {
    const id = ciderSetting<string>("audio.hostAudioCapture.deviceId") ?? "";
    return { kind: "host", exclusive: mode === "exclusive", endpointId: id === "default" ? "" : id };
  }
  return { kind: "browser", deviceId: ciderSetting<string>("audio.deviceOutput") || "default" };
}

/** The label Chromium shows for an audio output device ID, which is the device's Windows name. */
export async function browserOutputLabel(deviceId: string): Promise<string | null> {
  try {
    const devices = await navigator.mediaDevices.enumerateDevices();
    return devices.find((d) => d.kind === "audiooutput" && d.deviceId === deviceId)?.label || null;
  } catch {
    return null;
  }
}

/** Opens `url` in the system browser. A plain link or `window.open` stays inside Cider's WebView. */
export function openExternal(url: string): void {
  const host = (globalThis as any).chrome?.webview?.hostObjects?.windowControls;
  if (host?.OpenInBrowser) {
    Promise.resolve(host.OpenInBrowser(url)).catch(() => window.open(url, "_blank"));
    return;
  }
  window.open(url, "_blank");
}

export interface CurrentTrackInfo {
  trackId: string;
  title: string;
  artist: string;
  album: string;
  albumId: string | null;
  isLibraryAlbum: boolean;
}

export function currentTrackInfo(): CurrentTrackInfo | null {
  const item = appleMusicStore()?.nowPlayingItem as AnyRecord | null;
  if (!item) return null;
  const params = item.attributes?.playParams;
  const id = String(
    params?.catalogId ?? item.relationships?.catalog?.data?.[0]?.id ?? params?.id ?? item.id ?? ""
  ).trim();
  if (!id || id.startsWith("i.")) return null;

  const relAlbum = item.relationships?.albums?.data?.[0];
  const rawAlbumId = String(relAlbum?.id ?? params?.albumId ?? "").trim();
  const albumId = rawAlbumId || null;
  const isLibraryAlbum = Boolean(
    albumId && (albumId.startsWith("l.") || relAlbum?.type === "library-albums")
  );

  return {
    trackId: id,
    title: String(item.attributes?.name ?? "Unknown Track"),
    artist: String(item.attributes?.artistName ?? ""),
    album: String(item.attributes?.albumName ?? ""),
    albumId,
    isLibraryAlbum,
  };
}

export function extractCatalogTrack(item: AnyRecord): EnqueueTrackPayload | null {
  if (!item || typeof item !== "object") return null;
  if (typeof item.type === "string" && item.type.includes("music-video")) return null;
  const params = item.attributes?.playParams;
  const relCatalogId = item.relationships?.catalog?.data?.[0]?.id;
  const directId = item.type === "library-songs" ? undefined : params?.id ?? item.id;
  const candidate = String(params?.catalogId ?? relCatalogId ?? directId ?? "").trim();
  if (!candidate || candidate.startsWith("i.")) return null;
  return {
    track_id: candidate,
    title: typeof item.attributes?.name === "string" ? item.attributes.name : undefined,
    artist: typeof item.attributes?.artistName === "string" ? item.attributes.artistName : undefined,
    album: typeof item.attributes?.albumName === "string" ? item.attributes.albumName : undefined,
  };
}

async function fetchPaginatedV3Tracks(
  startPath: string,
  baseParams: Record<string, string | number>,
  onProgress?: (found: number) => void
): Promise<EnqueueTrackPayload[]> {
  const tracks: EnqueueTrackPayload[] = [];
  const seen = new Set<string>();
  let offset = 0;
  const limit = 100;

  while (true) {
    const resp: any = await v3<any>(startPath, { ...baseParams, limit, offset });
    const body = resp?.data?.data ? resp.data : resp;
    const items: AnyRecord[] = Array.isArray(body?.data) ? body.data : [];
    for (const item of items) {
      const parsed = extractCatalogTrack(item);
      if (parsed && !seen.has(parsed.track_id)) {
        seen.add(parsed.track_id);
        tracks.push(parsed);
      }
    }
    onProgress?.(tracks.length);

    if (!body?.next || items.length === 0) break;
    const nextMatch = typeof body.next === "string" ? /[?&]offset=(\d+)/.exec(body.next) : null;
    if (nextMatch) {
      const nextOffset = Number(nextMatch[1]);
      if (!Number.isFinite(nextOffset) || nextOffset <= offset) break;
      offset = nextOffset;
    } else {
      offset += items.length;
    }
  }

  return tracks;
}

export async function fetchLibraryTracksViaCider(
  onProgress?: (found: number) => void
): Promise<EnqueueTrackPayload[]> {
  return fetchPaginatedV3Tracks("/v1/me/library/songs", { include: "catalog" }, onProgress);
}

export async function fetchResourceTracksViaCider(
  kind: "album" | "playlist",
  id: string,
  isLibrary: boolean,
  storefront?: string
): Promise<EnqueueTrackPayload[]> {
  const sf = storefront || ciderStorefront() || "us";
  const path = isLibrary
    ? `/v1/me/library/${kind}s/${encodeURIComponent(id)}/tracks`
    : `/v1/catalog/${sf}/${kind}s/${encodeURIComponent(id)}/tracks`;
  return fetchPaginatedV3Tracks(path, isLibrary ? { include: "catalog" } : {});
}

export type ContainerType = "albums" | "library-albums" | "playlists" | "library-playlists";

export interface ContainerRef {
  type: ContainerType;
  id: string;
}

const CONTAINER_ROUTE_TYPES: Record<string, ContainerType> = {
  album: "albums",
  "library-album": "library-albums",
  playlist: "playlists",
  "library-playlist": "library-playlists",
};

/** The album or playlist shown in the active tab, from Cider's tab router path
 *  (`/am/container/<album|library-album|playlist|library-playlist>/<id>?…`). */
export function currentContainer(): ContainerRef | null {
  let path = "";
  try {
    path = String(ciderApp()?.PodRouter?.()?.currentPath ?? "");
  } catch {
    return null;
  }
  const m = /^\/am\/container\/([a-z-]+)\/([^/?#]+)/.exec(path);
  const type = m && CONTAINER_ROUTE_TYPES[m[1]];
  return type ? { type, id: decodeURIComponent(m[2]) } : null;
}

/** Apple's `audioTraits` for an album ("lossless", "hi-res-lossless", "atmos", …). Playlists
 *  carry none, so they resolve to an empty list. */
export async function fetchContainerAudioTraits(ref: ContainerRef): Promise<string[]> {
  if (ref.type !== "albums" && ref.type !== "library-albums") return [];
  const sf = ciderStorefront() || "us";
  const isLibrary = ref.type === "library-albums";
  const path = isLibrary
    ? `/v1/me/library/albums/${encodeURIComponent(ref.id)}`
    : `/v1/catalog/${sf}/albums/${encodeURIComponent(ref.id)}`;
  const resp: any = await v3<any>(path, isLibrary ? { include: "catalog" } : {});
  const body = resp?.data?.data ? resp.data : resp;
  const item = body?.data?.[0];
  const attrs = isLibrary ? item?.relationships?.catalog?.data?.[0]?.attributes : item?.attributes;
  return Array.isArray(attrs?.audioTraits) ? attrs.audioTraits.map(String) : [];
}

/** Catalog song IDs for library song IDs (`i.…`), for songs that have one. */
export async function resolveLibraryCatalogIds(ids: string[]): Promise<Map<string, string>> {
  const out = new Map<string, string>();
  for (let i = 0; i < ids.length; i += 100) {
    const chunk = ids.slice(i, i + 100);
    const resp: any = await v3<any>("/v1/me/library/songs", { ids: chunk.join(","), include: "catalog" });
    const body = resp?.data?.data ? resp.data : resp;
    for (const item of Array.isArray(body?.data) ? body.data : []) {
      const catalog = extractCatalogTrack(item);
      if (catalog && typeof item.id === "string") out.set(item.id, catalog.track_id);
    }
  }
  return out;
}

/** Catalog song IDs of an album or playlist, in order. */
export async function containerCatalogTrackIds(ref: ContainerRef): Promise<string[]> {
  const kind = ref.type.includes("album") ? "album" : "playlist";
  const isLibrary = ref.type.startsWith("library-");
  const tracks = await fetchResourceTracksViaCider(kind, ref.id, isLibrary);
  return tracks.map((t) => t.track_id);
}

/** Lists the user's Apple Music library playlists via Cider's v3 API. */
export async function fetchLibraryPlaylistsViaCider(): Promise<Array<{ id: string; name: string }>> {
  const out: Array<{ id: string; name: string }> = [];
  const seen = new Set<string>();
  let offset = 0;
  const limit = 100;
  while (true) {
    const resp: any = await v3<any>("/v1/me/library/playlists", { limit, offset });
    const body = resp?.data?.data ? resp.data : resp;
    const items: AnyRecord[] = Array.isArray(body?.data) ? body.data : [];
    for (const item of items) {
      const id = String(item?.id ?? "").trim();
      if (!id || seen.has(id)) continue;
      seen.add(id);
      const name = String(item?.attributes?.name ?? id).trim() || id;
      out.push({ id, name });
    }
    if (!body?.next || items.length === 0) break;
    const nextMatch = typeof body.next === "string" ? /[?&]offset=(\d+)/.exec(body.next) : null;
    if (nextMatch) {
      const nextOffset = Number(nextMatch[1]);
      if (!Number.isFinite(nextOffset) || nextOffset <= offset) break;
      offset = nextOffset;
    } else {
      offset += items.length;
    }
  }
  return out;
}

export interface CiderLyricWord {
  text: string;
  start: number;
  end: number;
  /** The word's syllables, when they are timed one by one. */
  words: CiderLyricWord[];
  empty: boolean;
}

/** A line as Cider's lyric views take it. Times are in seconds. */
export interface CiderLyricLine extends CiderLyricWord {
  isBackground?: boolean;
  isDuet?: boolean;
}

/** Cider's lyrics cache, which every lyric view reads. It exists once a view has been open. */
function lyricStore(): AnyRecord | null {
  return piniaStore("lyric-store");
}

function lrcTime(seconds: number): string {
  const cs = Math.round(seconds * 100);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(Math.floor(cs / 6000))}:${pad(Math.floor(cs / 100) % 60)}.${pad(cs % 100)}`;
}

/** What Cider settled on for a song's lyrics, or null if it hasn't looked or found nothing. */
export function ciderLyrics(songId: string): {
  wordTimed: boolean;
  /** They show a second singer on the other side. */
  duet: boolean;
  preference: string;
  text: string;
  /** The lines with their times as LRC, if Cider has them. */
  lrc: string | null;
  /** The TTML they came from. Musixmatch's have none. */
  ttml: string | null;
} | null {
  const decision = lyricStore()?.decisions?.[songId];
  if (!decision) return null;
  const entry = lyricStore()?.getLyrics?.(songId);
  const lines = ((entry?.lyrics ?? []) as AnyRecord[])
    .filter((l) => !l.isCredit && l.text)
    .map((l) => ({ text: String(l.text).trim(), start: Number(l.start), duet: l.isDuet === true }));
  // LRC readers sort lines by their time, so times that are missing or out of order would jumble them.
  const inOrder = lines.every((l, i) => l.start >= (lines[i - 1]?.start ?? 0));
  return {
    wordTimed: decision.timingType === "Word",
    duet: lines.some((l) => l.duet),
    preference: String(decision.pref),
    text: lines.map((l) => l.text).join("\n"),
    lrc: decision.timingType !== "None" && inOrder ? lines.map((l) => `[${lrcTime(l.start)}]${l.text}`).join("\n") : null,
    ttml: typeof entry?.ttml === "string" && entry.ttml ? entry.ttml : null,
  };
}

/**
 * Calls `listener` whenever Cider's search for a song's lyrics ends, unless the user picked their source
 * by hand. `preference` is the source Cider was set to use.
 */
export function onCiderLyrics(listener: (songId: string, preference: string) => void) {
  const attach = (store: AnyRecord) => {
    store.$onAction(({ name, args }: { name: string; args: any[] }) => {
      if (name === "addLyrics" && !args[1]?.pick) {
        listener(String(args[0].songId), String(args[1]?.pref ?? "auto"));
      } else if (name === "recordMiss" && !args[2]?.pick) {
        listener(String(args[0]), String(args[2]?.pref ?? "auto"));
      }
    }, true);
  };
  const existing = lyricStore();
  if (existing) attach(existing);
  // Runs for every store Cider creates from now on.
  else ciderApp()?.store?.use?.(({ store }: { store: AnyRecord }) => void (store.$id === "lyric-store" && attach(store)));
}

/** Puts word-by-word lyrics in place of a song's other ones and has open lyric views reload. */
export function showTimedLyrics(
  songId: string,
  preference: string,
  lyrics: { ttml: string; lines: CiderLyricLine[]; language: string | null; credit: string }
) {
  const store = lyricStore();
  if (typeof store?.addLyrics !== "function") return;
  // Cider turns down lyrics from another source once it has settled on timed ones.
  delete store.decisions?.[songId];
  store.addLyrics(
    {
      songId,
      lyrics: lyrics.lines,
      writers: [],
      ttml: lyrics.ttml,
      requestedTiming: "Word",
      // Cider only knows its own sources; "User" is the one that shows who the lyrics are from.
      info: {
        provider: "User",
        timingType: "Word",
        language: lyrics.language ?? undefined,
        contributorName: lyrics.credit,
      },
    },
    { pref: preference, pick: true, retryable: [] }
  );
  store.refreshTrackId = songId;
  store.refreshNonce++;
}

/** The language a song is sung in, if it is the one playing. */
export function currentAudioLocale(songId: string): string | null {
  if (currentTrackInfo()?.trackId !== songId) return null;
  const locale = appleMusicStore()?.nowPlayingItem?.attributes?.audioLocale;
  return typeof locale === "string" && locale ? locale : null;
}

/** The Apple Music song with this exact title and artist, on `album` if several match. */
export async function findCatalogSong(title: string, artist: string, album?: string): Promise<EnqueueTrackPayload | null> {
  const sf = ciderStorefront() || "us";
  const resp: any = await v3<any>(`/v1/catalog/${sf}/search`, { term: `${title} ${artist}`, types: "songs", limit: 25 });
  const results = resp?.data?.results ?? resp?.results;
  const songs = ((results?.songs?.data ?? []) as AnyRecord[]).filter(
    (s) => s.attributes?.name === title && s.attributes?.artistName === artist
  );
  const song = songs.find((s) => s.attributes?.albumName === album) ?? songs[0];
  return song ? extractCatalogTrack(song) : null;
}
