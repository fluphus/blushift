//! Blu-ray PlayList (`.mpls`) parser: the **single source of truth for chapter timestamps**.
//!
//! The binary layout implemented here is the real UHD backup layout:
//!
//! ```text
//! MPLS header (40 B)
//!   "MPLS"(4) version(4) playlist_start(4) playlistmark_start(4) extension_start(4) reserved(20)
//! PlayList section
//!   length(4) reserved(2) num_playitems(2) num_subpaths(2)
//!   PlayItem: length(2) Clip_Information_file_name(5) Clip_codec_identifier(4)
//!             flags(2) STC_id_ref(1) IN_time(4, 45 kHz) OUT_time(4, 45 kHz)
//!   SubPath:  length(4) ... (boundary-checked and skipped)
//! PlayListMark section
//!   length(4) number_of_PlayListMarks(2)
//!   Mark: reserved(1) mark_type(1) ref_to_PlayItem(2) mark_time_stamp(4, 45 kHz)
//!         entry_ES_PID(2) duration(4, 45 kHz)
//! ```
//!
//! ISO reading is injected through [`IsoPlaylistProvider`]. [`super::udf_iso`] ships a
//! built-in pure-Rust UDF reader used by the CLI for `.iso` sources; desktop/headless hosts
//! may still inject their own provider. Directory / BDMV / PLAYLIST / direct `.mpls` sources
//! work natively.

use std::path::{Path, PathBuf};

use super::{coded, codes};

/// Maximum MPLS file size (real playlists are < 64 KiB; 4 MiB covers long chapter lists).
pub const MAX_MPLS_BYTES: u64 = 4 * 1024 * 1024;
const HEADER_SIZE: usize = 40;
const PLAYLIST_HEADER_AFTER_LENGTH: usize = 6;
const MIN_PLAYITEM_PAYLOAD: usize = 20;
const MARK_HEADER_AFTER_LENGTH: usize = 2;
const MARK_ENTRY_SIZE: usize = 14;
/// 45 kHz ticks per second (test/diagnostic reference).
#[cfg(test)]
pub const TICKS_PER_SECOND: u64 = 45_000;
pub const MARK_TYPE_ENTRY: u8 = 1;
pub const MARK_TYPE_LINK_POINT: u8 = 2;
pub const MAX_MARKS: usize = 4096;
pub const MAX_PLAY_ITEMS: usize = 4096;
pub const MAX_AUTO_PLAYLISTS: usize = 300;
pub const MAX_SOURCE_CHARS: usize = 4096;

/// A chapter mark (nanoseconds; `start_ns` is relative to the playlist start).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterMark {
    pub index: usize,
    pub start_ns: u64,
    /// Duration field from the MPLS (usually 0 = unknown; nanoseconds).
    pub duration_ns: u64,
}

/// PlayItem information (single-main-track / multi-segment validation, diagnostics).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayItemInfo {
    pub index: usize,
    /// `Clip_Information_file_name` (5 ASCII bytes; e.g. `00003`).
    pub clip_id: String,
    /// Cumulative start of this PlayItem in the playlist (nanoseconds).
    pub start_ns: u64,
    pub in_ns: u64,
    pub out_ns: u64,
    /// `OUT-IN` (nanoseconds; negative values saturate to 0 with a warning).
    pub duration_ns: u64,
    /// `connection_condition` (0 = non-seamless; 5/6 = seamless, common for multi-segment).
    pub connection_condition: u8,
    pub is_multi_angle: bool,
}

/// Diagnostics for every mark (including non-chapter/filtered entries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkInfo {
    pub index: usize,
    pub mark_type: u8,
    pub playitem_ref: u16,
    /// Raw 45 kHz tick count (not reduced by IN; useful for exact diagnostics).
    pub raw_time_ticks: u32,
    /// Nanoseconds derived from the raw timestamp (before subtracting IN).
    pub raw_start_ns: u64,
    /// Playlist-relative nanoseconds; `None` for non-chapter / out-of-range marks.
    pub start_ns: Option<u64>,
    pub duration_ns: u64,
    pub is_chapter: bool,
}

/// Parsed playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    /// Version string (e.g. `0300`).
    pub version: String,
    pub playitems: Vec<PlayItemInfo>,
    /// All marks in file order.
    pub marks: Vec<MarkInfo>,
    /// Only chapter marks (type 1, valid time, sorted/deduplicated).
    pub chapters: Vec<ChapterMark>,
    /// Sum of PlayItem durations (nanoseconds).
    pub total_duration_ns: u64,
    /// Non-fatal diagnostics (Chinese; directly displayable).
    pub warnings: Vec<String>,
}

