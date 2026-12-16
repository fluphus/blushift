//! LibreDrive / SDF 诊断（MakeMKV 自带 `sdftool.exe` 的**只读输出解析**）。
//!
//! 安全边界：本任务**绝不执行** `sdftool.exe`（`-l` 也会枚举真实光驱；用户可能正在抓盘）。
//! 这里只做两件事：
//! 1. 探测 `sdftool.exe` 是否存在（探测结果 `libredrive_sdf`）；
//! 2. 提供 `sdftool -l` / `sdftool -d <盘符> --info` 输出的**纯解析函数**，供 M0 光驱窗口/M1 诊断页
//!    在用户显式触发时调用，并用固定 fixture 做单测。
//!
//! 真实输出 fixture（实测 PIONEER BD-RW BDR-211M fw 1.53，托盘空）：
//! ```text
//! Found 1 drives(s)
//! 00: \Device\CdRom0, \Device\CdRom0, F:
//!   PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001
//! ```
//! `--info` 是**分段多行键值**格式（不是单行 `key value`）：段头形如
//! `[Drive Specific SDF] Embedded Info Strings:` / `[Identification SDF] Embedded Info Strings:`，
//! 段内字段为 `80xx:<字段名>` + 下一行 `:值`（如 `8001:Drive platform` 换行 `:RS8801`）或
//! `81xx:<状态值>`（如 `8013:Status` 换行 `8102:Possible, not yet enabled`）：
//! - 只有 `[Identification SDF]` 的 `8013:Status` 才是驱动器**实际** LibreDrive 状态
//!   （本机 `Possible, not yet enabled`）；
//! - `[Drive Specific SDF]` 的 `8013:Status` 是启用后的 SDF 模板状态（本机 `Enabled`），
//!   **不能当作实际状态回退**（截断/格式变化的输出下会误报「已启用」）；
//! - 只有段头含 `Embedded Info Strings` 的才是信息段：`[Drive Specific SDF] Embedded Status Message:`
//!   与 `[Identification SDF] Drive autodetect string:` 是其它段，不能把段内行按信息字段解析；
//! - 输入可能带 UTF-8 BOM（`\u{FEFF}`，`str::trim()` 不会去掉），解析入口统一剥除。

use super::makemkv::{MakeMkvInstall, SDF_TOOL};
use super::{ProbeResult, ProbeState};

/// 探测结果 id。
pub const ID: &str = "libredrive_sdf";

/// `sdftool -l` 里的一个驱动器条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdfDrive {
    /// 条目序号（`00` → 0）。
    pub index: u32,
    /// 设备路径（`\Device\CdRom0`）。
    pub device_path: String,
    /// 盘符（`F:` → `'F'`；无盘符时 `None`）。
    pub drive_letter: Option<char>,
    /// 原始 ID 行（`PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001`）。
    pub raw_id: String,
    /// 从 ID 行解析出的厂商/型号/固件/序列号。
    pub identity: Option<DriveIdentity>,
}

/// 从 sdftool 的 `厂商_型号_固件_序列号` ID 行解析出的驱动信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveIdentity {
    pub vendor: String,
    pub product: String,
    pub firmware: String,
    pub serial: String,
}

impl DriveIdentity {
    /// 规范化型号（如 `BD-RW BDR-211M`）。
    pub fn model(&self) -> String {
        self.product.clone()
    }

    /// 展示文本（与 MakeMKV `DRV` 行一致的观感）。
    pub fn display_name(&self) -> String {
        format!("{} {} {}", self.vendor, self.product, self.firmware)
    }
}

/// LibreDrive / SDF 状态（`sdftool -d X: --info` 的 `Identification SDF status`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibreDriveState {
    /// 硬件可能支持，但尚未启用（本机实测 `"Possible, not yet enabled"`）。
    PossibleNotEnabled,
    /// 已启用/已加载 SDF。
    Enabled,
    /// 明确不支持。
    Unsupported,
    /// 无法识别的状态文本。
    Unknown(String),
}

impl LibreDriveState {
    pub fn label(&self) -> &str {
        match self {
            Self::PossibleNotEnabled => "可能支持但尚未启用",
            Self::Enabled => "已启用",
            Self::Unsupported => "不支持",
            Self::Unknown(_) => "未知",
        }
    }
}

/// `sdftool -d <drive> --info` 的关键字段（全为可选：输出格式随版本变化）。
///
/// 真实格式为分段多行键值（见模块注释）：**实际状态只取 `[Identification SDF]`**，
/// 平台/固件字段优先取 `[Drive Specific SDF]` 的本机模板信息。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibreDriveInfo {
    /// `SDF.bin` 版本（如 `0x00A6`）。
    pub sdf_version: Option<String>,
    /// `8001:Drive platform`（如 `RS8801`）。
    pub platform: Option<String>,
    /// 固件类型 + 版本（`8002:Firmware type` + `8003:Firmware version`，
    /// 如 `Original (unpatched) 1.53/ID60`）。
    pub firmware: Option<String>,
    /// `8015:Firmware name`（如 `PIONEER  BDR-211`；是名称不是版本，单独保存避免与固件版本混淆）。
    pub firmware_name: Option<String>,
    /// 驱动器**实际** LibreDrive 状态原文（只来自 `[Identification SDF]` 的 `8013:Status`；
    /// 该段缺失/被截断时保持 `None`，**绝不回退**模板状态）。
    pub sdf_status_raw: Option<String>,
    /// 实际状态解析结果（由 [`sdf_status_raw`](Self::sdf_status_raw) 分类）。
    pub state: Option<LibreDriveState>,
    /// `[Drive Specific SDF]` 的 `8013:Status` 模板状态原文（如 `Enabled`）。
    ///
    /// 这是「启用 SDF 后模板会给出的状态」，不是本机实际状态；单独保存仅供诊断展示，
    /// 不参与 [`state`](Self::state) 计算（审查 Major：缺 Identification 状态时不得回退模板）。
    pub template_status_raw: Option<String>,
}

