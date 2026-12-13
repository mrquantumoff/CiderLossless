//! Runs the bundled `fetch-fairplay-libs.sh` on request so a missing-libraries engine can be
//! fixed from Cider's UI instead of a terminal.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::process::Command;
use tracing::{info, warn};

use crate::drm::DrmManager;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FetchState {
    Idle,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchStatus {
    pub state: FetchState,
    pub message: Option<String>,
}

pub struct LibFetcher {
    lib64_dir: PathBuf,
    status: Mutex<FetchStatus>,
}

impl LibFetcher {
    pub fn new(lib64_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            lib64_dir,
            status: Mutex::new(FetchStatus { state: FetchState::Idle, message: None }),
        })
    }

    pub fn status(&self) -> FetchStatus {
        self.status.lock().unwrap().clone()
    }

    /// Starts the download in the background. Returns false if one is already running.
    pub fn start(self: &Arc<Self>, drm: Arc<DrmManager>) -> bool {
        {
            let mut st = self.status.lock().unwrap();
            if st.state == FetchState::Running {
                return false;
            }
            *st = FetchStatus { state: FetchState::Running, message: Some("Downloading FairPlay libraries…".into()) };
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let result = this.run().await;
            let status = match result {
                Ok(()) => {
                    drm.refresh_libs();
                    FetchStatus { state: FetchState::Done, message: None }
                }
                Err(e) => {
                    warn!(error = %e, "FairPlay library download failed");
                    FetchStatus { state: FetchState::Failed, message: Some(e.to_string()) }
                }
            };
            *this.status.lock().unwrap() = status;
        });
        true
    }

    async fn run(&self) -> anyhow::Result<()> {
        let script = find_script().ok_or_else(|| anyhow::anyhow!("fetch-fairplay-libs.sh was not found next to the engine"))?;
        info!(script = %script.display(), dest = %self.lib64_dir.display(), "Fetching FairPlay libraries");
        let out = Command::new("bash")
            .arg(&script)
            .arg("--dest")
            .arg(&self.lib64_dir)
            .arg("--quiet")
            .output()
            .await?;
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("download failed");
        anyhow::bail!("{last}")
    }
}

/// Installed bundles keep the script beside the binary; source checkouts keep it in scripts/.
fn find_script() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [dir.join("fetch-fairplay-libs.sh"), dir.join("../../../scripts/fetch-fairplay-libs.sh")]
        .into_iter()
        .chain(std::iter::once(Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/fetch-fairplay-libs.sh")))
        .find(|p| p.is_file())
}
