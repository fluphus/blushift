//! 官方 AccurateRip Drive Offsets 表（`DriveOffsets.bin`）解析与光驱型号匹配。
//!
//! ## 数据格式（已用 `research/tmp/DriveOffsets.bin` 只读验证）
//!
//! - 无文件头；文件大小必须是 `0x45 = 69` 字节记录的整数倍；
//! - 每条记录：
//!   - `int16 LE`：读偏移（read offset correction，单位 sample，可负）；
//!   - `33` 字节 ASCII：名称，形如 `"PIONEER  - BD-RW   BDR-UD04"`
//!     （厂商 8 字符 + `" - "` + 型号；无厂商时形如 `"- 16X12 DVD DUAL"`；
//!     尾部 `0x00` / 空格填充）；
//!   - `34` 字节 misc：前 4 字节 `u32 LE` = 提交次数（同名条目多条时取最大者；
//!     官方 HTML 表里的百分比我方不解析）；其余 30 字节在 4916 条快照中恒为 0。
//! - 官方快照（2026-11 抓取）为 `339,204 B = 4916 × 0x45`，4916 个名称互不相同，
//!   但**空白归一化后存在 80 组同名**（例如 `ASUS     -   DRW-24B1ST` 与
//!   `ASUS     - DRW-24B1ST`）→ 必须按提交次数取主记录，不能取第一条；
//!   另有脏条目 `PIONEER  -  BDR-UD04` = +6（仅 1 次提交），正确条目
//!   `PIONEER  - BD-RW   BDR-UD04` = **+667（255 次提交）**。
//!   提交次数**无 255 饱和**：该快照最大值为 **518**（`PIONEER - DVD-RW DVR-221L`），
//!   259/269/515/517/518 等大于 255 的值都存在（旧文档写「饱和 255」是错的）。
//!
//! ## 匹配策略
//!
//! 输入是 SCSI INQUIRY 的 vendor(8) + product(16) 原始字符串。依次尝试：
//!
//! 1. 精确规范化键 `norm(vendor) | norm(product)`；
//! 2. 去掉接口前缀（USB / USB2.0 / SATA / IEEE1394 ...，要求词边界）后的变体；
//! 3. 厂商为空或无分隔符的整名键（表内 `"- 16X12 DVD DUAL"` 之类条目）。
//!
//! `norm()` = 转大写 ASCII、连续空白折叠为单个空格、去首尾空白。命中多条时取
//! `submissions` 最大者；同名记录若 offset 不同且最高提交数并列则视为无法判定
//! （返回 `None`，不按文件顺序取首条）；未命中返回 `None`，可用
//! [`DriveOffsetTable::suggestions`]
//! 给 UI 展示候选：**同厂商优先**（同厂商内再分「型号命中」优先），跨厂商模糊
//! 匹配只做「表内型号包含查询型号」且查询型号 ≥ 4 字符（不做反向子串，否则表内
//! `product="RW"` 的 `DVD - RW` 会抢在正确 Pioneer 记录之前）。**绝不猜测/硬编码
//! 偏移**（如"Pioneer 一律 +667"）。

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 单条记录字节数。
pub const RECORD_SIZE: usize = 0x45;
/// 名称字段字节数。
pub const NAME_SIZE: usize = 0x21;
/// misc 字段字节数（前 4 字节为提交次数）。
pub const MISC_SIZE: usize = 34;
/// 名称字段相对记录起点的偏移。
const NAME_OFFSET: usize = 2;
/// misc 字段相对记录起点的偏移。
const MISC_OFFSET: usize = NAME_OFFSET + NAME_SIZE;

/// 表内一条光驱读偏移记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveOffsetEntry {
    /// 读偏移校正值（samples，可负）。
    pub offset: i32,
    /// 原始名称（已去除尾部 NUL / 空格）。
    pub name: String,
    /// 提交次数（同一型号多条记录时的置信度依据；官方 2026-11 快照最大值 518，
    /// 不存在 255 饱和）。
    pub submissions: u32,
    /// 提交一致百分比（0..=100）。
    ///
    /// **69 字节二进制表不含该字段**；仅当同时读到官方 HTML 快照（R93 自动更新保留
    /// 的 `html_snapshot`，或与表同目录的开发期 `accuraterip-driveoffsets.htm`）时
    /// 由 [`DriveOffsetTable::apply_percent_records`] 填补；否则为 `None`（不伪造）。
    pub percent: Option<u8>,
}

/// 匹配结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedOffset {
    /// 读偏移校正值。
    pub offset: i32,
    /// 提交次数。
    pub submissions: u32,
    /// 提交一致百分比（同 [`DriveOffsetEntry::percent`]：仅 HTML 快照可用时非 `None`）。
    pub percent: Option<u8>,
    /// 命中的官方表名称（展示给用户，便于核对）.
    pub matched_name: String,
    /// 是否规范化后的精确匹配（`false` 表示用了接口前缀/整名等容错回退）。
    pub exact: bool,
}

/// 偏移表来源（R93：结果/log 记录 `bundled` / `userTable` / `imported` / `autoSynced` / `manual`）。
///
/// 与 [`crate::cd::log::OffsetSource`] 的区别：后者表示**这次抓轨的偏移值**是怎么来的
/// （官方表命中/用户覆盖/默认 0），本枚举表示**表本身**的来源；两者组合才能完整描述
/// 「偏移是否可信、表数据是否新鲜」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum OffsetTableOrigin {
    /// 无法判定（旧测试夹具 / 裸 `parse`）。
    #[default]
    Unknown,
    /// 随离线包/便携目录内置的官方快照。
    Bundled,
    /// 用户自行放置的表（`deps`/`data` 目录，无 sidecar）。
    UserTable,
    /// 用户通过 UI「导入官方 DriveOffsets.bin」写入的表（有 sidecar）。
    Imported,
    /// 自动更新从 AccurateRip 公开表格同步写入的表（有 sidecar）。
    AutoSynced,
    /// `BLUSHIFT_DRIVEOFFSETS` 环境变量显式指定的表。
    Manual,
}

impl OffsetTableOrigin {
    /// 展示文本（log/UI 共用；不捏造来源）。
    pub fn label(self) -> &'static str {
        match self {
            OffsetTableOrigin::Unknown => "unknown origin (unverified)",
            OffsetTableOrigin::Bundled => "bundled snapshot",
            OffsetTableOrigin::UserTable => "user-provided table",
            OffsetTableOrigin::Imported => "imported official DriveOffsets.bin",
            OffsetTableOrigin::AutoSynced => "auto-synced from AccurateRip public table",
            OffsetTableOrigin::Manual => "manually selected table (BLUSHIFT_DRIVEOFFSETS)",
        }
    }

    /// 稳定字符串（DTO/state 用；与 serde camelCase 值一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            OffsetTableOrigin::Unknown => "unknown",
            OffsetTableOrigin::Bundled => "bundled",
            OffsetTableOrigin::UserTable => "userTable",
            OffsetTableOrigin::Imported => "imported",
            OffsetTableOrigin::AutoSynced => "autoSynced",
            OffsetTableOrigin::Manual => "manual",
        }
    }
}

impl fmt::Display for OffsetTableOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

/// DriveOffsets 表。
#[derive(Debug, Clone, Default)]
pub struct DriveOffsetTable {
    entries: Vec<DriveOffsetEntry>,
    /// 规范化 key → 记录下标（同一 key 可能对应多条记录）。**Tier 1**：最高优先级，
    /// 与历史行为完全一致（不做厂商别名/标点改写）。
    index: HashMap<String, Vec<usize>>,
    /// Tier 2 别名 key → 记录下标：厂商别名归一（HL-DT-ST/LG → LG ELECTRONICS 等）
    /// + 型号 `/` → `-`。仅当 Tier 1 无命中时才查询，避免回归。
    alias_index: HashMap<String, Vec<usize>>,
    /// 表来源（R93；裸 [`DriveOffsetTable::parse`] 为 `Unknown`）。
    origin: OffsetTableOrigin,
    /// 快照日期（RFC 3339 / `YYYY-MM-DD`；来自 sidecar，未知为 `None`）。
    snapshot_date: Option<String>,
    /// 表文件路径（加载时设置；内存表为 `None`）。
    source_path: Option<PathBuf>,
}

/// 解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OffsetTableError {
    /// 空文件（或空字节切片）。
    Empty,
    /// 文件长度不是 0x45 的整数倍。
    BadLength { bytes: usize, remainder: usize },
    /// 读取失败（IO 错误信息）。
    Io(String),
}

impl fmt::Display for OffsetTableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OffsetTableError::Empty => write!(f, "DriveOffsets.bin 为空"),
            OffsetTableError::BadLength { bytes, remainder } => write!(
                f,
                "DriveOffsets.bin 长度 {bytes} 不是 {RECORD_SIZE} 的整数倍（余 {remainder}）"
            ),
            OffsetTableError::Io(message) => write!(f, "读取 DriveOffsets.bin 失败：{message}"),
        }
    }
}

impl Error for OffsetTableError {}

/// 规范化名称：大写 ASCII、连续空白折叠为单空格、去首尾空白。
pub fn normalize_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.extend(ch.to_uppercase());
    }
    out
}

/// 把官方表的名称拆成 `(vendor, product)`。
///
/// 规则（与数据格式文档一致）：
/// - 名称以 `"- "` 开头（无厂商）→ vendor 为空、product 为其余部分；
/// - 否则在第一个 `" - "` 处拆分；
/// - 没有分隔符 → 整体视为 product，vendor 为空。
pub fn split_vendor_product(name: &str) -> (String, String) {
    let trimmed = name.trim();
    if let Some(rest) = trimmed.strip_prefix("- ") {
        return (String::new(), rest.trim().to_string());
    }
    if let Some((vendor, product)) = trimmed.split_once(" - ") {
        return (vendor.trim().to_string(), product.trim().to_string());
    }
    (String::new(), trimmed.to_string())
}

/// 由 INQUIRY vendor/product 构造规范化匹配键（`vendor|product`，大写）。
pub fn canonical_key(vendor: &str, product: &str) -> String {
    format!("{}|{}", normalize_name(vendor), normalize_name(product))
}

/// 型号标点规范化（Tier 2）：在 [`normalize_name`] 基础上把 `/` 统一成 `-`。
///
/// 官方表与 INQUIRY 对同一型号常写 `DH-16D5S` / `DH/16D5S`（SATA 从盘位标注），
/// 只差一个分隔符；归一后可双向匹配。
pub fn canonical_model_name(product: &str) -> String {
    normalize_name(product).replace('/', "-")
}

/// 厂商规范别名（Tier 2，双向生效）。
///
/// 合并同一条 OEM 供应链上的不同 INQUIRY 厂商名（光驱刷固件/桥接芯片常改写）：
/// - `HL-DT-ST` / `LG` / `LG ELECTRONICS` → `LG ELECTRONICS`；
/// - `MATSHITA` / `PANASONIC` → `PANASONIC`；
/// - `_NEC` / `NEC` → `NEC`；
/// - `JLMS` / `LITEON` / `LITE-ON` → `LITE-ON`；
/// - `SONY NEC OPTIARC` / `OPTIARC` → `OPTIARC`。
///
/// 查询侧与表内侧都先经本函数，因此映射天然双向；未知厂商保持原样。
pub fn canonical_vendor_name(vendor: &str) -> String {
    let normalized = canonical_model_name(vendor);
    match normalized.as_str() {
        "HL-DT-ST" | "LG" | "LG ELECTRONICS" => "LG ELECTRONICS",
        "MATSHITA" | "PANASONIC" => "PANASONIC",
        "_NEC" | "NEC" => "NEC",
        "JLMS" | "LITEON" | "LITE-ON" => "LITE-ON",
        "SONY NEC OPTIARC" | "OPTIARC" => "OPTIARC",
        _ => return normalized,
    }
    .to_string()
}

/// Tier 2 规范化键：`canonical_vendor | canonical_model`。
fn alias_key(vendor: &str, product: &str) -> String {
    format!(
        "{}|{}",
        canonical_vendor_name(vendor),
        canonical_model_name(product)
    )
}

/// 整名（vendorless 表条目）的 Tier 2 规范化键。
fn alias_full_name_key(name: &str) -> String {
    let (vendor, product) = split_vendor_product(name);
    alias_key(&vendor, &product)
}

/// 已知接口 / 桥接前缀（容错回退用；按规范化后的大写形式比较）。
///
/// 顺序有意义：长的/更具体的放前面（`USB 2.0` 先于 `USB`）。匹配后要求**词
/// 边界**（前缀后为空白 / `-` / 结尾），防止 `ESATA` 误吃 `ESATAXX` 之类
/// 真实型号、`USB` 误吃 `USBHUB-...`。
const INTERFACE_PREFIXES: &[&str] = &[
    "USB 2.0",
    "USB2.0",
    "USB 3.0",
    "USB3.0",
    "USB 3.1",
    "USB3.1",
    "USB 3.2",
    "USB3.2",
    "USB",
    "IEEE 1394",
    "IEEE1394",
    "1394",
    "ESATA",
    "SATA",
    "SCSI",
];

/// 去掉一个开头的接口前缀（若存在）。返回去掉后的字符串。
///
/// 前缀后必须落在词边界（空白 / `-` / 字符串结尾），否则视为型号本身的一部分
/// 不剥离（例如 `ESATAPI`、`SATA2`、`USBHUB` 不会被误改）。边界处的空白与 `-`
/// **一并剥离**（`"USB-DVD SH-224"` → `"DVD SH-224"`；`"USB-"` → `None`），
/// 否则 `"USB-DVD SH-224"` 会返回 `"-DVD SH-224"` 导致回退查找必然失败。
///
/// 首个词边界成立的前缀即**最终判定**：余串为空（纯前缀，含尾随 `-`）直接返回
/// `None`，绝不再尝试更短前缀——否则外置 USB 桥接芯片常报的 `"USB 2.0"` /
/// `"USB 3.0"` 会穿透到 `"USB"` 得到无效型号 `"2.0"` / `"3.0"`。
fn strip_interface_prefix(value: &str) -> Option<String> {
    for prefix in INTERFACE_PREFIXES {
        let Some(rest) = value.strip_prefix(prefix) else {
            continue;
        };
        let boundary_ok =
            rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('-');
        if !boundary_ok {
            continue;
        }
        let rest = rest.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '-');
        return (!rest.is_empty()).then(|| rest.to_string());
    }
    None
}

/// 记录中的名称字段解码（宽容处理非 UTF-8：用 lossy 解码）。
fn decode_name(raw: &[u8]) -> String {
    let end = raw.iter().position(|byte| *byte == 0).unwrap_or(raw.len());
    let text = String::from_utf8_lossy(&raw[..end]);
    text.trim().to_string()
}

