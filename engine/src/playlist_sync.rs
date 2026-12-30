//! Keeps opted-in Apple Music playlists in sync with the download folder:
//! - Newly added (or missing) songs in synced playlists are queued for download automatically.
//! - Songs removed from a synced playlist are deleted from disk ONLY after verifying they are
//!   not in any other synced playlist, not in any library playlist, and not anywhere else in
//!   the user's Apple Music library.
//! - On request or once a day, all other downloaded songs that are in no playlist and not in the
//!   library are deleted too, after the same check.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{stream, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Notify};
use tracing::{info, warn};

use crate::apple::catalog::CatalogClient;
use crate::apple::library::{
    fetch_library_playlists, fetch_library_songs, fetch_playlist_tracks, KnownSongs, LibraryError, LibraryPlaylist,
    PARALLEL_FETCHES,
};
use crate::download::{DownloadError, DownloadManager};
use crate::download_index::{has_apple_music_id, DownloadIndex, IndexEntry};
use crate::drm::DrmManager;
use crate::playback::PlaybackManager;
use crate::settings::SettingsStore;
use crate::stream::StreamManager;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How soon automatic cleaning tries again after Apple Music couldn't be reached.
const CLEAN_RETRY: Duration = Duration::from_secs(60 * 60);
/// Automatic cleaning never deletes more songs than this at once if they are over a tenth of all.
const CLEAN_FREELY: usize = 20;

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
    /// Looking for songs that are in no playlist and not in the library.
    pub cleaning: bool,
    pub last_cleaned_at_ms: Option<u64>,
    /// How many songs the last cleaning deleted.
    pub last_cleaned: usize,
    /// Why automatic cleaning deleted nothing, or the last cleaning not everything.
    pub clean_error: Option<String>,
}

/// A downloaded song that is in no playlist and not in the library.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnusedSong {
    pub id: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub bytes: u64,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct UnusedSongs {
    pub songs: Vec<UnusedSong>,
    /// Songs like them that the engine may not have written, so they may be the user's own.
    pub foreign: usize,
    /// How many songs the download folder has.
    #[serde(skip)]
    total: usize,
}

#[derive(Debug, Deserialize)]
pub struct CleanRequest {
    /// The songs the user agreed to delete.
    pub ids: HashSet<String>,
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
    #[serde(default)]
    last_cleaned_at_ms: Option<u64>,
    #[serde(default)]
    last_cleaned: usize,
}

struct SyncRuntimeState {
    saved: SavedSyncState,
    syncing: bool,
    message: Option<String>,
    last_error: Option<String>,
    /// Set when an explicit sync was requested (e.g. Sync Now or newly added playlist).
    manual_requested: bool,
    cleaning: bool,
    clean_error: Option<String>,
    /// Automatic cleaning waits until then after a failure.
    clean_after_ms: u64,
}

pub struct PlaylistSyncManager {
    state_path: PathBuf,
    settings: Arc<SettingsStore>,
    catalog: Arc<CatalogClient>,
    drm: Arc<DrmManager>,
    downloads: Arc<DownloadManager>,
    playback: Arc<PlaybackManager>,
    streams: Arc<StreamManager>,
    state: Mutex<SyncRuntimeState>,
    /// Held while songs may be deleted, so that syncing and cleaning take turns.
    turn: tokio::sync::Mutex<()>,
    save_lock: Mutex<()>,
    notify: Notify,
    events_tx: broadcast::Sender<PlaylistSyncStatus>,
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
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
    std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice::<SavedSyncState>(&bytes).ok()).unwrap_or_default()
}

