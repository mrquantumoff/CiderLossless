//! Which Apple Music songs are already saved on disk, keyed by catalog song ID.
//!
//! Lives in `<config>/downloads-index.json` so download status survives engine restarts, and
//! lets playback use the local FLAC/WAV instead of streaming. Entries whose file has vanished
//! are dropped on read. Files downloaded before the index existed are picked up by
//! [`scan_untracked`] from their `APPLE_MUSIC_ID` (or ISRC) tag.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lofty::file::{AudioFile, TaggedFileExt};
use lofty::tag::ItemKey;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// Vorbis comment / ID3 TXXX key holding the catalog song ID in files we write.
pub const APPLE_MUSIC_ID_TAG: &str = "APPLE_MUSIC_ID";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub path: String,
    /// "FLAC" or "WAV".
    pub format: String,
    pub sample_rate: u32,
    pub bit_depth: u32,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub isrc: Option<String>,
    /// Other IDs the song was requested by, e.g. a library `i.…` ID.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Saved to a folder the user chose for that download, so the library doesn't have the song.
    #[serde(default)]
    pub own_folder: bool,
    /// The engine wrote the file. One it only found in the download folder may be the user's own.
    #[serde(default)]
    pub written: bool,
}

pub struct DownloadIndex {
    path: PathBuf,
    entries: Mutex<HashMap<String, IndexEntry>>,
    save_lock: Mutex<()>,
}

impl DownloadIndex {
    pub fn load(path: PathBuf) -> Self {
        let entries =
            std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        Self { path, entries: Mutex::new(entries), save_lock: Mutex::new(()) }
    }

    /// The entry for a catalog ID or alias, if its file still exists.
    pub fn get(&self, id: &str) -> Option<(String, IndexEntry)> {
        let mut entries = self.entries.lock().unwrap();
        let key = if entries.contains_key(id) {
            id.to_string()
        } else {
            entries.iter().find(|(_, e)| e.aliases.iter().any(|a| a == id))?.0.clone()
        };
        let entry = entries.get(&key)?.clone();
        if Path::new(&entry.path).is_file() {
            return Some((key, entry));
        }
        entries.remove(&key);
        drop(entries);
        self.save();
        None
    }

    /// Like [`get`](Self::get), but only for songs that are in the library's own folder.
    pub fn in_library(&self, id: &str) -> Option<(String, IndexEntry)> {
        self.get(id).filter(|(_, e)| !e.own_folder)
    }

    pub fn record(&self, catalog_id: &str, alias: Option<&str>, mut entry: IndexEntry) {
        {
            let mut entries = self.entries.lock().unwrap();
            if let Some(old) = entries.get(catalog_id) {
                for a in &old.aliases {
                    if !entry.aliases.contains(a) {
                        entry.aliases.push(a.clone());
                    }
                }
            }
            if let Some(a) = alias.filter(|a| *a != catalog_id) {
                if !entry.aliases.iter().any(|x| x == a) {
                    entry.aliases.push(a.to_string());
                }
            }
            entries.insert(catalog_id.to_string(), entry);
        }
        self.save();
    }

    /// Every song with its catalog ID, whether or not its file still exists.
    pub fn entries(&self) -> Vec<(String, IndexEntry)> {
        self.entries.lock().unwrap().iter().map(|(id, e)| (id.clone(), e.clone())).collect()
    }

    pub fn known_paths(&self) -> HashSet<String> {
        self.entries.lock().unwrap().values().map(|e| e.path.clone()).collect()
    }

    pub fn remove(&self, catalog_id: &str) -> Option<IndexEntry> {
        let removed = self.entries.lock().unwrap().remove(catalog_id);
        if removed.is_some() {
            self.save();
        }
        removed
    }

