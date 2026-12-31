//! Restarts the engine when Apple's DRM session breaks for good. The state that breaks lives inside Apple's
//! library, where a lease refresh doesn't reach: every later key fails with KDCanProcessCKC -42786 until a new
//! process loads the library again. Another engine that uses a copy of the same session can cause it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tracing::{error, warn};

use crate::download::DownloadManager;
use crate::drm::DrmManager;
use crate::lyric_sync::LyricSyncManager;
use crate::playback::PlaybackManager;

/// Refreshes that must fail in a row first, about 20 seconds' worth.
const STUCK_AFTER: i32 = 4;
/// When a restart didn't help, the next one waits this long.
const RESTART_INTERVAL: Duration = Duration::from_secs(600);
/// How long a song that is still playing can put the restart off.
const MAX_WAIT_FOR_SONG: Duration = Duration::from_secs(600);
const KEY_SERVER: &str = "https://play.itunes.apple.com/";

pub async fn run(
    marker: PathBuf,
    drm: Arc<DrmManager>,
    playback: Arc<PlaybackManager>,
    downloads: Arc<DownloadManager>,
    lyric_sync: Arc<LyricSyncManager>,
) {
    let mut song: Option<(Option<String>, Instant)> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if drm.recovery_failures() < STUCK_AFTER {
            song = None;
            continue;
        }
        if !restart_due(last_restart(&marker), SystemTime::now()) {
            continue;
        }
        let now = playback.snapshot();
        let (track, since) = song.get_or_insert_with(|| (now.track_id.clone(), Instant::now()));
        if now.state == "playing" && now.track_id == *track && since.elapsed() < MAX_WAIT_FOR_SONG {
            continue;
        }
        // Without a network the refreshes fail too, and a restart would only lose the session.
        if !key_server_answers().await || drm.recovery_failures() < STUCK_AFTER {
            continue;
        }
        if let Err(e) = remember_restart(&marker) {
            error!(error = %e, "Apple's DRM session is stuck; not restarting, since the restart can't be recorded");
            tokio::time::sleep(RESTART_INTERVAL).await;
            continue;
        }
        warn!(failures = drm.recovery_failures(), "Apple's DRM session is stuck; restarting the engine");
        downloads.save_queue_if_changed();
        lyric_sync.cancel();
        playback.stop();
        restart();
    }
}

fn restart_due(last: Option<SystemTime>, now: SystemTime) -> bool {
    // A time in the future means the clock was set back.
    last.and_then(|last| now.duration_since(last).ok()).is_none_or(|ago| ago >= RESTART_INTERVAL)
}

fn last_restart(marker: &Path) -> Option<SystemTime> {
    let secs = std::fs::read_to_string(marker).ok()?.trim().parse().ok()?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

fn remember_restart(marker: &Path) -> std::io::Result<()> {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    std::fs::write(marker, secs.to_string())
}

async fn key_server_answers() -> bool {
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(10)).build() else { return false };
    client.get(KEY_SERVER).send().await.is_ok()
}

/// Ends this process and has a new one started: by systemd when it runs the engine (`Restart=on-failure`), otherwise
/// directly.
fn restart() -> ! {
    let supervised = std::env::var("SYSTEMD_EXEC_PID").is_ok_and(|pid| pid.parse::<u32>() == Ok(std::process::id()));
    if !supervised {
        let spawned = std::env::current_exe()
            .and_then(|exe| std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn());
        if let Err(e) = spawned {
            error!(error = %e, "Could not start the engine again");
        }
    }
    exit_now(1)
}

/// Skips exit handlers: they would destroy state that the DRM library's threads are still waiting on, and hang.
fn exit_now(code: i32) -> ! {
    extern "C" {
        fn _exit(code: i32) -> !;
    }
    unsafe { _exit(code) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restart_that_did_not_help_is_not_repeated_at_once() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(restart_due(None, now));
        assert!(!restart_due(Some(now - Duration::from_secs(30)), now));
        assert!(restart_due(Some(now - RESTART_INTERVAL), now));
        assert!(restart_due(Some(now + Duration::from_secs(3600)), now));
    }

    #[test]
    fn the_last_restart_is_remembered_across_processes() {
        let dir = std::env::temp_dir().join(format!("cl-watchdog-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("drm-restart");
        assert_eq!(last_restart(&marker), None);
        remember_restart(&marker).unwrap();
        assert!(!restart_due(last_restart(&marker), SystemTime::now()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
