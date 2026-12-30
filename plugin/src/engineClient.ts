import {
  AudioFormatInfo,
  CacheUsage,
  DownloadItemStatus,
  DownloadLookupItem,
  DownloadsPage,
  DownloadSummary,
  DrmStatus,
  EngineSettings,
  LibraryPlaylistInfo,
  OutputDevices,
  LibsFetchStatus,
  LyricModels,
  LyricSyncStatus,
  losslessState,
  PlaybackSnapshot,
  PlaylistSyncStatus,
  UnusedSongs,
} from "./state";

export interface PlayTrackPayload {
  track_id: string;
  storefront?: string;
  start_ms?: number;
}

export interface PrepareStreamPayload {
  track_id: string;
  storefront?: string;
  hi_res?: boolean;
}

export interface PreparedStreamInfo {
  stream_id: string;
  stream_url: string;
  content_type: string;
  track_id: string;
  title: string | null;
  artist: string | null;
  album: string | null;
  artwork_url: string | null;
  duration_ms: number;
  format: AudioFormatInfo;
}

export interface EnqueueTrackPayload {
  track_id: string;
  title?: string;
  artist?: string;
  album?: string;
}

export interface SyncLyricsPayload {
  track_id: string;
  title: string;
  artist: string;
  album: string;
  storefront?: string;
  /** The lyrics Cider shows, used if Apple Music has none. */
  lyrics?: string;
  /** The same lyrics as LRC, if Cider has a time for each line. */
  lrc?: string;
  /** The TTML they came from, if they are timed word by word. */
  timed_ttml?: string;
  /** Mark which of two singers or rappers performs each line. */
  singers?: boolean;
}

export interface PickFolderResult {
  cancelled: boolean;
  path: string | null;
  settings: EngineSettings | null;
}

export class EngineError extends Error {
  constructor(
    message: string,
    public readonly status: number,
    public readonly code?: string
  ) {
    super(message);
    this.name = "EngineError";
  }
}

interface StateEvent {
  drm?: DrmStatus;
  playback?: PlaybackSnapshot;
  libs_fetch?: LibsFetchStatus;
  downloads?: DownloadSummary;
  playlist_sync?: PlaylistSyncStatus;
  lyric_sync?: LyricSyncStatus;
}

export class EngineClient {
  private baseUrl: string;
  private eventSource: EventSource | null = null;
  private reconnectTimer: number | null = null;
  private onStateUpdate?: () => void;

  constructor(baseUrl: string, onStateUpdate?: () => void) {
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    this.onStateUpdate = onStateUpdate;
  }

  setBaseUrl(url: string) {
    const normalized = url.replace(/\/+$/, "");
    if (normalized === this.baseUrl) return;
    this.baseUrl = normalized;
    this.connectEvents();
  }

  /**
   * The event stream doubles as Cider's presence signal: the engine stops playback
   * a few seconds after the last stream closes, so music ends when Cider quits.
   */
  connectEvents() {
    this.disconnectEvents();
    const es = new EventSource(`${this.baseUrl}/api/v1/events`);
    this.eventSource = es;

    es.addEventListener("open", () => {
      losslessState.connected = true;
      this.refreshInfo().catch(() => {});
    });

    es.addEventListener("state", (evt: MessageEvent) => {
      let data: StateEvent;
      try {
        data = JSON.parse(evt.data);
      } catch {
        return;
      }
      losslessState.connected = true;
      if (data.drm) losslessState.drm = data.drm;
      if (data.playback) losslessState.playback = data.playback;
      if (data.libs_fetch) losslessState.libsFetch = data.libs_fetch;
      if (data.downloads) losslessState.downloads = data.downloads;
      if (data.playlist_sync) losslessState.playlistSync = data.playlist_sync;
      if (data.lyric_sync) losslessState.lyricSync = data.lyric_sync;
      this.onStateUpdate?.();
    });

    es.addEventListener("error", () => {
      losslessState.connected = false;
      this.disconnectEvents();
      this.reconnectTimer = window.setTimeout(() => this.connectEvents(), 3000);
      this.onStateUpdate?.();
    });
  }

  disconnectEvents() {
    if (this.reconnectTimer !== null) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.eventSource?.close();
    this.eventSource = null;
  }

  private async request<T>(path: string, init?: RequestInit): Promise<T> {
    const resp = await fetch(`${this.baseUrl}${path}`, {
      ...init,
      headers: { "Content-Type": "application/json", ...(init?.headers ?? {}) },
    });
    if (!resp.ok) {
      let msg = `HTTP ${resp.status}`;
      let code: string | undefined;
      try {
        const body = (await resp.json()) as { error?: string; code?: string };
        if (body.error) msg = body.error;
        if (body.code) code = body.code;
      } catch {
        // keep the status text
      }
      throw new EngineError(msg, resp.status, code);
    }
    return (await resp.json()) as T;
  }

