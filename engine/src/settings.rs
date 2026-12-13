//! User-editable engine settings, persisted as JSON under the config directory and
//! shared by the HTTP API and the playback pipeline.

use std::path::PathBuf;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineSettings {
    /// Storefront used when the plugin does not send Cider's own storefront.
    pub storefront: String,
    pub language: String,
    /// Prefer Hi-Res Lossless (up to 24-bit / 192 kHz) when a track offers it.
    pub hi_res: bool,
    pub max_cache_mb: u64,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            storefront: "us".into(),
            language: "en-US".into(),
            hi_res: true,
            max_cache_mb: 2048,
        }
    }
}

impl EngineSettings {
    pub fn max_cache_bytes(&self) -> u64 {
        self.max_cache_mb.saturating_mul(1024 * 1024)
    }
}

/// A partial update from `PUT /api/v1/settings`.
#[derive(Debug, Default, Deserialize)]
pub struct SettingsPatch {
    pub storefront: Option<String>,
    pub language: Option<String>,
    pub hi_res: Option<bool>,
    pub max_cache_mb: Option<u64>,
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
        let current = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(defaults);
        Self {
            path,
            current: RwLock::new(current),
        }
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

        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&next).expect("settings serialize"))?;
        std::fs::rename(&tmp, &self.path)?;
        *self.current.write().unwrap() = next.clone();
        Ok(next)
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

        assert!(store
            .update(SettingsPatch { storefront: Some("usa".into()), ..Default::default() })
            .is_err());
        assert!(store
            .update(SettingsPatch { max_cache_mb: Some(1), ..Default::default() })
            .is_err());

        let saved = store
            .update(SettingsPatch {
                storefront: Some(" GB ".into()),
                hi_res: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.storefront, "gb");
        assert!(!saved.hi_res);

        let reloaded = SettingsStore::load(path, EngineSettings::default()).get();
        assert_eq!(reloaded, saved);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
