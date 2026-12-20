import {
  ciderStorefront,
  currentTrackInfo,
  extractCatalogTrack,
  fetchLibraryTracksViaCider,
  fetchResourceTracksViaCider,
  notify,
} from "./cider";
import { EngineError } from "./engineClient";
import { getPluginRuntime } from "./runtime";
import { losslessState } from "./state";
import { ensureDownloadTosAccepted } from "./tosConfirm";

function requireReadyEngine() {
  const rt = getPluginRuntime();
  if (!rt) throw new Error("Cider Lossless runtime is not initialized");
  if (!losslessState.connected) {
    throw new Error("Lossless engine is offline");
  }
  if (!losslessState.drm.fairplay_ready) {
    throw new Error("Sign in to your Apple ID in Cider Lossless settings first");
  }
  return rt;
}

function isTokenFallbackError(err: unknown): boolean {
  return (
    err instanceof EngineError &&
    (err.code === "no_music_token" || err.code === "auth_failed" || err.status === 401 || err.status === 403)
  );
}

export async function downloadCurrentTrack(): Promise<boolean> {
  const rt = requireReadyEngine();
  const track = currentTrackInfo();
  if (!track) {
    throw new Error("No downloadable Apple Music catalog track is currently playing");
  }
  const ok = await ensureDownloadTosAccepted(rt.engine);
  if (!ok) return false;

  await rt.engine.enqueueDownloads(
    [
      {
        track_id: track.trackId,
        title: track.title,
        artist: track.artist,
        album: track.album,
      },
    ],
    { storefront: ciderStorefront() ?? undefined }
  );
  notify("Download queued", `${track.title}${track.artist ? ` — ${track.artist}` : ""}`);
  return true;
}

export async function downloadCurrentAlbum(): Promise<boolean> {
  const rt = requireReadyEngine();
  const track = currentTrackInfo();
  if (!track?.albumId) {
    throw new Error("Current track has no album ID to download");
  }
  const ok = await ensureDownloadTosAccepted(rt.engine);
  if (!ok) return false;

  const storefront = ciderStorefront() ?? undefined;
  try {
    await rt.engine.downloadAlbum(track.albumId, {
      isLibrary: track.isLibraryAlbum,
      storefront,
    });
  } catch (err) {
    if (!isTokenFallbackError(err)) throw err;
    const tracks = await fetchResourceTracksViaCider(
      "album",
      track.albumId,
      track.isLibraryAlbum,
      storefront
    );
    if (!tracks.length) throw new Error("No catalog tracks found in this album");
    await rt.engine.enqueueDownloads(tracks, {
      storefront,
      group: downloadGroup("album", track.albumId, track.isLibraryAlbum),
    });
  }
  notify("Album download queued", track.album || "Album");
  return true;
}

export async function downloadEntireLibrary(
  onProgress?: (message: string) => void
): Promise<boolean> {
  const rt = requireReadyEngine();
  const ok = await ensureDownloadTosAccepted(rt.engine);
  if (!ok) return false;

  const storefront = ciderStorefront() ?? undefined;
  try {
    await rt.engine.downloadLibrary({ storefront });
    notify("Library download started", "Scanning your Apple Music library…");
    return true;
  } catch (err) {
    if (!isTokenFallbackError(err)) throw err;
    onProgress?.("Scanning library via Cider…");
    const tracks = await fetchLibraryTracksViaCider((found) =>
      onProgress?.(`Scanning library via Cider (${found} songs found)…`)
    );
    if (!tracks.length) {
      throw new Error("No Apple Music catalog songs found in your library");
    }
    await rt.engine.enqueueDownloads(tracks, { storefront });
    notify("Library download queued", `${tracks.length} songs queued for download`);
    return true;
  }
}

function unwrapMediaItem(raw: unknown): Record<string, any> | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, any>;
  for (const candidate of [obj, obj.data, obj.item]) {
    if (
      candidate &&
      typeof candidate === "object" &&
      typeof candidate.id === "string" &&
      typeof candidate.type === "string"
    ) {
      return candidate;
    }
  }
  return null;
}