  private post<T>(path: string, body?: unknown): Promise<T> {
    return this.request<T>(path, { method: "POST", body: body === undefined ? undefined : JSON.stringify(body) });
  }

  async refreshInfo(): Promise<void> {
    const res = await this.request<{
      version: string;
      drm: DrmStatus;
      playback: PlaybackSnapshot;
      libs_fetch: LibsFetchStatus;
      downloads?: DownloadSummary;
      playlist_sync?: PlaylistSyncStatus;
      settings: EngineSettings;
    }>("/api/v1/health");
    losslessState.connected = true;
    losslessState.engineVersion = res.version;
    losslessState.drm = res.drm;
    losslessState.playback = res.playback;
    losslessState.libsFetch = res.libs_fetch;
    if (res.downloads) losslessState.downloads = res.downloads;
    if (res.playlist_sync) losslessState.playlistSync = res.playlist_sync;
    losslessState.engineSettings = res.settings;
  }

  async login(username: string, password: string): Promise<void> {
    losslessState.drm = await this.post<DrmStatus>("/api/v1/drm/login", { username, password });
  }

  async submitChallenge(answer: string): Promise<void> {
    losslessState.drm = await this.post<DrmStatus>("/api/v1/drm/challenge", { answer });
  }

  async logout(): Promise<void> {
    losslessState.drm = await this.post<DrmStatus>("/api/v1/drm/logout");
  }

  async fetchLibs(): Promise<void> {
    losslessState.libsFetch = await this.post<LibsFetchStatus>("/api/v1/drm/fetch-libs");
  }

  /** Downloads FFmpeg (Windows) and follows the download until it ends. */
  async fetchFfmpeg(): Promise<void> {
    const status = await this.post<LibsFetchStatus>("/api/v1/ffmpeg/fetch");
    if (losslessState.engineSettings) losslessState.engineSettings.ffmpeg_fetch = status;
    for (;;) {
      await new Promise((r) => setTimeout(r, 2000));
      const s = await this.request<EngineSettings>("/api/v1/settings");
      losslessState.engineSettings = s;
      if (s.ffmpeg_fetch?.state !== "running") {
        if (s.ffmpeg_fetch?.state === "failed") throw new Error(s.ffmpeg_fetch.message ?? "FFmpeg download failed");
        return;
      }
    }
  }

  async updateSettings(patch: Partial<EngineSettings>): Promise<EngineSettings> {
    const s = await this.request<EngineSettings>("/api/v1/settings", { method: "PUT", body: JSON.stringify(patch) });
    losslessState.engineSettings = s;
    return s;
  }

  /** The engine's own part of a bug report, with account details already removed. */
  async diagnostics(): Promise<string> {
    return (await this.request<{ report: string }>("/api/v1/diagnostics")).report;
  }

  outputDevices(): Promise<OutputDevices> {
    return this.request<OutputDevices>("/api/v1/output/devices");
  }

  cacheUsage(): Promise<CacheUsage> {
    return this.request<CacheUsage>("/api/v1/cache");
  }

  clearCache(): Promise<CacheUsage> {
    return this.post<CacheUsage>("/api/v1/cache/clear");
  }

  async playTrack(payload: PlayTrackPayload): Promise<PlaybackSnapshot> {
    const snapshot = await this.post<PlaybackSnapshot>("/api/v1/playback/play", payload);
    losslessState.playback = snapshot;
    return snapshot;
  }

  /** Has the engine prepare `track` and join it to the current one without a gap; null for none. */
  async setNextTrack(track: PlayTrackPayload | null): Promise<void> {
    await this.request("/api/v1/playback/next", { method: "PUT", body: JSON.stringify({ track }) });
  }

  async prepareStream(payload: PrepareStreamPayload): Promise<PreparedStreamInfo> {
    return this.post<PreparedStreamInfo>("/api/v1/stream/prepare", payload);
  }

