//! R102 `cd::offset_search` 单测：合成 PCM + 合成 AccurateRip 数据库向量。
//!
//! 全部离线：不访问光驱、不联网、不运行真实程序。PCM 生成器与
//! `cd::crc` / `cd::online::accuraterip` 单测的确定性 pattern 一致
//! （`value[i] = (i * 2654435761 + seed) mod 2^32`），期望值由本模块与被测
//! 生产函数交叉计算。

use super::*;
use std::collections::BTreeSet;

use crate::cd::crc::{ar_crc_450, ar_crc_v1_v2};
use crate::cd::offsets::DriveOffsetTable;
use crate::cd::online::accuraterip::{ArDatabase, ArRecord, ArTrackChecksums, match_frame450};

/* ─── 合成数据 ──────────────────────────────────────────────────────────── */

/// 与 `cd::crc` 单测一致的确定性 sample-pair 生成器（支持负下标以便构造
/// “被读偏移污染”的 PCM：`R[i] = T[i - drive_offset]`）。
fn pair_value(index: i64, seed: u32) -> u32 {
    (index as u64)
        .wrapping_mul(2_654_435_761)
        .wrapping_add(seed as u64) as u32
}

fn pcm_from(seed: u32, pairs: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(pairs as usize * 4);
    for index in 0..pairs as i64 {
        bytes.extend_from_slice(&pair_value(index, seed).to_le_bytes());
    }
    bytes
}

/// 模拟“读偏移 = `drive_offset`”的光驱读到的 PCM：`R[i] = T[i - drive_offset]`。
fn shifted_pcm(seed: u32, pairs: u64, drive_offset: i32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(pairs as usize * 4);
    for index in 0..pairs as i64 {
        bytes.extend_from_slice(&pair_value(index - drive_offset as i64, seed).to_le_bytes());
    }
    bytes
}

/// 从 `start_pair` 起、长度 `pairs` 的窗口（同样按 `R[i] = T[i - drive_offset]`）。
fn shifted_window(seed: u32, start_pair: i64, pairs: u64, drive_offset: i32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(pairs as usize * 4);
    for index in 0..pairs as i64 {
        bytes.extend_from_slice(
            &pair_value(start_pair + index - drive_offset as i64, seed).to_le_bytes(),
        );
    }
    bytes
}

