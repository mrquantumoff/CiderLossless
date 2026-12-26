use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use crate::alac::mp4::{decrypt_and_patch_fragment, read_and_transform_init, read_next_fragment};
use crate::apple::catalog::{CatalogClient, SongInfo};
use crate::apple::hls::{CbcsMediaPlaylist, MasterPlaylist};
use crate::cache::{enforce_cache_limit, ProgressiveStream};
use crate::clock::SmoothClock;
use crate::config::EngineConfig;
use crate::download_index::{DownloadIndex, IndexEntry};
use crate::drm::{DrmManager, FairPlayKeySession};
use crate::gapless::{PcmQueue, QueueBytes, QueuedTrack};
use crate::loudness;
use crate::native_out::{NativePlayer, OpenError};
use crate::pcm::Media;
use crate::settings::SettingsStore;
use crate::settings::{EngineSettings, OutputMode};
use crate::vlc::VlcPlayer;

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
    /// The track that will follow this one without a gap, once it is ready.
    #[serde(default)]
    pub next_track_id: Option<String>,
    /// In the reply to a play request: the track was already joined to the previous one, so
    /// nothing was restarted.
    #[serde(default)]
    pub continued: bool,
    /// Windows: exclusive output was requested but another app holds the device in exclusive mode.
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
        if (amp - 1.0).abs() < 1e-4 {
            1.0
        } else {
            amp
        }
    }

    /// libVLC volume is not linear: VLC maps it to amplitude as `(v/100)^3` (its software
    /// mixer and the PulseAudio/PipeWire output both use the cubic scale), so take the cube root.
    fn vlc_volume(&self) -> i32 {
        (self.amplitude().max(0.0).cbrt() * 100.0).round() as i32
    }

    fn info(&self) -> NormalizationInfo {
        NormalizationInfo {
            enabled: self.normalization,
            target_lufs: self.target_lufs,
            gain_db: self.applied_gain_db(),
        }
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
            normalization: NormalizationInfo {
                enabled: false,
                target_lufs: loudness::DEFAULT_TARGET_LUFS,
                gain_db: None,
            },
            output: None,
            sampled_at_ms: 0,
            output_busy: false,
            next_track_id: None,
            continued: false,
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

/// What a snapshot shows about a track.
#[derive(Debug, Clone, Default)]
pub struct TrackInfo {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub artwork_url: Option<String>,
    pub duration_ms: u64,
    pub format: Option<AudioFormatInfo>,
}

struct Playing {
    queue: Arc<PcmQueue>,
    /// The track being heard and where it starts on the queue.
    track: Arc<QueuedTrack>,
    start: u64,
}

impl Playing {
    fn rate(&self) -> f64 {
        self.queue.format().sample_rate as f64
    }

    fn start_ms(&self) -> f64 {
        self.start as f64 * 1000.0 / self.rate()
    }

    /// Whether the current track is in its last moments, with the queue at `queue_ms`. Its length
    /// is exact once decoded to its end, and the catalog's (0 if unknown) until then.
    fn is_ending(&self, queue_ms: f64) -> bool {
        let duration_ms = match self.queue.at(self.start).frames {
            Some(frames) => frames as f64 * 1000.0 / self.rate(),
            None => self.track.info.lock().unwrap().duration_ms as f64,
        };
        duration_ms > 0.0 && self.start_ms() + duration_ms - queue_ms <= HANDOFF_WINDOW_MS
    }
}

struct NextTrack {
    track_id: String,
    /// `None` while it is being prepared.
    track: Option<Arc<QueuedTrack>>,
}

/// Cider and the engine reach the end of a track at slightly different moments. This tracks
/// which of them has moved on to the next one, so Cider's play request for it is recognised
/// instead of restarting the audio.
#[derive(Clone, Copy, PartialEq)]
enum Handoff {
    /// Both are on the same track.
    Settled,
    /// Cider asked for the next track while the engine is playing the last moments of this one.
    CiderFirst,
    /// The engine is on the next track and Cider hasn't asked for it yet.
    EngineFirst,
}

struct Transport {
    playing: Option<Playing>,
    next: Option<NextTrack>,
    handoff: Handoff,
}

/// Cider asking for the next track with at most this much left to play is the natural change of
/// track, not a skip.
const HANDOFF_WINDOW_MS: f64 = 1000.0;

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
    transport: Mutex<Transport>,
    /// Held while the output is torn down or started, so a play request and the engine's own
    /// move to the next track can't interleave.
    output_change: Mutex<()>,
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
            transport: Mutex::new(Transport { playing: None, next: None, handoff: Handoff::Settled }),
            output_change: Mutex::new(()),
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

    /// Polls the output every 10 ms to feed the smooth clock and notice when the next track
    /// starts; exits with the manager.
    fn spawn_clock(weak: std::sync::Weak<Self>) {
        std::thread::Builder::new()
            .name("vlc-clock".into())
            .spawn(move || {
                while let Some(mgr) = weak.upgrade() {
                    let (position_ms, state) = mgr.out_status();
                    mgr.clock.lock().unwrap().observe(position_ms, state == "playing", std::time::Instant::now());
                    mgr.follow_queue(state);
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
                        let (guard, _) = cvar.wait_timeout(flag, std::time::Duration::from_secs(2)).unwrap();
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
                        let mut probed = crate::output::probe(f.sample_rate, f.bit_depth, unity);
                        if let (Some(out), Some(e)) = (&mut probed, mgr.output_fallback.lock().unwrap().as_ref()) {
                            out.reasons.insert(0, format!("Exclusive output unavailable: {e}"));
                        }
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

    /// Position on the queue and state of whichever output is playing.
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
            device: format!(
                "{} (shared mode)",
                name.filter(|n| !n.is_empty() && !id.is_empty()).unwrap_or_else(|| "Windows default".into())
            ),
            sample_rate: 0,
            format: String::new(),
            bit_perfect: false,
            reasons: vec![reason],
        }
    }

    /// Starts `track` on the configured output. Exclusive modes fall back to libVLC when the
    /// device can't be opened, e.g. it is busy or doesn't support the track's sample rate.
    fn start_output(&self, track: &Arc<QueuedTrack>, start_ms: i64) -> anyhow::Result<Arc<PcmQueue>> {
        self.native.stop();
        let settings = self.settings.get();
        *self.output_fallback.lock().unwrap() = None;
        if settings.output_mode != OutputMode::System {
            let queue = PcmQueue::new(Arc::clone(track), track.format.bits);
            match self.native.load(&queue, start_ms, settings.output_mode, &settings.output_device) {
                Ok(_) => {
                    self.wake_output_probe();
                    return Ok(queue);
                }
                Err(e) => {
                    warn!(error = %e, "Exclusive output unavailable; using system output");
                    *self.output_fallback.lock().unwrap() = Some(e);
                }
            }
        }
        self.apply_output_device();
        let queue = PcmQueue::new(Arc::clone(track), QueueBytes::BITS);
        self.vlc.load(&queue, start_ms)?;
        self.wake_output_probe();
        Ok(queue)
    }

    /// Starts `track` on a fresh queue and makes it the current one. The caller holds `output_change`.
    fn begin(&self, track: Arc<QueuedTrack>, start_ms: i64, handoff: Handoff) -> anyhow::Result<()> {
        self.clock.lock().unwrap().restart(start_ms, std::time::Instant::now());
        self.apply_track_loudness(&track.track_id);
        let queue = self.start_output(&track, start_ms)?;
        {
            let mut t = self.transport.lock().unwrap();
            t.playing = Some(Playing { queue, track: Arc::clone(&track), start: 0 });
            t.handoff = handoff;
        }
        self.show_track(&track);
        info!(track = %track.track_id, format = ?track.format, "Playing");
        Ok(())
    }

    /// Stops the output and gives up on whatever was playing or queued, except the next track if
    /// it is `keep` and ready to start.
    fn halt(&self, keep: Option<&str>) -> Option<Arc<QueuedTrack>> {
        let (playing, next) = {
            let mut t = self.transport.lock().unwrap();
            t.handoff = Handoff::Settled;
            (t.playing.take(), t.next.take())
        };
        let mut next = next.and_then(|n| n.track);
        if let Some(p) = &playing {
            p.queue.set_next(None);
            if p.queue.joined_after(p.start) {
                next = None; // the output is already reading it
            }
        }
        let kept = next.as_ref().filter(|t| keep == Some(t.track_id.as_str())).cloned();
        if let (Some(t), None) = (&next, &kept) {
            t.media.abort();
        }
        if let Some(p) = playing {
            p.queue.abort();
        }
        self.vlc.stop();
        self.native.stop();
        *self.output.lock().unwrap() = None;
        kept
    }

    fn show_track(&self, track: &QueuedTrack) {
        let info = track.info.lock().unwrap().clone();
        *self.snapshot.lock().unwrap() = PlaybackSnapshot {
            state: "playing".into(),
            track_id: Some(track.track_id.clone()),
            title: info.title,
            artist: info.artist,
            album: info.album,
            artwork_url: info.artwork_url,
            duration_ms: info.duration_ms,
            format: info.format,
            ..Default::default()
        };
        self.emit();
    }

    /// Called on every clock poll: switches to the next track when the output reaches it, and
    /// starts a next track that couldn't be joined because it needs another output format.
    fn follow_queue(&self, out_state: &str) {
        let now_ms = self.clock.lock().unwrap().now_ms(std::time::Instant::now());
        let started = {
            let mut t = self.transport.lock().unwrap();
            let Some(p) = t.playing.as_mut() else { return };
            let segment = p.queue.at((now_ms * p.rate() / 1000.0) as u64);
            if segment.start <= p.start {
                None
            } else {
                p.start = segment.start;
                p.track = Arc::clone(&segment.track);
                p.queue.forget_before(segment.start);
                t.next = None;
                t.handoff = if t.handoff == Handoff::CiderFirst { Handoff::Settled } else { Handoff::EngineFirst };
                Some(segment.track)
            }
        };
        if let Some(track) = started {
            info!(track = %track.track_id, "Continued into the next track");
            self.apply_track_loudness(&track.track_id);
            self.show_track(&track);
            self.wake_output_probe();
        } else if out_state == "ended" {
            self.start_unjoined_next();
        }
    }

    fn start_unjoined_next(&self) {
        // A play request is already changing the output; it decides what plays.
        let Ok(_change) = self.output_change.try_lock() else { return };
        let (track, handoff) = {
            let mut t = self.transport.lock().unwrap();
            // Only after a complete track: one cut short by an error has no known length.
            let finished = t.playing.as_ref().is_some_and(|p| p.queue.at(p.start).frames.is_some());
            let Some(track) = t.next.as_ref().filter(|_| finished).and_then(|n| n.track.clone()) else { return };
            t.next = None;
            let handoff = if t.handoff == Handoff::CiderFirst { Handoff::Settled } else { Handoff::EngineFirst };
            (track, handoff)
        };
        if let Err(e) = self.begin(track, 0, handoff) {
            warn!(error = %e, "Could not start the next track");
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PlaybackSnapshot> {
        self.events_tx.subscribe()
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        let (_, out_state) = self.out_status();
        let mut snap = self.snapshot.lock().unwrap().clone();
        let queue_ms = self.clock.lock().unwrap().now_ms(std::time::Instant::now());
        {
            let t = self.transport.lock().unwrap();
            let start_ms = t.playing.as_ref().map_or(0.0, Playing::start_ms);
            snap.position_ms = (queue_ms - start_ms).max(0.0).round() as i64;
            snap.next_track_id = t.next.as_ref().filter(|n| n.track.is_some()).map(|n| n.track_id.clone());
        }
        snap.sampled_at_ms = unix_ms();
        snap.muted = if self.native.is_active() { self.native.muted() } else { self.vlc.status().muted };
        // On Linux the fallback plays through the sound server, just as Cider itself would.
        snap.output_busy = cfg!(windows) && matches!(*self.output_fallback.lock().unwrap(), Some(OpenError::Busy(_)));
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

    /// Whether `req` is Cider following the engine into the next track (or slightly ahead of it),
    /// which needs no change to the audio.
    fn continues(&self, req: &PlayTrackRequest) -> bool {
        if req.start_ms.unwrap_or(0) > 0 {
            return false;
        }
        let now_ms = self.clock.lock().unwrap().now_ms(std::time::Instant::now());
        let playing_now = self.out_status().1 == "playing";
        let mut t = self.transport.lock().unwrap();
        let Some(p) = &t.playing else { return false };
        if t.handoff == Handoff::EngineFirst && p.track.track_id == req.track_id {
            t.handoff = Handoff::Settled;
            return true;
        }
        let next_ready = t.next.as_ref().is_some_and(|n| n.track_id == req.track_id && n.track.is_some());
        if next_ready && playing_now && p.is_ending(now_ms) {
            t.handoff = Handoff::CiderFirst;
            return true;
        }
        false
    }

    pub async fn play_track(self: &Arc<Self>, req: PlayTrackRequest) -> anyhow::Result<PlaybackSnapshot> {
        if self.continues(&req) {
            return Ok(PlaybackSnapshot { continued: true, ..self.snapshot() });
        }
        let start_ms = req.start_ms.unwrap_or(0).max(0);
        let (gen, prepared) = {
            let _change = self.output_change.lock().unwrap();
            let gen = self.gen_counter.fetch_add(1, Ordering::SeqCst) + 1;
            let prepared = self.halt(Some(&req.track_id));
            self.clock.lock().unwrap().restart(start_ms, std::time::Instant::now());
            *self.snapshot.lock().unwrap() = PlaybackSnapshot {
                state: "loading".into(),
                track_id: Some(req.track_id.clone()),
                ..Default::default()
            };
            (gen, prepared)
        };
        self.emit();

        let track = match prepared {
            Some(track) => track,
            None => self.prepare(&req).await?,
        };
        let _change = self.output_change.lock().unwrap();
        if self.gen_counter.load(Ordering::SeqCst) != gen {
            track.media.abort(); // a newer play or stop request won
        } else {
            self.begin(track, start_ms, Handoff::Settled)?;
        }
        Ok(self.snapshot())
    }

    /// Prepares `req` to follow the current track without a gap; `None` means nothing follows.
    /// Has no effect once the next track has been joined or this one is about to end.
    pub async fn set_next(self: &Arc<Self>, req: Option<PlayTrackRequest>) -> anyhow::Result<PlaybackSnapshot> {
        let now_ms = self.clock.lock().unwrap().now_ms(std::time::Instant::now());
        let gen = {
            let mut t = self.transport.lock().unwrap();
            let Some(p) = &t.playing else { return Ok(self.snapshot_after(t)) };
            let wanted = req.as_ref().map(|r| r.track_id.as_str()).filter(|id| *id != p.track.track_id);
            let unchanged = t.next.as_ref().map(|n| n.track_id.as_str()) == wanted;
            let ending = t.next.is_some() && p.is_ending(now_ms);
            if unchanged || ending || p.queue.joined_after(p.start) {
                return Ok(self.snapshot_after(t));
            }
            p.queue.set_next(None);
            if p.queue.joined_after(p.start) {
                return Ok(self.snapshot_after(t)); // joined just now
            }
            let replaced = t.next.take();
            if let Some(track) = replaced.and_then(|n| n.track) {
                track.media.abort();
            }
            let Some(id) = wanted else { return Ok(self.snapshot_after(t)) };
            t.next = Some(NextTrack { track_id: id.to_string(), track: None });
            self.gen_counter.load(Ordering::SeqCst)
        };
        let Some(req) = req else { return Ok(self.snapshot()) };

        let prepared = self.prepare(&req).await;
        let mut t = self.transport.lock().unwrap();
        let still_wanted = self.gen_counter.load(Ordering::SeqCst) == gen
            && t.next.as_ref().is_some_and(|n| n.track_id == req.track_id && n.track.is_none());
        match prepared {
            Ok(track) if still_wanted => {
                if let Some(p) = &t.playing {
                    p.queue.set_next(Some(Arc::clone(&track)));
                }
                t.next = Some(NextTrack { track_id: req.track_id, track: Some(track) });
                drop(t);
                self.emit();
            }
            Ok(track) => track.media.abort(),
            Err(e) => {
                if still_wanted {
                    t.next = None;
                }
                return Err(e);
            }
        }
        Ok(self.snapshot())
    }

    fn snapshot_after(&self, held: std::sync::MutexGuard<'_, Transport>) -> PlaybackSnapshot {
        drop(held);
        self.snapshot()
    }

    /// Finds the track's lossless audio (downloaded file, cache or stream) and reads its header.
    /// A stream keeps downloading in the background.
    async fn prepare(self: &Arc<Self>, req: &PlayTrackRequest) -> anyhow::Result<Arc<QueuedTrack>> {
        let local = self.download_index.get().and_then(|idx| idx.get(&req.track_id));
        if local.is_none() && !self.drm.is_ready() {
            anyhow::bail!("FairPlay DRM is not ready — sign in with Apple ID first");
        }
        let settings = self.settings.get();
        let storefront = req.storefront.as_deref().unwrap_or(&settings.storefront);
        let language = req.language.as_deref().unwrap_or(&settings.language);
        let song = self.catalog.fetch_song(storefront, &req.track_id, language, req.developer_token.as_deref()).await;
        if let Ok(song) = &song {
            self.fetch_track_loudness(&req.track_id, song.preview_url.clone());
        }

        if let Some((_, entry)) = local {
            // Catalog metadata is used when the network allows; the file plays either way.
            return Self::prepare_file(&req.track_id, song.ok(), entry).await;
        }
        self.prepare_stream(req, song?, &settings).await
    }

    async fn prepare_file(
        track_id: &str,
        song: Option<SongInfo>,
        entry: IndexEntry,
    ) -> anyhow::Result<Arc<QueuedTrack>> {
        let path = std::path::PathBuf::from(&entry.path);
        let duration_ms = song.as_ref().map(|s| s.duration_ms).unwrap_or(0);
        let file_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let is_hi_res = entry.sample_rate > 48_000;
        let info = TrackInfo {
            title: song.as_ref().map(|s| s.name.clone()).or(entry.title),
            artist: song.as_ref().map(|s| s.artist_name.clone()).or(entry.artist),
            album: song.as_ref().map(|s| s.album_name.clone()).or(entry.album),
            artwork_url: song.as_ref().and_then(|s| s.artwork_url.clone()),
            duration_ms,
            format: Some(AudioFormatInfo {
                codec: entry.format,
                tier: if is_hi_res { "Hi-Res Lossless" } else { "Lossless" }.into(),
                sample_rate: entry.sample_rate,
                bit_depth: entry.bit_depth,
                bitrate_kbps: (file_len * 8).checked_div(duration_ms).unwrap_or(0) as u32,
                channels: 2,
                is_hi_res,
                is_apple_digital_master: song.as_ref().is_some_and(|s| s.is_apple_digital_master),
                cached: true,
                local_file: true,
            }),
        };
        open_track(track_id, Media::File { path, bit_depth: entry.bit_depth }, info).await
    }

    async fn prepare_stream(
        self: &Arc<Self>,
        req: &PlayTrackRequest,
        song: SongInfo,
        settings: &EngineSettings,
    ) -> anyhow::Result<Arc<QueuedTrack>> {
        let enhanced_hls = song
            .enhanced_hls
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Track {} has no lossless enhancedHls stream", req.track_id))?;
        let master = MasterPlaylist::fetch(self.catalog.http(), enhanced_hls).await?;
        let variant = master.select_alac(req.hi_res.unwrap_or(settings.hi_res))?;
        let cache_key = format!("{}-alac-{}-{}", req.track_id, variant.sample_rate, variant.bit_depth);
        let is_hi_res = variant.sample_rate > 48_000;
        let mut info = TrackInfo {
            title: Some(song.name),
            artist: Some(song.artist_name),
            album: Some(song.album_name),
            artwork_url: song.artwork_url,
            duration_ms: song.duration_ms,
            format: Some(AudioFormatInfo {
                codec: "ALAC".into(),
                tier: if is_hi_res { "Hi-Res Lossless" } else { "Lossless" }.into(),
                sample_rate: variant.sample_rate,
                bit_depth: variant.bit_depth,
                bitrate_kbps: variant.bitrate_kbps(),
                channels: variant.channels,
                is_hi_res,
                is_apple_digital_master: song.is_apple_digital_master,
                cached: false,
                local_file: false,
            }),
        };

        if let Some((stream, file_len)) = ProgressiveStream::open_cached(&self.config.cache_dir, &cache_key) {
            info.mark_cached(file_len);
            return open_track(&req.track_id, Media::Stream(stream), info).await;
        }

        let media = CbcsMediaPlaylist::fetch(self.catalog.http(), &variant.url).await?;
        let (stream, writer) = ProgressiveStream::create(&self.config.cache_dir, &cache_key)?;
        let mgr = Arc::clone(self);
        let track_id = req.track_id.clone();
        let duration_ms = song.duration_ms;
        let max_cache = settings.max_cache_bytes();
        let download = Arc::clone(&stream);
        tokio::task::spawn_blocking(move || {
            let result = decrypt_cbcs_stream(
                &mgr.drm,
                mgr.catalog.http().clone(),
                &track_id,
                &media,
                duration_ms,
                writer,
                || download.is_aborted(),
            );
            match result {
                Ok(total_bytes) => {
                    if !download.is_aborted() {
                        mgr.update_info(&download, |info| info.mark_cached(total_bytes));
                    }
                    enforce_cache_limit(&mgr.config.cache_dir, max_cache);
                }
                Err(e) if !download.is_aborted() => {
                    error!(track = %track_id, error = %e, "ALAC decryption failed");
                    mgr.stream_failed(&download, e.to_string());
                }
                Err(_) => {}
            }
        });
        open_track(&req.track_id, Media::Stream(stream), info).await
    }

    /// Changes what is known about the current or next track, if it plays from `stream`.
    fn update_info(&self, stream: &Arc<ProgressiveStream>, change: impl FnOnce(&mut TrackInfo)) {
        let t = self.transport.lock().unwrap();
        let current = t.playing.as_ref().map(|p| &p.track);
        let next = t.next.as_ref().and_then(|n| n.track.as_ref());
        let Some(track) = current.into_iter().chain(next).find(|t| t.plays(stream)) else { return };
        let mut info = track.info.lock().unwrap();
        change(&mut info);
        if current.is_some_and(|c| Arc::ptr_eq(c, track)) {
            self.snapshot.lock().unwrap().format = info.format.clone();
            drop(info);
            drop(t);
            self.emit();
        }
    }

    fn stream_failed(&self, stream: &Arc<ProgressiveStream>, message: String) {
        {
            let mut t = self.transport.lock().unwrap();
            let is_next = t.next.as_ref().and_then(|n| n.track.as_ref()).is_some_and(|t| t.plays(stream));
            match &t.playing {
                Some(p) if p.track.plays(stream) => {
                    let mut snap = self.snapshot.lock().unwrap();
                    snap.state = "error".into();
                    snap.error = Some(message);
                }
                // Cider's own play request will try it again, or fall back to Cider's stream.
                Some(p) if is_next && !p.queue.joined_after(p.start) => {
                    p.queue.set_next(None);
                    t.next = None;
                }
                _ => return,
            }
        }
        self.emit();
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
        {
            let _change = self.output_change.lock().unwrap();
            self.gen_counter.fetch_add(1, Ordering::SeqCst);
            self.halt(None);
            *self.output_fallback.lock().unwrap() = None;
            *self.snapshot.lock().unwrap() = PlaybackSnapshot::default();
        }
        self.emit();
    }

    /// Seeks within the current track.
    pub fn seek_ms(&self, pos_ms: i64) {
        let queue_ms = {
            let t = self.transport.lock().unwrap();
            match &t.playing {
                Some(p) => {
                    let known_end = p.queue.at(p.start).frames.map(|f| f as f64 * 1000.0 / p.rate());
                    (p.start_ms() + (pos_ms.max(0) as f64).min(known_end.unwrap_or(f64::MAX))).floor() as i64
                }
                None => pos_ms,
            }
        };
        self.clock.lock().unwrap().restart(queue_ms, std::time::Instant::now());
        self.vlc.seek_ms(queue_ms);
        self.native.seek_ms(queue_ms);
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

    /// Applies the track's Sound Check gain, or none until it is known.
    fn apply_track_loudness(&self, track_id: &str) {
        let gain = self.loudness_cache.lock().unwrap().get(track_id).copied().flatten();
        self.level.lock().unwrap().track_original_gain_db = gain;
        self.apply_level();
    }

    /// Reads the track's Sound Check gain from its preview (cached per track) and applies it
    /// once known if the track is playing.
    fn fetch_track_loudness(self: &Arc<Self>, track_id: &str, preview_url: Option<String>) {
        if self.loudness_cache.lock().unwrap().contains_key(track_id) {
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
            info!(track = %track_id, original_gain_db = ?gain, "Sound Check gain");
            mgr.loudness_cache.lock().unwrap().insert(track_id.clone(), gain);
            if mgr.current_track_id().as_deref() == Some(track_id.as_str()) {
                mgr.apply_track_loudness(&track_id);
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

impl TrackInfo {
    /// The whole track is on disk, so its real bitrate is known.
    fn mark_cached(&mut self, bytes: u64) {
        if let Some(format) = &mut self.format {
            format.cached = true;
            if let Some(kbps) = (bytes * 8).checked_div(self.duration_ms) {
                format.bitrate_kbps = kbps as u32;
            }
        }
    }
}

/// Reads the track's header off the async runtime. The header is the authority on the format.
async fn open_track(track_id: &str, media: Media, mut info: TrackInfo) -> anyhow::Result<Arc<QueuedTrack>> {
    let track_id = track_id.to_string();
    tokio::task::spawn_blocking(move || {
        let track = QueuedTrack::open(track_id, media, Default::default())?;
        if let Some(f) = &mut info.format {
            f.sample_rate = track.format.sample_rate;
            f.bit_depth = track.format.bits;
            f.channels = track.format.channels;
            f.is_hi_res = f.sample_rate > 48_000;
            f.tier = if f.is_hi_res { "Hi-Res Lossless" } else { "Lossless" }.into();
        }
        *track.info.lock().unwrap() = info;
        Ok(Arc::new(track))
    })
    .await?
}

/// Downloads the encrypted fMP4 from `media.file_url` over a synchronous streaming HTTP body,
/// decrypts each fragment in-place with FairPlay CBCS, and appends it to `writer`.
pub(crate) fn decrypt_cbcs_stream(
    drm: &Arc<DrmManager>,
    http: reqwest::Client,
    track_id: &str,
    media: &CbcsMediaPlaylist,
    duration_ms: u64,
    mut writer: crate::cache::StreamWriter,
    should_stop: impl Fn() -> bool,
) -> anyhow::Result<u64> {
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

        accumulated_tfdt = next_tfdt;
        seq_num += 1;
    }

    writer.finish()?;
    info!(track = %track_id, fragments = seq_num, bytes = total_written, "ALAC track decrypted and cached");
    Ok(total_written)
}

struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Result<bytes::Bytes, String>>,
    buf: bytes::Bytes,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: std::sync::mpsc::Receiver<Result<bytes::Bytes, String>>) -> Self {
        Self { rx, buf: bytes::Bytes::new(), pos: 0 }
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
