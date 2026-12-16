//! 解析器/模型/驱动映射/进度/假轨道的集成单测（夹具见 `fixtures.rs`，全部离线）。

use crate::makemkv::fake::FakeKind;
use crate::makemkv::fixtures;
use crate::makemkv::message::{MSG_DISC_OPEN_FAILED, MSG_RIP_COMPLETED, MsgSeverity};
use crate::makemkv::model::{
    DiscInfo, MediaKind, normalize_drive_letter, parse_mpls_id, percent_of,
};
use crate::makemkv::parser::{RobotEvent, RobotParser, StageKind};

#[test]
fn empty_tray_real_output_parses_fully() {
    // 实测的 19 行（中文 UI、TCOUNT、DRV 7 字段）。
    let (disc, events, parser) = fixtures::parse_disc(fixtures::EMPTY_TRAY_WIN);
    assert_eq!(parser.total_lines(), 19);
    assert_eq!(parser.parsed_lines(), 19);
    assert_eq!(
        parser.unknown_lines(),
        0,
        "last unknown: {:?}",
        parser.last_unknown_line()
    );
    assert!(!parser.has_unknown());
    assert_eq!(events.len(), 19);

    // 驱动器：0 号可见（空托盘），1..15 不存在。
    assert_eq!(disc.drives.len(), 16);
    let drive = disc.drive(0).expect("drive 0");
    assert_eq!(drive.visible, 0);
    assert_eq!(drive.enabled, 999);
    assert_eq!(drive.flags, 0);
    assert_eq!(
        drive.drive_name,
        "BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001"
    );
    assert!(drive.disc_name.is_empty());
    assert_eq!(drive.device_path.as_deref(), Some("F:"));
    assert_eq!(drive.drive_letter(), Some('F'));
    assert_eq!(drive.visible_label(), "empty");
    // 空托盘（visible=0）光驱物理存在（review Major 4）；只是没有盘。
    assert!(drive.is_present());
    assert!(!drive.has_disc());
    // 空托盘 flags=0 不能被误判成 CD。
    assert_eq!(drive.media_kind(), MediaKind::Unknown);
    assert_eq!(disc.drives[1].visible, 256);
    assert!(!disc.drives[1].is_present());

    // 标题：TCOUNT:0，无标题、无进度。
    assert_eq!(disc.titles_count, Some(0));
    assert!(disc.titles.is_empty());
    assert!(!disc.has_titles());
    assert!(disc.progress().is_none());

    // 盘符匹配（真实 drive 字符串）。
    assert_eq!(disc.drive_index_for_letter('F'), Some(0));
    assert_eq!(disc.drive_index_for_letter('f'), Some(0));
    assert_eq!(disc.drive_index_for_letter_str("F:\\"), Some(0));
    assert_eq!(disc.drive_index_for_letter_str(r"\\.\F:"), Some(0));
    assert_eq!(disc.drive_index_for_letter_str("dev:F:"), Some(0));
    assert_eq!(disc.find_drive_index("pioneer bd-rw bdr-211m"), Some(0));
    assert_eq!(disc.find_drive_index("FAKE00000001"), Some(0));
    assert_eq!(disc.find_drive_index("G:"), None);
    assert_eq!(disc.media_kind(), MediaKind::Unknown);

    // 空托盘 = MSG:5010 打开光盘失败（致命），中文文本原样保留。
    assert!(disc.disc_open_failed());
    assert_eq!(disc.messages.len(), 2);
    assert_eq!(disc.messages[0].code, 1005);
    assert_eq!(disc.messages[0].severity, MsgSeverity::Info);
    assert!(disc.messages[0].text.contains("已启动"));
    assert_eq!(
        disc.messages[0].params,
        vec!["MakeMKV v2.0.0 win(x64-release)".to_string()]
    );
    let fatal = disc.fatal_error().expect("MSG:5010 应被判为致命");
    assert_eq!(fatal.code, MSG_DISC_OPEN_FAILED);
    assert_eq!(fatal.severity, MsgSeverity::Fatal);
    assert_eq!(fatal.label.as_deref(), Some("disc_open_failed"));
    assert!(fatal.text.contains("打开光盘失败"));
    assert_eq!(disc.errors().count(), 1);
    assert_eq!(disc.warnings().count(), 0);
}

