//! User-editable engine settings, persisted as JSON under the config directory and
//! shared by the HTTP API and the playback pipeline.

use std::path::PathBuf;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadFormat {
    #[default]
    Flac,
    Wav,
}

impl DownloadFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Wav => "wav",
        }
    }
}

/// Where direct (non-Web Audio) playback goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// libVLC through the system mixer.
    #[default]
    System,
    /// Windows only: WASAPI exclusive mode at the track's sample rate.
    WasapiExclusive,
    /// Windows only: an ASIO driver at the track's sample rate.
    Asio,
    /// Linux only: the sound card opened directly at the track's sample rate.
    AlsaExclusive,
}

impl OutputMode {
    pub fn is_available(self) -> bool {
        match self {
            Self::System => true,
            Self::WasapiExclusive | Self::Asio => cfg!(windows),
            Self::AlsaExclusive => cfg!(target_os = "linux"),
        }
    }
}

pub fn default_download_dir() -> String {
    dirs::audio_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Music")))
        .unwrap_or_else(|| PathBuf::from("downloads"))
        .join("CiderLossless")
        .to_string_lossy()
        .into_owned()
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(trimmed)
}

/// Checks a folder the user chose to download into, and creates it if needed.
pub fn prepare_download_dir(raw: &str) -> Result<PathBuf, SettingsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(SettingsError::Invalid("download folder cannot be empty".into()));
    }
    let dir = expand_tilde(trimmed);
    if !dir.is_absolute() {
        return Err(SettingsError::Invalid("download folder must be an absolute path (or start with ~/ )".into()));
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| SettingsError::Invalid(format!("cannot create download folder {}: {e}", dir.display())))?;
    Ok(dir)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineSettings {
    /// Storefront used when the plugin does not send Cider's own storefront.
    pub storefront: String,
    pub language: String,
    /// Prefer Hi-Res Lossless (up to 24-bit / 192 kHz) when a track offers it.
    pub hi_res: bool,
    pub max_cache_mb: u64,
    /// Directory where downloaded FLAC/WAV tracks and lyrics are saved.
    pub download_dir: String,
    pub download_format: DownloadFormat,
    /// FLAC compression level (0 = fastest, 8 = smallest).
    pub flac_compression_level: u8,
    /// Download and embed/save lyrics alongside each track.
    pub download_lyrics: bool,
    /// Whether the user has acknowledged the first-download ToS warning.
    pub download_tos_acknowledged: bool,
    /// How many tracks download at the same time (1..=MAX_PARALLEL_DOWNLOADS).
    pub max_parallel_downloads: u8,
    /// Encode FLAC with the system `ffmpeg` instead of the built-in encoder. When ffmpeg
    /// is missing, tracks up to 96 kHz still use the built-in encoder.
    pub use_ffmpeg_for_flac: bool,
    pub output_mode: OutputMode,
    /// WASAPI endpoint ID or ASIO driver name; empty for the default device or first driver.
    pub output_device: String,
    /// How often synced playlists are checked in the background, in minutes (0 = manual only).
    pub playlist_sync_interval_mins: u32,
    /// Once a day, delete downloaded songs that are in no playlist and not in the library.
    pub clean_downloads: bool,
    /// Soloveyko models that time lyrics: the main one, then any asked for a second opinion. Empty for
    /// the best one installed.
    pub lyrics_aligners: Vec<String>,
    /// Soloveyko model that separates the vocals; empty for the best one installed, `none` for the full mix.
    pub lyrics_separator: String,
    /// After timing the lyrics of a song by two artists, have Soloveyko mark who performs each line.
    pub lyrics_singers: bool,
}

pub const MAX_PARALLEL_DOWNLOADS: u8 = 8;

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            storefront: "us".into(),
            language: "en-US".into(),
            hi_res: true,
            max_cache_mb: 2048,
            download_dir: default_download_dir(),
            download_format: DownloadFormat::Flac,
            flac_compression_level: 5,
            download_lyrics: true,
            download_tos_acknowledged: false,
            max_parallel_downloads: 3,
            use_ffmpeg_for_flac: true,
            output_mode: OutputMode::System,
            output_device: String::new(),
            playlist_sync_interval_mins: 15,
            clean_downloads: false,
            lyrics_aligners: Vec::new(),
            lyrics_separator: String::new(),
            lyrics_singers: false,
        }
    }
}

impl EngineSettings {
    pub fn max_cache_bytes(&self) -> u64 {
        self.max_cache_mb.saturating_mul(1024 * 1024)
    }