impl Playlist {
    /// Whether the playlist has more than one PlayItem.
    pub fn is_multi_segment(&self) -> bool {
        self.playitems.len() > 1
    }

    /// Whether any segment has a seamless connection (`connection_condition` 5/6).
    pub fn has_seamless_connection(&self) -> bool {
        self.playitems
            .iter()
            .any(|item| matches!(item.connection_condition, 5 | 6))
    }
}

/// Auto-selection candidate (sorted by total duration descending).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistCandidate {
    pub playlist_id: String,
    pub file_name: String,
    pub total_duration_ns: u64,
    pub playitem_count: usize,
    pub chapter_count: usize,
}

/// Resolved playlist location (disk path or ISO entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPlaylist {
    pub source: String,
    /// Disk path or `iso:<image>::BDMV/PLAYLIST/<id>.mpls`.
    pub playlist_path: String,
    pub iso: bool,
    pub playlist_id: String,
    pub auto_selected: bool,
    pub playlists_scanned: usize,
    pub candidates: Vec<PlaylistCandidate>,
    /// Disk path (None for ISO).
    pub path: Option<PathBuf>,
    /// Playlist bytes already read through an ISO provider.
    pub bytes: Option<Vec<u8>>,
}

/// Scan result (chapter timestamps + diagnostics).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanResult {
    pub source: String,
    pub playlist_path: String,
    pub iso: bool,
    pub playlist_id: Option<String>,
    pub auto_selected: bool,
    pub playlists_scanned: usize,
    pub candidates: Vec<PlaylistCandidate>,
    pub playlist: Playlist,
}

/// Host-provided or built-in ISO playlist reader (see [`super::udf_iso`]).
pub trait IsoPlaylistProvider {
    /// List playlist ids (5-digit strings) available inside the image.
    fn list_playlists(&self) -> Result<Vec<String>, String>;
    /// Read the raw `.mpls` bytes for one playlist id.
    fn read_playlist(&self, playlist_id: &str) -> Result<Vec<u8>, String>;
}

// ---------------------------------------------------------------------------
// 45 kHz → ns
// ---------------------------------------------------------------------------

/// 45 kHz tick → nanoseconds (rounded).
///
/// 1 tick = 1/45000 s = 200_000/9 ns; integer arithmetic avoids floating point error.
pub fn ticks_45k_to_ns(ticks: u32) -> u64 {
    (u64::from(ticks) * 200_000 + 4) / 9
}

/// Nanoseconds → 45 kHz tick (floor; test/diagnostic helper).
#[cfg(test)]
pub fn ns_to_ticks_45k(ns: u64) -> u64 {
    ns.saturating_mul(9) / 200_000
}

// ---------------------------------------------------------------------------
// Bounds-checked byte reads
// ---------------------------------------------------------------------------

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
                '\u{fffd}'
            }
        })
        .collect();
    text.trim().to_string()
}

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

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

struct ParsedPlayItem {
    info: PlayItemInfo,
    in_ticks: u32,
    out_ticks: u32,
}

