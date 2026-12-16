//! PS3（PlayStation 3）raw-only 解析：盘头扇区 0/1、加密区域表、`PS3_DISC.SFB`、
//! `PARAM.SFO`、`ICON0/PIC0/PIC1` 引用。
//!
//! # 安全边界（P0）
//!
//! - **只读普通文件/目录**：本模块不打开物理光驱设备（`\\.\X:`）、不发 SCSI/SPTI 命令、
//!   不启动外部进程、不联网；先读 raw ISO 的前两个扇区识别，再尝试读取 PARAM.SFO。
//! - **零密钥**：不读取/不推导/不复制 disc key、dkey、IRD、SELF/EBOOT 密钥；加密区域表只
//!   描述「哪些扇区区间是加密的」这一结构，不含任何密钥材料。
//! - **不伪造**：任何解析失败都返回明确结果（`metadataLocked` / `PS3_PROBE_NOT_PS3`），
//!   绝不把随机字节当标题、封面或 TITLE_ID；不是 PNG 的候选图直接丢弃。
//! - **只读扫描**：本模块不提供、不封装任何绕过 Sony 技术措施的能力。
//!
//! 公开格式依据 `docs/PS3-SUPPORT.md`（PS3 Developer Wiki 的公开布局），但 SFB/SFO/盘头
//! 一律按「不可信输入」处理：所有偏移/长度/条目数都做边界与上限校验，任何异常都不 panic。

use std::collections::HashSet;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::Serialize;

use super::{
    DiscKind, MetadataStatus, PlatformConfidence, PlatformError, PlatformEvidence, PlatformIssue,
    PlatformKind, PlatformScan, ScanInputKind,
};

/// PS3 BD 逻辑扇区大小（用户数据 2048 字节）。
pub const PS3_SECTOR_SIZE: u32 = 2048;

/// 扇区 1（盘内字节偏移 `0x800`）的 `PlayStation3` 盘头标识（12 字节 ASCII，后接填充）。
pub const PS3_MAGIC: &[u8] = b"PlayStation3";

/// 识别所需的最小盘头字节数：`0x830`（`PlayStation3` 标识 + 32 字节 Disc ID 字段）。
pub const PS3_HEADER_MIN_BYTES: usize = 0x830;

/// 识别时读取的前缀长度（2 个 2048 字节扇区）。
pub const ISO_PROBE_BYTES: usize = 2 * PS3_SECTOR_SIZE as usize;

/// Disc ID 字段在盘内的绝对偏移（扇区 1 偏移 `0x10`）。
const DISC_ID_OFFSET: usize = 0x810;
/// Disc ID 字段长度（ASCII，右侧空格/NUL 填充）。
const DISC_ID_BYTES: usize = 32;

/// 加密区域表允许的未加密区间上限（超过即视为不可信，不解析）。
pub const MAX_ENCRYPTION_REGIONS: u32 = 16;

/// `PS3_DISC.SFB` 文件大小上限（4 KiB）。
pub const MAX_SFB_BYTES: u64 = 4 * 1024;

/// `PARAM.SFO` 文件大小上限（1 MiB）。
pub const MAX_SFO_BYTES: u64 = 1024 * 1024;

/// SFO 条目数上限（防恶意小文件放大内存/递归）。
pub const MAX_SFO_ENTRIES: usize = 4096;

/// 候选封面图（ICON0/PIC0/PIC1）大小上限：与 archive 现有 8 MiB 封面上限一致。
pub const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

/// PNG 魔数（`\x89PNG\r\n\x1a\n`）：候选图必须先通过该检查。
pub const PNG_MAGIC: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

// ─────────────────────────────────────────────────────────────────────────────
// 解析错误（稳定错误码 `PS3_METADATA_INVALID`；只描述结构问题，不包含任何敏感数据）
// ─────────────────────────────────────────────────────────────────────────────

/// SFB/SFO/盘头解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ps3ParseError {
    /// 输入长度不足。
    Truncated(&'static str),
    /// 输入超过本模块允许的上限。
    TooLarge(&'static str),
    /// 魔数不匹配。
    BadMagic(&'static str),
    /// 偏移/长度越界。
    OutOfBounds(&'static str),
    /// 表结构非法（非单调、条目过多、未 NUL 结尾等）。
    InvalidTable(&'static str),
    /// 非 UTF-8 文本（键名等结构性字段；内容字段按「跳过」处理，不报错）。
    InvalidUtf8(&'static str),
}

impl Ps3ParseError {
    /// 稳定错误码（`docs/PS3-SUPPORT.md`：解析失败/伪造 → 丢弃字段，不崩溃）。
    pub fn code(&self) -> &'static str {
        "PS3_METADATA_INVALID"
    }

    /// 中文说明（可直接展示；不含路径/密钥等敏感信息）。
    pub fn message(&self) -> String {
        match self {
            Self::Truncated(detail) => format!("数据长度不足：{detail}"),
            Self::TooLarge(detail) => format!("数据超过大小上限：{detail}"),
            Self::BadMagic(detail) => format!("魔数不匹配：{detail}"),
            Self::OutOfBounds(detail) => format!("偏移/长度越界：{detail}"),
            Self::InvalidTable(detail) => format!("表结构非法：{detail}"),
            Self::InvalidUtf8(detail) => format!("文本不是合法 UTF-8：{detail}"),
        }
    }
}

impl fmt::Display for Ps3ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}（{}）", self.message(), self.code())
    }
}

impl std::error::Error for Ps3ParseError {}

// ─────────────────────────────────────────────────────────────────────────────
// 盘头（扇区 1）
// ─────────────────────────────────────────────────────────────────────────────

/// 盘头解析结果（只含公开盘面信息，不含任何密钥材料）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscHeader {
    /// Disc ID 字段原始文本（去除右侧空格/NUL；仅 ASCII 可打印字符时才有值）。
    pub disc_id_raw: Option<String>,
    /// 规范化 TITLE_ID（`^[A-Z]{4}-?[0-9]{5}$`，输出带连字符）。
    pub title_id: Option<String>,
    /// 区域提示（由 TITLE_ID 前缀推断；仅展示用）。
    pub region: Option<String>,
}

/// 解析盘头（输入需包含前 `0x830` 字节；ISO 扫描传 4096 字节前缀即可）。
pub fn parse_disc_header(bytes: &[u8]) -> Result<DiscHeader, Ps3ParseError> {
    if bytes.len() < PS3_HEADER_MIN_BYTES {
        return Err(Ps3ParseError::Truncated(
            "盘头不足 0x830 字节（PlayStation3 标识 + Disc ID 字段）",
        ));
    }
    if &bytes[0x800..0x800 + PS3_MAGIC.len()] != PS3_MAGIC {
        return Err(Ps3ParseError::BadMagic(
            "偏移 0x800 未找到 PlayStation3 标识",
        ));
    }
    let disc_id_raw = decode_ascii_field(&bytes[DISC_ID_OFFSET..DISC_ID_OFFSET + DISC_ID_BYTES]);
    let title_id = disc_id_raw.as_deref().and_then(normalize_title_id);
    let region = title_id
        .as_deref()
        .and_then(region_from_title_id)
        .map(str::to_string);
    Ok(DiscHeader {
        disc_id_raw,
        title_id,
        region,
    })
}

/// 把 Disc ID 原始文本规范化为 `XXXX-12345`（也接受无连字符写法）。
///
/// 校验规则与 `docs/PS3-SUPPORT.md` 一致：4 个大写 ASCII 字母 + 可选连字符 + 5 个
/// ASCII 数字；其它一律返回 `None`（不猜测、不做大小写/字符替换）。
pub fn normalize_title_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }
    let (prefix, digits) = match trimmed.split_once('-') {
        Some((prefix, digits)) => {
            if digits.contains('-') {
                return None;
            }
            (prefix, digits)
        }
        None => {
            if trimmed.len() != 9 {
                return None;
            }
            (&trimmed[..4], &trimmed[4..])
        }
    };
    if prefix.len() != 4 || digits.len() != 5 {
        return None;
    }
    if !prefix.bytes().all(|byte| byte.is_ascii_uppercase())
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(format!("{prefix}-{digits}"))
}

/// 仅由 TITLE_ID 前缀推断区域（展示提示；冲突时以盘内字段为准）。
pub fn region_from_title_id(title_id: &str) -> Option<&'static str> {
    let prefix = title_id.split('-').next()?;
    match prefix {
        "BCUS" | "BLUS" => Some("US"),
        "BCES" | "BLES" => Some("EU"),
        "BCJS" | "BLJS" => Some("JP"),
        "BCAS" | "BLAS" => Some("ASIA"),
        "BCKS" | "BLKS" => Some("KR"),
        _ => None,
    }
}

/// 解码定长 ASCII 字段（去右侧空格/NUL；出现非 ASCII 可打印字符时返回 `None`）。
fn decode_ascii_field(bytes: &[u8]) -> Option<String> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    let slice = &bytes[..end];
    if !slice.iter().all(|byte| (0x20..=0x7E).contains(byte)) {
        return None;
    }
    // 已确认全部为 ASCII 可打印字符，`from_utf8` 不会失败。
    let text = std::str::from_utf8(slice).ok()?.trim_end_matches(' ');
    (!text.is_empty()).then(|| text.to_string())
}

