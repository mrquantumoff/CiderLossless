//! What the downloads API accepts and reports.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadItemStatus {
    Queued,
    Downloading,
    Encoding,
    Tagging,
    Completed,
    Skipped,
    Failed,
    Cancelled,
}

impl DownloadItemStatus {
    pub(super) fn is_pending_or_active(self) -> bool {
        matches!(self, Self::Queued | Self::Downloading | Self::Encoding | Self::Tagging)
    }

    pub(super) fn is_finished(self) -> bool {
        matches!(self, Self::Completed | Self::Skipped | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsStatus {
    Pending,
    Downloaded,
    None,
    Disabled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadJobSnapshot {
    pub id: String,
    pub track_id: String,
    /// The ID the job was requested with (a library `i.…` ID stays here after it resolves).
    pub source_id: String,
    /// The album or playlist this job was queued from, as `<type>:<id>` (e.g. `albums:123`).
    pub group: Option<String>,
    /// The folder chosen for this download, when it isn't the one from the settings.
    #[serde(default)]
    pub folder: Option<PathBuf>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub status: DownloadItemStatus,
    pub stage: Option<String>,
    pub progress_pct: u8,
    pub bytes_downloaded: u64,
    pub total_bytes: Option<u64>,
    pub format: Option<String>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    pub output_path: Option<String>,
    pub lyrics_status: LyricsStatus,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloadSummary {
    pub state: String,
    pub paused: bool,
    pub scan_message: Option<String>,
    pub scan_error: Option<String>,
    pub scan_found: usize,
    pub total: usize,
    pub queued: usize,
    pub completed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cancelled: usize,
    /// First of `active_items`, kept for older clients.
    pub active: Option<DownloadJobSnapshot>,
    pub active_items: Vec<DownloadJobSnapshot>,
    pub max_parallel: usize,
    pub groups: Vec<GroupProgress>,
    /// Up to `MAX_FAILURE_NOTES` failed jobs, most recently queued first.
    pub failures: Vec<FailureNote>,
}

/// Why a job failed, for showing next to its album, playlist or the downloads card.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FailureNote {
    pub title: Option<String>,
    pub error: String,
}

/// Progress of every album or playlist that has jobs in the list.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GroupProgress {
    pub id: String,
    pub total: usize,
    /// Completed or skipped (already on disk).
    pub done: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub active: usize,
    pub queued: usize,
    /// 0..=100, counting partial progress of active jobs.
    pub progress_pct: u8,
    /// Up to `MAX_FAILURE_NOTES` failed jobs in this group, most recently queued first.
    pub failures: Vec<FailureNote>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadLookupItem {
    pub id: String,
    pub job_id: String,
    pub status: DownloadItemStatus,
    pub progress_pct: u8,
    pub error: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DownloadLookupRequest {
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadsPage {
    pub summary: DownloadSummary,
    pub items: Vec<DownloadJobSnapshot>,
    pub total_items: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EnqueueTrackInput {
    pub track_id: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct EnqueueRequest {
    pub tracks: Vec<EnqueueTrackInput>,
    pub group: Option<String>,
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub developer_token: Option<String>,
    /// Saves here instead of the folder from the settings.
    pub folder: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub acknowledge_tos: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct AlbumDownloadRequest {
    pub album_id: String,
    #[serde(default)]
    pub is_library: bool,
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub developer_token: Option<String>,
    /// Saves here instead of the folder from the settings.
    pub folder: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub acknowledge_tos: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct PlaylistDownloadRequest {
    pub playlist_id: String,
    #[serde(default)]
    pub is_library: bool,
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub developer_token: Option<String>,
    /// Saves here instead of the folder from the settings.
    pub folder: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub acknowledge_tos: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct LibraryDownloadRequest {
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub developer_token: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub acknowledge_tos: bool,
}

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("First-download Terms of Service warning has not been acknowledged")]
    TosRequired,
    #[error("FairPlay DRM is not ready — sign in with Apple ID first")]
    DrmNotReady,
    #[error("Apple Music user token is unavailable — sign in again or scan from Cider")]
    NoMusicToken,
    #[error("A library scan is already running")]
    AlreadyScanning,
    #[error("Apple Music library auth failed: {0}")]
    AuthFailed(String),
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Upstream(String),
}
