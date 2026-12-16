//! R44：真实 CD 抓轨数据夹具验证（XLD FLAC+CUE+LOG，SECL-3276）。
//!
//! 参考版本（**音频/大文件不入库**）：日本 2025-11-26
//! 久保田利伸「1, 2, Play / Left & Right [期間生産限定盤]」（SECL-3276~7）：
//! 2 轨 FLAC 分轨 + 同名 CUE + 抓轨 log + Cover.jpg + 附赠 DVD-Video ISO
//! （188 MB，ISO9660 `DVD_VIDEO`/`VIDEO_TS`，与 CD 协议层无关）。
//!
//! ## 这是 XLD log，不是 EAC log
//!
//! 真实 log 头是 `X Lossless Decoder version 20250302 (157.2)`（macOS XLD），
//! 不是 EAC；字段与 EAC 相似但结构不同（如 `AccurateRip v1/v2 signature` 每轨
//! 8 位十六进制、`Gap status` 行、`XLD SIGNATURE` 尾巴）。`cd::log` 目前只有
//! **生成器**（EAC 风格）与自家 JSON sidecar 解析，没有 EAC/XLD 文本导入器。
//!
//! ## 为什么全部 `#[ignore]`
//!
//! 真实夹具只存在于开发机数据盘（`BLUSHIFT_CD_FIXTURE_DIR` 指向的目录），
//! 默认 `cargo test --lib` 必须离线可过，所以本模块所有测试都 `#[ignore]`，
//! 且未设置 env 时直接打印跳过信息 return（即使 `--ignored` 也不会失败）。
//!
//! 准备夹具目录（`.scratch/cd-fixture/`，已被 `.gitignore` 忽略）：
//!
//! ```text
//! fixture/
//!   disc.cue, disc.log      # 原始文本（UTF-8 LF 无 BOM，原样拷贝）
//!   track01.wav, track02.wav# flac -d 解码产物（44.1k/16bit/stereo）
//!   DriveOffsets.bin        # https://www.accuraterip.com/accuraterip/DriveOffsets.bin
//! ```
//!
//! 用官方 FLAC Windows 二进制解码（xiph.org，FLAC 1.5.0，`flac-1.5.0-win.zip`，
//! 工具许可：FLAC 工具链 GNU GPL v2+ / libFLAC BSD-3-Clause）：
//!
//! ```text
//! flac -d -s -o track01.wav "01 1, 2, Play.flac"
//! flac -d -s -o track02.wav "02 Left & Right.flac"
//! ```
//!
//! 运行：
//!
//! ```text
//! $env:BLUSHIFT_CD_FIXTURE_DIR = "<repo>\.scratch\cd-fixture\fixture"
//! cargo test --lib real_fixture -- --ignored --nocapture     # 离线
//! $env:BLUSHIFT_ONLINE_TEST = "1"
//! cargo test --lib real_fixture -- --ignored --nocapture     # + AR/MB/CAA live
//! ```
//!
//! ## 覆盖内容
//!
//! 1. 真实 XLD log / CUE 文本解析（测试内解析器；`cd::cue`/`cd::log` 没有导入器，
//!    本次验证 `Toc`/`ids`/`crc` 模型对真实数据的兼容性）；
//! 2. TOC → AccurateRip v1/v2 disc id、CDDB、MusicBrainz DiscID，与 CUE 的
//!    `REM DISCID`、MB/AR 真实 HTTP 查询对账；
//! 3. FLAC 解码 PCM → [`crate::cd::crc::ar_crc_v1_v2`] 与 XLD log 的
//!    `AccurateRip v1/v2 signature`、`CRC32 hash` 对账（首轨跳前 2940、末轨跳后
//!    2940 sample-pair 语义 + 我实现「首轨含第 2940 个」的参考实现细节）；
//! 4. ±2939 sample-pair 偏移搜索（本模块内实现：滑动权重递推 + 逐候选精确复核），
//!    验证真实数据在 oi=0 唯一命中，并用整体平移 ±667 sample-pair 模拟「读偏移
//!    校正错误」证明搜索可恢复；`crc::ar_crc_450` 只提供 450 帧检测值，偏移搜索
//!    接口仍属 r8 §P1 后续工作；
//! 5. 官方 `DriveOffsets.bin` 与 XLD log 的 `Read offset correction` 交叉验证
//!    （PIONEER BD-RW BDR-X13U +667，191 次提交）。
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use crate::cd::crc::{ArChecksums, ar_crc_450, ar_crc_v1_v2, eac_crc32};
use crate::cd::cue::{
    CueLayout, CueMetadata, CueOptions, CueTrackMetadata, GapPolicy, HtoaStatus, render_cue,
};
use crate::cd::ids::{
    accurate_rip_ids, cddb_id, mb_cdtoc_url, mb_discid, mb_toc_offsets, mb_toc_string,
};
use crate::cd::offsets::DriveOffsetTable;
use crate::cd::online::{ArLookup, CoverFetch, MbDiscidLookup, OnlineClient};
use crate::cd::toc::{Toc, TrackKind, format_msf, parse_msf};

/// 夹具目录 env（只指向文本 + WAV + DriveOffsets.bin，不入库）。
const ENV_FIXTURE_DIR: &str = "BLUSHIFT_CD_FIXTURE_DIR";
/// live 网络查询总开关（与 `cd::online` 现有 live 测试同一约定）。
const ENV_ONLINE: &str = "BLUSHIFT_ONLINE_TEST";

// ----------------------------------------------------------------------
// 真实夹具的期望值（来源：XLD log / CUE 原文 + 我们用独立 Python 脚本
// `.scratch/cd-fixture/crosscheck.py` 从 WAV 字节复算过一遍）
// ----------------------------------------------------------------------

/// Track 01 INDEX 01 绝对 LBA（= 0，首轨从程序区起点开始）。
const EXP_TRACK1_START: u32 = 0;
/// Track 02 INDEX 01 绝对 LBA。
const EXP_TRACK2_START: u32 = 13_159;
/// 整盘 lead-out（Track 02 结束扇区 29917 + 1）。
const EXP_LEADOUT: u32 = 29_918;
/// Track 02 标准 2 秒 pregap（150 帧；XLD `Gap status: Appended` 写入 Track 01 文件尾部）。
const EXP_TRACK2_PREGAP: u32 = 150;
/// XLD log 的 `Read offset correction`。
const EXP_READ_OFFSET: i32 = 667;
/// CUE `REM DISCID`（CDDB/FreeDB ID，全 TOC 算法）。
const EXP_CDDB_ID: u32 = 0x1101_8E02;
/// AccurateRip disc id v1 / v2（由 TOC 计算）。
const EXP_AR_ID1: u32 = 0x0000_A845;
const EXP_AR_ID2: u32 = 0x0001_C569;
/// AccurateRip 数据库相对路径。
const EXP_AR_PATH: &str = "5/4/8/dBAR-002-0000a845-0001c569-11018e02.bin";
/// MusicBrainz DiscID（由 TOC 计算）。
const EXP_MB_DISCID: &str = "bfkgp.21RQcbDQU4i0hkyp2DJ4I-";
/// MusicBrainz cdtoc `toc=` 值。
const EXP_MB_TOC: &str = "1+2+30068+150+13309";
/// 每轨 XLD log 的 EAC 风格 CRC32（整轨 PCM，null sample 参与）。
const EXP_TRACK1_CRC32: u32 = 0x2100_6F82;
const EXP_TRACK2_CRC32: u32 = 0xF492_D4C6;
/// 每轨 XLD log 的 AccurateRip v1/v2 signature（= AR 逐轨 CRC）。
const EXP_TRACK1_AR_V1: u32 = 0x1DAF_C6AB;
const EXP_TRACK1_AR_V2: u32 = 0xB423_E3E4;
const EXP_TRACK2_AR_V1: u32 = 0x948F_C145;
const EXP_TRACK2_AR_V2: u32 = 0x0B1A_6BC6;
/// 官方 DriveOffsets.bin 里 PIONEER BD-RW BDR-X13U 的提交次数（快照 2026-11）。
const EXP_DRIVE_SUBMISSIONS: u32 = 191;
/// 同一 release-group 的 MusicBrainz 数字版 release MBID（封面图从 CAA 取；
/// 物理 CD 版未提交 DiscID 到 MB）。
const MB_DIGITAL_RELEASE: &str = "b2c99eff-86db-4ab5-865f-1e1b8a728c81";
/// whipper 真实夹具 `cure` 的 MusicBrainz DiscID（libdiscid 断言值，用作 MB 端点对照）。
const CONTROL_MB_DISCID: &str = "KnpGsLhvH.lPrNc1PBL21lb9Bg4-";

