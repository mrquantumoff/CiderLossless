use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::uri::Authority;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tracing::info;

use crate::apple::catalog::CatalogClient;
use crate::cache;
use crate::config::EngineConfig;
use crate::download::{
    self, AlbumDownloadRequest, DownloadError, DownloadItemStatus, DownloadLookupItem, DownloadLookupRequest,
    DownloadManager, DownloadSummary, DownloadsPage, EnqueueRequest, FolderPickerError, LibraryDownloadRequest,
    PlaylistDownloadRequest,
};
use crate::drm::{DrmManager, DrmStatusSnapshot};
use crate::ffmpeg::FfmpegFetcher;
use crate::libs::{FetchStatus, LibFetcher};
use crate::lyric_sync::{
    find_soloveyko, LyricModels, LyricSyncError, LyricSyncManager, LyricSyncStatus, SyncDraftRequest, SyncSongRequest,
};
use crate::playback::{PlayTrackRequest, PlaybackManager, PlaybackSnapshot};
use crate::playlist_sync::{AddSyncedPlaylistRequest, CleanRequest, PlaylistSyncManager, PlaylistSyncStatus};
use crate::settings::{EngineSettings, SettingsError, SettingsPatch, SettingsStore};
use crate::stream::{parse_byte_range, PrepareStreamRequest, StreamManager};

/// How long playback continues after the last Cider event stream closes. Covers a plugin
/// reload; a Cider quit stops the music.
const CLIENT_GONE_GRACE: Duration = Duration::from_secs(4);

#[derive(Clone)]
pub struct AppState {
    pub config: EngineConfig,
    pub settings: Arc<SettingsStore>,
    pub drm: Arc<DrmManager>,
    pub libs: Arc<LibFetcher>,
    pub ffmpeg: Arc<FfmpegFetcher>,
    pub catalog: Arc<CatalogClient>,
    pub playback: Arc<PlaybackManager>,
    pub streams: Arc<StreamManager>,
    pub downloads: Arc<DownloadManager>,
    pub playlist_sync: Arc<PlaylistSyncManager>,
    pub lyric_sync: Arc<LyricSyncManager>,
    pub clients: Arc<AtomicUsize>,
}

#[derive(Serialize)]
struct HealthResp {
    engine: &'static str,
    version: &'static str,
    drm: DrmStatusSnapshot,
    playback: PlaybackSnapshot,
    libs_fetch: FetchStatus,
    downloads: DownloadSummary,
    playlist_sync: PlaylistSyncStatus,
    settings: SettingsView,
}

#[derive(Serialize)]
struct ErrorResp {
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
}

fn err_json(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(ErrorResp { error: msg.into(), code: None })).into_response()
}

fn err_json_code(status: StatusCode, code: &'static str, msg: impl Into<String>) -> Response {
    (status, Json(ErrorResp { error: msg.into(), code: Some(code) })).into_response()
}

pub fn build_router(state: AppState) -> Router {
    // Lets Cider's UI, which is served from another loopback port, read responses.
    // `reject_foreign_requests` is what keeps other web pages out.
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin: &HeaderValue, _| is_loopback_origin(origin)))
        .allow_methods(Any)
        .allow_headers(Any)
        .expose_headers([header::CONTENT_LENGTH, header::CONTENT_RANGE, header::ACCEPT_RANGES]);

    Router::new()
        .route("/api/v1/health", get(handle_health))
        .route("/api/v1/drm/status", get(handle_drm_status))
        .route("/api/v1/drm/login", post(handle_drm_login))
        .route("/api/v1/drm/challenge", post(handle_drm_challenge))
        .route("/api/v1/drm/logout", post(handle_drm_logout))
        .route("/api/v1/drm/fetch-libs", post(handle_fetch_libs))
        .route("/api/v1/ffmpeg/fetch", post(handle_fetch_ffmpeg))
        .route("/api/v1/settings", get(handle_get_settings).put(handle_put_settings))
        .route("/api/v1/cache", get(handle_cache_usage))
        .route("/api/v1/cache/clear", post(handle_cache_clear))
        .route("/api/v1/track/{id}/info", get(handle_track_info))
        .route("/api/v1/playback/play", post(handle_play))
        .route("/api/v1/playback/next", put(handle_next))
        .route("/api/v1/playback/pause", post(handle_pause))
        .route("/api/v1/playback/resume", post(handle_resume))
        .route("/api/v1/playback/stop", post(handle_stop))
        .route("/api/v1/playback/seek", post(handle_seek))
        .route("/api/v1/playback/volume", post(handle_volume))
        .route("/api/v1/playback/mute", post(handle_mute))
        .route("/api/v1/playback/normalization", put(handle_normalization))
        .route("/api/v1/playback/status", get(handle_playback_status))
        .route("/api/v1/stream/prepare", post(handle_stream_prepare))
        .route("/api/v1/stream/{id}", get(handle_stream_get).head(handle_stream_head))
        .route("/api/v1/downloads", get(handle_downloads_list))
        .route("/api/v1/downloads/acknowledge-tos", post(handle_downloads_ack_tos))
        .route("/api/v1/downloads/enqueue", post(handle_downloads_enqueue))
        .route("/api/v1/downloads/lookup", post(handle_downloads_lookup))
        .route("/api/v1/downloads/album", post(handle_downloads_album))
        .route("/api/v1/downloads/playlist", post(handle_downloads_playlist))
        .route("/api/v1/downloads/library", post(handle_downloads_library))
        .route("/api/v1/downloads/pause", post(handle_downloads_pause))
        .route("/api/v1/downloads/resume", post(handle_downloads_resume))
        .route("/api/v1/downloads/cancel", post(handle_downloads_cancel))
        .route("/api/v1/downloads/clear", post(handle_downloads_clear))
        .route("/api/v1/downloads/retry", post(handle_downloads_retry))
        .route("/api/v1/downloads/item/{id}/cancel", post(handle_downloads_item_cancel))
        .route("/api/v1/downloads/pick-folder", post(handle_downloads_pick_folder))
        .route("/api/v1/downloads/choose-folder", post(handle_downloads_choose_folder))
        .route("/api/v1/downloads/open-folder", post(handle_downloads_open_folder))
        .route("/api/v1/downloads/sync", get(handle_sync_status))
        .route("/api/v1/downloads/sync/playlists", post(handle_sync_add_playlist))
        .route("/api/v1/downloads/sync/playlists/{id}", delete(handle_sync_remove_playlist))
        .route("/api/v1/downloads/sync/now", post(handle_sync_now))
        .route("/api/v1/downloads/sync/library-playlists", get(handle_sync_library_playlists))
        .route("/api/v1/downloads/unused", get(handle_unused_downloads))
        .route("/api/v1/downloads/unused/delete", post(handle_delete_unused_downloads))
        .route("/api/v1/lyrics/sync", post(handle_lyrics_sync))
        .route("/api/v1/lyrics/draft", post(handle_lyrics_draft))
        .route("/api/v1/lyrics/cancel", post(handle_lyrics_cancel))
        .route("/api/v1/lyrics/downloads", get(handle_lyrics_downloads))
        .route("/api/v1/lyrics/downloads/sync", post(handle_lyrics_sync_downloads))
        .route("/api/v1/lyrics/models", get(handle_lyrics_models))
        .route("/api/v1/lyrics/song/{id}", get(handle_lyrics_song))
        .route("/api/v1/diagnostics", get(handle_diagnostics))
        .route("/api/v1/output/devices", get(handle_output_devices))
        .route("/api/v1/events", get(handle_events))
        .layer(cors)
        .layer(axum::middleware::from_fn(reject_foreign_requests))
        .with_state(state)
}

