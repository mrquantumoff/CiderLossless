import { reactive } from "vue";

export type AtmosRoutingMode =
  | "auto"
  | "always-cider-when-atmos-on"
  | "force-lossless"
  | "force-cider";

export type AudioPipelineMode = "auto" | "cider-audio" | "direct";

/**
 * Where direct playback goes. `cider` mirrors Cider's own output on Windows; on Linux it means the
 * system output, because the sound server routes the stream.
 */
export type OutputChoice = "cider" | "system" | "wasapi-exclusive" | "asio" | "alsa-exclusive";

/** The engine's `output_mode` setting. */
export type EngineOutputMode = "system" | "wasapi_exclusive" | "asio" | "alsa_exclusive";

/** Plugin-only preferences, stored by Cider. Engine settings live in the engine. */
export interface PluginSettings {
  engineUrl: string;
  atmosMode: AtmosRoutingMode;
  audioPipeline: AudioPipelineMode;
  showQualityBadge: boolean;
  /** Bit depth / sample rate (e.g. "24/44.1") inside the quality badge. */
  showFormatInfo: boolean;
  checkForUpdates: boolean;
  outputMode: OutputChoice;
  /** WASAPI endpoint ID, ASIO driver name or ALSA device for the explicit output modes; empty for the default. */
  outputDevice: string;
}

export const defaultSettings: PluginSettings = {
  engineUrl: "http://127.0.0.1:10769",
  atmosMode: "auto",
  audioPipeline: "auto",
  showQualityBadge: true,
  showFormatInfo: true,
  checkForUpdates: true,
  outputMode: "cider",
  outputDevice: "",
};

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

export interface LibsFetchStatus {
  state: "idle" | "running" | "done" | "failed";
  message: string | null;
}

export type DownloadFormat = "flac" | "wav";

export type DownloadItemStatus =
  | "queued"
  | "downloading"
  | "encoding"
  | "tagging"
  | "completed"
  | "skipped"
  | "failed"
  | "cancelled";

export type LyricsStatus = "pending" | "downloaded" | "none" | "disabled" | "failed";

export interface EngineSettings {
  storefront: string;
  language: string;
  hi_res: boolean;
  max_cache_mb: number;
  download_dir: string;
  download_format: DownloadFormat;
  flac_compression_level: number;
  download_lyrics: boolean;
  download_tos_acknowledged: boolean;
  max_parallel_downloads: number;
  use_ffmpeg_for_flac: boolean;
  output_mode: EngineOutputMode;
  output_device: string;
  /** Minutes between background checks of synced playlists (0 = manual only). */
  playlist_sync_interval_mins?: number;
  clean_downloads?: boolean;
  /** Soloveyko models that time lyrics: the main one, then second opinions. Empty for the best installed one. */
  lyrics_aligners?: string[];
  /** Soloveyko model that separates the vocals; "" for the best installed one, "none" for the full mix. */
  lyrics_separator?: string;
  /** Mark who performs each line after timing the lyrics of a song by two artists. */
  lyrics_singers?: boolean;
  /** Reported by the engine: whether `ffmpeg` is on its PATH. */
  ffmpeg_available?: boolean;
  /** Reported by the engine: it can download FFmpeg itself (Windows). */
  ffmpeg_downloadable?: boolean;
  ffmpeg_fetch?: LibsFetchStatus;
  /** Reported by the engine: Soloveyko is installed. */
  soloveyko_available?: boolean;
}

export interface LyricModel {
  id: string;
  name: string;
}

/** Soloveyko's downloaded models, the best for this computer first. */
export interface LyricModels {
  aligners: LyricModel[];
  separators: LyricModel[];
  /** Whether Soloveyko can tell two singers apart: not at all, after downloading a model, or now. */
  singers: "unsupported" | "needs-model" | "ready";
}

export const MAX_PARALLEL_DOWNLOADS = 8;

