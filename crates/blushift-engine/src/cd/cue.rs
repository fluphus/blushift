//! CUE sheet 生成（UTF-8 无 BOM）：整轨单文件 / 分轨两种布局，含 HTOA 规则。
//!
//! ## 输出约定
//!
//! - 文本为 UTF-8、**无 BOM**、LF 换行（[`render_cue`] 返回 `String`，
//!   [`write_cue_file`] 直接写字节，不写 BOM）；
//! - 时间格式 `MM:SS:FF`（75 帧/秒），`FILE` 之后的 INDEX 时间相对该 FILE 起点；
//! - 本模块只生成**纯音频** CUE：`TRACK` 号保持 TOC 轨号（首部有数据轨时首个
//!   `TRACK` 可能是 02，不做 1..N 重编号，以免改变 DiscID 对应关系）；音频轨
//!   之间的数据轨无法表达，直接报错（见 gap 策略一节）；
//! - Enhanced CD / CD-Extra 的外部 CUE **只含音频 `TRACK`**（每条都绑定真实
//!   存在的音频 `FILE`）；尾部数据轨的 session / lead-out / START / 动态
//!   PREGAP 全部用 `REM` 元数据记录（见 [`write_session_02`]），绝不生成无
//!   `FILE` 或挂到音频 `.flac` 上的 `TRACK nn MODE2/2352`；
//! - 音频区本身非法（[`Toc::audio_leadout_lba`] 返回 `None`——防拷盘/短间距
//!   尾部数据轨）时同样**拒绝生成**（[`CueError::InvalidAudioRegion`]），不把
//!   无合法长度的末音频轨当正常音频区写进 CUE；该检查在布局分支之前，整轨与
//!   分轨一致；
//! - 头部依次输出 `REM DISCID`（CDDB/FreeDB，全 TOC 算法，见
//!   [`crate::cd::ids::cddb_id`]）、`REM MUSICBRAINZ_DISCID`、`CATALOG`、
//!   `PERFORMER` / `TITLE`（可选）；
//! - 每轨可选 `TITLE` / `PERFORMER` / `ISRC` / `FLAGS`（`PRE` / `DCP` / `4CH`，
//!   按 EAC 顺序合并；没有任何标志时不写空 `FLAGS` 行）。
//!
//! ## HTOA 规则
//!
//! LBA 0 已经是绝对 MSF `00:02:00`（标准 2 秒 lead-in 之后）。Track 01 的
//! INDEX 00 区间只有长度 **严格大于 150 帧**
//! （[`crate::cd::toc::STANDARD_PREGAP_FRAMES`]）才是 HTOA 候选；标准 2 秒
//! pregap（<= 150 帧）是 Red Book 正常结构，即使含极低电平 dither/DC 样本也
//! **不得**判为 HTOA（[`classify_htoa`] 返回 `NotCandidate`）。候选区间 PCM
//! **非全静音**才认定为真实 HTOA。
//!
//! Track 01 的 INDEX 00 语义由 [`Toc::new`] 归一化：Windows `READ TOC` 只给
//! INDEX 01 时，`start_lba > 0` 会被视为 `[0, start_lba)` pregap（32/150 帧
//! 标准 pregap 也保留，供 `PREGAP` 精确重建）。因此这里对「无显式 INDEX 00
//! 的 Track 01」也能正确输出 HTOA / PREGAP，而不会让 CUE 重建的 TOC 整体前移。
//!
//! - 分轨布局且存在真实 HTOA 时：HTOA 单独输出为 `00 - HTOA.flac`，
//!   CUE 中它承载 `TRACK 01` 的 `INDEX 00`，Track 01 的正片文件只有
//!   `INDEX 01 00:00:00`（cyanrip / whipper 同款写法，保证 Track 01 起点与
//!   AccurateRip 对齐）。HTOA **不进 AR 轨列表**（`00` 不是 TOC 轨道，AR 只按
//!   TOC 音频轨计算）。
//! - 整轨单文件布局且存在真实 HTOA 时：镜像从 Track 01 INDEX 00 开始
//!   （`INDEX 00 00:00:00`、`INDEX 01 <htoa 长度>`），以保留隐藏轨。
//!
//! ## gap 策略
//!
//! - 整轨镜像：gap 音频物理上就在镜像中，用 `INDEX 00/01` 表达真实位置；
//!   镜像起点 = **第一个音频轨**的 INDEX 01（首部数据轨不参与；首部数据轨存在
//!   时也不会让时间戳整体偏移）；Track 01 自身的非 HTOA pregap 不在镜像里，
//!   用 `PREGAP` 输出以保真 TOC。混合模式盘若**音频轨之间**夹数据轨，整轨与
//!   分轨两种纯音频布局都无法表达 → 返回 [`CueError::DataTrackInAudioRegion`]
//!   （首部/尾部数据轨允许：前者镜像从首个音频轨开始，后者音频镜像止于音频区
//!   lead-out；但音频区 lead-out 本身非法时仍会先被
//!   [`CueError::InvalidAudioRegion`] 拒绝）。
//! - 分轨：`GapPolicy::AppendedToPrevious`（默认，EAC 风格）把 gap 音频留在
//!   上一轨文件尾部：上一轨 `FILE` 块末尾写下一轨的 `TRACK nn AUDIO` +
//!   `INDEX 00 <上一轨文件长度 − pregap>`，下一轨 `FILE` 块只写
//!   `INDEX 01 00:00:00`（EAC 同款写法，保真）；`GapPolicy::DiscardedWithPregap`
//!   表示 gap 未写入文件，CUE 用 `PREGAP` 重建标准静音（Track 01 的 pregap
//!   同样必须写出，否则从 CUE 重建的 TOC/DiscID 会失真）。
//!
//! ## 文件名
//!
//! `FILE` 文件名包含 `"` 或控制字符时**直接报错**（[`CueError::InvalidFileName`]），
//! 不再静默改写（静默改写会让 CUE 指向不存在的文件）。标题/艺术家等元数据
//! 仍做引号清洗（CUE 没有转义语法）。
//!
//! 本模块只生成 CUE 文本；写盘由调用方（[`write_cue_file`] 提供便捷实现）。

use std::error::Error;
use std::fmt;
use std::fmt::Write as _;
use std::path::Path;

use crate::cd::toc::{BYTES_PER_SECTOR, PregapRegion, Toc, Track, format_msf, parse_msf};

/// 分轨导出时真实 HTOA 的默认文件名。
pub const HTOA_FILE_NAME: &str = "00 - HTOA.flac";

/// 分轨 gap 处理策略（必须与 log 中记录的策略一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GapPolicy {
    /// gap 音频追加到上一轨文件尾部（EAC 默认；非标准 CUE，保真）。
    #[default]
    AppendedToPrevious,
    /// gap 未写入分轨文件，CUE 用 `PREGAP` 重建（标准风格，丢失真实 gap 音频）。
    DiscardedWithPregap,
}

impl GapPolicy {
    /// 写进 log / JSON sidecar 的说明文本。
    pub fn label(self) -> &'static str {
        match self {
            GapPolicy::AppendedToPrevious => "Appended to previous track (EAC-style)",
            GapPolicy::DiscardedWithPregap => "Discarded, reconstructed with PREGAP",
        }
    }
}

/// HTOA 判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HtoaStatus {
    /// 无 INDEX 00，或 INDEX 00 长度 <= 150 帧（标准 2 秒 pregap 不是 HTOA）。
    NotCandidate,
    /// INDEX 00 长度 > 150，但该区间 PCM 全静音（不是 HTOA）。
    SilentPregap { frames: u32 },
    /// 真实 HTOA：INDEX 00 长度 > 150 且 PCM 非全静音。
    Real { frames: u32 },
    /// 长度 > 150，但没有可核对的 PCM（未抓取/长度不符），不能认定真实 HTOA。
    Unverified { frames: u32 },
}

impl HtoaStatus {
    /// 是否认定为真实 HTOA（只有 `Real` 为真）。
    pub fn is_real(self) -> bool {
        matches!(self, HtoaStatus::Real { .. })
    }

    /// HTOA 候选区间的帧数（`NotCandidate` 为 `None`）。
    pub fn frames(self) -> Option<u32> {
        match self {
            HtoaStatus::NotCandidate => None,
            HtoaStatus::SilentPregap { frames }
            | HtoaStatus::Real { frames }
            | HtoaStatus::Unverified { frames } => Some(frames),
        }
    }
}

/// PCM（16-bit stereo LE）是否全静音（所有字节为 0）。
///
/// 数字静音 = 全 0 采样；对 16-bit PCM 而言即所有字节为 0。任何非 0 字节都说明
/// 存在非静音内容（包括极低电平噪声/直流偏移）。
pub fn is_silent_pcm(pcm_le_bytes: &[u8]) -> bool {
    pcm_le_bytes.iter().all(|byte| *byte == 0)
}

/// HTOA 判定：TOC 阈值（INDEX 00 > 150 帧）+ PCM 静音检测（见模块文档规则）。
///
/// `htoa_pcm` 为 Track 01 的 INDEX 00 区间 PCM（`frames × 2352` 字节）；
/// 传 `None` 或长度不符时返回 [`HtoaStatus::Unverified`]（不当作真实 HTOA）。
/// 标准 2 秒 pregap（<= 150 帧）无论 PCM 是否含非零样本都返回
/// [`HtoaStatus::NotCandidate`]。
pub fn classify_htoa(toc: &Toc, htoa_pcm: Option<&[u8]>) -> HtoaStatus {
    let Some(region) = toc.htoa_candidate() else {
        return HtoaStatus::NotCandidate;
    };
    classify_htoa_region(region, htoa_pcm)
}

fn classify_htoa_region(region: PregapRegion, htoa_pcm: Option<&[u8]>) -> HtoaStatus {
    let expected_bytes = region.frames as usize * BYTES_PER_SECTOR as usize;
    match htoa_pcm {
        None => HtoaStatus::Unverified {
            frames: region.frames,
        },
        Some(pcm) if pcm.len() != expected_bytes => HtoaStatus::Unverified {
            frames: region.frames,
        },
        Some(pcm) if is_silent_pcm(pcm) => HtoaStatus::SilentPregap {
            frames: region.frames,
        },
        Some(_) => HtoaStatus::Real {
            frames: region.frames,
        },
    }
}

/// 单轨 CUE 元数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CueTrackMetadata {
    /// 对应 TOC 轨道号。
    pub number: u8,
    /// 曲名。
    pub title: Option<String>,
    /// 艺术家 / 演出者。
    pub performer: Option<String>,
    /// ISRC（12 位 ASCII 字母数字）。
    pub isrc: Option<String>,
    /// 是否 pre-emphasis（写 `FLAGS PRE`）。
    pub pre_emphasis: bool,
}

/// 整张碟的 CUE 元数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CueMetadata {
    /// UPC/EAN（13 位数字，写 `CATALOG`）。
    pub catalog: Option<String>,
    /// CDDB/FreeDB ID（写 `REM DISCID`，大写 8 位十六进制）。
    pub cddb_id: Option<u32>,
    /// MusicBrainz DiscID（28 字符，写 `REM MUSICBRAINZ_DISCID`）。
    pub mb_discid: Option<String>,
    /// 专辑艺术家（写 `PERFORMER`）。
    pub album_performer: Option<String>,
    /// 专辑标题（写 `TITLE`）。
    pub album_title: Option<String>,
    /// 流派（写 `REM GENRE "..."`；空值不写）。
    pub genre: Option<String>,
    /// 发行日期（写 `REM DATE ...`；含空白时加引号；空值不写）。
    pub date: Option<String>,
    /// 逐轨元数据（按轨道号匹配，顺序无关）。
    pub tracks: Vec<CueTrackMetadata>,
}

impl CueMetadata {
    fn track(&self, number: u8) -> Option<&CueTrackMetadata> {
        self.tracks.iter().find(|track| track.number == number)
    }
}

/// CUE 文件布局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CueLayout {
    /// 整轨单文件（FLAC image / WAV）。
    SingleImage { file_name: String },
    /// 分轨（每轨一个文件，顺序与音频轨一致）。
    SplitTracks { file_names: Vec<String> },
}

/// CUE 生成选项。
#[derive(Debug, Clone)]
pub struct CueOptions {
    /// 文件布局。
    pub layout: CueLayout,
    /// 碟/轨元数据。
    pub metadata: CueMetadata,
    /// HTOA 判定结果（来自 [`classify_htoa`]；不要手工伪造）。
    pub htoa: HtoaStatus,
    /// 分轨布局下是否真的把 HTOA 导出成独立文件（`00 - HTOA.flac`）。
    ///
    /// `htoa == Real` 但调用方选择不保留 HTOA（`keep_htoa=false`）时必须置
    /// `false`：此时 CUE 不能引用不存在的 HTOA 文件，改为对 Track 01 写
    /// `PREGAP <frames>`。整轨布局忽略本字段（HTOA 在镜像内）。
    pub htoa_file_exported: bool,
    /// 分轨 gap 策略。
    pub gap_policy: GapPolicy,
    /// 可选 `REM COMMENT "..."`（如 `Blushift 0.1.0`）。
    pub comment: Option<String>,
}

impl CueOptions {
    /// 以布局创建默认选项（无元数据、无 HTOA、gap 追加到前轨）。
    pub fn new(layout: CueLayout) -> Self {
        Self {
            layout,
            metadata: CueMetadata::default(),
            htoa: HtoaStatus::NotCandidate,
            htoa_file_exported: true,
            gap_policy: GapPolicy::AppendedToPrevious,
            comment: None,
        }
    }

    /// 设置元数据。
    pub fn with_metadata(mut self, metadata: CueMetadata) -> Self {
        self.metadata = metadata;
        self
    }

    /// 设置 HTOA 判定结果。
    pub fn with_htoa(mut self, htoa: HtoaStatus) -> Self {
        self.htoa = htoa;
        self
    }

