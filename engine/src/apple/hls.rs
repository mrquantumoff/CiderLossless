use std::collections::HashMap;

use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::drm::CBCS_PREFETCH_KEY_URI;

#[derive(Debug, Error)]
pub enum HlsError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Invalid URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("No ALAC variant found in master playlist")]
    NoAlacVariant,
    #[error("CBCS media playlist has no segments or file URL")]
    NoSegments,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlacVariant {
    pub url: String,
    pub bandwidth: u32,
    pub average_bandwidth: u32,
    pub codecs: String,
    pub sample_rate: u32,
    pub bit_depth: u32,
    pub channels: u32,
}

impl AlacVariant {
    /// Approximate nominal bitrate in kbps from AVERAGE-BANDWIDTH (preferred) or BANDWIDTH.
    pub fn bitrate_kbps(&self) -> u32 {
        let bps = if self.average_bandwidth > 0 {
            self.average_bandwidth
        } else {
            self.bandwidth
        };
        bps / 1000
    }
}

#[derive(Debug, Clone)]
pub struct MasterPlaylist {
    pub variants: Vec<AlacVariant>,
}

#[derive(Debug, Clone)]
pub struct CbcsMediaPlaylist {
    pub file_url: String,
    pub key_uris: Vec<String>,
    #[allow(dead_code)]
    pub segment_durations: Vec<f64>,
}

impl MasterPlaylist {
    pub async fn fetch(http: &Client, master_url: &str) -> Result<Self, HlsError> {
        let body = http.get(master_url).send().await?.error_for_status()?.text().await?;
        let base = Url::parse(master_url)?;
        Ok(Self::parse(&base, &body))
    }

