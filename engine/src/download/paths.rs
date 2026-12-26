//! Where a song is saved, and safe writes to it.

use std::path::{Path, PathBuf};

use crate::apple::catalog::SongInfo;
use crate::settings::DownloadFormat;

pub struct OutputPaths {
    pub album_dir: PathBuf,
    pub stem: String,
    pub job_id: String,
    pub audio_path: PathBuf,
    pub audio_part_path: PathBuf,
    pub lyrics_lrc_path: PathBuf,
    pub lyrics_txt_path: PathBuf,
}

impl OutputPaths {
    pub fn lyrics_path(&self, ext: &str) -> PathBuf {
        self.album_dir.join(format!("{}.{ext}", self.stem))
    }

    pub fn lyrics_part_path(&self, ext: &str) -> PathBuf {
        self.album_dir
            .join(format!(".{}.{}.part.{ext}", self.stem, self.job_id))
    }
}

pub fn build_output_paths(
    download_dir: &Path,
    song: &SongInfo,
    format: DownloadFormat,
    job_id: &str,
) -> OutputPaths {
    let raw_artist = song
        .album_artist
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&song.artist_name);
    let artist_dir = sanitize_component(raw_artist, "Unknown Artist");
    let album_dir_name = sanitize_component(&song.album_name, "Unknown Album");
    let title_part = sanitize_component(&song.name, "Untitled");

    let raw_stem = match (song.disc_number, song.track_number) {
        (Some(d), Some(t)) if d > 1 && t > 0 => format!("{d:02}-{t:02} {title_part}"),
        (_, Some(t)) if t > 0 => format!("{t:02} {title_part}"),
        _ => title_part,
    };
    let stem = clamp_utf8_bytes(&raw_stem, 180)
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    let stem = if stem.is_empty() { "Untitled".into() } else { stem };

    let album_dir = download_dir.join(artist_dir).join(album_dir_name);
    let ext = format.extension();
    OutputPaths {
        audio_path: album_dir.join(format!("{stem}.{ext}")),
        audio_part_path: album_dir.join(format!(".{stem}.{job_id}.part.{ext}")),
        lyrics_lrc_path: album_dir.join(format!("{stem}.lrc")),
        lyrics_txt_path: album_dir.join(format!("{stem}.txt")),
        album_dir,
        stem,
        job_id: job_id.to_string(),
    }
}

pub fn sanitize_component(raw: &str, fallback: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for c in raw.chars() {
        if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            || c.is_control()
        {
            cleaned.push('_');
        } else {
            cleaned.push(c);
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let clamped = clamp_utf8_bytes(trimmed, 180)
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    if clamped.is_empty() {
        fallback.to_string()
    } else {
        clamped
    }
}

pub(super) fn clamp_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(super) struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    pub(super) fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub(super) fn write_atomic(part_path: &Path, final_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let guard = TempFileGuard::new(part_path.to_path_buf());
    std::fs::write(part_path, bytes)?;
    std::fs::rename(part_path, final_path)?;
    guard.disarm();
    Ok(())
}