export interface DownloadJobSnapshot {
  id: string;
  track_id: string;
  /** The ID the job was requested with (library `i.…` IDs stay here after resolving). */
  source_id: string;
  /** `albums:<id>`, `library-playlists:<id>`, … when queued from an album or playlist. */
  group: string | null;
  /** The folder chosen for this download, when it isn't the one from the settings. */
  folder?: string | null;
  title: string | null;
  artist: string | null;
  album: string | null;
  status: DownloadItemStatus;
  stage: string | null;
  progress_pct: number;
  bytes_downloaded: number;
  total_bytes: number | null;
  format: string | null;
  sample_rate: number | null;
  bit_depth: number | null;
  output_path: string | null;
  lyrics_status: LyricsStatus;
  error: string | null;
}

export interface DownloadSummary {
  state: "idle" | "scanning" | "downloading" | "paused" | string;
  paused: boolean;
  scan_message: string | null;
  scan_error: string | null;
  scan_found: number;
  total: number;
  queued: number;
  completed: number;
  skipped: number;
  failed: number;
  cancelled: number;
  active: DownloadJobSnapshot | null;
  active_items: DownloadJobSnapshot[];
  max_parallel: number;
  groups: DownloadGroupProgress[];
  /** A few failed jobs, most recently queued first. */
  failures?: FailureNote[];
}

export interface FailureNote {
  title: string | null;
  error: string;
}

export interface DownloadGroupProgress {
  id: string;
  total: number;
  done: number;
  failed: number;
  cancelled: number;
  active: number;
  queued: number;
  progress_pct: number;
  failures?: FailureNote[];
}

export interface DownloadLookupItem {
  id: string;
  job_id: string;
  status: DownloadItemStatus;
  progress_pct: number;
  error?: string | null;
}

export interface DownloadsPage {
  summary: DownloadSummary;
  items: DownloadJobSnapshot[];
  total_items: number;
}

export interface SyncedPlaylistView {
  id: string;
  is_library: boolean;
  name: string;
  track_count: number;
  initialized: boolean;
  last_synced_at_ms: number | null;
  last_error: string | null;
}

export interface PlaylistSyncStatus {
  syncing: boolean;
  message: string | null;
  last_synced_at_ms: number | null;
  last_added: number;
  last_removed: number;
  last_error: string | null;
  playlists: SyncedPlaylistView[];
  /** The engine is looking for downloads that are in no playlist and not in the library. */
  cleaning?: boolean;
  last_cleaned_at_ms?: number | null;
  /** How many songs the last cleaning deleted. */
  last_cleaned?: number;
  /** Why automatic cleaning deleted nothing. */
  clean_error?: string | null;
}

/** A downloaded song that is in no playlist and not in the library. */
export interface UnusedSong {
  id: string;
  title: string | null;
  artist: string | null;
  album: string | null;
  bytes: number;
}

export interface UnusedSongs {
  songs: UnusedSong[];
  /** Files like them that the engine may not have written. It keeps them. */
  foreign: number;
}

export interface LibraryPlaylistInfo {
  id: string;
  name: string;
}

export const emptyPlaylistSyncStatus: PlaylistSyncStatus = {
  syncing: false,
  message: null,
  last_synced_at_ms: null,
  last_added: 0,
  last_removed: 0,
  last_error: null,
  playlists: [],
};

export const emptyDownloadSummary: DownloadSummary = {
  state: "idle",
  paused: false,
  scan_message: null,
  scan_error: null,
  scan_found: 0,
  total: 0,
  queued: 0,
  completed: 0,
  skipped: 0,
  failed: 0,
  cancelled: 0,
  active: null,
  active_items: [],
  max_parallel: 1,
  groups: [],
  failures: [],
};

/** What Soloveyko is doing, counted since its queue was last empty. */
export interface LyricSyncStatus {
  current: { track_id: string; title: string; stage: string; progress: number } | null;
  /** Songs still to do, including the current one. */
  remaining: number;
  synced: number;
  failed: number;
  last_synced: string | null;
  failures: FailureNote[];
}

export const emptyLyricSyncStatus: LyricSyncStatus = {
  current: null,
  remaining: 0,
  synced: 0,
  failed: 0,
  last_synced: null,
  failures: [],
};