fn constant_pcm(pairs: u64, value: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(pairs as usize * 4);
    for _ in 0..pairs {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn frame450_of(pcm: &[u8]) -> u32 {
    ar_crc_450(pcm).expect("合成轨足够 451 帧")
}

fn ar_checksums_of(pcm: &[u8], first: bool, last: bool) -> (u32, u32) {
    let checksums = ar_crc_v1_v2(pcm, first, last).expect("PCM 4 字节对齐");
    (checksums.v1, checksums.v2)
}

fn ar_record(entries: &[(u8, u32, u32)]) -> ArRecord {
    ArRecord {
        track_count: entries.len() as u8,
        id1: 0x0010_e284,
        id2: 0x0092_28a3,
        cddb: 0x9809_ff0b,
        tracks: entries
            .iter()
            .map(|(confidence, crc, frame450_crc)| ArTrackChecksums {
                confidence: *confidence,
                crc: *crc,
                frame450_crc: *frame450_crc,
            })
            .collect(),
    }
}

fn database(records: Vec<ArRecord>) -> ArDatabase {
    ArDatabase { records }
}

/// 从“真实”各轨 PCM 构造单条 AR 记录（整轨 v1 + frame450）。
fn database_from_tracks(tracks: &[(&[u8], bool, bool)], confidence: u8) -> ArDatabase {
    let entries: Vec<(u8, u32, u32)> = tracks
        .iter()
        .map(|(pcm, first, last)| {
            let (v1, _v2) = ar_checksums_of(pcm, *first, *last);
            (confidence, v1, frame450_of(pcm))
        })
        .collect();
    database(vec![ar_record(&entries)])
}

/// 单轨音频 PCM 长度：足够覆盖 `450 帧 + 2939 + 1 扇区`（456 帧）并留余量。
const LONG_TRACK_PAIRS: u64 = 270_000;

/// 构造官方 69 B 记录表（测试用；格式与 `cd::offsets` 一致）。
fn drive_table(entries: &[(i16, &str, u32)]) -> DriveOffsetTable {
    let mut bytes = Vec::new();
    for (offset, name, submissions) in entries {
        let mut record = [0u8; 69];
        record[0..2].copy_from_slice(&offset.to_le_bytes());
        let name_bytes = name.as_bytes();
        assert!(name_bytes.len() <= 33, "测试名称过长");
        record[2..2 + name_bytes.len()].copy_from_slice(name_bytes);
        record[35..39].copy_from_slice(&submissions.to_le_bytes());
        bytes.extend_from_slice(&record);
    }
    DriveOffsetTable::parse(&bytes).expect("测试表可解析")
}

/* ─── 基础数学 / 与 crc 模块对接 ────────────────────────────────────────── */

#[test]
fn sector_and_frame450_crc_match_crc_module() {
    let track = pcm_from(7, LONG_TRACK_PAIRS);
    // 单扇区原语 == 整轨第 450 帧起 1 扇区（crc::ar_crc_450）。
    let sector = &track[(FRAME_450_START_PAIR as usize) * 4..][..BYTES_PER_FRAME];
    assert_eq!(sector_weighted_crc(sector).unwrap(), frame450_of(&track));
    assert_eq!(
        frame450_crc_at(&track, FRAME_450_START_PAIR).unwrap(),
        frame450_of(&track)
    );
}

#[test]
fn prefix_frame450_matches_naive_every_offset() {
    let pcm = pcm_from(11, LONG_TRACK_PAIRS);
    let prefix = CrcPrefixSums::new(&pcm).unwrap();
    let center = FRAME_450_START_PAIR;
    for offset in -300i64..=300 {
        let expected = frame450_crc_at(&pcm, (center as i64 + offset) as u64).unwrap();
        let actual = prefix
            .frame450_crc_at((center as i64 + offset) as u64)
            .unwrap();
        assert_eq!(actual, expected, "offset {offset}");
    }
    // 与 CRC 模块的单测向量交叉：整轨偏移 0 == crc::ar_crc_450。
    assert_eq!(
        prefix.frame450_crc_at(center).unwrap(),
        ar_crc_450(&pcm).unwrap()
    );
}

#[test]
fn prefix_track_crc_v1_matches_crc_module_for_first_middle_last() {
    let pcm = pcm_from(13, 300_000);
    let prefix = CrcPrefixSums::new(&pcm).unwrap();
    let pairs = prefix.pair_count();
    for (first, last) in [(true, false), (false, false), (false, true), (true, true)] {
        let expected = ar_crc_v1_v2(&pcm, first, last).unwrap().v1;
        let actual = prefix.track_crc_v1_at(0, pairs, 0, first, last).unwrap();
        assert_eq!(actual, expected, "first={first} last={last}");
    }
}

#[test]
fn prefix_track_crc_v1_recovers_shifted_offset() {
    // 单轨（首+末）场景：R[i] = T[i - d]，在 oi = d 处整轨 v1 == 数据库 v1。
    let pairs = 300_000u64;
    let true_pcm = pcm_from(17, pairs);
    let db = database_from_tracks(&[(&true_pcm, true, true)], 9);
    let db_v1 = db.records[0].tracks[0].crc;
    for drive_offset in [0, 6, 667, -54, 2939, -2939] {
        let shifted = shifted_pcm(17, pairs, drive_offset);
        let prefix = CrcPrefixSums::new(&shifted).unwrap();
        let v1 = prefix
            .track_crc_v1_at(0, pairs, drive_offset, true, true)
            .unwrap();
        assert_eq!(v1, db_v1, "drive_offset {drive_offset}");
        // 偏移 0 不应命中（除非 drive_offset == 0）。
        if drive_offset != 0 {
            let wrong = prefix.track_crc_v1_at(0, pairs, 0, true, true).unwrap();
            assert_ne!(wrong, db_v1);
        }
    }
}

#[test]
fn prefix_rejects_bad_input_without_panicking() {
    assert_eq!(
        CrcPrefixSums::new(&[0u8; 3]),
        Err(OffsetSearchError::UnalignedPcm { bytes: 3 })
    );
    assert!(matches!(
        CrcPrefixSums::new(&[]),
        Err(OffsetSearchError::PcmTooShort { .. })
    ));
    let prefix = CrcPrefixSums::new(&pcm_from(1, 1000)).unwrap();
    assert_eq!(
        prefix.window_crc_at(0, 0),
        Err(OffsetSearchError::EmptyWindow)
    );
    assert!(matches!(
        prefix.frame450_crc_at(999),
        Err(OffsetSearchError::OutOfBounds { .. })
    ));
    // 负偏移把窗口推到缓冲区之前 → OutOfBounds。
    assert!(matches!(
        prefix.track_crc_v1_at(0, 1000, -2000, false, false),
        Err(OffsetSearchError::OutOfBounds { .. })
    ));
    // 与参考实现一致：短到“跳过区间为空”的整轨 CRC 返回 0，而不是报错。
    assert_eq!(
        prefix.track_crc_v1_at(0, 1000, 2939, true, true).unwrap(),
        0
    );
}

#[test]
fn min_track_frames_matches_frame450_window_requirement() {
    assert_eq!(min_track_frames(0), 451);
    assert_eq!(min_track_frames(588), 452);
    assert_eq!(min_track_frames(2939), 456);
    assert_eq!(min_track_frames(-5), 451);
    assert_eq!(min_track_frames(999_999), 456);
}

/* ─── frame450 窗口扫描（fre:ac/cyanrip 滑窗）──────────────────────────── */

#[test]
fn scan_frame450_recovers_offsets_across_full_ar_range() {
    let pairs = LONG_TRACK_PAIRS;
    let true_pcm = pcm_from(23, pairs);
    let db = database_from_tracks(&[(&true_pcm, true, false)], 4);
    let index = ArFrame450Index::from_database(&db);
    for drive_offset in [0, 6, 667, -54, 588, -588, 2939, -2939] {
        let shifted = shifted_pcm(23, pairs, drive_offset);
        let candidates =
            scan_frame450_offsets_in_track(&shifted, 1, 0, AR_OFFSET_RANGE, &index).unwrap();
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.offset)
                .collect::<Vec<_>>(),
            vec![drive_offset],
            "drive_offset {drive_offset}"
        );
        assert!(candidates[0].crc != 0);
        assert!(!candidates[0].records.is_empty());
    }
}

#[test]
fn scan_rejects_zero_crc_silent_pcm() {
    // 全零 PCM 的加权和恒为 0：必须拒绝（AR 规则 crc != 0）。
    let db = database(vec![ar_record(&[(5, 1, 0xDEAD_BEEF)])]);
    let index = ArFrame450Index::from_database(&db);
    let silent = vec![0u8; LONG_TRACK_PAIRS as usize * 4];
    let candidates = scan_frame450_offsets_in_track(&silent, 1, 0, 5, &index).unwrap();
    assert!(candidates.is_empty(), "crc == 0 不得作为候选");
}

#[test]
fn scan_periodic_audio_yields_multiple_candidates() {
    // 恒定 PCM：任意偏移的 frame450 窗口内容相同 → 全部候选命中（歧义）。
    let value = 0x0001_0001u32;
    let true_pcm = constant_pcm(LONG_TRACK_PAIRS, value);
    let db = database_from_tracks(&[(&true_pcm, true, false)], 3);
    let index = ArFrame450Index::from_database(&db);
    let candidates = scan_frame450_offsets_in_track(&true_pcm, 1, 0, 5, &index).unwrap();
    assert_eq!(candidates.len(), 11, "±5 → 11 个候选");
    let scans = vec![TrackScan::new(1, 0, candidates)];
    let aggregated = aggregate_track_scans(&scans);
    assert_eq!(aggregated.len(), 11);
    let outcome =
        outcome_from_candidates(&aggregated, ConfigurationLevel::Verified, None, false, 5);
    assert!(matches!(outcome, OffsetSearchOutcome::Ambiguous { .. }));
}

