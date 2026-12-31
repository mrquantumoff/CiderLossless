//! Progressive lossless HTTP streaming for Cider's Web Audio pipeline.
//!
//! When Cider's Listening Mode, AudioLab, Equalizer, Crossfade or Automix are active,
//! the plugin plays lossless tracks through Cider's own Web Audio graph rather than
//! bypassing it with libVLC. This module decrypts Apple Music ALAC streams (or serves
//! downloaded FLAC/WAV files directly) and exposes them as seekable, byte-range HTTP
//! audio streams over loopback so Chromium's `<audio>` elements can play and crossfade
//! lossless tracks with full HTTP Range seeking.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::apple::catalog::CatalogClient;
use crate::apple::hls::{CbcsMediaPlaylist, MasterPlaylist};
use crate::cache::{cached_file, enforce_cache_limit, ProgressiveStream};
use crate::config::EngineConfig;
use crate::download_index::DownloadIndex;
use crate::drm::DrmManager;
use crate::playback::{decrypt_cbcs_stream, AudioFormatInfo};
use crate::settings::SettingsStore;
use crate::transcode::AlacPcmDecoder;

/// Keep up to 4 prepared tracks (current, next for crossfade/automix, previous, prefetch).
const MAX_PREPARED_STREAMS: usize = 4;

/// Maximum WAV data chunk size (< 4 GiB RIFF u32 limit with safety headroom).
const MAX_WAV_DATA_BYTES: u64 = (u32::MAX as u64) - 64 * 1024 * 1024;

/// Cushion added to catalog `duration_ms` when streaming progressively before EOF is known,
/// so the final milliseconds of a track are never clipped if actual PCM is slightly longer.
const PROGRESSIVE_DURATION_CUSHION_MS: u64 = 2000;
/// Fallback duration estimate if catalog `duration_ms` is 0.
const FALLBACK_DURATION_MS: u64 = 15 * 60 * 1000;

/// How long `prepare` waits for a cached ALAC file to finish decoding completely so its WAV
/// header has the exact final byte length (zero trailing padding). Cached songs decode in ~100 ms.
const CACHED_FINISH_WAIT: Duration = Duration::from_millis(600);

/// Maximum time `prepare` waits for the ALAC header + first PCM bytes when streaming fresh.
const HEADER_READY_TIMEOUT: Duration = Duration::from_secs(20);

/// Maximum time `lossless_file` waits for a song to arrive in the cache.
const LOSSLESS_FILE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Deserialize)]
pub struct PrepareStreamRequest {
    pub track_id: String,
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub hi_res: Option<bool>,
    pub developer_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedStreamInfo {
    pub stream_id: String,
    pub stream_url: String,
    pub content_type: String,
    pub track_id: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub artwork_url: Option<String>,
    pub duration_ms: u64,
    pub format: AudioFormatInfo,
}

#[derive(Clone)]
pub enum StreamSource {
    LocalFile { path: PathBuf, total_bytes: u64, content_type: &'static str },
    ProgressiveWav(Arc<ProgressiveWav>),
}

impl StreamSource {
    pub fn content_type(&self) -> &'static str {
        match self {
            Self::LocalFile { content_type, .. } => content_type,
            Self::ProgressiveWav(_) => "audio/wav",
        }
    }

    pub fn open_reader(&self) -> std::io::Result<(StreamByteReader, u64)> {
        match self {
            Self::LocalFile { path, total_bytes, .. } => {
                let file = File::open(path)?;
                Ok((StreamByteReader::File(file), *total_bytes))
            }
            Self::ProgressiveWav(wav) => {
                let (reader, total) = wav.open_reader()?;
                Ok((StreamByteReader::Wav(reader), total))
            }
        }
    }

    pub fn total_bytes_blocking(&self) -> std::io::Result<u64> {
        match self {
            Self::LocalFile { total_bytes, .. } => Ok(*total_bytes),
            Self::ProgressiveWav(wav) => wav.total_bytes_blocking(),
        }
    }

    fn is_failed(&self) -> bool {
        match self {
            Self::LocalFile { path, .. } => !path.is_file(),
            Self::ProgressiveWav(wav) => wav.is_failed(),
        }
    }

    fn abort(&self) {
        if let Self::ProgressiveWav(wav) = self {
            wav.abort();
        }
    }
}

pub enum StreamByteReader {
    File(File),
    Wav(ProgressiveWavReader),
}

impl StreamByteReader {
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::File(file) => {
                file.seek(SeekFrom::Start(offset))?;
                file.read(buf)
            }
            Self::Wav(wav) => wav.read_at(offset, buf),
        }
    }
}

struct WavState {
    header_ready: bool,
    sample_rate: u32,
    bit_depth: u32,
    channels: u32,
    declared_total_bytes: u64,
    written_bytes: u64,
    readers_opened: usize,
    finished: bool,
    aborted: bool,
    error: Option<String>,
}