/// Parse `.mpls` bytes.
pub fn parse_mpls(bytes: &[u8]) -> Result<Playlist, String> {
    if bytes.len() as u64 > MAX_MPLS_BYTES {
        return Err(coded(
            codes::MPLS_TOO_LARGE,
            format!(
                "MPLS 文件过大（{} 字节，上限 {MAX_MPLS_BYTES}）",
                bytes.len()
            ),
        ));
    }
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

    // Extension area is boundary-checked only (real UHD discs carry PIP/BD-J metadata that
    // this feature does not parse).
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
                "章节 mark 出现重复时间戳 {start_ns} ns：只保留一条（避免 mkvpropedit 拒绝重复章节）"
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

    if total_duration_ns > 0 {
        let over = chapters
            .iter()
            .filter(|chapter| chapter.start_ns > total_duration_ns)
            .count();
        if over > 0 {
            warnings.push(format!(
                "有 {over} 个章节起点超过播放列表总时长（{total_duration_ns} ns）：请核对 MPLS 是否为混淆播放列表"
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

    // SubPath area: content is not needed, but boundaries are validated so a corrupt file is
    // not mistaken for a complete playlist.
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
        // 2 B entry_ES_PID + 4 B duration (real disc layout).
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

// ---------------------------------------------------------------------------
// Source resolution
// ---------------------------------------------------------------------------

/// Validate a source string (length / empty / control characters; existence is not checked).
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

/// Normalise `mpls_id`: accepts `800`, `00800`, `00800.mpls` (extension case-insensitive),
/// and returns five digits.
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

/// Recognise a drive reference: `G`, `G:`, `G:\`, `G:/` (case-insensitive); otherwise `None`.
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

fn path_file_name_is(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(expected))
}

fn child_dir_ci(dir: &Path, wanted: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .eq_ignore_ascii_case(wanted)
            && entry.path().is_dir()
        {
            return Some(entry.path());
        }
    }
    None
}

fn is_iso_source(source: &str) -> bool {
    let lower = source.to_ascii_lowercase();
    lower.starts_with("iso:")
        || Path::new(source)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("iso"))
}

fn strip_file_prefix(source: &str) -> &str {
    let lower = source.to_ascii_lowercase();
    if lower.starts_with("file:") {
        &source["file:".len()..]
    } else {
        source
    }
}

fn extract_playlist_id(file: &Path) -> Option<String> {
    let stem = file.file_stem()?.to_str()?;
    normalize_mpls_id(stem).ok()
}

/// Locate the PLAYLIST directory (or the direct `.mpls` file) for a disk source.
fn locate_playlist_dir(source: &str) -> Result<(PathBuf, Option<PathBuf>), String> {
    let source = strip_file_prefix(source);
    if let Some(letter) = parse_drive_reference(source) {
        let root = PathBuf::from(format!("{letter}:\\"));
        if let Some(bdmv) = child_dir_ci(&root, "BDMV") {
            if let Some(playlist) = child_dir_ci(&bdmv, "PLAYLIST") {
                return Ok((playlist, None));
            }
        }
        return Err(coded(
            codes::MPLS_SOURCE_NOT_FOUND,
            format!("光驱 {letter}: 下未找到 BDMV/PLAYLIST 目录"),
        ));
    }
    let path = PathBuf::from(source);
    if path.is_file() {
        if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("mpls"))
        {
            let parent = path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            return Ok((parent, Some(path)));
        }
        return Err(coded(
            codes::MPLS_SOURCE_UNSUPPORTED,
            format!("源文件不是 .mpls：{}", path.display()),
        ));
    }
    if !path.is_dir() {
        return Err(coded(
            codes::MPLS_SOURCE_NOT_FOUND,
            format!("源不存在或不可访问：{}", path.display()),
        ));
    }
    if path_file_name_is(&path, "PLAYLIST") {
        return Ok((path, None));
    }
    if let Some(playlist) = child_dir_ci(&path, "PLAYLIST") {
        return Ok((playlist, None));
    }
    if let Some(bdmv) = child_dir_ci(&path, "BDMV") {
        if let Some(playlist) = child_dir_ci(&bdmv, "PLAYLIST") {
            return Ok((playlist, None));
        }
    }
    if path_file_name_is(&path, "BDMV") {
        if let Some(playlist) = child_dir_ci(&path, "PLAYLIST") {
            return Ok((playlist, None));
        }
    }
    Err(coded(
        codes::MPLS_SOURCE_UNSUPPORTED,
        format!(
            "无法从源定位 BDMV/PLAYLIST（期望盘根/BDMV/PLAYLIST/.mpls）：{}",
            path.display()
        ),
    ))
}

fn sort_candidates(candidates: &mut [PlaylistCandidate]) {
    candidates.sort_by(|left, right| {
        right
            .total_duration_ns
            .cmp(&left.total_duration_ns)
            .then_with(|| left.playlist_id.cmp(&right.playlist_id))
    });
}

/// Resolve a playlist without ISO support (ISO sources return a clear error).
pub fn resolve_playlist(source: &str, mpls_id: Option<&str>) -> Result<ResolvedPlaylist, String> {
    resolve_playlist_with_iso(source, mpls_id, None)
}

/// Resolve a playlist, optionally reading ISO entries through a host-provided provider.
pub fn resolve_playlist_with_iso(
    source: &str,
    mpls_id: Option<&str>,
    provider: Option<&dyn IsoPlaylistProvider>,
) -> Result<ResolvedPlaylist, String> {
    let source = validate_source(source)?;
    let iso_candidate = strip_file_prefix(&source);
    if is_iso_source(iso_candidate) {
        let Some(provider) = provider else {
            return Err(coded(
                codes::MPLS_ISO_READ_FAILED,
                "ISO 来源需要可用的 UDF 播放列表读取回调（CLI 默认使用内置 udf_iso）",
            ));
        };
        let iso_path = iso_candidate
            .get(4..)
            .filter(|_| iso_candidate.to_ascii_lowercase().starts_with("iso:"))
            .unwrap_or(iso_candidate);
        return resolve_iso_playlist(&source, iso_path, mpls_id, provider);
    }

    let (dir, direct_file) = locate_playlist_dir(&source)?;
    if let Some(file) = direct_file {
        let file_id = extract_playlist_id(&file).ok_or_else(|| {
            coded(
                codes::MPLS_PLAYLIST_ID_INVALID,
                format!("无法从文件名识别播放列表 ID：{}", file.display()),
            )
        })?;
        if let Some(requested) = mpls_id {
            let requested = normalize_mpls_id(requested)?;
            if requested != file_id {
                return Err(coded(
                    codes::MPLS_PLAYLIST_ID_MISMATCH,
                    format!(
                        "请求的播放列表 ID {requested} 与源文件 {file_id} 不一致：{}",
                        file.display()
                    ),
                ));
            }
        }
        return Ok(ResolvedPlaylist {
            source,
            playlist_path: file.display().to_string(),
            iso: false,
            playlist_id: file_id,
            auto_selected: false,
            playlists_scanned: 1,
            candidates: Vec::new(),
            path: Some(file),
            bytes: None,
        });
    }

    if let Some(requested) = mpls_id {
        let id = normalize_mpls_id(requested)?;
        let file = dir.join(format!("{id}.mpls"));
        if !file.is_file() {
            return Err(coded(
                codes::MPLS_PLAYLIST_NOT_FOUND,
                format!("播放列表不存在：{}", file.display()),
            ));
        }
        return Ok(ResolvedPlaylist {
            source,
            playlist_path: file.display().to_string(),
            iso: false,
            playlist_id: id,
            auto_selected: false,
            playlists_scanned: 1,
            candidates: Vec::new(),
            path: Some(file),
            bytes: None,
        });
    }

    let mut files = Vec::new();
    let entries = std::fs::read_dir(&dir).map_err(|error| {
        coded(
            codes::MPLS_IO_FAILED,
            format!("读取 PLAYLIST 目录失败（{}）：{error}", dir.display()),
        )
    })?;
    for entry in entries.flatten() {
        if files.len() >= MAX_AUTO_PLAYLISTS {
            break;
        }
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("mpls"))
        {
            files.push(path);
        }
    }
    files.sort();
    let mut parsed = Vec::new();
    let mut candidates = Vec::new();
    let mut scanned = 0usize;
    for file in &files {
        let Ok(bytes) = std::fs::read(file) else {
            continue;
        };
        scanned += 1;
        if let Ok(playlist) = parse_mpls(&bytes) {
            candidates.push(PlaylistCandidate {
                playlist_id: extract_playlist_id(file).unwrap_or_else(|| "?????".to_string()),
                file_name: file
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                total_duration_ns: playlist.total_duration_ns,
                playitem_count: playlist.playitems.len(),
                chapter_count: playlist.chapters.len(),
            });
            parsed.push((file.clone(), playlist.total_duration_ns));
        }
    }
    if parsed.is_empty() {
        return Err(coded(
            codes::MPLS_NO_PLAYLISTS,
            format!("{} 中没有可解析的 .mpls 播放列表", dir.display()),
        ));
    }
    sort_candidates(&mut candidates);
    let chosen_index = parsed
        .iter()
        .enumerate()
        .max_by_key(|(_, (_, duration))| *duration)
        .map(|(index, _)| index)
        .unwrap_or(0);
    let (chosen_file, _) = &parsed[chosen_index];
    let chosen_id = extract_playlist_id(chosen_file).ok_or_else(|| {
        coded(
            codes::MPLS_PLAYLIST_ID_INVALID,
            format!("无法从文件名识别播放列表 ID：{}", chosen_file.display()),
        )
    })?;
    Ok(ResolvedPlaylist {
        source,
        playlist_path: chosen_file.display().to_string(),
        iso: false,
        playlist_id: chosen_id,
        auto_selected: true,
        playlists_scanned: scanned,
        candidates,
        path: Some(chosen_file.clone()),
        bytes: None,
    })
}