#[test]
fn scan_short_track_reports_minimum_frames() {
    let pcm = pcm_from(3, 450 * 588); // 450 帧：放不下第 450 帧扇区
    let db = database(vec![ar_record(&[(5, 1, 2)])]);
    let index = ArFrame450Index::from_database(&db);
    let error = scan_frame450_offsets_in_track(&pcm, 7, 0, 0, &index).unwrap_err();
    assert_eq!(
        error,
        OffsetSearchError::TrackTooShort {
            track: 7,
            frames: 450,
            minimum_frames: 451
        }
    );
    // 451 帧但 range 2939 → 需要 456 帧。
    let short = pcm_from(3, 451 * 588);
    let error = scan_frame450_offsets_in_track(&short, 7, 0, 2939, &index).unwrap_err();
    assert!(matches!(error, OffsetSearchError::TrackTooShort { .. }));
}

#[test]
fn scan_rejects_invalid_range() {
    let pcm = pcm_from(5, LONG_TRACK_PAIRS);
    let db = database(vec![ar_record(&[(5, 1, 2)])]);
    let index = ArFrame450Index::from_database(&db);
    assert_eq!(
        scan_frame450_offsets_in_track(&pcm, 1, 0, AR_OFFSET_RANGE + 1, &index),
        Err(OffsetSearchError::InvalidRange {
            range: AR_OFFSET_RANGE + 1
        })
    );
}

#[test]
fn scan_no_match_beyond_ar_range_reports_empty() {
    // 真实偏移 +4000 超出 ±2939：扫不到候选（上层映射 NoMatchInRange）。
    let pairs = LONG_TRACK_PAIRS;
    let true_pcm = pcm_from(29, pairs);
    let db = database_from_tracks(&[(&true_pcm, true, false)], 4);
    let index = ArFrame450Index::from_database(&db);
    let shifted = shifted_pcm(29, pairs, 4000);
    let candidates =
        scan_frame450_offsets_in_track(&shifted, 1, 0, AR_OFFSET_RANGE, &index).unwrap();
    assert!(candidates.is_empty());
}

#[test]
fn frame450_index_and_match_frame450_agree() {
    let true_pcm = pcm_from(31, LONG_TRACK_PAIRS);
    let frame450 = frame450_of(&true_pcm);
    let db = database(vec![
        ar_record(&[(3, 0, frame450), (2, 0, 0)]),
        ar_record(&[(9, 0, frame450.wrapping_add(1))]),
    ]);
    let index = ArFrame450Index::from_database(&db);
    for crc in [0u32, frame450, frame450.wrapping_add(1), 0xDEAD_BEEF] {
        let expected = match_frame450(&db, &[crc]);
        assert_eq!(
            index.matches(0, crc).is_some(),
            expected.first().copied().unwrap_or(false),
            "crc {crc:#x}"
        );
    }
    assert_eq!(index.max_confidence(0), 9);
    assert!(index.has_frame450(0));
    assert!(!index.has_frame450(1));
    assert!(index.any_frame450());
    assert!(!index.has_frame450(99));
}

#[test]
fn verify_frame450_aligned_uses_match_frame450() {
    let true_pcm = pcm_from(37, LONG_TRACK_PAIRS);
    let db = database_from_tracks(&[(&true_pcm, true, false)], 6);
    assert!(verify_frame450_aligned(&db, 0, &true_pcm).unwrap());
    let shifted = shifted_pcm(37, LONG_TRACK_PAIRS, 667);
    assert!(!verify_frame450_aligned(&db, 0, &shifted).unwrap());
    // 越界轨序号：不 panic，返回 false。
    assert!(!verify_frame450_aligned(&db, 5, &true_pcm).unwrap());
}

#[test]
fn verify_full_track_aligned_uses_v1_or_v2() {
    let true_pcm = pcm_from(41, LONG_TRACK_PAIRS);
    let db = database_from_tracks(&[(&true_pcm, true, false)], 6);
    let verdict = verify_full_track_aligned(&db, 0, &true_pcm, true, false).unwrap();
    assert!(verdict.matched);
    assert_eq!(verdict.max_confidence, 6);
    assert_eq!(verdict.record_indices, vec![0]);
    let shifted = shifted_pcm(41, LONG_TRACK_PAIRS, 6);
    let verdict = verify_full_track_aligned(&db, 0, &shifted, true, false).unwrap();
    assert!(!verdict.matched);
}

/* ─── fre:ac 移植 ───────────────────────────────────────────────────────── */

#[test]
fn freac_candidate_offsets_cover_upstream_window() {
    let candidates = freac_candidate_offsets();
    assert_eq!(candidates.len(), 5880);
    assert_eq!(candidates[0], FREAC_MIN_CANDIDATE_OFFSET); // -2940
    assert_eq!(*candidates.last().unwrap(), 2939);
    // 与上游公式逐项一致：i / 4 - 5*588。
    for (index, candidate) in candidates.iter().enumerate() {
        assert_eq!(*candidate, ((index as i32) * 4 / 4) - 5 * 588);
    }
}