/// A temp-file-backed WAV stream that becomes readable as soon as the first decoded PCM chunk
/// lands, supports blocking HTTP Range reads ahead of the decoder, and deletes its temp file
/// when dropped.
pub struct ProgressiveWav {
    path: PathBuf,
    cancel: Arc<AtomicBool>,
    source_stream: Option<Arc<ProgressiveStream>>,
    state: Mutex<WavState>,
    cond: Condvar,
}

impl ProgressiveWav {
    fn new(path: PathBuf, source_stream: Option<Arc<ProgressiveStream>>) -> Arc<Self> {
        Arc::new(Self {
            path,
            cancel: Arc::new(AtomicBool::new(false)),
            source_stream,
            state: Mutex::new(WavState {
                header_ready: false,
                sample_rate: 0,
                bit_depth: 0,
                channels: 0,
                declared_total_bytes: 44,
                written_bytes: 0,
                readers_opened: 0,
                finished: false,
                aborted: false,
                error: None,
            }),
            cond: Condvar::new(),
        })
    }

    pub fn abort(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(ref src) = self.source_stream {
            src.abort();
        }
        let mut st = self.state.lock().unwrap();
        st.aborted = true;
        self.cond.notify_all();
    }

    fn is_failed(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.aborted || st.error.is_some()
    }

    fn wait_ready(&self, wait_for_finish: Option<Duration>) -> anyhow::Result<(u32, u32, u32)> {
        let deadline = Instant::now() + HEADER_READY_TIMEOUT;
        let finish_deadline = wait_for_finish.map(|d| Instant::now() + d);
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(ref e) = st.error {
                anyhow::bail!("{e}");
            }
            if st.aborted {
                anyhow::bail!("stream preparation aborted");
            }
            if st.finished && st.header_ready {
                return Ok((st.sample_rate, st.bit_depth, st.channels));
            }
            if st.header_ready && st.written_bytes > 44 {
                match finish_deadline {
                    Some(fd) if Instant::now() < fd => {
                        let rem = fd.saturating_duration_since(Instant::now());
                        let (guard, _) = self.cond.wait_timeout(st, rem).unwrap();
                        st = guard;
                        continue;
                    }
                    _ => return Ok((st.sample_rate, st.bit_depth, st.channels)),
                }
            }
            if st.finished && !st.header_ready {
                anyhow::bail!("ALAC stream contained no audio frames");
            }
            let now = Instant::now();
            if now >= deadline {
                anyhow::bail!("timed out waiting for ALAC stream header");
            }
            let (guard, _) = self.cond.wait_timeout(st, deadline - now).unwrap();
            st = guard;
        }
    }

    pub fn total_bytes_blocking(&self) -> std::io::Result<u64> {
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(ref e) = st.error {
                return Err(std::io::Error::other(e.clone()));
            }
            if st.aborted {
                return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stream aborted"));
            }
            if st.header_ready {
                return Ok(st.declared_total_bytes);
            }
            if st.finished {
                return Err(std::io::Error::other("stream finished without header"));
            }
            st = self.cond.wait(st).unwrap();
        }
    }

    pub fn open_reader(self: &Arc<Self>) -> std::io::Result<(ProgressiveWavReader, u64)> {
        let total = {
            let mut st = self.state.lock().unwrap();
            loop {
                if let Some(ref e) = st.error {
                    return Err(std::io::Error::other(e.clone()));
                }
                if st.aborted {
                    return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stream aborted"));
                }
                if st.header_ready {
                    st.readers_opened += 1;
                    break st.declared_total_bytes;
                }
                if st.finished {
                    return Err(std::io::Error::other("stream finished without header"));
                }
                st = self.cond.wait(st).unwrap();
            }
        };
        let file = File::open(&self.path)?;
        Ok((ProgressiveWavReader { wav: Arc::clone(self), file }, total))
    }

    fn fail(&self, msg: String) {
        let mut st = self.state.lock().unwrap();
        st.error = Some(msg);
        st.finished = true;
        self.cond.notify_all();
    }
}

impl Drop for ProgressiveWav {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.path);
    }
}

pub struct ProgressiveWavReader {
    wav: Arc<ProgressiveWav>,
    file: File,
}

impl ProgressiveWavReader {
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let avail = {
            let mut st = self.wav.state.lock().unwrap();
            loop {
                if st.aborted {
                    return Ok(0);
                }
                if offset < st.written_bytes {
                    break (st.written_bytes - offset) as usize;
                }
                if st.finished {
                    if let Some(ref e) = st.error {
                        return Err(std::io::Error::other(e.clone()));
                    }
                    return Ok(0);
                }
                st = self.wav.cond.wait(st).unwrap();
            }
        };
        let to_read = buf.len().min(avail);
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read(&mut buf[..to_read])
    }
}