impl DriveOffsetTable {
    /// 从字节快照解析。
    pub fn parse(bytes: &[u8]) -> Result<Self, OffsetTableError> {
        if bytes.is_empty() {
            return Err(OffsetTableError::Empty);
        }
        let remainder = bytes.len() % RECORD_SIZE;
        if remainder != 0 {
            return Err(OffsetTableError::BadLength {
                bytes: bytes.len(),
                remainder,
            });
        }

        let mut table = DriveOffsetTable::default();
        for chunk in bytes.chunks_exact(RECORD_SIZE) {
            let offset = i16::from_le_bytes([chunk[0], chunk[1]]) as i32;
            let name = decode_name(&chunk[NAME_OFFSET..NAME_OFFSET + NAME_SIZE]);
            let submissions = u32::from_le_bytes([
                chunk[MISC_OFFSET],
                chunk[MISC_OFFSET + 1],
                chunk[MISC_OFFSET + 2],
                chunk[MISC_OFFSET + 3],
            ]);
            if name.is_empty() {
                continue;
            }

            let (vendor, product) = split_vendor_product(&name);
            let key = canonical_key(&vendor, &product);
            let alias = alias_key(&vendor, &product);
            let entry_index = table.entries.len();
            table.entries.push(DriveOffsetEntry {
                offset,
                name,
                submissions,
                percent: None,
            });
            table.index.entry(key).or_default().push(entry_index);
            table
                .alias_index
                .entry(alias)
                .or_default()
                .push(entry_index);
        }

        if table.entries.is_empty() {
            return Err(OffsetTableError::Empty);
        }
        Ok(table)
    }

    /// 从文件加载官方 `DriveOffsets.bin` 快照。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, OffsetTableError> {
        let path = path.as_ref();
        let bytes = fs::read(path).map_err(|error| OffsetTableError::Io(error.to_string()))?;
        let mut table = Self::parse(&bytes)?;
        table.source_path = Some(path.to_path_buf());
        Ok(table)
    }

    /// 表来源（R93）。
    pub fn origin(&self) -> OffsetTableOrigin {
        self.origin
    }

    /// 快照日期（sidecar 提供；未知为 `None`）。
    pub fn snapshot_date(&self) -> Option<&str> {
        self.snapshot_date.as_deref()
    }

    /// 表文件路径（加载时设置）。
    pub fn source_path(&self) -> Option<&Path> {
        self.source_path.as_deref()
    }

    /// 设置来源并返回自身（构建器风格；命令层加载后标注）。
    pub fn with_origin(mut self, origin: OffsetTableOrigin) -> Self {
        self.origin = origin;
        self
    }

    /// 设置快照日期并返回自身。
    pub fn with_snapshot_date(mut self, snapshot_date: Option<String>) -> Self {
        self.snapshot_date = snapshot_date;
        self
    }

    /// 原地设置来源。
    pub fn set_origin(&mut self, origin: OffsetTableOrigin) {
        self.origin = origin;
    }

    /// 原地设置快照日期。
    pub fn set_snapshot_date(&mut self, snapshot_date: Option<String>) {
        self.snapshot_date = snapshot_date;
    }

    /// 表内记录数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空表。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 遍历全部记录。
    pub fn entries(&self) -> impl Iterator<Item = &DriveOffsetEntry> {
        self.entries.iter()
    }

    /// 用官方 HTML 表的 `Submission %` 补齐每条记录的 [`DriveOffsetEntry::percent`]。
    ///
    /// 69 字节二进制表**不含**百分比；官方 HTML 与二进制的提交次数可能不同
    /// （例如 BDR-UD04：bin=255 / HTML=587），因此以 `(规范化名称, offset)` 为键
    /// 匹配（同名多行取最大百分比），不依赖 submissions。
    ///
    /// 匹配顺序：**Tier 1** 原始规范化名称优先；未命中时才回退 **Tier 2**
    /// （厂商别名 + 型号 `/`→`-`），与 [`DriveOffsetTable::match_drive`] 同一策略。
    ///
    /// 返回补齐的条目数（0 = 无可匹配记录/HTML 为空）。
    pub fn apply_percent_records(&mut self, records: &[HtmlOffsetRecord]) -> usize {
        if records.is_empty() || self.entries.is_empty() {
            return 0;
        }
        let mut best: HashMap<(String, i32), u8> = HashMap::with_capacity(records.len());
        let mut alias_best: HashMap<(String, i32), u8> = HashMap::with_capacity(records.len());
        for record in records {
            let key = (normalize_name(&record.name), record.offset);
            best.entry(key)
                .and_modify(|percent| *percent = (*percent).max(record.percent))
                .or_insert(record.percent);
            let alias = (alias_full_name_key(&record.name), record.offset);
            alias_best
                .entry(alias)
                .and_modify(|percent| *percent = (*percent).max(record.percent))
                .or_insert(record.percent);
        }
        let mut matched = 0usize;
        for entry in &mut self.entries {
            // Tier 1：原始规范化名称精确匹配。
            let key = (normalize_name(&entry.name), entry.offset);
            if let Some(percent) = best.get(&key) {
                entry.percent = Some(*percent);
                matched += 1;
                continue;
            }
            // Tier 2：厂商别名/型号标点归一后的回退匹配。
            let alias = (alias_full_name_key(&entry.name), entry.offset);
            if let Some(percent) = alias_best.get(&alias) {
                entry.percent = Some(*percent);
                matched += 1;
            }
        }
        matched
    }

    /// 是否已有任何记录带百分比（UI 据此决定显示「一致率」还是「—」）。
    pub fn has_percent_data(&self) -> bool {
        self.entries.iter().any(|entry| entry.percent.is_some())
    }

    /// 生成 Tier 1 候选匹配键（按优先级；原始规范化，不做厂商别名/标点改写）。
    fn candidate_keys(&self, vendor: &str, product: &str) -> Vec<(String, bool)> {
        let mut candidates: Vec<(String, bool)> = Vec::new();
        let mut push = |key: String, exact: bool| {
            if !key.trim_matches('|').is_empty()
                && !candidates.iter().any(|(existing, _)| *existing == key)
            {
                candidates.push((key, exact));
            }
        };

        let vendor_norm = normalize_name(vendor);
        let product_norm = normalize_name(product);
        push(format!("{vendor_norm}|{product_norm}"), true);

        // 容错：去掉 vendor / product 上的接口前缀后再试
        let vendor_stripped = strip_interface_prefix(&vendor_norm);
        let product_stripped = strip_interface_prefix(&product_norm);
        if let Some(stripped) = &product_stripped {
            push(format!("{vendor_norm}|{stripped}"), false);
        }
        if let Some(stripped) = &vendor_stripped {
            push(format!("{stripped}|{product_norm}"), false);
        }
        if let (Some(vendor_stripped), Some(product_stripped)) =
            (vendor_stripped.as_ref(), product_stripped.as_ref())
        {
            push(format!("{vendor_stripped}|{product_stripped}"), false);
        }

        // 容错：表内无厂商分隔的整名条目（vendor 为空）
        let full_name = if vendor_norm.is_empty() {
            product_norm.clone()
        } else if product_norm.is_empty() {
            vendor_norm.clone()
        } else {
            format!("{vendor_norm} {product_norm}")
        };
        push(format!("|{full_name}"), false);

        candidates
    }

    /// 生成 Tier 2 候选匹配键（厂商别名 + 型号 `/`→`-`；接口前缀容错同 Tier 1）。
    fn candidate_alias_keys(&self, vendor: &str, product: &str) -> Vec<String> {
        let mut candidates: Vec<String> = Vec::new();
        let mut push = |key: String| {
            if !key.trim_matches('|').is_empty() && !candidates.iter().any(|existing| *existing == key)
            {
                candidates.push(key);
            }
        };
        let vendor_norm = normalize_name(vendor);
        let product_norm = normalize_name(product);
        push(alias_key(&vendor_norm, &product_norm));

        let vendor_stripped = strip_interface_prefix(&vendor_norm);
        let product_stripped = strip_interface_prefix(&product_norm);
        if let Some(stripped) = &product_stripped {
            push(alias_key(&vendor_norm, stripped));
        }
        if let Some(stripped) = &vendor_stripped {
            push(alias_key(stripped, &product_norm));
        }
        if let (Some(vendor_stripped), Some(product_stripped)) =
            (vendor_stripped.as_ref(), product_stripped.as_ref())
        {
            push(alias_key(vendor_stripped, product_stripped));
        }
        let full_name = if vendor_norm.is_empty() {
            product_norm.clone()
        } else if product_norm.is_empty() {
            vendor_norm.clone()
        } else {
            format!("{vendor_norm} {product_norm}")
        };
        push(alias_key("", &full_name));
        candidates
    }

    /// 同一匹配 key 下的确定主记录（Tier 1 / Tier 2 共用）。
    ///
    /// - 所有记录 offset 一致 → 取提交次数最高者（并列取先出现，数据文件顺序稳定）；
    /// - 出现多个 offset → 只有「提交次数最高的 offset 唯一」时才返回该主记录；
    ///   若最高次数并列（无法判定主记录）→ `None`（绝不静默挑一个可能错误的偏移，
    ///   调用方回退到 [`Self::suggestions`] / 手动确认）。
    fn best_entry(&self, indices: &[usize]) -> Option<&DriveOffsetEntry> {
        let mut by_offset: BTreeMap<i32, (u32, usize)> = BTreeMap::new();
        for index in indices {
            let entry = &self.entries[*index];
            let slot = by_offset.entry(entry.offset).or_insert((0, *index));
            if entry.submissions > slot.0 {
                *slot = (entry.submissions, *index);
            }
        }
        if by_offset.len() <= 1 {
            return by_offset
                .values()
                .max_by_key(|(submissions, _)| *submissions)
                .map(|(_, index)| &self.entries[*index]);
        }
        let mut best: Option<(u32, usize)> = None;
        let mut tie = false;
        for (submissions, index) in by_offset.values() {
            match best {
                None => best = Some((*submissions, *index)),
                Some((best_submissions, _)) if *submissions > best_submissions => {
                    best = Some((*submissions, *index));
                    tie = false;
                }
                Some((best_submissions, _)) if *submissions == best_submissions => tie = true,
                _ => {}
            }
        }
        if tie {
            None
        } else {
            best.map(|(_, index)| &self.entries[index])
        }
    }

    /// 按 SCSI INQUIRY 的 vendor + product 匹配官方读偏移。
    ///
    /// 未收录返回 `None`（调用方应回退到手动 offset 或默认 0 并明确标注"不精确"）。
    /// 同名记录若 offset 不同且最高提交数并列，同样返回 `None`（无法判定主记录，
    /// 不按文件顺序取首条）。
    ///
    /// 两级查找：**Tier 1** 原始规范化键（精确 → 接口前缀 → 无厂商整名）优先，
    /// 保证既有匹配零回归；只有 Tier 1 完全无命中才回退 **Tier 2**（厂商别名
    /// `HL-DT-ST`/`LG` → `LG ELECTRONICS` 等 + 型号 `/`→`-`）。
    pub fn match_drive(&self, vendor: &str, product: &str) -> Option<MatchedOffset> {
        for (key, exact) in self.candidate_keys(vendor, product) {
            let Some(indices) = self.index.get(&key) else {
                continue;
            };
            // 同名条目：offset 一致时取提交数最高；出现多个 offset 时只接受
            // 「提交数最高的 offset 唯一」的主记录。并列同票 + 不同值 → 无法判定，
            // 返回 None（不再向下回退到更模糊的容错 key，避免静默选首条）。
            let Some(entry) = self.best_entry(indices) else {
                return None;
            };
            return Some(MatchedOffset {
                offset: entry.offset,
                submissions: entry.submissions,
                percent: entry.percent,
                matched_name: entry.name.clone(),
                exact,
            });
        }

        // Tier 2：厂商别名 + 型号标点归一（仅在 Tier 1 无命中时生效）。
        for key in self.candidate_alias_keys(vendor, product) {
            let Some(indices) = self.alias_index.get(&key) else {
                continue;
            };
            if let Some(entry) = self.best_entry(indices) {
                return Some(MatchedOffset {
                    offset: entry.offset,
                    submissions: entry.submissions,
                    percent: entry.percent,
                    matched_name: entry.name.clone(),
                    exact: false,
                });
            }
        }
        None
    }

    /// 单轮建议匹配（`canonical == false` = Tier 1 原始规范化；
    /// `canonical == true` = Tier 2 厂商别名 + 型号 `/`→`-`）。
    fn suggestions_normalized(
        &self,
        vendor_norm: &str,
        product_norm: &str,
        limit: usize,
        canonical: bool,
    ) -> Vec<&DriveOffsetEntry> {
        // 短型号（<4 字符，如 "RW"/"X"）不参与型号模糊匹配：同厂商 tier 0 的
        // 型号加权与跨厂商 tier 2 模糊匹配共用此门槛。
        let product_long_enough = product_norm.chars().count() >= 4;

        // (tier, submissions, entry)：tier 0 = 同厂商+型号命中、1 = 同厂商、
        // 2 = 跨厂商前向模糊。
        let mut matches: Vec<(u8, u32, &DriveOffsetEntry)> = Vec::new();
        for entry in &self.entries {
            let (entry_vendor, entry_product) = split_vendor_product(&entry.name);
            let (entry_vendor_norm, entry_product_norm) = if canonical {
                (
                    canonical_vendor_name(&entry_vendor),
                    canonical_model_name(&entry_product),
                )
            } else {
                (
                    normalize_name(&entry_vendor),
                    normalize_name(&entry_product),
                )
            };

            let same_vendor = !vendor_norm.is_empty() && entry_vendor_norm == vendor_norm;
            let fuzzy_product = product_long_enough
                && !entry_product_norm.is_empty()
                && entry_product_norm.contains(product_norm);

            let tier = match (same_vendor, fuzzy_product) {
                (true, true) => 0u8,
                (true, false) => 1u8,
                (false, true) => 2u8,
                (false, false) => continue,
            };
            matches.push((tier, entry.submissions, entry));
        }
        matches.sort_by(|left, right| left.0.cmp(&right.0).then(right.1.cmp(&left.1)));
        matches
            .into_iter()
            .take(limit)
            .map(|(_, _, entry)| entry)
            .collect()
    }

    /// 未命中时的候选建议：按优先级 → 提交次数降序返回前 `limit` 条。
    /// UI 可展示"是否是你的型号？"并允许手动覆盖。
    ///
    /// 匹配规则（Major ⑥ 修复，三档优先级）：
    /// - **tier 0**：同厂商 **且** 型号模糊命中（表内 product 包含查询 product）；
    /// - **tier 1**：仅同厂商；
    /// - **tier 2**：跨厂商前向模糊——仅当查询 product 规范化后 **≥ 4 字符**
    ///   且表内 product 包含查询 product。
    ///
    /// 注意 tier 0 与 tier 2 共用 `product_long_enough` 门槛：查询型号规范化后
    /// **< 4 字符**（如 `"RW"`/`"X"`）时，同厂商记录也只是 tier 1（不再有型号
    /// 命中加权），跨厂商模糊匹配同样不参与。
    ///
    /// 同厂商内也要优先型号命中：否则查询 `("PIONEER", "BDR-UD04")` 时，同厂商
    /// 无关的 `PIONEER - DVD-RW DVR-221L`（+6，518 次提交）会因提交数高排到
    /// `PIONEER - BD-RW BDR-UD04`（+667，255 次提交）之前，误导用户选错偏移。
    /// 不使用反向 `contains`：否则查询 `BD-RW BDR-UD04` 会命中表内
    /// `product="RW"` 的 `DVD - RW`；空 product 也曾恒命中。
    ///
    /// **Tier 1 → Tier 2**：先用原始规范化名称跑一轮；只有完全无候选时才用
    /// 厂商别名 + 型号 `/`→`-` 再跑一轮（与 [`Self::match_drive`] 同一优先级）。
    pub fn suggestions(&self, vendor: &str, product: &str, limit: usize) -> Vec<&DriveOffsetEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let tier1 = self.suggestions_normalized(
            &normalize_name(vendor),
            &normalize_name(product),
            limit,
            false,
        );
        if !tier1.is_empty() {
            return tier1;
        }
        self.suggestions_normalized(
            &canonical_vendor_name(vendor),
            &canonical_model_name(product),
            limit,
            true,
        )
    }
}

