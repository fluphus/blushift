//! R113：EAC 911 参考盘离线校准离线单测（不访问光驱/网络/真实工具）。

use super::*;
use crate::cd::calibrate::CalibrationMethod;
use crate::cd::ids::cddb_id;
use crate::cd::toc::Toc;

/* ─── 工具 ─────────────────────────────────────────────────────────────── */

struct TestClock {
    now: std::sync::Mutex<u64>,
}

impl TestClock {
    fn new() -> Self {
        Self {
            now: std::sync::Mutex::new(0),
        }
    }

    fn advance(&self, millis: u64) {
        *self.now.lock().unwrap() += millis;
    }
}

impl CalibrationClock for TestClock {
    fn now_ms(&self) -> u64 {
        *self.now.lock().unwrap()
    }
}

/// 确定性伪随机 PCM（LCG；同一长度/起点结果稳定）。
fn pseudo_audio(len: usize) -> Vec<u8> {
    let mut state: u32 = 0x1234_5678;
    let mut bytes = Vec::with_capacity(len);
    for _ in 0..len {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        bytes.push((state >> 24) as u8);
    }
    bytes
}

/// 固定 32 B 指纹（可读、易比较）。
fn test_fingerprint() -> [u8; FINGERPRINT_BYTES] {
    let mut fingerprint = [0u8; FINGERPRINT_BYTES];
    for (index, byte) in fingerprint.iter_mut().enumerate() {
        *byte = (index as u8) * 7 + 3;
    }
    fingerprint
}

fn table_with_entry(disc_id: u32, fingerprint: [u8; FINGERPRINT_BYTES]) -> ReferenceDiscTable {
    ReferenceDiscTable::from_entries(
        vec![ReferenceDiscEntry {
            index: 0,
            va: 0x006B_9464,
            title: " Bjork - Debut".to_string(),
            disc_id,
            fingerprint,
            ean: None,
        }],
        ReferenceTableSource::Embedded,
    )
    .expect("测试表非空")
}

fn entry(disc_id: u32, fingerprint: [u8; FINGERPRINT_BYTES], title: &str) -> ReferenceDiscEntry {
    ReferenceDiscEntry {
        index: 0,
        va: 0,
        title: title.to_string(),
        disc_id,
        fingerprint,
        ean: None,
    }
}

fn base_config() -> EacReferenceConfig {
    EacReferenceConfig {
        reference_zero_pair: DEFAULT_REFERENCE_ZERO_PAIR,
        stability_reads: 1,
        known_offset: None,
        setup_warnings: Vec::new(),
    }
}

fn input<'a>(
    toc: &'a Toc,
    options: &'a CalibrationOptions,
    config: &'a EacReferenceConfig,
) -> EacReferenceInput<'a> {
    EacReferenceInput {
        drive: 'E',
        toc,
        identity: None,
        reference_disc: None,
        options,
        config,
    }
}

fn run(
    toc: &Toc,
    table: &ReferenceDiscTable,
    reader: &mut dyn ReferenceSectorReader,
    config: &EacReferenceConfig,
) -> CalibrationReport {
    let options = CalibrationOptions::default();
    let input = input(toc, &options, config);
    let clock = TestClock::new();
    run_eac_reference_calibration(&input, table, reader, &clock, &|| false, &mut |_| {})
}

/// 把 `audio` 的绝对字节按读偏移 `shift_pairs` 模拟成 cyanrip `-s 0` 的原始 PCM。
///
/// 契约（R94/R111）：`raw[i] = audio[i − shift]`，即
/// - `shift > 0`（正偏移）：丢弃 true audio 开头 `shift` 个 pair，raw 开头补静音；
/// - `shift < 0`（负偏移）：丢弃 true audio 末尾 `|shift|` 个 pair，raw 开头是
///   true audio 的 `|shift|` 位置（旧实现 `max(0)` 把负偏移静默当成 0，导致
///   “负读偏移”回归测试实际测的是 0 偏移）。
fn shift_audio(audio: &[u8], shift_pairs: i32) -> Vec<u8> {
    let mut raw = vec![0u8; audio.len()];
    let shift_bytes = (shift_pairs as i64) * BYTES_PER_PAIR as i64;
    if shift_bytes >= 0 {
        let shift = shift_bytes as usize;
        if shift < audio.len() {
            raw[shift..].copy_from_slice(&audio[..audio.len() - shift]);
        }
    } else {
        let shift = (-shift_bytes) as usize;
        if shift < audio.len() {
            raw[..audio.len() - shift].copy_from_slice(&audio[shift..]);
        }
    }
    raw
}

/// 单轨 fake reader：每次调用返回一条完整轨 PCM（可给多次读取不同结果）。
struct FakeReader {
    responses: Vec<Vec<(u8, Vec<u8>)>>,
    calls: usize,
    /// 记录每次调用请求的轨道号（校验读取计划）。
    requested: std::sync::Mutex<Vec<Vec<u8>>>,
}

