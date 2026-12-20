use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;
use tokio::sync::{broadcast, Notify};
use tracing::{error, info, warn};

use crate::alac::mp4::{decrypt_and_patch_fragment, read_and_transform_init, read_next_fragment};
use crate::apple::catalog::{CatalogClient, SongInfo};
use crate::apple::hls::{CbcsMediaPlaylist, HlsError, MasterPlaylist};
use crate::apple::library::{
    fetch_album_tracks, fetch_library_songs, fetch_playlist_tracks, resolve_library_song,
    LibraryError, ResolvedTrack,
};
use crate::apple::lyrics::fetch_track_lyrics;
use crate::config::EngineConfig;
use crate::drm::{DrmError, DrmManager, FairPlayKeySession};
use crate::download_index::{scan_untracked, DownloadIndex, IndexEntry};
use crate::settings::{DownloadFormat, EngineSettings, SettingsStore, MAX_PARALLEL_DOWNLOADS};
use crate::transcode::{transcode_m4a_to_output, FlacOptions, TrackMetadata};

const MAX_ARTWORK_CACHE_ENTRIES: usize = 64;
const MAX_DECRYPT_ATTEMPTS: usize = 3;
const STREAM_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadItemStatus {
    Queued,
    Downloading,
    Encoding,
    Tagging,
    Completed,
    Skipped,
    Failed,
    Cancelled,
}

