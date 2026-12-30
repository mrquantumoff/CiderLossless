//! Times lyrics that Apple Music only has as plain text or line by line, word by word with the user's own installation of
//! Soloveyko (<https://github.com/mrquantumoff/soloveyko>), which aligns them to the audio locally.
//!
//! Results are kept as word-synced TTML in `<config>/lyrics/<song id>.ttml`. The plugin shows them
//! in Cider, and downloads use them for their `.lrc` files. Drafts from Cider's lyrics editor go back
//! to the editor instead and are not kept.
//!
//! Soloveyko can also tell two singers or rappers apart, which marks each line of the TTML with one of them.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tracing::{info, warn};

use crate::apple::catalog::CatalogClient;
use crate::apple::lyrics::{fetch_track_ttml, names_singers, parse_ttml, TrackLyrics};
use crate::config::EngineConfig;
use crate::download::write_atomic;
use crate::download_index::DownloadIndex;
use crate::drm::DrmManager;
use crate::settings::{EngineSettings, SettingsStore};
use crate::stream::StreamManager;

/// Songs given to one Soloveyko process. It loads its models once per process, but a song the user
/// asks for only gets its turn between processes.
const SONGS_PER_RUN: usize = 10;
const MAX_FAILURES_SHOWN: usize = 5;
/// BCP 47 for "undetermined": plain `.txt` lyrics don't say what language they are in.
const UNKNOWN_LANGUAGE: &str = "und";
/// Has Soloveyko listen to the whole mix.
const NO_SEPARATOR: &str = "none";

#[derive(Debug, Clone, Deserialize)]
pub struct SyncSongRequest {
    pub track_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    pub storefront: Option<String>,
    /// The lyrics Cider shows, for songs whose lyrics Apple Music doesn't have.
    pub lyrics: Option<String>,
    /// The same lyrics as LRC, if Cider has a time for each line.
    #[serde(default)]
    pub lrc: Option<String>,
    /// The TTML they came from, if Cider has a time for each word.
    #[serde(default)]
    pub timed_ttml: Option<String>,
    /// Mark which of two singers performs each line. Lyrics that are word by word already keep their times.
    #[serde(default)]
    pub singers: bool,
}

/// Lyrics as Soloveyko gets them. It places words better when it knows when each line starts.
#[derive(Debug, Clone, PartialEq)]
enum LyricsInput {
    Plain(String),
    Lrc(String),
    /// Apple's TTML of lyrics timed line by line that name the singers, which Soloveyko keeps.
    Labelled(String),
    /// TTML with word times, which stay as they are.
    Timed(String),
}

impl LyricsInput {
    fn new(lyrics: &TrackLyrics) -> Option<Self> {
        lyrics.to_line_times().map(Self::Lrc).or_else(|| Self::plain(lyrics.to_plain_text()))
    }

    fn plain(text: String) -> Option<Self> {
        (!text.trim().is_empty()).then_some(Self::Plain(text))
    }

    /// The text, and the file extension that tells Soloveyko its format.
    fn file(&self) -> (&str, &'static str) {
        match self {
            Self::Plain(text) => (text, "txt"),
            Self::Lrc(text) => (text, "lrc"),
            Self::Labelled(text) | Self::Timed(text) => (text, "ttml"),
        }
    }
}

/// A draft in Cider's lyrics editor.
#[derive(Debug, Clone, Deserialize)]
pub struct SyncDraftRequest {
    #[serde(flatten)]
    pub song: SyncSongRequest,
    /// The draft as it is; its words are kept and its timing is replaced. When it has no words, the
    /// song's Apple Music lyrics are used.
    #[serde(default)]
    pub ttml: String,
}

#[derive(Debug, Clone)]
struct SyncJob {
    track_id: String,
    title: String,
    artist: String,
    album: String,
    storefront: Option<String>,
    language: String,
    lyrics: LyricsInput,
    /// Apple timed the lines. An `.lrc` file only has line times, so Apple's stay in it.
    keep_lrc: bool,
    singers: bool,
    /// Takes the TTML of a draft. Without it the result is kept as the song's lyrics.
    draft: Option<mpsc::UnboundedSender<Result<String, String>>>,
}

impl SyncJob {
    fn new(song: SyncSongRequest, lyrics: LyricsInput, language: Option<String>) -> Self {
        Self {
            track_id: song.track_id,
            title: song.title,
            artist: song.artist,
            album: song.album,
            storefront: song.storefront,
            language: language.unwrap_or_else(|| UNKNOWN_LANGUAGE.into()),
            lyrics,
            keep_lrc: false,
            singers: song.singers,
            draft: None,
        }
    }

