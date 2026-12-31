//! The download manager: a queue of songs and the workers that save them as tagged files.

mod artwork;
mod folder;
mod indexing;
mod job;
mod model;
mod paths;
mod queue;
mod summary;

pub use folder::{open_folder, pick_folder, FolderPickerError};
pub use model::*;
pub(crate) use paths::write_atomic;

use artwork::ArtworkCache;
use queue::load_saved_queue;
use summary::summarize_locked;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{broadcast, Notify};
use tracing::{error, info, warn};

use crate::apple::catalog::CatalogClient;
use crate::apple::library::{
    fetch_album_tracks, fetch_library_songs, fetch_playlist_tracks, LibraryError, ResolvedTrack,
};
use crate::config::EngineConfig;
use crate::download_index::DownloadIndex;
use crate::drm::DrmManager;
use crate::settings::{prepare_download_dir, EngineSettings, SettingsStore, MAX_PARALLEL_DOWNLOADS};

const STREAM_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// What the jobs of one download request have in common.
#[derive(Debug, Clone, Default)]
struct JobOptions {
    storefront: Option<String>,
    language: Option<String>,
    developer_token: Option<String>,
    overwrite: bool,
    group: Option<String>,
    folder: Option<PathBuf>,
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

    pub fn summary(&self) -> DownloadSummary {
        let max = self.max_parallel();
        let st = self.state.lock().unwrap();
        summarize_locked(&st, max)
    }

    pub fn list(&self, status_filter: Option<DownloadItemStatus>, offset: usize, limit: usize) -> DownloadsPage {
        let st = self.state.lock().unwrap();
        let summary = summarize_locked(&st, self.max_parallel());
        let filtered: Vec<&DownloadJob> =
            st.jobs.iter().filter(|j| status_filter.is_none_or(|f| j.snap.status == f)).collect();
        let total_items = filtered.len();
        let bounded_limit = limit.clamp(1, 500);
        let items = filtered.into_iter().skip(offset).take(bounded_limit).map(|j| j.snap.clone()).collect();
        DownloadsPage { summary, items, total_items }
    }