// ─────────────────────────────────────────────────────────────────────────────
// 扇区 0：加密区域表（只描述结构，不含密钥）
// ─────────────────────────────────────────────────────────────────────────────

/// 一个半开扇区区间 `[start, end)`（LBA；`encrypted = true` 表示该区间为加密区）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SectorRegion {
    pub start: u64,
    pub end: u64,
    pub encrypted: bool,
}

/// 扇区 0 的加密区域表（公开结构：N 个未加密区间 + 交替加密区间）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptionMap {
    /// 未加密区间数量 `N`（扇区 0 前 4 字节大端）。
    pub region_count: u32,
    /// 已验证单调、未越界的区间序列（仅非空间隙为加密区，至多 `2N-1` 段）。
    pub regions: Vec<SectorRegion>,
    /// 加密区总字节数（展示用；按 2048 字节/扇区计算）。
    pub encrypted_bytes: u64,
    /// 输入容量（扇区数；未知为 `None`）。
    pub total_sectors: Option<u64>,
    /// 最后一个明文区间之后仍有未描述的扇区。
    pub trailing_sectors_unparsed: bool,
}

/// 解析扇区 0 的加密区域表。
///
/// 校验（失败返回明确错误，不 panic、不做部分采用）：
/// - `N <= 16`；
/// - 大端计数后保留 4 字节，偏移 8 起为 N 对大端明文 LBA（含尾扇区）；
/// - 首区间从 0 开始，区间有序且不重叠，允许单扇区；
/// - 已知容量时，尾扇区必须 `< total_sectors`，输出统一为半开区间。
pub fn parse_encryption_map(
    sector0: &[u8],
    total_sectors: Option<u64>,
) -> Result<EncryptionMap, Ps3ParseError> {
    if sector0.len() < 8 {
        return Err(Ps3ParseError::Truncated("扇区 0 不足 8 字节表头"));
    }
    let region_count = u32::from_be_bytes(
        sector0[0..4]
            .try_into()
            .map_err(|_| Ps3ParseError::Truncated("扇区 0 头部读取失败"))?,
    );
    if region_count > MAX_ENCRYPTION_REGIONS {
        return Err(Ps3ParseError::InvalidTable(
            "未加密区间数量 N 超出上限 16（按不可信输入拒绝）",
        ));
    }
    if region_count == 0 {
        return Ok(EncryptionMap {
            region_count: 0,
            regions: Vec::new(),
            encrypted_bytes: 0,
            total_sectors,
            trailing_sectors_unparsed: false,
        });
    }
    let table = sector0
        .get(8..8 + region_count as usize * 8)
        .ok_or(Ps3ParseError::Truncated("加密区域表明文区间被截断"))?;
    let mut regions = Vec::with_capacity(region_count as usize * 2 - 1);
    let mut encrypted_bytes = 0;
    let mut previous_end = 0;
    for (index, entry) in table.chunks_exact(8).enumerate() {
        let start = u64::from(u32::from_be_bytes([entry[0], entry[1], entry[2], entry[3]]));
        let last = u64::from(u32::from_be_bytes([entry[4], entry[5], entry[6], entry[7]]));
        if index == 0 && start != 0 {
            return Err(Ps3ParseError::InvalidTable("边界表未从 0 开始"));
        }
        if start > last || start < previous_end {
            return Err(Ps3ParseError::InvalidTable("明文区间倒置或重叠"));
        }
        if total_sectors.is_some_and(|total| last >= total) {
            return Err(Ps3ParseError::InvalidTable("明文区间尾扇区超出容量"));
        }
        if start > previous_end {
            regions.push(SectorRegion {
                start: previous_end,
                end: start,
                encrypted: true,
            });
            encrypted_bytes += (start - previous_end) * u64::from(PS3_SECTOR_SIZE);
        }
        previous_end = last + 1;
        regions.push(SectorRegion {
            start,
            end: previous_end,
            encrypted: false,
        });
    }
    let trailing_sectors_unparsed = total_sectors.is_some_and(|total| previous_end < total);
    Ok(EncryptionMap {
        region_count,
        regions,
        encrypted_bytes,
        total_sectors,
        trailing_sectors_unparsed,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// PS3_DISC.SFB（公开大端布局；不可信输入，严格边界校验）
// ─────────────────────────────────────────────────────────────────────────────

/// `PS3_DISC.SFB` 解析结果（只取展示所需字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ps3Sfb {
    /// 文件版本字段（偏移 0x04，大端）。
    pub file_version: u32,
    /// 盘内 Disc Title（通常即 TITLE_ID）。
    pub title_id: Option<String>,
    /// 盘内 Disc Version（如 `01.00`）。
    pub disc_version: Option<String>,
}

/// 解析 `PS3_DISC.SFB`（≤4 KiB；偏移/长度全部做边界校验，字符串仅接受 ASCII）。
pub fn parse_ps3_sfb(bytes: &[u8]) -> Result<Ps3Sfb, Ps3ParseError> {
    if bytes.len() as u64 > MAX_SFB_BYTES {
        return Err(Ps3ParseError::TooLarge("PS3_DISC.SFB 超过 4 KiB"));
    }
    if bytes.len() < 0x80 {
        return Err(Ps3ParseError::Truncated("PS3_DISC.SFB 不足 0x80 字节"));
    }
    if &bytes[0..4] != b".SFB" {
        return Err(Ps3ParseError::BadMagic("SFB 魔数 .SFB"));
    }
    let file_version = u32::from_be_bytes(
        bytes[4..8]
            .try_into()
            .map_err(|_| Ps3ParseError::Truncated("SFB 版本字段"))?,
    );
    let title_raw = read_sfb_string(bytes, 0x50, "Disc Title")?;
    let disc_version = read_sfb_string(bytes, 0x70, "Disc Version")?;
    Ok(Ps3Sfb {
        file_version,
        title_id: title_raw.as_deref().and_then(normalize_title_id),
        disc_version,
    })
}

/// 读取 SFB 中「数据偏移/长度」在 `header_offset` 的字符串字段（长度上限 0x10）。
fn read_sfb_string(
    bytes: &[u8],
    header_offset: usize,
    label: &'static str,
) -> Result<Option<String>, Ps3ParseError> {
    if bytes.len() < header_offset + 8 {
        return Err(Ps3ParseError::Truncated("SFB 字段头被截断"));
    }
    let data_offset = u32::from_be_bytes(
        bytes[header_offset..header_offset + 4]
            .try_into()
            .map_err(|_| Ps3ParseError::Truncated("SFB 字段偏移"))?,
    ) as usize;
    let data_len = u32::from_be_bytes(
        bytes[header_offset + 4..header_offset + 8]
            .try_into()
            .map_err(|_| Ps3ParseError::Truncated("SFB 字段长度"))?,
    ) as usize;
    if data_len == 0 {
        return Ok(None);
    }
    if data_len > 0x10 {
        return Err(Ps3ParseError::InvalidTable("SFB 字符串字段长度超过 0x10"));
    }
    let end = data_offset
        .checked_add(data_len)
        .ok_or(Ps3ParseError::OutOfBounds("SFB 字段偏移溢出"))?;
    if data_offset >= bytes.len() || end > bytes.len() {
        return Err(Ps3ParseError::OutOfBounds("SFB 字段超出文件范围"));
    }
    let slice = &bytes[data_offset..end];
    let text_end = slice
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(slice.len());
    let text_bytes = &slice[..text_end];
    if !text_bytes.iter().all(|byte| (0x20..=0x7E).contains(byte)) {
        // 非 ASCII：按无效字段丢弃（不猜测编码），不是结构性错误。
        return Ok(None);
    }
    let text = std::str::from_utf8(text_bytes)
        .map_err(|_| Ps3ParseError::InvalidUtf8(label))?
        .trim_end_matches(' ');
    Ok((!text.is_empty()).then(|| text.to_string()))
}

// ─────────────────────────────────────────────────────────────────────────────
// PARAM.SFO（最小解析：TITLE / TITLE_ID / VERSION / APP_VER / PARENTAL_LEVEL）
// ─────────────────────────────────────────────────────────────────────────────

/// `PARAM.SFO` 中 P0 展示所需字段（未知 key / 非预期 data format 忽略）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ps3Sfo {
    pub title: Option<String>,
    pub title_id: Option<String>,
    pub version: Option<String>,
    pub app_version: Option<String>,
    pub parental_level: Option<u32>,
}

/// 解析 `PARAM.SFO`（≤1 MiB）。
///
/// 结构校验：`\0PSF` 魔数、表偏移在文件内、`key_table_start >= 索引区末尾`、
/// `data_table_start >= key_table_start`、条目数 ≤ 4096、键以 NUL 结尾且在键表内、
/// 键名唯一，每条数据及其分配空间在文件内。内容非 UTF-8 时只跳过该字段。
pub fn parse_ps3_sfo(bytes: &[u8]) -> Result<Ps3Sfo, Ps3ParseError> {
    if bytes.len() as u64 > MAX_SFO_BYTES {
        return Err(Ps3ParseError::TooLarge("PARAM.SFO 超过 1 MiB"));
    }
    if bytes.len() < 20 {
        return Err(Ps3ParseError::Truncated("PARAM.SFO 不足 20 字节头部"));
    }
    if &bytes[0..4] != b"\0PSF" {
        return Err(Ps3ParseError::BadMagic("SFO 魔数 \\0PSF"));
    }
    if read_le_u32(bytes, 4, "SFO 格式版本")? != 0x101 {
        return Err(Ps3ParseError::InvalidTable("SFO 格式版本不是 1.01"));
    }
    let key_table_start = read_le_u32(bytes, 8, "SFO 键表偏移")? as usize;
    let data_table_start = read_le_u32(bytes, 12, "SFO 数据表偏移")? as usize;
    let entry_count = read_le_u32(bytes, 16, "SFO 条目数")? as usize;
    if !(1..=MAX_SFO_ENTRIES).contains(&entry_count) {
        return Err(Ps3ParseError::InvalidTable("SFO 条目数不在 1 到 4096 之间"));
    }
    let entries_end = 20usize
        .checked_add(
            entry_count
                .checked_mul(16)
                .ok_or(Ps3ParseError::OutOfBounds("SFO 索引区长度溢出"))?,
        )
        .ok_or(Ps3ParseError::OutOfBounds("SFO 索引区长度溢出"))?;
    if entries_end > bytes.len() {
        return Err(Ps3ParseError::OutOfBounds("SFO 索引区越过文件末尾"));
    }
    if key_table_start > bytes.len() || data_table_start > bytes.len() {
        return Err(Ps3ParseError::OutOfBounds("SFO 表偏移超出文件范围"));
    }
    if key_table_start < entries_end {
        return Err(Ps3ParseError::InvalidTable("SFO 键表与索引区重叠"));
    }
    if data_table_start < key_table_start {
        return Err(Ps3ParseError::InvalidTable("SFO 数据表早于键表"));
    }

    let mut sfo = Ps3Sfo::default();
    let mut keys = HashSet::with_capacity(entry_count);
    let mut allocations = Vec::with_capacity(entry_count);
    for index in 0..entry_count {
        let base = 20 + index * 16;
        let key_offset = u16::from_le_bytes(
            bytes[base..base + 2]
                .try_into()
                .map_err(|_| Ps3ParseError::Truncated("SFO 键偏移"))?,
        ) as usize;
        let data_format = u16::from_le_bytes(
            bytes[base + 2..base + 4]
                .try_into()
                .map_err(|_| Ps3ParseError::Truncated("SFO 数据格式"))?,
        );
        let data_len = read_le_u32(bytes, base + 4, "SFO 数据长度")? as usize;
        let data_max = read_le_u32(bytes, base + 8, "SFO 数据分配长度")? as usize;
        let data_offset = read_le_u32(bytes, base + 12, "SFO 数据偏移")? as usize;
        if data_max == 0 || data_len > data_max {
            return Err(Ps3ParseError::InvalidTable("SFO 数据长度与分配空间不符"));
        }
        if data_format == 0x0404 && (data_len != 4 || data_max != 4) {
            return Err(Ps3ParseError::InvalidTable("SFO 整数字段不是 4 字节"));
        }

        let key_start = key_table_start
            .checked_add(key_offset)
            .ok_or(Ps3ParseError::OutOfBounds("SFO 键偏移溢出"))?;
        if key_start >= data_table_start {
            return Err(Ps3ParseError::OutOfBounds("SFO 键偏移越界"));
        }
        if key_offset != 0 && bytes[key_start - 1] != 0 {
            return Err(Ps3ParseError::InvalidTable("SFO 键偏移落在其他键内"));
        }
        let key_region = &bytes[key_start..data_table_start];
        let key_end = key_region
            .iter()
            .position(|byte| *byte == 0)
            .ok_or(Ps3ParseError::InvalidTable("SFO 键未以 NUL 结尾"))?;
        let key = std::str::from_utf8(&key_region[..key_end])
            .map_err(|_| Ps3ParseError::InvalidUtf8("SFO 键名"))?;
        if key.is_empty() || key.len() > 255 || !keys.insert(key) {
            return Err(Ps3ParseError::InvalidTable("SFO 键名为空、过长或重复"));
        }

        let data_start = data_table_start
            .checked_add(data_offset)
            .ok_or(Ps3ParseError::OutOfBounds("SFO 数据偏移溢出"))?;
        let allocated_end = data_start
            .checked_add(data_max)
            .filter(|end| *end <= bytes.len())
            .ok_or(Ps3ParseError::OutOfBounds("SFO 数据分配空间越界"))?;
        allocations.push((data_start, allocated_end));
        let data = &bytes[data_start..data_start + data_len];
        if data_format == 0x0204 && data.last() != Some(&0) {
            return Err(Ps3ParseError::InvalidTable("SFO 字符串未以 NUL 结尾"));
        }
        match key {
            "TITLE" => sfo.title = decode_sfo_string(data_format, data),
            "TITLE_ID" => {
                sfo.title_id = decode_sfo_string(data_format, data)
                    .as_deref()
                    .and_then(normalize_title_id);
            }
            "VERSION" => sfo.version = decode_sfo_string(data_format, data),
            "APP_VER" => sfo.app_version = decode_sfo_string(data_format, data),
            "PARENTAL_LEVEL" if data_format == 0x0404 => {
                sfo.parental_level = Some(read_le_u32(data, 0, "SFO PARENTAL_LEVEL")?);
            }
            // 未知 key：忽略（P0 只取展示所需字段，不落整份 SFO）。
            _ => {}
        }
    }
    allocations.sort_unstable();
    if allocations.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err(Ps3ParseError::InvalidTable("SFO 数据分配空间重叠"));
    }
    Ok(sfo)
}