    pub fn resolved_download_dir(&self) -> PathBuf {
        expand_tilde(&self.download_dir)
    }
}

/// A partial update from `PUT /api/v1/settings`.
#[derive(Debug, Default, Deserialize)]
pub struct SettingsPatch {
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub hi_res: Option<bool>,
    pub max_cache_mb: Option<u64>,
    pub download_dir: Option<String>,
    pub download_format: Option<DownloadFormat>,
    pub flac_compression_level: Option<u8>,
    pub download_lyrics: Option<bool>,
    pub download_tos_acknowledged: Option<bool>,
    pub max_parallel_downloads: Option<u8>,
    pub use_ffmpeg_for_flac: Option<bool>,
    pub output_mode: Option<OutputMode>,
    pub output_device: Option<String>,
    pub playlist_sync_interval_mins: Option<u32>,
    pub clean_downloads: Option<bool>,
    pub lyrics_aligners: Option<Vec<String>>,
    pub lyrics_separator: Option<String>,
    pub lyrics_singers: Option<bool>,
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{0}")]
    Invalid(String),
    #[error("could not save settings: {0}")]
    Io(#[from] std::io::Error),
}

pub struct SettingsStore {
    path: PathBuf,
    current: RwLock<EngineSettings>,
}

impl SettingsStore {
    /// Loads `path`, falling back to `defaults` when it is missing or unreadable.
    pub fn load(path: PathBuf, defaults: EngineSettings) -> Self {
        let current =
            std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(defaults);
        Self { path, current: RwLock::new(current) }
    }

    pub fn get(&self) -> EngineSettings {
        self.current.read().unwrap().clone()
    }