// ─── R93：内置快照 / AccurateRip 公开表解析 / 校验 / 原子替换 ───────────────
//
// 任务书要求（R93）：
// - 离线包内置官方 339,204 B 快照（来源/日期写进 docs；运行时可查找）；
// - 自动更新解析 `https://www.accuraterip.com/driveoffsets.htm` 公开表格 →
//   本地 69B 记录表；校验（记录数 ≥ 内置 90%、offset −2000..+2000、
//   submissions>0、重复键冲突）→ **原子替换 + `.bak` + 可回滚**；
// - 原始 HTML 快照/hash/日期由调用方（`deps::keydb` 自动更新框架）保留；
//   本模块只负责协议层（解析/校验/编码/落盘），**不联网**。
//
// 官方 HTML 表格结构（2026-11 抓取快照实测）：4 列
// `<tr><td><font>CD Drive</font></td><td>Correction Offset</td>` …；
// 数据行形如 `PIONEER  - BD-RW BDR-UD04 | +667 | 255 | 100%`；
// 7 行 offset 为 `[Purged]`（驱动偏移不恒定，官方已从数据库移除）必须跳过；
// 表头/介绍段落里的 `<tr>` 不是数据行（offset 非数字）→ 计入 skipped。

/// 内置官方快照字节数（`research/tmp/DriveOffsets.bin`，2026-11 抓取）。
pub const BUNDLED_SNAPSHOT_BYTES: usize = 339_204;
/// 内置官方快照记录数（`339_204 / 0x45 = 4_916`）。
pub const BUNDLED_SNAPSHOT_RECORDS: usize = 4_916;
/// 自动同步最低记录数比例（相对内置快照；任务书要求 ≥90%）。
pub const MIN_RECORD_RATIO_PERCENT: usize = 90;
/// 合法读偏移下界（samples；官方表实际范围 −1164..+1776）。
pub const MIN_VALID_OFFSET: i32 = -2000;
/// 合法读偏移上界。
pub const MAX_VALID_OFFSET: i32 = 2000;
/// 偏移表备份后缀（`DriveOffsets.bin.bak`；同目录，便于回滚）。
pub const TABLE_BACKUP_SUFFIX: &str = ".bak";
/// 偏移表 sidecar 元数据后缀（`DriveOffsets.bin.meta.json`）。
pub const TABLE_META_SUFFIX: &str = ".meta.json";
/// sidecar schema 版本（不兼容变更时递增）。
pub const TABLE_META_SCHEMA: u32 = 1;
/// AccurateRip 公开偏移表默认 URL（HTTPS；默认固定，不支持前端任意 URL）。
pub const DEFAULT_OFFSETS_URL: &str = "https://www.accuraterip.com/driveoffsets.htm";

/// 自动同步最低记录数：`ceil(baseline * 90%)`。
///
/// 例：内置 4,916 条 → 至少 4,425 条（官方 2026-11 HTML 实测 4,878 条，通过）。
///
/// 取整必须是**上取整**：`(baseline * 90 + 99) / 100`。旧实现加的是
/// `MIN_RECORD_RATIO_PERCENT - 1 = 89`，当 `baseline * 90 % 100 ∈ 1..=10` 时会
/// 少算 1（例如 baseline = 9 → 旧 8，正确 9；跨平台/小基线 fixture 会因此误拒
/// 合法表）。全程 saturating，避免极端输入溢出。
pub fn min_expected_records(baseline_records: usize) -> usize {
    baseline_records
        .saturating_mul(MIN_RECORD_RATIO_PERCENT)
        .saturating_add(99)
        / 100
}

/// 公开 HTML 表格里的一行（已解码/清洗）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlOffsetRecord {
    /// 原始名称（`PIONEER  - BD-RW BDR-UD04` 风格；已折叠空白）。
    pub name: String,
    /// 读偏移（samples）。
    pub offset: i32,
    /// 提交次数（>0）。
    pub submissions: u32,
    /// 百分比同意度（0..=100；仅展示/排障，不写入 69B 本地表）。
    pub percent: u8,
}

/// 公开 HTML 表格解析结果（含清洗计数，便于状态展示）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedOffsetTable {
    /// 有效数据行。
    pub records: Vec<HtmlOffsetRecord>,
    /// `[Purged]` 行数（官方已移除的不恒定偏移驱动；**不是错误**）。
    pub purged_rows: usize,
    /// 非数据行数（表头/介绍段落/字段缺失）。
    pub skipped_rows: usize,
}

impl ParsedOffsetTable {
    /// 有效记录数。
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

/// HTML 解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OffsetHtmlError {
    /// 空响应（代理错误页/截断）。
    Empty,
    /// 找不到任何有效数据行（不是官方偏移表 / 页面结构变化）。
    NoDataRows {
        /// 跳过的行数（诊断用）。
        skipped_rows: usize,
    },
}

impl fmt::Display for OffsetHtmlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OffsetHtmlError::Empty => write!(formatter, "AccurateRip 偏移表响应为空"),
            OffsetHtmlError::NoDataRows { skipped_rows } => write!(
                formatter,
                "AccurateRip 偏移表里没有有效数据行（跳过 {skipped_rows} 行）：\
                 页面结构可能已变化，拒绝用它替换本地表"
            ),
        }
    }
}

impl Error for OffsetHtmlError {}

/// Windows-1252 高位区（0x80–0x9F）到 Unicode 的映射；其余字节按 Latin-1。
///
/// 官方页面声明 `charset=windows-1252`；驱动型号实际是 ASCII（2026-11 快照
/// 实测非 ASCII = 0），这里仍做完整解码，避免将来出现 `®`/`™` 等字符时被
/// UTF-8 lossy 解码成 `�` 而丢型号匹配能力。
fn cp1252_char(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}',
        '\u{017D}', '\u{FFFD}', '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
    ];
    match byte {
        0x00..=0x7F => char::from(byte),
        0x80..=0x9F => HIGH[(byte - 0x80) as usize],
        _ => char::from(byte),
    }
}

/// 把 HTTP 响应体解码成文本：合法 UTF-8 优先，否则按 Windows-1252。
pub fn decode_html_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes.iter().map(|byte| cp1252_char(*byte)).collect(),
    }
}

/// 解析 AccurateRip 公开偏移表 HTML。
///
/// 宽容策略：单行字段缺失/非法只计入 [`ParsedOffsetTable::skipped_rows`]，
/// 不因个别脏行拒绝整张表；但**没有任何有效行**时必须报错（防止把代理登录页
/// 当成空表替换本地文件）。
pub fn parse_accuraterip_html(html: &str) -> Result<ParsedOffsetTable, OffsetHtmlError> {
    if html.trim().is_empty() {
        return Err(OffsetHtmlError::Empty);
    }
    // 仅用于定界标签的 ASCII 小写副本：`to_ascii_lowercase` 不改变非 ASCII 字节，
    // 因此下标可直接切原始 `html`（保留型号大小写/非 ASCII 内容）。
    let scan = html.to_ascii_lowercase();
    let mut parsed = ParsedOffsetTable::default();
    let mut position = 0usize;
    while let Some(relative) = scan[position..].find("<tr") {
        let row_tag = position + relative;
        let after_tag = row_tag + 3;
        let boundary_ok = matches!(
            scan.as_bytes().get(after_tag),
            Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n')
        );
        if !boundary_ok {
            position = after_tag;
            continue;
        }
        let Some(open_end_rel) = scan[after_tag..].find('>') else {
            break;
        };
        let content_start = after_tag + open_end_rel + 1;
        let Some(close_rel) = scan[content_start..].find("</tr") else {
            break;
        };
        let content_end = content_start + close_rel;
        let cells = extract_td_cells(&html[content_start..content_end]);
        position = content_end + "</tr".len();
        if cells.len() < 4 {
            parsed.skipped_rows += 1;
            continue;
        }
        let name = cells[0].trim().to_string();
        let offset_raw = cells[1].trim();
        let submissions_raw = cells[2].trim();
        let percent_raw = cells[3].trim();
        if name.is_empty() {
            parsed.skipped_rows += 1;
            continue;
        }
        if name.eq_ignore_ascii_case("CD Drive") {
            // 表头行。
            parsed.skipped_rows += 1;
            continue;
        }
        if offset_raw.to_ascii_lowercase().contains("purged") {
            parsed.purged_rows += 1;
            continue;
        }
        let Some(offset) = parse_signed_offset(offset_raw) else {
            parsed.skipped_rows += 1;
            continue;
        };
        let Some(submissions) = parse_positive_u32(submissions_raw) else {
            parsed.skipped_rows += 1;
            continue;
        };
        let Some(percent) = parse_percent(percent_raw) else {
            parsed.skipped_rows += 1;
            continue;
        };
        // 69B 本地表的名称字段只有 33 字节；官方当前快照无超长名称。将来若出现，
        // 跳过该行（不截断成错误型号），用记录数比例下限兜底。
        if name.len() > NAME_SIZE {
            parsed.skipped_rows += 1;
            continue;
        }
        parsed.records.push(HtmlOffsetRecord {
            name,
            offset,
            submissions,
            percent,
        });
    }
    if parsed.records.is_empty() {
        return Err(OffsetHtmlError::NoDataRows {
            skipped_rows: parsed.skipped_rows,
        });
    }
    Ok(parsed)
}

/// 提取 `<tr>` 内的 `<td>` 文本（去标签/解码实体/折叠空白）。
fn extract_td_cells(row: &str) -> Vec<String> {
    let scan = row.to_ascii_lowercase();
    let mut cells = Vec::new();
    let mut position = 0usize;
    while let Some(relative) = scan[position..].find("<td") {
        let cell_tag = position + relative;
        let after_tag = cell_tag + 3;
        let Some(open_end_rel) = scan[after_tag..].find('>') else {
            break;
        };
        let content_start = after_tag + open_end_rel + 1;
        let Some(close_rel) = scan[content_start..].find("</td") else {
            break;
        };
        let content_end = content_start + close_rel;
        cells.push(clean_cell_text(&row[content_start..content_end]));
        position = content_end + "</td".len();
    }
    cells
}

/// 清洗单元格：去标签 → 解码 HTML 实体 → 折叠空白。
fn clean_cell_text(raw: &str) -> String {
    let mut without_tags = String::with_capacity(raw.len());
    let mut inside_tag = false;
    for character in raw.chars() {
        match character {
            '<' => inside_tag = true,
            '>' => {
                inside_tag = false;
                // 标签在纯文本位置相当于空白分隔（`<br>`/`</font><font>` 等），
                // 避免 `PIONEER</b><b>BD-RW` 被拼成一个词。
                without_tags.push(' ');
            }
            _ if !inside_tag => without_tags.push(character),
            _ => {}
        }
    }
    let decoded = decode_html_entities(&without_tags);
    collapse_whitespace(&decoded)
}

/// 解码常见 HTML 实体（命名实体 + 十进制/十六进制数字实体）。
///
/// 只看 `&` 之后前 12 个字节内的 `;`；该范围按 `char_indices` 遍历，**绝不**
/// 用裸字节下标切片（多字节 UTF-8 字符跨在 12 字节边界上时旧实现会 panic）。
fn decode_html_entities(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        output.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let limit = tail.len().min(12);
        let semicolon = tail
            .char_indices()
            .take_while(|(index, _)| *index < limit)
            .find_map(|(index, character)| (character == ';').then_some(index));
        let Some(semicolon) = semicolon else {
            output.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..semicolon];
        let replacement = match entity.to_ascii_lowercase().as_str() {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => {
                let numeric = entity.strip_prefix('#').and_then(|number| {
                    if let Some(hex) = number
                        .strip_prefix('x')
                        .or_else(|| number.strip_prefix('X'))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        number.parse::<u32>().ok()
                    }
                });
                numeric.and_then(char::from_u32)
            }
        };
        match replacement {
            Some(character) => {
                output.push(character);
                rest = &tail[semicolon + 1..];
            }
            None => {
                output.push('&');
                rest = &tail[1..];
            }
        }
    }
    output.push_str(rest);
    output
}

/// 空白折叠（含 NBSP/换行/制表符）为单个 ASCII 空格并去首尾。
fn collapse_whitespace(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut pending_space = false;
    for character in input.chars() {
        if character.is_whitespace() || character == '\u{00A0}' {
            if !output.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            output.push(' ');
            pending_space = false;
        }
        output.push(character);
    }
    output
}

/// 解析 `+667` / `-54` / `0` 形式的读偏移。
fn parse_signed_offset(raw: &str) -> Option<i32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 6 {
        return None;
    }
    let (negative, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = digits.parse::<i32>().ok()?;
    Some(if negative { -value } else { value })
}

/// 解析提交次数（正整数；0/非数字 → `None`）。
fn parse_positive_u32(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 10 {
        return None;
    }
    if !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = trimmed.parse::<u32>().ok()?;
    (value > 0).then_some(value)
}

/// 解析 `100%` / `99.5%` 形式的百分比（四舍五入为 0..=100）。
fn parse_percent(raw: &str) -> Option<u8> {
    let trimmed = raw.trim().strip_suffix('%')?.trim();
    if trimmed.is_empty() || trimmed.len() > 7 {
        return None;
    }
    let value = trimmed.parse::<f64>().ok()?;
    if !value.is_finite() || !(0.0..=100.0).contains(&value) {
        return None;
    }
    Some(value.round().clamp(0.0, 100.0) as u8)
}

