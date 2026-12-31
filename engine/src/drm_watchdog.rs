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
use crate::stream::StreamManager;

/// Refreshes that must fail in a row first, about 20 seconds' worth.
const STUCK_AFTER: u32 = 4;
/// When a restart didn't help, the next one waits this long, and each one after that twice as long.
const RESTART_INTERVAL: Duration = Duration::from_secs(600);
const MAX_DOUBLINGS: u32 = 5;
/// A restart this long ago has nothing to do with a new fault.
const RESTART_FORGOTTEN: Duration = Duration::from_secs(24 * 3600);
/// How long work that a restart would cut off can put it off.
const MAX_WAIT: Duration = Duration::from_secs(600);
const KEY_SERVER: &str = "https://play.itunes.apple.com/";

pub async fn run(
    marker: PathBuf,
    drm: Arc<DrmManager>,
    playback: Arc<PlaybackManager>,
    streams: Arc<StreamManager>,
    downloads: Arc<DownloadManager>,
    lyric_sync: Arc<LyricSyncManager>,
) {
    let playing = || Some(playback.snapshot()).filter(|now| now.state == "playing").and_then(|now| now.track_id);
    let mut streak = Streak::default();
    let mut waiting: Option<(Option<String>, Instant)> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let failures = if drm.is_recovering() { drm.recovery_failures() } else { 0 };
        if failures != streak.failures {
            let answers = failures > 0 && key_server_answers().await;
            streak = streak.next(failures, answers);
        }
        let last = Restart::load(&marker);
        if streak.while_reachable < STUCK_AFTER || !last.as_ref().is_none_or(|r| r.next_due(SystemTime::now())) {
            waiting = None;
            continue;
        }
        let (song, since) = waiting.get_or_insert_with(|| (playing(), Instant::now()));
        let working = streams.is_read() || downloads.is_scanning() || lyric_sync.status().remaining > 0;
        if working {
            *song = playing(); // the song that plays when the work is done gets to finish too
        }
        let busy = working || (song.is_some() && playing() == *song);
        if busy && since.elapsed() < MAX_WAIT {
            continue;
        }
        if let Err(e) = Restart::now(last).save(&marker) {
            error!(error = %e, "Apple's DRM session is stuck; not restarting, since the restart can't be recorded");
            tokio::time::sleep(RESTART_INTERVAL).await;
            continue;
        }
        warn!(failures, "Apple's DRM session is stuck; restarting the engine");
        let e = restart();
        error!(error = %e, "Could not start the engine again; it keeps running");
    }
}

/// Failed refreshes in a row. Without a network they fail too, and a restart would only lose the session.
#[derive(Default, Clone, Copy)]
struct Streak {
    failures: i32,
    while_reachable: u32,
}

impl Streak {
    fn next(self, failures: i32, key_server_answers: bool) -> Self {
        let before = if failures > self.failures { self.while_reachable } else { 0 };
        Self { failures, while_reachable: if key_server_answers { before + 1 } else { 0 } }
    }
}

/// The last restart, kept in a file for the process that follows.
struct Restart {
    at: SystemTime,
    /// Restarts shortly before this one, which therefore didn't help.
    repeats: u32,
}

impl Restart {
    fn now(last: Option<Self>) -> Self {
        let at = SystemTime::now();
        let recent = last.filter(|last| at.duration_since(last.at).is_ok_and(|ago| ago < RESTART_FORGOTTEN));
        Self { at, repeats: recent.map_or(0, |last| last.repeats.saturating_add(1)) }
    }

    fn next_due(&self, now: SystemTime) -> bool {
        // A time in the future means the clock was set back.
        now.duration_since(self.at)
            .map_or(true, |ago| ago >= RESTART_INTERVAL * 2u32.pow(self.repeats.min(MAX_DOUBLINGS)))
    }

    fn load(marker: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(marker).ok()?;
        let (secs, repeats) = text.trim().split_once(' ')?;
        Some(Self {
            at: UNIX_EPOCH.checked_add(Duration::from_secs(secs.parse().ok()?))?,
            repeats: repeats.parse().ok()?,
        })
    }