    pub(crate) fn ensure_ready_and_tos(&self, acknowledge_tos: bool) -> Result<EngineSettings, DownloadError> {
        if !self.drm.is_ready() {
            return Err(DownloadError::DrmNotReady);
        }
        let mut settings = self.settings.get();
        if !settings.download_tos_acknowledged {
            if acknowledge_tos {
                settings =
                    self.settings.acknowledge_download_tos().map_err(|e| DownloadError::BadRequest(e.to_string()))?;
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
            // A song saved to a folder of its own still belongs in the library.
            let library_jobs = || st.jobs.iter().filter(|j| j.snap.folder.is_none());
            let pending_or_active: HashSet<&str> = library_jobs()
                .filter(|j| j.snap.status.is_pending_or_active())
                .flat_map(|j| [j.snap.track_id.as_str(), j.snap.source_id.as_str()])
                .collect();
            let finished_bad: HashSet<&str> = if include_previously_failed {
                HashSet::new()
            } else {
                library_jobs()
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
                if self.index.in_library(&t.track_id).is_some() {
                    continue;
                }
                to_enqueue.push(t);
            }
        }
        let count = to_enqueue.len();
        if count > 0 {
            self.enqueue_resolved(to_enqueue, JobOptions { storefront, language, group, ..Default::default() });
        }
        count
    }

    /// Cancels any active/queued download and removes finished entries for a track whose
    /// downloaded file was removed by playlist sync. Downloads into a folder of their own stay.
    pub(crate) fn purge_track(&self, catalog_id: &str, aliases: &[String]) {
        let mut keys: HashSet<&str> = HashSet::with_capacity(1 + aliases.len());
        keys.insert(catalog_id);
        for a in aliases {
            keys.insert(a.as_str());
        }
        let matches = |snap: &DownloadJobSnapshot| {
            snap.folder.is_none() && (keys.contains(snap.track_id.as_str()) || keys.contains(snap.source_id.as_str()))
        };
        let mut changed = false;
        {
            let mut st = self.state.lock().unwrap();
            let DownloadState { jobs, active, .. } = &mut *st;
            for job in jobs.iter() {
                if matches(&job.snap) {
                    if let Some(cancel) = active.get(&job.snap.id) {
                        cancel.store(true, Ordering::SeqCst);
                        changed = true;
                    }
                }
            }
            let before = jobs.len();
            jobs.retain(|j| !matches(&j.snap) || active.contains_key(&j.snap.id));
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
        let folder = chosen_folder(req.folder.as_deref())?;
        let tracks: Vec<ResolvedTrack> = req
            .tracks
            .into_iter()
            .filter_map(|t| {
                let id = t.track_id.trim().to_string();
                if id.is_empty() {
                    None
                } else {
                    Some(ResolvedTrack { track_id: id, title: t.title, artist: t.artist, album: t.album })
                }
            })
            .collect();

        if tracks.is_empty() {
            return Err(DownloadError::BadRequest("No valid track IDs provided".into()));
        }

        let summary = self.enqueue_resolved(
            tracks,
            JobOptions {
                storefront: req.storefront,
                language: req.language,
                developer_token: req.developer_token,
                overwrite: req.overwrite,
                group: clean_group(req.group.as_deref()),
                folder,
            },
        );
        Ok(summary)
    }

    fn enqueue_resolved(&self, tracks: Vec<ResolvedTrack>, options: JobOptions) -> DownloadSummary {
        let JobOptions { storefront, language, developer_token, overwrite, group, folder } = options;
        {
            let mut st = self.state.lock().unwrap();
            let mut active_ids: HashSet<String> = st
                .jobs
                .iter()
                .filter(|j| j.snap.status.is_pending_or_active() && j.snap.folder == folder)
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
                        folder: folder.clone(),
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

    pub async fn start_album_download(&self, req: AlbumDownloadRequest) -> Result<DownloadSummary, DownloadError> {
        let settings = self.ensure_ready_and_tos(req.acknowledge_tos)?;
        let folder = chosen_folder(req.folder.as_deref())?;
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
            return Err(DownloadError::BadRequest("No downloadable catalog tracks found in this album".into()));
        }

        Ok(self.enqueue_resolved(
            scan.tracks,
            JobOptions {
                storefront: Some(storefront),
                language: Some(language),
                developer_token: req.developer_token,
                overwrite: req.overwrite,
                group: Some(group_key(if req.is_library { "library-albums" } else { "albums" }, &req.album_id)),
                folder,
            },
        ))
    }

    pub async fn start_playlist_download(
        &self,
        req: PlaylistDownloadRequest,
    ) -> Result<DownloadSummary, DownloadError> {
        let settings = self.ensure_ready_and_tos(req.acknowledge_tos)?;
        let folder = chosen_folder(req.folder.as_deref())?;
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
            return Err(DownloadError::BadRequest("No downloadable catalog tracks found in this playlist".into()));
        }

        Ok(self.enqueue_resolved(
            scan.tracks,
            JobOptions {
                storefront: Some(storefront),
                language: Some(language),
                developer_token: req.developer_token,
                overwrite: req.overwrite,
                group: Some(group_key(
                    if req.is_library { "library-playlists" } else { "playlists" },
                    &req.playlist_id,
                )),
                folder,
            },
        ))
    }

    pub fn start_library_download(
        self: &Arc<Self>,
        req: LibraryDownloadRequest,
    ) -> Result<DownloadSummary, DownloadError> {
        let settings = self.ensure_ready_and_tos(req.acknowledge_tos)?;
        let music_token = self.drm.music_user_token().ok_or(DownloadError::NoMusicToken)?;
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
                            JobOptions {
                                storefront: Some(storefront),
                                language: Some(language),
                                developer_token: req.developer_token,
                                overwrite: req.overwrite,
                                group: Some("library".into()),
                                folder: None,
                            },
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
                            && matches!(job.snap.status, DownloadItemStatus::Failed | DownloadItemStatus::Cancelled)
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
        // Once a song is in a folder of its own, what counts is whether the library has it.
        let relevant = |j: &&DownloadJob| j.snap.folder.is_none() || j.snap.status.is_pending_or_active();
        for job in st.jobs.iter().filter(relevant) {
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
                    || self.index.in_library(id).is_none()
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
            if self.index.in_library(id).is_some() {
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

    /// One dispatcher fills up to `max_parallel_downloads` slots; each job runs in its own task
    /// and frees its slot (even on panic) through `SlotGuard`.
    fn spawn_worker_loop(mgr: Arc<Self>) {
        tokio::spawn(async move {
            loop {
                let max = mgr.max_parallel();
                let mut started = Vec::new();
                // Without a working session every job would fail, so hold them: it may be resuming after a start,
                // under repair, or waiting for the user to sign in.
                let drm_down = !mgr.drm.is_ready() || mgr.drm.is_recovering();
                {
                    let mut st = mgr.state.lock().unwrap();
                    while !drm_down && !st.paused && st.active.len() < max {
                        let Some(job) = st.jobs.iter_mut().find(|j| j.snap.status == DownloadItemStatus::Queued) else {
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
                    if drm_down {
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

    pub fn is_scanning(&self) -> bool {
        self.state.lock().unwrap().scanning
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

fn chosen_folder(raw: Option<&str>) -> Result<Option<PathBuf>, DownloadError> {
    raw.map(prepare_download_dir).transpose().map_err(|e| DownloadError::BadRequest(e.to_string()))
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

#[cfg(test)]
mod tests;