    pub fn parse(base: &Url, body: &str) -> Self {
        let group_re = Regex::new(r#"GROUP-ID="([^"]+)""#).unwrap();
        let sr_re = Regex::new(r"SAMPLE-RATE=(\d+)").unwrap();
        let bd_re = Regex::new(r"BIT-DEPTH=(\d+)").unwrap();
        let ch_re = Regex::new(r#"CHANNELS="(\d+)"#).unwrap();
        let bw_re = Regex::new(r"(?:^|,)BANDWIDTH=(\d+)").unwrap();
        let avg_bw_re = Regex::new(r"AVERAGE-BANDWIDTH=(\d+)").unwrap();
        let codecs_re = Regex::new(r#"CODECS="([^"]+)""#).unwrap();
        let audio_re = Regex::new(r#"AUDIO="([^"]+)""#).unwrap();

        // First pass: collect audio group attributes from #EXT-X-MEDIA lines.
        let mut group_info: HashMap<String, (u32, u32, u32)> = HashMap::new();
        for raw_line in body.lines() {
            let line = raw_line.trim();
            if !line.starts_with("#EXT-X-MEDIA:") {
                continue;
            }
            if let Some(cap) = group_re.captures(line) {
                let group_id = cap[1].to_string();
                let sr = sr_re.captures(line).and_then(|c| c[1].parse().ok()).unwrap_or(0);
                let bd = bd_re.captures(line).and_then(|c| c[1].parse().ok()).unwrap_or(0);
                let ch = ch_re.captures(line).and_then(|c| c[1].parse().ok()).unwrap_or(2);
                group_info.insert(group_id, (sr, bd, ch));
            }
        }

        // Second pass: parse #EXT-X-STREAM-INF + following URI line.
        let mut variants = Vec::new();
        let mut lines = body.lines().peekable();
        while let Some(raw_line) = lines.next() {
            let line = raw_line.trim();
            if !line.starts_with("#EXT-X-STREAM-INF:") {
                continue;
            }
            let attrs = &line["#EXT-X-STREAM-INF:".len()..];
            let bandwidth = bw_re.captures(attrs).and_then(|c| c[1].parse().ok()).unwrap_or(0);
            let average_bandwidth = avg_bw_re.captures(attrs).and_then(|c| c[1].parse().ok()).unwrap_or(0);
            let codecs = codecs_re.captures(attrs).map(|c| c[1].to_string()).unwrap_or_default();
            let audio_group = audio_re.captures(attrs).map(|c| c[1].to_string());

            let (mut sample_rate, mut bit_depth, mut channels) = audio_group
                .as_ref()
                .and_then(|g| group_info.get(g).copied())
                .unwrap_or((0, 0, 2));

            // Also check inline SAMPLE-RATE / BIT-DEPTH / AUDIO-ID on STREAM-INF or group name.
            if sample_rate == 0 {
                sample_rate = sr_re.captures(attrs).and_then(|c| c[1].parse().ok()).unwrap_or(0);
            }
            if bit_depth == 0 {
                bit_depth = bd_re.captures(attrs).and_then(|c| c[1].parse().ok()).unwrap_or(0);
            }
            if channels == 0 {
                channels = 2;
            }

            // Fallback: parse Apple's group-id convention like "audio-alac-stereo-96000-24"
            if (sample_rate == 0 || bit_depth == 0) && audio_group.is_some() {
                if let Some((sr, bd)) = parse_group_name_format(audio_group.as_deref().unwrap_or("")) {
                    if sample_rate == 0 {
                        sample_rate = sr;
                    }
                    if bit_depth == 0 {
                        bit_depth = bd;
                    }
                }
            }

            // Find the next non-empty, non-comment URI line.
            while let Some(next_line) = lines.next() {
                let uri = next_line.trim();
                if uri.is_empty() || uri.starts_with('#') {
                    continue;
                }
                if let Ok(resolved) = base.join(uri) {
                    variants.push(AlacVariant {
                        url: resolved.to_string(),
                        bandwidth,
                        average_bandwidth,
                        codecs,
                        sample_rate,
                        bit_depth,
                        channels,
                    });
                }
                break;
            }
        }

        Self { variants }
    }

    /// Selects the ALAC variant matching Adam's `SelectALAC(hiRes)` rules:
    /// highest bandwidth ALAC variant, capped at `<= 48000 Hz` unless `hi_res` is true.
    pub fn select_alac(&self, hi_res: bool) -> Result<AlacVariant, HlsError> {
        let mut best: Option<&AlacVariant> = None;
        let mut capped: Option<&AlacVariant> = None;

        for v in &self.variants {
            if !v.codecs.to_ascii_lowercase().contains("alac") {
                continue;
            }
            if best.is_none_or(|b| v.bandwidth > b.bandwidth) {
                best = Some(v);
            }
            if v.sample_rate > 0
                && v.sample_rate <= 48_000
                && capped.is_none_or(|c| v.bandwidth > c.bandwidth)
            {
                capped = Some(v);
            }
        }

        if !hi_res {
            if let Some(c) = capped {
                return Ok(c.clone());
            }
        }
        best.cloned().ok_or(HlsError::NoAlacVariant)
    }
}

fn parse_group_name_format(group: &str) -> Option<(u32, u32)> {
    let re = Regex::new(r"(\d{5,6})-(\d{2})").ok()?;
    let caps = re.captures(group)?;
    let sr = caps[1].parse().ok()?;
    let bd = caps[2].parse().ok()?;
    Some((sr, bd))
}

impl CbcsMediaPlaylist {
    pub async fn fetch(http: &Client, media_url: &str) -> Result<Self, HlsError> {
        let body = http.get(media_url).send().await?.error_for_status()?.text().await?;
        let base = Url::parse(media_url)?;
        Self::parse(&base, &body)
    }

    /// Parses a FairPlay CBCS media playlist, keeping only `streamingkeydelivery`
    /// (`skd://`) keys and extracting the single fMP4 file URL and per-segment keys.
    pub fn parse(base: &Url, body: &str) -> Result<Self, HlsError> {
        let uri_re = Regex::new(r#"URI="([^"]+)""#).unwrap();
        let extinf_re = Regex::new(r"^#EXTINF:([0-9.]+)").unwrap();

        let mut file_url: Option<String> = None;
        let mut key_uris: Vec<String> = Vec::new();
        let mut segment_durations: Vec<f64> = Vec::new();

        let mut pending_key: Option<String> = None;
        let mut pending_dur: f64 = 0.0;

        for raw_line in body.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with("#EXT-X-KEY:") {
                if line.contains("streamingkeydelivery") {
                    if let Some(cap) = uri_re.captures(line) {
                        pending_key = Some(cap[1].to_string());
                    }
                }
                continue;
            }
            if let Some(cap) = extinf_re.captures(line) {
                pending_dur = cap[1].parse::<f64>().unwrap_or(0.0);
                continue;
            }
            if line.starts_with('#') {
                continue;
            }
            // Segment URI line
            if file_url.is_none() {
                let resolved = base.join(line)?;
                file_url = Some(resolved.to_string());
            }
            key_uris.push(pending_key.take().unwrap_or_default());
            segment_durations.push(pending_dur);
            pending_dur = 0.0;
        }

        let file_url = file_url.ok_or(HlsError::NoSegments)?;
        Ok(Self {
            file_url,
            key_uris: upstream_key_uris(&key_uris),
            segment_durations,
        })
    }
}

/// Keeps the prefetch key until the first real content key, mirroring Adam's
/// `upstreamKeyURIs` so later unsupported key rotation tags are ignored.
pub fn upstream_key_uris(keys: &[String]) -> Vec<String> {
    let mut out = vec![String::new(); keys.len()];
    for (i, k) in keys.iter().enumerate() {
        out[i] = k.clone();
        if !k.is_empty() && !k.eq_ignore_ascii_case(CBCS_PREFETCH_KEY_URI) {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_alac_with_and_without_hires() {
        let body = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-alac-stereo-44100-16",NAME="ALAC 44.1",SAMPLE-RATE=44100,BIT-DEPTH=16,CHANNELS="2"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-alac-stereo-96000-24",NAME="ALAC 96",SAMPLE-RATE=96000,BIT-DEPTH=24,CHANNELS="2"
#EXT-X-STREAM-INF:BANDWIDTH=1050000,AVERAGE-BANDWIDTH=920000,CODECS="alac",AUDIO="audio-alac-stereo-44100-16"
alac44.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3800000,AVERAGE-BANDWIDTH=3400000,CODECS="alac",AUDIO="audio-alac-stereo-96000-24"
alac96.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=768000,CODECS="ec-3"
atmos.m3u8
"#;
        let base = Url::parse("https://cdn.apple.com/master/index.m3u8").unwrap();
        let master = MasterPlaylist::parse(&base, body);

        let std_alac = master.select_alac(false).unwrap();
        assert_eq!(std_alac.sample_rate, 44100);
        assert_eq!(std_alac.bit_depth, 16);
        assert_eq!(std_alac.bitrate_kbps(), 920);
        assert_eq!(std_alac.url, "https://cdn.apple.com/master/alac44.m3u8");

        let hires_alac = master.select_alac(true).unwrap();
        assert_eq!(hires_alac.sample_rate, 96000);
        assert_eq!(hires_alac.bit_depth, 24);
        assert_eq!(hires_alac.bitrate_kbps(), 3400);
    }

    #[test]
    fn parses_cbcs_media_playlist_and_filters_fairplay_keys() {
        let body = r#"#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-MAP:URI="track.mp4",BYTERANGE="1024@0"
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://itunes.apple.com/P000000000/s1/e1",KEYFORMAT="com.apple.streamingkeydelivery"
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="data:text/plain;base64,AAAA",KEYFORMAT="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"
#EXTINF:4.0,
#EXT-X-BYTERANGE:50000@1024
track.mp4
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://itunes.apple.com/P123456789/s1/e1",KEYFORMAT="com.apple.streamingkeydelivery"
#EXTINF:4.0,
#EXT-X-BYTERANGE:50000@51024
track.mp4
#EXTINF:4.0,
#EXT-X-BYTERANGE:50000@101024
track.mp4
"#;
        let base = Url::parse("https://cdn.apple.com/audio/alac.m3u8").unwrap();
        let media = CbcsMediaPlaylist::parse(&base, body).unwrap();
        assert_eq!(media.file_url, "https://cdn.apple.com/audio/track.mp4");
        assert_eq!(media.key_uris.len(), 3);
        assert_eq!(media.key_uris[0], CBCS_PREFETCH_KEY_URI);
        assert_eq!(media.key_uris[1], "skd://itunes.apple.com/P123456789/s1/e1");
        assert_eq!(media.key_uris[2], "");
    }
}
