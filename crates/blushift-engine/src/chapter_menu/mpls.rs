//! 蓝光 PlayList（`.mpls`）解析：**章节时间戳唯一真值源**。
//!
//! # 为什么必须解析 MPLS
//!
//! 菜单 OCR 只提供「章节名」，不提供可信时间；用户手动输入的时间也不可信。蓝光章节点
//! 写在 `BDMV/PLAYLIST/<NNNNN>.mpls` 的 **PlayListMark** 区：`mark_type == 1`（entry mark）
//! 即章节入口，时间戳为 45 kHz 计数，换算到纳秒后相对「播放列表起点」输出。本模块**不读
//! 菜单画面、不读用户输入的时间**，因此章节时间与播放列表严格一致。
//!
//! # 已用真实 UHD 解备份核对过的二进制布局
//!
//! ```text
//! MPLS header (40 B)
//!   "MPLS"(4) version(4) playlist_start(4) playlistmark_start(4) extension_start(4) reserved(20)
//! PlayList section @ playlist_start
//!   length(4) reserved(2) num_playitems(2) num_subpaths(2)
//!   PlayItem: length(2) Clip_Information_file_name(5) Clip_codec_identifier(4)
//!             reserved(11)+is_multi_angle(1)+connection_condition(4)  -> 2 B
//!             STC_id_ref(1) IN_time(4,45kHz) OUT_time(4,45kHz) ...
//!   SubPath: length(4) ...（本模块只做边界校验后跳过）
//! PlayListMark section @ playlistmark_start
//!   length(4) number_of_PlayListMarks(2)                 -> length == 2 + count*14
//!   Mark: reserved(1) mark_type(1) ref_to_PlayItem(2)
//!         mark_time_stamp(4,45kHz) entry_ES_PID(2) duration(4,45kHz)
//! ```
//!
//! 说明（与任务书字段口径的差异，已按实际盘面校正）：任务书写「2 duration + 4 maker_id」，
//! 但蓝光规范/真实盘面是 **2 B entry_ES_PID + 4 B duration**，共 14 B；maker_id 是
//! `MovieObject.bdmv` 的概念，不在 PlayListMark 内。这里以真实盘面为准。
//!
//! # 章节时间换算
//!
//! - `mark_time_stamp` 与 PlayItem 的 `IN_time` 处于同一时间基（真实盘上首 mark 常等于
//!   首 PlayItem 的 IN_time，即章节 1 在播放列表 0 秒处）；
//! - 相对时间 =（本 mark 之前所有 PlayItem 的 `OUT-IN` 累计）+（mark_time - 本 PlayItem IN）；
//! - 超出 `[IN, OUT]` 的 mark 会被**丢弃并记录 warning**（防御坏数据/结束标记；不猜测时间）；
//!   真实 UHD 解备份样本 `D:\bdrip-backup\BDMV\PLAYLIST\00001.mpls`：单 PlayItem、
//!   in=600 s / out=6557.917 s、35 个 type-1 mark（末 mark 恰在 OUT 内）→ 35 章、0 warning；
//! - `mark_type == 2` 是 link point（播放列表跳转点），**不是章节**；类型 0 为保留值，同样
//!   不取。0/1 兼容性问题：只认 1（entry mark），不会把其它类型当章节。
//!
//! # 安全边界
//!
//! - 只读取本地文件（目录/挂载盘上的 `.mpls`）与**蓝光 UDF ISO**（零售盘/解密备份均可：
//!   AACS 加密的是码流扇区，PLAYLIST/目录元数据通常不加密）；不访问 CD/DVD 光驱设备、
//!   不弹盘、不映射 Windows 盘符；
//! - ISO 通过 `atlas-udf` 只读挂载（复用 `platforms::udf`），在镜像内定位
//!   `BDMV/PLAYLIST/<id>.mpls` 后整文件读入；UDF 挂载失败/镜像内没有 PLAYLIST 返回
//!   `[MPLS_ISO_READ_FAILED]` / `[MPLS_PLAYLIST_NOT_FOUND]`，不猜测、不回退到菜单时间；
//! - `source` 兼容抓取页现有写法：`iso:D:\movie.iso`、`file:D:\disc\BDMV`、盘符 `G:`、
//!   BDMV 目录/`BDMV\PLAYLIST` 目录、直接 `.mpls` 文件；
//! - 所有切片均做边界检查，任意截断/损坏字节返回结构化错误，不 panic。

use std::path::{Path, PathBuf};

use crate::platforms::udf;

use super::{coded, codes};

/// MPLS 文件大小上限（真实播放列表通常 < 64 KiB；4 MiB 足以容纳剧集盘全部章节）。
pub const MAX_MPLS_BYTES: u64 = 4 * 1024 * 1024;
/// `MPLS` 头长度。
const HEADER_SIZE: usize = 40;
/// PlayList 区固定头（length 之后：reserved 2 + items 2 + subpaths 2）。
const PLAYLIST_HEADER_AFTER_LENGTH: usize = 6;
/// PlayItem 固定部分最小值（名称 5 + codec 4 + flags 2 + STC 1 + IN 4 + OUT 4）。
const MIN_PLAYITEM_PAYLOAD: usize = 20;
/// PlayListMark 区固定头（length 之后：count 2）。
const MARK_HEADER_AFTER_LENGTH: usize = 2;
/// 单个 mark 的字节数。
const MARK_ENTRY_SIZE: usize = 14;
/// 45 kHz 时钟每秒计数（测试/诊断引用）。
#[cfg(test)]
pub const TICKS_PER_SECOND: u64 = 45_000;
/// 章节 mark 类型：entry mark。
pub const MARK_TYPE_ENTRY: u8 = 1;
/// link point mark 类型（不是章节）。
pub const MARK_TYPE_LINK_POINT: u8 = 2;
/// PlayListMark 数量硬上限（防损坏文件导致超大分配/长循环）。
pub const MAX_MARKS: usize = 4096;
/// PlayItem 数量硬上限。
pub const MAX_PLAY_ITEMS: usize = 4096;
/// 自动选择播放列表时最多扫描的文件数。
pub const MAX_AUTO_PLAYLISTS: usize = 300;
/// 源路径字符串长度上限（与命令层一致）。
pub const MAX_SOURCE_CHARS: usize = 4096;

/// 章节 mark（纳秒；`start_ns` 相对播放列表起点）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterMark {
    /// 过滤/去重/排序后的 0 基章节序号。
    pub index: usize,
    /// 相对播放列表起点的章节开始时间（纳秒）。
    pub start_ns: u64,
    /// MPLS 里的 duration 字段（多数盘为 0 = 未知；纳秒）。
    pub duration_ns: u64,
}

/// PlayItem 信息（用于单主轨/多段校验与诊断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayItemInfo {
    pub index: usize,
    /// `Clip_Information_file_name`（5 字节 ASCII；如 `00003`）。
    pub clip_id: String,
    /// 播放列表内累计起点（前面 PlayItem 时长之和，纳秒）。
    pub start_ns: u64,
    /// 本段 IN（纳秒，相对于时间基）。
    pub in_ns: u64,
    /// 本段 OUT（纳秒）。
    pub out_ns: u64,
    /// `OUT-IN`（纳秒；异常负值时饱和为 0 并记 warning）。
    pub duration_ns: u64,
    /// connection_condition（1 = 非无缝；5/6 = 无缝连接，常见于多段/分支）。
    pub connection_condition: u8,
    pub is_multi_angle: bool,
}

/// 全部 mark 的诊断信息（含非章节/被过滤项；`start_ns` 为 `None` 表示无法映射）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkInfo {
    pub index: usize,
    pub mark_type: u8,
    pub playitem_ref: u16,
    /// 45 kHz 原始时间戳计数（未减 IN；用于精确诊断，避免 ns 往返换算误差）。
    pub raw_time_ticks: u32,
    /// 45 kHz 原始时间戳换算的纳秒（未减 IN）。
    pub raw_start_ns: u64,
    /// 相对播放列表起点的纳秒；非章节/越界/引用非法时为 `None`。
    pub start_ns: Option<u64>,
    pub duration_ns: u64,
    pub is_chapter: bool,
}

/// 解析后的播放列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    /// 版本字符串（如 `0300`）。
    pub version: String,
    pub playitems: Vec<PlayItemInfo>,
    /// 全部 mark（按文件顺序）。
    pub marks: Vec<MarkInfo>,
    /// 仅章节 mark（type 1、时间有效、已排序/去重）。
    pub chapters: Vec<ChapterMark>,
    /// PlayItem 时长合计（纳秒）。
    pub total_duration_ns: u64,
    /// 非致命诊断（中文，可直接展示/写日志）。
    pub warnings: Vec<String>,
}

impl Playlist {
    /// 是否多段（多个 PlayItem）。
    pub fn is_multi_segment(&self) -> bool {
        self.playitems.len() > 1
    }

    /// 是否存在无缝连接段（connection_condition 5/6）。
    pub fn has_seamless_connection(&self) -> bool {
        self.playitems
            .iter()
            .any(|item| matches!(item.connection_condition, 5 | 6))
    }
}

/// 自动选择候选（按总时长降序）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistCandidate {
    pub playlist_id: String,
    pub file_name: String,
    pub total_duration_ns: u64,
    pub playitem_count: usize,
    pub chapter_count: usize,
}

/// 解析后的播放列表位置 + 选择信息。
///
/// - 普通文件/挂载盘：`path` 指向 `<...>/PLAYLIST/<id>.mpls`；
/// - ISO：`path` 指向 `.iso`，`iso == true`，真实文件在镜像内
///   `BDMV/PLAYLIST/<playlist_id>.mpls`（由 [`read_resolved_playlist_bytes`] 读取）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPlaylist {
    pub path: PathBuf,
    pub playlist_id: Option<String>,
    /// 是否来自 `.iso` 内 UDF（true 时 `path` 是 ISO 文件）。
    pub iso: bool,
    /// 未显式指定 mpls_id 时是否由「最长时长」自动选择。
    pub auto_selected: bool,
    /// 自动选择时的候选（显式指定时为空）。
    pub candidates: Vec<PlaylistCandidate>,
    pub warnings: Vec<String>,
}