impl FakeReader {
    fn new(responses: Vec<Vec<(u8, Vec<u8>)>>) -> Self {
        Self {
            responses,
            calls: 0,
            requested: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl ReferenceSectorReader for FakeReader {
    fn read_tracks(
        &mut self,
        _drive: &str,
        _toc: &Toc,
        tracks: &[u8],
        settings: &ReadSettings,
        _progress: &mut dyn FnMut(RipProgress),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<CapturedDisc, BackendError> {
        assert_eq!(
            settings.read_offset, 0,
            "EAC 参考段读取必须使用偏移 0（原始流）"
        );
        self.requested.lock().unwrap().push(tracks.to_vec());
        let Some(response) = self.responses.get(self.calls) else {
            return Err(BackendError::read_error("fake reader 没有更多响应"));
        };
        self.calls += 1;
        let mut captured_tracks = Vec::new();
        for (number, pcm) in response {
            captured_tracks.push(crate::cd::backend::CapturedTrack {
                number: *number,
                pcm_le_bytes: pcm.clone(),
                errors: Vec::new(),
                read_verification: None,
            });
        }
        Ok(CapturedDisc {
            tracks: captured_tracks,
            htoa_pcm: None,
            pre_emphasis_tracks: Vec::new(),
            stall_recovery: None,
        })
    }
}

/// 构造「单音轨参考盘」：轨道 1 `track_start_lba` 起 `frames` 帧，lead-out = start+frames。
fn single_track_toc(track_start_lba: u32, frames: u32) -> Toc {
    Toc::from_starts(&[track_start_lba], track_start_lba + frames).expect("合法 TOC")
}

/// 在 true audio 的绝对 pair 位置写入指纹（pair 相对 audio 缓冲起点）。
fn embed_fingerprint(audio: &mut [u8], pair: usize, fingerprint: &[u8; FINGERPRINT_BYTES]) {
    let start = pair * BYTES_PER_PAIR;
    audio[start..start + FINGERPRINT_BYTES].copy_from_slice(fingerprint);
}

/* ─── 数据表（CSV）──────────────────────────────────────────────────────── */

#[test]
fn embedded_table_sha256_rows_and_unique_ids_match_reference() {
    assert_eq!(
        embedded_table_sha256(),
        EAC_REFERENCE_TABLE_SHA256,
        "内置 CSV 必须与来源文件逐字节一致（SHA-256）"
    );
    let table = load_embedded_table().expect("内置表应能解析");
    assert_eq!(table.len(), EAC_REFERENCE_TABLE_ROWS);
    assert_eq!(table.len(), 911);
    assert_eq!(table.unique_disc_ids(), 893);
    assert_eq!(*table.source(), ReferenceTableSource::Embedded);
    // 行数 = 表头 + 911 条。
    let body = std::str::from_utf8(EAC_REFERENCE_TABLE_BYTES)
        .expect("UTF-8")
        .lines()
        .count();
    assert_eq!(body, 912);
    // 排序/索引连续 0..=910。
    for (index, entry) in table.entries().iter().enumerate() {
        assert_eq!(entry.index as usize, index);
        assert_eq!(
            entry.va,
            0x006B_9464 + (index as u32) * 0xC4,
            "va 必须为 0x6B9464 + index*0xC4（仅溯源）"
        );
        assert_eq!(entry.fingerprint.len(), FINGERPRINT_BYTES);
    }
}

#[test]
fn embedded_table_first_rows_and_quoted_titles_parse_exactly() {
    let table = load_embedded_table().expect("内置表应能解析");
    let entries = table.entries();
    // 首 3 行（原始 title 带 EAC 表的前导空格；展示用 display_title 去掉）。
    assert_eq!(entries[0].disc_id, 0xA80C_7F0C);
    assert_eq!(entries[0].title, " Bjork - Debut");
    assert_eq!(entries[0].display_title(), "Bjork - Debut");
    assert_eq!(entries[0].ean, None);
    assert_eq!(
        &entries[0].fingerprint[..8],
        &[0x68, 0x01, 0x9e, 0x09, 0x4c, 0x01, 0x4d, 0x09]
    );
    assert_eq!(entries[1].disc_id, 0xDF10_FD0F);
    assert_eq!(entries[1].display_title(), "Soundtrack - Titanic");
    assert_eq!(entries[2].disc_id, 0xAC0E_A30D);
    assert_eq!(
        entries[2].display_title(),
        "Rolling Stones - Bridges To Babylon"
    );
    // 第 4 行标题含逗号 → RFC4180 引号字段。
    assert_eq!(entries[3].disc_id, 0x1912_1513);
    assert_eq!(entries[3].title, " ABBA - Gold, Greatest Hits");
    assert_eq!(entries[3].display_title(), "ABBA - Gold, Greatest Hits");
    // EAN：第 78 行有真实条码；末行是全零占位 → None。
    let with_ean = entries
        .iter()
        .find(|entry| entry.index == 78)
        .expect("index 78");
    assert_eq!(with_ean.ean.as_deref(), Some("7567921120208"));
    let no_ean = entries
        .iter()
        .find(|entry| entry.index == 910)
        .expect("index 910");
    assert_eq!(no_ean.disc_id, 0xA40C_B00C);
    assert_eq!(no_ean.ean, None, "全零 EAN 占位必须解析为 None");
    // 19 条带引号（含逗号）标题。
    let quoted = entries
        .iter()
        .filter(|entry| entry.title.trim().contains(','))
        .count();
    assert_eq!(quoted, 19);
}

#[test]
fn csv_parser_supports_rfc4180_escaped_quotes_and_rejects_malformed() {
    let text = "index,va,title,disc_id,pattern_hex,extra\r\n\
                0,0x006B9464,\" A, \"\"quoted\"\" title\",0xA80C7F0C,68019e094c014d0915012f09f50002099d00ce087d009b082f0068081f002b08,\r\n";
    let table = parse_reference_csv(text).expect("合法 CSV 应解析");
    assert_eq!(table.len(), 1);
    assert_eq!(table.entries()[0].display_title(), "A, \"quoted\" title");
    // 未闭合引号 → 明确错误。
    let unclosed = "index,va,title,disc_id,pattern_hex,extra\n0,0x1,\"abc,0x2,00,00\n";
    assert!(matches!(
        parse_reference_csv(unclosed),
        Err(EacReferenceError::TableParse { .. })
    ));
    // 列数不对 → 明确错误。
    let bad_columns = "index,va,title,disc_id,pattern_hex,extra\n0,0x1,x,0x2,\n";
    assert!(matches!(
        parse_reference_csv(bad_columns),
        Err(EacReferenceError::TableParse { .. })
    ));
    // 指纹长度不对 → 明确错误。
    let bad_pattern = "index,va,title,disc_id,pattern_hex,extra\n0,0x1,x,0x2,abcd,\n";
    assert!(matches!(
        parse_reference_csv(bad_pattern),
        Err(EacReferenceError::TableParse { .. })
    ));
    // 表头不对 → 明确错误。
    assert!(matches!(
        parse_reference_csv("a,b,c,d,e,f\n"),
        Err(EacReferenceError::TableParse { .. })
    ));
    // 空表（只有表头）→ TableEmpty。
    assert!(matches!(
        parse_reference_csv("index,va,title,disc_id,pattern_hex,extra\n"),
        Err(EacReferenceError::TableEmpty)
    ));
}

#[test]
fn duplicate_disc_id_returns_all_pressings() {
    let table = load_embedded_table().expect("内置表应能解析");
    // 选一个唯一 ID 数 < 911 的重复 ID（表内 893 个唯一 ID）。
    let mut duplicate = None;
    for entry in table.entries() {
        let matches = table.entries_for(entry.disc_id);
        if matches.len() > 1 {
            duplicate = Some(entry.disc_id);
            break;
        }
    }
    let disc_id = duplicate.expect("911 表中应存在重复 discId（893 唯一 ID）");
    let matches = table.entries_for(disc_id);
    assert!(matches.len() >= 2);
    assert!(matches.iter().all(|entry| entry.disc_id == disc_id));
}

/* ─── 指纹扫描（纯 CPU）────────────────────────────────────────────────── */

fn window_with(fingerprint: &[u8; FINGERPRINT_BYTES], pair: usize) -> Vec<u8> {
    let mut window = pseudo_audio(EAC_REFERENCE_WINDOW_BYTES);
    embed_fingerprint(&mut window, pair, fingerprint);
    window
}

#[test]
fn fingerprint_scan_hits_exactly_one_aligned_position() {
    let fingerprint = test_fingerprint();
    let window = window_with(&fingerprint, DEFAULT_REFERENCE_ZERO_PAIR as usize);
    let scan = scan_fingerprint(&window, &fingerprint).expect("窗口合法");
    assert_eq!(scan.matches, vec![DEFAULT_REFERENCE_ZERO_PAIR as usize]);
    assert_eq!(
        scan.offsets(DEFAULT_REFERENCE_ZERO_PAIR),
        vec![0],
        "pair 11079 对应 offset 0"
    );
    // 指纹在首 4 B（pair 0）。
    let window = window_with(&fingerprint, 0);
    assert_eq!(
        scan_fingerprint(&window, &fingerprint).unwrap().matches,
        vec![0]
    );
    // 指纹在最后一个完整可容纳位置（pair 23512 = 94048 B）。
    let last = EAC_REFERENCE_WINDOW_PAIRS - FINGERPRINT_PAIRS;
    let window = window_with(&fingerprint, last);
    assert_eq!(
        scan_fingerprint(&window, &fingerprint).unwrap().matches,
        vec![last]
    );
    // 未命中。
    let window = pseudo_audio(EAC_REFERENCE_WINDOW_BYTES);
    assert!(scan_fingerprint(&window, &fingerprint).unwrap().is_empty());
}

#[test]
fn fingerprint_scan_is_4_byte_aligned_and_crosses_sector_boundary() {
    let fingerprint = test_fingerprint();
    // 从第 18 扇区 +1,980 B 开始（44,316 = 0xAD1C，恰为 EAC 零点字节偏移）→ pair 11,079。
    assert_eq!(DEFAULT_REFERENCE_ZERO_PAIR as usize * 4, 44_316);
    // 跨扇区：pattern 起点在扇区边界前 12 B（4 B 对齐）→ 依赖连续窗口 memcmp。
    let cross_pair = 18 * 588 + 585; // 第 18 扇区 +2340 B，跨入第 19 扇区
    assert_eq!(cross_pair * 4 % 2352, 2340);
    let window = window_with(&fingerprint, cross_pair);
    assert_eq!(
        scan_fingerprint(&window, &fingerprint).unwrap().matches,
        vec![cross_pair]
    );
    // 非 4 B 对齐的注入不命中（扫描步长必须是 4 B/sample-pair）。
    let mut window = pseudo_audio(EAC_REFERENCE_WINDOW_BYTES);
    let unaligned = DEFAULT_REFERENCE_ZERO_PAIR as usize * 4 + 1;
    window[unaligned..unaligned + FINGERPRINT_BYTES].copy_from_slice(&fingerprint);
    assert!(scan_fingerprint(&window, &fingerprint).unwrap().is_empty());
}

#[test]
fn fingerprint_scan_rejects_truncated_window() {
    let fingerprint = test_fingerprint();
    let mut window = pseudo_audio(EAC_REFERENCE_WINDOW_BYTES - 1);
    embed_fingerprint(&mut window, 0, &fingerprint);
    assert!(matches!(
        scan_fingerprint(&window, &fingerprint),
        Err(EacReferenceError::WindowTruncated {
            expected: EAC_REFERENCE_WINDOW_BYTES,
            actual
        }) if actual == EAC_REFERENCE_WINDOW_BYTES - 1
    ));
    // 越界的 pair 下标 → None（不 panic / 不越界读）。
    let window = pseudo_audio(EAC_REFERENCE_WINDOW_BYTES);
    let last = EAC_REFERENCE_WINDOW_PAIRS - FINGERPRINT_PAIRS;
    assert!(fingerprint_at(&window, last).is_some());
    assert!(fingerprint_at(&window, last + 1).is_none());
    assert!(fingerprint_at(&pseudo_audio(8), 0).is_none());
}

/* ─── 偏移公式 / 可配置零点 ────────────────────────────────────────────── */

#[test]
fn offset_formula_matches_frida_vectors_and_configurable_zero_pair() {
    let fingerprint = test_fingerprint();
    // Frida 实测向量：pair = 11760 → +681；+100 → +781；−100 → +581；
    // 以及 0 / ±587 / ±667。
    for (pair, expected) in [
        (11_760usize, 681i32),
        (11_860, 781),
        (11_660, 581),
        (11_079, 0),
        (11_666, 587),
        (10_492, -587),
        (11_746, 667),
        (10_412, -667),
    ] {
        let window = window_with(&fingerprint, pair);
        let scan = scan_fingerprint(&window, &fingerprint).unwrap();
        assert_eq!(
            scan.offsets(DEFAULT_REFERENCE_ZERO_PAIR),
            vec![expected],
            "pair {pair} 的 offset 应为 {expected:+}"
        );
    }
    // 零点可配置：同一 pair 在不同零点下偏移不同（说明 11079 不是写死真相）。
    let window = window_with(&fingerprint, 11_760);
    let outcome = match_entries(
        &[&entry(1, fingerprint, "x")],
        &window,
        10_000,
    )
    .unwrap();
    assert_eq!(
        outcome,
        ReferenceMatchOutcome::Unique {
            offset: 1_760,
            pair_index: 11_760,
            entries_matched: 1,
            entries_total: 1,
            fingerprint_matches: 1,
        }
    );
    assert_eq!(
        EacReferenceConfig::zero_pair_from_value(Some("10000")).unwrap(),
        10_000
    );
    assert_eq!(
        EacReferenceConfig::zero_pair_from_value(None).unwrap(),
        DEFAULT_REFERENCE_ZERO_PAIR
    );
    assert!(matches!(
        EacReferenceConfig::zero_pair_from_value(Some("abc")),
        Err(EacReferenceError::InvalidZeroPair { .. })
    ));
    assert!(matches!(
        EacReferenceConfig::zero_pair_from_value(Some("-1")),
        Err(EacReferenceError::InvalidZeroPair { .. })
    ));
    assert!(matches!(
        EacReferenceConfig::zero_pair_from_value(Some("999999")),
        Err(EacReferenceError::InvalidZeroPair { .. })
    ));
}

#[test]
fn match_entries_aggregates_pressings_and_detects_ambiguity() {
    let fingerprint = test_fingerprint();
    let window = window_with(&fingerprint, 11_760);
    // 单一 entry → unique。
    assert!(matches!(
        match_entries(&[&entry(7, fingerprint, "a")], &window, 11_079).unwrap(),
        ReferenceMatchOutcome::Unique {
            offset: 681,
            entries_matched: 1,
            entries_total: 1,
            ..
        }
    ));
    // 同 ID 多条 pressing、同一指纹/同一偏移 → 仍 unique（entries_matched=2）。
    let first = entry(7, fingerprint, "pressing a");
    let second = entry(7, fingerprint, "pressing b");
    assert!(matches!(
        match_entries(&[&first, &second], &window, 11_079).unwrap(),
        ReferenceMatchOutcome::Unique {
            offset: 681,
            entries_matched: 2,
            entries_total: 2,
            ..
        }
    ));
    // 两条 pressing 指纹不同 → 一条命中、一条 0 命中 → 仍 unique（不冲突）。
    let other = entry(7, [0xEEu8; FINGERPRINT_BYTES], "pressing c");
    assert!(matches!(
        match_entries(&[&first, &other], &window, 11_079).unwrap(),
        ReferenceMatchOutcome::Unique {
            entries_matched: 1,
            entries_total: 2,
            ..
        }
    ));
    // 两条 pressing 各自唯一命中但偏移不同 → Ambiguous。
    let mut window_two = window.clone();
    embed_fingerprint(&mut window_two, 10_000, &[0x11u8; FINGERPRINT_BYTES]);
    let pressing_a = entry(7, fingerprint, "a");
    let pressing_b = entry(7, [0x11u8; FINGERPRINT_BYTES], "b");
    assert!(matches!(
        match_entries(&[&pressing_a, &pressing_b], &window_two, 11_079).unwrap(),
        ReferenceMatchOutcome::Ambiguous { .. }
    ));
    // 同一指纹在窗口内出现多处（周期/静音）→ Ambiguous。
    let mut repeated = window.clone();
    embed_fingerprint(&mut repeated, 5_000, &fingerprint);
    assert!(matches!(
        match_entries(&[&first], &repeated, 11_079).unwrap(),
        ReferenceMatchOutcome::Ambiguous {
            fingerprint_matches: 2,
            ..
        }
    ));
    // 0 命中 → NoMatch。
    let empty_window = pseudo_audio(EAC_REFERENCE_WINDOW_BYTES);
    assert!(matches!(
        match_entries(&[&first], &empty_window, 11_079).unwrap(),
        ReferenceMatchOutcome::NoMatch { entries_total: 1 }
    ));

    // 全零条目遇到一段对齐的静音，也不与有效压片的唯一偏移竞争。
    let mut with_silence = window;
    let blank = entry(7, [0; FINGERPRINT_BYTES], "zero fingerprint");
    embed_fingerprint(&mut with_silence, 11_079, &blank.fingerprint);
    assert_eq!(
        match_entries(&[&blank, &first], &with_silence, 11_079).unwrap(),
        ReferenceMatchOutcome::Unique {
            offset: 681,
            pair_index: 11_760,
            entries_matched: 1,
            entries_total: 2,
            fingerprint_matches: 1,
        }
    );
}

/* ─── DiscID 等价（EAC 公式 vs cd::ids::cddb_id）────────────────────────── */

fn digit_sum(mut value: u64) -> u64 {
    let mut sum = 0;
    while value > 0 {
        sum += value % 10;
        value /= 10;
    }
    sum
}

/// EAC 还原公式（独立实现，用于交叉验证 `ids::cddb_id` 等价性）。
fn eac_formula_cddb_id(toc: &Toc) -> u32 {
    let checksum: u64 = toc
        .tracks()
        .iter()
        .map(|track| digit_sum((track.start_lba as u64 + 150) / 75))
        .sum();
    let total_seconds = (toc.leadout_lba() as u64 + 150) / 75
        - (toc.tracks()[0].start_lba as u64 + 150) / 75;
    (((checksum % 255) as u32) << 24)
        | ((total_seconds as u32) << 8)
        | (toc.len() as u32 & 0xFF)
}

#[test]
fn eac_cddb_formula_is_equivalent_to_ids_module() {
    for starts in [
        vec![0u32],
        vec![0, 15_000],
        vec![150, 8_000, 20_000, 40_000],
        vec![0, 1_234, 56_789, 200_000, 400_000],
    ] {
        let leadout = starts.iter().max().copied().unwrap_or(0) + 20_000;
        let toc = Toc::from_starts(&starts, leadout).expect("合法 TOC");
        assert_eq!(
            cddb_id(&toc).unwrap(),
            eac_formula_cddb_id(&toc),
            "starts={starts:?}：cd::ids::cddb_id 必须与 EAC 公式等价"
        );
    }
    // 真实测试夹具的 CDDB ID（与 R44 XLD 夹具一致；`ids` 既有回归）。
    let fixture = Toc::from_starts(&[0, 7_737, 24_496], 24_496 + 20_000).expect("合法 TOC");
    assert_eq!(cddb_id(&fixture).unwrap(), eac_formula_cddb_id(&fixture));
}

/* ─── 读取计划 / 跨轨拼接 ──────────────────────────────────────────────── */

#[test]
fn read_plan_selects_single_track_and_prechecks_disc_length() {
    // 单轨覆盖参考段。
    let toc = single_track_toc(110_000, 10_000);
    let plan = plan_reference_read(&toc).expect("参考段在音频区内");
    assert_eq!(plan.total_bytes(), EAC_REFERENCE_WINDOW_BYTES);
    assert_eq!(plan.tracks, vec![1]);
    assert_eq!(plan.slices.len(), 1);
    assert_eq!(plan.slices[0].byte_offset, (111_091 - 110_000) as usize * 2352);
    assert_eq!(plan.slices[0].byte_len, EAC_REFERENCE_WINDOW_BYTES);
    // 盘太短 → WindowOutOfRange。
    let short = single_track_toc(110_000, 1_100);
    assert!(matches!(
        plan_reference_read(&short),
        Err(EacReferenceError::WindowOutOfRange { .. })
    ));
    // 无音频轨（数据轨 only）→ NoAudioTracks。
    let data_only = Toc::from_layout(
        &[(0, crate::cd::toc::TrackKind::Data, None)],
        120_000,
    )
    .expect("合法 TOC");
    assert!(matches!(
        plan_reference_read(&data_only),
        Err(EacReferenceError::NoAudioTracks)
    ));
}

#[test]
fn read_plan_cross_track_slices_are_contiguous_and_assembled_by_absolute_lba() {
    // 轨道 1 = 111000..111100（100 帧），轨道 2 = 111100..120000。
    // 参考段 [111091, 111131) 跨轨：9 扇区在轨 1 尾部 + 31 扇区在轨 2。
    let toc = Toc::from_starts(&[111_000, 111_100], 120_000).expect("合法 TOC");
    let plan = plan_reference_read(&toc).expect("参考段应被连续覆盖");
    assert_eq!(plan.tracks, vec![1, 2]);
    assert_eq!(plan.total_bytes(), EAC_REFERENCE_WINDOW_BYTES);
    assert_eq!(plan.slices.len(), 2);
    assert_eq!(plan.slices[0].track_number, 1);
    assert_eq!(plan.slices[0].byte_offset, (111_091 - 111_000) as usize * 2352);
    assert_eq!(plan.slices[0].byte_len, 9 * 2352);
    assert_eq!(plan.slices[1].track_number, 2);
    assert_eq!(plan.slices[1].byte_offset, 0);
    assert_eq!(plan.slices[1].byte_len, 31 * 2352);
    // 拼接：轨 1 PCM 全 0xA1、轨 2 PCM 全 0xB2；窗口前 9 扇区应来自轨 1。
    let frames1 = 100u32;
    let frames2 = 8_900u32;
    let captured = CapturedDisc {
        tracks: vec![
            crate::cd::backend::CapturedTrack {
                number: 1,
                pcm_le_bytes: vec![0xA1; frames1 as usize * 2352],
                errors: Vec::new(),
                read_verification: None,
            },
            crate::cd::backend::CapturedTrack {
                number: 2,
                pcm_le_bytes: vec![0xB2; frames2 as usize * 2352],
                errors: Vec::new(),
                read_verification: None,
            },
        ],
        htoa_pcm: None,
        pre_emphasis_tracks: Vec::new(),
        stall_recovery: None,
    };
    let window = assemble_reference_window(&plan, &captured).expect("拼接应成功");
    assert_eq!(window.len(), EAC_REFERENCE_WINDOW_BYTES);
    assert!(window[..9 * 2352].iter().all(|byte| *byte == 0xA1));
    assert!(window[9 * 2352..].iter().all(|byte| *byte == 0xB2));
    // 截断/缺轨 → WindowTruncated。
    let mut truncated = captured;
    truncated.tracks[1].pcm_le_bytes.truncate(100);
    assert!(matches!(
        assemble_reference_window(&plan, &truncated),
        Err(EacReferenceError::WindowTruncated { .. })
    ));
}

/* ─── run：fake reader 全链路 ───────────────────────────────────────────── */

/// 构造一个「已知指纹 + 偏移 d」的参考盘读取响应。
///
/// - TOC：单音轨 110000 起 10000 帧（真实 LBA 几何）；
/// - true audio：确定性 PCM，指纹在参考窗口 pair `fingerprint_pair`；
/// - 读响应：按驱动偏移 `drive_offset` 模拟 `-s 0` 原始流（正偏移丢开头）。
fn calibration_fixture(
    fingerprint: &[u8; FINGERPRINT_BYTES],
    fingerprint_pair: usize,
    _drive_offset: i32,
) -> (Toc, Vec<u8>, u32) {
    let track_start = 110_000u32;
    let frames = 10_000u32;
    let toc = single_track_toc(track_start, frames);
    let disc_id = cddb_id(&toc).unwrap();
    let audio_len = frames as usize * 2352;
    let mut audio = pseudo_audio(audio_len);
    let absolute_pair = (111_091 - track_start) as usize * 588 + fingerprint_pair;
    embed_fingerprint(&mut audio, absolute_pair, fingerprint);
    (toc, audio, disc_id)
}

/// 单次读取的 fake reader（`responses` 里是每轨 PCM，按 cyanrip `-l` 输出）。
fn single_response(track_number: u8, pcm: Vec<u8>) -> Vec<Vec<(u8, Vec<u8>)>> {
    vec![vec![(track_number, pcm)]]
}

fn run_with_config(
    toc: &Toc,
    table: &ReferenceDiscTable,
    responses: Vec<Vec<(u8, Vec<u8>)>>,
    config: &EacReferenceConfig,
) -> CalibrationReport {
    let mut reader = FakeReader::new(responses);
    let report = run(toc, table, &mut reader, config);
    let requested = reader.requested.lock().unwrap().clone();
    assert_eq!(requested.len(), reader.calls);
    report
}

#[test]
fn run_unique_fingerprint_returns_offset_without_verification_by_default() {
    let fingerprint = test_fingerprint();
    let (toc, audio, disc_id) = calibration_fixture(&fingerprint, 11_079, 681);
    let table = table_with_entry(disc_id, fingerprint);
    let raw = shift_audio(&audio, 681);
    let mut config = base_config();
    config.stability_reads = 2;
    let report = run_with_config(
        &toc,
        &table,
        vec![
            single_response(1, raw.clone()).remove(0),
            single_response(1, raw).remove(0),
        ],
        &config,
    );
    assert_eq!(report.method, CalibrationMethod::EacReference);
    assert_eq!(report.outcome.status_str(), "unique");
    let suggestion = report.suggestion().expect("唯一命中");
    assert_eq!(suggestion.offset, 681);
    assert_eq!(suggestion.method, CalibrationMethod::EacReference);
    assert_eq!(suggestion.eac_fingerprint_matches, Some(1));
    let evidence = report.eac_reference.as_ref().expect("EAC 证据");
    assert_eq!(evidence.disc_id, disc_id);
    assert_eq!(evidence.pair_index, 11_760);
    assert_eq!(evidence.reference_zero_pair, DEFAULT_REFERENCE_ZERO_PAIR);
    assert_eq!(evidence.entries_total, 1);
    assert_eq!(evidence.entries_matched, 1);
    assert_eq!(evidence.fingerprint_matches, 1);
    assert_eq!(evidence.stability_reads, 2);
    assert!(evidence.stability_verified, "两次读取一致应标记稳定校验通过");
    assert!(evidence.tentative, "无交叉验证时必须 tentative");
    assert!(!evidence.cross_check_consistent);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("无法交叉验证")),
        "{:?}",
        report.warnings
    );
    assert!(report.summary_line().contains("tentative"));
    assert_eq!(report.reference_disc.as_deref(), Some("Bjork - Debut"));
}

#[test]
fn run_cross_checks_known_drive_offsets_and_marks_verified() {
    let fingerprint = test_fingerprint();
    // 注意：fixture 的 drive_offset 使用 681，与 EAC 常数一致。
    let (toc, audio, disc_id) = calibration_fixture(&fingerprint, 11_079, 681);
    let table = table_with_entry(disc_id, fingerprint);
    let raw = shift_audio(&audio, 681);

    // 与 DriveOffsets 表一致（容差 0）→ verified。
    let mut config = base_config();
    config.known_offset = Some(KnownOffset {
        offset: 681,
        source: KnownOffsetSource::DriveOffsetsTable,
    });
    let report = run_with_config(&toc, &table, single_response(1, raw.clone()), &config);
    let evidence = report.eac_reference.as_ref().unwrap();
    assert!(evidence.cross_check_consistent);
    assert!(!evidence.tentative);
    assert_eq!(report.suggestion().unwrap().confidence, 1);
    let suggestion = report.suggestion().unwrap();
    assert!(suggestion.is_high_confidence());
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("一致") && warning.contains("已验证")),
        "{:?}",
        report.warnings
    );

