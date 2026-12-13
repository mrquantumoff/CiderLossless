use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    pub bind_addr: String,
    pub port: u16,
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub drm_base_dir: PathBuf,
    pub lib64_dir: PathBuf,
    pub linker_dir: PathBuf,
}

impl EngineConfig {
    pub fn resolve(
        bind_addr: String,
        port: u16,
        linker_dir: Option<PathBuf>,
        lib64_dir: Option<PathBuf>,
    ) -> Self {
        let config_dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("cider-lossless");
        let cache_dir = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("cider-lossless");

        let drm_base_dir = config_dir.join("drm");
        let lib64_dir = lib64_dir.unwrap_or_else(|| drm_base_dir.join("rootfs").join("system").join("lib64"));

        // Default linker_dir: look next to binary, then in repo's drm/hybris-linker
        let linker_dir = linker_dir.unwrap_or_else(|| {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    let candidate = dir.join("hybris-linker");
                    if candidate.join("q.so").exists() {
                        return candidate;
                    }
                    // When running from engine/target/{debug,release}/
                    let repo_candidate = dir.join("../../../drm/hybris-linker");
                    if repo_candidate.join("q.so").exists() {
                        if let Ok(canon) = repo_candidate.canonicalize() {
                            return canon;
                        }
                    }
                }
            }
            let manifest_candidate = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../drm/hybris-linker");
            if manifest_candidate.join("q.so").exists() {
                return manifest_candidate.canonicalize().unwrap_or(manifest_candidate);
            }
            drm_base_dir.join("hybris-linker")
        });

        Self {
            bind_addr,
            port,
            config_dir,
            cache_dir,
            drm_base_dir,
            lib64_dir,
            linker_dir,
        }
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.config_dir)?;
        std::fs::create_dir_all(&self.cache_dir)?;
        std::fs::create_dir_all(&self.drm_base_dir)?;
        Ok(())
    }

    pub fn settings_path(&self) -> PathBuf {
        self.config_dir.join("settings.json")
    }

    pub fn fairplay_libs_present(&self) -> bool {
        self.lib64_dir.join("libandroidappmusic.so").exists()
            && self.lib64_dir.join("libstoreservicescore.so").exists()
    }
}
