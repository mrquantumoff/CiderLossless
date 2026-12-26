//! Choosing and opening the download folder with the desktop's own tools.

use std::path::{Path, PathBuf};

use thiserror::Error;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum FolderPickerError {
    #[error("No native folder picker (zenity, kdialog, or yad) is installed")]
    #[cfg_attr(windows, allow(dead_code))] // Windows always has its shell dialog
    Unavailable,
    #[error("Folder picker failed: {0}")]
    Failed(String),
}

/// Opens the shell's folder dialog.
#[cfg(windows)]
pub async fn pick_folder(initial_dir: &Path) -> Result<Option<PathBuf>, FolderPickerError> {
    let _ = std::fs::create_dir_all(initial_dir);
    let initial = initial_dir.to_path_buf();
    tokio::task::spawn_blocking(move || crate::winpick::pick_folder(&initial))
        .await
        .map_err(|e| FolderPickerError::Failed(e.to_string()))?
}

/// Opens a native Linux directory chooser (`zenity`, `kdialog`, or `yad`) without invoking a shell.
#[cfg(not(windows))]
pub async fn pick_folder(initial_dir: &Path) -> Result<Option<PathBuf>, FolderPickerError> {
    let _ = std::fs::create_dir_all(initial_dir);
    let mut with_slash = initial_dir.to_string_lossy().into_owned();
    if !with_slash.ends_with('/') {
        with_slash.push('/');
    }
    let title = "Choose Cider Lossless Download Folder";

    let attempts: [(&str, Vec<String>); 3] = [
        (
            "zenity",
            vec![
                "--file-selection".into(),
                "--directory".into(),
                format!("--title={title}"),
                format!("--filename={with_slash}"),
            ],
        ),
        (
            "kdialog",
            vec![
                "--getexistingdirectory".into(),
                initial_dir.to_string_lossy().into_owned(),
                "--title".into(),
                title.into(),
            ],
        ),
        (
            "yad",
            vec![
                "--file".into(),
                "--directory".into(),
                format!("--title={title}"),
                format!("--filename={with_slash}"),
            ],
        ),
    ];

    for (bin, args) in attempts {
        match Command::new(bin).args(&args).output().await {
            Ok(out) => {
                if out.status.success() {
                    let chosen = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if chosen.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(PathBuf::from(chosen)));
                }
                return Ok(None);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(FolderPickerError::Failed(e.to_string())),
        }
    }

    Err(FolderPickerError::Unavailable)
}

pub fn open_folder(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let opener = if cfg!(windows) { "explorer" } else { "xdg-open" };
    let mut child = Command::new(opener).arg(dir).spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}