    /// 设置分轨是否独立导出 HTOA 文件（`false` 时 CUE 用 `PREGAP` 表达 Track 01
    /// pregap，不写不存在的 `00 - HTOA.flac` `FILE` 行）。
    pub fn with_htoa_file_exported(mut self, exported: bool) -> Self {
        self.htoa_file_exported = exported;
        self
    }

    /// 设置分轨 gap 策略。
    pub fn with_gap_policy(mut self, gap_policy: GapPolicy) -> Self {
        self.gap_policy = gap_policy;
        self
    }

    /// 设置 `REM COMMENT`。
    ///
    /// 输出时 trim；空白 / 空串不写 `REM COMMENT`（与 `album_title` 等一致）。
    pub fn with_comment(mut self, comment: impl Into<String>) -> Self {
        self.comment = Some(comment.into());
        self
    }
}

/// CUE 生成 / 写盘错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CueError {
    /// TOC 没有音频轨，无法生成音频 CUE。
    NoAudioTracks,
    /// TOC 的音频区非法：防拷盘/短间距尾部数据轨使 [`Toc::audio_leadout_lba`]
    /// 返回 `None`（音频区为空或为负），无法确定末音频轨的合法长度。
    InvalidAudioRegion,
    /// 分轨文件数必须等于音频轨数。
    FileCountMismatch { expected: usize, got: usize },
    /// 文件名为空。
    EmptyFileName { index: usize },
    /// 文件名含 CUE 语法无法表达的字符（`"` 或控制字符）。
    InvalidFileName { index: usize, name: String },
    /// 音频轨之间夹了数据轨，纯音频 CUE 布局（整轨/分轨）均无法表达。
    DataTrackInAudioRegion { track: u8 },
    /// CATALOG 必须为 13 位数字。
    InvalidCatalog(String),
    /// ISRC 必须为 12 位 ASCII 字母数字。
    InvalidIsrc { track: u8, value: String },
    /// MusicBrainz DiscID 格式非法（28 字符、MB 变体 Base64）。
    InvalidMusicBrainzDiscId(String),
    /// HTOA 判定与 TOC 不一致（例如 `Real` 帧数与 TOC INDEX 00 区间不符）。
    InvalidHtoa { frames: u32 },
    /// 内部 CUE（给 `flac.exe --cuesheet`）含其不接受的指令（PREGAP/POSTGAP/非音频轨等）。
    CuesheetUnsupported { line: String },
    /// 内部 CUE 语法非法（INDEX 无法解析、缺 INDEX 01、INDEX 不递增等）。
    CuesheetMalformed { line: String, detail: &'static str },
    /// 内部 CUE 的 INDEX 偏移非法（越界 / 首轨不是从 0 起 / 轨间不递增）。
    CuesheetBadIndex { track: u8, detail: &'static str },
    /// 写文件失败。
    Io { path: String, message: String },
}

impl fmt::Display for CueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CueError::NoAudioTracks => write!(f, "TOC 没有音频轨，无法生成 CUE"),
            CueError::InvalidAudioRegion => write!(
                f,
                "TOC 的音频区非法（防拷盘/短间距尾部数据轨，音频区 lead-out 无法确定），无法生成 CUE"
            ),
            CueError::FileCountMismatch { expected, got } => {
                write!(f, "分轨文件数 {got} 与音频轨数 {expected} 不一致")
            }
            CueError::EmptyFileName { index } => write!(f, "第 {index} 个文件名为空"),
            CueError::InvalidFileName { index, name } => write!(
                f,
                "第 {index} 个文件名 {name:?} 含引号或控制字符，CUE 无法安全引用"
            ),
            CueError::DataTrackInAudioRegion { track } => write!(
                f,
                "数据轨 {track} 夹在音频轨之间，纯音频 CUE 布局无法表达（请保留完整 TOC）"
            ),
            CueError::InvalidCatalog(value) => {
                write!(f, "CATALOG 必须是 13 位数字，实际为 {value:?}")
            }
            CueError::InvalidIsrc { track, value } => {
                write!(
                    f,
                    "轨道 {track} 的 ISRC {value:?} 不是 12 位 ASCII 字母数字"
                )
            }
            CueError::InvalidMusicBrainzDiscId(value) => {
                write!(f, "MusicBrainz DiscID {value:?} 格式非法")
            }
            CueError::InvalidHtoa { frames } => {
                write!(f, "HTOA 判定帧数 {frames} 与 TOC INDEX 00 区间不符")
            }
            CueError::CuesheetUnsupported { line } => write!(
                f,
                "内部 CUE 含 flac.exe --cuesheet 不接受的指令：{line:?}（PREGAP/POSTGAP/非音频轨必须剥离）"
            ),
            CueError::CuesheetMalformed { line, detail } => {
                write!(f, "内部 CUE 语法非法（{detail}）：{line:?}")
            }
            CueError::CuesheetBadIndex { track, detail } => {
                write!(f, "内部 CUE 轨道 {track} 的 INDEX 偏移非法：{detail}")
            }
            CueError::Io { path, message } => write!(f, "写入 {path} 失败：{message}"),
        }
    }
}

impl Error for CueError {}

fn escape_quoted(value: &str) -> String {
    // CUE 没有转义引号的语法；与 cyanrip 一致：双引号替换为单引号，换行替换空格。
    // 只用于标题/艺术家等元数据；文件名不允许静默改写（见 validate_file_name）。
    value
        .chars()
        .map(|ch| match ch {
            '"' => '\'',
            '\n' | '\r' => ' ',
            other => other,
        })
        .collect()
}

/// 校验 `FILE` 文件名：非空、不含引号/控制字符（否则 CUE 无法安全引用）。
fn validate_file_name(index: usize, name: &str) -> Result<(), CueError> {
    if name.trim().is_empty() {
        return Err(CueError::EmptyFileName { index });
    }
    if name.chars().any(|ch| ch == '"' || ch.is_control()) {
        return Err(CueError::InvalidFileName {
            index,
            name: name.to_string(),
        });
    }
    Ok(())
}

/// 拒绝「音频轨之间夹数据轨」——单段纯音频镜像/CUE 无法表达这种布局。
///
/// 首部数据轨（镜像从第一个音频轨开始）与尾部数据轨（Enhanced CD）允许。
/// **整轨与分轨两种布局都会命中本错误**（布局分支之前统一校验），所以错误
/// 文案不得提示调用方「改用分轨」重试。
///
/// `pipeline` 在读盘前也会调用它（提前失败，避免读完整盘才在 CUE 阶段丢 PCM）。
pub(crate) fn ensure_audio_region_is_contiguous(toc: &Toc) -> Result<(), CueError> {
    let Some(first_audio) = toc.tracks().iter().position(|track| track.kind.is_audio()) else {
        return Ok(());
    };
    let Some(last_audio) = toc.last_audio_index() else {
        return Ok(());
    };
    for track in &toc.tracks()[first_audio + 1..last_audio] {
        if !track.kind.is_audio() {
            return Err(CueError::DataTrackInAudioRegion {
                track: track.number,
            });
        }
    }
    Ok(())
}

fn validate_metadata(metadata: &CueMetadata) -> Result<(), CueError> {
    if let Some(catalog) = &metadata.catalog {
        let trimmed = catalog.trim();
        if trimmed.len() != 13 || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(CueError::InvalidCatalog(catalog.clone()));
        }
    }
    if let Some(discid) = &metadata.mb_discid {
        // 与 `render_header` 一致：先 trim 再校验（否则 "  <28字符>  " 会被
        // 拒绝而 header 却会输出 trim 后的值，行为不一致）。
        let trimmed = discid.trim();
        let valid = trimmed.len() == 28
            && trimmed
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        if !valid {
            return Err(CueError::InvalidMusicBrainzDiscId(discid.clone()));
        }
    }
    for track in &metadata.tracks {
        if let Some(isrc) = &track.isrc {
            // M10：ISRC 先 trim + 大写再校验/输出（CUE 与 Type 5 都按大写 12 位）。
            let normalized = isrc.trim().to_ascii_uppercase();
            if normalized.len() != 12
                || !normalized.bytes().all(|byte| byte.is_ascii_alphanumeric())
            {
                return Err(CueError::InvalidIsrc {
                    track: track.number,
                    value: isrc.clone(),
                });
            }
        }
    }
    Ok(())
}

/// 逐轨 `FLAGS`（EAC 顺序：`PRE`、`DCP`、`4CH`；无任何标志时返回空列表）。
///
/// `PRE` 同时接受元数据里的 pre-emphasis 标记（读盘 PCM 分析结果）与 TOC
/// Q 子通道 Control bit0；`DCP`/`4CH` 只来自 TOC Control（bit1/bit3）。
fn track_flags(track: &Track, metadata: Option<&CueTrackMetadata>) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if track.has_pre_emphasis() || metadata.is_some_and(|meta| meta.pre_emphasis) {
        flags.push("PRE");
    }
    if track.copy_permitted() {
        flags.push("DCP");
    }
    if track.is_four_channel() {
        flags.push("4CH");
    }
    flags
}

fn write_track_metadata(
    out: &mut String,
    metadata: Option<&CueTrackMetadata>,
    track: &Track,
) {
    if let Some(track_meta) = metadata {
        if let Some(title) = track_meta
            .title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let _ = writeln!(out, "    TITLE \"{}\"", escape_quoted(title));
        }
        if let Some(performer) = track_meta
            .performer
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let _ = writeln!(out, "    PERFORMER \"{}\"", escape_quoted(performer));
        }
        if let Some(isrc) = track_meta
            .isrc
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let _ = writeln!(out, "    ISRC {}", isrc.to_ascii_uppercase());
        }
    }
    let flags = track_flags(track, metadata);
    if !flags.is_empty() {
        let _ = writeln!(out, "    FLAGS {}", flags.join(" "));
    }
}

/// 生成 CUE 文本（UTF-8 无 BOM，LF 结尾）。
pub fn render_cue(toc: &Toc, options: &CueOptions) -> Result<String, CueError> {
    let audio_tracks: Vec<&Track> = toc.audio_tracks().collect();
    if audio_tracks.is_empty() {
        return Err(CueError::NoAudioTracks);
    }
    // 音频区非法（防拷盘/短间距尾部数据轨 → audio_leadout_lba() == None）时，
    // 末音频轨没有合法长度、也没有音频区 lead-out；不能在 CUE 里把它当正常
    // 音频轨继续输出。整轨/分轨一致拒绝，且发生在布局分支之前。
    if toc.audio_leadout_lba().is_none() {
        return Err(CueError::InvalidAudioRegion);
    }
    validate_metadata(&options.metadata)?;

    // HTOA 判定必须与 TOC 的 INDEX 00 区间一致，避免调用方传入过期结果。
    if let Some(frames) = options.htoa.frames() {
        let Some(region) = toc.htoa_candidate() else {
            return Err(CueError::InvalidHtoa { frames });
        };
        if region.frames != frames {
            return Err(CueError::InvalidHtoa { frames });
        }
    }

    // 混合模式盘：音频轨之间夹数据轨时，单段纯音频镜像/CUE 无法表达。
    ensure_audio_region_is_contiguous(toc)?;

    match &options.layout {
        CueLayout::SingleImage { file_name } => {
            validate_file_name(0, file_name)?;
            render_single_image(toc, &audio_tracks, file_name, options)
        }
        CueLayout::SplitTracks { file_names } => {
            if file_names.len() != audio_tracks.len() {
                return Err(CueError::FileCountMismatch {
                    expected: audio_tracks.len(),
                    got: file_names.len(),
                });
            }
            for (index, name) in file_names.iter().enumerate() {
                validate_file_name(index, name)?;
            }
            render_split_tracks(toc, &audio_tracks, file_names, options)
        }
    }
}

fn render_header(out: &mut String, options: &CueOptions) {
    let metadata = &options.metadata;
    // REM GENRE / REM DATE（EAC 头部顺序；空值不写，引号/换行清洗口径同 TITLE）。
    if let Some(genre) = metadata
        .genre
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let _ = writeln!(out, "REM GENRE \"{}\"", escape_quoted(genre));
    }
    if let Some(date) = metadata
        .date
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        // EAC 的 `REM DATE 2005` 不带引号；只有含空白（如 `7 June 2005`）时才加
        // 引号，避免 REM 行被拆成多个 token。
        if date.chars().any(char::is_whitespace) {
            let _ = writeln!(out, "REM DATE \"{}\"", escape_quoted(date));
        } else {
            let _ = writeln!(out, "REM DATE {date}");
        }
    }
    // 与 album_title / album_performer 同一口径：trim 后为空则不输出。
    if let Some(comment) = options
        .comment
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let _ = writeln!(out, "REM COMMENT \"{}\"", escape_quoted(comment));
    }
    if let Some(cddb) = metadata.cddb_id {
        let _ = writeln!(out, "REM DISCID {cddb:08X}");
    }
    if let Some(discid) = &metadata.mb_discid {
        let _ = writeln!(out, "REM MUSICBRAINZ_DISCID {}", discid.trim());
    }
    if let Some(catalog) = &metadata.catalog {
        let _ = writeln!(out, "CATALOG {}", catalog.trim());
    }
    if let Some(performer) = metadata
        .album_performer
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let _ = writeln!(out, "PERFORMER \"{}\"", escape_quoted(performer));
    }
    if let Some(title) = metadata
        .album_title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let _ = writeln!(out, "TITLE \"{}\"", escape_quoted(title));
    }
}

fn index_lines(out: &mut String, track: &Track, image_base_lba: u32) {
    // INDEX 00（相对 FILE / 镜像起点）：只有落在镜像内的 pregap 才能表达。
    if let Some(region) = track.index00_region() {
        if region.start_lba >= image_base_lba {
            let _ = writeln!(
                out,
                "    INDEX 00 {}",
                format_msf(region.start_lba - image_base_lba)
            );
        }
    }
    let _ = writeln!(
        out,
        "    INDEX 01 {}",
        format_msf(track.start_lba.saturating_sub(image_base_lba))
    );
}

