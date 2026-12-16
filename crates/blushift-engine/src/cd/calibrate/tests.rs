//! R94 校准核心单测（**全部离线**：Mock PCM 读取器 + Mock/合成 AR 数据库 +
//! 虚拟时钟；不访问光驱、不联网、不运行任何真实程序）。
//!
//! 覆盖任务验收点：唯一命中 / 多候选（含多轨交集）/ 无命中 / AR 未收录 /
//! 网络不可用 / 取消 / 超时 / 不自动应用 / 整轨复核失败与预算不足 / 持久化。

use super::*;
use crate::cd::backend::{BackendError, RipProgress};
use crate::cd::crc::{ar_crc_450, ar_crc_v1_v2};
use crate::cd::ids::accurate_rip_ids;
use crate::cd::online::AccurateRipClient;
use crate::cd::online::accuraterip::{ArRecord, ArTrackChecksums};
use crate::cd::online::clock::TestClock;
use crate::cd::online::http::{HttpResponse, MockTransport};
use crate::cd::toc::{Toc, TrackKind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/* ── 测试工具 ── */

/// 虚拟时钟（由 Mock 读盘器推进；确定性地验证超时）。
struct ManualClock {
    ms: AtomicU64,
}

impl ManualClock {
    fn new() -> Self {
        Self {
            ms: AtomicU64::new(0),
        }
    }

    fn advance(&self, delta: u64) {
        self.ms.fetch_add(delta, Ordering::SeqCst);
    }
}

impl CalibrationClock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.ms.load(Ordering::SeqCst)
    }
}

/// 预置 AR 结果的 Mock 查询源。
struct FakeAr {
    outcome: Mutex<Option<(ArLookup, Option<Duration>)>>,
}

fn fake_ar(outcome: ArLookup) -> FakeAr {
    FakeAr {
        outcome: Mutex::new(Some((outcome, None))),
    }
}

impl ArDatabaseSource for FakeAr {
    fn lookup(&self, _toc: &Toc, _abort: &dyn Fn() -> bool) -> (ArLookup, Option<Duration>) {
        self.outcome.lock().unwrap().take().unwrap_or((
            ArLookup::NotListed(crate::cd::online::ArNotListedReason::NotFound),
            None,
        ))
    }
}

/// 纯音频 3 轨 TOC（每轨 `frames` 帧）。
fn toc_3_tracks(frames: u32) -> Toc {
    Toc::from_starts(&[0, frames, 2 * frames], 3 * frames).unwrap()
}