/// 公开表校验统计（写入状态/日志用）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OffsetTableStats {
    /// 有效记录数。
    pub records: usize,
    /// `[Purged]` 行数。
    pub purged_rows: usize,
    /// 跳过的非数据行数。
    pub skipped_rows: usize,
    /// 规范化后同名键数量（含同 offset 的重复记录）。
    pub duplicate_keys: usize,
    /// 同名键下存在**多个不同 offset** 的组数（官方脏数据也存在，按提交数次高者
    /// 判定主记录；无法判定主记录 = 冲突，见校验规则）。
    pub multi_offset_keys: usize,
}

/// 公开表校验错误（任一命中 → 拒绝替换本地表，旧表保留）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OffsetValidationError {
    /// 有效记录数低于内置快照的 90%。
    TooFewRecords {
        /// 实际记录数。
        records: usize,
        /// 下限。
        min: usize,
        /// 内置基线。
        baseline: usize,
    },
    /// 偏移超出 −2000..=+2000。
    OffsetOutOfRange {
        /// 型号名称。
        name: String,
        /// 非法偏移。
        offset: i32,
    },
    /// 提交次数为 0（非法数据）。
    ZeroSubmissions {
        /// 型号名称。
        name: String,
    },
    /// 同名键（规范化后）存在多个不同 offset，且没有唯一最高提交数的主记录。
    DuplicateKeyConflict {
        /// 规范化键（`VENDOR|PRODUCT`）。
        key: String,
        /// 冲突的 offset 集合。
        offsets: Vec<i32>,
    },
}

impl fmt::Display for OffsetValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OffsetValidationError::TooFewRecords {
                records,
                min,
                baseline,
            } => write!(
                formatter,
                "公开表只有 {records} 条记录，低于内置快照 {baseline} 条的 {MIN_RECORD_RATIO_PERCENT}%\
                 下限 {min} 条（疑似截断/页面变化），已拒绝替换"
            ),
            OffsetValidationError::OffsetOutOfRange { name, offset } => write!(
                formatter,
                "型号 {name:?} 的偏移 {offset} 超出允许范围 \
                 {MIN_VALID_OFFSET}..={MAX_VALID_OFFSET}，已拒绝替换"
            ),
            OffsetValidationError::ZeroSubmissions { name } => write!(
                formatter,
                "型号 {name:?} 的提交次数为 0（非法数据），已拒绝替换"
            ),
            OffsetValidationError::DuplicateKeyConflict { key, offsets } => write!(
                formatter,
                "同名型号键 {key:?} 存在多个无主偏移 {offsets:?}（提交数并列，无法确定主记录），\
                 已拒绝替换"
            ),
        }
    }
}

impl Error for OffsetValidationError {}

/// 校验解析出的公开表记录（任务书 4 条门禁）。
///
/// `baseline_records` 通常传内置快照记录数（[`BUNDLED_SNAPSHOT_RECORDS`]）；
/// 单测可传小基线构造 fixture。
///
/// 「重复键冲突」判定：同一规范化键下若有多个不同 offset，官方表也会出现
/// （例如本机 BDR-UD04 的脏记录 `+6/1 次提交` vs 正确 `+667/255 次提交`），
/// 运行时匹配本来就按提交数取最高，因此**允许**有唯一最高提交数的主记录；
/// 只有「并列最高/无法唯一判定主记录」才算冲突（拒绝整张表）。
pub fn validate_html_records(
    records: &[HtmlOffsetRecord],
    baseline_records: usize,
) -> Result<OffsetTableStats, OffsetValidationError> {
    let min = min_expected_records(baseline_records.max(1));
    if records.len() < min {
        return Err(OffsetValidationError::TooFewRecords {
            records: records.len(),
            min,
            baseline: baseline_records,
        });
    }
    let mut stats = OffsetTableStats {
        records: records.len(),
        ..OffsetTableStats::default()
    };
    // key → offset → (最高提交数, 该最高提交数出现的记录数)
    let mut grouped: HashMap<String, HashMap<i32, (u32, usize)>> = HashMap::new();
    let mut key_record_counts: HashMap<String, usize> = HashMap::new();
    for record in records {
        if record.offset < MIN_VALID_OFFSET || record.offset > MAX_VALID_OFFSET {
            return Err(OffsetValidationError::OffsetOutOfRange {
                name: record.name.clone(),
                offset: record.offset,
            });
        }
        if record.submissions == 0 {
            return Err(OffsetValidationError::ZeroSubmissions {
                name: record.name.clone(),
            });
        }
        let (vendor, product) = split_vendor_product(&record.name);
        let key = canonical_key(&vendor, &product);
        *key_record_counts.entry(key.clone()).or_insert(0) += 1;
        let offsets = grouped.entry(key).or_default();
        let entry = offsets.entry(record.offset).or_insert((0, 0));
        if record.submissions > entry.0 {
            *entry = (record.submissions, 1);
        } else if record.submissions == entry.0 {
            entry.1 += 1;
        }
    }
    stats.duplicate_keys = key_record_counts
        .values()
        .filter(|count| **count > 1)
        .count();
    for (key, offsets) in &grouped {
        if offsets.len() > 1 {
            stats.multi_offset_keys += 1;
            // 唯一主记录：提交数最高且唯一（同一 offset 的同提交数记录可重复，
            // 视为同一条主记录）。
            let mut best: Option<u32> = None;
            let mut tie = false;
            for (submissions, _count) in offsets.values() {
                match best {
                    None => best = Some(*submissions),
                    Some(best_submissions) if *submissions > best_submissions => {
                        best = Some(*submissions);
                        tie = false;
                    }
                    Some(best_submissions) if *submissions == best_submissions => {
                        tie = true;
                    }
                    _ => {}
                }
            }
            if tie {
                let mut conflict_offsets: Vec<i32> = offsets.keys().copied().collect();
                conflict_offsets.sort_unstable();
                return Err(OffsetValidationError::DuplicateKeyConflict {
                    key: key.clone(),
                    offsets: conflict_offsets,
                });
            }
        }
    }
    Ok(stats)
}

/// 把公开表记录编码为官方 69B 记录格式（`DriveOffsets.bin` 兼容）。
///
/// `percent` 不进入 69B 格式（官方二进制没有该字段）；调用方应把百分比写入
/// 状态/原始 HTML 快照。名称超长时按 UTF-8 字符边界截断（校验阶段已跳过超长行，
/// 这里只是防御性兜底）。
pub fn encode_records_to_bin(records: &[HtmlOffsetRecord]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(records.len() * RECORD_SIZE);
    for record in records {
        let mut chunk = [0u8; RECORD_SIZE];
        let offset = record.offset.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        chunk[0..2].copy_from_slice(&offset.to_le_bytes());
        let mut name_bytes = record.name.as_bytes().to_vec();
        if name_bytes.len() > NAME_SIZE {
            let mut end = NAME_SIZE;
            while end > 0 && !record.name.is_char_boundary(end) {
                end -= 1;
            }
            name_bytes.truncate(end);
        }
        chunk[NAME_OFFSET..NAME_OFFSET + name_bytes.len()].copy_from_slice(&name_bytes);
        chunk[MISC_OFFSET..MISC_OFFSET + 4].copy_from_slice(&record.submissions.to_le_bytes());
        bytes.extend_from_slice(&chunk);
    }
    bytes
}

/// SHA-256（十六进制小写）。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

/// 偏移表 sidecar 元数据（`DriveOffsets.bin.meta.json`）。
///
/// 由自动更新/导入写入，记录来源/记录数/快照日期/哈希/原始 HTML 快照路径；
/// 运行时 [`load_table_with_meta`] 读取它给 log/结果提供「偏移来源/是否验证」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OffsetTableMeta {
    /// schema 版本。
    #[serde(default = "default_table_meta_schema")]
    pub schema: u32,
    /// 表来源。
    #[serde(default)]
    pub origin: OffsetTableOrigin,
    /// 记录数。
    #[serde(default)]
    pub records: usize,
    /// 快照日期（`YYYY-MM-DD`，来自 HTTP Date 或本地 UTC 日期）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_date: Option<String>,
    /// 表文件 SHA-256。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// 数据源 URL（固定官方地址或用户自定义 HTTPS 镜像）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// 原始 HTML 快照 SHA-256。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_sha256: Option<String>,
    /// 原始 HTML 快照绝对路径（自动更新保留，便于复现/审计）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_snapshot: Option<String>,
    /// 安装时间（UTC ISO-8601）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_at: Option<String>,
    /// 被替换旧表的备份路径（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    /// `[Purged]` 行数（原始快照统计）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purged_rows: Option<usize>,
    /// 跳过的非数据行数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_rows: Option<usize>,
}

fn default_table_meta_schema() -> u32 {
    TABLE_META_SCHEMA
}

impl Default for OffsetTableMeta {
    fn default() -> Self {
        Self {
            schema: TABLE_META_SCHEMA,
            origin: OffsetTableOrigin::Unknown,
            records: 0,
            snapshot_date: None,
            sha256: None,
            source_url: None,
            html_sha256: None,
            html_snapshot: None,
            installed_at: None,
            backup_path: None,
            purged_rows: None,
            skipped_rows: None,
        }
    }
}

/// sidecar 路径：`<表文件>.meta.json`（与表同目录）。
pub fn table_meta_path(table_path: &Path) -> PathBuf {
    let file_name = table_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "DriveOffsets.bin".to_string());
    table_path.with_file_name(format!("{file_name}{TABLE_META_SUFFIX}"))
}

/// 备份路径：`<表文件>.bak`（与表同目录）。
pub fn table_backup_path(table_path: &Path) -> PathBuf {
    let file_name = table_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "DriveOffsets.bin".to_string());
    table_path.with_file_name(format!("{file_name}{TABLE_BACKUP_SUFFIX}"))
}

/// 读取 sidecar（不存在/损坏/记录数不符 → `None`，调用方回退路径推断）。
pub fn load_table_meta(table_path: &Path) -> Option<OffsetTableMeta> {
    let bytes = fs::read(table_meta_path(table_path)).ok()?;
    let meta: OffsetTableMeta = serde_json::from_slice(&bytes).ok()?;
    (meta.schema == TABLE_META_SCHEMA).then_some(meta)
}

/// 原子写 sidecar（同目录临时文件 + rename；失败清理临时文件）。
pub fn write_table_meta(table_path: &Path, meta: &OffsetTableMeta) -> io::Result<()> {
    let path = table_meta_path(table_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut json = serde_json::to_string_pretty(meta).map_err(io::Error::other)?;
    json.push('\n');
    let temp = unique_sibling_path(&path, "new");
    let result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// 加载后的偏移表视图（表 + 来源 + 日期 + 备份）。
#[derive(Debug, Clone)]
pub struct LoadedOffsetTable {
    /// 解析后的表。
    pub table: DriveOffsetTable,
    /// 表文件路径。
    pub path: PathBuf,
    /// 表来源（sidecar 优先，其次调用方推断）。
    pub origin: OffsetTableOrigin,
    /// 快照日期。
    pub snapshot_date: Option<String>,
    /// 可回滚备份路径（存在时）。
    pub backup_path: Option<PathBuf>,
    /// sidecar 元数据（存在且记录数匹配时）。
    pub meta: Option<OffsetTableMeta>,
}

/// 从文件加载表并读取 sidecar 元数据（R93：结果/log 需要来源/日期）。
///
/// sidecar 的记录数与表实际记录数不一致时视为过期 sidecar 并忽略（不让陈旧元
/// 数据污染校验结论）；`fallback_origin` 由调用方按路径推断（内置/用户表/手动）。
pub fn load_table_with_meta(
    path: &Path,
    fallback_origin: OffsetTableOrigin,
) -> Result<LoadedOffsetTable, OffsetTableError> {
    let mut table = DriveOffsetTable::load(path)?;
    let meta = load_table_meta(path).filter(|meta| meta.records == table.len());
    let origin = meta
        .as_ref()
        .map(|meta| meta.origin)
        .unwrap_or(fallback_origin);
    let snapshot_date = meta.as_ref().and_then(|meta| meta.snapshot_date.clone());
    table.set_origin(origin);
    table.set_snapshot_date(snapshot_date.clone());
    // R94：用官方 HTML 快照补齐每条记录的「提交一致百分比」（69B bin 无该字段）。
    attach_html_percents(path, meta.as_ref(), &mut table);
    let backup = table_backup_path(path);
    Ok(LoadedOffsetTable {
        table,
        path: path.to_path_buf(),
        origin,
        snapshot_date,
        backup_path: backup.is_file().then_some(backup),
        meta,
    })
}

/// R94：HTML 快照候选路径（sidecar 的 `html_snapshot` 优先，其次与表同目录的常见文件名）。
fn html_snapshot_candidates(path: &Path, meta: Option<&OffsetTableMeta>) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(snapshot) = meta.and_then(|meta| meta.html_snapshot.as_deref()) {
        let snapshot = PathBuf::from(snapshot);
        if snapshot.is_absolute() {
            candidates.push(snapshot);
        }
    }
    if let Some(parent) = path.parent() {
        for name in [
            "accuraterip-driveoffsets.htm",
            "accuraterip-driveoffsets.html",
            "driveoffsets.htm",
            "DriveOffsets.htm",
            "DriveOffsets.html",
        ] {
            let candidate = parent.join(name);
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

/// R94：从 HTML 快照补齐百分比；失败静默（percent 是可选展示数据，不影响匹配/校验）。
///
/// 数据来源与 R93 自动更新完全相同（`parse_accuraterip_html`）；开发期仓库
/// `research/tmp/DriveOffsets.bin` 同目录已有 `accuraterip-driveoffsets.htm`，因此
/// 开发/审计环境也能显示真实 percent，而不是硬编码 null。
fn attach_html_percents(path: &Path, meta: Option<&OffsetTableMeta>, table: &mut DriveOffsetTable) {
    if table.has_percent_data() {
        return;
    }
    for candidate in html_snapshot_candidates(path, meta) {
        let Ok(bytes) = fs::read(&candidate) else {
            continue;
        };
        let html = decode_html_bytes(&bytes);
        let Ok(parsed) = parse_accuraterip_html(&html) else {
            continue;
        };
        if parsed.records.is_empty() {
            continue;
        }
        if table.apply_percent_records(&parsed.records) > 0 {
            return;
        }
    }
}

/// 一次原子替换的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledOffsetTable {
    /// 目标表路径。
    pub path: PathBuf,
    /// 新表记录数。
    pub records: usize,
    /// 新表 SHA-256。
    pub sha256: String,
    /// 旧表备份路径（首次写入为 `None`）。
    pub backup_path: Option<PathBuf>,
    /// 被替换旧表的记录数（首次写入为 `None`）。
    pub previous_records: Option<usize>,
}

/// 原子替换/回滚错误（失败时**目标文件保持原样**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OffsetInstallError {
    /// 新表字节非法（长度/为空/解析失败）。
    InvalidTable(String),
    /// 备份旧表失败（未开始替换，旧表保持原样）。
    BackupFailed(String),
    /// 写临时文件/rename 失败（旧表保持原样，临时文件已清理）。
    WriteFailed(String),
    /// 没有可回滚的 `.bak`。
    BackupMissing(PathBuf),
    /// 本地 IO 失败。
    Io(String),
}

impl fmt::Display for OffsetInstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OffsetInstallError::InvalidTable(message) => {
                write!(formatter, "新 DriveOffsets 表非法：{message}")
            }
            OffsetInstallError::BackupFailed(message) => {
                write!(
                    formatter,
                    "备份现有 DriveOffsets 表失败：{message}；旧表未被替换"
                )
            }
            OffsetInstallError::WriteFailed(message) => {
                write!(
                    formatter,
                    "原子替换 DriveOffsets 表失败：{message}；旧表保持原样"
                )
            }
            OffsetInstallError::BackupMissing(path) => {
                write!(formatter, "没有可回滚的备份：{} 不存在", path.display())
            }
            OffsetInstallError::Io(message) => write!(formatter, "本地 IO 失败：{message}"),
        }
    }
}