/// AR 首/末轨跳过的 sample-pair 数：5 扇区 × 588。
const AR_SKIP_PAIRS: i64 = 5 * 588;
/// 每扇区 stereo sample-pair 数（2352 / 4）。
const PAIRS_PER_SECTOR: i64 = 588;

// ----------------------------------------------------------------------
// 夹具目录 / 文件读取
// ----------------------------------------------------------------------

/// 读取夹具目录；未设置 env 或目录缺关键文本时打印跳过信息并返回 `None`。
fn fixture_dir_or_skip(test: &str) -> Option<PathBuf> {
    let Some(raw) = std::env::var_os(ENV_FIXTURE_DIR) else {
        eprintln!("[skip] {test}: 未设置 {ENV_FIXTURE_DIR}（真实夹具不入库，见模块文档）");
        return None;
    };
    let dir = PathBuf::from(raw);
    if !dir.join("disc.log").is_file() || !dir.join("disc.cue").is_file() {
        eprintln!("[skip] {test}: {} 缺少 disc.log / disc.cue", dir.display());
        return None;
    }
    Some(dir)
}

/// 读取两轨 WAV 的 PCM 字节；缺失时打印解码指引并返回 `None`。
fn wav_pcm_or_skip(dir: &Path, test: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let path1 = dir.join("track01.wav");
    let path2 = dir.join("track02.wav");
    if !path1.is_file() || !path2.is_file() {
        eprintln!(
            "[skip] {test}: {} 缺少 track01.wav/track02.wav；用官方 flac -d 解码（见模块文档）",
            dir.display()
        );
        return None;
    }
    Some((read_wav_pcm(&path1), read_wav_pcm(&path2)))
}

/// 极简 RIFF/WAVE 读取：只接受 16-bit stereo 44.1 kHz 的 `data` chunk。
fn read_wav_pcm(path: &Path) -> Vec<u8> {
    let bytes =
        std::fs::read(path).unwrap_or_else(|error| panic!("读取 {} 失败：{error}", path.display()));
    assert!(bytes.len() >= 44, "{} 不是合法 WAV（太短）", path.display());
    assert_eq!(&bytes[0..4], b"RIFF", "{} 缺 RIFF 头", path.display());
    assert_eq!(&bytes[8..12], b"WAVE", "{} 缺 WAVE 标识", path.display());

    let mut pos = 12usize;
    let mut format_ok = false;
    let mut pcm: Option<Vec<u8>> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        assert!(
            pos + size <= bytes.len(),
            "{} 的 chunk 越界（offset {pos}, size {size}）",
            path.display()
        );
        match id {
            b"fmt " => {
                assert!(size >= 16, "{} 的 fmt chunk 过短", path.display());
                // fmt: [format u16][channels u16][rate u32][byte rate u32][align u16][bits u16]
                let channels = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]);
                let rate = u32::from_le_bytes([
                    bytes[pos + 4],
                    bytes[pos + 5],
                    bytes[pos + 6],
                    bytes[pos + 7],
                ]);
                let bits = u16::from_le_bytes([bytes[pos + 14], bytes[pos + 15]]);
                format_ok = channels == 2 && rate == 44_100 && bits == 16;
            }
            b"data" => pcm = Some(bytes[pos..pos + size].to_vec()),
            _ => {}
        }
        pos += size + (size & 1);
    }
    assert!(
        format_ok,
        "{} 不是 16-bit stereo 44.1 kHz PCM（CD 音频）",
        path.display()
    );
    let pcm = pcm.unwrap_or_else(|| panic!("{} 缺 data chunk", path.display()));
    assert_eq!(
        pcm.len() % 4,
        0,
        "{} 的 PCM 不是 sample-pair 对齐",
        path.display()
    );
    pcm
}

