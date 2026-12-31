//! The job list on disk (`downloads-queue.json`), so it survives engine restarts.

use std::path::Path;
use std::sync::atomic::Ordering;

use serde::{Deserialize, Serialize};
use tracing::warn;

use super::model::{DownloadItemStatus, DownloadJobSnapshot};
use super::{DownloadJob, DownloadManager, DownloadState};

/// On-disk form of the job list (`downloads-queue.json`).
#[derive(Serialize, Deserialize, Default)]
pub(super) struct SavedQueue {
    paused: bool,
    jobs: Vec<SavedJob>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct SavedJob {
    snap: DownloadJobSnapshot,
    storefront: Option<String>,
    language: Option<String>,
    overwrite: bool,
}

/// Loads a saved job list. Jobs that were running when the engine stopped are queued again.
pub(super) fn load_saved_queue(path: &Path) -> (Vec<DownloadJob>, bool) {
    let Some(saved) = std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice::<SavedQueue>(&bytes).ok())
    else {
        return (Vec::new(), false);
    };
    let jobs = saved
        .jobs
        .into_iter()
        .map(|j| {
            let mut snap = j.snap;
            if snap.status.is_pending_or_active() {
                snap.status = DownloadItemStatus::Queued;
                snap.stage = None;
                snap.progress_pct = 0;
                snap.bytes_downloaded = 0;
            }
            DownloadJob {
                snap,
                storefront: j.storefront,
                language: j.language,
                // Plugin tokens expire; the engine fetches its own when this is empty.
                developer_token: None,
                overwrite: j.overwrite,
            }
        })
        .collect();
    (jobs, saved.paused)
}

/// A running job that was cancelled is saved as cancelled at once: it can take a while to stop, and the engine may
/// restart before that.
fn status_to_save(st: &DownloadState, job: &DownloadJob) -> DownloadItemStatus {
    let cancelled = st.active.get(&job.snap.id).is_some_and(|cancel| cancel.load(Ordering::SeqCst));
    if cancelled && job.snap.status.is_pending_or_active() {
        DownloadItemStatus::Cancelled
    } else {
        job.snap.status
    }
}

pub(super) fn queue_signature(st: &DownloadState) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    st.paused.hash(&mut h);
    for j in &st.jobs {
        j.snap.id.hash(&mut h);
        j.snap.track_id.hash(&mut h);
        (status_to_save(st, j) as u8).hash(&mut h);
    }
    h.finish()
}

impl DownloadManager {
    /// Writes the job list when a job was added, removed or changed status.
    pub(super) fn save_queue_if_changed(&self) {
        let _save_guard = self.queue_save_lock.lock().unwrap();
        let json = {
            let st = self.state.lock().unwrap();
            let signature = queue_signature(&st);
            let mut saved = self.saved_queue_signature.lock().unwrap();
            if *saved == signature {
                return;
            }
            *saved = signature;
            let queue = SavedQueue {
                paused: st.paused,
                jobs: st
                    .jobs
                    .iter()
                    .map(|j| SavedJob {
                        snap: DownloadJobSnapshot { status: status_to_save(&st, j), ..j.snap.clone() },
                        storefront: j.storefront.clone(),
                        language: j.language.clone(),
                        overwrite: j.overwrite,
                    })
                    .collect(),
            };
            match serde_json::to_vec(&queue) {
                Ok(json) => json,
                Err(_) => return,
            }
        };
        let tmp = self.queue_path.with_extension("json.tmp");
        let result = self
            .queue_path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&tmp, json))
            .and_then(|_| std::fs::rename(&tmp, &self.queue_path));
        if let Err(e) = result {
            warn!(error = %e, path = %self.queue_path.display(), "Could not save download list");
        }
    }
}
