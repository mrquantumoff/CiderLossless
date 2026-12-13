//! Downloads FFmpeg on request, for Windows, where there is no package manager to install it from.
//! The build is pinned by URL and SHA-256; only `ffmpeg.exe` is kept, in the engine's config dir.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::libs::{FetchState, FetchStatus};

const URL: &str = "https://github.com/GyanD/codexffmpeg/releases/download/9.1/ffmpeg-9.1-essentials_build.zip";
const SHA256: &str = "b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd";
const MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Whether this platform gets FFmpeg from the engine rather than from the system.
pub const DOWNLOADABLE: bool = cfg!(windows);

/// Where a downloaded FFmpeg lives.
pub fn managed_path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("cider-lossless").join("ffmpeg").join("ffmpeg.exe"))
}

pub struct FfmpegFetcher {
    status: Mutex<FetchStatus>,
}

impl FfmpegFetcher {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { status: Mutex::new(FetchStatus { state: FetchState::Idle, message: None }) })
    }

    pub fn status(&self) -> FetchStatus {
        self.status.lock().unwrap().clone()
    }

    /// Starts the download in the background. Returns false if one is already running.
    pub fn start(self: &Arc<Self>) -> bool {
        {
            let mut st = self.status.lock().unwrap();
            if st.state == FetchState::Running {
                return false;
            }
            *st = FetchStatus { state: FetchState::Running, message: Some("Downloading FFmpeg…".into()) };
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let status = match run().await {
                Ok(path) => {
                    info!(path = %path.display(), "FFmpeg installed");
                    FetchStatus { state: FetchState::Done, message: None }
                }
                Err(e) => {
                    warn!(error = %e, "FFmpeg download failed");
                    FetchStatus { state: FetchState::Failed, message: Some(e.to_string()) }
                }
            };
            *this.status.lock().unwrap() = status;
        });
        true
    }
}

async fn run() -> anyhow::Result<PathBuf> {
    anyhow::ensure!(DOWNLOADABLE, "install FFmpeg with your package manager");
    let target = managed_path().ok_or_else(|| anyhow::anyhow!("no config directory"))?;
    let dir = target.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let archive = dir.join("ffmpeg.zip.part");
    let result = download_verified(&archive).await.and_then(|()| extract_ffmpeg(&archive, &target));
    let _ = std::fs::remove_file(&archive);
    result.map(|()| target)
}

async fn download_verified(path: &Path) -> anyhow::Result<()> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(1800))
        .build()?;
    let mut resp = client.get(URL).send().await?.error_for_status()?;
    let mut file = std::fs::File::create(path)?;
    let mut hasher = Sha256::new();
    let mut len = 0u64;
    while let Some(chunk) = resp.chunk().await? {
        len += chunk.len() as u64;
        anyhow::ensure!(len <= MAX_BYTES, "FFmpeg download is larger than expected");
        hasher.update(&chunk);
        file.write_all(&chunk)?;
    }
    file.sync_all()?;
    anyhow::ensure!(hex::encode(hasher.finalize()) == SHA256, "FFmpeg download did not match its checksum");
    Ok(())
}

/// Copies `<top>/bin/ffmpeg.exe` out of the archive to `target`.
fn extract_ffmpeg(archive: &Path, target: &Path) -> anyhow::Result<()> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)?;
    let name = zip
        .file_names()
        .find(|n| n.ends_with("/bin/ffmpeg.exe"))
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("ffmpeg.exe is missing from the download"))?;
    let mut entry = zip.by_name(&name)?;
    let part = target.with_extension("exe.part");
    let mut out = std::fs::File::create(&part)?;
    std::io::copy(&mut entry, &mut out)?;
    out.sync_all()?;
    drop(out);
    std::fs::rename(&part, target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_only_ffmpeg_exe() {
        let dir = std::env::temp_dir().join(format!("cl-ffmpeg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("a.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, body) in [("ffmpeg-9.1/bin/ffprobe.exe", "probe"), ("ffmpeg-9.1/bin/ffmpeg.exe", "encoder")] {
            zip.start_file(name, opts).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();

        let target = dir.join("ffmpeg.exe");
        extract_ffmpeg(&archive, &target).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "encoder");
        assert!(!dir.join("ffprobe.exe").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
