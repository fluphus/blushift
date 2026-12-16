//! robot 事件 → 结构化模型（盘 / 标题 / 流 / 驱动器 / 进度）。
//!
//! ## attribute id 表（`apdefs.h` 的 `AP_ItemAttributeId`，非官方转述）
//!
//! 来源：ARM `MakeMKV-Codes.md`（第三方整理的字段表）。
//! 本模块把用到的 id 全部
//! 提成常量，实测后只需改常量：
//!
//! - CINFO：`1` 盘类型（值如 `Blu-ray disc`，code 6209）、`2` 盘名、
//!   `28/29` 语言短/长码、`32` disc id；
//! - TINFO：`2` 标题名、`8` 章节数、`9` 时长（`H:MM:SS`）、`10` 大小字符串、
//!   `11` 字节数、`16` 源 playlist（`00763.mpls`）、`26` 段映射、`27` 输出文件名；
//! - SINFO：`1` 流类型（常量 code 6201=Video / 6202=Audio / 6203=Subtitles）、
//!   `5` codec id、`6/7` codec 名、`13` 码率、`19` 分辨率、`20` 宽高比、
//!   `21` 帧率、`28/29` 语言、`30` 描述、`42` 备注（如 `( Lossless conversion )`）。
//!
//! ## 进度语义（PRGV）
//!
//! 官方 usage.txt：`PRGV:current,total,max`，`current` = 当前进度值，`total` = 总进度值，
//! `max` = 进度条最大常量（实测常见 65535）。ARM 解析器同样按
//! `current, total, maximum` 命名。由此：
//! - `current/max` = **当前操作**进度（MakeMKV GUI 的第一条进度条）；
//! - `total/max` = **总体**进度（GUI 的第二条进度条，多标题转换时持续单调增长）。
//!
//! 两者都提供（[`Progress::current_percent`] / [`Progress::total_percent`]，
//! [`Progress::percent`] 取总体进度给 UI 主进度条）。⚠ 该语义为文档+第三方实现推断，
//! 待真实 `mkv`/`backup` robot 输出复核（M0）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::makemkv::fake::{self, FakeReport};
use crate::makemkv::message::{MessageInfo, MsgSeverity};
use crate::makemkv::parser::{RobotEvent, StageKind};

// ---------------------------------------------------------------------------
// CINFO attribute id
// ---------------------------------------------------------------------------

/// CINFO：盘类型（值如 `Blu-ray disc` / `DVD`；常量 code 6209）。
pub const CINFO_DISC_TYPE: u32 = 1;
/// CINFO：盘名 / 卷标。
pub const CINFO_NAME: u32 = 2;
/// CINFO：盘语言短码（如 `eng`）。
pub const CINFO_LANGUAGE_CODE: u32 = 28;
/// CINFO：盘语言长名（如 `English`）。
pub const CINFO_LANGUAGE_NAME: u32 = 29;
/// CINFO：disc id（UHD/BD 的标识串）。
pub const CINFO_DISC_ID: u32 = 32;

/// `CINFO:1` 盘类型常量 code：Blu-ray（含 UHD BD）。
///
/// ⚠ 第三方转述值，待 `apdefs.h` / M0 实测复核。
pub const CINFO_DISC_TYPE_CODE_BLURAY: u32 = 6209;
/// `CINFO:1` 盘类型常量 code：DVD（第三方转述值，待复核）。
pub const CINFO_DISC_TYPE_CODE_DVD: u32 = 6206;

// ---------------------------------------------------------------------------
// DRV.flags 位掩码（AP_DskFsFlagXXX）
// ---------------------------------------------------------------------------

/// `DRV.flags` 位掩码：DVD。
///
/// ⚠ 位定义来自第三方转述，待 `apdefs.h` / M0 实测复核。
pub const DRIVE_FLAG_DVD: u32 = 1;
/// `DRV.flags` 位掩码：HD-DVD（[`MediaKind`] 无对应变体，仅文档化）。
pub const DRIVE_FLAG_HD_DVD: u32 = 2;
/// `DRV.flags` 位掩码：Blu-ray（含 UHD BD）。
pub const DRIVE_FLAG_BLURAY: u32 = 4;
/// `DRV.flags` 位掩码：AACS 加密（加密标志，不决定媒体类型）。
pub const DRIVE_FLAG_AACS: u32 = 8;
/// `DRV.flags` 位掩码：BD+ 加密（加密标志，不决定媒体类型）。
pub const DRIVE_FLAG_BD_PLUS: u32 = 16;

// ---------------------------------------------------------------------------
// TINFO attribute id
// ---------------------------------------------------------------------------

/// TINFO：标题名。
pub const TINFO_NAME: u32 = 2;
/// TINFO：章节数。
pub const TINFO_CHAPTERS: u32 = 8;
/// TINFO：时长（`H:MM:SS`）。
pub const TINFO_DURATION: u32 = 9;
/// TINFO：大小字符串（如 `32.4 GB`）。
pub const TINFO_SIZE_STRING: u32 = 10;
/// TINFO：字节数。
pub const TINFO_SIZE_BYTES: u32 = 11;
/// TINFO：源 playlist 文件名（如 `00763.mpls`）→ [`TitleInfo::source_mpls`]。
pub const TINFO_SOURCE_MPLS: u32 = 16;
/// TINFO：段映射（如 `262`）。
pub const TINFO_SEGMENT_MAP: u32 = 26;
/// TINFO：输出文件名（如 `xxx_t00.mkv`）。
pub const TINFO_OUTPUT_NAME: u32 = 27;

// ---------------------------------------------------------------------------
// SINFO attribute id / 流类型常量 code
// ---------------------------------------------------------------------------

/// SINFO：流类型（常量 code 见 [`STREAM_TYPE_VIDEO`] 等）。
pub const SINFO_STREAM_TYPE: u32 = 1;
/// SINFO：codec id（如 `V_MPEG4/ISO/AVC`、`A_DTS`、`S_HDMV/PGS`）。
pub const SINFO_CODEC_ID: u32 = 5;
/// SINFO：codec 名。
pub const SINFO_CODEC_NAME: u32 = 6;
/// SINFO：codec 长名。
pub const SINFO_CODEC_NAME_LONG: u32 = 7;
/// SINFO：码率字符串。
pub const SINFO_BITRATE: u32 = 13;
/// SINFO：分辨率（如 `1920x1080`）。
pub const SINFO_RESOLUTION: u32 = 19;
/// SINFO：宽高比（如 `16:9`）。
pub const SINFO_ASPECT_RATIO: u32 = 20;
/// SINFO：帧率（如 `23.976`）。
pub const SINFO_FRAME_RATE: u32 = 21;
/// SINFO：流语言短码（如 `eng`）。
pub const SINFO_LANGUAGE_CODE: u32 = 28;
/// SINFO：流语言长名（如 `English`）。
pub const SINFO_LANGUAGE_NAME: u32 = 29;
/// SINFO：流描述。
pub const SINFO_DESCRIPTION: u32 = 30;
/// SINFO：备注（如 `( Lossless conversion )`）。
pub const SINFO_NOTE: u32 = 42;

/// SINFO 流类型常量 code：视频（语言无关，值字段可能被本地化）。
pub const STREAM_TYPE_VIDEO: u32 = 6201;
/// SINFO 流类型常量 code：音频。
pub const STREAM_TYPE_AUDIO: u32 = 6202;
/// SINFO 流类型常量 code：字幕。
pub const STREAM_TYPE_SUBTITLE: u32 = 6203;

// ---------------------------------------------------------------------------
// 盘片类型
// ---------------------------------------------------------------------------

/// 盘片媒体类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    /// CD（MakeMKV 不负责 CD 音轨抓取；仅用于缓存参数等兜底）。
    Cd,
    /// DVD。
    Dvd,
    /// Blu-ray（含 UHD BD；robot 层面无独立 UHD 标记，需结合 SINFO HEVC/2160p）。
    BluRay,
    /// 未知/无法判定。
    #[default]
    Unknown,
}

impl MediaKind {
    /// 从 `CINFO:1` 的文本值判断（英文值：`Blu-ray disc` / `DVD` / `CD`）。
    ///
    /// 中文等本地化 UI 下文本会变成 `蓝光光盘` 等，本函数不可靠；应优先使用
    /// 语言无关的 [`MediaKind::from_disc_type_code`]。
    pub fn from_disc_type(value: &str) -> Self {
        let v = value.trim().to_ascii_lowercase();
        if v.contains("blu-ray") || v.contains("bluray") || v.contains("bd-rom") {
            MediaKind::BluRay
        } else if v.contains("dvd") {
            MediaKind::Dvd
        } else if v == "cd" || v.contains("audio cd") {
            MediaKind::Cd
        } else {
            MediaKind::Unknown
        }
    }