impl ResolvedPlaylist {
    /// 展示用路径（ISO 会带镜像内路径，便于 UI/日志定位）。
    pub fn display(&self) -> String {
        if self.iso {
            format!(
                "iso:{}::BDMV/PLAYLIST/{}",
                self.path.display(),
                self.playlist_id
                    .as_deref()
                    .map(|id| format!("{id}.mpls"))
                    .unwrap_or_else(|| "?".to_string())
            )
        } else {
            self.path.display().to_string()
        }
    }

    /// 实际读取的 `.mpls` 文件名（ISO 内用；普通文件用文件名）。
    #[cfg(test)]
    pub fn playlist_file_name(&self) -> Option<String> {
        if self.iso {
            self.playlist_id.as_deref().map(|id| format!("{id}.mpls"))
        } else {
            self.path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        }
    }
}

/// `chapter_scan` 的解析结果（骨架层，命令层再转 DTO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanResult {
    pub resolved: ResolvedPlaylist,
    pub playlist: Playlist,
    /// 实际扫描的 `.mpls` 数量（显式指定时为 1）。
    pub playlists_scanned: usize,
}

// ─── 45 kHz → ns ────────────────────────────────────────────────────────────

/// 45 kHz tick → 纳秒（四舍五入）。
///
/// 1 tick = 1/45000 s = 200_000/9 ns；用整数运算避免浮点误差（`ticks * 200000 + 4) / 9`
/// 即四舍五入到最近纳秒）。
pub fn ticks_45k_to_ns(ticks: u32) -> u64 {
    (u64::from(ticks) * 200_000 + 4) / 9
}

/// 纳秒 → 45 kHz tick（向下取整；仅测试/诊断辅助）。
#[cfg(test)]
pub fn ns_to_ticks_45k(ns: u64) -> u64 {
    ns.saturating_mul(9) / 200_000
}

// ─── 字节读取（全部带边界检查）─────────────────────────────────────────────

fn truncated(what: &str, offset: usize, need: usize, len: usize) -> String {
    coded(
        codes::MPLS_TRUNCATED,
        format!("MPLS 截断：读取 {what} 需要 offset={offset} 长度={need}，文件仅 {len} 字节"),
    )
}

fn read_u32(bytes: &[u8], offset: usize, what: &str) -> Result<u32, String> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| truncated(what, offset, 4, bytes.len()))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u16(bytes: &[u8], offset: usize, what: &str) -> Result<u16, String> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| truncated(what, offset, 2, bytes.len()))?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_u8(bytes: &[u8], offset: usize, what: &str) -> Result<u8, String> {
    bytes
        .get(offset)
        .copied()
        .ok_or_else(|| truncated(what, offset, 1, bytes.len()))
}

fn ascii_field(bytes: &[u8]) -> String {
    let text: String = bytes
        .iter()
        .map(|byte| {
            if byte.is_ascii_graphic() || *byte == b' ' {
                char::from(*byte)
            } else {
                '�'
            }
        })
        .collect();
    text.trim().to_string()
}

/// 解析版本号（`"0300"` 等 ASCII 数字）。
fn parse_version(raw: &[u8]) -> Result<String, String> {
    if raw.len() != 4 || !raw.iter().all(u8::is_ascii_digit) {
        return Err(coded(
            codes::MPLS_BAD_VERSION,
            format!(
                "MPLS 版本字段非法（期望 4 位 ASCII 数字，实际 {:02X?}）",
                raw
            ),
        ));
    }
    Ok(String::from_utf8_lossy(raw).into_owned())
}

// ─── 解析 ────────────────────────────────────────────────────────────────────

struct ParsedPlayItem {
    info: PlayItemInfo,
    in_ticks: u32,
    out_ticks: u32,
}

/// 解析内存中的 `.mpls` 内容。
pub fn parse_mpls(bytes: &[u8]) -> Result<Playlist, String> {
    if bytes.len() < HEADER_SIZE {
        return Err(truncated("MPLS 头", 0, HEADER_SIZE, bytes.len()));
    }
    if &bytes[0..4] != b"MPLS" {
        return Err(coded(
            codes::MPLS_BAD_MAGIC,
            format!(
                "不是 MPLS 文件：文件头为 {:02X?}（期望 ASCII \"MPLS\"）",
                &bytes[0..4]
            ),
        ));
    }
    let version = parse_version(&bytes[4..8])?;
    let playlist_start = usize::try_from(read_u32(bytes, 8, "PlayList_start_address")?)
        .map_err(|_| coded(codes::MPLS_BAD_OFFSET, "PlayList 起始地址超出 usize 范围"))?;
    let mark_start =
        usize::try_from(read_u32(bytes, 12, "PlayListMark_start_address")?).map_err(|_| {
            coded(
                codes::MPLS_BAD_OFFSET,
                "PlayListMark 起始地址超出 usize 范围",
            )
        })?;
    let extension_start = usize::try_from(read_u32(bytes, 16, "ExtensionData_start_address")?)
        .map_err(|_| coded(codes::MPLS_BAD_OFFSET, "Extension 起始地址超出 usize 范围"))?;

    if playlist_start < HEADER_SIZE || playlist_start >= bytes.len() {
        return Err(coded(
            codes::MPLS_BAD_OFFSET,
            format!(
                "PlayList 起始地址非法：{playlist_start}（文件 {} 字节，头 {} 字节）",
                bytes.len(),
                HEADER_SIZE
            ),
        ));
    }
    if mark_start != 0 && (mark_start < HEADER_SIZE || mark_start >= bytes.len()) {
        return Err(coded(
            codes::MPLS_BAD_OFFSET,
            format!(
                "PlayListMark 起始地址非法：{mark_start}（文件 {} 字节）",
                bytes.len()
            ),
        ));
    }
    if extension_start != 0 && (extension_start < HEADER_SIZE || extension_start >= bytes.len()) {
        return Err(coded(
            codes::MPLS_BAD_OFFSET,
            format!(
                "ExtensionData 起始地址非法：{extension_start}（文件 {} 字节）",
                bytes.len()
            ),
        ));
    }

    let mut warnings = Vec::new();
    let playitems_parsed = parse_playlist_section(bytes, playlist_start, &mut warnings)?;
    let playitems: Vec<PlayItemInfo> = playitems_parsed
        .iter()
        .map(|item| item.info.clone())
        .collect();
    let total_duration_ns = playitems
        .iter()
        .fold(0u64, |sum, item| sum.saturating_add(item.duration_ns));

    // Extension 区只做边界校验：真实 UHD 盘存在扩展数据（如 PIP/BD-J 元数据），本功能不解析。
    if extension_start != 0 {
        let extension_len = read_u32(bytes, extension_start, "ExtensionData_length")? as usize;
        let extension_end = extension_start
            .checked_add(4)
            .and_then(|start| start.checked_add(extension_len))
            .ok_or_else(|| coded(codes::MPLS_TRUNCATED, "ExtensionData 长度溢出"))?;
        if extension_end > bytes.len() {
            return Err(truncated(
                "ExtensionData",
                extension_start,
                4 + extension_len,
                bytes.len(),
            ));
        }
    }

    let mut marks = parse_mark_section(bytes, mark_start, &mut warnings)?;
    // 给每个章节 mark 映射「播放列表相对时间」；同时统计被过滤的原因。
    let mut chapter_rows: Vec<(u64, u64)> = Vec::new(); // (start_ns, duration_ns)
    let mut ignored_non_chapter = 0usize;
    let mut skipped_out_of_range = 0usize;
    let mut skipped_bad_ref = 0usize;
    let mut skipped_before_in = 0usize;
    for mark in &mut marks {
        if mark.mark_type != MARK_TYPE_ENTRY {
            ignored_non_chapter += 1;
            continue;
        }
        let Some(item) = playitems_parsed.get(usize::from(mark.playitem_ref)) else {
            skipped_bad_ref += 1;
            continue;
        };
        let raw_ticks = u64::from(mark.raw_time_ticks);
        if raw_ticks < u64::from(item.in_ticks) {
            skipped_before_in += 1;
            continue;
        }
        if raw_ticks > u64::from(item.out_ticks) {
            skipped_out_of_range += 1;
            continue;
        }
        let relative_ticks = raw_ticks - u64::from(item.in_ticks);
        let start_ns = item
            .info
            .start_ns
            .saturating_add((relative_ticks * 200_000 + 4) / 9);
        mark.start_ns = Some(start_ns);
        chapter_rows.push((start_ns, mark.duration_ns));
    }

    if ignored_non_chapter > 0 {
        let link_points = marks
            .iter()
            .filter(|mark| mark.mark_type == MARK_TYPE_LINK_POINT)
            .count();
        warnings.push(format!(
            "忽略 {ignored_non_chapter} 个非章节 mark（其中 {link_points} 个 link point；\
             只取 mark_type=1 entry mark，type=0 为保留值）"
        ));
    }
    if skipped_bad_ref > 0 {
        warnings.push(format!(
            "忽略 {skipped_bad_ref} 个引用越界（ref_to_PlayItem 不存在）的章节 mark"
        ));
    }
    if skipped_before_in > 0 {
        warnings.push(format!(
            "忽略 {skipped_before_in} 个早于所属 PlayItem IN_time 的章节 mark（时间基异常）"
        ));
    }
    if skipped_out_of_range > 0 {
        warnings.push(format!(
            "忽略 {skipped_out_of_range} 个超出所属 PlayItem OUT_time 的章节 mark（常见为末尾结束标记）"
        ));
    }

    chapter_rows.sort_by_key(|(start_ns, _)| *start_ns);
    let mut chapters: Vec<ChapterMark> = Vec::with_capacity(chapter_rows.len());
    let mut last_start: Option<u64> = None;
    for (start_ns, duration_ns) in chapter_rows {
        if last_start == Some(start_ns) {
            warnings.push(format!(
                "章节 mark 出现重复时间戳 {} ns：只保留一条（避免 mkvpropedit 拒绝重复章节）",
                start_ns
            ));
            continue;
        }
        last_start = Some(start_ns);
        chapters.push(ChapterMark {
            index: chapters.len(),
            start_ns,
            duration_ns,
        });
    }
    if chapters.is_empty() {
        warnings.push(
            "该 PlayList 没有可用的章节 entry mark：不会把菜单/用户输入时间当章节；\
             如需章节名可先确认播放列表是否为主片"
                .to_string(),
        );
    }

    // 时间轴自检：任何章节都不应超过播放列表总时长（过滤后仍越界说明 mark 数据异常）。
    if total_duration_ns > 0 {
        let over = chapters
            .iter()
            .filter(|chapter| chapter.start_ns > total_duration_ns)
            .count();
        if over > 0 {
            warnings.push(format!(
                "有 {over} 个章节起点超过播放列表总时长（{} ns）：请核对 MPLS 是否为混淆播放列表",
                total_duration_ns
            ));
        }
    }

    Ok(Playlist {
        version,
        playitems,
        marks,
        chapters,
        total_duration_ns,
        warnings,
    })
}

