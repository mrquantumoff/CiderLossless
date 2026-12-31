use std::path::Path;

use super::job::drm_error;
use super::paths::{build_output_paths, sanitize_component};
use super::*;
use crate::apple::catalog::SongInfo;
use crate::drm::DrmError;
use crate::settings::DownloadFormat;

fn test_song(name: &str, artist: &str, album: &str, album_artist: Option<&str>) -> SongInfo {
    SongInfo {
        id: "1".into(),
        name: name.into(),
        artist_name: artist.into(),
        album_name: album.into(),
        duration_ms: 120_000,
        audio_traits: vec!["lossless".into()],
        enhanced_hls: None,
        artwork_url: None,
        is_apple_digital_master: false,
        preview_url: None,
        album_artist: album_artist.map(str::to_string),
        track_number: Some(4),
        track_count: Some(10),
        disc_number: Some(2),
        release_date: None,
        genre_names: vec![],
        composer_name: None,
        isrc: None,
        copyright: None,
        record_label: None,
        artwork_url_hires: None,
        has_lyrics: false,
        artist_count: 1,
    }
}

#[test]
fn sanitizes_paths_and_blocks_traversal() {
    assert_eq!(sanitize_component("..", "Fallback"), "Fallback");
    assert_eq!(sanitize_component(".../../etc/passwd", "Fallback"), "_.._etc_passwd");
    assert_eq!(sanitize_component("A/B:C*D?E\"F<G>H|I", "Fallback"), "A_B_C_D_E_F_G_H_I");

    let long_utf8 = "é".repeat(120);
    let sanitized = sanitize_component(&long_utf8, "Fallback");
    assert!(sanitized.len() <= 180);

    let base = Path::new("/tmp/dl");
    let song = test_song("Track / Name?", "Feat", "Album: Deluxe", Some("Main/Artist"));
    let paths = build_output_paths(base, &song, DownloadFormat::Flac, "job1");
    assert_eq!(paths.audio_path, PathBuf::from("/tmp/dl/Main_Artist/Album_ Deluxe/02-04 Track _ Name_.flac"));
    assert!(paths.audio_part_path.file_name().unwrap().to_string_lossy().ends_with(".part.flac"));
    assert_eq!(paths.lyrics_path("lrc"), PathBuf::from("/tmp/dl/Main_Artist/Album_ Deluxe/02-04 Track _ Name_.lrc"));
}

fn make_test_mgr(tmp: &Path, tos_acked: bool) -> (Arc<DownloadManager>, Arc<SettingsStore>) {
    make_test_mgr_with_worker(tmp, tos_acked, false)
}

fn make_test_mgr_with_worker(
    tmp: &Path,
    tos_acked: bool,
    spawn_worker: bool,
) -> (Arc<DownloadManager>, Arc<SettingsStore>) {
    let cfg = EngineConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        config_dir: tmp.to_path_buf(),
        cache_dir: tmp.join("cache"),
        drm_base_dir: tmp.join("drm"),
        lib64_dir: tmp.join("drm/rootfs/system/lib64"),
        linker_dir: tmp.join("linker"),
    };
    let settings = Arc::new(SettingsStore::load(
        tmp.join("settings.json"),
        EngineSettings { download_tos_acknowledged: tos_acked, ..EngineSettings::default() },
    ));
    let drm = DrmManager::new(cfg.drm_base_dir.clone(), cfg.lib64_dir.clone(), cfg.linker_dir.clone());
    let catalog = Arc::new(CatalogClient::new());
    let mgr = DownloadManager::new(cfg, Arc::clone(&settings), catalog, drm, spawn_worker);
    (mgr, settings)
}