    /// 从 `CINFO:1` 的常量消息码（语言无关）判断媒体类型。
    ///
    /// 已知值（第三方转述，待 `apdefs.h` / M0 复核）：`6209`=Blu-ray（含 UHD）、
    /// `6206`=DVD。其它 code（CD/HD-DVD 等）未确认，返回 `None` 交由文本或
    /// 驱动器 flags 兜底。
    pub fn from_disc_type_code(code: u32) -> Option<Self> {
        match code {
            CINFO_DISC_TYPE_CODE_BLURAY => Some(MediaKind::BluRay),
            CINFO_DISC_TYPE_CODE_DVD => Some(MediaKind::Dvd),
            _ => None,
        }
    }

    /// 从 `DRV.flags`（`AP_DskFsFlagXXX` 位掩码）推断媒体类型。
    ///
    /// 位含义（第三方转述，待 `apdefs.h` / M0 复核）：`1`=DVD、`2`=HD-DVD、
    /// `4`=Blu-ray、`8`=AACS、`16`=BD+。`8`/`16` 只是加密标志，不决定媒体类型，
    /// 因此无加密 BD（`4`）、`4|16=20` 与加密 BD（`12`/`28`）都判为 BD。
    ///
    /// ⚠ 实测**空托盘时 flags 也是 `0`**，不能把 `0` 当成 CD：`0`、仅加密位
    /// （`8`）与 HD-DVD（`2`，[`MediaKind`] 无对应变体）一律返回
    /// [`MediaKind::Unknown`]；调用方还须先用 [`DriveEntry::has_disc`] 确认有盘。
    pub fn from_drive_flags(flags: u32) -> Self {
        if flags & DRIVE_FLAG_BLURAY != 0 {
            MediaKind::BluRay
        } else if flags & DRIVE_FLAG_DVD != 0 {
            MediaKind::Dvd
        } else {
            MediaKind::Unknown
        }
    }

    /// 英文短标签。
    pub fn label(self) -> &'static str {
        match self {
            MediaKind::Cd => "cd",
            MediaKind::Dvd => "dvd",
            MediaKind::BluRay => "bluray",
            MediaKind::Unknown => "unknown",
        }
    }
}

// ---------------------------------------------------------------------------
// 通用小结构
// ---------------------------------------------------------------------------

/// 一条原始 attribute（保留 code，便于上层按常量码判断）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfoValue {
    /// 「值若为常量字符串时的消息码」（TINFO/SINFO 的 `code` 字段；普通值为 0）。
    pub code: u32,
    /// 原始值字符串（已去引号/转义，可能被本地化）。
    pub value: String,
}

/// SINFO 的一条属性。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamAttr {
    /// 常量消息码（如流类型 6201/6202/6203）。
    pub code: u32,
    /// 值字符串。
    pub value: String,
}

/// 流类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    /// 视频流。
    Video,
    /// 音频流。
    Audio,
    /// 字幕流。
    Subtitle,
    /// 未知/其它。
    #[default]
    Other,
}

impl StreamKind {
    /// 英文短标签。
    pub fn label(self) -> &'static str {
        match self {
            StreamKind::Video => "video",
            StreamKind::Audio => "audio",
            StreamKind::Subtitle => "subtitle",
            StreamKind::Other => "other",
        }
    }
}

/// 单条流的摘要（从 SINFO 汇总，供 UI 显示音轨/字幕轨）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamSummary {
    /// 流在标题内的编号（与 `mkv` 的流选择顺序一致）。
    pub stream_id: u32,
    /// 流类型。
    pub kind: StreamKind,
    /// 流类型原始文本（如 `Video` / `Audio` / `Subtitles`，可能本地化）。
    pub type_label: String,
    /// codec id（SINFO:5，如 `A_DTS`）。
    pub codec_id: Option<String>,
    /// codec 名（SINFO:6/7）。
    pub codec_name: Option<String>,
    /// 语言短码（SINFO:28，如 `eng`）。
    pub language_code: Option<String>,
    /// 语言长名（SINFO:29，如 `English`）。
    pub language_name: Option<String>,
    /// 流描述（SINFO:30）。
    pub description: Option<String>,
    /// 分辨率（SINFO:19）。
    pub resolution: Option<String>,
    /// 宽高比（SINFO:20）。
    pub aspect_ratio: Option<String>,
    /// 帧率（SINFO:21）。
    pub frame_rate: Option<String>,
    /// 码率（SINFO:13）。
    pub bitrate: Option<String>,
    /// 备注（SINFO:42，如 `( Lossless conversion )`）。
    pub note: Option<String>,
}

impl StreamSummary {
    /// 由 SINFO 属性判定流类型（优先语言无关的常量 code `6201/6202/6203`，
    /// 回退英文文本；值可能被本地化）。
    fn kind_from_attrs(attrs: &BTreeMap<u32, StreamAttr>) -> StreamKind {
        let stream_type = attrs.get(&SINFO_STREAM_TYPE);
        stream_type.map_or(StreamKind::Other, |attr| match attr.code {
            STREAM_TYPE_VIDEO => StreamKind::Video,
            STREAM_TYPE_AUDIO => StreamKind::Audio,
            STREAM_TYPE_SUBTITLE => StreamKind::Subtitle,
            _ => match attr.value.trim().to_ascii_lowercase().as_str() {
                "video" => StreamKind::Video,
                "audio" => StreamKind::Audio,
                "subtitles" | "subtitle" => StreamKind::Subtitle,
                _ => StreamKind::Other,
            },
        })
    }

    fn from_attrs(stream_id: u32, attrs: &BTreeMap<u32, StreamAttr>) -> Self {
        let get = |id: u32| -> Option<String> {
            attrs
                .get(&id)
                .map(|a| a.value.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let stream_type = attrs.get(&SINFO_STREAM_TYPE);
        StreamSummary {
            stream_id,
            kind: Self::kind_from_attrs(attrs),
            type_label: stream_type.map(|a| a.value.clone()).unwrap_or_default(),
            codec_id: get(SINFO_CODEC_ID),
            codec_name: get(SINFO_CODEC_NAME).or_else(|| get(SINFO_CODEC_NAME_LONG)),
            language_code: get(SINFO_LANGUAGE_CODE),
            language_name: get(SINFO_LANGUAGE_NAME),
            description: get(SINFO_DESCRIPTION),
            resolution: get(SINFO_RESOLUTION),
            aspect_ratio: get(SINFO_ASPECT_RATIO),
            frame_rate: get(SINFO_FRAME_RATE),
            bitrate: get(SINFO_BITRATE),
            note: get(SINFO_NOTE),
        }
    }

    /// 是否为视频流。
    pub fn is_video(&self) -> bool {
        self.kind == StreamKind::Video
    }

    /// 是否为音频流。
    pub fn is_audio(&self) -> bool {
        self.kind == StreamKind::Audio
    }

    /// 是否为字幕流。
    pub fn is_subtitle(&self) -> bool {
        self.kind == StreamKind::Subtitle
    }
}

/// 进度快照（`PRGV`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Progress {
    /// 当前进度值。
    pub current: u64,
    /// 总进度值（注意：不是「总上限」，上限是 `max`）。
    pub total: u64,
    /// 进度条最大常量（常见 65535）。
    pub max: u64,
}

impl Progress {
    /// 当前操作进度百分比（`current / max`，0..=100）。
    pub fn current_percent(&self) -> f64 {
        percent_of(self.current, self.max)
    }

    /// 总体进度百分比（`total / max`，0..=100；UI 主进度条用）。
    pub fn total_percent(&self) -> f64 {
        percent_of(self.total, self.max)
    }

    /// 总体进度百分比（别名，语义见模块文档）。
    pub fn percent(&self) -> f64 {
        self.total_percent()
    }

    /// 是否可计算百分比（`max > 0`；为 0 时是「不确定进度」）。
    pub fn is_determinate(&self) -> bool {
        self.max > 0
    }

    /// 是否已到 100%（以总体进度判断）。
    pub fn is_complete(&self) -> bool {
        self.is_determinate() && self.total >= self.max
    }
}

/// 进度百分比：`value / max * 100`，夹紧到 0..=100；`max == 0` 时返回 0。
pub fn percent_of(value: u64, max: u64) -> f64 {
    if max == 0 {
        return 0.0;
    }
    let ratio = (value.min(max) as f64) / (max as f64);
    ratio * 100.0
}

/// 进度标题（`PRGC` / `PRGT`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageInfo {
    /// 当前/总进度标题。
    pub kind: StageKind,
    /// 唯一消息码。
    pub code: u32,
    /// 操作子 id。
    pub id: u32,
    /// 标题文本（可能本地化）。
    pub text: String,
}