/// 解析 `sdftool -l` 输出（纯函数）。
///
/// 只认「非缩进序号行 + 紧随其后的缩进 ID 行」结构；无法识别的行忽略（输出格式可能演进）。
pub fn parse_sdftool_list(output: &str) -> Vec<SdfDrive> {
    // UTF-16LE 解码后的 `String` 可能以 BOM 字符 `\u{FEFF}` 开头（`trim()` 不去除），
    // 会让首行 `Found ...` 判断失效；入口统一剥除。
    let output = output.trim_start_matches('\u{FEFF}');
    let mut drives: Vec<SdfDrive> = Vec::new();
    for line in output.lines() {
        let trimmed_end = line.trim_end();
        let trimmed = trimmed_end.trim_start();
        if trimmed.is_empty() || trimmed.starts_with("Found") {
            continue;
        }

        // ID 行：`  PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001`
        // 必须**先判缩进**：否则 `RDDL...` 之类含冒号的 ID 行会被误当成序号行。
        if trimmed_end.len() != trimmed.len() {
            if let Some(drive) = drives.last_mut() {
                if drive.raw_id.is_empty() {
                    drive.raw_id = trimmed.to_string();
                    drive.identity = parse_drive_id(trimmed);
                }
            }
            continue;
        }

        // 序号行：`00: \Device\CdRom0, \Device\CdRom0, F:`
        let Some((index_text, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let Ok(index) = index_text.trim().parse::<u32>() else {
            continue;
        };
        let columns: Vec<&str> = rest.split(',').map(str::trim).collect();
        let device_path = columns.first().copied().unwrap_or_default().to_string();
        let drive_letter = columns
            .iter()
            .rev()
            .find_map(|column| drive_letter_of(column));
        drives.push(SdfDrive {
            index,
            device_path,
            drive_letter,
            raw_id: String::new(),
            identity: None,
        });
    }
    drives
}

/// 从一列里取盘符：必须是「单个字母 + `:`」，其后为空或**恰好一个**反斜杠且已到末尾。
///
/// 这样 `C:foo`（相对路径形式）与 `C:\Windows\foo`（完整路径）都不会被误判成盘符列；
/// `F:` / `F:\` 正常识别（审查 Minor）。
fn drive_letter_of(column: &str) -> Option<char> {
    let mut chars = column.chars();
    let letter = chars.next()?;
    if !letter.is_ascii_alphabetic() || chars.next()? != ':' {
        return None;
    }
    match (chars.next(), chars.next()) {
        (None, _) | (Some('\\'), None) => Some(letter.to_ascii_uppercase()),
        _ => None,
    }
}

/// 解析 sdftool ID 行：`PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001`
///
/// 规则：以下划线分隔（连续下划线视为字段分隔/空格），第一个字段是厂商、最后两个字段是
/// 固件和序列号（固件形如 `1.53`），中间字段用空格拼成型号。
pub fn parse_drive_id(raw: &str) -> Option<DriveIdentity> {
    let fields: Vec<&str> = raw.split('_').filter(|field| !field.is_empty()).collect();
    if fields.len() < 3 {
        return None;
    }
    let vendor = fields[0].to_string();
    // 从尾部往前找「像版本号的字段」作为固件；找不到就取倒数第二个。
    let firmware_index = fields
        .iter()
        .enumerate()
        .rev()
        .find(|(index, field)| *index >= 2 && is_firmware_token(field))
        .map(|(index, _)| index)
        .unwrap_or(fields.len() - 2);
    // 序列号只取固件之后的字段：固件在末段（3/4 段无序列号）时不能把固件号重复填进 serial。
    let serial = fields.get(firmware_index + 1..)?.join("_");
    let product = fields[1..firmware_index].join(" ");
    if vendor.is_empty() || product.is_empty() || serial.is_empty() {
        return None;
    }
    Some(DriveIdentity {
        vendor,
        product,
        firmware: fields[firmware_index].to_string(),
        serial,
    })
}

fn is_firmware_token(field: &str) -> bool {
    let mut parts = field.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(major), Some(minor), None)
            if !major.is_empty()
                && !minor.is_empty()
                && major.chars().all(|ch| ch.is_ascii_digit())
                && minor.chars().all(|ch| ch.is_ascii_digit())
    )
}

/// `--info` 输出里的 SDF 段（真实输出按段头区分用途）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SdfSection {
    /// 段头之前或无法识别的段。
    Other,
    /// `[Drive Specific SDF]`：本驱动器实际加载的 SDF 模板（其状态是「启用后模板」状态）。
    DriveSpecific,
    /// `[Identification SDF]`：用于识别驱动器的 SDF（其 `8013:Status` 是实际状态）。
    Identification,
}