/// 解析 PlayList 区（PlayItem 列表 + SubPath 边界校验）。
fn parse_playlist_section(
    bytes: &[u8],
    playlist_start: usize,
    warnings: &mut Vec<String>,
) -> Result<Vec<ParsedPlayItem>, String> {
    let playlist_len = read_u32(bytes, playlist_start, "PlayList_length")? as usize;
    let section_end = playlist_start
        .checked_add(4)
        .and_then(|start| start.checked_add(playlist_len))
        .ok_or_else(|| coded(codes::MPLS_TRUNCATED, "PlayList 长度溢出"))?;
    if section_end > bytes.len() {
        return Err(truncated(
            "PlayList",
            playlist_start,
            4 + playlist_len,
            bytes.len(),
        ));
    }
    if playlist_len < PLAYLIST_HEADER_AFTER_LENGTH {
        return Err(truncated("PlayList 头", playlist_start, 4 + 6, bytes.len()));
    }
    let item_count = usize::from(read_u16(bytes, playlist_start + 6, "number_of_PlayItems")?);
    let subpath_count = usize::from(read_u16(bytes, playlist_start + 8, "number_of_SubPaths")?);
    if item_count > MAX_PLAY_ITEMS {
        return Err(coded(
            codes::MPLS_TOO_MANY_PLAYITEMS,
            format!("PlayItem 数量异常：{item_count}（上限 {MAX_PLAY_ITEMS}）"),
        ));
    }

    let mut cursor = playlist_start + 10;
    let mut items = Vec::with_capacity(item_count);
    let mut cumulative_ns = 0u64;
    for index in 0..item_count {
        let item_len = usize::from(read_u16(bytes, cursor, "PlayItem_length")?);
        if item_len < MIN_PLAYITEM_PAYLOAD {
            return Err(coded(
                codes::MPLS_TRUNCATED,
                format!(
                    "PlayItem[{index}] 长度过短：{item_len}（至少 {MIN_PLAYITEM_PAYLOAD}）@ {cursor}"
                ),
            ));
        }
        let payload_start = cursor + 2;
        let payload_end = payload_start
            .checked_add(item_len)
            .ok_or_else(|| coded(codes::MPLS_TRUNCATED, "PlayItem 长度溢出"))?;
        if payload_end > section_end {
            return Err(truncated(
                &format!("PlayItem[{index}]"),
                payload_start,
                item_len,
                section_end,
            ));
        }
        let clip_id = ascii_field(&bytes[payload_start..payload_start + 5]);
        let flags = read_u16(bytes, payload_start + 9, "PlayItem flags")?;
        let in_ticks = read_u32(bytes, payload_start + 12, "PlayItem IN_time")?;
        let out_ticks = read_u32(bytes, payload_start + 16, "PlayItem OUT_time")?;
        if out_ticks < in_ticks {
            warnings.push(format!(
                "PlayItem[{index}] OUT_time < IN_time（{} < {} ticks）：时长按 0 处理",
                out_ticks, in_ticks
            ));
        }
        let duration_ns = ticks_45k_to_ns(out_ticks.saturating_sub(in_ticks));
        let info = PlayItemInfo {
            index,
            clip_id,
            start_ns: cumulative_ns,
            in_ns: ticks_45k_to_ns(in_ticks),
            out_ns: ticks_45k_to_ns(out_ticks),
            duration_ns,
            connection_condition: (flags & 0x000F) as u8,
            is_multi_angle: flags & 0x0010 != 0,
        };
        cumulative_ns = cumulative_ns.saturating_add(duration_ns);
        items.push(ParsedPlayItem {
            info,
            in_ticks,
            out_ticks,
        });
        cursor = payload_end;
    }

    // SubPath 区：本功能不需要其内容，但必须校验边界，避免把损坏文件当完整列表。
    for index in 0..subpath_count {
        let subpath_len = read_u32(bytes, cursor, "SubPath_length")? as usize;
        let end = cursor
            .checked_add(4)
            .and_then(|start| start.checked_add(subpath_len))
            .ok_or_else(|| coded(codes::MPLS_TRUNCATED, "SubPath 长度溢出"))?;
        if end > section_end || end > bytes.len() {
            return Err(truncated(
                &format!("SubPath[{index}]"),
                cursor,
                4 + subpath_len,
                bytes.len(),
            ));
        }
        cursor = end;
    }
    if cursor > section_end {
        return Err(truncated("PlayList", cursor, 0, section_end));
    }
    Ok(items)
}

/// 解析 PlayListMark 区。
fn parse_mark_section(
    bytes: &[u8],
    mark_start: usize,
    warnings: &mut Vec<String>,
) -> Result<Vec<MarkInfo>, String> {
    if mark_start == 0 {
        return Ok(Vec::new());
    }
    let mark_len = read_u32(bytes, mark_start, "PlayListMark_length")? as usize;
    if mark_len < MARK_HEADER_AFTER_LENGTH {
        return Err(coded(
            codes::MPLS_TRUNCATED,
            format!("PlayListMark 区长度过短：{mark_len} @ {mark_start}"),
        ));
    }
    let section_end = mark_start
        .checked_add(4)
        .and_then(|start| start.checked_add(mark_len))
        .ok_or_else(|| coded(codes::MPLS_TRUNCATED, "PlayListMark 长度溢出"))?;
    if section_end > bytes.len() {
        return Err(truncated(
            "PlayListMark",
            mark_start,
            4 + mark_len,
            bytes.len(),
        ));
    }
    let count = usize::from(read_u16(bytes, mark_start + 4, "number_of_PlayListMarks")?);
    if count > MAX_MARKS {
        return Err(coded(
            codes::MPLS_TOO_MANY_MARKS,
            format!("PlayListMark 数量异常：{count}（上限 {MAX_MARKS}）"),
        ));
    }
    let required = MARK_HEADER_AFTER_LENGTH
        .checked_add(count.saturating_mul(MARK_ENTRY_SIZE))
        .ok_or_else(|| coded(codes::MPLS_TRUNCATED, "PlayListMark 数量溢出"))?;
    if required > mark_len {
        return Err(coded(
            codes::MPLS_TRUNCATED,
            format!(
                "PlayListMark 区长度 {mark_len} 不足以容纳 {count} 个 mark（需要 {required}）@ {mark_start}"
            ),
        ));
    }
    if required < mark_len {
        warnings.push(format!(
            "PlayListMark 区有 {} 字节尾部填充（未使用）",
            mark_len - required
        ));
    }

    let mut marks = Vec::with_capacity(count);
    let mut cursor = mark_start + 4 + MARK_HEADER_AFTER_LENGTH;
    for index in 0..count {
        let mark_type = read_u8(bytes, cursor + 1, "mark_type")?;
        let playitem_ref = read_u16(bytes, cursor + 2, "ref_to_PlayItem")?;
        let time_ticks = read_u32(bytes, cursor + 4, "mark_time_stamp")?;
        // 2 B entry_ES_PID + 4 B duration（真实盘面布局；任务书写的 maker_id 不在此处）。
        let duration_ticks = read_u32(bytes, cursor + 10, "mark duration")?;
        marks.push(MarkInfo {
            index,
            mark_type,
            playitem_ref,
            raw_time_ticks: time_ticks,
            raw_start_ns: ticks_45k_to_ns(time_ticks),
            start_ns: None,
            duration_ns: ticks_45k_to_ns(duration_ticks),
            is_chapter: mark_type == MARK_TYPE_ENTRY,
        });
        cursor += MARK_ENTRY_SIZE;
    }
    Ok(marks)
}

// ─── 路径解析 ────────────────────────────────────────────────────────────────

/// 校验源字符串（长度/空值/控制字符；不检查存在性）。
pub fn validate_source(source: &str) -> Result<String, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err(coded(
            codes::MPLS_SOURCE_INVALID,
            "源路径为空：请选择光驱盘符（如 G:）、BDMV 目录或 PLAYLIST 目录",
        ));
    }
    if trimmed.chars().count() > MAX_SOURCE_CHARS {
        return Err(coded(
            codes::MPLS_SOURCE_INVALID,
            format!("源路径过长（上限 {MAX_SOURCE_CHARS} 字符）"),
        ));
    }
    if trimmed
        .chars()
        .any(|ch| ch == '\0' || (ch.is_control() && ch != '\t'))
    {
        return Err(coded(
            codes::MPLS_SOURCE_INVALID,
            "源路径包含控制字符/NUL：已拒绝（避免路径截断/注入）",
        ));
    }
    Ok(trimmed.to_string())
}

/// 规范化 `mpls_id`：接受 `800`、`00800`、`00800.mpls`（扩展名大小写不敏感），输出 5 位数字。
pub fn normalize_mpls_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let without_ext = match trimmed.rsplit_once('.') {
        Some((stem, extension)) if extension.eq_ignore_ascii_case("mpls") => stem,
        _ => trimmed,
    };
    if without_ext.is_empty()
        || without_ext.len() > 5
        || !without_ext.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(coded(
            codes::MPLS_PLAYLIST_ID_INVALID,
            format!("播放列表 ID 非法：{raw:?}（期望 1–5 位数字，如 00800 或 800.mpls）"),
        ));
    }
    Ok(format!("{without_ext:0>5}"))
}

/// 识别盘符引用：`G`、`G:`、`G:\`、`G:/`（大小写不敏感）；其它形式返回 `None`。
pub fn parse_drive_reference(raw: &str) -> Option<char> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    let letter = char::from(bytes[0].to_ascii_uppercase());
    match bytes.len() {
        1 => Some(letter),
        2 if bytes[1] == b':' => Some(letter),
        3 if bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/') => Some(letter),
        _ => None,
    }
}

fn file_name_is(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(expected))
}

fn with_ext(extension: &std::ffi::OsStr) -> bool {
    extension
        .to_str()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mpls"))
}