/// 确定性伪随机 PCM（`pairs` 个 stereo sample-pair）。
fn pattern_pcm(pairs: usize, seed: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(pairs * 4);
    for index in 0..pairs {
        let value = (index as u64)
            .wrapping_mul(2_654_435_761)
            .wrapping_add(seed as u64) as u32;
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// 三条「真理轨道 PCM」（按 TOC 音频轨顺序）。
fn truth_track_pcms(toc: &Toc) -> Vec<(u8, Vec<u8>)> {
    toc.audio_tracks()
        .enumerate()
        .map(|(ordinal, track)| {
            let frames = toc
                .audio_track_length_frames_by_number(track.number)
                .expect("测试 TOC 音频轨");
            (
                track.number,
                pattern_pcm(frames as usize * PAIRS_PER_FRAME, ordinal as u32 + 1),
            )
        })
        .collect()
}

/// 由真理 PCM 构造 AR 数据库（Frame450 + 整轨 CRC 都来自真理 PCM）。
fn database_from_true_pcm(
    track_pcms: &[(u8, Vec<u8>)],
    confidence: u8,
    ids: AccurateRipIds,
) -> ArDatabase {
    let mut entries = Vec::new();
    let last = track_pcms.len() - 1;
    for (ordinal, (_, pcm)) in track_pcms.iter().enumerate() {
        let frame450 = frame450_window_crc(pcm, FRAME_450_START_PAIR as i64).unwrap();
        let checksums = ar_crc_v1_v2(pcm, ordinal == 0, ordinal == last).unwrap();
        entries.push(ArTrackChecksums {
            confidence,
            crc: checksums.v1,
            frame450_crc: frame450,
        });
    }
    ArDatabase {
        records: vec![ArRecord {
            track_count: track_pcms.len() as u8,
            id1: ids.id1,
            id2: ids.id2,
            cddb: ids.cddb,
            tracks: entries,
        }],
    }
}

/// Mock 读盘器：按 cyanrip 的 offset 语义从一条「带左右余量」的后台音频流切片。
///
/// - `read_offset == 0` → 原始未校正流（`R[i] = A[i - d]`）；
/// - `read_offset == true_offset` → 正确对齐的整轨 PCM（供整轨 AR 复核）；
/// - `corrupt_verify` → 非 0 偏移读返回全零（模拟复核失败）。
struct MockReader {
    streams: BTreeMap<u8, Vec<u8>>,
    margin_pairs: usize,
    true_offset: i32,
    corrupt_verify: bool,
    ignore_abort: bool,
    advance_ms_per_read: u64,
    fail_read: bool,
    clock: Arc<ManualClock>,
    reads: Arc<Mutex<Vec<i32>>>,
}

impl Default for MockReader {
    fn default() -> Self {
        Self {
            streams: BTreeMap::new(),
            margin_pairs: 0,
            true_offset: 0,
            corrupt_verify: false,
            ignore_abort: false,
            advance_ms_per_read: 0,
            fail_read: false,
            clock: Arc::new(ManualClock::new()),
            reads: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl MockReader {
    /// 从真理轨道 PCM 构建（模拟真实驱动：`R[i] = A[i - true_offset]`）。
    fn from_true_pcm(
        track_pcms: &[(u8, Vec<u8>)],
        true_offset: i32,
        range: u32,
        clock: Arc<ManualClock>,
    ) -> Self {
        let margin = (range as usize) * 2 + 32;
        let mut streams = BTreeMap::new();
        for (number, pcm) in track_pcms {
            let pairs = pcm.len() / 4;
            let stream_pairs = margin + pairs + margin;
            let mut stream = vec![0u8; stream_pairs * 4];
            for index in 0..stream_pairs {
                let value = if (margin..margin + pairs).contains(&index) {
                    u32::from_le_bytes(
                        pcm[(index - margin) * 4..(index - margin) * 4 + 4]
                            .try_into()
                            .unwrap(),
                    )
                } else {
                    (index as u64)
                        .wrapping_mul(2_246_822_519)
                        .wrapping_add(*number as u64 * 7919) as u32
                };
                stream[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
            }
            streams.insert(*number, stream);
        }
        Self {
            streams,
            margin_pairs: margin,
            true_offset,
            clock,
            ..Self::default()
        }
    }

    fn read_count(&self) -> usize {
        self.reads.lock().unwrap().len()
    }
}

impl CalibrationReader for MockReader {
    fn read_tracks(
        &mut self,
        _drive: &str,
        toc: &Toc,
        tracks: &[u8],
        settings: &ReadSettings,
        progress: &mut dyn FnMut(RipProgress),
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<CapturedDisc, BackendError> {
        self.reads.lock().unwrap().push(settings.read_offset);
        if self.advance_ms_per_read > 0 {
            self.clock.advance(self.advance_ms_per_read);
        }
        if !self.ignore_abort && is_cancelled() {
            return Err(BackendError::cancelled());
        }
        if self.fail_read {
            return Err(BackendError::read_error("模拟读盘失败：盘面损伤"));
        }
        let mut captured = Vec::new();
        for number in tracks {
            let frames = toc
                .audio_track_length_frames_by_number(*number)
                .expect("测试 TOC 音频轨");
            let pairs = frames as usize * PAIRS_PER_FRAME;
            let pcm = if settings.read_offset != 0 && self.corrupt_verify {
                vec![0u8; pairs * 4]
            } else {
                let stream = self
                    .streams
                    .get(number)
                    .unwrap_or_else(|| panic!("mock 缺少轨道 {number} 的音频流"));
                let stream_pairs = stream.len() / 4;
                let start = self.margin_pairs as i64 - self.true_offset as i64
                    + settings.read_offset as i64;
                assert!(start >= 0, "mock 流余量不足（负下标）");
                let start = start as usize;
                if start + pairs > stream_pairs {
                    return Err(BackendError::read_error(format!(
                        "mock 流余量不足：轨道 {number} start={start} pairs={pairs} total={stream_pairs}"
                    )));
                }
                stream[start * 4..(start + pairs) * 4].to_vec()
            };
            progress(RipProgress {
                track_number: *number,
                frames_read: frames as u64,
                frames_total: frames as u64,
                errors: 0,
                ..RipProgress::default()
            });
            captured.push(CapturedTrack {
                number: *number,
                pcm_le_bytes: pcm,
                errors: Vec::new(),
                // R103：校准 mock 后端不产生 `-Z` 重复读取观测。
                read_verification: None,
            });
        }
        Ok(CapturedDisc {
            tracks: captured,
            htoa_pcm: None,
            pre_emphasis_tracks: Vec::new(),
            stall_recovery: None,
        })
    }
}

/// 跑一次校准；返回报告 + 读偏移调用序列。
#[allow(clippy::too_many_arguments)]
fn run_with(
    toc: &Toc,
    options: &CalibrationOptions,
    database: ArDatabase,
    true_offset: i32,
    reader_extra: impl FnOnce(&mut MockReader),
    clock: Arc<ManualClock>,
    user_cancel: &dyn Fn() -> bool,
) -> (CalibrationReport, Arc<Mutex<Vec<i32>>>) {
    let ids = accurate_rip_ids(toc).unwrap();
    let track_pcms = truth_track_pcms(toc);
    let database = if database.records.is_empty() {
        database_from_true_pcm(&track_pcms, 12, ids)
    } else {
        database
    };
    let mut reader =
        MockReader::from_true_pcm(&track_pcms, true_offset, options.range, clock.clone());
    reader_extra(&mut reader);
    let reads = reader.reads.clone();
    let input = CalibrationInput {
        drive: 'E',
        toc,
        identity: None,
        reference_disc: Some("测试参考盘"),
        options,
    };
    let ar_source = fake_ar(ArLookup::Hit(database));
    let mut progress_events = Vec::new();
    let report = run_calibration(
        &input,
        &mut reader,
        &ar_source,
        clock.as_ref(),
        user_cancel,
        &mut |event| progress_events.push(event),
    );
    assert!(!progress_events.is_empty(), "必须产生进度回调");
    (report, reads)
}

fn temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "blushift-calibrate-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn identity(vendor: &str, product: &str) -> DriveIdentity {
    DriveIdentity {
        vendor: vendor.to_string(),
        product: product.to_string(),
        revision: "1.00".to_string(),
        serial_number: None,
        bus_type: None,
        device_type: Some(0x05),
        is_optical: true,
    }
}

/* ── 基础纯函数 ── */

#[test]
fn options_validation_rejects_out_of_range_values() {
    let mut options = CalibrationOptions::default();
    options.validate().unwrap();
    options.range = 0;
    assert!(matches!(
        options.validate(),
        Err(CalibrationOptionsError::Range { .. })
    ));
    options.range = MAX_SEARCH_RANGE + 1;
    assert!(options.validate().is_err());
    options = CalibrationOptions::default();
    options.max_tracks = 0;
    assert!(matches!(
        options.validate(),
        Err(CalibrationOptionsError::MaxTracks { .. })
    ));
    options.max_tracks = 3;
    assert!(options.validate().is_err());
    options = CalibrationOptions::default();
    options.timeout = Duration::from_secs(2);
    assert!(matches!(
        options.validate(),
        Err(CalibrationOptionsError::Timeout { .. })
    ));
    options.timeout = Duration::from_secs(61);
    assert!(options.validate().is_err());
    options = CalibrationOptions::default();
    options.hint_offset = Some(MAX_SEARCH_RANGE as i32 + 1);
    assert!(matches!(
        options.validate(),
        Err(CalibrationOptionsError::Hint { .. })
    ));
}

#[test]
fn frame450_window_matches_ar_crc_450_at_frame_450() {
    let pcm = pattern_pcm(600 * PAIRS_PER_FRAME, 7);
    let window = frame450_window_crc(&pcm, FRAME_450_START_PAIR as i64).unwrap();
    let expected = ar_crc_450(&pcm).unwrap();
    assert_eq!(window, expected, "窗口和必须与 cd::crc::ar_crc_450 一致");
    assert_eq!(frame450_window_crc(&pcm, -1), None);
    assert_eq!(
        frame450_window_crc(&pcm, 600 * PAIRS_PER_FRAME as i64),
        None
    );
    assert_eq!(frame450_window_crc(&pcm[1..], 0), None);
}

#[test]
fn min_track_frames_covers_search_range_and_window() {
    for range in [1u32, 588, 2000, 2939] {
        let frames = min_track_frames(range);
        let pairs = frames as u64 * PAIRS_PER_FRAME as u64;
        let start = FRAME_450_START_PAIR + range as u64;
        assert!(start + FRAME_450_WINDOW_PAIRS as u64 <= pairs);
    }
}

#[test]
fn select_tracks_prefers_short_usable_tracks_with_frame450_data() {
    // 轨 1 太短（400 帧）；轨 2/3 可用；轨 4 数据库无 Frame450 数据。
    let toc = Toc::from_layout(
        &[
            (0, TrackKind::Audio, None),
            (400, TrackKind::Audio, None),
            (1100, TrackKind::Audio, None),
            (2000, TrackKind::Audio, None),
        ],
        3200,
    )
    .unwrap();
    let mut entries = Vec::new();
    for ordinal in 0..4 {
        entries.push(ArTrackChecksums {
            confidence: 5,
            crc: ordinal as u32 + 10,
            frame450_crc: if ordinal == 3 {
                0
            } else {
                ordinal as u32 + 100
            },
        });
    }
    let database = ArDatabase {
        records: vec![ArRecord {
            track_count: 4,
            id1: 1,
            id2: 2,
            cddb: 3,
            tracks: entries,
        }],
    };
    let selected = select_tracks(&toc, &database, &CalibrationOptions::default());
    assert_eq!(
        selected
            .iter()
            .map(|track| track.number)
            .collect::<Vec<_>>(),
        vec![2, 3],
        "轨 1 太短、轨 4 无 Frame450 数据，应选 2/3"
    );
    let mut options = CalibrationOptions::default();
    options.max_tracks = 1;
    let selected = select_tracks(&toc, &database, &options);
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].number, 2);
}

/* ── 核心场景：唯一命中 / 多候选 / 无命中 ── */

#[test]
fn unique_offset_is_detected_and_verified_without_applying() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions::default();
    let (report, reads) = run_with(
        &toc,
        &options,
        ArDatabase::default(),
        667,
        |_| {},
        clock,
        &|| false,
    );
    assert_eq!(
        report.outcome.status_str(),
        "unique",
        "{:?}",
        report.outcome
    );
    let suggestion = report.suggestion().expect("唯一命中");
    assert_eq!(suggestion.offset, 667);
    assert!(suggestion.ar_full_track_verified, "整轨复核应通过");
    assert!(suggestion.is_high_confidence());
    assert!(suggestion.confidence > 0);
    assert!(
        suggestion
            .warnings
            .iter()
            .any(|warning| warning.contains("587") && warning.contains("末轨末尾")),
        "R111：|offset|>587 必须附准确的「末轨末尾可能静音」提示（而非 libcdio 读错位）：{:?}",
        suggestion.warnings
    );
    assert!(report.reference_label().is_some());
    // 两次读盘：偏移 0 一次 + 复核一次；**没有任何写设置副作用**。
    assert_eq!(*reads.lock().unwrap(), vec![0, 667]);
    assert!(report.summary_line().contains("+667"));
    assert!(report.summary_line().contains("AR 命中"));
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("实验性功能")),
        "必须随结果返回实验性风险提示（R96）"
    );
}

#[test]
fn negative_unique_offset_is_detected() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions {
        range: 1000,
        ..CalibrationOptions::default()
    };
    let (report, _) = run_with(
        &toc,
        &options,
        ArDatabase::default(),
        -54,
        |_| {},
        clock,
        &|| false,
    );
    let suggestion = report.suggestion().expect("唯一命中");
    assert_eq!(suggestion.offset, -54);
    assert!(suggestion.ar_full_track_verified);
}