    // 容差 ±1：681 vs 682 也算一致。
    config.known_offset = Some(KnownOffset {
        offset: 682,
        source: KnownOffsetSource::AccurateRipCalibration,
    });
    let report = run_with_config(&toc, &table, single_response(1, raw.clone()), &config);
    assert!(!report.eac_reference.as_ref().unwrap().tentative);

    // 与已知值不一致（差 681）→ tentative + 明确 warning，不硬判坏盘。
    config.known_offset = Some(KnownOffset {
        offset: 0,
        source: KnownOffsetSource::DriveOffsetsTable,
    });
    let report = run_with_config(&toc, &table, single_response(1, raw), &config);
    let evidence = report.eac_reference.as_ref().unwrap();
    assert!(!evidence.cross_check_consistent);
    assert!(evidence.tentative);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("参考盘校准与已知表不一致")
                && warning.contains("不要据此判断盘片/驱动有问题")),
        "{:?}",
        report.warnings
    );
    assert!(report.summary_line().contains("tentative"));
}

#[test]
fn run_single_read_is_tentative_and_reports_not_stability_checked() {
    let fingerprint = test_fingerprint();
    let (toc, audio, disc_id) = calibration_fixture(&fingerprint, 11_079, 667);
    let table = table_with_entry(disc_id, fingerprint);
    let report = run_with_config(
        &toc,
        &table,
        single_response(1, shift_audio(&audio, 667)),
        &base_config(),
    );
    let evidence = report.eac_reference.as_ref().unwrap();
    assert_eq!(evidence.stability_reads, 1);
    assert!(!evidence.stability_verified);
    assert!(report.summary_line().contains("tentative"));
}