    fn save(&self, marker: &Path) -> std::io::Result<()> {
        let secs = self.at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        std::fs::write(marker, format!("{secs} {}", self.repeats))
    }
}

/// Whether this process was started by the watchdog.
pub fn restarted_recently(marker: &Path) -> bool {
    let ago = Restart::load(marker).and_then(|last| SystemTime::now().duration_since(last.at).ok());
    ago.is_some_and(|ago| ago < Duration::from_secs(60))
}

async fn key_server_answers() -> bool {
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(10)).build() else { return false };
    client.get(KEY_SERVER).send().await.is_ok_and(|resp| !resp.status().is_server_error())
}

/// Ends this process and has a new one started: by systemd when it runs the engine (`Restart=on-failure`), otherwise
/// directly. Returns only if that failed.
fn restart() -> std::io::Error {
    if !systemd_restarts_us() {
        let spawned = std::env::current_exe()
            .and_then(|exe| std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn());
        if let Err(e) = spawned {
            return e;
        }
    }
    exit_now(1)
}

/// Started by hand, by Cider or from the desktop's autostart, the engine isn't started again when it exits. The last
/// is a systemd unit too, but one with `Restart=no`.
fn systemd_restarts_us() -> bool {
    if std::env::var("SYSTEMD_EXEC_PID").ok().and_then(|pid| pid.parse().ok()) != Some(std::process::id()) {
        return false;
    }
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let Some(unit) = cgroup.trim().rsplit('/').next().filter(|unit| unit.ends_with(".service")) else { return false };
    let policy =
        std::process::Command::new("systemctl").args(["--user", "show", "-p", "Restart", "--value", unit]).output();
    policy.is_ok_and(|out| matches!(String::from_utf8_lossy(&out.stdout).trim(), "on-failure" | "always"))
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
    fn only_failures_in_a_row_with_a_reachable_server_count_as_stuck() {
        let after = |steps: &[(i32, bool)]| {
            steps.iter().fold(Streak::default(), |s, (failures, answers)| s.next(*failures, *answers)).while_reachable
        };
        assert_eq!(after(&[(1, true), (2, true), (3, true), (4, true)]), STUCK_AFTER);
        // The network was down for the first five.
        assert_eq!(after(&[(4, false), (5, false), (6, true)]), 1);
        assert_eq!(after(&[(1, true), (2, true), (3, false), (4, true)]), 1);
        // Repaired in between, also when the check missed it.
        assert_eq!(after(&[(1, true), (2, true), (0, false), (1, true)]), 1);
        assert_eq!(after(&[(3, true), (1, true)]), 1);
    }

    #[test]
    fn restarts_that_do_not_help_get_rarer() {
        let now = SystemTime::now();
        let due = |ago: Duration, repeats| Restart { at: now - ago, repeats }.next_due(now);
        assert!(!due(Duration::from_secs(30), 0));
        assert!(due(RESTART_INTERVAL, 0));
        assert!(!due(RESTART_INTERVAL, 1));
        assert!(due(RESTART_INTERVAL * 2, 1));
        assert!(due(RESTART_FORGOTTEN, u32::MAX));
        assert!(Restart { at: now + Duration::from_secs(3600), repeats: 0 }.next_due(now));

        assert_eq!(Restart::now(None).repeats, 0);
        assert_eq!(Restart::now(Some(Restart { at: now - RESTART_INTERVAL, repeats: 1 })).repeats, 2);
        assert_eq!(Restart::now(Some(Restart { at: now - RESTART_FORGOTTEN, repeats: 1 })).repeats, 0);
    }

    #[test]
    fn the_last_restart_is_remembered_across_processes() {
        let dir = std::env::temp_dir().join(format!("cl-watchdog-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("drm-restart");
        assert!(Restart::load(&marker).is_none() && !restarted_recently(&marker));
        Restart { at: SystemTime::now(), repeats: 3 }.save(&marker).unwrap();
        assert_eq!(Restart::load(&marker).unwrap().repeats, 3);
        assert!(restarted_recently(&marker));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