#[test]
fn multi_track_intersection_beats_single_track_noise() {
    // 噪声：轨 1 在 +7 处命中；真值：轨 1+2 在 -33 处同时命中（多轨交集）。
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions {
        verify_full_track: false,
        ..CalibrationOptions::default()
    };
    let ids = accurate_rip_ids(&toc).unwrap();
    let track_pcms = truth_track_pcms(&toc);
    let mut reader = MockReader::from_true_pcm(&track_pcms, 0, options.range, clock.clone());
    let margin = reader.margin_pairs as i64;
    let frame = FRAME_450_START_PAIR as i64 + margin;
    let noise = frame450_window_crc(reader.streams.get(&1).unwrap(), frame + 7).unwrap();
    let hit1 = frame450_window_crc(reader.streams.get(&1).unwrap(), frame - 33).unwrap();
    let hit2 = frame450_window_crc(reader.streams.get(&2).unwrap(), frame - 33).unwrap();
    let database = ArDatabase {
        records: vec![
            ArRecord {
                track_count: 3,
                id1: ids.id1,
                id2: ids.id2,
                cddb: ids.cddb,
                tracks: vec![
                    ArTrackChecksums {
                        confidence: 99,
                        crc: 1,
                        frame450_crc: noise,
                    },
                    ArTrackChecksums {
                        confidence: 1,
                        crc: 2,
                        frame450_crc: 0,
                    },
                    ArTrackChecksums {
                        confidence: 1,
                        crc: 3,
                        frame450_crc: 0,
                    },
                ],
            },
            ArRecord {
                track_count: 3,
                id1: ids.id1,
                id2: ids.id2,
                cddb: ids.cddb,
                tracks: vec![
                    ArTrackChecksums {
                        confidence: 5,
                        crc: 4,
                        frame450_crc: hit1,
                    },
                    ArTrackChecksums {
                        confidence: 7,
                        crc: 5,
                        frame450_crc: hit2,
                    },
                    ArTrackChecksums {
                        confidence: 1,
                        crc: 6,
                        frame450_crc: 0,
                    },
                ],
            },
        ],
    };
    let input = CalibrationInput {
        drive: 'E',
        toc: &toc,
        identity: None,
        reference_disc: None,
        options: &options,
    };
    let ar_source = fake_ar(ArLookup::Hit(database));
    let report = run_calibration(
        &input,
        &mut reader,
        &ar_source,
        clock.as_ref(),
        &|| false,
        &mut |_| {},
    );
    let suggestion = report.suggestion().expect("多轨交集应唯一");
    assert_eq!(suggestion.offset, -33);
    assert_eq!(suggestion.tracks_confirmed, 2);
    assert_eq!(suggestion.tracks_total, 2);
}

#[test]
fn multiple_candidates_are_reported_and_not_resolved() {
    // 两条轨各自在不同偏移命中、互不相交 → 多候选（不猜）。
    let toc = toc_3_tracks(6000);
    let ids = accurate_rip_ids(&toc).unwrap();
    let track_pcms = truth_track_pcms(&toc);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions {
        verify_full_track: false,
        ..CalibrationOptions::default()
    };
    let mut reader = MockReader::from_true_pcm(&track_pcms, 0, options.range, clock.clone());
    let margin = reader.margin_pairs as i64;
    let frame = FRAME_450_START_PAIR as i64 + margin;
    let crc_a = frame450_window_crc(reader.streams.get(&1).unwrap(), frame + 100).unwrap();
    let crc_b = frame450_window_crc(reader.streams.get(&2).unwrap(), frame - 200).unwrap();
    let same_header = |tracks: Vec<ArTrackChecksums>| ArRecord {
        track_count: 3,
        id1: ids.id1,
        id2: ids.id2,
        cddb: ids.cddb,
        tracks,
    };
    let db = ArDatabase {
        records: vec![
            same_header(vec![
                ArTrackChecksums {
                    confidence: 10,
                    crc: 1,
                    frame450_crc: crc_a,
                },
                ArTrackChecksums {
                    confidence: 20,
                    crc: 2,
                    frame450_crc: 0,
                },
                ArTrackChecksums {
                    confidence: 30,
                    crc: 3,
                    frame450_crc: 0,
                },
            ]),
            same_header(vec![
                ArTrackChecksums {
                    confidence: 40,
                    crc: 4,
                    frame450_crc: 0,
                },
                ArTrackChecksums {
                    confidence: 50,
                    crc: 5,
                    frame450_crc: crc_b,
                },
                ArTrackChecksums {
                    confidence: 60,
                    crc: 6,
                    frame450_crc: 0,
                },
            ]),
        ],
    };
    let input = CalibrationInput {
        drive: 'E',
        toc: &toc,
        identity: None,
        reference_disc: None,
        options: &options,
    };
    let ar_source = fake_ar(ArLookup::Hit(db));
    let report = run_calibration(
        &input,
        &mut reader,
        &ar_source,
        clock.as_ref(),
        &|| false,
        &mut |_| {},
    );
    match &report.outcome {
        CalibrationOutcome::Multiple(candidates) => {
            let offsets: Vec<i32> = candidates.iter().map(|c| c.offset).collect();
            assert!(offsets.contains(&100), "{offsets:?}");
            assert!(offsets.contains(&-200), "{offsets:?}");
        }
        other => panic!("应为多候选，实际 {other:?}"),
    }
    assert!(report.suggestion().is_none(), "多候选不得给出单一建议");
    assert!(report.candidate_offsets().len() >= 2);
    assert_eq!(reader.read_count(), 1, "未启用复核时不应第二次读盘");
}

#[test]
fn hint_offset_breaks_full_intersection_tie() {
    // 两条轨在两个偏移处都形成交集 → 多候选；hint_offset 应把并列候选排前。
    let toc = toc_3_tracks(6000);
    let ids = accurate_rip_ids(&toc).unwrap();
    let track_pcms = truth_track_pcms(&toc);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions {
        verify_full_track: false,
        hint_offset: Some(300),
        ..CalibrationOptions::default()
    };
    let reader_clock = clock.clone();
    let mut reader = MockReader::from_true_pcm(&track_pcms, 0, options.range, reader_clock);
    let margin = reader.margin_pairs as i64;
    let frame = FRAME_450_START_PAIR as i64 + margin;
    // 候选 -200（两轨交集）与 +300（两轨交集）。
    let record_for = |offset: i64, confidence: u8| ArRecord {
        track_count: 3,
        id1: ids.id1,
        id2: ids.id2,
        cddb: ids.cddb,
        tracks: vec![
            ArTrackChecksums {
                confidence,
                crc: 1,
                frame450_crc: frame450_window_crc(reader.streams.get(&1).unwrap(), frame + offset)
                    .unwrap(),
            },
            ArTrackChecksums {
                confidence,
                crc: 2,
                frame450_crc: frame450_window_crc(reader.streams.get(&2).unwrap(), frame + offset)
                    .unwrap(),
            },
            ArTrackChecksums {
                confidence: 1,
                crc: 3,
                frame450_crc: 0,
            },
        ],
    };
    let db = ArDatabase {
        records: vec![record_for(-200, 5), record_for(300, 5)],
    };
    let input = CalibrationInput {
        drive: 'E',
        toc: &toc,
        identity: None,
        reference_disc: None,
        options: &options,
    };
    let ar_source = fake_ar(ArLookup::Hit(db));
    let report = run_calibration(
        &input,
        &mut reader,
        &ar_source,
        clock.as_ref(),
        &|| false,
        &mut |_| {},
    );
    let candidates = match &report.outcome {
        CalibrationOutcome::Multiple(candidates) => candidates,
        other => panic!("应为多候选，实际 {other:?}"),
    };
    assert_eq!(candidates.len(), 2);
    assert_eq!(
        candidates[0].offset, 300,
        "hint_offset 应在并列时 tie-break 到提示偏移"
    );
}