/// Refuses requests that a web page outside Cider makes from the user's browser. CORS alone only
/// hides the response: a "simple" cross-origin POST (sign out, clear the cache) would still run.
/// A `Host` that is a domain name means DNS rebinding, where the page's own origin points here.
/// Clients that send no `Origin`, such as curl and media elements, are let through.
async fn reject_foreign_requests(req: Request, next: Next) -> Response {
    let headers = req.headers();
    let origin_ok = headers.get(header::ORIGIN).is_none_or(is_loopback_origin);
    let host_ok = headers.get(header::HOST).is_none_or(is_direct_host);
    if origin_ok && host_ok {
        next.run(req).await
    } else {
        err_json(StatusCode::FORBIDDEN, "Only Cider may control the engine")
    }
}

/// Whether `Host` names this machine by IP address or as `localhost`.
fn is_direct_host(host: &HeaderValue) -> bool {
    let Ok(host) = host.to_str() else { return false };
    let Ok(authority) = host.parse::<Authority>() else { return false };
    let name = authority.host();
    name.eq_ignore_ascii_case("localhost")
        || name.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>().is_ok()
}

fn is_loopback_origin(origin: &HeaderValue) -> bool {
    let Ok(origin) = origin.to_str() else { return false };
    let Ok(url) = url::Url::parse(origin) else { return false };
    matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

async fn handle_health(State(state): State<AppState>) -> Json<HealthResp> {
    Json(HealthResp {
        engine: "cider-lossless-engine",
        version: env!("CARGO_PKG_VERSION"),
        drm: state.drm.status(),
        playback: state.playback.snapshot(),
        libs_fetch: state.libs.status(),
        downloads: state.downloads.summary(),
        playlist_sync: state.playlist_sync.status(),
        settings: SettingsView::new(state.settings.get(), &state),
    })
}

async fn handle_fetch_libs(State(state): State<AppState>) -> Response {
    if state.libs.start(Arc::clone(&state.drm)) {
        (StatusCode::ACCEPTED, Json(state.libs.status())).into_response()
    } else {
        err_json(StatusCode::CONFLICT, "A FairPlay library download is already running")
    }
}

async fn handle_fetch_ffmpeg(State(state): State<AppState>) -> Response {
    if !crate::ffmpeg::DOWNLOADABLE {
        return err_json(StatusCode::NOT_IMPLEMENTED, "Install FFmpeg with your package manager");
    }
    if state.ffmpeg.start() {
        (StatusCode::ACCEPTED, Json(state.ffmpeg.status())).into_response()
    } else {
        err_json(StatusCode::CONFLICT, "An FFmpeg download is already running")
    }
}

/// Settings plus facts about the machine the UI needs to describe them.
#[derive(Serialize)]
struct SettingsView {
    #[serde(flatten)]
    settings: EngineSettings,
    ffmpeg_available: bool,
    /// The engine can download FFmpeg itself (Windows).
    ffmpeg_downloadable: bool,
    ffmpeg_fetch: FetchStatus,
    /// Soloveyko is installed, so untimed lyrics can be synced.
    soloveyko_available: bool,
}

impl SettingsView {
    fn new(settings: EngineSettings, state: &AppState) -> Self {
        Self {
            settings,
            ffmpeg_available: crate::transcode::find_ffmpeg().is_some(),
            ffmpeg_downloadable: crate::ffmpeg::DOWNLOADABLE,
            ffmpeg_fetch: state.ffmpeg.status(),
            soloveyko_available: find_soloveyko().is_some(),
        }
    }
}

async fn handle_get_settings(State(state): State<AppState>) -> Json<SettingsView> {
    Json(SettingsView::new(state.settings.get(), &state))
}

async fn handle_put_settings(State(state): State<AppState>, Json(patch): Json<SettingsPatch>) -> Response {
    match state.settings.update(patch) {
        Ok(s) => {
            cache::enforce_cache_limit(&state.config.cache_dir, s.max_cache_bytes());
            state.downloads.wake();
            state.playlist_sync.wake();
            state.playback.apply_output_device();
            Json(SettingsView::new(s, &state)).into_response()
        }
        Err(e @ SettingsError::Invalid(_)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Serialize)]
struct CacheUsage {
    tracks: usize,
    bytes: u64,
    max_bytes: u64,
}

fn cache_usage(state: &AppState) -> CacheUsage {
    let (tracks, bytes) = cache::cache_usage(&state.config.cache_dir);
    CacheUsage { tracks, bytes, max_bytes: state.settings.get().max_cache_bytes() }
}

async fn handle_cache_usage(State(state): State<AppState>) -> Json<CacheUsage> {
    Json(cache_usage(&state))
}

async fn handle_cache_clear(State(state): State<AppState>) -> Json<CacheUsage> {
    cache::clear_cache(&state.config.cache_dir);
    Json(cache_usage(&state))
}

async fn handle_drm_status(State(state): State<AppState>) -> Json<DrmStatusSnapshot> {
    Json(state.drm.status())
}

#[derive(Deserialize)]
struct LoginReq {
    username: String,
    password: String,
}

async fn handle_drm_login(State(state): State<AppState>, Json(req): Json<LoginReq>) -> Response {
    if req.username.trim().is_empty() || req.password.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "username and password are required");
    }
    let drm = Arc::clone(&state.drm);
    let user = req.username.trim().to_string();
    let pass = req.password;
    tokio::task::spawn_blocking(move || {
        if let Err(e) = drm.sign_in(&user, &pass) {
            tracing::warn!(error = %e, "Background FairPlay sign-in ended with error");
        }
    });
    (StatusCode::ACCEPTED, Json(state.drm.status())).into_response()
}