#[test]
fn run_multiple_fingerprint_hits_is_explicit_no_match() {
    let fingerprint = test_fingerprint();
    let (toc, mut audio, disc_id) = calibration_fixture(&fingerprint, 11_079, 0);
    // 在窗口内再放一份相同指纹（周期音频/同 pattern）。
    let window_start_byte = (111_091 - 110_000) as usize * 2352;
    embed_fingerprint(
        &mut audio,
        (window_start_byte + 3_000 * 4) / 4,
        &fingerprint,
    );
    let table = table_with_entry(disc_id, fingerprint);
    let report = run_with_config(
        &toc,
        &table,
        single_response(1, audio),
        &base_config(),
    );
    assert_eq!(report.outcome.status_str(), "no_match");
    let reason = match &report.outcome {
        CalibrationOutcome::NoMatch(reason) => reason,
        other => panic!("应 NoMatch，实际 {other:?}"),
    };
    assert_eq!(reason.label(), "eac_reference_ambiguous");
}

#[test]
fn run_zero_hits_is_explicit_no_match() {
    let fingerprint = test_fingerprint();
    let (toc, _audio, disc_id) = calibration_fixture(&fingerprint, 11_079, 0);
    let table = table_with_entry(disc_id, fingerprint);
    // 读到一个不含指纹的窗口（确定性 PCM 中不含该 32 B pattern）。
    let frames = 10_000u32;
    let raw = pseudo_audio(frames as usize * 2352);
    let report = run_with_config(&toc, &table, single_response(1, raw), &base_config());
    assert_eq!(report.outcome.status_str(), "no_match");
    let reason = match &report.outcome {
        CalibrationOutcome::NoMatch(reason) => reason,
        other => panic!("应 NoMatch，实际 {other:?}"),
    };
    assert_eq!(reason.label(), "eac_reference_no_match");
    assert!(reason.message().contains("不猜测偏移"));
}