/** Matches the engine's group key for album and playlist downloads (`library-albums:l.abc`). */
export function downloadGroup(kind: "album" | "playlist", id: string, isLibrary: boolean): string {
  return `${isLibrary ? "library-" : ""}${kind}s:${id}`;
}

/** Enables or disables automatic download/removal sync for a playlist. Returns the new synced state. */
export async function toggleSyncedPlaylist(
  playlistId: string,
  isLibrary: boolean,
  name?: string
): Promise<boolean> {
  const rt = requireReadyEngine();
  const isSynced = losslessState.playlistSync.playlists.some((p) => p.id === playlistId);
  if (isSynced) {
    await rt.engine.removeSyncedPlaylist(playlistId);
    notify("Playlist auto-sync off", name || playlistId);
    return false;
  }
  const ok = await ensureDownloadTosAccepted(rt.engine);
  if (!ok) return false;
  await rt.engine.addSyncedPlaylist({
    playlist_id: playlistId,
    is_library: isLibrary,
    name: name || undefined,
    storefront: ciderStorefront() ?? undefined,
  });
  notify("Playlist auto-sync enabled", name || playlistId);
  return true;
}

/** Queues a song, album or playlist. Resolves to true once the engine accepted it. */
export async function downloadContextItem(rawItem: unknown): Promise<boolean> {
  const rt = getPluginRuntime();
  const media = unwrapMediaItem(rawItem);
  // Cider PluginKit #6: addMediaItemContextMenuEntry may pass the menu entry itself instead of the item.
  if (!media) {
    rt?.openDownloads();
    return false;
  }

  try {
    const engineRt = requireReadyEngine();
    const ok = await ensureDownloadTosAccepted(engineRt.engine);
    if (!ok) return false;

    const storefront = ciderStorefront() ?? undefined;
    const type = String(media.type);
    const id = String(media.id);
    const title = String(media.attributes?.name ?? "Selection");

    if (type === "songs" || type === "library-songs") {
      const parsed = extractCatalogTrack(media);
      const trackId = parsed?.track_id ?? id;
      await engineRt.engine.enqueueDownloads(
        [
          parsed ?? {
            track_id: trackId,
            title: media.attributes?.name,
            artist: media.attributes?.artistName,
            album: media.attributes?.albumName,
          },
        ],
        { storefront }
      );
      notify("Download queued", title);
      return true;
    }

    if (type === "albums" || type === "library-albums") {
      const isLibrary = type === "library-albums" || id.startsWith("l.");
      try {
        await engineRt.engine.downloadAlbum(id, { isLibrary, storefront });
      } catch (err) {
        if (!isTokenFallbackError(err)) throw err;
        const tracks = await fetchResourceTracksViaCider("album", id, isLibrary, storefront);
        if (!tracks.length) throw new Error("No catalog tracks found in this album");
        await engineRt.engine.enqueueDownloads(tracks, {
          storefront,
          group: downloadGroup("album", id, isLibrary),
        });
      }
      notify("Album download queued", title);
      return true;
    }

    if (type === "playlists" || type === "library-playlists") {
      const isLibrary = type === "library-playlists" || id.startsWith("p.");
      try {
        await engineRt.engine.downloadPlaylist(id, { isLibrary, storefront });
      } catch (err) {
        if (!isTokenFallbackError(err)) throw err;
        const tracks = await fetchResourceTracksViaCider("playlist", id, isLibrary, storefront);
        if (!tracks.length) throw new Error("No catalog tracks found in this playlist");
        await engineRt.engine.enqueueDownloads(tracks, {
          storefront,
          group: downloadGroup("playlist", id, isLibrary),
        });
      }
      notify("Playlist download queued", title);
      return true;
    }

    rt?.openDownloads();
    return false;
  } catch (err: any) {
    notify("Download failed", err?.message ?? String(err));
    return false;
  }
}