#[test]
fn freac_track1_window_recovers_offsets() {
    // 上游固定窗口：track1 第 445 帧起读 11 扇区。
    let window_start_pair = (FREAC_WINDOW_START_FRAME * PAIRS_PER_FRAME) as i64;
    let window_pairs = FREAC_WINDOW_FRAMES as u64 * PAIRS_PER_FRAME as u64;
    let true_pcm = pcm_from(43, LONG_TRACK_PAIRS);
    let db = database_from_tracks(&[(&true_pcm, true, false)], 5);
    let index = ArFrame450Index::from_database(&db);
    for drive_offset in [0, 6, 667, -54, 2939, FREAC_MIN_CANDIDATE_OFFSET] {
        let window = shifted_window(43, window_start_pair, window_pairs, drive_offset);
        let candidates = freac_scan_track1_window(&window, &index, 0).unwrap();
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.offset)
                .collect::<Vec<_>>(),
            vec![drive_offset],
            "drive_offset {drive_offset}"
        );
        // AR 口径版本裁掉 -2940。
        let ar_candidates = freac_scan_track1_ar_range(&window, &index, 0).unwrap();
        if drive_offset == FREAC_MIN_CANDIDATE_OFFSET {
            assert!(ar_candidates.is_empty());
        } else {
            assert_eq!(ar_candidates[0].offset, drive_offset);
        }
    }
}

#[test]
fn freac_window_too_short_is_rejected() {
    let index = ArFrame450Index::default();
    let error = freac_scan_track1_window(&vec![0u8; 10 * BYTES_PER_FRAME], &index, 0).unwrap_err();
    assert!(matches!(
        error,
        OffsetSearchError::PcmTooShort { minimum_bytes, .. } if minimum_bytes == 11 * BYTES_PER_FRAME
    ));
}

#[test]
fn freac_tiebreak_prefers_table_offset() {
    assert_eq!(
        decide_candidates_with_hint(&[6, 667], Some(667)),
        CandidateDecision::Unique {
            offset: 667,
            source: CandidateSource::DriveOffsetTable
        }
    );
    assert_eq!(
        decide_candidates_with_hint(&[54], None),
        CandidateDecision::Unique {
            offset: 54,
            source: CandidateSource::Single
        }
    );
    assert_eq!(
        decide_candidates_with_hint(&[54, 116], Some(667)),
        CandidateDecision::Ambiguous {
            candidates: vec![54, 116],
            table_hint: Some(667)
        }
    );
    assert_eq!(
        decide_candidates_with_hint(&[], None),
        CandidateDecision::Empty
    );
}

#[test]
fn freac_session_intersects_across_discs_until_unique() {
    let mut session = FreacSession::new();
    // 第一张盘两个候选、无表值 → 需要第二张盘。
    assert_eq!(
        session.submit_disc(&[54, 667], None),
        FreacSessionStep::NeedAnotherDisc {
            candidates: vec![54, 667],
            disc_count: 1
        }
    );
    // 第二张盘交集只剩 667 → Verified。
    assert_eq!(
        session.submit_disc(&[667, 6], None),
        FreacSessionStep::Verified {
            offset: 667,
            disc_count: 2,
            via_table: false
        }
    );
}

#[test]
fn freac_session_table_hit_short_circuits_first_disc() {
    let mut session = FreacSession::new();
    assert_eq!(
        session.submit_disc(&[6, 667], Some(667)),
        FreacSessionStep::Verified {
            offset: 667,
            disc_count: 1,
            via_table: true
        }
    );
}

#[test]
fn freac_session_restarts_when_intersection_empty() {
    let mut session = FreacSession::new();
    session.submit_disc(&[6, 667], None);
    // 交集为空：上游下一轮从“无候选”重新累积。
    assert_eq!(
        session.submit_disc(&[54], None),
        FreacSessionStep::NoCandidate { disc_count: 2 }
    );
    assert_eq!(
        session.submit_disc(&[54], None),
        FreacSessionStep::Verified {
            offset: 54,
            disc_count: 3,
            via_table: false
        }
    );
}

#[test]
fn freac_configuration_levels_match_upstream_rules() {
    use ConfigurationLevel::*;
    // Verified：默认保持；检测值为 0/无覆盖时保持 Verified。
    assert_eq!(
        effective_configuration_level(Verified, Some(0), None, false, 0),
        Verified
    );
    assert_eq!(
        effective_configuration_level(Verified, Some(667), None, false, 0),
        ManualOverride
    );
    assert_eq!(
        effective_configuration_level(Verified, Some(667), None, true, 667),
        Verified
    );
    assert_eq!(
        effective_configuration_level(Verified, Some(667), None, true, 6),
        ManualOverride
    );
    // Automatic：表值存在但 ripper 未使用 → Manual。
    assert_eq!(
        effective_configuration_level(Automatic, None, Some(667), false, 0),
        Manual
    );
    assert_eq!(
        effective_configuration_level(Automatic, None, Some(667), true, 667),
        Automatic
    );
    // Unconfigured：ripper 覆盖 → Manual。
    assert_eq!(
        effective_configuration_level(Unconfigured, None, None, true, 6),
        Manual
    );
    assert_eq!(
        effective_configuration_level(Unconfigured, None, None, false, 0),
        Unconfigured
    );
    assert!(Verified.is_verified());
    assert!(!Automatic.is_verified());
    assert_eq!(Verified.as_str(), "verified");
}

/* ─── whipper 移植 ──────────────────────────────────────────────────────── */

#[test]
fn whipper_plan_requires_three_tracks_and_excludes_last() {
    assert_eq!(
        whipper_plan(2),
        Err(OffsetFailure::NotEnoughTracks {
            found: 2,
            minimum: WHIPPER_MIN_TRACKS
        })
    );
    let plan = whipper_plan(3).unwrap();
    assert_eq!(plan.confirmation_tracks, vec![2]);
    assert_eq!(plan.expected_matches, 2);
    let plan = whipper_plan(12).unwrap();
    assert_eq!(
        plan.confirmation_tracks,
        (2..12).collect::<Vec<u8>>(),
        "末轨（12）不参与确认"
    );
    assert_eq!(plan.expected_matches, 11);
    assert_eq!(plan.trial_track, 1);
}

