import {
  ciderStorefront,
  currentTrackInfo,
  extractCatalogTrack,
  fetchLibraryTracksViaCider,
  fetchResourceTracksViaCider,
  notify,
} from "./cider";
import { contextMenuItem } from "./contextMenu";
import { EngineError, type EngineClient } from "./engineClient";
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

  await queueContainer(rt.engine, "album", track.albumId, track.isLibraryAlbum, {
    storefront: ciderStorefront() ?? undefined,
  });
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

const LAST_FOLDER_KEY = "clossless-last-folder";

/** Asks where to save one download, starting from the folder chosen last time. */
async function chooseFolder(engine: EngineClient): Promise<string | null> {
  const { path } = await engine.chooseFolder(localStorage.getItem(LAST_FOLDER_KEY) ?? undefined);
  if (path) localStorage.setItem(LAST_FOLDER_KEY, path);
  return path;
}

/**
 * Queues a song, album or playlist, from the library or the catalog. Resolves to true once the engine
 * accepted it. With `chooseFolder`, asks for a folder and saves it there, with its lyrics.
 */
export async function downloadContextItem(rawItem: unknown, opts: { chooseFolder?: boolean } = {}): Promise<boolean> {
  try {
    // Cider 4.1 passes the menu entry instead of the item it was opened on.
    const media: Record<string, any> | null = unwrapMediaItem(rawItem) ?? (await contextMenuItem());
    if (!media) {
      throw new Error("Cider didn't say which item that was. Right-click it again, or use the download button on its page.");
    }
    const type = String(media.type);
    const id = String(media.id);
    const kind = /^(?:library-)?(song|album|playlist)s$/.exec(type)?.[1];
    if (!kind) throw new Error("Only songs, albums and playlists can be downloaded");

    const { engine } = requireReadyEngine();
    if (!(await ensureDownloadTosAccepted(engine))) return false;
    const folder = opts.chooseFolder ? await chooseFolder(engine) : undefined;
    if (folder === null) return false;

    const storefront = ciderStorefront() ?? undefined;
    if (kind === "song") {
      const { name, artistName, albumName } = media.attributes ?? {};
      const track = extractCatalogTrack(media) ?? { track_id: id, title: name, artist: artistName, album: albumName };
      await engine.enqueueDownloads([track], { storefront, folder });
    } else {
      await queueContainer(engine, kind as "album" | "playlist", id, type.startsWith("library-") || /^[lp]\./.test(id), {
        storefront,
        folder,
      });
    }
    const what = kind === "song" ? "Download" : kind === "album" ? "Album download" : "Playlist download";
    const name = media.attributes?.name;
    notify(`${what} queued`, folder ? `Saving to ${folder}` : name && String(name));
    return true;
  } catch (err: any) {
    notify("Download failed", err?.message ?? String(err));
    return false;
  }
}

async function queueContainer(
  engine: EngineClient,
  kind: "album" | "playlist",
  id: string,
  isLibrary: boolean,
  opts: { storefront?: string; folder?: string }
): Promise<void> {
  try {
    if (kind === "album") await engine.downloadAlbum(id, { isLibrary, ...opts });
    else await engine.downloadPlaylist(id, { isLibrary, ...opts });
  } catch (err) {
    if (!isTokenFallbackError(err)) throw err;
    const tracks = await fetchResourceTracksViaCider(kind, id, isLibrary, opts.storefront);
    if (!tracks.length) throw new Error(`No catalog tracks found in this ${kind}`);
    await engine.enqueueDownloads(tracks, { ...opts, group: downloadGroup(kind, id, isLibrary) });
  }
}