/// 最后一个音频轨之后的尾部数据轨（CD-Extra / Enhanced CD）。
///
/// 音频轨之间夹数据轨已在 [`ensure_audio_region_is_contiguous`] 拒绝，所以这里
/// 只会返回「音频区之后」的数据轨；纯音频盘返回空列表。
fn trailing_data_tracks(toc: &Toc) -> Vec<&Track> {
    let Some(last_audio) = toc.last_audio_index() else {
        return Vec::new();
    };
    toc.tracks()[last_audio + 1..]
        .iter()
        .filter(|track| !track.kind.is_audio())
        .collect()
}

/// 尾部数据轨与音频区 lead-out 之间的 session 间隔（帧）。
///
/// 返回 `None` = 没有尾部数据轨；`Some(0)` = 单 session 混合盘（数据轨紧接音频区
/// lead-out，无 11400 帧间隔）；`Some(n)` = 两 session CD-Extra（n 通常是
/// [`crate::cd::toc::SESSION_GAP_FRAMES`] = 11400，或 Full TOC / Session 1 `0xA2`
/// 通过 [`Toc::with_audio_leadout_override`] 给出的精确值）。
///
/// **fail-closed**：音频区 lead-out 非法（`None`）或数据轨起点早于音频区
/// lead-out（`checked_sub` 下溢）时返回 [`CueError::InvalidAudioRegion`]，
/// 绝不伪造负 gap。
fn trailing_data_session_gap(toc: &Toc, data_tracks: &[&Track]) -> Result<Option<u32>, CueError> {
    let Some(first_data) = data_tracks.first() else {
        return Ok(None);
    };
    let audio_end = toc
        .audio_leadout_lba()
        .ok_or(CueError::InvalidAudioRegion)?;
    first_data
        .start_lba
        .checked_sub(audio_end)
        .map(Some)
        .ok_or(CueError::InvalidAudioRegion)
}

/// 外部 CUE 的 CD-Extra 尾部数据轨元数据（**只写 `REM`，绝不写数据 `TRACK`**）。
///
/// Blushift 只抽取音频轨，磁盘上没有数据轨的 `.bin` 文件。CUE 语法中一个没有
/// 前置 `FILE` 的 `TRACK` 会继承上一个音频 `FILE`（分轨布局下更会被解析器绑到
/// `.flac` 上并按音频文件长度拒绝 `INDEX 01`），因此数据轨不能写成 `TRACK`。
///
/// 本函数按真实 TOC 几何写出：
/// - `REM SESSION 02` 仅当存在多 session 间隔（`gap_frames > 0`）；
/// - `REM LEAD-OUT <TOC lead-out 绝对 MSF>`（尾部数据轨存在时总是写）；
/// - 每条尾部数据轨 `REM DATA TRACK nn MODE2/2352 START <绝对 MSF>`；首条数据轨
///   在多 session 盘上追加动态 `PREGAP <gap_frames>`（不再硬编码 `02:32:00`）。
///
/// `gap_frames == 0`（单 session 混合盘）时只写 `REM DATA TRACK ... START`，
/// 不写 `REM SESSION 02` / `PREGAP`。
fn write_session_02(out: &mut String, toc: &Toc, data_tracks: &[&Track], gap_frames: u32) {
    if data_tracks.is_empty() {
        return;
    }
    if gap_frames > 0 {
        let _ = writeln!(out, "REM SESSION 02");
    }
    let _ = writeln!(out, "REM LEAD-OUT {}", format_msf(toc.leadout_lba()));
    for (index, data) in data_tracks.iter().enumerate() {
        if index == 0 && gap_frames > 0 {
            let _ = writeln!(
                out,
                "REM DATA TRACK {:02} MODE2/2352 START {} PREGAP {}",
                data.number,
                format_msf(data.start_lba),
                format_msf(gap_frames)
            );
        } else {
            let _ = writeln!(
                out,
                "REM DATA TRACK {:02} MODE2/2352 START {}",
                data.number,
                format_msf(data.start_lba)
            );
        }
    }
}

fn render_single_image(
    toc: &Toc,
    audio_tracks: &[&Track],
    file_name: &str,
    options: &CueOptions,
) -> Result<String, CueError> {
    let mut out = String::new();
    render_header(&mut out, options);
    let data_tracks = trailing_data_tracks(toc);
    let data_gap = trailing_data_session_gap(toc, &data_tracks)?;
    // 只有真正的两 session 盘（gap > 0）才标记 SESSION 01；单 session 混合盘
    // 尾随数据轨与音频区之间没有 session 间隔，不能伪造 `REM SESSION 01/02`。
    if data_gap.is_some_and(|gap| gap > 0) {
        let _ = writeln!(out, "REM SESSION 01");
    }

    // 镜像起点：
    // - 真实 HTOA：从 Track 01 INDEX 00 开始（保留隐藏轨）；
    // - 否则：从**第一个音频轨** INDEX 01 开始（首部数据轨不参与）。
    //   旧实现取 `toc.tracks.first().start_lba`，首部为数据轨时所有音轨时间戳
    //   整体偏移数据轨长度 —— Blocking ② 已修。
    let first_audio_start = audio_tracks
        .first()
        .map(|track| track.start_lba)
        .unwrap_or(0);
    let image_base_lba = if options.htoa.is_real() {
        toc.htoa_candidate()
            .map(|region| region.start_lba)
            .unwrap_or(first_audio_start)
    } else {
        first_audio_start
    };

    let _ = writeln!(out, "FILE \"{file_name}\" WAVE");
    for (position, track) in audio_tracks.iter().enumerate() {
        let _ = writeln!(out, "  TRACK {:02} AUDIO", track.number);
        write_track_metadata(&mut out, options.metadata.track(track.number), track);
        if position == 0 {
            // Track 01 的非 HTOA pregap 没有写进镜像（镜像从 INDEX 01 开始），
            // 必须用 PREGAP 表达，否则从 CUE 重建的 TOC/DiscID 会丢 pregap。
            if let Some(region) = track.index00_region() {
                if region.start_lba < image_base_lba {
                    let _ = writeln!(out, "    PREGAP {}", format_msf(region.frames));
                }
            }
        }
        index_lines(&mut out, track, image_base_lba);
    }
    if let Some(gap_frames) = data_gap {
        write_session_02(&mut out, toc, &data_tracks, gap_frames);
    }
    Ok(out)
}

fn render_split_tracks(
    toc: &Toc,
    audio_tracks: &[&Track],
    file_names: &[String],
    options: &CueOptions,
) -> Result<String, CueError> {
    let mut out = String::new();
    render_header(&mut out, options);
    let data_tracks = trailing_data_tracks(toc);
    let data_gap = trailing_data_session_gap(toc, &data_tracks)?;
    // 与整轨布局同一口径：单 session 混合盘（gap == 0）不写 session 标记。
    if data_gap.is_some_and(|gap| gap > 0) {
        let _ = writeln!(out, "REM SESSION 01");
    }

    // 只有「确实会写出 `00 - HTOA.flac`」时才让 CUE 引用它；否则导出的 `.cue`
    // 会指向不存在的文件（keep_htoa=false 场景），必须退回 Track 01 PREGAP。
    let real_htoa = options.htoa.is_real();
    let export_htoa = real_htoa && options.htoa_file_exported;
    let append_gaps = options.gap_policy == GapPolicy::AppendedToPrevious;
    if export_htoa {
        // HTOA 文件承载 TRACK 01 的 INDEX 00（Track 01 正片文件只写 INDEX 01）
        let _ = writeln!(out, "FILE \"{HTOA_FILE_NAME}\" WAVE");
        let first = audio_tracks[0];
        let _ = writeln!(out, "  TRACK {:02} AUDIO", first.number);
        write_track_metadata(&mut out, options.metadata.track(first.number), first);
        let _ = writeln!(out, "    INDEX 00 00:00:00");
    }

    for (position, track) in audio_tracks.iter().enumerate() {
        let file_name = &file_names[position];
        let _ = writeln!(out, "FILE \"{file_name}\" WAVE");

        let first_track_in_htoa = export_htoa && position == 0;
        let pregap_appended_to_previous = append_gaps && position > 0 && track.pregap_frames() > 0;

        if first_track_in_htoa || pregap_appended_to_previous {
            // 本 TRACK 的 `TRACK`/`INDEX 00` 已写在上一个 FILE 块末尾
            // （HTOA 文件或上一轨文件），这里只续写 INDEX 01。
            let _ = writeln!(out, "    INDEX 01 00:00:00");
        } else {
            let _ = writeln!(out, "  TRACK {:02} AUDIO", track.number);
            write_track_metadata(&mut out, options.metadata.track(track.number), track);
            let pregap_frames = track.pregap_frames();
            if pregap_frames > 0 {
                // 三个条件合并：
                // - Track 01 的 pregap 没有「上一轨文件」可追加 → 只能 PREGAP；
                // - 真实 HTOA 但未独立导出文件 → HTOA 区间只能用 PREGAP 表达；
                // - DiscardedWithPregap 策略下 gap 未写入文件 → PREGAP 重建静音。
                let htoa_without_file = position == 0 && real_htoa && !export_htoa;
                if position == 0
                    || htoa_without_file
                    || options.gap_policy == GapPolicy::DiscardedWithPregap
                {
                    let _ = writeln!(out, "    PREGAP {}", format_msf(pregap_frames));
                }
            }
            let _ = writeln!(out, "    INDEX 01 00:00:00");
        }

        // EAC 风格：把下一轨的 TRACK + INDEX 00 写在**本 FILE 块末尾**
        // （下一轨的 gap 音频物理上追加在本轨文件尾部）。
        if append_gaps {
            if let Some(next) = audio_tracks.get(position + 1) {
                let pregap = next.pregap_frames();
                if pregap > 0 {
                    // 本轨文件长度 = 音频轨真实长度（下一轨 INDEX 01 − 本轨
                    // INDEX 01；末音频轨到音频区 lead-out，Enhanced CD 不含
                    // 11400 帧 session 间隔）。
                    let file_frames = toc
                        .audio_track_length_frames_by_number(track.number)
                        .unwrap_or(0);
                    let index00_offset = file_frames.saturating_sub(pregap);
                    let _ = writeln!(out, "  TRACK {:02} AUDIO", next.number);
                    write_track_metadata(&mut out, options.metadata.track(next.number), next);
                    let _ = writeln!(out, "    INDEX 00 {}", format_msf(index00_offset));
                }
            }
        }
    }
    if let Some(gap_frames) = data_gap {
        write_session_02(&mut out, toc, &data_tracks, gap_frames);
    }
    Ok(out)
}

/// 把 CUE 文本以 UTF-8（无 BOM）写入文件。
///
/// 注意：调用方负责先删除/覆盖旧文件；本函数原子性不保证（CUE 体积小，失败
/// 重试成本低）。
pub fn write_cue_file(path: &Path, toc: &Toc, options: &CueOptions) -> Result<(), CueError> {
    let text = render_cue(toc, options)?;
    std::fs::write(path, text.as_bytes()).map_err(|error| CueError::Io {
        path: path.display().to_string(),
        message: error.to_string(),
    })
}

/* ======================================================================== */
/* R53：给 flac.exe `--cuesheet` 的净化内部 CUE                             */
/* ======================================================================== */

/// 整轨 FLAC 镜像的音频起点 LBA（镜像第 0 个采样对应的 TOC LBA）。
///
/// - 真实 HTOA：镜像从 Track 01 INDEX 00 开始（保留隐藏轨）；
/// - 否则：镜像从**第一个音频轨**的 INDEX 01 开始（首部数据轨不参与）。
///
/// 与 [`render_single_image`]/[`render_flac_cuesheet`] 的镜像起点口径一致；
/// `HtoaStatus` 与 TOC 不一致（例如 `Real` 但候选区间缺失/帧数不符）时返回
/// `None`（调用方应把它当作非法请求，而不是猜一个起点）。
pub fn flac_image_base_lba(toc: &Toc, htoa: HtoaStatus) -> Option<u32> {
    let first_audio = toc.audio_tracks().next()?;
    if htoa.is_real() {
        let region = toc.htoa_candidate()?;
        if let Some(frames) = htoa.frames() {
            if region.frames != frames {
                return None;
            }
        }
        Some(region.start_lba)
    } else {
        Some(first_audio.start_lba)
    }
}

/// 整轨 FLAC 镜像应有的 CD 帧数（PCM 字节数 = 帧数 × 2352）。
///
/// 音频区非法（[`Toc::audio_leadout_lba`] 为 `None`）或 HTOA 判定不一致时返回
/// `None`。Enhanced CD（尾部数据轨）按音频区 lead-out 计算，不含 11400 帧
/// session 间隔。
pub fn flac_image_total_frames(toc: &Toc, htoa: HtoaStatus) -> Option<u32> {
    let base = flac_image_base_lba(toc, htoa)?;
    toc.audio_leadout_lba()?.checked_sub(base)
}

/// 生成给 `flac.exe --cuesheet` 的**净化内部 CUE** 的选项（R53）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlacCuesheetOptions {
    /// `FILE` 行里写的整轨 FLAC 文件名（flac.exe 会忽略该名字，但 CUE 语法需要；
    /// 文件名不允许引号/控制字符，见 [`CueError::InvalidFileName`]）。
    pub file_name: String,
    /// HTOA 判定结果（决定镜像起点是否包含隐藏轨）。
    pub htoa: HtoaStatus,
    /// 完整 CUE 元数据：只透传 RFC 9639 Type 5 原生支持的字段
    /// （`CATALOG` / 逐轨 `ISRC` / `FLAGS PRE`），TITLE/PERFORMER/REM 不写入。
    pub metadata: CueMetadata,
}