#[test]
fn whipper_verdict_requires_all_but_last_track() {
    let plan = whipper_plan(5).unwrap();
    let all_but_last: BTreeSet<u8> = (1..=4).collect();
    assert_eq!(
        whipper_evaluate(&plan, &all_but_last),
        WhipperVerdict::Confirmed
    );
    // 末轨不参与：包含末轨/不包含都行。
    let with_last: BTreeSet<u8> = (1..=5).collect();
    assert_eq!(
        whipper_evaluate(&plan, &with_last),
        WhipperVerdict::Confirmed
    );
    let missing_one: BTreeSet<u8> = [1u8, 2, 4].into_iter().collect();
    assert_eq!(
        whipper_evaluate(&plan, &missing_one),
        WhipperVerdict::Partial {
            matched: 3,
            expected: 4
        }
    );
    assert_eq!(
        whipper_partial_message(3, 5),
        "only 3 of 5 tracks matched, continuing..."
    );
    assert!(WHIPPER_NO_MATCH_MESSAGE.contains("no matching offset found"));
}

#[test]
fn paranoia_offset_warning_boundaries() {
    assert!(paranoia_offset_warning(0).is_none());
    assert!(paranoia_offset_warning(587).is_none());
    assert!(paranoia_offset_warning(-587).is_none());
    // 正偏移（A[k] = R[k + d]）读到更靠后的样本 → 盘尾 lead-out。
    for offset in [588, 667, 2939] {
        let warning = paranoia_offset_warning(offset).expect("大偏移必须警告");
        assert!(warning.contains("587"), "{warning}");
        // 文案只说明当前抓轨后端行为/盘缘/AR 不受影响，不引用内部缺陷或旧实现。
        assert!(warning.contains("按当前抓轨后端的行为"), "{warning}");
        assert!(warning.contains("相邻轨内容仍逐字节正确"), "{warning}");
        assert!(warning.contains("末轨末尾"), "{warning}");
        assert!(warning.contains("lead-out（盘尾）"), "{warning}");
        assert!(!warning.contains("首轨开头"), "{warning}");
        assert!(!warning.contains("lead-in（盘首）"), "{warning}");
        assert!(warning.contains("AR v1/v2"), "{warning}");
        assert!(!warning.contains("issues/234"), "不得再引用 whipper #234：{warning}");
        assert!(
            !warning.contains("libcdio-paranoia/issues/14"),
            "不得再链接 libcdio #14 作为风险依据：{warning}"
        );
        assert!(warning.contains(&offset.to_string()[..]), "{warning}");
    }
    // 负偏移读到更靠前的样本 → 盘首 lead-in（不得再声称末轨末尾）。
    for offset in [-667, -1164, -2939] {
        let warning = paranoia_offset_warning(offset).expect("大偏移必须警告");
        assert!(warning.contains("首轨开头"), "{warning}");
        assert!(warning.contains("lead-in（盘首）"), "{warning}");
        assert!(!warning.contains("末轨末尾"), "{warning}");
        assert!(!warning.contains("lead-out（盘尾）"), "{warning}");
        assert!(warning.contains(&offset.to_string()[..]), "{warning}");
    }
}

/* ─── cyanrip 移植 ──────────────────────────────────────────────────────── */

#[test]
fn cyanrip_range_schedule_doubles_and_covers_ar_window() {
    let schedule = cyanrip_range_schedule();
    assert_eq!(schedule, vec![6, 12, 24, 48, 96, 192, 384, 768, 1536, 3072]);
    assert_eq!(schedule.last().copied(), Some(CYANRIP_MAX_RANGE_FRAMES));
    assert!(
        CYANRIP_MAX_RANGE_FRAMES * PAIRS_PER_FRAME >= AR_OFFSET_RANGE as u32,
        "最大 range 必须覆盖 ±2939"
    );
    assert_eq!(cyanrip_scan_range_pairs(2), 1176);
    assert_eq!(cyanrip_scan_range_pairs(6), AR_OFFSET_RANGE);
    assert_eq!(cyanrip_scan_range_pairs(3072), AR_OFFSET_RANGE);
}

#[test]
fn cyanrip_probe_confidence_and_reset_semantics() {
    let mut probe = CyanripProbe::new();
    assert_eq!(probe.observe(None), CyanripObservation::NothingFound);
    assert_eq!(
        probe.observe(Some(667)),
        CyanripObservation::FirstFound { offset: 667 }
    );
    assert_eq!(
        probe.observe(Some(667)),
        CyanripObservation::Confirmed {
            offset: 667,
            confidence: 2
        }
    );
    assert_eq!(
        probe.observe(Some(54)),
        CyanripObservation::Replaced {
            previous: 667,
            offset: 54
        }
    );
    assert_eq!(probe.confidence(), 1);
    let finished = probe.finish().unwrap();
    assert_eq!(finished.offset, 54);
    assert_eq!(finished.confidence, 1);
    assert!(!probe.meets_recommended_confidence());
    probe.observe(Some(54));
    assert!(probe.meets_recommended_confidence());
    probe.reset();
    assert!(probe.finish().is_none());
    assert_eq!(probe.confidence(), 0);
}

#[test]
fn cyanrip_track_readiness_follows_upstream_checks() {
    assert_eq!(
        cyanrip_track_readiness(10_000, 6, false),
        CyanripTrackReadiness::NoArEntry
    );
    assert_eq!(
        cyanrip_track_readiness(455, 6, true),
        CyanripTrackReadiness::TooShort {
            frames: 455,
            needed: 456
        }
    );
    assert_eq!(
        cyanrip_track_readiness(456, 6, true),
        CyanripTrackReadiness::Usable
    );
}

#[test]
fn cyanrip_failure_classification_and_messages() {
    assert_eq!(
        cyanrip_classify_failure(6, false, true),
        Some(CyanripFailure::NoArEntry)
    );
    assert_eq!(
        cyanrip_classify_failure(6, true, false),
        Some(CyanripFailure::NoTrackLongEnough)
    );
    assert_eq!(cyanrip_classify_failure(6, true, true), None);
    assert_eq!(
        CyanripFailure::NoArEntry.message(),
        "No track had AccuRip entry, cannot find offset!"
    );
    assert_eq!(
        CyanripFailure::NoTrackLongEnough.message(),
        "No track was long enough, unable to find drive offset!"
    );
    assert_eq!(
        CyanripFailure::RangeExhausted { range: 3072 }.message(),
        "Was not able to find drive offset with a radius of 3072 frames, \
         trying again with a larger radius..."
    );
}

