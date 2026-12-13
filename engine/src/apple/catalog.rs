use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::RwLock;
use tracing::debug;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Failed to scrape Apple Music developer token: {0}")]
    TokenScrape(String),
    #[error("Apple Music catalog API returned status {0}")]
    ApiStatus(u16),
    #[error("Song {id} not found in storefront {storefront}")]
    NotFound { storefront: String, id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SongInfo {
    pub id: String,
    pub name: String,
    pub artist_name: String,
    pub album_name: String,
    pub duration_ms: u64,
    pub audio_traits: Vec<String>,
    pub enhanced_hls: Option<String>,
    pub artwork_url: Option<String>,
    pub is_apple_digital_master: bool,
    /// AAC preview; carries the iTunNORM Sound Check tag Cider normalizes with.
    pub preview_url: Option<String>,
    pub album_artist: Option<String>,
    pub track_number: Option<u32>,
    pub track_count: Option<u32>,
    pub disc_number: Option<u32>,
    pub release_date: Option<String>,
    pub genre_names: Vec<String>,
    pub composer_name: Option<String>,
    pub isrc: Option<String>,
    pub copyright: Option<String>,
    pub record_label: Option<String>,
    pub artwork_url_hires: Option<String>,
    pub has_lyrics: bool,
}

impl SongInfo {
    pub fn has_lossless(&self) -> bool {
        self.audio_traits
            .iter()
            .any(|t| t == "lossless" || t == "hi-res-lossless")
    }

    pub fn has_hi_res(&self) -> bool {
        self.audio_traits.iter().any(|t| t == "hi-res-lossless")
    }

    pub fn has_atmos(&self) -> bool {
        self.audio_traits.iter().any(|t| t == "atmos")
    }
}

#[derive(Deserialize)]
struct ApiSongResp {
    data: Vec<ApiSongData>,
}

#[derive(Deserialize)]
struct IdList {
    #[serde(default)]
    data: Vec<IdOnly>,
}

#[derive(Deserialize)]
struct IdOnly {
    id: String,
}

#[derive(Deserialize)]
struct ApiSongData {
    id: String,
    attributes: ApiSongAttributes,
    #[serde(default)]
    relationships: Option<ApiSongRelationships>,
}

#[derive(Default, Deserialize)]
struct ApiSongRelationships {
    #[serde(default)]
    albums: Option<ApiRelAlbums>,
}

#[derive(Default, Deserialize)]
struct ApiRelAlbums {
    #[serde(default)]
    data: Vec<ApiRelAlbumData>,
}

#[derive(Default, Deserialize)]
struct ApiRelAlbumData {
    #[serde(default)]
    attributes: ApiAlbumAttributes,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiAlbumAttributes {
    #[serde(default)]
    artist_name: String,
    #[serde(default)]
    track_count: Option<u32>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    genre_names: Vec<String>,
    #[serde(default)]
    copyright: Option<String>,
    #[serde(default)]
    record_label: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiSongAttributes {
    #[serde(default)]
    name: String,
    #[serde(default)]
    artist_name: String,
    #[serde(default)]
    album_name: String,
    #[serde(default)]
    duration_in_millis: u64,
    #[serde(default)]
    audio_traits: Vec<String>,
    #[serde(default)]
    is_apple_digital_master: bool,
    #[serde(default)]
    extended_asset_urls: Option<ApiExtendedAssetUrls>,
    #[serde(default)]
    artwork: Option<ApiArtwork>,
    #[serde(default)]
    previews: Vec<ApiPreview>,
    #[serde(default)]
    track_number: Option<u32>,
    #[serde(default)]
    disc_number: Option<u32>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    genre_names: Vec<String>,
    #[serde(default)]
    composer_name: Option<String>,
    #[serde(default)]
    isrc: Option<String>,
    #[serde(default)]
    has_lyrics: bool,
}

#[derive(Deserialize)]
struct ApiPreview {
    #[serde(default)]
    url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiExtendedAssetUrls {
    #[serde(default)]
    enhanced_hls: String,
}

#[derive(Deserialize)]
struct ApiArtwork {
    #[serde(default)]
    url: String,
}

struct CachedToken {
    token: String,
    fetched_at: Instant,
}

pub struct CatalogClient {
    http: Client,
    token_cache: Arc<RwLock<Option<CachedToken>>>,
}

impl CatalogClient {
    pub fn new() -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(USER_AGENT)
            .build()
            .expect("reqwest client");
        Self {
            http,
            token_cache: Arc::new(RwLock::new(None)),
        }
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    pub async fn developer_token(&self) -> Result<String, CatalogError> {
        {
            let guard = self.token_cache.read().await;
            if let Some(cached) = guard.as_ref() {
                if cached.fetched_at.elapsed() < Duration::from_secs(6 * 3600) {
                    return Ok(cached.token.clone());
                }
            }
        }

        let token = self.scrape_developer_token().await?;
        let mut guard = self.token_cache.write().await;
        *guard = Some(CachedToken {
            token: token.clone(),
            fetched_at: Instant::now(),
        });
        Ok(token)
    }

    async fn scrape_developer_token(&self) -> Result<String, CatalogError> {
        debug!("Fetching Apple Music web player developer token");
        let html = self
            .http
            .get("https://music.apple.com")
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;

        let js_re = Regex::new(r"/assets/index~[^/\x22']+\.js").unwrap();
        let js_path = js_re
            .find(&html)
            .map(|m| m.as_str().to_string())
            .ok_or_else(|| CatalogError::TokenScrape("web player index JS bundle not found".into()))?;

        let js_url = format!("https://music.apple.com{js_path}");
        let js_body = self
            .http
            .get(&js_url)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;

        let jwt_re = Regex::new(r"eyJ[A-Za-z0-9\-_=]+\.[A-Za-z0-9\-_=]+\.[A-Za-z0-9\-_=]+").unwrap();
        let token = jwt_re
            .find(&js_body)
            .map(|m| m.as_str().to_string())
            .ok_or_else(|| CatalogError::TokenScrape("JWT developer token not found in bundle".into()))?;

        Ok(token)
    }

    /// Performs an Apple Music API GET with developer token + optional `Media-User-Token`,
    /// refreshing the scraped developer token once on 401 and retrying 429/5xx responses.
    pub async fn authorized_get(
        &self,
        url: &str,
        override_dev_token: Option<&str>,
        music_user_token: Option<&str>,
    ) -> Result<reqwest::Response, CatalogError> {
        let mut refreshed_token = false;
        let mut backoff_attempts = 0u32;

        loop {
            let token = match override_dev_token {
                Some(t) if !t.is_empty() => t.trim_start_matches("Bearer ").to_string(),
                _ => self.developer_token().await?,
            };

            let mut req = self
                .http
                .get(url)
                .header("Authorization", format!("Bearer {token}"))
                .header("Origin", "https://music.apple.com");
            if let Some(mut_tok) = music_user_token.filter(|t| !t.is_empty()) {
                req = req.header("Media-User-Token", mut_tok);
            }

            let resp = req.send().await?;
            let status = resp.status().as_u16();

            if status == 401 && override_dev_token.is_none() {
                *self.token_cache.write().await = None;
                if !refreshed_token {
                    refreshed_token = true;
                    continue;
                }
            }

            if matches!(status, 429 | 502 | 503 | 504) && backoff_attempts < 3 {
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map(|secs| secs.clamp(1, 15));
                let delay_secs = retry_after.unwrap_or(1u64 << backoff_attempts);
                backoff_attempts += 1;
                tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                continue;
            }

            return Ok(resp);
        }
    }

    /// Fetches a catalog song. When Apple has retired `song_id` (a re-released album gets
    /// new IDs while libraries and playlists keep the old one) the lookup 404s; the song is
    /// then fetched under its current ID, which the returned `SongInfo::id` carries.
    pub async fn fetch_song(
        &self,
        storefront: &str,
        song_id: &str,
        language: &str,
        override_token: Option<&str>,
    ) -> Result<SongInfo, CatalogError> {
        match self.fetch_song_exact(storefront, song_id, language, override_token).await {
            Err(CatalogError::ApiStatus(404)) => {
                let Some(current) = self.equivalent_song_id(storefront, song_id, override_token).await? else {
                    return Err(CatalogError::ApiStatus(404));
                };
                tracing::info!(old = %song_id, new = %current, "Song ID was retired; using its current ID");
                self.fetch_song_exact(storefront, &current, language, override_token).await
            }
            other => other,
        }
    }

    async fn fetch_song_exact(
        &self,
        storefront: &str,
        song_id: &str,
        language: &str,
        override_token: Option<&str>,
    ) -> Result<SongInfo, CatalogError> {
        let url = format!(
            "https://amp-api.music.apple.com/v1/catalog/{storefront}/songs/{song_id}?include=albums,artists&extend=extendedAssetUrls&l={language}"
        );

        let resp = self.authorized_get(&url, override_token, None).await?;

        if !resp.status().is_success() {
            return Err(CatalogError::ApiStatus(resp.status().as_u16()));
        }

        let parsed: ApiSongResp = resp.json().await?;
        parse_song_resp(parsed, storefront, song_id)
    }

    /// The storefront's current song for `song_id`, if Apple maps it to a different ID.
    async fn equivalent_song_id(
        &self,
        storefront: &str,
        song_id: &str,
        override_token: Option<&str>,
    ) -> Result<Option<String>, CatalogError> {
        let url = format!(
            "https://amp-api.music.apple.com/v1/catalog/{storefront}/songs?filter[equivalents]={song_id}"
        );
        let resp = self.authorized_get(&url, override_token, None).await?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let parsed: IdList = resp.json().await?;
        Ok(parsed.data.into_iter().map(|d| d.id).find(|id| id != song_id))
    }

    /// Catalog song IDs for each ISRC (one recording can sit on several albums).
    /// Takes at most 25 ISRCs per call, the API's filter limit.
    pub async fn song_ids_by_isrc(
        &self,
        storefront: &str,
        isrcs: &[String],
    ) -> Result<Vec<(String, String)>, CatalogError> {
        if isrcs.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!(
            "https://amp-api.music.apple.com/v1/catalog/{storefront}/songs?filter[isrc]={}",
            isrcs.join(",")
        );
        let resp = self.authorized_get(&url, None, None).await?;
        if !resp.status().is_success() {
            return Err(CatalogError::ApiStatus(resp.status().as_u16()));
        }
        let body: serde_json::Value = resp.json().await?;
        let mut out = Vec::new();
        for song in body["data"].as_array().into_iter().flatten() {
            if let (Some(id), Some(isrc)) = (song["id"].as_str(), song["attributes"]["isrc"].as_str()) {
                out.push((isrc.to_ascii_uppercase(), id.to_string()));
            }
        }
        Ok(out)
    }
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn parse_song_resp(parsed: ApiSongResp, storefront: &str, song_id: &str) -> Result<SongInfo, CatalogError> {
    let item = parsed.data.into_iter().next().ok_or_else(|| CatalogError::NotFound {
        storefront: storefront.to_string(),
        id: song_id.to_string(),
    })?;

    let attr = item.attributes;
    let album_attr = item
        .relationships
        .and_then(|r| r.albums)
        .and_then(|a| a.data.into_iter().next())
        .map(|d| d.attributes)
        .unwrap_or_default();

    let enhanced_hls = attr
        .extended_asset_urls
        .map(|e| e.enhanced_hls)
        .filter(|s| !s.is_empty());
    let artwork_tmpl = attr.artwork.map(|a| a.url).filter(|s| !s.is_empty());
    let artwork_url = artwork_tmpl
        .as_ref()
        .map(|u| u.replace("{w}", "500").replace("{h}", "500"));
    let artwork_url_hires = artwork_tmpl
        .as_ref()
        .map(|u| u.replace("{w}", "1200").replace("{h}", "1200"));

    let album_artist = non_empty(Some(album_attr.artist_name));
    let release_date = non_empty(attr.release_date).or_else(|| non_empty(album_attr.release_date));
    let genre_names = if !attr.genre_names.is_empty() {
        attr.genre_names
    } else {
        album_attr.genre_names
    };

    Ok(SongInfo {
        id: item.id,
        name: attr.name,
        artist_name: attr.artist_name,
        album_name: attr.album_name,
        duration_ms: attr.duration_in_millis,
        audio_traits: attr.audio_traits,
        enhanced_hls,
        artwork_url,
        is_apple_digital_master: attr.is_apple_digital_master,
        preview_url: attr.previews.into_iter().map(|p| p.url).find(|u| !u.is_empty()),
        album_artist,
        track_number: attr.track_number,
        track_count: album_attr.track_count,
        disc_number: attr.disc_number,
        release_date,
        genre_names,
        composer_name: non_empty(attr.composer_name),
        isrc: non_empty(attr.isrc),
        copyright: non_empty(album_attr.copyright),
        record_label: non_empty(album_attr.record_label),
        artwork_url_hires,
        has_lyrics: attr.has_lyrics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rich_song_metadata_and_album_relationship() {
        let json = r#"{
            "data": [{
                "id": "123456",
                "attributes": {
                    "name": "Track One",
                    "artistName": "Feat. Artist",
                    "albumName": "Great Album",
                    "durationInMillis": 215000,
                    "trackNumber": 3,
                    "discNumber": 1,
                    "releaseDate": "2024-05-10",
                    "genreNames": ["Electronic", "Music"],
                    "composerName": "Composer Name",
                    "isrc": "USRC12345678",
                    "hasLyrics": true,
                    "audioTraits": ["lossless", "hi-res-lossless"],
                    "isAppleDigitalMaster": true,
                    "artwork": { "url": "https://example.com/{w}x{h}bb.jpg" },
                    "extendedAssetUrls": { "enhancedHls": "https://example.com/master.m3u8" }
                },
                "relationships": {
                    "albums": {
                        "data": [{
                            "attributes": {
                                "artistName": "Main Album Artist",
                                "trackCount": 12,
                                "copyright": "℗ 2024 Label",
                                "recordLabel": "Label Records"
                            }
                        }]
                    }
                }
            }]
        }"#;
        let parsed: ApiSongResp = serde_json::from_str(json).unwrap();
        let song = parse_song_resp(parsed, "us", "123456").unwrap();
        assert_eq!(song.album_artist.as_deref(), Some("Main Album Artist"));
        assert_eq!(song.track_number, Some(3));
        assert_eq!(song.track_count, Some(12));
        assert_eq!(song.disc_number, Some(1));
        assert_eq!(song.release_date.as_deref(), Some("2024-05-10"));
        assert_eq!(song.genre_names, vec!["Electronic", "Music"]);
        assert_eq!(song.composer_name.as_deref(), Some("Composer Name"));
        assert_eq!(song.isrc.as_deref(), Some("USRC12345678"));
        assert_eq!(song.copyright.as_deref(), Some("℗ 2024 Label"));
        assert_eq!(song.record_label.as_deref(), Some("Label Records"));
        assert_eq!(song.artwork_url.as_deref(), Some("https://example.com/500x500bb.jpg"));
        assert_eq!(song.artwork_url_hires.as_deref(), Some("https://example.com/1200x1200bb.jpg"));
        assert!(song.has_lyrics);
        assert!(song.has_hi_res());
    }
}