fn resolve_iso_playlist(
    source: &str,
    iso_path: &str,
    mpls_id: Option<&str>,
    provider: &dyn IsoPlaylistProvider,
) -> Result<ResolvedPlaylist, String> {
    let available = provider.list_playlists().map_err(|error| {
        coded(
            codes::MPLS_ISO_READ_FAILED,
            format!("读取 ISO 播放列表索引失败：{error}"),
        )
    })?;
    let available = available
        .into_iter()
        .filter_map(|id| normalize_mpls_id(&id).ok())
        .take(MAX_AUTO_PLAYLISTS)
        .collect::<Vec<_>>();

    if let Some(requested) = mpls_id {
        let id = normalize_mpls_id(requested)?;
        let bytes = provider.read_playlist(&id).map_err(|error| {
            coded(
                codes::MPLS_ISO_READ_FAILED,
                format!("读取 ISO 内 {id}.mpls 失败：{error}"),
            )
        })?;
        return Ok(ResolvedPlaylist {
            source: source.to_string(),
            playlist_path: format!("iso:{iso_path}::BDMV/PLAYLIST/{id}.mpls"),
            iso: true,
            playlist_id: id,
            auto_selected: false,
            playlists_scanned: available.len(),
            candidates: Vec::new(),
            path: None,
            bytes: Some(bytes),
        });
    }

    let mut candidates = Vec::new();
    let mut chosen: Option<(String, Vec<u8>, u64)> = None;
    let mut scanned = 0usize;
    for id in available {
        let Ok(bytes) = provider.read_playlist(&id) else {
            continue;
        };
        scanned += 1;
        let Ok(playlist) = parse_mpls(&bytes) else {
            continue;
        };
        candidates.push(PlaylistCandidate {
            playlist_id: id.clone(),
            file_name: format!("{id}.mpls"),
            total_duration_ns: playlist.total_duration_ns,
            playitem_count: playlist.playitems.len(),
            chapter_count: playlist.chapters.len(),
        });
        if chosen
            .as_ref()
            .is_none_or(|(_, _, duration)| playlist.total_duration_ns > *duration)
        {
            chosen = Some((id, bytes, playlist.total_duration_ns));
        }
    }
    sort_candidates(&mut candidates);
    let Some((id, bytes, _)) = chosen else {
        return Err(coded(
            codes::MPLS_NO_PLAYLISTS,
            format!("ISO 中没有可解析的 .mpls 播放列表：{iso_path}"),
        ));
    };
    Ok(ResolvedPlaylist {
        source: source.to_string(),
        playlist_path: format!("iso:{iso_path}::BDMV/PLAYLIST/{id}.mpls"),
        iso: true,
        playlist_id: id,
        auto_selected: true,
        playlists_scanned: scanned,
        candidates,
        path: None,
        bytes: Some(bytes),
    })
}

