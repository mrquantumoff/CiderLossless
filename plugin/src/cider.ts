// The one place that touches Cider internals. Everything here was checked against Cider
// 4.0.x at runtime; keep host lookups in this file so a Cider update breaks one module.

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

/**
 * Cider's playback clock in ms; lyrics and the scrubber follow it. The audio element's
 * clock is precise, while the store's `currentTime` only updates a few times a second.
 */
export function ciderPositionMs(): number {
  const el = ciderAudioElement();
  const t = el && Number.isFinite(el.currentTime) ? el.currentTime : Number(appleMusicStore()?.currentTime);
  return Number.isFinite(t) ? t * 1000 : 0;
}

export function isCiderPlaying(): boolean {
  return appleMusicStore()?.isPlaying === true;
}

let internalSeek = false;
let lastUserSeekAt = 0;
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

/**
 * When the user last seeked through Cider (scrubber, lyrics, remote API). Cider's player also
 * moves its own clock (e.g. skipping ahead after a stall); those don't go through the store's
 * seek actions, so they are not counted and the engine doesn't follow them.
 */
export function lastUserSeekTime(): number {
  const store = appleMusicStore();
  if (store && typeof store.$onAction === "function" && !watchedStores.has(store)) {
    watchedStores.add(store);
    store.$onAction(({ name }: { name: string }) => {
      if (!internalSeek && /seek/i.test(name)) lastUserSeekAt = Date.now();
    });
  }
  return lastUserSeekAt;
}

export function ciderAudioElement(): HTMLAudioElement | null {
  const el = appleMusicStore()?.audioElement;
  return el instanceof HTMLAudioElement ? el : null;
}

export function notify(title: string, subtitle?: string): void {
  try {
    (globalThis as any).__PLUGINSYS__?.Notifications?.notify?.({ title, subtitle });
  } catch {
    // Notifications are best-effort.
  }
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