impl Error for OffsetInstallError {}

/// 原子替换偏移表：校验新字节 → 备份旧表 `.bak` → 临时文件 `rename` 覆盖。
///
/// 与 `deps/keydb.rs` 的 KEYDB 原子写入同一策略：同卷临时文件 `sync_all` 后
/// `rename`（Windows 上 std 的 rename 对应 `MoveFileEx(MOVEFILE_REPLACE_EXISTING)`），
/// 失败时删除临时文件、目标文件保持原样（要么旧表要么新表，不会半截）。
pub fn install_bin_atomically(
    bytes: &[u8],
    target: &Path,
) -> Result<InstalledOffsetTable, OffsetInstallError> {
    // 1) 新表必须先通过解析（长度/记录非空），绝不拿坏字节覆盖旧表。
    let parsed = DriveOffsetTable::parse(bytes)
        .map_err(|error| OffsetInstallError::InvalidTable(error.to_string()))?;
    if parsed.is_empty() {
        return Err(OffsetInstallError::InvalidTable("表中没有记录".to_string()));
    }
    let parent = target
        .parent()
        .ok_or_else(|| OffsetInstallError::WriteFailed("目标路径没有父目录".to_string()))?;
    fs::create_dir_all(parent).map_err(|error| {
        OffsetInstallError::WriteFailed(format!(
            "创建目标目录失败（{}）：{error}",
            parent.display()
        ))
    })?;

    // 2) 读旧表信息并备份（存在时先复制到同目录临时文件再 rename 为 `.bak`）。
    let previous_bytes = match fs::read(target) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(OffsetInstallError::BackupFailed(format!(
                "读取现有表失败（{}）：{error}",
                target.display()
            )));
        }
    };
    let previous_records = previous_bytes
        .as_deref()
        .and_then(|bytes| DriveOffsetTable::parse(bytes).ok())
        .map(|table| table.len());
    let backup_path = if let Some(previous) = &previous_bytes {
        let backup = table_backup_path(target);
        let temp = unique_sibling_path(&backup, "bak");
        let backup_result = (|| -> io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            file.write_all(previous)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &backup)
        })();
        if let Err(error) = backup_result {
            let _ = fs::remove_file(&temp);
            return Err(OffsetInstallError::BackupFailed(format!(
                "写备份失败（{}）：{error}",
                table_backup_path(target).display()
            )));
        }
        Some(table_backup_path(target))
    } else {
        None
    };

    // 3) 写同目录临时文件（唯一名 + create_new 防并发互踩）→ rename 覆盖目标。
    let temp = unique_sibling_path(target, "new");
    let write_result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, target)
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(OffsetInstallError::WriteFailed(format!(
            "{}：{error}",
            target.display()
        )));
    }
    // 4) 目录项落盘（尽力而为；失败不影响「新旧二选一」语义）。
    if let Some(parent) = target.parent() {
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }
    }
    let sha256 = sha256_hex(bytes);
    Ok(InstalledOffsetTable {
        path: target.to_path_buf(),
        records: parsed.len(),
        sha256,
        backup_path,
        previous_records,
    })
}

/// 从 `.bak` 回滚（原子替换；`.bak` 保留，可重复回滚）。
///
/// 与 [`install_bin_atomically`] 的关键差异：回滚**不得**再把当前 target 备份成
/// 新的 `.bak`——否则正在回滚的坏表会覆盖掉唯一的好备份（用户无法重试回滚）。
/// 这里把备份内容写到同目录临时文件后 `rename` 覆盖 target：原子替换、`.bak`
/// 逐字节保留、可幂等重复回滚；成功后删除过期的 `.meta.json` sidecar
/// （其记录数/SHA-256 已与回滚后的表不再匹配）。
pub fn restore_backup_atomically(
    target: &Path,
) -> Result<InstalledOffsetTable, OffsetInstallError> {
    let backup = table_backup_path(target);
    let bytes = match fs::read(&backup) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(OffsetInstallError::BackupMissing(backup));
        }
        Err(error) => return Err(OffsetInstallError::Io(error.to_string())),
    };
    // 1) 坏备份绝不能覆盖现有表（与安装路径同一校验）。
    let parsed = DriveOffsetTable::parse(&bytes)
        .map_err(|error| OffsetInstallError::InvalidTable(error.to_string()))?;
    if parsed.is_empty() {
        return Err(OffsetInstallError::InvalidTable(
            "备份表里没有记录".to_string(),
        ));
    }
    let parent = target
        .parent()
        .ok_or_else(|| OffsetInstallError::WriteFailed("目标路径没有父目录".to_string()))?;
    fs::create_dir_all(parent).map_err(|error| {
        OffsetInstallError::WriteFailed(format!(
            "创建目标目录失败（{}）：{error}",
            parent.display()
        ))
    })?;
    let previous_records = fs::read(target)
        .ok()
        .and_then(|existing| DriveOffsetTable::parse(&existing).ok())
        .map(|table| table.len());

    // 2) 同目录临时文件 → rename 覆盖 target（原子；`.bak` 不动）。
    let temp = unique_sibling_path(target, "restore");
    let write_result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, target)
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(OffsetInstallError::WriteFailed(format!(
            "{}：{error}",
            target.display()
        )));
    }
    if let Some(parent) = target.parent() {
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }
    }

    // 3) 删除过期 sidecar（不存在视为已清理；其它 IO 错误如实上报）。
    let meta_path = table_meta_path(target);
    match fs::remove_file(&meta_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(OffsetInstallError::Io(format!(
                "回滚成功但删除过期 sidecar（{}）失败：{error}",
                meta_path.display()
            )));
        }
    }
    Ok(InstalledOffsetTable {
        path: target.to_path_buf(),
        records: parsed.len(),
        sha256: sha256_hex(&bytes),
        backup_path: Some(backup),
        previous_records,
    })
}