// ---------------------------------------------------------------------------
// 标题
// ---------------------------------------------------------------------------

/// 一个标题（`TINFO` + 所属 `SINFO`）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TitleInfo {
    /// title id（`TINFO:<title>,...` 的第一字段；`mkv` 命令用它选标题）。
    pub id: u32,
    /// 标题名（TINFO:2）。
    pub name: Option<String>,
    /// 章节数（TINFO:8）。
    pub chapters: Option<u32>,
    /// 时长原始字符串（TINFO:9，`H:MM:SS`）。
    pub duration_raw: Option<String>,
    /// 时长（秒，由 [`parse_hms`] 解析）。
    pub duration_seconds: Option<u32>,
    /// 大小字符串（TINFO:10，如 `32.4 GB`）。
    pub size_string: Option<String>,
    /// 字节数（TINFO:11）。
    pub size_bytes: Option<u64>,
    /// 源 playlist 原始字符串（TINFO:16，如 `00800.mpls`）。
    pub source_mpls_raw: Option<String>,
    /// 源 playlist 编号（TINFO:16 解析为 u32，`00800.mpls` → `800`）。
    pub source_mpls: Option<u32>,
    /// 段映射原始字符串（TINFO:26）。
    pub segment_map: Option<String>,
    /// 输出文件名（TINFO:27）。
    pub output_name: Option<String>,
    /// 是否疑似假轨道（由 MakeMKV 的假标题 MSG 判定，见 [`crate::makemkv::fake`]）。
    pub suspected_fake: bool,
    /// 假轨道判定原始记录（可能多条）。
    pub fake_reports: Vec<FakeReport>,
    /// 全部 TINFO 原始属性（按 attribute id；向前兼容未列出的 id）。
    pub attributes: BTreeMap<u32, InfoValue>,
    /// 全部 SINFO 属性：stream_id → attribute id → 属性。
    pub streams: BTreeMap<u32, BTreeMap<u32, StreamAttr>>,
}

impl TitleInfo {
    /// 创建只有 id 的标题（`TINFO` 尚未到达时占位）。
    pub fn new(id: u32) -> Self {
        Self {
            id,
            ..Default::default()
        }
    }

    /// 应用一条 `TINFO` 属性。
    pub fn apply_tinfo(&mut self, id: u32, code: u32, value: String) {
        self.attributes.insert(
            id,
            InfoValue {
                code,
                value: value.clone(),
            },
        );
        match id {
            TINFO_NAME => self.name = non_empty(&value),
            TINFO_CHAPTERS => self.chapters = value.trim().parse::<u32>().ok(),
            TINFO_DURATION => {
                self.duration_seconds = parse_hms(&value);
                self.duration_raw = non_empty(&value);
            }
            TINFO_SIZE_STRING => self.size_string = non_empty(&value),
            TINFO_SIZE_BYTES => self.size_bytes = value.trim().parse::<u64>().ok(),
            TINFO_SOURCE_MPLS => {
                self.source_mpls = parse_mpls_id(&value);
                self.source_mpls_raw = non_empty(&value);
            }
            TINFO_SEGMENT_MAP => self.segment_map = non_empty(&value),
            TINFO_OUTPUT_NAME => self.output_name = non_empty(&value),
            _ => {}
        }
    }

    /// 应用一条 `SINFO` 属性。
    pub fn apply_sinfo(&mut self, stream_id: u32, id: u32, code: u32, value: String) {
        self.streams
            .entry(stream_id)
            .or_default()
            .insert(id, StreamAttr { code, value });
    }

    /// 全部流摘要（按 stream_id 升序）。
    pub fn stream_summaries(&self) -> Vec<StreamSummary> {
        self.streams
            .iter()
            .map(|(stream_id, attrs)| StreamSummary::from_attrs(*stream_id, attrs))
            .collect()
    }

    /// 视频流摘要。
    pub fn video_streams(&self) -> Vec<StreamSummary> {
        self.stream_summaries()
            .into_iter()
            .filter(StreamSummary::is_video)
            .collect()
    }

    /// 音频流摘要。
    pub fn audio_streams(&self) -> Vec<StreamSummary> {
        self.stream_summaries()
            .into_iter()
            .filter(StreamSummary::is_audio)
            .collect()
    }

    /// 字幕流摘要。
    pub fn subtitle_streams(&self) -> Vec<StreamSummary> {
        self.stream_summaries()
            .into_iter()
            .filter(StreamSummary::is_subtitle)
            .collect()
    }

    /// 音频流数量（零分配：直接遍历 SINFO 属性判定，不构造 [`StreamSummary`]）。
    pub fn audio_stream_count(&self) -> usize {
        self.streams
            .values()
            .filter(|attrs| StreamSummary::kind_from_attrs(attrs) == StreamKind::Audio)
            .count()
    }

    /// 字幕流数量（零分配：直接遍历 SINFO 属性判定，不构造 [`StreamSummary`]）。
    pub fn subtitle_stream_count(&self) -> usize {
        self.streams
            .values()
            .filter(|attrs| StreamSummary::kind_from_attrs(attrs) == StreamKind::Subtitle)
            .count()
    }

    /// 取任意一条 TINFO 原始值。
    pub fn tinfo(&self, id: u32) -> Option<&str> {
        self.attributes.get(&id).map(|v| v.value.as_str())
    }

    /// 取任意一条 SINFO 原始值。
    pub fn sinfo(&self, stream_id: u32, id: u32) -> Option<&str> {
        self.streams
            .get(&stream_id)
            .and_then(|attrs| attrs.get(&id))
            .map(|v| v.value.as_str())
    }
}

// ---------------------------------------------------------------------------
// 驱动器
// ---------------------------------------------------------------------------

/// 一个光驱（`DRV` 行）。
///
/// `visible` 语义（官方 usage + ARM `DriveVisible`）：`0`=空、`1`=托盘开、
/// `2`=有盘、`3`=加载中、`256`=不存在。实机（BDR-211M 空托盘）为
/// `DRV:0,0,999,0,"BD-RE PIONEER ...","","F:"`。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DriveEntry {
    /// MakeMKV disc index（`disc:<index>` 的 index）。
    pub index: u32,
    /// 可见/盘位状态（见结构体文档）。
    pub visible: u32,
    /// 可访问标志（实机常见 999；0 的含义未确认）。
    pub enabled: u32,
    /// 媒体类型/加密位掩码（`AP_DskFsFlagXXX`：`1`=DVD、`2`=HD-DVD、`4`=BD、
    /// `8`=AACS、`16`=BD+；空托盘实测也为 0，勿单独当 CD，见
    /// [`MediaKind::from_drive_flags`]）。
    pub flags: u32,
    /// 驱动器名：`<媒体类型前缀> <厂商> <型号> <固件> <序列号>`，如
    /// `BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001`。
    pub drive_name: String,
    /// 碟名/卷标（空盘为空串）。
    pub disc_name: String,
    /// 第 7 字段：设备路径。Windows 实测为盘符 `F:`；Linux 为 `/dev/sr0`。
    pub device_path: Option<String>,
}

impl DriveEntry {
    /// 是否已加载媒体（`visible` = 2 有盘 / 3 加载中）。
    pub fn has_disc(&self) -> bool {
        matches!(self.visible, 2 | 3)
    }

    /// 盘位是否存在（`visible` 不是 `256`「盘位不存在」）。
    ///
    /// `visible == 0` 是**空托盘**（光驱存在、只是没有盘），不能当作不存在；
    /// 托盘打开（`1`）同样存在。判断托盘开/有盘请分别用
    /// [`DriveEntry::is_tray_open`] / [`DriveEntry::has_disc`]。
    pub fn is_present(&self) -> bool {
        self.visible != 256
    }

    /// 盘位是否可访问（`enabled != 0`；实机常见 999）。
    pub fn is_enabled(&self) -> bool {
        self.enabled != 0
    }

    /// 是否托盘打开（`visible` = 1）。
    pub fn is_tray_open(&self) -> bool {
        self.visible == 1
    }