impl FlacCuesheetOptions {
    /// 以 FLAC 文件名创建选项（无 HTOA、无元数据）。
    pub fn new(file_name: impl Into<String>) -> Self {
        Self {
            file_name: file_name.into(),
            htoa: HtoaStatus::NotCandidate,
            metadata: CueMetadata::default(),
        }
    }

    /// 设置 HTOA 判定结果。
    pub fn with_htoa(mut self, htoa: HtoaStatus) -> Self {
        self.htoa = htoa;
        self
    }

    /// 设置完整 CUE 元数据（用于透传 CATALOG/ISRC/FLAGS PRE）。
    pub fn with_metadata(mut self, metadata: CueMetadata) -> Self {
        self.metadata = metadata;
        self
    }
}

/// 内部 CUE 校验统计（[`validate_flac_cuesheet`] 结果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlacCuesheetStats {
    /// 音频轨数量。
    pub tracks: usize,
    /// 全部 INDEX 行数量（含 INDEX 00/01）。
    pub indices: usize,
}

/// 生成给 `flac.exe --cuesheet` 的净化内部 CUE（UTF-8 无 BOM，LF 结尾）。
///
/// ## 为什么不能直接把完整 CUE 交给 flac
///
/// `flac.exe --cuesheet` **拒绝**含 `PREGAP`/`POSTGAP` 指令或非音频轨的 CUE
/// （RFC 9639 §8.7 的 Type 5 `CUESHEET` block 保存 CATALOG/lead-out/ISRC/
/// `FLAGS PRE`/INDEX 采样偏移，不保存 TITLE/PERFORMER/REM）。因此本函数
/// **按构造**只输出 `CATALOG`（可选）+ `FILE` + `TRACK nn AUDIO` +
/// `ISRC`/`FLAGS PRE`（可选）+ `INDEX`：
///
/// - 无 `REM`/`TITLE`/`PERFORMER`/`PREGAP`/`POSTGAP`；
/// - `CATALOG` 是 disc-level 指令，只出现在 `FILE` 之前；`ISRC`/`FLAGS PRE`
///   只在 `TRACK` 内（与 `flac.exe` 的 CUE 解析器一致）；
/// - 只含音频轨（数据轨不参与音频镜像）；
/// - 所有 INDEX 偏移相对**整轨镜像起点**（[`flac_image_base_lba`]），落在
///   `[0, 镜像帧数)` 内（[`flac_image_total_frames`]）。
///
/// 完整 CUE（含中文 TITLE/PERFORMER/REM）仍由 [`render_cue`] 生成并保留为外部
/// `.cue` 文件，同时用 `--tag-from-file=CUESHEET=<完整 CUE>` 写进 Vorbis
/// Comment（双写策略）：Type 5 block 管精确 seek，CUESHEET 标签管元数据展示。
///
/// 生成的文本应再用 [`validate_flac_cuesheet`] 校验（编码器会自动做）；也可用于
/// 校验外部 CUE 是否会被 flac 接受。
pub fn render_flac_cuesheet(toc: &Toc, options: &FlacCuesheetOptions) -> Result<String, CueError> {
    let audio_tracks: Vec<&Track> = toc.audio_tracks().collect();
    if audio_tracks.is_empty() {
        return Err(CueError::NoAudioTracks);
    }
    if toc.audio_leadout_lba().is_none() {
        return Err(CueError::InvalidAudioRegion);
    }
    // HTOA 判定必须与 TOC 的 INDEX 00 区间一致（与 render_cue 同一口径）。
    if let Some(frames) = options.htoa.frames() {
        match toc.htoa_candidate() {
            Some(region) if region.frames == frames => {}
            _ => return Err(CueError::InvalidHtoa { frames }),
        }
    }
    ensure_audio_region_is_contiguous(toc)?;
    validate_file_name(0, &options.file_name)?;

    let base_lba = flac_image_base_lba(toc, options.htoa).ok_or(CueError::InvalidAudioRegion)?;
    let total_frames =
        flac_image_total_frames(toc, options.htoa).ok_or(CueError::InvalidAudioRegion)?;

    validate_metadata(&options.metadata)?;
    let mut out = String::new();
    // CATALOG 是碟级命令，必须出现在 FILE 之前。
    if let Some(catalog) = &options.metadata.catalog {
        let _ = writeln!(out, "CATALOG {}", catalog.trim());
    }
    let _ = writeln!(out, "FILE \"{}\" WAVE", options.file_name);
    for track in audio_tracks {
        let _ = writeln!(out, "  TRACK {:02} AUDIO", track.number);
        // Type 5 CUESHEET 原生保存 ISRC 与 FLAGS PRE（pre-emphasis），透传不丢信息。
        // flac.exe 的 CUE 解析器只接受 `FLAGS PRE`（DCP/4CH 会被拒绝），因此嵌入
        // cuesheet 只写 PRE；完整的外部 `.cue` 才写合并后的 PRE/DCP/4CH。
        if let Some(cue_track) = options.metadata.track(track.number) {
            if let Some(isrc) = cue_track
                .isrc
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let _ = writeln!(out, "    ISRC {}", isrc.to_ascii_uppercase());
            }
        }
        let pre_emphasis = track.has_pre_emphasis()
            || options
                .metadata
                .track(track.number)
                .is_some_and(|cue_track| cue_track.pre_emphasis);
        if pre_emphasis {
            let _ = writeln!(out, "    FLAGS PRE");
        }
        if let Some(region) = track.index00_region() {
            if region.start_lba >= base_lba {
                let offset = region.start_lba - base_lba;
                if offset >= total_frames {
                    return Err(CueError::CuesheetBadIndex {
                        track: track.number,
                        detail: "INDEX 00 超出镜像帧数",
                    });
                }
                let _ = writeln!(out, "    INDEX 00 {}", format_msf(offset));
            }
        }
        let offset = track
            .start_lba
            .checked_sub(base_lba)
            .ok_or(CueError::CuesheetBadIndex {
                track: track.number,
                detail: "INDEX 01 早于镜像起点",
            })?;
        if offset >= total_frames {
            return Err(CueError::CuesheetBadIndex {
                track: track.number,
                detail: "INDEX 01 超出镜像帧数",
            });
        }
        let _ = writeln!(out, "    INDEX 01 {}", format_msf(offset));
    }
    Ok(out)
}

/// 校验一份 CUE 是否能安全交给 `flac.exe --cuesheet`，并检查所有 INDEX 偏移
/// 都落在 `[0, total_frames)` 内（`total_frames` = 整轨镜像帧数）。
///
/// 规则（R53）：
/// - 拒绝 `PREGAP`/`POSTGAP` 与任何非 `AUDIO` 轨（[`CueError::CuesheetUnsupported`]）；
/// - 只接受 `FILE`/`TRACK`/`INDEX` 与无副作用的元数据指令（`REM`/`TITLE`/
///   `PERFORMER`/`SONGWRITER`/`CATALOG`/`ISRC`/`FLAGS`）；
/// - 每轨必须恰好有 1 个 `INDEX 01`，INDEX 编号递增、偏移整体严格递增、
///   首个 INDEX 从 0 开始（镜像从采样 0 起）；
/// - 所有 INDEX 偏移 `< total_frames`；偏移必须落在 CD 帧边界（由
///   [`parse_msf`] 的 `MM:SS:FF` 语法保证）。
///
/// 本函数是**防御性**校验：编码器在生成内部 CUE 后会立即调用它；也可用于未来
/// 「校验用户手改的 CUE」。不改写文本。
pub fn validate_flac_cuesheet(
    text: &str,
    total_frames: u32,
) -> Result<FlacCuesheetStats, CueError> {
    let mut tracks = 0usize;
    let mut indices = 0usize;
    let mut file_lines = 0usize;
    let mut current_track: Option<u8> = None;
    let mut current_has_index01 = false;
    let mut current_index_number: Option<u8> = None;
    let mut last_offset: Option<u32> = None;
    let mut first_index_seen = false;
    let mut file_seen_before_track = false;
    let mut last_track_number: Option<u8> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let directive = parts
            .next()
            .map(|token| token.to_ascii_uppercase())
            .unwrap_or_default();
        match directive.as_str() {
            "REM" | "TITLE" | "PERFORMER" | "SONGWRITER" => {
                // 标题/艺术家/备注：专辑级（FILE 之前）与逐轨级（TRACK 内）都合法，
                // 且 flac 的 CUESHEET block 不保存它们，对校验无副作用。
                continue;
            }
            "CATALOG" => {
                // disc-level 指令：CUE 规范/flac.exe 都要求出现在 FILE 之前。
                if file_lines != 0 || current_track.is_some() {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "CATALOG 必须出现在 FILE 之前（disc-level 指令）",
                    });
                }
                continue;
            }
            "ISRC" | "FLAGS" => {
                // 逐轨指令：必须落在某个 TRACK 内（出现在 TRACK 前 flac.exe 会拒绝）。
                if current_track.is_none() {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "ISRC/FLAGS 必须出现在 TRACK 之后",
                    });
                }
                continue;
            }
            "FILE" => {
                // FILE 必须**恰好一次**且出现在首个 TRACK 之前（flac.exe 的 CUE
                // 解析器要求单文件镜像；缺 FILE/多 FILE/位置错误都会被拒绝）。
                if current_track.is_some() {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "FILE 必须出现在首个 TRACK 之前",
                    });
                }
                file_lines += 1;
                if file_lines > 1 {
                    return Err(CueError::CuesheetUnsupported {
                        line: line.to_string(),
                    });
                }
                let rest = line
                    .split_once(char::is_whitespace)
                    .map(|(_, rest)| rest.trim())
                    .unwrap_or_default();
                // 严格语法：`FILE "<非空文件名>" WAVE`（引号外只允许「空白 + WAVE」）。
                // 不能用 `matches('"').count()==2` 之类宽松判断，否则空文件名、
                // 中间夹垃圾、引号后缺空白都会被误判合法。
                let malformed = || CueError::CuesheetMalformed {
                    line: line.to_string(),
                    detail: "FILE 行必须是 `FILE \"<文件名>\" WAVE`",
                };
                let Some(after_quote) = rest.strip_prefix('"') else {
                    return Err(malformed());
                };
                let Some((name, tail)) = after_quote.split_once('"') else {
                    return Err(malformed());
                };
                if name.trim().is_empty() {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "FILE 文件名不能为空",
                    });
                }
                if !tail.starts_with(|ch: char| ch.is_whitespace())
                    || !tail.trim().eq_ignore_ascii_case("WAVE")
                {
                    return Err(malformed());
                }
                file_seen_before_track = true;
                continue;
            }
            "PREGAP" | "POSTGAP" => {
                return Err(CueError::CuesheetUnsupported {
                    line: line.to_string(),
                });
            }
            "TRACK" => {
                if !file_seen_before_track {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "TRACK 之前缺少 FILE 行",
                    });
                }
                if current_track.is_some() && !current_has_index01 {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "上一轨缺少 INDEX 01",
                    });
                }
                let number_text = parts.next().ok_or_else(|| CueError::CuesheetMalformed {
                    line: line.to_string(),
                    detail: "TRACK 缺少轨道号",
                })?;
                let number: u8 = number_text
                    .parse()
                    .map_err(|_| CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "TRACK 轨道号非法",
                    })?;
                if !(1..=99).contains(&number) {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "TRACK 轨道号必须是 01..=99",
                    });
                }
                if let Some(previous) = last_track_number {
                    if number <= previous {
                        return Err(CueError::CuesheetMalformed {
                            line: line.to_string(),
                            detail: "TRACK 轨道号必须严格递增",
                        });
                    }
                }
                let mode = parts
                    .next()
                    .map(|token| token.to_ascii_uppercase())
                    .unwrap_or_default();
                if mode != "AUDIO" {
                    return Err(CueError::CuesheetUnsupported {
                        line: line.to_string(),
                    });
                }
                if parts.next().is_some() {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "TRACK 行尾有多余参数",
                    });
                }
                last_track_number = Some(number);
                current_track = Some(number);
                current_has_index01 = false;
                current_index_number = None;
                tracks += 1;
                continue;
            }
            "INDEX" => {
                let Some(track) = current_track else {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "INDEX 出现在任何 TRACK 之前",
                    });
                };
                let number_text = parts.next().ok_or_else(|| CueError::CuesheetMalformed {
                    line: line.to_string(),
                    detail: "INDEX 缺少编号",
                })?;
                let index_number: u8 =
                    number_text
                        .parse()
                        .map_err(|_| CueError::CuesheetMalformed {
                            line: line.to_string(),
                            detail: "INDEX 编号非法",
                        })?;
                if index_number > 99 {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "INDEX 编号必须是 00..=99",
                    });
                }
                if let Some(previous) = current_index_number {
                    if index_number <= previous {
                        return Err(CueError::CuesheetMalformed {
                            line: line.to_string(),
                            detail: "同一轨内 INDEX 编号必须递增",
                        });
                    }
                } else if index_number > 1 {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "每轨首个 INDEX 必须是 00 或 01",
                    });
                }
                let time_text = parts.next().ok_or_else(|| CueError::CuesheetMalformed {
                    line: line.to_string(),
                    detail: "INDEX 缺少偏移时间",
                })?;
                let offset = parse_msf(time_text).ok_or_else(|| CueError::CuesheetMalformed {
                    line: line.to_string(),
                    detail: "INDEX 偏移不是合法 MM:SS:FF",
                })?;
                if parts.next().is_some() {
                    return Err(CueError::CuesheetMalformed {
                        line: line.to_string(),
                        detail: "INDEX 行尾有多余参数",
                    });
                }
                if offset >= total_frames {
                    return Err(CueError::CuesheetBadIndex {
                        track,
                        detail: "INDEX 偏移超出镜像帧数",
                    });
                }
                if !first_index_seen {
                    if offset != 0 {
                        return Err(CueError::CuesheetBadIndex {
                            track,
                            detail: "镜像必须从第 0 帧开始（首个 INDEX 应为 00:00:00）",
                        });
                    }
                    first_index_seen = true;
                }
                if let Some(previous) = last_offset {
                    if offset <= previous {
                        return Err(CueError::CuesheetBadIndex {
                            track,
                            detail: "INDEX 偏移必须整体严格递增",
                        });
                    }
                }
                last_offset = Some(offset);
                current_index_number = Some(index_number);
                if index_number == 1 {
                    current_has_index01 = true;
                }
                indices += 1;
                continue;
            }
            _ => {
                return Err(CueError::CuesheetMalformed {
                    line: line.to_string(),
                    detail: "内部 CUE 只允许 FILE/TRACK/INDEX（REM 等元数据指令会被忽略）",
                });
            }
        }
    }

    if file_lines != 1 {
        return Err(CueError::CuesheetMalformed {
            line: String::new(),
            detail: "内部 CUE 必须恰好有 1 条 FILE 行",
        });
    }
    if tracks == 0 {
        return Err(CueError::CuesheetMalformed {
            line: String::new(),
            detail: "内部 CUE 没有任何音频轨",
        });
    }
    if current_track.is_some() && !current_has_index01 {
        return Err(CueError::CuesheetMalformed {
            line: String::new(),
            detail: "最后一轨缺少 INDEX 01",
        });
    }
    if !first_index_seen {
        return Err(CueError::CuesheetMalformed {
            line: String::new(),
            detail: "内部 CUE 没有任何 INDEX",
        });
    }
    Ok(FlacCuesheetStats { tracks, indices })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::toc::{Toc, TrackKind};

    fn htoa_region_pcm(frames: u32, silent: bool) -> Vec<u8> {
        let bytes = frames as usize * BYTES_PER_SECTOR as usize;
        if silent {
            vec![0u8; bytes]
        } else {
            vec![0x11u8; bytes]
        }
    }

    fn toc_plain() -> Toc {
        Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, Some(14_900)),
                (30_000, TrackKind::Audio, None),
            ],
            45_000,
        )
        .unwrap()
    }

    fn toc_htoa() -> Toc {
        Toc::from_layout(
            &[
                (200, TrackKind::Audio, Some(0)),
                (20_000, TrackKind::Audio, None),
            ],
            40_000,
        )
        .unwrap()
    }

    fn sample_metadata() -> CueMetadata {
        CueMetadata {
            catalog: Some("0602517642256".to_string()),
            cddb_id: Some(0xB90C_650D),
            mb_discid: Some("KnpGsLhvH.lPrNc1PBL21lb9Bg4-".to_string()),
            album_performer: Some("Bloc Party".to_string()),
            album_title: Some("Silent Alarm".to_string()),
            genre: None,
            date: None,
            tracks: vec![
                CueTrackMetadata {
                    number: 1,
                    title: Some("Like Eating Glass".to_string()),
                    performer: None,
                    isrc: Some("USUM70839873".to_string()),
                    pre_emphasis: false,
                },
                CueTrackMetadata {
                    number: 2,
                    title: Some("Helicopter".to_string()),
                    performer: Some("Bloc Party".to_string()),
                    isrc: None,
                    pre_emphasis: true,
                },
                CueTrackMetadata {
                    number: 3,
                    title: Some("Positive Tension".to_string()),
                    performer: None,
                    isrc: None,
                    pre_emphasis: false,
                },
            ],
        }
    }

    #[test]
    fn renders_single_image_cue_exactly() {
        let toc = toc_plain();
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "Silent Alarm.flac".to_string(),
        })
        .with_metadata(sample_metadata())
        .with_comment("Blushift 0.1.0");

        let expected = "\
REM COMMENT \"Blushift 0.1.0\"
REM DISCID B90C650D
REM MUSICBRAINZ_DISCID KnpGsLhvH.lPrNc1PBL21lb9Bg4-
CATALOG 0602517642256
PERFORMER \"Bloc Party\"
TITLE \"Silent Alarm\"
FILE \"Silent Alarm.flac\" WAVE
  TRACK 01 AUDIO
    TITLE \"Like Eating Glass\"
    ISRC USUM70839873
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE \"Helicopter\"
    PERFORMER \"Bloc Party\"
    FLAGS PRE
    INDEX 00 03:18:50
    INDEX 01 03:20:00
  TRACK 03 AUDIO
    TITLE \"Positive Tension\"
    INDEX 01 06:40:00