#[test]
fn hint_tie_break_resolves_unique_only_after_full_track_verification() {
    // 两个偏移（-200/+300）都形成两轨交集；官方表 hint=300 且启用整轨复核。
    // 真实驱动偏移 = 300：以 300 重读时整轨 CRC 对齐 → Unique + Verified；
    // 复核失败（corrupt_verify）→ 仍返回 Multiple（绝不因表提示就猜）。
    let toc = toc_3_tracks(6000);
    let ids = accurate_rip_ids(&toc).unwrap();
    let track_pcms = truth_track_pcms(&toc);
    let last = track_pcms.len() - 1;
    let v1: Vec<u32> = track_pcms
        .iter()
        .enumerate()
        .map(|(ordinal, (_, pcm))| ar_crc_v1_v2(pcm, ordinal == 0, ordinal == last).unwrap().v1)
        .collect();
    let options = CalibrationOptions {
        verify_full_track: true,
        hint_offset: Some(300),
        ..CalibrationOptions::default()
    };
    let build = |corrupt_verify: bool| {
        let clock = Arc::new(ManualClock::new());
        let mut reader = MockReader::from_true_pcm(&track_pcms, 300, options.range, clock.clone());
        reader.corrupt_verify = corrupt_verify;
        let margin = reader.margin_pairs as i64;
        let frame = FRAME_450_START_PAIR as i64 + margin;
        // 偏移 0 读盘（真实驱动偏移 +300）下，候选 = 300 + db_offset；
        // db_offset = -500/0 → 候选 -200/+300。
        let record_for = |db_offset: i64, confidence: u8| ArRecord {
            track_count: 3,
            id1: ids.id1,
            id2: ids.id2,
            cddb: ids.cddb,
            tracks: vec![
                ArTrackChecksums {
                    confidence,
                    crc: v1[0],
                    frame450_crc: frame450_window_crc(
                        reader.streams.get(&1).unwrap(),
                        frame + db_offset,
                    )
                    .unwrap(),
                },
                ArTrackChecksums {
                    confidence,
                    crc: v1[1],
                    frame450_crc: frame450_window_crc(
                        reader.streams.get(&2).unwrap(),
                        frame + db_offset,
                    )
                    .unwrap(),
                },
                ArTrackChecksums {
                    confidence: 1,
                    crc: v1[2],
                    frame450_crc: 0,
                },
            ],
        };
        let db = ArDatabase {
            records: vec![record_for(-500, 5), record_for(0, 5)],
        };
        let input = CalibrationInput {
            drive: 'E',
            toc: &toc,
            identity: None,
            reference_disc: None,
            options: &options,
        };
        let ar_source = fake_ar(ArLookup::Hit(db));
        let report = run_calibration(
            &input,
            &mut reader,
            &ar_source,
            clock.as_ref(),
            &|| false,
            &mut |_| {},
        );
        (report, reader.read_count())
    };

    let (report, reads) = build(false);
    match &report.outcome {
        CalibrationOutcome::Unique(suggestion) => {
            assert_eq!(suggestion.offset, 300, "应采纳官方表 tie-break 候选");
            assert!(
                suggestion.ar_full_track_verified,
                "整轨复核通过后才允许 Unique + Verified"
            );
        }
        other => panic!("hint 候选复核通过后应为 unique，实际 {other:?}"),
    }
    assert_eq!(reads, 2, "tie-break 唯一后应做一次整轨复核重读");

    let (report, reads) = build(true);
    assert!(
        matches!(report.outcome, CalibrationOutcome::Multiple(_)),
        "复核失败时必须回退多候选（不猜）：{:?}",
        report.outcome
    );
    assert_eq!(reads, 2);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("tie-break")),
        "复核失败需在报告 warnings 说明表 tie-break 未成立：{:?}",
        report.warnings
    );
}

#[test]
fn unknown_disc_reports_not_listed_reason() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions::default();
    let track_pcms = truth_track_pcms(&toc);
    let mut reader = MockReader::from_true_pcm(&track_pcms, 0, options.range, clock.clone());
    let input = CalibrationInput {
        drive: 'E',
        toc: &toc,
        identity: None,
        reference_disc: None,
        options: &options,
    };
    let ar_source = fake_ar(ArLookup::NotListed(
        crate::cd::online::ArNotListedReason::NotFound,
    ));
    let report = run_calibration(
        &input,
        &mut reader,
        &ar_source,
        clock.as_ref(),
        &|| false,
        &mut |_| {},
    );
    match &report.outcome {
        CalibrationOutcome::NoMatch(NoMatchReason::DiscNotListed { .. }) => {}
        other => panic!("应为未收录，实际 {other:?}"),
    }
    assert!(report.summary_line().contains("不在 AccurateRip 数据库"));
    assert_eq!(reader.read_count(), 0, "AR 未收录时不应读盘");
}

#[test]
fn unknown_only_audio_track_boundary_blocks_calibration_before_lookup_and_read() {
    let toc = Toc::from_layout(
        &[(0, TrackKind::Audio, None), (15_000, TrackKind::Data, None)],
        20_000,
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions::default();
    let mut reader = MockReader::from_true_pcm(&[], 0, options.range, clock.clone());
    let ar_source = fake_ar(ArLookup::NotListed(
        crate::cd::online::ArNotListedReason::NotFound,
    ));
    let report = run_calibration(
        &CalibrationInput {
            drive: 'E',
            toc: &toc,
            identity: None,
            reference_disc: None,
            options: &options,
        },
        &mut reader,
        &ar_source,
        clock.as_ref(),
        &|| false,
        &mut |_| {},
    );
    let CalibrationOutcome::Failed { code, message } = report.outcome else {
        panic!("末音频轨边界未知，校准必须拒绝");
    };
    assert_eq!(code, "CD_CAL_INVALID_TOC");
    assert!(message.contains("会话边界证据"), "{message}");
    assert!(ar_source.outcome.lock().unwrap().is_some());
    assert_eq!(reader.read_count(), 0);
}

#[test]
fn ar_network_error_reports_unavailable_and_does_not_read_disc() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions::default();
    let track_pcms = truth_track_pcms(&toc);
    let mut reader = MockReader::from_true_pcm(&track_pcms, 0, options.range, clock.clone());
    let input = CalibrationInput {
        drive: 'E',
        toc: &toc,
        identity: None,
        reference_disc: None,
        options: &options,
    };
    let ar_source = fake_ar(ArLookup::Network {
        message: "DNS 失败".to_string(),
    });
    let report = run_calibration(
        &input,
        &mut reader,
        &ar_source,
        clock.as_ref(),
        &|| false,
        &mut |_| {},
    );
    match &report.outcome {
        CalibrationOutcome::NoMatch(NoMatchReason::ArUnavailable { detail }) => {
            assert!(detail.contains("DNS"));
        }
        other => panic!("应为查询不可用，实际 {other:?}"),
    }
    assert_eq!(reader.read_count(), 0);
}

#[test]
fn no_candidate_reports_clear_reason() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions::default();
    let ids = accurate_rip_ids(&toc).unwrap();
    let entries = (0..3)
        .map(|ordinal| ArTrackChecksums {
            confidence: 5,
            crc: ordinal,
            frame450_crc: 0xA000_0000 + ordinal,
        })
        .collect();
    let db = ArDatabase {
        records: vec![ArRecord {
            track_count: 3,
            id1: ids.id1,
            id2: ids.id2,
            cddb: ids.cddb,
            tracks: entries,
        }],
    };
    let track_pcms = truth_track_pcms(&toc);
    let mut reader = MockReader::from_true_pcm(&track_pcms, 0, options.range, clock.clone());
    let input = CalibrationInput {
        drive: 'E',
        toc: &toc,
        identity: None,
        reference_disc: None,
        options: &options,
    };
    let ar_source = fake_ar(ArLookup::Hit(db));
    let report = run_calibration(
        &input,
        &mut reader,
        &ar_source,
        clock.as_ref(),
        &|| false,
        &mut |_| {},
    );
    match &report.outcome {
        CalibrationOutcome::NoMatch(NoMatchReason::NoCandidate { range }) => {
            assert_eq!(*range, options.range);
        }
        other => panic!("应为无命中，实际 {other:?}"),
    }
    assert!(report.summary_line().contains("没有匹配的读偏移"));
}

/* ── 取消 / 超时 / 复核失败 ── */

#[test]
fn user_cancel_returns_cancelled_and_never_verifies() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions::default();
    let cancel = AtomicBool::new(false);
    let ids = accurate_rip_ids(&toc).unwrap();
    let track_pcms = truth_track_pcms(&toc);
    let db = database_from_true_pcm(&track_pcms, 12, ids);
    let mut reader = MockReader::from_true_pcm(&track_pcms, 667, options.range, clock.clone());
    cancel.store(true, Ordering::SeqCst);
    let input = CalibrationInput {
        drive: 'E',
        toc: &toc,
        identity: None,
        reference_disc: None,
        options: &options,
    };
    let ar_source = fake_ar(ArLookup::Hit(db));
    let report = run_calibration(
        &input,
        &mut reader,
        &ar_source,
        clock.as_ref(),
        &|| cancel.load(Ordering::SeqCst),
        &mut |_| {},
    );
    assert_eq!(report.outcome, CalibrationOutcome::Cancelled);
    assert_eq!(reader.read_count(), 0, "取消后不应再读盘");
}

