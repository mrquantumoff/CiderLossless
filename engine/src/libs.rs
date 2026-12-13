//! Downloads Apple's Android FairPlay libraries on request, so a missing-libraries engine can be
//! fixed from Cider's UI instead of a terminal. Mirrors `scripts/fetch-fairplay-libs.sh`: every
//! file comes from the sources pinned in `fairplay-libs.lock` and must match its SHA-256.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};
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
        let lock_path = bundled(&["fairplay-libs.lock"], "../scripts/fairplay-libs.lock")
            .ok_or_else(|| anyhow::anyhow!("fairplay-libs.lock was not found next to the engine"))?;
        let lock = Lock::parse(&std::fs::read_to_string(&lock_path)?)?;
        info!(lock = %lock_path.display(), dest = %self.lib64_dir.display(), "Fetching FairPlay libraries");
        tokio::fs::create_dir_all(&self.lib64_dir).await?;

        let client = reqwest::Client::builder()
            .https_only(true)
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(600))
            .build()?;
        let mut missing = Vec::new();
        for (want, name) in &lock.entries {
            let target = self.lib64_dir.join(name);
            if sha256_file(&target).as_deref() == Some(want.as_str()) {
                continue;
            }
            if !fetch_verified(&client, &lock.sources, name, want, &target).await {
                missing.push(name.clone());
            }
        }

        let stubs = bundled(&["android-stubs"], "../drm/stubs/out");
        for stub in ["libandroid.so", "libOpenSLES.so", "libdl.so"] {
            let src = stubs.as_ref().map(|d| d.join(stub)).filter(|p| p.is_file());
            match src {
                Some(src) => {
                    std::fs::copy(&src, self.lib64_dir.join(stub))?;
                }
                None if self.lib64_dir.join(stub).is_file() => {}
                None => missing.push(stub.to_string()),
            }
        }

        if missing.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("missing: {}; lossless playback stays off until this succeeds", missing.join(" "))
        }
    }
}

const MAX_BYTES: usize = 64 * 1024 * 1024;

struct Lock {
    sources: Vec<String>,
    /// (sha256, file name)
    entries: Vec<(String, String)>,
}

impl Lock {
    fn parse(text: &str) -> anyhow::Result<Self> {
        let mut sources = Vec::new();
        let mut entries = Vec::new();
        for line in text.lines().map(str::trim) {
            if let Some(src) = line.strip_prefix("source") {
                sources.push(src.trim().trim_end_matches('/').to_string());
                continue;
            }
            let mut parts = line.split_whitespace();
            if let (Some(hash), Some(name), None) = (parts.next(), parts.next(), parts.next()) {
                let hash_ok = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
                let name_ok = name.ends_with(".so")
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
                if hash_ok && name_ok {
                    entries.push((hash.to_string(), name.to_string()));
                }
            }
        }
        anyhow::ensure!(!sources.is_empty(), "no sources in fairplay-libs.lock");
        anyhow::ensure!(!entries.is_empty(), "no library entries in fairplay-libs.lock");
        Ok(Self { sources, entries })
    }
}

async fn fetch_verified(client: &reqwest::Client, sources: &[String], name: &str, want: &str, target: &Path) -> bool {
    for src in sources {
        match download(client, &format!("{src}/{name}")).await {
            Ok(bytes) if hex::encode(Sha256::digest(&bytes)) == want => {
                let part = target.with_file_name(format!(".{name}.part"));
                if std::fs::write(&part, &bytes).and_then(|_| std::fs::rename(&part, target)).is_ok() {
                    info!(name, "FairPlay library downloaded");
                    return true;
                }
                let _ = std::fs::remove_file(&part);
            }
            Ok(_) => warn!(name, src, "FairPlay library did not match its checksum"),
            Err(e) => warn!(name, src, error = %e, "FairPlay library download failed"),
        }
    }
    false
}

async fn download(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    let mut resp = client.get(url).send().await?.error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        body.extend_from_slice(&chunk);
        anyhow::ensure!(body.len() <= MAX_BYTES, "larger than {MAX_BYTES} bytes");
    }
    Ok(body)
}

fn sha256_file(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| hex::encode(Sha256::digest(&b)))
}

/// Installed bundles keep support files beside the binary; source checkouts keep them in the repo.
fn bundled(next_to_exe: &[&str], in_repo: &str) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    next_to_exe
        .iter()
        .map(|rel| exe_dir.join(rel))
        .chain(std::iter::once(Path::new(env!("CARGO_MANIFEST_DIR")).join(in_repo)))
        .find(|p| p.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sources_and_entries_and_skips_the_rest() {
        let hash = "a".repeat(64);
        let text = format!(
            "# comment\nsource https://example.com/lib64/\n{hash}  libc.so\n{hash}  ../evil.so\nBAD  libx.so\n"
        );
        let lock = Lock::parse(&text).unwrap();
        assert_eq!(lock.sources, vec!["https://example.com/lib64"]);
        assert_eq!(lock.entries, vec![(hash, "libc.so".to_string())]);
    }

    #[test]
    fn parses_the_shipped_lock() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/fairplay-libs.lock")).unwrap();
        let lock = Lock::parse(&text).unwrap();
        assert!(lock.entries.iter().any(|(_, n)| n == "libandroidappmusic.so"));
    }
}