";
        assert_eq!(render_cue(&toc, &options).unwrap(), expected);
        assert!(!expected.starts_with('\u{feff}'));
        // 末尾只有一个换行（不再多出一个空行）
        assert!(expected.ends_with("INDEX 01 06:40:00\n"));
        assert!(!expected.ends_with("\n\n"));
    }

    #[test]
    fn renders_single_image_with_real_htoa() {
        let toc = toc_htoa();
        let htoa = classify_htoa(&toc, Some(&htoa_region_pcm(200, false)));
        assert_eq!(htoa, HtoaStatus::Real { frames: 200 });
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_htoa(htoa);

        let expected = "\
FILE \"image.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:50
  TRACK 02 AUDIO
    INDEX 01 04:26:50
";
        assert_eq!(render_cue(&toc, &options).unwrap(), expected);
    }

    #[test]
    fn renders_single_image_with_track01_short_pregap_as_pregap() {
        // Track 01 有 150 帧标准 pregap（以 PCM 判定的调用方会看到候选区间，但
        // 未确认为真实 HTOA）：镜像从 INDEX 01 开始，pregap 不在镜像里 → PREGAP。
        let toc = Toc::from_layout(
            &[
                (150, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        });
        let cue = render_cue(&toc, &options).unwrap();
        assert_eq!(
            cue,
            "\
FILE \"image.flac\" WAVE
  TRACK 01 AUDIO
    PREGAP 00:02:00
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 03:18:00
"
        );
    }

    #[test]
    fn renders_single_image_with_normalized_track01_pregap() {
        // Major ② 回归：TOC 未显式提供 Track 01 的 INDEX 00（Windows READ TOC
        // 常态），但 start_lba = 150 → Toc::new 归一化为 [0,150) pregap，CUE
        // 必须写 PREGAP，否则重建 TOC 整体前移 2 秒。
        let toc = Toc::from_starts(&[150, 15_000], 30_000).unwrap();
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        });
        let cue = render_cue(&toc, &options).unwrap();
        assert_eq!(
            cue,
            "\
FILE \"image.flac\" WAVE
  TRACK 01 AUDIO
    PREGAP 00:02:00
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 03:18:00
"
        );

        // 分轨布局同样必须保留 Track 01 PREGAP（无法追加到上一轨文件）。
        let split = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec!["01.flac".to_string(), "02.flac".to_string()],
        });
        let cue = render_cue(&toc, &split).unwrap();
        assert!(cue.contains("  TRACK 01 AUDIO\n    PREGAP 00:02:00\n    INDEX 01 00:00:00\n"));
    }

    #[test]
    fn renders_real_htoa_without_explicit_index00() {
        // 同一归一化语义下，HTOA 盘（Track01 start = 15220、无显式 INDEX 00）
        // 也必须能判定并输出隐藏轨：镜像从 LBA 0 开始、INDEX 00 00:00:00。
        let toc = Toc::from_starts(&[15_220, 34_869], 243_216).unwrap();
        let htoa = classify_htoa(&toc, Some(&htoa_region_pcm(15_220, false)));
        assert_eq!(htoa, HtoaStatus::Real { frames: 15_220 });
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_htoa(htoa);
        let cue = render_cue(&toc, &options).unwrap();
        assert_eq!(
            cue,
            "\
FILE \"image.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 00 00:00:00
    INDEX 01 03:22:70
  TRACK 02 AUDIO
    INDEX 01 07:44:69
"
        );
    }

    #[test]
    fn comment_is_trimmed_and_empty_comment_is_omitted() {
        let toc = toc_plain();
        let comment = |value: &str| {
            CueOptions::new(CueLayout::SingleImage {
                file_name: "image.flac".to_string(),
            })
            .with_comment(value)
        };
        // trim 后输出（不再带前后空白）
        let cue = render_cue(&toc, &comment("  Blushift 0.1.0  ")).unwrap();
        assert!(cue.starts_with("REM COMMENT \"Blushift 0.1.0\"\n"));
        // 空白 / 空串 / 换行 → 不输出 REM COMMENT（与专辑标题等一致）
        for blank in ["", "   ", "\n"] {
            let cue = render_cue(&toc, &comment(blank)).unwrap();
            assert!(
                !cue.contains("REM COMMENT"),
                "{blank:?} 不应生成 REM COMMENT"
            );
        }
    }

    #[test]
    fn renders_single_image_with_track01_silent_pregap_as_pregap() {
        // >150 帧但判定为 SilentPregap（不是 HTOA）：镜像不含该区间 → PREGAP。
        let toc = Toc::from_layout(
            &[
                (500, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        let htoa = classify_htoa(&toc, Some(&htoa_region_pcm(500, true)));
        assert_eq!(htoa, HtoaStatus::SilentPregap { frames: 500 });
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_htoa(htoa);
        let cue = render_cue(&toc, &options).unwrap();
        assert!(cue.contains("    PREGAP 00:06:50\n"));
        assert!(cue.contains("    INDEX 01 00:00:00\n"));
    }

    #[test]
    fn single_image_mixed_mode_leading_data_track_uses_first_audio_base() {
        // 首部数据轨（Track 01 DATA，start 0）+ 音频 Track 02/03：
        // 镜像从第一个音频轨 INDEX 01 开始，时间戳相对它计算（不是数据轨长度）。
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Data, None),
                (10_000, TrackKind::Audio, None),
                (20_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        });
        let cue = render_cue(&toc, &options).unwrap();
        assert_eq!(
            cue,
            "\
FILE \"image.flac\" WAVE
  TRACK 02 AUDIO
    INDEX 01 00:00:00
  TRACK 03 AUDIO
    INDEX 01 02:13:25
"
        );
    }

    /// 返回所有非 `AUDIO` 的 `TRACK` 行（外部 CUE 必须为空：数据轨只写 REM）。
    fn non_audio_track_lines(cue: &str) -> Vec<&str> {
        cue.lines()
            .filter(|line| {
                let trimmed = line.trim_start();
                trimmed.starts_with("TRACK ") && !trimmed.ends_with(" AUDIO")
            })
            .collect()
    }

    #[test]
    fn single_image_enhanced_cd_records_second_session_as_rem_metadata() {
        // 尾部数据轨（CD-Extra）：外部 CUE 只写音频 TRACK；第二 session 的
        // lead-out / data START / 动态 PREGAP 用 REM 记录，避免无 FILE 的
        // `TRACK 03 MODE2/2352` 继承音频 FILE 后被解析器拒绝。
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, None),
                (45_000, TrackKind::Data, None),
            ],
            50_000,
        )
        .unwrap()
        .with_audio_leadout_override(33_600)
        .unwrap();
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        });
        let cue = render_cue(&toc, &options).unwrap();
        assert!(
            cue.starts_with("REM SESSION 01\nFILE \"image.flac\" WAVE\n"),
            "{cue}"
        );
        assert!(cue.contains("  TRACK 01 AUDIO"));
        assert!(cue.contains("  TRACK 02 AUDIO"));
        assert!(cue.contains("    INDEX 01 03:20:00\n"));
        // 音频 lead-out = 45000 - 11400 = 33600（07:28:00）；数据轨起点 45000
        // （10:00:00），两者相差正好 02:32:00。
        assert!(
            cue.contains(
                "REM SESSION 02\nREM LEAD-OUT 11:06:50\nREM DATA TRACK 03 MODE2/2352 START 10:00:00 PREGAP 02:32:00\n"
            ),
            "{cue}"
        );
        // 数据轨不得写成非 AUDIO 的 TRACK，也不得多引用一个不存在的 FILE。
        assert!(non_audio_track_lines(&cue).is_empty(), "{cue}");
        assert!(!cue.contains("TRACK 03 AUDIO"), "{cue}");
        assert_eq!(cue.matches("FILE ").count(), 1, "{cue}");
    }

    #[test]
    fn split_tracks_enhanced_cd_records_session_gap_without_data_file() {
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, None),
                (45_000, TrackKind::Data, None),
            ],
            50_000,
        )
        .unwrap()
        .with_audio_leadout_override(33_600)
        .unwrap();
        let options = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec!["01.flac".to_string(), "02.flac".to_string()],
        });
        let cue = render_cue(&toc, &options).unwrap();
        assert!(cue.starts_with("REM SESSION 01\n"), "{cue}");
        assert!(
            cue.contains(
                "REM SESSION 02\nREM LEAD-OUT 11:06:50\nREM DATA TRACK 03 MODE2/2352 START 10:00:00 PREGAP 02:32:00\n"
            ),
            "{cue}"
        );
        // 分轨布局没有任何数据文件：仍只引用调用方实际输出的两个音频文件，
        // 且不存在挂到音频 FILE 上的孤儿数据 TRACK。
        assert!(non_audio_track_lines(&cue).is_empty(), "{cue}");
        assert_eq!(cue.matches("FILE ").count(), 2, "{cue}");
        assert!(!cue.contains("MODE2/2352\nFILE"), "{cue}");
    }

    #[test]
    fn split_tracks_cd_extra_uses_dynamic_pregap_from_audio_leadout_override() {
        // Session 1 `0xA2` 精确音频 lead-out = 33100：数据轨 45000 之前是
        // 11900 帧（02:38:50），不是固定 11400 帧（02:32:00）。
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, None),
                (45_000, TrackKind::Data, None),
            ],
            50_000,
        )
        .unwrap()
        .with_audio_leadout_override(33_100)
        .unwrap();
        assert_eq!(toc.audio_leadout_lba(), Some(33_100));
        let options = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec!["01.flac".to_string(), "02.flac".to_string()],
        });
        let cue = render_cue(&toc, &options).unwrap();
        assert!(cue.starts_with("REM SESSION 01\n"), "{cue}");
        assert!(
            cue.contains(
                "REM SESSION 02\nREM LEAD-OUT 11:06:50\nREM DATA TRACK 03 MODE2/2352 START 10:00:00 PREGAP 02:38:50\n"
            ),
            "PREGAP 必须来自 data.start - audio_leadout：{cue}"
        );
        // 不得再硬编码 11400 帧（02:32:00）。
        assert!(!cue.contains("PREGAP 02:32:00"), "{cue}");
        assert!(non_audio_track_lines(&cue).is_empty(), "{cue}");
        assert_eq!(cue.matches("FILE ").count(), 2, "{cue}");
    }

    #[test]
    fn single_session_mixed_disc_records_data_track_without_session_or_pregap() {
        // Full TOC 确认数据轨紧接音频区（override == data.start）→ gap == 0：
        // 这不是 CD-Extra 第二 session，不得写 SESSION 02 / PREGAP。
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, None),
                (30_000, TrackKind::Data, None),
            ],
            40_000,
        )
        .unwrap()
        .with_audio_leadout_override(30_000)
        .unwrap();
        assert_eq!(toc.audio_leadout_lba(), Some(30_000));
        let options = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec!["01.flac".to_string(), "02.flac".to_string()],
        });
        let cue = render_cue(&toc, &options).unwrap();
        assert!(!cue.contains("REM SESSION"), "{cue}");
        assert!(!cue.contains("PREGAP"), "{cue}");
        assert!(
            cue.contains(
                "REM LEAD-OUT 08:53:25\nREM DATA TRACK 03 MODE2/2352 START 06:40:00\n"
            ),
            "{cue}"
        );
        assert!(non_audio_track_lines(&cue).is_empty(), "{cue}");
        assert_eq!(cue.matches("FILE ").count(), 2, "{cue}");
    }

    #[test]
    fn middle_data_track_is_rejected_for_audio_only_layouts() {
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Data, None),
                (30_000, TrackKind::Audio, None),
            ],
            45_000,
        )
        .unwrap();
        let single = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        });
        assert_eq!(
            render_cue(&toc, &single),
            Err(CueError::DataTrackInAudioRegion { track: 2 })
        );
        let split = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec!["01.flac".to_string(), "02.flac".to_string()],
        });
        assert_eq!(
            render_cue(&toc, &split),
            Err(CueError::DataTrackInAudioRegion { track: 2 })
        );
    }

    #[test]
    fn invalid_audio_region_is_rejected_for_both_layouts() {
        // 防拷盘/短间距尾部数据轨：audio(0) / audio(50_000) / data(51_000)。
        // 51_000 − 11_400 = 39_600 <= 50_000 → `audio_leadout_lba()` 为 None
        // （toc.rs 契约：cue / log / CTDB 都不得把它当合法音频区继续用）。
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (50_000, TrackKind::Audio, None),
                (51_000, TrackKind::Data, None),
            ],
            60_000,
        )
        .unwrap();
        assert_eq!(toc.audio_leadout_lba(), None);
        // 若没有该检查，下面两种布局都会返回 Ok 并照常输出 TRACK 02 AUDIO。
        let single = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        });
        assert_eq!(render_cue(&toc, &single), Err(CueError::InvalidAudioRegion));
        let split = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec!["01.flac".to_string(), "02.flac".to_string()],
        });
        assert_eq!(render_cue(&toc, &split), Err(CueError::InvalidAudioRegion));
        // 文案给出原因，且不得提示「改用分轨」（分轨同样被拒）。
        let message = CueError::InvalidAudioRegion.to_string();
        assert!(message.contains("音频区非法"), "{message}");
        assert!(!message.contains("分轨"), "{message}");
    }

    #[test]
    fn data_track_in_audio_region_message_does_not_suggest_split_layout() {
        // 分轨布局同样返回该错误（见 middle_data_track_is_rejected_for_audio_only_layouts），
        // 因此文案不能引导用户「改用分轨」重试；应提示保留完整 TOC。
        let message = CueError::DataTrackInAudioRegion { track: 2 }.to_string();
        assert!(message.contains("数据轨 2"), "{message}");
        assert!(message.contains("保留完整 TOC"), "{message}");
        assert!(!message.contains("改用分轨"), "{message}");
    }

    #[test]
    fn renders_split_tracks_with_real_htoa_separate_file() {
        let toc = toc_htoa();
        let htoa = classify_htoa(&toc, Some(&htoa_region_pcm(200, false)));
        let options = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec!["01 - One.flac".to_string(), "02 - Two.flac".to_string()],
        })
        .with_htoa(htoa);

        let cue = render_cue(&toc, &options).unwrap();
        let expected = "\
FILE \"00 - HTOA.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 00 00:00:00
FILE \"01 - One.flac\" WAVE
    INDEX 01 00:00:00
