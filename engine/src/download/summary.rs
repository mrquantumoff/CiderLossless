//! Totals and per-album progress computed from the job list.

use std::collections::HashMap;

use super::model::{DownloadItemStatus, DownloadJobSnapshot, DownloadSummary, FailureNote, GroupProgress};
use super::{DownloadJob, DownloadState};

pub(super) const MAX_FAILURE_NOTES: usize = 3;

pub(super) fn failure_note(job: &DownloadJob) -> Option<FailureNote> {
    if job.snap.status != DownloadItemStatus::Failed {
        return None;
    }
    Some(FailureNote {
        title: job.snap.title.clone(),
        error: job.snap.error.clone().unwrap_or_else(|| "Unknown error".into()),
    })
}

pub(super) fn summarize_locked(st: &DownloadState, max_parallel: usize) -> DownloadSummary {
    let mut queued = 0usize;
    let mut completed = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut cancelled = 0usize;
    for j in &st.jobs {
        match j.snap.status {
            DownloadItemStatus::Queued => queued += 1,
            DownloadItemStatus::Completed => completed += 1,
            DownloadItemStatus::Skipped => skipped += 1,
            DownloadItemStatus::Failed => failed += 1,
            DownloadItemStatus::Cancelled => cancelled += 1,
            DownloadItemStatus::Downloading
            | DownloadItemStatus::Encoding
            | DownloadItemStatus::Tagging => {}
        }
    }
    let active_items: Vec<DownloadJobSnapshot> = st
        .jobs
        .iter()
        .filter(|j| st.active.contains_key(&j.snap.id))
        .map(|j| j.snap.clone())
        .collect();
    let active = active_items.first().cloned();
    let groups = group_progress(&st.jobs);
    let failures = st.jobs.iter().rev().filter_map(failure_note).take(MAX_FAILURE_NOTES).collect();
    let state = if st.scanning {
        "scanning"
    } else if active.is_some() {
        "downloading"
    } else if st.paused && queued > 0 {
        "paused"
    } else {
        "idle"
    };
    DownloadSummary {
        state: state.into(),
        paused: st.paused,
        scan_message: st.scan_message.clone(),
        scan_error: st.scan_error.clone(),
        scan_found: st.scan_found,
        total: st.jobs.len(),
        queued,
        completed,
        skipped,
        failed,
        cancelled,
        active,
        active_items,
        max_parallel,
        groups,
        failures,
    }
}

pub(super) fn group_progress(jobs: &[DownloadJob]) -> Vec<GroupProgress> {
    let mut order: Vec<&str> = Vec::new();
    let mut acc: HashMap<&str, (GroupProgress, u32)> = HashMap::new();
    for job in jobs {
        let Some(id) = job.snap.group.as_deref() else { continue };
        let (g, pct_sum) = acc.entry(id).or_insert_with(|| {
            order.push(id);
            (GroupProgress { id: id.to_string(), ..Default::default() }, 0)
        });
        g.total += 1;
        match job.snap.status {
            DownloadItemStatus::Completed | DownloadItemStatus::Skipped => {
                g.done += 1;
                *pct_sum += 100;
            }
            DownloadItemStatus::Failed => {
                g.failed += 1;
                *pct_sum += 100;
            }
            DownloadItemStatus::Cancelled => {
                g.cancelled += 1;
                *pct_sum += 100;
            }
            DownloadItemStatus::Queued => g.queued += 1,
            DownloadItemStatus::Downloading | DownloadItemStatus::Encoding | DownloadItemStatus::Tagging => {
                g.active += 1;
                *pct_sum += u32::from(job.snap.progress_pct.min(100));
            }
        }
    }
    order
        .into_iter()
        .filter_map(|id| acc.remove(id))
        .map(|(mut g, pct_sum)| {
            g.progress_pct = (pct_sum / g.total.max(1) as u32).min(100) as u8;
            g.failures = jobs
                .iter()
                .rev()
                .filter(|j| j.snap.group.as_deref() == Some(g.id.as_str()))
                .filter_map(failure_note)
                .take(MAX_FAILURE_NOTES)
                .collect();
            g
        })
        .collect()
}