fn build_status(st: &SyncRuntimeState) -> PlaylistSyncStatus {
    PlaylistSyncStatus {
        syncing: st.syncing,
        message: st.message.clone(),
        last_synced_at_ms: st.saved.last_synced_at_ms,
        last_added: st.saved.last_added,
        last_removed: st.saved.last_removed,
        last_error: st.last_error.clone(),
        cleaning: st.cleaning,
        last_cleaned_at_ms: st.saved.last_cleaned_at_ms,
        last_cleaned: st.saved.last_cleaned,
        clean_error: st.clean_error.clone(),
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
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        state_path: PathBuf,
        settings: Arc<SettingsStore>,
        catalog: Arc<CatalogClient>,
        drm: Arc<DrmManager>,
        downloads: Arc<DownloadManager>,
        playback: Arc<PlaybackManager>,
        streams: Arc<StreamManager>,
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
            streams,
            state: Mutex::new(SyncRuntimeState {
                saved,
                syncing: false,
                message: None,
                last_error: None,
                manual_requested: false,
                cleaning: false,
                clean_error: None,
                clean_after_ms: 0,
            }),
            turn: tokio::sync::Mutex::new(()),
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
        let name = req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&id).to_string();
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
        if !self.settings.get().clean_downloads {
            let had_error = {
                let mut st = self.state.lock().unwrap();
                st.clean_after_ms = 0;
                st.clean_error.take().is_some()
            };
            if had_error {
                self.emit();
            }
        }
        self.notify.notify_one();
    }

    /// Lists all Apple Music library playlists so the UI can let the user opt playlists in.
    pub async fn list_library_playlists(&self) -> Result<Vec<LibraryPlaylist>, DownloadError> {
        if !self.drm.is_ready() {
            return Err(DownloadError::DrmNotReady);
        }
        let token = self.drm.music_user_token().ok_or(DownloadError::NoMusicToken)?;
        let language = self.settings.get().language;
        let cancel = AtomicBool::new(false);
        fetch_library_playlists(&self.catalog, &token, None, &language, &cancel)
            .await
            .map(|(playlists, _)| playlists)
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
                let sync_due = has_work && (manual || interval_mins > 0);

                if sync_due || mgr.cleaning_due() {
                    if mgr.drm.is_ready() {
                        if sync_due {
                            mgr.run_sync_cycle(manual).await;
                        }
                        if mgr.cleaning_due() {
                            mgr.clean_automatically().await;
                        }
                    } else if mgr.drm.is_signing_in() {
                        // Session is still resuming; check back shortly.
                        let _ = tokio::time::timeout(Duration::from_secs(3), mgr.notify.notified()).await;
                        continue;
                    }
                }

                // If another manual request arrived while we were syncing, run again right away.
                if mgr.state.lock().unwrap().manual_requested {
                    continue;
                }

                let settings = mgr.settings.get();
                let wait = match settings.playlist_sync_interval_mins {
                    0 if settings.clean_downloads => CLEAN_RETRY,
                    0 => {
                        mgr.notify.notified().await;
                        continue;
                    }
                    mins => Duration::from_secs(u64::from(mins) * 60),
                };
                let _ = tokio::time::timeout(wait, mgr.notify.notified()).await;
            }
        });
    }

    fn cleaning_due(&self) -> bool {
        let st = self.state.lock().unwrap();
        let next = st.saved.last_cleaned_at_ms.map_or(0, |last| last + DAY.as_millis() as u64);
        self.settings.get().clean_downloads && unix_ms() >= next.max(st.clean_after_ms)
    }

    /// Lists the downloaded songs that are in no playlist and not in the library.
    pub async fn list_unused(&self) -> Result<UnusedSongs, DownloadError> {
        let _turn = self.turn.lock().await;
        self.set_cleaning(true);
        let found = self.find_unused(None).await;
        if found.is_ok() {
            // The user sees the songs now, whatever kept automatic cleaning from deleting them.
            self.state.lock().unwrap().clean_error = None;
        }
        self.set_cleaning(false);
        found.map(|(unused, _)| unused).map_err(map_lib_err)
    }

    /// Deletes those of `ids` that still are in no playlist and not in the library.
    pub async fn clean(&self, ids: &HashSet<String>) -> Result<PlaylistSyncStatus, DownloadError> {
        let _turn = self.turn.lock().await;
        self.set_cleaning(true);
        let found = self.find_unused(None).await.map(|(mut unused, known)| {
            unused.songs.retain(|s| ids.contains(&s.id));
            self.delete_unused(&unused.songs, &known);
        });
        self.set_cleaning(false);
        found.map(|()| self.status()).map_err(map_lib_err)
    }

    /// Leaves songs from the last day alone, which the user may still want to add to the library, and
    /// asks first when there is a lot to delete. That can also mean something is wrong with the account.
    async fn clean_automatically(&self) {
        let _turn = self.turn.lock().await;
        self.set_cleaning(true);
        let found = self.find_unused(Some(DAY)).await;
        let problem = match found {
            Ok((unused, _)) if too_many_to_clean(unused.songs.len(), unused.total) => {
                let n = unused.songs.len();
                Some((DAY, format!("Automatic cleaning found {n} songs to delete, which is a lot. Check them first.")))
            }
            // The user may have turned it off in the meantime.
            Ok(_) if !self.settings.get().clean_downloads => None,
            Ok((unused, known)) => {
                self.delete_unused(&unused.songs, &known);
                None
            }
            Err(e) => {
                warn!(error = %e, "Could not check which downloads to clean");
                Some((CLEAN_RETRY, format!("Couldn't check for songs to delete: {e}")))
            }
        };
        if let Some((wait, error)) = problem {
            let mut st = self.state.lock().unwrap();
            st.clean_after_ms = unix_ms() + wait.as_millis() as u64;
            st.clean_error = Some(error);
        }
        self.set_cleaning(false);
    }

    fn set_cleaning(&self, cleaning: bool) {
        self.state.lock().unwrap().cleaning = cleaning;
        self.emit();
    }

    /// Finds the unused songs that were saved more than `min_age` ago, and what is in the library.
    async fn find_unused(&self, min_age: Option<Duration>) -> Result<(UnusedSongs, KnownSongs), LibraryError> {
        // Songs downloaded while the library is being read may be new in it.
        let entries = self.downloads.index().entries();
        let known = self.known_songs().await?;
        let dir = self.settings.get().resolved_download_dir();
        let search = move || (unused_songs(entries, &known, &dir, min_age), known);
        tokio::task::spawn_blocking(search).await.map_err(|e| LibraryError::InvalidInput(e.to_string()))
    }

    /// Everything in the library, its playlists and the synced playlists. Fails unless all of it is known.
    async fn known_songs(&self) -> Result<KnownSongs, LibraryError> {
        let settings = self.settings.get();
        let default_sf =
            self.drm.storefront_id().or_else(|| valid_storefront(&settings.storefront)).unwrap_or_else(|| "us".into());
        let token = self.drm.music_user_token();
        let cancel = AtomicBool::new(false);
        let playlists = self.state.lock().unwrap().saved.playlists.clone();
        let read: HashSet<String> = playlists.iter().map(|p| p.id.clone()).collect();
        let mut synced = KnownSongs::default();
        for playlist in playlists {
            synced.ids.extend(playlist.track_ids);
            // The others are among the library's playlists.
            if !playlist.is_library {
                let sf = playlist.storefront.as_deref().and_then(valid_storefront);
                let sf = sf.as_deref().unwrap_or(&default_sf);
                let (id, language) = (&playlist.id, &settings.language);
                let scan =
                    fetch_playlist_tracks(&self.catalog, sf, id, false, token.as_deref(), None, language, &cancel)
                        .await?;
                synced.merge(scan.known);
            }
        }
        let known = self
            .collect_all_library_and_playlist_songs(
                &default_sf,
                &settings.language,
                token.as_deref(),
                synced,
                &HashMap::new(),
                &cancel,
            )
            .await?;
        if known.ids.is_empty() {
            return Err(LibraryError::Incomplete);
        }
        let added = self.state.lock().unwrap().saved.playlists.iter().any(|p| !read.contains(&p.id));
        if added {
            return Err(LibraryError::InvalidInput("A playlist was added during the check. Try again.".into()));
        }
        Ok(known)
    }

    /// Songs whose files must stay where they are for now.
    fn playing(&self) -> Vec<String> {
        self.playback.current_track_id().into_iter().chain(self.streams.tracks_from_downloads()).collect()
    }

    fn delete_unused(&self, songs: &[UnusedSong], known: &KnownSongs) {
        let ids: Vec<String> = songs.iter().map(|s| s.id.clone()).collect();
        let outcome = delete_orphaned_tracks(
            &ids,
            known,
            &self.playing(),
            &self.settings.get().resolved_download_dir(),
            &self.downloads.index(),
            |id, aliases| self.downloads.purge_track(id, aliases),
        );
        info!(deleted = outcome.removed, "Cleaned downloads that are in no playlist and not in the library");
        let saved = {
            let mut st = self.state.lock().unwrap();
            let kept = outcome.deferred.len();
            st.clean_error = (kept > 0).then(|| {
                let songs = if kept == 1 { "song is" } else { "songs are" };
                format!("{kept} {songs} still there: playing, played just now, or in use by another program.")
            });
            st.saved.last_cleaned_at_ms = Some(unix_ms());
            st.saved.last_cleaned = outcome.removed;
            st.saved.clone()
        };
        self.save_locked(&saved);
    }

    async fn run_sync_cycle(&self, include_previously_failed: bool) {
        let _turn = self.turn.lock().await;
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
        let default_sf =
            self.drm.storefront_id().or_else(|| valid_storefront(&settings.storefront)).unwrap_or_else(|| "us".into());
        let language = settings.language.clone();
        let music_token = self.drm.music_user_token();
        let cancel = AtomicBool::new(false);

        let mut all_fetched = true;
        let mut total_added = 0usize;
        let mut fetched_library_playlists: HashMap<String, KnownSongs> = HashMap::new();
        let mut newly_removed: Vec<String> = Vec::new();
        let mut active_in_synced: HashSet<String> = HashSet::new();
        let mut updated_playlists: HashMap<String, Result<(Vec<String>, usize), String>> = HashMap::new();

        for playlist in &playlists {
            let sf = playlist.storefront.as_deref().and_then(valid_storefront).unwrap_or_else(|| default_sf.clone());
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
                    let mut current_ids: Vec<String> = scan.tracks.iter().map(|t| t.track_id.clone()).collect();
                    if scan.known.incomplete {
                        warn!(playlist = %playlist.id, "Apple Music only listed part of a synced playlist");
                        all_fetched = false;
                        let listed: HashSet<String> = current_ids.iter().cloned().collect();
                        current_ids.extend(playlist.track_ids.iter().filter(|id| !listed.contains(*id)).cloned());
                    }
                    let current_set: HashSet<&str> = current_ids.iter().map(String::as_str).collect();
                    for id in &current_ids {
                        active_in_synced.insert(id.clone());
                    }
                    if playlist.is_library {
                        fetched_library_playlists.insert(playlist.id.clone(), scan.known.clone());
                    }

                    let prev_set: HashSet<&str> = playlist.track_ids.iter().map(String::as_str).collect();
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
                        if playlist.is_library { "library-playlists" } else { "playlists" },
                        playlist.id
                    );
                    let newly_added_tracks: Vec<_> = scan
                        .tracks
                        .iter()
                        .filter(|t| !playlist.initialized || !prev_set.contains(t.track_id.as_str()))
                        .cloned()
                        .collect();
                    let remaining_tracks: Vec<_> = if playlist.initialized {
                        scan.tracks.iter().filter(|t| prev_set.contains(t.track_id.as_str())).cloned().collect()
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
                cycle_error = Some("One or more synced playlists could not be checked; skipped deletions".into());
            } else {
                {
                    let mut st = self.state.lock().unwrap();
                    st.message = Some("Checking library & playlists before removing songs…".into());
                }
                self.emit();

                match self
                    .collect_all_library_and_playlist_songs(
                        &default_sf,
                        &language,
                        music_token.as_deref(),
                        active_in_synced.into(),
                        &fetched_library_playlists,
                        &cancel,
                    )
                    .await
                {
                    Ok(known) => {
                        let download_dir = self.settings.get().resolved_download_dir();
                        let index = self.downloads.index();
                        let outcome = delete_orphaned_tracks(
                            &pending_candidates,
                            &known,
                            &self.playing(),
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
                        cycle_error =
                            Some(format!("Skipped deleting removed songs because library check failed: {err}"));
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
            info!(added = total_added, removed = total_removed, "Playlist sync completed");
        }
        self.emit();
    }

    /// Collects every song in:
    /// 1) all synced playlists (catalog or library),
    /// 2) all Apple Music Library Songs, and
    /// 3) all Apple Music Library Playlists.
    ///
    /// Fails closed (returns Err) if any required fetch fails or is incomplete, so no song is deleted on partial data.
    async fn collect_all_library_and_playlist_songs(
        &self,
        storefront: &str,
        language: &str,
        music_token: Option<&str>,
        mut known: KnownSongs,
        already_fetched_library_playlists: &HashMap<String, KnownSongs>,
        cancel: &AtomicBool,
    ) -> Result<KnownSongs, LibraryError> {
        let token = music_token.filter(|t| !t.trim().is_empty()).ok_or(LibraryError::AuthRequired)?;

        // 1. All songs saved anywhere in the user's Apple Music library (songs + saved albums).
        let library_songs = fetch_library_songs(&self.catalog, token, None, language, cancel, |_, _| {});

        // 2. All songs in every playlist in the user's library (even playlists not synced).
        let playlist_songs = async {
            let mut known = KnownSongs::default();
            let mut fetches = Vec::new();
            let (playlists, all) = fetch_library_playlists(&self.catalog, token, None, language, cancel).await?;
            known.incomplete = !all;
            for pl in playlists {
                match already_fetched_library_playlists.get(&pl.id) {
                    Some(songs) => known.merge(songs.clone()),
                    None => fetches.push(async move {
                        let (catalog, token) = (&self.catalog, Some(token));
                        fetch_playlist_tracks(catalog, storefront, &pl.id, true, token, None, language, cancel).await
                    }),
                }
            }
            let mut scans = stream::iter(fetches).buffer_unordered(PARALLEL_FETCHES);
            while let Some(scan) = scans.try_next().await? {
                known.merge(scan.known);
            }
            Ok::<_, LibraryError>(known)
        };

        let (library_songs, playlist_songs) = tokio::try_join!(library_songs, playlist_songs)?;
        known.merge(library_songs.known);
        known.merge(playlist_songs);
        if known.incomplete {
            return Err(LibraryError::Incomplete);
        }
        Ok(known)
    }
}

struct OrphanCleanupOutcome {
    removed: usize,
    deferred: Vec<String>,
}

fn too_many_to_clean(unused: usize, total: usize) -> bool {
    unused > CLEAN_FREELY && unused * 10 > total
}

/// The songs among `entries` that are not in `known`, one for each file.
fn unused_songs(
    entries: Vec<(String, IndexEntry)>,
    known: &KnownSongs,
    download_dir: &Path,
    min_age: Option<Duration>,
) -> UnusedSongs {
    let mut found = UnusedSongs::default();
    let Ok(root) = std::fs::canonicalize(download_dir) else { return found };
    let used = files_in_use(&entries, known);
    let mut files = HashSet::new();
    let mut by_path = BTreeMap::new();
    for (id, entry) in entries.into_iter().filter(|(_, e)| !e.own_folder) {
        let Ok(path) = std::fs::canonicalize(&entry.path) else { continue };
        let Some(meta) = std::fs::metadata(&path).ok().filter(|m| m.is_file() && path.starts_with(&root)) else {
            continue;
        };
        files.insert(path.clone());
        // A file whose age is unknown counts as new.
        let age = meta.modified().ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
        if !used.contains(&path) && min_age.is_none_or(|min| age >= min) {
            by_path.insert(path, (id, entry, meta.len()));
        }
    }
    found.total = files.len();
    for (path, (id, entry, bytes)) in by_path {
        if is_where_downloads_go(&path, &root) && (entry.written || has_apple_music_id(&path)) {
            let IndexEntry { title, artist, album, .. } = entry;
            found.songs.push(UnusedSong { id, title, artist, album, bytes });
        } else {
            found.foreign += 1;
        }
    }
    found
}

/// The files of songs that are in `known` or that the user chose a folder for. Two songs can have the
/// same file, and the index can have different paths to it.
fn files_in_use(entries: &[(String, IndexEntry)], known: &KnownSongs) -> HashSet<PathBuf> {
    let used = entries.iter().filter(|(id, e)| e.own_folder || known.has(id, e));
    used.filter_map(|(_, e)| std::fs::canonicalize(&e.path).ok()).collect()
}

/// Downloads go to `Artist/Album/song`. A song anywhere else may be a copy in a folder the user chose,
/// which the index doesn't always know.
fn is_where_downloads_go(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|p| p.components().count() == 3)
}

fn delete_orphaned_tracks(
    candidates: &[String],
    known: &KnownSongs,
    playing: &[String],
    download_dir: &Path,
    index: &DownloadIndex,
    mut on_purged: impl FnMut(&str, &[String]),
) -> OrphanCleanupOutcome {
    let mut removed = 0usize;
    let mut deferred = Vec::new();
    let canonical_root = std::fs::canonicalize(download_dir).ok();
    let used = files_in_use(&index.entries(), known);

    for candidate in candidates {
        let Some((canonical_id, entry)) = index.in_library(candidate) else {
            continue;
        };

        if known.has(&canonical_id, &entry) || known.ids.contains(candidate) {
            continue;
        }

        let is_playing =
            playing.iter().any(|pid| *pid == canonical_id || pid == candidate || entry.aliases.contains(pid));
        if is_playing {
            info!(track = %canonical_id, "Deferring deletion of currently playing track");
            deferred.push(candidate.clone());
            continue;
        }

        // If another kept catalog entry points at the exact same file on disk, keep the file.
        let file = std::fs::canonicalize(&entry.path).ok();
        if file.as_ref().is_some_and(|file| used.contains(file)) {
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

        if !file.zip(canonical_root.as_deref()).is_some_and(|(file, root)| is_where_downloads_go(&file, root)) {
            info!(track = %canonical_id, path = %audio_path.display(), "Keeping a song in a folder of its own");
            continue;
        }

        match delete_track_files(&audio_path, download_dir) {
            Ok(()) => {
                info!(
                    track = %canonical_id,
                    path = %audio_path.display(),
                    "Deleted a song that is in no playlist and not in the library"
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

fn is_inside_download_dir(file_path: &Path, download_dir: &Path, canonical_root: Option<&Path>) -> bool {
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
        let is_root =
            d == download_dir || root_canon.as_deref().zip(std::fs::canonicalize(d).ok()).is_some_and(|(r, c)| r == c);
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
            own_folder: false,
            written: false,
        }
    }

    fn write_song(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut wav = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
        wav.extend(44_100u32.to_le_bytes());
        wav.extend(88_200u32.to_le_bytes());
        wav.extend(b"\x02\0\x10\0data\x04\0\0\0\0\0\0\0");
        std::fs::write(path, wav).unwrap();
    }

    #[test]
    fn finds_only_its_own_downloads_that_nothing_uses() {
        let base = std::env::temp_dir().join(format!("cl-unused-test-{}", uuid::Uuid::new_v4()));
        let dir = base.join("downloads");
        let index = DownloadIndex::load(base.join("index.json"));
        let add = |id: &str, name: &str, written: bool, own_folder: bool| {
            let path = dir.join(name);
            write_song(&path);
            index.record(id, None, IndexEntry { own_folder, written, ..make_entry(&path, vec![]) });
        };
        add("1", "A/A/unused.wav", true, false);
        add("2", "A/A/in library.wav", true, false);
        add("3", "A/A/the user's own.wav", false, false);
        add("4", "Mix/A/A/chosen folder.wav", true, true);
        add("5", "../elsewhere.wav", true, false);
        // Two IDs for one file: unused if both are, used if one is.
        add("6", "B/B/shared.wav", true, false);
        add("7", "B/B/shared.wav", true, false);
        add("8", "B/../B/B/shared with library.wav", true, false);
        add("9", "B/B/shared with library.wav", true, false);
        // The index lost track of the user's choice of folder.
        add("10", "Mix/A/A/copy.wav", true, false);
        // Its file is gone.
        let gone = make_entry(&dir.join("A/A/gone.wav"), vec![]);
        index.record("11", None, IndexEntry { written: true, ..gone });

        let known = KnownSongs::from(HashSet::from(["2", "9"].map(String::from)));
        let found = unused_songs(index.entries(), &known, &dir, None);
        assert_eq!((found.songs.len(), found.foreign, found.total), (2, 2, 6), "{found:?}");
        assert_eq!(found.songs[0].id, "1");
        assert!(found.songs[0].bytes > 40);
        assert!(["6", "7"].contains(&found.songs[1].id.as_str()));
        assert_eq!(unused_songs(index.entries(), &known, &dir, Some(DAY)).songs, []);

        let ids: Vec<String> = index.entries().into_iter().map(|(id, _)| id).filter(|id| id != "3").collect();
        assert_eq!(delete_orphaned_tracks(&ids, &known, &[], &dir, &index, |_, _| {}).removed, 2);
        assert!(!dir.join("A/A/unused.wav").exists() && !dir.join("B/B/shared.wav").exists());
        for kept in [
            "A/A/in library.wav",
            "A/A/the user's own.wav",
            "Mix/A/A/chosen folder.wav",
            "Mix/A/A/copy.wav",
            "B/B/shared with library.wav",
        ] {
            assert!(dir.join(kept).exists(), "{kept}");
        }
        assert!(base.join("elsewhere.wav").exists());
        assert_eq!(unused_songs(index.entries(), &known, &dir, None).songs, []);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn asks_before_cleaning_much_of_the_downloads() {
        assert!(!too_many_to_clean(20, 20));
        assert!(!too_many_to_clean(27, 2889));
        assert!(too_many_to_clean(21, 200));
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
        // Downloaded to a folder the user chose, which happens to be in the library's.
        let f_own = dl_dir.join("Mix").join("06 Own.flac");
        std::fs::create_dir_all(f_own.parent().unwrap()).unwrap();
        std::fs::write(&f_own, b"data").unwrap();
        index.record("700", None, IndexEntry { own_folder: true, ..make_entry(&f_own, vec![]) });

        let keep = KnownSongs::from(HashSet::from(["200", "300_old", "501"].map(String::from)));
        let candidates: Vec<String> =
            ["100", "200", "300", "400", "500", "600", "700"].into_iter().map(String::from).collect();

        let mut purged = Vec::new();
        let outcome = delete_orphaned_tracks(&candidates, &keep, &["400".into()], &dl_dir, &index, |id, _| {
            purged.push(id.to_string())
        });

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
        assert!(f_own.exists());
        assert!(index.get("200").is_some());
        assert!(index.get("300").is_some());
        assert!(index.get("400").is_some());
        assert!(index.get("501").is_some());

        let _ = std::fs::remove_dir_all(&base);
    }
}
