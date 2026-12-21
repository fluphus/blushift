//! 只使用合成盘片、内存状态与临时目录，不访问设备或调用外部工具。

use super::tests::{auto_settings, test_plan};
use super::*;
use crate::headless_daemon::test_support::TempDir;

fn settings() -> HeadlessSettings {
    HeadlessSettings {
        mode: "mkv".into(),
        max_concurrent: 1,
        cd_enabled: true,
        ..auto_settings()
    }
}

#[test]
fn insertion_trigger_reflects_the_running_host_without_changing_preferences() {
    let state = HeadlessDaemonState::default();
    let loaded = config::LoadedSettings {
        settings: settings(),
        path: PathBuf::new(),
        warning: None,
    };
    let revision = config::settings_revision(&loaded.settings);
    for (automatic, available, label) in [
        (false, true, "disabled"),
        (true, true, "ready"),
        (true, false, "unavailable"),
        (false, false, "disabled"),
    ] {
        state.set_watcher_state(automatic, available);
        let dto = super::super::status_dto(&loaded, state.snapshot());
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["triggerState"], label);
        assert_eq!(dto.settings_revision, revision);
        assert!(dto.settings.enabled);
        assert!(json["settings"].get("triggerState").is_none());
    }
}

fn plan_for(state: &HeadlessDaemonState, drive: char) -> RunPlan {
    let mut plan = test_plan(drive, RunKind::Mkv, state.allocate_generation());
    plan.origin = RunOrigin::Insert;
    plan.binding.device_key = Some(format!("slot:{}", format_drive_id(drive)));
    plan
}

fn start(state: &HeadlessDaemonState, plan: &RunPlan, settings: &HeadlessSettings) -> BeginOutcome {
    assert!(state.set_pending(plan.generation, plan.drive, plan.run, 0, None));
    state.begin_active_or_enqueue(plan.clone(), settings.clone())
}

fn wait_for_review(state: &HeadlessDaemonState, drive: char) -> WaitingReview {
    let plan = plan_for(state, drive);
    assert_eq!(start(state, &plan, &settings()), BeginOutcome::Started);
    let reason = ReviewReason::Similar;
    let waiting = WaitingReview::new(plan, reason, mkv::sample_titles(drive)).unwrap();
    state.park_review(waiting.clone()).unwrap();
    waiting
}

#[test]
fn policy_is_applied_to_startup_once_and_preview_before_touching_observed_drives() {
    let state = HeadlessDaemonState::default();
    let (generation, _) = state.begin_startup_scan(Duration::ZERO).unwrap();
    let mut settings = settings();
    settings.drive_policies = [
        ("slot:F", "observe"),
        ("slot:G", "backup"),
        ("slot:H", "smart"),
        ("slot:I", "review"),
        ("slot:J", "smart"),
    ]
    .into_iter()
    .map(|(key, mode)| (key.into(), mode.into()))
    .collect();
    for mode in [
        ScanMode::Preview,
        ScanMode::Once,
        ScanMode::Startup(generation),
    ] {
        let mut scheduled = Vec::new();
        let report = scan_existing_drives(
            &state,
            &settings,
            mode,
            vec!['F', 'G', 'H', 'I', 'J'],
            |drive| {
                assert_ne!(drive, 'F', "仅观察的光驱不应读取 TOC 或识别介质");
                let kind = if drive == 'J' {
                    DiscKind::AudioCd
                } else {
                    DiscKind::BluRay
                };
                Ok(DiscInfo::new(drive, kind).into())
            },
            |disc, run, options, binding| {
                assert_eq!(options.is_some(), disc.drive == 'J');
                scheduled.push((disc.drive, run, binding.policy));
                true
            },
        );
        assert!(matches!(
            report.drives[0].decision,
            StartupDecision::Skip {
                code: OBSERVE_CODE,
                ..
            }
        ));
        if mode == ScanMode::Preview {
            assert!(scheduled.is_empty());
            assert!(matches!(
                &report.drives[3].decision,
                StartupDecision::Skip { code: REVIEW_CODE, reason } if reason.contains("手动选片")
            ));
        } else {
            assert_eq!(
                scheduled,
                [
                    ('G', RunKind::Backup, DrivePolicy::Backup),
                    ('H', RunKind::Mkv, DrivePolicy::Smart),
                    ('I', RunKind::Mkv, DrivePolicy::Review),
                    ('J', RunKind::Cd, DrivePolicy::Smart),
                ]
            );
        }
    }
}

