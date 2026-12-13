use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;
use tower_http::cors::{Any, CorsLayer};
use tracing::info;

use crate::apple::catalog::CatalogClient;
use crate::config::EngineConfig;
use crate::drm::{DrmManager, DrmStatusSnapshot};
use crate::playback::{PlayTrackRequest, PlaybackManager, PlaybackSnapshot};

#[derive(Clone)]
pub struct AppState {
    pub config: EngineConfig,
    pub drm: Arc<DrmManager>,
    pub catalog: Arc<CatalogClient>,
    pub playback: Arc<PlaybackManager>,
}

#[derive(Serialize)]
struct HealthResp {
    engine: &'static str,
    version: &'static str,
    drm: DrmStatusSnapshot,
    playback: PlaybackSnapshot,
}

#[derive(Serialize)]
struct ErrorResp {
    error: String,
}

fn err_json(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(ErrorResp { error: msg.into() })).into_response()
}

pub fn build_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .route("/api/v1/health", get(handle_health))
        .route("/api/v1/drm/status", get(handle_drm_status))
        .route("/api/v1/drm/login", post(handle_drm_login))
        .route("/api/v1/drm/challenge", post(handle_drm_challenge))
        .route("/api/v1/drm/logout", post(handle_drm_logout))
        .route("/api/v1/track/{id}/info", get(handle_track_info))
        .route("/api/v1/playback/play", post(handle_play))
        .route("/api/v1/playback/pause", post(handle_pause))
        .route("/api/v1/playback/resume", post(handle_resume))
        .route("/api/v1/playback/stop", post(handle_stop))
        .route("/api/v1/playback/seek", post(handle_seek))
        .route("/api/v1/playback/volume", post(handle_volume))
        .route("/api/v1/playback/mute", post(handle_mute))
        .route("/api/v1/playback/status", get(handle_playback_status))
        .route("/api/v1/events", get(handle_events))
        .layer(cors)
        .with_state(state)
}

async fn handle_health(State(state): State<AppState>) -> Json<HealthResp> {
    Json(HealthResp {
        engine: "cider-lossless-engine",
        version: env!("CARGO_PKG_VERSION"),
        drm: state.drm.status(),
        playback: state.playback.snapshot(),
    })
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
    let sf = q.storefront.as_deref().unwrap_or(&state.config.storefront);
    let lang = q.language.as_deref().unwrap_or(&state.config.language);
    match state.catalog.fetch_song(sf, &id, lang, None).await {
        Ok(song) => {
            let has_lossless = song.has_lossless();
            let has_hi_res = song.has_hi_res();
            let has_atmos = song.has_atmos();
            Json(TrackInfoResp {
                song,
                has_lossless,
                has_hi_res,
                has_atmos,
            })
            .into_response()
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
    volume: i32,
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

async fn handle_playback_status(State(state): State<AppState>) -> Json<PlaybackSnapshot> {
    Json(state.playback.snapshot())
}

#[derive(Serialize)]
struct CombinedEvent {
    drm: DrmStatusSnapshot,
    playback: PlaybackSnapshot,
}

async fn handle_events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let initial = CombinedEvent {
        drm: state.drm.status(),
        playback: state.playback.snapshot(),
    };
    let initial_stream = stream::once(async move {
        let json = serde_json::to_string(&initial).unwrap_or_default();
        Ok::<Event, Infallible>(Event::default().event("state").data(json))
    });

    let rx = state.playback.subscribe();
    let drm_clone = Arc::clone(&state.drm);
    let broadcast_stream = BroadcastStream::new(rx).filter_map(move |item| {
        let playback = item.ok()?;
        let payload = CombinedEvent {
            drm: drm_clone.status(),
            playback,
        };
        let json = serde_json::to_string(&payload).ok()?;
        Some(Ok::<Event, Infallible>(Event::default().event("state").data(json)))
    });

    // Periodic 1s tick so Cider UI sees live position + DRM auth challenge changes
    let tick_state = state.clone();
    let tick_stream = tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(Duration::from_secs(1)))
        .map(move |_| {
            let payload = CombinedEvent {
                drm: tick_state.drm.status(),
                playback: tick_state.playback.snapshot(),
            };
            let json = serde_json::to_string(&payload).unwrap_or_default();
            Ok::<Event, Infallible>(Event::default().event("state").data(json))
        });

    let merged = initial_stream.chain(futures_util::stream::select(broadcast_stream, tick_stream));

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
            storefront: "us".into(),
            language: "en-US".into(),
            hi_res: true,
            max_cache_bytes: 64 * 1024 * 1024,
        };
        let drm = DrmManager::new(cfg.drm_base_dir.clone(), cfg.lib64_dir.clone(), cfg.linker_dir.clone());
        let catalog = Arc::new(CatalogClient::new());
        let vlc = Arc::new(VlcPlayer::new().expect("libvlc available"));
        let playback = PlaybackManager::new(cfg.clone(), Arc::clone(&catalog), Arc::clone(&drm), vlc);

        let app = build_router(AppState {
            config: cfg,
            drm,
            catalog,
            playback,
        });

        let resp = app
            .oneshot(Request::builder().uri("/api/v1/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