#[test]
fn timeout_during_read_returns_timed_out() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions {
        timeout: Duration::from_millis(5_000),
        ..CalibrationOptions::default()
    };
    // 读盘内部把虚拟时间推进到超过时限，然后 abort 闸门生效 → Cancelled。
    let (report, _) = run_with(
        &toc,
        &options,
        ArDatabase::default(),
        667,
        |reader| reader.advance_ms_per_read = 10_000,
        clock,
        &|| false,
    );
    assert_eq!(report.outcome, CalibrationOutcome::TimedOut);
}

#[test]
fn timeout_after_read_is_detected_before_analysis() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions {
        timeout: Duration::from_millis(5_000),
        ..CalibrationOptions::default()
    };
    // 读盘耗超时限但不检查 abort → 读成功后由主流程判定超时，且不再复核。
    let (report, reads) = run_with(
        &toc,
        &options,
        ArDatabase::default(),
        667,
        |reader| {
            reader.advance_ms_per_read = 10_000;
            reader.ignore_abort = true;
        },
        clock,
        &|| false,
    );
    assert_eq!(report.outcome, CalibrationOutcome::TimedOut);
    assert_eq!(reads.lock().unwrap().len(), 1, "超时后不应继续复核读盘");
}

#[test]
fn verification_failure_keeps_suggestion_but_marks_unverified() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions::default();
    let (report, reads) = run_with(
        &toc,
        &options,
        ArDatabase::default(),
        667,
        |reader| reader.corrupt_verify = true,
        clock,
        &|| false,
    );
    let suggestion = report.suggestion().expect("Frame450 唯一命中");
    assert_eq!(suggestion.offset, 667);
    assert!(
        !suggestion.ar_full_track_verified,
        "复核 PCM 全零必须不通过"
    );
    assert!(suggestion.warnings.iter().any(|w| w.contains("未命中")));
    assert_eq!(reads.lock().unwrap().len(), 2, "复核失败也发生过一次重读");
}

#[test]
fn verification_is_skipped_when_budget_is_insufficient() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions {
        timeout: Duration::from_millis(5_000),
        ..CalibrationOptions::default()
    };
    // 第一次读盘消耗 3s：剩余预算 < 一次读盘，跳过复核。
    let (report, reads) = run_with(
        &toc,
        &options,
        ArDatabase::default(),
        667,
        |reader| reader.advance_ms_per_read = 3_000,
        clock,
        &|| false,
    );
    let suggestion = report.suggestion().expect("Frame450 唯一命中");
    assert_eq!(suggestion.offset, 667);
    assert!(!suggestion.ar_full_track_verified);
    assert!(
        suggestion
            .warnings
            .iter()
            .any(|warning| warning.contains("不足"))
    );
    assert_eq!(reads.lock().unwrap().len(), 1, "预算不足时不应二次读盘");
}

#[test]
fn read_failure_reports_stable_error_code() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions::default();
    let (report, _) = run_with(
        &toc,
        &options,
        ArDatabase::default(),
        667,
        |reader| reader.fail_read = true,
        clock,
        &|| false,
    );
    match &report.outcome {
        CalibrationOutcome::Failed { code, message } => {
            assert_eq!(*code, "CD_CAL_READ_FAILED");
            assert!(message.contains("模拟读盘失败"));
        }
        other => panic!("应为读盘失败，实际 {other:?}"),
    }
}

/* ── Mock AR transport（复用 cd::online 的 MockTransport）── */

fn ar_record_bytes(
    track_count: u8,
    id1: u32,
    id2: u32,
    cddb: u32,
    tracks: &[(u8, u32, u32)],
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(13 + 9 * tracks.len());
    bytes.push(track_count);
    bytes.extend_from_slice(&id1.to_le_bytes());
    bytes.extend_from_slice(&id2.to_le_bytes());
    bytes.extend_from_slice(&cddb.to_le_bytes());
    for (confidence, crc, frame450) in tracks {
        bytes.push(*confidence);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes.extend_from_slice(&frame450.to_le_bytes());
    }
    bytes
}

#[test]
fn mock_ar_transport_end_to_end_finds_unique_offset() {
    let toc = toc_3_tracks(6000);
    let ids = accurate_rip_ids(&toc).unwrap();
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions::default();
    let track_pcms = truth_track_pcms(&toc);
    let db = database_from_true_pcm(&track_pcms, 15, ids);
    let mut bytes = Vec::new();
    for record in &db.records {
        let tracks: Vec<(u8, u32, u32)> = record
            .tracks
            .iter()
            .map(|entry| (entry.confidence, entry.crc, entry.frame450_crc))
            .collect();
        bytes.extend(ar_record_bytes(
            record.track_count,
            record.id1,
            record.id2,
            record.cddb,
            &tracks,
        ));
    }
    let transport = Arc::new(MockTransport::new());
    transport.push_response(HttpResponse::new(
        200,
        Some("application/octet-stream"),
        bytes,
    ));
    let client = AccurateRipClient::with_parts(
        transport.clone(),
        "Blushift-test",
        Duration::from_secs(60),
        TestClock::new(),
        true,
    );
    let ar_source = LiveArSource { client };
    let mut reader = MockReader::from_true_pcm(&track_pcms, 667, options.range, clock.clone());
    let input = CalibrationInput {
        drive: 'E',
        toc: &toc,
        identity: None,
        reference_disc: Some("Mock AR 参考盘"),
        options: &options,
    };
    let report = run_calibration(
        &input,
        &mut reader,
        &ar_source,
        clock.as_ref(),
        &|| false,
        &mut |_| {},
    );
    let suggestion = report.suggestion().expect("MockTransport AR 命中");
    assert_eq!(suggestion.offset, 667);
    assert!(suggestion.ar_full_track_verified);
    assert_eq!(report.db_records, 1);
    assert_eq!(report.db_max_confidence, 15);
    assert_eq!(transport.request_count(), 1, "AR 只查一次（https）");
    let url = transport.request_urls().remove(0);
    assert!(url.contains("accuraterip.com/accuraterip/"), "{url}");
    assert!(
        url.contains(&format!("dBAR-{:03}", ids.audio_tracks)),
        "{url}"
    );
}

/* ── 持久化 ── */

#[test]
fn store_roundtrip_upsert_find_remove_clear() {
    let dir = temp_dir("store");
    let path = dir.join(STORE_FILE_NAME);
    let mut store = CalibrationStore::new();
    let calibrated = CalibrationRecord {
        drive_letter: "E".to_string(),
        vendor: "PIONEER ".to_string(),
        product: "BD-RW   BDR-UD99".to_string(),
        revision: "1.00".to_string(),
        serial_number: None,
        drive_key: drive_key('E', Some(&identity("PIONEER ", "BD-RW   BDR-UD99"))),
        offset: 667,
        origin: OffsetOrigin::AccurateRipCalibration,
        verified: true,
        tentative: false,
        reference_disc: Some("参考盘 A".to_string()),
        ar_disc_id1: Some(0x1234),
        ar_disc_id2: Some(0x5678),
        ar_confidence: Some(12),
        reference_disc_id: None,
        fingerprint_match: None,
        fingerprint_pair: None,
        read_variant: None,
        tracks_confirmed: 2,
        tracks_total: 2,
        calibrated_at: "2026-11-29T00:00:00Z".to_string(),
        note: None,
    };
    assert!(store.upsert(calibrated.clone()).unwrap().is_none());
    let mut second = calibrated.clone();
    second.offset = 668;
    let replaced = store.upsert(second).unwrap();
    assert_eq!(replaced.map(|record| record.offset), Some(667));
    store.save(&path).unwrap();
    let loaded = CalibrationStore::load(&path).unwrap();
    assert_eq!(loaded.records.len(), 1);
    let matched = loaded
        .find('E', Some(&identity("pioneer", "bd-rw bdr-ud99")))
        .expect("按型号匹配（大小写/空白容错）");
    assert_eq!(matched.offset, 668);
    assert_eq!(matched.origin, OffsetOrigin::AccurateRipCalibration);
    assert!(matched.verified);
    assert!(
        loaded
            .find('E', Some(&identity("ASUS", "DRW-24B1ST")))
            .is_none()
    );
    let mut loaded = loaded;
    assert_eq!(
        loaded.remove('E', Some(&identity("PIONEER", "BD-RW   BDR-UD99"))),
        1
    );
    assert!(loaded.records.is_empty());
    loaded.upsert(calibrated).unwrap();
    assert_eq!(loaded.clear(), 1);
    assert!(loaded.records.is_empty());
}