#[test]
fn cyanrip_log_messages_match_upstream_text() {
    assert_eq!(
        cyanrip_found_message(667, 2, false),
        "Offset of +667 found in track 2, trying to confirm with another track"
    );
    assert_eq!(
        cyanrip_found_message(-54, 12, true),
        "Offset of -54 found in track 12"
    );
    assert_eq!(
        cyanrip_confirmed_message(667, 3, 4, true),
        "Offset of +667 confirmed (confidence: 3) in track 4"
    );
    assert_eq!(
        cyanrip_replaced_message(54, 5, 667, false),
        "New offset of +54 found at track 5, scrapping old offset of +667, \
         trying to confirm with another track"
    );
    assert_eq!(
        cyanrip_final_message(667, 4),
        "Drive offset of +667 found (confidence: 4)!"
    );
}

/* ─── 多轨聚合 / 交集 / 可用性 ──────────────────────────────────────────── */

#[test]
fn aggregate_and_intersect_across_tracks() {
    let pairs = LONG_TRACK_PAIRS;
    let track_a = pcm_from(51, pairs);
    let track_b = pcm_from(52, pairs);
    let track_c = pcm_from(53, pairs);
    let db = database(vec![ar_record(&[
        (
            4,
            ar_checksums_of(&track_a, false, false).0,
            frame450_of(&track_a),
        ),
        (
            4,
            ar_checksums_of(&track_b, false, false).0,
            frame450_of(&track_b),
        ),
        (
            4,
            ar_checksums_of(&track_c, false, false).0,
            frame450_of(&track_c),
        ),
    ])]);
    let index = ArFrame450Index::from_database(&db);
    let drive_offset = 667;
    let scan_a = TrackScan::new(
        1,
        0,
        scan_frame450_offsets_in_track(
            &shifted_pcm(51, pairs, drive_offset),
            1,
            0,
            AR_OFFSET_RANGE,
            &index,
        )
        .unwrap(),
    );
    let scan_b = TrackScan::new(
        2,
        1,
        scan_frame450_offsets_in_track(
            &shifted_pcm(52, pairs, drive_offset),
            2,
            1,
            AR_OFFSET_RANGE,
            &index,
        )
        .unwrap(),
    );
    // 第三轨用另一份随机音频（数据库里没有它的 frame450）→ 扫不到候选。
    let scan_c = TrackScan::new(
        3,
        2,
        scan_frame450_offsets_in_track(
            &shifted_pcm(99, pairs, drive_offset),
            3,
            2,
            AR_OFFSET_RANGE,
            &index,
        )
        .unwrap(),
    );
    assert!(scan_c.candidates.is_empty());
    let scans = vec![scan_a.clone(), scan_b.clone()];
    let aggregated = aggregate_track_scans(&scans);
    assert_eq!(aggregated.len(), 1);
    assert_eq!(aggregated[0].offset, drive_offset);
    assert_eq!(aggregated[0].tracks_confirmed, 2);
    assert_eq!(aggregated[0].tracks_total, 2);
    assert!(aggregated[0].is_confirmed_on_all_tracks());
    assert_eq!(aggregated[0].max_confidence, 4);
    assert_eq!(aggregated[0].evidence.len(), 2);
    assert!(aggregated[0].summary_line().contains("+667"));

    // 加入未命中的第三轨：严格交集为空，按轨聚合仍报 2/3。
    let scans = vec![scan_a, scan_b, scan_c];
    assert!(intersect_track_scans(&scans).is_empty());
    let aggregated = aggregate_track_scans(&scans);
    assert_eq!(aggregated.len(), 1);
    assert_eq!(aggregated[0].tracks_confirmed, 2);
    assert_eq!(aggregated[0].tracks_total, 3);
    assert!(!aggregated[0].is_confirmed_on_all_tracks());
}

#[test]
fn scan_offset0_tracks_adapter_matches_track_scan() {
    let pairs = LONG_TRACK_PAIRS;
    let track_a = pcm_from(61, pairs);
    let track_b = pcm_from(62, pairs);
    let db = database_from_tracks(&[(&track_a, false, false), (&track_b, false, false)], 8);
    let drive_offset = -54;
    let track_a_pcm = shifted_pcm(61, pairs, drive_offset);
    let track_b_pcm = shifted_pcm(62, pairs, drive_offset);
    let inputs: Vec<(u8, u8, &[u8])> = vec![
        (2, 0, track_a_pcm.as_slice()),
        (3, 1, track_b_pcm.as_slice()),
    ];
    let candidates = scan_offset0_tracks(&inputs, &db, AR_OFFSET_RANGE).unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].offset, drive_offset);
    assert_eq!(candidates[0].tracks_confirmed, 2);
    assert_eq!(candidates[0].tracks_total, 2);
}

#[test]
fn classify_track_availability_reports_clear_reasons() {
    assert_eq!(
        classify_track_availability(&[], 2000),
        Err(OffsetFailure::NoAudioTracks)
    );
    assert_eq!(
        classify_track_availability(
            &[TrackAvailability {
                frames: 1000,
                has_frame450: false
            }],
            2000
        ),
        Err(OffsetFailure::NoFrame450Data)
    );
    assert_eq!(
        classify_track_availability(
            &[TrackAvailability {
                frames: 400,
                has_frame450: true
            }],
            2000
        ),
        Err(OffsetFailure::TrackTooShort {
            minimum_frames: min_track_frames(2000),
            longest_frames: 400
        })
    );
    assert_eq!(
        classify_track_availability(
            &[TrackAvailability {
                frames: 5000,
                has_frame450: true
            }],
            2000
        ),
        Ok(())
    );
}

/* ─── DriveOffsets 表 tie-break / 统一结局 ──────────────────────────────── */