/// 从源路径得到 `.mpls` 所在目录（或直接返回 `.mpls` 文件路径）。
fn locate_playlist_dir(source: &str) -> Result<PathBuf, String> {
    if let Some(letter) = parse_drive_reference(source) {
        let root = PathBuf::from(format!("{letter}:\\"));
        let playlist_dir = root.join("BDMV").join("PLAYLIST");
        if playlist_dir.is_dir() {
            return Ok(playlist_dir);
        }
        return Err(coded(
            codes::MPLS_PLAYLIST_NOT_FOUND,
            format!(
                "{letter}:\\BDMV\\PLAYLIST 不存在或不可读：请确认已插入蓝光光盘/BDMV 已解包；\
                 本功能只读文件系统，不访问光驱设备、不弹盘"
            ),
        ));
    }

    let path = Path::new(source);
    if !path.is_absolute() {
        return Err(coded(
            codes::MPLS_SOURCE_INVALID,
            format!("源路径必须是绝对路径或盘符：{source:?}"),
        ));
    }
    if path.is_file() {
        // 文件形式的直接路径由 [`resolve_playlist`] 处理；这里返回其父目录用于显式 ID 定位。
        return Err(coded(
            codes::MPLS_SOURCE_UNSUPPORTED,
            format!("源路径是文件而非目录：{source:?}"),
        ));
    }
    if !path.exists() {
        return Err(coded(
            codes::MPLS_SOURCE_NOT_FOUND,
            format!("源路径不存在：{source:?}"),
        ));
    }
    if file_name_is(path, "PLAYLIST") {
        return Ok(path.to_path_buf());
    }
    let bdmv = path.join("BDMV");
    if bdmv.is_dir() {
        let playlist_dir = bdmv.join("PLAYLIST");
        if !playlist_dir.is_dir() {
            return Err(coded(
                codes::MPLS_PLAYLIST_NOT_FOUND,
                format!("BDMV 目录下缺少 PLAYLIST：{}", bdmv.display()),
            ));
        }
        return Ok(playlist_dir);
    }
    if file_name_is(path, "BDMV") {
        let playlist_dir = path.join("PLAYLIST");
        if !playlist_dir.is_dir() {
            return Err(coded(
                codes::MPLS_PLAYLIST_NOT_FOUND,
                format!("BDMV 目录下缺少 PLAYLIST：{}", path.display()),
            ));
        }
        return Ok(playlist_dir);
    }
    let direct = path.join("PLAYLIST");
    if direct.is_dir() {
        return Ok(direct);
    }
    Err(coded(
        codes::MPLS_PLAYLIST_NOT_FOUND,
        format!(
            "未在源路径下找到 BDMV\\PLAYLIST：{source:?}（支持盘符 G:/G、BDMV 目录、BDMV\\PLAYLIST）"
        ),
    ))
}

fn playlist_id_from_file(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    if stem.len() <= 5 && !stem.is_empty() && stem.bytes().all(|byte| byte.is_ascii_digit()) {
        Some(format!("{stem:0>5}"))
    } else {
        None
    }
}

fn resolve_direct_mpls(path: &Path, explicit_id: Option<&str>) -> Result<ResolvedPlaylist, String> {
    let file_id = playlist_id_from_file(path);
    if let (Some(explicit), Some(file_id)) = (explicit_id, file_id.as_deref()) {
        if explicit != file_id {
            return Err(coded(
                codes::MPLS_PLAYLIST_ID_MISMATCH,
                format!(
                    "显式 mpls_id={explicit} 与源文件 {} 不一致：源直接指向 .mpls 时不要再传 mpls_id",
                    path.display()
                ),
            ));
        }
    }
    Ok(ResolvedPlaylist {
        path: path.to_path_buf(),
        playlist_id: file_id,
        iso: false,
        auto_selected: false,
        candidates: Vec::new(),
        warnings: Vec::new(),
    })
}

/// 枚举目录中的 `.mpls`（按文件名排序，最多 [`MAX_AUTO_PLAYLISTS`] 个）。
fn list_playlists(playlist_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = std::fs::read_dir(playlist_dir).map_err(|error| {
        coded(
            codes::MPLS_IO_FAILED,
            format!(
                "读取 PLAYLIST 目录失败（{}）：{error}",
                playlist_dir.display()
            ),
        )
    })?;
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(with_ext))
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(coded(
            codes::MPLS_NO_PLAYLISTS,
            format!("PLAYLIST 目录中没有 .mpls：{}", playlist_dir.display()),
        ));
    }
    if files.len() > MAX_AUTO_PLAYLISTS {
        files.truncate(MAX_AUTO_PLAYLISTS);
    }
    Ok(files)
}

/// 自动选择「总时长最长」的播放列表（单主轨初选）。
fn auto_select_playlist(playlist_dir: &Path) -> Result<ResolvedPlaylist, String> {
    let files = list_playlists(playlist_dir)?;
    let mut candidates = Vec::new();
    let mut warnings = Vec::new();
    let mut best: Option<(PathBuf, Playlist, PlaylistCandidate)> = None;
    for path in &files {
        match parse_mpls_file(path) {
            Ok(playlist) => {
                let playlist_id = playlist_id_from_file(path).unwrap_or_else(|| {
                    path.file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });
                let candidate = PlaylistCandidate {
                    playlist_id: playlist_id.clone(),
                    file_name: path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    total_duration_ns: playlist.total_duration_ns,
                    playitem_count: playlist.playitems.len(),
                    chapter_count: playlist.chapters.len(),
                };
                let replace = best
                    .as_ref()
                    .is_none_or(|(_, best_playlist, best_candidate)| {
                        candidate.total_duration_ns > best_candidate.total_duration_ns
                            || (candidate.total_duration_ns == best_candidate.total_duration_ns
                                && playlist.chapters.len() > best_playlist.chapters.len())
                    });
                if replace {
                    best = Some((path.clone(), playlist, candidate.clone()));
                }
                candidates.push(candidate);
            }
            Err(error) => warnings.push(format!(
                "自动扫描跳过无法解析的播放列表 {}：{error}",
                path.display()
            )),
        }
    }
    candidates.sort_by(|left, right| {
        right
            .total_duration_ns
            .cmp(&left.total_duration_ns)
            .then_with(|| right.chapter_count.cmp(&left.chapter_count))
            .then_with(|| left.playlist_id.cmp(&right.playlist_id))
    });
    let Some((path, best_playlist, best_candidate)) = best else {
        return Err(coded(
            codes::MPLS_NO_PLAYLISTS,
            format!(
                "PLAYLIST 目录下没有可解析的 .mpls（共 {} 个文件）：{}",
                files.len(),
                warnings.join("；")
            ),
        ));
    };
    warnings.push(format!(
        "未指定 mpls_id：自动选择总时长最长的 {}（{:.3}s，{} 个 PlayItem、{} 个章节）",
        best_candidate.file_name,
        best_playlist.total_duration_ns as f64 / 1_000_000_000.0,
        best_candidate.playitem_count,
        best_candidate.chapter_count
    ));
    Ok(ResolvedPlaylist {
        path,
        playlist_id: Some(best_candidate.playlist_id.clone()),
        iso: false,
        auto_selected: true,
        candidates,
        warnings,
    })
}

// ─── ISO（UDF）──────────────────────────────────────────────────────────────

/// 去掉抓取页/播放规划使用的来源前缀：`iso:` / `file:`（大小写不敏感）。
///
/// 返回 `(路径, 是否显式 ISO 前缀)`；`iso:` 前缀即使文件没有 `.isc/.iso` 扩展名也按 ISO 处理。
fn split_source_prefix(raw: &str) -> (&str, bool) {
    if raw
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("iso:"))
    {
        return (&raw[4..], true);
    }
    if raw
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        return (&raw[5..], false);
    }
    (raw, false)
}

fn iso_read_error(message: impl std::fmt::Display) -> String {
    coded(
        codes::MPLS_ISO_READ_FAILED,
        format!(
            "读取 ISO 内 MPLS 失败：{message}；请确认是完整蓝光 UDF ISO（零售盘/解密备份均可，\
             MPLS 目录通常不加密）而非 DVD/数据 ISO。本命令只读挂载 UDF，不访问光驱设备、不映射盘符"
        ),
    )
}