export interface CacheUsage {
  tracks: number;
  bytes: number;
  max_bytes: number;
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
  /** Playing a downloaded FLAC/WAV from the download folder. */
  local_file?: boolean;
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
  normalization: { enabled: boolean; target_lufs: number; gain_db: number | null };
  output?: OutputInfo | null;
  sampled_at_ms: number;
  /** The track that will follow without a gap, once the engine has it ready. */
  next_track_id?: string | null;
  /** In a play reply: the engine had already joined the track to the last one and kept playing. */
  continued?: boolean;
  /** Exclusive output was asked for, but another app holds the device exclusively. */
  output_busy?: boolean;
}

export interface OutputDevice {
  id: string;
  name: string;
  is_default: boolean;
}

export interface OutputDevices {
  wasapi: OutputDevice[];
  asio: OutputDevice[];
  alsa: OutputDevice[];
}

/** What the sound server does with the engine's stream; see engine/src/output.rs. */
export interface OutputInfo {
  device: string;
  sample_rate: number;
  format: string;
  bit_perfect: boolean;
  reasons: string[];
}

export interface RoutingDecision {
  route: "lossless" | "cider";
  reason: string;
}

/** Live state when lossless audio is routed through Cider's Web Audio pipeline. */
export interface WebAudioState {
  active: boolean;
  trackId: string | null;
  format: AudioFormatInfo | null;
  contextSampleRateHz: number | null;
  activeFeatures: string[];
  nextTrackId: string | null;
  nextReady: boolean;
  transitionMode: "automix" | "crossfade" | "gapless" | null;
}

export const emptyWebAudioState: WebAudioState = {
  active: false,
  trackId: null,
  format: null,
  contextSampleRateHz: null,
  activeFeatures: [],
  nextTrackId: null,
  nextReady: false,
  transitionMode: null,
};

/** What the quality badge and details popover show. */
export interface DisplayQuality {
  kind: "hi-res" | "lossless" | "atmos" | "aac" | "none";
  label: string;
  /** e.g. "ALAC · 24-bit · 96 kHz · 4,212 kbps" */
  detail: string;
  source: "engine" | "cider";
  codec: string | null;
  sampleRateHz: number | null;
  bitDepth: number | null;
  bitrateKbps: number | null;
  channels: number | null;
  isAppleDigitalMaster: boolean;
  cached: boolean;
  localFile: boolean;
}

export const emptyQuality: DisplayQuality = {
  kind: "none",
  label: "",
  detail: "",
  source: "cider",
  codec: null,
  sampleRateHz: null,
  bitDepth: null,
  bitrateKbps: null,
  channels: null,
  isAppleDigitalMaster: false,
  cached: false,
  localFile: false,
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
  libsFetch: { state: "idle", message: null } as LibsFetchStatus,
  engineSettings: null as EngineSettings | null,
  playback: null as PlaybackSnapshot | null,
  downloads: { ...emptyDownloadSummary } as DownloadSummary,
  playlistSync: { ...emptyPlaylistSyncStatus } as PlaylistSyncStatus,
  /** What the user is cleaning up. Kept here so that it outlives the Downloads panel. */
  cleanUp: { running: null as "check" | "delete" | null, unused: null as UnusedSongs | null, error: "" },
  lyricSync: { ...emptyLyricSyncStatus } as LyricSyncStatus,
  routing: { route: "cider", reason: "Idle" } as RoutingDecision,
  webAudio: { ...emptyWebAudioState } as WebAudioState,
  quality: { ...emptyQuality } as DisplayQuality,
  lastBridgeError: null as string | null,
  /** Loudness gain mirrored from Cider's player, when available. */
  ciderLoudness: null as { enabled: boolean; targetLufs: number; gainDb: number } | null,
  /** A newer release. `installerUrl` is the Windows setup.exe asset, when the release has one. */
  update: null as { version: string; url: string; installerUrl: string | null } | null,
  /** The exclusive output device was held by another app; lossless goes through Cider's pipeline. */
  outputBusy: false,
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

export function formatBytes(bytes: number): string {
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  if (bytes < 1024 ** 3) return `${(bytes / 1024 ** 2).toFixed(0)} MB`;
  return `${(bytes / 1024 ** 3).toFixed(1)} GB`;
}
