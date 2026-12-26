//! Times lyrics that Apple Music only has as plain text, with the user's own installation of
//! Soloveyko (<https://github.com/mrquantumoff/soloveyko>), which aligns them to the audio locally.
//!
//! Results are kept as word-synced TTML in `<config>/lyrics/<song id>.ttml`. The plugin shows them
//! in Cider, and downloads use them for their `.lrc` files.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::task::AbortHandle;
use tracing::{info, warn};

use crate::apple::catalog::CatalogClient;
use crate::apple::lyrics::{fetch_track_lyrics, parse_ttml, TrackLyrics};
use crate::config::EngineConfig;
use crate::download::write_atomic;
use crate::download_index::DownloadIndex;
use crate::drm::DrmManager;
use crate::settings::SettingsStore;
use crate::stream::StreamManager;

/// Songs given to one Soloveyko process. It loads its models once per process, but a song the user
/// asks for only gets its turn between processes.
const SONGS_PER_RUN: usize = 10;
const MAX_FAILURES_SHOWN: usize = 5;
/// BCP 47 for "undetermined": plain `.txt` lyrics don't say what language they are in.
const UNKNOWN_LANGUAGE: &str = "und";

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
    /// The untimed lyrics Cider shows, for songs whose lyrics Apple Music doesn't have.
    pub lyrics: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncJob {
    track_id: String,
    title: String,
    artist: String,
    album: String,
    storefront: Option<String>,
    language: String,
    text: String,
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
    #[error("Apple Music already has synced lyrics for this song")]
    AlreadySynced,
    #[error("No lyrics found for this song")]
    NoLyrics,
}

#[derive(Default)]
struct SyncState {
    queue: VecDeque<SyncJob>,
    /// Songs of the current run that are not finished yet.
    running: Vec<String>,
    status: LyricSyncStatus,
    /// Identifies the worker that owns this state; a cancelled one must not touch it any more.
    run: u64,
    worker: Option<AbortHandle>,
}

impl SyncState {
    fn is_pending(&self, track_id: &str) -> bool {
        self.running.iter().any(|id| id == track_id) || self.queue.iter().any(|j| j.track_id == track_id)
    }

    fn finish(&mut self, job: &SyncJob, result: Result<(), String>) {
        self.running.retain(|id| *id != job.track_id);
        self.status.current = None;
        match result {
            Ok(()) => {
                self.status.synced += 1;
                self.status.last_synced = Some(job.track_id.clone());
            }
            Err(error) => {
                self.status.failed += 1;
                self.status.failures.insert(0, SyncFailure { title: job.title.clone(), error });
                self.status.failures.truncate(MAX_FAILURES_SHOWN);
            }
        }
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
        let (text, language) = match self.apple_lyrics(&req).await {
            Some(l) if l.synced => return Err(LyricSyncError::AlreadySynced),
            Some(l) => (l.to_plain_text(), l.language),
            None => (req.lyrics.unwrap_or_default(), None),
        };
        if text.trim().is_empty() {
            return Err(LyricSyncError::NoLyrics);
        }
        self.enqueue(
            vec![SyncJob {
                track_id: req.track_id,
                title: req.title,
                artist: req.artist,
                album: req.album,
                storefront: req.storefront,
                language: language.unwrap_or_else(|| UNKNOWN_LANGUAGE.into()),
                text,
            }],
            true,
        );
        Ok(self.status())
    }