/// Builds a standard 44-byte RIFF PCM WAV header.
pub fn build_wav_header(sample_rate: u32, bits_per_sample: u16, channels: u16, data_bytes: u32) -> [u8; 44] {
    let bytes_per_sample = bits_per_sample.div_ceil(8) as u32;
    let block_align = channels * (bytes_per_sample as u16);
    let byte_rate = sample_rate.saturating_mul(block_align as u32);
    let riff_size = 36u32.saturating_add(data_bytes);

    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    hdr[22..24].copy_from_slice(&channels.to_le_bytes());
    hdr[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&bits_per_sample.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    hdr
}

/// Decodes a decrypted ALAC MP4 stream (`R`) into `wav`'s temp file progressively.
fn decode_alac_to_wav<R: Read>(reader: R, duration_ms: u64, wav: &Arc<ProgressiveWav>) -> anyhow::Result<()> {
    let mut decoder = AlacPcmDecoder::open(reader)?;
    let sample_rate = decoder.sample_rate();
    let bit_depth = decoder.bit_depth();
    let channels = decoder.channels();

    let wav_bits: u16 = match bit_depth {
        1..=16 => 16,
        17..=24 => 24,
        25..=32 => 32,
        other => anyhow::bail!("unsupported ALAC bit depth {other}"),
    };
    let bytes_per_sample = (wav_bits / 8) as u64;
    let block_align = (channels as u64) * bytes_per_sample;
    if block_align == 0 {
        anyhow::bail!("invalid ALAC channel count {channels}");
    }

    let base_ms = if duration_ms > 0 { duration_ms } else { FALLBACK_DURATION_MS };
    let est_ms = base_ms.saturating_add(PROGRESSIVE_DURATION_CUSHION_MS);
    let est_frames = est_ms.saturating_mul(sample_rate as u64) / 1000;
    let max_aligned = (MAX_WAV_DATA_BYTES / block_align) * block_align;
    let declared_data_bytes = est_frames.saturating_mul(block_align).min(max_aligned);

    let mut file = OpenOptions::new().create(true).write(true).truncate(true).open(&wav.path)?;

    let initial_hdr = build_wav_header(sample_rate, wav_bits, channels as u16, declared_data_bytes as u32);
    file.write_all(&initial_hdr)?;
    file.flush()?;

    {
        let mut st = wav.state.lock().unwrap();
        st.sample_rate = sample_rate;
        st.bit_depth = bit_depth;
        st.channels = channels;
        st.declared_total_bytes = 44 + declared_data_bytes;
        st.written_bytes = 44;
        st.header_ready = true;
        wav.cond.notify_all();
    }

    let mut samples = Vec::with_capacity(4096 * channels as usize);
    let mut pcm_bytes = Vec::with_capacity(4096 * block_align as usize);
    let mut data_written: u64 = 0;

    loop {
        if wav.cancel.load(Ordering::SeqCst) {
            return Ok(());
        }
        samples.clear();
        let frames = decoder.read_frames(4096, &mut samples, &wav.cancel)?;
        if frames == 0 {
            break;
        }

        pcm_bytes.clear();
        match wav_bits {
            16 => {
                let shift = 16u32.saturating_sub(bit_depth);
                for &s in &samples {
                    let v = (s << shift) as i16;
                    pcm_bytes.extend_from_slice(&v.to_le_bytes());
                }
            }
            24 => {
                let shift = 24u32.saturating_sub(bit_depth);
                for &s in &samples {
                    let b = (s << shift).to_le_bytes();
                    pcm_bytes.extend_from_slice(&b[0..3]);
                }
            }
            32 => {
                let shift = 32u32.saturating_sub(bit_depth);
                for &s in &samples {
                    pcm_bytes.extend_from_slice(&(s << shift).to_le_bytes());
                }
            }
            _ => unreachable!(),
        }

        let remaining = declared_data_bytes.saturating_sub(data_written) as usize;
        let aligned_rem = remaining - (remaining % block_align as usize);
        let to_write = pcm_bytes.len().min(aligned_rem);
        if to_write == 0 {
            break;
        }

        file.write_all(&pcm_bytes[..to_write])?;
        file.flush()?;
        data_written += to_write as u64;

        {
            let mut st = wav.state.lock().unwrap();
            st.written_bytes = 44 + data_written;
            wav.cond.notify_all();
        }
    }

    // Finalize length: patch RIFF header to exact size if no HTTP reader started yet;
    // otherwise zero-pad up to declared_total_bytes so in-flight HTTP Content-Length stays exact.
    let need_pad = {
        let mut st = wav.state.lock().unwrap();
        if st.readers_opened == 0 {
            let exact_hdr = build_wav_header(sample_rate, wav_bits, channels as u16, data_written as u32);
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&exact_hdr)?;
            file.flush()?;
            st.declared_total_bytes = 44 + data_written;
            st.written_bytes = 44 + data_written;
            st.finished = true;
            wav.cond.notify_all();
            0
        } else {
            st.declared_total_bytes.saturating_sub(st.written_bytes)
        }
    };

    if need_pad > 0 {
        let zeros = [0u8; 65_536];
        let mut remaining = need_pad;
        while remaining > 0 {
            let n = (remaining as usize).min(zeros.len());
            file.write_all(&zeros[..n])?;
            remaining -= n as u64;
        }
        file.flush()?;
        let mut st = wav.state.lock().unwrap();
        st.written_bytes = st.declared_total_bytes;
        st.finished = true;
        wav.cond.notify_all();
    }

    Ok(())
}

