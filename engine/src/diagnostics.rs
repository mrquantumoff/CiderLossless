//! A report for bug threads: versions, state and recent log lines, with account details removed.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use tracing_subscriber::EnvFilter;

use crate::server::AppState;

const MAX_LOG_LINES: usize = 150;

static RECENT: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// Writes log events to stdout and keeps the last ones for [`report`].
struct LogTee;

impl Write for LogTee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        recent.extend(String::from_utf8_lossy(buf).lines().map(str::to_string));
        let excess = recent.len().saturating_sub(MAX_LOG_LINES);
        recent.drain(..excess);
        drop(recent);
        io::stdout().write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()
    }
}

pub fn init_logging() {
    tracing_subscriber::fmt()
        .with_ansi(io::stdout().is_terminal())
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,cider_lossless_engine=debug")),
        )
        .with_writer(|| LogTee)
        .init();
}

/// On Windows the log file also has the DRM library's own messages, which matter most there.
#[cfg(windows)]
fn recent_log() -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let tail = || -> io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(crate::winlog::log_path())?;
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(64 * 1024)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let text = String::from_utf8_lossy(&tail().unwrap_or_default()).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(MAX_LOG_LINES)..].iter().map(|l| l.to_string()).collect()
}

#[cfg(not(windows))]
fn recent_log() -> Vec<String> {
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
}

/// Removes what could identify the user or their account: `private` strings, the home folder,
/// email addresses, URL queries and anything long enough to be a token.
fn redact(text: &str, home: Option<&str>, private: &[&str]) -> String {
    static PATTERNS: LazyLock<[(Regex, &str); 4]> = LazyLock::new(|| {
        [
            (r"\x1b\[[0-9;]*m", ""),
            (r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}", "<email>"),
            (r"(https?://[^\s?]+)\?\S+", "$1?<query>"),
            (r"[A-Za-z0-9_+=.-]{40,}", "<token>"),
        ]
        .map(|(pattern, with)| (Regex::new(pattern).expect("valid pattern"), with))
    });
    let mut out = text.to_string();
    for secret in private.iter().filter(|s| s.len() > 2) {
        out = out.replace(secret, "<account>");
    }
    if let Some(home) = home.filter(|h| h.len() > 1) {
        // Debug output doubles the backslashes of Windows paths.
        out = out.replace(&home.replace('\\', "\\\\"), "~").replace(home, "~");
    }
    for (pattern, with) in PATTERNS.iter() {
        out = pattern.replace_all(&out, *with).into_owned();
    }
    out
}

pub fn report(state: &AppState) -> String {
    let drm = state.drm.status();
    let playback = state.playback.snapshot();
    let downloads = state.downloads.summary();
    let mut out = String::new();
    let mut line = |label: &str, value: String| {
        let _ = writeln!(out, "{label}: {value}");
    };
    line("Engine", format!("{} ({} {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH));
    line("FairPlay", format!("{:?}, ready: {}, libraries: {}", drm.state, drm.fairplay_ready, drm.libs_present));
    line("FairPlay error", drm.last_error.unwrap_or_else(|| "none".into()));
    line("FFmpeg", format!("{}", crate::transcode::find_ffmpeg().is_some()));
    line("Soloveyko", format!("{}", crate::lyric_sync::find_soloveyko().is_some()));
    line("Settings", serde_json::to_string(&state.settings.get()).unwrap_or_default());
    line("Playback", format!("{} at volume {}, format: {:?}", playback.state, playback.volume, playback.format));
    line("Playback error", playback.error.unwrap_or_else(|| "none".into()));
    line("Output", format!("{:?}", playback.output));
    line("Output devices", format!("{:?}", crate::native_out::list_devices()));
    line(
        "Downloads",
        format!(
            "{}, {} queued, {} completed, {} failed",
            downloads.state, downloads.queued, downloads.completed, downloads.failed
        ),
    );
    let _ = writeln!(out, "\nRecent log:\n{}", recent_log().join("\n"));

    let home = dirs::home_dir().map(|h| h.to_string_lossy().into_owned());
    let account = drm.account_hint.unwrap_or_default();
    redact(&out, home.as_deref(), &[&account])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_account_details_and_keeps_the_rest() {
        let token = "eyJhbGciOiJFUzI1NiJ9.".repeat(4);
        let text = format!(
            "\x1b[32m INFO\x1b[0m Signed in someone.else@example.co.uk as +905551112233\n\
             dir=/home/ada/Music/CiderLossless token={token}\n\
             GET https://aod.itunes.apple.com/a/b.m3u8?accessKey=abc&x=1\n\
             Playing track=6851359350 device=\"USB DAC\""
        );
        assert_eq!(
            redact(&text, Some("/home/ada"), &["+905551112233"]),
            " INFO Signed in <email> as <account>\n\
             dir=~/Music/CiderLossless <token>\n\
             GET https://aod.itunes.apple.com/a/b.m3u8?<query>\n\
             Playing track=6851359350 device=\"USB DAC\""
        );
    }

    #[test]
    fn redacts_windows_home_in_plain_and_debug_output() {
        let text = r#"path=C:\Users\Ada\Music "C:\\Users\\Ada\\Music""#;
        assert_eq!(redact(text, Some(r"C:\Users\Ada"), &[""]), r#"path=~\Music "~\\Music""#);
    }

    #[test]
    fn keeps_only_the_latest_log_lines() {
        for i in 0..MAX_LOG_LINES + 10 {
            LogTee.write_all(format!("line {i}\n").as_bytes()).unwrap();
        }
        let recent = RECENT.lock().unwrap();
        assert_eq!(recent.len(), MAX_LOG_LINES);
        assert_eq!(recent.back().unwrap(), &format!("line {}", MAX_LOG_LINES + 9));
    }
}