#[derive(Deserialize)]
struct ChallengeReq {
    answer: String,
}

async fn handle_drm_challenge(State(state): State<AppState>, Json(req): Json<ChallengeReq>) -> Response {
    if state.drm.submit_challenge(req.answer) {
        Json(state.drm.status()).into_response()
    } else {
        err_json(StatusCode::CONFLICT, "No active auth challenge waiting")
    }
}

async fn handle_drm_logout(State(state): State<AppState>) -> Response {
    state.playback.stop();
    state.streams.clear();
    state.downloads.cancel_all();
    match state.drm.sign_out() {
        Ok(()) => Json(state.drm.status()).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct TrackInfoQuery {
    storefront: Option<String>,
    language: Option<String>,
}

#[derive(Serialize)]
struct TrackInfoResp {
    #[serde(flatten)]
    song: crate::apple::catalog::SongInfo,
    has_lossless: bool,
    has_hi_res: bool,
    has_atmos: bool,
}

async fn handle_track_info(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<TrackInfoQuery>,
) -> Response {
    let settings = state.settings.get();
    let sf = q.storefront.as_deref().unwrap_or(&settings.storefront);
    let lang = q.language.as_deref().unwrap_or(&settings.language);
    match state.catalog.fetch_song(sf, &id, lang, None).await {
        Ok(song) => {
            let has_lossless = song.has_lossless();
            let has_hi_res = song.has_hi_res();
            let has_atmos = song.has_atmos();
            Json(TrackInfoResp { song, has_lossless, has_hi_res, has_atmos }).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn handle_play(State(state): State<AppState>, Json(req): Json<PlayTrackRequest>) -> Response {
    info!(track_id = %req.track_id, "Playback play requested");
    match state.playback.play_track(req).await {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct NextReq {
    /// The track to join to the current one, or null if nothing follows it.
    track: Option<PlayTrackRequest>,
}

/// Replies once the track is ready to be joined.
async fn handle_next(State(state): State<AppState>, Json(req): Json<NextReq>) -> Response {
    match state.playback.set_next(req.track).await {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn handle_pause(State(state): State<AppState>) -> Json<PlaybackSnapshot> {
    state.playback.pause();
    Json(state.playback.snapshot())
}

async fn handle_resume(State(state): State<AppState>) -> Json<PlaybackSnapshot> {
    state.playback.resume();
    Json(state.playback.snapshot())
}

async fn handle_stop(State(state): State<AppState>) -> Json<PlaybackSnapshot> {
    state.playback.stop();
    Json(state.playback.snapshot())
}

#[derive(Deserialize)]
struct SeekReq {
    position_ms: i64,
}

async fn handle_seek(State(state): State<AppState>, Json(req): Json<SeekReq>) -> Json<PlaybackSnapshot> {
    state.playback.seek_ms(req.position_ms);
    Json(state.playback.snapshot())
}

#[derive(Deserialize)]
struct VolumeReq {
    /// Cider's effective (post-curve) volume, 0.0–1.0.
    volume: f64,
}

async fn handle_volume(State(state): State<AppState>, Json(req): Json<VolumeReq>) -> Json<PlaybackSnapshot> {
    state.playback.set_volume(req.volume);
    Json(state.playback.snapshot())
}

#[derive(Deserialize)]
struct MuteReq {
    muted: bool,
}

async fn handle_mute(State(state): State<AppState>, Json(req): Json<MuteReq>) -> Json<PlaybackSnapshot> {
    state.playback.set_mute(req.muted);
    Json(state.playback.snapshot())
}

#[derive(Deserialize)]
struct NormalizationReq {
    enabled: bool,
    target_lufs: Option<f64>,
}

async fn handle_normalization(
    State(state): State<AppState>,
    Json(req): Json<NormalizationReq>,
) -> Json<PlaybackSnapshot> {
    state.playback.set_normalization(req.enabled, req.target_lufs);
    Json(state.playback.snapshot())
}

async fn handle_playback_status(State(state): State<AppState>) -> Json<PlaybackSnapshot> {
    Json(state.playback.snapshot())
}

async fn handle_stream_prepare(State(state): State<AppState>, Json(req): Json<PrepareStreamRequest>) -> Response {
    info!(track_id = %req.track_id, "Lossless HTTP stream prepare requested");
    match state.streams.prepare_track(req).await {
        Ok(info) => Json(info).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn handle_stream_head(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(source) = state.streams.get_source(&id) else {
        return err_json(StatusCode::NOT_FOUND, "Stream not found");
    };
    let content_type = source.content_type();
    let total = match tokio::task::spawn_blocking(move || source.total_bytes_blocking()).await {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, total)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap()
}

async fn handle_stream_get(State(state): State<AppState>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    let Some(source) = state.streams.get_source(&id) else {
        return err_json(StatusCode::NOT_FOUND, "Stream not found");
    };
    let content_type = source.content_type();
    let (reader, total) = match tokio::task::spawn_blocking(move || source.open_reader()).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok());

    let (status, start, end) = if let Some(hdr) = range_hdr {
        match parse_byte_range(hdr, total) {
            Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e),
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                    .header(header::ACCEPT_RANGES, "bytes")
                    .body(Body::empty())
                    .unwrap();
            }
        }
    } else if total == 0 {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, 0)
            .header(header::ACCEPT_RANGES, "bytes")
            .body(Body::empty())
            .unwrap();
    } else {
        (StatusCode::OK, 0, total - 1)
    };

    let content_len = end - start + 1;
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    let guard = state.streams.reader_guard();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let mut reader = reader;
        let mut offset = start;
        let mut remaining = content_len;
        let mut buf = vec![0u8; 65_536];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            match reader.read_at(offset, &mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    offset += n as u64;
                    remaining -= n as u64;
                    if tx.blocking_send(Ok(Bytes::copy_from_slice(&buf[..n]))).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
            }
        }
    });

    let body_stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, content_len)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-store");
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"));
    }
    builder.body(Body::from_stream(body_stream)).unwrap()
}

#[derive(Deserialize)]
struct DownloadsQuery {
    status: Option<DownloadItemStatus>,
    offset: Option<usize>,
    limit: Option<usize>,
}

async fn handle_downloads_list(State(state): State<AppState>, Query(q): Query<DownloadsQuery>) -> Json<DownloadsPage> {
    Json(state.downloads.list(q.status, q.offset.unwrap_or(0), q.limit.unwrap_or(100)))
}

async fn handle_downloads_lookup(
    State(state): State<AppState>,
    Json(req): Json<DownloadLookupRequest>,
) -> Json<Vec<DownloadLookupItem>> {
    Json(state.downloads.lookup(&req.ids))
}

async fn handle_downloads_ack_tos(State(state): State<AppState>) -> Response {
    match state.settings.acknowledge_download_tos() {
        Ok(s) => Json(s).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn download_err_response(err: DownloadError) -> Response {
    match err {
        DownloadError::TosRequired => err_json_code(StatusCode::PRECONDITION_FAILED, "tos_required", err.to_string()),
        DownloadError::DrmNotReady => err_json_code(StatusCode::PRECONDITION_FAILED, "drm_not_ready", err.to_string()),
        DownloadError::NoMusicToken => err_json_code(StatusCode::UNAUTHORIZED, "no_music_token", err.to_string()),
        DownloadError::AuthFailed(msg) => err_json_code(StatusCode::UNAUTHORIZED, "auth_failed", msg),
        DownloadError::AlreadyScanning => err_json_code(StatusCode::CONFLICT, "already_scanning", err.to_string()),
        DownloadError::BadRequest(msg) => err_json_code(StatusCode::BAD_REQUEST, "bad_request", msg),
        DownloadError::Upstream(msg) => err_json_code(StatusCode::BAD_GATEWAY, "upstream_error", msg),
    }
}

async fn handle_downloads_enqueue(State(state): State<AppState>, Json(req): Json<EnqueueRequest>) -> Response {
    match state.downloads.enqueue(req) {
        Ok(summary) => (StatusCode::ACCEPTED, Json(summary)).into_response(),
        Err(err) => download_err_response(err),
    }
}

async fn handle_downloads_album(State(state): State<AppState>, Json(req): Json<AlbumDownloadRequest>) -> Response {
    match state.downloads.start_album_download(req).await {
        Ok(summary) => (StatusCode::ACCEPTED, Json(summary)).into_response(),
        Err(err) => download_err_response(err),
    }
}

async fn handle_downloads_playlist(
    State(state): State<AppState>,
    Json(req): Json<PlaylistDownloadRequest>,
) -> Response {
    match state.downloads.start_playlist_download(req).await {
        Ok(summary) => (StatusCode::ACCEPTED, Json(summary)).into_response(),
        Err(err) => download_err_response(err),
    }
}

async fn handle_downloads_library(
    State(state): State<AppState>,
    req: Option<Json<LibraryDownloadRequest>>,
) -> Response {
    let payload = req.map(|Json(r)| r).unwrap_or_default();
    match state.downloads.start_library_download(payload) {
        Ok(summary) => (StatusCode::ACCEPTED, Json(summary)).into_response(),
        Err(err) => download_err_response(err),
    }
}

async fn handle_downloads_pause(State(state): State<AppState>) -> Json<DownloadSummary> {
    Json(state.downloads.pause())
}

async fn handle_downloads_resume(State(state): State<AppState>) -> Json<DownloadSummary> {
    Json(state.downloads.resume())
}

async fn handle_downloads_cancel(State(state): State<AppState>) -> Json<DownloadSummary> {
    Json(state.downloads.cancel_all())
}

async fn handle_downloads_clear(State(state): State<AppState>) -> Json<DownloadSummary> {
    Json(state.downloads.clear_finished())
}

#[derive(Default, Deserialize)]
struct RetryReq {
    id: Option<String>,
}

async fn handle_downloads_retry(State(state): State<AppState>, req: Option<Json<RetryReq>>) -> Json<DownloadSummary> {
    let id = req.and_then(|Json(r)| r.id);
    Json(state.downloads.retry_failed(id.as_deref()))
}

async fn handle_downloads_item_cancel(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    if state.downloads.cancel_item(&id) {
        Json(state.downloads.summary()).into_response()
    } else {
        err_json(StatusCode::NOT_FOUND, "Download item not found")
    }
}

#[derive(Serialize)]
struct PickFolderResp {
    cancelled: bool,
    path: Option<String>,
    settings: Option<EngineSettings>,
}

/// `unavailable` tells the user what to do when there is no program to pick a folder with.
fn picker_err_response(err: FolderPickerError, unavailable: &str) -> Response {
    match err {
        FolderPickerError::Unavailable => err_json_code(StatusCode::NOT_IMPLEMENTED, "picker_unavailable", unavailable),
        FolderPickerError::Failed(msg) => err_json(StatusCode::INTERNAL_SERVER_ERROR, msg),
    }
}

async fn handle_downloads_pick_folder(State(state): State<AppState>) -> Response {
    let cur_dir = state.settings.get().resolved_download_dir();
    match download::pick_folder(&cur_dir).await {
        Ok(Some(chosen)) => {
            let chosen_str = chosen.to_string_lossy().into_owned();
            match state.settings.update(SettingsPatch { download_dir: Some(chosen_str.clone()), ..Default::default() })
            {
                Ok(updated) => Json(PickFolderResp {
                    cancelled: false,
                    path: Some(updated.download_dir.clone()),
                    settings: Some(updated),
                })
                .into_response(),
                Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
            }
        }
        Ok(None) => Json(PickFolderResp { cancelled: true, path: None, settings: None }).into_response(),
        Err(e) => picker_err_response(
            e,
            "No native folder picker (zenity, kdialog, or yad) found — enter the folder path directly",
        ),
    }
}

#[derive(Default, Deserialize)]
struct ChooseFolderReq {
    /// Where the picker opens, if the folder is still there.
    start: Option<String>,
}

/// Asks for a folder for one download. The one in the settings stays as it is.
async fn handle_downloads_choose_folder(State(state): State<AppState>, req: Option<Json<ChooseFolderReq>>) -> Response {
    let start = req.and_then(|Json(r)| r.start).map(PathBuf::from).filter(|p| p.is_dir());
    let start = start.unwrap_or_else(|| state.settings.get().resolved_download_dir());
    match download::pick_folder(&start).await {
        Ok(chosen) => {
            let path = chosen.map(|p| p.to_string_lossy().into_owned());
            Json(PickFolderResp { cancelled: path.is_none(), path, settings: None }).into_response()
        }
        Err(e) => picker_err_response(e, "Install zenity, kdialog or yad to choose a folder"),
    }
}

#[derive(Serialize)]
struct OkResp {
    ok: bool,
}

async fn handle_downloads_open_folder(State(state): State<AppState>) -> Response {
    let dir = state.settings.get().resolved_download_dir();
    match download::open_folder(&dir) {
        Ok(()) => Json(OkResp { ok: true }).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_sync_status(State(state): State<AppState>) -> Json<PlaylistSyncStatus> {
    Json(state.playlist_sync.status())
}

async fn handle_sync_add_playlist(
    State(state): State<AppState>,
    Json(req): Json<AddSyncedPlaylistRequest>,
) -> Response {
    match state.playlist_sync.add_playlist(req) {
        Ok(status) => (StatusCode::ACCEPTED, Json(status)).into_response(),
        Err(err) => download_err_response(err),
    }
}

async fn handle_sync_remove_playlist(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Json<PlaylistSyncStatus> {
    Json(state.playlist_sync.remove_playlist(&id))
}

async fn handle_sync_now(State(state): State<AppState>) -> Response {
    match state.playlist_sync.trigger_sync() {
        Ok(status) => (StatusCode::ACCEPTED, Json(status)).into_response(),
        Err(err) => download_err_response(err),
    }
}

async fn handle_sync_library_playlists(State(state): State<AppState>) -> Response {
    match state.playlist_sync.list_library_playlists().await {
        Ok(playlists) => Json(playlists).into_response(),
        Err(err) => download_err_response(err),
    }
}

async fn handle_unused_downloads(State(state): State<AppState>) -> Response {
    let sync = Arc::clone(&state.playlist_sync);
    cleaning_response(tokio::spawn(async move { sync.list_unused().await }).await)
}

async fn handle_delete_unused_downloads(State(state): State<AppState>, Json(req): Json<CleanRequest>) -> Response {
    let sync = Arc::clone(&state.playlist_sync);
    cleaning_response(tokio::spawn(async move { sync.clean(&req.ids).await }).await)
}

/// Cleaning runs in a task of its own, so that it ends properly when Cider stops waiting for it.
fn cleaning_response<T: Serialize>(result: Result<Result<T, DownloadError>, tokio::task::JoinError>) -> Response {
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(err)) => download_err_response(err),
        Err(err) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

fn lyric_sync_response<T: Serialize>(result: Result<T, LyricSyncError>) -> Response {
    match result {
        Ok(body) => (StatusCode::ACCEPTED, Json(body)).into_response(),
        Err(e) => {
            let status = match e {
                LyricSyncError::NotInstalled | LyricSyncError::CannotTellSingers(_) => StatusCode::NOT_IMPLEMENTED,
                LyricSyncError::InvalidTrack => StatusCode::BAD_REQUEST,
                LyricSyncError::AlreadySynced | LyricSyncError::AlreadyLabelled => StatusCode::CONFLICT,
                LyricSyncError::NoLyrics => StatusCode::NOT_FOUND,
                LyricSyncError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            err_json(status, e.to_string())
        }
    }
}

async fn handle_lyrics_sync(State(state): State<AppState>, Json(req): Json<SyncSongRequest>) -> Response {
    lyric_sync_response(state.lyric_sync.sync_song(req).await)
}

async fn handle_lyrics_draft(State(state): State<AppState>, Json(req): Json<SyncDraftRequest>) -> Response {
    lyric_sync_response(state.lyric_sync.sync_draft(req).await.map(|ttml| LyricsSongResp { ttml: Some(ttml) }))
}

async fn handle_lyrics_sync_downloads(State(state): State<AppState>) -> Response {
    lyric_sync_response(state.lyric_sync.sync_downloads())
}

async fn handle_lyrics_cancel(State(state): State<AppState>) -> Json<LyricSyncStatus> {
    Json(state.lyric_sync.cancel())
}

#[derive(Serialize)]
struct LyricsDownloadsResp {
    unsynced: usize,
}

async fn handle_lyrics_downloads(State(state): State<AppState>) -> Json<LyricsDownloadsResp> {
    Json(LyricsDownloadsResp { unsynced: state.lyric_sync.count_unsynced_downloads() })
}

async fn handle_lyrics_models() -> Json<LyricModels> {
    Json(LyricModels::installed().await)
}

#[derive(Serialize)]
struct LyricsSongResp {
    /// Null when Soloveyko hasn't synced this song.
    ttml: Option<String>,
}

async fn handle_lyrics_song(State(state): State<AppState>, Path(id): Path<String>) -> Json<LyricsSongResp> {
    Json(LyricsSongResp { ttml: state.lyric_sync.saved_ttml(&id) })
}

#[derive(Serialize)]
struct DiagnosticsResp {
    report: String,
}

async fn handle_diagnostics(State(state): State<AppState>) -> Response {
    match tokio::task::spawn_blocking(move || crate::diagnostics::report(&state)).await {
        Ok(report) => Json(DiagnosticsResp { report }).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_output_devices() -> Response {
    match tokio::task::spawn_blocking(crate::native_out::list_devices).await {
        Ok(devices) => Json(devices).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Serialize)]
struct CombinedEvent {
    lyric_sync: LyricSyncStatus,
    drm: DrmStatusSnapshot,
    playback: PlaybackSnapshot,
    libs_fetch: FetchStatus,
    downloads: DownloadSummary,
    playlist_sync: PlaylistSyncStatus,
}

impl CombinedEvent {
    fn now(state: &AppState) -> Self {
        Self {
            drm: state.drm.status(),
            playback: state.playback.snapshot(),
            libs_fetch: state.libs.status(),
            downloads: state.downloads.summary(),
            playlist_sync: state.playlist_sync.status(),
            lyric_sync: state.lyric_sync.status(),
        }
    }

    fn with_playback(state: &AppState, playback: PlaybackSnapshot) -> Self {
        Self {
            drm: state.drm.status(),
            playback,
            libs_fetch: state.libs.status(),
            downloads: state.downloads.summary(),
            playlist_sync: state.playlist_sync.status(),
            lyric_sync: state.lyric_sync.status(),
        }
    }

    fn with_downloads(state: &AppState, downloads: DownloadSummary) -> Self {
        Self {
            drm: state.drm.status(),
            playback: state.playback.snapshot(),
            libs_fetch: state.libs.status(),
            downloads,
            playlist_sync: state.playlist_sync.status(),
            lyric_sync: state.lyric_sync.status(),
        }
    }

    fn with_playlist_sync(state: &AppState, playlist_sync: PlaylistSyncStatus) -> Self {
        Self {
            drm: state.drm.status(),
            playback: state.playback.snapshot(),
            libs_fetch: state.libs.status(),
            downloads: state.downloads.summary(),
            playlist_sync,
            lyric_sync: state.lyric_sync.status(),
        }
    }
}

/// Counts open event streams. When the last one closes (Cider quit), playback stops after a grace period.
struct ClientGuard {
    state: AppState,
}

impl ClientGuard {
    fn new(state: AppState) -> Self {
        state.clients.fetch_add(1, Ordering::SeqCst);
        Self { state }
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        if self.state.clients.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        let state = self.state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(CLIENT_GONE_GRACE).await;
            if state.clients.load(Ordering::SeqCst) == 0 {
                if state.playback.snapshot().track_id.is_some() {
                    info!("Cider disconnected; stopping playback");
                    state.playback.stop();
                }
                state.streams.clear();
            }
        });
    }
}

async fn handle_events(State(state): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    fn event(payload: &CombinedEvent) -> Event {
        Event::default().event("state").data(serde_json::to_string(payload).unwrap_or_default())
    }

    let guard = ClientGuard::new(state.clone());
    let initial = event(&CombinedEvent::now(&state));
    let initial_stream = stream::once(async move { Ok::<Event, Infallible>(initial) });

    let rx = state.playback.subscribe();
    let bcast_state = state.clone();
    let broadcast_stream = BroadcastStream::new(rx).filter_map(move |item| {
        let playback = item.ok()?;
        Some(Ok::<Event, Infallible>(event(&CombinedEvent::with_playback(&bcast_state, playback))))
    });

    let dl_rx = state.downloads.subscribe();
    let dl_bcast_state = state.clone();
    let dl_broadcast_stream = BroadcastStream::new(dl_rx).filter_map(move |item| {
        let downloads = item.ok()?;
        Some(Ok::<Event, Infallible>(event(&CombinedEvent::with_downloads(&dl_bcast_state, downloads))))
    });

    let sync_rx = state.playlist_sync.subscribe();
    let sync_bcast_state = state.clone();
    let sync_broadcast_stream = BroadcastStream::new(sync_rx).filter_map(move |item| {
        let sync = item.ok()?;
        Some(Ok::<Event, Infallible>(event(&CombinedEvent::with_playlist_sync(&sync_bcast_state, sync))))
    });

    // Periodic tick so Cider sees live position and DRM / download state changes.
    let tick_state = state.clone();
    let tick_stream = tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(Duration::from_millis(500)))
        .map(move |_| Ok::<Event, Infallible>(event(&CombinedEvent::now(&tick_state))));

    let merged = initial_stream
        .chain(futures_util::stream::select(
            futures_util::stream::select(
                futures_util::stream::select(broadcast_stream, dl_broadcast_stream),
                sync_broadcast_stream,
            ),
            tick_stream,
        ))
        .map(move |ev| {
            let _alive = &guard;
            ev
        });

    Sse::new(merged).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vlc::VlcPlayer;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[tokio::test]
    async fn health_endpoint_responds_ok() {
        let tmp = std::env::temp_dir().join(format!("cider-lossless-srv-{}", uuid::Uuid::new_v4()));
        let cfg = EngineConfig {
            bind_addr: "127.0.0.1".into(),
            port: 0,
            config_dir: tmp.clone(),
            cache_dir: tmp.join("cache"),
            drm_base_dir: tmp.join("drm"),
            lib64_dir: tmp.join("drm/rootfs/system/lib64"),
            linker_dir: tmp.join("linker"),
        };
        let settings = Arc::new(SettingsStore::load(tmp.join("settings.json"), EngineSettings::default()));
        let drm = DrmManager::new(cfg.drm_base_dir.clone(), cfg.lib64_dir.clone(), cfg.linker_dir.clone());
        let catalog = Arc::new(CatalogClient::new());
        let vlc = Arc::new(VlcPlayer::new().expect("libvlc available"));
        let playback =
            PlaybackManager::new(cfg.clone(), Arc::clone(&settings), Arc::clone(&catalog), Arc::clone(&drm), vlc);
        let streams = StreamManager::new(cfg.clone(), Arc::clone(&settings), Arc::clone(&catalog), Arc::clone(&drm));
        let downloads =
            DownloadManager::new(cfg.clone(), Arc::clone(&settings), Arc::clone(&catalog), Arc::clone(&drm), false);
        let playlist_sync = PlaylistSyncManager::new(
            tmp.join("playlist-sync.json"),
            Arc::clone(&settings),
            Arc::clone(&catalog),
            Arc::clone(&drm),
            Arc::clone(&downloads),
            Arc::clone(&playback),
            Arc::clone(&streams),
            false,
        );
        let lyric_sync = LyricSyncManager::new(
            cfg.clone(),
            Arc::clone(&settings),
            Arc::clone(&catalog),
            Arc::clone(&drm),
            Arc::clone(&streams),
            downloads.index(),
        );
        let libs = LibFetcher::new(cfg.lib64_dir.clone());

        let app = build_router(AppState {
            config: cfg,
            settings,
            drm: Arc::clone(&drm),
            libs,
            ffmpeg: FfmpegFetcher::new(),
            catalog,
            playback,
            streams: Arc::clone(&streams),
            downloads,
            playlist_sync,
            lyric_sync,
            clients: Arc::new(AtomicUsize::new(0)),
        });

        let resp =
            app.clone().oneshot(Request::builder().uri("/api/v1/health").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Cider's loopback origin is allowed; an arbitrary website is not.
        let cors = |origin: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder().uri("/api/v1/health").header("origin", origin).body(Body::empty()).unwrap(),
                )
                .await
                .unwrap()
                .headers()
                .get("access-control-allow-origin")
                .cloned()
            }
        };
        assert!(cors("http://127.0.0.1:10767").await.is_some());
        assert!(cors("https://evil.example").await.is_none());

        // A page elsewhere can't run commands either, even ones that need no CORS preflight.
        let cached = tmp.join("cache/111.m4a");
        std::fs::create_dir_all(tmp.join("cache")).unwrap();
        std::fs::write(&cached, b"audio").unwrap();
        let clear_cache = |name: &'static str, value: &'static str| {
            let app = app.clone();
            async move {
                let req = Request::builder().method("POST").uri("/api/v1/cache/clear").header(name, value);
                app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap().status()
            }
        };
        for (name, value) in [
            ("origin", "https://evil.example"),
            ("origin", "null"),
            ("origin", "http://127.0.0.1.evil.example"),
            ("host", "rebind.evil.example:10769"),
        ] {
            assert_eq!(clear_cache(name, value).await, StatusCode::FORBIDDEN, "{name}: {value}");
            assert!(cached.exists(), "{name}: {value} must not clear the cache");
        }
        for host in ["127.0.0.1:10769", "localhost:10769", "[::1]:10769"] {
            let req = Request::builder().uri("/api/v1/health").header("host", host);
            let resp = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{host}");
        }
        assert_eq!(clear_cache("origin", "http://127.0.0.1:10767").await, StatusCode::OK);
        assert!(!cached.exists());

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"hi_res":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!SettingsStore::load(tmp.join("settings.json"), EngineSettings::default()).get().hi_res);

        // Invalid FLAC compression level is rejected with 400.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"flac_compression_level":9}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Valid download settings persist cleanly.
        let dl_dir = tmp.join("my-music");
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"download_dir":{:?},"download_format":"flac","flac_compression_level":8,"download_lyrics":true}}"#,
                        dl_dir.to_string_lossy()
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(dl_dir.is_dir());

        // First-download ToS gate returns 412 with code = tos_required when DRM is ready.
        drm.set_ready_for_test(true);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/downloads/enqueue")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"tracks":[{"track_id":"111"}]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024).await.unwrap();
        let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(val["code"], "tos_required");

        let resp = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/v1/downloads/library").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

        // Acknowledge ToS -> subsequent enqueue succeeds (202 Accepted).
        let resp = app
            .clone()
            .oneshot(
                Request::builder().method("POST").uri("/api/v1/downloads/acknowledge-tos").body(Body::empty()).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/downloads/enqueue")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"tracks":[{"track_id":"111","title":"One"},{"track_id":"222","title":"Two"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        let resp = app
            .clone()
            .oneshot(Request::builder().uri("/api/v1/downloads").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024).await.unwrap();
        let page: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["total_items"], 2);
        assert_eq!(page["summary"]["queued"], 2);

        let resp = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/v1/downloads/cancel").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Playlist sync endpoints: add catalog playlist, verify list, then remove.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/downloads/sync/playlists")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"playlist_id":"pl.test123","is_library":false,"name":"Test Mix"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024).await.unwrap();
        let sync_val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(sync_val["playlists"].as_array().unwrap().len(), 1);
        assert_eq!(sync_val["playlists"][0]["id"], "pl.test123");
        assert_eq!(sync_val["playlists"][0]["name"], "Test Mix");

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/downloads/sync/playlists/pl.test123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024).await.unwrap();
        let sync_val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(sync_val["playlists"].as_array().unwrap().is_empty());

        // Lossless HTTP stream endpoint: HEAD, full GET, Range 206, and invalid Range 416.
        let sample_wav = tmp.join("sample.wav");
        let mut wav_bytes = crate::stream::build_wav_header(44_100, 16, 2, 16).to_vec();
        wav_bytes.extend_from_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        std::fs::write(&sample_wav, &wav_bytes).unwrap();
        streams.insert_test_file("test-stream", sample_wav, "audio/wav");

        let resp = app
            .clone()
            .oneshot(Request::builder().method("HEAD").uri("/api/v1/stream/test-stream").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "60");

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/stream/test-stream")
                    .header(header::RANGE, "bytes=44-51")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(header::CONTENT_RANGE).unwrap(), "bytes 44-51/60");
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], &[0, 1, 2, 3, 4, 5, 6, 7]);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/stream/test-stream")
                    .header(header::RANGE, "bytes=999-")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        let resp =
            app.oneshot(Request::builder().uri("/api/v1/stream/missing").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
