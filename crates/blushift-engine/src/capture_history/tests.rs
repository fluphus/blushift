use super::*;

#[test]
fn duplicate_requires_success_scope_and_all_outputs_at_recorded_size() {
    let path = std::env::current_exe().unwrap();
    let size = path.metadata().unwrap().len();
    let mut entry = Capture {
        layout_key: Some("v1:same".into()),
        mode: "mkv".into(),
        outcome: "success".into(),
        title_ids: vec![3],
        files: vec![Output {
            path: path.display().to_string(),
            size_bytes: Some(size),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(
        !same_capture(&entry, "v1:same", "mkv", &[3]),
        "an unknown timestamp is not a match"
    );
    entry.files[0].modified_ms = modified_ms(&path.metadata().unwrap());
    assert!(same_capture(&entry, "v1:same", "mkv", &[3]));
    for (key, mode, ids) in [
        ("v1:other", "mkv", vec![3]),
        ("v1:same", "backup", vec![3]),
        ("v1:same", "mkv", vec![2]),
        ("v1:same", "mkv", vec![]),
    ] {
        assert!(!same_capture(&entry, key, mode, &ids));
    }
    entry.files[0].size_bytes = Some(size + 1);
    assert!(!same_capture(&entry, "v1:same", "mkv", &[3]));
    entry.files[0].size_bytes = Some(size);
    entry.outcome = "partial".into();
    assert!(!same_capture(&entry, "v1:same", "mkv", &[3]));
    entry.outcome = "success".into();
    entry.layout_key = Some("weak:label".into());
    assert!(!same_capture(&entry, "weak:label", "mkv", &[3]));
}

#[test]
fn only_final_paths_are_recoverable_after_eject() {
    let staging = Path::new("out").join("_incoming").join("run");
    let mut entry = Capture {
        files: ["ep.mkv", "../escape.mkv"]
            .map(|p| Output {
                path: staging.join(p).display().to_string(),
                ..Default::default()
            })
            .to_vec(),
        ..Default::default()
    };
    let mut result = HeadlessRunResultDto {
        job_id: Some("bd-1".into()),
        drive: "F".into(),
        mode: "mkv".into(),
        origin: "insert".into(),
        outcome: "success".into(),
        message: String::new(),
        destination: Some("published".into()),
        ejected: true,
        eject_error: None,
        finished_at: String::new(),
    };
    relocate(&mut entry, &result, Some(&staging));
    assert_eq!(entry.files.len(), 1);
    assert_eq!(
        Path::new(&entry.files[0].path),
        Path::new("published").join("ep.mkv")
    );
    result.destination = None;
    result.outcome = "failed".into();
    relocate(&mut entry, &result, Some(&staging));
    assert!(entry.files.is_empty());
}

fn fixture(output: &Path) -> Capture {
    let metadata = output.metadata().unwrap();
    Capture {
        version: 1,
        job_id: "bd-42".into(),
        outcome: "success".into(),
        mode: "mkv".into(),
        destination: Some(output.parent().unwrap().display().to_string()),
        title_ids: vec![4],
        layout_key: Some(format!("v1:{}", "a".repeat(64))),
        files: vec![Output {
            path: output.display().to_string(),
            title_id: Some(4),
            size_bytes: Some(metadata.len()),
            modified_ms: modified_ms(&metadata),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn receipt_checks_job_scope_and_changes_after_restart() {
    let dir = crate::deps::test_support::TempDir::new("receipt");
    let root = dir.path().join("index");
    let file = dir.write("episode.mkv", b"clip");
    let mut record = fixture(&file);
    let key = record.layout_key.clone().unwrap();
    let lookup = || {
        check_in(
            &root,
            CaptureQuery::Mkv {
                layout_key: key.clone(),
                title_ids: vec![4],
            },
        )
        .unwrap()
    };
    let reopen = || {
        check_in(
            &root,
            CaptureQuery::Job {
                job_id: "bd-42".into(),
            },
        )
        .unwrap()
        .unwrap()
    };
    assert!(lookup().is_none());
    store::save(&root, &record).unwrap();
    assert_eq!(lookup().unwrap().available, [true]);
    assert!(
        check_in(
            &root,
            CaptureQuery::Job {
                job_id: "../episode.mkv".into()
            }
        )
        .is_err()
    );
    record.files[0].modified_ms = Some(1);
    store::save(&root, &record).unwrap();
    assert_eq!(reopen().available, [false]);
    assert!(lookup().is_none());
    record = fixture(&file);
    record.outcome = "partial".into();
    store::save(&root, &record).unwrap();
    assert!(lookup().is_none());
    assert_eq!(reopen().available, [true]);
    std::fs::remove_file(file).unwrap();
    assert_eq!(reopen().available, [false]);
}

#[test]
fn cd_hint_is_bound_to_track_positions_and_final_album_paths() {
    let dir = crate::deps::test_support::TempDir::new("cd-receipt");
    let root = dir.path().join("index");
    let audio = dir.write("published/album/01.flac", b"sample");
    let mut record = fixture(&audio);
    let mut toc = crate::commands::CdTocDto {
        leadout_lba: 300,
        audio_track_count: 1,
        data_track_count: 0,
        total_frames: 300,
        tracks: vec![crate::commands::CdTrackDto {
            number: 1,
            kind: "audio".into(),
            start_lba: 0,
            pregap_frames: 0,
            length_frames: 300,
        }],
    };
    record.mode = "cd".into();
    record.job_id = "cd-1".into();
    record.layout_key = Some(cd_key(&toc));
    record.title_ids.clear();
    let staging = dir.path().join("_incoming");
    let origin = staging.join("old");
    record.destination = Some(origin.display().to_string());
    record.files[0].path = origin.join("01.flac").display().to_string();
    record.files[0].modified_ms = Some(1);
    let result = HeadlessRunResultDto {
        job_id: Some(record.job_id.clone()),
        drive: "sr0".into(),
        mode: "cd".into(),
        origin: "insert".into(),
        outcome: "success".into(),
        message: String::new(),
        destination: Some(audio.parent().unwrap().display().to_string()),
        ejected: true,
        eject_error: None,
        finished_at: String::new(),
    };
    relocate(&mut record, &result, Some(&staging));
    store::save(&root, &record).unwrap();
    let found = check_in(&root, CaptureQuery::Cd { toc: toc.clone() })
        .unwrap()
        .unwrap();
    assert_eq!(found.available, [true]);
    assert_eq!(Path::new(&found.record.files[0].path), audio);
    toc.tracks[0].start_lba += 1;
    assert!(check_in(&root, CaptureQuery::Cd { toc }).unwrap().is_none());
}

#[test]
fn chapter_edit_preserves_only_verified_receipts_and_history_order() {
    let dir = crate::deps::test_support::TempDir::new("history-edits");
    let root = dir.path().join("index");
    let video = dir.write("video/track.mkv", b"media before");
    let other = dir.write("video/other.mkv", b"episode two");
    let mut record = fixture(&video);
    record.files.push(fixture(&other).files.remove(0));
    record.title_ids.push(7);
    let job = record.job_id.clone();
    store::save(&root, &record).unwrap();
    let receipt = root.join("capture-bd-42.json");
    let before_receipt = receipt.metadata().unwrap().modified().unwrap();
    let first = video.metadata().unwrap();
    let second = other.metadata().unwrap();
    std::fs::write(&video, b"new in-place chapters").unwrap();
    std::fs::write(&other, b"episode two with chapters").unwrap();
    refresh_edited_mkv(&root, &video, &first).unwrap();
    refresh_edited_mkv(&root, &other, &second).unwrap();
    let updated = store::read(&root, &job).unwrap();
    assert!(outputs_present(&updated));
    assert_eq!(updated.title_ids, record.title_ids);
    assert_eq!(
        receipt.metadata().unwrap().modified().unwrap(),
        before_receipt
    );
    // The next file change happened outside Blushift. A later edit must not
    // silently bless it and restore a stale catalog association.
    std::fs::write(&video, b"different movie").unwrap();
    let external = video.metadata().unwrap();
    std::fs::write(&video, b"different movie with new chapters").unwrap();
    refresh_edited_mkv(&root, &video, &external).unwrap();
    assert!(!outputs_present(&store::read(&root, &job).unwrap()));
    store::forget(&root, &job).unwrap();
    store::update(&root, &job, |_| panic!("forgotten record revived")).unwrap();
    assert!(!receipt.exists());
}

#[test]
fn chapter_edit_does_not_rebind_a_replaced_file() {
    let dir = crate::deps::test_support::TempDir::new("history-replaced");
    let root = dir.path().join("history");
    let video = dir.write("program.mkv", b"original program");
    let record = fixture(&video);
    store::save(&root, &record).unwrap();
    let old = video.metadata().unwrap();
    std::fs::rename(&video, dir.path().join("original.mkv")).unwrap();
    let replacement = dir.write("other.mkv", b"changed");
    #[cfg(windows)]
    {
        use std::fs::{File, FileTimes};
        let handle = File::options().write(true).open(&replacement).unwrap();
        use std::os::windows::fs::FileTimesExt;
        handle
            .set_times(FileTimes::new().set_created(std::time::UNIX_EPOCH))
            .unwrap();
    }
    std::fs::rename(replacement, &video).unwrap();
    refresh_edited_mkv(&root, &video, &old).unwrap();
    assert!(!outputs_present(
        &store::read(&root, &record.job_id).unwrap()
    ));
}

fn episode(file_index: usize) -> RecordedEpisode {
    serde_json::from_value(serde_json::json!({
        "fileIndex":file_index, "showTitle":"Series", "episode":file_index + 1,
        "season":1, "title":"Edited <Title>"
    }))
    .unwrap()
}

#[test]
fn sidecars_require_verified_receipt_files_and_never_replace_files() {
    let dir = crate::deps::test_support::TempDir::new("receipt-sidecar");
    let root = dir.path().join("index");
    let clip = dir.write("folder/clip.mkv", b"original");
    let other = dir.write("external/other.mkv", b"other");
    let mut record = fixture(&clip);
    record.files.push(fixture(&other).files.remove(0));
    store::save(&root, &record).unwrap();
    let write = |entries| write_nfos_in(&root, "bd-42", entries);
    assert!(
        serde_json::from_value::<RecordedEpisode>(serde_json::json!({
            "path":other, "fileIndex":0, "showTitle":"Series","season":1,"episode":1,"title":"Title"
        }))
        .is_err()
    );
    assert!(write(vec![episode(0), episode(1)]).is_err());
    assert!(write(vec![episode(0), episode(4)]).is_err());
    assert!(!clip.with_extension("nfo").exists() && !other.with_extension("nfo").exists());
    record.files[0].modified_ms = Some(1);
    store::save(&root, &record).unwrap();
    assert!(write(vec![episode(0)]).is_err());
    store::save(&root, &fixture(&clip)).unwrap();
    assert_eq!(write(vec![episode(0)]).unwrap().len(), 1);
    let nfo = clip.with_extension("nfo");
    let xml = std::fs::read_to_string(&nfo).unwrap();
    assert!(xml.contains("Edited &lt;Title&gt;"));
    assert!(
        write(vec![episode(0)])
            .unwrap_err()
            .contains("EPISODE_EXISTS")
    );
    store::forget(&root, "bd-42").unwrap();
    assert!(write(vec![episode(0)]).is_err());
    assert_eq!(std::fs::read_to_string(nfo).unwrap(), xml);
    assert_eq!(std::fs::read(clip).unwrap(), b"original");
}

#[test]
fn retry_outputs_match_by_unique_robot_name_not_creation_order() {
    use crate::commands::{BdRipOutputDto, BdRipResultDto, BdTitleAttemptDto};
    use crate::makemkv::cache::CaptureTitle;
    let mut table = CaptureTable {
        name: None,
        guide: Default::default(),
        titles: [7, 4]
            .map(|id| CaptureTitle {
                id,
                output_name: Some(format!("T{id}.mkv")),
                source_mpls: Some(id + 10),
            })
            .to_vec(),
    };
    let mut job = BdRipLastJobDto {
        job_id: "bd-4".into(),
        drive: None,
        source: String::new(),
        output_dir: String::new(),
        started_at: String::new(),
        finished_at: String::new(),
        ok: true,
        error: None,
        result: Some(BdRipResultDto {
            job_id: "bd-4".into(),
            drive: None,
            source: String::new(),
            output_dir: String::new(),
            status: "success".into(),
            outputs: [4, 7]
                .map(|id| BdRipOutputDto {
                    path: format!("t{id}.mkv"),
                    file_name: format!("t{id}.mkv"),
                    size_bytes: Some(10),
                })
                .to_vec(),
            removed_partials: vec![],
            partial_outputs: vec![],
            titles_completed: 2,
            titles_total: 2,
            pending_titles: vec![],
            retry_rounds: 1,
            title_attempts: [7, 4]
                .map(|id| BdTitleAttemptDto {
                    title_id: Some(id),
                    attempts: 2,
                    status: "success".into(),
                    error_kind: None,
                    retryable: false,
                    reason: None,
                })
                .to_vec(),
            warnings: vec![],
            manifest_path: None,
            manifest_files: 0,
            manifest_skipped_reason: None,
            manifest_error: None,
            kill_unconfirmed: false,
            hk: Default::default(),
            elapsed_ms: 10,
        }),
    };
    let mut record = Capture::default();
    bind_mkv(&mut record, &job, Some(&table));
    assert_eq!(record.title_ids, [7, 4]);
    assert_eq!(record.files[0].title_id, Some(4));
    assert_eq!(record.files[1].mpls, Some(17));
    table.titles[0].output_name = Some("T4.mkv".into());
    let mut record = Capture::default();
    bind_mkv(&mut record, &job, Some(&table));
    assert!(record.files.iter().all(|f| f.title_id.is_none()));
    let result = job.result.as_mut().unwrap();
    result.title_attempts[0].status = "failed".into();
    result.outputs.truncate(1);
    let mut record = Capture::default();
    bind_mkv(&mut record, &job, Some(&table));
    assert_eq!(record.files[0].title_id, Some(4));
    assert_eq!(record.title_ids, [4]);
}