/// 解码 SFO 字符串字段（仅 `0x0004` UTF-8 special / `0x0204` UTF-8 string；其它格式忽略）。
///
/// 非 UTF-8 → 返回 `None`（该字段按不可信丢弃），不使整体解析失败。
fn decode_sfo_string(data_format: u16, data: &[u8]) -> Option<String> {
    if data_format != 0x0004 && data_format != 0x0204 {
        return None;
    }
    let end = data
        .iter()
        .rposition(|byte| *byte != 0)
        .map(|index| index + 1)
        .unwrap_or(0);
    let text = std::str::from_utf8(&data[..end]).ok()?.trim();
    (!text.is_empty() && !text.contains('\0')).then(|| text.to_string())
}

fn read_le_u32(bytes: &[u8], offset: usize, label: &'static str) -> Result<u32, Ps3ParseError> {
    let end = offset
        .checked_add(4)
        .ok_or(Ps3ParseError::OutOfBounds("u32 读取偏移溢出"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or(Ps3ParseError::Truncated(label))?;
    Ok(u32::from_le_bytes(
        slice
            .try_into()
            .map_err(|_| Ps3ParseError::Truncated(label))?,
    ))
}

// ─────────────────────────────────────────────────────────────────────────────
// 可读元数据：封面/背景图引用（只记录路径/大小/PNG 魔数；**不复制**文件）
// ─────────────────────────────────────────────────────────────────────────────

/// 盘内候选图片文件的只读引用（PS3_DISC 内容信息文件；不读取图片正文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataFileRef {
    /// 绝对路径（只读展示；不写入日志）。
    pub path: String,
    pub size_bytes: u64,
    /// 前 8 字节是否为 PNG 魔数。
    pub valid_png: bool,
    /// 是否满足 archive 的封面条件（PNG + >0 字节 + ≤8 MiB）。
    pub cover_eligible: bool,
}

/// 读取候选图片引用：只 stat + 读 8 字节魔数，不读取图片正文、不复制文件。
pub fn read_image_ref(path: &Path) -> Option<MetadataFileRef> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut header = [0u8; 8];
    let mut file = File::open(path).ok()?;
    let mut read = 0usize;
    while read < header.len() {
        match file.read(&mut header[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let valid_png = read == header.len() && header == PNG_MAGIC;
    Some(MetadataFileRef {
        path: path.display().to_string(),
        size_bytes: metadata.len(),
        valid_png,
        cover_eligible: valid_png && metadata.len() > 0 && metadata.len() <= MAX_IMAGE_BYTES,
    })
}

/// PS3 盘内可读元数据（SFO 字段 + ICON0/PIC0/PIC1 引用；`None` = 未读到，不伪造）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ps3Metadata {
    /// 优先 `PARAM.SFO` 的 TITLE；读不到为 `None`。
    pub title: Option<String>,
    pub title_id: Option<String>,
    /// `PARAM.SFO` VERSION（盘版本）。
    pub version: Option<String>,
    /// `PARAM.SFO` APP_VER（应用版本，不能用盘版本替代）。
    pub app_version: Option<String>,
    pub parental_level: Option<u32>,
    /// 内容图标（PS3 唯一强制内容信息文件）。
    pub icon0: Option<MetadataFileRef>,
    pub pic0: Option<MetadataFileRef>,
    pub pic1: Option<MetadataFileRef>,
    /// `PS3_DISC.SFB` 的 Disc Version。
    pub disc_version: Option<String>,
    /// 来源：`sfo` / `sfb` / `mountedVolume` / `discHeader`。
    pub source: String,
}

impl Ps3Metadata {
    fn apply_sfo(&mut self, parsed: &Ps3Sfo) {
        self.title = parsed.title.clone();
        if parsed.title_id.is_some() {
            self.title_id = parsed.title_id.clone();
        }
        self.version = parsed.version.clone();
        self.app_version = parsed.app_version.clone();
        self.parental_level = parsed.parental_level;
        self.source = "sfo".to_string();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 扫描入口（只读普通文件/目录；不访问光驱设备/不启动进程/不联网）
// ─────────────────────────────────────────────────────────────────────────────

/// 扫描一个 raw ISO 文件或 PS3 游戏目录。
///
/// - 普通文件：识别盘头和区域表，再尝试解析镜像中已可读的 PARAM.SFO。
/// - 目录：读 `PS3_DISC.SFB` / `PS3_GAME/PARAM.SFO` / 候选 PNG 引用；不复制任何文件。
///
/// 未识别返回 `Ok(scan)`（`platform = Unknown` + `error = PS3_PROBE_NOT_PS3`）；
/// 路径/IO 问题返回 `Err`。
pub fn scan(path: &Path) -> Result<PlatformScan, PlatformError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        PlatformError::InvalidInput(format!(
            "路径不存在或不可访问（{}）：{error}",
            path.display()
        ))
    })?;
    if metadata.is_dir() {
        scan_mounted_directory(path)
    } else if metadata.is_file() {
        scan_iso_file(path, &metadata)
    } else {
        Err(PlatformError::InvalidInput(
            "路径既不是普通文件（raw ISO）也不是目录（游戏目录）".to_string(),
        ))
    }
}

fn scan_iso_file(path: &Path, metadata: &std::fs::Metadata) -> Result<PlatformScan, PlatformError> {
    let mut scan = PlatformScan::new(path, ScanInputKind::IsoFile);
    scan.size_bytes = Some(metadata.len());
    if metadata.len() < ISO_PROBE_BYTES as u64 {
        scan.warnings
            .push("文件不足 2 个 2048 字节扇区：无法读取扇区 0/1 盘头。".to_string());
        scan.error = Some(PlatformIssue::new(
            "PS3_PROBE_NOT_PS3",
            "文件太小，不可能是 PS3 raw ISO（识别至少需要 4 KiB 盘头）。",
        ));
        return Ok(scan);
    }
    let prefix = read_prefix(path, ISO_PROBE_BYTES)?;
    let total_sectors = metadata.len() / u64::from(PS3_SECTOR_SIZE);
    let header = match parse_disc_header(&prefix) {
        Ok(header) => header,
        Err(error) => {
            scan.error = Some(PlatformIssue::new(
                "PS3_PROBE_NOT_PS3",
                format!(
                    "未识别为 PS3：{}。可能不是 PS3 游戏盘，或该文件不是 PS3 raw ISO。",
                    error.message()
                ),
            ));
            scan.warnings
                .push("未在偏移 0x800 找到 PlayStation3 盘头标识；本版本不猜测平台。".to_string());
            return Ok(scan);
        }
    };

    scan.platform = PlatformKind::Ps3;
    scan.media_family = DiscKind::BluRay;
    scan.title_id = header.title_id.clone();
    scan.region = header.region.clone();
    scan.confidence = if header.title_id.is_some() {
        PlatformConfidence::Strong
    } else {
        PlatformConfidence::Medium
    };
    scan.evidence.push(PlatformEvidence::new(
        "discHeader",
        format!(
            "扇区 1 偏移 0x800 命中 PlayStation3 标识；Disc ID 字段原始值 {:?}",
            header.disc_id_raw.as_deref().unwrap_or("（空或非 ASCII）")
        ),
    ));
    if let Some(title_id) = &scan.title_id {
        scan.evidence.push(PlatformEvidence::new(
            "discHeader.titleId",
            format!(
                "TITLE_ID = {title_id}（区域提示：{}）",
                scan.region.as_deref().unwrap_or("未知")
            ),
        ));
    } else {
        scan.warnings.push(
            "PlayStation3 标识存在，但盘头 Disc ID 不是合法 TITLE_ID：置信度降低为 medium。"
                .to_string(),
        );
    }

    // 加密区域表：异常只警告（不 panic、不越界读取），盘头识别仍成立。
    match parse_encryption_map(&prefix[..PS3_SECTOR_SIZE as usize], Some(total_sectors)) {
        Ok(map) if map.region_count == 0 => {
            scan.evidence.push(PlatformEvidence::new(
                "sectorMap",
                "扇区 0 加密区域表 N=0（未声明未加密区间）".to_string(),
            ));
            scan.encryption = Some(map);
        }
        Ok(map) => {
            scan.evidence.push(PlatformEvidence::new(
                "sectorMap",
                format!(
                    "扇区 0 加密区域表：N={} 个未加密区间、共 {} 段扇区区间、加密区约 {} 字节\
                     （只描述结构，不含任何密钥）",
                    map.region_count,
                    map.regions.len(),
                    map.encrypted_bytes
                ),
            ));
            scan.encryption = Some(map);
        }
        Err(error) => {
            scan.warnings.push(format!(
                "扇区 0 加密区域表解析失败（{}）：不影响盘头识别，但无法展示加密分布。",
                error.message()
            ));
            if scan.confidence == PlatformConfidence::Strong {
                scan.confidence = PlatformConfidence::Medium;
            }
        }
    }

    let mut metadata = Ps3Metadata {
        title_id: scan.title_id.clone(),
        source: "discHeader".to_string(),
        ..Ps3Metadata::default()
    };
    match super::ps3_image::read_sfo(path) {
        Ok(parsed) => {
            if let Some(sfo_id) = &parsed.title_id {
                match &scan.title_id {
                    Some(header_id) if header_id != sfo_id => {
                        scan.confidence = PlatformConfidence::Medium;
                        scan.warnings.push(format!(
                            "盘头 TITLE_ID ({header_id}) 与 PARAM.SFO TITLE_ID ({sfo_id}) 不一致：\
                             保留盘头标识，元数据记录 SFO 标识，请核对镜像身份。"
                        ));
                    }
                    None => {
                        scan.title_id = Some(sfo_id.clone());
                        scan.region = region_from_title_id(sfo_id).map(str::to_string);
                    }
                    _ => {}
                }
            }
            metadata.apply_sfo(&parsed);
            scan.metadata_status = MetadataStatus::Readable;
            scan.evidence.push(PlatformEvidence::new(
                "sfo",
                "镜像内 PS3_GAME/PARAM.SFO 可读；其余文件的加密状态未经验证。",
            ));
        }
        Err(error) => {
            scan.metadata_status = MetadataStatus::Locked;
            scan.warnings.push(format!(
                "镜像内 PS3_GAME/PARAM.SFO 不可读（metadata locked）：{error}"
            ));
        }
    }
    scan.metadata = Some(metadata);
    scan.evidence.push(PlatformEvidence::new(
        "security",
        "扫描未执行解密，也未读取密钥；扇区表只描述布局，不判定当前加密状态。",
    ));
    Ok(scan)
}

fn scan_mounted_directory(path: &Path) -> Result<PlatformScan, PlatformError> {
    let mut scan = PlatformScan::new(path, ScanInputKind::Directory);

    // 定位 PS3_GAME：既接受「光盘根目录」（含子目录 PS3_GAME），也接受直接选中 PS3_GAME。
    let game_dir = if path.join("PS3_GAME").is_dir() {
        Some(path.join("PS3_GAME"))
    } else if path.join("PARAM.SFO").is_file() {
        Some(path.to_path_buf())
    } else {
        None
    };
    let root = match &game_dir {
        Some(game)
            if game == path
                && game
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case("PS3_GAME")) =>
        {
            path.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    };

    let sfb_path = root.join("PS3_DISC.SFB");
    let mut sfb_present = false;
    let mut sfb: Option<Ps3Sfb> = None;
    if sfb_path.is_file() {
        sfb_present = true;
        match read_limited(&sfb_path, MAX_SFB_BYTES) {
            Ok(bytes) => match parse_ps3_sfb(&bytes) {
                Ok(parsed) => {
                    if parsed.title_id.is_some() || parsed.disc_version.is_some() {
                        scan.evidence.push(PlatformEvidence::new(
                            "sfb",
                            format!(
                                "PS3_DISC.SFB 解析成功：TITLE_ID={:?} / Disc Version={:?}",
                                parsed.title_id, parsed.disc_version
                            ),
                        ));
                    }
                    sfb = Some(parsed);
                }
                Err(error) => scan.warnings.push(format!(
                    "PS3_DISC.SFB 解析失败（{}）：已忽略该文件，不猜测字段。",
                    error.message()
                )),
            },
            Err(error) => scan.warnings.push(format!(
                "PS3_DISC.SFB 读取失败（{}）：已忽略该文件。",
                error.to_user_message()
            )),
        }
    }

    let mut markers: Vec<&str> = Vec::new();
    if game_dir.is_some() {
        markers.push("PS3_GAME/");
        scan.evidence.push(PlatformEvidence::new(
            "mountedStructure",
            "找到 PS3_GAME 目录（已挂载/已解包的 PS3 游戏结构）".to_string(),
        ));
    }
    if sfb_present {
        markers.push("PS3_DISC.SFB");
    }
    for extra in ["PS3_UPDATE", "PS3_CONTENT", "PS3_EXTRA", "PS3_VPRM"] {
        if root.join(extra).is_dir() {
            markers.push(extra);
        }
    }
    if game_dir.is_none() && !sfb_present {
        if markers.is_empty() {
            scan.error = Some(PlatformIssue::new(
                "PS3_PROBE_NOT_PS3",
                "未找到 PS3_DISC.SFB 或 PS3_GAME/PARAM.SFO；可能不是 PS3 游戏目录。",
            ));
            scan.warnings.push(
                "本版本不猜测平台：请选择光盘根目录（含 PS3_GAME）或 PS3_GAME 目录。".to_string(),
            );
            return Ok(scan);
        }
        // 只有 PS3_UPDATE / PS3_CONTENT 等辅助目录：证据不足，给 weak 置信度，不视为已确认。
        scan.platform = PlatformKind::Ps3;
        scan.media_family = DiscKind::BluRay;
        scan.confidence = PlatformConfidence::Weak;
        scan.metadata_status = MetadataStatus::Locked;
        scan.evidence.push(PlatformEvidence::new(
            "mountedStructure",
            format!(
                "仅发现 PS3_* 辅助目录（{}），缺少 PS3_DISC.SFB/PS3_GAME：证据不足",
                markers.join(" / ")
            ),
        ));
        scan.warnings.push(
            "只发现 PS3_* 辅助目录、缺少 PS3_DISC.SFB 与 PS3_GAME：置信度 weak，\
             不作为已确认 PS3 光盘（请选择正确根目录后重试）。"
                .to_string(),
        );
        return Ok(scan);
    }

    scan.platform = PlatformKind::Ps3;
    scan.media_family = DiscKind::BluRay;
    scan.confidence = PlatformConfidence::Medium;
    scan.evidence.push(PlatformEvidence::new(
        "mountedStructure",
        format!("卷结构标记：{}", markers.join(" / ")),
    ));

    // 多游戏盘（PS3_GM01..）：P0 只读主 PS3_GAME，其余仅提示，不建多标题卡。
    let multi_game_count = match std::fs::read_dir(&root) {
        Ok(entries) => entries
            .flatten()
            .filter(|entry| {
                entry.path().is_dir()
                    && entry
                        .file_name()
                        .to_string_lossy()
                        .to_ascii_uppercase()
                        .starts_with("PS3_GM")
            })
            .count(),
        Err(_) => 0,
    };
    if multi_game_count > 0 {
        scan.warnings.push(format!(
            "发现 {multi_game_count} 个 PS3_GMxx 多游戏目录：P0 只读取主 PS3_GAME，其余不建卡。"
        ));
    }

    let mut metadata = Ps3Metadata {
        source: "mountedVolume".to_string(),
        ..Ps3Metadata::default()
    };
    let mut sfo_present = false;
    let mut sfo_parsed: Option<Ps3Sfo> = None;
    if let Some(game) = &game_dir {
        let sfo_path = game.join("PARAM.SFO");
        if sfo_path.is_file() {
            sfo_present = true;
            match read_limited(&sfo_path, MAX_SFO_BYTES) {
                Ok(bytes) => match parse_ps3_sfo(&bytes) {
                    Ok(parsed) => {
                        scan.evidence.push(PlatformEvidence::new(
                            "sfo",
                            format!(
                                "PARAM.SFO 解析成功：TITLE={:?} / TITLE_ID={:?} / VERSION={:?} / \
                                 PARENTAL_LEVEL={:?}",
                                parsed.title,
                                parsed.title_id,
                                parsed.version,
                                parsed.parental_level
                            ),
                        ));
                        sfo_parsed = Some(parsed);
                    }
                    Err(error) => scan.warnings.push(format!(
                        "PARAM.SFO 解析失败（{}）：元数据可能位于加密区或文件损坏；已如实标记 \
                         metadata locked，不猜测标题。",
                        error.message()
                    )),
                },
                Err(error) => scan.warnings.push(format!(
                    "PARAM.SFO 读取失败（{}）：不猜测标题。",
                    error.to_user_message()
                )),
            }
        } else {
            scan.warnings.push(
                "未找到 PS3_GAME/PARAM.SFO（可能不在该目录或位于加密区）：metadata locked。"
                    .to_string(),
            );
        }

        // 候选图：只记录路径/大小/PNG 魔数；不读取图片正文、不复制到 archive。
        metadata.icon0 = read_image_ref(&game.join("ICON0.PNG"));
        metadata.pic0 = read_image_ref(&game.join("PIC0.PNG"));
        metadata.pic1 = read_image_ref(&game.join("PIC1.PNG"));
    } else {
        scan.warnings.push(
            "未找到 PS3_GAME 目录：只能从 PS3_DISC.SFB 读取 TITLE_ID/版本，标题与封面不可读。"
                .to_string(),
        );
    }

    if let Some(parsed) = &sfo_parsed {
        metadata.apply_sfo(parsed);
    }
    if let Some(sfb) = &sfb {
        metadata.disc_version = sfb.disc_version.clone();
        if metadata.title_id.is_none() {
            metadata.title_id = sfb.title_id.clone();
            if metadata.source == "mountedVolume" {
                metadata.source = "sfb".to_string();
            }
        }
    }
    scan.title_id = metadata.title_id.clone();
    scan.region = scan
        .title_id
        .as_deref()
        .and_then(region_from_title_id)
        .map(str::to_string);

    push_image_warning(&mut scan, "ICON0.PNG", &metadata.icon0);
    push_image_warning(&mut scan, "PIC0.PNG", &metadata.pic0);
    push_image_warning(&mut scan, "PIC1.PNG", &metadata.pic1);

    scan.metadata_status = if let Some(parsed) = &sfo_parsed {
        let icon_ok = metadata
            .icon0
            .as_ref()
            .map(|icon| icon.valid_png && icon.cover_eligible)
            .unwrap_or(false);
        if parsed.title.is_some() && icon_ok {
            MetadataStatus::Readable
        } else {
            MetadataStatus::Partial
        }
    } else if sfo_present {
        MetadataStatus::Locked
    } else if sfb.is_some() {
        MetadataStatus::Partial
    } else {
        MetadataStatus::Locked
    };
    scan.metadata = Some(metadata);
    Ok(scan)
}

fn push_image_warning(scan: &mut PlatformScan, label: &str, reference: &Option<MetadataFileRef>) {
    match reference {
        None => scan.warnings.push(format!(
            "未找到 {label}（可能不存在或不可读）：不使用随机字节伪造封面。"
        )),
        Some(file) if !file.valid_png => scan.warnings.push(format!(
            "{label} 前 8 字节不是 PNG 魔数：已丢弃，不作为封面（metadata invalid）。"
        )),
        Some(file) if file.size_bytes > MAX_IMAGE_BYTES => scan.warnings.push(format!(
            "{label} 超过 8 MiB 封面上限（{} 字节）：不会作为封面。",
            file.size_bytes
        )),
        Some(_) => {}
    }
}

/// 读取文件头部至多 `limit` 字节（只读；短读不算错误）。
fn read_prefix(path: &Path, limit: usize) -> Result<Vec<u8>, PlatformError> {
    let mut file =
        File::open(path).map_err(|error| PlatformError::Io(format!("打开文件失败：{error}")))?;
    let mut buffer = vec![0u8; limit];
    let mut read = 0usize;
    while read < limit {
        match file.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(PlatformError::Io(format!("读取文件失败：{error}"))),
        }
    }
    buffer.truncate(read);
    Ok(buffer)
}