#[test]
fn bd_title_list_builds_full_model() {
    let (disc, events, parser) = fixtures::parse_disc(fixtures::BD_INFO);
    assert_eq!(
        parser.unknown_lines(),
        0,
        "last unknown: {:?}",
        parser.last_unknown_line()
    );
    assert_eq!(events.len() as u64, parser.total_lines());

    // 盘级字段。
    assert_eq!(disc.disc_type.as_deref(), Some("Blu-ray disc"));
    assert_eq!(disc.disc_type_code, Some(6209));
    assert_eq!(disc.name.as_deref(), Some("The Matrix"));
    assert_eq!(disc.disc_id.as_deref(), Some("THE_MATRIX"));
    assert_eq!(disc.language_code.as_deref(), Some("eng"));
    assert_eq!(disc.language_name.as_deref(), Some("English"));
    assert_eq!(disc.titles_count, Some(3));
    assert_eq!(disc.title_ids(), vec![0, 1, 2]);
    assert!(disc.has_titles());
    assert_eq!(disc.media_kind(), MediaKind::BluRay);
    assert!(!disc.disc_open_failed());
    assert!(disc.errors().count() == 0);

    // 标题 0（正片）。
    let main = disc.title(0).expect("title 0");
    assert_eq!(main.name.as_deref(), Some("The Matrix"));
    assert_eq!(main.chapters, Some(24));
    assert_eq!(main.duration_raw.as_deref(), Some("2:16:18"));
    assert_eq!(main.duration_seconds, Some(8178));
    assert_eq!(main.size_string.as_deref(), Some("32.4 GB"));
    assert_eq!(main.size_bytes, Some(34_789_367_808));
    assert_eq!(main.source_mpls, Some(800));
    assert_eq!(main.source_mpls_raw.as_deref(), Some("00800.mpls"));
    assert_eq!(main.segment_map.as_deref(), Some("262"));
    assert_eq!(main.output_name.as_deref(), Some("The_Matrix_t00.mkv"));
    assert!(!main.suspected_fake);
    assert_eq!(main.tinfo(30), Some("The Matrix - 24 chapter(s) , 32.4 GB"));

    // 流摘要：1 视频 + 2 音频 + 1 字幕。
    let video = main.video_streams();
    assert_eq!(video.len(), 1);
    assert_eq!(video[0].codec_id.as_deref(), Some("V_MPEG4/ISO/AVC"));
    assert_eq!(video[0].resolution.as_deref(), Some("1920x1080"));
    assert_eq!(video[0].frame_rate.as_deref(), Some("23.976"));
    let audio = main.audio_streams();
    assert_eq!(audio.len(), 2);
    assert_eq!(audio[0].language_code.as_deref(), Some("eng"));
    assert_eq!(audio[0].language_name.as_deref(), Some("English"));
    assert_eq!(audio[0].codec_id.as_deref(), Some("A_DTS"));
    assert_eq!(audio[0].codec_name.as_deref(), Some("DTS-HD Master Audio"));
    assert_eq!(audio[0].note.as_deref(), Some("( Lossless conversion )"));
    assert_eq!(audio[1].language_code.as_deref(), Some("jpn"));
    assert_eq!(audio[1].codec_id.as_deref(), Some("A_AC3"));
    assert_eq!(main.audio_stream_count(), 2);
    let subtitles = main.subtitle_streams();
    assert_eq!(subtitles.len(), 1);
    assert_eq!(subtitles[0].codec_id.as_deref(), Some("S_HDMV/PGS"));
    assert_eq!(subtitles[0].language_code.as_deref(), Some("eng"));
    assert_eq!(main.subtitle_stream_count(), 1);
    assert_eq!(main.stream_summaries().len(), 4);

    // 标题 1（花絮）：只有 TINFO，无 SINFO。
    let extra = disc.title(1).expect("title 1");
    assert_eq!(extra.duration_seconds, Some(725));
    assert_eq!(extra.size_bytes, Some(1_288_490_188));
    assert_eq!(extra.source_mpls, Some(801));
    assert!(extra.stream_summaries().is_empty());

    // 标题 2（假标题）：标记 + SINFO。
    let fake = disc.title(2).expect("title 2");
    assert_eq!(fake.duration_seconds, Some(131));
    assert_eq!(fake.source_mpls, Some(500));
    assert_eq!(fake.video_streams().len(), 1);
}