/// 同目录唯一临时文件名（`.name.label-<pid>-<counter>-<nanos>`）。
fn unique_sibling_path(target: &Path, label: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "DriveOffsets.bin".to_string());
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0);
    parent.join(format!(
        ".{file_name}.{label}-{}-{counter}-{nanos}",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一条 0x45 字节记录（name 超过 33 字节截断；misc 仅写提交数）。
    fn record(offset: i16, name: &str, submissions: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; RECORD_SIZE];
        bytes[0..2].copy_from_slice(&offset.to_le_bytes());
        let name_bytes = name.as_bytes();
        let copy_len = name_bytes.len().min(NAME_SIZE);
        bytes[NAME_OFFSET..NAME_OFFSET + copy_len].copy_from_slice(&name_bytes[..copy_len]);
        bytes[MISC_OFFSET..MISC_OFFSET + 4].copy_from_slice(&submissions.to_le_bytes());
        bytes
    }

    fn table(records: &[(i16, &str, u32)]) -> DriveOffsetTable {
        let mut bytes = Vec::new();
        for (offset, name, submissions) in records {
            bytes.extend_from_slice(&record(*offset, name, *submissions));
        }
        DriveOffsetTable::parse(&bytes).expect("valid fixture")
    }

    #[test]
    fn parses_record_layout() {
        let bytes = record(667, "PIONEER  - BD-RW   BDR-UD04", 255);
        assert_eq!(bytes.len(), RECORD_SIZE);
        let table = DriveOffsetTable::parse(&bytes).unwrap();
        assert_eq!(table.len(), 1);
        let entry = table.entries().next().unwrap();
        assert_eq!(entry.offset, 667);
        assert_eq!(entry.name, "PIONEER  - BD-RW   BDR-UD04");
        assert_eq!(entry.submissions, 255);
    }

    #[test]
    fn parses_negative_offset_and_trailing_padding() {
        let table = table(&[(-54, "PIONEER  - DVD-RW  DVR-103", 17)]);
        let entry = table.entries().next().unwrap();
        assert_eq!(entry.offset, -54);
        assert_eq!(entry.submissions, 17);
    }

    #[test]
    fn rejects_bad_length_and_empty_input() {
        assert_eq!(
            DriveOffsetTable::parse(&[]).unwrap_err(),
            OffsetTableError::Empty
        );
        assert_eq!(
            DriveOffsetTable::parse(&[0u8; 3]).unwrap_err(),
            OffsetTableError::BadLength {
                bytes: 3,
                remainder: 3
            }
        );
    }

    #[test]
    fn split_name_handles_vendor_product_and_vendorless_rows() {
        assert_eq!(
            split_vendor_product("PIONEER  - BD-RW   BDR-UD04"),
            ("PIONEER".to_string(), "BD-RW   BDR-UD04".to_string())
        );
        assert_eq!(
            split_vendor_product("- 16X12 DVD DUAL"),
            (String::new(), "16X12 DVD DUAL".to_string())
        );
        assert_eq!(
            split_vendor_product("Acer AXD"),
            (String::new(), "Acer AXD".to_string())
        );
    }

    #[test]
    fn matched_offset_prefers_highest_submissions() {
        // 同一规范化 key（仅空白差异）两条记录：脏记录 +6（1 次提交）与
        // 正确 +667（255 次提交）。必须取提交数高者，不能取第一条。
        let table = table(&[
            (6, "PIONEER  -  BDR-UD04", 1),
            (667, "PIONEER - BDR-UD04", 255),
        ]);
        let matched = table.match_drive("PIONEER ", "BDR-UD04").unwrap();
        assert_eq!(matched.offset, 667);
        assert_eq!(matched.submissions, 255);
        assert_eq!(matched.matched_name, "PIONEER - BDR-UD04");
        assert!(matched.exact);
    }

    #[test]
    fn matched_offset_handles_spacing_case_and_dedup() {
        let table = table(&[
            (6, "ASUS     -   DRW-24B1ST", 2),
            (6, "ASUS     - DRW-24B1ST", 255),
            (48, "ASUS     - DRW-24D5MT", 10),
        ]);
        let matched = table.match_drive("asus    ", "drw-24b1st     ").unwrap();
        assert_eq!(matched.offset, 6);
        assert_eq!(matched.submissions, 255);
        assert!(matched.exact);
    }

    #[test]
    fn vendorless_row_matches_full_name_candidate() {
        let table = table(&[(91, "- 16X12 DVD DUAL", 10)]);
        let matched = table.match_drive("", "16X12 DVD DUAL").unwrap();
        assert_eq!(matched.offset, 91);
        assert_eq!(matched.submissions, 10);
    }

    #[test]
    fn interface_prefix_fallback_matches() {
        let table = table(&[(6, "SAMSUNG - DVD  SH-224", 30)]);
        // INQUIRY 的被桥接芯片加上了 "USB " 前缀
        let matched = table.match_drive("SAMSUNG", "USB DVD  SH-224").unwrap();
        assert_eq!(matched.offset, 6);
        assert!(!matched.exact);
    }

    #[test]
    fn unmatched_drive_returns_none_but_suggests_same_vendor() {
        let table = table(&[
            (667, "PIONEER  - BD-RW   BDR-UD04", 255),
            (6, "PIONEER  - DVD-RW  DVR-221", 3),
            (48, "ASUS     - DRW-24B1ST", 10),
        ]);
        assert_eq!(table.match_drive("PIONEER ", "BD-RW   BDR-9999"), None);
        let suggestions = table.suggestions("PIONEER ", "BDR-9999", 5);
        assert_eq!(suggestions.len(), 2);
        assert!(
            suggestions
                .iter()
                .all(|entry| entry.name.starts_with("PIONEER"))
        );
        assert_eq!(suggestions[0].submissions, 255);
    }

    #[test]
    fn suggestions_do_not_let_short_products_hijack_the_list() {
        // Major ⑥ 回归：官方表含 `DVD - RW`（product="RW"，259 次提交）与
        // `DVDROM 8 - X`（product="X"）。查询未收录的 `BD-RW BDR-UD04` 时：
        // - 旧实现反向 contains（查询串包含表内 "RW"）命中 DVD-RW，且 259 次
        //   提交让它排在所有 Pioneer 记录之前；
        // - 新实现：同厂商候选优先，且短型号（<4 字符）不参与跨厂商模糊匹配。
        let table = table(&[
            (6, "DVD      - RW", 259),
            (2, "DVDROM 8 - X", 2),
            (667, "PIONEER  - BD-RW   BDR-UD04", 255),
            (3, "PIONEER  - DVD-RW  DVR-221", 3),
        ]);
        let suggestions = table.suggestions("PIONEER ", "BD-RW   BDR-9999", 10);
        assert_eq!(suggestions.len(), 2);
        assert!(
            suggestions
                .iter()
                .all(|entry| entry.name.starts_with("PIONEER")),
            "同厂商候选必须优先且短型号不得混入：{:?}",
            suggestions.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        assert_eq!(suggestions[0].name, "PIONEER  - BD-RW   BDR-UD04");
        assert_eq!(suggestions[0].submissions, 255);
    }

    #[test]
    fn suggestions_same_vendor_beats_higher_confidence_cross_vendor_fuzzy() {
        let table = table(&[
            (48, "ASUS     - XYZ-1234", 400),
            (3, "PIONEER  - DVD-RW  DVR-221", 3),
        ]);
        // 查询 query product "XYZ-1234" 会前向模糊命中 ASUS（400 次提交），
        // 但 PIONEER 是同厂商 → tier 0 优先。
        let suggestions = table.suggestions("PIONEER", "XYZ-1234", 10);
        assert_eq!(suggestions.len(), 2);
        assert_eq!(suggestions[0].name, "PIONEER  - DVD-RW  DVR-221");
        assert_eq!(suggestions[1].name, "ASUS     - XYZ-1234");
    }

    #[test]
    fn suggestions_forward_substring_needs_min_length() {
        let offset_table = table(&[
            (667, "PIONEER  - BD-RW   BDR-UD04", 255),
            (91, "- 16X12 DVD DUAL", 10),
        ]);
        // 查询 product 是表内型号的子串（≥4 字符）→ 前向模糊命中（跨厂商）。
        let suggestions = offset_table.suggestions("", "BDR-UD04", 5);
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].name, "PIONEER  - BD-RW   BDR-UD04");
        // 查询 product 只有 1~3 字符 → 不参与跨厂商模糊匹配
        assert!(offset_table.suggestions("", "RW", 5).is_empty());
        assert!(offset_table.suggestions("", "X", 5).is_empty());
        // limit = 0 / 空表
        assert!(
            offset_table
                .suggestions("PIONEER", "whatever", 0)
                .is_empty()
        );
        assert!(
            DriveOffsetTable::default()
                .suggestions("PIONEER", "BDR-UD04", 5)
                .is_empty()
        );
        // Nit（R33）：`product_long_enough` 同样约束同厂商 tier 0 型号加权——
        // 查询型号 "RW"（2 字符）时同厂商记录都只按 tier 1（提交数降序）排序，
        // 不会因表内 product 包含 "RW" 就被提到 tier 0 抢到列表首。
        let same_vendor_short = table(&[
            (6, "PIONEER  - DVD-RW  DVR-221", 300),
            (667, "PIONEER  - BD-RE  RW", 10),
        ]);
        let suggestions = same_vendor_short.suggestions("PIONEER", "RW", 5);
        assert_eq!(suggestions.len(), 2);
        assert_eq!(suggestions[0].name, "PIONEER  - DVD-RW  DVR-221");
        assert_eq!(suggestions[1].name, "PIONEER  - BD-RE  RW");
        // ≥4 字符的型号命中才升到 tier 0（压过提交数更高的同厂商其它型号）
        let suggestions = same_vendor_short.suggestions("PIONEER", "DVR-221", 5);
        assert_eq!(suggestions[0].name, "PIONEER  - DVD-RW  DVR-221");
    }

    #[test]
    fn suggestions_prefer_same_vendor_model_hit_over_other_models() {
        // Major ⑥（三档）：查询 ("PIONEER", "BDR-UD04") 时，同厂商型号命中
        // （+667，255 次提交）必须排在同厂商其它型号（+6，518 次提交）之前。
        let table = table(&[
            (667, "PIONEER  - BD-RW   BDR-UD04", 255),
            (6, "PIONEER  - DVD-RW  DVR-221L", 518),
            (48, "ASUS     - BDR-UD04", 10),
        ]);
        let suggestions = table.suggestions("PIONEER ", "BDR-UD04", 5);
        assert_eq!(suggestions[0].name, "PIONEER  - BD-RW   BDR-UD04");
        assert_eq!(suggestions[1].name, "PIONEER  - DVD-RW  DVR-221L");
        // 跨厂商型号命中排在同厂商之后（tier 2）
        assert_eq!(suggestions[2].name, "ASUS     - BDR-UD04");
    }

    #[test]
    fn interface_prefix_strip_requires_word_boundary() {
        assert_eq!(
            strip_interface_prefix("USB DVD SH-224").as_deref(),
            Some("DVD SH-224")
        );
        assert_eq!(
            strip_interface_prefix("USB2.0 DVD SH-224").as_deref(),
            Some("DVD SH-224")
        );
        assert_eq!(
            strip_interface_prefix("ESATA BDR-UD04").as_deref(),
            Some("BDR-UD04")
        );
        // Major ④：`-` 既是词边界也必须一并剥离（否则回退键变成 "-DVD ..."）
        assert_eq!(
            strip_interface_prefix("USB-DVD SH-224").as_deref(),
            Some("DVD SH-224")
        );
        assert_eq!(
            strip_interface_prefix("USB2.0-DVD SH-224").as_deref(),
            Some("DVD SH-224")
        );
        assert_eq!(
            strip_interface_prefix("USB - DVD SH-224").as_deref(),
            Some("DVD SH-224")
        );
        // 只有前缀 + `-`、没有型号 → 不剥离（旧实现返回 Some("-")）
        assert_eq!(strip_interface_prefix("USB-"), None);
        assert_eq!(strip_interface_prefix("ESATA--"), None);
        // 型号本身以这些字母开头但无词边界 → 不剥离
        assert_eq!(strip_interface_prefix("ESATAPI-123"), None);
        assert_eq!(strip_interface_prefix("SATA2-BRIDGE"), None);
        assert_eq!(strip_interface_prefix("USBHUB-3"), None);
        // 前缀后没有内容 → 不剥离
        assert_eq!(strip_interface_prefix("USB"), None);
        assert_eq!(strip_interface_prefix("PIONEER"), None);
        // Minor（R33）：长前缀命中且余串为空时必须直接返回 None，不得穿透到
        // 更短前缀。外置 USB 桥接芯片常把型号报成 "USB 2.0"/"USB 3.0"，旧实现
        // 会继续命中 "USB" 并返回 Some("2.0")/Some("2.0-")/Some("3.0")，拆出
        // 无效候选键 "2.0|<product>"。
        assert_eq!(strip_interface_prefix("USB 2.0"), None);
        assert_eq!(strip_interface_prefix("USB 2.0-"), None);
        assert_eq!(strip_interface_prefix("USB 3.0"), None);
        assert_eq!(strip_interface_prefix("USB 3.0-"), None);
        assert_eq!(strip_interface_prefix("USB 3.1"), None);
        assert_eq!(strip_interface_prefix("USB 3.2-"), None);
        assert_eq!(strip_interface_prefix("USB2.0"), None);
        assert_eq!(strip_interface_prefix("USB3.0-"), None);
        // 带型号时仍能正常剥离（长前缀优先，不得因上面的提前返回而失效）
        assert_eq!(
            strip_interface_prefix("USB 2.0 DVD SH-224").as_deref(),
            Some("DVD SH-224")
        );
        assert_eq!(
            strip_interface_prefix("USB 3.0-DVD SH-224").as_deref(),
            Some("DVD SH-224")
        );
        // 仍是独立函数级别的检查：vendor 加前缀的回退匹配仍可用
        let pioneer_table = table(&[(667, "PIONEER  - BD-RW   BDR-UD04", 255)]);
        let matched = pioneer_table.match_drive("PIONEER", "USBBD-RW BDR-UD04");
        assert_eq!(matched, None, "无词边界的 USB 前缀不应被剥离");
        // Minor（R33）端到端回归：product 以 "USB 2.0"/"USB 3.0" 开头时，必须
        // 剥成 "DVD SH-224" 才能命中回退表；旧实现剥成 "2.0 DVD SH-224" 必不命中。
        let samsung_bridge_table = table(&[(6, "SAMSUNG - DVD  SH-224", 30)]);
        for product in ["USB 2.0 DVD  SH-224", "USB 3.0 DVD SH-224"] {
            let matched = samsung_bridge_table
                .match_drive("SAMSUNG", product)
                .unwrap_or_else(|| panic!("{product:?} 应剥离完整接口前缀后命中回退表"));
            assert_eq!(matched.offset, 6);
            assert!(!matched.exact);
        }
        // Major ④ 回归：`USB-` 词边界的检测结果必须真正命中回退表
        let samsung_table = table(&[(6, "SAMSUNG - DVD  SH-224", 30)]);
        let matched = samsung_table
            .match_drive("SAMSUNG", "USB-DVD  SH-224")
            .expect("USB- 前缀应被剥离后命中");
        assert_eq!(matched.offset, 6);
        assert!(!matched.exact);
    }

    #[test]
    fn empty_table_is_rejected() {
        // 一条全空名称的记录视为无效 → 空表
        let bytes = vec![0u8; RECORD_SIZE];
        assert_eq!(
            DriveOffsetTable::parse(&bytes).unwrap_err(),
            OffsetTableError::Empty
        );
    }

    #[test]
    fn load_missing_file_reports_io_error() {
        let error = DriveOffsetTable::load("definitely/not/a/file/DriveOffsets.bin").unwrap_err();
        assert!(matches!(error, OffsetTableError::Io(_)));
    }

    /// 开发期只读冒烟测试：仓库 `research/tmp/DriveOffsets.bin`（339,204 B 官方快照）。
    /// 文件缺失时（例如打包后的 crate 单独测试）自动跳过，不依赖网络/光驱。
    #[test]
    fn real_official_snapshot_smoke() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("research")
            .join("tmp")
            .join("DriveOffsets.bin");
        let Ok(bytes) = std::fs::read(&path) else {
            eprintln!("skip: {} 不存在", path.display());
            return;
        };
        assert_eq!(bytes.len(), 339_204, "官方快照大小应为 4916 × 0x45");
        let table = DriveOffsetTable::parse(&bytes).unwrap();
        assert_eq!(table.len(), 4_916);

        // 本机 BDR-UD04：主记录 +667（255 次提交；注意提交次数**无 255 饱和**，
        // 官方 2026-11 快照存在 518 等 >255 的值，旧注释「饱和 255」是错的）
        let matched = table.match_drive("PIONEER ", "BD-RW   BDR-UD04").unwrap();
        assert_eq!(matched.offset, 667);
        assert!(matched.submissions >= 20);
        // BDR-UD04D 变体（表内 "BD-RW  BDR-UD04D"，型号字段空格数不同）
        let matched_d = table.match_drive("PIONEER ", "BD-RW  BDR-UD04D").unwrap();
        assert_eq!(matched_d.offset, 667);
        assert_eq!(matched_d.submissions, 20);
        // 未收录型号 → None
        assert_eq!(table.match_drive("PIONEER ", "BD-RW   BDR-NOTEXIST"), None);

        // Major ⑥ 真实快照回归：查询未收录的 BDR-xxxx 时，建议列表不得被表内
        // product="RW" 的 `DVD - RW`（259 次提交）抢占；同厂商 Pioneer 候选优先。
        let suggestions = table.suggestions("PIONEER ", "BD-RW   BDR-NOTEXIST", 5);
        assert!(!suggestions.is_empty());
        assert!(
            suggestions
                .iter()
                .all(|entry| entry.name.starts_with("PIONEER")),
            "真实快照建议列表出现跨厂商/短型号脏记录：{:?}",
            suggestions.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        // 提交次数无 255 饱和：官方快照存在 >255 的记录（最大 518）。
        assert!(
            table.entries().any(|entry| entry.submissions > 255),
            "官方快照应存在 >255 的提交次数（旧注释「饱和 255」错误）"
        );
        assert!(
            table.entries().all(|entry| entry.submissions <= 518),
            "官方 2026-11 快照最大提交次数应为 518"
        );
    }
}