/// 在 ISO 内选择 `.mpls`：显式 ID 精确定位；未指定时按总时长自动选最长（单主轨初选）。
fn resolve_iso_playlist(
    iso_path: &Path,
    explicit_id: Option<String>,
) -> Result<ResolvedPlaylist, String> {
    let display = iso_path.display();
    let fs = udf::mount(iso_path).map_err(iso_read_error)?;
    let names = udf::list_dir_ci(&fs, &["BDMV", "PLAYLIST"], MAX_AUTO_PLAYLISTS)
        .map_err(|error| iso_read_error(format!("{display} BDMV/PLAYLIST：{error}")))?;
    let Some(names) = names else {
        return Err(coded(
            codes::MPLS_PLAYLIST_NOT_FOUND,
            format!("ISO 内未找到 BDMV\\PLAYLIST：{display}（可能不是蓝光镜像）"),
        ));
    };
    let mut playlists: Vec<(String, String)> = names
        .into_iter()
        .filter_map(|name| {
            let path = Path::new(&name);
            if !path.extension().is_some_and(with_ext) {
                return None;
            }
            playlist_id_from_file(path).map(|id| (name, id))
        })
        .collect();
    playlists.sort_by(|left, right| left.1.cmp(&right.1));
    if playlists.is_empty() {
        return Err(coded(
            codes::MPLS_NO_PLAYLISTS,
            format!("ISO 内 BDMV\\PLAYLIST 没有 .mpls：{display}"),
        ));
    }

    match explicit_id {
        Some(id) => {
            if playlists.iter().any(|(_, playlist_id)| playlist_id == &id) {
                return Ok(ResolvedPlaylist {
                    path: iso_path.to_path_buf(),
                    playlist_id: Some(id),
                    iso: true,
                    auto_selected: false,
                    candidates: Vec::new(),
                    warnings: Vec::new(),
                });
            }
            let sample: Vec<String> = playlists
                .iter()
                .take(24)
                .map(|(_, playlist_id)| format!("{playlist_id}.mpls"))
                .collect();
            let more = if playlists.len() > sample.len() {
                format!(" 等 {} 个", playlists.len())
            } else {
                String::new()
            };
            Err(coded(
                codes::MPLS_PLAYLIST_NOT_FOUND,
                format!(
                    "ISO 内不存在播放列表 {id}.mpls：{display}；可用：{}{more}",
                    sample.join(" / ")
                ),
            ))
        }
        None => {
            let mut candidates = Vec::new();
            let mut warnings = Vec::new();
            let mut best: Option<(String, Playlist, PlaylistCandidate)> = None;
            for (file_name, playlist_id) in &playlists {
                let bytes = match udf::read_file_ci(
                    &fs,
                    &["BDMV", "PLAYLIST", file_name.as_str()],
                    MAX_MPLS_BYTES as usize,
                ) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        warnings.push(format!("自动扫描跳过 ISO 内缺失的 {file_name}"));
                        continue;
                    }
                    Err(error) => {
                        warnings.push(format!("自动扫描跳过 ISO 内不可读的 {file_name}：{error}"));
                        continue;
                    }
                };
                match parse_mpls(&bytes) {
                    Ok(playlist) => {
                        let candidate = PlaylistCandidate {
                            playlist_id: playlist_id.clone(),
                            file_name: file_name.clone(),
                            total_duration_ns: playlist.total_duration_ns,
                            playitem_count: playlist.playitems.len(),
                            chapter_count: playlist.chapters.len(),
                        };
                        let replace =
                            best.as_ref()
                                .is_none_or(|(_, best_playlist, best_candidate)| {
                                    candidate.total_duration_ns > best_candidate.total_duration_ns
                                        || (candidate.total_duration_ns
                                            == best_candidate.total_duration_ns
                                            && playlist.chapters.len()
                                                > best_playlist.chapters.len())
                                });
                        if replace {
                            best = Some((file_name.clone(), playlist, candidate.clone()));
                        }
                        candidates.push(candidate);
                    }
                    Err(error) => warnings.push(format!(
                        "自动扫描跳过 ISO 内无法解析的 {file_name}：{error}"
                    )),
                }
            }
            candidates.sort_by(|left, right| {
                right
                    .total_duration_ns
                    .cmp(&left.total_duration_ns)
                    .then_with(|| right.chapter_count.cmp(&left.chapter_count))
                    .then_with(|| left.playlist_id.cmp(&right.playlist_id))
            });
            let Some((file_name, best_playlist, best_candidate)) = best else {
                return Err(coded(
                    codes::MPLS_NO_PLAYLISTS,
                    format!(
                        "ISO 内 BDMV\\PLAYLIST 没有可解析的 .mpls（共 {} 个文件）：{display}；{}",
                        playlists.len(),
                        warnings.join("；")
                    ),
                ));
            };
            warnings.push(format!(
                "未指定 mpls_id：自动选择 ISO 内总时长最长的 {}（{:.3}s，{} 个 PlayItem、{} 个章节）",
                file_name,
                best_playlist.total_duration_ns as f64 / 1_000_000_000.0,
                best_candidate.playitem_count,
                best_candidate.chapter_count
            ));
            Ok(ResolvedPlaylist {
                path: iso_path.to_path_buf(),
                playlist_id: Some(best_candidate.playlist_id.clone()),
                iso: true,
                auto_selected: true,
                candidates,
                warnings,
            })
        }
    }
}

/// 解析「源 + 可选 mpls_id」为具体 MPLS 位置（磁盘文件或 ISO 内路径）。
///
/// - `source`：`G:`/`G`、BDMV 目录、`BDMV\PLAYLIST` 目录、直接 `.mpls` 文件，或蓝光 ISO
///   （`.iso` 路径；也兼容抓取页的 `iso:`/`file:` 前缀）；
/// - `mpls_id`：`None` → 按总时长自动选择最长播放列表（单主轨初选），显式传入标题表的
///   `sourceMpls`（`00800`/`800`/`00800.mpls`）时精确定位；
/// - ISO 通过 `atlas-udf` **只读**挂载后读取 `BDMV/PLAYLIST/<id>.mpls`，挂载失败返回
///   `[MPLS_ISO_READ_FAILED]`，镜像内没有该列表返回 `[MPLS_PLAYLIST_NOT_FOUND]`。
pub fn resolve_playlist(source: &str, mpls_id: Option<&str>) -> Result<ResolvedPlaylist, String> {
    let source = validate_source(source)?;
    let explicit_id = match mpls_id {
        Some(raw) if !raw.trim().is_empty() => Some(normalize_mpls_id(raw)?),
        _ => None,
    };
    let (raw_path, iso_hint) = split_source_prefix(&source);
    let raw_path = raw_path.trim();
    if raw_path.is_empty() {
        return Err(coded(
            codes::MPLS_SOURCE_INVALID,
            "源路径为空：请选择光驱盘符（如 G:）、BDMV 目录或 ISO",
        ));
    }
    let path = Path::new(raw_path);

    // 1) 直接指向 .mpls 文件（ISO 前缀不能指向 MPLS）。
    if path.is_file() && path.extension().is_some_and(with_ext) {
        if iso_hint {
            return Err(coded(
                codes::MPLS_SOURCE_UNSUPPORTED,
                format!("iso: 前缀应指向 ISO 镜像而不是 .mpls：{raw_path:?}"),
            ));
        }
        return resolve_direct_mpls(path, explicit_id.as_deref());
    }

    // 2) ISO：UDF 只读挂载后读镜像内 BDMV/PLAYLIST。
    let looks_iso = iso_hint
        || path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("iso"));
    if looks_iso {
        if !path.is_absolute() {
            return Err(coded(
                codes::MPLS_SOURCE_INVALID,
                format!("ISO 路径必须是绝对路径：{raw_path:?}"),
            ));
        }
        let metadata = std::fs::metadata(path).map_err(|error| {
            coded(
                codes::MPLS_SOURCE_NOT_FOUND,
                format!("ISO 不存在或不可读（{raw_path}）：{error}"),
            )
        })?;
        if !metadata.is_file() {
            return Err(coded(
                codes::MPLS_SOURCE_UNSUPPORTED,
                format!("ISO 路径不是普通文件：{raw_path:?}"),
            ));
        }
        return resolve_iso_playlist(path, explicit_id);
    }

    if path.is_file() {
        return Err(coded(
            codes::MPLS_SOURCE_UNSUPPORTED,
            format!(
                "不支持的源文件：{raw_path:?}（只接受 .mpls、蓝光 ISO、BDMV 目录、PLAYLIST 目录或盘符）"
            ),
        ));
    }

    // 3) 目录 / 盘符。
    let playlist_dir = locate_playlist_dir(raw_path)?;
    match explicit_id {
        Some(id) => {
            let candidate = playlist_dir.join(format!("{id}.mpls"));
            if !candidate.is_file() {
                return Err(coded(
                    codes::MPLS_PLAYLIST_NOT_FOUND,
                    format!(
                        "播放列表不存在：{}（请确认 mpls_id={id} 与光盘/备份一致）",
                        candidate.display()
                    ),
                ));
            }
            Ok(ResolvedPlaylist {
                path: candidate,
                playlist_id: Some(id),
                iso: false,
                auto_selected: false,
                candidates: Vec::new(),
                warnings: Vec::new(),
            })
        }
        None => auto_select_playlist(&playlist_dir),
    }
}

// ─── 扫描（读文件/ISO 内文件 + 解析）──────────────────────────────────────────

/// 读取磁盘上的单个 `.mpls` 文件（大小上限 [`MAX_MPLS_BYTES`]）。
fn read_mpls_file_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        coded(
            codes::MPLS_SOURCE_NOT_FOUND,
            format!("无法读取播放列表元数据（{}）：{error}", path.display()),
        )
    })?;
    if !metadata.is_file() {
        return Err(coded(
            codes::MPLS_SOURCE_UNSUPPORTED,
            format!("播放列表不是普通文件：{}", path.display()),
        ));
    }
    if metadata.len() > MAX_MPLS_BYTES {
        return Err(coded(
            codes::MPLS_TOO_LARGE,
            format!(
                "播放列表文件过大：{}（{} 字节，上限 {MAX_MPLS_BYTES}）",
                path.display(),
                metadata.len()
            ),
        ));
    }
    std::fs::read(path).map_err(|error| {
        coded(
            codes::MPLS_IO_FAILED,
            format!("读取播放列表失败（{}）：{error}", path.display()),
        )
    })
}

/// 读取 [`ResolvedPlaylist`] 指向的 MPLS 字节：磁盘文件直接读；ISO 只读挂载 UDF 后读
/// `BDMV/PLAYLIST/<id>.mpls`（大小写不敏感；重新列目录以拿到镜像内真实文件名）。
pub fn read_resolved_playlist_bytes(resolved: &ResolvedPlaylist) -> Result<Vec<u8>, String> {
    if !resolved.iso {
        return read_mpls_file_bytes(&resolved.path);
    }
    let display = resolved.path.display();
    let id = resolved.playlist_id.as_deref().ok_or_else(|| {
        coded(
            codes::MPLS_PLAYLIST_NOT_FOUND,
            format!("ISO 内播放列表 ID 未确定：{display}"),
        )
    })?;
    let fs = udf::mount(&resolved.path).map_err(iso_read_error)?;
    let names = udf::list_dir_ci(&fs, &["BDMV", "PLAYLIST"], MAX_AUTO_PLAYLISTS)
        .map_err(|error| iso_read_error(format!("{display} BDMV/PLAYLIST：{error}")))?
        .ok_or_else(|| {
            coded(
                codes::MPLS_PLAYLIST_NOT_FOUND,
                format!("ISO 内未找到 BDMV\\PLAYLIST：{display}"),
            )
        })?;
    let file_name = names
        .into_iter()
        .find(|name| playlist_id_from_file(Path::new(name)).as_deref() == Some(id))
        .ok_or_else(|| {
            coded(
                codes::MPLS_PLAYLIST_NOT_FOUND,
                format!("ISO 内不存在播放列表 {id}.mpls：{display}"),
            )
        })?;
    udf::read_file_ci(
        &fs,
        &["BDMV", "PLAYLIST", file_name.as_str()],
        MAX_MPLS_BYTES as usize,
    )
    .map_err(|error| iso_read_error(format!("{display} {file_name}：{error}")))?
    .ok_or_else(|| {
        coded(
            codes::MPLS_PLAYLIST_NOT_FOUND,
            format!("ISO 内播放列表不可读：{display} {file_name}"),
        )
    })
}

fn parse_resolved_playlist(resolved: &ResolvedPlaylist) -> Result<Playlist, String> {
    let bytes = read_resolved_playlist_bytes(resolved)?;
    parse_mpls(&bytes)
}

