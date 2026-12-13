import { DrmStatus, losslessState, PlaybackSnapshot } from "./state";

export interface PlayTrackPayload {
  track_id: string;
  storefront?: string;
  language?: string;
  hi_res?: boolean;
  start_ms?: number;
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
    if (normalized !== this.baseUrl) {
      this.baseUrl = normalized;
      this.disconnectEvents();
      this.connectEvents();
    }
  }

  getBaseUrl(): string {
    return this.baseUrl;
  }

  connectEvents() {
    this.disconnectEvents();
    try {
      const es = new EventSource(`${this.baseUrl}/api/v1/events`);
      this.eventSource = es;

      es.addEventListener("open", () => {
        losslessState.connected = true;
      });

      es.addEventListener("state", (evt: MessageEvent) => {
        try {
          const data = JSON.parse(evt.data) as {
            drm?: DrmStatus;
            playback?: PlaybackSnapshot;
          };
          losslessState.connected = true;
          if (data.drm) {
            losslessState.drm = data.drm;
          }
          if (data.playback) {
            losslessState.playback = data.playback;
          }
          this.onStateUpdate?.();
        } catch {
          // ignore malformed SSE event
        }
      });

      es.addEventListener("error", () => {
        losslessState.connected = false;
        this.disconnectEvents();
        this.reconnectTimer = window.setTimeout(() => {
          this.connectEvents();
        }, 3000);
      });
    } catch {
      losslessState.connected = false;
    }
  }

  disconnectEvents() {
    if (this.reconnectTimer !== null) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (this.eventSource) {
      this.eventSource.close();
      this.eventSource = null;
    }
  }

  private async request<T>(path: string, init?: RequestInit): Promise<T> {
    const resp = await fetch(`${this.baseUrl}${path}`, {
      ...init,
      headers: {
        "Content-Type": "application/json",
        ...(init?.headers ?? {}),
      },
    });
    if (!resp.ok) {
      let msg = `HTTP ${resp.status}`;
      try {
        const body = (await resp.json()) as { error?: string };
        if (body.error) msg = body.error;
      } catch {
        // fallback to status
      }
      throw new Error(msg);
    }
    return (await resp.json()) as T;
  }

  async health(): Promise<{
    engine: string;
    version: string;
    drm: DrmStatus;
    playback: PlaybackSnapshot;
  }> {
    const res = await this.request<{
      engine: string;
      version: string;
      drm: DrmStatus;
      playback: PlaybackSnapshot;
    }>("/api/v1/health");
    losslessState.connected = true;
    losslessState.engineVersion = res.version;
    losslessState.drm = res.drm;
    losslessState.playback = res.playback;
    return res;
  }

  async login(username: string, password: string): Promise<DrmStatus> {
    const drm = await this.request<DrmStatus>("/api/v1/drm/login", {
      method: "POST",
      body: JSON.stringify({ username, password }),
    });
    losslessState.drm = drm;
    return drm;
  }

  async submitChallenge(answer: string): Promise<DrmStatus> {
    const drm = await this.request<DrmStatus>("/api/v1/drm/challenge", {
      method: "POST",
      body: JSON.stringify({ answer }),
    });
    losslessState.drm = drm;
    return drm;
  }

  async logout(): Promise<DrmStatus> {
    const drm = await this.request<DrmStatus>("/api/v1/drm/logout", {
      method: "POST",
    });
    losslessState.drm = drm;
    return drm;
  }

  async playTrack(payload: PlayTrackPayload): Promise<PlaybackSnapshot> {
    const snap = await this.request<PlaybackSnapshot>("/api/v1/playback/play", {
      method: "POST",
      body: JSON.stringify(payload),
    });
    losslessState.playback = snap;
    return snap;
  }

  async pause(): Promise<void> {
    await this.request("/api/v1/playback/pause", { method: "POST" });
  }

  async resume(): Promise<void> {
    await this.request("/api/v1/playback/resume", { method: "POST" });
  }

  async stop(): Promise<void> {
    await this.request("/api/v1/playback/stop", { method: "POST" });
  }

  async seek(positionMs: number): Promise<void> {
    await this.request("/api/v1/playback/seek", {
      method: "POST",
      body: JSON.stringify({ position_ms: Math.max(0, Math.round(positionMs)) }),
    });
  }

  async setVolume(volume: number): Promise<void> {
    await this.request("/api/v1/playback/volume", {
      method: "POST",
      body: JSON.stringify({ volume: Math.max(0, Math.min(100, Math.round(volume))) }),
    });
  }

  async setMute(muted: boolean): Promise<void> {
    await this.request("/api/v1/playback/mute", {
      method: "POST",
      body: JSON.stringify({ muted }),
    });
  }
}
