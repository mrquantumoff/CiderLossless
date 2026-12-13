mod alac;
mod apple;
mod cache;
mod config;
mod drm;
mod playback;
mod server;
mod vlc;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::apple::catalog::CatalogClient;
use crate::config::EngineConfig;
use crate::drm::DrmManager;
use crate::playback::PlaybackManager;
use crate::server::{build_router, AppState};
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

    /// Default Apple Music storefront (e.g. us, gb, jp)
    #[arg(long, default_value = "us", env = "CIDER_LOSSLESS_STOREFRONT")]
    storefront: String,

    /// Default Apple Music catalog language
    #[arg(long, default_value = "en-US", env = "CIDER_LOSSLESS_LANG")]
    language: String,

    /// Enable Hi-Res Lossless (up to 24-bit / 192 kHz) by default
    #[arg(long, default_value_t = true, env = "CIDER_LOSSLESS_HIRES")]
    hi_res: bool,

    /// Override path to hybris-linker directory (containing q.so)
    #[arg(long, env = "CIDER_LOSSLESS_LINKER_DIR")]
    linker_dir: Option<PathBuf>,

    /// Override path to Android FairPlay lib64 directory
    #[arg(long, env = "CIDER_LOSSLESS_LIB64_DIR")]
    lib64_dir: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,cider_lossless_engine=debug")),
        )
        .init();

    let cli = Cli::parse();
    let cfg = EngineConfig::resolve(
        cli.bind,
        cli.port,
        cli.storefront,
        cli.language,
        cli.hi_res,
        cli.linker_dir,
        cli.lib64_dir,
    );
    cfg.ensure_dirs()?;

    info!(
        port = cfg.port,
        drm_dir = %cfg.drm_base_dir.display(),
        lib64_dir = %cfg.lib64_dir.display(),
        linker_dir = %cfg.linker_dir.display(),
        fairplay_libs = cfg.fairplay_libs_present(),
        "Starting Cider Lossless Engine"
    );

    let drm = DrmManager::new(
        cfg.drm_base_dir.clone(),
        cfg.lib64_dir.clone(),
        cfg.linker_dir.clone(),
    );

    // Attempt non-blocking resume of any previously saved FairPlay session
    if drm.libs_present() && drm.has_saved_session() {
        let drm_resume = Arc::clone(&drm);
        tokio::task::spawn_blocking(move || {
            if let Err(e) = drm_resume.try_resume_session() {
                warn!(error = %e, "Could not auto-resume saved FairPlay session; sign in from Cider plugin settings");
            }
        });
    } else if !drm.libs_present() {
        warn!(
            lib64_dir = %cfg.lib64_dir.display(),
            "Android FairPlay libraries not found yet — run scripts/fetch-fairplay-libs.sh"
        );
    }

    let catalog = Arc::new(CatalogClient::new());
    let vlc = Arc::new(VlcPlayer::new()?);
    let playback = PlaybackManager::new(cfg.clone(), Arc::clone(&catalog), Arc::clone(&drm), vlc);

    let state = AppState {
        config: cfg.clone(),
        drm,
        catalog,
        playback: Arc::clone(&playback),
    };

    let app = build_router(state);
    let addr: SocketAddr = format!("{}:{}", cfg.bind_addr, cfg.port).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("Cider Lossless Engine listening on http://{addr}");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            info!("Shutting down Cider Lossless Engine...");
            playback.stop();
        })
        .await?;

    Ok(())
}