    /// 盘位状态英文标签（用于 UI/日志）。
    pub fn visible_label(&self) -> &'static str {
        match self.visible {
            0 => "empty",
            1 => "tray_open",
            2 => "loaded",
            3 => "loading",
            256 => "not_attached",
            _ => "unknown",
        }
    }

    /// 按 flags 推断的媒体类型。
    ///
    /// 仅在 `visible == 2`（有盘）时推断：空托盘（`0`，flags 实测为 0）、托盘开
    /// （`1`）、加载中（`3`，flags 尚不可靠）一律返回 [`MediaKind::Unknown`]。
    pub fn media_kind(&self) -> MediaKind {
        if self.visible != 2 {
            return MediaKind::Unknown;
        }
        MediaKind::from_drive_flags(self.flags)
    }

    /// 盘符：优先取第 7 字段（`F:` / `/dev/sr0`），否则在驱动器名里找 `X:`。
    pub fn drive_letter(&self) -> Option<char> {
        if let Some(path) = &self.device_path {
            if let Some(letter) = normalize_drive_letter(path) {
                return Some(letter);
            }
            if let Some(letter) = letter_token_in_text(path) {
                return Some(letter);
            }
        }
        letter_token_in_text(&self.drive_name)
    }

    /// 是否匹配指定盘符（大小写不敏感）。
    pub fn matches_letter(&self, letter: char) -> bool {
        self.drive_letter()
            .is_some_and(|l| l.eq_ignore_ascii_case(&letter))
    }

    /// 是否匹配驱动器名查询（大小写/多余空白不敏感的子串匹配）。
    pub fn matches_name(&self, query: &str) -> bool {
        let query = normalize_drive_name(query);
        if query.is_empty() {
            return false;
        }
        normalize_drive_name(&self.drive_name).contains(&query)
    }
}

/// 规范化盘符/槽位输入。
///
/// - Windows：返回大写盘符；接受 `F:`、`F`、`f:\`、`F:/`、`\\.\F:`、`dev:F:`、
///   `dev:\\.\F:`（Windows 设备名）；`/dev/sr0` 等无盘符路径返回 `None`；
/// - Linux：`/dev/srN`、`srN`、`SRN`、`dev:/dev/srN` 返回槽位 `'0'..='9'` /
///   `'a'..='z'`；Windows 风格盘符 `F:` / `f:` / `F` / `\\.\F:` 返回**大写**
///   `'F'`（绝不折叠成 `'f'` = `sr15`）。裸小写字母优先按 Linux 槽位解释
///   （`"f"` = sr15）；要明确的 Windows 盘符请带冒号或使用大写。
///
/// 前缀剥离顺序固定为**先不区分大小写剥一次 `dev:`，再剥一次 `\\.\`**；
/// `F///`、`F:\\`、`dev:dev:F:` 等非法形式返回 `None`（`dev:` 只剥一次）。
pub fn normalize_drive_letter(input: &str) -> Option<char> {
    let mut s = input.trim();
    if let Some(rest) = strip_dev_prefix(s) {
        s = rest;
    }
    if let Some(rest) = s.strip_prefix(r"\\.\") {
        s = rest;
    }
    let s = s.trim();
    #[cfg(target_os = "linux")]
    {
        if let Some(slot) = linux_drive_slot_from_text(s) {
            return Some(slot);
        }
        // Windows 风格盘符（`F:` / `F` / `f:`）：保持大写，绝不折叠成 Linux 槽位。
        return parse_drive_letter_token(s, false);
    }
    #[cfg(not(target_os = "linux"))]
    {
        parse_drive_letter_token(s, false)
    }
}

/// Linux 设备路径/裸槽位 → 槽位字符（`/dev/sr0` / `sr0` / `SR0` / `0` / `a`）。
#[cfg(target_os = "linux")]
fn linux_drive_slot_from_text(input: &str) -> Option<char> {
    let mut characters = input.chars();
    let first = characters.next()?;
    if characters.next().is_none() {
        return crate::linux_hw::normalize_slot_char(first);
    }
    let index = blushift_core::linux_sys::sr_index_from_name(input)
        .or_else(|| blushift_core::linux_sys::sr_index_from_name(&input.to_ascii_lowercase()))?;
    blushift_core::linux_sys::slot_char_for_sr(index)
}

/// 不区分大小写剥一次 `dev:` 前缀。
///
/// 用 ASCII 字节比较而不是 `s[..4]`：输入可能以多字节 UTF-8 字符开头，
/// 按字节下标切片会切在字符中间 panic（`panic = "abort"` 下直接崩进程）。
pub(crate) fn strip_dev_prefix(input: &str) -> Option<&str> {
    const PREFIX: &[u8] = b"dev:";
    let bytes = input.as_bytes();
    if bytes.len() >= PREFIX.len() && bytes[..PREFIX.len()].eq_ignore_ascii_case(PREFIX) {
        // 匹配到的 4 字节都是 ASCII，`PREFIX.len()` 必为字符边界。
        Some(&input[PREFIX.len()..])
    } else {
        None
    }
}

/// 解析 `X:` / `X` / `X:\` / `X:/` 形式的盘符 token，返回大写盘符。
///
/// `require_colon` 为真时要求盘符后必须带 `:`（用于 `dev:` source 参数校验）；
/// 尾部只接受零或一个路径分隔符，拒绝 `F///` / `F:\\` 之类的重复分隔符。
pub(crate) fn parse_drive_letter_token(input: &str, require_colon: bool) -> Option<char> {
    let mut chars = input.chars();
    let letter = chars.next()?;
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    let rest: String = chars.collect();
    let rest = rest.trim();
    let rest = match rest.strip_prefix(':') {
        Some(rest) => rest.trim(),
        None if require_colon => return None,
        None => rest,
    };
    match rest.chars().next() {
        None => Some(letter.to_ascii_uppercase()),
        Some(separator) if separator == '\\' || separator == '/' => {
            if rest[separator.len_utf8()..].is_empty() {
                Some(letter.to_ascii_uppercase())
            } else {
                None
            }
        }
        Some(_) => None,
    }
}

/// 在任意文本中查找盘符 token（`X:`，如驱动器名或设备路径里），返回大写盘符。
///
/// 要求 `X` 前不是字母数字、`:` 后不是字母数字（避免把 `12:34` 之类误当盘符）。
pub fn letter_token_in_text(text: &str) -> Option<char> {
    let bytes = text.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    for i in 0..bytes.len() - 1 {
        if bytes[i].is_ascii_alphabetic() && bytes[i + 1] == b':' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let next_ok = i + 2 >= bytes.len() || !bytes[i + 2].is_ascii_alphanumeric();
            if prev_ok && next_ok {
                return Some((bytes[i] as char).to_ascii_uppercase());
            }
        }
    }
    None
}

/// 规范化驱动器名：压缩空白、转大写（用于大小写/空白不敏感匹配）。
pub fn normalize_drive_name(input: &str) -> String {
    input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

// ---------------------------------------------------------------------------
// 盘级模型
// ---------------------------------------------------------------------------

/// 一张盘的 robot `info` 汇总结果。
///
/// 由 [`DiscInfo::apply_event`] 增量喂入事件构建；`info` 命令的典型顺序是
/// `MSG/DRV/TCOUNT/CINFO/TINFO/SINFO/MSG`，但本模型不依赖顺序（`SINFO` 先到会
/// 自动创建占位 title）。唯一需要「收尾」的是假轨归属：`apply_events` 自动调用
/// [`DiscInfo::finalize`]；逐条 `apply_event` 的调用方须在扫描结束后自行调用。
/// `titles` / `drives` 始终分别按 id / index 升序维护。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscInfo {
    /// 盘类型文本（CINFO:1，如 `Blu-ray disc`）。
    pub disc_type: Option<String>,
    /// 盘类型的常量消息码（CINFO:1 的 code，如 6209）。
    pub disc_type_code: Option<u32>,
    /// 盘名/卷标（CINFO:2）。
    pub name: Option<String>,
    /// 盘语言短码（CINFO:28）。
    pub language_code: Option<String>,
    /// 盘语言长名（CINFO:29）。
    pub language_name: Option<String>,
    /// disc id（CINFO:32）。
    pub disc_id: Option<String>,
    /// 标题数（TCOUNT/TCOUT）。
    pub titles_count: Option<u32>,
    /// 标题列表（按 id 升序）。
    pub titles: Vec<TitleInfo>,
    /// 驱动器列表（按 index 升序）。
    pub drives: Vec<DriveEntry>,
    /// 全部 CINFO 原始属性（向前兼容）。
    pub cinfo: BTreeMap<u32, InfoValue>,
    /// 全部 MSG 记录（含分类；便于 M1 诊断）。
    pub messages: Vec<MessageInfo>,
    /// 假轨道判定记录（盘级；title 可归属的会同时挂到对应 [`TitleInfo`]）。
    pub fake_reports: Vec<FakeReport>,
    /// 最近一次进度（PRGV）。
    pub last_progress: Option<Progress>,
    /// 最近一次「当前进度」标题（PRGC）。
    pub current_stage: Option<StageInfo>,
    /// 最近一次「总进度」标题（PRGT）。
    pub total_stage: Option<StageInfo>,
}