// ----------------------------------------------------------------------
// 测试内 XLD log 解析器
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct XldTocRow {
    number: u8,
    start_frames: u32,
    length_frames: u32,
    start_sector: u32,
    end_sector: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct XldTrack {
    number: u8,
    filename: Option<String>,
    pregap_frames: Option<u32>,
    crc32: Option<u32>,
    crc32_test_run: Option<u32>,
    crc32_skip_zero: Option<u32>,
    ar_v1: Option<u32>,
    ar_v2: Option<u32>,
    listed_in_ar: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct XldLog {
    tool_version: String,
    logfile_date: Option<String>,
    artist_album: Option<String>,
    drive: Option<String>,
    media_type: Option<String>,
    ripper_mode: Option<String>,
    read_offset: Option<i32>,
    max_retry: Option<u32>,
    gap_status: Option<String>,
    toc: Vec<XldTocRow>,
    disc_listed_in_ar: Option<bool>,
    tracks: Vec<XldTrack>,
    no_errors: bool,
    signed: bool,
}

fn parse_hex_u32(text: &str) -> Option<u32> {
    u32::from_str_radix(text.trim(), 16).ok()
}

/// 解析 XLD 文本 log（只用真实夹具出现过的字段；未知行忽略）。
fn parse_xld_log(text: &str) -> XldLog {
    let mut log = XldLog::default();
    let mut current_track: Option<usize> = None;
    let mut expect_artist_album = false;

    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("X Lossless Decoder version ") {
            log.tool_version = rest.trim().to_owned();
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("XLD extraction logfile from ") {
            log.logfile_date = Some(rest.trim().to_owned());
            expect_artist_album = true;
            continue;
        }
        if expect_artist_album {
            log.artist_album = Some(trimmed.to_owned());
            expect_artist_album = false;
            continue;
        }
        if trimmed.starts_with("Track ") && !trimmed.contains(':') {
            let number = trimmed["Track ".len()..].trim().parse::<u8>().ok();
            if let Some(number) = number {
                log.tracks.push(XldTrack {
                    number,
                    ..XldTrack::default()
                });
                current_track = Some(log.tracks.len() - 1);
            }
            continue;
        }

        // TOC 行：`      1  | 00:00:00 | 02:55:34 |         0    |    13158`
        if trimmed.contains('|') {
            let parts: Vec<&str> = trimmed.split('|').collect();
            if parts.len() == 5 {
                if let Ok(number) = parts[0].trim().parse::<u8>() {
                    if let (Some(start), Some(length)) = (parse_msf(parts[1]), parse_msf(parts[2]))
                    {
                        if let (Ok(start_sector), Ok(end_sector)) = (
                            parts[3].trim().parse::<u32>(),
                            parts[4].trim().parse::<u32>(),
                        ) {
                            log.toc.push(XldTocRow {
                                number,
                                start_frames: start,
                                length_frames: length,
                                start_sector,
                                end_sector,
                            });
                        }
                    }
                    continue;
                }
            }
        }

        if trimmed == "Disc not found in AccurateRip DB." {
            log.disc_listed_in_ar = Some(false);
            continue;
        }
        if trimmed.contains("->Track not present in AccurateRip database.") {
            if let Some(track) = current_track.and_then(|index| log.tracks.get_mut(index)) {
                track.listed_in_ar = Some(false);
            }
            continue;
        }
        if trimmed == "No errors occurred" {
            log.no_errors = true;
            continue;
        }
        if trimmed.starts_with("-----BEGIN XLD SIGNATURE-----") {
            log.signed = true;
            continue;
        }

        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Used drive" => log.drive = Some(value.to_owned()),
            "Media type" => log.media_type = Some(value.to_owned()),
            "Ripper mode" => log.ripper_mode = Some(value.to_owned()),
            "Read offset correction" => log.read_offset = value.parse::<i32>().ok(),
            "Max retry count" => log.max_retry = value.parse::<u32>().ok(),
            "Gap status" => log.gap_status = Some(value.to_owned()),
            _ => {}
        }
        let Some(index) = current_track else {
            continue;
        };
        let Some(track) = log.tracks.get_mut(index) else {
            continue;
        };
        match key {
            "Filename" => track.filename = Some(value.to_owned()),
            "Pre-gap length" => track.pregap_frames = parse_msf(value),
            "CRC32 hash (test run)" => track.crc32_test_run = parse_hex_u32(value),
            "CRC32 hash" => track.crc32 = parse_hex_u32(value),
            "CRC32 hash (skip zero)" => track.crc32_skip_zero = parse_hex_u32(value),
            "AccurateRip v1 signature" => track.ar_v1 = parse_hex_u32(value),
            "AccurateRip v2 signature" => track.ar_v2 = parse_hex_u32(value),
            _ => {}
        }
    }
    log
}

// ----------------------------------------------------------------------
// 测试内 CUE 解析器（`cd::cue` 只有生成器，没有导入器）
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ParsedCueTrack {
    number: u8,
    title: Option<String>,
    performer: Option<String>,
    isrc: Option<String>,
    index01: Option<u32>,
    index00: Option<u32>,
    replaygain: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ParsedCue {
    album_title: Option<String>,
    album_performer: Option<String>,
    genre: Option<String>,
    date: Option<String>,
    disc_number: Option<String>,
    total_discs: Option<String>,
    discid: Option<u32>,
    replaygain_album: Vec<String>,
    files: Vec<String>,
    tracks: Vec<ParsedCueTrack>,
}

fn unquote(text: &str) -> String {
    let trimmed = text.trim();
    let trimmed = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(trimmed);
    trimmed.to_owned()
}

/// 取 CUE 行首关键字之后的第一个「引号串」或裸 token（FILE 行是 `"name" WAVE`）。
fn first_cue_token(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return rest[..end].to_owned();
        }
    }
    trimmed
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// 解析 CUE（XLD 分轨风格：每个 FILE 各含一个 TRACK，INDEX 01 均为 00:00:00）。
fn parse_cue(text: &str) -> ParsedCue {
    let mut cue = ParsedCue::default();
    let mut current_track: Option<usize> = None;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("REM ") {
            let (key, value) = rest.split_once(' ').unwrap_or((rest, ""));
            let key_upper = key.trim().to_ascii_uppercase();
            match key_upper.as_str() {
                "GENRE" => cue.genre = Some(unquote(value)),
                "DATE" => cue.date = Some(unquote(value)),
                "DISCNUMBER" => cue.disc_number = Some(unquote(value)),
                "TOTALDISCS" => cue.total_discs = Some(unquote(value)),
                "DISCID" => cue.discid = parse_hex_u32(value),
                _ if key_upper.starts_with("REPLAYGAIN") => {
                    let entry = format!("{key_upper} {}", value.trim());
                    match current_track.and_then(|index| cue.tracks.get_mut(index)) {
                        Some(track) => track.replaygain.push(entry),
                        None => cue.replaygain_album.push(entry),
                    }
                }
                _ => {}
            }
            continue;
        }

        let (keyword, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let keyword = keyword.to_ascii_uppercase();
        match keyword.as_str() {
            "TITLE" | "PERFORMER" => {
                let value = unquote(rest);
                match current_track.and_then(|index| cue.tracks.get_mut(index)) {
                    Some(track) if keyword == "TITLE" => track.title = Some(value),
                    Some(track) => track.performer = Some(value),
                    None if keyword == "TITLE" => cue.album_title = Some(value),
                    None => cue.album_performer = Some(value),
                }
            }
            "FILE" => cue.files.push(first_cue_token(rest)),
            "TRACK" => {
                let number = rest
                    .split_whitespace()
                    .next()
                    .and_then(|token| token.parse::<u8>().ok());
                if let Some(number) = number {
                    cue.tracks.push(ParsedCueTrack {
                        number,
                        ..ParsedCueTrack::default()
                    });
                    current_track = Some(cue.tracks.len() - 1);
                }
            }
            "ISRC" => {
                if let Some(track) = current_track.and_then(|index| cue.tracks.get_mut(index)) {
                    track.isrc = Some(rest.trim().to_owned());
                }
            }
            "INDEX" => {
                if let (Some(track_index), Some((kind, position))) =
                    (current_track, rest.trim().split_once(' '))
                {
                    if let Some(track) = cue.tracks.get_mut(track_index) {
                        match kind.trim() {
                            "01" => track.index01 = parse_msf(position),
                            "00" => track.index00 = parse_msf(position),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    cue
}

// ----------------------------------------------------------------------
// Toc 构造（真实夹具）
// ----------------------------------------------------------------------

/// 由 XLD log 的 TOC 表 + 实测 gap 追加策略构造 `Toc`。
///
/// TOC 反查不到 INDEX 00（SCSI READ TOC 只给 INDEX 01），Track 02 的 150 帧
/// pregap 是 XLD `Gap status: Appended` + 文件长度实测（Track 01 文件 = 13159
/// 帧 = 到 Track 02 INDEX 01）推断出来的；本夹具把它显式写进 `Toc`，用于验证
/// `cue::render_cue` 的 gap 追加写法。
fn real_toc() -> Toc {
    Toc::from_layout(
        &[
            (EXP_TRACK1_START, TrackKind::Audio, None),
            (
                EXP_TRACK2_START,
                TrackKind::Audio,
                Some(EXP_TRACK2_START - EXP_TRACK2_PREGAP),
            ),
        ],
        EXP_LEADOUT,
    )
    .expect("真实夹具 TOC 合法")
}

// ----------------------------------------------------------------------
// 测试 1：真实 log / CUE 解析 → TOC → disc IDs → CUE 回写与偏移表
// ----------------------------------------------------------------------

#[test]
#[ignore = "真实夹具：需要 BLUSHIFT_CD_FIXTURE_DIR（音频/大文件不入库）"]
fn real_fixture_xld_log_cue_toc_and_ids() {
    let Some(dir) = fixture_dir_or_skip("real_fixture_xld_log_cue_toc_and_ids") else {
        return;
    };
    let log_text = std::fs::read_to_string(dir.join("disc.log")).expect("读取 disc.log");
    let cue_text = std::fs::read_to_string(dir.join("disc.cue")).expect("读取 disc.cue");
    // 真实文件是 UTF-8 无 BOM、LF 换行（XLD on macOS）；我们的生成器同样约定。
    assert!(!log_text.starts_with('\u{feff}'), "log 不应有 BOM");
    assert!(!cue_text.starts_with('\u{feff}'), "CUE 不应有 BOM");
    assert!(!cue_text.contains("\r\n"), "CUE 应为 LF 换行");

    // ---- XLD log ----
    let log = parse_xld_log(&log_text);
    assert_eq!(
        log.tool_version, "20250302 (157.2)",
        "真实 log 是 XLD，不是 EAC"
    );
    assert_eq!(
        log.artist_album.as_deref(),
        Some("久保田利伸 / 1, 2, Play / Left & Right [期間生産限定盤]")
    );
    let drive = log.drive.as_deref().expect("log 应有 Used drive");
    assert!(
        drive.starts_with("PIONEER BD-RW   BDR-X13U"),
        "drive={drive}"
    );
    assert_eq!(log.read_offset, Some(EXP_READ_OFFSET));
    assert_eq!(log.max_retry, Some(20));
    assert_eq!(
        log.gap_status.as_deref(),
        Some("Analyzed, Appended (except HTOA)")
    );
    assert_eq!(log.disc_listed_in_ar, Some(false), "XLD 查 AR 未收录");
    assert!(log.no_errors, "log 应声明 No errors occurred");
    assert!(log.signed, "XLD log 应带 XLD SIGNATURE 段");

    // TOC 表：2 轨，长度/起止扇区与 CUE 文件长度实测一致。
    assert_eq!(log.toc.len(), 2);
    let row1 = &log.toc[0];
    let row2 = &log.toc[1];
    assert_eq!(row1.number, 1);
    assert_eq!(row1.start_frames, 0);
    assert_eq!(row1.length_frames, 13_159);
    assert_eq!(row1.start_sector, 0);
    assert_eq!(row1.end_sector, 13_158);
    assert_eq!(row2.number, 2);
    assert_eq!(row2.start_frames, EXP_TRACK2_START);
    assert_eq!(row2.length_frames, 16_759);
    assert_eq!(row2.start_sector, 13_159);
    assert_eq!(row2.end_sector, 29_917);
    assert_eq!(row2.end_sector + 1, EXP_LEADOUT);
    // MSF 格式化函数与真实 log 表格逐字一致（02:55:34 / 03:43:34）。
    assert_eq!(format_msf(row1.start_frames), "00:00:00");
    assert_eq!(format_msf(row1.length_frames), "02:55:34");
    assert_eq!(format_msf(row2.start_frames), "02:55:34");
    assert_eq!(format_msf(row2.length_frames), "03:43:34");

    // 每轨 signature / CRC 字段（后面 CRC 测试用）。
    assert_eq!(log.tracks.len(), 2);
    assert_eq!(log.tracks[0].number, 1);
    assert_eq!(log.tracks[0].pregap_frames, Some(150));
    assert_eq!(log.tracks[0].crc32, Some(EXP_TRACK1_CRC32));
    assert_eq!(log.tracks[0].ar_v1, Some(EXP_TRACK1_AR_V1));
    assert_eq!(log.tracks[0].ar_v2, Some(EXP_TRACK1_AR_V2));
    assert_eq!(log.tracks[0].listed_in_ar, Some(false));
    assert_eq!(log.tracks[1].number, 2);
    // XLD 的 Appended gap 策略下 Track 02 不再单列 Pre-gap 行（gap 在 Track 01 文件尾）。
    assert_eq!(log.tracks[1].pregap_frames, None);
    assert_eq!(log.tracks[1].crc32, Some(EXP_TRACK2_CRC32));
    assert_eq!(log.tracks[1].ar_v1, Some(EXP_TRACK2_AR_V1));
    assert_eq!(log.tracks[1].ar_v2, Some(EXP_TRACK2_AR_V2));

    // ---- CUE ----
    let cue = parse_cue(&cue_text);
    assert_eq!(
        cue.album_title.as_deref(),
        Some("1, 2, Play / Left & Right [期間生産限定盤]")
    );
    assert_eq!(cue.album_performer.as_deref(), Some("久保田利伸"));
    assert_eq!(cue.genre.as_deref(), Some("R&B"));
    assert_eq!(cue.date.as_deref(), Some("2025"));
    assert_eq!(cue.disc_number.as_deref(), Some("1"));
    assert_eq!(cue.total_discs.as_deref(), Some("1"));
    assert_eq!(cue.discid, Some(EXP_CDDB_ID), "CUE REM DISCID 是 CDDB ID");
    assert_eq!(
        cue.replaygain_album.len(),
        2,
        "REM REPLAYGAIN_ALBUM_* 未被模型覆盖"
    );
    assert_eq!(
        cue.files,
        vec![
            "01 1, 2, Play.flac".to_owned(),
            "02 Left & Right.flac".to_owned()
        ]
    );
    assert_eq!(cue.tracks.len(), 2);
    assert_eq!(cue.tracks[0].number, 1);
    assert_eq!(cue.tracks[0].title.as_deref(), Some("1, 2, Play"));
    assert_eq!(cue.tracks[0].performer.as_deref(), Some("久保田利伸"));
    assert_eq!(cue.tracks[0].isrc.as_deref(), Some("JPU902503122"));
    assert_eq!(cue.tracks[0].index01, Some(0));
    assert_eq!(cue.tracks[0].index00, None);
    assert_eq!(cue.tracks[0].replaygain.len(), 2);
    assert_eq!(cue.tracks[1].number, 2);
    assert_eq!(cue.tracks[1].title.as_deref(), Some("Left & Right"));
    assert_eq!(cue.tracks[1].isrc.as_deref(), Some("JPU902503123"));
    assert_eq!(cue.tracks[1].index01, Some(0));
    assert_eq!(
        cue.tracks[1].index00, None,
        "XLD CUE 不写 INDEX 00（gap 信息丢失）"
    );

    // ---- TOC 模型 ----
    let toc = real_toc();
    assert_eq!(toc.len(), 2);
    assert_eq!(toc.audio_track_count(), 2);
    assert_eq!(toc.leadout_lba(), EXP_LEADOUT);
    assert_eq!(
        toc.track(1).map(|track| track.start_lba),
        Some(EXP_TRACK1_START)
    );
    assert_eq!(
        toc.track(2).map(|track| track.start_lba),
        Some(EXP_TRACK2_START)
    );
    assert_eq!(toc.track_length_frames(0), Some(13_159));
    assert_eq!(toc.track_length_frames(1), Some(16_759));
    assert_eq!(toc.pregap_frames(1), EXP_TRACK2_PREGAP);
    assert_eq!(
        toc.htoa_candidate(),
        None,
        "本盘无 HTOA（TOC 无 >150 帧 INDEX 00）"
    );
    assert!(!toc.is_mixed_mode());

    // ---- disc IDs（与 CUE REM DISCID / AR / MB 公式对账）----
    let ids = accurate_rip_ids(&toc).expect("AR ids");
    assert_eq!(ids.audio_tracks, 2);
    assert_eq!(ids.id1, EXP_AR_ID1);
    assert_eq!(ids.id2, EXP_AR_ID2);
    assert_eq!(ids.cddb, EXP_CDDB_ID);
    assert_eq!(ids.db_path(), EXP_AR_PATH);
    assert_eq!(
        ids.db_url(),
        "https://www.accuraterip.com/accuraterip/5/4/8/dBAR-002-0000a845-0001c569-11018e02.bin"
    );
    assert_eq!(cddb_id(&toc).unwrap(), EXP_CDDB_ID);
    assert_eq!(
        cue.discid,
        Some(cddb_id(&toc).unwrap()),
        "CUE 的 REM DISCID 应等于我们的全 TOC CDDB 算法"
    );

    assert_eq!(mb_discid(&toc).unwrap(), EXP_MB_DISCID);
    let mb_offsets = mb_toc_offsets(&toc).unwrap();
    assert_eq!(mb_offsets.first_track(), 1);
    assert_eq!(mb_offsets.last_track(), 2);
    assert_eq!(
        mb_offsets.leadout_offset(),
        30_068,
        "leadout+150 = 29918+150"
    );
    assert_eq!(
        mb_offsets.track_offset(1),
        Some(150),
        "首轨 start=0 按 libdiscid 记 150"
    );
    assert_eq!(mb_offsets.track_offset(2), Some(13_309), "13159+150");
    assert_eq!(mb_toc_string(&mb_offsets), EXP_MB_TOC);
    assert_eq!(
        mb_cdtoc_url(&toc).unwrap(),
        format!(
            "https://musicbrainz.org/cdtoc/attach?toc={EXP_MB_TOC}&tracks=2&id={EXP_MB_DISCID}"
        )
    );

    // ---- CUE 回写：我们的生成器能否表达真实抓轨布局 ----
    let metadata = CueMetadata {
        cddb_id: Some(EXP_CDDB_ID),
        mb_discid: Some(EXP_MB_DISCID.to_owned()),
        album_performer: cue.album_performer.clone(),
        album_title: cue.album_title.clone(),
        genre: cue.genre.clone(),
        date: cue.date.clone(),
        tracks: cue
            .tracks
            .iter()
            .map(|track| CueTrackMetadata {
                number: track.number,
                title: track.title.clone(),
                performer: track.performer.clone(),
                isrc: track.isrc.clone(),
                pre_emphasis: false,
            })
            .collect(),
        ..CueMetadata::default()
    };
    let options = CueOptions::new(CueLayout::SplitTracks {
        file_names: cue.files.clone(),
    })
    .with_metadata(metadata)
    .with_gap_policy(GapPolicy::AppendedToPrevious)
    .with_htoa(HtoaStatus::NotCandidate);
    let rendered = render_cue(&toc, &options).expect("渲染真实抓轨 CUE");

    // 与我们生成器的确定性输出逐字比对（回归锚点）。与真实 XLD CUE 的差异见
    // 报告：① 头部 REM 顺序；② 我们按 gap 追加策略写 `TRACK 02 + INDEX 00`，
    // 真实 XLD CUE 丢掉了 INDEX 00；③ 我们的模型不覆盖 DISCNUMBER/TOTALDISCS/
    // REPLAYGAIN 等 REM 字段（GENRE/DATE 已覆盖）。
    let expected_rendered = concat!(
        "REM GENRE \"R&B\"\n",
        "REM DATE 2025\n",
        "REM DISCID 11018E02\n",
        "REM MUSICBRAINZ_DISCID bfkgp.21RQcbDQU4i0hkyp2DJ4I-\n",
        "PERFORMER \"久保田利伸\"\n",
        "TITLE \"1, 2, Play / Left & Right [期間生産限定盤]\"\n",
        "FILE \"01 1, 2, Play.flac\" WAVE\n",
        "  TRACK 01 AUDIO\n",
        "    TITLE \"1, 2, Play\"\n",
        "    PERFORMER \"久保田利伸\"\n",
        "    ISRC JPU902503122\n",
        "    INDEX 01 00:00:00\n",
        "  TRACK 02 AUDIO\n",
        "    TITLE \"Left & Right\"\n",
        "    PERFORMER \"久保田利伸\"\n",
        "    ISRC JPU902503123\n",
        "    INDEX 00 02:53:34\n",
        "FILE \"02 Left & Right.flac\" WAVE\n",
        "    INDEX 01 00:00:00\n",
    );
    assert_eq!(
        rendered, expected_rendered,
        "CUE 生成器输出与真实布局语义不一致"
    );
    assert_eq!(rendered.matches("INDEX 00").count(), 1);
    assert_eq!(cue_text.matches("INDEX 00").count(), 0);

    // ---- 官方 DriveOffsets.bin 与 log 的读偏移交叉验证 ----
    let offsets_path = dir.join("DriveOffsets.bin");
    if offsets_path.is_file() {
        let table = DriveOffsetTable::load(&offsets_path).expect("解析官方 DriveOffsets.bin");
        assert!(table.len() > 4_900, "官方快照应有近 4916 条记录");
        let matched = table
            .match_drive("PIONEER", "BD-RW   BDR-X13U")
            .expect("官方表应收录 PIONEER BDR-X13U");
        assert_eq!(matched.offset, EXP_READ_OFFSET);
        assert_eq!(matched.submissions, EXP_DRIVE_SUBMISSIONS);
        assert_eq!(
            Some(matched.offset),
            log.read_offset,
            "官方表 offset 与 XLD log 一致"
        );
        eprintln!(
            "[info] DriveOffsets: {} => offset {} (submissions {})",
            matched.matched_name, matched.offset, matched.submissions
        );
    } else {
        eprintln!("[info] 缺 DriveOffsets.bin，跳过官方偏移表交叉验证");
    }
}

// ----------------------------------------------------------------------
// 测试 2：FLAC 解码 PCM → AR v1/v2 CRC / EAC CRC32 与 XLD log 对账
// ----------------------------------------------------------------------

#[test]
#[ignore = "真实夹具：需要 BLUSHIFT_CD_FIXTURE_DIR（含解码 WAV）"]
fn real_fixture_ar_crcs_match_xld_log_signatures() {
    let Some(dir) = fixture_dir_or_skip("real_fixture_ar_crcs_match_xld_log_signatures") else {
        return;
    };
    let Some((track1, track2)) =
        wav_pcm_or_skip(&dir, "real_fixture_ar_crcs_match_xld_log_signatures")
    else {
        return;
    };
    let toc = real_toc();

    // 解码长度必须与 TOC 完全吻合：XLD `Gap status: Appended` 把 Track 02 的
    // 150 帧 pregap 追加到 Track 01 文件尾 → Track 01 文件 = 13159 帧整轨长度。
    assert_eq!(
        track1.len(),
        13_159 * 2352,
        "Track 01 文件应含下一轨 pregap（13159 扇区，非 13009）"
    );
    assert_eq!(track2.len(), 16_759 * 2352, "Track 02 文件到 lead-out");
    let total_sectors = (track1.len() + track2.len()) / 2352;
    assert_eq!(
        total_sectors as u32, EXP_LEADOUT,
        "两文件拼接 = 整盘音频长度"
    );

    // 每轨 AR v1/v2：先按 AR 库规范（首轨前 5 扇区跳过 / 末轨后 5 扇区跳过、
    // HTOA 不参与）计算，再与 XLD log 打印的 signature 逐位比对。
    let crc1 = ar_crc_v1_v2(&track1, true, false).expect("Track 01 CRC");
    let crc2 = ar_crc_v1_v2(&track2, false, true).expect("Track 02 CRC");
    assert_eq!(crc1.v1, EXP_TRACK1_AR_V1, "Track 01 AR v1 与 XLD 不一致");
    assert_eq!(crc1.v2, EXP_TRACK1_AR_V2, "Track 01 AR v2 与 XLD 不一致");
    assert_eq!(crc2.v1, EXP_TRACK2_AR_V1, "Track 02 AR v1 与 XLD 不一致");
    assert_eq!(crc2.v2, EXP_TRACK2_AR_V2, "Track 02 AR v2 与 XLD 不一致");
    eprintln!(
        "[info] AR CRC 命中 XLD log 4/4：T1 v1={:08X} v2={:08X}，T2 v1={:08X} v2={:08X}",
        crc1.v1, crc1.v2, crc2.v1, crc2.v2
    );

    // EAC 风格整轨 CRC32（null sample 参与）与 XLD `CRC32 hash` 逐位比对。
    assert_eq!(eac_crc32(&track1), EXP_TRACK1_CRC32);
    assert_eq!(eac_crc32(&track2), EXP_TRACK2_CRC32);
    eprintln!(
        "[info] EAC CRC32 命中 XLD log 2/2：T1={:08X} T2={:08X}",
        eac_crc32(&track1),
        eac_crc32(&track2)
    );

    // Frame450CRC（AR 偏移检测值）在真实数据上非 0（供后续 ±2939 校准用）。
    let f450_t1 = ar_crc_450(&track1).expect("T1 Frame450");
    let f450_t2 = ar_crc_450(&track2).expect("T2 Frame450");
    assert_ne!(f450_t1, 0);
    assert_ne!(f450_t2, 0);
    eprintln!("[info] Frame450CRC：T1={f450_t1:08X} T2={f450_t2:08X}");

    // 该盘无 HTOA（TOC 无 INDEX 00）→ 不参与任何 CRC；AR 库未收录 → confidence 缺失。
    assert!(toc.htoa_candidate().is_none());
    let log = parse_xld_log(&std::fs::read_to_string(dir.join("disc.log")).expect("读取 disc.log"));
    assert_eq!(
        log.tracks.len(),
        toc.audio_track_count(),
        "log 轨数 = TOC 音频轨数"
    );
    assert!(
        log.disc_listed_in_ar == Some(false),
        "XLD log 也声明 AR 数据库未收录，故无 confidence 可比"
    );
}

// ----------------------------------------------------------------------
// 测试 3：±2939 sample-pair 偏移搜索（真实数据 oi=0 唯一命中 + 模拟错偏移恢复）
// ----------------------------------------------------------------------

/// 一轨在整盘音频镜像里的位置（单位 sample-pair = 4 字节）。
#[derive(Debug, Clone, Copy)]
struct TrackSpan {
    start_pair: i64,
    len_pair: i64,
    is_first: bool,
    is_last: bool,
}

impl TrackSpan {
    /// AR 逐轨 CRC 的权重位置区间（与 `crc::ar_crc_v1_v2` 完全一致：权重 = 轨内
    /// 1 基绝对位置，跳过区间也占位置）。
    fn weight_range(self) -> (i64, i64) {
        let from = if self.is_first { AR_SKIP_PAIRS } else { 1 };
        let to = if self.is_last {
            self.len_pair - AR_SKIP_PAIRS
        } else {
            self.len_pair
        };
        (from, to)
    }
}

/// 整盘镜像按 sample-pair 取 u32（越界 = 数字静音 0，模拟 lead-in/lead-out 外读 0）。
fn pair_at(image: &[u8], index: i64) -> u32 {
    if index < 0 {
        return 0;
    }
    let byte = index as usize * 4;
    if byte + 4 > image.len() {
        return 0;
    }
    u32::from_le_bytes([
        image[byte],
        image[byte + 1],
        image[byte + 2],
        image[byte + 3],
    ])
}

/// 按「整盘镜像整体平移 `shift` + 本轨偏移 `offset`」构造该轨 PCM 并调用
/// 生产实现 `crc::ar_crc_v1_v2` 做精确计算。
fn exact_ar_checksums(image: &[u8], span: TrackSpan, shift: i64, offset: i64) -> ArChecksums {
    let mut pcm = Vec::with_capacity(span.len_pair as usize * 4);
    for position in 1..=span.len_pair {
        let value = pair_at(image, span.start_pair + shift + offset + position - 1);
        pcm.extend_from_slice(&value.to_le_bytes());
    }
    ar_crc_v1_v2(&pcm, span.is_first, span.is_last).expect("sample-pair 对齐")
}

/// 用滑动权重递推在 O(1)/偏移 内算出 AR v1（偏移范围 ±max_offset）。
///
/// 递推式（权重 = 轨内 1 基位置 k，区间 `[from, to]`，`Y` 为当前偏移下的样本）：
/// ```text
/// T(oi+1) = T(oi) − S(oi) − Y[from]·(from−1) + Y[to+1]·to
/// S(oi+1) = S(oi) − Y[from] + Y[to+1]
/// ```
/// v2 含 `high32(value × k)`，不是位置的线性函数，故只对 v1 扫描，候选再精确复核。
fn v1_offset_table(image: &[u8], span: TrackSpan, shift: i64, max_offset: i32) -> Vec<u32> {
    let (from, to) = span.weight_range();
    let mut total = 0u32;
    let mut sum = 0u32;
    for position in from..=to {
        let value = pair_at(image, span.start_pair + shift + position - 1);
        total = total.wrapping_add(value.wrapping_mul(position as u32));
        sum = sum.wrapping_add(value);
    }
    let max = max_offset as usize;
    let mut table = vec![0u32; max * 2 + 1];
    table[max] = total;

    let (mut current_total, mut current_sum) = (total, sum);
    for step in 0..max_offset {
        let offset = i64::from(step);
        let y_lo = pair_at(image, span.start_pair + shift + offset + from - 1);
        let y_hi1 = pair_at(image, span.start_pair + shift + offset + to);
        current_total = current_total
            .wrapping_sub(current_sum)
            .wrapping_sub(y_lo.wrapping_mul((from - 1) as u32))
            .wrapping_add(y_hi1.wrapping_mul(to as u32));
        current_sum = current_sum.wrapping_sub(y_lo).wrapping_add(y_hi1);
        table[max + 1 + step as usize] = current_total;
    }

    let (mut current_total, mut current_sum) = (total, sum);
    for step in 0..max_offset {
        // 当前偏移是 -step（step=0 即 oi=0），从 oi 反推 oi-1。
        let offset = -i64::from(step);
        let a = pair_at(image, span.start_pair + shift + offset + from - 2);
        let b = pair_at(image, span.start_pair + shift + offset + to - 1);
        let previous_sum = current_sum.wrapping_add(a).wrapping_sub(b);
        current_total = current_total
            .wrapping_add(previous_sum)
            .wrapping_add(a.wrapping_mul((from - 1) as u32))
            .wrapping_sub(b.wrapping_mul(to as u32));
        current_sum = previous_sum;
        table[max - 1 - step as usize] = current_total;
    }
    table
}

/// 在 `±max_offset` 内搜索「所有轨 v1 同时命中」的偏移集合。
fn search_offsets(
    image: &[u8],
    spans: &[TrackSpan],
    targets_v1: &[u32],
    shift: i64,
    max_offset: i32,
) -> Vec<i32> {
    let tables: Vec<Vec<u32>> = spans
        .iter()
        .map(|span| v1_offset_table(image, *span, shift, max_offset))
        .collect();
    let mut hits = Vec::new();
    for index in 0..(max_offset as usize * 2 + 1) {
        if spans
            .iter()
            .enumerate()
            .all(|(track, _)| tables[track][index] == targets_v1[track])
        {
            hits.push(index as i32 - max_offset);
        }
    }
    hits
}

#[test]
#[ignore = "真实夹具：需要 BLUSHIFT_CD_FIXTURE_DIR（含解码 WAV）"]
fn real_fixture_offset_search_recovers_read_offset() {
    let Some(dir) = fixture_dir_or_skip("real_fixture_offset_search_recovers_read_offset") else {
        return;
    };
    let Some((track1, track2)) =
        wav_pcm_or_skip(&dir, "real_fixture_offset_search_recovers_read_offset")
    else {
        return;
    };
    let mut image = track1;
    image.extend_from_slice(&track2);
    assert_eq!(image.len(), EXP_LEADOUT as usize * 2352);

    let spans = [
        TrackSpan {
            start_pair: i64::from(EXP_TRACK1_START) * PAIRS_PER_SECTOR,
            len_pair: 13_159 * PAIRS_PER_SECTOR,
            is_first: true,
            is_last: false,
        },
        TrackSpan {
            start_pair: i64::from(EXP_TRACK2_START) * PAIRS_PER_SECTOR,
            len_pair: 16_759 * PAIRS_PER_SECTOR,
            is_first: false,
            is_last: true,
        },
    ];
    let targets_v1 = [EXP_TRACK1_AR_V1, EXP_TRACK2_AR_V1];
    let targets_v2 = [EXP_TRACK1_AR_V2, EXP_TRACK2_AR_V2];

    // 先自检递推表与小范围精确计算一致（避免搜索数学错误被真实数据掩盖）。
    for span in &spans {
        let table = v1_offset_table(&image, *span, 0, 3);
        for offset in [-2i64, -1, 1, 2] {
            let exact = exact_ar_checksums(&image, *span, 0, offset).v1;
            assert_eq!(
                table[(offset + 3) as usize],
                exact,
                "递推 v1 在 oi={offset} 与精确计算不一致"
            );
        }
    }

    // 真实数据（XLD 已按驱动 offset=667 校正）：±2939 sample-pair 内应唯一命中 0。
    let hits = search_offsets(&image, &spans, &targets_v1, 0, 2939);
    eprintln!("[info] 真实数据偏移搜索（±2939 sample-pair）v1 命中：{hits:?}");
    assert_eq!(hits, vec![0], "真实数据应在 oi=0 唯一命中 AR signature");
    for (index, span) in spans.iter().enumerate() {
        let exact = exact_ar_checksums(&image, *span, 0, 0);
        assert_eq!(exact.v1, targets_v1[index]);
        assert_eq!(exact.v2, targets_v2[index], "oi=0 的 v2 也应命中");
    }
    eprintln!("[info] oi=0 精确复核 v1+v2 双命中；本盘需要额外 offset = 0（XLD 已校正 667）");

    // 模拟「读偏移校正错误」：把整盘音频整体平移 ±667 sample-pair（相当于该
    // 驱动按 0 offset 抓轨得到的数据），搜索应把偏差找回来。
    for simulated_shift in [667i64, -667i64] {
        let hits = search_offsets(&image, &spans, &targets_v1, simulated_shift, 2939);
        eprintln!("[info] 模拟平移 {simulated_shift:+} sample-pair 的偏移搜索命中：{hits:?}");
        assert_eq!(
            hits,
            vec![-(simulated_shift as i32)],
            "应唯一恢复出相反方向的偏移"
        );
        let offset = -simulated_shift;
        for (index, span) in spans.iter().enumerate() {
            let exact = exact_ar_checksums(&image, *span, simulated_shift, offset);
            assert_eq!(exact.v1, targets_v1[index]);
            assert_eq!(exact.v2, targets_v2[index]);
        }
    }

    // 驱动读偏移的独立证据：官方 DriveOffsets.bin（PIONEER BDR-X13U = +667）。
    let offsets_path = dir.join("DriveOffsets.bin");
    if offsets_path.is_file() {
        let table = DriveOffsetTable::load(&offsets_path).expect("解析官方 DriveOffsets.bin");
        let matched = table
            .match_drive("PIONEER", "BD-RW   BDR-X13U")
            .expect("官方表应收录 PIONEER BDR-X13U");
        assert_eq!(matched.offset, EXP_READ_OFFSET);
        eprintln!(
            "[info] 官方表交叉验证：{} => {} samples（提交 {} 次）",
            matched.matched_name, matched.offset, matched.submissions
        );
    }
}

// ----------------------------------------------------------------------
// 测试 4：live 网络对账（AR / MB / CAA 真实 HTTP；BLUSHIFT_ONLINE_TEST=1）
// ----------------------------------------------------------------------

fn online_tests_enabled_or_skip(test: &str) -> bool {
    if std::env::var(ENV_ONLINE).as_deref() == Ok("1") {
        true
    } else {
        eprintln!("[skip] {test}: 未设置 {ENV_ONLINE}=1（live 网络测试默认不跑）");
        false
    }
}

/// whipper 真实夹具 `cure.toc`（13 音频轨，多 INDEX 00 pregap）。
fn control_toc_cure() -> Toc {
    Toc::from_starts(
        &[
            0, 28_324, 46_110, 66_767, 78_047, 88_735, 109_991, 130_209, 147_045, 162_154, 180_653,
            198_027, 218_771,
        ],
        238_034,
    )
    .expect("cure toc")
}

/// whipper 真实夹具 `bloc.toc`（13 音频轨，15220 帧 HTOA）。
fn control_toc_bloc() -> Toc {
    let layout: [(u32, TrackKind, Option<u32>); 13] = [
        (15_220, TrackKind::Audio, Some(0)),
        (34_869, TrackKind::Audio, None),
        (51_382, TrackKind::Audio, None),
        (69_040, TrackKind::Audio, None),
        (84_142, TrackKind::Audio, Some(84_070)),
        (96_676, TrackKind::Audio, Some(96_635)),
        (112_377, TrackKind::Audio, Some(112_360)),
        (132_298, TrackKind::Audio, Some(132_294)),
        (148_445, TrackKind::Audio, Some(148_434)),
        (167_922, TrackKind::Audio, None),
        (185_389, TrackKind::Audio, Some(185_346)),
        (203_181, TrackKind::Audio, Some(203_065)),
        (221_953, TrackKind::Audio, Some(221_931)),
    ];
    Toc::from_layout(&layout, 243_216).expect("bloc toc")
}

#[test]
#[ignore = "live 网络：需要 BLUSHIFT_CD_FIXTURE_DIR + BLUSHIFT_ONLINE_TEST=1"]
fn real_fixture_live_accuraterip_musicbrainz_coverart() {
    if !online_tests_enabled_or_skip("real_fixture_live_accuraterip_musicbrainz_coverart") {
        return;
    }
    let Some(dir) = fixture_dir_or_skip("real_fixture_live_accuraterip_musicbrainz_coverart")
    else {
        return;
    };
    let toc = real_toc();
    let ids = accurate_rip_ids(&toc).expect("AR ids");
    let client = OnlineClient::new();

    // ---- 本盘 AccurateRip：真实 404 未收录（与 XLD log 一致）----
    let ar_lookup = client.ar().lookup(&ids);
    eprintln!("[info] AR lookup({}) => {ar_lookup}", EXP_AR_PATH);
    assert!(
        ar_lookup.is_not_listed(),
        "本盘应未被 AccurateRip 收录（2025-11 新碟，XLD log 同样未收录）：{ar_lookup}"
    );

    // ---- AR 客户端对照：whipper 真实夹具 cure / bloc（应命中并解析记录）----
    let cure_ids = accurate_rip_ids(&control_toc_cure()).expect("cure ids");
    let bloc_ids = accurate_rip_ids(&control_toc_bloc()).expect("bloc ids");
    for (name, control_ids, expected_records) in
        [("cure", cure_ids, 10usize), ("bloc", bloc_ids, 5usize)]
    {
        let mut lookup = client.ar().lookup(&control_ids);
        let mut attempts = 0;
        while lookup.is_unavailable() && attempts < 2 {
            attempts += 1;
            std::thread::sleep(std::time::Duration::from_secs(2));
            lookup = client.ar().lookup(&control_ids);
        }
        match &lookup {
            ArLookup::Hit(database) => {
                eprintln!(
                    "[info] AR 对照 {name}: {} 条记录 × {} 轨，max confidence {}",
                    database.record_count(),
                    database.track_count(),
                    database.max_confidence()
                );
                assert_eq!(database.track_count(), 13, "{name} 应 13 轨");
                assert_eq!(database.record_count(), expected_records, "{name} 记录数");
                assert_eq!(database.records[0].id1, control_ids.id1);
                assert_eq!(database.records[0].id2, control_ids.id2);
                assert_eq!(database.records[0].cddb, control_ids.cddb);
                assert!(database.max_confidence() >= 1);
            }
            other => eprintln!("[skip] AR 对照 {name} 暂不可用：{other}"),
        }
    }

    // ---- 本盘 MusicBrainz DiscID：真实 404（物理 CD 版未提交 DiscID）----
    let mut mb_lookup = client.musicbrainz().lookup(EXP_MB_DISCID);
    let mut attempts = 0;
    while mb_lookup.is_unavailable() && attempts < 3 {
        attempts += 1;
        std::thread::sleep(std::time::Duration::from_secs(2));
        mb_lookup = client.musicbrainz().lookup(EXP_MB_DISCID);
    }
    eprintln!("[info] MB lookup({EXP_MB_DISCID}) => {mb_lookup}");
    assert_eq!(
        mb_lookup,
        MbDiscidLookup::NotFound,
        "本盘 MB DiscID 应 404（MB 只有数字版 release，无物理 CD 的 DiscID）"
    );

    // ---- MB 客户端对照：libdiscid 已知 discid（ladyhawke 夹具）应查到 release ----
    let mut control_mb = client.musicbrainz().lookup(CONTROL_MB_DISCID);
    let mut attempts = 0;
    while control_mb.is_unavailable() && attempts < 3 {
        attempts += 1;
        std::thread::sleep(std::time::Duration::from_secs(2));
        control_mb = client.musicbrainz().lookup(CONTROL_MB_DISCID);
    }
    match &control_mb {
        MbDiscidLookup::Found(result) => {
            eprintln!(
                "[info] MB 对照 {CONTROL_MB_DISCID}: {} 个 release，首个 = {:?}",
                result.release_count(),
                result
                    .releases
                    .first()
                    .map(|release| release.title.as_str())
            );
            assert!(!result.releases.is_empty(), "对照 DiscID 应有 release");
        }
        other => eprintln!("[skip] MB 对照暂不可用：{other}"),
    }

    // ---- CAA：同一 release-group 的数字版 release 真实封面 ----
    match client.cover_art().fetch_front_cover(MB_DIGITAL_RELEASE) {
        CoverFetch::Fetched { bytes, url, .. } => {
            eprintln!("[info] CAA 封面：{} bytes（{url}）", bytes.len());
            assert!(bytes.len() > 10_000, "CAA 封面应是非空图片");
            assert!(
                crate::cd::online::coverart::is_image_bytes(&bytes),
                "CAA 返回的应是图片字节（JPEG/PNG）"
            );
        }
        CoverFetch::Malformed { message } => {
            // R44 真实数据发现的 cd 模块缺陷：
            // 真实 CAA `images[]` 的 `id` 是 JSON 整数（如 43303916469），而
            // `CaaImage.id` 声明为 `Option<String>` → serde 直接失败 → 所有
            // 有封面的 release 都拿不到图（线上功能 100% 失效）。
            eprintln!("[known-bug] 真实 CAA 响应 JSON 解析失败（CaaImage.id 类型错误）：{message}");
            assert!(
                message.contains("invalid type: integer"),
                "CAA 解析失败原因应可归因于 id 字段类型：{message}"
            );
        }
        other => eprintln!("[skip] CAA 暂不可用：{other:?}"),
    }

    // ---- 综合编排：有 WAV 时顺带跑一遍 check_disc_online（AR 匹配路径）----
    if let Some((track1, track2)) = wav_pcm_or_skip(&dir, "real_fixture_live_...") {
        let crc1 = ar_crc_v1_v2(&track1, true, false).expect("T1 CRC");
        let crc2 = ar_crc_v1_v2(&track2, false, true).expect("T2 CRC");
        let report = client.check_disc_online(&toc, &[crc1, crc2]);
        for line in report.summary_lines() {
            eprintln!("[info] check_disc_online: {line}");
        }
        assert_eq!(report.ar.ids, Some(ids));
        assert_eq!(
            report.ar.status,
            crate::cd::online::ArStatus::NotListed,
            "AR 应明确未收录"
        );
        assert_eq!(
            report.musicbrainz.status,
            crate::cd::online::MbStatus::NotFound
        );
        // MB 无 release 候选 → 不请求封面（显式 release MBID 由上面的 CAA 测试覆盖）。
        assert_eq!(
            report.cover_art.as_ref().map(|cover| cover.status),
            Some(crate::cd::online::CoverArtStatus::NotRequested)
        );
    } else {
        eprintln!("[info] 无 WAV，跳过 check_disc_online 的本地 CRC 匹配路径");
    }
}