/// Read the resolved playlist bytes (disk path, or cached ISO bytes).
pub fn read_resolved_playlist_bytes(resolved: &ResolvedPlaylist) -> Result<Vec<u8>, String> {
    if let Some(bytes) = resolved.bytes.as_ref() {
        return Ok(bytes.clone());
    }
    let Some(path) = resolved.path.as_ref() else {
        return Err(coded(
            codes::MPLS_ISO_READ_FAILED,
            "ISO 播放列表字节不可用：请在解析阶段提供 IsoPlaylistProvider",
        ));
    };
    let metadata = std::fs::metadata(path).map_err(|error| {
        coded(
            codes::MPLS_IO_FAILED,
            format!("读取播放列表元数据失败（{}）：{error}", path.display()),
        )
    })?;
    if metadata.len() > MAX_MPLS_BYTES {
        return Err(coded(
            codes::MPLS_TOO_LARGE,
            format!(
                "MPLS 文件过大（{} 字节，上限 {MAX_MPLS_BYTES}）：{}",
                metadata.len(),
                path.display()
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

/// Parse a `.mpls` file.
pub fn parse_mpls_file(path: &Path) -> Result<Playlist, String> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        coded(
            codes::MPLS_IO_FAILED,
            format!("读取 MPLS 元数据失败（{}）：{error}", path.display()),
        )
    })?;
    if metadata.len() > MAX_MPLS_BYTES {
        return Err(coded(
            codes::MPLS_TOO_LARGE,
            format!(
                "MPLS 文件过大（{} 字节，上限 {MAX_MPLS_BYTES}）：{}",
                metadata.len(),
                path.display()
            ),
        ));
    }
    let bytes = std::fs::read(path).map_err(|error| {
        coded(
            codes::MPLS_IO_FAILED,
            format!("读取 MPLS 失败（{}）：{error}", path.display()),
        )
    })?;
    parse_mpls(&bytes)
}

/// Scan a playlist without ISO support.
pub fn scan_playlist(source: &str, mpls_id: Option<&str>) -> Result<ScanResult, String> {
    scan_playlist_with_iso(source, mpls_id, None)
}

/// Scan a playlist, optionally reading ISO entries through a host-provided provider.
pub fn scan_playlist_with_iso(
    source: &str,
    mpls_id: Option<&str>,
    provider: Option<&dyn IsoPlaylistProvider>,
) -> Result<ScanResult, String> {
    let resolved = resolve_playlist_with_iso(source, mpls_id, provider)?;
    let bytes = read_resolved_playlist_bytes(&resolved)?;
    let playlist = parse_mpls(&bytes)?;
    Ok(ScanResult {
        source: resolved.source,
        playlist_path: resolved.playlist_path,
        iso: resolved.iso,
        playlist_id: Some(resolved.playlist_id),
        auto_selected: resolved.auto_selected,
        playlists_scanned: resolved.playlists_scanned,
        candidates: resolved.candidates,
        playlist,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::temp_root;
    use std::collections::BTreeMap;
    use std::fs;

    fn ticks(seconds: u32) -> u32 {
        seconds * 45_000
    }

    /// Build a minimal but structurally valid MPLS file.
    ///
    /// `marks` entries are `(mark_type, playitem_ref, time_seconds, duration_seconds)`.
    fn build_mpls(playitems: &[(u32, u32)], marks: &[(u8, u16, u32, u32)]) -> Vec<u8> {
        let mut playlist = Vec::new();
        let item_bytes = playitems.len() * 22;
        let playlist_len = 6 + item_bytes;
        playlist.extend_from_slice(&(playlist_len as u32).to_be_bytes());
        playlist.extend_from_slice(&0u16.to_be_bytes());
        playlist.extend_from_slice(&(playitems.len() as u16).to_be_bytes());
        playlist.extend_from_slice(&0u16.to_be_bytes());
        for (index, (in_seconds, out_seconds)) in playitems.iter().enumerate() {
            playlist.extend_from_slice(&20u16.to_be_bytes());
            playlist.extend_from_slice(format!("{:05}", index + 1).as_bytes());
            playlist.extend_from_slice(b"M2TS");
            playlist.extend_from_slice(&0u16.to_be_bytes());
            playlist.push(0);
            playlist.extend_from_slice(&ticks(*in_seconds).to_be_bytes());
            playlist.extend_from_slice(&ticks(*out_seconds).to_be_bytes());
        }

        let mut mark_section = Vec::new();
        let mark_len = 2 + marks.len() * 14;
        mark_section.extend_from_slice(&(mark_len as u32).to_be_bytes());
        mark_section.extend_from_slice(&(marks.len() as u16).to_be_bytes());
        for (mark_type, reference, time_seconds, duration_seconds) in marks {
            mark_section.push(0);
            mark_section.push(*mark_type);
            mark_section.extend_from_slice(&reference.to_be_bytes());
            mark_section.extend_from_slice(&ticks(*time_seconds).to_be_bytes());
            mark_section.extend_from_slice(&0u16.to_be_bytes());
            mark_section.extend_from_slice(&ticks(*duration_seconds).to_be_bytes());
        }

        let playlist_start = HEADER_SIZE as u32;
        let mark_start = playlist_start + playlist.len() as u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"MPLS");
        bytes.extend_from_slice(b"0300");
        bytes.extend_from_slice(&playlist_start.to_be_bytes());
        bytes.extend_from_slice(&mark_start.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&[0u8; 20]);
        assert_eq!(bytes.len(), HEADER_SIZE);
        bytes.extend_from_slice(&playlist);
        bytes.extend_from_slice(&mark_section);
        bytes
    }

    #[test]
    fn tick_conversion_round_trips() {
        assert_eq!(ticks_45k_to_ns(45_000), 1_000_000_000);
        assert_eq!(ns_to_ticks_45k(1_000_000_000), 45_000);
        assert_eq!(ticks_45k_to_ns(0), 0);
    }

    #[test]
    fn parse_mpls_maps_marks_to_playlist_relative_nanoseconds() {
        let bytes = build_mpls(
            &[(0, 10), (10, 20)],
            &[
                (1, 0, 2, 5),
                (2, 0, 5, 0),
                (1, 1, 12, 0),
                (1, 0, 11, 0), // beyond playitem OUT
            ],
        );
        let playlist = parse_mpls(&bytes).expect("parse");
        assert_eq!(playlist.version, "0300");
        assert_eq!(playlist.playitems.len(), 2);
        assert_eq!(playlist.total_duration_ns, 20_000_000_000);
        assert!(playlist.is_multi_segment());
        assert!(!playlist.has_seamless_connection());
        assert_eq!(playlist.chapters.len(), 2);
        assert_eq!(playlist.chapters[0].start_ns, 2_000_000_000);
        assert_eq!(playlist.chapters[0].duration_ns, 5_000_000_000);
        assert_eq!(playlist.chapters[1].start_ns, 12_000_000_000);
        assert_eq!(playlist.marks.len(), 4);
        assert_eq!(
            playlist.marks[1].start_ns, None,
            "link point is not a chapter"
        );
        assert!(playlist.warnings.iter().any(|w| w.contains("link point")));
        assert!(playlist.warnings.iter().any(|w| w.contains("OUT_time")));
    }

    #[test]
    fn parse_mpls_deduplicates_chapter_timestamps() {
        let bytes = build_mpls(&[(0, 10)], &[(1, 0, 2, 0), (1, 0, 2, 0), (1, 0, 3, 0)]);
        let playlist = parse_mpls(&bytes).expect("parse");
        assert_eq!(playlist.chapters.len(), 2);
        assert!(playlist
            .warnings
            .iter()
            .any(|warning| warning.contains("重复时间戳")));
    }

    #[test]
    fn parse_mpls_rejects_bad_magic_and_truncation() {
        let error = parse_mpls(b"NOPE").unwrap_err();
        assert!(error.starts_with("[MPLS_TRUNCATED]"), "got: {error}");

        let mut bytes = build_mpls(&[(0, 10)], &[]);
        bytes[0..4].copy_from_slice(b"NOPE");
        let error = parse_mpls(&bytes).unwrap_err();
        assert!(error.starts_with("[MPLS_BAD_MAGIC]"), "got: {error}");

        let mut bytes = build_mpls(&[(0, 10)], &[]);
        bytes.truncate(60);
        assert!(parse_mpls(&bytes).is_err());

        let bytes = build_mpls(&[], &[]);
        let playlist = parse_mpls(&bytes).expect("empty playlist is valid");
        assert_eq!(playlist.playitems.len(), 0);
        assert!(playlist
            .warnings
            .iter()
            .any(|warning| warning.contains("没有可用的章节")));
    }

    #[test]
    fn normalize_mpls_id_accepts_common_forms() {
        assert_eq!(normalize_mpls_id("800").unwrap(), "00800");
        assert_eq!(normalize_mpls_id("00800").unwrap(), "00800");
        assert_eq!(normalize_mpls_id("00800.MPLS").unwrap(), "00800");
        assert!(normalize_mpls_id("").is_err());
        assert!(normalize_mpls_id("123456").is_err());
        assert!(normalize_mpls_id("abc").is_err());
        assert!(normalize_mpls_id("../x").is_err());
    }

    #[test]
    fn drive_reference_parsing_is_strict() {
        assert_eq!(parse_drive_reference("g"), Some('G'));
        assert_eq!(parse_drive_reference("G:"), Some('G'));
        assert_eq!(parse_drive_reference("G:\\"), Some('G'));
        assert_eq!(parse_drive_reference("G:/"), Some('G'));
        assert_eq!(parse_drive_reference("G:relative"), None);
        assert_eq!(parse_drive_reference(""), None);
        assert_eq!(parse_drive_reference("/media/G:"), None);
    }

    #[test]
    fn validate_source_rejects_control_characters() {
        assert!(validate_source("").is_err());
        assert!(validate_source("  /media/disc  ").is_ok());
        assert!(validate_source("bad\0path").is_err());
        assert!(validate_source("bad\npath").is_err());
    }

    fn write_playlist(
        dir: &Path,
        id: &str,
        playitems: &[(u32, u32)],
        marks: &[(u8, u16, u32, u32)],
    ) {
        fs::create_dir_all(dir).expect("playlist dir");
        fs::write(dir.join(format!("{id}.mpls")), build_mpls(playitems, marks)).expect("write");
    }

    #[test]
    fn scan_explicit_and_automatic_selection() {
        let root = temp_root("mpls-scan");
        let playlist_dir = root.join("BDMV").join("PLAYLIST");
        write_playlist(&playlist_dir, "00001", &[(0, 10)], &[(1, 0, 1, 0)]);
        write_playlist(&playlist_dir, "00002", &[(0, 100)], &[(1, 0, 1, 0)]);
        let source = root.display().to_string();

        let explicit = scan_playlist(&source, Some("1")).expect("explicit");
        assert_eq!(explicit.playlist_id.as_deref(), Some("00001"));
        assert_eq!(explicit.playlist.total_duration_ns, 10_000_000_000);
        assert!(!explicit.auto_selected);

        let auto = scan_playlist(&source, None).expect("auto");
        assert_eq!(auto.playlist_id.as_deref(), Some("00002"));
        assert!(auto.auto_selected);
        assert_eq!(auto.playlists_scanned, 2);
        assert_eq!(auto.candidates.len(), 2);
        assert_eq!(auto.candidates[0].playlist_id, "00002");

        // Direct .mpls file source.
        let direct = scan_playlist(&playlist_dir.join("00001.mpls").display().to_string(), None)
            .expect("direct");
        assert_eq!(direct.playlist_id.as_deref(), Some("00001"));
        assert!(!direct.iso);

        // Missing explicit playlist.
        let missing = scan_playlist(&source, Some("9")).unwrap_err();
        assert!(
            missing.starts_with("[MPLS_PLAYLIST_NOT_FOUND]"),
            "got: {missing}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    struct FakeIso {
        entries: BTreeMap<String, Vec<u8>>,
    }

    impl IsoPlaylistProvider for FakeIso {
        fn list_playlists(&self) -> Result<Vec<String>, String> {
            Ok(self.entries.keys().cloned().collect())
        }

        fn read_playlist(&self, playlist_id: &str) -> Result<Vec<u8>, String> {
            self.entries
                .get(playlist_id)
                .cloned()
                .ok_or_else(|| format!("missing {playlist_id}"))
        }
    }

    #[test]
    fn iso_provider_supplies_playlists_without_udf_dependency() {
        let mut entries = BTreeMap::new();
        entries.insert("00001".to_string(), build_mpls(&[(0, 60)], &[(1, 0, 5, 0)]));
        entries.insert(
            "00002".to_string(),
            build_mpls(&[(0, 120)], &[(1, 0, 5, 0)]),
        );
        let provider = FakeIso { entries };

        let result =
            scan_playlist_with_iso("iso:/media/disc.iso", None, Some(&provider)).expect("iso scan");
        assert!(result.iso);
        assert_eq!(result.playlist_id.as_deref(), Some("00002"));
        assert!(result.playlist_path.starts_with("iso:/media/disc.iso::"));
        assert!(result.playlist_path.ends_with("00002.mpls"));
        assert_eq!(result.playlist.chapters.len(), 1);

        let explicit = scan_playlist_with_iso("iso:/media/disc.iso", Some("1"), Some(&provider))
            .expect("explicit iso");
        assert_eq!(explicit.playlist_id.as_deref(), Some("00001"));

        let error = scan_playlist("iso:/media/disc.iso", None).unwrap_err();
        assert!(error.starts_with("[MPLS_ISO_READ_FAILED]"), "got: {error}");
        assert!(error.contains("UDF"));
    }

    #[test]
    fn unsupported_sources_return_stable_codes() {
        let root = temp_root("mpls-unsupported");
        fs::create_dir_all(root.join("plain")).expect("plain dir");
        let error = scan_playlist(&root.join("plain").display().to_string(), None).unwrap_err();
        assert!(
            error.starts_with("[MPLS_SOURCE_UNSUPPORTED]"),
            "got: {error}"
        );

        let error = scan_playlist(&root.join("missing").display().to_string(), None).unwrap_err();
        assert!(error.starts_with("[MPLS_SOURCE_NOT_FOUND]"), "got: {error}");

        let file = root.join("not-a-playlist.txt");
        fs::write(&file, b"x").expect("write");
        let error = scan_playlist(&file.display().to_string(), None).unwrap_err();
        assert!(
            error.starts_with("[MPLS_SOURCE_UNSUPPORTED]"),
            "got: {error}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