    pub fn update(&self, patch: SettingsPatch) -> Result<EngineSettings, SettingsError> {
        let mut next = self.get();
        if let Some(sf) = patch.storefront {
            let sf = sf.trim().to_ascii_lowercase();
            if sf.len() != 2 || !sf.chars().all(|c| c.is_ascii_lowercase()) {
                return Err(SettingsError::Invalid("storefront must be a two-letter country code".into()));
            }
            next.storefront = sf;
        }
        if let Some(lang) = patch.language {
            let lang = lang.trim().to_string();
            if lang.is_empty() || lang.len() > 16 {
                return Err(SettingsError::Invalid("language must be a locale such as en-US".into()));
            }
            next.language = lang;
        }
        if let Some(hi_res) = patch.hi_res {
            next.hi_res = hi_res;
        }
        if let Some(mb) = patch.max_cache_mb {
            if !(128..=262_144).contains(&mb) {
                return Err(SettingsError::Invalid("cache size must be between 128 MB and 256 GB".into()));
            }
            next.max_cache_mb = mb;
        }
        if let Some(dir_raw) = patch.download_dir {
            next.download_dir = prepare_download_dir(&dir_raw)?.to_string_lossy().into_owned();
        }
        if let Some(fmt) = patch.download_format {
            next.download_format = fmt;
        }
        if let Some(level) = patch.flac_compression_level {
            if level > 8 {
                return Err(SettingsError::Invalid("FLAC compression level must be between 0 and 8".into()));
            }
            next.flac_compression_level = level;
        }
        if let Some(singers) = patch.lyrics_singers {
            next.lyrics_singers = singers;
        }
        if let Some(lyrics) = patch.download_lyrics {
            next.download_lyrics = lyrics;
        }
        if let Some(ack) = patch.download_tos_acknowledged {
            next.download_tos_acknowledged = ack;
        }
        if let Some(n) = patch.max_parallel_downloads {
            if !(1..=MAX_PARALLEL_DOWNLOADS).contains(&n) {
                return Err(SettingsError::Invalid(format!(
                    "Parallel downloads must be between 1 and {MAX_PARALLEL_DOWNLOADS}"
                )));
            }
            next.max_parallel_downloads = n;
        }
        if let Some(ffmpeg) = patch.use_ffmpeg_for_flac {
            next.use_ffmpeg_for_flac = ffmpeg;
        }
        if let Some(mode) = patch.output_mode {
            if !mode.is_available() {
                return Err(SettingsError::Invalid("This output isn't available on this system".into()));
            }
            next.output_mode = mode;
        }
        if let Some(device) = patch.output_device {
            next.output_device = device.trim().to_string();
        }
        if let Some(mins) = patch.playlist_sync_interval_mins {
            if mins > 1440 {
                return Err(SettingsError::Invalid("Playlist sync interval must be between 0 and 1440 minutes".into()));
            }
            next.playlist_sync_interval_mins = mins;
        }
        if let Some(clean) = patch.clean_downloads {
            next.clean_downloads = clean;
        }
        if let Some(aligners) = patch.lyrics_aligners {
            next.lyrics_aligners = aligners;
        }
        if let Some(separator) = patch.lyrics_separator {
            next.lyrics_separator = separator;
        }

        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&next).expect("settings serialize"))?;
        std::fs::rename(&tmp, &self.path)?;
        *self.current.write().unwrap() = next.clone();
        Ok(next)
    }

    pub fn acknowledge_download_tos(&self) -> Result<EngineSettings, SettingsError> {
        self.update(SettingsPatch { download_tos_acknowledged: Some(true), ..Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_validates_and_persists() {
        let dir = std::env::temp_dir().join(format!("cl-settings-{}", uuid::Uuid::new_v4()));
        let path = dir.join("settings.json");
        let store = SettingsStore::load(path.clone(), EngineSettings::default());

        assert!(store.update(SettingsPatch { storefront: Some("usa".into()), ..Default::default() }).is_err());
        assert!(store.update(SettingsPatch { max_cache_mb: Some(1), ..Default::default() }).is_err());
        assert!(store.update(SettingsPatch { flac_compression_level: Some(9), ..Default::default() }).is_err());
        assert!(store.update(SettingsPatch { download_dir: Some("".into()), ..Default::default() }).is_err());
        for bad in [0, MAX_PARALLEL_DOWNLOADS + 1] {
            assert!(store.update(SettingsPatch { max_parallel_downloads: Some(bad), ..Default::default() }).is_err());
        }
        assert!(store
            .update(SettingsPatch { download_dir: Some("relative/folder".into()), ..Default::default() })
            .is_err());

        let dl_target = dir.join("downloads");
        let saved = store
            .update(SettingsPatch {
                storefront: Some(" GB ".into()),
                hi_res: Some(false),
                download_dir: Some(dl_target.to_string_lossy().into_owned()),
                download_format: Some(DownloadFormat::Wav),
                flac_compression_level: Some(8),
                download_lyrics: Some(false),
                max_parallel_downloads: Some(5),
                lyrics_aligners: Some(vec!["omni-1b".into()]),
                lyrics_separator: Some("none".into()),
                lyrics_singers: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.max_parallel_downloads, 5);
        assert_eq!(saved.storefront, "gb");
        assert_eq!((saved.lyrics_aligners.len(), saved.lyrics_separator.as_str()), (1, "none"));
        assert!(saved.lyrics_singers);
        assert!(!saved.hi_res);
        assert_eq!(saved.download_dir, dl_target.to_string_lossy());
        assert!(dl_target.is_dir());
        assert_eq!(saved.download_format, DownloadFormat::Wav);
        assert_eq!(saved.flac_compression_level, 8);
        assert!(!saved.download_lyrics);
        assert!(!saved.download_tos_acknowledged);

        let acked = store.acknowledge_download_tos().unwrap();
        assert!(acked.download_tos_acknowledged);

        let reloaded = SettingsStore::load(path, EngineSettings::default()).get();
        assert_eq!(reloaded, acked);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_legacy_settings_with_download_defaults() {
        let dir = std::env::temp_dir().join(format!("cl-settings-legacy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, r#"{"storefront":"jp","language":"ja-JP","hi_res":false,"max_cache_mb":1024}"#).unwrap();

        let loaded = SettingsStore::load(path, EngineSettings::default()).get();
        assert_eq!(loaded.storefront, "jp");
        assert_eq!(loaded.language, "ja-JP");
        assert!(!loaded.hi_res);
        assert_eq!(loaded.max_cache_mb, 1024);
        assert_eq!(loaded.download_format, DownloadFormat::Flac);
        assert_eq!(loaded.flac_compression_level, 5);
        assert!(loaded.download_lyrics);
        assert!(!loaded.download_tos_acknowledged);
        assert_eq!(loaded.max_parallel_downloads, 3);
        assert!(loaded.use_ffmpeg_for_flac);
        assert!(!loaded.download_dir.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_tilde_resolves_home() {
        if let Some(home) = dirs::home_dir() {
            assert_eq!(expand_tilde("~"), home);
            assert_eq!(expand_tilde("~/Music/Test"), home.join("Music/Test"));
        }
        assert_eq!(expand_tilde("/tmp/music"), PathBuf::from("/tmp/music"));
    }
}
