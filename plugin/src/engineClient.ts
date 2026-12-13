import {
  CacheUsage,
  DrmStatus,
  EngineSettings,
  LibsFetchStatus,
  losslessState,
  PlaybackSnapshot,
} from "./state";

export interface PlayTrackPayload {
  track_id: string;
  storefront?: string;
  start_ms?: number;
}

interface StateEvent {
  drm?: DrmStatus;
  playback?: PlaybackSnapshot;
  libs_fetch?: LibsFetchStatus;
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
      try {
        const body = (await resp.json()) as { error?: string };
        if (body.error) msg = body.error;
      } catch {
        // keep the status text
      }
      throw new Error(msg);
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
      settings: EngineSettings;
    }>("/api/v1/health");
    losslessState.connected = true;
    losslessState.engineVersion = res.version;
    losslessState.drm = res.drm;
    losslessState.playback = res.playback;
    losslessState.libsFetch = res.libs_fetch;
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

  async updateSettings(patch: Partial<EngineSettings>): Promise<EngineSettings> {
    const s = await this.request<EngineSettings>("/api/v1/settings", { method: "PUT", body: JSON.stringify(patch) });
    losslessState.engineSettings = s;
    return s;
  }

  cacheUsage(): Promise<CacheUsage> {
    return this.request<CacheUsage>("/api/v1/cache");
  }

  clearCache(): Promise<CacheUsage> {
    return this.post<CacheUsage>("/api/v1/cache/clear");
  }

  async playTrack(payload: PlayTrackPayload): Promise<void> {
    losslessState.playback = await this.post<PlaybackSnapshot>("/api/v1/playback/play", payload);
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
}