impl DownloadItemStatus {
    fn is_pending_or_active(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Downloading | Self::Encoding | Self::Tagging
        )
    }

    fn is_finished(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Skipped | Self::Failed | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsStatus {
    Pending,
    Downloaded,
    None,
    Disabled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadJobSnapshot {
    pub id: String,
    pub track_id: String,
    /// The ID the job was requested with (a library `i.…` ID stays here after it resolves).
    pub source_id: String,
    /// The album or playlist this job was queued from, as `<type>:<id>` (e.g. `albums:123`).
    pub group: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub status: DownloadItemStatus,
    pub stage: Option<String>,
    pub progress_pct: u8,
    pub bytes_downloaded: u64,
    pub total_bytes: Option<u64>,
    pub format: Option<String>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    pub output_path: Option<String>,
    pub lyrics_status: LyricsStatus,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloadSummary {
    pub state: String,
    pub paused: bool,
    pub scan_message: Option<String>,
    pub scan_error: Option<String>,
    pub scan_found: usize,
    pub total: usize,
    pub queued: usize,
    pub completed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cancelled: usize,
    /// First of `active_items`, kept for older clients.
    pub active: Option<DownloadJobSnapshot>,
    pub active_items: Vec<DownloadJobSnapshot>,
    pub max_parallel: usize,
    pub groups: Vec<GroupProgress>,
    /// Up to `MAX_FAILURE_NOTES` failed jobs, most recently queued first.
    pub failures: Vec<FailureNote>,
}

/// Why a job failed, for showing next to its album, playlist or the downloads card.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FailureNote {
    pub title: Option<String>,
    pub error: String,
}

const MAX_FAILURE_NOTES: usize = 3;

fn failure_note(job: &DownloadJob) -> Option<FailureNote> {
    if job.snap.status != DownloadItemStatus::Failed {
        return None;
    }
    Some(FailureNote {
        title: job.snap.title.clone(),
        error: job.snap.error.clone().unwrap_or_else(|| "Unknown error".into()),
    })
}

/// Progress of every album or playlist that has jobs in the list.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GroupProgress {
    pub id: String,
    pub total: usize,
    /// Completed or skipped (already on disk).
    pub done: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub active: usize,
    pub queued: usize,
    /// 0..=100, counting partial progress of active jobs.
    pub progress_pct: u8,
    /// Up to `MAX_FAILURE_NOTES` failed jobs in this group, most recently queued first.
    pub failures: Vec<FailureNote>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadLookupItem {
    pub id: String,
    pub job_id: String,
    pub status: DownloadItemStatus,
    pub progress_pct: u8,
    pub error: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DownloadLookupRequest {
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadsPage {
    pub summary: DownloadSummary,
    pub items: Vec<DownloadJobSnapshot>,
    pub total_items: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EnqueueTrackInput {
    pub track_id: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct EnqueueRequest {
    pub tracks: Vec<EnqueueTrackInput>,
    pub group: Option<String>,
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub developer_token: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub acknowledge_tos: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct AlbumDownloadRequest {
    pub album_id: String,
    #[serde(default)]
    pub is_library: bool,
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub developer_token: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub acknowledge_tos: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct PlaylistDownloadRequest {
    pub playlist_id: String,
    #[serde(default)]
    pub is_library: bool,
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub developer_token: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub acknowledge_tos: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct LibraryDownloadRequest {
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub developer_token: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub acknowledge_tos: bool,
}

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("First-download Terms of Service warning has not been acknowledged")]
    TosRequired,
    #[error("FairPlay DRM is not ready — sign in with Apple ID first")]
    DrmNotReady,
    #[error("Apple Music user token is unavailable — sign in again or scan from Cider")]
    NoMusicToken,
    #[error("A library scan is already running")]
    AlreadyScanning,
    #[error("Apple Music library auth failed: {0}")]
    AuthFailed(String),
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Upstream(String),
}

#[derive(Debug, Error)]
pub enum FolderPickerError {
    #[error("No native folder picker (zenity, kdialog, or yad) is installed")]
    #[cfg_attr(windows, allow(dead_code))] // Windows always has its shell dialog
    Unavailable,
    #[error("Folder picker failed: {0}")]
    Failed(String),
}

#[derive(Debug, Clone)]
struct DownloadJob {
    snap: DownloadJobSnapshot,
    storefront: Option<String>,
    language: Option<String>,
    developer_token: Option<String>,
    overwrite: bool,
}

struct DownloadState {
    jobs: Vec<DownloadJob>,
    paused: bool,
    scanning: bool,
    scan_message: Option<String>,
    scan_error: Option<String>,
    scan_found: usize,
    scan_cancel: Option<Arc<AtomicBool>>,
    /// Running jobs: job id -> cancel flag.
    active: HashMap<String, Arc<AtomicBool>>,
}

struct ArtworkCache {
    order: VecDeque<String>,
    entries: HashMap<String, (Vec<u8>, String)>,
}

impl ArtworkCache {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    fn get(&self, url: &str) -> Option<(Vec<u8>, String)> {
        self.entries.get(url).cloned()
    }

    fn insert(&mut self, url: String, data: Vec<u8>, mime: String) {
        if self.entries.contains_key(&url) {
            return;
        }
        while self.order.len() >= MAX_ARTWORK_CACHE_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        self.order.push_back(url.clone());
        self.entries.insert(url, (data, mime));
    }
}

pub struct DownloadManager {
    config: EngineConfig,
    settings: Arc<SettingsStore>,
    catalog: Arc<CatalogClient>,
    stream_http: reqwest::Client,
    drm: Arc<DrmManager>,
    state: Mutex<DownloadState>,
    notify: Notify,
    events_tx: broadcast::Sender<DownloadSummary>,
    artwork_cache: Mutex<ArtworkCache>,
    index: Arc<DownloadIndex>,
    /// Untracked files the index scan could not match, so later scans skip them.
    unmatched_paths: Mutex<HashSet<String>>,
    /// Where the job list is saved so it survives engine restarts.
    queue_path: PathBuf,
    /// Job IDs and statuses at the last save; progress ticks do not trigger a write.
    saved_queue_signature: Mutex<u64>,
    /// Serializes temp-file writes to `downloads-queue.json.tmp`.
    queue_save_lock: Mutex<()>,
}

/// On-disk form of the job list (`downloads-queue.json`).
#[derive(Serialize, Deserialize, Default)]
struct SavedQueue {
    paused: bool,
    jobs: Vec<SavedJob>,
}

#[derive(Serialize, Deserialize)]
struct SavedJob {
    snap: DownloadJobSnapshot,
    storefront: Option<String>,
    language: Option<String>,
    overwrite: bool,
}

/// Loads a saved job list. Jobs that were running when the engine stopped are queued again.
fn load_saved_queue(path: &Path) -> (Vec<DownloadJob>, bool) {
    let Some(saved) = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SavedQueue>(&bytes).ok())
    else {
        return (Vec::new(), false);
    };
    let jobs = saved
        .jobs
        .into_iter()
        .map(|j| {
            let mut snap = j.snap;
            if snap.status.is_pending_or_active() {
                snap.status = DownloadItemStatus::Queued;
                snap.stage = None;
                snap.progress_pct = 0;
                snap.bytes_downloaded = 0;
            }
            DownloadJob {
                snap,
                storefront: j.storefront,
                language: j.language,
                // Plugin tokens expire; the engine fetches its own when this is empty.
                developer_token: None,
                overwrite: j.overwrite,
            }
        })
        .collect();
    (jobs, saved.paused)
}

fn queue_signature(st: &DownloadState) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    st.paused.hash(&mut h);
    for j in &st.jobs {
        j.snap.id.hash(&mut h);
        j.snap.track_id.hash(&mut h);
        (j.snap.status as u8).hash(&mut h);
    }
    h.finish()
}

impl DownloadManager {
    pub fn new(
        config: EngineConfig,
        settings: Arc<SettingsStore>,
        catalog: Arc<CatalogClient>,
        drm: Arc<DrmManager>,
        spawn_worker: bool,
    ) -> Arc<Self> {
        let dl_tmp = config.cache_dir.join("dl-tmp");
        let _ = std::fs::remove_dir_all(&dl_tmp);

        let stream_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .user_agent(STREAM_USER_AGENT)
            .build()
            .expect("reqwest streaming client");

        let (events_tx, _) = broadcast::channel(64);
        let index = Arc::new(DownloadIndex::load(config.config_dir.join("downloads-index.json")));
        let queue_path = config.config_dir.join("downloads-queue.json");
        let (jobs, paused) = load_saved_queue(&queue_path);
        if !jobs.is_empty() {
            info!(jobs = jobs.len(), "Restored download list from the last run");
        }
        let mgr = Arc::new(Self {
            config,
            settings,
            catalog,
            stream_http,
            drm,
            state: Mutex::new(DownloadState {
                jobs,
                paused,
                scanning: false,
                scan_message: None,
                scan_error: None,
                scan_found: 0,
                scan_cancel: None,
                active: HashMap::new(),
            }),
            notify: Notify::new(),
            events_tx,
            artwork_cache: Mutex::new(ArtworkCache::new()),
            index,
            unmatched_paths: Mutex::new(HashSet::new()),
            queue_path,
            saved_queue_signature: Mutex::new(0),
            queue_save_lock: Mutex::new(()),
        });

        if spawn_worker {
            Self::spawn_worker_loop(Arc::clone(&mgr));
            Self::spawn_index_scan(Arc::clone(&mgr));
        }
        mgr
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DownloadSummary> {
        self.events_tx.subscribe()
    }

    fn emit(&self) {
        self.save_queue_if_changed();
        let summary = self.summary();
        let _ = self.events_tx.send(summary);
    }

    /// Writes the job list when a job was added, removed or changed status.
    fn save_queue_if_changed(&self) {
        let _save_guard = self.queue_save_lock.lock().unwrap();
        let json = {
            let st = self.state.lock().unwrap();
            let signature = queue_signature(&st);
            let mut saved = self.saved_queue_signature.lock().unwrap();
            if *saved == signature {
                return;
            }
            *saved = signature;
            let queue = SavedQueue {
                paused: st.paused,
                jobs: st
                    .jobs
                    .iter()
                    .map(|j| SavedJob {
                        snap: j.snap.clone(),
                        storefront: j.storefront.clone(),
                        language: j.language.clone(),
                        overwrite: j.overwrite,
                    })
                    .collect(),
            };
            match serde_json::to_vec(&queue) {
                Ok(json) => json,
                Err(_) => return,
            }
        };
        let tmp = self.queue_path.with_extension("json.tmp");
        let result = self
            .queue_path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&tmp, json))
            .and_then(|_| std::fs::rename(&tmp, &self.queue_path));
        if let Err(e) = result {
            warn!(error = %e, path = %self.queue_path.display(), "Could not save download list");
        }
    }

    pub fn summary(&self) -> DownloadSummary {
        let max = self.max_parallel();
        let st = self.state.lock().unwrap();
        summarize_locked(&st, max)
    }

    pub fn list(&self, status_filter: Option<DownloadItemStatus>, offset: usize, limit: usize) -> DownloadsPage {
        let st = self.state.lock().unwrap();
        let summary = summarize_locked(&st, self.max_parallel());
        let filtered: Vec<&DownloadJob> = st
            .jobs
            .iter()
            .filter(|j| status_filter.is_none_or(|f| j.snap.status == f))
            .collect();
        let total_items = filtered.len();
        let bounded_limit = limit.clamp(1, 500);
        let items = filtered
            .into_iter()
            .skip(offset)
            .take(bounded_limit)
            .map(|j| j.snap.clone())
            .collect();
        DownloadsPage {
            summary,
            items,
            total_items,
        }
    }

    pub(crate) fn ensure_ready_and_tos(&self, acknowledge_tos: bool) -> Result<EngineSettings, DownloadError> {
        if !self.drm.is_ready() {
            return Err(DownloadError::DrmNotReady);
        }
        let mut settings = self.settings.get();
        if !settings.download_tos_acknowledged {
            if acknowledge_tos {
                settings = self
                    .settings
                    .acknowledge_download_tos()
                    .map_err(|e| DownloadError::BadRequest(e.to_string()))?;
            } else {
                return Err(DownloadError::TosRequired);
            }
        }
        Ok(settings)
    }

    /// Enqueues missing tracks from a synced playlist. Tracks already in the download index
    /// or already queued/active are skipped. When `include_previously_failed` is false, tracks
    /// that already have a failed/skipped job in the current list are not re-queued on every
    /// background poll.
    pub(crate) fn enqueue_sync_tracks(
        &self,
        tracks: Vec<ResolvedTrack>,
        storefront: Option<String>,
        language: Option<String>,
        group: Option<String>,
        include_previously_failed: bool,
    ) -> usize {
        let mut to_enqueue = Vec::new();
        {
            let st = self.state.lock().unwrap();
            let pending_or_active: HashSet<&str> = st
                .jobs
                .iter()
                .filter(|j| j.snap.status.is_pending_or_active())
                .flat_map(|j| [j.snap.track_id.as_str(), j.snap.source_id.as_str()])
                .collect();
            let finished_bad: HashSet<&str> = if include_previously_failed {
                HashSet::new()
            } else {
                st.jobs
                    .iter()
                    .filter(|j| matches!(j.snap.status, DownloadItemStatus::Failed | DownloadItemStatus::Skipped))
                    .flat_map(|j| [j.snap.track_id.as_str(), j.snap.source_id.as_str()])
                    .collect()
            };
            for t in tracks {
                if pending_or_active.contains(t.track_id.as_str()) {
                    continue;
                }
                if finished_bad.contains(t.track_id.as_str()) {
                    continue;
                }
                if self.index.get(&t.track_id).is_some() {
                    continue;
                }
                to_enqueue.push(t);
            }
        }
        let count = to_enqueue.len();
        if count > 0 {
            self.enqueue_resolved(to_enqueue, storefront, language, None, false, group);
        }
        count
    }

    /// Cancels any active/queued download and removes finished entries for a track whose
    /// downloaded file was removed by playlist sync.
    pub(crate) fn purge_track(&self, catalog_id: &str, aliases: &[String]) {
        let mut keys: HashSet<&str> = HashSet::with_capacity(1 + aliases.len());
        keys.insert(catalog_id);
        for a in aliases {
            keys.insert(a.as_str());
        }
        let mut changed = false;
        {
            let mut st = self.state.lock().unwrap();
            let DownloadState { jobs, active, .. } = &mut *st;
            for job in jobs.iter() {
                let matches = keys.contains(job.snap.track_id.as_str())
                    || keys.contains(job.snap.source_id.as_str());
                if matches {
                    if let Some(cancel) = active.get(&job.snap.id) {
                        cancel.store(true, Ordering::SeqCst);
                    }
                }
            }
            let before = jobs.len();
            jobs.retain(|j| {
                let matches = keys.contains(j.snap.track_id.as_str())
                    || keys.contains(j.snap.source_id.as_str());
                !matches || active.contains_key(&j.snap.id)
            });
            if jobs.len() != before {
                changed = true;
            }
        }
        if changed {
            self.emit();
        }
    }

    pub fn enqueue(&self, req: EnqueueRequest) -> Result<DownloadSummary, DownloadError> {
        self.ensure_ready_and_tos(req.acknowledge_tos)?;
        let tracks: Vec<ResolvedTrack> = req
            .tracks
            .into_iter()
            .filter_map(|t| {
                let id = t.track_id.trim().to_string();
                if id.is_empty() {
                    None
                } else {
                    Some(ResolvedTrack {
                        track_id: id,
                        title: t.title,
                        artist: t.artist,
                        album: t.album,
                    })
                }
            })
            .collect();

        if tracks.is_empty() {
            return Err(DownloadError::BadRequest(
                "No valid track IDs provided".into(),
            ));
        }

        let summary = self.enqueue_resolved(
            tracks,
            req.storefront,
            req.language,
            req.developer_token,
            req.overwrite,
            clean_group(req.group.as_deref()),
        );
        Ok(summary)
    }

    fn enqueue_resolved(
        &self,
        tracks: Vec<ResolvedTrack>,
        storefront: Option<String>,
        language: Option<String>,
        developer_token: Option<String>,
        overwrite: bool,
        group: Option<String>,
    ) -> DownloadSummary {
        {
            let mut st = self.state.lock().unwrap();
            let mut active_ids: HashSet<String> = st
                .jobs
                .iter()
                .filter(|j| j.snap.status.is_pending_or_active())
                .map(|j| j.snap.track_id.clone())
                .collect();

            for t in tracks {
                if !active_ids.insert(t.track_id.clone()) {
                    continue;
                }
                st.jobs.push(DownloadJob {
                    snap: DownloadJobSnapshot {
                        id: uuid::Uuid::new_v4().to_string(),
                        source_id: t.track_id.clone(),
                        group: group.clone(),
                        track_id: t.track_id,
                        title: t.title,
                        artist: t.artist,
                        album: t.album,
                        status: DownloadItemStatus::Queued,
                        stage: Some("Queued".into()),
                        progress_pct: 0,
                        bytes_downloaded: 0,
                        total_bytes: None,
                        format: None,
                        sample_rate: None,
                        bit_depth: None,
                        output_path: None,
                        lyrics_status: LyricsStatus::Pending,
                        error: None,
                    },
                    storefront: storefront.clone(),
                    language: language.clone(),
                    developer_token: developer_token.clone(),
                    overwrite,
                });
            }
        }
        self.notify.notify_one();
        self.emit();
        self.summary()
    }

    pub async fn start_album_download(
        &self,
        req: AlbumDownloadRequest,
    ) -> Result<DownloadSummary, DownloadError> {
        let settings = self.ensure_ready_and_tos(req.acknowledge_tos)?;
        let storefront = req
            .storefront
            .as_deref()
            .and_then(valid_storefront)
            .or_else(|| self.drm.storefront_id())
            .or_else(|| valid_storefront(&settings.storefront))
            .unwrap_or_else(|| "us".into());
        let language = req.language.clone().unwrap_or_else(|| settings.language.clone());
        let music_token = self.drm.music_user_token();
        if req.is_library && music_token.is_none() {
            return Err(DownloadError::NoMusicToken);
        }

        let cancel = AtomicBool::new(false);
        let scan = fetch_album_tracks(
            &self.catalog,
            &storefront,
            &req.album_id,
            req.is_library,
            music_token.as_deref(),
            req.developer_token.as_deref(),
            &language,
            &cancel,
        )
        .await
        .map_err(map_library_error)?;

        if scan.tracks.is_empty() {
            return Err(DownloadError::BadRequest(
                "No downloadable catalog tracks found in this album".into(),
            ));
        }

        Ok(self.enqueue_resolved(
            scan.tracks,
            Some(storefront),
            Some(language),
            req.developer_token,
            req.overwrite,
            Some(group_key(if req.is_library { "library-albums" } else { "albums" }, &req.album_id)),
        ))
    }

    pub async fn start_playlist_download(
        &self,
        req: PlaylistDownloadRequest,
    ) -> Result<DownloadSummary, DownloadError> {
        let settings = self.ensure_ready_and_tos(req.acknowledge_tos)?;
        let storefront = req
            .storefront
            .as_deref()
            .and_then(valid_storefront)
            .or_else(|| self.drm.storefront_id())
            .or_else(|| valid_storefront(&settings.storefront))
            .unwrap_or_else(|| "us".into());
        let language = req.language.clone().unwrap_or_else(|| settings.language.clone());
        let music_token = self.drm.music_user_token();
        if req.is_library && music_token.is_none() {
            return Err(DownloadError::NoMusicToken);
        }

        let cancel = AtomicBool::new(false);
        let scan = fetch_playlist_tracks(
            &self.catalog,
            &storefront,
            &req.playlist_id,
            req.is_library,
            music_token.as_deref(),
            req.developer_token.as_deref(),
            &language,
            &cancel,
        )
        .await
        .map_err(map_library_error)?;

        if scan.tracks.is_empty() {
            return Err(DownloadError::BadRequest(
                "No downloadable catalog tracks found in this playlist".into(),
            ));
        }

        Ok(self.enqueue_resolved(
            scan.tracks,
            Some(storefront),
            Some(language),
            req.developer_token,
            req.overwrite,
            Some(group_key(if req.is_library { "library-playlists" } else { "playlists" }, &req.playlist_id)),
        ))
    }

    pub fn start_library_download(
        self: &Arc<Self>,
        req: LibraryDownloadRequest,
    ) -> Result<DownloadSummary, DownloadError> {
        let settings = self.ensure_ready_and_tos(req.acknowledge_tos)?;
        let music_token = self
            .drm
            .music_user_token()
            .ok_or(DownloadError::NoMusicToken)?;
        let storefront = req
            .storefront
            .as_deref()
            .and_then(valid_storefront)
            .or_else(|| self.drm.storefront_id())
            .or_else(|| valid_storefront(&settings.storefront))
            .unwrap_or_else(|| "us".into());
        let language = req.language.clone().unwrap_or_else(|| settings.language.clone());

        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut st = self.state.lock().unwrap();
            if st.scanning {
                return Err(DownloadError::AlreadyScanning);
            }
            st.scanning = true;
            st.scan_message = Some("Scanning Apple Music library…".into());
            st.scan_error = None;
            st.scan_found = 0;
            st.scan_cancel = Some(Arc::clone(&cancel));
        }
        self.emit();

        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let res = fetch_library_songs(
                &mgr.catalog,
                &music_token,
                req.developer_token.as_deref(),
                &language,
                &cancel,
                |found, total| {
                    let mut st = mgr.state.lock().unwrap();
                    st.scan_found = found;
                    st.scan_message = Some(match total {
                        Some(t) if t > 0 => format!("Scanning library ({found} / {t} songs)…"),
                        _ => format!("Scanning library ({found} songs found)…"),
                    });
                    drop(st);
                    mgr.emit();
                },
            )
            .await;

            match res {
                Ok(scan) => {
                    let count = scan.tracks.len();
                    let skipped = scan.skipped_unmatched;
                    {
                        let mut st = mgr.state.lock().unwrap();
                        st.scanning = false;
                        st.scan_cancel = None;
                        st.scan_found = count;
                        st.scan_error = None;
                        st.scan_message = Some(if skipped > 0 {
                            format!("Found {count} songs ({skipped} unmatched uploads skipped)")
                        } else {
                            format!("Found {count} library songs")
                        });
                    }
                    if !scan.tracks.is_empty() {
                        mgr.enqueue_resolved(
                            scan.tracks,
                            Some(storefront),
                            Some(language),
                            req.developer_token,
                            req.overwrite,
                            Some("library".into()),
                        );
                    } else {
                        mgr.emit();
                    }
                }
                Err(LibraryError::Cancelled) => {
                    let mut st = mgr.state.lock().unwrap();
                    st.scanning = false;
                    st.scan_cancel = None;
                    st.scan_message = Some("Library scan cancelled".into());
                    drop(st);
                    mgr.emit();
                }
                Err(err) => {
                    warn!(error = %err, "Library scan failed");
                    let mut st = mgr.state.lock().unwrap();
                    st.scanning = false;
                    st.scan_cancel = None;
                    st.scan_error = Some(err.to_string());
                    st.scan_message = None;
                    drop(st);
                    mgr.emit();
                }
            }
        });

        Ok(self.summary())
    }

    pub fn pause(&self) -> DownloadSummary {
        {
            let mut st = self.state.lock().unwrap();
            st.paused = true;
        }
        self.emit();
        self.summary()
    }

    pub fn resume(&self) -> DownloadSummary {
        {
            let mut st = self.state.lock().unwrap();
            st.paused = false;
        }
        self.notify.notify_one();
        self.emit();
        self.summary()
    }

    pub fn cancel_all(&self) -> DownloadSummary {
        {
            let mut st = self.state.lock().unwrap();
            st.paused = false;
            if let Some(ref c) = st.scan_cancel {
                c.store(true, Ordering::SeqCst);
            }
            for c in st.active.values() {
                c.store(true, Ordering::SeqCst);
            }
            for job in &mut st.jobs {
                if job.snap.status == DownloadItemStatus::Queued {
                    job.snap.status = DownloadItemStatus::Cancelled;
                    job.snap.stage = Some("Cancelled".into());
                }
            }
        }
        self.notify.notify_one();
        self.emit();
        self.summary()
    }

    pub fn cancel_item(&self, id: &str) -> bool {
        let mut found = false;
        {
            let mut st = self.state.lock().unwrap();
            let active_cancel = st.active.get(id).cloned();
            if let Some(job) = st.jobs.iter_mut().find(|j| j.snap.id == id) {
                found = true;
                if let Some(c) = active_cancel {
                    c.store(true, Ordering::SeqCst);
                } else if job.snap.status == DownloadItemStatus::Queued {
                    job.snap.status = DownloadItemStatus::Cancelled;
                    job.snap.stage = Some("Cancelled".into());
                }
            }
        }
        if found {
            self.emit();
        }
        found
    }

    pub fn retry_failed(&self, id: Option<&str>) -> DownloadSummary {
        let mut retried = 0usize;
        {
            let mut st = self.state.lock().unwrap();
            for job in &mut st.jobs {
                let matches = match id {
                    Some(target) => {
                        job.snap.id == target
                            && matches!(
                                job.snap.status,
                                DownloadItemStatus::Failed | DownloadItemStatus::Cancelled
                            )
                    }
                    None => job.snap.status == DownloadItemStatus::Failed,
                };
                if matches {
                    job.snap.status = DownloadItemStatus::Queued;
                    job.snap.stage = Some("Queued".into());
                    job.snap.progress_pct = 0;
                    job.snap.bytes_downloaded = 0;
                    job.snap.total_bytes = None;
                    job.snap.error = None;
                    job.snap.lyrics_status = LyricsStatus::Pending;
                    retried += 1;
                }
            }
        }
        if retried > 0 {
            self.notify.notify_one();
            self.emit();
        }
        self.summary()
    }

    pub fn clear_finished(&self) -> DownloadSummary {
        {
            let mut st = self.state.lock().unwrap();
            let DownloadState { jobs, active, .. } = &mut *st;
            jobs.retain(|j| !j.snap.status.is_finished() || active.contains_key(&j.snap.id));
            if st.jobs.is_empty() && !st.scanning {
                st.scan_message = None;
                st.scan_error = None;
            }
        }
        self.emit();
        self.summary()
    }

    /// Wakes the dispatcher, e.g. after the parallel-downloads setting changes.
    pub fn wake(self: &Arc<Self>) {
        self.notify.notify_one();
        self.emit();
        // The download folder may have changed.
        Self::spawn_index_scan(Arc::clone(self));
    }

    /// Statuses of the newest job for each requested ID (catalog or library `i.…` ID).
    pub fn lookup(&self, ids: &[String]) -> Vec<DownloadLookupItem> {
        let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let st = self.state.lock().unwrap();
        let mut found: HashMap<&str, &DownloadJob> = HashMap::new();
        for job in &st.jobs {
            for key in [job.snap.source_id.as_str(), job.snap.track_id.as_str()] {
                if wanted.contains(key) {
                    found.insert(key, job);
                }
            }
        }
        let mut items: Vec<DownloadLookupItem> = found
            .into_iter()
            .filter(|(id, job)| {
                // A failed or cancelled retry must not hide a copy that is already on disk.
                job.snap.status.is_pending_or_active()
                    || matches!(job.snap.status, DownloadItemStatus::Completed | DownloadItemStatus::Skipped)
                    || self.index.get(id).is_none()
            })
            .map(|(id, job)| DownloadLookupItem {
                id: id.to_string(),
                job_id: job.snap.id.clone(),
                status: job.snap.status,
                progress_pct: job.snap.progress_pct,
                error: job.snap.error.clone(),
            })
            .collect();
        drop(st);
        let answered: HashSet<String> = items.iter().map(|i| i.id.clone()).collect();
        for id in ids.iter().filter(|id| !answered.contains(id.as_str())) {
            if self.index.get(id).is_some() {
                items.push(DownloadLookupItem {
                    id: id.clone(),
                    job_id: String::new(),
                    status: DownloadItemStatus::Completed,
                    progress_pct: 100,
                    error: None,
                });
            }
        }
        items
    }

    pub fn index(&self) -> Arc<DownloadIndex> {
        Arc::clone(&self.index)
    }

    #[allow(clippy::too_many_arguments)]
    /// Lets lookups by a retired song ID find the file saved under its current ID.
    fn alias_in_index(&self, catalog_id: &str, alias: &str) {
        if let Some((key, entry)) = self.index.get(catalog_id) {
            self.index.record(&key, Some(alias), entry);
        }
    }

    fn record_in_index(
        &self,
        job: &DownloadJob,
        catalog_id: &str,
        song: &SongInfo,
        path: &Path,
        format: DownloadFormat,
        sample_rate: u32,
        bit_depth: u32,
    ) {
        self.index.record(
            catalog_id,
            Some(job.snap.source_id.as_str()),
            IndexEntry {
                path: path.to_string_lossy().into_owned(),
                format: format.extension().to_uppercase(),
                sample_rate,
                bit_depth,
                title: Some(song.name.clone()),
                artist: Some(song.artist_name.clone()),
                album: Some(song.album_name.clone()),
                isrc: song.isrc.clone(),
                aliases: Vec::new(),
            },
        );
    }

    /// Adds files in the download folder that the index does not know: by their
    /// `APPLE_MUSIC_ID` tag, or by ISRC through the catalog for files saved before that tag.
    fn spawn_index_scan(mgr: Arc<Self>) {
        tokio::spawn(async move {
            let dir = mgr.settings.get().resolved_download_dir();
            let mut known = mgr.index.known_paths();
            known.extend(mgr.unmatched_paths.lock().unwrap().iter().cloned());
            let scanned = match tokio::task::spawn_blocking(move || scan_untracked(&dir, &known)).await {
                Ok(s) => s,
                Err(_) => return,
            };
            if scanned.is_empty() {
                return;
            }
            let mut by_isrc: HashMap<String, Vec<IndexEntry>> = HashMap::new();
            let mut unmatched = Vec::new();
            for file in scanned {
                match (file.apple_id, file.entry.isrc.clone()) {
                    (Some(id), _) => mgr.index.record(&id, None, file.entry),
                    (None, Some(isrc)) => by_isrc.entry(isrc).or_default().push(file.entry),
                    (None, None) => unmatched.push(file.entry.path),
                }
            }
            let storefront = mgr
                .drm
                .storefront_id()
                .or_else(|| valid_storefront(&mgr.settings.get().storefront))
                .unwrap_or_else(|| "us".into());
            let isrcs: Vec<String> = by_isrc.keys().cloned().collect();
            let mut matched_isrcs = HashSet::new();
            for chunk in isrcs.chunks(25) {
                match mgr.catalog.song_ids_by_isrc(&storefront, chunk).await {
                    Ok(pairs) => {
                        for (isrc, id) in pairs {
                            if let Some(entries) = by_isrc.get(&isrc) {
                                // Several files can share an ISRC; any of them plays the song.
                                mgr.index.record(&id, None, entries[0].clone());
                                matched_isrcs.insert(isrc);
                            }
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "ISRC lookup for existing downloads failed");
                        return; // retried on the next scan
                    }
                }
            }
            for (isrc, entries) in by_isrc {
                if !matched_isrcs.contains(&isrc) {
                    unmatched.extend(entries.into_iter().map(|e| e.path));
                }
            }
            mgr.unmatched_paths.lock().unwrap().extend(unmatched);
            info!(entries = mgr.index.known_paths().len(), "Download index updated from download folder");
            mgr.emit();
        });
    }

    /// One dispatcher fills up to `max_parallel_downloads` slots; each job runs in its own task
    /// and frees its slot (even on panic) through `SlotGuard`.
    fn spawn_worker_loop(mgr: Arc<Self>) {
        tokio::spawn(async move {
            loop {
                let max = mgr.max_parallel();
                let mut started = Vec::new();
                {
                    let mut st = mgr.state.lock().unwrap();
                    // Right after a restart the saved session is still resuming; queued
                    // jobs would fail with "DRM not ready", so hold them for a moment.
                    let drm_starting = mgr.drm.is_signing_in();
                    while !drm_starting && !st.paused && st.active.len() < max {
                        let Some(job) = st
                            .jobs
                            .iter_mut()
                            .find(|j| j.snap.status == DownloadItemStatus::Queued)
                        else {
                            break;
                        };
                        let cancel = Arc::new(AtomicBool::new(false));
                        let job_id = job.snap.id.clone();
                        job.snap.status = DownloadItemStatus::Downloading;
                        job.snap.stage = Some("Fetching track metadata…".into());
                        job.snap.progress_pct = 0;
                        let cloned = job.clone();
                        st.active.insert(job_id.clone(), Arc::clone(&cancel));
                        started.push((job_id, cloned, cancel));
                    }
                }

                if started.is_empty() {
                    if mgr.drm.is_signing_in() {
                        let _ = tokio::time::timeout(Duration::from_secs(1), mgr.notify.notified()).await;
                    } else {
                        mgr.notify.notified().await;
                    }
                    continue;
                }
                mgr.emit();
                for (job_id, job, cancel) in started {
                    let worker = Arc::clone(&mgr);
                    tokio::spawn(async move {
                        let _slot = SlotGuard { mgr: Arc::clone(&worker), job_id: job_id.clone() };
                        worker.process_job(&job_id, job, &cancel).await;
                    });
                }
            }
        });
    }

    fn max_parallel(&self) -> usize {
        usize::from(self.settings.get().max_parallel_downloads.clamp(1, MAX_PARALLEL_DOWNLOADS))
    }

    fn update_job(&self, job_id: &str, f: impl FnOnce(&mut DownloadJobSnapshot)) {
        {
            let mut st = self.state.lock().unwrap();
            if let Some(job) = st.jobs.iter_mut().find(|j| j.snap.id == job_id) {
                f(&mut job.snap);
            }
        }
        self.emit();
    }

    async fn process_job(&self, job_id: &str, job: DownloadJob, cancel: &Arc<AtomicBool>) {
        let settings = self.settings.get();
        let storefront = job
            .storefront
            .as_deref()
            .and_then(valid_storefront)
            .or_else(|| self.drm.storefront_id())
            .or_else(|| valid_storefront(&settings.storefront))
            .unwrap_or_else(|| "us".into());
        let language = job.language.clone().unwrap_or_else(|| settings.language.clone());
        let mut track_id = job.snap.track_id.clone();

        if cancel.load(Ordering::SeqCst) {
            self.mark_cancelled(job_id);
            return;
        }
        if !job.overwrite && self.skip_if_indexed(job_id, &[&job.snap.source_id, &track_id], None) {
            return;
        }
        if !self.drm.is_ready() {
            self.mark_failed(job_id, "FairPlay DRM is not ready — sign in again");
            return;
        }

        if track_id.starts_with("i.") {
            let Some(mut_tok) = self.drm.music_user_token() else {
                self.mark_failed(job_id, "Cannot resolve library track without Apple Music user token");
                return;
            };
            match resolve_library_song(
                &self.catalog,
                &track_id,
                &mut_tok,
                job.developer_token.as_deref(),
                &language,
            )
            .await
            {
                Ok(Some(resolved)) => {
                    track_id = resolved.track_id;
                    if !job.overwrite
                        && self.skip_if_indexed(job_id, &[&track_id], Some(&job.snap.source_id))
                    {
                        return;
                    }
                    self.update_job(job_id, |snap| {
                        snap.track_id = track_id.clone();
                        if resolved.title.is_some() {
                            snap.title = resolved.title;
                        }
                        if resolved.artist.is_some() {
                            snap.artist = resolved.artist;
                        }
                        if resolved.album.is_some() {
                            snap.album = resolved.album;
                        }
                    });
                }
                Ok(None) => {
                    self.mark_skipped(job_id, "Uploaded track has no Apple Music catalog stream", LyricsStatus::None);
                    return;
                }
                Err(e) => {
                    self.mark_failed(job_id, &format!("Library track lookup failed: {e}"));
                    return;
                }
            }
        }

        // 1. Fetch catalog metadata
        let song = match self
            .catalog
            .fetch_song(&storefront, &track_id, &language, job.developer_token.as_deref())
            .await
        {
            Ok(s) => s,
            Err(e) => {
                self.mark_failed(job_id, &format!("Catalog lookup failed: {e}"));
                return;
            }
        };

        // Apple retired the requested ID (re-released album); continue under the current one.
        let retired_id = (song.id != track_id).then(|| std::mem::replace(&mut track_id, song.id.clone()));
        if let Some(old) = retired_id.as_deref() {
            if !job.overwrite && self.skip_if_indexed(job_id, &[&track_id], Some(old)) {
                return;
            }
        }

        self.update_job(job_id, |snap| {
            snap.track_id = track_id.clone();
            snap.title = Some(song.name.clone());
            snap.artist = Some(song.artist_name.clone());
            snap.album = Some(song.album_name.clone());
            snap.stage = Some("Resolving lossless stream…".into());
        });

        let Some(ref enhanced_hls) = song.enhanced_hls else {
            self.mark_skipped(job_id, "No lossless stream available", LyricsStatus::None);
            return;
        };

        // 2. Select ALAC variant
        let master = match MasterPlaylist::fetch(self.catalog.http(), enhanced_hls).await {
            Ok(m) => m,
            Err(e) => {
                self.mark_failed(job_id, &format!("HLS master playlist error: {e}"));
                return;
            }
        };
        let variant = match master.select_alac(settings.hi_res) {
            Ok(v) => v,
            Err(HlsError::NoAlacVariant) => {
                self.mark_skipped(job_id, "No ALAC lossless variant available", LyricsStatus::None);
                return;
            }
            Err(e) => {
                self.mark_failed(job_id, &format!("Variant selection error: {e}"));
                return;
            }
        };

        let format = settings.download_format;
        let out_paths = build_output_paths(
            &settings.resolved_download_dir(),
            &song,
            format,
            job_id,
        );

        let music_token = self.drm.music_user_token();

        // 3. Skip existing file if already downloaded (and backfill missing lyrics sidecar)
        if !job.overwrite
            && std::fs::metadata(&out_paths.audio_path)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        {
            let lyrics_status = if !settings.download_lyrics {
                LyricsStatus::Disabled
            } else if out_paths.lyrics_lrc_path.exists() || out_paths.lyrics_txt_path.exists() {
                LyricsStatus::Downloaded
            } else {
                self.fetch_and_save_sidecar_lyrics(
                    &storefront,
                    &track_id,
                    &language,
                    &song,
                    &out_paths,
                    music_token.as_deref(),
                    job.developer_token.as_deref(),
                )
                .await
            };
            self.record_in_index(&job, &track_id, &song, &out_paths.audio_path, format, variant.sample_rate, variant.bit_depth);
            if let Some(old) = retired_id.as_deref() {
                self.alias_in_index(&track_id, old);
            }
            self.update_job(job_id, |snap| {
                snap.status = DownloadItemStatus::Skipped;
                snap.stage = Some("Already downloaded".into());
                snap.progress_pct = 100;
                snap.format = Some(format.extension().to_uppercase());
                snap.sample_rate = (variant.sample_rate > 0).then_some(variant.sample_rate);
                snap.bit_depth = (variant.bit_depth > 0).then_some(variant.bit_depth);
                snap.output_path = Some(out_paths.audio_path.to_string_lossy().into_owned());
                snap.lyrics_status = lyrics_status;
            });
            return;
        }

        if let Err(e) = std::fs::create_dir_all(&out_paths.album_dir) {
            self.mark_failed(
                job_id,
                &format!("Cannot create folder {}: {e}", out_paths.album_dir.display()),
            );
            return;
        }

        // 4. Obtain decrypted .m4a (playback cache or fresh CBCS download + decrypt)
        let cache_key = format!(
            "{}-alac-{}-{}",
            track_id, variant.sample_rate, variant.bit_depth
        );
        let cached_m4a = self.config.cache_dir.join(format!("{cache_key}.m4a"));
        let has_cached_m4a = std::fs::metadata(&cached_m4a)
            .map(|m| m.len() >= 1024)
            .unwrap_or(false);

        let dl_tmp_dir = self.config.cache_dir.join("dl-tmp");
        let tmp_m4a_path = dl_tmp_dir.join(format!("{job_id}.m4a"));
        let mut tmp_m4a_guard: Option<TempFileGuard> = None;

        let mut active_m4a_path = if has_cached_m4a {
            self.update_job(job_id, |snap| {
                snap.stage = Some("Using cached ALAC stream…".into());
                snap.progress_pct = 70;
            });
            cached_m4a.clone()
        } else {
            if let Err(e) = std::fs::create_dir_all(&dl_tmp_dir) {
                self.mark_failed(job_id, &format!("Cannot create temp folder: {e}"));
                return;
            }
            match self
                .download_and_decrypt_to_file(
                    job_id,
                    &track_id,
                    &variant.url,
                    song.duration_ms,
                    &tmp_m4a_path,
                    cancel,
                )
                .await
            {
                Ok(guard) => {
                    tmp_m4a_guard = Some(guard);
                    tmp_m4a_path.clone()
                }
                Err(err_msg) => {
                    if cancel.load(Ordering::SeqCst) {
                        self.mark_cancelled(job_id);
                    } else {
                        self.mark_failed(job_id, &err_msg);
                    }
                    return;
                }
            }
        };

        if cancel.load(Ordering::SeqCst) {
            self.mark_cancelled(job_id);
            return;
        }

        // 5. Fetch artwork & lyrics (best-effort)
        let artwork = if let Some(ref art_url) = song.artwork_url_hires {
            self.fetch_artwork_cached(art_url).await
        } else {
            None
        };

        let (lyrics_obj, lyrics_status) = if !settings.download_lyrics {
            (None, LyricsStatus::Disabled)
        } else if let Some(ref mut_tok) = music_token {
            match fetch_track_lyrics(
                &self.catalog,
                &storefront,
                &track_id,
                &language,
                Some(mut_tok),
                job.developer_token.as_deref(),
            )
            .await
            {
                Ok(Some(l)) => (Some(l), LyricsStatus::Downloaded),
                Ok(None) => (None, LyricsStatus::None),
                Err(e) => {
                    warn!(track = %track_id, error = %e, "Failed to fetch track lyrics");
                    (None, LyricsStatus::Failed)
                }
            }
        } else {
            (None, LyricsStatus::None)
        };

        let embedded_lyrics = lyrics_obj
            .as_ref()
            .map(|l| l.for_embedded_tag(&song.name, &song.artist_name, &song.album_name, song.duration_ms));

        let meta = TrackMetadata {
            title: song.name.clone(),
            artist: song.artist_name.clone(),
            album: song.album_name.clone(),
            album_artist: song.album_artist.clone(),
            track_number: song.track_number,
            track_count: song.track_count,
            disc_number: song.disc_number,
            release_date: song.release_date.clone(),
            genre: song.genre_names.first().cloned(),
            composer: song.composer_name.clone(),
            isrc: song.isrc.clone(),
            copyright: song.copyright.clone(),
            record_label: song.record_label.clone(),
            lyrics: embedded_lyrics,
            artwork,
            apple_id: Some(track_id.clone()),
        };

        // 6. Transcode + tag (if cached M4A failed to decode, re-download fresh once)
        self.update_job(job_id, |snap| {
            snap.status = DownloadItemStatus::Encoding;
            snap.stage = Some(match format {
                DownloadFormat::Flac => {
                    format!(
                        "Encoding FLAC (level {}{})…",
                        settings.flac_compression_level,
                        if settings.use_ffmpeg_for_flac { ", FFmpeg" } else { "" }
                    )
                }
                DownloadFormat::Wav => "Encoding WAV…".into(),
            });
            snap.progress_pct = 75;
        });

        let mut transcode_res = self
            .run_transcode(
                &active_m4a_path,
                &out_paths.audio_part_path,
                format,
                FlacOptions {
                    level: settings.flac_compression_level,
                    use_ffmpeg: settings.use_ffmpeg_for_flac,
                },
                &meta,
                cancel,
            )
            .await;

        if transcode_res.is_err() && has_cached_m4a && !cancel.load(Ordering::SeqCst) {
            warn!(track = %track_id, "Cached M4A transcode failed; re-downloading stream");
            let _ = std::fs::remove_file(&out_paths.audio_part_path);
            if std::fs::create_dir_all(&dl_tmp_dir).is_ok() {
                match self
                    .download_and_decrypt_to_file(
                        job_id,
                        &track_id,
                        &variant.url,
                        song.duration_ms,
                        &tmp_m4a_path,
                        cancel,
                    )
                    .await
                {
                    Ok(guard) => {
                        tmp_m4a_guard = Some(guard);
                        active_m4a_path = tmp_m4a_path.clone();
                        transcode_res = self
                            .run_transcode(
                                &active_m4a_path,
                                &out_paths.audio_part_path,
                                format,
                                FlacOptions {
                                    level: settings.flac_compression_level,
                                    use_ffmpeg: settings.use_ffmpeg_for_flac,
                                },
                                &meta,
                                cancel,
                            )
                            .await;
                    }
                    Err(err_msg) => {
                        if cancel.load(Ordering::SeqCst) {
                            self.mark_cancelled(job_id);
                        } else {
                            self.mark_failed(job_id, &err_msg);
                        }
                        return;
                    }
                }
            }
        }

        let part_guard = TempFileGuard::new(out_paths.audio_part_path.clone());
        drop(tmp_m4a_guard);

        let transcode_info = match transcode_res {
            Ok(info) => info,
            Err(e) => {
                if cancel.load(Ordering::SeqCst) {
                    self.mark_cancelled(job_id);
                } else {
                    self.mark_failed(job_id, &format!("Encoding failed: {e}"));
                }
                return;
            }
        };

        self.update_job(job_id, |snap| {
            snap.status = DownloadItemStatus::Tagging;
            snap.stage = Some("Finalizing tags & lyrics…".into());
            snap.progress_pct = 95;
        });

        if cancel.load(Ordering::SeqCst) {
            self.mark_cancelled(job_id);
            return;
        }

        if let Err(e) = std::fs::rename(&out_paths.audio_part_path, &out_paths.audio_path) {
            self.mark_failed(job_id, &format!("Failed to write final audio file: {e}"));
            return;
        }
        part_guard.disarm();

        // Save lyrics sidecar atomically
        let final_lyrics_status = if let Some(ref l) = lyrics_obj {
            let sidecar_path = out_paths.lyrics_path(l.sidecar_extension());
            let sidecar_part = out_paths.lyrics_part_path(l.sidecar_extension());
            let content = if l.synced {
                l.to_lrc(&song.name, &song.artist_name, &song.album_name, song.duration_ms)
            } else {
                l.to_plain_text()
            };
            match write_atomic(&sidecar_part, &sidecar_path, content.as_bytes()) {
                Ok(()) => LyricsStatus::Downloaded,
                Err(e) => {
                    warn!(track = %track_id, error = %e, "Failed to write lyrics sidecar");
                    LyricsStatus::Failed
                }
            }
        } else {
            lyrics_status
        };

        info!(
            track = %track_id,
            format = format.extension(),
            sr = transcode_info.sample_rate,
            bd = transcode_info.bit_depth,
            ch = transcode_info.channels,
            frames = transcode_info.total_frames,
            bytes = transcode_info.output_bytes,
            path = %out_paths.audio_path.display(),
            "Downloaded lossless track"
        );

        self.record_in_index(
            &job,
            &track_id,
            &song,
            &out_paths.audio_path,
            format,
            transcode_info.sample_rate,
            transcode_info.bit_depth,
        );
        if let Some(old) = retired_id.as_deref() {
            self.alias_in_index(&track_id, old);
        }
        self.update_job(job_id, |snap| {
            snap.status = DownloadItemStatus::Completed;
            snap.stage = Some("Done".into());
            snap.progress_pct = 100;
            snap.format = Some(format.extension().to_uppercase());
            snap.sample_rate = Some(transcode_info.sample_rate);
            snap.bit_depth = Some(transcode_info.bit_depth);
            snap.output_path = Some(out_paths.audio_path.to_string_lossy().into_owned());
            snap.lyrics_status = final_lyrics_status;
            snap.error = None;
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_and_save_sidecar_lyrics(
        &self,
        storefront: &str,
        track_id: &str,
        language: &str,
        song: &SongInfo,
        out_paths: &OutputPaths,
        music_token: Option<&str>,
        dev_token: Option<&str>,
    ) -> LyricsStatus {
        let Some(mut_tok) = music_token else {
            return LyricsStatus::None;
        };
        match fetch_track_lyrics(
            &self.catalog,
            storefront,
            track_id,
            language,
            Some(mut_tok),
            dev_token,
        )
        .await
        {
            Ok(Some(l)) => {
                let sidecar_path = out_paths.lyrics_path(l.sidecar_extension());
                let sidecar_part = out_paths.lyrics_part_path(l.sidecar_extension());
                let content = if l.synced {
                    l.to_lrc(&song.name, &song.artist_name, &song.album_name, song.duration_ms)
                } else {
                    l.to_plain_text()
                };
                match write_atomic(&sidecar_part, &sidecar_path, content.as_bytes()) {
                    Ok(()) => LyricsStatus::Downloaded,
                    Err(_) => LyricsStatus::Failed,
                }
            }
            Ok(None) => LyricsStatus::None,
            Err(_) => LyricsStatus::Failed,
        }
    }

    async fn run_transcode(
        &self,
        m4a_path: &Path,
        out_part_path: &Path,
        format: DownloadFormat,
        flac: FlacOptions,
        meta: &TrackMetadata,
        cancel: &Arc<AtomicBool>,
    ) -> anyhow::Result<crate::transcode::TranscodeResult> {
        let m4a_path = m4a_path.to_path_buf();
        let out_part_path = out_part_path.to_path_buf();
        let meta = meta.clone();
        let cancel = Arc::clone(cancel);
        tokio::task::spawn_blocking(move || {
            transcode_m4a_to_output(&m4a_path, &out_part_path, format, flac, &meta, &cancel)
        })
        .await
        .map_err(|e| anyhow::anyhow!("transcode worker panicked: {e}"))?
    }

    async fn download_and_decrypt_to_file(
        &self,
        job_id: &str,
        track_id: &str,
        variant_url: &str,
        duration_ms: u64,
        tmp_m4a_path: &Path,
        cancel: &Arc<AtomicBool>,
    ) -> Result<TempFileGuard, String> {
        let mut last_err = String::from("Download failed");

        for attempt in 0..MAX_DECRYPT_ATTEMPTS {
            if cancel.load(Ordering::SeqCst) {
                return Err("Cancelled".into());
            }

            let media = match CbcsMediaPlaylist::fetch(&self.stream_http, variant_url).await {
                Ok(m) => m,
                Err(e) => {
                    last_err = format!("Media playlist error: {e}");
                    if attempt + 1 < MAX_DECRYPT_ATTEMPTS {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    return Err(last_err);
                }
            };

            let guard = TempFileGuard::new(tmp_m4a_path.to_path_buf());
            let downloaded_counter = Arc::new(AtomicU64::new(0));
            let total_bytes_cell = Arc::new(AtomicU64::new(0));

            let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, String>>(16);
            let http = self.stream_http.clone();
            let file_url = media.file_url.clone();
            let dl_counter = Arc::clone(&downloaded_counter);
            let total_cell = Arc::clone(&total_bytes_cell);
            let cancel_dl = Arc::clone(cancel);

            let dl_handle = tokio::spawn(async move {
                let resp = match http.get(&file_url).send().await {
                    Ok(r) => match r.error_for_status() {
                        Ok(ok) => ok,
                        Err(e) => {
                            let _ = tx.send(Err(e.to_string())).await;
                            return;
                        }
                    },
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string())).await;
                        return;
                    }
                };
                if let Some(len) = resp.content_length() {
                    total_cell.store(len, Ordering::Relaxed);
                }
                let mut stream = resp.bytes_stream();
                use futures_util::StreamExt;
                while let Some(chunk) = stream.next().await {
                    if cancel_dl.load(Ordering::SeqCst) {
                        let _ = tx.send(Err("Cancelled".into())).await;
                        return;
                    }
                    match chunk {
                        Ok(b) => {
                            dl_counter.fetch_add(b.len() as u64, Ordering::Relaxed);
                            if tx.send(Ok(b)).await.is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e.to_string())).await;
                            break;
                        }
                    }
                }
            });

            // Periodically forward live byte counts while spawn_blocking decrypts.
            let stop_progress = Arc::new(AtomicBool::new(false));
            let stop_prog_clone = Arc::clone(&stop_progress);
            let dl_counter_prog = Arc::clone(&downloaded_counter);
            let total_cell_prog = Arc::clone(&total_bytes_cell);
            let cancel_prog = Arc::clone(cancel);

            let drm = Arc::clone(&self.drm);
            let track_id_owned = track_id.to_string();
            let out_path = tmp_m4a_path.to_path_buf();
            let cancel_dec = Arc::clone(cancel);

            let decrypt_fut = tokio::task::spawn_blocking(move || {
                decrypt_cbcs_to_file(
                    &drm,
                    &track_id_owned,
                    &media,
                    duration_ms,
                    rx,
                    &out_path,
                    &cancel_dec,
                )
            });

            let mut decrypt_fut = Box::pin(decrypt_fut);
            let mut interval = tokio::time::interval(Duration::from_millis(200));

            let res = loop {
                tokio::select! {
                    join_res = &mut decrypt_fut => {
                        stop_prog_clone.store(true, Ordering::Relaxed);
                        break join_res;
                    }
                    _ = interval.tick(), if !stop_progress.load(Ordering::Relaxed) => {
                        if cancel_prog.load(Ordering::SeqCst) {
                            dl_handle.abort();
                        }
                        let dl = dl_counter_prog.load(Ordering::Relaxed);
                        let tot = total_cell_prog.load(Ordering::Relaxed);
                        let pct = dl
                            .saturating_mul(70)
                            .checked_div(tot)
                            .map(|p| p.min(70) as u8)
                            .unwrap_or(10);
                        self.update_job(job_id, |snap| {
                            snap.stage = Some("Downloading & decrypting ALAC…".into());
                            snap.bytes_downloaded = dl;
                            snap.total_bytes = (tot > 0).then_some(tot);
                            snap.progress_pct = pct;
                        });
                    }
                }
            };

            dl_handle.abort();

            match res {
                Ok(Ok(())) => {
                    let dl = downloaded_counter.load(Ordering::Relaxed);
                    let tot = total_bytes_cell.load(Ordering::Relaxed);
                    self.update_job(job_id, |snap| {
                        snap.bytes_downloaded = dl;
                        snap.total_bytes = (tot > 0).then_some(tot);
                        snap.progress_pct = 70;
                    });
                    return Ok(guard);
                }
                Ok(Err(e)) => {
                    drop(guard);
                    if cancel.load(Ordering::SeqCst) {
                        return Err("Cancelled".into());
                    }
                    let msg_lower = e.to_string().to_ascii_lowercase();
                    let retryable = e.downcast_ref::<DrmError>().is_some_and(|d| {
                        matches!(d, DrmError::StaleContext)
                    }) || [
                        "http",
                        "eof",
                        "end of file",
                        "timed out",
                        "timeout",
                        "connection",
                        "reset",
                        "broken pipe",
                    ]
                    .iter()
                    .any(|needle| msg_lower.contains(needle));
                    last_err = e.to_string();
                    if retryable && attempt + 1 < MAX_DECRYPT_ATTEMPTS {
                        warn!(track = %track_id, attempt = attempt + 1, error = %last_err, "Retrying ALAC download/decrypt");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    return Err(last_err);
                }
                Err(e) => {
                    drop(guard);
                    return Err(format!("Decrypt task panicked: {e}"));
                }
            }
        }

        Err(last_err)
    }

    async fn fetch_artwork_cached(&self, url: &str) -> Option<(Vec<u8>, String)> {
        if let Some(cached) = self.artwork_cache.lock().unwrap().get(url) {
            return Some(cached);
        }
        let resp = self
            .catalog
            .http()
            .get(url)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let mime = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/jpeg")
            .split(';')
            .next()
            .unwrap_or("image/jpeg")
            .trim()
            .to_string();
        let bytes = resp.bytes().await.ok()?.to_vec();
        if bytes.is_empty() {
            return None;
        }
        self.artwork_cache
            .lock()
            .unwrap()
            .insert(url.to_string(), bytes.clone(), mime.clone());
        Some((bytes, mime))
    }

    /// Marks the job skipped when the download index already has a file for any of `ids`,
    /// wherever it is saved and in whichever format. `alias` (a library ID) is remembered
    /// so later lookups by that ID find the file too.
    fn skip_if_indexed(&self, job_id: &str, ids: &[&str], alias: Option<&str>) -> bool {
        let Some((catalog_id, entry)) = ids.iter().find_map(|id| self.index.get(id)) else {
            return false;
        };
        if let Some(alias) = alias.filter(|a| *a != catalog_id && !entry.aliases.iter().any(|x| x == a)) {
            self.index.record(&catalog_id, Some(alias), entry.clone());
        }
        info!(job_id = %job_id, path = %entry.path, "Already downloaded; skipping");
        let lyrics_status = if Path::new(&entry.path).with_extension("lrc").exists()
            || Path::new(&entry.path).with_extension("txt").exists()
        {
            LyricsStatus::Downloaded
        } else {
            LyricsStatus::None
        };
        self.update_job(job_id, |snap| {
            snap.track_id = catalog_id.clone();
            snap.status = DownloadItemStatus::Skipped;
            snap.stage = Some("Already downloaded".into());
            snap.progress_pct = 100;
            snap.format = Some(entry.format.clone());
            snap.sample_rate = (entry.sample_rate > 0).then_some(entry.sample_rate);
            snap.bit_depth = (entry.bit_depth > 0).then_some(entry.bit_depth);
            snap.output_path = Some(entry.path.clone());
            snap.lyrics_status = lyrics_status;
            if snap.title.is_none() {
                snap.title = entry.title.clone();
            }
            if snap.artist.is_none() {
                snap.artist = entry.artist.clone();
            }
            if snap.album.is_none() {
                snap.album = entry.album.clone();
            }
        });
        true
    }

    fn mark_skipped(&self, job_id: &str, reason: &str, lyrics_status: LyricsStatus) {
        self.update_job(job_id, |snap| {
            snap.status = DownloadItemStatus::Skipped;
            snap.stage = Some(reason.to_string());
            snap.lyrics_status = lyrics_status;
        });
    }

    fn mark_failed(&self, job_id: &str, err: &str) {
        error!(job_id = %job_id, error = %err, "Download failed");
        self.update_job(job_id, |snap| {
            snap.status = DownloadItemStatus::Failed;
            snap.stage = Some("Failed".into());
            snap.error = Some(err.to_string());
        });
    }

    fn mark_cancelled(&self, job_id: &str) {
        self.update_job(job_id, |snap| {
            snap.status = DownloadItemStatus::Cancelled;
            snap.stage = Some("Cancelled".into());
            snap.error = None;
        });
    }
}

/// `albums:123`-style key the plugin uses to find an album's or playlist's jobs.
fn group_key(kind: &str, id: &str) -> String {
    format!("{kind}:{}", id.trim())
}

fn clean_group(raw: Option<&str>) -> Option<String> {
    let g = raw?.trim();
    (!g.is_empty() && g.len() <= 200).then(|| g.to_string())
}

fn valid_storefront(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 2 && trimmed.chars().all(|c| c.is_ascii_alphabetic()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

/// Releases a job's parallel slot when its task ends, however it ends.
struct SlotGuard {
    mgr: Arc<DownloadManager>,
    job_id: String,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        {
            let mut st = self.mgr.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active.remove(&self.job_id);
            // A panicking job never reached a final status.
            if let Some(job) = st.jobs.iter_mut().find(|j| j.snap.id == self.job_id) {
                if job.snap.status.is_pending_or_active() {
                    job.snap.status = DownloadItemStatus::Failed;
                    job.snap.error = Some("Download worker stopped unexpectedly".into());
                    job.snap.stage = Some("Failed".into());
                }
            }
        }
        self.mgr.notify.notify_one();
        self.mgr.emit();
    }
}

fn summarize_locked(st: &DownloadState, max_parallel: usize) -> DownloadSummary {
    let mut queued = 0usize;
    let mut completed = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut cancelled = 0usize;
    for j in &st.jobs {
        match j.snap.status {
            DownloadItemStatus::Queued => queued += 1,
            DownloadItemStatus::Completed => completed += 1,
            DownloadItemStatus::Skipped => skipped += 1,
            DownloadItemStatus::Failed => failed += 1,
            DownloadItemStatus::Cancelled => cancelled += 1,
            DownloadItemStatus::Downloading
            | DownloadItemStatus::Encoding
            | DownloadItemStatus::Tagging => {}
        }
    }
    let active_items: Vec<DownloadJobSnapshot> = st
        .jobs
        .iter()
        .filter(|j| st.active.contains_key(&j.snap.id))
        .map(|j| j.snap.clone())
        .collect();
    let active = active_items.first().cloned();
    let groups = group_progress(&st.jobs);
    let failures = st.jobs.iter().rev().filter_map(failure_note).take(MAX_FAILURE_NOTES).collect();
    let state = if st.scanning {
        "scanning"
    } else if active.is_some() {
        "downloading"
    } else if st.paused && queued > 0 {
        "paused"
    } else {
        "idle"
    };
    DownloadSummary {
        state: state.into(),
        paused: st.paused,
        scan_message: st.scan_message.clone(),
        scan_error: st.scan_error.clone(),
        scan_found: st.scan_found,
        total: st.jobs.len(),
        queued,
        completed,
        skipped,
        failed,
        cancelled,
        active,
        active_items,
        max_parallel,
        groups,
        failures,
    }
}

fn group_progress(jobs: &[DownloadJob]) -> Vec<GroupProgress> {
    let mut order: Vec<&str> = Vec::new();
    let mut acc: HashMap<&str, (GroupProgress, u32)> = HashMap::new();
    for job in jobs {
        let Some(id) = job.snap.group.as_deref() else { continue };
        let (g, pct_sum) = acc.entry(id).or_insert_with(|| {
            order.push(id);
            (GroupProgress { id: id.to_string(), ..Default::default() }, 0)
        });
        g.total += 1;
        match job.snap.status {
            DownloadItemStatus::Completed | DownloadItemStatus::Skipped => {
                g.done += 1;
                *pct_sum += 100;
            }
            DownloadItemStatus::Failed => {
                g.failed += 1;
                *pct_sum += 100;
            }
            DownloadItemStatus::Cancelled => {
                g.cancelled += 1;
                *pct_sum += 100;
            }
            DownloadItemStatus::Queued => g.queued += 1,
            DownloadItemStatus::Downloading | DownloadItemStatus::Encoding | DownloadItemStatus::Tagging => {
                g.active += 1;
                *pct_sum += u32::from(job.snap.progress_pct.min(100));
            }
        }
    }
    order
        .into_iter()
        .filter_map(|id| acc.remove(id))
        .map(|(mut g, pct_sum)| {
            g.progress_pct = (pct_sum / g.total.max(1) as u32).min(100) as u8;
            g.failures = jobs
                .iter()
                .rev()
                .filter(|j| j.snap.group.as_deref() == Some(g.id.as_str()))
                .filter_map(failure_note)
                .take(MAX_FAILURE_NOTES)
                .collect();
            g
        })
        .collect()
}

fn map_library_error(err: LibraryError) -> DownloadError {
    match err {
        LibraryError::AuthRequired => DownloadError::NoMusicToken,
        LibraryError::ApiStatus(401 | 403) => {
            DownloadError::AuthFailed("Apple Music rejected the user token (401/403)".into())
        }
        LibraryError::InvalidInput(msg) => DownloadError::BadRequest(msg),
        other => DownloadError::Upstream(other.to_string()),
    }
}

struct ChannelReader {
    rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, String>>,
    buf: bytes::Bytes,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, String>>) -> Self {
        Self {
            rx,
            buf: bytes::Bytes::new(),
            pos: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Some(Err(e)) => return Err(std::io::Error::other(e)),
                None => return Ok(0),
            }
        }
        let avail = self.buf.len() - self.pos;
        let n = out.len().min(avail);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn decrypt_cbcs_to_file(
    drm: &Arc<DrmManager>,
    track_id: &str,
    media: &CbcsMediaPlaylist,
    duration_ms: u64,
    rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, String>>,
    out_path: &Path,
    cancel: &AtomicBool,
) -> anyhow::Result<()> {
    use std::io::Write;
    let mut fp_session = drm.open_session()?;
    let mut reader = ChannelReader::new(rx);
    let init = read_and_transform_init(&mut reader, duration_ms)?;

    let mut writer = std::io::BufWriter::new(std::fs::File::create(out_path)?);
    writer.write_all(&init.init_bytes)?;

    let mut seq_num = 0u32;
    let mut accumulated_tfdt = 0u64;

    loop {
        if cancel.load(Ordering::SeqCst) {
            anyhow::bail!("Cancelled");
        }
        let Some(frag) = read_next_fragment(&mut reader)? else {
            if cancel.load(Ordering::SeqCst) {
                anyhow::bail!("Cancelled");
            }
            break;
        };
        if let Some(key_uri) = media.key_uris.get(seq_num as usize) {
            if !key_uri.is_empty() {
                fp_session.open_key(track_id, key_uri)?;
            }
        }
        let (decrypted_frag, next_tfdt) = decrypt_and_patch_fragment(
            frag,
            init.tenc.as_ref(),
            init.default_sample_duration,
            seq_num,
            accumulated_tfdt,
            &mut fp_session,
        )?;
        writer.write_all(&decrypted_frag)?;
        accumulated_tfdt = next_tfdt;
        seq_num += 1;
    }

    writer.flush()?;
    Ok(())
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn write_atomic(part_path: &Path, final_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let guard = TempFileGuard::new(part_path.to_path_buf());
    std::fs::write(part_path, bytes)?;
    std::fs::rename(part_path, final_path)?;
    guard.disarm();
    Ok(())
}

pub struct OutputPaths {
    pub album_dir: PathBuf,
    pub stem: String,
    pub job_id: String,
    pub audio_path: PathBuf,
    pub audio_part_path: PathBuf,
    pub lyrics_lrc_path: PathBuf,
    pub lyrics_txt_path: PathBuf,
}

impl OutputPaths {
    pub fn lyrics_path(&self, ext: &str) -> PathBuf {
        self.album_dir.join(format!("{}.{ext}", self.stem))
    }

    pub fn lyrics_part_path(&self, ext: &str) -> PathBuf {
        self.album_dir
            .join(format!(".{}.{}.part.{ext}", self.stem, self.job_id))
    }
}

pub fn build_output_paths(
    download_dir: &Path,
    song: &SongInfo,
    format: DownloadFormat,
    job_id: &str,
) -> OutputPaths {
    let raw_artist = song
        .album_artist
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&song.artist_name);
    let artist_dir = sanitize_component(raw_artist, "Unknown Artist");
    let album_dir_name = sanitize_component(&song.album_name, "Unknown Album");
    let title_part = sanitize_component(&song.name, "Untitled");

    let raw_stem = match (song.disc_number, song.track_number) {
        (Some(d), Some(t)) if d > 1 && t > 0 => format!("{d:02}-{t:02} {title_part}"),
        (_, Some(t)) if t > 0 => format!("{t:02} {title_part}"),
        _ => title_part,
    };
    let stem = clamp_utf8_bytes(&raw_stem, 180)
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    let stem = if stem.is_empty() { "Untitled".into() } else { stem };

    let album_dir = download_dir.join(artist_dir).join(album_dir_name);
    let ext = format.extension();
    OutputPaths {
        audio_path: album_dir.join(format!("{stem}.{ext}")),
        audio_part_path: album_dir.join(format!(".{stem}.{job_id}.part.{ext}")),
        lyrics_lrc_path: album_dir.join(format!("{stem}.lrc")),
        lyrics_txt_path: album_dir.join(format!("{stem}.txt")),
        album_dir,
        stem,
        job_id: job_id.to_string(),
    }
}

pub fn sanitize_component(raw: &str, fallback: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for c in raw.chars() {
        if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            || c.is_control()
        {
            cleaned.push('_');
        } else {
            cleaned.push(c);
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let clamped = clamp_utf8_bytes(trimmed, 180)
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    if clamped.is_empty() {
        fallback.to_string()
    } else {
        clamped
    }
}

fn clamp_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Opens the shell's folder dialog.
#[cfg(windows)]
pub async fn pick_folder(initial_dir: &Path) -> Result<Option<PathBuf>, FolderPickerError> {
    let _ = std::fs::create_dir_all(initial_dir);
    let initial = initial_dir.to_path_buf();
    tokio::task::spawn_blocking(move || crate::winpick::pick_folder(&initial))
        .await
        .map_err(|e| FolderPickerError::Failed(e.to_string()))?
}

/// Opens a native Linux directory chooser (`zenity`, `kdialog`, or `yad`) without invoking a shell.
#[cfg(not(windows))]
pub async fn pick_folder(initial_dir: &Path) -> Result<Option<PathBuf>, FolderPickerError> {
    let _ = std::fs::create_dir_all(initial_dir);
    let mut with_slash = initial_dir.to_string_lossy().into_owned();
    if !with_slash.ends_with('/') {
        with_slash.push('/');
    }
    let title = "Choose Cider Lossless Download Folder";

    let attempts: [(&str, Vec<String>); 3] = [
        (
            "zenity",
            vec![
                "--file-selection".into(),
                "--directory".into(),
                format!("--title={title}"),
                format!("--filename={with_slash}"),
            ],
        ),
        (
            "kdialog",
            vec![
                "--getexistingdirectory".into(),
                initial_dir.to_string_lossy().into_owned(),
                "--title".into(),
                title.into(),
            ],
        ),
        (
            "yad",
            vec![
                "--file".into(),
                "--directory".into(),
                format!("--title={title}"),
                format!("--filename={with_slash}"),
            ],
        ),
    ];

    for (bin, args) in attempts {
        match Command::new(bin).args(&args).output().await {
            Ok(out) => {
                if out.status.success() {
                    let chosen = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if chosen.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(PathBuf::from(chosen)));
                }
                return Ok(None);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(FolderPickerError::Failed(e.to_string())),
        }
    }

    Err(FolderPickerError::Unavailable)
}

pub fn open_folder(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let opener = if cfg!(windows) { "explorer" } else { "xdg-open" };
    let mut child = Command::new(opener).arg(dir).spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_song(name: &str, artist: &str, album: &str, album_artist: Option<&str>) -> SongInfo {
        SongInfo {
            id: "1".into(),
            name: name.into(),
            artist_name: artist.into(),
            album_name: album.into(),
            duration_ms: 120_000,
            audio_traits: vec!["lossless".into()],
            enhanced_hls: None,
            artwork_url: None,
            is_apple_digital_master: false,
            preview_url: None,
            album_artist: album_artist.map(str::to_string),
            track_number: Some(4),
            track_count: Some(10),
            disc_number: Some(2),
            release_date: None,
            genre_names: vec![],
            composer_name: None,
            isrc: None,
            copyright: None,
            record_label: None,
            artwork_url_hires: None,
            has_lyrics: false,
        }
    }

    #[test]
    fn sanitizes_paths_and_blocks_traversal() {
        assert_eq!(sanitize_component("..", "Fallback"), "Fallback");
        assert_eq!(sanitize_component(".../../etc/passwd", "Fallback"), "_.._etc_passwd");
        assert_eq!(sanitize_component("A/B:C*D?E\"F<G>H|I", "Fallback"), "A_B_C_D_E_F_G_H_I");

        let long_utf8 = "é".repeat(120);
        let sanitized = sanitize_component(&long_utf8, "Fallback");
        assert!(sanitized.len() <= 180);

        let base = Path::new("/tmp/dl");
        let song = test_song("Track / Name?", "Feat", "Album: Deluxe", Some("Main/Artist"));
        let paths = build_output_paths(base, &song, DownloadFormat::Flac, "job1");
        assert_eq!(
            paths.audio_path,
            PathBuf::from("/tmp/dl/Main_Artist/Album_ Deluxe/02-04 Track _ Name_.flac")
        );
        assert!(paths
            .audio_part_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".part.flac"));
        assert_eq!(
            paths.lyrics_path("lrc"),
            PathBuf::from("/tmp/dl/Main_Artist/Album_ Deluxe/02-04 Track _ Name_.lrc")
        );
    }

    fn make_test_mgr(tmp: &Path, tos_acked: bool) -> (Arc<DownloadManager>, Arc<SettingsStore>) {
        make_test_mgr_with_worker(tmp, tos_acked, false)
    }

    fn make_test_mgr_with_worker(
        tmp: &Path,
        tos_acked: bool,
        spawn_worker: bool,
    ) -> (Arc<DownloadManager>, Arc<SettingsStore>) {
        let cfg = EngineConfig {
            bind_addr: "127.0.0.1".into(),
            port: 0,
            config_dir: tmp.to_path_buf(),
            cache_dir: tmp.join("cache"),
            drm_base_dir: tmp.join("drm"),
            lib64_dir: tmp.join("drm/rootfs/system/lib64"),
            linker_dir: tmp.join("linker"),
        };
        let settings = Arc::new(SettingsStore::load(
            tmp.join("settings.json"),
            EngineSettings {
                download_tos_acknowledged: tos_acked,
                ..EngineSettings::default()
            },
        ));
        let drm = DrmManager::new(cfg.drm_base_dir.clone(), cfg.lib64_dir.clone(), cfg.linker_dir.clone());
        let catalog = Arc::new(CatalogClient::new());
        let mgr = DownloadManager::new(cfg, Arc::clone(&settings), catalog, drm, spawn_worker);
        (mgr, settings)
    }

    #[tokio::test]
    async fn parallel_dispatcher_runs_every_job_and_frees_its_slots() {
        let tmp = std::env::temp_dir().join(format!("cl-dl-par-{}", uuid::Uuid::new_v4()));
        let (mgr, settings) = make_test_mgr_with_worker(&tmp, true, true);
        settings
            .update(crate::settings::SettingsPatch { max_parallel_downloads: Some(2), ..Default::default() })
            .unwrap();
        let track = |id: &str| ResolvedTrack { track_id: id.into(), title: None, artist: None, album: None };
        // DRM is not signed in, so every job fails at once; what matters is that all of them
        // get a slot and every slot is released.
        mgr.enqueue_resolved((1..=7).map(|i| track(&i.to_string())).collect(), None, None, None, false, None);
        for _ in 0..200 {
            let s = mgr.summary();
            if s.failed == 7 && s.active_items.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let s = mgr.summary();
        assert_eq!(s.failed, 7);
        assert!(s.active_items.is_empty());
        assert!(mgr.state.lock().unwrap().active.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn songs_in_the_index_are_skipped_without_downloading_wherever_they_are_saved() {
        let tmp = std::env::temp_dir().join(format!("cl-dl-indexed-{}", uuid::Uuid::new_v4()));
        let (mgr, _) = make_test_mgr_with_worker(&tmp, true, true);
        // Saved under a name the engine would not pick today.
        let file = tmp.join("old name.flac");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(&file, b"flac").unwrap();
        mgr.index().record(
            "555",
            Some("i.lib5"),
            crate::download_index::IndexEntry {
                path: file.to_string_lossy().into_owned(),
                format: "FLAC".into(),
                sample_rate: 48000,
                bit_depth: 24,
                title: Some("Five".into()),
                ..Default::default()
            },
        );
        let track = |id: &str| ResolvedTrack { track_id: id.into(), title: None, artist: None, album: None };
        // DRM is not signed in: anything that would really download fails.
        mgr.enqueue_resolved(vec![track("555"), track("i.lib5"), track("777")], None, None, None, false, None);
        for _ in 0..200 {
            if mgr.summary().queued == 0 && mgr.summary().active_items.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let st = mgr.state.lock().unwrap();
        let by_source = |id: &str| st.jobs.iter().find(|j| j.snap.source_id == id).unwrap().snap.clone();
        for id in ["555", "i.lib5"] {
            let snap = by_source(id);
            assert_eq!(snap.status, DownloadItemStatus::Skipped, "{id}");
            assert_eq!(snap.track_id, "555");
            assert_eq!(snap.output_path.as_deref(), Some(file.to_string_lossy().as_ref()));
            assert_eq!(snap.title.as_deref(), Some("Five"));
        }
        assert_eq!(by_source("777").status, DownloadItemStatus::Failed);
        drop(st);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn job_list_survives_a_restart_and_running_jobs_are_queued_again() {
        let tmp = std::env::temp_dir().join(format!("cl-dl-persist-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let track = |id: &str| ResolvedTrack { track_id: id.into(), title: Some(format!("T{id}")), artist: None, album: None };
        {
            let (mgr, _) = make_test_mgr(&tmp, true);
            mgr.enqueue_resolved(
                vec![track("1"), track("2"), track("3")],
                Some("us".into()),
                None,
                Some("dev-token".into()),
                false,
                Some("albums:9".into()),
            );
            {
                let mut st = mgr.state.lock().unwrap();
                st.jobs[0].snap.status = DownloadItemStatus::Completed;
                st.jobs[1].snap.status = DownloadItemStatus::Encoding;
                st.jobs[1].snap.progress_pct = 80;
            }
            mgr.emit();
        }

        let (mgr, _) = make_test_mgr(&tmp, true);
        let st = mgr.state.lock().unwrap();
        let got: Vec<_> = st
            .jobs
            .iter()
            .map(|j| (j.snap.track_id.as_str(), j.snap.status, j.snap.progress_pct, j.snap.group.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("1", DownloadItemStatus::Completed, 0, Some("albums:9")),
                ("2", DownloadItemStatus::Queued, 0, Some("albums:9")),
                ("3", DownloadItemStatus::Queued, 0, Some("albums:9")),
            ]
        );
        assert_eq!(st.jobs[1].storefront.as_deref(), Some("us"));
        assert!(st.jobs.iter().all(|j| j.developer_token.is_none()));
        drop(st);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn queue_dedup_pause_resume_cancel_retry_and_filter() {
        let tmp = std::env::temp_dir().join(format!("cl-dl-test-{}", uuid::Uuid::new_v4()));
        let (mgr, _settings) = make_test_mgr(&tmp, true);

        let summary = mgr.enqueue_resolved(
            vec![
                ResolvedTrack {
                    track_id: "100".into(),
                    title: Some("One".into()),
                    artist: Some("A".into()),
                    album: Some("B".into()),
                },
                ResolvedTrack {
                    track_id: "100".into(),
                    title: Some("Duplicate".into()),
                    artist: None,
                    album: None,
                },
                ResolvedTrack {
                    track_id: "200".into(),
                    title: Some("Two".into()),
                    artist: Some("A".into()),
                    album: Some("B".into()),
                },
            ],
            None,
            None,
            None,
            false,
            Some("albums:1".into()),
        );
        assert_eq!(summary.total, 2);
        assert_eq!(summary.queued, 2);

        let paused = mgr.pause();
        assert!(paused.paused);
        assert_eq!(paused.state, "paused");

        let resumed = mgr.resume();
        assert!(!resumed.paused);
        assert_eq!(resumed.state, "idle");

        // Mark item 0 failed to test retry_failed + filtering + clear_finished
        let job0_id = mgr.list(None, 0, 10).items[0].id.clone();
        mgr.mark_failed(&job0_id, "network glitch");
        let failed_page = mgr.list(Some(DownloadItemStatus::Failed), 0, 50);
        assert_eq!(failed_page.total_items, 1);
        assert_eq!(failed_page.items[0].track_id, "100");

        let retried = mgr.retry_failed(None);
        assert_eq!(retried.queued, 2);
        assert_eq!(retried.failed, 0);

        let cancelled = mgr.cancel_all();
        assert_eq!(cancelled.queued, 0);
        assert_eq!(cancelled.cancelled, 2);

        let cleared = mgr.clear_finished();
        assert_eq!(cleared.total, 0);
        assert_eq!(cleared.cancelled, 0);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn groups_report_progress_and_lookup_matches_requested_ids() {
        let tmp = std::env::temp_dir().join(format!("cl-dl-groups-{}", uuid::Uuid::new_v4()));
        let (mgr, _) = make_test_mgr(&tmp, true);
        let track = |id: &str| ResolvedTrack { track_id: id.into(), title: None, artist: None, album: None };
        mgr.enqueue_resolved(vec![track("1"), track("2"), track("i.lib3"), track("4")], None, None, None, false, Some("albums:9".into()));
        mgr.enqueue_resolved(vec![track("5")], None, None, None, false, None);
        {
            let mut st = mgr.state.lock().unwrap();
            st.jobs[0].snap.status = DownloadItemStatus::Completed;
            st.jobs[1].snap.status = DownloadItemStatus::Downloading;
            st.jobs[1].snap.progress_pct = 50;
            let active_id = st.jobs[1].snap.id.clone();
            st.active.insert(active_id, Arc::new(AtomicBool::new(false)));
            st.jobs[2].snap.track_id = "333".into(); // library ID resolved to its catalog ID
            st.jobs[3].snap.status = DownloadItemStatus::Failed;
            st.jobs[3].snap.title = Some("Four".into());
            st.jobs[3].snap.error = Some("Catalog lookup failed: status 404".into());
        }

        let summary = mgr.summary();
        assert_eq!(summary.groups.len(), 1);
        let g = &summary.groups[0];
        assert_eq!((g.id.as_str(), g.total, g.done, g.active, g.queued, g.failed), ("albums:9", 4, 1, 1, 1, 1));
        assert_eq!(g.progress_pct, 62); // (100 + 50 + 0 + 100) / 4
        let notes = |f: &[FailureNote]| f.iter().map(|n| (n.title.clone(), n.error.clone())).collect::<Vec<_>>();
        let expected = vec![(Some("Four".to_string()), "Catalog lookup failed: status 404".to_string())];
        assert_eq!(notes(&g.failures), expected);
        assert_eq!(notes(&summary.failures), expected);
        assert_eq!(summary.active_items.len(), 1);
        assert_eq!(summary.max_parallel, 3);

        let mut found = mgr.lookup(&["i.lib3".into(), "333".into(), "2".into(), "nope".into()]);
        found.sort_by(|a, b| a.id.cmp(&b.id));
        let ids: Vec<_> = found.iter().map(|f| (f.id.as_str(), f.status, f.progress_pct)).collect();
        assert_eq!(
            ids,
            vec![
                ("2", DownloadItemStatus::Downloading, 50),
                ("333", DownloadItemStatus::Queued, 0),
                ("i.lib3", DownloadItemStatus::Queued, 0),
            ]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clear_finished_preserves_active_job_identity_across_index_shifts() {
        let tmp = std::env::temp_dir().join(format!("cl-dl-shift-{}", uuid::Uuid::new_v4()));
        let (mgr, _) = make_test_mgr(&tmp, true);

        mgr.enqueue_resolved(
            vec![
                ResolvedTrack {
                    track_id: "10".into(),
                    title: Some("Done".into()),
                    artist: None,
                    album: None,
                },
                ResolvedTrack {
                    track_id: "20".into(),
                    title: Some("Active".into()),
                    artist: None,
                    album: None,
                },
                ResolvedTrack {
                    track_id: "30".into(),
                    title: Some("Queued".into()),
                    artist: None,
                    album: None,
                },
            ],
            None,
            None,
            None,
            false,
            None,
        );

        let (job0_id, job1_id, job2_id) = {
            let mut st = mgr.state.lock().unwrap();
            let id0 = st.jobs[0].snap.id.clone();
            let id1 = st.jobs[1].snap.id.clone();
            let id2 = st.jobs[2].snap.id.clone();
            st.jobs[0].snap.status = DownloadItemStatus::Completed;
            st.jobs[1].snap.status = DownloadItemStatus::Downloading;
            st.active.insert(id1.clone(), Arc::new(AtomicBool::new(false)));
            (id0, id1, id2)
        };
        let _ = job0_id;

        // Clearing finished jobs removes index 0 and shifts job1 from index 1 -> index 0.
        let cleared = mgr.clear_finished();
        assert_eq!(cleared.total, 2);
        assert_eq!(cleared.active.as_ref().map(|a| a.id.as_str()), Some(job1_id.as_str()));

        // Updating job1 by ID must mutate job1 (not job2, and not out of bounds).
        mgr.update_job(&job1_id, |snap| {
            snap.progress_pct = 55;
            snap.stage = Some("Streaming...".into());
        });
        let page = mgr.list(None, 0, 10);
        assert_eq!(page.items[0].id, job1_id);
        assert_eq!(page.items[0].progress_pct, 55);
        assert_eq!(page.items[1].id, job2_id);
        assert_eq!(page.items[1].status, DownloadItemStatus::Queued);
        assert_eq!(page.items[1].progress_pct, 0);

        mgr.mark_failed(&job1_id, "simulated error");
        let after_fail = mgr.list(None, 0, 10);
        assert_eq!(after_fail.items[0].status, DownloadItemStatus::Failed);
        assert_eq!(after_fail.items[1].status, DownloadItemStatus::Queued);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn checks_drm_ready_and_tos_requirement() {
        let tmp = std::env::temp_dir().join(format!("cl-dl-tos-{}", uuid::Uuid::new_v4()));
        let (mgr, _) = make_test_mgr(&tmp, false);
        let err = mgr.ensure_ready_and_tos(false).unwrap_err();
        assert!(matches!(err, DownloadError::DrmNotReady));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