impl SdfSection {
    /// 识别「信息字符串段」头。
    ///
    /// 同一个 SDF 还有其它段头（`[Drive Specific SDF] Embedded Status Message:`、
    /// `[Identification SDF] Drive autodetect string:`），它们**不是** `80xx:` 信息字段段，
    /// 必须归入 [`SdfSection::Other`]，否则段内行会被误解析（审查 Minor）。
    fn from_header(line: &str) -> Self {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("embedded info strings") {
            return Self::Other;
        }
        if lower.contains("drive specific sdf") {
            Self::DriveSpecific
        } else if lower.contains("identification sdf") {
            Self::Identification
        } else {
            Self::Other
        }
    }
}

/// 段内可识别的字段（`80xx:<字段名>` 行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InfoField {
    Status,
    DrivePlatform,
    FirmwareType,
    FirmwareVersion,
    FirmwareName,
}

impl InfoField {
    fn from_code(code: u32) -> Option<Self> {
        match code {
            8013 => Some(Self::Status),
            8001 => Some(Self::DrivePlatform),
            8002 => Some(Self::FirmwareType),
            8003 => Some(Self::FirmwareVersion),
            8015 => Some(Self::FirmwareName),
            _ => None,
        }
    }
}

/// 单个 SDF 段内解析出的字段（同段内先出现的值优先）。
#[derive(Debug, Clone, Default)]
struct SectionFields {
    status: Option<String>,
    platform: Option<String>,
    firmware_type: Option<String>,
    firmware_version: Option<String>,
    firmware_name: Option<String>,
}

impl SectionFields {
    fn assign(&mut self, field: InfoField, value: &str) {
        let value = value.trim().trim_matches('"').trim();
        if value.is_empty() {
            return;
        }
        let target = match field {
            InfoField::Status => &mut self.status,
            InfoField::DrivePlatform => &mut self.platform,
            InfoField::FirmwareType => &mut self.firmware_type,
            InfoField::FirmwareVersion => &mut self.firmware_version,
            InfoField::FirmwareName => &mut self.firmware_name,
        };
        if target.is_none() {
            *target = Some(value.to_string());
        }
    }
}