#[test]
fn fake_title_messages_mark_title_and_keep_raw_text() {
    let (disc, _, _) = fixtures::parse_disc(fixtures::BD_INFO);
    assert_eq!(disc.titles_suspected_fake(), vec![2]);
    assert_eq!(disc.fake_reports.len(), 2);

    let declared = &disc.fake_reports[0];
    assert_eq!(declared.kind, FakeKind::DeclaredLengthMismatch);
    assert_eq!(declared.title_id, Some(2));
    assert_eq!(declared.declared_length.as_deref(), Some("0:02:11"));
    assert_eq!(declared.real_length.as_deref(), Some("1:47:23"));
    assert!(declared.message.contains("Title #2 declared length is"));
    assert!(declared.message.contains("assuming fake title"));

    let cells = &disc.fake_reports[1];
    assert_eq!(cells.kind, FakeKind::FakeCells);
    assert_eq!(cells.fake_cells_percent, Some(78));
    // 文本里没有 title 编号且盘上有多个标题 → 不瞎猜归属。
    assert_eq!(cells.title_id, None);

    let fake_title = disc.title(2).expect("title 2");
    assert!(fake_title.suspected_fake);
    assert_eq!(fake_title.fake_reports.len(), 1);
    assert_eq!(fake_title.fake_reports[0].title_id, Some(2));
    assert!(!disc.title(0).expect("title 0").suspected_fake);
    assert!(!disc.title(1).expect("title 1").suspected_fake);
}

#[test]
fn unattributed_reports_do_not_mark_the_only_surviving_title() {
    let missing_id = r##"MSG:3026,0,3,"Title #17 declared length is 0:02:11 while its real length is 1:47:23 - assuming fake title","%1 %2 %3","17","0:02:11","1:47:23"
TCOUNT:1
TINFO:0,2,0,"Feature""##;
    for (log, id) in [
        (fixtures::SINGLE_TITLE_FAKE_CELLS, None),
        (fixtures::FAKE_MSG_FIRST_SINGLE_TITLE, None),
        (missing_id, Some(17)),
    ] {
        let (disc, _, parser) = fixtures::parse_disc(log);
        assert_eq!(parser.unknown_lines(), 0);
        assert_eq!(disc.title_ids(), vec![0]);
        assert!(disc.titles_suspected_fake().is_empty());
        assert!(disc.title(0).unwrap().fake_reports.is_empty());
        assert_eq!(disc.fake_reports.len(), 1);
        assert_eq!(disc.fake_reports[0].title_id, id);
    }
}