#[test]
fn manual_record_is_unverified_and_cannot_carry_ar_claims() {
    let record = CalibrationRecord::manual('E', Some(&identity("ASUS", "DRW-24B1ST")), 6, "now");
    assert!(!record.verified);
    assert_eq!(record.origin, OffsetOrigin::ManualConfirmation);
    assert!(record.validate().is_ok());
    assert!(record.summary_line().contains("未验证"));
    let mut forged = record.clone();
    forged.reference_disc = Some("伪造参考盘".to_string());
    assert!(forged.validate().is_err());
    let mut forged = record;
    forged.verified = true;
    assert!(forged.validate().is_err());
}

#[test]
fn store_rejects_corrupt_json_and_invalid_records_without_silent_reset() {
    let dir = temp_dir("store-corrupt");
    let path = dir.join(STORE_FILE_NAME);
    std::fs::write(&path, b"{not json").unwrap();
    assert!(matches!(
        CalibrationStore::load(&path),
        Err(CalibrationStoreError::Parse(_))
    ));
    let mut store = CalibrationStore::new();
    let mut record = CalibrationRecord::manual('E', None, 6, "now");
    record.offset = 9_999;
    assert!(matches!(
        store.upsert(record),
        Err(CalibrationStoreError::InvalidRecord(_))
    ));
    let empty = CalibrationStore::load(dir.join("missing.json")).unwrap();
    assert!(empty.records.is_empty());
}

#[test]
fn store_path_uses_blushift_root() {
    let dir = temp_dir("store-path");
    let env = ProbeEnv::for_test(&dir);
    let path = CalibrationStore::path_for(&env);
    assert!(path.ends_with(STORE_FILE_NAME));
    assert!(path.starts_with(dir.join("local").join("Blushift")));
}

#[test]
fn record_from_suggestion_keeps_reference_and_ar_evidence() {
    let toc = toc_3_tracks(6000);
    let clock = Arc::new(ManualClock::new());
    let options = CalibrationOptions::default();
    let ids = accurate_rip_ids(&toc).unwrap();
    let track_pcms = truth_track_pcms(&toc);
    let db = database_from_true_pcm(&track_pcms, 12, ids);
    let mut reader = MockReader::from_true_pcm(&track_pcms, 667, options.range, clock.clone());
    let drive_identity = identity("PIONEER ", "BD-RW   BDR-UD99");
    let input = CalibrationInput {
        drive: 'E',
        toc: &toc,
        identity: Some(&drive_identity),
        reference_disc: Some("参考盘 X"),
        options: &options,
    };
    let ar_source = fake_ar(ArLookup::Hit(db));
    let report = run_calibration(
        &input,
        &mut reader,
        &ar_source,
        clock.as_ref(),
        &|| false,
        &mut |_| {},
    );
    let suggestion = report.suggestion().unwrap();
    let record =
        CalibrationRecord::from_suggestion(&report, suggestion, 'E', "2026-11-29T00:00:00Z");
    assert_eq!(record.offset, 667);
    assert_eq!(record.reference_disc.as_deref(), Some("参考盘 X"));
    assert!(record.verified);
    assert_eq!(record.ar_disc_id1, Some(ids.id1));
    assert_eq!(record.origin, OffsetOrigin::AccurateRipCalibration);
    record.validate().unwrap();
    assert!(record.summary_line().contains("+667"));
    assert!(record.summary_line().contains("AR 命中"));
    assert!(suggestion_for_offset(&report, 667).is_some());
    assert!(suggestion_for_offset(&report, 668).is_none());
}

#[test]
fn store_find_falls_back_to_drive_letter_for_legacy_record() {
    let mut store = CalibrationStore::new();
    store
        .upsert(CalibrationRecord::manual('E', None, 6, "now"))
        .unwrap();
    assert!(
        store
            .find('E', Some(&identity("ASUS", "DRW-24B1ST")))
            .is_some()
    );
    assert!(store.find('F', None).is_none());
}

#[test]
fn store_json_is_camel_case_and_schema_versioned() {
    let mut store = CalibrationStore::new();
    store
        .upsert(CalibrationRecord::manual('E', None, 6, "now"))
        .unwrap();
    let text = serde_json::to_string(&store).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["schemaVersion"], STORE_SCHEMA_VERSION);
    assert_eq!(parsed["records"][0]["origin"], "manual_confirmation");
    assert_eq!(parsed["records"][0]["driveKey"], "drive:E");
}

/* ─── R114：自动校准优先级 / 持久化缓存 ─────────────────────────────────── */

fn r114_identity_with_serial(vendor: &str, product: &str, serial: Option<&str>) -> DriveIdentity {
    let mut identity = identity(vendor, product);
    identity.serial_number = serial.map(str::to_string);
    identity
}

fn r114_ar_record(offset: i32) -> CalibrationRecord {
    let identity = identity("PIONEER ", "BD-RW   BDR-UD99");
    let mut record = CalibrationRecord::manual('E', Some(&identity), offset, "2026-11-29T00:00:00Z");
    record.origin = OffsetOrigin::AccurateRipCalibration;
    record.verified = true;
    record.tentative = false;
    record.reference_disc = Some("Test Disc".to_string());
    record.ar_disc_id1 = Some(0x1234);
    record.ar_disc_id2 = Some(0x5678);
    record.ar_confidence = Some(12);
    record.tracks_confirmed = 2;
    record.tracks_total = 2;
    record.note = None;
    record
}

fn r114_eac_record(offset: i32, verified: bool) -> CalibrationRecord {
    let identity = identity("PIONEER ", "BD-RW   BDR-UD99");
    let mut record = CalibrationRecord::manual('E', Some(&identity), offset, "2026-11-29T00:00:00Z");
    record.origin = OffsetOrigin::EacReferenceDiscCalibration;
    record.verified = verified;
    record.tentative = !verified;
    record.reference_disc = Some("Bjork - Debut".to_string());
    record.reference_disc_id = Some(0xA80C_7F0C);
    record.fingerprint_match = Some(1);
    record.fingerprint_pair = Some(11_760);
    record.read_variant = Some("cyanrip:track_selection+flac_decode".to_string());
    record.tracks_confirmed = 1;
    record.tracks_total = 1;
    record.note = None;
    record
}

fn r114_store(records: Vec<CalibrationRecord>) -> CalibrationStore {
    let mut store = CalibrationStore::new();
    for record in records {
        store.upsert(record).expect("合法记录");
    }
    store
}

fn r114_table(entries: &[(i32, &str, u32)]) -> crate::cd::offsets::DriveOffsetTable {
    let records = entries
        .iter()
        .map(|(offset, name, submissions)| crate::cd::offsets::HtmlOffsetRecord {
            name: name.to_string(),
            offset: *offset,
            submissions: *submissions,
            percent: 100,
        })
        .collect::<Vec<_>>();
    crate::cd::offsets::DriveOffsetTable::parse(&crate::cd::offsets::encode_records_to_bin(&records))
        .expect("合成官方表")
}

#[test]
fn r114_store_save_writes_backup_and_new_content_atomically() {
    let dir = temp_dir("r114-store-atomic");
    let path = dir.join(STORE_FILE_NAME);
    let store = r114_store(vec![r114_ar_record(600)]);
    store.save(&path).expect("首次保存");
    assert!(!store_backup_path(&path).is_file(), "首次保存无旧文件可备份");
    let mut store = CalibrationStore::load(&path).unwrap();
    store.records[0].offset = 667;
    store.save(&path).expect("第二次保存");
    assert!(store_backup_path(&path).is_file(), "覆盖保存必须备份旧文件");
    let backup = CalibrationStore::load(store_backup_path(&path)).unwrap();
    assert_eq!(backup.records[0].offset, 600, "备份应为上一份内容");
    let current = CalibrationStore::load(&path).unwrap();
    assert_eq!(current.records[0].offset, 667);
    // 临时文件必须清理。
    let leftovers = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
        .count();
    assert_eq!(leftovers, 0, "原子写不得留下临时文件");
}

