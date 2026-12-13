// The one place that touches Cider internals. Everything here was checked against Cider
// 4.0.x at runtime; keep host lookups in this file so a Cider update breaks one module.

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