#[test]
fn drive_mapping_windows_and_linux_forms() {
    let mut parser = RobotParser::new();
    let events = fixtures::push_all(&mut parser, fixtures::DRV_MULTI);
    assert_eq!(parser.unknown_lines(), 0);
    let disc = DiscInfo::from_events(&events);
    assert_eq!(disc.drives.len(), 8);
    assert!(disc.title_ids().is_empty());

    // 盘符 → disc index（Windows 实测第 7 字段为 `F:`）。
    assert_eq!(disc.drive_index_for_letter('F'), Some(0));
    assert_eq!(disc.drive_index_for_letter('G'), Some(1));
    assert_eq!(disc.drive_index_for_letter('D'), Some(3));
    assert_eq!(disc.drive_index_for_letter('E'), Some(5));
    assert_eq!(disc.drive_index_for_letter('H'), Some(6));
    assert_eq!(disc.drive_index_for_letter('Z'), None);
    assert_eq!(disc.drive_index_for_letter_str("f:/"), Some(0));
    #[cfg(not(target_os = "linux"))]
    assert_eq!(disc.drive_index_for_letter_str("/dev/sr0"), None);
    #[cfg(target_os = "linux")]
    assert_eq!(
        disc.drive_index_for_letter_str("/dev/sr0"),
        Some(7),
        "Linux 下 /dev/sr0 是真实设备路径，应映射到槽位 '0'"
    );

    // 综合查询：盘符优先，其次驱动器名。
    assert_eq!(disc.find_drive_index("F:"), Some(0));
    assert_eq!(disc.find_drive_index(r"\\.\E:"), Some(5));
    assert_eq!(disc.find_drive_index("pioneer bd-rw bdr-ud04"), Some(0));
    assert_eq!(disc.find_drive_index("hl-dt-st"), Some(1));
    assert_eq!(disc.find_drive_index("dv28sv"), Some(3));
    assert_eq!(disc.find_drive_index("nonexistent drive"), None);
    assert_eq!(disc.find_drive_index(""), None);

    // 各类 DRV 形态。
    let loaded_bd = disc.drive(0).expect("drive 0");
    assert_eq!(loaded_bd.visible_label(), "loaded");
    assert_eq!(loaded_bd.media_kind(), MediaKind::BluRay);
    assert_eq!(loaded_bd.drive_letter(), Some('F'));

    let open_tray = disc.drive(1).expect("drive 1");
    assert!(open_tray.is_tray_open());
    assert!(open_tray.is_present());
    assert!(!open_tray.has_disc());
    assert_eq!(open_tray.media_kind(), MediaKind::Unknown);

    let absent = disc.drive(2).expect("drive 2");
    assert!(!absent.is_present());
    assert_eq!(absent.visible_label(), "not_attached");
    assert_eq!(absent.drive_letter(), None);

    let dvd = disc.drive(3).expect("drive 3");
    assert_eq!(dvd.media_kind(), MediaKind::Dvd);
    assert_eq!(dvd.drive_letter(), Some('D'));

    // 6 字段旧形态：无设备路径，驱动器名里也没有盘符 token。
    let no_path = disc.drive(4).expect("drive 4");
    assert!(no_path.device_path.is_none());
    assert_eq!(no_path.drive_letter(), None);
    assert!(no_path.has_disc());
    assert_eq!(no_path.media_kind(), MediaKind::BluRay);

    // `\\.\E:` 设备名与 UHD（flags 28，robot 层面仍归 BD）。
    let windows_path = disc.drive(5).expect("drive 5");
    assert_eq!(windows_path.device_path.as_deref(), Some(r"\\.\E:"));
    assert_eq!(windows_path.drive_letter(), Some('E'));
    assert_eq!(windows_path.media_kind(), MediaKind::BluRay);

    let loading = disc.drive(6).expect("drive 6");
    assert!(loading.has_disc());
    assert_eq!(loading.visible_label(), "loading");

    // Linux 设备名：无 Windows 盘符，按 Linux 槽位解析（'0' = /dev/sr0），不能误匹配。
    let linux = disc.drive(7).expect("drive 7");
    assert_eq!(linux.device_path.as_deref(), Some("/dev/sr0"));
    #[cfg(not(target_os = "linux"))]
    assert_eq!(linux.drive_letter(), None);
    #[cfg(target_os = "linux")]
    assert_eq!(linux.drive_letter(), Some('0'));

    // 有盘驱动列表：0/3/4/5/6(加载中)/7。
    assert_eq!(disc.drives_with_disc().len(), 6);
}

