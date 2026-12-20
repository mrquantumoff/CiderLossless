//! Keeps opted-in Apple Music playlists in sync with the download folder:
//! - Newly added (or missing) songs in synced playlists are queued for download automatically.
//! - Songs removed from a synced playlist are deleted from disk ONLY after verifying they are
//!   not in any other synced playlist, not in any library playlist, and not anywhere else in
//!   the user's Apple Music library.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Notify};
use tracing::{info, warn};

use crate::apple::catalog::CatalogClient;
use crate::apple::library::{
    fetch_library_playlists, fetch_library_songs, fetch_playlist_tracks, LibraryError,
    LibraryPlaylist,
};
use crate::download::{DownloadError, DownloadManager};
use crate::download_index::DownloadIndex;
use crate::drm::DrmManager;
use crate::playback::PlaybackManager;
use crate::settings::SettingsStore;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncedPlaylist {
    pub id: String,
    pub is_library: bool,
    pub name: String,
    pub storefront: Option<String>,
    /// Catalog track IDs seen on the last successful sync of this playlist.
    #[serde(default)]
    pub track_ids: Vec<String>,
    /// True once the playlist has completed at least one successful sync.
    #[serde(default)]
    pub initialized: bool,
    #[serde(default)]
    pub last_synced_at_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncedPlaylistView {
    pub id: String,
    pub is_library: bool,
    pub name: String,
    pub track_count: usize,
    pub initialized: bool,
    pub last_synced_at_ms: Option<u64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlaylistSyncStatus {
    pub syncing: bool,
    pub message: Option<String>,
    pub last_synced_at_ms: Option<u64>,
    pub last_added: usize,
    pub last_removed: usize,
    pub last_error: Option<String>,
    pub playlists: Vec<SyncedPlaylistView>,
}

#[derive(Debug, Default, Deserialize)]
pub struct AddSyncedPlaylistRequest {
    pub playlist_id: String,
    #[serde(default)]
    pub is_library: bool,
    pub name: Option<String>,
    pub storefront: Option<String>,
    #[serde(default)]
    pub acknowledge_tos: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SavedSyncState {
    #[serde(default)]
    playlists: Vec<SyncedPlaylist>,
    /// Catalog IDs removed from a synced playlist, waiting for safe library/playlist verification.
    #[serde(default)]
    pending_removals: Vec<String>,
    #[serde(default)]
    last_synced_at_ms: Option<u64>,
    #[serde(default)]
    last_added: usize,
    #[serde(default)]
    last_removed: usize,
}

struct SyncRuntimeState {
    saved: SavedSyncState,
    syncing: bool,
    message: Option<String>,
    last_error: Option<String>,
    /// Set when an explicit sync was requested (e.g. Sync Now or newly added playlist).
    manual_requested: bool,
}

pub struct PlaylistSyncManager {
    state_path: PathBuf,
    settings: Arc<SettingsStore>,
    catalog: Arc<CatalogClient>,
    drm: Arc<DrmManager>,
    downloads: Arc<DownloadManager>,
    playback: Arc<PlaybackManager>,
    state: Mutex<SyncRuntimeState>,
    save_lock: Mutex<()>,
    notify: Notify,
    events_tx: broadcast::Sender<PlaylistSyncStatus>,
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn valid_storefront(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 2 && trimmed.chars().all(|c| c.is_ascii_alphabetic()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn load_saved(path: &Path) -> SavedSyncState {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SavedSyncState>(&bytes).ok())
        .unwrap_or_default()
}

fn build_status(st: &SyncRuntimeState) -> PlaylistSyncStatus {
    PlaylistSyncStatus {
        syncing: st.syncing,
        message: st.message.clone(),
        last_synced_at_ms: st.saved.last_synced_at_ms,
        last_added: st.saved.last_added,
        last_removed: st.saved.last_removed,
        last_error: st.last_error.clone(),
        playlists: st
            .saved
            .playlists
            .iter()
            .map(|p| SyncedPlaylistView {
                id: p.id.clone(),
                is_library: p.is_library,
                name: p.name.clone(),
                track_count: p.track_ids.len(),
                initialized: p.initialized,
                last_synced_at_ms: p.last_synced_at_ms,
                last_error: p.last_error.clone(),
            })
            .collect(),
    }
}

impl PlaylistSyncManager {
    pub fn new(
        state_path: PathBuf,
        settings: Arc<SettingsStore>,
        catalog: Arc<CatalogClient>,
        drm: Arc<DrmManager>,
        downloads: Arc<DownloadManager>,
        playback: Arc<PlaybackManager>,
        spawn_loop: bool,
    ) -> Arc<Self> {
        let saved = load_saved(&state_path);
        if !saved.playlists.is_empty() {
            info!(playlists = saved.playlists.len(), "Loaded synced playlists");
        }
        let (events_tx, _) = broadcast::channel(32);
        let mgr = Arc::new(Self {
            state_path,
            settings,
            catalog,
            drm,
            downloads,
            playback,
            state: Mutex::new(SyncRuntimeState {
                saved,
                syncing: false,
                message: None,
                last_error: None,
                manual_requested: false,
            }),
            save_lock: Mutex::new(()),
            notify: Notify::new(),
            events_tx,
        });
        if spawn_loop {
            Self::spawn_sync_loop(Arc::clone(&mgr));
        }
        mgr
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PlaylistSyncStatus> {
        self.events_tx.subscribe()
    }

    pub fn status(&self) -> PlaylistSyncStatus {
        build_status(&self.state.lock().unwrap())
    }

    fn save_locked(&self, saved: &SavedSyncState) {
        let _guard = self.save_lock.lock().unwrap();
        let Ok(json) = serde_json::to_vec_pretty(saved) else {
            return;
        };
        let tmp = self.state_path.with_extension("json.tmp");
        let res = self
            .state_path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&tmp, json))
            .and_then(|_| std::fs::rename(&tmp, &self.state_path));
        if let Err(e) = res {
            warn!(error = %e, path = %self.state_path.display(), "Could not save playlist sync state");
        }
    }

    fn emit(&self) {
        let status = self.status();
        let _ = self.events_tx.send(status);
    }

    /// Opts a playlist into automatic download/removal sync and triggers an immediate sync.
    pub fn add_playlist(&self, req: AddSyncedPlaylistRequest) -> Result<PlaylistSyncStatus, DownloadError> {
        self.downloads.ensure_ready_and_tos(req.acknowledge_tos)?;
        let id = req.playlist_id.trim().to_string();
        if id.is_empty() {
            return Err(DownloadError::BadRequest("playlist_id is required".into()));
        }
        let is_library = req.is_library || id.starts_with("p.");
        if is_library && self.drm.music_user_token().is_none() {
            return Err(DownloadError::NoMusicToken);
        }
        let name = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let storefront = req.storefront.as_deref().and_then(valid_storefront);

        let saved_copy = {
            let mut st = self.state.lock().unwrap();
            if let Some(existing) = st.saved.playlists.iter_mut().find(|p| p.id == id) {
                existing.is_library = is_library;
                if name != id {
                    existing.name = name;
                }
                if storefront.is_some() {
                    existing.storefront = storefront;
                }
                existing.last_error = None;
            } else {
                st.saved.playlists.push(SyncedPlaylist {
                    id,
                    is_library,
                    name,
                    storefront,
                    track_ids: Vec::new(),
                    initialized: false,
                    last_synced_at_ms: None,
                    last_error: None,
                });
            }
            st.manual_requested = true;
            st.saved.clone()
        };
        self.save_locked(&saved_copy);
        self.notify.notify_one();
        self.emit();
        Ok(self.status())
    }

    /// Stops syncing a playlist without deleting already-downloaded files.
    pub fn remove_playlist(&self, playlist_id: &str) -> PlaylistSyncStatus {
        let id = playlist_id.trim();
        let saved_copy = {
            let mut st = self.state.lock().unwrap();
            let before = st.saved.playlists.len();
            st.saved.playlists.retain(|p| p.id != id);
            if st.saved.playlists.len() == before {
                return build_status(&st);
            }
            st.saved.clone()
        };
        self.save_locked(&saved_copy);
        self.emit();
        self.status()
    }

    /// Requests an immediate sync pass.
    pub fn trigger_sync(&self) -> Result<PlaylistSyncStatus, DownloadError> {
        if !self.drm.is_ready() {
            return Err(DownloadError::DrmNotReady);
        }
        {
            let mut st = self.state.lock().unwrap();
            st.manual_requested = true;
        }
        self.notify.notify_one();
        Ok(self.status())
    }

    /// Wakes the background loop, e.g. after `playlist_sync_interval_mins` changes.
    pub fn wake(&self) {
        self.notify.notify_one();
    }

    /// Lists all Apple Music library playlists so the UI can let the user opt playlists in.
    pub async fn list_library_playlists(&self) -> Result<Vec<LibraryPlaylist>, DownloadError> {
        if !self.drm.is_ready() {
            return Err(DownloadError::DrmNotReady);
        }
        let token = self
            .drm
            .music_user_token()
            .ok_or(DownloadError::NoMusicToken)?;
        let language = self.settings.get().language;
        let cancel = AtomicBool::new(false);
        fetch_library_playlists(&self.catalog, &token, None, &language, &cancel)
            .await
            .map_err(map_lib_err)
    }

    fn spawn_sync_loop(mgr: Arc<Self>) {
        tokio::spawn(async move {
            // Brief settle delay on startup so saved DRM sessions have a chance to resume.
            let _ = tokio::time::timeout(Duration::from_secs(10), mgr.notify.notified()).await;

            loop {
                let manual = {
                    let mut st = mgr.state.lock().unwrap();
                    std::mem::replace(&mut st.manual_requested, false)
                };
                let interval_mins = mgr.settings.get().playlist_sync_interval_mins;
                let has_work = {
                    let st = mgr.state.lock().unwrap();
                    !st.saved.playlists.is_empty() || !st.saved.pending_removals.is_empty()
                };

                if has_work && (manual || interval_mins > 0) {
                    if mgr.drm.is_ready() {
                        mgr.run_sync_cycle(manual).await;
                    } else if mgr.drm.is_signing_in() {
                        // Session is still resuming; check back shortly.
                        let _ = tokio::time::timeout(Duration::from_secs(3), mgr.notify.notified())
                            .await;
                        continue;
                    }
                }

                // If another manual request arrived while we were syncing, run again right away.
                if mgr.state.lock().unwrap().manual_requested {
                    continue;
                }

                let interval_mins = mgr.settings.get().playlist_sync_interval_mins;
                if interval_mins == 0 {
                    mgr.notify.notified().await;
                } else {
                    let wait = Duration::from_secs(u64::from(interval_mins) * 60);
                    let _ = tokio::time::timeout(wait, mgr.notify.notified()).await;
                }
            }
        });
    }

    async fn run_sync_cycle(&self, include_previously_failed: bool) {
        let playlists = {
            let mut st = self.state.lock().unwrap();
            if st.syncing {
                return;
            }
            if st.saved.playlists.is_empty() && st.saved.pending_removals.is_empty() {
                return;
            }
            st.syncing = true;
            st.last_error = None;
            st.message = Some("Checking synced playlists…".into());
            st.saved.playlists.clone()
        };
        self.emit();

        let settings = self.settings.get();
        let default_sf = self
            .drm
            .storefront_id()
            .or_else(|| valid_storefront(&settings.storefront))
            .unwrap_or_else(|| "us".into());
        let language = settings.language.clone();
        let music_token = self.drm.music_user_token();
        let cancel = AtomicBool::new(false);

        let mut all_fetched = true;
        let mut total_added = 0usize;
        let mut fetched_library_playlists: HashMap<String, Vec<String>> = HashMap::new();
        let mut newly_removed: Vec<String> = Vec::new();
        let mut active_in_synced: HashSet<String> = HashSet::new();
        let mut updated_playlists: HashMap<String, Result<(Vec<String>, usize), String>> =
            HashMap::new();

        for playlist in &playlists {
            let sf = playlist
                .storefront
                .as_deref()
                .and_then(valid_storefront)
                .unwrap_or_else(|| default_sf.clone());
            {
                let mut st = self.state.lock().unwrap();
                st.message = Some(format!("Syncing {}…", playlist.name));
            }
            self.emit();

            match fetch_playlist_tracks(
                &self.catalog,
                &sf,
                &playlist.id,
                playlist.is_library,
                music_token.as_deref(),
                None,
                &language,
                &cancel,
            )
            .await
            {
                Ok(scan) => {
                    let current_ids: Vec<String> =
                        scan.tracks.iter().map(|t| t.track_id.clone()).collect();
                    let current_set: HashSet<&str> =
                        current_ids.iter().map(String::as_str).collect();
                    for id in &current_ids {
                        active_in_synced.insert(id.clone());
                    }
                    if playlist.is_library {
                        fetched_library_playlists.insert(playlist.id.clone(), current_ids.clone());
                    }

                    let prev_set: HashSet<&str> =
                        playlist.track_ids.iter().map(String::as_str).collect();
                    if playlist.initialized {
                        for old_id in &playlist.track_ids {
                            if !current_set.contains(old_id.as_str()) {
                                newly_removed.push(old_id.clone());
                            }
                        }
                    }

                    // Enqueue newly added tracks (and on first or manual sync, any missing track).
                    let group = format!(
                        "{}:{}",
                        if playlist.is_library {
                            "library-playlists"
                        } else {
                            "playlists"
                        },
                        playlist.id
                    );
                    let newly_added_tracks: Vec<_> = scan
                        .tracks
                        .iter()
                        .filter(|t| !playlist.initialized || !prev_set.contains(t.track_id.as_str()))
                        .cloned()
                        .collect();
                    let remaining_tracks: Vec<_> = if playlist.initialized {
                        scan.tracks
                            .iter()
                            .filter(|t| prev_set.contains(t.track_id.as_str()))
                            .cloned()
                            .collect()
                    } else {
                        Vec::new()
                    };

                    // Newly added tracks always enqueue (even if an older job had failed).
                    let mut queued_here = 0usize;
                    if !newly_added_tracks.is_empty() {
                        queued_here += self.downloads.enqueue_sync_tracks(
                            newly_added_tracks,
                            Some(sf.clone()),
                            Some(language.clone()),
                            Some(group.clone()),
                            true,
                        );
                    }
                    if !remaining_tracks.is_empty() {
                        queued_here += self.downloads.enqueue_sync_tracks(
                            remaining_tracks,
                            Some(sf),
                            Some(language.clone()),
                            Some(group),
                            include_previously_failed,
                        );
                    }
                    total_added += queued_here;
                    updated_playlists.insert(playlist.id.clone(), Ok((current_ids, queued_here)));
                }
                Err(err) => {
                    warn!(playlist = %playlist.id, error = %err, "Synced playlist fetch failed");
                    all_fetched = false;
                    updated_playlists.insert(playlist.id.clone(), Err(err.to_string()));
                }
            }
        }

        // Apply fetched playlist snapshots and update pending removals.
        let pending_candidates: Vec<String> = {
            let mut st = self.state.lock().unwrap();
            let now = unix_ms();
            for p in &mut st.saved.playlists {
                if let Some(res) = updated_playlists.remove(&p.id) {
                    match res {
                        Ok((ids, _)) => {
                            p.track_ids = ids;
                            p.initialized = true;
                            p.last_synced_at_ms = Some(now);
                            p.last_error = None;
                        }
                        Err(err) => {
                            p.last_error = Some(err);
                        }
                    }
                }
            }
            let mut pending: HashSet<String> = st.saved.pending_removals.drain(..).collect();
            for id in newly_removed {
                pending.insert(id);
            }
            // Any song present in any synced playlist is no longer a removal candidate.
            pending.retain(|id| !active_in_synced.contains(id));
            let mut list: Vec<String> = pending.into_iter().collect();
            list.sort();
            st.saved.pending_removals = list.clone();
            list
        };

        // Safe orphan cleanup: ONLY delete downloaded files not in any playlist or library.
        let mut total_removed = 0usize;
        let mut cycle_error: Option<String> = None;

        if !pending_candidates.is_empty() {
            if !all_fetched {
                warn!("Deferring orphan removal because a synced playlist failed to fetch");
                cycle_error =
                    Some("One or more synced playlists could not be checked; skipped deletions".into());
            } else {
                {
                    let mut st = self.state.lock().unwrap();
                    st.message = Some("Checking library & playlists before removing songs…".into());
                }
                self.emit();

                match self
                    .collect_all_library_and_playlist_track_ids(
                        &default_sf,
                        &language,
                        music_token.as_deref(),
                        &active_in_synced,
                        &fetched_library_playlists,
                        &cancel,
                    )
                    .await
                {
                    Ok(keep_ids) => {
                        let download_dir = self.settings.get().resolved_download_dir();
                        let playing_id = self.playback.current_track_id();
                        let index = self.downloads.index();
                        let outcome = delete_orphaned_tracks(
                            &pending_candidates,
                            &keep_ids,
                            playing_id.as_deref(),
                            &download_dir,
                            &index,
                            |cat_id, aliases| self.downloads.purge_track(cat_id, aliases),
                        );
                        total_removed = outcome.removed;
                        let mut st = self.state.lock().unwrap();
                        st.saved.pending_removals = outcome.deferred;
                    }
                    Err(err) => {
                        warn!(error = %err, "Library/playlist check failed; deferring orphan removal");
                        cycle_error = Some(format!(
                            "Skipped deleting removed songs because library check failed: {err}"
                        ));
                    }
                }
            }
        }

        let saved_copy = {
            let mut st = self.state.lock().unwrap();
            st.syncing = false;
            st.message = None;
            st.last_error = cycle_error;
            st.saved.last_synced_at_ms = Some(unix_ms());
            st.saved.last_added = total_added;
            st.saved.last_removed = total_removed;
            st.saved.clone()
        };
        self.save_locked(&saved_copy);
        if total_added > 0 || total_removed > 0 {
            info!(
                added = total_added,
                removed = total_removed,
                "Playlist sync completed"
            );
        }
        self.emit();
    }

    /// Collects every catalog song ID present in:
    /// 1) all synced playlists (catalog or library),
    /// 2) all Apple Music Library Songs, and
    /// 3) all Apple Music Library Playlists.
    /// Fails closed (returns Err) if any required fetch fails so no song is deleted on partial data.
    async fn collect_all_library_and_playlist_track_ids(
        &self,
        storefront: &str,
        language: &str,
        music_token: Option<&str>,
        synced_track_ids: &HashSet<String>,
        already_fetched_library_playlists: &HashMap<String, Vec<String>>,
        cancel: &AtomicBool,
    ) -> Result<HashSet<String>, LibraryError> {
        let token = music_token
            .filter(|t| !t.trim().is_empty())
            .ok_or(LibraryError::AuthRequired)?;

        let mut keep_ids = synced_track_ids.clone();

        // 1. All songs saved anywhere in the user's Apple Music library (songs + saved albums).
        let library_songs =
            fetch_library_songs(&self.catalog, token, None, language, cancel, |_, _| {}).await?;
        for t in library_songs.tracks {
            keep_ids.insert(t.track_id);
        }

        // 2. All songs in every playlist in the user's library (even playlists not synced).
        let lib_playlists =
            fetch_library_playlists(&self.catalog, token, None, language, cancel).await?;
        for pl in lib_playlists {
            if let Some(cached) = already_fetched_library_playlists.get(&pl.id) {
                for id in cached {
                    keep_ids.insert(id.clone());
                }
                continue;
            }
            let scan = fetch_playlist_tracks(
                &self.catalog,
                storefront,
                &pl.id,
                true,
                Some(token),
                None,
                language,
                cancel,
            )
            .await?;
            for t in scan.tracks {
                keep_ids.insert(t.track_id);
            }
        }

        Ok(keep_ids)
    }
}

struct OrphanCleanupOutcome {
    removed: usize,
    deferred: Vec<String>,
}

fn delete_orphaned_tracks(
    candidates: &[String],
    keep_ids: &HashSet<String>,
    playing_track_id: Option<&str>,
    download_dir: &Path,
    index: &DownloadIndex,
    mut on_purged: impl FnMut(&str, &[String]),
) -> OrphanCleanupOutcome {
    let mut removed = 0usize;
    let mut deferred = Vec::new();
    let canonical_root = std::fs::canonicalize(download_dir).ok();

    for candidate in candidates {
        let Some((canonical_id, entry)) = index.get(candidate) else {
            continue;
        };

        let is_kept = keep_ids.contains(&canonical_id)
            || keep_ids.contains(candidate)
            || entry.aliases.iter().any(|a| keep_ids.contains(a));
        if is_kept {
            continue;
        }

        let is_playing = playing_track_id.is_some_and(|pid| {
            pid == canonical_id
                || pid == candidate
                || entry.aliases.iter().any(|a| a == pid)
        });
        if is_playing {
            info!(track = %canonical_id, "Deferring deletion of currently playing track");
            deferred.push(candidate.clone());
            continue;
        }

        // If another kept catalog entry points at the exact same file on disk, keep the file.
        let shared_with_kept = index
            .entries_sharing_path(&entry.path, &canonical_id)
            .into_iter()
            .any(|(other_id, other_entry)| {
                keep_ids.contains(&other_id)
                    || other_entry.aliases.iter().any(|a| keep_ids.contains(a))
            });
        if shared_with_kept {
            info!(
                track = %canonical_id,
                path = %entry.path,
                "Keeping file shared by another song in the library"
            );
            index.remove(&canonical_id);
            on_purged(&canonical_id, &entry.aliases);
            continue;
        }

        let audio_path = PathBuf::from(&entry.path);
        if !is_inside_download_dir(&audio_path, download_dir, canonical_root.as_deref()) {
            warn!(
                track = %canonical_id,
                path = %audio_path.display(),
                root = %download_dir.display(),
                "Refusing to delete file outside download folder"
            );
            continue;
        }

        match delete_track_files(&audio_path, download_dir) {
            Ok(()) => {
                info!(
                    track = %canonical_id,
                    path = %audio_path.display(),
                    "Deleted orphaned track removed from synced playlist"
                );
                index.remove(&canonical_id);
                on_purged(&canonical_id, &entry.aliases);
                removed += 1;
            }
            Err(e) => {
                warn!(
                    track = %canonical_id,
                    path = %audio_path.display(),
                    error = %e,
                    "Failed to delete orphaned track; will retry"
                );
                deferred.push(candidate.clone());
            }
        }
    }

    OrphanCleanupOutcome { removed, deferred }
}

fn is_inside_download_dir(
    file_path: &Path,
    download_dir: &Path,
    canonical_root: Option<&Path>,
) -> bool {
    if let (Some(root), Ok(canon_file)) = (canonical_root, std::fs::canonicalize(file_path)) {
        return canon_file.starts_with(root) && canon_file != root;
    }
    file_path.starts_with(download_dir) && file_path != download_dir
}

/// Deletes `audio_path`, any sidecar `.lrc`/`.txt` lyrics next to it, and prunes empty parent
/// directories strictly below `download_dir`.
fn delete_track_files(audio_path: &Path, download_dir: &Path) -> std::io::Result<()> {
    if audio_path.exists() {
        std::fs::remove_file(audio_path)?;
    }
    for ext in ["lrc", "txt"] {
        let sidecar = audio_path.with_extension(ext);
        if sidecar.is_file() {
            let _ = std::fs::remove_file(&sidecar);
        }
    }
    let root_canon = std::fs::canonicalize(download_dir).ok();
    let mut dir = audio_path.parent();
    while let Some(d) = dir {
        let is_root = d == download_dir
            || root_canon
                .as_deref()
                .zip(std::fs::canonicalize(d).ok())
                .is_some_and(|(r, c)| r == c);
        if is_root {
            break;
        }
        // `remove_dir` only removes empty directories; stop as soon as a directory isn't empty.
        if std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
    Ok(())
}

fn map_lib_err(err: LibraryError) -> DownloadError {
    match err {
        LibraryError::AuthRequired => DownloadError::NoMusicToken,
        LibraryError::ApiStatus(401 | 403) => {
            DownloadError::AuthFailed("Apple Music rejected the user token (401/403)".into())
        }
        LibraryError::InvalidInput(msg) => DownloadError::BadRequest(msg),
        other => DownloadError::Upstream(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download_index::IndexEntry;

    fn make_entry(path: &Path, aliases: Vec<&str>) -> IndexEntry {
        IndexEntry {
            path: path.to_string_lossy().into_owned(),
            format: "FLAC".into(),
            sample_rate: 44_100,
            bit_depth: 16,
            title: Some("Song".into()),
            artist: Some("Artist".into()),
            album: Some("Album".into()),
            isrc: None,
            aliases: aliases.into_iter().map(String::from).collect(),
        }
    }

    #[test]
    fn deletes_only_true_orphans_and_cleans_lyrics_and_empty_dirs() {
        let base = std::env::temp_dir().join(format!("cl-sync-test-{}", uuid::Uuid::new_v4()));
        let dl_dir = base.join("downloads");
        let outside = base.join("outside.flac");
        let album_orphan = dl_dir.join("ArtistA").join("AlbumOrphan");
        let album_keep = dl_dir.join("ArtistB").join("AlbumKeep");
        std::fs::create_dir_all(&album_orphan).unwrap();
        std::fs::create_dir_all(&album_keep).unwrap();

        let f_orphan = album_orphan.join("01 Orphan.flac");
        let f_orphan_lrc = album_orphan.join("01 Orphan.lrc");
        let f_in_lib = album_keep.join("01 InLibrary.flac");
        let f_alias_kept = album_keep.join("02 AliasKept.flac");
        let f_playing = album_keep.join("03 Playing.flac");
        let f_shared = album_keep.join("04 Shared.flac");

        for p in [&f_orphan, &f_orphan_lrc, &f_in_lib, &f_alias_kept, &f_playing, &f_shared, &outside] {
            std::fs::write(p, b"data").unwrap();
        }

        let index = DownloadIndex::load(base.join("index.json"));
        index.record("100", None, make_entry(&f_orphan, vec![]));
        index.record("200", None, make_entry(&f_in_lib, vec![]));
        index.record("300", Some("300_old"), make_entry(&f_alias_kept, vec![]));
        index.record("400", None, make_entry(&f_playing, vec![]));
        index.record("500", None, make_entry(&f_shared, vec![]));
        index.record("501", None, make_entry(&f_shared, vec![]));
        index.record("600", None, make_entry(&outside, vec![]));

        let keep: HashSet<String> = ["200", "300_old", "501"]
            .into_iter()
            .map(String::from)
            .collect();
        let candidates: Vec<String> = ["100", "200", "300", "400", "500", "600"]
            .into_iter()
            .map(String::from)
            .collect();

        let mut purged = Vec::new();
        let outcome = delete_orphaned_tracks(
            &candidates,
            &keep,
            Some("400"),
            &dl_dir,
            &index,
            |id, _| purged.push(id.to_string()),
        );

        assert_eq!(outcome.removed, 1);
        assert_eq!(outcome.deferred, vec!["400".to_string()]);
        assert_eq!(purged, vec!["100".to_string(), "500".to_string()]);

        // Orphan audio, sidecar lyrics, and now-empty album + artist dirs are gone; download_dir remains.
        assert!(!f_orphan.exists());
        assert!(!f_orphan_lrc.exists());
        assert!(!album_orphan.exists());
        assert!(!dl_dir.join("ArtistA").exists());
        assert!(dl_dir.exists());
        assert!(index.get("100").is_none());

        // Songs kept via library, alias, playing, shared path, or outside root are untouched.
        assert!(f_in_lib.exists());
        assert!(f_alias_kept.exists());
        assert!(f_playing.exists());
        assert!(f_shared.exists());
        assert!(outside.exists());
        assert!(index.get("200").is_some());
        assert!(index.get("300").is_some());
        assert!(index.get("400").is_some());
        assert!(index.get("501").is_some());

        let _ = std::fs::remove_dir_all(&base);
    }
}