#[tokio::test]
async fn parallel_dispatcher_runs_every_job_and_frees_its_slots() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-par-{}", uuid::Uuid::new_v4()));
    let (mgr, settings) = make_test_mgr_with_worker(&tmp, true, true);
    settings.update(crate::settings::SettingsPatch { max_parallel_downloads: Some(2), ..Default::default() }).unwrap();
    let track = |id: &str| ResolvedTrack { track_id: id.into(), title: None, artist: None, album: None };
    // Library songs can't be looked up without a user token, so every job fails at once; what
    // matters is that all of them get a slot and every slot is released.
    mgr.drm.set_ready_for_test(true);
    mgr.enqueue_resolved((1..=7).map(|i| track(&format!("i.{i}"))).collect(), JobOptions::default());
    for _ in 0..200 {
        let s = mgr.summary();
        if s.failed == 7 && s.active_items.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let s = mgr.summary();
    assert_eq!(s.failed, 7);
    assert!(s.active_items.is_empty());
    assert!(mgr.state.lock().unwrap().active.is_empty());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn songs_wait_while_the_drm_session_is_repaired() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-rec-{}", uuid::Uuid::new_v4()));
    let (mgr, _) = make_test_mgr_with_worker(&tmp, true, true);
    mgr.drm.set_ready_for_test(true);
    mgr.drm.set_recovery_failures_for_test(1);
    let track = |id: &str| ResolvedTrack { track_id: id.into(), title: None, artist: None, album: None };
    mgr.enqueue_resolved(vec![track("i.1"), track("i.2")], JobOptions::default());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = mgr.summary();
    assert_eq!((s.queued, s.failed), (2, 0));

    // A job that had already started when the session broke is held too, and can still be cancelled.
    let job = mgr.state.lock().unwrap().jobs[0].clone();
    let id = job.snap.id.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let running = tokio::spawn({
        let (mgr, id, cancel) = (Arc::clone(&mgr), id.clone(), Arc::clone(&cancel));
        async move { mgr.process_job(&id, job, &cancel).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!running.is_finished());
    assert_eq!(mgr.summary().failed, 0);
    cancel.store(true, Ordering::SeqCst);
    running.await.unwrap();
    let status = mgr.state.lock().unwrap().jobs.iter().find(|j| j.snap.id == id).map(|j| j.snap.status);
    assert_eq!(status, Some(DownloadItemStatus::Cancelled));

    // The other one starts by itself once the session works. Without a user token its lookup then fails.
    mgr.drm.set_recovery_failures_for_test(0);
    for _ in 0..300 {
        if mgr.summary().failed == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(mgr.summary().failed, 1);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn songs_stay_queued_while_nobody_is_signed_in() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-out-{}", uuid::Uuid::new_v4()));
    let (mgr, _) = make_test_mgr_with_worker(&tmp, true, true);
    let track = ResolvedTrack { track_id: "i.1".into(), title: None, artist: None, album: None };
    mgr.enqueue_resolved(vec![track], JobOptions::default());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = mgr.summary();
    assert_eq!((s.queued, s.failed), (1, 0));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn a_session_that_breaks_in_the_middle_of_a_song_is_recognized() {
    let wrapped = anyhow::Error::from(crate::alac::mp4::Mp4Error::Drm(DrmError::StaleContext)).context("decrypt");
    assert!(matches!(drm_error(&wrapped), Some(DrmError::StaleContext)));
    assert!(drm_error(&DrmError::NotReady.into()).is_some());
    assert!(drm_error(&anyhow::anyhow!("connection reset")).is_none());
}

#[tokio::test]
async fn songs_in_the_index_are_skipped_without_downloading_wherever_they_are_saved() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-indexed-{}", uuid::Uuid::new_v4()));
    let (mgr, _) = make_test_mgr_with_worker(&tmp, true, true);
    mgr.drm.set_ready_for_test(true);
    // Saved under a name the engine would not pick today.
    let file = tmp.join("old name.flac");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(&file, b"flac").unwrap();
    mgr.index().record(
        "555",
        Some("i.lib5"),
        crate::download_index::IndexEntry {
            path: file.to_string_lossy().into_owned(),
            format: "FLAC".into(),
            sample_rate: 48000,
            bit_depth: 24,
            title: Some("Five".into()),
            ..Default::default()
        },
    );
    let track = |id: &str| ResolvedTrack { track_id: id.into(), title: None, artist: None, album: None };
    // Without a user token, a library song that would really download fails at its lookup.
    mgr.enqueue_resolved(vec![track("555"), track("i.lib5"), track("i.777")], JobOptions::default());
    for _ in 0..200 {
        if mgr.summary().queued == 0 && mgr.summary().active_items.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let st = mgr.state.lock().unwrap();
    let by_source = |id: &str| st.jobs.iter().find(|j| j.snap.source_id == id).unwrap().snap.clone();
    for id in ["555", "i.lib5"] {
        let snap = by_source(id);
        assert_eq!(snap.status, DownloadItemStatus::Skipped, "{id}");
        assert_eq!(snap.track_id, "555");
        assert_eq!(snap.output_path.as_deref(), Some(file.to_string_lossy().as_ref()));
        assert_eq!(snap.title.as_deref(), Some("Five"));
    }
    assert_eq!(by_source("i.777").status, DownloadItemStatus::Failed);
    drop(st);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn job_list_survives_a_restart_and_running_jobs_are_queued_again() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-persist-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    let track =
        |id: &str| ResolvedTrack { track_id: id.into(), title: Some(format!("T{id}")), artist: None, album: None };
    {
        let (mgr, _) = make_test_mgr(&tmp, true);
        mgr.enqueue_resolved(
            vec![track("1"), track("2"), track("3")],
            JobOptions {
                storefront: Some("us".into()),
                developer_token: Some("dev-token".into()),
                group: Some("albums:9".into()),
                ..Default::default()
            },
        );
        {
            let mut st = mgr.state.lock().unwrap();
            st.jobs[0].snap.status = DownloadItemStatus::Completed;
            st.jobs[1].snap.status = DownloadItemStatus::Encoding;
            st.jobs[1].snap.progress_pct = 80;
        }
        mgr.emit();
    }

    let (mgr, _) = make_test_mgr(&tmp, true);
    let st = mgr.state.lock().unwrap();
    let got: Vec<_> = st
        .jobs
        .iter()
        .map(|j| (j.snap.track_id.as_str(), j.snap.status, j.snap.progress_pct, j.snap.group.as_deref()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("1", DownloadItemStatus::Completed, 0, Some("albums:9")),
            ("2", DownloadItemStatus::Queued, 0, Some("albums:9")),
            ("3", DownloadItemStatus::Queued, 0, Some("albums:9")),
        ]
    );
    assert_eq!(st.jobs[1].storefront.as_deref(), Some("us"));
    assert!(st.jobs.iter().all(|j| j.developer_token.is_none()));
    drop(st);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn queue_dedup_pause_resume_cancel_retry_and_filter() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-test-{}", uuid::Uuid::new_v4()));
    let (mgr, _settings) = make_test_mgr(&tmp, true);

    let summary = mgr.enqueue_resolved(
        vec![
            ResolvedTrack {
                track_id: "100".into(),
                title: Some("One".into()),
                artist: Some("A".into()),
                album: Some("B".into()),
            },
            ResolvedTrack { track_id: "100".into(), title: Some("Duplicate".into()), artist: None, album: None },
            ResolvedTrack {
                track_id: "200".into(),
                title: Some("Two".into()),
                artist: Some("A".into()),
                album: Some("B".into()),
            },
        ],
        JobOptions { group: Some("albums:1".into()), ..Default::default() },
    );
    assert_eq!(summary.total, 2);
    assert_eq!(summary.queued, 2);

    let paused = mgr.pause();
    assert!(paused.paused);
    assert_eq!(paused.state, "paused");

    let resumed = mgr.resume();
    assert!(!resumed.paused);
    assert_eq!(resumed.state, "idle");

    // Mark item 0 failed to test retry_failed + filtering + clear_finished
    let job0_id = mgr.list(None, 0, 10).items[0].id.clone();
    mgr.mark_failed(&job0_id, "network glitch");
    let failed_page = mgr.list(Some(DownloadItemStatus::Failed), 0, 50);
    assert_eq!(failed_page.total_items, 1);
    assert_eq!(failed_page.items[0].track_id, "100");

    let retried = mgr.retry_failed(None);
    assert_eq!(retried.queued, 2);
    assert_eq!(retried.failed, 0);

    let cancelled = mgr.cancel_all();
    assert_eq!(cancelled.queued, 0);
    assert_eq!(cancelled.cancelled, 2);

    let cleared = mgr.clear_finished();
    assert_eq!(cleared.total, 0);
    assert_eq!(cleared.cancelled, 0);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn groups_report_progress_and_lookup_matches_requested_ids() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-groups-{}", uuid::Uuid::new_v4()));
    let (mgr, _) = make_test_mgr(&tmp, true);
    let track = |id: &str| ResolvedTrack { track_id: id.into(), title: None, artist: None, album: None };
    mgr.enqueue_resolved(
        vec![track("1"), track("2"), track("i.lib3"), track("4")],
        JobOptions { group: Some("albums:9".into()), ..Default::default() },
    );
    mgr.enqueue_resolved(vec![track("5")], JobOptions::default());
    {
        let mut st = mgr.state.lock().unwrap();
        st.jobs[0].snap.status = DownloadItemStatus::Completed;
        st.jobs[1].snap.status = DownloadItemStatus::Downloading;
        st.jobs[1].snap.progress_pct = 50;
        let active_id = st.jobs[1].snap.id.clone();
        st.active.insert(active_id, Arc::new(AtomicBool::new(false)));
        st.jobs[2].snap.track_id = "333".into(); // library ID resolved to its catalog ID
        st.jobs[3].snap.status = DownloadItemStatus::Failed;
        st.jobs[3].snap.title = Some("Four".into());
        st.jobs[3].snap.error = Some("Catalog lookup failed: status 404".into());
    }

    let summary = mgr.summary();
    assert_eq!(summary.groups.len(), 1);
    let g = &summary.groups[0];
    assert_eq!((g.id.as_str(), g.total, g.done, g.active, g.queued, g.failed), ("albums:9", 4, 1, 1, 1, 1));
    assert_eq!(g.progress_pct, 62); // (100 + 50 + 0 + 100) / 4
    let notes = |f: &[FailureNote]| f.iter().map(|n| (n.title.clone(), n.error.clone())).collect::<Vec<_>>();
    let expected = vec![(Some("Four".to_string()), "Catalog lookup failed: status 404".to_string())];
    assert_eq!(notes(&g.failures), expected);
    assert_eq!(notes(&summary.failures), expected);
    assert_eq!(summary.active_items.len(), 1);
    assert_eq!(summary.max_parallel, 3);

    let mut found = mgr.lookup(&["i.lib3".into(), "333".into(), "2".into(), "nope".into()]);
    found.sort_by(|a, b| a.id.cmp(&b.id));
    let ids: Vec<_> = found.iter().map(|f| (f.id.as_str(), f.status, f.progress_pct)).collect();
    assert_eq!(
        ids,
        vec![
            ("2", DownloadItemStatus::Downloading, 50),
            ("333", DownloadItemStatus::Queued, 0),
            ("i.lib3", DownloadItemStatus::Queued, 0),
        ]
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn clear_finished_preserves_active_job_identity_across_index_shifts() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-shift-{}", uuid::Uuid::new_v4()));
    let (mgr, _) = make_test_mgr(&tmp, true);

    mgr.enqueue_resolved(
        vec![
            ResolvedTrack { track_id: "10".into(), title: Some("Done".into()), artist: None, album: None },
            ResolvedTrack { track_id: "20".into(), title: Some("Active".into()), artist: None, album: None },
            ResolvedTrack { track_id: "30".into(), title: Some("Queued".into()), artist: None, album: None },
        ],
        JobOptions::default(),
    );

    let (job0_id, job1_id, job2_id) = {
        let mut st = mgr.state.lock().unwrap();
        let id0 = st.jobs[0].snap.id.clone();
        let id1 = st.jobs[1].snap.id.clone();
        let id2 = st.jobs[2].snap.id.clone();
        st.jobs[0].snap.status = DownloadItemStatus::Completed;
        st.jobs[1].snap.status = DownloadItemStatus::Downloading;
        st.active.insert(id1.clone(), Arc::new(AtomicBool::new(false)));
        (id0, id1, id2)
    };
    let _ = job0_id;

    // Clearing finished jobs removes index 0 and shifts job1 from index 1 -> index 0.
    let cleared = mgr.clear_finished();
    assert_eq!(cleared.total, 2);
    assert_eq!(cleared.active.as_ref().map(|a| a.id.as_str()), Some(job1_id.as_str()));

    // Updating job1 by ID must mutate job1 (not job2, and not out of bounds).
    mgr.update_job(&job1_id, |snap| {
        snap.progress_pct = 55;
        snap.stage = Some("Streaming...".into());
    });
    let page = mgr.list(None, 0, 10);
    assert_eq!(page.items[0].id, job1_id);
    assert_eq!(page.items[0].progress_pct, 55);
    assert_eq!(page.items[1].id, job2_id);
    assert_eq!(page.items[1].status, DownloadItemStatus::Queued);
    assert_eq!(page.items[1].progress_pct, 0);

    mgr.mark_failed(&job1_id, "simulated error");
    let after_fail = mgr.list(None, 0, 10);
    assert_eq!(after_fail.items[0].status, DownloadItemStatus::Failed);
    assert_eq!(after_fail.items[1].status, DownloadItemStatus::Queued);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn checks_drm_ready_and_tos_requirement() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-tos-{}", uuid::Uuid::new_v4()));
    let (mgr, _) = make_test_mgr(&tmp, false);
    let err = mgr.ensure_ready_and_tos(false).unwrap_err();
    assert!(matches!(err, DownloadError::DrmNotReady));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn a_folder_download_is_its_own_job_and_keeps_its_folder_over_a_restart() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-folder-{}", uuid::Uuid::new_v4()));
    let folder = tmp.join("usb stick");
    let track = |id: &str| ResolvedTrack { track_id: id.into(), title: None, artist: None, album: None };
    {
        let (mgr, _) = make_test_mgr(&tmp, true);
        mgr.enqueue_resolved(vec![track("1")], JobOptions::default());
        let options = JobOptions { folder: Some(folder.clone()), ..Default::default() };
        mgr.enqueue_resolved(vec![track("1"), track("2")], options.clone());
        assert_eq!(mgr.enqueue_resolved(vec![track("1")], options).total, 3);
    }
    let (mgr, _) = make_test_mgr(&tmp, true);
    let folders: Vec<_> = mgr.list(None, 0, 10).items.into_iter().map(|j| (j.track_id, j.folder)).collect();
    assert_eq!(folders, [("1".into(), None), ("1".into(), Some(folder.clone())), ("2".into(), Some(folder))]);

    // Playlist sync dropping the song doesn't touch the folder the user asked for.
    mgr.purge_track("1", &[]);
    assert_eq!(mgr.summary().total, 2);

    assert_eq!(chosen_folder(None).unwrap(), None);
    assert!(matches!(chosen_folder(Some("relative")), Err(DownloadError::BadRequest(_))));
    let made = tmp.join("new/folder");
    assert_eq!(chosen_folder(made.to_str()).unwrap(), Some(made.clone()));
    assert!(made.is_dir());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn a_downloaded_song_is_copied_with_its_lyrics_and_stays_indexed_where_it_was() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-copy-{}", uuid::Uuid::new_v4()));
    let (mgr, _) = make_test_mgr(&tmp, true);
    std::fs::create_dir_all(&tmp).unwrap();
    let saved = tmp.join("My. Song v1.flac");
    std::fs::write(&saved, b"flac").unwrap();
    std::fs::File::options().write(true).open(&saved).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
    std::fs::write(tmp.join("My. Song v1.lrc"), b"[00:01.00]la").unwrap();
    let song = test_song("My. Song v1.", "Artist", "Album", None);
    let job = |folder: Option<&Path>| {
        let options = JobOptions { folder: folder.map(Path::to_path_buf), ..Default::default() };
        let track = ResolvedTrack { track_id: "1".into(), title: None, artist: None, album: None };
        mgr.enqueue_resolved(vec![track], options);
        mgr.state.lock().unwrap().jobs.last().unwrap().clone()
    };
    mgr.record_in_index(&job(None), "1", &song, &saved, DownloadFormat::Flac, 44_100, 16, true);

    let folder = tmp.join("chosen");
    let to = build_output_paths(&folder, &song, DownloadFormat::Flac, "job");
    job::copy_song(&saved, &to, false).await.unwrap();
    assert_eq!(std::fs::read(&to.audio_path).unwrap(), b"flac");
    let age = to.audio_path.metadata().unwrap().modified().unwrap().elapsed().unwrap_or_default();
    assert!(age.as_secs() < 60, "a copy counts as saved now");
    assert!(!to.has_lyrics());
    job::copy_song(&saved, &to, true).await.unwrap();
    assert_eq!(std::fs::read(&to.lyrics_lrc_path).unwrap(), b"[00:01.00]la");
    assert_eq!(std::fs::read_dir(&to.album_dir).unwrap().count(), 2, "no part files are left");

    let folder_job = job(Some(&folder));
    mgr.record_in_index(&folder_job, "1", &song, &to.audio_path, DownloadFormat::Flac, 44_100, 16, true);
    assert_eq!(Path::new(&mgr.index().get("1").unwrap().1.path), saved);
    // Without a file in the library, the one in the folder is what plays.
    std::fs::remove_file(&saved).unwrap();
    mgr.record_in_index(&folder_job, "1", &song, &to.audio_path, DownloadFormat::Flac, 44_100, 16, true);
    assert_eq!(Path::new(&mgr.index().get("1").unwrap().1.path), to.audio_path);

    // It doesn't count as downloaded, so the library can still get the song.
    let shown_done = || !mgr.lookup(&["1".into()]).iter().all(|i| i.status == DownloadItemStatus::Queued);
    mgr.state.lock().unwrap().jobs.retain(|j| j.snap.id == folder_job.snap.id);
    mgr.mark_failed(&folder_job.snap.id, "stick was removed");
    assert!(!shown_done());
    assert!(!mgr.skip_if_indexed(&folder_job.snap.id, &["1"], None));
    let wanted = || vec![ResolvedTrack { track_id: "1".into(), title: None, artist: None, album: None }];
    assert_eq!(mgr.enqueue_sync_tracks(wanted(), None, None, None, false), 1);
    let in_library = tmp.join("library.flac");
    std::fs::write(&in_library, b"flac").unwrap();
    mgr.record_in_index(&job(None), "1", &song, &in_library, DownloadFormat::Flac, 44_100, 16, true);
    mgr.cancel_all();
    mgr.clear_finished();
    assert!(shown_done());
    assert_eq!(mgr.enqueue_sync_tracks(wanted(), None, None, None, false), 0);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn a_cancelled_download_stays_cancelled_when_the_engine_restarts_before_it_stopped() {
    let tmp = std::env::temp_dir().join(format!("cl-dl-canc-{}", uuid::Uuid::new_v4()));
    let (mgr, _) = make_test_mgr(&tmp, true);
    let track = |id: &str| ResolvedTrack { track_id: id.into(), title: None, artist: None, album: None };
    mgr.enqueue_resolved(vec![track("1"), track("2")], JobOptions::default());
    {
        let mut st = mgr.state.lock().unwrap();
        for i in 0..2 {
            st.jobs[i].snap.status = DownloadItemStatus::Downloading;
            let id = st.jobs[i].snap.id.clone();
            st.active.insert(id, Arc::new(AtomicBool::new(false)));
        }
    }
    let first = mgr.list(None, 0, 1).items[0].id.clone();
    assert!(mgr.cancel_item(&first));

    let (restarted, _) = make_test_mgr(&tmp, true);
    let statuses: Vec<_> = restarted.list(None, 0, 10).items.iter().map(|j| j.status).collect();
    assert_eq!(statuses, [DownloadItemStatus::Cancelled, DownloadItemStatus::Queued]);
    let _ = std::fs::remove_dir_all(&tmp);
}