/// R93：AccurateRip 公开表解析 / 校验 / 原子替换 / 回滚 / sidecar 测试。
///
/// 全部离线：HTML 用内联 fixture（真实页面仅开发期只读快照冒烟，文件缺失跳过），
/// 落盘只用 `TempDir`，**不联网、不触碰用户目录**。
#[cfg(test)]
mod auto_update_tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    fn html_row(name: &str, offset: &str, submissions: &str, percent: &str) -> String {
        format!(
            "<tr><td bgcolor=\"#FCFCFC\"><font face=\"Arial\" size=\"2\">{name}</font></td>\
             <td align=\"center\"><font face=\"Arial\" size=\"2\">{offset}</font></td>\
             <td align=\"center\"><font face=\"Arial\" size=\"2\">{submissions}</font></td>\
             <td align=\"center\"><font face=\"Arial\" size=\"2\">{percent}</font></td></tr>"
        )
    }

    fn sample_html() -> String {
        let mut html = String::from(
            "<html><head><title>Digital Audio Extraction</title></head><body>\
             <p>intro paragraph with <i>[Purged]</i> text</p>\
             <table><tr>\
             <td bgcolor=\"#000000\"><font color=\"#FFFFFF\"><b>CD Drive</b></font></td>\
             <td><b>Correction Offset</b></td><td><b>Submitted By</b></td>\
             <td><b>Percentage Agree</b></td></tr>",
        );
        html.push_str(&html_row(
            "PIONEER  - BD-RW   BDR-UD04",
            "+667",
            "255",
            "100%",
        ));
        html.push_str(&html_row("ASUS     - DRW-24B1ST", "-54", "10", "99%"));
        html.push_str(&html_row("TOSHIBA  - SD-C2&amp;1", "+91", "7", "93.5%"));
        html.push_str(&html_row("DVD      - RW", "[Purged]", "0", "100%"));
        // 字段缺失的脏行 → skipped，不影响整体解析。
        html.push_str("<tr><td>only one cell</td></tr>");
        html.push_str("</table></body></html>");
        html
    }

    #[test]
    fn parses_public_table_rows_and_counts_purged_and_skipped() {
        let parsed = parse_accuraterip_html(&sample_html()).expect("fixture 必须可解析");
        assert_eq!(parsed.records.len(), 3);
        assert_eq!(parsed.purged_rows, 1);
        assert_eq!(parsed.skipped_rows, 2, "表头 + 单单元格行都应计 skipped");
        let pioneer = &parsed.records[0];
        // 单元格清洗会折叠连续空白（匹配靠 normalize_name，多空格无影响）。
        assert_eq!(pioneer.name, "PIONEER - BD-RW BDR-UD04");
        assert_eq!(pioneer.offset, 667);
        assert_eq!(pioneer.submissions, 255);
        assert_eq!(pioneer.percent, 100);
        assert_eq!(parsed.records[1].offset, -54);
        // HTML 实体解码 + 百分比四舍五入（空白同样折叠为单空格）。
        assert_eq!(parsed.records[2].name, "TOSHIBA - SD-C2&1");
        assert_eq!(parsed.records[2].percent, 94);
    }

    #[test]
    fn apply_percent_records_matches_without_submissions_and_takes_max() {
        let mut table = DriveOffsetTable::parse(
            &[
                (667i16, "PIONEER  - BD-RW   BDR-UD04", 255u32),
                (6i16, "ASUS     - DRW-24B1ST", 10u32),
            ]
            .iter()
            .flat_map(|(offset, name, submissions)| {
                let mut record = vec![0u8; RECORD_SIZE];
                record[0..2].copy_from_slice(&offset.to_le_bytes());
                let name_bytes = name.as_bytes();
                let end = name_bytes.len().min(NAME_SIZE);
                record[2..2 + end].copy_from_slice(&name_bytes[..end]);
                let misc = 2 + NAME_SIZE;
                record[misc..misc + 4].copy_from_slice(&submissions.to_le_bytes());
                record
            })
            .collect::<Vec<u8>>(),
        )
        .unwrap();
        assert!(!table.has_percent_data());
        // HTML 的 submissions 与 bin 不同（BDR-UD04 真实数据：bin=255 / HTML=587），
        // 仍必须按 (规范化名称, offset) 命中；同名多行取最大 percent。
        let matched = table.apply_percent_records(&[
            HtmlOffsetRecord {
                name: "PIONEER - BD-RW BDR-UD04".to_string(),
                offset: 667,
                submissions: 587,
                percent: 87,
            },
            HtmlOffsetRecord {
                name: "PIONEER - BD-RW BDR-UD04".to_string(),
                offset: 667,
                submissions: 12,
                percent: 100,
            },
            HtmlOffsetRecord {
                name: "UNKNOWN - DRIVE".to_string(),
                offset: 1,
                submissions: 1,
                percent: 50,
            },
        ]);
        assert_eq!(matched, 1);
        assert!(table.has_percent_data());
        let pioneer = table.entries().find(|entry| entry.offset == 667).unwrap();
        assert_eq!(pioneer.percent, Some(100));
        let asus = table.entries().find(|entry| entry.offset == 6).unwrap();
        assert_eq!(asus.percent, None, "未匹配到的条目不伪造百分比");
        let matched = table
            .match_drive("PIONEER", "BD-RW   BDR-UD04")
            .expect("官方表命中");
        assert_eq!(matched.percent, Some(100), "MatchedOffset 必须带百分比");
    }

    #[test]
    fn load_table_with_meta_attaches_percents_from_sibling_html_snapshot() {
        let dir = TempDir::new("offsets-percent-html");
        let table_path = dir.path().join("DriveOffsets.bin");
        let records = vec![
            HtmlOffsetRecord {
                name: "PIONEER  - BD-RW   BDR-UD04".to_string(),
                offset: 667,
                submissions: 255,
                percent: 100,
            },
            HtmlOffsetRecord {
                name: "ASUS     - DRW-24B1ST".to_string(),
                offset: 6,
                submissions: 10,
                percent: 99,
            },
        ];
        fs::write(&table_path, encode_records_to_bin(&records)).unwrap();
        // R94：开发期仓库 research/tmp 与离线审计布局都把官方 HTML 快照放在表同目录。
        fs::write(
            dir.path().join("accuraterip-driveoffsets.htm"),
            sample_html(),
        )
        .unwrap();
        let loaded = load_table_with_meta(&table_path, OffsetTableOrigin::UserTable)
            .expect("合法表 + HTML 快照应加载成功");
        assert!(loaded.table.has_percent_data());
        let pioneer = loaded
            .table
            .entries()
            .find(|entry| entry.offset == 667)
            .expect("BDR-UD04 记录");
        assert_eq!(pioneer.percent, Some(100));
        // 纯 bin（无 HTML 快照）：percent 必须 None（不伪造）。
        let bare_dir = TempDir::new("offsets-percent-bare");
        let bare_path = bare_dir.path().join("DriveOffsets.bin");
        fs::write(&bare_path, encode_records_to_bin(&records)).unwrap();
        let bare = load_table_with_meta(&bare_path, OffsetTableOrigin::Bundled).unwrap();
        assert!(!bare.table.has_percent_data());
        assert!(bare
            .table
            .entries()
            .all(|entry| entry.percent.is_none()));
    }

    #[test]
    fn rejects_empty_and_structureless_html() {        assert_eq!(
            parse_accuraterip_html("").unwrap_err(),
            OffsetHtmlError::Empty
        );
        assert_eq!(
            parse_accuraterip_html("   \n\t ").unwrap_err(),
            OffsetHtmlError::Empty
        );
        // 代理登录页/页面结构变化：没有任何数据行 → 结构化错误（不是空表）。
        let error = parse_accuraterip_html("<html><body>login required</body></html>").unwrap_err();
        assert!(matches!(error, OffsetHtmlError::NoDataRows { .. }));
        // 只有表头没有数据行同样必须报错。
        let error = parse_accuraterip_html(
            "<table><tr><td>CD Drive</td><td>Correction Offset</td>\
             <td>Submitted By</td><td>Percentage Agree</td></tr></table>",
        )
        .unwrap_err();
        assert!(matches!(error, OffsetHtmlError::NoDataRows { .. }));
    }

    #[test]
    fn decodes_windows_1252_when_not_utf8() {
        // 0xAE = ®（Windows-1252）；UTF-8 非法字节序列按 CP1252 解码。
        // 用 Vec（而非数组字面量）避免编译器把非法 UTF-8 常量折叠成 `invalid_from_utf8` 警告。
        let bytes: Vec<u8> = vec![
            b'P', b'I', b'O', b'N', b'E', b'E', b'R', b' ', b'-', b' ', b'B', b'D', b'-', b'R',
            b'W', b' ', 0xAE,
        ];
        assert!(std::str::from_utf8(&bytes).is_err());
        assert_eq!(decode_html_bytes(&bytes), "PIONEER - BD-RW ®");
        assert_eq!(decode_html_bytes(b"plain ascii"), "plain ascii");
    }

    fn record(name: &str, offset: i32, submissions: u32) -> HtmlOffsetRecord {
        HtmlOffsetRecord {
            name: name.to_string(),
            offset,
            submissions,
            percent: 100,
        }
    }

    #[test]
    fn validation_enforces_all_four_gates() {
        // 基线 4 → 下限 ceil(4×90%) = 4。
        assert_eq!(min_expected_records(4), 4);
        assert_eq!(min_expected_records(BUNDLED_SNAPSHOT_RECORDS), 4_425);
        let good = vec![
            record("PIONEER  - BD-RW   BDR-UD04", 667, 255),
            record("ASUS     - DRW-24B1ST", 6, 10),
            record("TOSHIBA  - SD-C2&1", -54, 7),
            record("PIONEER  - BD-RW   BDR-UD04", 6, 1),
        ];
        let stats = validate_html_records(&good, 4).expect("4 条合法记录应通过");
        assert_eq!(stats.records, 4);
        assert_eq!(stats.duplicate_keys, 1, "两条 BDR-UD04 记录同键");
        assert_eq!(stats.multi_offset_keys, 1);

        // 门槛 1：记录数 < 90% 基线。
        let error = validate_html_records(&good[..3], 4).unwrap_err();
        assert!(matches!(error, OffsetValidationError::TooFewRecords { .. }));
        // 门槛 2：offset 越界。
        let mut out_of_range = good.clone();
        out_of_range[0].offset = 2_001;
        let error = validate_html_records(&out_of_range, 4).unwrap_err();
        assert!(matches!(
            error,
            OffsetValidationError::OffsetOutOfRange { .. }
        ));
        // 门槛 3：submissions == 0。
        let mut zero = good.clone();
        zero[1].submissions = 0;
        let error = validate_html_records(&zero, 4).unwrap_err();
        assert!(matches!(
            error,
            OffsetValidationError::ZeroSubmissions { .. }
        ));
        // 门槛 4：同名不同偏移且提交数并列（无法唯一判定主记录）→ 冲突。
        let mut conflict = good.clone();
        conflict[3].submissions = 255; // +667 与 +6 并列最高
        let error = validate_html_records(&conflict, 4).unwrap_err();
        match error {
            OffsetValidationError::DuplicateKeyConflict { offsets, .. } => {
                assert_eq!(offsets, vec![6, 667]);
            }
            other => panic!("期望 DuplicateKeyConflict，实际 {other:?}"),
        }
    }

    #[test]
    fn encode_records_to_bin_round_trips_through_parser() {
        let records = vec![
            record("PIONEER  - BD-RW   BDR-UD04", 667, 255),
            record("ASUS     - DRW-24B1ST", -54, 10),
        ];
        let bytes = encode_records_to_bin(&records);
        assert_eq!(bytes.len(), 2 * RECORD_SIZE);
        let table = DriveOffsetTable::parse(&bytes).expect("编码结果必须是合法 69B 记录");
        assert_eq!(table.len(), 2);
        let matched = table.match_drive("PIONEER ", "BD-RW   BDR-UD04").unwrap();
        assert_eq!(matched.offset, 667);
        assert_eq!(matched.submissions, 255);
        assert_eq!(table.match_drive("ASUS", "DRW-24B1ST").unwrap().offset, -54);
    }

    #[test]
    fn atomic_install_backs_up_previous_table_and_rollback_restores_it() {
        let root = TempDir::new("offsets-install");
        let target = root.path().join("data").join("DriveOffsets.bin");
        // 先安装旧表（无旧文件 → 无备份）。
        let old_bytes = encode_records_to_bin(&[
            record("PIONEER  - BD-RW   BDR-UD04", 6, 1),
            record("ASUS     - DRW-24B1ST", 6, 10),
        ]);
        let first = install_bin_atomically(&old_bytes, &target).expect("首次安装");
        assert_eq!(first.records, 2);
        assert!(first.backup_path.is_none(), "首次写入没有旧表可备份");
        assert_eq!(fs::read(&target).unwrap(), old_bytes);

        // 再安装新表：旧表必须被备份为 .bak。
        let new_bytes = encode_records_to_bin(&[
            record("PIONEER  - BD-RW   BDR-UD04", 667, 255),
            record("ASUS     - DRW-24B1ST", 6, 10),
            record("TOSHIBA  - SD-C2&1", -54, 7),
        ]);
        let second = install_bin_atomically(&new_bytes, &target).expect("替换安装");
        assert_eq!(second.records, 3);
        assert_eq!(second.previous_records, Some(2));
        assert_eq!(second.sha256, sha256_hex(&new_bytes));
        let backup = second.backup_path.clone().expect("必须生成 .bak");
        assert_eq!(fs::read(&backup).unwrap(), old_bytes);
        assert_eq!(fs::read(&target).unwrap(), new_bytes);
        // 不残留临时文件。
        let leftovers: Vec<String> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "不得残留临时文件：{leftovers:?}");

        // 回滚：目标恢复为旧表，`.bak` 保留（可重复回滚）。
        let restored = restore_backup_atomically(&target).expect("回滚");
        assert_eq!(restored.records, 2);
        assert_eq!(fs::read(&target).unwrap(), old_bytes);
        assert!(backup.is_file(), "回滚后 .bak 应保留");
    }

    #[test]
    fn install_rejects_invalid_table_and_keeps_existing_file() {
        let root = TempDir::new("offsets-install-invalid");
        let target = root.path().join("DriveOffsets.bin");
        let old_bytes = encode_records_to_bin(&[record("PIONEER - BD-RW BDR-UD04", 667, 255)]);
        install_bin_atomically(&old_bytes, &target).expect("首次安装");
        // 长度不是 69 的倍数 → 拒绝且旧表保持原样。
        let error = install_bin_atomically(&[1u8, 2, 3], &target).unwrap_err();
        assert!(matches!(error, OffsetInstallError::InvalidTable(_)));
        assert_eq!(fs::read(&target).unwrap(), old_bytes);
        // 没有 .bak 时回滚 → 结构化 BackupMissing。
        let root2 = TempDir::new("offsets-restore-missing");
        let target2 = root2.path().join("DriveOffsets.bin");
        let error = restore_backup_atomically(&target2).unwrap_err();
        assert!(matches!(error, OffsetInstallError::BackupMissing(_)));
    }

    #[test]
    fn sidecar_metadata_round_trips_and_load_view_uses_it() {
        let root = TempDir::new("offsets-sidecar");
        let target = root.path().join("DriveOffsets.bin");
        let bytes = encode_records_to_bin(&[
            record("PIONEER  - BD-RW   BDR-UD04", 667, 255),
            record("ASUS     - DRW-24B1ST", 6, 10),
        ]);
        install_bin_atomically(&bytes, &target).expect("安装");
        assert!(load_table_meta(&target).is_none());
        let meta = OffsetTableMeta {
            origin: OffsetTableOrigin::AutoSynced,
            records: 2,
            snapshot_date: Some("2026-11-29".to_string()),
            sha256: Some(sha256_hex(&bytes)),
            source_url: Some(DEFAULT_OFFSETS_URL.to_string()),
            html_sha256: Some("aa".repeat(32)),
            purged_rows: Some(7),
            skipped_rows: Some(2),
            ..OffsetTableMeta::default()
        };
        write_table_meta(&target, &meta).expect("写 sidecar");
        let loaded = load_table_with_meta(&target, OffsetTableOrigin::Bundled).expect("加载视图");
        assert_eq!(
            loaded.table.len(),
            2,
            "loaded 结构体应保留 DriveOffsetTable"
        );
        assert_eq!(
            loaded.origin,
            OffsetTableOrigin::AutoSynced,
            "sidecar 来源优先"
        );
        assert_eq!(loaded.snapshot_date.as_deref(), Some("2026-11-29"));
        assert!(loaded.meta.is_some());
        let matched = loaded
            .table
            .match_drive("PIONEER ", "BD-RW   BDR-UD04")
            .unwrap();
        assert_eq!(matched.offset, 667);

        // sidecar 记录数不符（陈旧）→ 忽略 sidecar，回退调用方推断来源。
        let stale = OffsetTableMeta {
            records: 999,
            origin: OffsetTableOrigin::Imported,
            ..meta
        };
        write_table_meta(&target, &stale).expect("写陈旧 sidecar");
        let loaded = load_table_with_meta(&target, OffsetTableOrigin::UserTable).unwrap();
        assert_eq!(loaded.origin, OffsetTableOrigin::UserTable);
        assert!(loaded.meta.is_none());
        assert_eq!(loaded.table.origin(), OffsetTableOrigin::UserTable);
    }

    /// 开发期只读冒烟：真实官方 HTML 快照（`research/tmp/accuraterip-driveoffsets.htm`，
    /// 1.7 MB，2026-11 抓取；本地可选）。文件缺失时跳过，不联网。
    ///
    /// 真实数据口径（2026-11 实测）：4,886 个数据 `<tr>` = 4,878 有效行 + 7 `[Purged]`
    /// + 1 表头/介绍行；92 组同名键（其中 9 组多 offset，均有唯一最高提交数主记录）。
    #[test]
    fn real_public_html_snapshot_parses_validates_and_encodes() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("research")
            .join("tmp")
            .join("accuraterip-driveoffsets.htm");
        let Ok(bytes) = fs::read(&path) else {
            eprintln!("skip: {} 不存在", path.display());
            return;
        };
        let html = decode_html_bytes(&bytes);
        let parsed = parse_accuraterip_html(&html).expect("真实公开表必须可解析");
        assert_eq!(parsed.records.len(), 4_878, "2026-11 快照有效数据行");
        assert_eq!(parsed.purged_rows, 7, "[Purged] 行");
        assert!(parsed.skipped_rows <= 2, "表头/介绍行最多 2 行");
        assert!(
            parsed.records.len() >= min_expected_records(BUNDLED_SNAPSHOT_RECORDS),
            "真实公开表必须达到内置快照 90% 下限"
        );
        let stats = validate_html_records(&parsed.records, BUNDLED_SNAPSHOT_RECORDS)
            .expect("真实公开表必须通过全部门禁");
        assert_eq!(stats.records, 4_878);
        assert!(
            stats.multi_offset_keys >= 1,
            "真实表存在可判定的多 offset 同名键"
        );
        // 编码 → 解析：本地表必须保留 BDR-UD04 的正确主记录（+667，取提交数最高）。
        let bin = encode_records_to_bin(&parsed.records);
        let table = DriveOffsetTable::parse(&bin).expect("编码结果可解析");
        assert_eq!(table.len(), parsed.records.len());
        let matched = table
            .match_drive("PIONEER ", "BD-RW   BDR-UD04")
            .expect("真实表应包含 BDR-UD04");
        assert_eq!(matched.offset, 667);
        assert!(matched.submissions >= 20);
    }
}