#[test]
fn decide_candidates_uses_drive_offset_table_tiebreak() {
    let table = drive_table(&[
        (667, "PIONEER  - BD-RW   BDR-UD04", 255),
        (6, "PIONEER  -  BDR-UD04", 1),
        (54, "ASUS     -   DRW-24B1ST", 500),
    ]);
    assert_eq!(
        decide_candidates(&[6, 667], Some(&table), "PIONEER", "BD-RW   BDR-UD04"),
        CandidateDecision::Unique {
            offset: 667,
            source: CandidateSource::DriveOffsetTable
        }
    );
    assert_eq!(
        decide_candidates(&[54], Some(&table), "ASUS", "DRW-24B1ST"),
        CandidateDecision::Unique {
            offset: 54,
            source: CandidateSource::Single
        }
    );
    // 表值不在候选内：保持歧义，表值只作提示。
    assert_eq!(
        decide_candidates(&[54, 116], Some(&table), "PIONEER", "BD-RW   BDR-UD04"),
        CandidateDecision::Ambiguous {
            candidates: vec![54, 116],
            table_hint: Some(667)
        }
    );
    assert!(table_hint(&table, "PIONEER", "BD-RW   BDR-UD04").is_some());
    assert!(table_hint(&table, "UNKNOWN", "NOPE").is_none());
}

#[test]
fn outcome_only_verifies_after_full_track_recheck() {
    let candidate = OffsetCandidate {
        offset: 667,
        max_confidence: 12,
        tracks_confirmed: 2,
        tracks_total: 2,
        evidence: Vec::new(),
    };
    let verified = outcome_from_candidates(
        &[candidate.clone()],
        ConfigurationLevel::Verified,
        None,
        true,
        6,
    );
    match &verified {
        OffsetSearchOutcome::Verified {
            offset, warnings, ..
        } => {
            assert_eq!(*offset, 667);
            assert!(warnings[0].contains("587"), "大偏移应自动附警告");
        }
        other => panic!("应为 Verified：{other:?}"),
    }
    assert!(!verified.is_auto_applicable());
    assert_eq!(verified.status_str(), "verified");

    let suggested = outcome_from_candidates(
        &[candidate.clone()],
        ConfigurationLevel::Verified,
        None,
        false,
        6,
    );
    assert_eq!(suggested.status_str(), "suggested");
    assert!(suggested.summary_line().contains("未通过整轨 AR 复核"));

    let ambiguous = outcome_from_candidates(
        &[
            candidate.clone(),
            OffsetCandidate {
                offset: 54,
                ..candidate.clone()
            },
        ],
        ConfigurationLevel::Verified,
        None,
        false,
        6,
    );
    assert_eq!(ambiguous.status_str(), "ambiguous");
    assert!(ambiguous.summary_line().contains("未自动应用"));

    let no_match = outcome_from_candidates(&[], ConfigurationLevel::Verified, None, false, 2000);
    assert_eq!(no_match.status_str(), "no_match_in_range");
    assert!(no_match.summary_line().contains("±2000"));

    // 表 tie-break 把多候选收敛为唯一，但仍不算 Verified（未复核）。
    let table = drive_table(&[(667, "PIONEER  - BD-RW   BDR-UD04", 255)]);
    let mut candidates = vec![candidate.clone()];
    candidates.push(OffsetCandidate {
        offset: 6,
        ..candidate.clone()
    });
    let decision = decide_candidates(&[667, 6], Some(&table), "PIONEER", "BD-RW   BDR-UD04");
    assert!(matches!(
        decision,
        CandidateDecision::Unique {
            source: CandidateSource::DriveOffsetTable,
            ..
        }
    ));
    let outcome = outcome_from_candidates(
        &candidates,
        ConfigurationLevel::Automatic,
        Some(667),
        false,
        6,
    );
    assert_eq!(outcome.status_str(), "suggested");
    assert_eq!(outcome.offset(), Some(667));
}

#[test]
fn failure_messages_are_actionable_and_never_fake_success() {
    let failures = [
        OffsetFailure::NotInDatabase,
        OffsetFailure::NoAudioTracks,
        OffsetFailure::NoFrame450Data,
        OffsetFailure::TrackTooShort {
            minimum_frames: 456,
            longest_frames: 400,
        },
        OffsetFailure::NoMatchInRange { range: 2000 },
        OffsetFailure::Ambiguous {
            candidates: vec![54, 667],
        },
        OffsetFailure::NotEnoughTracks {
            found: 2,
            minimum: 3,
        },
        OffsetFailure::Cancelled,
    ];
    for failure in failures {
        let message = failure.message();
        assert!(!message.is_empty());
        assert_eq!(failure.to_string(), message);
        assert!(!failure.label().is_empty());
    }
    assert!(
        OffsetFailure::Ambiguous {
            candidates: vec![54, 667]
        }
        .message()
        .contains("绝不自动应用")
    );
}

/* ─── CUETools：整盘 “Offsetted by N” ───────────────────────────────────── */

fn disc_spans(track_pairs: u64, tracks: usize) -> Vec<TrackSpan> {
    (0..tracks)
        .map(|index| TrackSpan {
            track_number: (index + 1) as u8,
            audio_ordinal: index as u8,
            start_pair: track_pairs * index as u64,
            pairs: track_pairs,
            first_audio: index == 0,
            last_audio: index == tracks - 1,
        })
        .collect()
}

fn disc_database(pcm: &[u8], spans: &[TrackSpan], confidence: u8) -> ArDatabase {
    let entries: Vec<(u8, u32, u32)> = spans
        .iter()
        .map(|span| {
            let slice =
                &pcm[span.start_pair as usize * 4..(span.start_pair + span.pairs) as usize * 4];
            let (v1, _v2) = ar_checksums_of(slice, span.first_audio, span.last_audio);
            (confidence, v1, frame450_of(slice))
        })
        .collect();
    database(vec![ar_record(&entries)])
}