impl DiscInfo {
    /// 空模型。
    pub fn new() -> Self {
        Self::default()
    }

    /// 从事件序列一次性构建。
    pub fn from_events<'a>(events: impl IntoIterator<Item = &'a RobotEvent>) -> Self {
        let mut disc = Self::new();
        disc.apply_events(events);
        disc
    }

    /// 批量应用事件（末尾自动调用 [`DiscInfo::finalize`] 收尾假轨归属）。
    pub fn apply_events<'a>(&mut self, events: impl IntoIterator<Item = &'a RobotEvent>) {
        for event in events {
            self.apply_event(event);
        }
        self.finalize();
    }

    /// 应用一条 robot 事件（未知/无关事件不会失败）。
    pub fn apply_event(&mut self, event: &RobotEvent) {
        match event {
            RobotEvent::Msg {
                code,
                flags,
                text,
                params,
                ..
            } => {
                self.messages.push(MessageInfo::new(
                    *code,
                    *flags,
                    text.clone(),
                    params.clone(),
                ));
                if let Some(report) = fake::classify_msg(*code, text, params) {
                    // MakeMKV 可能丢弃某条标题。等 TINFO 收齐后再按明确编号归属。
                    self.fake_reports.push(report);
                }
            }
            RobotEvent::Progress {
                current,
                total,
                max,
            } => {
                self.last_progress = Some(Progress {
                    current: *current,
                    total: *total,
                    max: *max,
                });
            }
            RobotEvent::ProgressStage {
                kind,
                code,
                id,
                text,
            } => {
                let stage = StageInfo {
                    kind: *kind,
                    code: *code,
                    id: *id,
                    text: text.clone(),
                };
                match kind {
                    StageKind::Current => self.current_stage = Some(stage),
                    StageKind::Total => self.total_stage = Some(stage),
                }
            }
            RobotEvent::Drive(drive) => self.upsert_drive(drive.clone()),
            RobotEvent::TitleCount(count) => self.titles_count = Some(*count),
            RobotEvent::CInfo { id, code, value } => self.apply_cinfo(*id, *code, value),
            RobotEvent::TInfo {
                title_id,
                id,
                code,
                value,
            } => self
                .ensure_title(*title_id)
                .apply_tinfo(*id, *code, value.clone()),
            RobotEvent::SInfo {
                title_id,
                stream_id,
                id,
                code,
                value,
            } => self
                .ensure_title(*title_id)
                .apply_sinfo(*stream_id, *id, *code, value.clone()),
        }
    }

    fn apply_cinfo(&mut self, id: u32, code: u32, value: &str) {
        self.cinfo.insert(
            id,
            InfoValue {
                code,
                value: value.to_string(),
            },
        );
        match id {
            CINFO_DISC_TYPE => {
                self.disc_type = non_empty(value);
                self.disc_type_code = Some(code);
            }
            CINFO_NAME => self.name = non_empty(value),
            CINFO_LANGUAGE_CODE => self.language_code = non_empty(value),
            CINFO_LANGUAGE_NAME => self.language_name = non_empty(value),
            CINFO_DISC_ID => self.disc_id = non_empty(value),
            _ => {}
        }
    }

    fn upsert_drive(&mut self, drive: DriveEntry) {
        // `drives` 始终按 index 升序维护：二分查找 + 原位覆盖/插入（O(log n) + 搬移）。
        match self.drives.binary_search_by_key(&drive.index, |d| d.index) {
            Ok(position) => self.drives[position] = drive,
            Err(position) => self.drives.insert(position, drive),
        }
    }

    /// 取得（必要时创建）指定 id 的标题。
    ///
    /// 生产路径不应因「可能早到、可能不存在的 MSG」创建占位标题（见
    /// [`DiscInfo::finalize`]）；本方法仅供确实需要占位标题的调用方使用。
    ///
    /// `titles` 始终按 id 升序维护：二分查找 + `insert`，无 `expect`/全表排序。
    pub fn ensure_title(&mut self, title_id: u32) -> &mut TitleInfo {
        let position = match self.titles.binary_search_by_key(&title_id, |t| t.id) {
            Ok(position) => position,
            Err(position) => {
                self.titles.insert(position, TitleInfo::new(title_id));
                position
            }
        };
        &mut self.titles[position]
    }

    /// 按 id 取标题。
    pub fn title(&self, title_id: u32) -> Option<&TitleInfo> {
        self.titles.iter().find(|t| t.id == title_id)
    }

    /// 按 id 取可变标题。
    pub fn title_mut(&mut self, title_id: u32) -> Option<&mut TitleInfo> {
        self.titles.iter_mut().find(|t| t.id == title_id)
    }

    /// 标题 id 列表（升序）。
    pub fn title_ids(&self) -> Vec<u32> {
        self.titles.iter().map(|t| t.id).collect()
    }

    /// 疑似假标题的 id 列表。
    pub fn titles_suspected_fake(&self) -> Vec<u32> {
        self.titles
            .iter()
            .filter(|t| t.suspected_fake)
            .map(|t| t.id)
            .collect()
    }

    /// 手动给某个标题挂假轨道判定（供 UI/上层补充或人工标记）。
    pub fn mark_title_suspected_fake(&mut self, title_id: u32, report: FakeReport) {
        let title = self.ensure_title(title_id);
        title.suspected_fake = true;
        title.fake_reports.push(report);
    }

    /// 扫描收尾：把盘级假轨记录归属到标题（幂等，可重复调用）。
    ///
    /// 只按明确且存在的编号关联。即使只输出了一个标题，未编号的消息也
    /// 可能指向被跳过的另一个标题。这类消息保留在盘级诊断中。
    pub fn finalize(&mut self) {
        for report in &self.fake_reports {
            let Some(id) = report.title_id else { continue };
            if let Some(title) = self.titles.iter_mut().find(|t| t.id == id) {
                if !title.fake_reports.contains(report) {
                    title.suspected_fake = true;
                    title.fake_reports.push(report.clone());
                }
            }
        }
    }

    /// 判定媒体类型。
    ///
    /// 顺序：
    /// 1. 语言无关的 `CINFO:1` 常量 code（`6209`=BD / `6206`=DVD；中文 UI 下也可用）；
    /// 2. `CINFO:1` 英文文本（兼容 code 缺失/未知的英文输出）；
    /// 3. 用 `disc_id` / 盘名匹配驱动器 `disc_name`，取该驱动器的 flags（多光驱时
    ///    不能固定取第一台，且无卷标盘也能命中）；
    /// 4. 仅在**唯一**有盘驱动器时兜底；有多个有盘驱动器且无法匹配时返回
    ///    [`MediaKind::Unknown`]（不瞎猜）。
    pub fn media_kind(&self) -> MediaKind {
        if let Some(kind) = self.disc_type_code.and_then(MediaKind::from_disc_type_code) {
            return kind;
        }
        if let Some(kind) = self
            .disc_type
            .as_deref()
            .map(MediaKind::from_disc_type)
            .filter(|kind| *kind != MediaKind::Unknown)
        {
            return kind;
        }
        for label in [self.disc_id.as_deref(), self.name.as_deref()]
            .into_iter()
            .flatten()
        {
            let key = normalize_disc_label(label);
            if key.is_empty() {
                continue;
            }
            if let Some(drive) = self
                .drives
                .iter()
                .find(|d| d.has_disc() && normalize_disc_label(&d.disc_name) == key)
            {
                let kind = drive.media_kind();
                if kind != MediaKind::Unknown {
                    return kind;
                }
            }
        }
        let mut with_disc = self.drives.iter().filter(|d| d.has_disc());
        match (with_disc.next(), with_disc.next()) {
            (Some(drive), None) => drive.media_kind(),
            _ => MediaKind::Unknown,
        }
    }

    /// 按盘符找 MakeMKV disc index。
    pub fn drive_index_for_letter(&self, letter: char) -> Option<u32> {
        self.drives
            .iter()
            .find(|d| d.matches_letter(letter))
            .map(|d| d.index)
    }

    /// 按盘符字符串（`F:` / `f:\` / `\\.\F:` 等）找 disc index。
    pub fn drive_index_for_letter_str(&self, input: &str) -> Option<u32> {
        normalize_drive_letter(input).and_then(|letter| self.drive_index_for_letter(letter))
    }

    /// 综合查询驱动器：先按盘符（`F:`/`f`/`\\.\F:`/`dev:F:`），再按驱动器名
    /// 子串（大小写/空白不敏感）。返回 `disc index`。
    pub fn find_drive_index(&self, query: &str) -> Option<u32> {
        let query = query.trim();
        if query.is_empty() {
            return None;
        }
        if let Some(letter) = normalize_drive_letter(query) {
            if let Some(index) = self.drive_index_for_letter(letter) {
                return Some(index);
            }
        }
        self.drives
            .iter()
            .find(|d| d.matches_name(query))
            .map(|d| d.index)
    }

    /// 按 index 取驱动器。
    pub fn drive(&self, index: u32) -> Option<&DriveEntry> {
        self.drives.iter().find(|d| d.index == index)
    }

    /// 有媒体的驱动器列表。
    pub fn drives_with_disc(&self) -> Vec<&DriveEntry> {
        self.drives.iter().filter(|d| d.has_disc()).collect()
    }

    /// 最近一次进度快照。
    pub fn progress(&self) -> Option<&Progress> {
        self.last_progress.as_ref()
    }

    /// 总体进度百分比（无进度事件时 `None`）。
    pub fn overall_percent(&self) -> Option<f64> {
        self.last_progress.map(|p| p.percent())
    }

    /// 全部失败消息（Error/Fatal）。
    pub fn errors(&self) -> impl Iterator<Item = &MessageInfo> {
        self.messages.iter().filter(|m| m.severity.is_failure())
    }

    /// 全部警告消息。
    pub fn warnings(&self) -> impl Iterator<Item = &MessageInfo> {
        self.messages
            .iter()
            .filter(|m| m.severity == MsgSeverity::Warning)
    }

    /// 第一条致命错误（`MSG:5010` 打开光盘失败 / 5021 版本过旧等）。
    pub fn fatal_error(&self) -> Option<&MessageInfo> {
        self.messages
            .iter()
            .find(|m| m.severity == MsgSeverity::Fatal)
    }

    /// 是否出现「打开光盘失败」（`MSG:5010`，空托盘/读盘失败时出现）。
    pub fn disc_open_failed(&self) -> bool {
        self.messages.iter().any(MessageInfo::is_disc_open_failure)
    }

    /// 是否有标题（声明数 > 0 或已有 title 记录）。
    pub fn has_titles(&self) -> bool {
        !self.titles.is_empty() || self.titles_count.unwrap_or(0) > 0
    }
}

