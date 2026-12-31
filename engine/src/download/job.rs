//! Downloads one song: fetch, decrypt, encode, tag and save.

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use super::model::{DownloadItemStatus, LyricsStatus};
use super::paths::{build_output_paths, write_atomic, OutputPaths, TempFileGuard};
use super::{valid_storefront, DownloadJob, DownloadManager};
use crate::alac::mp4::{decrypt_and_patch_fragment, read_and_transform_init, read_next_fragment};
use crate::apple::catalog::SongInfo;
use crate::apple::hls::{CbcsMediaPlaylist, HlsError, MasterPlaylist};
use crate::apple::library::resolve_library_song;
use crate::apple::lyrics::fetch_track_lyrics;
use crate::drm::{DrmError, DrmManager, FairPlayKeySession};
use crate::lyric_sync::prefer_synced;
use crate::settings::DownloadFormat;
use crate::transcode::{transcode_m4a_to_output, FlacOptions, TrackMetadata};

pub(super) const MAX_DECRYPT_ATTEMPTS: usize = 3;

impl DownloadManager {
    pub(super) async fn process_job(&self, job_id: &str, job: DownloadJob, cancel: &Arc<AtomicBool>) {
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
        // A copy somewhere else doesn't put the song in a folder chosen for this download.
        let skip_indexed = !job.overwrite && job.snap.folder.is_none();

        if cancel.load(Ordering::SeqCst) {
            self.mark_cancelled(job_id);
            return;
        }
        if skip_indexed && self.skip_if_indexed(job_id, &[&job.snap.source_id, &track_id], None) {
            return;
        }
        self.wait_for_drm(job_id, cancel).await;
        if cancel.load(Ordering::SeqCst) {
            self.mark_cancelled(job_id);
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
            match resolve_library_song(&self.catalog, &track_id, &mut_tok, job.developer_token.as_deref(), &language)
                .await
            {
                Ok(Some(resolved)) => {
                    track_id = resolved.track_id;
                    if skip_indexed && self.skip_if_indexed(job_id, &[&track_id], Some(&job.snap.source_id)) {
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
        let song =
            match self.catalog.fetch_song(&storefront, &track_id, &language, job.developer_token.as_deref()).await {
                Ok(s) => s,
                Err(e) => {
                    self.mark_failed(job_id, &format!("Catalog lookup failed: {e}"));
                    return;
                }
            };

        // Apple retired the requested ID (re-released album); continue under the current one.
        let retired_id = (song.id != track_id).then(|| std::mem::replace(&mut track_id, song.id.clone()));
        if let Some(old) = retired_id.as_deref() {
            if skip_indexed && self.skip_if_indexed(job_id, &[&track_id], Some(old)) {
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

        let format = settings.download_format;
        let download_dir = job.snap.folder.clone().unwrap_or_else(|| settings.resolved_download_dir());
        let out_paths = build_output_paths(&download_dir, &song, format, job_id);
        let music_token = self.drm.music_user_token();

        // The song may be saved in another folder already.
        if !job.overwrite && !out_paths.audio_path.exists() {
            let ids = [Some(track_id.as_str()), Some(job.snap.source_id.as_str()), retired_id.as_deref()];
            let saved = ids.into_iter().flatten().find_map(|id| self.index.get(id));
            if let Some((_, entry)) = saved.filter(|(_, e)| e.format.eq_ignore_ascii_case(format.extension())) {
                if let Err(e) = copy_song(Path::new(&entry.path), &out_paths, settings.download_lyrics).await {
                    self.mark_failed(job_id, &format!("Cannot copy {} to {}: {e}", entry.path, download_dir.display()));
                    return;
                }
                let lyrics_status = if !settings.download_lyrics {
                    LyricsStatus::Disabled
                } else if out_paths.has_lyrics() {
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
                info!(track = %track_id, from = %entry.path, to = %out_paths.audio_path.display(), "Copied downloaded track");
                self.record_in_index(
                    &job,
                    &track_id,
                    &song,
                    &out_paths.audio_path,
                    format,
                    entry.sample_rate,
                    entry.bit_depth,
                    true,
                );
                if let Some(old) = retired_id.as_deref() {
                    self.alias_in_index(&track_id, old);
                }
                self.update_job(job_id, |snap| {
                    snap.status = DownloadItemStatus::Completed;
                    snap.stage = Some("Done".into());
                    snap.progress_pct = 100;
                    snap.format = Some(entry.format);
                    snap.sample_rate = (entry.sample_rate > 0).then_some(entry.sample_rate);
                    snap.bit_depth = (entry.bit_depth > 0).then_some(entry.bit_depth);
                    snap.output_path = Some(out_paths.audio_path.to_string_lossy().into_owned());
                    snap.lyrics_status = lyrics_status;
                });
                return;
            }
        }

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

        // 3. Skip existing file if already downloaded (and backfill missing lyrics sidecar)
        if !job.overwrite && std::fs::metadata(&out_paths.audio_path).map(|m| m.len() > 0).unwrap_or(false) {
            let lyrics_status = if !settings.download_lyrics {
                LyricsStatus::Disabled
            } else if out_paths.has_lyrics() {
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
            self.record_in_index(
                &job,
                &track_id,
                &song,
                &out_paths.audio_path,
                format,
                variant.sample_rate,
                variant.bit_depth,
                false,
            );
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
            self.mark_failed(job_id, &format!("Cannot create folder {}: {e}", out_paths.album_dir.display()));
            return;
        }

        // 4. Obtain decrypted .m4a (playback cache or fresh CBCS download + decrypt)
        let cache_key = format!("{}-alac-{}-{}", track_id, variant.sample_rate, variant.bit_depth);
        let cached_m4a = self.config.cache_dir.join(format!("{cache_key}.m4a"));
        let has_cached_m4a = std::fs::metadata(&cached_m4a).map(|m| m.len() >= 1024).unwrap_or(false);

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
                .download_and_decrypt_to_file(job_id, &track_id, &variant.url, song.duration_ms, &tmp_m4a_path, cancel)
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
                Ok(Some(l)) => (Some(prefer_synced(&self.config, &track_id, l)), LyricsStatus::Downloaded),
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

        // Cleaning may have removed the folder with its last song during the download.
        let _ = std::fs::create_dir_all(&out_paths.album_dir);
        let mut transcode_res = self
            .run_transcode(
                &active_m4a_path,
                &out_paths.audio_part_path,
                format,
                FlacOptions { level: settings.flac_compression_level, use_ffmpeg: settings.use_ffmpeg_for_flac },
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
            true,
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
    pub(super) async fn fetch_and_save_sidecar_lyrics(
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
        match fetch_track_lyrics(&self.catalog, storefront, track_id, language, Some(mut_tok), dev_token).await {
            Ok(Some(l)) => {
                let l = prefer_synced(&self.config, track_id, l);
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

    pub(super) async fn run_transcode(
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

    pub(super) async fn download_and_decrypt_to_file(
        &self,
        job_id: &str,
        track_id: &str,
        variant_url: &str,
        duration_ms: u64,
        tmp_m4a_path: &Path,
        cancel: &Arc<AtomicBool>,
    ) -> Result<TempFileGuard, String> {
        let mut attempt = 0;
        let mut repairs = 0;
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err("Cancelled".into());
            }

            let media = match CbcsMediaPlaylist::fetch(&self.stream_http, variant_url).await {
                Ok(m) => m,
                Err(e) => {
                    let last_err = format!("Media playlist error: {e}");
                    if attempt + 1 < MAX_DECRYPT_ATTEMPTS {
                        attempt += 1;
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
                decrypt_cbcs_to_file(&drm, &track_id_owned, &media, duration_ms, rx, &out_path, &cancel_dec)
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
                    // The session broke, not the song. The engine repairs it or restarts, which queues this job again.
                    let drm_err = drm_error(&e);
                    if drm_err.is_some() && self.drm.is_recovering() && repairs < MAX_DECRYPT_ATTEMPTS {
                        repairs += 1;
                        self.wait_for_drm(job_id, cancel).await;
                        continue;
                    }
                    let msg_lower = e.to_string().to_ascii_lowercase();
                    let retryable = matches!(drm_err, Some(DrmError::StaleContext))
                        || ["http", "eof", "end of file", "timed out", "timeout", "connection", "reset", "broken pipe"]
                            .iter()
                            .any(|needle| msg_lower.contains(needle));
                    let last_err = e.to_string();
                    if retryable && attempt + 1 < MAX_DECRYPT_ATTEMPTS {
                        warn!(track = %track_id, attempt = attempt + 1, error = %last_err, "Retrying ALAC download/decrypt");
                        attempt += 1;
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
    }
}

/// The DRM error behind a failed decrypt. In the middle of a song the MP4 reader wraps it.
pub(super) fn drm_error(e: &anyhow::Error) -> Option<&DrmError> {
    e.chain().find_map(|cause| cause.downcast_ref())
}

impl DownloadManager {
    /// Holds a job while the DRM session starts or is being repaired.
    async fn wait_for_drm(&self, job_id: &str, cancel: &AtomicBool) {
        let starting = || self.drm.is_signing_in() || self.drm.is_recovering();
        if !starting() {
            return;
        }
        self.update_job(job_id, |snap| snap.stage = Some("Waiting for Apple's DRM session…".into()));
        while starting() && !cancel.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// Copies a saved song, and its lyrics files if `with_lyrics`, to where a download would put them.
pub(super) async fn copy_song(from: &Path, to: &OutputPaths, with_lyrics: bool) -> std::io::Result<()> {
    let mut files = vec![(from.to_path_buf(), to.audio_part_path.clone(), to.audio_path.clone())];
    if with_lyrics {
        for ext in ["lrc", "txt"] {
            let lyrics = from.with_extension(ext);
            if lyrics.is_file() {
                files.push((lyrics, to.lyrics_part_path(ext), to.lyrics_path(ext)));
            }
        }
    }
    let dir = to.album_dir.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)?;
        for (from, part, to) in files {
            let guard = TempFileGuard::new(part.clone());
            std::fs::copy(from, &part)?;
            // Windows copies the time as well, but automatic cleaning goes by when the song was saved.
            std::fs::File::options().write(true).open(&part)?.set_modified(std::time::SystemTime::now())?;
            std::fs::rename(&part, to)?;
            guard.disarm();
        }
        Ok(())
    })
    .await
    .map_err(std::io::Error::other)?
}

pub(super) struct ChannelReader {
    rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, String>>,
    buf: bytes::Bytes,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, String>>) -> Self {
        Self { rx, buf: bytes::Bytes::new(), pos: 0 }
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

pub(super) fn decrypt_cbcs_to_file(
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
