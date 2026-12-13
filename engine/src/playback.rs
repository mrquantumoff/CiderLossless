use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use crate::alac::mp4::{decrypt_and_patch_fragment, read_and_transform_init, read_next_fragment};
use crate::apple::catalog::CatalogClient;
use crate::apple::hls::{CbcsMediaPlaylist, MasterPlaylist};
use crate::cache::{enforce_cache_limit, ProgressiveStream};
use crate::config::EngineConfig;
use crate::drm::{DrmManager, FairPlayKeySession};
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
    pub volume: i32,
    pub muted: bool,
    pub format: Option<AudioFormatInfo>,
    pub error: Option<String>,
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
            volume: 100,
            muted: false,
            format: None,
            error: None,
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
    catalog: Arc<CatalogClient>,
    drm: Arc<DrmManager>,
    vlc: Arc<VlcPlayer>,
    gen_counter: AtomicU64,
    active_job: Mutex<Option<ActiveJob>>,
    snapshot: Mutex<PlaybackSnapshot>,
    events_tx: broadcast::Sender<PlaybackSnapshot>,
}

impl PlaybackManager {
    pub fn new(
        config: EngineConfig,
        catalog: Arc<CatalogClient>,
        drm: Arc<DrmManager>,
        vlc: Arc<VlcPlayer>,
    ) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            config,
            catalog,
            drm,
            vlc,
            gen_counter: AtomicU64::new(0),
            active_job: Mutex::new(None),
            snapshot: Mutex::new(PlaybackSnapshot::default()),
            events_tx,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PlaybackSnapshot> {
        self.events_tx.subscribe()
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        let vlc_st = self.vlc.status();
        let mut snap = self.snapshot.lock().unwrap().clone();
        snap.position_ms = vlc_st.position_ms;
        snap.volume = vlc_st.volume;
        snap.muted = vlc_st.muted;
        if snap.track_id.is_some() && snap.error.is_none() {
            // Preserve "loading" while VLC is still starting up
            if !(snap.state == "loading" && vlc_st.state == "idle") {
                snap.state = vlc_st.state.to_string();
            }
        }
        snap
    }

    fn emit(&self) {
        let snap = self.snapshot();
        let _ = self.events_tx.send(snap);
    }

    pub async fn play_track(self: &Arc<Self>, req: PlayTrackRequest) -> anyhow::Result<PlaybackSnapshot> {
        if !self.drm.is_ready() {
            anyhow::bail!("FairPlay DRM is not ready — sign in with Apple ID first");
        }

        let gen = self.gen_counter.fetch_add(1, Ordering::SeqCst) + 1;
        // Abort any in-flight decryptor before starting the next track
        if let Some(prev) = self.active_job.lock().unwrap().take() {
            prev.stream.abort();
        }
        self.vlc.stop();

        let storefront = req.storefront.as_deref().unwrap_or(&self.config.storefront);
        let language = req.language.as_deref().unwrap_or(&self.config.language);
        let hi_res = req.hi_res.unwrap_or(self.config.hi_res);

        {
            let mut snap = self.snapshot.lock().unwrap();
            *snap = PlaybackSnapshot {
                state: "loading".into(),
                track_id: Some(req.track_id.clone()),
                ..Default::default()
            };
        }
        self.emit();

        // 1. Fetch song catalog metadata + enhancedHls URL
        let song = self
            .catalog
            .fetch_song(storefront, &req.track_id, language, req.developer_token.as_deref())
            .await?;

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

            let reader = cached_stream.open_reader()?;
            self.vlc.load_stream(reader, req.start_ms)?;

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
        let reader = stream.open_reader()?;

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
            });
            snap.error = None;
        }
        self.emit();

        // Start libVLC immediately on the progressive stream (blocks on first bytes until init+frag0 land)
        self.vlc.load_stream(reader, req.start_ms)?;

        // Spawn blocking decryptor thread to download + FairPlay-decrypt the fMP4 fragments
        let mgr = Arc::clone(self);
        let track_id = req.track_id.clone();
        let duration_ms = song.duration_ms;
        let cache_dir = self.config.cache_dir.clone();
        let max_cache = self.config.max_cache_bytes;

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

    pub fn pause(&self) {
        self.vlc.pause();
        self.emit();
    }

    pub fn resume(&self) {
        self.vlc.resume();
        self.emit();
    }

    pub fn stop(&self) {
        self.gen_counter.fetch_add(1, Ordering::SeqCst);
        if let Some(prev) = self.active_job.lock().unwrap().take() {
            prev.stream.abort();
        }
        self.vlc.stop();
        {
            let mut snap = self.snapshot.lock().unwrap();
            *snap = PlaybackSnapshot::default();
        }
        self.emit();
    }

    pub fn seek_ms(&self, pos_ms: i64) {
        self.vlc.seek_ms(pos_ms);
        self.emit();
    }

    pub fn set_volume(&self, vol: i32) {
        self.vlc.set_volume(vol);
        self.emit();
    }

    pub fn set_mute(&self, muted: bool) {
        self.vlc.set_mute(muted);
        self.emit();
    }
}

/// Downloads the encrypted fMP4 from `media.file_url` over a synchronous streaming HTTP body,
/// decrypts each fragment in-place with FairPlay CBCS, and appends it to `writer`.
fn run_cbcs_decrypt_loop(
    mgr: &Arc<PlaybackManager>,
    gen: u64,
    track_id: &str,
    media: &CbcsMediaPlaylist,
    duration_ms: u64,
    mut writer: crate::cache::StreamWriter,
) -> anyhow::Result<u64> {
    let mut fp_session = mgr.drm.open_session()?;

    // Use a dedicated streaming reqwest::blocking-style bridge via tokio handle + SyncIoBridge
    // or a lightweight std blocking download with reqwest::Client via channel.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<bytes::Bytes, String>>(16);
    let http = mgr.catalog.http().clone();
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

    let mut total_written = init.init_bytes.len() as u64;
    if let Err(e) = writer.append(&init.init_bytes) {
        dl_handle.abort();
        return Err(e.into());
    }

    let mut seq_num: u32 = 0;
    let mut accumulated_tfdt: u64 = 0;

    loop {
        if mgr.gen_counter.load(Ordering::SeqCst) != gen {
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

        // After fragment 0 is written, emit updated live bitrate estimate
        if seq_num == 0 {
            mgr.emit();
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