/// 解析 `sdftool -d <drive> --info` 输出（纯函数）。
///
/// 两条分支：
/// 1. **真实分段格式**（优先）：段状态机 + `80xx:<字段名>` / 下一行 `:值` 或 `81xx:值`；
/// 2. **兼容旧的单行摘要格式**（如 `platform RS8801`、`Firmware ...`、
///    `Identification SDF status = "..."`）：只对分段格式没解析到的字段做关键字兜底。
pub fn parse_sdftool_info(output: &str) -> LibreDriveInfo {
    // 入口先剥 UTF-8 BOM：`\u{FEFF}` 不是空白字符，`str::trim()` 不会去掉，
    // 否则首行 `SDF.bin version:` 会被当成普通行、`sdf_version` 恒为 `None`（审查 Minor）。
    let output = output.trim_start_matches('\u{FEFF}');
    let mut info = LibreDriveInfo::default();
    let mut section = SdfSection::Other;
    let (mut drive_specific, mut identification) =
        (SectionFields::default(), SectionFields::default());
    let mut pending: Option<InfoField> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            // 字段与值之间不会有空行，但段与段之间会；保留 pending 以容忍多余空行。
            continue;
        }
        if trimmed.starts_with('[') {
            section = SdfSection::from_header(trimmed);
            pending = None;
            continue;
        }
        let fields = match section {
            SdfSection::DriveSpecific => &mut drive_specific,
            SdfSection::Identification => &mut identification,
            SdfSection::Other => {
                // 段外行（`SDF.bin version:` / `Drive Specific SDF present`）交给下面的兼容分支。
                pending = None;
                continue;
            }
        };

        // 值行 1：`:<value>` 续行（如 `:RS8801`）。
        if let Some(rest) = trimmed.strip_prefix(':') {
            if let Some(field) = pending.take() {
                fields.assign(field, rest);
            }
            continue;
        }

        let Some((code, rest)) = split_info_code(trimmed) else {
            pending = None;
            continue;
        };
        if let Some(field) = InfoField::from_code(code) {
            // 字段行（如 `8013:Status`）：值在下一行；同行尾巴是字段名，不是值。
            pending = Some(field);
        } else if (8100..=8199).contains(&code) {
            // 状态值行（如 `8105:Enabled` / `8102:Possible, not yet enabled`）。
            if let Some(field) = pending.take() {
                fields.assign(field, rest);
            }
        } else {
            pending = None;
        }
    }

    // 合并：**实际状态只取 `[Identification SDF]`**（审查 Major）。
    // `[Drive Specific SDF]` 的 8013 是「启用 SDF 后的模板状态」，绝不能回退成实际状态：
    // 输出被截断/格式变化时缺 Identification 状态，宁可 `state = None`，也不能把模板
    // `Enabled` 谎报成光驱实际已启用（会误导 UHD 解密诊断）。模板状态单独保留供诊断。
    // 其余字段优先 `[Drive Specific SDF]`（本机模板的固件信息更完整；identification 段的
    // `:ID60` 只是识别模板）。
    info.sdf_status_raw = identification.status.clone();
    info.state = info
        .sdf_status_raw
        .as_deref()
        .map(classify_libredrive_state);
    info.template_status_raw = drive_specific.status.clone();
    info.platform = drive_specific
        .platform
        .clone()
        .or_else(|| identification.platform.clone());
    let firmware_type = drive_specific
        .firmware_type
        .clone()
        .or_else(|| identification.firmware_type.clone());
    let firmware_version = drive_specific
        .firmware_version
        .clone()
        .or_else(|| identification.firmware_version.clone());
    info.firmware = match (firmware_type, firmware_version) {
        (Some(kind), Some(version)) => Some(format!("{kind} {version}")),
        (Some(kind), None) => Some(kind),
        (None, Some(version)) => Some(version),
        (None, None) => None,
    };
    info.firmware_name = drive_specific
        .firmware_name
        .clone()
        .or_else(|| identification.firmware_name.clone());

    // 兼容分支：只认「非结构化」的摘要行，避免把 `8015:Firmware name` 之类代码行按字面关键字误读。
    // 跳过 `:` 续行与 `[...]` 段头：它们属于分段格式，按字面关键字兜底会被误读（审查 Minor）。
    //
    // 范围限定（审查 Minor）：一旦出现 `[...]` 结构化段头，只对「首个段头之前」的头部行做兜底。
    // 段内普通行（`[Drive Specific SDF] Embedded Status Message:` 的消息正文、
    // `[Identification SDF] Drive autodetect string:` 的自动识别串）不属于信息字段段，
    // 其中出现的 `firmware`/`platform` 等词不得被误抽成字段。
    let fallback_end = output
        .lines()
        .position(|line| line.trim_start().starts_with('['));
    for (index, line) in output.lines().enumerate() {
        if fallback_end.is_some_and(|end| index >= end) {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with(':')
            || trimmed.starts_with('[')
            || split_info_code(trimmed).is_some()
        {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if info.sdf_version.is_none() && lower.starts_with("sdf") {
            info.sdf_version = extract_hex_token(trimmed);
        }
        if info.platform.is_none() {
            info.platform = keyword_value(trimmed, "platform");
        }
        if info.firmware.is_none() && !lower.contains("firmware name") {
            // 排除 `Firmware name` 行：它属于 firmware_name（否则 `"firmware"` 关键字会读成 `name: ...`）。
            info.firmware = keyword_value(trimmed, "firmware version")
                .or_else(|| keyword_value(trimmed, "firmware"));
        }
        if info.firmware_name.is_none() {
            info.firmware_name = keyword_value(trimmed, "firmware name");
        }
        if info.sdf_status_raw.is_none() && !lower.contains("drive specific") {
            // 排除 `Drive Specific SDF status = ...`：那是启用后 SDF 模板状态，
            // 当作实际状态会绕过「模板状态不得当实际状态」约束（审查 Minor）。
            if let Some(value) = keyword_value(trimmed, "sdf status") {
                info.state = Some(classify_libredrive_state(&value));
                info.sdf_status_raw = Some(value);
            }
        }
    }
    info
}

/// 解析 `80xx:` / `81xx:` 结构化行 → `(code, 冒号后的原文)`。
///
/// 只认 4 位数字且落在 8000..=8199 的代码段，避免把 `Drive: foo` 之类的普通行当成字段。
fn split_info_code(line: &str) -> Option<(u32, &str)> {
    let (code, rest) = line.split_once(':')?;
    if code.len() != 4 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let code = code.parse::<u32>().ok()?;
    if (8000..=8199).contains(&code) {
        Some((code, rest))
    } else {
        None
    }
}

/// 把 LibreDrive 状态原文归类。
///
/// **先匹配否定短语**：`"Not possible"` 含 `possible`、`"Not enabled"` 含 `enabled`，
/// 若先做正向子串匹配会分别误判成 `PossibleNotEnabled` / `Enabled`。
pub fn classify_libredrive_state(raw: &str) -> LibreDriveState {
    let lower = raw.trim().trim_matches('"').trim().to_ascii_lowercase();
    if lower.is_empty() {
        return LibreDriveState::Unknown(raw.trim().to_string());
    }
    // 1) 已知的「可能但未启用」原文（真实 fixture：`Possible, not yet enabled`）。
    if lower.contains("not yet enabled") {
        return LibreDriveState::PossibleNotEnabled;
    }
    // 2) 否定短语（含 `not possible` / `not enabled` / `disabled` / `unsupported`）。
    if lower.contains("not possible")
        || lower.contains("not enabled")
        || lower.contains("disabled")
        || lower.contains("unsupported")
        || lower.contains("not supported")
        || lower == "no"
    {
        return LibreDriveState::Unsupported;
    }
    // 3) 正向短语。
    if lower.contains("possible") {
        LibreDriveState::PossibleNotEnabled
    } else if lower.contains("enabled") || lower == "yes" || lower.contains("loaded") {
        LibreDriveState::Enabled
    } else {
        LibreDriveState::Unknown(raw.trim().to_string())
    }
}

/// 探测 `sdftool.exe` 是否存在（**只检查存在，不执行**）。
pub fn probe(install: Option<&MakeMkvInstall>) -> ProbeResult {
    let Some(install) = install else {
        return ProbeResult::new(
            ID,
            ProbeState::Missing,
            "未找到 MakeMKV 安装目录，无法检查 sdftool.exe（LibreDrive/SDF 诊断工具）",
        );
    };
    match &install.sdftool {
        Some(tool) => ProbeResult::new(
            ID,
            ProbeState::Ok,
            "sdftool.exe 可用（只检查存在：-l / --info 属真实设备只读查询，需 M0 光驱窗口/\
             用户显式触发，本模块不执行）",
        )
        .with_path(tool.clone()),
        None => ProbeResult::new(
            ID,
            ProbeState::Warn,
            format!("MakeMKV 目录缺 {SDF_TOOL}（LibreDrive/SDF 诊断不可用；不影响基础播放/抓取）"),
        )
        .with_path(install.dir.clone()),
    }
}

/// 取关键字之后的字段值，容忍 `key value` / `key = value` / `key: value` 三种写法。
fn keyword_value(line: &str, keyword: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let start = lower.find(keyword)? + keyword.len();
    let value = line.get(start..)?.trim_start();
    let value = value
        .strip_prefix('=')
        .or_else(|| value.strip_prefix(':'))
        .unwrap_or(value)
        .trim()
        .trim_matches('"')
        .trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// 提取行内第一个 `0x...` 十六进制 token（小写/大写前缀都认，取**位置更靠前**的那个）。
///
/// 跳过 `0x` 前缀后只接受 `is_ascii_hexdigit()`；不允许 token 中间再出现 `x`/`X`
/// （旧实现会把 `0x0x12` 之类整体当成十六进制）。
fn extract_hex_token(line: &str) -> Option<String> {
    // 同行先出现 `0X1F` 后出现 `0x00A6` 时，必须取更靠前的 `0X1F`（审查 Minor）。
    let start = match (line.find("0x"), line.find("0X")) {
        (Some(lower), Some(upper)) => lower.min(upper),
        (Some(index), None) | (None, Some(index)) => index,
        (None, None) => return None,
    };
    let digits: String = line[start + 2..]
        .chars()
        .take_while(|ch| ch.is_ascii_hexdigit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        Some(format!("0x{digits}"))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// 实测 fixture（真实光驱，本测试不访问设备）。
    // 注意：用 concat! 而不是行尾 `\` 续行——`\` 会吃掉下一行的前导空格，
    // 而 ID 行的缩进正是「属于上一个驱动器条目」的判定依据。
    const SDFTOOL_LIST_FIXTURE: &str = concat!(
        "Found 1 drives(s)\n",
        "00: \\Device\\CdRom0, \\Device\\CdRom0, F:\n",
        "  PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001\n",
    );

    /// `sdftool -d F: --info` 真实输出（已脱敏，
    /// 该文件是 UTF-16LE；这里按 `str` 嵌入，行尾统一为 `\n`）。
    ///
    /// 关键结构：`[Drive Specific SDF]` 段是启用后模板（`8013:Status` = `Enabled`），
    /// `[Identification SDF]` 段才是实际状态（`8013:Status` = `Possible, not yet enabled`）。
    const SDFTOOL_INFO_FIXTURE: &str = concat!(
        "SDF.bin version: 0x00A6\n",
        "\n",
        "Drive Tool SDF present\n",
        "\n",
        "Drive Specific SDF present\n",
        "\n",
        "[Drive Specific SDF] Embedded Info Strings:\n",
        "8000:LibreDrive Information\n",
        "\n",
        "8013:Status\n",
        "8105:Enabled\n",
        "\n",
        "8001:Drive platform\n",
        ":RS8801\n",
        "\n",
        "8015:Firmware name\n",
        ":PIONEER  BDR-211\n",
        "\n",
        "8002:Firmware type\n",
        "8106:Original (unpatched)\n",
        "\n",
        "8003:Firmware version\n",
        ":1.53/ID60\n",
        "\n",
        "8005:DVD all regions\n",
        "8100:Yes\n",
        "\n",
        "8006:BD raw data read\n",
        "8100:Yes\n",
        "\n",
        "8007:BD raw metadata read\n",
        "8100:Yes\n",
        "\n",
        "8009:Unrestricted read speed\n",
        "8100:Yes\n",
        "\n",
        "\n",
        "[Drive Specific SDF] Embedded Status Message:\n",
        "8099:Using LibreDrive mode (v%1 id=%2)\n",
        ":02.1\n",
        ":326AC8980CA3\n",
        "\n",
        "\n",
        "Identification SDF present\n",
        "\n",
        "[Identification SDF] Embedded Info Strings:\n",
        "8000:LibreDrive Information\n",
        "\n",
        "8013:Status\n",
        "8102:Possible, not yet enabled\n",
        "\n",
        "8001:Drive platform\n",
        ":Pioneer RS8801\n",
        "\n",
        "8003:Firmware version\n",
        ":ID60\n",
        "\n",
        "\n",
        "[Identification SDF] Drive autodetect string:\n",
        "pioneer:SAT :8801:ID60:    :PIONEER :BD-RW   BDR-211M1.53: 20/08/03  :-\n",
    );

    /// 真实 `--info` fixture 的字段断言（嵌入副本与仓库原始 UTF-16 文件共用）。
    fn assert_real_info_fields(info: &LibreDriveInfo) {
        assert_eq!(info.sdf_version.as_deref(), Some("0x00A6"));
        // 8001:Drive platform → 下一行 `:RS8801`（旧解析器这里恒 None）。
        assert_eq!(info.platform.as_deref(), Some("RS8801"));
        // 8002 + 8003 组合；不能命中 `8015:Firmware name` 的字面量 "name"。
        assert_eq!(
            info.firmware.as_deref(),
            Some("Original (unpatched) 1.53/ID60")
        );
        assert_eq!(info.firmware_name.as_deref(), Some("PIONEER  BDR-211"));
        // 实际状态取 [Identification SDF] 的 8102，而不是 [Drive Specific SDF] 的 8105:Enabled。
        assert_eq!(
            info.sdf_status_raw.as_deref(),
            Some("Possible, not yet enabled")
        );
        assert_eq!(info.state, Some(LibreDriveState::PossibleNotEnabled));
        // 模板状态单独保存（供诊断），绝不能覆盖实际状态。
        assert_eq!(info.template_status_raw.as_deref(), Some("Enabled"));
    }

    #[test]
    fn parses_real_sdftool_info_fixture() {
        assert_real_info_fields(&parse_sdftool_info(SDFTOOL_INFO_FIXTURE));
    }

    /// 仓库里的原始 fixture 是 UTF-16LE（Windows 工具输出）：直接解码后做同一组断言。
    ///
    /// 研究夹具不存在时跳过（不联网、不访问光驱）；存在时必须与嵌入副本解析结果一致。
    #[test]
    fn parses_real_research_sdftool_info_file() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("research")
            .join("tmp")
            .join("m0-drive")
            .join("sdftool-drive-info.txt");
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        // UTF-16LE：不剥 BOM，交给解析入口验证 BOM 容错（decoded 首字符是 `\u{FEFF}`）。
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let text = String::from_utf16(&units).expect("fixture 应是合法 UTF-16LE");
        assert!(text.starts_with('\u{FEFF}'), "真实 fixture 应带 BOM");
        assert_real_info_fields(&parse_sdftool_info(&text));
    }

    /// 回归（Minor）：UTF-8/UTF-16 解码后残留的 BOM 字符必须被剥掉，否则 `sdf_version` 恒 None。
    #[test]
    fn utf8_bom_is_stripped_before_parsing() {
        let with_bom = format!("\u{FEFF}{SDFTOOL_INFO_FIXTURE}");
        assert_real_info_fields(&parse_sdftool_info(&with_bom));

        let list_with_bom = format!("\u{FEFF}{SDFTOOL_LIST_FIXTURE}");
        assert_eq!(parse_sdftool_list(&list_with_bom).len(), 1);
    }

    /// 回归（Major）：缺少 `[Identification SDF]` 状态时**不得**回退模板状态 `Enabled`。
    #[test]
    fn missing_identification_status_does_not_fall_back_to_template_state() {
        // 截断输出：只有 Drive Specific 段（含模板 8105:Enabled），Identification 段缺失。
        let fixture = concat!(
            "SDF.bin version: 0x00A6\n",
            "\n",
            "[Drive Specific SDF] Embedded Info Strings:\n",
            "8013:Status\n",
            "8105:Enabled\n",
        );
        let info = parse_sdftool_info(fixture);
        assert_eq!(info.template_status_raw.as_deref(), Some("Enabled"));
        assert_eq!(info.sdf_status_raw, None, "不得把模板状态当实际状态");
        assert_eq!(info.state, None, "缺少实际状态时必须保持未知而不是 Enabled");
        assert_ne!(info.state, Some(LibreDriveState::Enabled));
    }

    /// 回归（Minor）：非信息段头（`Embedded Status Message` / `Drive autodetect string`）里的
    /// `80xx` 行不得被当成模板/实际字段解析。
    #[test]
    fn non_info_section_headers_are_not_parsed_as_field_sections() {
        assert_eq!(
            SdfSection::from_header("[Drive Specific SDF] Embedded Status Message:"),
            SdfSection::Other
        );
        assert_eq!(
            SdfSection::from_header("[Identification SDF] Drive autodetect string:"),
            SdfSection::Other
        );
        assert_eq!(
            SdfSection::from_header("[Drive Specific SDF] Embedded Info Strings:"),
            SdfSection::DriveSpecific
        );
        assert_eq!(
            SdfSection::from_header("[Identification SDF] Embedded Info Strings:"),
            SdfSection::Identification
        );

        // 段内即使出现 8013/8105 也不能影响模板状态。
        let fixture = concat!(
            "[Drive Specific SDF] Embedded Status Message:\n",
            "8013:Status\n",
            "8105:Enabled\n",
        );
        let info = parse_sdftool_info(fixture);
        assert_eq!(info.template_status_raw, None);
        assert_eq!(info.state, None);
    }

    /// 回归（Minor）：兼容兜底分支必须跳过 `:` 续行与 `[...]` 段头，避免关键字误读。
    #[test]
    fn compatibility_fallback_skips_continuation_lines_and_headers() {
        let fixture = concat!(
            "SDF.bin version: 0x00A6\n",
            "[Weird Header] platform = WRONG\n",
            ":firmware version = WRONG\n",
            "Drive Specific SDF present\n",
        );
        let info = parse_sdftool_info(fixture);
        assert_eq!(info.sdf_version.as_deref(), Some("0x00A6"));
        assert_eq!(info.platform, None, "段头行不得被关键字兜底误读");
        assert_eq!(info.firmware, None, "`:续行` 不得被关键字兜底误读");
    }

    /// 回归（Minor）：兼容兜底只在首个结构化段头之前生效，段内正文关键字不得被误抽。
    #[test]
    fn compatibility_fallback_only_scans_before_first_section_header() {
        let fixture = concat!(
            "SDF.bin version: 0x00A6\n",
            "[Drive Specific SDF] Embedded Status Message:\n",
            "firmware version = WRONG-1.0\n",
            "platform = WRONG-RS9999\n",
            "[Identification SDF] Drive autodetect string:\n",
            "pioneer firmware 9.99 platform FAKE\n",
        );
        let info = parse_sdftool_info(fixture);
        // 段头之前的头部行仍可兜底（真实 fixture 的 `SDF.bin version:` 就在首个段头之前）。
        assert_eq!(info.sdf_version.as_deref(), Some("0x00A6"));
        assert_eq!(info.platform, None, "非信息段内正文不得被关键字兜底误抽");
        assert_eq!(info.firmware, None, "非信息段内正文不得被关键字兜底误抽");
        assert_eq!(info.firmware_name, None);
        assert_eq!(info.state, None);
    }

    /// 回归（Minor）：单行/混合输出里的 `Drive Specific SDF status` 是模板状态，不得当实际状态。
    #[test]
    fn compatibility_fallback_does_not_treat_drive_specific_status_as_actual_state() {
        let fixture = "Drive Specific SDF status = Enabled\n";
        let info = parse_sdftool_info(fixture);
        assert_eq!(info.sdf_status_raw, None);
        assert_eq!(info.state, None, "模板状态不得当实际状态");
        assert_ne!(info.state, Some(LibreDriveState::Enabled));

        // 同一兜底里 Identification 的实际状态仍能识别（不能因噎废食把实际状态也丢掉）。
        let fixture = concat!(
            "Drive Specific SDF status = Enabled\n",
            "Identification SDF status = \"Possible, not yet enabled\"\n",
        );
        let info = parse_sdftool_info(fixture);
        assert_eq!(
            info.sdf_status_raw.as_deref(),
            Some("Possible, not yet enabled")
        );
        assert_eq!(info.state, Some(LibreDriveState::PossibleNotEnabled));
    }

    #[test]
    fn parses_single_line_summary_format_as_compatibility_fallback() {
        // 旧/变体的单行摘要格式（保留兼容）：关键字 + 值同行。
        let fixture = "SDF.bin 0x00A6\n\
platform RS8801\n\
Firmware Original (unpatched) 1.53/ID60\n\
Identification SDF status = \"Possible, not yet enabled\"\n";
        let info = parse_sdftool_info(fixture);
        assert_eq!(info.sdf_version.as_deref(), Some("0x00A6"));
        assert_eq!(info.platform.as_deref(), Some("RS8801"));
        assert_eq!(
            info.firmware.as_deref(),
            Some("Original (unpatched) 1.53/ID60")
        );
        assert_eq!(
            info.state,
            Some(LibreDriveState::PossibleNotEnabled),
            "raw={:?}",
            info.sdf_status_raw
        );
    }

    #[test]
    fn parses_real_sdftool_list_fixture() {
        let drives = parse_sdftool_list(SDFTOOL_LIST_FIXTURE);
        assert_eq!(drives.len(), 1);
        let drive = &drives[0];
        assert_eq!(drive.index, 0);
        assert_eq!(drive.device_path, r"\Device\CdRom0");
        assert_eq!(drive.drive_letter, Some('F'));
        assert_eq!(drive.raw_id, "PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001");
        let identity = drive.identity.as_ref().unwrap();
        assert_eq!(identity.vendor, "PIONEER");
        assert_eq!(identity.product, "BD-RW BDR-211M");
        assert_eq!(identity.firmware, "1.53");
        assert_eq!(identity.serial, "FAKE00000001");
        assert_eq!(identity.display_name(), "PIONEER BD-RW BDR-211M 1.53");
    }

    #[test]
    fn empty_or_unrelated_output_yields_no_drives() {
        assert!(parse_sdftool_list("").is_empty());
        assert!(parse_sdftool_list("Found 0 drives(s)").is_empty());
        assert!(parse_sdftool_list("garbage line without index").is_empty());
    }

    #[test]
    fn parse_drive_id_handles_vendor_variants_and_rejects_short() {
        let identity = parse_drive_id("HL-DT-ST_BD-RE___WH16NS60_1.02_ABCDEF").unwrap();
        assert_eq!(identity.vendor, "HL-DT-ST");
        assert_eq!(identity.product, "BD-RE WH16NS60");
        assert_eq!(identity.firmware, "1.02");
        assert_eq!(identity.serial, "ABCDEF");

        assert!(parse_drive_id("NO_PARTS").is_none());
        assert!(parse_drive_id("").is_none());
    }

    #[test]
    fn classifies_libredrive_states() {
        assert_eq!(
            classify_libredrive_state("\"Possible, not yet enabled\""),
            LibreDriveState::PossibleNotEnabled
        );
        assert_eq!(
            classify_libredrive_state("Enabled (SDF v7)"),
            LibreDriveState::Enabled
        );
        assert_eq!(
            classify_libredrive_state("Unsupported drive"),
            LibreDriveState::Unsupported
        );
        assert_eq!(
            classify_libredrive_state("something new"),
            LibreDriveState::Unknown("something new".to_string())
        );
        // 否定短语不能被正向子串误判（回归）。
        assert_eq!(
            classify_libredrive_state("Not possible"),
            LibreDriveState::Unsupported
        );
        assert_eq!(
            classify_libredrive_state("Not enabled"),
            LibreDriveState::Unsupported
        );
        assert_eq!(
            classify_libredrive_state("LibreDrive disabled"),
            LibreDriveState::Unsupported
        );
        assert_eq!(
            classify_libredrive_state("No"),
            LibreDriveState::Unsupported
        );
        assert_eq!(classify_libredrive_state("Yes"), LibreDriveState::Enabled);
    }

    #[test]
    fn parse_sdftool_list_rejects_bad_drive_letter_columns() {
        // `C:foo` 是相对路径形式，不是盘符列；应回退到更靠前的合法列。
        let output = concat!(
            "Found 1 drives(s)\n",
            "00: \\Device\\CdRom0, C:foo\n",
            "  PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001\n",
        );
        let drives = parse_sdftool_list(output);
        assert_eq!(drives.len(), 1);
        assert_eq!(drives[0].drive_letter, None);

        // 回归（Minor）：`C:\Windows\foo` 是完整路径，不能只凭 `C:\` 前缀当盘符列。
        let output = concat!(
            "Found 1 drives(s)\n",
            "00: \\Device\\CdRom0, C:\\Windows\\foo\n",
            "  PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001\n",
        );
        let drives = parse_sdftool_list(output);
        assert_eq!(drives[0].drive_letter, None, "完整路径不得当盘符列");

        // 合法盘符列在前、非法完整路径列在末尾时，仍应取到合法盘符。
        let output = concat!(
            "Found 1 drives(s)\n",
            "00: \\Device\\CdRom0, F:, C:\\Windows\\foo\n",
            "  PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001\n",
        );
        assert_eq!(parse_sdftool_list(output)[0].drive_letter, Some('F'));

        // `F:\\` 形式仍是合法盘符。
        let output = concat!(
            "Found 1 drives(s)\n",
            "00: \\Device\\CdRom0, F:\\\n",
            "  PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001\n",
        );
        assert_eq!(parse_sdftool_list(output)[0].drive_letter, Some('F'));
    }

    #[test]
    fn parse_sdftool_list_does_not_treat_colon_id_line_as_index() {
        // ID 行可能含冒号（如 autodetect 风格）；必须先判缩进，不能当序号行。
        let output = concat!(
            "Found 1 drives(s)\n",
            "00: \\Device\\CdRom0, \\Device\\CdRom0, F:\n",
            "  PIONEER:BD-RW:_BDR-211M_1.53_FAKE00000001\n",
            "01: \\Device\\CdRom1, \\Device\\CdRom1, G:\n",
            "  HL-DT-ST_BD-RE___WH16NS60_1.02_ABCDEF\n",
        );
        let drives = parse_sdftool_list(output);
        assert_eq!(drives.len(), 2);
        assert_eq!(drives[0].index, 0);
        assert!(drives[0].raw_id.starts_with("PIONEER:BD-RW"));
        assert_eq!(drives[1].index, 1);
        assert_eq!(drives[1].drive_letter, Some('G'));
        assert_eq!(drives[1].identity.as_ref().unwrap().vendor, "HL-DT-ST");
    }

    #[test]
    fn parse_drive_id_does_not_duplicate_firmware_into_serial() {
        // 无序列号的 3 段形式：固件在末段时不能把固件号再填进 serial。
        assert!(parse_drive_id("PIONEER_BD-RW_1.53").is_none());
        // 3 段且无点分版本号：product 会为空 → 解析失败（不能产出空型号身份）。
        assert!(parse_drive_id("VENDOR_PRODUCT_EXTRA").is_none());
        // 正常 5 段仍是厂商/型号/固件/序列号。
        let identity = parse_drive_id("PIONEER_BD-RW___BDR-211M_1.53_FAKE00000001").unwrap();
        assert_eq!(identity.product, "BD-RW BDR-211M");
        assert_eq!(identity.serial, "FAKE00000001");
    }

    #[test]
    fn extract_hex_token_stops_at_non_hex_digit() {
        assert_eq!(
            extract_hex_token("SDF.bin version: 0x00A6").as_deref(),
            Some("0x00A6")
        );
        assert_eq!(extract_hex_token("version 0x0x12").as_deref(), Some("0x0"));
        assert_eq!(extract_hex_token("0xZZ"), None);
        assert_eq!(extract_hex_token("no hex here"), None);
        // 回归（Minor）：大写 `0X` 在前、小写 `0x` 在后时取更靠前的那个。
        assert_eq!(
            extract_hex_token("first 0X1F then 0x00A6").as_deref(),
            Some("0x1F")
        );
        // 仅大写前缀也识别。
        assert_eq!(
            extract_hex_token("SDF.bin 0X00B1").as_deref(),
            Some("0x00B1")
        );
    }

    #[test]
    fn probe_without_makemkv_is_missing() {
        let result = probe(None);
        assert_eq!(result.id, ID);
        assert_eq!(result.state, ProbeState::Missing);
    }

    #[test]
    fn probe_requires_sdftool_file() {
        use crate::deps::makemkv::{InstallSource, inspect_dir};
        use crate::deps::test_support::TempDir;

        let root = TempDir::new("sdf-probe");
        let dir = root.mkdir("makemkv");
        root.write("makemkv/makemkvcon64.exe", b"stub");
        let without = inspect_dir(
            dir.clone(),
            Some("2.0.0".to_string()),
            InstallSource::DefaultDir,
        )
        .unwrap();
        assert_eq!(probe(Some(&without)).state, ProbeState::Warn);

        root.write("makemkv/sdftool.exe", b"stub");
        let with = inspect_dir(dir, Some("2.0.0".to_string()), InstallSource::DefaultDir).unwrap();
        let result = probe(Some(&with));
        assert_eq!(result.state, ProbeState::Ok);
        assert_eq!(result.path, Some(root.path().join("makemkv/sdftool.exe")));
    }
}