/// 读取并解析单个磁盘 `.mpls` 文件（大小上限 [`MAX_MPLS_BYTES`]）。
pub fn parse_mpls_file(path: &Path) -> Result<Playlist, String> {
    parse_mpls(&read_mpls_file_bytes(path)?)
}

/// `chapter_scan` 的骨架实现：解析源（目录/盘符/ISO）→ 读取 MPLS → 章节时间（全部来自 .mpls）。
pub fn scan_playlist(source: &str, mpls_id: Option<&str>) -> Result<ScanResult, String> {
    let resolved = resolve_playlist(source, mpls_id)?;
    let mut playlist = parse_resolved_playlist(&resolved)?;
    let scanned = if resolved.auto_selected {
        resolved.candidates.len()
    } else {
        1
    };
    if !resolved.warnings.is_empty() {
        let mut merged = resolved.warnings.clone();
        merged.append(&mut playlist.warnings);
        playlist.warnings = merged;
    }
    Ok(ScanResult {
        resolved,
        playlist,
        playlists_scanned: scanned,
    })
}

// ─── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    fn ticks(seconds: f64) -> u32 {
        (seconds * TICKS_PER_SECOND as f64).round() as u32
    }

    /// 合成一个可解析的 MPLS：header 40 B + PlayList 区 + PlayListMark 区（无 extension）。
    struct PlBuilder {
        version: [u8; 4],
        items: Vec<(u32, u32)>,          // (in_ticks, out_ticks)
        marks: Vec<(u8, u16, u32, u32)>, // (type, ref, time_ticks, duration_ticks)
        playlist_start: u32,
        mark_start_override: Option<u32>,
    }

    impl PlBuilder {
        fn new() -> Self {
            Self {
                version: *b"0300",
                items: vec![(ticks(600.0), ticks(700.0))],
                marks: vec![
                    (MARK_TYPE_ENTRY, 0, ticks(600.0), 0),
                    (MARK_TYPE_ENTRY, 0, ticks(660.0), 0),
                    (MARK_TYPE_LINK_POINT, 0, ticks(680.0), 0),
                ],
                playlist_start: HEADER_SIZE as u32,
                mark_start_override: None,
            }
        }

        fn build(&self) -> Vec<u8> {
            let mut playlist_section = Vec::new();
            let mut items_bytes = Vec::new();
            for (in_ticks, out_ticks) in &self.items {
                let mut payload = Vec::new();
                payload.extend_from_slice(b"00003");
                payload.extend_from_slice(b"M2TS");
                payload.extend_from_slice(&0x0001u16.to_be_bytes());
                payload.push(0);
                payload.extend_from_slice(&in_ticks.to_be_bytes());
                payload.extend_from_slice(&out_ticks.to_be_bytes());
                payload.extend_from_slice(&[0u8; 8]);
                items_bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
                items_bytes.extend_from_slice(&payload);
            }
            let playlist_len = PLAYLIST_HEADER_AFTER_LENGTH + items_bytes.len();
            playlist_section.extend_from_slice(&(playlist_len as u32).to_be_bytes());
            playlist_section.extend_from_slice(&0u16.to_be_bytes());
            playlist_section.extend_from_slice(&(self.items.len() as u16).to_be_bytes());
            playlist_section.extend_from_slice(&0u16.to_be_bytes());
            playlist_section.extend_from_slice(&items_bytes);

            let mut marks_section = Vec::new();
            marks_section.extend_from_slice(
                &((MARK_HEADER_AFTER_LENGTH + self.marks.len() * MARK_ENTRY_SIZE) as u32)
                    .to_be_bytes(),
            );
            marks_section.extend_from_slice(&(self.marks.len() as u16).to_be_bytes());
            for (mark_type, playitem_ref, time_ticks, duration_ticks) in &self.marks {
                marks_section.push(0);
                marks_section.push(*mark_type);
                marks_section.extend_from_slice(&playitem_ref.to_be_bytes());
                marks_section.extend_from_slice(&time_ticks.to_be_bytes());
                marks_section.extend_from_slice(&0xFFFFu16.to_be_bytes());
                marks_section.extend_from_slice(&duration_ticks.to_be_bytes());
            }

            let mark_start = self
                .mark_start_override
                .unwrap_or((self.playlist_start as usize + playlist_section.len()) as u32);
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"MPLS");
            bytes.extend_from_slice(&self.version);
            bytes.extend_from_slice(&self.playlist_start.to_be_bytes());
            bytes.extend_from_slice(&mark_start.to_be_bytes());
            bytes.extend_from_slice(&0u32.to_be_bytes()); // no extension
            bytes.extend_from_slice(&[0u8; 20]);
            assert_eq!(bytes.len(), HEADER_SIZE);
            bytes.extend_from_slice(&playlist_section);
            assert_eq!(bytes.len(), mark_start as usize);
            bytes.extend_from_slice(&marks_section);
            bytes
        }
    }

    #[test]
    fn ticks_conversion_rounds_to_nearest_nanosecond() {
        assert_eq!(ticks_45k_to_ns(0), 0);
        assert_eq!(ticks_45k_to_ns(45_000), 1_000_000_000);
        assert_eq!(ticks_45k_to_ns(22_500), 500_000_000);
        // 1 tick = 22222.22… ns → 22222；2 ticks = 44444.44… → 44444。
        assert_eq!(ticks_45k_to_ns(1), 22_222);
        assert_eq!(ticks_45k_to_ns(2), 44_444);
        // 40 ticks = 888888.88… → 888889。
        assert_eq!(ticks_45k_to_ns(40), 888_889);
        assert_eq!(ns_to_ticks_45k(1_000_000_000), 45_000);
    }

    #[test]
    fn parses_chapter_marks_relative_to_playlist_start() {
        let playlist = parse_mpls(&PlBuilder::new().build()).expect("parse");
        assert_eq!(playlist.version, "0300");
        assert_eq!(playlist.playitems.len(), 1);
        assert_eq!(playlist.playitems[0].in_ns, 600_000_000_000);
        assert_eq!(playlist.playitems[0].out_ns, 700_000_000_000);
        assert_eq!(playlist.playitems[0].duration_ns, 100_000_000_000);
        assert_eq!(playlist.total_duration_ns, 100_000_000_000);
        // IN=600s；mark 600s → 0；660s → 60s；link point 不计入章节。
        assert_eq!(playlist.chapters.len(), 2);
        assert_eq!(playlist.chapters[0].index, 0);
        assert_eq!(playlist.chapters[0].start_ns, 0);
        assert_eq!(playlist.chapters[1].start_ns, 60_000_000_000);
        assert_eq!(playlist.marks.len(), 3);
        assert!(playlist.marks[2].start_ns.is_none());
        assert!(
            playlist
                .warnings
                .iter()
                .any(|warning| warning.contains("非章节 mark"))
        );
    }

    #[test]
    fn multi_playitem_mark_times_accumulate_cumulative_offsets() {
        let mut builder = PlBuilder::new();
        builder.items = vec![(0, ticks(100.0)), (ticks(600.0), ticks(700.0))];
        builder.marks = vec![
            (MARK_TYPE_ENTRY, 0, 0, 0),
            (MARK_TYPE_ENTRY, 0, ticks(50.0), 0),
            (MARK_TYPE_ENTRY, 1, ticks(600.0), 0),
            (MARK_TYPE_ENTRY, 1, ticks(650.0), 0),
        ];
        let playlist = parse_mpls(&builder.build()).expect("parse");
        assert!(playlist.is_multi_segment());
        assert_eq!(playlist.chapters.len(), 4);
        let starts: Vec<u64> = playlist
            .chapters
            .iter()
            .map(|chapter| chapter.start_ns)
            .collect();
        assert_eq!(
            starts,
            vec![0, 50_000_000_000, 100_000_000_000, 150_000_000_000]
        );
    }

    #[test]
    fn marks_outside_playitem_range_are_dropped_with_warning() {
        let mut builder = PlBuilder::new();
        builder.marks = vec![
            (MARK_TYPE_ENTRY, 0, ticks(600.0), 0),
            (MARK_TYPE_ENTRY, 0, ticks(700.0), 0), // 恰好在 OUT：保留
            (MARK_TYPE_ENTRY, 0, ticks(701.0), 0), // 超出 OUT：丢弃
            (MARK_TYPE_ENTRY, 0, ticks(599.0), 0), // 早于 IN：丢弃
            (MARK_TYPE_ENTRY, 9, ticks(650.0), 0), // 引用不存在：丢弃
        ];
        let playlist = parse_mpls(&builder.build()).expect("parse");
        assert_eq!(playlist.chapters.len(), 2);
        assert_eq!(playlist.chapters[1].start_ns, 100_000_000_000);
        assert!(
            playlist
                .warnings
                .iter()
                .any(|warning| warning.contains("超出所属 PlayItem OUT_time"))
        );
        assert!(
            playlist
                .warnings
                .iter()
                .any(|warning| warning.contains("早于所属 PlayItem IN_time"))
        );
        assert!(
            playlist
                .warnings
                .iter()
                .any(|warning| warning.contains("引用越界"))
        );
    }

    #[test]
    fn duplicate_chapter_timestamps_are_deduplicated() {
        let mut builder = PlBuilder::new();
        builder.marks = vec![
            (MARK_TYPE_ENTRY, 0, ticks(600.0), 0),
            (MARK_TYPE_ENTRY, 0, ticks(600.0), 0),
            (MARK_TYPE_ENTRY, 0, ticks(650.0), 0),
        ];
        let playlist = parse_mpls(&builder.build()).expect("parse");
        assert_eq!(playlist.chapters.len(), 2);
        assert!(
            playlist
                .warnings
                .iter()
                .any(|warning| warning.contains("重复时间戳"))
        );
    }

    #[test]
    fn non_chapter_marks_only_yield_no_chapters() {
        let mut builder = PlBuilder::new();
        builder.marks = vec![
            (MARK_TYPE_LINK_POINT, 0, ticks(620.0), 0),
            (0, 0, ticks(630.0), 0),
        ];
        let playlist = parse_mpls(&builder.build()).expect("parse");
        assert!(playlist.chapters.is_empty());
        assert!(
            playlist
                .warnings
                .iter()
                .any(|warning| warning.contains("没有可用的章节 entry mark"))
        );
    }

    #[test]
    fn mark_duration_is_converted() {
        let mut builder = PlBuilder::new();
        builder.marks = vec![(MARK_TYPE_ENTRY, 0, ticks(600.0), ticks(12.0))];
        let playlist = parse_mpls(&builder.build()).expect("parse");
        assert_eq!(playlist.chapters[0].duration_ns, 12_000_000_000);
    }

    #[test]
    fn empty_mark_section_is_allowed() {
        let mut builder = PlBuilder::new();
        builder.marks.clear();
        let playlist = parse_mpls(&builder.build()).expect("parse");
        assert!(playlist.chapters.is_empty());
        assert!(
            playlist
                .warnings
                .iter()
                .any(|warning| warning.contains("没有可用的章节 entry mark"))
        );
    }

    #[test]
    fn truncated_inputs_never_panic_and_are_rejected() {
        let bytes = PlBuilder::new().build();
        for len in 0..bytes.len() {
            let result = parse_mpls(&bytes[..len]);
            assert!(
                result.is_err(),
                "截断到 {len}/{} 字节应返回结构化错误而不是成功",
                bytes.len()
            );
        }
        assert!(parse_mpls(&bytes).is_ok());
    }

    #[test]
    fn bad_magic_version_and_offsets_are_rejected() {
        let bytes = PlBuilder::new().build();
        let mut bad_magic = bytes.clone();
        bad_magic[0..4].copy_from_slice(b"PLST");
        assert!(
            parse_mpls(&bad_magic)
                .unwrap_err()
                .starts_with("[MPLS_BAD_MAGIC]")
        );

        let mut bad_version = bytes.clone();
        bad_version[4..8].copy_from_slice(b"0x00");
        assert!(
            parse_mpls(&bad_version)
                .unwrap_err()
                .starts_with("[MPLS_BAD_VERSION]")
        );

        let mut bad_offset = bytes.clone();
        bad_offset[8..12].copy_from_slice(&(u32::MAX).to_be_bytes());
        assert!(
            parse_mpls(&bad_offset)
                .unwrap_err()
                .starts_with("[MPLS_BAD_OFFSET]")
        );

        let mut bad_mark_offset = bytes.clone();
        bad_mark_offset[12..16].copy_from_slice(&(u32::MAX).to_be_bytes());
        assert!(
            parse_mpls(&bad_mark_offset)
                .unwrap_err()
                .starts_with("[MPLS_BAD_OFFSET]")
        );
    }

    #[test]
    fn invalid_mark_count_or_section_length_is_rejected() {
        let mut bytes = PlBuilder::new().build();
        let mark_start = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
        // count > 容量：把 count 改为 4096（上限内）但 mark 区长度不足。
        bytes[mark_start + 4..mark_start + 6].copy_from_slice(&4096u16.to_be_bytes());
        assert!(
            parse_mpls(&bytes)
                .unwrap_err()
                .starts_with("[MPLS_TRUNCATED]")
        );

        // count 超上限。
        let mut too_many = PlBuilder::new().build();
        let mark_start =
            u32::from_be_bytes([too_many[12], too_many[13], too_many[14], too_many[15]]) as usize;
        too_many[mark_start + 4..mark_start + 6]
            .copy_from_slice(&(MAX_MARKS as u16 + 1).to_be_bytes());
        assert!(
            parse_mpls(&too_many)
                .unwrap_err()
                .starts_with("[MPLS_TOO_MANY_MARKS]")
        );
    }

    #[test]
    fn large_playlist_is_rejected_by_size_limit() {
        let root = TempDir::new("mpls-size");
        let path = root.write("big.mpls", &vec![0u8; (MAX_MPLS_BYTES + 1) as usize]);
        assert!(
            parse_mpls_file(&path)
                .unwrap_err()
                .starts_with("[MPLS_TOO_LARGE]")
        );
    }

    #[test]
    fn source_validation_and_id_normalization() {
        assert_eq!(normalize_mpls_id("800").unwrap(), "00800");
        assert_eq!(normalize_mpls_id("00800.mpls").unwrap(), "00800");
        assert_eq!(normalize_mpls_id(" 00001.MPLS ").unwrap(), "00001");
        assert!(normalize_mpls_id("").is_err());
        assert!(normalize_mpls_id("123456").is_err());
        assert!(normalize_mpls_id("80a").is_err());

        assert!(validate_source("  ").is_err());
        assert!(validate_source("C:\\bad\0path").is_err());
        assert_eq!(validate_source(" G: ").unwrap(), "G:");
        assert!(validate_source(&"x".repeat(MAX_SOURCE_CHARS + 1)).is_err());
    }

    #[test]
    fn drive_reference_parsing() {
        assert_eq!(parse_drive_reference("G"), Some('G'));
        assert_eq!(parse_drive_reference("g:"), Some('G'));
        assert_eq!(parse_drive_reference("G:\\"), Some('G'));
        assert_eq!(parse_drive_reference("G:/"), Some('G'));
        assert_eq!(parse_drive_reference("G:folder"), None);
        assert_eq!(parse_drive_reference("G:\\BDMV"), None);
        assert_eq!(parse_drive_reference("1:"), None);
        assert_eq!(parse_drive_reference(""), None);
    }

    fn write_playlist_fixture(root: &TempDir, relative: &str, bytes: &[u8]) -> std::path::PathBuf {
        root.write(relative, bytes)
    }

    fn synthetic_playlist(seconds: f64, chapter_count: usize) -> Vec<u8> {
        let total_ticks = ticks(seconds);
        let in_ticks = ticks(600.0);
        let out_ticks = in_ticks + total_ticks;
        let mut builder = PlBuilder::new();
        builder.items = vec![(in_ticks, out_ticks)];
        builder.marks = (0..chapter_count)
            .map(|index| {
                let offset = (index as f64 / chapter_count.max(1) as f64) * total_ticks as f64;
                (MARK_TYPE_ENTRY, 0, in_ticks + offset.round() as u32, 0)
            })
            .collect();
        builder.build()
    }

    #[test]
    fn resolve_supports_bdmv_and_playlist_directories_and_direct_file() {
        let root = TempDir::new("mpls-resolve");
        let bytes = synthetic_playlist(100.0, 3);
        write_playlist_fixture(&root, "disc/BDMV/PLAYLIST/00800.mpls", &bytes);
        let disc = root.path().join("disc");
        let playlist_dir = disc.join("BDMV").join("PLAYLIST");

        let resolved = resolve_playlist(disc.to_str().unwrap(), Some("800")).expect("resolve bdmv");
        assert_eq!(resolved.path, playlist_dir.join("00800.mpls"));
        assert_eq!(resolved.playlist_id.as_deref(), Some("00800"));
        assert!(!resolved.auto_selected);

        let resolved = resolve_playlist(playlist_dir.to_str().unwrap(), Some("00800"))
            .expect("resolve playlist dir");
        assert_eq!(resolved.playlist_id.as_deref(), Some("00800"));

        let file = playlist_dir.join("00800.mpls");
        let resolved = resolve_playlist(file.to_str().unwrap(), None).expect("resolve file");
        assert_eq!(resolved.path, file);
        assert_eq!(resolved.playlist_id.as_deref(), Some("00800"));

        // 直接文件 + 冲突 id → 明确报错，不静默忽略。
        assert!(
            resolve_playlist(file.to_str().unwrap(), Some("801"))
                .unwrap_err()
                .starts_with("[MPLS_PLAYLIST_ID_MISMATCH]")
        );
    }

    #[test]
    fn resolve_auto_selects_longest_playlist() {
        let root = TempDir::new("mpls-auto");
        write_playlist_fixture(
            &root,
            "disc/BDMV/PLAYLIST/00000.mpls",
            &synthetic_playlist(60.0, 2),
        );
        write_playlist_fixture(
            &root,
            "disc/BDMV/PLAYLIST/00001.mpls",
            &synthetic_playlist(600.0, 12),
        );
        write_playlist_fixture(
            &root,
            "disc/BDMV/PLAYLIST/00002.mpls",
            &synthetic_playlist(600.0, 20),
        );
        let disc = root.path().join("disc");
        let resolved = resolve_playlist(disc.to_str().unwrap(), None).expect("auto select");
        assert!(resolved.auto_selected);
        // 时长相同 → 章节更多者（00002）胜出。
        assert_eq!(resolved.playlist_id.as_deref(), Some("00002"));
        assert_eq!(resolved.candidates.len(), 3);
        assert_eq!(resolved.candidates[0].playlist_id, "00002");
        assert!(
            resolved
                .warnings
                .iter()
                .any(|warning| warning.contains("自动选择"))
        );
    }

    #[test]
    fn resolve_rejects_invalid_iso_relative_missing_and_unknown_sources() {
        let root = TempDir::new("mpls-source");
        // 不是有效 UDF ISO → 结构化 ISO 读取错误（不是「暂不支持」）。
        let iso = root.write("movie.iso", b"iso");
        let error = resolve_playlist(iso.to_str().unwrap(), None).unwrap_err();
        assert!(error.starts_with("[MPLS_ISO_READ_FAILED]"), "got: {error}");

        assert!(
            resolve_playlist("relative/path", None)
                .unwrap_err()
                .starts_with("[MPLS_SOURCE_INVALID]")
        );

        let missing = root.path().join("missing");
        assert!(
            resolve_playlist(missing.to_str().unwrap(), None)
                .unwrap_err()
                .starts_with("[MPLS_SOURCE_NOT_FOUND]")
        );

        let missing_iso = root.path().join("missing.iso");
        assert!(
            resolve_playlist(missing_iso.to_str().unwrap(), None)
                .unwrap_err()
                .starts_with("[MPLS_SOURCE_NOT_FOUND]")
        );

        let empty = root.mkdir("empty-disc");
        assert!(
            resolve_playlist(empty.to_str().unwrap(), None)
                .unwrap_err()
                .starts_with("[MPLS_PLAYLIST_NOT_FOUND]")
        );

        let txt = root.write("readme.txt", b"x");
        assert!(
            resolve_playlist(txt.to_str().unwrap(), None)
                .unwrap_err()
                .starts_with("[MPLS_SOURCE_UNSUPPORTED]")
        );
    }

    /// 用 `atlas-udf` 的 test-util builder 造一个带 `BDMV/PLAYLIST/*.mpls` 的合成蓝光 ISO。
    fn synthetic_iso(playlists: &[(&str, &[u8])]) -> Vec<u8> {
        use atlas_udf::test_image::{Entry, Opts, build};
        let kids: Vec<Entry> = playlists
            .iter()
            .map(|(name, bytes)| Entry::file(name, bytes))
            .collect();
        let tree = vec![Entry::dir("BDMV", vec![Entry::dir("PLAYLIST", kids)])];
        // metadata=true → UDF 2.50 metadata partition，贴近蓝光镜像布局。
        let opts = Opts {
            sector: 2048,
            metadata: true,
            ..Opts::default()
        };
        build(&tree, &opts)
    }

    #[test]
    fn iso_reads_mpls_inside_udf_with_explicit_id_and_auto_select() {
        let root = TempDir::new("mpls-iso");
        let short = synthetic_playlist(60.0, 2);
        let long = synthetic_playlist(600.0, 12);
        let image = synthetic_iso(&[("00000.mpls", &short), ("00001.mpls", &long)]);
        let iso = root.write("disc.iso", &image);
        let iso_text = iso.to_str().unwrap();

        // 显式 mpls_id：精确读镜像内 00001.mpls。
        let result = scan_playlist(iso_text, Some("1")).expect("ISO explicit scan");
        assert!(result.resolved.iso);
        assert_eq!(result.resolved.playlist_id.as_deref(), Some("00001"));
        assert_eq!(result.playlist.chapters.len(), 12);
        assert_eq!(result.playlist.playitems.len(), 1);
        assert!(!result.playlist.is_multi_segment());
        assert_eq!(
            result.resolved.display(),
            format!("iso:{}::BDMV/PLAYLIST/00001.mpls", iso.display())
        );
        assert!(
            result
                .resolved
                .playlist_file_name()
                .is_some_and(|name| name.ends_with("00001.mpls"))
        );

        // 未指定 → 自动选最长（00001）。
        let result = scan_playlist(iso_text, None).expect("ISO auto scan");
        assert!(result.resolved.auto_selected);
        assert_eq!(result.resolved.playlist_id.as_deref(), Some("00001"));
        assert_eq!(result.playlists_scanned, 2);
        assert_eq!(result.playlist.chapters.len(), 12);
        assert!(
            result
                .playlist
                .warnings
                .iter()
                .any(|warning| warning.contains("自动选择"))
        );

        // 抓取页前缀写法 `iso:` 同样可用。
        let prefixed = format!("iso:{}", iso.display());
        let result = scan_playlist(&prefixed, Some("0")).expect("iso: prefix scan");
        assert_eq!(result.playlist.chapters.len(), 2);

        // 不存在的 mpls_id → 明确错误（列出可用列表），不猜测。
        let error = scan_playlist(&prefixed, Some("123")).unwrap_err();
        assert!(
            error.starts_with("[MPLS_PLAYLIST_NOT_FOUND]"),
            "got: {error}"
        );
        assert!(error.contains("00000.mpls"), "got: {error}");
    }

    #[test]
    fn iso_without_bdmv_playlist_reports_structured_error() {
        use atlas_udf::test_image::{Entry, Opts, build};
        let root = TempDir::new("mpls-iso-nobdmv");
        let tree = vec![Entry::file("README.TXT", b"not a blu-ray")];
        let image = build(&tree, &Opts::default());
        let iso = root.write("data.iso", &image);
        let error = scan_playlist(iso.to_str().unwrap(), None).unwrap_err();
        assert!(
            error.starts_with("[MPLS_PLAYLIST_NOT_FOUND]"),
            "got: {error}"
        );
        assert!(error.contains("BDMV"), "got: {error}");
    }

    #[test]
    fn source_prefix_parsing_is_case_insensitive() {
        assert_eq!(split_source_prefix("iso:D:\\a.iso"), ("D:\\a.iso", true));
        assert_eq!(split_source_prefix("ISO:D:\\a.iso"), ("D:\\a.iso", true));
        assert_eq!(split_source_prefix("file:D:\\BDMV"), ("D:\\BDMV", false));
        assert_eq!(split_source_prefix("G:"), ("G:", false));
        assert_eq!(split_source_prefix("D:\\x.iso"), ("D:\\x.iso", false));
    }

    #[test]
    fn resolve_reports_missing_explicit_playlist() {
        let root = TempDir::new("mpls-missing-id");
        write_playlist_fixture(
            &root,
            "disc/BDMV/PLAYLIST/00800.mpls",
            &synthetic_playlist(60.0, 2),
        );
        let disc = root.path().join("disc");
        let error = resolve_playlist(disc.to_str().unwrap(), Some("123")).unwrap_err();
        assert!(
            error.starts_with("[MPLS_PLAYLIST_NOT_FOUND]"),
            "got: {error}"
        );
        assert!(error.contains("00123.mpls"), "got: {error}");
    }

    #[test]
    fn scan_playlist_merges_warnings_and_candidate_count() {
        let root = TempDir::new("mpls-scan");
        write_playlist_fixture(
            &root,
            "disc/BDMV/PLAYLIST/00000.mpls",
            &synthetic_playlist(60.0, 2),
        );
        write_playlist_fixture(
            &root,
            "disc/BDMV/PLAYLIST/00001.mpls",
            &synthetic_playlist(600.0, 12),
        );
        let result = scan_playlist(root.path().join("disc").to_str().unwrap(), None).expect("scan");
        assert_eq!(result.playlists_scanned, 2);
        assert_eq!(result.playlist.chapters.len(), 12);
        assert!(
            result
                .playlist
                .warnings
                .iter()
                .any(|warning| warning.contains("自动选择"))
        );
    }

    /// 真实盘面夹具（env 门控，默认 ignore）：`BLUSHIFT_MPLS_FIXTURE_DIR` 指向
    /// `BDMV/PLAYLIST` 或包含它的目录；逐个解析并打印结果，用于真机/真实解备份回归。
    #[test]
    #[ignore = "需要 BLUSHIFT_MPLS_FIXTURE_DIR 指向真实 BDMV/PLAYLIST；不随默认测试运行"]
    fn real_mpls_fixture_directory_parses() {
        let Some(dir) = std::env::var_os("BLUSHIFT_MPLS_FIXTURE_DIR") else {
            eprintln!("跳过：未设置 BLUSHIFT_MPLS_FIXTURE_DIR");
            return;
        };
        let dir = PathBuf::from(dir);
        let dir = if dir.join("BDMV").join("PLAYLIST").is_dir() {
            dir.join("BDMV").join("PLAYLIST")
        } else {
            dir
        };
        let files = list_playlists(&dir).expect("列出 .mpls");
        assert!(!files.is_empty());
        let mut chapters = 0usize;
        for file in &files {
            let playlist = parse_mpls_file(file)
                .unwrap_or_else(|error| panic!("真实播放列表解析失败 {}：{error}", file.display()));
            eprintln!(
                "{}：{} 个 PlayItem / {} 个 mark / {} 章 / {:.3}s / warnings={}",
                file.display(),
                playlist.playitems.len(),
                playlist.marks.len(),
                playlist.chapters.len(),
                playlist.total_duration_ns as f64 / 1_000_000_000.0,
                playlist.warnings.len()
            );
            chapters += playlist.chapters.len();
        }
        assert!(chapters > 0, "真实目录中未解析出任何章节");

        // 若 env 指向 BDMV/PLAYLIST，再验证真实盘上的「自动选最长主播放列表」。
        let is_playlist_dir = file_name_is(&dir, "PLAYLIST");
        if is_playlist_dir {
            let bdmv = dir.parent().expect("PLAYLIST 应有 BDMV 父目录");
            if bdmv.is_dir() {
                let scan = scan_playlist(bdmv.to_str().unwrap(), None)
                    .unwrap_or_else(|error| panic!("真实 BDMV 自动扫描失败：{error}"));
                eprintln!(
                    "自动选择：{} 个候选，选中 {}（{} 章 / {:.3}s）",
                    scan.playlists_scanned,
                    scan.resolved.playlist_id.as_deref().unwrap_or("?"),
                    scan.playlist.chapters.len(),
                    scan.playlist.total_duration_ns as f64 / 1_000_000_000.0
                );
                assert!(scan.resolved.auto_selected);
                assert!(!scan.playlist.chapters.is_empty());
                // 自动选择应按时长降序且首个候选即被选中（相同时按章节数/ID）。
                if let Some(first) = scan.resolved.candidates.first() {
                    assert_eq!(
                        Some(first.playlist_id.as_str()),
                        scan.resolved.playlist_id.as_deref()
                    );
                    for pair in scan.resolved.candidates.windows(2) {
                        assert!(pair[0].total_duration_ns >= pair[1].total_duration_ns);
                    }
                }
            }
        }
    }

    /// 真实蓝光 ISO 夹具（env 门控，默认 ignore）：`BLUSHIFT_MPLS_ISO_FIXTURE` 指向
    /// 未加密/已解密的蓝光 ISO（UDF）；验证 ISO 内 BDMV/PLAYLIST 与章节解析。
    #[test]
    #[ignore = "需要 BLUSHIFT_MPLS_ISO_FIXTURE 指向真实蓝光 ISO；不随默认测试运行"]
    fn real_iso_fixture_parses_when_enabled() {
        let Some(iso) = std::env::var_os("BLUSHIFT_MPLS_ISO_FIXTURE") else {
            eprintln!("跳过：未设置 BLUSHIFT_MPLS_ISO_FIXTURE");
            return;
        };
        let iso = PathBuf::from(iso);
        let result = scan_playlist(iso.to_str().unwrap(), None)
            .unwrap_or_else(|error| panic!("真实 ISO 扫描失败 {}：{error}", iso.display()));
        eprintln!(
            "ISO：{} / 自动选择 {}（{} 个候选）/ {} 章 / {:.3}s / warnings={:?}",
            result.resolved.display(),
            result.resolved.playlist_id.as_deref().unwrap_or("?"),
            result.playlists_scanned,
            result.playlist.chapters.len(),
            result.playlist.total_duration_ns as f64 / 1_000_000_000.0,
            result.playlist.warnings
        );
        assert!(result.resolved.iso);
        assert!(!result.playlist.chapters.is_empty());
        // 自动选择应是最长播放列表：候选时长降序。
        assert!(
            result
                .resolved
                .candidates
                .windows(2)
                .all(|pair| pair[0].total_duration_ns >= pair[1].total_duration_ns)
        );
    }
}
