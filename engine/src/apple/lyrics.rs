use quick_xml::events::attributes::Attribute;
use quick_xml::events::Event;
use quick_xml::Reader;
use serde::Deserialize;

use crate::apple::catalog::{CatalogClient, CatalogError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricLine {
    pub begin_ms: Option<u64>,
    pub end_ms: Option<u64>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackLyrics {
    pub synced: bool,
    /// The words are timed one by one, not only the lines.
    pub word_synced: bool,
    /// BCP 47 tag of the language they are in.
    pub language: Option<String>,
    pub lines: Vec<LyricLine>,
}

impl TrackLyrics {
    pub fn to_lrc(&self, title: &str, artist: &str, album: &str, duration_ms: u64) -> String {
        let mut out = String::new();
        if !title.trim().is_empty() {
            out.push_str(&format!("[ti:{}]\n", sanitize_tag_value(title)));
        }
        if !artist.trim().is_empty() {
            out.push_str(&format!("[ar:{}]\n", sanitize_tag_value(artist)));
        }
        if !album.trim().is_empty() {
            out.push_str(&format!("[al:{}]\n", sanitize_tag_value(album)));
        }
        if duration_ms > 0 {
            let total_secs = duration_ms / 1000;
            out.push_str(&format!("[length:{:02}:{:02}]\n", total_secs / 60, total_secs % 60));
        }
        if !out.is_empty() {
            out.push('\n');
        }

        let mut lines: Vec<(usize, &LyricLine)> = self.lines.iter().enumerate().collect();
        if self.synced {
            lines.sort_by_key(|(idx, l)| (l.begin_ms.unwrap_or(u64::MAX), *idx));
        }

        for (_, line) in lines {
            if let Some(ms) = line.begin_ms.filter(|_| self.synced) {
                let mins = ms / 60_000;
                let secs = (ms % 60_000) / 1000;
                let centis = (ms % 1000) / 10;
                out.push_str(&format!("[{mins:02}:{secs:02}.{centis:02}]{}\n", line.text));
            } else {
                out.push_str(&line.text);
                out.push('\n');
            }
        }
        out
    }

    /// The lines as LRC without any tags, or `None` when that would lose lines or change their order:
    /// readers skip lines without a time and sort the others by it.
    pub fn to_line_times(&self) -> Option<String> {
        let begins: Vec<u64> = self.lines.iter().map(|l| l.begin_ms).collect::<Option<_>>()?;
        (self.synced && begins.is_sorted()).then(|| self.to_lrc("", "", "", 0))
    }

    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&line.text);
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out
    }

    pub fn for_embedded_tag(&self, title: &str, artist: &str, album: &str, duration_ms: u64) -> String {
        if self.synced {
            self.to_lrc(title, artist, album, duration_ms)
        } else {
            self.to_plain_text()
        }
    }

    pub fn sidecar_extension(&self) -> &'static str {
        if self.synced {
            "lrc"
        } else {
            "txt"
        }
    }
}

fn sanitize_tag_value(s: &str) -> String {
    s.replace(['\r', '\n'], " ").trim().to_string()
}

#[derive(Deserialize)]
struct ApiLyricsResp {
    #[serde(default)]
    data: Vec<ApiLyricsItem>,
}

#[derive(Deserialize)]
struct ApiLyricsItem {
    #[serde(default)]
    attributes: ApiLyricsAttributes,
}

#[derive(Default, Deserialize)]
struct ApiLyricsAttributes {
    #[serde(default)]
    ttml: Option<String>,
}

pub async fn fetch_track_lyrics(
    catalog: &CatalogClient,
    storefront: &str,
    song_id: &str,
    language: &str,
    music_user_token: Option<&str>,
    override_dev_token: Option<&str>,
) -> Result<Option<TrackLyrics>, CatalogError> {
    let found = fetch_track_ttml(catalog, storefront, song_id, language, music_user_token, override_dev_token).await?;
    Ok(found.map(|(_, lyrics)| lyrics))
}