/// Wave B（C6 / M9 / m1 / m7）回归：Tier 2 厂商别名 + 型号标点、HTML 实体
/// UTF-8 边界、ceil 下限、幂等回滚。
#[cfg(test)]
mod wave_b_tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    fn record(offset: i16, name: &str, submissions: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; RECORD_SIZE];
        bytes[0..2].copy_from_slice(&offset.to_le_bytes());
        let name_bytes = name.as_bytes();
        let copy_len = name_bytes.len().min(NAME_SIZE);
        bytes[NAME_OFFSET..NAME_OFFSET + copy_len].copy_from_slice(&name_bytes[..copy_len]);
        bytes[MISC_OFFSET..MISC_OFFSET + 4].copy_from_slice(&submissions.to_le_bytes());
        bytes
    }

    fn table(records: &[(i16, &str, u32)]) -> DriveOffsetTable {
        let mut bytes = Vec::new();
        for (offset, name, submissions) in records {
            bytes.extend_from_slice(&record(*offset, name, *submissions));
        }
        DriveOffsetTable::parse(&bytes).expect("valid fixture")
    }

    fn html(name: &str, offset: i32, submissions: u32, percent: u8) -> HtmlOffsetRecord {
        HtmlOffsetRecord {
            name: name.to_string(),
            offset,
            submissions,
            percent,
        }
    }

    #[test]
    fn tier2_vendor_aliases_match_bidirectionally() {
        // 表内只用规范名；查询用各种别名（以及反向：表内别名、查询规范名）。
        let canonical = table(&[
            (6, "LG ELECTRONICS - GH24NSD1", 10),
            (48, "PANASONIC - UJ8C2", 10),
            (12, "NEC - ND-3540A", 10),
            (6, "LITE-ON - DH-16D5S", 10),
            (6, "OPTIARC - AD-7170A", 10),
        ]);
        for (vendor, product, expected) in [
            ("HL-DT-ST", "GH24NSD1", 6),
            ("LG", "GH24NSD1", 6),
            ("LG ELECTRONICS", "GH24NSD1", 6),
            ("MATSHITA", "UJ8C2", 48),
            ("PANASONIC", "UJ8C2", 48),
            ("_NEC", "ND-3540A", 12),
            ("NEC", "ND-3540A", 12),
            ("JLMS", "DH-16D5S", 6),
            ("LITEON", "DH-16D5S", 6),
            ("LITE-ON", "DH-16D5S", 6),
            ("SONY NEC OPTIARC", "AD-7170A", 6),
            ("OPTIARC", "AD-7170A", 6),
        ] {
            let matched = canonical
                .match_drive(vendor, product)
                .unwrap_or_else(|| panic!("{vendor:?}/{product:?} 应通过厂商别名命中"));
            assert_eq!(matched.offset, expected, "{vendor:?}/{product:?}");
        }
        // 查询厂商与表内规范厂商完全一致时仍走 Tier 1（exact=true）；别名才 false。
        assert!(canonical
            .match_drive("LG ELECTRONICS", "GH24NSD1")
            .expect("Tier 1")
            .exact);
        assert!(!canonical
            .match_drive("HL-DT-ST", "GH24NSD1")
            .expect("Tier 2")
            .exact);

        // 反向：表内写别名，查询写另一个别名/规范名。
        let aliases = table(&[
            (6, "HL-DT-ST - GH24NSD1", 10),
            (48, "MATSHITA - UJ8C2", 10),
            (12, "_NEC - ND-3540A", 10),
            (6, "JLMS - DH-16D5S", 10),
            (6, "SONY NEC OPTIARC - AD-7170A", 10),
        ]);
        for (vendor, product, expected) in [
            ("LG ELECTRONICS", "GH24NSD1", 6),
            ("LG", "GH24NSD1", 6),
            ("PANASONIC", "UJ8C2", 48),
            ("NEC", "ND-3540A", 12),
            ("LITE-ON", "DH-16D5S", 6),
            ("OPTIARC", "AD-7170A", 6),
        ] {
            assert_eq!(
                aliases.match_drive(vendor, product).map(|m| m.offset),
                Some(expected),
                "{vendor:?}/{product:?}"
            );
        }
    }

    #[test]
    fn tier2_model_slash_and_hyphen_match_both_ways() {
        let table_with_slash = table(&[(6, "LITE-ON - DH/16D5S", 10)]);
        assert_eq!(
            table_with_slash
                .match_drive("LITEON", "DH-16D5S")
                .map(|matched| matched.offset),
            Some(6)
        );
        let table_with_hyphen = table(&[(6, "LITE-ON - DH-16D5S", 10)]);
        assert_eq!(
            table_with_hyphen
                .match_drive("JLMS", "DH/16D5S")
                .map(|matched| matched.offset),
            Some(6)
        );
        // 标点归一不改变 Tier 1：原始 `-` 精确匹配仍是 exact。
        assert!(
            table_with_hyphen
                .match_drive("LITE-ON", "DH-16D5S")
                .expect("Tier 1 精确")
                .exact
        );
    }

    #[test]
    fn tier1_raw_match_has_priority_over_tier2_alias() {
        let table = table(&[
            (6, "HL-DT-ST - GH24NSD1", 10),
            (667, "LG ELECTRONICS - GH24NSD1", 500),
        ]);
        // Tier 1 原始 key 命中 → 必须取 +6（不能因别名组里 +667 提交数高就改判）。
        let matched = table.match_drive("HL-DT-ST", "GH24NSD1").unwrap();
        assert_eq!(matched.offset, 6);
        assert!(matched.exact);
        assert_eq!(matched.matched_name, "HL-DT-ST - GH24NSD1");
        // 查询 "LG" 在 Tier 1 无精确 key → Tier 2 别名组：唯一最高提交数 +667。
        let matched = table.match_drive("LG", "GH24NSD1").unwrap();
        assert_eq!(matched.offset, 667);
        assert!(!matched.exact);
    }

    #[test]
    fn tier1_tied_submissions_with_different_offsets_are_not_silently_picked() {
        // 同名（空白规范化后完全一致）记录 offset 不同、提交数并列：
        // 无法判定主记录 → None，绝不按文件顺序取首条。
        let tied = table(&[
            (6, "PIONEER - BD-RW BDR-UD04", 255),
            (667, "PIONEER  - BD-RW   BDR-UD04", 255),
        ]);
        assert_eq!(
            tied.match_drive("PIONEER", "BD-RW BDR-UD04"),
            None,
            "Tier 1 并列同票且 offset 不同时不得任意选首条"
        );

        // 明确多数（唯一最高提交数）仍取该 offset。
        let majority = table(&[
            (6, "PIONEER - BD-RW BDR-UD04", 10),
            (667, "PIONEER  - BD-RW   BDR-UD04", 255),
            (667, "PIONEER - BD-RW  BDR-UD04", 20),
        ]);
        let matched = majority
            .match_drive("PIONEER", "BD-RW BDR-UD04")
            .expect("唯一最高提交数应可判定");
        assert_eq!(matched.offset, 667);
        assert_eq!(matched.submissions, 255);
        assert!(matched.exact);

        // offset 等值（不同记录/提交数）不算冲突：取提交数最高者。
        let agreeing = table(&[
            (667, "PIONEER - BD-RW BDR-UD04", 10),
            (667, "PIONEER  - BD-RW   BDR-UD04", 255),
        ]);
        let matched = agreeing
            .match_drive("PIONEER", "BD-RW BDR-UD04")
            .expect("offset 一致时必须可判定");
        assert_eq!(matched.offset, 667);
        assert_eq!(matched.submissions, 255);
        assert!(matched.exact);
    }

    #[test]
    fn tier2_alias_collisions_are_resolved_or_refused() {
        // offset 一致 → 取提交数最高。
        let agreeing = table(&[
            (667, "LG ELECTRONICS - MODELX", 20),
            (667, "HL-DT-ST - MODELX", 10),
        ]);
        let matched = agreeing.match_drive("LG", "MODELX").unwrap();
        assert_eq!(matched.offset, 667);
        assert_eq!(matched.submissions, 20);

        // offset 不同且提交数并列 → 无法判定主记录，返回 None（不猜）。
        let tied = table(&[
            (6, "LG ELECTRONICS - MODELX", 10),
            (667, "HL-DT-ST - MODELX", 10),
        ]);
        assert_eq!(tied.match_drive("LG", "MODELX"), None);

        // offset 不同但有唯一最高提交数 → 取该 offset。
        let unique = table(&[
            (6, "LG ELECTRONICS - MODELX", 20),
            (667, "HL-DT-ST - MODELX", 10),
        ]);
        let matched = unique.match_drive("LG", "MODELX").unwrap();
        assert_eq!(matched.offset, 6);
    }

    #[test]
    fn suggestions_apply_tier2_only_when_tier1_is_empty() {
        // Tier 1 无候选（vendor 别名不同且型号不含）→ Tier 2 同厂商命中。
        let alias_table = table(&[(6, "HL-DT-ST - DVDRW GH24", 10)]);
        let suggestions = alias_table.suggestions("LG", "GH24NSD1", 5);
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].name, "HL-DT-ST - DVDRW GH24");

        // Tier 1 有候选时不混入 Tier 2：查询 HL-DT-ST 只返回同厂商记录。
        let mixed = table(&[
            (6, "HL-DT-ST - DVDRW GH24", 10),
            (667, "LG ELECTRONICS - OTHER", 99),
        ]);
        let suggestions = mixed.suggestions("HL-DT-ST", "GH24", 5);
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].name, "HL-DT-ST - DVDRW GH24");
    }

    #[test]
    fn apply_percent_records_uses_tier2_alias_and_slash_fallback() {
        let mut percent_table = table(&[
            (6, "LG ELECTRONICS - GH24NSD1", 10),
            (6, "LITE-ON - DH-16D5S", 10),
            (6, "PIONEER - BD-RW BDR-UD04", 255),
        ]);
        let matched = percent_table.apply_percent_records(&[
            html("HL-DT-ST - GH24NSD1", 6, 100, 88),
            html("LITE-ON - DH/16D5S", 6, 100, 77),
            html("PIONEER - BD-RW BDR-UD04", 6, 255, 95),
        ]);
        assert_eq!(matched, 3);
        let lg = percent_table
            .entries()
            .find(|entry| entry.name.contains("GH24NSD1"))
            .unwrap();
        assert_eq!(lg.percent, Some(88));
        let liteon = percent_table
            .entries()
            .find(|entry| entry.name.contains("DH-16D5S"))
            .unwrap();
        assert_eq!(liteon.percent, Some(77));

        // Tier 1 优先：原始名称精确行 40% 必须胜过别名行的 90%。
        let mut tier1_table = table(&[(6, "HL-DT-ST - MODELX", 10)]);
        assert_eq!(
            tier1_table.apply_percent_records(&[
                html("HL-DT-ST - MODELX", 6, 10, 40),
                html("LG ELECTRONICS - MODELX", 6, 10, 90),
            ]),
            1
        );
        assert_eq!(tier1_table.entries().next().unwrap().percent, Some(40));
    }

    #[test]
    fn decode_html_entities_never_slices_inside_utf8() {
        // 旧实现 `tail[..min(len, 12)].find(';')` 在 12 字节落在多字节字符中间
        // 时会 panic（`&éééééé` 的第 6 个 é 从字节 11 开始，字节 12 是续字节）。
        assert_eq!(decode_html_entities("&éééééé"), "&éééééé");
        assert_eq!(decode_html_entities("&🎵🎵🎵🎵"), "&🎵🎵🎵🎵");
        // 合法实体仍正常解码（前后都是多字节字符）。
        assert_eq!(decode_html_entities("&amp;éééééé"), "&éééééé");
        assert_eq!(decode_html_entities("PIONEER &amp; &#x00AE;"), "PIONEER & ®");
        assert_eq!(decode_html_entities("&nbsp;"), " ");
        // 没有分号/未知实体保持原样。
        assert_eq!(decode_html_entities("a & b"), "a & b");
        assert_eq!(decode_html_entities("&unknown;"), "&unknown;");
    }

    #[test]
    fn min_expected_records_uses_ceiling_formula() {
        assert_eq!(min_expected_records(11), 10);
        assert_eq!(min_expected_records(9), 9);
        assert_eq!(min_expected_records(10), 9);
        assert_eq!(min_expected_records(4), 4);
        assert_eq!(min_expected_records(0), 0);
        assert_eq!(min_expected_records(BUNDLED_SNAPSHOT_RECORDS), 4_425);
    }

    #[test]
    fn restore_backup_is_idempotent_and_preserves_bak_and_cleans_meta() {
        let root = TempDir::new("offsets-restore-waveb");
        let target = root.path().join("DriveOffsets.bin");
        let old_bytes =
            encode_records_to_bin(&[html("PIONEER - BD-RW BDR-UD04", 667, 255, 100)]);
        let new_bytes = encode_records_to_bin(&[
            html("PIONEER - BD-RW BDR-UD04", 6, 255, 100),
            html("ASUS - DRW-24B1ST", 6, 10, 100),
        ]);
        install_bin_atomically(&old_bytes, &target).expect("首次安装");
        install_bin_atomically(&new_bytes, &target).expect("替换安装");
        let backup = table_backup_path(&target);
        assert_eq!(fs::read(&backup).unwrap(), old_bytes, ".bak = 旧表");

        // sidecar 记录的是新表；回滚后必须删除（否则与恢复后的表不符）。
        let meta = OffsetTableMeta {
            origin: OffsetTableOrigin::Imported,
            records: 2,
            sha256: Some(sha256_hex(&new_bytes)),
            ..OffsetTableMeta::default()
        };
        write_table_meta(&target, &meta).expect("写 sidecar");
        assert!(table_meta_path(&target).is_file());

        // 第一次回滚：target = 旧表，.bak 原样保留，meta 删除。
        let restored = restore_backup_atomically(&target).expect("回滚");
        assert_eq!(restored.records, 1);
        assert_eq!(restored.previous_records, Some(2));
        assert_eq!(restored.backup_path.as_deref(), Some(backup.as_path()));
        assert_eq!(fs::read(&target).unwrap(), old_bytes);
        assert_eq!(fs::read(&backup).unwrap(), old_bytes, ".bak 不得被覆盖");
        assert!(!table_meta_path(&target).exists(), "过期 sidecar 必须删除");

        // 第二次回滚（幂等）：结果不变，.bak 仍是旧表。
        let restored = restore_backup_atomically(&target).expect("再次回滚");
        assert_eq!(restored.records, 1);
        assert_eq!(fs::read(&target).unwrap(), old_bytes);
        assert_eq!(fs::read(&backup).unwrap(), old_bytes);
        // 不残留临时文件。
        let leftovers: Vec<String> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "不得残留临时文件：{leftovers:?}");
    }
}