/// 有上限地读取整个小文件（SFB/SFO）；超过上限返回 `PlatformError::Parse`。
fn read_limited(path: &Path, max_bytes: u64) -> Result<Vec<u8>, PlatformError> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| PlatformError::Io(format!("读取文件元数据失败：{error}")))?;
    if metadata.len() > max_bytes {
        return Err(PlatformError::Parse(format!(
            "文件大小 {} 字节超过上限 {} 字节",
            metadata.len(),
            max_bytes
        )));
    }
    std::fs::read(path).map_err(|error| PlatformError::Io(format!("读取文件失败：{error}")))
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（合成 fixture；绝不访问真实光驱/网络/外部进程）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platforms::test_support::TempDir;

    /// 生成 2 扇区（4096 字节）合成盘头。
    fn synthetic_iso_prefix(title_id: &[u8]) -> Vec<u8> {
        let mut buffer = vec![0u8; ISO_PROBE_BYTES];
        buffer[0x800..0x800 + PS3_MAGIC.len()].copy_from_slice(PS3_MAGIC);
        buffer[0x810..0x810 + title_id.len()].copy_from_slice(title_id);
        for byte in &mut buffer[0x810 + title_id.len()..0x830] {
            *byte = b' ';
        }
        buffer
    }

    #[test]
    fn disc_header_parses_magic_and_normalizes_title_id() {
        let mut prefix = [0u8; 0x831];
        prefix[0x800..0x830]
            .copy_from_slice(b"PlayStation3\0\0\0\0BCES-01584                      ");
        prefix[0x830] = 0xff;
        let header = parse_disc_header(&prefix).expect("应识别 PlayStation3 盘头");
        assert_eq!(header.disc_id_raw.as_deref(), Some("BCES-01584"));
        assert_eq!(header.title_id.as_deref(), Some("BCES-01584"));
        assert_eq!(header.region.as_deref(), Some("EU"));
    }

    #[test]
    fn disc_header_accepts_missing_dash_and_rejects_invalid_ids() {
        let prefix = synthetic_iso_prefix(b"BCES01584");
        let header = parse_disc_header(&prefix).expect("无连字符也应识别");
        assert_eq!(header.title_id.as_deref(), Some("BCES-01584"));

        let prefix = synthetic_iso_prefix(b"bces-01584");
        let header = parse_disc_header(&prefix).expect("魔数仍在");
        assert!(header.title_id.is_none(), "小写前缀不得被猜测修正");
        assert!(header.region.is_none());

        let prefix = synthetic_iso_prefix(b"ABCD-123");
        let header = parse_disc_header(&prefix).expect("魔数仍在");
        assert!(header.title_id.is_none(), "位数不足不得通过");
    }

    #[test]
    fn disc_header_rejects_bad_magic_and_truncated_input() {
        let mut prefix = synthetic_iso_prefix(b"BCES-01584");
        prefix[0x800] = b'X';
        assert!(matches!(
            parse_disc_header(&prefix),
            Err(Ps3ParseError::BadMagic(_))
        ));
        assert!(matches!(
            parse_disc_header(&[0u8; 64]),
            Err(Ps3ParseError::Truncated(_))
        ));
    }

    #[test]
    fn title_id_normalization_and_region_mapping_are_strict() {
        assert_eq!(
            normalize_title_id("BCES-01584").as_deref(),
            Some("BCES-01584")
        );
        assert_eq!(
            normalize_title_id("BCES01584").as_deref(),
            Some("BCES-01584")
        );
        assert_eq!(
            normalize_title_id(" BLUS-30020 ").as_deref(),
            Some("BLUS-30020")
        );
        assert!(normalize_title_id("bces-01584").is_none());
        assert!(normalize_title_id("BCES-0158").is_none());
        assert!(normalize_title_id("BCES-0158X").is_none());
        assert!(normalize_title_id("PlayStation3").is_none());
        assert!(normalize_title_id("").is_none());
        assert!(
            normalize_title_id("ＢＣＥＳ01584").is_none(),
            "全角字符不得通过"
        );

        assert_eq!(region_from_title_id("BCES-01584"), Some("EU"));
        assert_eq!(region_from_title_id("BLUS-30020"), Some("US"));
        assert_eq!(region_from_title_id("BCJS-00001"), Some("JP"));
        assert_eq!(
            region_from_title_id("NPUA80001"),
            None,
            "PSN 内容不是光盘区域"
        );
    }

    #[test]
    fn encryption_map_parses_public_example_and_computes_encrypted_bytes() {
        let sector0 = b"\x00\x00\x00\x03\x00\x00\x00\x00\
                        \x00\x00\x00\x00\x00\x00\x09\x9f\
                        \x00\xa2\x61\x60\x00\xba\x73\xff\
                        \x01\x1d\xdd\xa0\x01\x1f\xdd\xbf";
        let map = parse_encryption_map(sector0, Some(0x11fde00)).expect("合法表应解析");
        assert_eq!(map.region_count, 3);
        let spans: Vec<_> = map
            .regions
            .iter()
            .map(|region| (region.start, region.end, region.encrypted))
            .collect();
        assert_eq!(
            spans,
            [
                (0, 0x9a0, false),
                (0x9a0, 0xa26160, true),
                (0xa26160, 0xba7400, false),
                (0xba7400, 0x11ddda0, true),
                (0x11ddda0, 0x11fddc0, false),
            ]
        );
        let expected = ((0xa26160u64 - 0x9a0) + (0x11ddda0u64 - 0xba7400)) * 2048;
        assert_eq!(map.encrypted_bytes, expected);
        assert!(map.trailing_sectors_unparsed, "末尾未描述扇区应如实标记");
    }

    #[test]
    fn encryption_map_preserves_single_sectors_and_skips_empty_gaps() {
        let sector0 = b"\x00\x00\x00\x03\xde\xad\xbe\xef\
                        \x00\x00\x00\x00\x00\x00\x00\x00\
                        \x00\x00\x00\x02\x00\x00\x00\x02\
                        \x00\x00\x00\x03\x00\x00\x00\x03";
        let map = parse_encryption_map(sector0, Some(4)).expect("单扇区明文和间隙均有效");
        assert_eq!(map.regions.len(), 4);
        for (index, region) in map.regions.iter().enumerate() {
            assert_eq!((region.start, region.end), (index as u64, index as u64 + 1));
            assert_eq!(region.encrypted, index == 1);
        }
        assert_eq!(map.encrypted_bytes, 2048);
        assert!(!map.trailing_sectors_unparsed);
    }

    #[test]
    fn encryption_map_widens_last_lba_before_converting_to_exclusive_end() {
        let sector0 = b"\0\0\0\x01\0\0\0\0\0\0\0\0\xff\xff\xff\xff";
        let map = parse_encryption_map(sector0, Some(1u64 << 32)).unwrap();
        assert_eq!(map.regions[0].end, 1u64 << 32);
        assert!(!map.trailing_sectors_unparsed);
        assert!(parse_encryption_map(sector0, Some(u64::from(u32::MAX))).is_err());
    }

    #[test]
    fn encryption_map_rejects_malicious_tables_without_panicking() {
        // 非单调边界。
        for (start, last) in [(5u32, 20u32), (10, 20), (12, 11)] {
            let mut sector0 = [0u8; 24];
            sector0[0..4].copy_from_slice(&2u32.to_be_bytes());
            sector0[12..16].copy_from_slice(&10u32.to_be_bytes());
            sector0[16..20].copy_from_slice(&start.to_be_bytes());
            sector0[20..24].copy_from_slice(&last.to_be_bytes());
            assert!(matches!(
                parse_encryption_map(&sector0, None),
                Err(Ps3ParseError::InvalidTable(_))
            ));
        }

        // N 超上限。
        let mut sector0 = vec![0u8; PS3_SECTOR_SIZE as usize];
        sector0[0..4].copy_from_slice(&17u32.to_be_bytes());
        assert!(matches!(
            parse_encryption_map(&sector0, None),
            Err(Ps3ParseError::InvalidTable(_))
        ));

        // 边界超出已知容量。
        let mut sector0 = *b"\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\x0a";
        assert!(matches!(
            parse_encryption_map(&sector0, Some(10)),
            Err(Ps3ParseError::InvalidTable(_))
        ));
        assert!(parse_encryption_map(&sector0, Some(11)).is_ok());
        assert!(matches!(
            parse_encryption_map(&sector0[..15], None),
            Err(Ps3ParseError::Truncated(_))
        ));
        sector0[11] = 1;
        assert!(parse_encryption_map(&sector0, None).is_err());

        // 截断/空输入不 panic。
        assert!(parse_encryption_map(&[], None).is_err());
        assert!(parse_encryption_map(&[0, 0, 0, 3], None).is_err());
    }

    // ── 合成 PARAM.SFO builder（测试用；不放宽生产解析器校验） ────────────────

    enum TestSfoField<'a> {
        Text(&'a str, u16),
        Int(u32),
    }

    fn build_sfo(fields: &[(&str, TestSfoField<'_>)]) -> Vec<u8> {
        let key_table_start = 20 + fields.len() * 16;
        let mut keys = Vec::new();
        let mut key_offsets = Vec::new();
        for (key, _) in fields {
            key_offsets.push(keys.len() as u16);
            keys.extend_from_slice(key.as_bytes());
            keys.push(0);
        }
        let data_table_start = key_table_start + keys.len();
        let mut data = Vec::new();
        let mut entries = Vec::new();
        for ((_, field), key_offset) in fields.iter().zip(key_offsets) {
            let (format, payload) = match field {
                TestSfoField::Text(text, format) => {
                    let mut payload = text.as_bytes().to_vec();
                    payload.push(0);
                    (*format, payload)
                }
                TestSfoField::Int(value) => (0x0404u16, value.to_le_bytes().to_vec()),
            };
            let data_offset = data.len() as u32;
            data.extend_from_slice(&payload);
            entries.extend_from_slice(&key_offset.to_le_bytes());
            entries.extend_from_slice(&format.to_le_bytes());
            entries.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            entries.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            entries.extend_from_slice(&data_offset.to_le_bytes());
        }
        let mut output = Vec::new();
        output.extend_from_slice(b"\0PSF");
        output.extend_from_slice(&0x0000_0101u32.to_le_bytes());
        output.extend_from_slice(&(key_table_start as u32).to_le_bytes());
        output.extend_from_slice(&(data_table_start as u32).to_le_bytes());
        output.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        output.extend_from_slice(&entries);
        output.extend_from_slice(&keys);
        output.extend_from_slice(&data);
        output
    }

    #[test]
    fn sfo_parser_reads_required_display_fields() {
        let bytes = build_sfo(&[
            ("TITLE", TestSfoField::Text("Test Game", 0x0204)),
            ("TITLE_ID", TestSfoField::Text("BCES01584", 0x0204)),
            ("VERSION", TestSfoField::Text("01.00", 0x0204)),
            ("APP_VER", TestSfoField::Text("01.02", 0x0204)),
            ("PARENTAL_LEVEL", TestSfoField::Int(3)),
            ("CATEGORY", TestSfoField::Text("DG", 0x0204)),
        ]);
        let sfo = parse_ps3_sfo(&bytes).expect("合法 SFO 应解析");
        assert_eq!(sfo.title.as_deref(), Some("Test Game"));
        assert_eq!(sfo.title_id.as_deref(), Some("BCES-01584"));
        assert_eq!(sfo.version.as_deref(), Some("01.00"));
        assert_eq!(sfo.app_version.as_deref(), Some("01.02"));
        assert_eq!(sfo.parental_level, Some(3));
    }

    #[test]
    fn sfo_parser_never_substitutes_disc_version_for_app_version() {
        let bytes = build_sfo(&[("VERSION", TestSfoField::Text("01.00", 0x0204))]);
        let sfo = parse_ps3_sfo(&bytes).unwrap();
        assert_eq!(sfo.version.as_deref(), Some("01.00"));
        assert_eq!(sfo.app_version, None);
    }

    #[test]
    fn sfo_parser_skips_invalid_utf8_field_instead_of_failing() {
        let mut bytes = build_sfo(&[
            ("TITLE", TestSfoField::Text("Test Game", 0x0204)),
            ("TITLE_ID", TestSfoField::Text("BCES-01584", 0x0204)),
        ]);
        let position = bytes
            .windows(b"Test Game".len())
            .position(|window| window == b"Test Game")
            .expect("应找到 TITLE 数据");
        bytes[position] = 0xFF;
        let sfo = parse_ps3_sfo(&bytes).expect("字段级 UTF-8 失败不应让整体解析失败");
        assert!(sfo.title.is_none(), "非法 UTF-8 字段应被跳过");
        assert_eq!(sfo.title_id.as_deref(), Some("BCES-01584"));
    }

    #[test]
    fn sfo_parser_rejects_bad_magic_truncation_and_out_of_bounds() {
        assert!(matches!(
            parse_ps3_sfo(b"XXXX"),
            Err(Ps3ParseError::Truncated(_))
        ));
        let bytes = build_sfo(&[("TITLE", TestSfoField::Text("Test Game", 0x0204))]);
        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            parse_ps3_sfo(&bad_magic),
            Err(Ps3ParseError::BadMagic(_))
        ));
        // 截掉数据表尾部：数据范围越界 → 明确错误而不是 panic。
        let truncated = &bytes[..bytes.len() - 2];
        assert!(matches!(
            parse_ps3_sfo(truncated),
            Err(Ps3ParseError::OutOfBounds(_)) | Err(Ps3ParseError::Truncated(_))
        ));
    }

    #[test]
    fn sfo_parser_rejects_corrupt_indices_keys_and_allocations() {
        let bytes = build_sfo(&[
            ("TITLE", TestSfoField::Text("Title", 0x0204)),
            ("PARENTAL_LEVEL", TestSfoField::Int(3)),
        ]);
        for (offset, value) in [
            (4, 0),
            (8, 20),
            (12, 51),
            (16, 0),
            (16, u32::MAX),
            (24, 5),
            (24, 7),
            (28, u32::MAX),
            (32, u32::MAX),
            (40, 3),
            (48, 5),
        ] {
            let mut corrupt = bytes.clone();
            corrupt[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            assert!(
                parse_ps3_sfo(&corrupt).is_err(),
                "未拒绝偏移 {offset} 的损坏值"
            );
        }
        for key_offset in [0u16, 1, 5, u16::MAX] {
            let mut corrupt = bytes.clone();
            corrupt[36..38].copy_from_slice(&key_offset.to_le_bytes());
            assert!(parse_ps3_sfo(&corrupt).is_err());
        }
        let mut unterminated = bytes;
        let data_start = read_le_u32(&unterminated, 12, "数据表").unwrap() as usize;
        unterminated[data_start - 1] = b'X';
        assert!(parse_ps3_sfo(&unterminated).is_err());
    }

    // ── 合成 PS3_DISC.SFB builder ───────────────────────────────────────────

    fn build_sfb(title_id: &str, disc_version: &str) -> Vec<u8> {
        let title_offset = 0x220usize;
        let version_offset = 0x230usize;
        let mut output = vec![0u8; 0x240];
        output[0..4].copy_from_slice(b".SFB");
        output[4..8].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        output[0x20..0x20 + 11].copy_from_slice(b"HYBRID_FLAG");
        output[0x30..0x34].copy_from_slice(&0x200u32.to_be_bytes());
        output[0x34..0x38].copy_from_slice(&0x20u32.to_be_bytes());
        output[0x40..0x48].copy_from_slice(b"TITLE_ID");
        output[0x50..0x54].copy_from_slice(&(title_offset as u32).to_be_bytes());
        output[0x54..0x58].copy_from_slice(&0x10u32.to_be_bytes());
        output[0x60..0x60 + 7].copy_from_slice(b"VERSION");
        output[0x70..0x74].copy_from_slice(&(version_offset as u32).to_be_bytes());
        output[0x74..0x78].copy_from_slice(&0x10u32.to_be_bytes());
        output[title_offset..title_offset + title_id.len()].copy_from_slice(title_id.as_bytes());
        output[version_offset..version_offset + disc_version.len()]
            .copy_from_slice(disc_version.as_bytes());
        output
    }

    #[test]
    fn sfb_parser_reads_title_id_and_disc_version() {
        let bytes = build_sfb("BCES-01584", "01.00");
        let sfb = parse_ps3_sfb(&bytes).expect("合法 SFB 应解析");
        assert_eq!(sfb.file_version, 0x0001_0000);
        assert_eq!(sfb.title_id.as_deref(), Some("BCES-01584"));
        assert_eq!(sfb.disc_version.as_deref(), Some("01.00"));

        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert!(matches!(
            parse_ps3_sfb(&bad),
            Err(Ps3ParseError::BadMagic(_))
        ));
        assert!(matches!(
            parse_ps3_sfb(&bytes[..0x40]),
            Err(Ps3ParseError::Truncated(_))
        ));
    }

    // ── 端到端（纯文件）扫描 ────────────────────────────────────────────────

    #[test]
    fn iso_scan_recognizes_ps3_and_marks_metadata_locked() {
        let temp = TempDir::new("ps3-iso-strong");
        let path = temp.path().join("game.iso");
        std::fs::write(&path, synthetic_iso_prefix(b"BCES-01584")).expect("写入合成 ISO");
        let scan = scan(&path).expect("扫描合成 ISO 不应失败");
        assert_eq!(scan.platform, PlatformKind::Ps3);
        assert_eq!(scan.confidence, PlatformConfidence::Strong);
        assert_eq!(scan.media_family, DiscKind::BluRay);
        assert_eq!(scan.title_id.as_deref(), Some("BCES-01584"));
        assert_eq!(scan.region.as_deref(), Some("EU"));
        assert_eq!(scan.size_bytes, Some(ISO_PROBE_BYTES as u64));
        assert_eq!(scan.sector_size, 2048);
        assert_eq!(scan.metadata_status, MetadataStatus::Locked);
        assert!(scan.error.is_none());
        assert!(scan.encryption.is_some());
        assert!(scan.metadata.is_some());
        assert!(
            scan.warnings
                .iter()
                .any(|warning| warning.contains("metadata locked"))
        );
        assert!(
            scan.evidence
                .iter()
                .any(|evidence| evidence.kind == "discHeader")
        );
    }

    #[test]
    fn iso_scan_reads_sfo_independently_of_the_declared_encryption_map() {
        let temp = TempDir::new("ps3-iso-sfo");
        let path = temp.path().join("game.iso");
        let fixture = crate::platforms::test_fixtures::build_synthetic_ps3_udf_iso();
        std::fs::write(&path, &fixture.image).unwrap();
        let locked = scan(&path).unwrap();
        assert_eq!(locked.metadata_status, MetadataStatus::Locked);
        assert_eq!(locked.metadata.unwrap().source, "discHeader");

        std::fs::write(&path, &fixture.plain).unwrap();
        let readable = scan(&path).unwrap();
        assert_eq!(readable.metadata_status, MetadataStatus::Readable);
        assert_eq!(readable.encryption, locked.encryption);
        let map = readable.encryption.unwrap();
        assert_eq!((map.regions[1].start, map.regions[1].end), (330, 460));
        assert_eq!(map.encrypted_bytes, 130 * 2048);
        assert!(!map.trailing_sectors_unparsed);
        assert!(readable.evidence.iter().any(|item| item.kind == "sfo"));
        let metadata = readable.metadata.unwrap();
        assert_eq!(metadata.source, "sfo");
        assert_eq!(metadata.title.as_deref(), Some("Synthetic Test Game"));
        assert_eq!(metadata.title_id.as_deref(), Some("BCES-01584"));
        assert_eq!(metadata.version.as_deref(), Some("01.00"));
        assert_eq!(metadata.app_version.as_deref(), Some("01.01"));
        assert_eq!(metadata.parental_level, Some(3));
    }

    #[test]
    fn iso_scan_flags_conflicting_ids_and_fills_missing_disc_id() {
        let temp = TempDir::new("ps3-iso-id");
        let path = temp.path().join("game.iso");
        let mut image = crate::platforms::test_fixtures::build_synthetic_ps3_udf_iso().plain;
        image[0x810..0x81a].copy_from_slice(b"BLUS-30020");
        std::fs::write(&path, &image).unwrap();
        let conflict = scan(&path).unwrap();
        assert_eq!(conflict.metadata_status, MetadataStatus::Readable);
        assert_eq!(conflict.confidence, PlatformConfidence::Medium);
        assert_eq!(conflict.title_id.as_deref(), Some("BLUS-30020"));
        assert_eq!(conflict.region.as_deref(), Some("US"));
        assert_eq!(
            conflict.metadata.unwrap().title_id.as_deref(),
            Some("BCES-01584")
        );
        assert!(
            conflict.warnings.iter().any(|warning| {
                warning.contains("BLUS-30020") && warning.contains("BCES-01584")
            })
        );

        image[0x810..0x830].fill(0);
        std::fs::write(&path, image).unwrap();
        let fallback = scan(&path).unwrap();
        assert_eq!(fallback.metadata_status, MetadataStatus::Readable);
        assert_eq!(fallback.title_id.as_deref(), Some("BCES-01584"));
        assert_eq!(fallback.region.as_deref(), Some("EU"));
    }

    #[test]
    fn non_ps3_and_too_small_files_are_reported_without_guessing() {
        let temp = TempDir::new("ps3-iso-not-ps3");
        let path = temp.path().join("not-ps3.iso");
        std::fs::write(&path, vec![0u8; ISO_PROBE_BYTES]).expect("写入非 PS3 文件");
        let report = scan(&path).expect("无法识别不是 IO 错误");
        assert_eq!(report.platform, PlatformKind::Unknown);
        assert_eq!(report.confidence, PlatformConfidence::None);
        assert_eq!(
            report.error.as_ref().map(|issue| issue.code.as_str()),
            Some("PS3_PROBE_NOT_PS3")
        );
        assert!(report.metadata.is_none());

        let small = temp.path().join("small.bin");
        std::fs::write(&small, vec![0u8; 100]).expect("写入小文件");
        let report = scan(&small).expect("小文件不是 IO 错误");
        assert_eq!(report.platform, PlatformKind::Unknown);
        assert_eq!(
            report.error.as_ref().map(|issue| issue.code.as_str()),
            Some("PS3_PROBE_NOT_PS3")
        );
    }

    #[test]
    fn directory_scan_reads_sfo_and_image_refs_without_copying() {
        let temp = TempDir::new("ps3-dir-readable");
        let root = temp.path().join("PS3VOLUME");
        let game = root.join("PS3_GAME");
        std::fs::create_dir_all(&game).expect("创建 PS3_GAME");
        std::fs::write(
            game.join("PARAM.SFO"),
            build_sfo(&[
                ("TITLE", TestSfoField::Text("Test Game", 0x0204)),
                ("TITLE_ID", TestSfoField::Text("BCES-01584", 0x0204)),
                ("VERSION", TestSfoField::Text("01.00", 0x0204)),
                ("APP_VER", TestSfoField::Text("01.03", 0x0204)),
                ("PARENTAL_LEVEL", TestSfoField::Int(5)),
            ]),
        )
        .expect("写入 PARAM.SFO");
        let mut png = PNG_MAGIC.to_vec();
        png.extend_from_slice(&[0u8; 32]);
        std::fs::write(game.join("ICON0.PNG"), &png).expect("写入 ICON0");
        std::fs::write(game.join("PIC1.PNG"), b"not-a-png").expect("写入坏 PIC1");
        std::fs::write(root.join("PS3_DISC.SFB"), build_sfb("BCES-01584", "01.00"))
            .expect("写入 SFB");

        let before = std::fs::read_dir(&game).expect("列出目录").count();
        let scan = scan(&root).expect("扫描目录不应失败");
        let after = std::fs::read_dir(&game).expect("列出目录").count();
        assert_eq!(before, after, "扫描不得复制/新增任何文件");

        assert_eq!(scan.platform, PlatformKind::Ps3);
        assert_eq!(scan.confidence, PlatformConfidence::Medium);
        assert_eq!(scan.metadata_status, MetadataStatus::Readable);
        assert_eq!(scan.title_id.as_deref(), Some("BCES-01584"));
        assert_eq!(scan.region.as_deref(), Some("EU"));
        assert!(scan.error.is_none());
        let metadata = scan.metadata.as_ref().expect("应有元数据");
        assert_eq!(metadata.title.as_deref(), Some("Test Game"));
        assert_eq!(metadata.version.as_deref(), Some("01.00"));
        assert_eq!(metadata.app_version.as_deref(), Some("01.03"));
        assert_eq!(metadata.parental_level, Some(5));
        assert_eq!(metadata.disc_version.as_deref(), Some("01.00"));
        assert_eq!(metadata.source, "sfo");
        let icon = metadata.icon0.as_ref().expect("应识别 ICON0");
        assert!(icon.valid_png && icon.cover_eligible);
        assert_eq!(icon.size_bytes, png.len() as u64);
        let pic1 = metadata.pic1.as_ref().expect("应识别 PIC1");
        assert!(!pic1.valid_png, "非 PNG 必须标记无效");
        assert!(
            scan.warnings
                .iter()
                .any(|warning| warning.contains("PIC1.PNG"))
        );
        assert!(scan.evidence.iter().any(|evidence| evidence.kind == "sfo"));
    }

    #[test]
    fn directory_scan_without_sfo_is_locked_and_non_ps3_dir_is_unknown() {
        let temp = TempDir::new("ps3-dir-partial");
        let root = temp.path().join("PS3VOLUME");
        std::fs::create_dir_all(root.join("PS3_GAME")).expect("创建 PS3_GAME");
        let report = scan(&root).expect("扫描目录不应失败");
        assert_eq!(report.platform, PlatformKind::Ps3);
        assert_eq!(report.metadata_status, MetadataStatus::Locked);
        assert!(report.title_id.is_none());

        let other = temp.path().join("random-dir");
        std::fs::create_dir_all(&other).expect("创建普通目录");
        let report = scan(&other).expect("扫描普通目录不应失败");
        assert_eq!(report.platform, PlatformKind::Unknown);
        assert_eq!(
            report.error.as_ref().map(|issue| issue.code.as_str()),
            Some("PS3_PROBE_NOT_PS3")
        );
    }

    #[test]
    fn directory_scan_accepts_selected_ps3_game_folder() {
        let temp = TempDir::new("ps3-dir-game-folder");
        let game = temp.path().join("PS3_GAME");
        std::fs::create_dir_all(&game).expect("创建 PS3_GAME");
        std::fs::write(
            game.join("PARAM.SFO"),
            build_sfo(&[("TITLE", TestSfoField::Text("Game Only", 0x0204))]),
        )
        .expect("写入 PARAM.SFO");
        let scan = scan(&game).expect("直接选择 PS3_GAME 也应可扫描");
        assert_eq!(scan.platform, PlatformKind::Ps3);
        assert!(scan.metadata.as_ref().and_then(|m| m.title.as_deref()) == Some("Game Only"));
    }

    #[test]
    fn image_ref_rejects_missing_files_and_flags_oversize_png() {
        assert!(read_image_ref(Path::new("Z:\\nope\\ICON0.PNG")).is_none());

        let temp = TempDir::new("ps3-image-oversize");
        let path = temp.path().join("PIC1.PNG");
        // 只写入 PNG 头，再用 set_len 声明超过 8 MiB 的大小（不实际分配大内存）。
        let mut file = std::fs::File::create(&path).expect("创建文件");
        std::io::Write::write_all(&mut file, &PNG_MAGIC).expect("写入 PNG 头");
        file.set_len(MAX_IMAGE_BYTES + 1).expect("设置文件长度");
        drop(file);
        let reference = read_image_ref(&path).expect("应返回引用");
        assert!(reference.valid_png);
        assert!(!reference.cover_eligible, "超过 8 MiB 不得作为封面");
    }
}