// ---------------------------------------------------------------------------
// 解析辅助
// ---------------------------------------------------------------------------

/// 规范化盘标签（卷标 / disc id）用于跨字段匹配：只保留字母数字并转大写。
///
/// 兼容驱动器卷标与盘名的大小写 / 分隔符差异（`The Matrix` ↔ `THE_MATRIX`）；
/// 中文标签原样保留（`to_uppercase` 对中文无操作）。
fn normalize_disc_label(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_uppercase)
        .collect()
}

/// 解析 `H:MM:SS` 为秒；非法格式返回 `None`。
pub fn parse_hms(value: &str) -> Option<u32> {
    let mut parts = value.trim().split(':');
    let hours = parts.next()?.trim().parse::<u32>().ok()?;
    let minutes = parts.next()?.trim().parse::<u32>().ok()?;
    let seconds = parts.next()?.trim().parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    // `H:MM:SS` 的分/秒必须在 0..=59；`1:60:00` / `0:00:60` 之类的非法值不猜。
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    hours
        .checked_mul(3600)?
        .checked_add(minutes.checked_mul(60)?)?
        .checked_add(seconds)
}

/// 解析 TINFO:16 的源 playlist 文件名为编号：`00763.mpls` → `Some(763)`。
///
/// 后缀大小写不敏感；不带 `.mpls` 后缀或含非数字返回 `None`。
/// 先按**字节**校验 ASCII 后缀再切片：`.mpls` 只有 5 字节，中文等 UTF-8 文本
/// （如 `测试.iso`、`光盘名`）若在校验前按 `len - 5` 切字符会在字符中间 panic。
pub fn parse_mpls_id(value: &str) -> Option<u32> {
    const SUFFIX: &[u8] = b".mpls";
    let value = value.trim();
    let bytes = value.as_bytes();
    if bytes.len() <= SUFFIX.len()
        || !bytes[bytes.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX)
    {
        return None;
    }
    // 后缀已确认是 ASCII，`bytes.len() - SUFFIX.len()` 必为字符边界。
    let stem = value[..bytes.len() - SUFFIX.len()].trim();
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u32>().ok()
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hms() {
        assert_eq!(parse_hms("2:16:18"), Some(8178));
        assert_eq!(parse_hms("0:58:06"), Some(3486));
        assert_eq!(parse_hms("0:00:00"), Some(0));
        assert_eq!(parse_hms(" 1:02:03 "), Some(3723));
        assert_eq!(parse_hms("bad"), None);
        assert_eq!(parse_hms("1:2"), None);
        assert_eq!(parse_hms("1:2:3:4"), None);
        // 分/秒必须在 0..=59（review Minor 12）。
        assert_eq!(parse_hms("1:60:00"), None);
        assert_eq!(parse_hms("0:00:60"), None);
        assert_eq!(parse_hms("0:59:59"), Some(3599));
    }

    #[test]
    fn parses_mpls_id() {
        assert_eq!(parse_mpls_id("00763.mpls"), Some(763));
        assert_eq!(parse_mpls_id("00000.mpls"), Some(0));
        assert_eq!(parse_mpls_id("00800.MPLS"), Some(800));
        assert_eq!(parse_mpls_id("  00042.mpls "), Some(42));
        assert_eq!(parse_mpls_id("mpls"), None);
        assert_eq!(parse_mpls_id("00800.mpls.bak"), None);
        assert_eq!(parse_mpls_id("00x00.mpls"), None);
        assert_eq!(parse_mpls_id(""), None);
        // 回归：非 ASCII 输入长度 >5 字节时，不能在校验后缀前按 `len - 5` 切
        // UTF-8 字符中间 panic（review Blocking 2）。
        assert_eq!(parse_mpls_id("测试.iso"), None);
        assert_eq!(parse_mpls_id("光盘名"), None);
        assert_eq!(parse_mpls_id("中文.mpls"), None);
        assert_eq!(parse_mpls_id("片名.mpls"), None);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn normalize_drive_letter_forms() {
        assert_eq!(normalize_drive_letter("F:"), Some('F'));
        assert_eq!(normalize_drive_letter("f:"), Some('F'));
        assert_eq!(normalize_drive_letter("F"), Some('F'));
        assert_eq!(normalize_drive_letter(r"F:\"), Some('F'));
        assert_eq!(normalize_drive_letter("F:/"), Some('F'));
        assert_eq!(normalize_drive_letter(r"\\.\F:"), Some('F'));
        assert_eq!(normalize_drive_letter("dev:F:"), Some('F'));
        assert_eq!(normalize_drive_letter("DEV:f:"), Some('F'));
        // review Minor 10：先剥一次 dev: 再剥 \\.\。
        assert_eq!(normalize_drive_letter(r"dev:\\.\F:"), Some('F'));
        assert_eq!(normalize_drive_letter("/dev/sr0"), None);
        assert_eq!(normalize_drive_letter("BD-RE PIONEER BD-RW BDR-211M"), None);
        assert_eq!(normalize_drive_letter(""), None);
        // dev: 只剥一次 / 缺冒号 / 重复分隔符都不接受。
        assert_eq!(normalize_drive_letter("dev:dev:F:"), None);
        assert_eq!(normalize_drive_letter("dev:F:"), Some('F'));
        assert_eq!(normalize_drive_letter("F///"), None);
        assert_eq!(normalize_drive_letter(r"F:\\"), None);
        // 回归：非 ASCII 输入不能因 `s[..4]` 按字节切片 panic（review Blocking 1）。
        assert_eq!(normalize_drive_letter("先锋"), None);
        assert_eq!(normalize_drive_letter("光驱"), None);
        assert_eq!(normalize_drive_letter("蓝光光盘"), None);
        assert_eq!(normalize_drive_letter("dév:F:"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_drive_paths_map_to_sr_slots() {
        assert_eq!(normalize_drive_letter("/dev/sr0"), Some('0'));
        assert_eq!(normalize_drive_letter("dev:/dev/sr0"), Some('0'));
        assert_eq!(normalize_drive_letter("sr0"), Some('0'));
        assert_eq!(normalize_drive_letter("SR0"), Some('0'));
        assert_eq!(normalize_drive_letter("sr10"), Some('a'));
        assert_eq!(normalize_drive_letter("sr35"), Some('z'));
        assert_eq!(normalize_drive_letter("sr36"), None);
        assert_eq!(normalize_drive_letter("../sr0"), None);
        // Windows 风格盘符保持大写；'F' 绝不能变成 'f'（sr15）。
        assert_eq!(normalize_drive_letter("F:"), Some('F'));
        assert_eq!(normalize_drive_letter("f:"), Some('F'));
        assert_eq!(normalize_drive_letter("F"), Some('F'));
        assert_eq!(normalize_drive_letter(r"\\.\F:"), Some('F'));
        // 裸小写字母是 Linux 槽位；sr15 的规范写法是 "f"/"sr15"/"/dev/sr15"。
        assert_eq!(normalize_drive_letter("f"), Some('f'));
        assert_eq!(normalize_drive_letter("sr15"), Some('f'));

        let drive = DriveEntry {
            index: 0,
            visible: 2,
            enabled: 999,
            flags: 12,
            drive_name: "BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001".to_string(),
            disc_name: "THE_MATRIX".to_string(),
            device_path: Some("/dev/sr0".to_string()),
        };
        assert_eq!(drive.drive_letter(), Some('0'));
        assert!(drive.matches_letter('0'));

        let mut disc = DiscInfo::default();
        disc.apply_event(&RobotEvent::Drive(drive));
        assert_eq!(disc.drive_index_for_letter('0'), Some(0));
        assert_eq!(disc.drive_index_for_letter_str("/dev/sr0"), Some(0));
        assert_eq!(disc.drive_index_for_letter_str("dev:/dev/sr0"), Some(0));
    }

    #[test]
    fn drive_letter_token_requires_colon_when_asked() {
        assert_eq!(parse_drive_letter_token("F:", true), Some('F'));
        assert_eq!(parse_drive_letter_token("f: ", true), Some('F'));
        assert_eq!(parse_drive_letter_token("F", true), None);
        assert_eq!(parse_drive_letter_token("F", false), Some('F'));
        assert_eq!(parse_drive_letter_token("F:\\", true), Some('F'));
        assert_eq!(parse_drive_letter_token("dev:F:", true), None);
        assert_eq!(parse_drive_letter_token("光驱", false), None);
    }

    #[test]
    fn letter_token_in_text_finds_drive_letters_only() {
        assert_eq!(letter_token_in_text("F:"), Some('F'));
        assert_eq!(
            letter_token_in_text("BD-RE PIONEER BD-RW BDR-211M 1.53 F:"),
            Some('F')
        );
        assert_eq!(letter_token_in_text("time 12:34:56"), None);
        assert_eq!(letter_token_in_text("FAKE00000002"), None);
        assert_eq!(letter_token_in_text(""), None);
    }

    #[test]
    fn percent_math_is_clamped() {
        assert_eq!(percent_of(0, 65535), 0.0);
        assert!((percent_of(16384, 65536) - 25.0).abs() < 1e-9);
        assert_eq!(percent_of(100, 0), 0.0);
        assert_eq!(percent_of(70, 50), 100.0);
        let progress = Progress {
            current: 16384,
            total: 32768,
            max: 65536,
        };
        assert!((progress.current_percent() - 25.0).abs() < 1e-9);
        assert!((progress.total_percent() - 50.0).abs() < 1e-9);
        assert!((progress.percent() - 50.0).abs() < 1e-9);
        assert!(progress.is_determinate());
        assert!(!progress.is_complete());
    }

    #[test]
    fn media_kind_detection() {
        assert_eq!(MediaKind::from_disc_type("Blu-ray disc"), MediaKind::BluRay);
        assert_eq!(MediaKind::from_disc_type("DVD"), MediaKind::Dvd);
        assert_eq!(MediaKind::from_disc_type("CD"), MediaKind::Cd);
        assert_eq!(
            MediaKind::from_disc_type("unknown media"),
            MediaKind::Unknown
        );
        // 语言无关的 CINFO:1 常量 code（review Major 6）。
        assert_eq!(
            MediaKind::from_disc_type_code(CINFO_DISC_TYPE_CODE_BLURAY),
            Some(MediaKind::BluRay)
        );
        assert_eq!(
            MediaKind::from_disc_type_code(CINFO_DISC_TYPE_CODE_DVD),
            Some(MediaKind::Dvd)
        );
        assert_eq!(MediaKind::from_disc_type_code(0), None);
        assert_eq!(MediaKind::from_disc_type_code(6201), None);

        // DRV.flags 是位掩码：4=BD、4|8=12、4|8|16=28、4|16=20 都是 BD；
        // 1=DVD；0/8/2 不能当 CD（review Major 3）。
        assert_eq!(MediaKind::from_drive_flags(1), MediaKind::Dvd);
        assert_eq!(MediaKind::from_drive_flags(12), MediaKind::BluRay);
        assert_eq!(MediaKind::from_drive_flags(28), MediaKind::BluRay);
        assert_eq!(MediaKind::from_drive_flags(4), MediaKind::BluRay);
        assert_eq!(MediaKind::from_drive_flags(20), MediaKind::BluRay);
        assert_eq!(MediaKind::from_drive_flags(0), MediaKind::Unknown);
        assert_eq!(MediaKind::from_drive_flags(8), MediaKind::Unknown);
        assert_eq!(MediaKind::from_drive_flags(2), MediaKind::Unknown);
        assert_eq!(
            MediaKind::from_drive_flags(DRIVE_FLAG_HD_DVD),
            MediaKind::Unknown
        );
    }

    #[test]
    fn drive_entry_helpers() {
        let drive = DriveEntry {
            index: 0,
            visible: 2,
            enabled: 999,
            flags: 12,
            drive_name: "BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001".to_string(),
            disc_name: "THE_MATRIX".to_string(),
            device_path: Some("F:".to_string()),
        };
        assert!(drive.has_disc());
        assert!(drive.is_present());
        assert!(drive.is_enabled());
        assert!(!drive.is_tray_open());
        assert_eq!(drive.visible_label(), "loaded");
        assert_eq!(drive.drive_letter(), Some('F'));
        assert!(drive.matches_letter('f'));
        assert!(drive.matches_name("pioneer bd-rw bdr-211m"));
        assert!(!drive.matches_name("HL-DT-ST"));
        assert_eq!(drive.media_kind(), MediaKind::BluRay);

        let empty = DriveEntry {
            index: 1,
            visible: 0,
            enabled: 999,
            flags: 0,
            drive_name: String::new(),
            disc_name: String::new(),
            device_path: Some("G:".to_string()),
        };
        assert!(!empty.has_disc());
        // 空托盘（visible=0）光驱物理存在（review Major 4）。
        assert!(empty.is_present());
        assert!(!empty.is_tray_open());
        // 空托盘 flags=0 不能被当成 CD（实机结论）。
        assert_eq!(empty.media_kind(), MediaKind::Unknown);
        assert_eq!(empty.visible_label(), "empty");

        // visible=3（加载中）不做 flags 推断（review Major 3）。
        let loading = DriveEntry {
            visible: 3,
            flags: 4,
            ..drive.clone()
        };
        assert!(loading.has_disc());
        assert!(loading.is_present());
        assert_eq!(loading.media_kind(), MediaKind::Unknown);

        // 盘位不存在（visible=256）才不算 present。
        let absent = DriveEntry {
            visible: 256,
            ..drive
        };
        assert!(!absent.is_present());
        assert!(!absent.has_disc());
    }

    #[test]
    fn title_applies_tinfo_and_sinfo() {
        let mut title = TitleInfo::new(0);
        title.apply_tinfo(TINFO_NAME, 0, "The Matrix".into());
        title.apply_tinfo(TINFO_CHAPTERS, 0, "24".into());
        title.apply_tinfo(TINFO_DURATION, 0, "2:16:18".into());
        title.apply_tinfo(TINFO_SIZE_BYTES, 0, "34789367808".into());
        title.apply_tinfo(TINFO_SOURCE_MPLS, 0, "00800.mpls".into());
        title.apply_tinfo(TINFO_SEGMENT_MAP, 0, "262".into());
        title.apply_tinfo(TINFO_OUTPUT_NAME, 0, "The_Matrix_t00.mkv".into());
        title.apply_sinfo(0, SINFO_STREAM_TYPE, STREAM_TYPE_VIDEO, "Video".into());
        title.apply_sinfo(0, SINFO_CODEC_ID, 0, "V_MPEG4/ISO/AVC".into());
        title.apply_sinfo(0, SINFO_RESOLUTION, 0, "1920x1080".into());
        title.apply_sinfo(1, SINFO_STREAM_TYPE, STREAM_TYPE_AUDIO, "Audio".into());
        title.apply_sinfo(1, SINFO_LANGUAGE_CODE, 0, "eng".into());
        title.apply_sinfo(1, SINFO_CODEC_NAME, 0, "DTS-HD Master Audio".into());
        title.apply_sinfo(2, SINFO_STREAM_TYPE, STREAM_TYPE_AUDIO, "Audio".into());
        title.apply_sinfo(2, SINFO_LANGUAGE_CODE, 0, "jpn".into());
        title.apply_sinfo(
            3,
            SINFO_STREAM_TYPE,
            STREAM_TYPE_SUBTITLE,
            "Subtitles".into(),
        );
        title.apply_sinfo(3, SINFO_LANGUAGE_CODE, 0, "eng".into());

        assert_eq!(title.name.as_deref(), Some("The Matrix"));
        assert_eq!(title.chapters, Some(24));
        assert_eq!(title.duration_seconds, Some(8178));
        assert_eq!(title.size_bytes, Some(34_789_367_808));
        assert_eq!(title.source_mpls, Some(800));
        assert_eq!(title.source_mpls_raw.as_deref(), Some("00800.mpls"));
        assert_eq!(title.segment_map.as_deref(), Some("262"));
        assert_eq!(title.output_name.as_deref(), Some("The_Matrix_t00.mkv"));
        assert_eq!(title.video_streams().len(), 1);
        assert_eq!(title.audio_streams().len(), 2);
        assert_eq!(title.subtitle_streams().len(), 1);
        let audio = title.audio_streams();
        assert_eq!(audio[0].language_code.as_deref(), Some("eng"));
        assert_eq!(audio[0].codec_name.as_deref(), Some("DTS-HD Master Audio"));
        assert_eq!(audio[1].language_code.as_deref(), Some("jpn"));
        assert_eq!(
            title.sinfo(1, SINFO_CODEC_NAME),
            Some("DTS-HD Master Audio")
        );
    }

    #[test]
    fn stream_kind_falls_back_to_constant_code() {
        // 值被本地化时用常量 code 判断流类型。
        let mut title = TitleInfo::new(0);
        title.apply_sinfo(0, SINFO_STREAM_TYPE, STREAM_TYPE_AUDIO, "音轨".into());
        let audio = title.audio_streams();
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].kind, StreamKind::Audio);
        assert_eq!(audio[0].type_label, "音轨");
    }

    #[test]
    fn disc_info_default_has_no_titles_and_no_progress() {
        let disc = DiscInfo::new();
        assert!(!disc.has_titles());
        assert!(disc.overall_percent().is_none());
        assert!(disc.fatal_error().is_none());
        assert!(!disc.disc_open_failed());
        assert_eq!(disc.media_kind(), MediaKind::Unknown);
    }

    #[test]
    fn ensure_title_keeps_sorted_without_duplicates() {
        let mut disc = DiscInfo::new();
        disc.ensure_title(2).name = Some("two".into());
        disc.ensure_title(0).name = Some("zero".into());
        disc.ensure_title(2).name = Some("two-updated".into());
        assert_eq!(disc.title_ids(), vec![0, 2]);
        assert_eq!(
            disc.title(2).and_then(|t| t.name.as_deref()),
            Some("two-updated")
        );
    }

    #[test]
    fn upsert_drive_keeps_sorted_by_index() {
        let mut disc = DiscInfo::new();
        for (index, visible) in [(5u32, 256u32), (1, 256), (5, 2), (0, 0)] {
            disc.apply_event(&RobotEvent::Drive(DriveEntry {
                index,
                visible,
                ..DriveEntry::default()
            }));
        }
        assert_eq!(
            disc.drives.iter().map(|d| d.index).collect::<Vec<_>>(),
            vec![0, 1, 5]
        );
        assert_eq!(disc.drive(5).map(|d| d.visible), Some(2));
    }

    #[test]
    fn disc_media_kind_prefers_type_code_and_matches_drive_identity() {
        // code 6209 + 中文文本：按语言无关 code 判 BD（中文 UI 下文本不可靠）。
        let mut disc = DiscInfo::new();
        disc.apply_event(&RobotEvent::CInfo {
            id: CINFO_DISC_TYPE,
            code: CINFO_DISC_TYPE_CODE_BLURAY,
            value: "蓝光光盘".into(),
        });
        disc.apply_event(&RobotEvent::Drive(DriveEntry {
            index: 0,
            visible: 2,
            flags: 4,
            disc_name: "UHD_DISC".into(),
            ..DriveEntry::default()
        }));
        assert_eq!(disc.media_kind(), MediaKind::BluRay);

        // code 未知 + 中文文本：按 disc_id 匹配第二台驱动器（多光驱不能取第一台）。
        let mut disc = DiscInfo::new();
        disc.apply_event(&RobotEvent::CInfo {
            id: CINFO_DISC_TYPE,
            code: 0,
            value: "蓝光光盘".into(),
        });
        disc.apply_event(&RobotEvent::CInfo {
            id: CINFO_DISC_ID,
            code: 0,
            value: "UHD_DISC".into(),
        });
        disc.apply_event(&RobotEvent::Drive(DriveEntry {
            index: 0,
            visible: 2,
            flags: 1,
            disc_name: "SOME_DVD".into(),
            ..DriveEntry::default()
        }));
        disc.apply_event(&RobotEvent::Drive(DriveEntry {
            index: 1,
            visible: 2,
            flags: 4,
            disc_name: "UHD_DISC".into(),
            ..DriveEntry::default()
        }));
        assert_eq!(disc.media_kind(), MediaKind::BluRay);

        // 盘名与卷标只有大小写/分隔符差异也能匹配。
        let mut disc = DiscInfo::new();
        disc.apply_event(&RobotEvent::CInfo {
            id: CINFO_NAME,
            code: 0,
            value: "The Matrix".into(),
        });
        disc.apply_event(&RobotEvent::Drive(DriveEntry {
            index: 0,
            visible: 2,
            flags: 1,
            disc_name: "SOME_DVD".into(),
            ..DriveEntry::default()
        }));
        disc.apply_event(&RobotEvent::Drive(DriveEntry {
            index: 1,
            visible: 2,
            flags: 12,
            disc_name: "THE_MATRIX".into(),
            ..DriveEntry::default()
        }));
        assert_eq!(disc.media_kind(), MediaKind::BluRay);

        // 多台有盘且无法匹配：不瞎猜。
        let mut disc = DiscInfo::new();
        disc.apply_event(&RobotEvent::Drive(DriveEntry {
            index: 0,
            visible: 2,
            flags: 1,
            disc_name: "D1".into(),
            ..DriveEntry::default()
        }));
        disc.apply_event(&RobotEvent::Drive(DriveEntry {
            index: 1,
            visible: 2,
            flags: 4,
            disc_name: "D2".into(),
            ..DriveEntry::default()
        }));
        assert_eq!(disc.media_kind(), MediaKind::Unknown);

        // 唯一有盘驱动器兜底。
        disc.apply_event(&RobotEvent::Drive(DriveEntry {
            index: 0,
            visible: 256,
            flags: 0,
            ..DriveEntry::default()
        }));
        assert_eq!(disc.media_kind(), MediaKind::BluRay);
    }

    #[test]
    fn finalize_attaches_fake_reports_idempotently() {
        let mut disc = DiscInfo::new();
        disc.apply_event(&RobotEvent::Msg {
            code: 3026,
            flags: 0,
            count: 1,
            text: "Title #0 declared length is 0:02:11 while its real length is 1:47:23 - assuming fake title".into(),
            params: vec!["0".into()],
        });
        // MSG 先到：不创建占位标题。
        assert!(disc.titles.is_empty());
        assert_eq!(disc.fake_reports.len(), 1);
        disc.apply_event(&RobotEvent::TitleCount(1));
        disc.apply_event(&RobotEvent::TInfo {
            title_id: 0,
            id: TINFO_NAME,
            code: 0,
            value: "Feature".into(),
        });
        disc.finalize();
        assert_eq!(disc.titles_suspected_fake(), vec![0]);
        let title = disc.title(0).expect("title 0");
        assert_eq!(title.fake_reports.len(), 1);
        assert_eq!(title.fake_reports[0].title_id, Some(0));
        // 幂等：重复 finalize 不重复挂载。
        disc.finalize();
        assert_eq!(disc.title(0).expect("title 0").fake_reports.len(), 1);
        assert_eq!(disc.fake_reports[0].title_id, Some(0));
    }
}