FILE \"02 - Two.flac\" WAVE
  TRACK 02 AUDIO
    INDEX 01 00:00:00
";
        assert_eq!(cue, expected);
        // 真实 HTOA 才单独输出；不进入 AR 轨列表（CUE 里没有 TRACK 00）
        assert!(cue.contains("00 - HTOA.flac"));
        assert!(!cue.contains("TRACK 00"));
    }

    #[test]
    fn renders_split_tracks_with_pregap_reconstruction() {
        let toc = toc_plain();
        let options = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec![
                "01 - One.flac".to_string(),
                "02 - Two.flac".to_string(),
                "03 - Three.flac".to_string(),
            ],
        })
        .with_gap_policy(GapPolicy::DiscardedWithPregap);

        let expected = "\
FILE \"01 - One.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
FILE \"02 - Two.flac\" WAVE
  TRACK 02 AUDIO
    PREGAP 00:01:25
    INDEX 01 00:00:00
FILE \"03 - Three.flac\" WAVE
  TRACK 03 AUDIO
    INDEX 01 00:00:00
";
        assert_eq!(render_cue(&toc, &options).unwrap(), expected);
    }

    #[test]
    fn split_tracks_discarded_policy_keeps_track01_pregap() {
        // Track 01 pregap 在 DiscardedWithPregap 下也必须写 PREGAP（旧实现只写
        // track.number > 1 的轨，Track 01 的 pregap 静默丢失）。
        let toc = Toc::from_layout(
            &[
                (150, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        let options = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec!["01.flac".to_string(), "02.flac".to_string()],
        })
        .with_gap_policy(GapPolicy::DiscardedWithPregap);
        let cue = render_cue(&toc, &options).unwrap();
        assert!(cue.contains("  TRACK 01 AUDIO\n    PREGAP 00:02:00\n    INDEX 01 00:00:00\n"));
    }

    #[test]
    fn split_tracks_append_gap_emits_eac_style_index00() {
        // Major ⑤：AppendedToPrevious 必须把下一轨的 TRACK + INDEX 00 写在
        // 上一轨 FILE 块末尾（gap 音频追加在上一轨文件尾部），新 FILE 块只写
        // INDEX 01 00:00:00；旧实现完全丢弃 INDEX 00。
        let toc = toc_plain();
        let options = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec![
                "01 - One.flac".to_string(),
                "02 - Two.flac".to_string(),
                "03 - Three.flac".to_string(),
            ],
        });
        let cue = render_cue(&toc, &options).unwrap();
        let expected = "\
FILE \"01 - One.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 03:18:50
FILE \"02 - Two.flac\" WAVE
    INDEX 01 00:00:00
FILE \"03 - Three.flac\" WAVE
  TRACK 03 AUDIO
    INDEX 01 00:00:00