    /// Other catalog entries (besides `exclude_key`) pointing at the exact same file on disk.
    pub fn entries_sharing_path(&self, path: &str, exclude_key: &str) -> Vec<(String, IndexEntry)> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, e)| k.as_str() != exclude_key && e.path == path)
            .map(|(k, e)| (k.clone(), e.clone()))
            .collect()
    }

    fn save(&self) {
        let _guard = self.save_lock.lock().unwrap();
        let json = {
            let entries = self.entries.lock().unwrap();
            match serde_json::to_vec(&*entries) {
                Ok(j) => j,
                Err(_) => return,
            }
        };
        let tmp = self.path.with_extension("json.tmp");
        let result = self
            .path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&tmp, json))
            .and_then(|_| std::fs::rename(&tmp, &self.path));
        if let Err(e) = result {
            warn!(error = %e, path = %self.path.display(), "Could not save download index");
        }
    }
}

/// A FLAC/WAV under the download folder that the index does not know yet.
#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub apple_id: Option<String>,
    pub entry: IndexEntry,
}

/// Reads tags of FLAC/WAV files under `dir` whose paths are not in `known`.
pub fn scan_untracked(dir: &Path, known: &HashSet<String>) -> Vec<ScannedFile> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&d) else { continue };
        for item in read.flatten() {
            let path = item.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if ext != "flac" && ext != "wav" {
                continue;
            }
            let path_str = path.to_string_lossy().into_owned();
            if known.contains(&path_str) {
                continue;
            }
            if let Some(scanned) = read_file(&path, &path_str, &ext) {
                out.push(scanned);
            }
        }
    }
    out
}

fn read_file(path: &Path, path_str: &str, ext: &str) -> Option<ScannedFile> {
    let tagged = lofty::read_from_path(path).ok()?;
    let props = tagged.properties();
    let mut apple_id = None;
    let (mut title, mut artist, mut album, mut isrc) = (None, None, None, None);
    for tag in tagged.tags() {
        let text = |key: &ItemKey| tag.get_string(key).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        apple_id = apple_id.or_else(|| text(&ItemKey::Unknown(APPLE_MUSIC_ID_TAG.into())));
        title = title.or_else(|| text(&ItemKey::TrackTitle));
        artist = artist.or_else(|| text(&ItemKey::TrackArtist));
        album = album.or_else(|| text(&ItemKey::AlbumTitle));
        isrc = isrc.or_else(|| text(&ItemKey::Isrc).map(|s| s.to_ascii_uppercase()));
    }
    Some(ScannedFile {
        apple_id,
        entry: IndexEntry {
            path: path_str.to_string(),
            format: ext.to_ascii_uppercase(),
            sample_rate: props.sample_rate().unwrap_or(0),
            bit_depth: props.bit_depth().map(u32::from).unwrap_or(0),
            title,
            artist,
            album,
            isrc,
            aliases: Vec::new(),
            own_folder: false,
            written: false,
        },
    })
}

/// Whether the file has the ID the engine puts in the FLAC files it writes. WAV files can't have it.
pub fn has_apple_music_id(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    read_file(path, "", ext).is_some_and(|f| f.apple_id.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &Path) -> IndexEntry {
        IndexEntry {
            path: path.to_string_lossy().into_owned(),
            format: "FLAC".into(),
            sample_rate: 44_100,
            bit_depth: 16,
            title: Some("T".into()),
            artist: None,
            album: None,
            isrc: None,
            aliases: Vec::new(),
            own_folder: false,
            written: false,
        }
    }

    #[test]
    fn records_persists_resolves_aliases_and_drops_missing_files() {
        let dir = std::env::temp_dir().join(format!("cl-index-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("a.flac");
        std::fs::write(&audio, b"x").unwrap();
        let index_path = dir.join("downloads-index.json");

        let index = DownloadIndex::load(index_path.clone());
        index.record("123", Some("i.lib"), entry(&audio));
        assert_eq!(index.get("123").unwrap().0, "123");

        let reloaded = DownloadIndex::load(index_path.clone());
        let (id, e) = reloaded.get("i.lib").unwrap();
        assert_eq!(id, "123");
        assert_eq!(e.aliases, vec!["i.lib".to_string()]);

        std::fs::remove_file(&audio).unwrap();
        assert!(reloaded.get("123").is_none());
        assert!(DownloadIndex::load(index_path).get("123").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