#[test]
fn observe_blocks_video_audio_and_unknown_disc_rechecks() {
    let runtime = EngineRuntime::new();
    let state = &runtime.headless;
    let mut settings = settings();
    settings
        .drive_policies
        .insert("slot:F".into(), "observe".into());
    for kind in [
        Some(DiscKind::BluRay),
        Some(DiscKind::AudioCd),
        Some(DiscKind::Data),
        None,
    ] {
        let event = DiscChangeEvent::inserted('F', kind, None, "t".into());
        dispatch_insert_event(&runtime, state, &settings, &event, |_| {
            panic!("仅观察不复核")
        });
        assert!(state.snapshot().events[0].message.contains(OBSERVE_CODE));
        assert!(!state.has_pending() && !state.has_queued() && !state.snapshot().active);
    }
}

#[test]
fn drive_overrides_never_grant_auto_permission_or_change_audio_tasks() {
    let state = HeadlessDaemonState::default();
    let mut plan = plan_for(&state, 'F');
    for policy in [DrivePolicy::Smart, DrivePolicy::Backup, DrivePolicy::Review] {
        let mut s = settings();
        plan.binding.policy = policy;
        plan.run = policy.video_run(&s);
        assert!(check_permissions(&s, &plan, false).is_ok());
        s.enabled = false;
        assert!(
            check_permissions(&s, &plan, false)
                .unwrap_err()
                .contains("HEADLESS_DISABLED")
        );
        s.enabled = true;
        s.video_enabled = false;
        assert!(
            check_permissions(&s, &plan, false)
                .unwrap_err()
                .contains("HEADLESS_AUTO_OFF")
        );
        s.video_enabled = true;
        s.allowed_disc_kinds = vec!["dvd".into()];
        assert!(
            check_permissions(&s, &plan, false)
                .unwrap_err()
                .contains("HEADLESS_KIND_NOT_ALLOWED")
        );
        plan.origin = RunOrigin::Manual;
        assert!(check_permissions(&s, &plan, false).is_err());
        plan.origin = RunOrigin::Insert;
        let audio = DiscInfo::new('F', DiscKind::AudioCd).into();
        assert!(matches!(
            decide_startup_disc_for_policy(&s, &audio, None, policy),
            StartupDecision::Proceed {
                run: RunKind::Cd,
                ..
            }
        ));
    }
    let mut s = settings();
    plan.origin = RunOrigin::Startup;
    assert!(check_permissions(&s, &plan, false).is_err());
    assert!(check_permissions(&s, &plan, true).is_ok());
    plan.origin = RunOrigin::Manual;
    s.enabled = false;
    s.video_enabled = false;
    assert!(check_permissions(&s, &plan, false).is_ok());
}