";
        assert_eq!(cue, expected);
        assert!(!cue.contains("PREGAP"));
        assert_eq!(cue.matches("INDEX 00").count(), 1);
        assert_eq!(cue.matches("INDEX 01 00:00:00").count(), 3);
    }

    #[test]
    fn split_tracks_append_gap_keeps_track01_pregap_as_pregap() {
        // Track 01 的 pregap 没有「上一轨文件」可追加 → 用 PREGAP 表达。
        let toc = Toc::from_layout(
            &[
                (150, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, Some(14_900)),
            ],
            30_000,
        )
        .unwrap();
        let options = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec!["01.flac".to_string(), "02.flac".to_string()],
        });
        let cue = render_cue(&toc, &options).unwrap();
        assert!(cue.contains("  TRACK 01 AUDIO\n    PREGAP 00:02:00\n    INDEX 01 00:00:00\n"));
        // Track 02 的 100 帧 gap 追加到第 1 个文件尾部：
        // 文件长 = 15000-150 = 14850，INDEX 00 = 14850-100 = 14750 帧 = 03:16:50。
        assert!(cue.contains("  TRACK 02 AUDIO\n    INDEX 00 03:16:50\n"));
        assert!(cue.contains("FILE \"02.flac\" WAVE\n    INDEX 01 00:00:00\n"));
    }

    #[test]
    fn classify_htoa_threshold_and_silence_rules() {
        // Track 01 从 LBA 0 开始、无 INDEX 00 → NotCandidate（长度为 0）。
        let plain = Toc::from_starts(&[0, 15_000], 30_000).unwrap();
        assert_eq!(classify_htoa(&plain, None), HtoaStatus::NotCandidate);

        // 标准 150 帧 pregap 不是 HTOA 候选。非静音/静音/无 PCM
        // 一律 NotCandidate，不得误判为 Real / SilentPregap / Unverified。
        let exactly_150 = Toc::from_layout(
            &[
                (150, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        for pcm in [
            Some(htoa_region_pcm(150, false)),
            Some(htoa_region_pcm(150, true)),
            None,
        ] {
            assert_eq!(
                classify_htoa(&exactly_150, pcm.as_deref()),
                HtoaStatus::NotCandidate,
                "150 帧标准 pregap 不得成为 HTOA 候选"
            );
        }

        // 33 帧短 pregap 同样不是候选。
        let short = Toc::from_layout(
            &[
                (33, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        assert_eq!(
            classify_htoa(&short, Some(&htoa_region_pcm(33, false))),
            HtoaStatus::NotCandidate
        );

        // 151 帧（严格 > 150）非静音 → Real。
        let just_over = Toc::from_layout(
            &[
                (151, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        assert_eq!(
            classify_htoa(&just_over, Some(&htoa_region_pcm(151, false))),
            HtoaStatus::Real { frames: 151 }
        );

        // > 150 帧但全静音 → SilentPregap
        let long = Toc::from_layout(
            &[
                (500, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        assert_eq!(
            classify_htoa(&long, Some(&htoa_region_pcm(500, true))),
            HtoaStatus::SilentPregap { frames: 500 }
        );
        // > 150 帧且非静音 → Real
        let status = classify_htoa(&long, Some(&htoa_region_pcm(500, false)));
        assert_eq!(status, HtoaStatus::Real { frames: 500 });
        assert!(status.is_real());
        assert_eq!(status.frames(), Some(500));

        // 没有 PCM / PCM 长度不符 → Unverified（不能当真实 HTOA）
        assert_eq!(
            classify_htoa(&long, None),
            HtoaStatus::Unverified { frames: 500 }
        );
        assert_eq!(
            classify_htoa(&long, Some(&[0u8; 100])),
            HtoaStatus::Unverified { frames: 500 }
        );
    }

    #[test]
    fn standard_150_frame_pregap_with_nonzero_sample_is_not_htoa() {
        // 显式回归：150 帧 pregap 里哪怕出现一个非零字节（dither/DC）也不得
        // 触发 Real —— 阈值是 INDEX 00 长度 > 150 帧。
        let toc_150 = Toc::from_layout(
            &[
                (150, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        let mut pcm = vec![0u8; 150 * BYTES_PER_SECTOR as usize];
        pcm[0] = 0x01;
        assert!(!is_silent_pcm(&pcm));
        let status = classify_htoa(&toc_150, Some(&pcm));
        assert_eq!(status, HtoaStatus::NotCandidate);
        assert!(!status.is_real(), "150 帧 pregap 永远不是真实 HTOA");

        // 151 帧、同样的非零样本 → Real（严格大于 150 才是候选）。
        let toc_151 = Toc::from_layout(
            &[
                (151, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        let mut pcm_151 = vec![0u8; 151 * BYTES_PER_SECTOR as usize];
        pcm_151[0] = 0x01;
        assert_eq!(
            classify_htoa(&toc_151, Some(&pcm_151)),
            HtoaStatus::Real { frames: 151 }
        );
    }

    #[test]
    fn track_flags_combine_pre_dcp_4ch_in_eac_order_and_omit_empty_line() {
        use crate::cd::toc::Track;

        // Control = PRE(0x01) | DCP(0x02) | 4CH(0x08)，bit2=0 → 音频轨。
        let flagged = Track::audio(1, 0).with_control(0x01 | 0x02 | 0x08);
        let plain = Track::audio(2, 15_000);
        let toc = Toc::new(vec![flagged, plain], 30_000).unwrap();
        let cue = render_cue(
            &toc,
            &CueOptions::new(CueLayout::SingleImage {
                file_name: "image.flac".to_string(),
            }),
        )
        .unwrap();
        assert!(
            cue.contains("  TRACK 01 AUDIO\n    FLAGS PRE DCP 4CH\n"),
            "{cue}"
        );
        // 没有任何标志的轨道不得输出空 `FLAGS` 行。
        assert_eq!(cue.matches("FLAGS").count(), 1, "{cue}");
        assert!(!cue.contains("FLAGS \n"), "{cue}");
    }

    #[test]
    fn genre_date_and_isrc_are_normalized_in_external_cue() {
        let toc = toc_plain();
        let metadata = CueMetadata {
            genre: Some("Rock & Roll".to_string()),
            date: Some("7 June 2005".to_string()),
            tracks: vec![CueTrackMetadata {
                number: 1,
                isrc: Some("  usum70839873  ".to_string()),
                ..CueTrackMetadata::default()
            }],
            ..CueMetadata::default()
        };
        let cue = render_cue(
            &toc,
            &CueOptions::new(CueLayout::SingleImage {
                file_name: "image.flac".to_string(),
            })
            .with_metadata(metadata),
        )
        .unwrap();
        assert!(cue.starts_with("REM GENRE \"Rock & Roll\"\nREM DATE \"7 June 2005\"\n"), "{cue}");
        assert!(cue.contains("    ISRC USUM70839873\n"), "{cue}");
        // 无空白的日期沿用 EAC 的不加引号写法。
        let metadata = CueMetadata {
            date: Some("2005-06-07".to_string()),
            ..CueMetadata::default()
        };
        let cue = render_cue(
            &toc,
            &CueOptions::new(CueLayout::SingleImage {
                file_name: "image.flac".to_string(),
            })
            .with_metadata(metadata),
        )
        .unwrap();
        assert!(cue.starts_with("REM DATE 2005-06-07\n"), "{cue}");
    }

    #[test]
    fn flac_cuesheet_stays_audio_only_for_cd_extra() {
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, None),
                (45_000, TrackKind::Data, None),
            ],
            50_000,
        )
        .unwrap()
        .with_audio_leadout_override(33_600)
        .unwrap();
        let cue = render_flac_cuesheet(&toc, &flac_options("album.flac", HtoaStatus::NotCandidate))
            .unwrap();
        for forbidden in ["REM SESSION", "MODE2/2352", "REM LEAD-OUT", "PREGAP"] {
            assert!(!cue.contains(forbidden), "嵌入 CUE 不能含 {forbidden}：{cue}");
        }
        assert_eq!(cue.matches("TRACK").count(), 2, "{cue}");
    }

    #[test]
    fn real_htoa_frames_must_match_toc() {
        let toc = toc_htoa();
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_htoa(HtoaStatus::Real { frames: 999 });
        assert_eq!(
            render_cue(&toc, &options),
            Err(CueError::InvalidHtoa { frames: 999 })
        );
    }

    #[test]
    fn rejects_invalid_metadata() {
        let toc = toc_plain();

        let invalid_catalog = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_metadata(CueMetadata {
            catalog: Some("123".to_string()),
            ..CueMetadata::default()
        });
        assert_eq!(
            render_cue(&toc, &invalid_catalog),
            Err(CueError::InvalidCatalog("123".to_string()))
        );

        let invalid_mb = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_metadata(CueMetadata {
            mb_discid: Some("short".to_string()),
            ..CueMetadata::default()
        });
        assert!(matches!(
            render_cue(&toc, &invalid_mb),
            Err(CueError::InvalidMusicBrainzDiscId(_))
        ));

        let invalid_isrc = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_metadata(CueMetadata {
            tracks: vec![CueTrackMetadata {
                number: 1,
                isrc: Some("BAD!".to_string()),
                ..CueTrackMetadata::default()
            }],
            ..CueMetadata::default()
        });
        assert!(matches!(
            render_cue(&toc, &invalid_isrc),
            Err(CueError::InvalidIsrc { .. })
        ));
    }

    #[test]
    fn rejects_bad_layouts_and_empty_toc() {
        let toc = toc_plain();
        let wrong_count = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec!["only-one.flac".to_string()],
        });
        assert_eq!(
            render_cue(&toc, &wrong_count),
            Err(CueError::FileCountMismatch {
                expected: 3,
                got: 1
            })
        );

        let empty_name = CueOptions::new(CueLayout::SingleImage {
            file_name: "  ".to_string(),
        });
        assert_eq!(
            render_cue(&toc, &empty_name),
            Err(CueError::EmptyFileName { index: 0 })
        );

        let data_only = Toc::from_layout(
            &[(0, TrackKind::Data, None), (30_000, TrackKind::Data, None)],
            60_000,
        )
        .unwrap();
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        });
        assert_eq!(
            render_cue(&data_only, &options),
            Err(CueError::NoAudioTracks)
        );
    }

    #[test]
    fn metadata_quotes_are_sanitized_but_file_names_are_rejected() {
        let toc = toc_plain();
        // 元数据里的引号/换行仍静默清洗（CUE 无转义语法）
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_metadata(CueMetadata {
            album_title: Some("He said \"hi\"\nagain".to_string()),
            ..CueMetadata::default()
        });
        let cue = render_cue(&toc, &options).unwrap();
        assert!(cue.contains("TITLE \"He said 'hi' again\""));

        // 文件名含引号 → 直接报错（不能静默改成 a'b.flac 指向不存在的文件）
        let bad = CueOptions::new(CueLayout::SingleImage {
            file_name: "a\"b.flac".to_string(),
        });
        assert_eq!(
            render_cue(&toc, &bad),
            Err(CueError::InvalidFileName {
                index: 0,
                name: "a\"b.flac".to_string()
            })
        );
        // 文件名含控制字符（换行）同样拒绝
        let newline = CueOptions::new(CueLayout::SplitTracks {
            file_names: vec![
                "01.flac".to_string(),
                "02\n.flac".to_string(),
                "03.flac".to_string(),
            ],
        });
        assert!(matches!(
            render_cue(&toc, &newline),
            Err(CueError::InvalidFileName { index: 1, .. })
        ));
    }

    #[test]
    fn mb_discid_is_trimmed_consistently() {
        // 校验与 header 输出使用同一 trim 口径：前后空白允许并被去掉。
        let toc = toc_plain();
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_metadata(CueMetadata {
            mb_discid: Some("  KnpGsLhvH.lPrNc1PBL21lb9Bg4-  ".to_string()),
            ..CueMetadata::default()
        });
        let cue = render_cue(&toc, &options).unwrap();
        assert!(cue.contains("REM MUSICBRAINZ_DISCID KnpGsLhvH.lPrNc1PBL21lb9Bg4-\n"));
        // trim 后仍非法（长度不符）→ 报错
        let invalid = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_metadata(CueMetadata {
            mb_discid: Some("  short  ".to_string()),
            ..CueMetadata::default()
        });
        assert!(matches!(
            render_cue(&toc, &invalid),
            Err(CueError::InvalidMusicBrainzDiscId(_))
        ));
    }

    #[test]
    fn write_cue_file_is_utf8_without_bom() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = format!(
            "blushift-r9-cue-{}-{}.cue",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(unique);

        let toc = toc_plain();
        let options = CueOptions::new(CueLayout::SingleImage {
            file_name: "image.flac".to_string(),
        })
        .with_metadata(sample_metadata());
        write_cue_file(&path, &toc, &options).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(
            !bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
            "CUE 不能带 UTF-8 BOM"
        );
        let text = String::from_utf8(bytes.clone()).expect("CUE 必须是 UTF-8");
        assert_eq!(text, render_cue(&toc, &options).unwrap());
        assert!(text.is_ascii(), "本测试元数据为 ASCII");
    }

    #[test]
    fn error_display_is_stable() {
        assert!(CueError::NoAudioTracks.to_string().contains("没有音频轨"));
        assert!(
            CueError::InvalidAudioRegion
                .to_string()
                .contains("音频区非法")
        );
        assert!(
            CueError::FileCountMismatch {
                expected: 2,
                got: 1
            }
            .to_string()
            .contains('2')
        );
        assert_eq!(
            GapPolicy::DiscardedWithPregap.label(),
            "Discarded, reconstructed with PREGAP"
        );
    }

    /* ---- R53：flac.exe --cuesheet 净化内部 CUE ---- */

    fn flac_options(file_name: &str, htoa: HtoaStatus) -> FlacCuesheetOptions {
        FlacCuesheetOptions::new(file_name).with_htoa(htoa)
    }

    #[test]
    fn flac_cuesheet_plain_image_has_no_pregap_and_is_relative() {
        let toc = toc_plain();
        let options = flac_options("Silent Alarm.flac", HtoaStatus::NotCandidate);
        let cue = render_flac_cuesheet(&toc, &options).unwrap();
        // 与整轨 render_cue 的 INDEX 行一致，但**没有** REM/TITLE/PREGAP。
        assert_eq!(
            cue,
            "\
FILE \"Silent Alarm.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 03:18:50
    INDEX 01 03:20:00
  TRACK 03 AUDIO
    INDEX 01 06:40:00
"
        );
        for forbidden in ["REM", "PREGAP", "POSTGAP", "TITLE", "PERFORMER", "CATALOG"] {
            assert!(!cue.contains(forbidden), "内部 CUE 不能含 {forbidden}");
        }
        // 镜像帧数 = leadout 45000（纯音频盘）
        let total = flac_image_total_frames(&toc, HtoaStatus::NotCandidate).unwrap();
        assert_eq!(total, 45_000);
        let stats = validate_flac_cuesheet(&cue, total).unwrap();
        assert_eq!(stats.tracks, 3);
        assert_eq!(stats.indices, 4);
    }

    #[test]
    fn flac_cuesheet_real_htoa_starts_at_index00() {
        let toc = toc_htoa();
        let htoa = classify_htoa(&toc, Some(&htoa_region_pcm(200, false)));
        let options = flac_options("album.flac", htoa);
        let cue = render_flac_cuesheet(&toc, &options).unwrap();
        assert_eq!(
            cue,
            "\
FILE \"album.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:50
  TRACK 02 AUDIO
    INDEX 01 04:26:50
"
        );
        let total = flac_image_total_frames(&toc, htoa).unwrap();
        assert_eq!(total, 40_000);
        validate_flac_cuesheet(&cue, total).unwrap();
    }

    #[test]
    fn flac_cuesheet_track01_short_pregap_is_dropped() {
        // Track 01 有 150 帧标准 pregap：镜像从 INDEX 01 起，内部 CUE 只写
        // INDEX 01 00:00:00（不能写 PREGAP，flac 会拒绝）。
        let toc = Toc::from_layout(
            &[
                (150, TrackKind::Audio, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        let cue = render_flac_cuesheet(&toc, &flac_options("image.flac", HtoaStatus::NotCandidate))
            .unwrap();
        assert_eq!(
            cue,
            "\
FILE \"image.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 03:18:00
"
        );
        assert!(!cue.contains("PREGAP"));
        assert_eq!(
            flac_image_base_lba(&toc, HtoaStatus::NotCandidate),
            Some(150)
        );
        assert_eq!(
            flac_image_total_frames(&toc, HtoaStatus::NotCandidate),
            Some(29_850)
        );
    }

    #[test]
    fn flac_cuesheet_enhanced_cd_excludes_trailing_data_track() {
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, None),
                (45_000, TrackKind::Data, None),
            ],
            50_000,
        )
        .unwrap()
        .with_audio_leadout_override(33_600)
        .unwrap();
        let cue = render_flac_cuesheet(&toc, &flac_options("album.flac", HtoaStatus::NotCandidate))
            .unwrap();
        assert!(cue.contains("  TRACK 02 AUDIO\n    INDEX 01 03:20:00\n"));
        assert!(!cue.contains("TRACK 03"), "数据轨不得进入内部 CUE");
        // 音频区 lead-out = 45000 - 11400 = 33600，镜像帧数 = 33600。
        assert_eq!(
            flac_image_total_frames(&toc, HtoaStatus::NotCandidate),
            Some(33_600)
        );
    }

    #[test]
    fn flac_cuesheet_leading_data_track_is_skipped() {
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Data, None),
                (10_000, TrackKind::Audio, None),
                (20_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        let cue = render_flac_cuesheet(&toc, &flac_options("album.flac", HtoaStatus::NotCandidate))
            .unwrap();
        // 镜像从第一个音频轨 INDEX 01（LBA 10000）起，首轨时间戳为 0。
        assert_eq!(
            cue,
            "\
FILE \"album.flac\" WAVE
  TRACK 02 AUDIO
    INDEX 01 00:00:00
  TRACK 03 AUDIO
    INDEX 01 02:13:25
"
        );
        assert_eq!(
            flac_image_base_lba(&toc, HtoaStatus::NotCandidate),
            Some(10_000)
        );
    }

    #[test]
    fn flac_cuesheet_chinese_file_name_is_preserved_utf8() {
        let toc = toc_plain();
        let text = render_flac_cuesheet(
            &toc,
            &flac_options("久保田利伸 - 期間生産限定盤.flac", HtoaStatus::NotCandidate),
        )
        .unwrap();
        assert!(text.contains("久保田利伸"));
        assert!(text.starts_with("FILE \"久保田利伸"));
        // 无 BOM、UTF-8 字节可回读。
        let bytes = text.as_bytes();
        assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert_eq!(std::str::from_utf8(bytes).unwrap(), text);
    }

    #[test]
    fn flac_cuesheet_rejects_invalid_inputs() {
        // 文件名含引号：CUE 无法安全引用。
        let toc = toc_plain();
        assert_eq!(
            render_flac_cuesheet(&toc, &flac_options("a\"b.flac", HtoaStatus::NotCandidate)),
            Err(CueError::InvalidFileName {
                index: 0,
                name: "a\"b.flac".to_string()
            })
        );
        // 数据盘：没有音频轨。
        let data_only = Toc::from_layout(
            &[(0, TrackKind::Data, None), (30_000, TrackKind::Data, None)],
            60_000,
        )
        .unwrap();
        assert_eq!(
            render_flac_cuesheet(
                &data_only,
                &flac_options("x.flac", HtoaStatus::NotCandidate)
            ),
            Err(CueError::NoAudioTracks)
        );
        // 音频轨之间夹数据轨：纯音频镜像无法表达。
        let middle_data = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Data, None),
                (30_000, TrackKind::Audio, None),
            ],
            45_000,
        )
        .unwrap();
        assert_eq!(
            render_flac_cuesheet(
                &middle_data,
                &flac_options("x.flac", HtoaStatus::NotCandidate)
            ),
            Err(CueError::DataTrackInAudioRegion { track: 2 })
        );
        // HTOA 判定与 TOC 不一致。
        assert_eq!(
            render_flac_cuesheet(
                &toc,
                &flac_options("x.flac", HtoaStatus::Real { frames: 999 })
            ),
            Err(CueError::InvalidHtoa { frames: 999 })
        );
        // HTOA 帧数对但 TOC 无候选区间。
        assert_eq!(
            render_flac_cuesheet(
                &toc,
                &flac_options("x.flac", HtoaStatus::SilentPregap { frames: 5 })
            ),
            Err(CueError::InvalidHtoa { frames: 5 })
        );
    }

    #[test]
    fn flac_cuesheet_validator_accepts_generated_and_rejects_bad_directives() {
        let toc = toc_plain();
        let cue =
            render_flac_cuesheet(&toc, &flac_options("a.flac", HtoaStatus::NotCandidate)).unwrap();
        // 镜像帧数不足（45000 帧镜像，但声称 30000 帧）→ INDEX 越界。
        assert!(matches!(
            validate_flac_cuesheet(&cue, 30_000),
            Err(CueError::CuesheetBadIndex { .. })
        ));
        // PREGAP / POSTGAP / 非音频轨：flac.exe --cuesheet 拒绝 → 校验器也拒绝。
        for line in [
            "    PREGAP 00:02:00",
            "    POSTGAP 00:02:00",
            "  TRACK 04 MODE1/2352",
        ] {
            let mut text = cue.clone();
            text.push_str(line);
            text.push('\n');
            assert!(
                matches!(
                    validate_flac_cuesheet(&text, 45_000),
                    Err(CueError::CuesheetUnsupported { .. })
                ),
                "{line} 应被拒绝"
            );
        }
        // 首 INDEX 不从 0 起。
        let shifted = cue.replace("    INDEX 01 00:00:00", "    INDEX 01 00:00:01");
        assert!(matches!(
            validate_flac_cuesheet(&shifted, 45_000),
            Err(CueError::CuesheetBadIndex { .. })
        ));
        // 缺 INDEX 01。
        let missing = "FILE \"a.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 00 00:00:00\n";
        assert!(matches!(
            validate_flac_cuesheet(missing, 45_000),
            Err(CueError::CuesheetMalformed { .. })
        ));
        // INDEX 时间语法非法。
        let bad_time = "FILE \"a.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:99:00\n";
        assert!(matches!(
            validate_flac_cuesheet(bad_time, 45_000),
            Err(CueError::CuesheetMalformed { .. })
        ));
        // 每轨首个 INDEX 必须是 00/01（INDEX 02 开头 → 非法）。
        let bad_first_index = "\
FILE \"a.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 02 00:00:01
";
        assert!(matches!(
            validate_flac_cuesheet(bad_first_index, 45_000),
            Err(CueError::CuesheetMalformed { .. })
        ));
        // INDEX 偏移整体不递增。
        let unordered = "\
FILE \"a.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
    INDEX 02 00:00:02
  TRACK 02 AUDIO
    INDEX 01 00:00:01
";
        assert!(matches!(
            validate_flac_cuesheet(unordered, 45_000),
            Err(CueError::CuesheetBadIndex { .. })
        ));
        // 空 CUE。
        assert!(matches!(
            validate_flac_cuesheet("", 45_000),
            Err(CueError::CuesheetMalformed { .. })
        ));
    }

    #[test]
    fn flac_cuesheet_validator_allows_metadata_lines_and_reports_stats() {
        let text = "\
REM COMMENT \"Blushift\"
CATALOG 0602517642256
FILE \"a.flac\" WAVE
  TRACK 01 AUDIO
    TITLE \"中文标题\"
    INDEX 01 00:00:00
";
        let stats = validate_flac_cuesheet(text, 1000).unwrap();
        assert_eq!(stats.tracks, 1);
        assert_eq!(stats.indices, 1);
    }

    #[test]
    fn flac_image_helpers_handle_invalid_regions() {
        // 音频区非法（防拷盘短间距尾部数据轨）→ None。
        let invalid = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (50_000, TrackKind::Audio, None),
                (51_000, TrackKind::Data, None),
            ],
            60_000,
        )
        .unwrap();
        assert_eq!(
            flac_image_base_lba(&invalid, HtoaStatus::NotCandidate),
            Some(0)
        );
        assert_eq!(
            flac_image_total_frames(&invalid, HtoaStatus::NotCandidate),
            None
        );
        // 数据盘没有音频轨 → None。
        let data_only = Toc::from_layout(&[(0, TrackKind::Data, None)], 100).unwrap();
        assert_eq!(
            flac_image_base_lba(&data_only, HtoaStatus::NotCandidate),
            None
        );
        // HTOA: Real 但 TOC 无候选 → None。
        let plain = Toc::from_starts(&[0, 15_000], 30_000).unwrap();
        assert_eq!(
            flac_image_base_lba(&plain, HtoaStatus::Real { frames: 100 }),
            None
        );
    }

    #[test]
    fn flac_cuesheet_error_display_is_stable() {
        assert!(
            CueError::CuesheetUnsupported {
                line: "    PREGAP 00:02:00".to_string()
            }
            .to_string()
            .contains("PREGAP")
        );
        assert!(
            CueError::CuesheetBadIndex {
                track: 2,
                detail: "INDEX 偏移超出镜像帧数"
            }
            .to_string()
            .contains("轨道 2")
        );
        assert!(
            CueError::CuesheetMalformed {
                line: "x".to_string(),
                detail: "测试"
            }
            .to_string()
            .contains("语法非法")
        );
    }
    #[test]
    fn flac_cuesheet_passes_catalog_isrc_and_pre_emphasis() {
        let toc = toc_plain();
        let metadata = CueMetadata {
            catalog: Some("4943674712626".to_string()),
            tracks: vec![
                CueTrackMetadata {
                    number: 1,
                    isrc: Some("JPU902503122".to_string()),
                    pre_emphasis: true,
                    ..CueTrackMetadata::default()
                },
                CueTrackMetadata {
                    number: 2,
                    isrc: Some("JPU902503123".to_string()),
                    ..CueTrackMetadata::default()
                },
            ],
            ..CueMetadata::default()
        };
        let options = FlacCuesheetOptions::new("album.flac")
            .with_htoa(HtoaStatus::NotCandidate)
            .with_metadata(metadata);
        let cue = render_flac_cuesheet(&toc, &options).unwrap();
        assert!(
            cue.starts_with("CATALOG 4943674712626\nFILE \"album.flac\" WAVE\n"),
            "{cue}"
        );
        assert!(cue.contains("    ISRC JPU902503122\n"), "{cue}");
        assert!(cue.contains("    FLAGS PRE\n"), "{cue}");
        assert!(cue.contains("    ISRC JPU902503123\n"), "{cue}");
        // CATALOG 必须在 FILE 之前（CUE 语法对碟级命令的位置要求）。
        let catalog_pos = cue.find("CATALOG").unwrap();
        let file_pos = cue.find("FILE").unwrap();
        assert!(catalog_pos < file_pos);
        // 仍可通过严格校验（允许元数据指令，INDEX 偏移不变）。
        let total = flac_image_total_frames(&toc, HtoaStatus::NotCandidate).unwrap();
        let stats = validate_flac_cuesheet(&cue, total).unwrap();
        assert_eq!(stats.tracks, 3);
    }

    #[test]
    fn split_cue_without_exported_htoa_uses_pregap_and_no_dangling_file() {
        let toc = toc_htoa();
        let htoa = classify_htoa(&toc, Some(&htoa_region_pcm(200, false)));
        assert!(htoa.is_real());
        let file_names = vec!["01 - One.flac".to_string(), "02 - Two.flac".to_string()];
        let options = CueOptions::new(CueLayout::SplitTracks {
            file_names: file_names.clone(),
        })
        .with_htoa(htoa)
        // keep_htoa=false：不写 00 - HTOA.flac。
        .with_htoa_file_exported(false)
        .with_gap_policy(GapPolicy::AppendedToPrevious);
        let cue = render_cue(&toc, &options).unwrap();
        assert!(
            !cue.contains(HTOA_FILE_NAME),
            "不得引用不存在的 HTOA 文件：{cue}"
        );
        assert!(
            cue.contains("    PREGAP "),
            "Track 01 pregap 必须用 PREGAP 表达：{cue}"
        );
        // 每一条 FILE 都必须指向调用方实际输出的文件。
        let mut files: Vec<String> = Vec::new();
        for line in cue.lines() {
            if let Some(rest) = line.trim().strip_prefix("FILE \"") {
                let name = rest.split('"').next().unwrap();
                files.push(name.to_string());
            }
        }
        assert_eq!(files, file_names);
        // 导出 HTOA 时仍写独立 FILE（回归保护）。
        let exported = render_cue(
            &toc,
            &CueOptions::new(CueLayout::SplitTracks {
                file_names: file_names.clone(),
            })
            .with_htoa(htoa)
            .with_htoa_file_exported(true)
            .with_gap_policy(GapPolicy::AppendedToPrevious),
        )
        .unwrap();
        assert!(exported.contains(HTOA_FILE_NAME), "{exported}");
    }

    #[test]
    fn validate_flac_cuesheet_requires_single_file_and_increasing_tracks() {
        // 缺 FILE：flac.exe 会拒绝，校验器必须先拒绝。
        let error =
            validate_flac_cuesheet("  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n", 1000).unwrap_err();
        assert!(
            matches!(error, CueError::CuesheetMalformed { detail, .. } if detail.contains("FILE"))
        );
        // FILE 出现在 TRACK 之后。
        let error = validate_flac_cuesheet(
            "  TRACK 01 AUDIO\nFILE \"a.wav\" WAVE\n    INDEX 01 00:00:00\n",
            1000,
        )
        .unwrap_err();
        assert!(matches!(error, CueError::CuesheetMalformed { .. }));
        // 多个 FILE。
        let error = validate_flac_cuesheet(
            "FILE \"a.wav\" WAVE\nFILE \"b.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
            1000,
        )
        .unwrap_err();
        assert!(matches!(error, CueError::CuesheetUnsupported { .. }));
        // TRACK 轨道号必须严格递增（02 在 01 之前也要拒绝）。
        let error = validate_flac_cuesheet(
            "FILE \"a.wav\" WAVE\n  TRACK 02 AUDIO\n    INDEX 01 00:00:00\n  TRACK 01 AUDIO\n    INDEX 01 00:01:00\n",
            1000,
        )
        .unwrap_err();
        assert!(
            matches!(error, CueError::CuesheetMalformed { detail, .. } if detail.contains("严格递增"))
        );
        // 行尾多余参数。
        let error = validate_flac_cuesheet(
            "FILE \"a.wav\" WAVE\n  TRACK 01 AUDIO EXTRA\n    INDEX 01 00:00:00\n",
            1000,
        )
        .unwrap_err();
        assert!(
            matches!(error, CueError::CuesheetMalformed { detail, .. } if detail.contains("多余参数"))
        );
        let error = validate_flac_cuesheet(
            "FILE \"a.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00 EXTRA\n",
            1000,
        )
        .unwrap_err();
        assert!(
            matches!(error, CueError::CuesheetMalformed { detail, .. } if detail.contains("多余参数"))
        );
    }

    #[test]
    fn validate_flac_cuesheet_rejects_malformed_file_and_misplaced_metadata() {
        let track = "  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";
        let malformed_file = |text: &str| {
            let error = validate_flac_cuesheet(text, 1000)
                .expect_err(&format!("畸形 FILE 行必须被拒绝：{text}"));
            assert!(
                matches!(error, CueError::CuesheetMalformed { .. }),
                "{text} → {error:?}"
            );
        };
        // 空文件名。
        malformed_file(&format!("FILE \"\" x WAVE\n{track}"));
        // 引号与 WAVE 之间夹垃圾。
        malformed_file(&format!("FILE \"a.flac\" JUNK WAVE\n{track}"));
        // 引号后缺空白。
        malformed_file(&format!("FILE \"a.flac\"WAVE\n{track}"));
        // 缺 WAVE 模式词/缺结束引号/整行无引号。
        malformed_file(&format!("FILE \"a.flac\"\n{track}"));
        malformed_file(&format!("FILE a.flac WAVE\n{track}"));
        // 合法语法：带空格的文件名 + 多个空白分隔 WAVE。
        assert!(
            validate_flac_cuesheet(&format!("FILE \"my album.flac\"    WAVE\n{track}"), 1000)
                .is_ok()
        );
        // CATALOG 是 disc-level 指令：必须出现在 FILE 之前。
        let misplaced_catalog = validate_flac_cuesheet(
            &format!("FILE \"a.flac\" WAVE\nCATALOG 4006381333931\n{track}"),
            1000,
        )
        .unwrap_err();
        assert!(
            matches!(misplaced_catalog, CueError::CuesheetMalformed { ref detail, .. } if detail.contains("CATALOG")),
            "{misplaced_catalog:?}"
        );
        assert!(
            validate_flac_cuesheet(
                &format!("CATALOG 4006381333931\nFILE \"a.flac\" WAVE\n{track}"),
                1000
            )
            .is_ok()
        );
        // ISRC/FLAGS 是逐轨指令：出现在 TRACK 之前必须拒绝，TRACK 内合法。
        for directive in ["ISRC USABC1234567", "FLAGS PRE"] {
            let error = validate_flac_cuesheet(
                &format!("FILE \"a.flac\" WAVE\n{directive}\n{track}"),
                1000,
            )
            .unwrap_err();
            assert!(
                matches!(error, CueError::CuesheetMalformed { ref detail, .. } if detail.contains("TRACK")),
                "{directive} → {error:?}"
            );
            assert!(
                validate_flac_cuesheet(
                    &format!("FILE \"a.flac\" WAVE\n  TRACK 01 AUDIO\n    {directive}\n    INDEX 01 00:00:00\n"),
                    1000
                )
                .is_ok(),
                "{directive} 在 TRACK 内必须合法"
            );
        }
    }
}
