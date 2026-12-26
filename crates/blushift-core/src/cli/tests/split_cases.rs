//! CLI integration tests use only a synthetic header and non-running tool stubs.

use super::*;

struct Fixture {
    root: PathBuf,
    source: PathBuf,
    output: PathBuf,
    ctx: CliContext,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = crate::platform::test_support::temp_root(tag);
        let source = root.join("无章节 movie.mkv");
        // Segment Info declares 60 seconds. Track IDs 0, 1 and 2 are video,
        // TrueHD and MLP respectively. There are no chapters or media packets.
        let mut header = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\
                           \x18\x53\x80\x67\xff\x15\x49\xa9\x66\x87\x44\x89\x84"
            .to_vec();
        header.extend_from_slice(&60_000.0f32.to_be_bytes());
        header.extend_from_slice(
            b"\x16\x54\xae\x6b\xb0\
            \xae\x8d\xd7\x81\x01\x83\x81\x01\x86\x85V_AVC\
            \xae\x90\xd7\x81\x02\x83\x81\x02\x86\x88A_TRUEHD\
            \xae\x8d\xd7\x81\x03\x83\x81\x02\x86\x85A_MLP",
        );
        write(&source, &header);
        Self {
            source,
            output: root.join("parts"),
            ctx: context("blushift-cli", &root),
            root,
        }
    }

    fn manual(&self, options: &[&str]) -> CliOutcome {
        let mut args = vec![
            "split",
            "--mkv",
            self.source.to_str().expect("source"),
            "--output-dir",
            self.output.to_str().expect("output"),
        ];
        args.extend_from_slice(options);
        run_text(&self.ctx, &args)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn success(outcome: CliOutcome) -> Value {
    assert_eq!(outcome.exit_code, EXIT_OK, "{}", outcome.stderr);
    let result: Value = serde_json::from_str(&outcome.stdout).expect("JSON");
    assert_eq!(result["ok"], true);
    assert_eq!(result["command"], "split");
    result
}

#[test]
fn manual_preview_covers_start_to_eof_in_argument_order_without_writing() {
    let case = Fixture::new("cli-cuts");
    let merge = executable_stub(&case.root.join(split::MKVMERGE_EXE));
    let flac = executable_stub(&case.root.join("flac.exe"));
    let plan = success(case.manual(&[
        "--cut",
        "00:00:01.000000001",
        "--mkvmerge",
        merge.to_str().unwrap(),
        "--cut=2.123456789",
        "--cut",
        "00:00:10",
        "--flac",
        flac.to_str().unwrap(),
        "--dry-run",
        "--json",
    ]));
    assert_eq!(plan["executed"], false);
    assert_eq!(plan["trueHdPreroll"], true);
    assert_eq!(plan["trueHdTrackIds"], json!([1]));
    assert_eq!(plan["strategy"], "inspectTimeline");
    assert!(plan["argv"].is_null());
    assert_eq!(plan["toolPath"], json!(merge));
    assert_eq!(plan["flacPath"], json!(flac));
    assert_eq!(plan["segments"].as_array().unwrap().len(), 4);
    for (i, (start, end)) in [
        (0, Some(1_000_000_001u64)),
        (1_000_000_001, Some(2_123_456_789)),
        (2_123_456_789, Some(10_000_000_000)),
        (10_000_000_000u64, None),
    ]
    .into_iter()
    .enumerate()
    {
        let file = format!("part-{:03}.mkv", i + 1);
        assert_eq!(plan["segments"][i]["file"], file);
        assert_eq!(
            plan["segments"][i]["ranges"],
            json!([{"startNs": start, "endNs": end}])
        );
        assert_eq!(
            plan["outputs"][i],
            json!(std::path::absolute(case.output.join(file)).unwrap())
        );
    }
    assert!(!case.output.exists());
}

#[test]
fn manual_split_rejects_an_empty_tail_and_existing_outputs_before_execution() {
    let case = Fixture::new("cli-cuts-eof");
    for cuts in [
        vec![],
        vec!["--cut=0"],
        vec!["--cut=1.01", "--cut=00:00:01.010"],
        vec!["--cut=2", "--cut=1"],
        vec!["--cut=00:01:00"],
        vec!["--cut=60.000000001"],
        vec!["--cut=0.000000001"], // below the video's timestamp precision
    ] {
        for dry_run in [true, false] {
            let mut args = cuts.clone();
            args.push("--json");
            if dry_run {
                args.push("--dry-run")
            }
            let outcome = case.manual(&args);
            assert_eq!(outcome.exit_code, EXIT_USAGE, "{args:?} {outcome:?}");
            let error: Value = serde_json::from_str(&outcome.stdout).unwrap();
            assert_eq!(
                error["error"]["code"], "MKV_SPLIT_INPUT_INVALID",
                "{args:?}"
            );
        }
    }
    assert!(!case.output.exists());
    let existing = case.output.join("part-002.mkv");
    write(&existing, b"keep this");
    let outcome = case.manual(&["--cut=12", "--json"]);
    assert_eq!(outcome.exit_code, EXIT_USAGE);
    assert!(outcome.stderr.contains("MKV_SPLIT_EXISTS"));
    assert_eq!(fs::read(existing).unwrap(), b"keep this");
    assert_eq!(fs::read_dir(&case.output).unwrap().count(), 1);
}

#[test]
fn input_modes_are_exclusive_and_only_cuts_can_repeat() {
    let case = Fixture::new("cli-cuts-options");
    for option in ["--cut=1", "--mkv=input.mkv", "--output-dir=parts"] {
        let outcome = run_stdin(
            &case.ctx,
            &["split", "--plan", "-", option, "--json", "--dry-run"],
            "invalid JSON must not be read",
        );
        assert_eq!(outcome.exit_code, EXIT_USAGE);
        assert!(outcome.stderr.contains("不能与"), "{}", outcome.stderr);
    }
    for option in [
        "--mkv=second.mkv",
        "--output-dir=elsewhere",
        "--truehd-preroll=false",
        "--no-truehd-preroll=true",
        "--cut=",
        "--cut",
        "--overwrite",
    ] {
        let outcome = case.manual(&["--cut=1", option, "--dry-run", "--json"]);
        assert_eq!(outcome.exit_code, EXIT_USAGE, "{option}: {outcome:?}");
        let error: Value = serde_json::from_str(&outcome.stdout).unwrap();
        assert_eq!(error["ok"], false);
        assert_eq!(error["command"], "split");
    }
    let conflict = case.manual(&[
        "--cut=1",
        "--no-truehd-preroll",
        "--truehd-preroll",
        "--dry-run",
    ]);
    assert_eq!(conflict.exit_code, EXIT_USAGE);
    assert!(conflict.stderr.contains("--no-truehd-preroll"));
    for incomplete in [
        vec!["split", "--json"],
        vec!["split", "--cut=30", "--output-dir=parts", "--json"],
        vec!["split", "--mkv=input.mkv", "--cut=30", "--json"],
    ] {
        assert_eq!(run_text(&case.ctx, &incomplete).exit_code, EXIT_USAGE);
    }
    assert!(!case.output.exists());
}

#[test]
fn truehd_preview_reports_only_the_request_and_tracks_in_both_modes() {
    let case = Fixture::new("cli-truehd");
    let direct = success(case.manual(&["--cut=30", "--truehd-preroll", "--dry-run", "--json"]));
    let mut plan = json!({
        "sourceMkv": case.source, "outputDir": case.output, "overwrite": true,
        "segments": [
            {"fileName":"Intro.mkv","ranges":[{"startNs":0,"endNs":30_000_000_000u64}]},
            {"fileName":"Rest.mkv","ranges":[{"startNs":30_000_000_000u64}]}
        ],
        "trueHdPreroll": false
    });
    let existing = case.output.join("Intro.mkv");
    write(&existing, b"keep");
    let from_stdin = |plan: &Value, switch: Option<&str>| {
        let mut args = vec!["split", "--plan", "-", "--dry-run", "--json"];
        if let Some(flag) = switch {
            args.push(flag);
        }
        success(run_stdin(&case.ctx, &args, &plan.to_string()))
    };
    let off_in_json = from_stdin(&plan, None);
    let overridden = from_stdin(&plan, Some("--truehd-preroll"));
    assert_eq!(overridden["segments"][0]["file"], "Intro.mkv");
    plan["trueHdPreroll"] = json!(true);
    let from_plan = from_stdin(&plan, None);
    let off_at_cli = from_stdin(&plan, Some("--no-truehd-preroll"));
    plan.as_object_mut().unwrap().remove("trueHdPreroll");
    let old_plan = from_stdin(&plan, None);
    let manual_off =
        success(case.manual(&["--cut=30", "--no-truehd-preroll", "--dry-run", "--json"]));
    for preview in [off_in_json, off_at_cli, manual_off] {
        assert_eq!(preview["trueHdPreroll"], false);
        assert_eq!(preview["strategy"], "remux");
        assert!(preview["argv"].is_array());
    }
    for preview in [direct, overridden, from_plan, old_plan] {
        assert_eq!(preview["trueHdPreroll"], true);
        assert_eq!(preview["trueHdTrackIds"], json!([1]));
        assert_eq!(preview["strategy"], "inspectTimeline");
        assert_eq!(preview["requiredTools"], json!(["mkvmerge"]));
        assert!(preview["argv"].is_null() && preview["commandline"].is_null());
        assert!(preview["timingNote"].as_str().unwrap().contains("关键帧"));
        assert!(!preview.to_string().contains("trueHdLeadNs"));
        assert!(preview["warnings"]
            .to_string()
            .contains("不保证 Atmos 直通"));
    }
    assert_eq!(fs::read(existing).unwrap(), b"keep");
    write(&case.source, b"matroska-stub");
    let ordinary = success(case.manual(&["--cut=30", "--dry-run", "--json"]));
    assert_eq!(ordinary["strategy"], "remux");
    assert!(!ordinary["warnings"].to_string().contains("TrueHD"));
    let absent = success(case.manual(&["--cut=30", "--truehd-preroll", "--dry-run", "--json"]));
    assert_eq!(absent["trueHdPreroll"], true);
    assert_eq!(absent["trueHdTrackIds"], json!([]));
    assert!(absent["warnings"].to_string().contains("未检测到 TrueHD"));
    assert!(absent["warnings"]
        .to_string()
        .contains("无法确认最后一个切点"));
}

#[test]
fn split_help_and_human_preview_explain_preroll_and_keyframe_alignment() {
    let case = Fixture::new("cli-truehd-help");
    let help = success(run_text(&case.ctx, &["split", "--help", "--json"]));
    let help = help["help"].as_str().unwrap();
    for term in [
        "--plan",
        "--cut",
        "无需内嵌章节",
        "不覆盖",
        "--truehd-preroll",
        "--no-truehd-preroll",
        "默认开启",
    ] {
        assert!(help.contains(term), "{term}");
    }
    let preview = case.manual(&["--cut=15.000000001", "--truehd-preroll", "--dry-run"]);
    assert_eq!(preview.exit_code, EXIT_OK, "{}", preview.stderr);
    for term in [
        "主同步点",
        "前段尾音",
        "关键帧",
        "不保证 Atmos 直通",
        "预读",
        "VLC",
        ".m3u8",
    ] {
        assert!(
            help.contains(term) && preview.stdout.contains(term),
            "{term}"
        );
    }
    assert!(preview.stdout.contains("保留 TrueHD 起音：开启"));
    let off = case.manual(&["--cut=15.000000001", "--no-truehd-preroll", "--dry-run"]);
    assert_eq!(off.exit_code, EXIT_OK);
    assert!(off.stdout.contains("保留 TrueHD 起音：关闭"));
    assert!(!off.stdout.contains(".m3u8"));
    assert!(preview.stdout.contains("轨道 ID：[1]"));
    assert!(preview
        .stdout
        .contains("请求范围 00:00:15.000000001 至 文件末尾"));
    assert!(!preview.stdout.contains("命令："));
    assert!(!case.output.exists());
}

#[test]
fn engine_entry_checks_the_selected_tool_and_never_publishes_a_preview_or_failure() {
    let case = Fixture::new("cli-cuts-guard");
    let merge = executable_stub(&case.root.join(split::MKVMERGE_EXE));
    let mut args = vec![
        format!("--mkv={}", case.source.display()),
        format!("--output-dir={}", case.output.display()),
        format!("--mkvmerge={}", merge.display()),
        "--cut=30".into(),
        "--json".into(),
    ];
    for dry_run in [false, true] {
        if dry_run {
            args.push("--dry-run".into());
        }
        let outcome = split_with(
            &args,
            &case.ctx,
            None,
            &AtomicBool::new(false),
            |_, _| Err("[MKVTOOLNIX_DAMAGED] test guard".into()),
            |_| panic!("guarded split must not publish files"),
        );
        assert_eq!(outcome.exit_code, EXIT_TOOL_MISSING);
        assert!(outcome.stderr.contains("test guard"));
    }
    let preview = split_with(
        &args,
        &case.ctx,
        None,
        &AtomicBool::new(false),
        |_, _| Ok(()),
        |_| panic!("preview must not be published"),
    );
    assert_eq!(success(preview)["executed"], false);
    assert!(!case.output.exists());
}

#[test]
fn completed_split_reports_only_lead_values_returned_by_the_runner() {
    let mut result: split::MkvSplitResultDto = serde_json::from_value(json!({
        "jobId":"test", "sourceMkv":"movie.mkv", "outputDir":"parts",
        "toolPath":"mkvmerge", "toolSource":"test", "partsSpec":"-30,30-",
        "outputs":[
            {"index":0,"fileName":"a.mkv","path":"a.mkv","sizeBytes":100,"startNs":0},
            {"index":1,"fileName":"b.mkv","path":"b.mkv","sizeBytes":100,
             "startNs":30_000_000_000u64,"trueHdLeadNs":104_000_000,"vlcStartNs":103_500_000}
        ],
        "warnings":[], "elapsedMs":1, "message":"完成"
    }))
    .unwrap();
    let text = human_split_result(&result, true);
    assert_eq!(text.matches("TrueHD 预读").count(), 1);
    assert!(text.contains("104 ms，VLC 起播位置 0.103500 s"));
    assert!(!text.contains("VLC 播放列表："));
    result.vlc_playlist_path = Some("parts/Blushift - VLC.m3u8".into());
    assert!(human_split_result(&result, true).contains("VLC 播放列表：parts/Blushift - VLC.m3u8"));
    result.vlc_playlist_path = None;
    assert!(text.contains("不保证 Atmos 直通"));
    result.outputs[1].true_hd_lead_ns = Some(0);
    result.outputs[1].vlc_start_ns = None;
    let no_lead = human_split_result(&result, true);
    assert!(no_lead.contains("无需预读"));
    assert!(!no_lead.contains("VLC"));
    result.outputs[1].true_hd_lead_ns = None;
    assert!(!human_split_result(&result, true).contains("TrueHD"));
    assert!(!human_split_result(&result, false).contains("TrueHD"));
}