#[test]
fn progress_events_and_percent() {
    let (disc, events, parser) = fixtures::parse_disc(fixtures::PROGRESS);
    assert_eq!(parser.unknown_lines(), 0);
    assert_eq!(events.len(), 5);

    // 中间一次 PRGV 的原始数值（16384/65535 ≈ 25%，32768/65535 ≈ 50%）。
    match &events[3] {
        RobotEvent::Progress {
            current,
            total,
            max,
        } => {
            assert_eq!((*current, *total, *max), (16384, 32768, 65535));
            assert!((percent_of(*current, *max) - 25.0).abs() < 0.01);
            assert!((percent_of(*total, *max) - 50.0).abs() < 0.01);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 阶段标题：PRGC/PRGT，路径里的 `\\` 应解码为 `\`。
    let current_stage = disc.current_stage.as_ref().expect("PRGC");
    assert_eq!(current_stage.kind, StageKind::Current);
    assert_eq!(current_stage.code, 5014);
    assert_eq!(current_stage.id, 0);
    assert_eq!(
        current_stage.text,
        r"Saving 1 titles into directory F:\Video"
    );
    let total_stage = disc.total_stage.as_ref().expect("PRGT");
    assert_eq!(total_stage.kind, StageKind::Total);

    // 模型只保留最近一次进度（最后一条 = 完成）。
    let progress = disc.progress().expect("PRGV");
    assert_eq!(progress.current, 65535);
    assert_eq!(progress.total, 65535);
    assert_eq!(progress.max, 65535);
    assert_eq!(progress.total_percent(), 100.0);
    assert!(progress.is_determinate());
    assert!(progress.is_complete());
    assert_eq!(disc.overall_percent(), Some(100.0));
}

#[test]
fn abnormal_lines_are_counted_without_panic() {
    let mut parser = RobotParser::new();
    let events = fixtures::push_all(&mut parser, fixtures::ABNORMAL);
    assert!(events.is_empty());
    assert_eq!(parser.unknown_lines(), 12);
    assert_eq!(parser.parsed_lines(), 0);
    assert_eq!(parser.total_lines(), 12);
    assert_eq!(parser.last_unknown_line(), Some("random:1,2,3"));
    // 未知行不应产生半成品模型。
    let disc = DiscInfo::from_events(&events);
    assert_eq!(disc, DiscInfo::default());
}

#[test]
fn escaping_and_utf8_are_decoded() {
    let (_disc, events, parser) = fixtures::parse_disc(fixtures::ESCAPES);
    assert_eq!(
        parser.unknown_lines(),
        0,
        "last unknown: {:?}",
        parser.last_unknown_line()
    );
    assert_eq!(events.len(), 3);

    match &events[0] {
        RobotEvent::Msg {
            code,
            count,
            text,
            params,
            ..
        } => {
            assert_eq!(*code, 3307);
            assert_eq!(*count, 2);
            assert_eq!(text, r#"File 00001.m2ts, "Main Feature" added"#);
            assert_eq!(
                params,
                &vec!["00001.m2ts".to_string(), "Main Feature".to_string()]
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }
    match &events[1] {
        RobotEvent::CInfo { id, code, value } => {
            assert_eq!(*id, 2);
            assert_eq!(*code, 0);
            assert_eq!(value, r#"Comma, inside: quoted "name" and F:\Path"#);
        }
        other => panic!("unexpected event: {other:?}"),
    }
    match &events[2] {
        RobotEvent::CInfo { value, .. } => assert_eq!(value, "中文片名：测试，含逗号"),
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn tcount_alias_and_case_insensitive_prefixes() {
    let mut parser = RobotParser::new();
    assert_eq!(parser.push_line("TCOUT:9"), vec![RobotEvent::TitleCount(9)]);
    assert_eq!(
        parser.push_line("tcount:2"),
        vec![RobotEvent::TitleCount(2)]
    );
    let italic_drv = parser.push_line(r#"drv:4,0,999,0,"bd-re test drive","","Z:""#);
    match &italic_drv[0] {
        RobotEvent::Drive(drive) => {
            assert_eq!(drive.index, 4);
            assert_eq!(drive.drive_letter(), Some('Z'));
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(parser.unknown_lines(), 0);
}

#[test]
fn feed_handles_crlf_stream_and_finish() {
    let crlf = fixtures::EMPTY_TRAY_WIN.replace('\n', "\r\n");
    let mut parser = RobotParser::new();
    let mut events = Vec::new();
    // 故意按不规整的 7 字符分片喂入，覆盖跨 chunk 的残行（按字符切，避免切坏 UTF-8）。
    let chars: Vec<char> = crlf.chars().collect();
    for chunk in chars.chunks(7) {
        let chunk: String = chunk.iter().collect();
        events.extend(parser.feed(&chunk));
    }
    events.extend(parser.finish());
    assert_eq!(events.len(), 19);
    assert_eq!(parser.unknown_lines(), 0);
    let disc = DiscInfo::from_events(&events);
    assert_eq!(disc.drives.len(), 16);
    assert_eq!(disc.drive(0).expect("drive 0").drive_letter(), Some('F'));
}

#[test]
fn model_and_events_serialize_to_json_and_back() {
    let (disc, events, _) = fixtures::parse_disc(fixtures::BD_INFO);

    let value = serde_json::to_value(&disc).expect("DiscInfo → JSON");
    assert_eq!(value["disc_type"], serde_json::json!("Blu-ray disc"));
    assert_eq!(value["disc_id"], serde_json::json!("THE_MATRIX"));
    assert_eq!(value["titles"].as_array().map(Vec::len), Some(3));
    assert_eq!(value["titles"][0]["source_mpls"], serde_json::json!(800));
    assert_eq!(
        value["titles"][0]["duration_seconds"],
        serde_json::json!(8178)
    );
    assert_eq!(
        value["titles"][0]["streams"]["1"]["28"]["value"],
        serde_json::json!("eng")
    );
    assert_eq!(value["drives"][0]["device_path"], serde_json::json!("F:"));
    let back: DiscInfo = serde_json::from_value(value).expect("JSON → DiscInfo");
    assert_eq!(back, disc);

    let events_value = serde_json::to_value(&events).expect("events → JSON");
    assert_eq!(events_value[0]["kind"], serde_json::json!("msg"));
    assert_eq!(events_value[0]["data"]["code"], serde_json::json!(1005));
    let events_back: Vec<RobotEvent> = serde_json::from_value(events_value).expect("JSON → events");
    assert_eq!(events_back, events);
}

#[test]
fn duplicate_drive_lines_upsert_by_index() {
    let mut parser = RobotParser::new();
    let events = fixtures::push_all(
        &mut parser,
        r##"DRV:0,0,999,0,"BD-RE A","","F:"
DRV:0,2,999,12,"BD-RE A","NEW_DISC","F:""##,
    );
    let disc = DiscInfo::from_events(&events);
    assert_eq!(disc.drives.len(), 1);
    let drive = disc.drive(0).expect("drive 0");
    assert!(drive.has_disc());
    assert_eq!(drive.disc_name, "NEW_DISC");
}

#[test]
fn utf8_inputs_do_not_panic_in_drive_and_mpls_helpers() {
    // review Blocking 1/2 回归：非 ASCII 输入曾按字节下标切片 panic（panic=abort）。
    for input in [
        "先锋",
        "光驱",
        "蓝光光盘",
        "测试.iso",
        "光盘名",
        "中文.mpls",
    ] {
        assert_eq!(normalize_drive_letter(input), None, "{input:?}");
        assert_eq!(parse_mpls_id(input), None, "{input:?}");
    }
    let (disc, _, parser) = fixtures::parse_disc(fixtures::EMPTY_TRAY_WIN);
    assert_eq!(parser.unknown_lines(), 0);
    assert_eq!(disc.find_drive_index("先锋"), None);
    assert_eq!(disc.find_drive_index("光驱"), None);

    // TINFO/CINFO 值本身是中文 playlist 名/盘名也不能让 apply_event panic。
    let (disc, _, parser) = fixtures::parse_disc(
        r##"TCOUNT:1
CINFO:1,6209,"蓝光光盘"
CINFO:2,0,"中文片名：测试，含逗号"
TINFO:0,2,0,"正片"
TINFO:0,9,0,"1:23:45"
TINFO:0,16,0,"中文.mpls""##,
    );
    assert_eq!(parser.unknown_lines(), 0);
    assert_eq!(disc.name.as_deref(), Some("中文片名：测试，含逗号"));
    // 语言无关 code=6209 → BD（中文 UI 文本不可靠）。
    assert_eq!(disc.media_kind(), MediaKind::BluRay);
    let title = disc.title(0).expect("title 0");
    assert_eq!(title.name.as_deref(), Some("正片"));
    assert_eq!(title.source_mpls, None);
    assert_eq!(title.source_mpls_raw.as_deref(), Some("中文.mpls"));
    assert_eq!(title.duration_seconds, Some(5025));
}

#[test]
fn drive_flags_bitmask_semantics() {
    // review Major 3：flags 是位掩码（1=DVD、2=HD-DVD、4=BD、8=AACS、16=BD+）。
    let mut parser = RobotParser::new();
    let events = fixtures::push_all(
        &mut parser,
        r##"DRV:0,2,999,4,"BD","UNENCRYPTED_BD","F:"
DRV:1,2,999,20,"BD","BD_PLUS_BD","G:"
DRV:2,2,999,0,"DATA","DATA_DISC","H:"
DRV:3,2,999,8,"BD","AACS_ONLY","I:"
DRV:4,3,999,0,"BD","LOADING","J:"
DRV:5,0,999,0,"BD","","K:""##,
    );
    assert_eq!(
        parser.unknown_lines(),
        0,
        "last unknown: {:?}",
        parser.last_unknown_line()
    );
    let disc = DiscInfo::from_events(&events);
    // 无加密 BD（4）与 4|16=20 都是 BD。
    assert_eq!(disc.drive(0).expect("d0").media_kind(), MediaKind::BluRay);
    assert_eq!(disc.drive(1).expect("d1").media_kind(), MediaKind::BluRay);
    // flags=0 不能当 CD；仅加密位不决定媒体类型。
    assert_eq!(disc.drive(2).expect("d2").media_kind(), MediaKind::Unknown);
    assert_eq!(disc.drive(3).expect("d3").media_kind(), MediaKind::Unknown);
    // 加载中（visible=3）不做 flags 推断。
    assert_eq!(disc.drive(4).expect("d4").media_kind(), MediaKind::Unknown);
    let empty = disc.drive(5).expect("d5");
    assert_eq!(empty.media_kind(), MediaKind::Unknown);
    assert!(empty.is_present());
    assert!(!empty.has_disc());
}

#[test]
fn media_kind_uses_disc_type_code_and_drive_identity() {
    // 中文 UI：code 6209 语言无关 → BD。
    let (disc, _, parser) = fixtures::parse_disc(
        r##"CINFO:1,6209,"蓝光光盘"
CINFO:2,0,"矩阵"
TCOUNT:0"##,
    );
    assert_eq!(parser.unknown_lines(), 0);
    assert_eq!(disc.media_kind(), MediaKind::BluRay);

    // 未知 code + 本地化文本 + 多光驱：按 disc_id 匹配第二台 BD 光驱
    // （review Major 6：不能固定取第一台有盘光驱）。
    let (disc, _, parser) = fixtures::parse_disc(fixtures::MULTI_DRIVE_CN);
    assert_eq!(parser.unknown_lines(), 0);
    assert_eq!(disc.drives.len(), 2);
    assert_eq!(disc.drive(0).expect("d0").media_kind(), MediaKind::Dvd);
    assert_eq!(disc.drive(1).expect("d1").media_kind(), MediaKind::BluRay);
    assert_eq!(disc.media_kind(), MediaKind::BluRay);
}

#[test]
fn fake_msg_before_tinfo_is_attributed_at_finalize() {
    // review Major 5：MSG 先于 TINFO 到达也不得创建幽灵标题/误标第一个标题。
    let (disc, _, parser) = fixtures::parse_disc(fixtures::FAKE_MSG_BEFORE_TINFO);
    assert_eq!(
        parser.unknown_lines(),
        0,
        "last unknown: {:?}",
        parser.last_unknown_line()
    );
    assert_eq!(disc.title_ids(), vec![0, 1]);
    assert_eq!(disc.fake_reports.len(), 1);
    assert_eq!(disc.fake_reports[0].title_id, Some(1));
    assert_eq!(disc.titles_suspected_fake(), vec![1]);
    assert!(!disc.title(0).expect("title 0").suspected_fake);
    let fake = disc.title(1).expect("title 1");
    assert_eq!(fake.fake_reports.len(), 1);
    assert_eq!(fake.fake_reports[0].kind, FakeKind::DeclaredLengthMismatch);
    assert_eq!(fake.fake_reports[0].title_id, Some(1));
}

#[test]
fn fake_marker_required_through_parser() {
    // 没有 `assuming fake title` 公共后缀的消息（即使含特征片段）不得误报。
    let (disc, _, parser) = fixtures::parse_disc(
        r##"TCOUNT:1
TINFO:0,2,0,"declared length is Fake cells occupy"
MSG:3026,0,1,"Fake cells occupy 50% of the title","Fake cells occupy %1%% of the title","50""##,
    );
    assert_eq!(parser.unknown_lines(), 0);
    assert!(disc.fake_reports.is_empty());
    assert!(!disc.title(0).expect("title 0").suspected_fake);
}

#[test]
fn rip_summary_5004_with_failures_is_error() {
    // review Major 7：`MSG:5004` 失败数 > 0 → Error；0 保存 → Error。
    let (disc, _, parser) = fixtures::parse_disc(fixtures::RIP_SUMMARY_PARTIAL_FAILURE);
    assert_eq!(parser.unknown_lines(), 0);
    let msg = &disc.messages[0];
    assert_eq!(msg.code, MSG_RIP_COMPLETED);
    assert_eq!(msg.params, vec!["2".to_string(), "1".to_string()]);
    assert_eq!(msg.severity, MsgSeverity::Error);
    assert_eq!(disc.errors().count(), 1);

    let zero = fixtures::parse_disc(
        r##"MSG:5004,0,2,"0 titles saved, 0 failed","%1 titles saved, %2 failed","0","0""##,
    )
    .0;
    assert_eq!(zero.messages[0].severity, MsgSeverity::Error);

    let ok = fixtures::parse_disc(
        r##"MSG:5004,0,2,"2 titles saved, 0 failed","%1 titles saved, %2 failed","2","0""##,
    )
    .0;
    assert_eq!(ok.messages[0].severity, MsgSeverity::Info);
}

#[test]
fn unknown_code_failure_msg_uses_flags_fallback() {
    // review Major 7：未收录 code 的失败消息靠 MSG.flags 的失败位兜底。
    let (disc, _, parser) = fixtures::parse_disc(fixtures::UNKNOWN_FAILURE_MSG);
    assert_eq!(parser.unknown_lines(), 0);
    let msg = &disc.messages[0];
    assert_eq!(msg.code, 5099);
    assert_eq!(msg.flags, 2);
    assert_eq!(msg.severity, MsgSeverity::Error);
    assert!(msg.label.is_none());
    assert_eq!(disc.errors().count(), 1);
}