#[test]
fn run_embedded_zero_fingerprint_cannot_verify_an_isolated_silent_span() {
    // 合成 TOC 复现原表条目的 CDDB ID，参考段恰好覆盖整个第 7 轨。
    let toc = Toc::from_starts(
        &[
            0,
            300 * 75 - 150,
            399 * 75 - 150,
            599 * 75 - 150,
            700 * 75 - 150,
            1_290 * 75 - 150,
            EAC_REFERENCE_START_LBA,
            EAC_REFERENCE_START_LBA + EAC_REFERENCE_SECTOR_COUNT,
        ],
        2_474 * 75,
    )
    .unwrap();
    let disc_id = 0x6409_AA08;
    assert_eq!(cddb_id(&toc).unwrap(), disc_id);
    let table = load_embedded_table().unwrap();
    let entries = table.entries_for(disc_id);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].index, 376);
    assert_eq!(entries[0].fingerprint, [0; FINGERPRINT_BYTES]);

    let mut audio = vec![0xA5; EAC_REFERENCE_WINDOW_BYTES];
    embed_fingerprint(&mut audio, 11_760, &entries[0].fingerprint);
    let config = EacReferenceConfig {
        stability_reads: 2,
        known_offset: Some(known_offset(681, KnownOffsetSource::DriveOffsetsTable)),
        ..base_config()
    };
    let mut reader = FakeReader::new(vec![vec![(7, audio.clone())], vec![(7, audio)]]);
    let report = run(&toc, &table, &mut reader, &config);
    assert_eq!(
        report.outcome,
        CalibrationOutcome::NoMatch(NoMatchReason::EacReferenceNoMatch {
            disc_id,
            entries: 1,
        })
    );
    let evidence = report.eac_reference.unwrap();
    assert_eq!(reader.calls, 2);
    assert_eq!(evidence.entries_matched, 0);
    assert_eq!(evidence.fingerprint_matches, 0);
    assert!(!evidence.stability_verified);
    assert!(!evidence.cross_check_consistent);
    assert!(evidence.tentative);
}