/// Fetches Apple Music lyrics for a song and the TTML they came from, preferring syllable-synced TTML and
/// falling back to line-synced / plain TTML lyrics.
pub async fn fetch_track_ttml(
    catalog: &CatalogClient,
    storefront: &str,
    song_id: &str,
    language: &str,
    music_user_token: Option<&str>,
    override_dev_token: Option<&str>,
) -> Result<Option<(String, TrackLyrics)>, CatalogError> {
    let endpoints = [
        format!("https://amp-api.music.apple.com/v1/catalog/{storefront}/songs/{song_id}/syllable-lyrics?l={language}"),
        format!("https://amp-api.music.apple.com/v1/catalog/{storefront}/songs/{song_id}/lyrics?l={language}"),
    ];

    for url in &endpoints {
        let resp = catalog.authorized_get(url, override_dev_token, music_user_token).await?;
        let status = resp.status().as_u16();
        if status == 404 {
            continue;
        }
        if !resp.status().is_success() {
            return Err(CatalogError::ApiStatus(status));
        }

        let parsed: ApiLyricsResp = resp.json().await?;
        let ttml = parsed.data.into_iter().filter_map(|item| item.attributes.ttml).find(|t| !t.trim().is_empty());

        if let Some(ttml) = ttml {
            if let Some(lyrics) = parse_ttml(&ttml) {
                return Ok(Some((ttml, lyrics)));
            }
        }
    }

    Ok(None)
}

#[derive(Default)]
struct PendingParagraph {
    begin_ms: Option<u64>,
    end_ms: Option<u64>,
    text: String,
}

