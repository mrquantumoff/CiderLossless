//! Keeps the index of downloaded songs in step with the download folder.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use futures_util::{stream, StreamExt};
use tracing::{info, warn};

use super::model::{DownloadItemStatus, LyricsStatus};
use super::{valid_storefront, DownloadJob, DownloadManager};
use crate::apple::catalog::SongInfo;
use crate::download_index::{scan_untracked, DownloadIndex, IndexEntry};
use crate::settings::DownloadFormat;

const PARALLEL_LOOKUPS: usize = 6;

impl DownloadManager {
    pub fn index(&self) -> Arc<DownloadIndex> {
        Arc::clone(&self.index)
    }

    /// Lets lookups by a retired song ID find the file saved under its current ID.
    pub(super) fn alias_in_index(&self, catalog_id: &str, alias: &str) {
        if let Some((key, entry)) = self.index.get(catalog_id) {
            self.index.record(&key, Some(alias), entry);
        }
    }

    /// `written` says that this job made the file, rather than finding it there.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_in_index(
        &self,
        job: &DownloadJob,
        catalog_id: &str,
        song: &SongInfo,
        path: &Path,
        format: DownloadFormat,
        sample_rate: u32,
        bit_depth: u32,
        written: bool,
    ) {
        let own_folder = job.snap.folder.as_ref().is_some_and(|f| *f != self.settings.get().resolved_download_dir());
        // The index holds one file per song. One in a folder of its own doesn't take the library's place.
        if let Some((key, entry)) = self.index.get(catalog_id).filter(|_| own_folder) {
            if Path::new(&entry.path) != path || !entry.own_folder {
                self.index.record(&key, Some(job.snap.source_id.as_str()), entry);
                return;
            }
        }
        let path = path.to_string_lossy().into_owned();
        let written = written || self.index.get(catalog_id).is_some_and(|(_, e)| e.written && e.path == path);
        self.index.record(
            catalog_id,
            Some(job.snap.source_id.as_str()),
            IndexEntry {
                path,
                format: format.extension().to_uppercase(),
                sample_rate,
                bit_depth,
                title: Some(song.name.clone()),
                artist: Some(song.artist_name.clone()),
                album: Some(song.album_name.clone()),
                isrc: song.isrc.clone(),
                aliases: Vec::new(),
                own_folder,
                written,
            },
        );
    }

    /// Adds files in the download folder that the index does not know: by their
    /// `APPLE_MUSIC_ID` tag, or by ISRC through the catalog for files saved before that tag.
    pub(super) fn spawn_index_scan(mgr: Arc<Self>) {
        tokio::spawn(async move {
            let dir = mgr.settings.get().resolved_download_dir();
            let mut known = mgr.index.known_paths();
            known.extend(mgr.unmatched_paths.lock().unwrap().iter().cloned());
            let root = dir.clone();
            let scanned = match tokio::task::spawn_blocking(move || scan_untracked(&dir, &known)).await {
                Ok(s) => s,
                Err(_) => return,
            };
            if scanned.is_empty() {
                return;
            }
            let mut by_isrc: HashMap<String, Vec<IndexEntry>> = HashMap::new();
            let mut unmatched = Vec::new();
            let mut identified: HashMap<String, IndexEntry> = HashMap::new();
            for file in scanned {
                match (file.apple_id, file.entry.isrc.clone()) {
                    // Another copy of a song that the library has.
                    (Some(id), _)
                        if identified.contains_key(&id)
                            || mgr
                                .index
                                .in_library(&id)
                                .is_some_and(|(_, e)| Path::new(&e.path).starts_with(&root)) =>
                    {
                        unmatched.push(file.entry.path)
                    }
                    (Some(id), _) => {
                        identified.insert(id, file.entry);
                    }
                    (None, Some(isrc)) => by_isrc.entry(isrc).or_default().push(file.entry),
                    (None, None) => unmatched.push(file.entry.path),
                }
            }
            mgr.index.record_all(identified);
            let storefront = mgr
                .drm
                .storefront_id()
                .or_else(|| valid_storefront(&mgr.settings.get().storefront))
                .unwrap_or_else(|| "us".into());
            let isrcs: Vec<String> = by_isrc.keys().cloned().collect();
            let mut matched_isrcs = HashSet::new();
            let lookups = isrcs.chunks(25).map(|chunk| mgr.catalog.song_ids_by_isrc(&storefront, chunk));
            let lookups: Vec<_> = lookups.collect();
            let mut lookups = stream::iter(lookups).buffer_unordered(PARALLEL_LOOKUPS);
            while let Some(found) = lookups.next().await {
                match found {
                    Ok(pairs) => {
                        // Several files can share an ISRC; any of them plays the song.
                        let songs =
                            pairs.iter().filter_map(|(isrc, id)| Some((id.clone(), by_isrc.get(isrc)?[0].clone())));
                        mgr.index.record_all(songs);
                        matched_isrcs.extend(pairs.into_iter().map(|(isrc, _)| isrc));
                    }
                    Err(e) => {
                        warn!(error = %e, "ISRC lookup for existing downloads failed");
                        return; // retried on the next scan
                    }
                }
            }
            for (isrc, entries) in by_isrc {
                if !matched_isrcs.contains(&isrc) {
                    unmatched.extend(entries.into_iter().map(|e| e.path));
                }
            }
            mgr.unmatched_paths.lock().unwrap().extend(unmatched);
            info!(entries = mgr.index.known_paths().len(), "Download index updated from download folder");
            mgr.emit();
        });
    }

    /// Marks the job skipped when the library already has a file for any of `ids`, wherever it is
    /// saved and in whichever format. `alias` (a library ID) is remembered
    /// so later lookups by that ID find the file too.
    pub(super) fn skip_if_indexed(&self, job_id: &str, ids: &[&str], alias: Option<&str>) -> bool {
        let Some((catalog_id, entry)) = ids.iter().find_map(|id| self.index.in_library(id)) else {
            return false;
        };
        if let Some(alias) = alias.filter(|a| *a != catalog_id && !entry.aliases.iter().any(|x| x == a)) {
            self.index.record(&catalog_id, Some(alias), entry.clone());
        }
        info!(job_id = %job_id, path = %entry.path, "Already downloaded; skipping");
        let lyrics_status = if Path::new(&entry.path).with_extension("lrc").exists()
            || Path::new(&entry.path).with_extension("txt").exists()
        {
            LyricsStatus::Downloaded
        } else {
            LyricsStatus::None
        };
        self.update_job(job_id, |snap| {
            snap.track_id = catalog_id.clone();
            snap.status = DownloadItemStatus::Skipped;
            snap.stage = Some("Already downloaded".into());
            snap.progress_pct = 100;
            snap.format = Some(entry.format.clone());
            snap.sample_rate = (entry.sample_rate > 0).then_some(entry.sample_rate);
            snap.bit_depth = (entry.bit_depth > 0).then_some(entry.bit_depth);
            snap.output_path = Some(entry.path.clone());
            snap.lyrics_status = lyrics_status;
            if snap.title.is_none() {
                snap.title = entry.title.clone();
            }
            if snap.artist.is_none() {
                snap.artist = entry.artist.clone();
            }
            if snap.album.is_none() {
                snap.album = entry.album.clone();
            }
        });
        true
    }
}