#[test]
fn r114_store_corrupt_main_recovers_from_backup_without_overwriting() {
    let dir = temp_dir("r114-store-recover");
    let path = dir.join(STORE_FILE_NAME);
    let mut store = r114_store(vec![r114_ar_record(600)]);
    store.save(&path).unwrap();
    store.records[0].offset = 667;
    store.save(&path).unwrap(); // 备份里是 600
    std::fs::write(&path, b"{broken json").unwrap();
    let outcome = CalibrationStore::load_with_recovery(&path).expect("备份应可恢复");
    assert!(outcome.recovered_from_backup);
    assert_eq!(outcome.store.records[0].offset, 600);
    assert!(
        outcome
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("备份")),
        "{:?}",
        outcome.warning
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"{broken json",
        "读取不得覆盖损坏主文件"
    );
}

#[test]
fn r114_store_corrupt_without_backup_errors_and_keeps_file() {
    let dir = temp_dir("r114-store-corrupt-nobackup");
    let path = dir.join(STORE_FILE_NAME);
    std::fs::write(&path, b"not-json").unwrap();
    assert!(matches!(
        CalibrationStore::load_with_recovery(&path),
        Err(CalibrationStoreError::Parse(_))
    ));
    assert_eq!(std::fs::read(&path).unwrap(), b"not-json");
}

#[test]
fn r114_store_accepts_legacy_v1_json_and_rejects_future_schema() {
    let dir = temp_dir("r114-store-schema");
    let path = dir.join(STORE_FILE_NAME);
    // 旧 v1：无 serialNumber/tentative 字段。
    let legacy = serde_json::json!({
        "schemaVersion": 1,
        "records": [{
            "driveLetter": "E",
            "vendor": "PIONEER ",
            "product": "BD-RW   BDR-UD99",
            "revision": "1.00",
            "driveKey": "PIONEER|BD-RW BDR-UD99",
            "offset": 667,
            "origin": "accurate_rip_calibration",
            "verified": true,
            "referenceDisc": "Old Disc",
            "arDiscId1": 4660,
            "arDiscId2": 22136,
            "arConfidence": 12,
            "tracksConfirmed": 2,
            "tracksTotal": 2,
            "calibratedAt": "2026-11-01T00:00:00Z"
        }]
    });
    std::fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
    let store = CalibrationStore::load(&path).expect("旧 schema 必须可读");
    assert_eq!(store.records.len(), 1);
    assert_eq!(store.records[0].offset, 667);
    assert!(!store.records[0].tentative, "旧记录默认非 tentative");
    assert_eq!(store.records[0].serial_number, None);
    // 未来 schema 明确拒绝。
    let future = serde_json::json!({ "schemaVersion": STORE_SCHEMA_VERSION + 1, "records": [] });
    std::fs::write(&path, serde_json::to_vec(&future).unwrap()).unwrap();
    assert!(matches!(
        CalibrationStore::load(&path),
        Err(CalibrationStoreError::Schema { .. })
    ));
}

#[test]
fn r114_drive_key_includes_firmware_and_serial_and_matches_serial() {
    let with_serial = r114_identity_with_serial("PIONEER", "BD-RW BDR-UD99", Some("SN123"));
    let key = drive_key('E', Some(&with_serial));
    assert!(key.contains("FW:1.00"), "{key}");
    assert!(key.contains("SN:SN123"), "{key}");
    let mut record = CalibrationRecord::manual('E', Some(&with_serial), 667, "now");
    record.serial_number = Some("SN123".to_string());
    record.validate().unwrap();
    assert!(record.matches_drive('E', Some(&with_serial)));
    // 同型号不同序列号 → 不匹配（R114：同驱动才用缓存）。
    let other = r114_identity_with_serial("PIONEER", "BD-RW BDR-UD99", Some("SN999"));
    assert!(!record.matches_drive('E', Some(&other)));
    // 旧记录无序列号 → 仍按型号匹配。
    let legacy = CalibrationRecord::manual('E', Some(&identity("PIONEER", "BD-RW BDR-UD99")), 667, "now");
    assert!(legacy.matches_drive('E', Some(&other)));
}

#[test]
fn r114_upsert_replaces_same_origin_after_firmware_change() {
    let mut old = CalibrationRecord::manual(
        'E',
        Some(&r114_identity_with_serial("PIONEER", "BD-RW BDR-UD99", None)),
        600,
        "now",
    );
    old.origin = OffsetOrigin::AccurateRipCalibration;
    old.verified = true;
    old.tentative = false;
    old.reference_disc = Some("A".to_string());
    old.ar_disc_id1 = Some(1);
    old.ar_disc_id2 = Some(2);
    old.ar_confidence = Some(3);
    let mut store = CalibrationStore::new();
    store.upsert(old).unwrap();
    let mut new = CalibrationRecord::manual(
        'E',
        Some(&r114_identity_with_serial("PIONEER", "BD-RW BDR-UD99", Some("SN1"))),
        667,
        "later",
    );
    new.origin = OffsetOrigin::AccurateRipCalibration;
    new.verified = true;
    new.tentative = false;
    new.reference_disc = Some("B".to_string());
    new.ar_disc_id1 = Some(1);
    new.ar_disc_id2 = Some(2);
    new.ar_confidence = Some(3);
    let replaced = store.upsert(new).expect("同型号同来源覆盖");
    assert!(replaced.is_some(), "固件/序列号变化后仍应按同型号同来源覆盖");
    assert_eq!(store.records.len(), 1);
    assert_eq!(store.records[0].offset, 667);
}

#[test]
fn r114_priority_table_exact_hit_is_verified_and_offline() {
    let identity = identity("PIONEER ", "BD-RW   BDR-UD04");
    let table = r114_table(&[(667, "PIONEER  - BD-RW   BDR-UD04", 255)]);
    let store = r114_store(vec![r114_ar_record(667)]);
    let resolution = resolve_known_offset(&KnownOffsetInput {
        drive: 'E',
        identity: Some(&identity),
        override_value: None,
        table: Some(&table),
        store: Some(&store),
    });
    assert_eq!(resolution.offset, 667);
    assert_eq!(resolution.source, KnownOffsetSource::DriveOffsetsTable);
    assert!(resolution.verified && resolution.adopted);
    assert!(resolution.resolved_offline(), "表命中必须可离线解析（不读盘/不联网）");
    let evidence = resolution.table.as_ref().expect("表证据");
    assert_eq!(evidence.submissions, 255);
    assert!(evidence.exact);
}

#[test]
fn r114_priority_table_cache_conflict_not_adopted() {
    let identity = identity("PIONEER ", "BD-RW   BDR-UD99");
    let table = r114_table(&[(667, "PIONEER  - BD-RW   BDR-UD99", 255)]);
    let store = r114_store(vec![r114_ar_record(600)]);
    let resolution = resolve_known_offset(&KnownOffsetInput {
        drive: 'E',
        identity: Some(&identity),
        override_value: None,
        table: Some(&table),
        store: Some(&store),
    });
    assert!(!resolution.adopted);
    assert_eq!(resolution.offset, 0);
    assert_eq!(resolution.source, KnownOffsetSource::DefaultZero);
    assert!(resolution.conflict.is_some(), "表/缓存冲突必须记录");
    assert!(
        resolution
            .warnings
            .iter()
            .any(|warning| warning.contains("冲突") && warning.contains("不自动采用")),
        "{:?}",
        resolution.warnings
    );
}

#[test]
fn r114_priority_verified_cache_used_when_table_absent() {
    let identity = identity("PIONEER ", "BD-RW   BDR-UD99");
    let store = r114_store(vec![r114_ar_record(600)]);
    let resolution = resolve_known_offset(&KnownOffsetInput {
        drive: 'E',
        identity: Some(&identity),
        override_value: None,
        table: None,
        store: Some(&store),
    });
    assert_eq!(resolution.offset, 600);
    assert_eq!(resolution.source, KnownOffsetSource::SavedCalibration);
    assert!(resolution.verified && resolution.adopted);
    assert_eq!(resolution.saved_at.as_deref(), Some("2026-11-29T00:00:00Z"));
    assert_eq!(
        resolution.record.as_ref().map(|record| record.offset),
        Some(600)
    );
}

