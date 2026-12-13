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
struct ApiSongData {
    id: String,
    attributes: ApiSongAttributes,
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

    pub async fn fetch_song(
        &self,
        storefront: &str,
        song_id: &str,
        language: &str,
        override_token: Option<&str>,
    ) -> Result<SongInfo, CatalogError> {
        let token = match override_token {
            Some(t) if !t.is_empty() => t.trim_start_matches("Bearer ").to_string(),
            _ => self.developer_token().await?,
        };

        let url = format!(
            "https://amp-api.music.apple.com/v1/catalog/{storefront}/songs/{song_id}?include=albums,artists&extend=extendedAssetUrls&l={language}"
        );

        let resp = self
            .http
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Origin", "https://music.apple.com")
            .send()
            .await?;

        if !resp.status().is_success() {
            // Invalidate cached token on 401 so next call re-scrapes.
            if resp.status().as_u16() == 401 && override_token.is_none() {
                *self.token_cache.write().await = None;
            }
            return Err(CatalogError::ApiStatus(resp.status().as_u16()));
        }

        let parsed: ApiSongResp = resp.json().await?;
        let item = parsed.data.into_iter().next().ok_or_else(|| CatalogError::NotFound {
            storefront: storefront.to_string(),
            id: song_id.to_string(),
        })?;

        let attr = item.attributes;
        let enhanced_hls = attr
            .extended_asset_urls
            .map(|e| e.enhanced_hls)
            .filter(|s| !s.is_empty());
        let artwork_url = attr
            .artwork
            .map(|a| a.url.replace("{w}", "500").replace("{h}", "500"))
            .filter(|s| !s.is_empty());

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
        })
    }
}