#[test]
fn offsetted_report_finds_shifted_disc_offsets() {
    let track_pairs = 270_000u64;
    let tracks = 3usize;
    let total_pairs = track_pairs * tracks as u64;
    let spans = disc_spans(track_pairs, tracks);
    let true_pcm = pcm_from(71, total_pairs);
    let db = disc_database(&true_pcm, &spans, 7);
    for drive_offset in [0, 667, -54, 2939, -2939] {
        let pcm = shifted_pcm(71, total_pairs, drive_offset);
        let report =
            find_offsetted_offsets(&pcm, &spans, &db, AR_OFFSET_RANGE, MAX_REPORTED_OFFSETS)
                .unwrap();
        assert_eq!(report.audio_tracks, tracks as u32);
        assert_eq!(report.searched_range, AR_OFFSET_RANGE);
        if drive_offset == 0 {
            assert!(
                report.offsetted.is_empty(),
                "偏移 0 不列入 Offsetted by N（由 zero_offset 状态表达）"
            );
            assert!(report.zero_offset.all_matched);
        } else {
            let matched = report
                .offsetted
                .iter()
                .find(|matched| matched.offset == drive_offset)
                .unwrap_or_else(|| panic!("应报告 Offsetted by {drive_offset}: {report:?}"));
            assert_eq!(matched.matched_tracks, tracks as u32);
            assert_eq!(matched.max_confidence, 7);
            assert!(
                report
                    .render_lines()
                    .iter()
                    .any(|line| line == &format!("Offsetted by {}:", drive_offset))
            );
            assert!(!report.zero_offset.all_matched);
        }
    }
}

#[test]
fn offsetted_report_caps_at_16_and_renders_upstream_text() {
    // 恒定 PCM：任意偏移的整轨/帧450 CRC 都相同 → 所有偏移命中，触发 16 条上限。
    let track_pairs = 60_000u64;
    let tracks = 2usize;
    let total_pairs = track_pairs * tracks as u64;
    let constant = constant_pcm(total_pairs, 0x0101_0101);
    let spans = disc_spans(track_pairs, tracks);
    let db = disc_database(&constant, &spans, 2);
    let report = find_offsetted_offsets(&constant, &spans, &db, 100, MAX_REPORTED_OFFSETS).unwrap();
    assert!(report.truncated, "超过 16 个偏移必须截断：{report:?}");
    assert_eq!(report.offsetted.len(), MAX_REPORTED_OFFSETS);
    let lines = report.render_lines();
    assert!(
        lines
            .iter()
            .any(|line| line == "More than 16 offsets match!")
    );
    assert!(report.summary_line().contains("截断"));
}

#[test]
fn offsetted_report_rejects_invalid_range_and_short_pcm() {
    let spans = disc_spans(10_000, 1);
    let pcm = pcm_from(73, 10_000);
    let db = database(vec![ar_record(&[(1, 1, frame450_of(&pcm))])]);
    assert_eq!(
        find_offsetted_offsets(&pcm, &spans, &db, AR_OFFSET_RANGE + 1, 16),
        Err(OffsetSearchError::InvalidRange {
            range: AR_OFFSET_RANGE + 1
        })
    );
    assert!(matches!(
        find_offsetted_offsets(&[0u8; 3], &spans, &db, 10, 16),
        Err(OffsetSearchError::UnalignedPcm { .. })
    ));
}

#[test]
fn offsetted_report_zero_offset_uses_v1_or_v2() {
    let track_pairs = 80_000u64;
    let spans = disc_spans(track_pairs, 2);
    let total_pairs = track_pairs * 2;
    let true_pcm = pcm_from(79, total_pairs);
    // 第一条记录用 v1，第二条记录用 v2：任一命中都算 accurately ripped。
    let v1_db = disc_database(&true_pcm, &spans, 3);
    let mut records = v1_db.records.clone();
    let v2_entries: Vec<(u8, u32, u32)> = spans
        .iter()
        .map(|span| {
            let slice = &true_pcm
                [span.start_pair as usize * 4..(span.start_pair + span.pairs) as usize * 4];
            let (_v1, v2) = ar_checksums_of(slice, span.first_audio, span.last_audio);
            (5, v2, frame450_of(slice))
        })
        .collect();
    records.push(ar_record(&v2_entries));
    let db = database(records);
    let report = find_offsetted_offsets(&true_pcm, &spans, &db, 100, 16).unwrap();
    assert!(report.zero_offset.all_matched);
    assert_eq!(report.zero_offset.v2_matched_tracks, 2);
}

/* ─── 边界/容器辅助 ──────────────────────────────────────────────────────── */

#[test]
fn offset_and_summary_formatting_is_stable() {
    assert_eq!(offset_text(667), "+667");
    assert_eq!(offset_text(-54), "-54");
    assert_eq!(offset_text(0), "+0");
    let candidate = OffsetCandidate {
        offset: -54,
        max_confidence: 4,
        tracks_confirmed: 1,
        tracks_total: 3,
        evidence: Vec::new(),
    };
    assert_eq!(candidate.offset_text(), "-54");
    assert!(candidate.summary_line().contains("-54"));
    assert!(!candidate.is_confirmed_on_all_tracks());
}

#[test]
fn track_span_frame450_position_is_track_relative() {
    let span = TrackSpan {
        track_number: 4,
        audio_ordinal: 3,
        start_pair: 10_000,
        pairs: 20_000,
        first_audio: false,
        last_audio: false,
    };
    assert_eq!(span.frame_450_pair(), 10_000 + 450 * PAIRS_PER_FRAME as u64);
}

/// 供 [`freac_configuration_levels_match_upstream_rules`] 断言枚举编码顺序。
impl ConfigurationLevel {
    fn default_code_order() -> [u8; 5] {
        [
            ConfigurationLevel::Unconfigured.code(),
            ConfigurationLevel::Automatic.code(),
            ConfigurationLevel::Manual.code(),
            ConfigurationLevel::ManualOverride.code(),
            ConfigurationLevel::Verified.code(),
        ]
    }
}