    async fn apple_lyrics(&self, req: &SyncSongRequest) -> Option<TrackLyrics> {
        let settings = self.settings.get();
        let storefront = req.storefront.as_deref().unwrap_or(&settings.storefront);
        let token = self.drm.music_user_token()?;
        fetch_track_lyrics(&self.catalog, storefront, &req.track_id, &settings.language, Some(&token), None)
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
                    text,
                })
            })
            .filter(|job| !job.text.trim().is_empty())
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
            st.status.current = None;
        }
        self.status()
    }

    fn enqueue(self: &Arc<Self>, jobs: Vec<SyncJob>, first: bool) {
        let mut st = self.state.lock().unwrap();
        if st.worker.is_none() {
            st.status = LyricSyncStatus::default();
        }
        for job in jobs {
            if first {
                st.queue.retain(|j| j.track_id != job.track_id);
            }
            if st.is_pending(&job.track_id) {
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
                let n = st.queue.len().min(SONGS_PER_RUN);
                let jobs: Vec<SyncJob> = st.queue.drain(..n).collect();
                st.running = jobs.iter().map(|j| j.track_id.clone()).collect();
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
                    for job in jobs.iter().filter(|j| st.running.contains(&j.track_id)).collect::<Vec<_>>() {
                        st.finish(job, Err(e.to_string()));
                    }
                    st.status.failed += st.queue.len();
                    st.queue.clear();
                });
            }
        }
    }

    async fn run_soloveyko(&self, run: u64, jobs: &[SyncJob]) -> anyhow::Result<()> {
        let program = find_soloveyko().ok_or(LyricSyncError::NotInstalled)?;
        let dir = WorkDir::create(&self.config.cache_dir)?;

        let mut ready: Vec<&SyncJob> = Vec::new();
        let mut manifest = Vec::new();
        for job in jobs {
            self.set_current(run, job, "preparing", 0.0);
            match self.streams.lossless_file(&job.track_id, job.storefront.as_deref()).await {
                Ok(audio) => {
                    let lyrics = dir.0.join(format!("{}.txt", job.track_id));
                    std::fs::write(&lyrics, &job.text)?;
                    manifest.push(ManifestItem {
                        audio,
                        lyrics,
                        output: dir.output(job),
                        language: &job.language,
                        info: SongInfo { title: &job.title, artists: [&job.artist], album: &job.album },
                    });
                    ready.push(job);
                }
                Err(e) => self.finish(run, job, Err(format!("Could not get the audio: {e}"))),
            }
        }
        if ready.is_empty() {
            return Ok(());
        }
        let manifest_path = dir.0.join("manifest.json");
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;

        let mut command = Command::new(&program);
        // The engine has no console, so a console program would open a window of its own.
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command
            .args(["batch", "--jsonl", "--overwrite", "--manifest"])
            .arg(&manifest_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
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
                    if let Some(job) = ready.get(index) {
                        self.set_current(run, job, &stage, progress);
                    }
                }
                Ok(BatchEvent::SongFinished { index, result }) => {
                    if let Some(job) = ready.get(index) {
                        finished += 1;
                        let saved = match result.error {
                            Some(error) => Err(error),
                            None => self.save(job, &dir.output(job)).map_err(|e| e.to_string()),
                        };
                        self.finish(run, job, saved);
                    }
                }
                Ok(BatchEvent::Other) | Err(_) => {}
            }
        }
        // Soloveyko also exits with an error when single songs failed, which is reported above.
        let status = child.wait().await?;
        if finished < ready.len() {
            let errors = errors.await.unwrap_or_default();
            anyhow::bail!("{}", last_error(&errors).unwrap_or_else(|| format!("Soloveyko stopped early ({status})")));
        }
        Ok(())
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

    /// Keeps the TTML Soloveyko wrote, and gives a downloaded song its `.lrc` file.
    fn save(&self, job: &SyncJob, output: &Path) -> anyhow::Result<()> {
        let ttml = std::fs::read_to_string(output).context("Soloveyko wrote no lyrics")?;
        let lyrics = parse_ttml(&ttml).filter(|l| l.synced).context("Soloveyko could not time these lyrics")?;
        let path = ttml_path(&self.config, &job.track_id);
        std::fs::create_dir_all(path.parent().expect("lyrics directory"))?;
        write_atomic(&path.with_extension("ttml.part"), &path, ttml.as_bytes())?;

        if !self.settings.get().download_lyrics {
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
        self.0.join(format!("{}.ttml", job.track_id))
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
    use crate::download_index::IndexEntry;
    use crate::settings::EngineSettings;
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

    /// A stand-in that times every song but "2", writes nothing for "3", and dies on "4".
    #[cfg(unix)]
    const FAKE_SOLOVEYKO: &str = r#"#!/bin/sh
dir=$(dirname "$5")
echo '{"event":"started","total":1}'
i=0
for id in $(grep -o '"output":"[^"]*"' "$5" | sed 's/.*\/\([0-9]*\)\.ttml"/\1/'); do
  echo "{\"event\":\"song-stage\",\"index\":$i,\"audio\":\"a\",\"stage\":\"aligning\",\"progress\":0.5}"
  case $id in
    2) echo "{\"event\":\"song-finished\",\"index\":$i,\"result\":{\"status\":\"failed\",\"error\":\"no vocals\"}}" ;;
    4) echo "error: out of memory" >&2; exit 1 ;;
    5) exec sleep 60 ;;
    *) [ "$id" = 3 ] || echo "<tt><body><div><p begin=\"1.5\" end=\"2\"><span begin=\"1.5\" end=\"2\">$(cat "$dir/$id.txt")</span></p></div></body></tt>" > "$dir/$id.ttml"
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
        let plain = TrackLyrics { synced: false, language: None, lines: Vec::new() };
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

        let leftovers = std::fs::read_dir(dir.join("cache/lyric-sync")).unwrap().count();
        assert_eq!(leftovers, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