/// Parses a single HTTP `Range` header (`bytes=start-end`, `bytes=start-`, `bytes=-suffix`)
/// against `total_len`. Returns inclusive `(start, end)` bounds, or `None` if unsatisfiable.
pub fn parse_byte_range(header: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?.trim();
    // Reject multi-range requests (browsers only send single ranges for media elements).
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();

    if start_s.is_empty() {
        // Suffix range: bytes=-N
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }

    let start: u64 = start_s.parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if end_s.is_empty() {
        total_len - 1
    } else {
        let parsed: u64 = end_s.parse().ok()?;
        if parsed < start {
            return None;
        }
        parsed.min(total_len - 1)
    };
    Some((start, end))
}

struct PreparedEntry {
    key: (String, bool),
    info: PreparedStreamInfo,
    source: StreamSource,
    last_used: Instant,
}

pub struct StreamManager {
    config: EngineConfig,
    settings: Arc<SettingsStore>,
    catalog: Arc<CatalogClient>,
    drm: Arc<DrmManager>,
    download_index: OnceLock<Arc<DownloadIndex>>,
    entries: Mutex<Vec<PreparedEntry>>,
    in_flight: Mutex<HashMap<(String, bool), Arc<Notify>>>,
    /// One reference per open response body, besides this one.
    readers: Arc<()>,
}

struct InFlightGuard<'a> {
    map: &'a Mutex<HashMap<(String, bool), Arc<Notify>>>,
    key: (String, bool),
    notify: Arc<Notify>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.map.lock().unwrap().remove(&self.key);
        self.notify.notify_waiters();
    }
}