#[test]
fn run_disc_not_in_database_is_explicit() {
    let fingerprint = test_fingerprint();
    let (toc, audio, _disc_id) = calibration_fixture(&fingerprint, 11_079, 0);
    // 表里只有一个不同的 DiscID → NotInDatabase。
    let table = table_with_entry(0x1234_5678, fingerprint);
    let report = run_with_config(
        &toc,
        &table,
        single_response(1, shift_audio(&audio, 0)),
        &base_config(),
    );
    let reason = match &report.outcome {
        CalibrationOutcome::NoMatch(reason) => reason,
        other => panic!("应 NoMatch，实际 {other:?}"),
    };
    assert_eq!(reason.label(), "eac_reference_not_in_database");
    assert!(reason.message().contains("不在 EAC 911"));
}

#[test]
fn run_unstable_repeated_read_fails_without_guessing() {
    let fingerprint = test_fingerprint();
    let (toc, audio, disc_id) = calibration_fixture(&fingerprint, 11_079, 681);
    let table = table_with_entry(disc_id, fingerprint);
    let mut config = base_config();
    config.stability_reads = 2;
    // 第 1 次按 681 偏移、第 2 次按 667 偏移（两次读到的位置不同）。
    let report = run(
        &toc,
        &table,
        &mut FakeReader::new(vec![
            vec![(1u8, shift_audio(&audio, 681))],
            vec![(1u8, shift_audio(&audio, 667))],
        ]),
        &config,
    );
    assert_eq!(report.outcome.status_str(), "error");
    match &report.outcome {
        CalibrationOutcome::Failed { code, message } => {
            assert_eq!(*code, "EAC_REF_UNSTABLE");
            assert!(message.contains("稳定校验"), "{message}");
        }
        other => panic!("应 Failed EAC_REF_UNSTABLE，实际 {other:?}"),
    }
}

#[test]
fn run_repeated_read_with_only_one_unique_hit_is_unstable_in_either_order() {
    let fingerprint = test_fingerprint();
    let toc = single_track_toc(EAC_REFERENCE_START_LBA, EAC_REFERENCE_SECTOR_COUNT);
    let table = table_with_entry(cddb_id(&toc).unwrap(), fingerprint);
    let matched = window_with(&fingerprint, 10_412);
    let missing = pseudo_audio(EAC_REFERENCE_WINDOW_BYTES);
    let config = EacReferenceConfig {
        stability_reads: 2,
        known_offset: Some(known_offset(
            -667,
            KnownOffsetSource::AccurateRipCalibration,
        )),
        ..base_config()
    };

    for (first, second, matched_read) in [(&missing, &matched, 2), (&matched, &missing, 1)] {
        let mut reader = FakeReader::new(vec![vec![(1, first.clone())], vec![(1, second.clone())]]);
        let report = run(&toc, &table, &mut reader, &config);
        match &report.outcome {
            CalibrationOutcome::Failed { code, message } => {
                assert_eq!(*code, "EAC_REF_UNSTABLE");
                assert!(message.contains(&format!("第 {matched_read} 次读到偏移 -667")));
                assert!(message.contains("指纹 0 命中"));
            }
            other => panic!("应 Failed EAC_REF_UNSTABLE，实际 {other:?}"),
        }
        let evidence = report.eac_reference.unwrap();
        assert_eq!(reader.calls, 2);
        assert_eq!(evidence.stability_reads, 2);
        assert!(!evidence.stability_verified);
        assert!(!evidence.cross_check_consistent);
        assert!(evidence.tentative);
    }
}