  resolveStreamUrl(streamPath: string): string {
    if (/^https?:\/\//i.test(streamPath)) return streamPath;
    return `${this.baseUrl}${streamPath.startsWith("/") ? "" : "/"}${streamPath}`;
  }

  async pause(): Promise<void> {
    await this.post("/api/v1/playback/pause");
  }

  async resume(): Promise<void> {
    await this.post("/api/v1/playback/resume");
  }

  async stop(): Promise<void> {
    await this.post("/api/v1/playback/stop");
  }

  async seek(positionMs: number): Promise<void> {
    await this.post("/api/v1/playback/seek", { position_ms: Math.max(0, Math.round(positionMs)) });
  }

  /** `volume` is Cider's effective linear volume, 0–1. */
  async setVolume(volume: number): Promise<void> {
    await this.post("/api/v1/playback/volume", { volume });
  }

  async setNormalization(enabled: boolean, targetLufs: number): Promise<void> {
    await this.request("/api/v1/playback/normalization", {
      method: "PUT",
      body: JSON.stringify({ enabled, target_lufs: targetLufs }),
    });
  }

  async acknowledgeDownloadTos(): Promise<EngineSettings> {
    const s = await this.post<EngineSettings>("/api/v1/downloads/acknowledge-tos");
    losslessState.engineSettings = s;
    return s;
  }

  async listDownloads(
    opts: { status?: DownloadItemStatus; offset?: number; limit?: number } = {}
  ): Promise<DownloadsPage> {
    const qs = new URLSearchParams();
    if (opts.status) qs.set("status", opts.status);
    if (opts.offset !== undefined) qs.set("offset", String(opts.offset));
    if (opts.limit !== undefined) qs.set("limit", String(opts.limit));
    const query = qs.toString();
    const page = await this.request<DownloadsPage>(`/api/v1/downloads${query ? `?${query}` : ""}`);
    losslessState.downloads = page.summary;
    return page;
  }

  async enqueueDownloads(
    tracks: EnqueueTrackPayload[],
    opts: { storefront?: string; overwrite?: boolean; acknowledge_tos?: boolean; group?: string; folder?: string } = {}
  ): Promise<DownloadSummary> {
    const summary = await this.post<DownloadSummary>("/api/v1/downloads/enqueue", {
      tracks,
      ...opts,
    });
    losslessState.downloads = summary;
    return summary;
  }

  /** Download status of the newest job for each catalog or library song ID. */
  async lookupDownloads(ids: string[]): Promise<DownloadLookupItem[]> {
    return this.post<DownloadLookupItem[]>("/api/v1/downloads/lookup", { ids });
  }

  async downloadAlbum(
    albumId: string,
    opts: { isLibrary?: boolean; storefront?: string; overwrite?: boolean; acknowledge_tos?: boolean; folder?: string } = {}
  ): Promise<DownloadSummary> {
    const summary = await this.post<DownloadSummary>("/api/v1/downloads/album", {
      album_id: albumId,
      is_library: opts.isLibrary ?? false,
      storefront: opts.storefront,
      overwrite: opts.overwrite ?? false,
      acknowledge_tos: opts.acknowledge_tos ?? false,
      folder: opts.folder,
    });
    losslessState.downloads = summary;
    return summary;
  }

  async downloadPlaylist(
    playlistId: string,
    opts: { isLibrary?: boolean; storefront?: string; overwrite?: boolean; acknowledge_tos?: boolean; folder?: string } = {}
  ): Promise<DownloadSummary> {
    const summary = await this.post<DownloadSummary>("/api/v1/downloads/playlist", {
      playlist_id: playlistId,
      is_library: opts.isLibrary ?? false,
      storefront: opts.storefront,
      overwrite: opts.overwrite ?? false,
      acknowledge_tos: opts.acknowledge_tos ?? false,
      folder: opts.folder,
    });
    losslessState.downloads = summary;
    return summary;
  }

  async downloadLibrary(
    opts: { storefront?: string; overwrite?: boolean; acknowledge_tos?: boolean } = {}
  ): Promise<DownloadSummary> {
    const summary = await this.post<DownloadSummary>("/api/v1/downloads/library", opts);
    losslessState.downloads = summary;
    return summary;
  }

  async pauseDownloads(): Promise<DownloadSummary> {
    const summary = await this.post<DownloadSummary>("/api/v1/downloads/pause");
    losslessState.downloads = summary;
    return summary;
  }

  async resumeDownloads(): Promise<DownloadSummary> {
    const summary = await this.post<DownloadSummary>("/api/v1/downloads/resume");
    losslessState.downloads = summary;
    return summary;
  }

  async cancelAllDownloads(): Promise<DownloadSummary> {
    const summary = await this.post<DownloadSummary>("/api/v1/downloads/cancel");
    losslessState.downloads = summary;
    return summary;
  }

  async clearFinishedDownloads(): Promise<DownloadSummary> {
    const summary = await this.post<DownloadSummary>("/api/v1/downloads/clear");
    losslessState.downloads = summary;
    return summary;
  }

  async retryFailedDownloads(id?: string): Promise<DownloadSummary> {
    const summary = await this.post<DownloadSummary>("/api/v1/downloads/retry", id ? { id } : {});
    losslessState.downloads = summary;
    return summary;
  }

  async cancelDownloadItem(id: string): Promise<DownloadSummary> {
    const summary = await this.post<DownloadSummary>(
      `/api/v1/downloads/item/${encodeURIComponent(id)}/cancel`
    );
    losslessState.downloads = summary;
    return summary;
  }

  async syncLyrics(payload: SyncLyricsPayload): Promise<void> {
    losslessState.lyricSync = await this.post<LyricSyncStatus>("/api/v1/lyrics/sync", payload);
  }

  /** Times a draft from Cider's lyrics editor. Resolves to its TTML when Soloveyko is done. */
  async syncDraftLyrics(payload: SyncLyricsPayload & { ttml: string }): Promise<string> {
    return (await this.post<{ ttml: string }>("/api/v1/lyrics/draft", payload)).ttml;
  }

  async syncDownloadedLyrics(): Promise<void> {
    losslessState.lyricSync = await this.post<LyricSyncStatus>("/api/v1/lyrics/downloads/sync");
  }

  async cancelLyricSync(): Promise<void> {
    losslessState.lyricSync = await this.post<LyricSyncStatus>("/api/v1/lyrics/cancel");
  }

  lyricModels(): Promise<LyricModels> {
    return this.request<LyricModels>("/api/v1/lyrics/models");
  }

  /** How many downloaded songs only have untimed lyrics. */
  async unsyncedDownloads(): Promise<number> {
    return (await this.request<{ unsynced: number }>("/api/v1/lyrics/downloads")).unsynced;
  }

  /** The TTML Soloveyko made for a song, if it has. */
  async syncedLyrics(songId: string): Promise<string | null> {
    return (await this.request<{ ttml: string | null }>(`/api/v1/lyrics/song/${encodeURIComponent(songId)}`)).ttml;
  }

  async pickDownloadFolder(): Promise<PickFolderResult> {
    const res = await this.post<PickFolderResult>("/api/v1/downloads/pick-folder");
    if (res.settings) losslessState.engineSettings = res.settings;
    return res;
  }

  /** Asks for a folder for one download, without changing the one in the settings. */
  chooseFolder(start?: string): Promise<PickFolderResult> {
    return this.post<PickFolderResult>("/api/v1/downloads/choose-folder", { start });
  }

  async openDownloadFolder(): Promise<void> {
    await this.post("/api/v1/downloads/open-folder");
  }

  async getPlaylistSync(): Promise<PlaylistSyncStatus> {
    const status = await this.request<PlaylistSyncStatus>("/api/v1/downloads/sync");
    losslessState.playlistSync = status;
    return status;
  }

  async addSyncedPlaylist(payload: {
    playlist_id: string;
    is_library: boolean;
    name?: string;
    storefront?: string;
    acknowledge_tos?: boolean;
  }): Promise<PlaylistSyncStatus> {
    const status = await this.post<PlaylistSyncStatus>("/api/v1/downloads/sync/playlists", payload);
    losslessState.playlistSync = status;
    return status;
  }

  async removeSyncedPlaylist(playlistId: string): Promise<PlaylistSyncStatus> {
    const status = await this.request<PlaylistSyncStatus>(
      `/api/v1/downloads/sync/playlists/${encodeURIComponent(playlistId)}`,
      { method: "DELETE" }
    );
    losslessState.playlistSync = status;
    return status;
  }

  /** Lists downloads that are in no playlist and not in the library. Reads the whole library, so it takes a while. */
  listUnusedDownloads(): Promise<UnusedSongs> {
    return this.request<UnusedSongs>("/api/v1/downloads/unused");
  }

  /** Deletes those of the songs that still are in no playlist and not in the library. */
  async deleteUnusedDownloads(ids: string[]): Promise<PlaylistSyncStatus> {
    const status = await this.post<PlaylistSyncStatus>("/api/v1/downloads/unused/delete", { ids });
    losslessState.playlistSync = status;
    return status;
  }

  async syncPlaylistsNow(): Promise<PlaylistSyncStatus> {
    const status = await this.post<PlaylistSyncStatus>("/api/v1/downloads/sync/now");
    losslessState.playlistSync = status;
    return status;
  }

  async listLibraryPlaylists(): Promise<LibraryPlaylistInfo[]> {
    return this.request<LibraryPlaylistInfo[]>("/api/v1/downloads/sync/library-playlists");
  }
}
