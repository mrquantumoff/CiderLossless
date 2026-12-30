use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::{stream, StreamExt, TryStreamExt};
use serde::Deserialize;
use thiserror::Error;
use url::Url;

use crate::apple::catalog::{CatalogClient, CatalogError};
use crate::download_index::IndexEntry;

/// How many pages of one list, and how many playlists, are fetched at a time.
pub const PARALLEL_FETCHES: usize = 8;
const PAGE_SIZE: usize = 100;

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("Apple Music user token is missing — sign in again or retry from Cider")]
    AuthRequired,
    #[error("Apple Music catalog error: {0}")]
    Catalog(#[from] CatalogError),
    #[error("Apple Music library API returned status {0}")]
    ApiStatus(u16),
    #[error("Library scan cancelled")]
    Cancelled,
    #[error("Invalid Apple Music library response: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    InvalidInput(String),
    #[error("Apple Music only listed part of the library")]
    Incomplete,
}

impl From<reqwest::Error> for LibraryError {
    fn from(err: reqwest::Error) -> Self {
        Self::Catalog(CatalogError::Http(err))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTrack {
    pub track_id: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LibraryPlaylist {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanResult {
    pub tracks: Vec<ResolvedTrack>,
    pub skipped_unmatched: usize,
    pub known: KnownSongs,
}

/// Every way to recognise the songs of a library or playlist among the downloads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KnownSongs {
    pub ids: HashSet<String>,
    /// The same recording can be in the library under another ID, for example from a re-released album.
    isrcs: HashSet<String>,
    /// Titles and artists of songs that aren't on Apple Music, or no longer are under the same ID.
    unmatched: HashSet<(String, String)>,
    /// Apple Music listed fewer songs or playlists than it says there are.
    pub incomplete: bool,
}

impl KnownSongs {
    fn note(&mut self, item: &ApiMediaItem) {
        if item.item_type.contains("music-video") {
            return;
        }
        let catalog = item.relationships.as_ref().and_then(|r| r.catalog.as_ref()).and_then(|c| c.data.first());
        let isrcs = [item.attributes.isrc.as_deref(), catalog.and_then(|c| c.attributes.isrc.as_deref())];
        self.isrcs.extend(isrcs.into_iter().flatten().map(str::to_ascii_uppercase));
        self.ids.extend(resolve_item(item).map(|track| track.track_id));
        self.ids.extend(
            [Some(&item.id), catalog.map(|c| &c.id)].into_iter().flatten().filter(|id| !id.is_empty()).cloned(),
        );
        // Apple still lists songs whose ID it retired, but not which song has replaced them.
        if catalog.is_none() {
            let ApiMediaAttributes { name, artist_name, .. } = &item.attributes;
            self.unmatched.extend(title_and_artist(name.as_deref(), artist_name.as_deref()));
        }
    }

    pub fn merge(&mut self, other: Self) {
        self.ids.extend(other.ids);
        self.isrcs.extend(other.isrcs);
        self.unmatched.extend(other.unmatched);
        self.incomplete |= other.incomplete;
    }

    pub fn has(&self, id: &str, entry: &IndexEntry) -> bool {
        self.ids.contains(id)
            || entry.aliases.iter().any(|a| self.ids.contains(a))
            || entry.isrc.as_deref().is_some_and(|isrc| self.isrcs.contains(&isrc.to_ascii_uppercase()))
            || title_and_artist(entry.title.as_deref(), entry.artist.as_deref())
                .is_some_and(|song| self.unmatched.contains(&song))
    }
}

impl From<HashSet<String>> for KnownSongs {
    fn from(ids: HashSet<String>) -> Self {
        Self { ids, ..Self::default() }
    }
}

fn title_and_artist(title: Option<&str>, artist: Option<&str>) -> Option<(String, String)> {
    let clean = |s: &str| s.trim().to_lowercase();
    Some((clean(title?), clean(artist?)))
}

#[derive(Deserialize)]
struct ApiPageResp {
    #[serde(default)]
    data: Vec<ApiMediaItem>,
    #[serde(default)]
    next: Option<String>,
    #[serde(default)]
    meta: Option<ApiPageMeta>,
}

impl ApiPageResp {
    fn total(&self) -> Option<usize> {
        self.meta.as_ref()?.total
    }

    fn next_url(&self, include_catalog: bool, language: &str) -> Option<String> {
        normalize_next_url(self.next.as_deref()?, include_catalog, language)
    }
}

#[derive(Deserialize)]
struct ApiPageMeta {
    #[serde(default)]
    total: Option<usize>,
}

#[derive(Deserialize)]
struct ApiMediaItem {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    item_type: String,
    #[serde(default)]
    attributes: ApiMediaAttributes,
    #[serde(default)]
    relationships: Option<ApiMediaRelationships>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiMediaAttributes {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    album_name: Option<String>,
    #[serde(default)]
    isrc: Option<String>,
    #[serde(default)]
    play_params: Option<ApiPlayParams>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiPlayParams {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    catalog_id: Option<String>,
}

#[derive(Default, Deserialize)]
struct ApiMediaRelationships {
    #[serde(default)]
    catalog: Option<ApiCatalogRel>,
}

#[derive(Default, Deserialize)]
struct ApiCatalogRel {
    #[serde(default)]
    data: Vec<ApiCatalogRef>,
}

#[derive(Deserialize)]
struct ApiCatalogRef {
    #[serde(default)]
    id: String,
    #[serde(default)]
    attributes: ApiMediaAttributes,
}

pub async fn fetch_library_songs(
    catalog: &CatalogClient,
    music_user_token: &str,
    override_dev_token: Option<&str>,
    language: &str,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(usize, Option<usize>) + Send,
) -> Result<ScanResult, LibraryError> {
    if music_user_token.trim().is_empty() {
        return Err(LibraryError::AuthRequired);
    }
    let start_url =
        format!("https://amp-api.music.apple.com/v1/me/library/songs?limit=100&include=catalog&l={language}");
    fetch_paginated_tracks(
        catalog,
        &start_url,
        Some(music_user_token),
        override_dev_token,
        true,
        language,
        cancel,
        &mut on_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn fetch_album_tracks(
    catalog: &CatalogClient,
    storefront: &str,
    album_id: &str,
    is_library: bool,
    music_user_token: Option<&str>,
    override_dev_token: Option<&str>,
    language: &str,
    cancel: &AtomicBool,
) -> Result<ScanResult, LibraryError> {
    let album_id = album_id.trim();
    if album_id.is_empty() {
        return Err(LibraryError::InvalidInput("album_id is required".into()));
    }
    if is_library && music_user_token.map(str::trim).unwrap_or("").is_empty() {
        return Err(LibraryError::AuthRequired);
    }
    let start_url = if is_library {
        format!(
            "https://amp-api.music.apple.com/v1/me/library/albums/{album_id}/tracks?limit=100&include=catalog&l={language}"
        )
    } else {
        format!(
            "https://amp-api.music.apple.com/v1/catalog/{storefront}/albums/{album_id}/tracks?limit=100&l={language}"
        )
    };
    fetch_paginated_tracks(
        catalog,
        &start_url,
        music_user_token,
        override_dev_token,
        is_library,
        language,
        cancel,
        &mut |_, _| {},
    )
    .await
}

/// The library's playlists, and whether that is all of them.
pub async fn fetch_library_playlists(
    catalog: &CatalogClient,
    music_user_token: &str,
    override_dev_token: Option<&str>,
    language: &str,
    cancel: &AtomicBool,
) -> Result<(Vec<LibraryPlaylist>, bool), LibraryError> {
    if music_user_token.trim().is_empty() {
        return Err(LibraryError::AuthRequired);
    }
    let start_url = format!("https://amp-api.music.apple.com/v1/me/library/playlists?limit=100&l={language}");
    let mut seen_ids = HashSet::new();
    let mut playlists = Vec::new();
    let auth = Auth { music_user_token: Some(music_user_token), override_dev_token };
    let all = fetch_pages(catalog, start_url, auth, false, language, cancel, |page| {
        for item in page.data {
            let id = item.id.trim().to_string();
            if id.is_empty() || !seen_ids.insert(id.clone()) {
                continue;
            }
            let name = item
                .attributes
                .name
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| id.clone());
            playlists.push(LibraryPlaylist { id, name });
        }
    })
    .await?;

    Ok((playlists, all == Some(true)))
}

#[allow(clippy::too_many_arguments)]
pub async fn fetch_playlist_tracks(
    catalog: &CatalogClient,
    storefront: &str,
    playlist_id: &str,
    is_library: bool,
    music_user_token: Option<&str>,
    override_dev_token: Option<&str>,
    language: &str,
    cancel: &AtomicBool,
) -> Result<ScanResult, LibraryError> {
    let playlist_id = playlist_id.trim();
    if playlist_id.is_empty() {
        return Err(LibraryError::InvalidInput("playlist_id is required".into()));
    }
    if is_library && music_user_token.map(str::trim).unwrap_or("").is_empty() {
        return Err(LibraryError::AuthRequired);
    }
    let start_url = if is_library {
        format!(
            "https://amp-api.music.apple.com/v1/me/library/playlists/{playlist_id}/tracks?limit=100&include=catalog&l={language}"
        )
    } else {
        format!(
            "https://amp-api.music.apple.com/v1/catalog/{storefront}/playlists/{playlist_id}/tracks?limit=100&l={language}"
        )
    };
    match fetch_paginated_tracks(
        catalog,
        &start_url,
        music_user_token,
        override_dev_token,
        is_library,
        language,
        cancel,
        &mut |_, _| {},
    )
    .await
    {
        // Apple Music returns 404 on `/tracks` for an existing but empty library playlist.
        // Verify the playlist resource itself exists before treating it as empty.
        Err(LibraryError::ApiStatus(404)) if is_library => {
            let check_url =
                format!("https://amp-api.music.apple.com/v1/me/library/playlists/{playlist_id}?l={language}");
            let resp = catalog.authorized_get(&check_url, override_dev_token, music_user_token).await?;
            if resp.status().is_success() {
                Ok(ScanResult::default())
            } else {
                Err(LibraryError::ApiStatus(resp.status().as_u16()))
            }
        }
        other => other,
    }
}

pub async fn resolve_library_song(
    catalog: &CatalogClient,
    library_song_id: &str,
    music_user_token: &str,
    override_dev_token: Option<&str>,
    language: &str,
) -> Result<Option<ResolvedTrack>, LibraryError> {
    if music_user_token.trim().is_empty() {
        return Err(LibraryError::AuthRequired);
    }
    let url =
        format!("https://amp-api.music.apple.com/v1/me/library/songs/{library_song_id}?include=catalog&l={language}");
    let resp = catalog.authorized_get(&url, override_dev_token, Some(music_user_token)).await?;
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        return Err(LibraryError::ApiStatus(status));
    }
    let page: ApiPageResp = resp.json().await?;
    Ok(page.data.into_iter().next().and_then(|item| resolve_item(&item)))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_paginated_tracks(
    catalog: &CatalogClient,
    start_url: &str,
    music_user_token: Option<&str>,
    override_dev_token: Option<&str>,
    include_catalog: bool,
    language: &str,
    cancel: &AtomicBool,
    on_progress: &mut (dyn FnMut(usize, Option<usize>) + Send),
) -> Result<ScanResult, LibraryError> {
    let mut seen_ids = HashSet::new();
    let mut tracks = Vec::new();
    let mut skipped_unmatched = 0usize;
    let mut total_hint: Option<usize> = None;
    let mut known = KnownSongs::default();

    let auth = Auth { music_user_token, override_dev_token };
    let all = fetch_pages(catalog, start_url.to_string(), auth, include_catalog, language, cancel, |page| {
        total_hint = total_hint.or(page.total());
        for item in &page.data {
            known.note(item);
            match resolve_item(item) {
                Some(t) => {
                    if seen_ids.insert(t.track_id.clone()) {
                        tracks.push(t);
                    }
                }
                None => skipped_unmatched += 1,
            }
        }
        on_progress(tracks.len(), total_hint);
    })
    .await?;

    // Only catalog playlists and albums come without a length.
    known.incomplete = !all.unwrap_or(!include_catalog);
    Ok(ScanResult { tracks, skipped_unmatched, known })
}

#[derive(Clone, Copy)]
struct Auth<'a> {
    music_user_token: Option<&'a str>,
    override_dev_token: Option<&'a str>,
}

/// Passes every page of a list to `on_page`, in order. The first page tells how long the list is,
/// so that the others can be fetched at the same time. Returns whether that was the whole list, if
/// its length is known.
async fn fetch_pages(
    catalog: &CatalogClient,
    start_url: String,
    auth: Auth<'_>,
    include_catalog: bool,
    language: &str,
    cancel: &AtomicBool,
    mut on_page: impl FnMut(ApiPageResp) + Send,
) -> Result<Option<bool>, LibraryError> {
    let mut listed = 0;
    let mut on_page = |page: ApiPageResp| {
        listed += page.data.len();
        on_page(page);
    };
    let first = fetch_page(catalog, start_url, auth, cancel).await?;
    let total = first.total();
    let mut next = first.next_url(include_catalog, language);
    let rest = next.as_deref().map(|next| following_pages(next, total)).unwrap_or_default();
    let mut seen_urls: HashSet<String> = rest.iter().cloned().collect();
    on_page(first);

    let fetches: Vec<_> = rest.into_iter().map(|url| fetch_page(catalog, url, auth, cancel)).collect();
    let mut pages = stream::iter(fetches).buffered(PARALLEL_FETCHES);
    while let Some(page) = pages.try_next().await? {
        next = page.next_url(include_catalog, language);
        on_page(page);
    }
    // Lists that don't tell their length, or that have grown since.
    while let Some(url) = next.filter(|url| seen_urls.insert(url.clone())) {
        let page = fetch_page(catalog, url, auth, cancel).await?;
        next = page.next_url(include_catalog, language);
        on_page(page);
    }
    Ok(total.map(|total| listed >= total))
}

async fn fetch_page(
    catalog: &CatalogClient,
    url: String,
    auth: Auth<'_>,
    cancel: &AtomicBool,
) -> Result<ApiPageResp, LibraryError> {
    if cancel.load(Ordering::SeqCst) {
        return Err(LibraryError::Cancelled);
    }
    let resp = catalog.authorized_get(&url, auth.override_dev_token, auth.music_user_token).await?;
    if !resp.status().is_success() {
        return Err(LibraryError::ApiStatus(resp.status().as_u16()));
    }
    Ok(resp.json().await?)
}

/// The URLs of all pages from the second one, `next`. Empty if they can't be told in advance.
fn following_pages(next: &str, total: Option<usize>) -> Vec<String> {
    let (Ok(url), Some(total)) = (Url::parse(next), total) else { return Vec::new() };
    let offset = url.query_pairs().find(|(k, _)| k == "offset").and_then(|(_, v)| v.parse().ok());
    let Some(step) = offset.filter(|step| (1..=PAGE_SIZE).contains(step)) else { return Vec::new() };
    let at = |offset: usize| {
        let mut page = url.clone();
        let others = url.query_pairs().filter(|(k, _)| k != "offset");
        page.query_pairs_mut().clear().extend_pairs(others).append_pair("offset", &offset.to_string());
        page.into()
    };
    (step..total).step_by(step).map(at).collect()
}

fn resolve_item(item: &ApiMediaItem) -> Option<ResolvedTrack> {
    if item.item_type.contains("music-video") {
        return None;
    }

    let play_catalog_id =
        item.attributes.play_params.as_ref().and_then(|p| p.catalog_id.as_deref()).filter(|id| is_catalog_id(id));

    let rel_catalog_id = item
        .relationships
        .as_ref()
        .and_then(|r| r.catalog.as_ref())
        .and_then(|c| c.data.first())
        .map(|d| d.id.as_str())
        .filter(|id| is_catalog_id(id));

    let direct_id = if item.item_type == "library-songs" {
        None
    } else {
        item.attributes
            .play_params
            .as_ref()
            .and_then(|p| p.id.as_deref())
            .filter(|id| is_catalog_id(id))
            .or_else(|| Some(item.id.as_str()).filter(|id| is_catalog_id(id)))
    };

    let catalog_id = play_catalog_id.or(rel_catalog_id).or(direct_id)?;

    Some(ResolvedTrack {
        track_id: catalog_id.to_string(),
        title: item.attributes.name.clone().filter(|s| !s.trim().is_empty()),
        artist: item.attributes.artist_name.clone().filter(|s| !s.trim().is_empty()),
        album: item.attributes.album_name.clone().filter(|s| !s.trim().is_empty()),
    })
}

fn is_catalog_id(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty() && !trimmed.starts_with("i.")
}

fn normalize_next_url(next: &str, include_catalog: bool, language: &str) -> Option<String> {
    let next = next.trim();
    if next.is_empty() {
        return None;
    }
    let base = Url::parse("https://amp-api.music.apple.com").ok()?;
    let mut url = base.join(next).ok()?;
    let pairs: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    let has_include = pairs.iter().any(|(k, _)| k == "include");
    let has_l = pairs.iter().any(|(k, _)| k == "l");
    let has_limit = pairs.iter().any(|(k, _)| k == "limit");

    {
        let mut qp = url.query_pairs_mut();
        if include_catalog && !has_include {
            qp.append_pair("include", "catalog");
        }
        if !has_l && !language.is_empty() {
            qp.append_pair("l", language);
        }
        if !has_limit {
            qp.append_pair("limit", "100");
        }
    }
    Some(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_library_items_dedups_and_skips_unmatched() {
        let json = r#"{
            "meta": { "total": 4 },
            "next": "/v1/me/library/songs?offset=100",
            "data": [
                {
                    "id": "i.abc1",
                    "type": "library-songs",
                    "attributes": {
                        "name": "Song A",
                        "artistName": "Artist A",
                        "albumName": "Album A",
                        "playParams": { "id": "i.abc1", "catalogId": "111222" }
                    }
                },
                {
                    "id": "i.abc2",
                    "type": "library-songs",
                    "attributes": {
                        "name": "Song B",
                        "artistName": "Artist B",
                        "albumName": "Album B",
                        "playParams": { "id": "i.abc2" }
                    },
                    "relationships": {
                        "catalog": { "data": [{ "id": "333444", "type": "songs", "attributes": { "isrc": "usaaa0000001" } }] }
                    }
                },
                {
                    "id": "i.abc3",
                    "type": "library-songs",
                    "attributes": {
                        "name": "Song A Duplicate",
                        "playParams": { "id": "i.abc3", "catalogId": "111222" }
                    }
                },
                {
                    "id": "i.upload",
                    "type": "library-songs",
                    "attributes": {
                        "name": "Personal Upload",
                        "artistName": "Me",
                        "playParams": { "id": "i.upload" }
                    }
                },
                {
                    "id": "999888",
                    "type": "songs",
                    "attributes": {
                        "name": "Catalog Song"
                    }
                },
                {
                    "id": "i.retired",
                    "type": "library-songs",
                    "attributes": {
                        "name": "Retired",
                        "artistName": "Me",
                        "playParams": { "id": "i.retired", "catalogId": "555" }
                    },
                    "relationships": { "catalog": { "data": [] } }
                }
            ]
        }"#;

        let page: ApiPageResp = serde_json::from_str(json).unwrap();
        let mut seen = HashSet::new();
        let mut resolved = Vec::new();
        let mut skipped = 0usize;
        for item in &page.data {
            match resolve_item(item) {
                Some(t) => {
                    if seen.insert(t.track_id.clone()) {
                        resolved.push(t);
                    }
                }
                None => skipped += 1,
            }
        }

        assert_eq!(resolved.len(), 4);
        assert_eq!(resolved[0].track_id, "111222");
        assert_eq!(resolved[0].title.as_deref(), Some("Song A"));
        assert_eq!(resolved[1].track_id, "333444");
        assert_eq!(resolved[2].track_id, "999888");
        assert_eq!(skipped, 1);

        let mut known = KnownSongs::default();
        page.data.iter().for_each(|item| known.note(item));
        let entry = |title: &str, isrc: Option<&str>, aliases: &[&str]| IndexEntry {
            title: Some(title.into()),
            artist: Some("me".into()),
            isrc: isrc.map(String::from),
            aliases: aliases.iter().map(|a| a.to_string()).collect(),
            ..Default::default()
        };
        assert!(known.has("111222", &entry("Song A", None, &[])));
        assert!(known.has("7", &entry("Song A", None, &["999888"])));
        assert!(known.has("7", &entry("Song B (Reissue)", Some("USAAA0000001"), &[])));
        assert!(known.has("7", &entry("personal upload", None, &[])));
        // Downloaded under the ID that Apple has given the song since.
        assert!(known.has("7", &entry("Retired", None, &[])));
        assert!(known.has("7", &entry("Renamed", None, &["i.retired"])));
        assert!(!known.has("7", &entry("Song B", Some("USAAA0000002"), &["8"])));

        let next = normalize_next_url(page.next.as_deref().unwrap(), true, "en-US").unwrap();
        assert!(next.starts_with("https://amp-api.music.apple.com/v1/me/library/songs?"));
        assert!(next.contains("offset=100"));
        assert!(next.contains("include=catalog"));
        assert!(next.contains("l=en-US"));
        assert!(next.contains("limit=100"));
    }

    #[test]
    fn tells_the_other_pages_from_the_second_one() {
        let next = "https://amp-api.music.apple.com/v1/me/library/songs?offset=100&include=catalog&limit=100";
        let page = |offset| {
            format!("https://amp-api.music.apple.com/v1/me/library/songs?include=catalog&limit=100&offset={offset}")
        };
        assert_eq!(following_pages(next, Some(301)), [page(100), page(200), page(300)]);
        assert_eq!(following_pages(next, Some(300)), [page(100), page(200)]);
        assert_eq!(following_pages(next, None), Vec::<String>::new());
        assert_eq!(following_pages(&page(500), Some(900)), Vec::<String>::new());
        assert_eq!(following_pages("https://amp-api.music.apple.com/v1/x?cursor=abc", Some(900)), Vec::<String>::new());
    }
}