#[test]
fn r114_priority_eac_verified_cache_can_be_used() {
    let identity = identity("PIONEER ", "BD-RW   BDR-UD99");
    let store = r114_store(vec![r114_eac_record(667, true)]);
    let resolution = resolve_known_offset(&KnownOffsetInput {
        drive: 'E',
        identity: Some(&identity),
        override_value: None,
        table: None,
        store: Some(&store),
    });
    assert_eq!(resolution.source, KnownOffsetSource::SavedCalibration);
    assert_eq!(resolution.offset, 667);
    assert!(resolution.verified);
}

#[test]
fn r114_priority_tentative_eac_is_not_adopted() {
    let identity = identity("PIONEER ", "BD-RW   BDR-UD99");
    let store = r114_store(vec![r114_eac_record(600, false)]);
    let resolution = resolve_known_offset(&KnownOffsetInput {
        drive: 'E',
        identity: Some(&identity),
        override_value: None,
        table: None,
        store: Some(&store),
    });
    assert_eq!(resolution.source, KnownOffsetSource::EacReference);
    assert!(!resolution.adopted, "EAC tentative 不自动采用");
    assert!(resolution.needs_confirmation);
    assert_eq!(resolution.offset, 600, "状态卡仍展示实测值");
    assert!(
        resolution
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("tentative") && reason.contains("不自动采用")),
        "{:?}",
        resolution.fallback_reason
    );
}

#[test]
fn r114_priority_ar_eac_verified_conflict_not_adopted() {
    let identity = identity("PIONEER ", "BD-RW   BDR-UD99");
    let store = r114_store(vec![r114_ar_record(600), r114_eac_record(700, true)]);
    let resolution = resolve_known_offset(&KnownOffsetInput {
        drive: 'E',
        identity: Some(&identity),
        override_value: None,
        table: None,
        store: Some(&store),
    });
    assert_eq!(resolution.source, KnownOffsetSource::DefaultZero);
    assert!(!resolution.adopted);
    assert!(resolution.conflict.is_some());
    assert!(
        resolution
            .warnings
            .iter()
            .any(|warning| warning.contains("读偏移校准记录冲突")),
        "{:?}",
        resolution.warnings
    );
}

#[test]
fn r114_clear_by_slot_removes_model_and_slot_records_only_for_that_slot() {
    let pioneer = r114_identity_with_serial("PIONEER", "BDR-UD99", Some("SN123"));
    let asus = identity("ASUS", "DRW-24B1ST");
    let other_drive = CalibrationRecord::manual('F', Some(&pioneer), 42, "now");
    let mut store = r114_store(vec![
        CalibrationRecord::manual('E', Some(&pioneer), 42, "now"),
        CalibrationRecord::manual('E', Some(&asus), 6, "now"),
        CalibrationRecord::manual('E', None, 12, "now"),
        other_drive.clone(),
    ]);
    assert_eq!(store.remove('E', None), 3);
    assert_eq!(store.records, vec![other_drive]);
}

#[test]
fn r114_clear_by_identity_preserves_other_serials_and_models() {
    let pioneer = r114_identity_with_serial("PIONEER", "BDR-UD99", Some("SN123"));
    let other_serial = r114_identity_with_serial("PIONEER", "BDR-UD99", Some("SN456"));
    let asus = identity("ASUS", "DRW-24B1ST");
    let retained = vec![
        CalibrationRecord::manual('E', Some(&other_serial), 43, "now"),
        CalibrationRecord::manual('E', Some(&asus), 6, "now"),
        CalibrationRecord::manual('F', Some(&pioneer), 42, "now"),
    ];
    let mut store = r114_store(retained.clone());
    store.records.push(CalibrationRecord::manual(
        'E',
        Some(&pioneer),
        42,
        "now",
    ));
    assert_eq!(store.remove('E', Some(&pioneer)), 1);
    assert_eq!(store.records, retained);
}

#[test]
fn r114_priority_manual_record_is_adopted_after_confirmation() {
    let identity = identity("ASUS", "DRW-24B1ST");
    let store = r114_store(vec![CalibrationRecord::manual(
        'E',
        Some(&identity),
        42,
        "2026-11-29T00:00:00Z",
    )]);
    let input = KnownOffsetInput {
        drive: 'E',
        identity: Some(&identity),
        override_value: None,
        table: None,
        store: Some(&store),
    };
    let resolution = resolve_known_offset(&input);
    assert_eq!(resolution.source, KnownOffsetSource::ManualConfirmation);
    assert!(resolution.adopted && !resolution.needs_confirmation);
    assert!(!resolution.verified);
    assert_eq!(resolution.offset, 42);

    let explicit_override = resolve_known_offset(&KnownOffsetInput {
        override_value: Some(-54),
        ..input
    });
    assert_eq!(explicit_override.source, KnownOffsetSource::UserOverride);
    assert!(explicit_override.adopted && !explicit_override.verified);
    assert_eq!(explicit_override.offset, -54);
}

#[test]
fn r114_priority_fuzzy_vendor_suggestion_not_adopted() {
    // 表内有同厂商/型号包含候选，但无精确匹配 → 只能作为需确认建议。
    let identity = identity("PIONEER", "BDR-UD04");
    let table = r114_table(&[(667, "PIONEER  - BD-RW   BDR-UD04", 255)]);
    let resolution = resolve_known_offset(&KnownOffsetInput {
        drive: 'E',
        identity: Some(&identity),
        override_value: None,
        table: Some(&table),
        store: None,
    });
    assert_eq!(resolution.source, KnownOffsetSource::ManualSuggestion);
    assert!(!resolution.adopted && resolution.needs_confirmation);
    assert_eq!(resolution.offset, 667);
    assert!(
        resolution
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("未精确收录")),
        "{:?}",
        resolution.fallback_reason
    );
}

#[test]
fn r114_priority_user_override_tops_everything() {
    let identity = identity("PIONEER ", "BD-RW   BDR-UD04");
    let table = r114_table(&[(667, "PIONEER  - BD-RW   BDR-UD04", 255)]);
    let store = r114_store(vec![r114_ar_record(600)]);
    let resolution = resolve_known_offset(&KnownOffsetInput {
        drive: 'E',
        identity: Some(&identity),
        override_value: Some(-54),
        table: Some(&table),
        store: Some(&store),
    });
    assert_eq!(resolution.source, KnownOffsetSource::UserOverride);
    assert_eq!(resolution.offset, -54);
    assert!(resolution.adopted);
    assert!(!resolution.verified);
    assert!(
        resolution
            .warnings
            .iter()
            .any(|warning| warning.contains("显式固定覆盖") && warning.contains("置顶")),
        "{:?}",
        resolution.warnings
    );
}

#[test]
fn r114_priority_default_zero_has_actionable_reason() {
    let identity = identity("UNKNOWN", "WEIRD-DRIVE");
    let resolution = resolve_known_offset(&KnownOffsetInput {
        drive: 'E',
        identity: Some(&identity),
        override_value: None,
        table: None,
        store: None,
    });
    assert_eq!(resolution.source, KnownOffsetSource::DefaultZero);
    assert_eq!(resolution.offset, 0);
    assert!(!resolution.adopted && !resolution.verified);
    assert!(
        resolution
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("未收录") || reason.contains("回退 0")),
        "{:?}",
        resolution.fallback_reason
    );
    assert!(
        resolution
            .warnings
            .iter()
            .any(|warning| warning.contains("自动校准") && warning.contains("手动覆盖")),
        "{:?}",
        resolution.warnings
    );
}

#[test]
fn r114_priority_cache_does_not_match_other_serial() {
    let owner = r114_identity_with_serial("PIONEER ", "BD-RW   BDR-UD99", Some("SN123"));
    let mut record = r114_ar_record(600);
    record.serial_number = Some("SN123".to_string());
    record.drive_key = drive_key('E', Some(&owner));
    record.validate().unwrap();
    let store = r114_store(vec![record]);
    let other = r114_identity_with_serial("PIONEER ", "BD-RW   BDR-UD99", Some("SN999"));
    let resolution = resolve_known_offset(&KnownOffsetInput {
        drive: 'E',
        identity: Some(&other),
        override_value: None,
        table: None,
        store: Some(&store),
    });
    assert_eq!(
        resolution.source,
        KnownOffsetSource::DefaultZero,
        "同型号不同序列号的光驱不得误用缓存"
    );
}
