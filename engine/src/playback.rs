use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::sync::{Arc, Condvar, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use crate::alac::mp4::{decrypt_and_patch_fragment, read_and_transform_init, read_next_fragment};
use crate::apple::catalog::CatalogClient;
use crate::apple::hls::{CbcsMediaPlaylist, MasterPlaylist};
use crate::cache::{enforce_cache_limit, ProgressiveStream};
use crate::clock::SmoothClock;
use crate::config::EngineConfig;
use crate::loudness;
use crate::settings::SettingsStore;
use crate::drm::{DrmManager, FairPlayKeySession};
use crate::vlc::VlcPlayer;
use crate::native_out::{Media, NativePlayer, NativeTrack, OpenError};
use crate::settings::OutputMode;
use crate::download_index::{DownloadIndex, IndexEntry};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioFormatInfo {
    pub codec: String,
    pub tier: String,
    pub sample_rate: u32,
    pub bit_depth: u32,
    pub bitrate_kbps: u32,
    pub channels: u32,
    pub is_hi_res: bool,
    pub is_apple_digital_master: bool,
    pub cached: bool,
    /// Playing a downloaded FLAC/WAV from the download folder instead of the stream.
    #[serde(default)]
    pub local_file: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackSnapshot {
    pub state: String,
    pub track_id: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub artwork_url: Option<String>,
    pub duration_ms: u64,
    pub position_ms: i64,
    /// Cider's effective volume, 0.0–1.0.
    pub volume: f64,
    pub muted: bool,
    pub format: Option<AudioFormatInfo>,
    pub error: Option<String>,
    pub normalization: NormalizationInfo,
    /// Where the audio goes and whether it arrives bit-perfect; `None` until probed.
    pub output: Option<crate::output::OutputInfo>,
    /// Unix time in ms when `position_ms` was sampled, so clients can extrapolate the clock.
    pub sampled_at_ms: u64,
    /// Exclusive output was requested but another app holds the device in exclusive mode.
    #[serde(default)]
    pub output_busy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NormalizationInfo {
    pub enabled: bool,
    pub target_lufs: f64,
    /// Gain applied to the current track; `None` until its Sound Check tag is read, or if it has none.
    pub gain_db: Option<f64>,
}

/// Cider's effective volume and the Sound Check gain combine into the libVLC volume.
struct AudioLevel {
    /// Cider's MusicKit volume (after its volume curve), 0.0–1.0.
    volume: f64,
    normalization: bool,
    target_lufs: f64,
    /// The track's own Sound Check gain, before retargeting.
    track_original_gain_db: Option<f64>,
}

impl AudioLevel {
    fn applied_gain_db(&self) -> Option<f64> {
        self.track_original_gain_db
            .filter(|_| self.normalization)
            .map(|g| loudness::normalization_gain_db(g, self.target_lufs))
    }

    /// Linear amplitude to apply: Cider's volume times the Sound Check gain.
    fn amplitude(&self) -> f64 {
        let amp = self.volume * self.applied_gain_db().map(loudness::db_to_linear).unwrap_or(1.0);
        if (amp - 1.0).abs() < 1e-4 { 1.0 } else { amp }
    }

    /// libVLC volume is not linear: VLC maps it to amplitude as `(v/100)^3` (its software
    /// mixer and the PulseAudio/PipeWire output both use the cubic scale), so take the cube root.
    fn vlc_volume(&self) -> i32 {
        (self.amplitude().max(0.0).cbrt() * 100.0).round() as i32
    }

    fn info(&self) -> NormalizationInfo {
        NormalizationInfo { enabled: self.normalization, target_lufs: self.target_lufs, gain_db: self.applied_gain_db() }
    }
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl Default for PlaybackSnapshot {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            track_id: None,
            title: None,
            artist: None,
            album: None,
            artwork_url: None,
            duration_ms: 0,
            position_ms: 0,
            volume: 1.0,
            muted: false,
            format: None,
            error: None,
            normalization: NormalizationInfo { enabled: false, target_lufs: loudness::DEFAULT_TARGET_LUFS, gain_db: None },
            output: None,
            sampled_at_ms: 0,
            output_busy: false,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct PlayTrackRequest {
    pub track_id: String,
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub hi_res: Option<bool>,
    pub start_ms: Option<i64>,
    pub developer_token: Option<String>,
}

struct ActiveJob {
    stream: Arc<ProgressiveStream>,
}

pub struct PlaybackManager {
    config: EngineConfig,
    settings: Arc<SettingsStore>,
    level: Mutex<AudioLevel>,
    loudness_cache: Mutex<HashMap<String, Option<f64>>>,
    clock: Mutex<SmoothClock>,
    catalog: Arc<CatalogClient>,
    drm: Arc<DrmManager>,
    vlc: Arc<VlcPlayer>,
    native: NativePlayer,
    /// Why the last track fell back from exclusive to system output.
    output_fallback: Mutex<Option<OpenError>>,
    gen_counter: AtomicU64,
    active_job: Mutex<Option<ActiveJob>>,
    snapshot: Mutex<PlaybackSnapshot>,
    output: Mutex<Option<crate::output::OutputInfo>>,
    probe_wake: (Mutex<bool>, Condvar),
    events_tx: broadcast::Sender<PlaybackSnapshot>,
    download_index: std::sync::OnceLock<Arc<DownloadIndex>>,
}

impl PlaybackManager {
    /// Lets playback use downloaded files; set once at startup.
    pub fn set_download_index(&self, index: Arc<DownloadIndex>) {
        let _ = self.download_index.set(index);
    }

    pub fn current_track_id(&self) -> Option<String> {
        self.snapshot.lock().unwrap().track_id.clone()
    }

    fn wake_output_probe(&self) {
        let (lock, cvar) = &self.probe_wake;
        *lock.lock().unwrap() = true;
        cvar.notify_one();
    }

    pub fn new(
        config: EngineConfig,
        settings: Arc<SettingsStore>,
        catalog: Arc<CatalogClient>,
        drm: Arc<DrmManager>,
        vlc: Arc<VlcPlayer>,
    ) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(64);
        let mgr = Arc::new(Self {
            config,
            settings,
            level: Mutex::new(AudioLevel {
                volume: 1.0,
                normalization: false,
                target_lufs: loudness::DEFAULT_TARGET_LUFS,
                track_original_gain_db: None,
            }),
            loudness_cache: Mutex::new(HashMap::new()),
            clock: Mutex::new(SmoothClock::new()),
            catalog,
            drm,
            vlc,
            native: NativePlayer::default(),
            output_fallback: Mutex::new(None),
            gen_counter: AtomicU64::new(0),
            active_job: Mutex::new(None),
            snapshot: Mutex::new(PlaybackSnapshot::default()),
            output: Mutex::new(None),
            probe_wake: (Mutex::new(false), Condvar::new()),
            events_tx,
            download_index: std::sync::OnceLock::new(),
        });
        Self::spawn_clock(Arc::downgrade(&mgr));
        Self::spawn_output_probe(Arc::downgrade(&mgr));
        mgr
    }

    /// Polls libVLC every 10 ms to feed the smooth clock; exits with the manager.
    fn spawn_clock(weak: std::sync::Weak<Self>) {
        std::thread::Builder::new()
            .name("vlc-clock".into())
            .spawn(move || {
                while let Some(mgr) = weak.upgrade() {
                    let (position_ms, state) = mgr.out_status();
                    mgr.clock.lock().unwrap().observe(position_ms, state == "playing", std::time::Instant::now());
                    drop(mgr);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            })
            .expect("spawn clock thread");
    }

    /// Every 2 s while active (and promptly after state/level changes), asks the sound server
    /// whether the output is bit-perfect.
    fn spawn_output_probe(weak: std::sync::Weak<Self>) {
        std::thread::Builder::new()
            .name("output-probe".into())
            .spawn(move || loop {
                let woken = {
                    let Some(mgr) = weak.upgrade() else { break };
                    let (lock, cvar) = &mgr.probe_wake;
                    let mut flag = lock.lock().unwrap();
                    if !*flag {
                        let (guard, _) = cvar
                            .wait_timeout(flag, std::time::Duration::from_secs(2))
                            .unwrap();
                        flag = guard;
                    }
                    std::mem::replace(&mut *flag, false)
                };
                if woken {
                    // Let libVLC / PipeWire apply the new stream or volume before probing.
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
                let Some(mgr) = weak.upgrade() else { break };
                let out_state = mgr.out_status().1;
                let active = matches!(out_state, "playing" | "paused");
                let format = mgr.snapshot.lock().unwrap().format.clone();
                let info = match (active, format) {
                    (true, Some(_)) if mgr.native.is_active() => mgr.native.output_info(mgr.settings.get().output_mode),
                    (true, Some(_)) if cfg!(windows) => Some(mgr.shared_output_info()),
                    (true, Some(f)) => {
                        let unity = mgr.level.lock().unwrap().vlc_volume() == 100;
                        let probed = crate::output::probe(f.sample_rate, f.bit_depth, unity);
                        // While paused some servers drop the sink-input; keep the last known info
                        // until playback resumes or stops.
                        if probed.is_none() && out_state == "paused" {
                            mgr.output.lock().unwrap().clone()
                        } else {
                            probed
                        }
                    }
                    _ => None,
                };
                let changed = {
                    let mut cur = mgr.output.lock().unwrap();
                    let changed = *cur != info;
                    *cur = info;
                    changed
                };
                if changed {
                    mgr.emit();
                }
            })
            .expect("spawn output probe thread");
    }

    /// Position and state of whichever output is playing.
    fn out_status(&self) -> (i64, &'static str) {
        if self.native.is_active() {
            let st = self.native.status();
            (st.position_ms, st.state)
        } else {
            let st = self.vlc.status();
            (st.position_ms, st.state)
        }
    }

    /// Applies a changed output device to shared-mode playback without restarting the track.
    /// Exclusive output picks the device up when the next track (or replay) opens it.
    pub fn apply_output_device(&self) {
        // Device choice is Windows-only; on Linux the sound server routes the stream.
        if cfg!(windows) && !self.native.is_active() {
            self.vlc.set_device(&self.settings.get().output_device);
            self.wake_output_probe();
        }
    }

    /// Windows shared-mode output, and why it isn't exclusive.
    fn shared_output_info(&self) -> crate::output::OutputInfo {
        let reason = match self.output_fallback.lock().unwrap().as_ref() {
            Some(e) => format!("Exclusive output unavailable: {e}"),
            None => "Shared mode goes through the Windows mixer".to_string(),
        };
        let id = self.settings.get().output_device;
        let name = self.vlc.devices().into_iter().find(|(d, _)| *d == id).map(|(_, name)| name);
        crate::output::OutputInfo {
            device: format!("{} (shared mode)", name.filter(|n| !n.is_empty() && !id.is_empty()).unwrap_or_else(|| "Windows default".into())),
            sample_rate: 0,
            format: String::new(),
            bit_perfect: false,
            reasons: vec![reason],
        }
    }

    /// Starts `media` on the configured output. Exclusive modes fall back to libVLC when the
    /// device can't be opened, e.g. it is busy or doesn't support the track's sample rate.
    fn start_output(&self, media: Media, sample_rate: u32, bit_depth: u32, channels: u32, start_ms: Option<i64>) -> anyhow::Result<()> {
        self.native.stop();
        let settings = self.settings.get();
        *self.output_fallback.lock().unwrap() = None;
        if settings.output_mode != OutputMode::System {
            let track = NativeTrack { media, sample_rate, bit_depth, channels, start_ms: start_ms.unwrap_or(0) };
            let media = match self.native.load(track, settings.output_mode, &settings.output_device) {
                Ok(_) => {
                    self.wake_output_probe();
                    return Ok(());
                }
                Err((e, media)) => {
                    warn!(error = %e, "Exclusive output unavailable; using system output");
                    *self.output_fallback.lock().unwrap() = Some(e);
                    media
                }
            };
            let res = self.start_vlc(media, start_ms);
            if res.is_ok() {
                self.wake_output_probe();
            }
            return res;
        }
        let res = self.start_vlc(media, start_ms);
        if res.is_ok() {
            self.wake_output_probe();
        }
        res
    }

    fn start_vlc(&self, media: Media, start_ms: Option<i64>) -> anyhow::Result<()> {
        self.apply_output_device();
        match media {
            Media::Stream(stream) => self.vlc.load_stream(stream.open_reader()?, start_ms)?,
            Media::File { path, .. } => self.vlc.load_file(&path, start_ms)?,
        }
        Ok(())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PlaybackSnapshot> {
        self.events_tx.subscribe()
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        let (_, out_state) = self.out_status();
        let mut snap = self.snapshot.lock().unwrap().clone();
        snap.position_ms = self.clock.lock().unwrap().now_ms(std::time::Instant::now()).round() as i64;
        snap.sampled_at_ms = unix_ms();
        snap.muted = if self.native.is_active() { self.native.muted() } else { self.vlc.status().muted };
        snap.output_busy = matches!(*self.output_fallback.lock().unwrap(), Some(OpenError::Busy(_)));
        {
            let level = self.level.lock().unwrap();
            snap.volume = level.volume;
            snap.normalization = level.info();
        }
        snap.output = self.output.lock().unwrap().clone();
        if snap.track_id.is_some() && snap.error.is_none() {
            // Preserve "loading" while VLC is still starting up
            if !(snap.state == "loading" && out_state == "idle") {
                snap.state = out_state.to_string();
            }
            if out_state == "error" {
                snap.error = self.native.error();
            }
        }
        snap
    }

    fn emit(&self) {
        let snap = self.snapshot();
        let _ = self.events_tx.send(snap);
    }

    pub async fn play_track(self: &Arc<Self>, req: PlayTrackRequest) -> anyhow::Result<PlaybackSnapshot> {
        let local = self.download_index.get().and_then(|idx| idx.get(&req.track_id));
        if local.is_none() && !self.drm.is_ready() {
            anyhow::bail!("FairPlay DRM is not ready — sign in with Apple ID first");
        }

        let gen = self.gen_counter.fetch_add(1, Ordering::SeqCst) + 1;
        // Abort any in-flight decryptor before starting the next track
        if let Some(prev) = self.active_job.lock().unwrap().take() {
            prev.stream.abort();
        }
        self.vlc.stop();
        self.native.stop();
        *self.output.lock().unwrap() = None;
        self.clock.lock().unwrap().restart(req.start_ms.unwrap_or(0), std::time::Instant::now());

        let settings = self.settings.get();
        let storefront = req.storefront.as_deref().unwrap_or(&settings.storefront);
        let language = req.language.as_deref().unwrap_or(&settings.language);
        let hi_res = req.hi_res.unwrap_or(settings.hi_res);

        {
            let mut snap = self.snapshot.lock().unwrap();
            *snap = PlaybackSnapshot {
                state: "loading".into(),
                track_id: Some(req.track_id.clone()),
                ..Default::default()
            };
        }
        self.emit();

        if let Some((_, entry)) = local {
            return self.play_local_file(gen, &req, storefront, language, entry).await;
        }

        // 1. Fetch song catalog metadata + enhancedHls URL
        let song = self
            .catalog
            .fetch_song(storefront, &req.track_id, language, req.developer_token.as_deref())
            .await?;

        self.load_track_loudness(gen, &req.track_id, song.preview_url.clone());

        let enhanced_hls = song
            .enhanced_hls
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Track {} has no lossless enhancedHls stream", req.track_id))?;

        // 2. Fetch HLS master playlist and select ALAC variant
        let master = MasterPlaylist::fetch(self.catalog.http(), &enhanced_hls).await?;
        let variant = master.select_alac(hi_res)?;

        let is_hi_res = variant.sample_rate > 48_000;
        let tier = if is_hi_res {
            "Hi-Res Lossless"
        } else {
            "Lossless"
        };
        let initial_bitrate = variant.bitrate_kbps();

        let cache_key = format!(
            "{}-alac-{}-{}",
            req.track_id, variant.sample_rate, variant.bit_depth
        );

        // 3. Check disk cache first for instant playback
        if let Some((cached_stream, file_len)) = ProgressiveStream::open_cached(&self.config.cache_dir, &cache_key) {
            let measured_kbps = if song.duration_ms > 0 {
                ((file_len * 8) / song.duration_ms) as u32
            } else {
                initial_bitrate
            };

            self.start_output(
                Media::Stream(Arc::clone(&cached_stream)),
                variant.sample_rate,
                variant.bit_depth,
                variant.channels,
                req.start_ms,
            )?;

            *self.active_job.lock().unwrap() = Some(ActiveJob {
                stream: cached_stream,
            });

            {
                let mut snap = self.snapshot.lock().unwrap();
                snap.state = "playing".into();
                snap.track_id = Some(req.track_id.clone());
                snap.title = Some(song.name);
                snap.artist = Some(song.artist_name);
                snap.album = Some(song.album_name);
                snap.artwork_url = song.artwork_url;
                snap.duration_ms = song.duration_ms;
                snap.format = Some(AudioFormatInfo {
                    codec: "ALAC".into(),
                    tier: tier.into(),
                    sample_rate: variant.sample_rate,
                    bit_depth: variant.bit_depth,
                    bitrate_kbps: measured_kbps,
                    channels: variant.channels,
                    is_hi_res,
                    is_apple_digital_master: song.is_apple_digital_master,
                    cached: true,
                    local_file: false,
                });
                snap.error = None;
            }
            self.emit();
            info!(
                track = %req.track_id,
                sr = variant.sample_rate,
                bd = variant.bit_depth,
                kbps = measured_kbps,
                "Playing cached ALAC track"
            );
            return Ok(self.snapshot());
        }

        // 4. Fetch CBCS media playlist for the selected ALAC variant
        let media = CbcsMediaPlaylist::fetch(self.catalog.http(), &variant.url).await?;

        let (stream, writer) = ProgressiveStream::create(&self.config.cache_dir, &cache_key)?;

        *self.active_job.lock().unwrap() = Some(ActiveJob {
            stream: Arc::clone(&stream),
        });

        {
            let mut snap = self.snapshot.lock().unwrap();
            snap.state = "loading".into();
            snap.track_id = Some(req.track_id.clone());
            snap.title = Some(song.name.clone());
            snap.artist = Some(song.artist_name.clone());
            snap.album = Some(song.album_name.clone());
            snap.artwork_url = song.artwork_url.clone();
            snap.duration_ms = song.duration_ms;
            snap.format = Some(AudioFormatInfo {
                codec: "ALAC".into(),
                tier: tier.into(),
                sample_rate: variant.sample_rate,
                bit_depth: variant.bit_depth,
                bitrate_kbps: initial_bitrate,
                channels: variant.channels,
                is_hi_res,
                is_apple_digital_master: song.is_apple_digital_master,
                cached: false,
                local_file: false,
            });
            snap.error = None;
        }
        self.emit();

        // Start output immediately on the progressive stream (it blocks on the first bytes until init+frag0 land)
        self.start_output(
            Media::Stream(Arc::clone(&stream)),
            variant.sample_rate,
            variant.bit_depth,
            variant.channels,
            req.start_ms,
        )?;

        // Spawn blocking decryptor thread to download + FairPlay-decrypt the fMP4 fragments
        let mgr = Arc::clone(self);
        let track_id = req.track_id.clone();
        let duration_ms = song.duration_ms;
        let cache_dir = self.config.cache_dir.clone();
        let max_cache = settings.max_cache_bytes();

        tokio::task::spawn_blocking(move || {
            let result = run_cbcs_decrypt_loop(
                &mgr,
                gen,
                &track_id,
                &media,
                duration_ms,
                writer,
            );
            match result {
                Ok(total_bytes) => {
                    if mgr.gen_counter.load(Ordering::SeqCst) == gen {
                        if duration_ms > 0 {
                            let measured_kbps = ((total_bytes * 8) / duration_ms) as u32;
                            let mut snap = mgr.snapshot.lock().unwrap();
                            if let Some(ref mut fmt) = snap.format {
                                fmt.bitrate_kbps = measured_kbps;
                                fmt.cached = true;
                            }
                        }
                        mgr.emit();
                    }
                    enforce_cache_limit(&cache_dir, max_cache);
                }
                Err(e) => {
                    if mgr.gen_counter.load(Ordering::SeqCst) == gen {
                        error!(track = %track_id, error = %e, "ALAC decryption failed");
                        let mut snap = mgr.snapshot.lock().unwrap();
                        snap.state = "error".into();
                        snap.error = Some(e.to_string());
                        drop(snap);
                        mgr.emit();
                    }
                }
            }
        });

        Ok(self.snapshot())
    }

    /// Plays a downloaded FLAC/WAV. Catalog metadata (artwork, Sound Check) is used when the
    /// network allows; the file plays either way.
    async fn play_local_file(
        self: &Arc<Self>,
        gen: u64,
        req: &PlayTrackRequest,
        storefront: &str,
        language: &str,
        entry: IndexEntry,
    ) -> anyhow::Result<PlaybackSnapshot> {
        let song = self
            .catalog
            .fetch_song(storefront, &req.track_id, language, req.developer_token.as_deref())
            .await
            .ok();
        if let Some(ref song) = song {
            self.load_track_loudness(gen, &req.track_id, song.preview_url.clone());
        }
        if self.gen_counter.load(Ordering::SeqCst) != gen {
            return Ok(self.snapshot()); // a newer play request won
        }

        let path = std::path::PathBuf::from(&entry.path);
        self.start_output(
            Media::File { path: path.clone(), bit_depth: entry.bit_depth },
            entry.sample_rate,
            entry.bit_depth,
            2,
            req.start_ms,
        )?;

        let duration_ms = song.as_ref().map(|s| s.duration_ms).unwrap_or(0);
        let file_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let bitrate_kbps = (file_len * 8).checked_div(duration_ms).unwrap_or(0) as u32;
        let is_hi_res = entry.sample_rate > 48_000;
        {
            let mut snap = self.snapshot.lock().unwrap();
            snap.state = "playing".into();
            snap.track_id = Some(req.track_id.clone());
            snap.title = song.as_ref().map(|s| s.name.clone()).or(entry.title.clone());
            snap.artist = song.as_ref().map(|s| s.artist_name.clone()).or(entry.artist.clone());
            snap.album = song.as_ref().map(|s| s.album_name.clone()).or(entry.album.clone());
            snap.artwork_url = song.as_ref().and_then(|s| s.artwork_url.clone());
            snap.duration_ms = duration_ms;
            snap.format = Some(AudioFormatInfo {
                codec: entry.format.clone(),
                tier: if is_hi_res { "Hi-Res Lossless" } else { "Lossless" }.into(),
                sample_rate: entry.sample_rate,
                bit_depth: entry.bit_depth,
                bitrate_kbps,
                channels: 2,
                is_hi_res,
                is_apple_digital_master: song.as_ref().is_some_and(|s| s.is_apple_digital_master),
                cached: true,
                local_file: true,
            });
            snap.error = None;
        }
        self.emit();
        info!(track = %req.track_id, path = %entry.path, "Playing downloaded file");
        Ok(self.snapshot())
    }

    pub fn pause(&self) {
        self.vlc.pause();
        self.native.pause();
        self.emit();
    }

    pub fn resume(&self) {
        self.vlc.resume();
        self.native.resume();
        self.wake_output_probe();
        self.emit();
    }

    pub fn stop(&self) {
        self.gen_counter.fetch_add(1, Ordering::SeqCst);
        if let Some(prev) = self.active_job.lock().unwrap().take() {
            prev.stream.abort();
        }
        self.vlc.stop();
        self.native.stop();
        *self.output_fallback.lock().unwrap() = None;
        *self.output.lock().unwrap() = None;
        {
            let mut snap = self.snapshot.lock().unwrap();
            *snap = PlaybackSnapshot::default();
        }
        self.emit();
    }

    pub fn seek_ms(&self, pos_ms: i64) {
        self.clock.lock().unwrap().restart(pos_ms, std::time::Instant::now());
        self.vlc.seek_ms(pos_ms);
        self.native.seek_ms(pos_ms);
        self.emit();
    }

    pub fn set_volume(&self, volume: f64) {
        self.level.lock().unwrap().volume = if volume.is_finite() { volume.clamp(0.0, 1.0) } else { 1.0 };
        self.apply_level();
        self.emit();
    }

    pub fn set_normalization(&self, enabled: bool, target_lufs: Option<f64>) {
        {
            let mut level = self.level.lock().unwrap();
            level.normalization = enabled;
            if let Some(t) = target_lufs.filter(|t| t.is_finite()) {
                level.target_lufs = t.clamp(-40.0, 0.0);
            }
        }
        self.apply_level();
        self.emit();
    }

    fn apply_level(&self) {
        let (vol, amplitude) = {
            let level = self.level.lock().unwrap();
            (level.vlc_volume(), level.amplitude())
        };
        self.vlc.set_volume(vol);
        self.native.set_gain(amplitude);
        self.wake_output_probe();
    }

    /// Reads the track's Sound Check gain from its preview (cached per track) and applies it
    /// once known, unless another track started meanwhile.
    fn load_track_loudness(self: &Arc<Self>, gen: u64, track_id: &str, preview_url: Option<String>) {
        let cached = self.loudness_cache.lock().unwrap().get(track_id).copied();
        self.level.lock().unwrap().track_original_gain_db = cached.flatten();
        self.apply_level();
        if cached.is_some() {
            return;
        }
        let Some(url) = preview_url else {
            self.loudness_cache.lock().unwrap().insert(track_id.to_string(), None);
            return;
        };
        let mgr = Arc::clone(self);
        let track_id = track_id.to_string();
        tokio::spawn(async move {
            let gain = match mgr.catalog.http().get(&url).send().await.and_then(|r| r.error_for_status()) {
                Ok(resp) => match resp.bytes().await {
                    Ok(body) => loudness::find_itunnorm(&body).and_then(|n| loudness::soundcheck_original_gain_db(&n)),
                    Err(_) => None,
                },
                Err(e) => {
                    warn!(track = %track_id, error = %e, "Could not fetch preview for Sound Check");
                    return;
                }
            };
            mgr.loudness_cache.lock().unwrap().insert(track_id.clone(), gain);
            if mgr.gen_counter.load(Ordering::SeqCst) == gen {
                info!(track = %track_id, original_gain_db = ?gain, "Sound Check gain");
                mgr.level.lock().unwrap().track_original_gain_db = gain;
                mgr.apply_level();
                mgr.emit();
            }
        });
    }

    pub fn set_mute(&self, muted: bool) {
        self.vlc.set_mute(muted);
        self.native.set_mute(muted);
        self.wake_output_probe();
        self.emit();
    }
}

/// Downloads the encrypted fMP4 from `media.file_url` over a synchronous streaming HTTP body,
/// decrypts each fragment in-place with FairPlay CBCS, and appends it to `writer`.
pub(crate) fn decrypt_cbcs_stream<FStop, FInit, FFirst>(
    drm: &Arc<DrmManager>,
    http: reqwest::Client,
    track_id: &str,
    media: &CbcsMediaPlaylist,
    duration_ms: u64,
    mut writer: crate::cache::StreamWriter,
    should_stop: FStop,
    on_init: FInit,
    on_first_fragment: FFirst,
) -> anyhow::Result<u64>
where
    FStop: Fn() -> bool,
    FInit: Fn(&crate::alac::mp4::InitInfo),
    FFirst: Fn(),
{
    let mut fp_session = drm.open_session()?;

    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<bytes::Bytes, String>>(16);
    let file_url = media.file_url.clone();

    let dl_handle = tokio::runtime::Handle::current().spawn(async move {
        let resp = match http.get(&file_url).send().await {
            Ok(r) => match r.error_for_status() {
                Ok(ok) => ok,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            },
            Err(e) => {
                let _ = tx.send(Err(e.to_string()));
                return;
            }
        };
        let mut stream = resp.bytes_stream();
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(b) => {
                    if tx.send(Ok(b)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    break;
                }
            }
        }
    });

    let mut reader = ChannelReader::new(rx);

    let init = match read_and_transform_init(&mut reader, duration_ms) {
        Ok(i) => i,
        Err(e) => {
            dl_handle.abort();
            writer.fail(e.to_string());
            return Err(e.into());
        }
    };

    on_init(&init);

    let mut total_written = init.init_bytes.len() as u64;
    if let Err(e) = writer.append(&init.init_bytes) {
        dl_handle.abort();
        return Err(e.into());
    }

    let mut seq_num: u32 = 0;
    let mut accumulated_tfdt: u64 = 0;

    loop {
        if should_stop() {
            dl_handle.abort();
            return Ok(total_written);
        }

        let frag = match read_next_fragment(&mut reader) {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                dl_handle.abort();
                writer.fail(e.to_string());
                return Err(e.into());
            }
        };

        // Switch FairPlay key if this fragment declares a new skd:// URI
        if let Some(key_uri) = media.key_uris.get(seq_num as usize) {
            if !key_uri.is_empty() {
                if let Err(e) = fp_session.open_key(track_id, key_uri) {
                    warn!(track = %track_id, seq = seq_num, error = %e, "Failed to open FairPlay key");
                    dl_handle.abort();
                    writer.fail(e.to_string());
                    return Err(e.into());
                }
            }
        }

        let (decrypted_frag, next_tfdt) = match decrypt_and_patch_fragment(
            frag,
            init.tenc.as_ref(),
            init.default_sample_duration,
            seq_num,
            accumulated_tfdt,
            &mut fp_session,
        ) {
            Ok(v) => v,
            Err(e) => {
                dl_handle.abort();
                writer.fail(e.to_string());
                return Err(e.into());
            }
        };

        total_written += decrypted_frag.len() as u64;
        if let Err(e) = writer.append(&decrypted_frag) {
            dl_handle.abort();
            return Err(e.into());
        }

        if seq_num == 0 {
            on_first_fragment();
        }

        accumulated_tfdt = next_tfdt;
        seq_num += 1;
    }

    writer.finish()?;
    info!(track = %track_id, fragments = seq_num, bytes = total_written, "ALAC track decrypted and cached");
    Ok(total_written)
}

fn run_cbcs_decrypt_loop(
    mgr: &Arc<PlaybackManager>,
    gen: u64,
    track_id: &str,
    media: &CbcsMediaPlaylist,
    duration_ms: u64,
    writer: crate::cache::StreamWriter,
) -> anyhow::Result<u64> {
    decrypt_cbcs_stream(
        &mgr.drm,
        mgr.catalog.http().clone(),
        track_id,
        media,
        duration_ms,
        writer,
        || mgr.gen_counter.load(Ordering::SeqCst) != gen,
        |init| {
            // Update snapshot with exact ALAC cookie metadata if HLS omitted sample_rate/bit_depth
            if init.sample_rate.is_some() || init.bit_depth.is_some() {
                let mut snap = mgr.snapshot.lock().unwrap();
                if let Some(ref mut fmt) = snap.format {
                    if let Some(sr) = init.sample_rate {
                        if fmt.sample_rate == 0 {
                            fmt.sample_rate = sr;
                            fmt.is_hi_res = sr > 48_000;
                            fmt.tier = if fmt.is_hi_res {
                                "Hi-Res Lossless".into()
                            } else {
                                "Lossless".into()
                            };
                        }
                    }
                    if let Some(bd) = init.bit_depth {
                        if fmt.bit_depth == 0 {
                            fmt.bit_depth = bd;
                        }
                    }
                    if let Some(ch) = init.channels {
                        fmt.channels = ch;
                    }
                }
            }
        },
        || mgr.emit(),
    )
}

struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Result<bytes::Bytes, String>>,
    buf: bytes::Bytes,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: std::sync::mpsc::Receiver<Result<bytes::Bytes, String>>) -> Self {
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
            match self.rx.recv() {
                Ok(Ok(chunk)) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Ok(Err(e)) => return Err(std::io::Error::other(e)),
                Err(_) => return Ok(0),
            }
        }
        let avail = self.buf.len() - self.pos;
        let n = out.len().min(avail);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(volume: f64, original_gain_db: Option<f64>) -> AudioLevel {
        AudioLevel { volume, normalization: true, target_lufs: -9.0, track_original_gain_db: original_gain_db }
    }

    /// The amplitude libVLC actually applies for a given volume.
    fn vlc_amplitude(vol: i32) -> f64 {
        (vol as f64 / 100.0).powi(3)
    }

    #[test]
    fn vlc_volume_matches_requested_amplitude() {
        assert_eq!(level(1.0, None).vlc_volume(), 100);
        // -10.66 dB Sound Check retargeted to -9 LUFS is -3.66 dB, not -11 dB.
        let l = level(1.0, Some(-10.66));
        let want_db = 20.0 * l.amplitude().log10();
        let got_db = 20.0 * vlc_amplitude(l.vlc_volume()).log10();
        assert!((want_db - -3.66).abs() < 1e-6);
        assert!((got_db - want_db).abs() < 0.15, "got {got_db} dB, want {want_db} dB");
        // Cider's post-curve volume is a linear amplitude too.
        let l = level(0.35934, None);
        assert!((vlc_amplitude(l.vlc_volume()) - 0.35934).abs() < 0.01);
    }
}
