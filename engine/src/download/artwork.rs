//! Cover art, cached because the songs of an album share it.

use std::collections::{HashMap, VecDeque};

use super::DownloadManager;

pub(super) const MAX_ARTWORK_CACHE_ENTRIES: usize = 64;

pub(super) struct ArtworkCache {
    order: VecDeque<String>,
    entries: HashMap<String, (Vec<u8>, String)>,
}

impl ArtworkCache {
    pub(super) fn new() -> Self {
        Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    pub(super) fn get(&self, url: &str) -> Option<(Vec<u8>, String)> {
        self.entries.get(url).cloned()
    }

    pub(super) fn insert(&mut self, url: String, data: Vec<u8>, mime: String) {
        if self.entries.contains_key(&url) {
            return;
        }
        while self.order.len() >= MAX_ARTWORK_CACHE_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        self.order.push_back(url.clone());
        self.entries.insert(url, (data, mime));
    }
}

impl DownloadManager {
    pub(super) async fn fetch_artwork_cached(&self, url: &str) -> Option<(Vec<u8>, String)> {
        if let Some(cached) = self.artwork_cache.lock().unwrap().get(url) {
            return Some(cached);
        }
        let resp = self
            .catalog
            .http()
            .get(url)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let mime = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/jpeg")
            .split(';')
            .next()
            .unwrap_or("image/jpeg")
            .trim()
            .to_string();
        let bytes = resp.bytes().await.ok()?.to_vec();
        if bytes.is_empty() {
            return None;
        }
        self.artwork_cache
            .lock()
            .unwrap()
            .insert(url.to_string(), bytes.clone(), mime.clone());
        Some((bytes, mime))
    }
}