#[test]
fn review_status_is_actionable_and_omits_device_and_raw_diagnostics() {
    let state = HeadlessDaemonState::default();
    let plan = plan_for(&state, 'F');
    assert_eq!(start(&state, &plan, &settings()), BeginOutcome::Started);
    let mut titles = mkv::sample_titles('F');
    titles.disc.drive_name = Some("PRIVATE-DEVICE".into());
    titles.disc.disc_id = Some("PRIVATE-DISC".into());
    titles.source = "dev:PRIVATE-DEVICE".into();
    titles.diagnostics.push("PRIVATE-DIAGNOSTIC".into());
    titles.parser.last_unknown = Some("PRIVATE-PARSER".into());
    let waiting =
        WaitingReview::new(plan, ReviewReason::Duplicate("bd-42".into()), titles).unwrap();
    state.park_review(waiting.clone()).unwrap();
    let loaded = config::LoadedSettings {
        settings: settings(),
        path: PathBuf::new(),
        warning: None,
    };
    let status = super::super::status_dto(&loaded, state.snapshot());
    assert_eq!(status.phase, "review");
    assert!(!status.active);
    assert!(status.active_runs.is_empty() && status.queued_drives.is_empty());
    assert!(
        status.last_error.is_none() && status.last_result.is_none() && status.destination.is_none()
    );
    assert_eq!(status.mode.as_deref(), Some("mkv"));
    let value = serde_json::to_value(&status).unwrap();
    let item = &value["reviews"][0];
    assert_eq!(item["drive"], "F");
    assert_eq!(item["reason"], "duplicate");
    assert_eq!(item["duplicateJobId"], "bd-42");
    assert_eq!(item["reviewId"], waiting.dto.review_id);
    assert_eq!(item["titles"]["guide"]["layoutKey"], "layout-a");
    assert_eq!(item["titles"]["titles"][3]["suspectedFake"], true);
    assert!(!value.to_string().contains("PRIVATE"));
    assert!(busy_reason(&state, 'F').is_some());
    assert!(!state.set_pending(state.allocate_generation(), 'F', RunKind::Mkv, 0, None));
    assert!(state.begin_manual(&plan_for(&state, 'F'), 2).is_err());
    state.dismiss_review(&waiting.dto.review_id).unwrap();
    assert!(state.find_review(&waiting.dto.review_id).is_err());
    assert!(state.dismiss_review(&waiting.dto.review_id).is_err());
    assert_eq!(state.snapshot().phase, "idle");
}

#[test]
fn parking_releases_the_slot_and_confirmations_enter_fifo_once() {
    let state = HeadlessDaemonState::default();
    let settings = settings();
    let [f, g, h] = ['F', 'G', 'H'].map(|drive| plan_for(&state, drive));
    assert_eq!(start(&state, &f, &settings), BeginOutcome::Started);
    assert_eq!(start(&state, &g, &settings), BeginOutcome::Queued);
    assert_eq!(start(&state, &h, &settings), BeginOutcome::Queued);
    let reason = ReviewReason::Ambiguous;
    let waiting = WaitingReview::new(f.clone(), reason, mkv::sample_titles('F')).unwrap();
    state.park_review(waiting.clone()).unwrap();
    assert_eq!(state.snapshot().phase, "queued");
    assert!(!state.snapshot().active);
    assert_eq!(state.dequeue_ready(1)[0].plan.drive, 'G');
    for ids in [vec![], vec![3], vec![1, 1], vec![77]] {
        assert!(waiting.selection(ids).is_err());
        assert!(state.has_review('F'));
    }
    let choice = waiting.selection(vec![2, 0]).unwrap();
    state
        .take_review(&waiting, choice.clone(), &settings)
        .unwrap();
    assert!(state.take_review(&waiting, choice, &settings).is_err());
    assert!(!state.has_review('F'));
    assert!(!state.set_pending(state.allocate_generation(), 'F', RunKind::Mkv, 0, None));
    assert!(state.dequeue_ready(1).is_empty());
    assert!(state.begin_manual(&plan_for(&state, 'F'), 2).is_err());
    assert!(state.remove_active_for_test('G'));
    assert_eq!(state.dequeue_ready(1)[0].plan.drive, 'H');
    assert!(state.remove_active_for_test('H'));
    let ready = state.dequeue_ready(1);
    let resumed = &ready[0].plan;
    assert_ne!(resumed.generation, f.generation);
    assert!(!state.can_start(&f));
    assert!(state.can_start(resumed));
    let choice = resumed.selection.as_ref().unwrap();
    assert_eq!(choice.ids, [2, 0]);
    assert_eq!(choice.expires_at, Some(waiting.expires_at));
    assert!(!choice.all);
    assert_eq!(choice.layout_key, "layout-a");
}