impl StreamManager {
    pub fn new(
        config: EngineConfig,
        settings: Arc<SettingsStore>,
        catalog: Arc<CatalogClient>,
        drm: Arc<DrmManager>,
    ) -> Arc<Self> {
        let streams_dir = config.cache_dir.join("streams");
        if let Ok(read_dir) = std::fs::read_dir(&streams_dir) {
            for entry in read_dir.flatten() {
                if entry.path().extension().and_then(|s| s.to_str()) == Some("wav") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Arc::new(Self {
            config,
            settings,
            catalog,
            drm,
            download_index: OnceLock::new(),
            entries: Mutex::new(Vec::new()),
            in_flight: Mutex::new(HashMap::new()),
            readers: Arc::new(()),
        })
    }

    pub fn set_download_index(&self, index: Arc<DownloadIndex>) {
        let _ = self.download_index.set(index);
    }

    pub fn get_source(&self, stream_id: &str) -> Option<StreamSource> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.iter_mut().find(|e| e.info.stream_id == stream_id)?;
        entry.last_used = Instant::now();
        Some(entry.source.clone())
    }

    /// Held for as long as a player reads a stream.
    pub fn reader_guard(&self) -> Arc<()> {
        Arc::clone(&self.readers)
    }

    pub fn is_read(&self) -> bool {
        Arc::strong_count(&self.readers) > 1
    }

    /// The songs whose downloaded files are being played, or soon will be.
    pub fn tracks_from_downloads(&self) -> Vec<String> {
        let entries = self.entries.lock().unwrap();
        let from_file = entries.iter().filter(|e| matches!(e.source, StreamSource::LocalFile { .. }));
        from_file.map(|e| e.info.track_id.clone()).collect()
    }

    pub fn clear(&self) {
        let old = {
            let mut entries = self.entries.lock().unwrap();
            std::mem::take(&mut *entries)
        };
        for entry in old {
            entry.source.abort();
        }
    }

    /// A complete lossless file of a song: its download or the playback cache, or else fetched
    /// into the cache now.
    pub async fn lossless_file(self: &Arc<Self>, track_id: &str, storefront: Option<&str>) -> anyhow::Result<PathBuf> {
        if let Some((_, entry)) = self.download_index.get().and_then(|idx| idx.get(track_id)) {
            return Ok(PathBuf::from(entry.path));
        }
        if let Some(path) = cached_file(&self.config.cache_dir, track_id) {
            return Ok(path);
        }
        let info = self
            .prepare_track(PrepareStreamRequest {
                track_id: track_id.to_string(),
                storefront: storefront.map(str::to_string),
                language: None,
                hi_res: None,
                developer_token: None,
            })
            .await?;
        let deadline = Instant::now() + LOSSLESS_FILE_TIMEOUT;
        loop {
            if let Some(path) = cached_file(&self.config.cache_dir, track_id) {
                return Ok(path);
            }
            if self.get_source(&info.stream_id).is_none_or(|s| s.is_failed()) {
                anyhow::bail!("the download was interrupted");
            }
            if Instant::now() >= deadline {
                anyhow::bail!("the download took too long");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub async fn prepare_track(self: &Arc<Self>, req: PrepareStreamRequest) -> anyhow::Result<PreparedStreamInfo> {
        let settings = self.settings.get();
        let storefront = req.storefront.as_deref().unwrap_or(&settings.storefront);
        let language = req.language.as_deref().unwrap_or(&settings.language);
        let hi_res = req.hi_res.unwrap_or(settings.hi_res);
        let cache_key_pair = (req.track_id.clone(), hi_res);

        // Reuse an already-prepared healthy stream, or wait if another task is preparing it now.
        let _in_flight_guard = loop {
            {
                let mut entries = self.entries.lock().unwrap();
                if let Some(existing) = entries.iter_mut().find(|e| e.key == cache_key_pair && !e.source.is_failed()) {
                    existing.last_used = Instant::now();
                    return Ok(existing.info.clone());
                }
            }
            let wait_for = {
                let mut inflight = self.in_flight.lock().unwrap();
                if let Some(existing_notify) = inflight.get(&cache_key_pair) {
                    Some(Arc::clone(existing_notify))
                } else {
                    let notify = Arc::new(Notify::new());
                    inflight.insert(cache_key_pair.clone(), Arc::clone(&notify));
                    break InFlightGuard { map: &self.in_flight, key: cache_key_pair.clone(), notify };
                }
            };
            if let Some(notify) = wait_for {
                notify.notified().await;
            }
        };

        // Check downloaded local FLAC/WAV first.
        if let Some((_, entry)) = self.download_index.get().and_then(|idx| idx.get(&req.track_id)) {
            let path = PathBuf::from(&entry.path);
            if let Ok(meta) = std::fs::metadata(&path) {
                let ext = path.extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
                let content_type = match ext.as_str() {
                    "flac" => Some("audio/flac"),
                    "wav" => Some("audio/wav"),
                    _ => None,
                };
                if let Some(content_type) = content_type {
                    let song = self
                        .catalog
                        .fetch_song(storefront, &req.track_id, language, req.developer_token.as_deref())
                        .await
                        .ok();
                    let duration_ms = song.as_ref().map(|s| s.duration_ms).unwrap_or(0);
                    let bitrate_kbps = (meta.len() * 8).checked_div(duration_ms).unwrap_or(0) as u32;
                    let is_hi_res = entry.sample_rate > 48_000;
                    let stream_id = uuid::Uuid::new_v4().to_string();
                    let info = PreparedStreamInfo {
                        stream_url: format!("/api/v1/stream/{stream_id}"),
                        stream_id,
                        content_type: content_type.into(),
                        track_id: req.track_id.clone(),
                        title: song.as_ref().map(|s| s.name.clone()).or(entry.title.clone()),
                        artist: song.as_ref().map(|s| s.artist_name.clone()).or(entry.artist.clone()),
                        album: song.as_ref().map(|s| s.album_name.clone()).or(entry.album.clone()),
                        artwork_url: song.as_ref().and_then(|s| s.artwork_url.clone()),
                        duration_ms,
                        format: AudioFormatInfo {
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
                        },
                    };
                    let source = StreamSource::LocalFile { path, total_bytes: meta.len(), content_type };
                    self.insert_entry(cache_key_pair, info.clone(), source);
                    info!(track = %req.track_id, content_type, "Prepared local lossless stream");
                    return Ok(info);
                }
            }
        }

        if !self.drm.is_ready() {
            anyhow::bail!("FairPlay DRM is not ready — sign in with Apple ID first");
        }

        // 1. Fetch catalog metadata + HLS master playlist + select ALAC variant
        let song = self.catalog.fetch_song(storefront, &req.track_id, language, req.developer_token.as_deref()).await?;
        let enhanced_hls = song
            .enhanced_hls
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Track {} has no lossless enhancedHls stream", req.track_id))?;

        let master = MasterPlaylist::fetch(self.catalog.http(), &enhanced_hls).await?;
        let mut variant = master.select_alac(hi_res)?;

        // Guard against >4 GiB WAV for ultra-long Hi-Res tracks (e.g. >60 min 24/192).
        let est_wav_bytes = (song.duration_ms.max(1000) + PROGRESSIVE_DURATION_CUSHION_MS)
            .saturating_mul(variant.sample_rate.max(44_100) as u64)
            / 1000
            * 6;
        if est_wav_bytes > MAX_WAV_DATA_BYTES && hi_res {
            if let Ok(fallback) = master.select_alac(false) {
                variant = fallback;
            }
        }

        let cache_key = format!("{}-alac-{}-{}", req.track_id, variant.sample_rate, variant.bit_depth);

        let streams_dir = self.config.cache_dir.join("streams");
        std::fs::create_dir_all(&streams_dir)?;
        let stream_id = uuid::Uuid::new_v4().to_string();
        let wav_path = streams_dir.join(format!("pcm-{stream_id}.wav"));

        let (progressive_stream, wav, was_cached, initial_kbps) = if let Some((cached_stream, file_len)) =
            ProgressiveStream::open_cached(&self.config.cache_dir, &cache_key)
        {
            let kbps =
                (file_len * 8).checked_div(song.duration_ms).map_or_else(|| variant.bitrate_kbps(), |kbps| kbps as u32);
            let wav = ProgressiveWav::new(wav_path, Some(Arc::clone(&cached_stream)));
            (cached_stream, wav, true, kbps)
        } else {
            let media = CbcsMediaPlaylist::fetch(self.catalog.http(), &variant.url).await?;
            let (stream, writer) = ProgressiveStream::create(&self.config.cache_dir, &cache_key)?;
            let wav = ProgressiveWav::new(wav_path, Some(Arc::clone(&stream)));
            let drm = Arc::clone(&self.drm);
            let http = self.catalog.http().clone();
            let track_id = req.track_id.clone();
            let duration_ms = song.duration_ms;
            let cache_dir = self.config.cache_dir.clone();
            let max_cache = settings.max_cache_bytes();
            let wav_for_err = Arc::clone(&wav);
            let decrypt_cancel = Arc::clone(&wav.cancel);

            tokio::task::spawn_blocking(move || {
                let res = decrypt_cbcs_stream(&drm, http, &track_id, &media, duration_ms, writer, move || {
                    decrypt_cancel.load(Ordering::SeqCst)
                });
                match res {
                    Ok(_) => enforce_cache_limit(&cache_dir, max_cache),
                    Err(e) => {
                        warn!(track = %track_id, error = %e, "Stream ALAC decryption failed");
                        wav_for_err.fail(e.to_string());
                    }
                }
            });

            (stream, wav, false, variant.bitrate_kbps())
        };

        let reader = progressive_stream.open_reader()?;
        let wav_for_decode = Arc::clone(&wav);
        let duration_ms = song.duration_ms;
        let track_for_log = req.track_id.clone();

        tokio::task::spawn_blocking(move || {
            if let Err(e) = decode_alac_to_wav(reader, duration_ms, &wav_for_decode) {
                if !wav_for_decode.cancel.load(Ordering::SeqCst) {
                    warn!(track = %track_for_log, error = %e, "ALAC-to-WAV decode failed");
                    wav_for_decode.fail(e.to_string());
                }
            }
        });

        let wait_finish = if was_cached { Some(CACHED_FINISH_WAIT) } else { None };
        let wav_wait = Arc::clone(&wav);
        let (sr, bd, ch) = tokio::task::spawn_blocking(move || wav_wait.wait_ready(wait_finish)).await??;

        let final_sr = if sr > 0 { sr } else { variant.sample_rate };
        let final_bd = if bd > 0 { bd } else { variant.bit_depth };
        let final_ch = if ch > 0 { ch } else { variant.channels };
        let is_hi_res = final_sr > 48_000;
        let tier = if is_hi_res { "Hi-Res Lossless" } else { "Lossless" };

        let info = PreparedStreamInfo {
            stream_url: format!("/api/v1/stream/{stream_id}"),
            stream_id,
            content_type: "audio/wav".into(),
            track_id: req.track_id.clone(),
            title: Some(song.name),
            artist: Some(song.artist_name),
            album: Some(song.album_name),
            artwork_url: song.artwork_url,
            duration_ms: song.duration_ms,
            format: AudioFormatInfo {
                codec: "ALAC".into(),
                tier: tier.into(),
                sample_rate: final_sr,
                bit_depth: final_bd,
                bitrate_kbps: initial_kbps,
                channels: final_ch,
                is_hi_res,
                is_apple_digital_master: song.is_apple_digital_master,
                cached: was_cached,
                local_file: false,
            },
        };

        self.insert_entry(cache_key_pair, info.clone(), StreamSource::ProgressiveWav(wav));
        debug!(
            track = %req.track_id,
            sr = final_sr,
            bd = final_bd,
            cached = was_cached,
            "Prepared ALAC WAV stream for Cider Audio"
        );
        Ok(info)
    }

    fn insert_entry(&self, key: (String, bool), info: PreparedStreamInfo, source: StreamSource) {
        let mut evicted = Vec::new();
        {
            let mut entries = self.entries.lock().unwrap();
            entries.retain(|e| {
                if e.key == key || e.source.is_failed() {
                    evicted.push(e.source.clone());
                    false
                } else {
                    true
                }
            });
            entries.push(PreparedEntry { key, info, source, last_used: Instant::now() });
            while entries.len() > MAX_PREPARED_STREAMS {
                if let Some((idx, _)) = entries.iter().enumerate().min_by_key(|(_, e)| e.last_used) {
                    let removed = entries.remove(idx);
                    evicted.push(removed.source);
                } else {
                    break;
                }
            }
        }
        // Only abort evicted entries that are not still being read; Drop cleans up their file once readers finish.
        for src in evicted {
            if src.is_failed() {
                src.abort();
            }
        }
    }

    /// Test helper: register an arbitrary local file as a stream source.
    #[cfg(test)]
    pub fn insert_test_file(&self, stream_id: &str, path: PathBuf, content_type: &'static str) -> u64 {
        let len = std::fs::metadata(&path).unwrap().len();
        let info = PreparedStreamInfo {
            stream_id: stream_id.into(),
            stream_url: format!("/api/v1/stream/{stream_id}"),
            content_type: content_type.into(),
            track_id: stream_id.into(),
            title: None,
            artist: None,
            album: None,
            artwork_url: None,
            duration_ms: 1000,
            format: AudioFormatInfo {
                codec: "WAV".into(),
                tier: "Lossless".into(),
                sample_rate: 44_100,
                bit_depth: 16,
                bitrate_kbps: 1411,
                channels: 2,
                is_hi_res: false,
                is_apple_digital_master: false,
                cached: true,
                local_file: true,
            },
        };
        self.insert_entry(
            (stream_id.into(), true),
            info,
            StreamSource::LocalFile { path, total_bytes: len, content_type },
        );
        len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_byte_ranges() {
        assert_eq!(parse_byte_range("bytes=0-", 1000), Some((0, 999)));
        assert_eq!(parse_byte_range("bytes=0-43", 1000), Some((0, 43)));
        assert_eq!(parse_byte_range("bytes=500-2000", 1000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_byte_range("bytes=-5000", 1000), Some((0, 999)));
        assert_eq!(parse_byte_range("bytes=1000-", 1000), None);
        assert_eq!(parse_byte_range("bytes=500-400", 1000), None);
        assert_eq!(parse_byte_range("bytes=-0", 1000), None);
        assert_eq!(parse_byte_range("bytes=0-10, 20-30", 1000), None);
        assert_eq!(parse_byte_range("bytes=0-", 0), None);
    }

    #[test]
    fn builds_valid_16bit_and_24bit_wav_headers() {
        let hdr16 = build_wav_header(44_100, 16, 2, 176_400);
        assert_eq!(&hdr16[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(hdr16[4..8].try_into().unwrap()), 36 + 176_400);
        assert_eq!(&hdr16[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes(hdr16[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(hdr16[22..24].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(hdr16[24..28].try_into().unwrap()), 44_100);
        assert_eq!(u32::from_le_bytes(hdr16[28..32].try_into().unwrap()), 44_100 * 4);
        assert_eq!(u16::from_le_bytes(hdr16[32..34].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes(hdr16[34..36].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(hdr16[40..44].try_into().unwrap()), 176_400);

        let hdr24 = build_wav_header(96_000, 24, 2, 576_000);
        assert_eq!(u32::from_le_bytes(hdr24[28..32].try_into().unwrap()), 96_000 * 6);
        assert_eq!(u16::from_le_bytes(hdr24[32..34].try_into().unwrap()), 6);
        assert_eq!(u16::from_le_bytes(hdr24[34..36].try_into().unwrap()), 24);
    }

    #[test]
    fn progressive_wav_streams_and_cleans_up_temp_file() {
        let dir = std::env::temp_dir().join(format!("cl-stream-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.wav");

        let wav = ProgressiveWav::new(path.clone(), None);
        let writer_wav = Arc::clone(&wav);
        let path_w = path.clone();

        let writer = std::thread::spawn(move || {
            let mut file = OpenOptions::new().create(true).write(true).truncate(true).open(&path_w).unwrap();
            let hdr = build_wav_header(44_100, 16, 2, 16);
            file.write_all(&hdr).unwrap();
            file.flush().unwrap();
            {
                let mut st = writer_wav.state.lock().unwrap();
                st.sample_rate = 44_100;
                st.bit_depth = 16;
                st.channels = 2;
                st.declared_total_bytes = 44 + 16;
                st.written_bytes = 44;
                st.header_ready = true;
                writer_wav.cond.notify_all();
            }
            std::thread::sleep(Duration::from_millis(20));
            file.write_all(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
            file.flush().unwrap();
            {
                let mut st = writer_wav.state.lock().unwrap();
                st.written_bytes = 52;
                writer_wav.cond.notify_all();
            }
            std::thread::sleep(Duration::from_millis(20));
            file.write_all(&[9, 10, 11, 12, 13, 14, 15, 16]).unwrap();
            file.flush().unwrap();
            {
                let mut st = writer_wav.state.lock().unwrap();
                st.written_bytes = 60;
                st.finished = true;
                writer_wav.cond.notify_all();
            }
        });

        let (mut reader, total) = wav.open_reader().unwrap();
        assert_eq!(total, 60);
        // Seek past currently written bytes (blocks until second chunk lands).
        let mut tail = [0u8; 8];
        let n = reader.read_at(52, &mut tail).unwrap();
        assert_eq!(n, 8);
        assert_eq!(tail, [9, 10, 11, 12, 13, 14, 15, 16]);

        writer.join().unwrap();
        drop(reader);
        assert!(path.exists());
        drop(wav);
        assert!(!path.exists(), "temp wav should be deleted on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn progressive_wav_propagates_errors_to_waiting_readers() {
        let dir = std::env::temp_dir().join(format!("cl-stream-err-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("err.wav");

        let wav = ProgressiveWav::new(path.clone(), None);
        let writer_wav = Arc::clone(&wav);
        let path_w = path.clone();

        let writer = std::thread::spawn(move || {
            let mut file = OpenOptions::new().create(true).write(true).truncate(true).open(&path_w).unwrap();
            let hdr = build_wav_header(44_100, 16, 2, 100);
            file.write_all(&hdr).unwrap();
            file.flush().unwrap();
            {
                let mut st = writer_wav.state.lock().unwrap();
                st.sample_rate = 44_100;
                st.bit_depth = 16;
                st.channels = 2;
                st.declared_total_bytes = 144;
                st.written_bytes = 44;
                st.header_ready = true;
                writer_wav.cond.notify_all();
            }
            std::thread::sleep(Duration::from_millis(20));
            writer_wav.fail("FairPlay key error".into());
        });

        let (mut reader, total) = wav.open_reader().unwrap();
        assert_eq!(total, 144);
        let mut buf = [0u8; 16];
        let err = reader.read_at(44, &mut buf).unwrap_err();
        assert!(err.to_string().contains("FairPlay key error"), "got {err}");
        assert!(wav.is_failed());

        writer.join().unwrap();
        drop(reader);
        drop(wav);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decodes_fragmented_alac_to_bit_exact_progressive_wav() {
        let Some(ffmpeg) = crate::transcode::find_ffmpeg() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("cl-stream-alac-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        for (sr, bd, pcm_fmt, pcm_codec) in
            [(44_100u32, 16u32, "s16le", "pcm_s16le"), (96_000u32, 24u32, "s24le", "pcm_s24le")]
        {
            let frag_m4a = dir.join(format!("test_{sr}_{bd}.m4a"));
            let ref_pcm = dir.join(format!("ref_{sr}_{bd}.pcm"));

            // Generate a 0.5 s fragmented ALAC fMP4 with ffmpeg.
            let gen = std::process::Command::new(&ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("sine=frequency=440:sample_rate={sr}:duration=0.5"),
                    "-ac",
                    "2",
                    "-c:a",
                    "alac",
                    "-sample_fmt",
                    if bd == 16 { "s16p" } else { "s32p" },
                    "-movflags",
                    "frag_keyframe+empty_moov+default_base_moof",
                ])
                .arg(&frag_m4a)
                .output()
                .unwrap();
            assert!(gen.status.success(), "ffmpeg alac gen failed: {}", String::from_utf8_lossy(&gen.stderr));

            // Decode reference PCM with ffmpeg.
            let dec = std::process::Command::new(&ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
                .arg(&frag_m4a)
                .args(["-f", pcm_fmt, "-c:a", pcm_codec])
                .arg(&ref_pcm)
                .output()
                .unwrap();
            assert!(dec.status.success(), "ffmpeg ref decode failed: {}", String::from_utf8_lossy(&dec.stderr));
            let expected_pcm = std::fs::read(&ref_pcm).unwrap();

            // 1. Decode fully before opening reader: header should be patched to exact PCM size.
            let wav_path = dir.join(format!("out_{sr}_{bd}.wav"));
            let wav = ProgressiveWav::new(wav_path.clone(), None);
            let f = File::open(&frag_m4a).unwrap();
            decode_alac_to_wav(f, 500, &wav).unwrap();

            let (mut reader, total) = wav.open_reader().unwrap();
            assert_eq!(total, 44 + expected_pcm.len() as u64, "exact length for {sr}/{bd}");
            let mut got = vec![0u8; total as usize];
            let mut off = 0u64;
            while (off as usize) < got.len() {
                let n = reader.read_at(off, &mut got[off as usize..]).unwrap();
                assert!(n > 0);
                off += n as u64;
            }
            assert_eq!(&got[0..4], b"RIFF");
            assert_eq!(u32::from_le_bytes(got[24..28].try_into().unwrap()), sr);
            assert_eq!(u16::from_le_bytes(got[34..36].try_into().unwrap()), bd as u16);
            assert_eq!(u32::from_le_bytes(got[40..44].try_into().unwrap()) as usize, expected_pcm.len());
            assert_eq!(&got[44..], &expected_pcm[..], "PCM must be bit-exact for {sr}/{bd}");
            drop(reader);
            drop(wav);
            assert!(!wav_path.exists());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