#[test]
fn run_repeated_read_rejects_agreement_on_out_of_range_offset() {
    let fingerprint = test_fingerprint();
    let toc = single_track_toc(EAC_REFERENCE_START_LBA, EAC_REFERENCE_SECTOR_COUNT);
    let table = table_with_entry(cddb_id(&toc).unwrap(), fingerprint);
    let offset = MAX_SEARCH_RANGE as i32 + 1;
    let audio = window_with(
        &fingerprint,
        (DEFAULT_REFERENCE_ZERO_PAIR + offset) as usize,
    );
    let config = EacReferenceConfig {
        stability_reads: 2,
        ..base_config()
    };
    let mut reader = FakeReader::new(vec![vec![(1, audio.clone())], vec![(1, audio)]]);
    let report = run(&toc, &table, &mut reader, &config);
    assert!(matches!(
        report.outcome,
        CalibrationOutcome::Failed {
            code: "EAC_REF_OFFSET_OUT_OF_RANGE",
            ..
        }
    ));
    assert!(!report.eac_reference.unwrap().stability_verified);
}

#[test]
fn run_cancelled_reader_maps_to_cancelled() {
    struct CancelledReader;
    impl ReferenceSectorReader for CancelledReader {
        fn read_tracks(
            &mut self,
            _drive: &str,
            _toc: &Toc,
            _tracks: &[u8],
            _settings: &ReadSettings,
            _progress: &mut dyn FnMut(RipProgress),
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<CapturedDisc, BackendError> {
            Err(BackendError::cancelled())
        }
    }
    let fingerprint = test_fingerprint();
    let (toc, _audio, disc_id) = calibration_fixture(&fingerprint, 11_079, 0);
    let table = table_with_entry(disc_id, fingerprint);
    let options = CalibrationOptions::default();
    let config = base_config();
    let input = input(&toc, &options, &config);
    let clock = TestClock::new();
    let report = run_eac_reference_calibration(
        &input,
        &table,
        &mut CancelledReader,
        &clock,
        &|| true,
        &mut |_| {},
    );
    assert_eq!(report.outcome.status_str(), "cancelled");
}

#[test]
fn run_rejects_invalid_zero_pair_and_out_of_range_window() {
    let fingerprint = test_fingerprint();
    let (toc, audio, disc_id) = calibration_fixture(&fingerprint, 11_079, 0);
    let table = table_with_entry(disc_id, fingerprint);
    let mut config = base_config();
    config.reference_zero_pair = -5;
    let report = run_with_config(
        &toc,
        &table,
        single_response(1, shift_audio(&audio, 0)),
        &config,
    );
    match &report.outcome {
        CalibrationOutcome::Failed { code, .. } => assert_eq!(*code, "EAC_REF_INVALID_ZERO_PAIR"),
        other => panic!("应 Failed EAC_REF_INVALID_ZERO_PAIR，实际 {other:?}"),
    }
    // 盘太短（音频区不足）→ EAC_REF_WINDOW_OUT_OF_RANGE。
    let short_toc = single_track_toc(110_000, 500);
    let short_table = table_with_entry(cddb_id(&short_toc).unwrap(), fingerprint);
    let config = base_config();
    let report = run_with_config(
        &short_toc,
        &short_table,
        single_response(1, vec![0u8; 500 * 2352]),
        &config,
    );
    match &report.outcome {
        CalibrationOutcome::Failed { code, .. } => {
            assert_eq!(*code, "EAC_REF_WINDOW_OUT_OF_RANGE")
        }
        other => panic!("应 Failed EAC_REF_WINDOW_OUT_OF_RANGE，实际 {other:?}"),
    }
}

#[test]
fn table_override_file_loading_and_source_marker() {
    let dir = std::env::temp_dir().join(format!(
        "blushift-eacref-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ref.csv");
    let text = "index,va,title,disc_id,pattern_hex,extra\n\
                0,0x006B9464,\" A, B\",0x12345678,68019e094c014d0915012f09f50002099d00ce087d009b082f0068081f002b08,\n";
    std::fs::write(&path, text).unwrap();
    let table = load_table_from_path(&path).expect("覆盖表应解析");
    assert_eq!(table.len(), 1);
    assert_eq!(table.entries()[0].disc_id, 0x1234_5678);
    assert_eq!(table.entries()[0].display_title(), "A, B");
    assert!(matches!(table.source(), ReferenceTableSource::Override(p) if p == &path));
    // 不存在的文件 → TableIo（明确错误，不回退内置表）。
    assert!(matches!(
        load_table_from_path(&dir.join("missing.csv")),
        Err(EacReferenceError::TableIo { .. })
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/* ─── Wave B（M12②）回归：负偏移 / CD-Extra / 稳定性计数 / actual / 开关 ─── */

#[test]
fn shift_audio_supports_negative_drive_offsets() {
    // 正偏移丢开头；负偏移丢结尾（旧实现把负值当 0，测试实际测的是偏移 0）。
    let audio: Vec<u8> = (0..32u8).collect();
    assert_eq!(
        shift_audio(&audio, 1),
        [vec![0u8; 4], audio[..28].to_vec()].concat()
    );
    assert_eq!(
        shift_audio(&audio, -1),
        [audio[4..].to_vec(), vec![0u8; 4]].concat()
    );
    assert_eq!(shift_audio(&audio, 0), audio);
    // 超过缓冲区的位移 → 全静音（不 panic）。
    assert_eq!(shift_audio(&audio, 100), vec![0u8; 32]);
    assert_eq!(shift_audio(&audio, -100), vec![0u8; 32]);
}

#[test]
fn run_negative_drive_offset_is_detected() {
    let fingerprint = test_fingerprint();
    let (toc, audio, disc_id) = calibration_fixture(&fingerprint, 11_079, -48);
    let table = table_with_entry(disc_id, fingerprint);
    // `raw[i] = audio[i + 48]`：指纹在窗口 pair 11079 - 48 = 11031。
    let report = run_with_config(
        &toc,
        &table,
        single_response(1, shift_audio(&audio, -48)),
        &base_config(),
    );
    let suggestion = report
        .suggestion()
        .unwrap_or_else(|| panic!("负读偏移应唯一命中：{:?}", report.outcome));
    assert_eq!(suggestion.offset, -48);
    let evidence = report.eac_reference.as_ref().expect("EAC 证据");
    assert_eq!(evidence.pair_index, 11_031);
}

#[test]
fn run_cd_extra_disc_uses_audio_leadout_and_excludes_data_track() {
    let fingerprint = test_fingerprint();
    let track_start = 110_000u32;
    let frames = 10_000u32;
    // CD-Extra / Enhanced CD：音频轨 1 后接数据轨（session 间隔 11,400 帧）。
    let toc = Toc::from_layout(
        &[
            (track_start, crate::cd::toc::TrackKind::Audio, None),
            (
                120_000 + crate::cd::toc::SESSION_GAP_FRAMES,
                crate::cd::toc::TrackKind::Data,
                None,
            ),
        ],
        140_000,
    )
    .expect("合法 CD-Extra TOC")
    .with_audio_leadout_override(120_000)
    .expect("已知音频 session 结束位置");
    assert_eq!(toc.audio_track_count(), 1);
    assert_eq!(toc.data_track_count(), 1);
    assert_eq!(toc.audio_leadout_lba(), Some(120_000));

    let disc_id = cddb_id(&toc).unwrap();
    let mut audio = pseudo_audio(frames as usize * 2352);
    let absolute_pair = (111_091 - track_start) as usize * 588 + 11_079;
    embed_fingerprint(&mut audio, absolute_pair, &fingerprint);
    let table = table_with_entry(disc_id, fingerprint);
    let report = run_with_config(
        &toc,
        &table,
        single_response(1, shift_audio(&audio, 667)),
        &base_config(),
    );
    let suggestion = report
        .suggestion()
        .unwrap_or_else(|| panic!("CD-Extra 音频轨应可校准：{:?}", report.outcome));
    assert_eq!(suggestion.offset, 667);
    assert_eq!(report.tracks_used, vec![1], "数据轨不参与读取");
}

#[test]
fn run_repeated_reads_report_no_match_or_ambiguity() {
    let fingerprint = test_fingerprint();
    let toc = single_track_toc(EAC_REFERENCE_START_LBA, EAC_REFERENCE_SECTOR_COUNT);
    let disc_id = cddb_id(&toc).unwrap();
    let table = table_with_entry(disc_id, fingerprint);
    let config = EacReferenceConfig {
        stability_reads: 2,
        ..base_config()
    };
    let missing = pseudo_audio(EAC_REFERENCE_WINDOW_BYTES);
    let matched = window_with(&fingerprint, 11_760);
    let mut ambiguous = matched.clone();
    embed_fingerprint(&mut ambiguous, 10_412, &fingerprint);

    let no_match_reason = NoMatchReason::EacReferenceNoMatch {
        disc_id,
        entries: 1,
    };
    let ambiguous_reason = NoMatchReason::EacReferenceAmbiguous {
        matches: 2,
        offsets: vec![-667, 681],
    };
    for (first, second, reason) in [
        (&missing, &missing, &no_match_reason),
        (&missing, &ambiguous, &ambiguous_reason),
        (&ambiguous, &missing, &ambiguous_reason),
        (&matched, &ambiguous, &ambiguous_reason),
        (&ambiguous, &matched, &ambiguous_reason),
        (&ambiguous, &ambiguous, &ambiguous_reason),
    ] {
        let mut reader = FakeReader::new(vec![vec![(1, first.clone())], vec![(1, second.clone())]]);
        let report = run(&toc, &table, &mut reader, &config);
        assert_eq!(report.outcome, CalibrationOutcome::NoMatch(reason.clone()));
        let evidence = report.eac_reference.unwrap();
        assert_eq!(reader.calls, 2);
        assert_eq!(evidence.stability_reads, 2);
        assert!(!evidence.stability_verified);
    }
}

#[test]
fn assemble_reference_window_reports_actual_assembled_bytes() {
    let toc = Toc::from_starts(&[111_000, 111_100], 120_000).expect("合法 TOC");
    let plan = plan_reference_read(&toc).expect("跨轨参考段");
    let captured_track = |number: u8, pcm: Vec<u8>| crate::cd::backend::CapturedTrack {
        number,
        pcm_le_bytes: pcm,
        errors: Vec::new(),
        read_verification: None,
    };
    let captured_with = |second_pcm: Vec<u8>, include_second: bool| {
        let mut tracks = vec![captured_track(1, vec![0xA1; 100 * 2352])];
        if include_second {
            tracks.push(captured_track(2, second_pcm));
        }
        CapturedDisc {
            tracks,
            htoa_pcm: None,
            pre_emphasis_tracks: Vec::new(),
            stall_recovery: None,
        }
    };
    assemble_reference_window(&plan, &captured_with(vec![0xB2; 8_900 * 2352], true))
        .expect("完整拼接");

    // 第 2 轨被截断为 100 字节：actual = 已拼 9 扇区 + 可取的 100 B。
    let truncated = captured_with(vec![0xB2; 100], true);
    match assemble_reference_window(&plan, &truncated) {
        Err(EacReferenceError::WindowTruncated { expected, actual }) => {
            assert_eq!(expected, EAC_REFERENCE_WINDOW_BYTES);
            assert_eq!(actual, 9 * 2352 + 100, "actual 必须是真正可拼出的字节数");
        }
        other => panic!("应 WindowTruncated，实际 {other:?}"),
    }

    // 第 2 轨完全缺失：actual = 已拼出的 9 扇区。
    let missing = captured_with(Vec::new(), false);
    match assemble_reference_window(&plan, &missing) {
        Err(EacReferenceError::WindowTruncated { actual, .. }) => {
            assert_eq!(actual, 9 * 2352);
        }
        other => panic!("应 WindowTruncated，实际 {other:?}"),
    }
}

#[test]
fn verify_full_track_flag_gates_stability_reads() {
    let fingerprint = test_fingerprint();
    let (toc, audio, disc_id) = calibration_fixture(&fingerprint, 11_079, 681);
    let table = table_with_entry(disc_id, fingerprint);
    let raw = shift_audio(&audio, 681);

    let mut options = CalibrationOptions::default();
    options.verify_full_track = false;
    let mut config = base_config();
    config.stability_reads = 2;
    let calibration_input = input(&toc, &options, &config);
    let mut reader = FakeReader::new(vec![vec![(1u8, raw.clone())]]);
    let clock = TestClock::new();
    let report = run_eac_reference_calibration(
        &calibration_input,
        &table,
        &mut reader,
        &clock,
        &|| false,
        &mut |_| {},
    );
    assert_eq!(
        reader.calls, 1,
        "verify_full_track=false 映射为“不做重复读稳定校验”，必须只读一次"
    );
    let evidence = report.eac_reference.as_ref().expect("EAC 证据");
    assert_eq!(evidence.stability_reads, 1);
    assert!(!evidence.stability_verified);
    assert_eq!(report.suggestion().map(|suggestion| suggestion.offset), Some(681));

    // 开关打开且配置 2 次 → 两次读取、稳定校验通过。
    let mut options = CalibrationOptions::default();
    options.verify_full_track = true;
    let config = EacReferenceConfig {
        reference_zero_pair: DEFAULT_REFERENCE_ZERO_PAIR,
        stability_reads: 2,
        known_offset: None,
        setup_warnings: Vec::new(),
    };
    let calibration_input = input(&toc, &options, &config);
    let mut reader = FakeReader::new(vec![
        vec![(1u8, raw.clone())],
        vec![(1u8, raw)],
    ]);
    let report = run_eac_reference_calibration(
        &calibration_input,
        &table,
        &mut reader,
        &clock,
        &|| false,
        &mut |_| {},
    );
    assert_eq!(reader.calls, 2);
    let evidence = report.eac_reference.as_ref().expect("EAC 证据");
    assert_eq!(evidence.stability_reads, 2);
    assert!(evidence.stability_verified);
}
