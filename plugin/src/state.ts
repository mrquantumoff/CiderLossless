import { reactive } from "vue";

export type AtmosRoutingMode =
  | "auto"
  | "always-cider-when-atmos-on"
  | "force-lossless"
  | "force-cider";

export interface PluginSettings {
  engineUrl: string;
  storefront: string;
  hiRes: boolean;
  atmosMode: AtmosRoutingMode;
  showPlayerBadge: boolean;
}

export interface PendingChallenge {
  kind: string;
  title: string;
  buttons: string[];
}

export interface DrmStatus {
  state: "missing_libs" | "signed_out" | "signing_in" | "waiting_challenge" | "ready" | "error";
  fairplay_ready: boolean;
  libs_present: boolean;
  account_hint: string | null;
  last_error: string | null;
  pending_challenge: PendingChallenge | null;
}

export interface AudioFormatInfo {
  codec: string;
  tier: string;
  sample_rate: number;
  bit_depth: number;
  bitrate_kbps: number;
  channels: number;
  is_hi_res: boolean;
  is_apple_digital_master: boolean;
  cached: boolean;
}

export interface PlaybackSnapshot {
  state: string;
  track_id: string | null;
  title: string | null;
  artist: string | null;
  album: string | null;
  artwork_url: string | null;
  duration_ms: number;
  position_ms: number;
  volume: number;
  muted: boolean;
  format: AudioFormatInfo | null;
  error: string | null;
}

export interface RoutingDecision {
  route: "lossless" | "cider";
  reason: string;
  atmosEnabled: boolean;
  trackHasAtmos: boolean;
}

export interface DisplayQuality {
  source: "lossless" | "cider-atmos" | "cider-aac" | "idle";
  badgeLabel: string;
  detailLine: string;
  codec: string;
  tier: string;
  sampleRateHz: number | null;
  bitDepth: number | null;
  bitrateKbps: number | null;
  channels: number | null;
  isHiRes: boolean;
  isAtmos: boolean;
  isAppleDigitalMaster: boolean;
  cached: boolean;
}

export const defaultSettings: PluginSettings = {
  engineUrl: "http://127.0.0.1:10769",
  storefront: "us",
  hiRes: true,
  atmosMode: "auto",
  showPlayerBadge: true,
};

export const losslessState = reactive({
  connected: false,
  engineVersion: "",
  drm: {
    state: "signed_out",
    fairplay_ready: false,
    libs_present: false,
    account_hint: null,
    last_error: null,
    pending_challenge: null,
  } as DrmStatus,
  playback: {
    state: "idle",
    track_id: null,
    title: null,
    artist: null,
    album: null,
    artwork_url: null,
    duration_ms: 0,
    position_ms: 0,
    volume: 100,
    muted: false,
    format: null,
    error: null,
  } as PlaybackSnapshot,
  routing: {
    route: "cider",
    reason: "Idle",
    atmosEnabled: false,
    trackHasAtmos: false,
  } as RoutingDecision,
  quality: {
    source: "idle",
    badgeLabel: "LOSSLESS",
    detailLine: "Waiting for playback",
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
  } as DisplayQuality,
  lastBridgeError: null as string | null,
});

export function formatSampleRate(hz: number | null): string {
  if (!hz || hz <= 0) return "";
  const khz = hz / 1000;
  return Number.isInteger(khz) ? `${khz} kHz` : `${khz.toFixed(1)} kHz`;
}

export function formatBitrate(kbps: number | null): string {
  if (!kbps || kbps <= 0) return "";
  return `${kbps.toLocaleString()} kbps`;
}