pub fn parse_ttml(ttml: &str) -> Option<TrackLyrics> {
    let mut reader = Reader::from_str(ttml);
    // Preserve whitespace text nodes between adjacent <span> elements (e.g. `<span>word</span> <span>next</span>`).
    reader.config_mut().trim_text(false);

    let mut lines: Vec<LyricLine> = Vec::new();
    let mut head_depth: usize = 0;
    let mut body_depth: usize = 0;
    let mut current_p: Option<PendingParagraph> = None;
    let mut span_skip_stack: Vec<bool> = Vec::new();
    let mut force_unsynced = false;
    let mut language = None;
    let mut timed_words = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                let name = e.local_name();
                match name.as_ref() {
                    b"tt" => {
                        for attr in e.attributes().flatten() {
                            let Ok(v) = attr.unescape_value() else { continue };
                            match attr.key.local_name().as_ref() {
                                b"timing" if v.eq_ignore_ascii_case("none") => force_unsynced = true,
                                b"lang" if !v.is_empty() => language = Some(v.into_owned()),
                                _ => {}
                            }
                        }
                    }
                    b"head" => head_depth += 1,
                    b"body" if head_depth == 0 => body_depth += 1,
                    b"p" if head_depth == 0 && body_depth > 0 => {
                        let mut begin_ms = None;
                        let mut end_ms = None;
                        for attr in e.attributes().flatten() {
                            match attr.key.local_name().as_ref() {
                                b"begin" => {
                                    if let Ok(v) = attr.unescape_value() {
                                        begin_ms = parse_ttml_timestamp(&v);
                                    }
                                }
                                b"end" => {
                                    if let Ok(v) = attr.unescape_value() {
                                        end_ms = parse_ttml_timestamp(&v);
                                    }
                                }
                                _ => {}
                            }
                        }
                        span_skip_stack.clear();
                        current_p = Some(PendingParagraph { begin_ms, end_ms, text: String::new() });
                    }
                    b"span" if current_p.is_some() => {
                        let parent_skip = span_skip_stack.last().copied().unwrap_or(false);
                        let mut is_ignored_role = false;
                        for attr in e.attributes().flatten() {
                            timed_words |= attr.key.local_name().as_ref() == b"begin";
                            if attr.key.local_name().as_ref() == b"role" {
                                if let Ok(v) = attr.unescape_value() {
                                    if v == "x-translation" || v == "x-roman" {
                                        is_ignored_role = true;
                                    }
                                }
                            }
                        }
                        span_skip_stack.push(parent_skip || is_ignored_role);
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                if e.local_name().as_ref() == b"br" {
                    if let Some(ref mut p) = current_p {
                        if !span_skip_stack.last().copied().unwrap_or(false) {
                            p.text.push(' ');
                        }
                    }
                }
            }
            Ok(Event::Text(ref e)) => {
                if let Some(ref mut p) = current_p {
                    if !span_skip_stack.last().copied().unwrap_or(false) {
                        if let Ok(t) = e.unescape() {
                            p.text.push_str(&t);
                        }
                    }
                }
            }
            Ok(Event::CData(ref e)) => {
                if let Some(ref mut p) = current_p {
                    if !span_skip_stack.last().copied().unwrap_or(false) {
                        if let Ok(t) = std::str::from_utf8(e.as_ref()) {
                            p.text.push_str(t);
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let name = e.local_name();
                match name.as_ref() {
                    b"head" => head_depth = head_depth.saturating_sub(1),
                    b"body" if head_depth == 0 => body_depth = body_depth.saturating_sub(1),
                    b"span" if current_p.is_some() => {
                        span_skip_stack.pop();
                    }
                    b"p" => {
                        if let Some(p) = current_p.take() {
                            let normalized = normalize_line_whitespace(&p.text);
                            if !normalized.is_empty() {
                                lines.push(LyricLine { begin_ms: p.begin_ms, end_ms: p.end_ms, text: normalized });
                            }
                        }
                        span_skip_stack.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
    }

    if lines.is_empty() {
        return None;
    }

    let synced = !force_unsynced && lines.iter().any(|l| l.begin_ms.is_some());
    Some(TrackLyrics { synced, word_synced: synced && timed_words, language, lines })
}

/// Whether the lyrics say which of two singers sings each line, as `ttm:agent` `v1` and `v2`.
pub fn names_singers(ttml: &str) -> bool {
    let mut reader = Reader::from_str(ttml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"p" => {
                let second = |a: Attribute| a.key.local_name().as_ref() == b"agent" && a.value.as_ref() == b"v2";
                if e.attributes().flatten().any(second) {
                    return true;
                }
            }
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
    }
}

fn normalize_line_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parses TTML timestamps (`HH:MM:SS.fff`, `MM:SS.fff`, `SS.fff`, `12.34s`, `1234ms`) into ms.
pub fn parse_ttml_timestamp(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(ms_str) = s.strip_suffix("ms") {
        let val = ms_str.trim().parse::<f64>().ok()?;
        return (val >= 0.0).then(|| val.round() as u64);
    }
    if let Some(sec_str) = s.strip_suffix('s') {
        let val = sec_str.trim().parse::<f64>().ok()?;
        return (val >= 0.0).then(|| (val * 1000.0).round() as u64);
    }

    let parts: Vec<&str> = s.split(':').collect();
    match parts.as_slice() {
        [sec] => parse_seconds_ms(sec),
        [min, sec] => {
            let m = min.parse::<u64>().ok()?;
            let s_ms = parse_seconds_ms(sec)?;
            Some(m.saturating_mul(60_000).saturating_add(s_ms))
        }
        [hour, min, sec] => {
            let h = hour.parse::<u64>().ok()?;
            let m = min.parse::<u64>().ok()?;
            let s_ms = parse_seconds_ms(sec)?;
            Some(h.saturating_mul(3_600_000).saturating_add(m.saturating_mul(60_000)).saturating_add(s_ms))
        }
        _ => None,
    }
}

fn parse_seconds_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some((whole_str, frac_str)) = s.split_once('.') {
        let whole = whole_str.parse::<u64>().ok()?;
        let frac_ms = match frac_str.len() {
            0 => 0,
            1 => frac_str.parse::<u64>().ok()? * 100,
            2 => frac_str.parse::<u64>().ok()? * 10,
            _ => frac_str[..3].parse::<u64>().ok()?,
        };
        Some(whole.saturating_mul(1000).saturating_add(frac_ms))
    } else {
        let whole = s.parse::<u64>().ok()?;
        Some(whole.saturating_mul(1000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ttml_timestamp_formats() {
        assert_eq!(parse_ttml_timestamp("01:02:03.450"), Some(3_723_450));
        assert_eq!(parse_ttml_timestamp("02:15.5"), Some(135_500));
        assert_eq!(parse_ttml_timestamp("02:15.05"), Some(135_050));
        assert_eq!(parse_ttml_timestamp("45.123"), Some(45_123));
        assert_eq!(parse_ttml_timestamp("12.345s"), Some(12_345));
        assert_eq!(parse_ttml_timestamp("987ms"), Some(987));
        assert_eq!(parse_ttml_timestamp("invalid"), None);
    }

    #[test]
    fn parses_syllable_ttml_preserving_spaces_and_skipping_translations() {
        let ttml = r#"<?xml version="1.0" encoding="UTF-8"?>
<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata" xmlns:itunes="http://music.apple.com/lyric-ttml-internal" itunes:timing="Word">
  <head>
    <metadata><ttm:title>Ignored Head Text</ttm:title></metadata>
  </head>
  <body>
    <div>
      <p begin="00:12.340" end="00:15.000"><span begin="00:12.340" end="00:12.800">Hel</span><span begin="00:12.800" end="00:13.200">lo</span> <span begin="00:13.300" end="00:14.100">world &amp; sky</span><span ttm:role="x-translation">Hola mundo</span><span ttm:role="x-roman"><span>he-lo</span></span></p>
      <p begin="00:16.000" end="00:18.500"><span begin="00:16.000" end="00:17.000">Sing</span> <span ttm:role="x-bg"><span begin="00:17.100" end="00:18.000">(oh yeah)</span></span></p>
    </div>
  </body>
</tt>"#;

        let parsed = parse_ttml(ttml).unwrap();
        assert!(parsed.synced && parsed.word_synced);
        assert_eq!(parsed.lines.len(), 2);
        assert_eq!(parsed.lines[0].begin_ms, Some(12_340));
        assert_eq!(parsed.lines[0].text, "Hello world & sky");
        assert_eq!(parsed.lines[1].begin_ms, Some(16_000));
        assert_eq!(parsed.lines[1].text, "Sing (oh yeah)");

        let lrc = parsed.to_lrc("Song", "Artist", "Album", 195_000);
        assert!(lrc.contains("[ti:Song]\n"));
        assert!(lrc.contains("[ar:Artist]\n"));
        assert!(lrc.contains("[al:Album]\n"));
        assert!(lrc.contains("[length:03:15]\n"));
        assert!(lrc.contains("[00:12.34]Hello world & sky\n"));
        assert!(lrc.contains("[00:16.00]Sing (oh yeah)\n"));
        assert_eq!(parsed.sidecar_extension(), "lrc");
    }

    #[test]
    fn tells_whether_lyrics_name_a_second_singer() {
        let ttml = |agent: &str| {
            format!(
                r#"<tt xmlns:ttm="m"><head><ttm:agent xml:id="v1"/><ttm:agent xml:id="v2"/></head><body><p ttm:agent="v1">a</p><p ttm:agent="{agent}">b</p></body></tt>"#
            )
        };
        assert!(names_singers(&ttml("v2")));
        // Everyone together is not a second singer.
        assert!(!names_singers(&ttml("v1000")));
        assert!(!names_singers("<tt><body><p>a</p></body></tt>"));
    }

    #[test]
    fn parses_line_synced_and_unsynced_ttml() {
        let line_synced = r#"<tt><body><div><p begin="1.250" end="4.0">First line</p><p begin="01:05.090" end="01:08.0">Second line</p></div></body></tt>"#;
        let parsed = parse_ttml(line_synced).unwrap();
        assert!(parsed.synced && !parsed.word_synced);
        assert_eq!(parsed.to_line_times().unwrap(), "[00:01.25]First line\n[01:05.09]Second line\n");
        for incomplete in [line_synced.replace("begin=\"1.250\"", ""), line_synced.replace("1.250", "2:00")] {
            assert_eq!(parse_ttml(&incomplete).unwrap().to_line_times(), None);
        }
        let lrc = parsed.to_lrc("T", "A", "B", 70_000);
        assert!(lrc.contains("[00:01.25]First line\n"));
        assert!(lrc.contains("[01:05.09]Second line\n"));

        let unsynced = r#"<tt xmlns:itunes="http://music.apple.com/lyric-ttml-internal" itunes:timing="None" xml:lang="uk"><body><div><p>Plain line one</p><p>Plain line two</p></div></body></tt>"#;
        let parsed = parse_ttml(unsynced).unwrap();
        assert!(!parsed.synced);
        assert_eq!(parsed.language.as_deref(), Some("uk"));
        assert_eq!(parsed.sidecar_extension(), "txt");
        assert_eq!(parsed.to_plain_text(), "Plain line one\nPlain line two\n");
    }
}
