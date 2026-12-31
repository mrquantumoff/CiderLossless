// Started at logon on Windows; a console window would sit open for as long as the engine runs.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod alac;
mod apple;
mod cache;
mod clock;
mod config;
mod diagnostics;
mod download;
mod download_index;
mod drm;
mod drm_watchdog;
mod ffmpeg;
mod gapless;
mod libs;
mod loudness;
mod lyric_sync;
mod native_out;
mod output;
mod pcm;
mod playback;
mod playlist_sync;
mod server;
mod settings;
mod stream;
mod transcode;
mod vlc;
#[cfg(windows)]
mod winlog;
#[cfg(windows)]
mod winpick;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use clap::Parser;
use tracing::{info, warn};

use crate::apple::catalog::CatalogClient;
use crate::config::EngineConfig;
use crate::download::DownloadManager;
use crate::drm::DrmManager;
use crate::libs::LibFetcher;
use crate::lyric_sync::LyricSyncManager;
use crate::playback::PlaybackManager;
use crate::playlist_sync::PlaylistSyncManager;
use crate::server::{build_router, AppState};
use crate::settings::{EngineSettings, SettingsStore};
use crate::stream::StreamManager;
use crate::vlc::VlcPlayer;

#[derive(Debug, Parser)]
#[command(name = "cider-lossless-engine", version, about = "FairPlay/ALAC lossless audio engine for Cider")]
struct Cli {
    /// Address to bind the local HTTP/SSE API server
    #[arg(long, default_value = "127.0.0.1", env = "CIDER_LOSSLESS_BIND")]
    bind: String,

    /// Port for the local HTTP/SSE API server
    #[arg(long, default_value_t = 10769, env = "CIDER_LOSSLESS_PORT")]
    port: u16,

    /// Initial storefront (e.g. us, gb, jp); later changed from Cider's settings
    #[arg(long, default_value = "us", env = "CIDER_LOSSLESS_STOREFRONT")]
    storefront: String,

    /// Initial catalog language
    #[arg(long, default_value = "en-US", env = "CIDER_LOSSLESS_LANG")]
    language: String,

    /// Override path to hybris-linker directory (containing q.so)
    #[arg(long, env = "CIDER_LOSSLESS_LINKER_DIR")]
    linker_dir: Option<PathBuf>,

    /// Override path to Android FairPlay lib64 directory
    #[arg(long, env = "CIDER_LOSSLESS_LIB64_DIR")]
    lib64_dir: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    let _ = winlog::redirect_output(&winlog::log_path());
    diagnostics::init_logging();

    let cli = Cli::parse();
    let cfg = EngineConfig::resolve(cli.bind, cli.port, cli.linker_dir, cli.lib64_dir);
    cfg.ensure_dirs()?;
    let settings = Arc::new(SettingsStore::load(
        cfg.settings_path(),
        EngineSettings { storefront: cli.storefront, language: cli.language, ..EngineSettings::default() },
    ));

    info!(
        port = cfg.port,
        drm_dir = %cfg.drm_base_dir.display(),
        lib64_dir = %cfg.lib64_dir.display(),
        linker_dir = %cfg.linker_dir.display(),
        fairplay_libs = cfg.fairplay_libs_present(),
        "Starting Cider Lossless Engine"
    );

    // Before anything else: a second engine must not touch the DRM session or the download list.
    let addr: SocketAddr = format!("{}:{}", cfg.bind_addr, cfg.port).parse()?;
    let listener = bind(addr).await?;

    let drm = DrmManager::new(cfg.drm_base_dir.clone(), cfg.lib64_dir.clone(), cfg.linker_dir.clone());

    let restart_marker = cfg.cache_dir.join("drm-restart");

    // Attempt non-blocking resume of any previously saved FairPlay session
    if drm.libs_present() && drm.has_saved_session() {
        drm.mark_resuming();
        // The user didn't ask for a restart of the engine's own, so it must not leave them signed out.
        let keep_trying = drm_watchdog::restarted_recently(&restart_marker);
        tokio::spawn(resume_session(Arc::clone(&drm), keep_trying));
    } else if !drm.libs_present() {
        warn!(
            lib64_dir = %cfg.lib64_dir.display(),
            "Android FairPlay libraries not found yet — download them from Cider's plugin settings"
        );
    }

    let catalog = Arc::new(CatalogClient::new());
    let vlc = Arc::new(VlcPlayer::new()?);
    let playback =
        PlaybackManager::new(cfg.clone(), Arc::clone(&settings), Arc::clone(&catalog), Arc::clone(&drm), vlc);
    let streams = StreamManager::new(cfg.clone(), Arc::clone(&settings), Arc::clone(&catalog), Arc::clone(&drm));
    let downloads =
        DownloadManager::new(cfg.clone(), Arc::clone(&settings), Arc::clone(&catalog), Arc::clone(&drm), true);
    playback.set_download_index(downloads.index());
    streams.set_download_index(downloads.index());
    let playlist_sync = PlaylistSyncManager::new(
        cfg.config_dir.join("playlist-sync.json"),
        Arc::clone(&settings),
        Arc::clone(&catalog),
        Arc::clone(&drm),
        Arc::clone(&downloads),
        Arc::clone(&playback),
        Arc::clone(&streams),
        true,
    );

    let lyric_sync = LyricSyncManager::new(
        cfg.clone(),
        Arc::clone(&settings),
        Arc::clone(&catalog),
        Arc::clone(&drm),
        Arc::clone(&streams),
        downloads.index(),
    );

    tokio::spawn(drm_watchdog::run(
        restart_marker,
        Arc::clone(&drm),
        Arc::clone(&playback),
        Arc::clone(&streams),
        Arc::clone(&downloads),
        Arc::clone(&lyric_sync),
    ));

    let state = AppState {
        config: cfg.clone(),
        settings,
        libs: LibFetcher::new(cfg.lib64_dir.clone()),
        ffmpeg: crate::ffmpeg::FfmpegFetcher::new(),
        drm,
        catalog,
        playback: Arc::clone(&playback),
        streams: Arc::clone(&streams),
        downloads: Arc::clone(&downloads),
        playlist_sync,
        lyric_sync: Arc::clone(&lyric_sync),
        clients: Arc::new(AtomicUsize::new(0)),
    };

    let app = build_router(state);
    info!("Cider Lossless Engine listening on http://{addr}");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            info!("Shutting down Cider Lossless Engine...");
            downloads.cancel_all();
            lyric_sync.cancel();
            playback.stop();
            streams.clear();
        })
        .await?;

    Ok(())
}

async fn resume_session(drm: Arc<DrmManager>, keep_trying: bool) {
    let mut waits = [10, 30, 60].into_iter().chain(std::iter::repeat(300));
    loop {
        let attempt = Arc::clone(&drm);
        match tokio::task::spawn_blocking(move || attempt.try_resume_session()).await {
            Ok(Err(e)) => {
                warn!(error = %e, "Could not auto-resume saved FairPlay session; sign in from Cider plugin settings")
            }
            _ => return,
        }
        if !keep_trying {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(waits.next().unwrap_or(300))).await;
        if !drm.can_retry_resume() {
            return;
        }
    }
}

/// After a restart of its own, the engine can come up before the old process has let go of the port.
async fn bind(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    for _ in 0..20 {
        match tokio::net::TcpListener::bind(addr).await {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            result => return result,
        }
    }
    tokio::net::TcpListener::bind(addr).await
}