    /// Identifies the job in the queue and names its files. A song and its draft can both be queued.
    fn key(&self) -> String {
        if self.draft.is_some() {
            format!("{}-draft", self.track_id)
        } else {
            self.track_id.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CurrentSong {
    pub track_id: String,
    pub title: String,
    /// "preparing", or Soloveyko's own stage such as "separating" or "aligning".
    pub stage: String,
    /// Progress within the stage, 0–1.
    pub progress: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SyncFailure {
    pub title: String,
    pub error: String,
}

/// Progress since the queue was last empty.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LyricSyncStatus {
    pub current: Option<CurrentSong>,
    /// Songs still to do, including the current one.
    pub remaining: usize,
    pub synced: usize,
    pub failed: usize,
    pub last_synced: Option<String>,
    pub failures: Vec<SyncFailure>,
}

#[derive(Debug, thiserror::Error)]
pub enum LyricSyncError {
    #[error("Soloveyko is not installed")]
    NotInstalled,
    #[error("Not an Apple Music catalog song")]
    InvalidTrack,
    #[error("Apple Music already has word-by-word lyrics for this song")]
    AlreadySynced,
    #[error("These lyrics already show who performs each line")]
    AlreadyLabelled,
    #[error("{0}")]
    CannotTellSingers(&'static str),
    #[error("No lyrics found for this song")]
    NoLyrics,
    #[error("{0}")]
    Failed(String),
}

#[derive(Default)]
struct SyncState {
    queue: VecDeque<SyncJob>,
    /// Keys of the current run's jobs that are not finished yet.
    running: Vec<String>,
    /// Those of them that will also have their singers told apart.
    running_singers: Vec<String>,
    status: LyricSyncStatus,
    /// Identifies the worker that owns this state; a cancelled one must not touch it any more.
    run: u64,
    worker: Option<AbortHandle>,
}

impl SyncState {
    fn finish(&mut self, job: &SyncJob, result: Result<(), String>) {
        let key = job.key();
        self.running.retain(|k| *k != key);
        self.status.current = None;
        match result {
            Ok(()) => {
                self.status.synced += 1;
                if job.draft.is_none() {
                    self.status.last_synced = Some(job.track_id.clone());
                }
            }
            Err(error) => {
                if let Some(draft) = &job.draft {
                    let _ = draft.send(Err(error.clone()));
                }
                self.note_failure(job, error);
            }
        }
    }

    fn note_failure(&mut self, job: &SyncJob, error: String) {
        self.status.failed += 1;
        self.status.failures.insert(0, SyncFailure { title: job.title.clone(), error });
        self.status.failures.truncate(MAX_FAILURES_SHOWN);
    }
}

pub struct LyricSyncManager {
    config: EngineConfig,
    settings: Arc<SettingsStore>,
    catalog: Arc<CatalogClient>,
    drm: Arc<DrmManager>,
    streams: Arc<StreamManager>,
    index: Arc<DownloadIndex>,
    state: Mutex<SyncState>,
}

impl LyricSyncManager {
    pub fn new(
        config: EngineConfig,
        settings: Arc<SettingsStore>,
        catalog: Arc<CatalogClient>,
        drm: Arc<DrmManager>,
        streams: Arc<StreamManager>,
        index: Arc<DownloadIndex>,
    ) -> Arc<Self> {
        Arc::new(Self { config, settings, catalog, drm, streams, index, state: Mutex::default() })
    }

    pub fn status(&self) -> LyricSyncStatus {
        let st = self.state.lock().unwrap();
        LyricSyncStatus { remaining: st.running.len() + st.queue.len(), ..st.status.clone() }
    }

    /// The TTML made for a song, looked up by any ID the song was downloaded under.
    pub fn saved_ttml(&self, id: &str) -> Option<String> {
        saved_ttml(&self.config, id).or_else(|| saved_ttml(&self.config, &self.index.get(id)?.0))
    }

    /// Queues one song ahead of any others that are waiting.
    pub async fn sync_song(self: &Arc<Self>, req: SyncSongRequest) -> Result<LyricSyncStatus, LyricSyncError> {
        if find_soloveyko().is_none() {
            return Err(LyricSyncError::NotInstalled);
        }
        if !is_catalog_id(&req.track_id) {
            return Err(LyricSyncError::InvalidTrack);
        }
        if req.singers {
            if let Some(problem) = LyricModels::installed().await.singers.problem() {
                return Err(LyricSyncError::CannotTellSingers(problem));
            }
        }
        let saved = self.saved_ttml(&req.track_id).filter(|_| req.singers);
        let word_synced = |ttml: &String| parse_ttml(ttml).is_some_and(|l| l.word_synced);
        let ciders = req.timed_ttml.clone().filter(|ttml| req.singers && word_synced(ttml));
        let (apple_ttml, apple) = self.apple_lyrics(&req).await.unzip();
        let (apples, apples_lines) = match apple_ttml {
            Some(ttml) if apple.as_ref().is_some_and(|l| l.word_synced) => (Some(ttml), None),
            ttml => (None, ttml),
        };
        if apples.is_some() && !req.singers {
            return Err(LyricSyncError::AlreadySynced);
        }
        if saved.iter().chain(&apples).any(|ttml| names_singers(ttml)) {
            return Err(LyricSyncError::AlreadyLabelled);
        }
        // What the user sees comes first.
        if let Some(timed) = ciders.or(apples).or(saved) {
            // Only who sings changes, which an `.lrc` file can't say.
            let job = SyncJob { keep_lrc: true, ..SyncJob::new(req, LyricsInput::Timed(timed), None) };
            self.enqueue(vec![job], true);
            return Ok(self.status());
        }
        let keep_lrc = apple.as_ref().is_some_and(|l| l.synced);
        let ciders_lrc = req.lrc.clone().filter(|t| !keep_lrc && !t.trim().is_empty()).map(LyricsInput::Lrc);
        let lyrics = apples_lines
            .filter(|ttml| names_singers(ttml))
            .map(LyricsInput::Labelled)
            .or(ciders_lrc)
            .or_else(|| LyricsInput::new(apple.as_ref()?))
            .or_else(|| LyricsInput::plain(req.lyrics.clone()?))
            .ok_or(LyricSyncError::NoLyrics)?;
        let language = apple.and_then(|l| l.language);
        self.enqueue(vec![SyncJob { keep_lrc, ..SyncJob::new(req, lyrics, language) }], true);
        Ok(self.status())
    }

    /// Times a draft from Cider's lyrics editor and returns it as TTML once it is ready.
    pub async fn sync_draft(self: &Arc<Self>, req: SyncDraftRequest) -> Result<String, LyricSyncError> {
        if find_soloveyko().is_none() {
            return Err(LyricSyncError::NotInstalled);
        }
        if !is_catalog_id(&req.song.track_id) {
            return Err(LyricSyncError::InvalidTrack);
        }
        // The editor calls every new draft English, so its language says nothing.
        let written = parse_ttml(&req.ttml).and_then(|l| LyricsInput::new(&l));
        let (lyrics, language) = match written {
            Some(lyrics) => (lyrics, None),
            None => {
                let (_, apple) = self.apple_lyrics(&req.song).await.ok_or(LyricSyncError::NoLyrics)?;
                (LyricsInput::new(&apple).ok_or(LyricSyncError::NoLyrics)?, apple.language)
            }
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let job = SyncJob { draft: Some(tx), singers: false, ..SyncJob::new(req.song, lyrics, language) };
        self.enqueue(vec![job], true);
        // The sender goes away without an answer when the queue is cancelled.
        let result = rx.recv().await.unwrap_or_else(|| Err("Lyrics sync was stopped".into()));
        result.map_err(LyricSyncError::Failed)
    }

    async fn apple_lyrics(&self, req: &SyncSongRequest) -> Option<(String, TrackLyrics)> {
        let settings = self.settings.get();
        let storefront = req.storefront.as_deref().unwrap_or(&settings.storefront);
        let token = self.drm.music_user_token()?;
        fetch_track_ttml(&self.catalog, storefront, &req.track_id, &settings.language, Some(&token), None)
            .await
            .unwrap_or_else(|e| {
                warn!(track = %req.track_id, error = %e, "Could not fetch lyrics to sync");
                None
            })
    }

    /// How many downloaded songs only have untimed lyrics.
    pub fn count_unsynced_downloads(&self) -> usize {
        self.index.entries().iter().filter(|(_, e)| unsynced_sidecar(Path::new(&e.path)).is_some()).count()
    }

    pub fn sync_downloads(self: &Arc<Self>) -> Result<LyricSyncStatus, LyricSyncError> {
        if find_soloveyko().is_none() {
            return Err(LyricSyncError::NotInstalled);
        }
        let jobs = self
            .index
            .entries()
            .into_iter()
            .filter(|(id, _)| is_catalog_id(id))
            .filter_map(|(track_id, entry)| {
                let text = std::fs::read_to_string(unsynced_sidecar(Path::new(&entry.path))?).ok()?;
                Some(SyncJob {
                    track_id,
                    title: entry.title.unwrap_or_default(),
                    artist: entry.artist.unwrap_or_default(),
                    album: entry.album.unwrap_or_default(),
                    storefront: None,
                    language: UNKNOWN_LANGUAGE.into(),
                    lyrics: LyricsInput::plain(text)?,
                    keep_lrc: false,
                    singers: false,
                    draft: None,
                })
            })
            .collect();
        self.enqueue(jobs, false);
        Ok(self.status())
    }

    /// Stops Soloveyko and forgets the songs that are waiting. Finished songs are kept.
    pub fn cancel(&self) -> LyricSyncStatus {
        {
            let mut st = self.state.lock().unwrap();
            // Dropping the worker kills its process.
            if let Some(worker) = st.worker.take() {
                worker.abort();
            }
            st.run += 1;
            st.queue.clear();
            st.running.clear();
            st.running_singers.clear();
            st.status.current = None;
        }
        self.status()
    }

    fn enqueue(self: &Arc<Self>, jobs: Vec<SyncJob>, first: bool) {
        let mut st = self.state.lock().unwrap();
        if st.worker.is_none() {
            st.status = LyricSyncStatus::default();
        }
        for mut job in jobs {
            let key = job.key();
            if first {
                job.singers |= st.queue.iter().any(|j| j.singers && j.key() == key);
                st.queue.retain(|j| j.key() != key);
            }
            // The run that is timing the song now may not have been asked for its singers.
            let asks_more = job.singers && !st.running_singers.contains(&key);
            if st.queue.iter().any(|j| j.key() == key) || (st.running.contains(&key) && !asks_more) {
                continue;
            }
            if first {
                st.queue.push_front(job);
            } else {
                st.queue.push_back(job);
            }
        }
        if st.worker.is_none() && !st.queue.is_empty() {
            st.run += 1;
            st.worker = Some(tokio::spawn(Arc::clone(self).work(st.run)).abort_handle());
        }
    }

    /// Runs `f` on the state unless this worker has been cancelled.
    fn update<T>(&self, run: u64, f: impl FnOnce(&mut SyncState) -> T) -> Option<T> {
        let mut st = self.state.lock().unwrap();
        (st.run == run).then(|| f(&mut st))
    }

    async fn work(self: Arc<Self>, run: u64) {
        loop {
            let next = self.update(run, |st| {
                // The user is waiting for the singers of a song they asked about, so it gets its own run.
                let alone = st.queue.front().is_some_and(|j| j.singers);
                let n = st.queue.len().min(if alone { 1 } else { SONGS_PER_RUN });
                let jobs: Vec<SyncJob> = st.queue.drain(..n).collect();
                st.running = jobs.iter().map(SyncJob::key).collect();
                st.running_singers = jobs.iter().filter(|j| j.singers).map(SyncJob::key).collect();
                if jobs.is_empty() {
                    st.worker = None;
                }
                jobs
            });
            let Some(jobs) = next.filter(|jobs| !jobs.is_empty()) else { return };
            if let Err(e) = self.run_soloveyko(run, &jobs).await {
                // Soloveyko itself failed, for example because its models are missing, so the
                // songs that are still waiting would fail too.
                warn!(error = %e, "Soloveyko failed");
                self.update(run, |st| {
                    for job in jobs.iter().filter(|j| st.running.contains(&j.key())).collect::<Vec<_>>() {
                        st.finish(job, Err(e.to_string()));
                    }
                    st.status.failed += st.queue.len();
                    for job in st.queue.drain(..) {
                        if let Some(draft) = job.draft {
                            let _ = draft.send(Err(e.to_string()));
                        }
                    }
                });
            }
        }
    }

    async fn run_soloveyko(&self, run: u64, jobs: &[SyncJob]) -> anyhow::Result<()> {
        let program = find_soloveyko().ok_or(LyricSyncError::NotInstalled)?;
        let dir = WorkDir::create(&self.config.cache_dir)?;

        let settings = self.settings.get();
        let models = LyricModels::installed().await;
        let mut ready: Vec<(&SyncJob, PathBuf)> = Vec::new();
        let mut manifest = Vec::new();
        let mut timed: Vec<(&SyncJob, PathBuf)> = Vec::new();
        for job in jobs {
            self.set_current(run, job, "preparing", 0.0);
            match self.streams.lossless_file(&job.track_id, job.storefront.as_deref()).await {
                Ok(audio) => {
                    let (text, extension) = job.lyrics.file();
                    let already_timed = match &job.lyrics {
                        LyricsInput::Timed(ttml) => Some(ttml.clone()),
                        // The run before this one may have timed it.
                        _ if job.singers => self.saved_ttml(&job.track_id),
                        _ => None,
                    };
                    if let Some(ttml) = already_timed {
                        std::fs::write(dir.output(job), ttml)?;
                        timed.push((job, audio));
                        continue;
                    }
                    let lyrics = dir.0.join(format!("{}.{extension}", job.key()));
                    std::fs::write(&lyrics, text)?;
                    manifest.push(ManifestItem {
                        audio: audio.clone(),
                        lyrics,
                        output: dir.output(job),
                        language: &job.language,
                        info: SongInfo { title: &job.title, artists: [&job.artist], album: &job.album },
                    });
                    ready.push((job, audio));
                }
                Err(e) => self.finish(run, job, Err(format!("Could not get the audio: {e}"))),
            }
        }
        let result = if ready.is_empty() {
            Ok(())
        } else {
            self.time_words(run, &program, &dir, &models, &ready, &manifest, &mut timed).await
        };
        // The songs that were timed are fine even if Soloveyko stopped before the rest.
        for (job, audio) in timed {
            self.set_current(run, job, "identifying", 0.0);
            // Naming the song again when it is done has Cider reload it.
            self.update(run, |st| st.status.last_synced = None);
            let labelled = tell_singers(&program, &audio, &dir.output(job), models.singer_args(&settings))
                .await
                .map_err(|e| format!("Could not identify the performers: {e}"));
            match labelled {
                Ok(()) => self.finish(run, job, self.save(job, &dir.output(job)).map_err(|e| e.to_string())),
                Err(e) if matches!(job.lyrics, LyricsInput::Timed(_)) => self.finish(run, job, Err(e)),
                // Its words are timed and saved, so it only lacks the names.
                Err(e) => {
                    warn!(track = %job.track_id, error = %e, "Synced lyrics stay unlabelled");
                    self.finish(run, job, Ok(()));
                    self.update(run, |st| st.note_failure(job, e));
                }
            }
        }
        result
    }

    /// Times `songs` in one Soloveyko process. The ones whose singers should be told apart are saved and
    /// added to `to_label`; the others are finished.
    #[allow(clippy::too_many_arguments)]
    async fn time_words<'a>(
        &self,
        run: u64,
        program: &Path,
        dir: &WorkDir,
        models: &LyricModels,
        songs: &[(&'a SyncJob, PathBuf)],
        manifest: &[ManifestItem<'_>],
        to_label: &mut Vec<(&'a SyncJob, PathBuf)>,
    ) -> anyhow::Result<()> {
        let settings = self.settings.get();
        let manifest_path = dir.0.join("manifest.json");
        std::fs::write(&manifest_path, serde_json::to_vec(manifest)?)?;

        let mut child = soloveyko_command(program)
            .args(["batch", "--jsonl", "--overwrite", "--manifest"])
            .arg(&manifest_path)
            .args(models.args(&settings))
            .spawn()
            .with_context(|| format!("failed to start {}", program.display()))?;

        let mut stderr = child.stderr.take().expect("stderr is piped");
        let errors = tokio::spawn(async move {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text).await;
            String::from_utf8_lossy(&text).into_owned()
        });
        let mut lines = BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
        let mut finished = 0;
        while let Some(line) = lines.next_line().await? {
            match serde_json::from_str::<BatchEvent>(&line) {
                Ok(BatchEvent::SongStage { index, stage, progress }) => {
                    if let Some((job, _)) = songs.get(index) {
                        self.set_current(run, job, &stage, progress);
                    }
                }
                Ok(BatchEvent::SongFinished { index, result }) => {
                    if let Some((job, audio)) = songs.get(index) {
                        finished += 1;
                        let saved = match result.error {
                            Some(error) => Err(error),
                            None => self.save(job, &dir.output(job)).map_err(|e| e.to_string()),
                        };
                        if saved.is_ok() && self.wants_singers(job, &settings, models).await {
                            to_label.push((*job, audio.clone()));
                            self.update(run, |st| st.status.last_synced = Some(job.track_id.clone()));
                        } else {
                            self.finish(run, job, saved);
                        }
                    }
                }
                Ok(BatchEvent::Other) | Err(_) => {}
            }
        }
        // Soloveyko also exits with an error when single songs failed, which is reported above.
        let status = child.wait().await?;
        if finished < songs.len() {
            let errors = errors.await.unwrap_or_default();
            anyhow::bail!("{}", last_error(&errors).unwrap_or_else(|| format!("Soloveyko stopped early ({status})")));
        }
        Ok(())
    }

    /// Whether the user asked who sings in this song, or wants to know it of every song by two artists.
    async fn wants_singers(&self, job: &SyncJob, settings: &EngineSettings, models: &LyricModels) -> bool {
        if matches!(job.lyrics, LyricsInput::Labelled(_)) {
            return false;
        }
        if job.singers {
            return true;
        }
        if job.draft.is_some() || !settings.lyrics_singers || models.singers != SingerSupport::Ready {
            return false;
        }
        let storefront = job.storefront.as_deref().unwrap_or(&settings.storefront);
        match self.catalog.fetch_song(storefront, &job.track_id, &settings.language, None).await {
            Ok(song) => song.artist_count + featured_artists(&song.name) == 2,
            Err(e) => {
                warn!(track = %job.track_id, error = %e, "Could not look up how many artists a song has");
                false
            }
        }
    }

    fn set_current(&self, run: u64, job: &SyncJob, stage: &str, progress: f64) {
        self.update(run, |st| {
            st.status.current = Some(CurrentSong {
                track_id: job.track_id.clone(),
                title: job.title.clone(),
                stage: stage.to_string(),
                progress,
            });
        });
    }

    fn finish(&self, run: u64, job: &SyncJob, result: Result<(), String>) {
        match &result {
            Ok(()) => info!(track = %job.track_id, "Synced lyrics with Soloveyko"),
            Err(e) => warn!(track = %job.track_id, error = %e, "Could not sync lyrics"),
        }
        self.update(run, |st| st.finish(job, result));
    }

    /// Keeps the TTML Soloveyko wrote, and gives a downloaded song its `.lrc` file. A draft only goes
    /// back to the editor.
    fn save(&self, job: &SyncJob, output: &Path) -> anyhow::Result<()> {
        let ttml = std::fs::read_to_string(output).context("Soloveyko wrote no lyrics")?;
        let lyrics = parse_ttml(&ttml).filter(|l| l.synced).context("Soloveyko could not time these lyrics")?;
        if let Some(draft) = &job.draft {
            let _ = draft.send(Ok(ttml));
            return Ok(());
        }
        let path = ttml_path(&self.config, &job.track_id);
        std::fs::create_dir_all(path.parent().expect("lyrics directory"))?;
        write_atomic(&path.with_extension("ttml.part"), &path, ttml.as_bytes())?;

        if job.keep_lrc || !self.settings.get().download_lyrics {
            return Ok(());
        }
        if let Some((_, entry)) = self.index.get(&job.track_id) {
            let lrc = Path::new(&entry.path).with_extension("lrc");
            let text = lyrics.to_lrc(&job.title, &job.artist, &job.album, 0);
            write_atomic(&lrc.with_extension("lrc.part"), &lrc, text.as_bytes())
                .with_context(|| format!("Could not write {}", lrc.display()))?;
        }
        Ok(())
    }
}

fn ttml_path(config: &EngineConfig, track_id: &str) -> PathBuf {
    config.config_dir.join("lyrics").join(format!("{track_id}.ttml"))
}

fn saved_ttml(config: &EngineConfig, track_id: &str) -> Option<String> {
    if !is_catalog_id(track_id) {
        return None;
    }
    std::fs::read_to_string(ttml_path(config, track_id)).ok()
}

/// `lyrics` as Apple has them, or the version Soloveyko timed if Apple's are plain text.
pub fn prefer_synced(config: &EngineConfig, track_id: &str, lyrics: TrackLyrics) -> TrackLyrics {
    if lyrics.synced {
        return lyrics;
    }
    saved_ttml(config, track_id).and_then(|ttml| parse_ttml(&ttml)).unwrap_or(lyrics)
}

/// Song IDs name files, so nothing but a catalog ID may pass.
fn is_catalog_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

/// The plain-text lyrics saved beside a downloaded song that has no synced ones.
fn unsynced_sidecar(audio: &Path) -> Option<PathBuf> {
    let text = audio.with_extension("txt");
    (text.is_file() && !audio.with_extension("lrc").exists()).then_some(text)
}

/// Finds Soloveyko: `SOLOVEYKO_BIN`, then `PATH`, then where its Windows installer puts it.
pub fn find_soloveyko() -> Option<PathBuf> {
    if let Some(bin) = std::env::var_os("SOLOVEYKO_BIN") {
        return Some(PathBuf::from(bin)).filter(|p| p.is_file());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let installed = ["LOCALAPPDATA", "ProgramFiles"]
        .into_iter()
        .filter(|_| cfg!(windows))
        .filter_map(std::env::var_os)
        .map(|dir| PathBuf::from(dir).join("Soloveyko"));
    std::env::split_paths(&path)
        .chain(installed)
        .flat_map(|dir| {
            ["soloveyko", "soloveyko-cli"].map(|n| dir.join(n).with_extension(std::env::consts::EXE_EXTENSION))
        })
        .find(|p| p.is_file())
}

fn soloveyko_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    // The engine has no console, so a console program would open a window of its own.
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    command
}

/// Marks in `lyrics` which of two singers sings each line. Soloveyko splits solo songs in two as well.
async fn tell_singers(program: &Path, audio: &Path, lyrics: &Path, args: Vec<String>) -> anyhow::Result<()> {
    let output = soloveyko_command(program).arg("singers").arg(audio).arg(lyrics).args(args).output().await?;
    if !output.status.success() {
        let error = last_error(&String::from_utf8_lossy(&output.stderr));
        anyhow::bail!("{}", error.unwrap_or_else(|| format!("Soloveyko stopped early ({})", output.status)));
    }
    Ok(())
}

/// How many artists a title names, as in "Take Care (feat. Rihanna)" or "Song [feat. A, B & C]".
fn featured_artists(title: &str) -> usize {
    let title = title.to_lowercase();
    let named = ["feat. ", "ft. ", "featuring "]
        .iter()
        .find_map(|mark| title.split_once(&format!("({mark}")).or(title.split_once(&format!("[{mark}"))));
    let Some((_, rest)) = named else { return 0 };
    // "Tyler, The Creator" is one artist.
    let names = rest.split([')', ']']).next().unwrap_or_default().replace(", the ", " the ");
    names.split([',', '&']).filter(|name| !name.trim().is_empty()).count()
}

/// Whether Soloveyko can tell two singers apart.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum SingerSupport {
    /// It is too old to know how.
    #[default]
    Unsupported,
    /// It has to download the model that hears whose voice it is.
    NeedsModel,
    Ready,
}

impl SingerSupport {
    fn problem(self) -> Option<&'static str> {
        match self {
            Self::Unsupported => Some("This needs a version of Soloveyko newer than 0.10"),
            Self::NeedsModel => Some("Download ReDimNet-M in Soloveyko's Models panel first. It is 20 MB"),
            Self::Ready => None,
        }
    }
}

/// The downloaded models Soloveyko can time lyrics with, the best for this computer first.
#[derive(Debug, Default, Serialize)]
pub struct LyricModels {
    aligners: Vec<LyricModel>,
    separators: Vec<LyricModel>,
    singers: SingerSupport,
}

#[derive(Debug, Serialize)]
struct LyricModel {
    id: String,
    name: String,
}

impl LyricModels {
    /// The models of the installed Soloveyko, or none if it can't list them.
    pub async fn installed() -> Self {
        let Some(program) = find_soloveyko() else { return Self::default() };
        Self::list(&program).await.unwrap_or_else(|e| {
            warn!(error = %e, "Could not list Soloveyko's models");
            Self::default()
        })
    }

    async fn list(program: &Path) -> anyhow::Result<Self> {
        let output = soloveyko_command(program).args(["models", "list", "--json"]).output().await?;
        let mut listed: Vec<ListedModel> = serde_json::from_slice(&output.stdout)?;
        listed.sort_by_key(|m| m.fit);
        let mut models = Self::default();
        let voice = listed.iter().find(|m| matches!(m.role, ModelRole::Voice));
        models.singers = match voice.map(|m| m.installed) {
            None => SingerSupport::Unsupported,
            Some(false) => SingerSupport::NeedsModel,
            Some(true) => SingerSupport::Ready,
        };
        for ListedModel { id, name, role, .. } in listed.into_iter().filter(|m| m.installed) {
            match role {
                ModelRole::Aligner => models.aligners.push(LyricModel { id, name }),
                ModelRole::Separator => models.separators.push(LyricModel { id, name }),
                ModelRole::Voice | ModelRole::Other => {}
            }
        }
        Ok(models)
    }

    /// Names the models to use: the chosen ones that are still installed, else the best. Left to itself,
    /// Soloveyko only uses the ones it recommends and fails without them. A role with nothing installed
    /// is left out, so that Soloveyko says what to download.
    fn args(&self, settings: &EngineSettings) -> Vec<String> {
        let mut args = Vec::new();
        let chosen = settings.lyrics_aligners.iter().filter(|id| self.aligners.iter().any(|m| m.id == **id));
        let mut aligners: Vec<&str> = chosen.map(String::as_str).collect();
        if aligners.is_empty() {
            aligners.extend(self.aligners.first().map(|m| m.id.as_str()));
        }
        if !aligners.is_empty() {
            args.extend(["--aligner".into(), aligners.join(",")]);
        }
        let separator = match settings.lyrics_separator.as_str() {
            NO_SEPARATOR => Some(NO_SEPARATOR),
            id => self.separators.iter().find(|m| m.id == id).or(self.separators.first()).map(|m| m.id.as_str()),
        };
        if let Some(id) = separator {
            args.extend(["--separator".into(), id.into()]);
        }
        args
    }

    /// Names the separator to hear the singers with. They can't be told apart in the full mix, so then
    /// Soloveyko takes the best one installed.
    fn singer_args(&self, settings: &EngineSettings) -> Vec<String> {
        let chosen = self.separators.iter().find(|m| m.id == settings.lyrics_separator);
        chosen.map(|m| vec!["--separator".into(), m.id.clone()]).unwrap_or_default()
    }
}

/// The message of the last `error: …` line Soloveyko printed.
fn last_error(stderr: &str) -> Option<String> {
    stderr.lines().rev().find_map(|l| l.trim().strip_prefix("error: ")).map(str::to_string)
}

/// A folder for one Soloveyko run, deleted with everything in it afterwards.
struct WorkDir(PathBuf);

impl WorkDir {
    fn create(cache_dir: &Path) -> std::io::Result<Self> {
        let dir = cache_dir.join("lyric-sync").join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn output(&self, job: &SyncJob) -> PathBuf {
        self.0.join(format!("{}.ttml", job.key()))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Serialize)]
struct ManifestItem<'a> {
    audio: PathBuf,
    lyrics: PathBuf,
    output: PathBuf,
    language: &'a str,
    info: SongInfo<'a>,
}

#[derive(Serialize)]
struct SongInfo<'a> {
    title: &'a str,
    artists: [&'a str; 1],
    album: &'a str,
}

/// An entry of `soloveyko models list --json`.
#[derive(Deserialize)]
struct ListedModel {
    id: String,
    name: String,
    role: ModelRole,
    installed: bool,
    fit: ModelFit,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ModelRole {
    Aligner,
    Separator,
    /// Tells whose voice it is.
    Voice,
    #[serde(other)]
    Other,
}

/// How well a model runs on this computer, best first.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
enum ModelFit {
    Recommended,
    Good,
    Slow,
    #[serde(other)]
    TooBig,
}

/// The lines of `soloveyko batch --jsonl` that matter here.
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
enum BatchEvent {
    SongStage {
        index: usize,
        stage: String,
        progress: f64,
    },
    SongFinished {
        index: usize,
        result: SongResult,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct SongResult {
    error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::download_index::IndexEntry;
    #[cfg(unix)]
    use std::time::Duration;

    #[test]
    fn only_catalog_ids_can_name_a_file() {
        assert!(is_catalog_id("6851359845"));
        for bad in ["", "i.abc", "../settings", "1/2", "123456789012345678901"] {
            assert!(!is_catalog_id(bad), "{bad}");
        }
    }

    #[test]
    fn reports_soloveykos_own_error() {
        let stderr = "a.flac: decoding (3%)\nerror: Aligner 'X' is not downloaded yet.\n";
        assert_eq!(last_error(stderr).as_deref(), Some("Aligner 'X' is not downloaded yet."));
        assert_eq!(last_error("a.flac: decoding (3%)\n"), None);
    }

    #[test]
    fn chosen_models_are_used_while_they_are_installed() {
        let model = |id: &str| LyricModel { id: id.into(), name: id.into() };
        let installed = LyricModels {
            aligners: vec![model("a"), model("b")],
            separators: vec![model("s"), model("t")],
            singers: SingerSupport::Ready,
        };
        let args = |models: &LyricModels, aligners: &[&str], separator: &str| {
            let settings = EngineSettings {
                lyrics_aligners: aligners.iter().map(|a| a.to_string()).collect(),
                lyrics_separator: separator.into(),
                ..Default::default()
            };
            models.args(&settings).join(" ")
        };
        assert_eq!(args(&installed, &[], ""), "--aligner a --separator s");
        assert_eq!(args(&installed, &["b", "a"], "t"), "--aligner b,a --separator t");
        assert_eq!(args(&installed, &["b", "deleted"], "none"), "--aligner b --separator none");
        assert_eq!(args(&installed, &["deleted"], "deleted"), "--aligner a --separator s");
        assert_eq!(args(&LyricModels::default(), &["a"], "s"), "");

        let singers = |separator: &str| {
            installed
                .singer_args(&EngineSettings { lyrics_separator: separator.into(), ..Default::default() })
                .join(" ")
        };
        assert_eq!((singers("t").as_str(), singers("none").as_str(), singers("").as_str()), ("--separator t", "", ""));
    }

    #[test]
    fn counts_the_artists_a_title_features() {
        for (title, count) in [
            ("Rich Flex", 0),
            ("Take Care (feat. Rihanna)", 1),
            ("Creepin' (Remix) [feat. 21 Savage]", 1),
            ("Song (Feat. A, B & C) [Live]", 3),
            ("The Feat. of Strength", 0),
            ("NOIZE (feat. Tyler, The Creator)", 1),
        ] {
            assert_eq!(featured_artists(title), count, "{title}");
        }
    }

    /// A stand-in that times every song but "2", writes nothing for "3", and dies on "4". Like the real
    /// one, it refuses to run when the separator it recommends is missing and no other is named.
    #[cfg(unix)]
    const FAKE_SOLOVEYKO: &str = r#"#!/bin/sh
if [ "$1" = models ]; then
  echo '[{"id":"big","name":"Big","role":"aligner","installed":true,"fit":"slow"},
    {"id":"best","name":"Best","role":"aligner","installed":true,"fit":"recommended"},
    {"id":"missing","name":"Missing","role":"separator","installed":false,"fit":"recommended"},
    {"id":"other","name":"Other","role":"separator","installed":true,"fit":"good"},
    {"id":"writer","name":"Writer","role":"transcriber","installed":true,"fit":"recommended"},
    {"id":"voices","name":"Voices","role":"voice","installed":true,"fit":"recommended"}]'
  exit
fi
if [ "$1" = singers ]; then
  grep -q solo "$3" && { echo "error: too few lines have a clear voice to compare" >&2; exit 1; }
  sed -i 's/<p /<p ttm:agent="v2" /' "$3"
  exit
fi
case "$*" in
  *"--aligner best --separator other") ;;
  *) echo "error: Recommended separator 'missing' is not downloaded yet." >&2; exit 1 ;;
esac
dir=$(dirname "$5")
echo '{"event":"started","total":1}'
i=0
for id in $(grep -o '"output":"[^"]*"' "$5" | sed 's/.*\/\([^/]*\)\.ttml"/\1/'); do
  echo "{\"event\":\"song-stage\",\"index\":$i,\"audio\":\"a\",\"stage\":\"aligning\",\"progress\":0.5}"
  [ "$id" = 11 ] && sleep 1
  case $id in
    2) echo "{\"event\":\"song-finished\",\"index\":$i,\"result\":{\"status\":\"failed\",\"error\":\"no vocals\"}}" ;;
    4) echo "error: out of memory" >&2; exit 1 ;;
    5|7-draft) exec sleep 60 ;;
    *) [ "$id" = 3 ] || echo "<tt><body><div><p begin=\"1.5\" end=\"2\"><span begin=\"1.5\" end=\"2\">$(cat "$dir/$id".[tl][xr][tc])</span></p></div></body></tt>" > "$dir/$id.ttml"
       echo "{\"event\":\"song-finished\",\"index\":$i,\"result\":{\"status\":\"synced\"}}" ;;
  esac
  i=$((i+1))
done
"#;

    #[cfg(unix)]
    fn manager(dir: &Path) -> Arc<LyricSyncManager> {
        let config = EngineConfig {
            bind_addr: "127.0.0.1".into(),
            port: 0,
            config_dir: dir.join("config"),
            cache_dir: dir.join("cache"),
            drm_base_dir: dir.join("drm"),
            lib64_dir: dir.join("lib64"),
            linker_dir: dir.join("linker"),
        };
        let settings = Arc::new(SettingsStore::load(dir.join("settings.json"), EngineSettings::default()));
        let drm = DrmManager::new(config.drm_base_dir.clone(), config.lib64_dir.clone(), config.linker_dir.clone());
        let catalog = Arc::new(CatalogClient::new());
        let streams = StreamManager::new(config.clone(), Arc::clone(&settings), Arc::clone(&catalog), Arc::clone(&drm));
        let index = Arc::new(DownloadIndex::load(dir.join("index.json")));
        streams.set_download_index(Arc::clone(&index));
        LyricSyncManager::new(config, settings, catalog, drm, streams, index)
    }

    #[cfg(unix)]
    fn add_download(mgr: &LyricSyncManager, dir: &Path, id: &str) -> PathBuf {
        let audio = dir.join(format!("0{id} Song v1.{id}.flac"));
        std::fs::write(&audio, b"audio").unwrap();
        std::fs::write(audio.with_extension("txt"), format!("line {id}\n")).unwrap();
        let path = audio.to_string_lossy().into_owned();
        mgr.index.record(id, None, IndexEntry { path, title: Some(format!("Song {id}")), ..Default::default() });
        audio
    }

    #[cfg(unix)]
    async fn wait_for(mgr: &LyricSyncManager, done: impl Fn(&LyricSyncStatus) -> bool) -> LyricSyncStatus {
        for _ in 0..500 {
            let status = mgr.status();
            if done(&status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out: {:?}", mgr.status());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn syncs_downloads_reports_failures_and_cancels() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("cl-lyric-sync-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("fake-soloveyko");
        std::fs::write(&bin, FAKE_SOLOVEYKO).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("SOLOVEYKO_BIN", &bin);
        let mgr = manager(&dir);
        let idle = |s: &LyricSyncStatus| s.remaining == 0;

        // One song succeeds, one is refused, one comes back without lyrics.
        let good = add_download(&mgr, &dir, "1");
        let refused = add_download(&mgr, &dir, "2");
        add_download(&mgr, &dir, "3");
        assert_eq!(mgr.count_unsynced_downloads(), 3);
        mgr.sync_downloads().unwrap();
        let status = wait_for(&mgr, idle).await;
        assert_eq!((status.synced, status.failed), (1, 2));
        assert_eq!(status.last_synced.as_deref(), Some("1"));
        assert!(status.failures.contains(&SyncFailure { title: "Song 2".into(), error: "no vocals".into() }));
        assert!(status.failures.iter().any(|f| f.title == "Song 3"));

        let lrc = std::fs::read_to_string(good.with_extension("lrc")).unwrap();
        assert!(lrc.contains("[00:01.50]line 1"), "{lrc}");
        assert!(!refused.with_extension("lrc").exists());
        assert!(mgr.saved_ttml("1").unwrap().contains("line 1"));
        assert!(mgr.saved_ttml("2").is_none());
        assert_eq!(mgr.count_unsynced_downloads(), 2);

        // Later downloads of the song use the synced version unless Apple has caught up.
        let plain = TrackLyrics { synced: false, word_synced: false, language: None, lines: Vec::new() };
        assert!(prefer_synced(&mgr.config, "1", plain.clone()).synced);
        assert!(!prefer_synced(&mgr.config, "2", plain).synced);

        // Soloveyko dying is reported with its own message.
        for id in ["2", "3"] {
            mgr.index.remove(id);
        }
        add_download(&mgr, &dir, "4");
        mgr.sync_downloads().unwrap();
        let status = wait_for(&mgr, idle).await;
        assert_eq!(status.failures, [SyncFailure { title: "Song 4".into(), error: "out of memory".into() }]);

        // Cancelling empties the queue, and syncing works again afterwards.
        mgr.index.remove("4");
        add_download(&mgr, &dir, "5");
        mgr.sync_downloads().unwrap();
        wait_for(&mgr, |s| s.current.as_ref().is_some_and(|c| c.stage == "aligning")).await;
        assert_eq!(mgr.cancel().remaining, 0);
        mgr.index.remove("5");
        add_download(&mgr, &dir, "6");
        mgr.sync_downloads().unwrap();
        assert_eq!(wait_for(&mgr, idle).await.synced, 1);

        // A draft keeps its own words and goes back to the editor, not into the song's lyrics.
        let lrc = std::fs::read_to_string(good.with_extension("lrc")).unwrap();
        let draft = |id: &str| SyncDraftRequest {
            song: SyncSongRequest {
                track_id: id.into(),
                title: String::new(),
                artist: String::new(),
                album: String::new(),
                storefront: None,
                lyrics: None,
                lrc: None,
                timed_ttml: None,
                singers: false,
            },
            ttml: "<tt><body><div><p>my own words</p></div></body></tt>".into(),
        };
        assert!(mgr.sync_draft(draft("1")).await.unwrap().contains("my own words"));
        assert!(!mgr.saved_ttml("1").unwrap().contains("my own words"));
        assert_eq!(std::fs::read_to_string(good.with_extension("lrc")).unwrap(), lrc);
        assert_eq!(mgr.status().last_synced, None);
        // Its line times go along.
        let mut timed = draft("1");
        timed.ttml = timed.ttml.replace("<p>", r#"<p begin="1.5" end="2">"#);
        assert!(mgr.sync_draft(timed).await.unwrap().contains("[00:01.50]my own words"));
        assert!(matches!(mgr.sync_draft(draft("i.1")).await, Err(LyricSyncError::InvalidTrack)));

        // Stopping the queue answers the editor too.
        add_download(&mgr, &dir, "7");
        let waiting = tokio::spawn({
            let (mgr, draft) = (Arc::clone(&mgr), draft("7"));
            async move { mgr.sync_draft(draft).await }
        });
        wait_for(&mgr, |s| s.current.as_ref().is_some_and(|c| c.stage == "aligning")).await;
        mgr.cancel();
        assert!(matches!(waiting.await.unwrap(), Err(LyricSyncError::Failed(_))));

        // Asked who sings, Soloveyko times the lyrics first and marks them after.
        let ask =
            |id: &str, lyrics: &str| SyncSongRequest { lyrics: Some(lyrics.into()), singers: true, ..draft(id).song };
        add_download(&mgr, &dir, "8");
        mgr.sync_song(ask("8", "two of us")).await.unwrap();
        let status = wait_for(&mgr, idle).await;
        assert_eq!((status.synced, status.failed, status.last_synced.as_deref()), (1, 0, Some("8")));
        assert!(names_singers(&mgr.saved_ttml("8").unwrap()));
        assert!(matches!(mgr.sync_song(ask("8", "two of us")).await, Err(LyricSyncError::AlreadyLabelled)));
        // Lyrics that are timed already keep their times.
        mgr.sync_song(ask("1", "other words")).await.unwrap();
        assert_eq!(wait_for(&mgr, idle).await.synced, 1);
        let labelled = mgr.saved_ttml("1").unwrap();
        assert!(names_singers(&labelled) && labelled.contains("line 1"), "{labelled}");
        // Word times that only Cider has are kept too.
        let ciders =
            r#"<tt><body><div><p begin="3" end="4"><span begin="3" end="4">community</span></p></div></body></tt>"#;
        let shown = SyncSongRequest { timed_ttml: Some(ciders.into()), ..ask("10", "community") };
        add_download(&mgr, &dir, "10");
        mgr.sync_song(shown).await.unwrap();
        wait_for(&mgr, idle).await;
        let labelled = mgr.saved_ttml("10").unwrap();
        assert!(names_singers(&labelled) && labelled.contains(r#"begin="3""#), "{labelled}");
        // Asking while the song is being timed isn't lost.
        add_download(&mgr, &dir, "11");
        mgr.sync_song(SyncSongRequest { singers: false, ..ask("11", "slow duet") }).await.unwrap();
        wait_for(&mgr, |s| s.current.as_ref().is_some_and(|c| c.stage == "aligning")).await;
        assert_eq!(mgr.sync_song(ask("11", "slow duet")).await.unwrap().remaining, 2);
        assert_eq!(wait_for(&mgr, idle).await.synced, 2);
        assert!(names_singers(&mgr.saved_ttml("11").unwrap()));
        // When it can't tell, the timed lyrics stay.
        add_download(&mgr, &dir, "9");
        mgr.sync_song(ask("9", "a solo song")).await.unwrap();
        let status = wait_for(&mgr, idle).await;
        assert_eq!((status.synced, status.failed), (1, 1));
        assert!(status.failures[0].error.contains("too few lines"), "{status:?}");
        assert!(mgr.saved_ttml("9").unwrap().contains("a solo song"));

        let leftovers = std::fs::read_dir(dir.join("cache/lyric-sync")).unwrap().count();
        assert_eq!(leftovers, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