#[test]
fn new_work_cannot_overtake_fifo_between_parking_and_refill() {
    let state = HeadlessDaemonState::default();
    let settings = settings();
    let [f, g, h] = ['F', 'G', 'H'].map(|drive| plan_for(&state, drive));
    assert_eq!(start(&state, &f, &settings), BeginOutcome::Started);
    assert_eq!(start(&state, &g, &settings), BeginOutcome::Queued);
    let reason = ReviewReason::Similar;
    state
        .park_review(WaitingReview::new(f, reason, mkv::sample_titles('F')).unwrap())
        .unwrap();
    assert!(state.begin_manual(&plan_for(&state, 'I'), 1).is_err());
    assert_eq!(start(&state, &h, &settings), BeginOutcome::Queued);
    assert_eq!(state.dequeue_ready(1)[0].plan.drive, 'G');
    assert!(state.is_drive_queued('H'));
    assert!(state.has_review('F'));
}

#[test]
fn once_reports_a_clean_skip_without_waiting_or_creating_staging() {
    let runtime = EngineRuntime::new();
    let state = &runtime.headless;
    state.track_once();
    let temp = TempDir::new("once-manual-choice");
    let mut s = settings();
    s.drive_policies.insert("slot:F".into(), "review".into());
    s.output_dir = temp.path().display().to_string();
    s.eject_on_failure = true;
    let mut plan = plan_for(state, 'F');
    plan.origin = RunOrigin::Startup;
    plan.output_root = temp.path().to_path_buf();
    plan.binding = DriveBinding::resolve(&s, 'F');
    assert_eq!(start(state, &plan, &s), BeginOutcome::Started);
    let _ = run_plan(&runtime, state, &s, plan, |_| None);
    let progress = state.once_progress(false);
    assert!(progress.is_complete());
    assert_eq!(progress.started, 0);
    let result = &progress.results[0];
    assert_eq!(result.outcome, "skipped");
    assert!(result.message.contains(REVIEW_CODE) && result.message.contains("手动选片"));
    assert!(!result.ejected && result.eject_error.is_none() && result.destination.is_none());
    assert!(state.snapshot().last_error.is_none());
    assert_eq!(state.snapshot().phase, "skipped");
    assert!(state.snapshot().reviews.is_empty() && !state.once_webhooks_pending());
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[test]
fn late_expiry_after_output_reservation_removes_only_empty_staging() {
    let runtime = EngineRuntime::new();
    let state = &runtime.headless;
    state.track_once();
    let temp = TempDir::new("late-review-expiry");
    let mut s = settings();
    s.output_dir = temp.path().display().to_string();
    s.eject_on_failure = true;
    let mut plan = plan_for(state, 'F');
    plan.output_root = temp.path().to_path_buf();
    plan.selection = Some(mkv::Selection {
        layout_key: "layout-a".into(),
        ids: vec![0],
        all: false,
        expires_at: Some(Instant::now()),
    });
    assert_eq!(start(state, &plan, &s), BeginOutcome::Started);
    plan.reservation = Some(Arc::new(prepare_staging(&mut plan).unwrap()));
    let message = check_live_plan(state, &s, &plan).unwrap_err();
    assert!(message.contains("HEADLESS_REVIEW_STALE"));
    assert!(skip_before_start(&runtime, state, &s, &plan, message).is_err());
    assert_eq!(
        std::fs::read_dir(incoming_root(temp.path()))
            .unwrap()
            .count(),
        0
    );
    assert!(!failed_root(temp.path()).exists());
    assert_eq!(state.once_progress(false).results[0].outcome, "skipped");
    assert!(!state.snapshot().active);
}

#[test]
fn single_drive_policy_change_preserves_other_delays_queue_reviews_and_audio() {
    let state = HeadlessDaemonState::default();
    let mut before = settings();
    let waiting_f = wait_for_review(&state, 'F');
    let waiting_g = wait_for_review(&state, 'G');
    let pending_h = state.allocate_generation();
    let pending_i = state.allocate_generation();
    let pending_cd = state.allocate_generation();
    assert!(state.set_pending(pending_h, 'H', RunKind::Mkv, 120, None));
    assert!(state.set_pending(pending_i, 'I', RunKind::Mkv, 120, None));
    assert!(state.set_pending(pending_cd, 'D', RunKind::Cd, 120, None));
    let [j, k, l] = ['J', 'K', 'L'].map(|drive| plan_for(&state, drive));
    assert_eq!(start(&state, &j, &before), BeginOutcome::Started);
    assert_eq!(start(&state, &k, &before), BeginOutcome::Queued);
    assert_eq!(start(&state, &l, &before), BeginOutcome::Queued);
    let no_io = |_| panic!("只有槽位策略，保存时不应查询身份");
    for (key, value, removed) in [
        ("slot:F", "observe", true),
        ("slot:I", "smart", true),
        ("slot:K", "backup", true),
        ("slot:D", "review", false),
        ("slot:M", "smart", false),
    ] {
        let mut after = before.clone();
        after.drive_policies.insert(key.into(), value.into());
        assert_eq!(state.settings_changed(&before, &after, no_io), removed);
        assert!(state.pending_is_current(pending_h));
        assert!(state.pending_is_current(pending_cd));
        assert!(state.find_review(&waiting_g.dto.review_id).is_ok());
        assert!(state.is_drive_queued('L'));
        assert!(state.can_start(&j));
        before = after;
    }
    assert!(state.find_review(&waiting_f.dto.review_id).is_err());
    assert!(!state.pending_is_current(pending_i));
    assert!(!state.is_drive_queued('K'));
    let mut after = before.clone();
    after
        .drive_policies
        .insert("slot:D".into(), "observe".into());
    state.settings_changed(&before, &after, no_io);
    assert!(!state.pending_is_current(pending_cd));
    let mut off = after.clone();
    off.enabled = false;
    assert!(state.settings_changed(&after, &off, no_io));
    assert!(!state.has_review('G') && !state.has_pending() && !state.has_queued());
}

#[test]
fn settings_compare_device_overrides_without_holding_state_lock() {
    let state = HeadlessDaemonState::default();
    let f = wait_for_review(&state, 'F');
    let g = wait_for_review(&state, 'G');
    let before = settings();
    let mut after = before.clone();
    let key = format!("device:{}", "b".repeat(64));
    after.drive_policies.insert(key.clone(), "observe".into());
    let changed = state.settings_changed(&before, &after, |drive| {
        assert!(state.inner.try_lock().is_ok(), "设备查询不得持有状态锁");
        if drive == 'F' {
            key.clone()
        } else {
            format!("slot:{drive}")
        }
    });
    assert!(changed);
    assert!(state.find_review(&f.dto.review_id).is_err());
    assert!(state.find_review(&g.dto.review_id).is_ok());
}

#[test]
fn decline_cancel_eject_shutdown_and_timeout_never_revive_a_ticket() {
    for action in [
        "ignore",
        "cancel",
        "cancel-all",
        "eject",
        "replace",
        "shutdown",
        "expire",
    ] {
        let runtime = EngineRuntime::new();
        let state = &runtime.headless;
        let f = wait_for_review(state, 'F');
        let g = wait_for_review(state, 'G');
        let choice = f.selection(vec![0]).unwrap();
        match action {
            "ignore" => resolve_review(&runtime, &f.dto.review_id, None).unwrap(),
            "cancel" => cancel_work(&runtime, Some('F')).unwrap(),
            "cancel-all" => cancel_work(&runtime, None).unwrap(),
            "eject" => on_disc_ejected(&runtime, &DiscChangeEvent::ejected('F', "t".into())),
            "replace" => invalidate_media(&runtime, 'F'),
            "shutdown" => {
                state.begin_shutdown();
            }
            "expire" => {
                state.lock().reviews.get_mut(&'F').unwrap().expires_at = Instant::now();
            }
            _ => unreachable!(),
        }
        assert!(
            state
                .take_review(&f, choice, &settings())
                .unwrap_err()
                .contains("HEADLESS_REVIEW_STALE"),
            "{action}"
        );
        assert!(state.find_review(&f.dto.review_id).is_err());
        assert!(!state.snapshot().active && !state.has_queued(), "{action}");
        assert_eq!(
            state.find_review(&g.dto.review_id).is_ok(),
            !matches!(action, "cancel-all" | "shutdown")
        );
        if action == "replace" {
            let replacement = wait_for_review(state, 'F');
            assert_ne!(replacement.dto.review_id, f.dto.review_id);
            assert!(state.dismiss_review(&f.dto.review_id).is_err());
            assert!(state.has_review('F'));
        }
    }
}

#[test]
fn concurrent_submissions_consume_exactly_one_ticket() {
    use std::sync::Barrier;
    let state = HeadlessDaemonState::default();
    let waiting = wait_for_review(&state, 'F');
    let barrier = Arc::new(Barrier::new(2));
    let handles = [0, 2].map(|id| {
        let state = state.clone();
        let waiting = waiting.clone();
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || {
            let choice = waiting.selection(vec![id]).unwrap();
            barrier.wait();
            state.take_review(&waiting, choice, &settings())
        })
    });
    let outcomes = handles.map(|handle| handle.join().unwrap());
    assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(state.snapshot().queued_drives.len(), 1);
    assert!(state.snapshot().reviews.is_empty());
    assert_eq!(state.dequeue_ready(4).len(), 1);
}

