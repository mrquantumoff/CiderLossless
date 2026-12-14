use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

/// Shared state between the single decryptor writer and a libVLC callback reader.
struct StreamState {
    written: u64,
    finished: bool,
    aborted: bool,
    error: Option<String>,
}

/// Progressive file-backed stream that allows libVLC to read and seek while the
/// decryptor is still appending fragments. When finished, commits the temp file
/// to the cache path for instant future replays.
pub struct ProgressiveStream {
    path: PathBuf,
    final_path: PathBuf,
    state: Mutex<StreamState>,
    cond: Condvar,
}

impl ProgressiveStream {
    pub fn create(cache_dir: &Path, cache_key: &str) -> std::io::Result<(Arc<Self>, StreamWriter)> {
        std::fs::create_dir_all(cache_dir)?;
        let final_path = cache_dir.join(format!("{cache_key}.m4a"));
        let part_path = cache_dir.join(format!(".{cache_key}.{}.part", uuid::Uuid::new_v4()));
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part_path)?;

        let shared = Arc::new(Self {
            path: part_path,
            final_path,
            state: Mutex::new(StreamState {
                written: 0,
                finished: false,
                aborted: false,
                error: None,
            }),
            cond: Condvar::new(),
        });

        let writer = StreamWriter {
            shared: Arc::clone(&shared),
            file,
            committed: false,
        };
        Ok((shared, writer))
    }

    /// Opens an already-cached completed file for instant playback.
    pub fn open_cached(cache_dir: &Path, cache_key: &str) -> Option<(Arc<Self>, u64)> {
        let final_path = cache_dir.join(format!("{cache_key}.m4a"));
        let meta = std::fs::metadata(&final_path).ok()?;
        let len = meta.len();
        if len < 1024 {
            return None;
        }
        let shared = Arc::new(Self {
            path: final_path.clone(),
            final_path,
            state: Mutex::new(StreamState {
                written: len,
                finished: true,
                aborted: false,
                error: None,
            }),
            cond: Condvar::new(),
        });
        Some((shared, len))
    }

    pub fn open_reader(self: &Arc<Self>) -> std::io::Result<StreamReader> {
        let file = File::open(&self.path)?;
        Ok(StreamReader {
            shared: Arc::clone(self),
            file,
            pos: 0,
        })
    }

    pub fn abort(&self) {
        let mut st = self.state.lock().unwrap();
        st.aborted = true;
        self.cond.notify_all();
    }

    pub fn total_size(&self) -> Option<u64> {
        let st = self.state.lock().unwrap();
        if st.finished {
            Some(st.written)
        } else {
            None
        }
    }
}

pub struct StreamWriter {
    shared: Arc<ProgressiveStream>,
    file: File,
    committed: bool,
}

impl StreamWriter {
    pub fn append(&mut self, data: &[u8]) -> std::io::Result<()> {
        if self.shared.state.lock().unwrap().aborted {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "stream aborted",
            ));
        }
        self.file.write_all(data)?;
        self.file.flush()?;
        let mut st = self.shared.state.lock().unwrap();
        st.written += data.len() as u64;
        self.shared.cond.notify_all();
        Ok(())
    }

    pub fn finish(mut self) -> std::io::Result<()> {
        self.file.flush()?;
        let _ = std::fs::rename(&self.shared.path, &self.shared.final_path);
        let mut st = self.shared.state.lock().unwrap();
        st.finished = true;
        self.committed = true;
        self.shared.cond.notify_all();
        Ok(())
    }

    pub fn fail(mut self, msg: String) {
        let mut st = self.shared.state.lock().unwrap();
        st.error = Some(msg);
        st.finished = true;
        self.committed = true;
        self.shared.cond.notify_all();
        let _ = std::fs::remove_file(&self.shared.path);
    }
}

impl Drop for StreamWriter {
    fn drop(&mut self) {
        if !self.committed {
            let mut st = self.shared.state.lock().unwrap();
            st.aborted = true;
            st.finished = true;
            self.shared.cond.notify_all();
            let _ = std::fs::remove_file(&self.shared.path);
        }
    }
}

pub struct StreamReader {
    shared: Arc<ProgressiveStream>,
    file: File,
    pos: u64,
}

impl StreamReader {
    pub fn abort(&self) {
        self.shared.abort();
    }

    pub fn known_size(&self) -> Option<u64> {
        self.shared.total_size()
    }

    pub fn read_blocking(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut st = self.shared.state.lock().unwrap();
        loop {
            if st.aborted {
                return Ok(0);
            }
            if self.pos < st.written {
                let avail = (st.written - self.pos) as usize;
                drop(st);
                let to_read = buf.len().min(avail);
                self.file.seek(SeekFrom::Start(self.pos))?;
                let n = self.file.read(&mut buf[..to_read])?;
                self.pos += n as u64;
                return Ok(n);
            }
            if st.finished {
                if let Some(ref e) = st.error {
                    return Err(std::io::Error::other(e.clone()));
                }
                return Ok(0);
            }
            st = self.shared.cond.wait(st).unwrap();
        }
    }

    pub fn seek_blocking(&mut self, offset: u64) -> std::io::Result<()> {
        let mut st = self.shared.state.lock().unwrap();
        loop {
            if st.aborted {
                return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "aborted"));
            }
            if offset <= st.written || st.finished {
                self.pos = offset.min(st.written);
                return Ok(());
            }
            st = self.shared.cond.wait(st).unwrap();
        }
    }
}

impl Read for StreamReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.read_blocking(buf)
    }
}

fn cached_tracks(cache_dir: &Path) -> Vec<(PathBuf, u64)> {
    std::fs::read_dir(cache_dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("m4a"))
        .filter_map(|e| Some((e.path(), e.metadata().ok()?.len())))
        .collect()
}

/// Number of completed tracks in the cache and their total size in bytes.
pub fn cache_usage(cache_dir: &Path) -> (usize, u64) {
    let files = cached_tracks(cache_dir);
    (files.len(), files.iter().map(|(_, sz)| sz).sum())
}

/// Deletes every completed track. A track that is playing keeps its open file handle.
pub fn clear_cache(cache_dir: &Path) {
    for (path, _) in cached_tracks(cache_dir) {
        let _ = std::fs::remove_file(path);
    }
}

/// Evicts oldest `.m4a` cache files if the cache directory exceeds `max_bytes`.
pub fn enforce_cache_limit(cache_dir: &Path, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("m4a"))
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            Some((e.path(), meta.len(), mtime))
        })
        .collect();

    let mut total: u64 = files.iter().map(|(_, sz, _)| *sz).sum();
    if total <= max_bytes {
        return;
    }
    files.sort_by_key(|(_, _, mtime)| *mtime);
    for (path, sz, _) in files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(sz);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progressive_stream_reads_while_writing_and_commits() {
        let dir = std::env::temp_dir().join(format!("cider-lossless-cache-{}", uuid::Uuid::new_v4()));
        let (stream, mut writer) = ProgressiveStream::create(&dir, "track123").unwrap();
        let mut reader = stream.open_reader().unwrap();

        let writer_handle = std::thread::spawn(move || {
            writer.append(b"hello ").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
            writer.append(b"lossless!").unwrap();
            writer.finish().unwrap();
        });

        let mut collected = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n = reader.read_blocking(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            collected.extend_from_slice(&buf[..n]);
        }
        writer_handle.join().unwrap();
        assert_eq!(collected, b"hello lossless!");
        assert!(dir.join("track123.m4a").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