#[test]
fn cancellation_during_probe_cannot_publish_a_review_or_eject_replacement() {
    let runtime = EngineRuntime::new();
    let state = &runtime.headless;
    let f = plan_for(state, 'F');
    assert_eq!(start(state, &f, &settings()), BeginOutcome::Started);
    assert!(state.can_start(&f));
    invalidate_media(&runtime, 'F');
    assert!(!state.can_start(&f) && !state.can_eject(&f));
    let reason = ReviewReason::Similar;
    let stale = WaitingReview::new(f, reason, mkv::sample_titles('F')).unwrap();
    assert!(state.park_review(stale).is_err());
    assert!(!state.has_review('F'));
}

#[test]
fn manual_review_supersedes_only_its_own_pending_automatic_job() {
    for queue in [false, true] {
        let state = HeadlessDaemonState::default();
        let mut manual = plan_for(&state, 'F');
        manual.origin = RunOrigin::Manual;
        let automatic = plan_for(&state, 'F');
        let other = plan_for(&state, 'G');
        assert!(state.set_pending(automatic.generation, 'F', RunKind::Mkv, 0, None));
        assert!(state.set_pending(other.generation, 'G', RunKind::Mkv, 0, None));
        state.begin_manual(&manual, 1).unwrap();
        if queue {
            assert_eq!(
                state.begin_active_or_enqueue(automatic.clone(), settings()),
                BeginOutcome::Queued
            );
        }
        let reason = ReviewReason::Manual;
        let waiting = WaitingReview::new(manual, reason, mkv::sample_titles('F')).unwrap();
        state.park_review(waiting).unwrap();
        assert!(!state.pending_is_current(automatic.generation));
        assert!(!state.is_drive_queued('F'));
        assert!(state.has_review('F'));
        assert!(state.pending_is_current(other.generation));
    }
}

#[test]
fn multi_drive_manual_target_uses_each_inserted_medium_until_ejection() {
    let state = HeadlessDaemonState::default();
    state.record_inserted('F', DiscKind::AudioCd, None, "t1".into());
    state.record_inserted('G', DiscKind::Dvd, None, "t2".into());
    assert_eq!(
        resolve_manual_target(&state, Some("F"), |_| None).unwrap(),
        ('F', DiscKind::AudioCd)
    );
    assert_eq!(
        resolve_manual_target(&state, None, |_| None).unwrap(),
        ('G', DiscKind::Dvd)
    );
    state.clear_last_insert_for_drive('F');
    assert_eq!(state.last_insert_kind('F'), None);
    assert_eq!(state.last_insert_kind('G'), Some(DiscKind::Dvd));
}
