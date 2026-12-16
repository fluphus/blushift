//! 平台支持扩展：PlayStation 文件检测、单光驱备份与目录导出。
//! - **如实展示**：读不到元数据就明确 `metadataLocked`；能力用
//!   [`CapabilityState`] 描述（`available` / `externalTool` / `experimental` / `unsupported`），
//!   不把「计划中」显示成「可用」。
//!
//! 未来平台（Saturn / Xbox）先以 [`UnsupportedPlatformAdapter`] 占位：注册表与能力
//! 矩阵已就位，但不做任何检测/IO，避免被误认为已支持。

pub mod crypto;
#[cfg(test)]
pub mod test_fixtures;
// 章节名 OCR（MPLS/ISO）需要只读访问 ISO 内 UDF 文件系统（与 PS3 解密/导出同一薄封装）：
// 仅放开 crate 内可见性，不改变公开契约、不新增写能力。
pub mod ps3;
pub mod ps3_decrypt;
pub mod ps3_export;
pub(crate) mod ps3_image;
mod ps3_keys;
pub mod ps3_raw;
pub mod ps3_workflow;
pub mod ps_disc;
pub(crate) mod tool;
pub(crate) mod udf;

use crate::deps::CancelToken;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};

use crate::deps::env::ProbeEnv;
use crate::disc::DiscKind;
use crate::logging;
use crate::runtime::EngineRuntime;

/// 平台设置文件名（`%LOCALAPPDATA%\Blushift\platform-support-settings.json`）。
pub const SETTINGS_FILE_NAME: &str = "platform-support-settings.json";

/// 平台设置中单个路径字段的长度上限（字符；与其它设置模块同口径）。
const MAX_PATH_CHARS: usize = 2048;

/// `platform_support_config_get/set` 原样回传，UI 必须展示。
pub const LEGAL_NOTICE: &str = "仅限自有光盘的个人备份。PS1/PS2 使用经批准的 redumper 备份。\
PS3 可指定本地 dkey 或授权自动匹配；仅在明确启用时通过 HTTP 获取 Redump 公开整库，不上传盘号。\
不内置密钥，不将密钥内容写入磁盘、日志或归档，不分发游戏文件。请先确认当地法律和授权允许相应操作。";

// ─────────────────────────────────────────────────────────────────────────────
// 平台 / 能力 / 证据等纯数据模型（可无盘单测；serde camelCase 直接作为 IPC DTO）
// ─────────────────────────────────────────────────────────────────────────────

/// 内容平台 ID（与物理介质 [`DiscKind`] 正交；`Unknown` = 未识别到平台）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlatformKind {
    Ps3,
    Ps2,
    Ps1,
    Saturn,
    Xbox,
    Unknown,
}

impl PlatformKind {
    /// 中文展示名。稳定小写标识由 serde（camelCase）与 [`Self::label_zh`] 承担；
    /// 不再额外提供 `as_str`（避免与 serde 值漂移）。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Ps3 => "PlayStation 3",
            Self::Ps2 => "PlayStation 2",
            Self::Ps1 => "PlayStation",
            Self::Saturn => "Sega Saturn",
            Self::Xbox => "Xbox（原版）",
            Self::Unknown => "未知平台",
        }
    }
}

/// 检测置信度（对应 `docs/PS3-SUPPORT.md` 的 Strong/Medium/Weak 分级）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PlatformConfidence {
    /// 原始盘头（`PlayStation3` 魔数 + 合法 TITLE_ID）或等价的强证据。
    Strong,
    /// 已挂载卷结构（`PS3_DISC.SFB` / `PS3_GAME/PARAM.SFO`）。
    Medium,
    /// 仅有弱结构标记（不足以判平台）。
    Weak,
    /// 未识别。
    None,
}

impl PlatformConfidence {
    // 变体由 serde 序列化（camelCase）；识别逻辑只构造实际证据等级。
}

/// 元数据可读性（**必须如实**：读不到就是 `Locked`，不猜测标题/封面）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MetadataStatus {
    /// 已解析到 `PARAM.SFO` 的 TITLE（必要时含 ICON0）。
    Readable,
    /// 只读到部分字段（如仅有 TITLE_ID、缺标题或封面）。
    Partial,
    /// 结构存在但元数据读不到（加密区/未解析 UDF/缺失）。
    Locked,
    /// 未做判断（无平台证据）。
    Unknown,
}

impl MetadataStatus {
    // 变体由 serde 序列化；产出位置在 ps3::scan_mounted_directory / scan_iso_file。
}

/// 能力状态（用于「计划/执行分离」的如实展示；不把计划显示成可用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CapabilityState {
    /// 本版本可用（只读/纯逻辑）。
    Available,
    /// 需要用户自备的外部工具。
    ExternalTool,
    /// 实验性/计划中；不承诺可用。
    Experimental,
    /// 本版本不支持（含「不实现」的安全边界）。
    Unsupported,
}

impl CapabilityState {
    // 变体由 serde 序列化；能力矩阵见 Ps3Adapter::capabilities / platform_catalog。
}

/// 单项能力：状态 + 用户可见的前提/限制（不写口号，写清楚「为什么不可用」）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformCapability {
    pub state: CapabilityState,
    pub note: String,
}

impl PlatformCapability {
    fn new(state: CapabilityState, note: impl Into<String>) -> Self {
        Self {
            state,
            note: note.into(),
        }
    }
}

/// 平台能力集合（Probe/Metadata/RawDump/Decrypt/Export）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformCapabilities {
    pub probe: PlatformCapability,
    pub metadata: PlatformCapability,
    pub raw_dump: PlatformCapability,
    pub decrypt: PlatformCapability,
    pub export: PlatformCapability,
}

/// 扫描输入类型（普通文件 raw ISO / 已解包或已挂载的目录）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ScanInputKind {
    IsoFile,
    Directory,
}

impl ScanInputKind {
    // 变体由 serde 序列化（`isoFile` / `directory`）。
}

/// 一条可解释的识别证据（UI 展示「为什么判成 PS3」）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformEvidence {
    /// 证据类型：`discHeader` / `sectorMap` / `sfb` / `sfo` / `iconPng` / `mountedStructure` 等。
    pub kind: String,
    /// 人可读摘要（不包含密钥/敏感材料）。
    pub detail: String,
}

impl PlatformEvidence {
    fn new(kind: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            detail: detail.into(),
        }
    }
}

/// 非致命/致命问题（命令层返回给 UI；`code` 与 `docs/PS3-SUPPORT.md` 对齐）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformIssue {
    pub code: String,
    pub message: String,
}

impl PlatformIssue {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// 一次平台扫描的完整纯数据结果（`ps3_scan_path` 的返回体）。
///
/// 未识别时 `platform = Unknown` 且 `error` 给出原因（非 panic、不猜测）；读取失败才在命令
/// 层 reject。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformScan {
    /// 用户选择的输入路径（只读展示；不写入日志）。
    pub path: String,
    pub input_kind: ScanInputKind,
    pub platform: PlatformKind,
    pub confidence: PlatformConfidence,
    /// 物理介质家族（PS3 光盘 = `bluRay`；未识别 = `unknown`）。
    pub media_family: DiscKind,
    /// 规范化 TITLE_ID（如 `BCES-01584`）。
    pub title_id: Option<String>,
    /// 区域提示（`US` / `EU` / `JP` / `ASIA` / `KR`；仅由 TITLE_ID 前缀推断，展示用）。
    pub region: Option<String>,
    /// 输入文件字节数（目录输入为 `None`，不递归统计）。
    pub size_bytes: Option<u64>,
    /// 镜像扇区大小（逻辑 ISO = 2048，原始 CD 数据轨 = 2352）。
    pub sector_size: u32,
    /// 扇区 0 加密区域表（仅原始 ISO；未解析/格式异常为 `None`）。
    pub encryption: Option<ps3::EncryptionMap>,
    /// 可读元数据（SFO 字段 + ICON0/PIC0/PIC1 引用；只有路径/大小/是否合法 PNG）。
    pub metadata: Option<ps3::Ps3Metadata>,
    pub metadata_status: MetadataStatus,
    /// 证据链（最强证据在前）。
    pub evidence: Vec<PlatformEvidence>,
    /// 非致命警告（如 `metadata locked`、封面超限、加密表异常）。
    pub warnings: Vec<String>,
    /// 非致命错误（如 `PS3_PROBE_NOT_PS3`）；`None` = 未发现错误。
    pub error: Option<PlatformIssue>,
}

impl PlatformScan {
    fn new(path: &Path, input_kind: ScanInputKind) -> Self {
        Self {
            path: path.display().to_string(),
            input_kind,
            platform: PlatformKind::Unknown,
            confidence: PlatformConfidence::None,
            media_family: DiscKind::Unknown,
            title_id: None,
            region: None,
            size_bytes: None,
            sector_size: ps3::PS3_SECTOR_SIZE,
            encryption: None,
            metadata: None,
            metadata_status: MetadataStatus::Unknown,
            evidence: Vec::new(),
            warnings: Vec::new(),
            error: None,
        }
    }
}

/// 平台适配器错误（**只**表示输入/IO/解析问题；「不是 PS3」不是错误，见
/// [`PlatformScan::error`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformError {
    /// 用户输入非法（空路径/相对路径/不存在/类型不对）。
    InvalidInput(String),
    /// 平台占位适配器：本版本不支持该平台。
    Unsupported(String),
    /// 只读文件访问失败。
    Io(String),
    /// 解析器内部错误（正常输入不应出现）。
    Parse(String),
}

impl PlatformError {
    /// 稳定错误码（命令层格式 `[CODE] 中文说明`）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "PLATFORM_INVALID",
            Self::Unsupported(_) => "PLATFORM_UNSUPPORTED",
            Self::Io(_) => "PLATFORM_IO",
            Self::Parse(_) => "PLATFORM_PARSE",
        }
    }

    /// 用户可读的错误文本（含错误码前缀）。
    pub fn to_user_message(&self) -> String {
        format!("[{}] {}", self.code(), self.detail())
    }

    fn detail(&self) -> &str {
        match self {
            Self::InvalidInput(message)
            | Self::Unsupported(message)
            | Self::Io(message)
            | Self::Parse(message) => message,
        }
    }
}

impl std::fmt::Display for PlatformError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.to_user_message())
    }
}

impl std::error::Error for PlatformError {}

// ─────────────────────────────────────────────────────────────────────────────
// 适配器 trait / 注册表（Saturn/Xbox 占位）
// ─────────────────────────────────────────────────────────────────────────────

/// 平台适配器：**纯逻辑 + 只读普通文件**。
///
/// 契约（不可协商）：
/// - 不访问物理光驱设备（不打开 `\\.\X:`、不发 SCSI/SPTI）、不启动外部进程、不联网；
/// - 只读用户显式选择的文件/目录，且必须限制读取体积（识别只读盘头，不遍历整盘）；
/// - 无法识别时返回 `Ok(PlatformScan { platform: Unknown, error: Some(…) })`，而不是 panic。
pub trait PlatformAdapter: Send + Sync {
    fn kind(&self) -> PlatformKind;

    fn capabilities(&self) -> PlatformCapabilities;

    /// 平台目录状态：`experimental` / `planned`。
    fn status(&self) -> &'static str {
        "planned"
    }

    /// 用户可见的限制/法律说明（不把计划说成能力）。
    fn notes(&self) -> Vec<String> {
        Vec::new()
    }

    /// 扫描一个 raw ISO 文件或游戏目录（只读）。
    fn scan(&self, path: &Path) -> Result<PlatformScan, PlatformError>;
}

/// 平台能力目录条目（UI 展示所有平台与「为什么现在不可用」）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformCatalogEntry {
    pub platform: PlatformKind,
    pub label: String,
    /// `rawOnly`（P0 仅此形态可用）/ `planned`（占位，未实现）。
    pub status: String,
    pub capabilities: PlatformCapabilities,
    pub notes: Vec<String>,
}

/// PS3 适配器（实现见 [`ps3`]）。
struct Ps3Adapter;

impl PlatformAdapter for Ps3Adapter {
    fn kind(&self) -> PlatformKind {
        PlatformKind::Ps3
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            probe: PlatformCapability::new(
                CapabilityState::Available,
                "只读识别指定光驱、ISO 或已挂载 PS3_GAME 目录。不会提升权限或操作托盘。",
            ),
            metadata: PlatformCapability::new(
                CapabilityState::Available,
                "从目录或可读 ISO 的 PARAM.SFO 解析 TITLE、TITLE_ID、APP_VER 和 VERSION；无法读取时保留盘头信息。",
            ),
            raw_dump: PlatformCapability::new(
                CapabilityState::Experimental,
                "按光驱报告的容量只读备份 2048 字节逻辑扇区并计算 SHA-256。需要兼容光驱和读取权限。",
            ),
            decrypt: PlatformCapability::new(
                CapabilityState::Available,
                "可指定 dkey 文件或自动在本机匹配。读取公开库需单独允许明文 HTTP；桌面解密还须关闭 raw-only 并逐次确认。",
            ),
            export: PlatformCapability::new(
                CapabilityState::Available,
                "解密 ISO（UDF 或 ISO9660）或已解密游戏目录 → 输出目录复制 PS3_GAME 树 + PS3_DISC.SFB，\
                 保留原始 EBOOT。",
            ),
        }
    }

    fn status(&self) -> &'static str {
        "experimental"
    }

    fn notes(&self) -> Vec<String> {
        vec![
            "可指定单光驱等待首次插盘。原始备份不调用视频抓取工具，也不弹盘。".to_string(),
            "自动匹配优先使用本地密钥。可选的 Redump 整库仅在内存中处理；不上传盘号，不记录密钥内容。"
                .to_string(),
            "盘级解密不会更改游戏主程序的 SELF 封装。".to_string(),
        ]
    }

    fn scan(&self, path: &Path) -> Result<PlatformScan, PlatformError> {
        ps3::scan(path)
    }
}

/// 未实现平台的占位适配器（Saturn/Xbox）：不触碰任何文件，直接返回 `Unsupported`。
///
/// 保留它是为了给未来实现固定扩展点：新平台只需实现 [`PlatformAdapter`] 并注册进
/// [`platform_catalog`] / [`registered_adapters`]。
struct UnsupportedPlatformAdapter {
    kind: PlatformKind,
    notes: &'static [&'static str],
}

impl PlatformAdapter for UnsupportedPlatformAdapter {
    fn kind(&self) -> PlatformKind {
        self.kind
    }

    fn capabilities(&self) -> PlatformCapabilities {
        let unsupported = PlatformCapability::new(
            CapabilityState::Unsupported,
            "P0 占位：未实现检测/元数据/抓取；不会访问任何文件或设备。",
        );
        PlatformCapabilities {
            probe: unsupported.clone(),
            metadata: unsupported.clone(),
            raw_dump: unsupported.clone(),
            decrypt: unsupported.clone(),
            export: unsupported,
        }
    }

    fn notes(&self) -> Vec<String> {
        self.notes.iter().map(|note| (*note).to_string()).collect()
    }

    fn scan(&self, _path: &Path) -> Result<PlatformScan, PlatformError> {
        Err(PlatformError::Unsupported(format!(
            "{} 平台在 P0 只保留架构占位，未实现扫描。",
            self.kind.label_zh()
        )))
    }
}

static PS3_ADAPTER: Ps3Adapter = Ps3Adapter;
static PS2_ADAPTER: ps_disc::Adapter = ps_disc::Adapter(PlatformKind::Ps2);
static PS1_ADAPTER: ps_disc::Adapter = ps_disc::Adapter(PlatformKind::Ps1);
static SATURN_ADAPTER: UnsupportedPlatformAdapter = UnsupportedPlatformAdapter {
    kind: PlatformKind::Saturn,
    notes: &["占位：P0 未实现 Saturn 检测/元数据/镜像。"],
};
static XBOX_ADAPTER: UnsupportedPlatformAdapter = UnsupportedPlatformAdapter {
    kind: PlatformKind::Xbox,
    notes: &[
        "占位：P0 未实现 Xbox（原版）检测/镜像；需先与用户确认代际（原版 Xbox 还是 Xbox 360）。",
        "Xbox 安全扇区/分层视频分区使原始抓取复杂，MVP 不承诺。",
    ],
};

/// 已注册的平台适配器（顺序即扫描优先级）。
fn registered_adapters() -> [&'static dyn PlatformAdapter; 5] {
    [
        &PS3_ADAPTER,
        &PS2_ADAPTER,
        &PS1_ADAPTER,
        &SATURN_ADAPTER,
        &XBOX_ADAPTER,
    ]
}

/// 平台能力目录（从已注册适配器生成；新增平台只需实现 [`PlatformAdapter`] 并加入注册表）。
pub fn platform_catalog() -> Vec<PlatformCatalogEntry> {
    registered_adapters()
        .into_iter()
        .map(|adapter| PlatformCatalogEntry {
            platform: adapter.kind(),
            label: adapter.kind().label_zh().to_string(),
            status: adapter.status().to_string(),
            capabilities: adapter.capabilities(),
            notes: adapter.notes(),
        })
        .collect()
}

/// 按平台 ID 取适配器（测试/未来命令层按平台路由使用）。
#[cfg(test)]
pub fn adapter_for(kind: PlatformKind) -> Option<&'static dyn PlatformAdapter> {
    registered_adapters()
        .into_iter()
        .find(|adapter| adapter.kind() == kind)
}

/// 扫描一个 raw ISO 文件或游戏目录：按注册顺序尝试适配器；全部未识别时返回 PS3 适配器的
/// 「未识别」结果（含 `PS3_PROBE_NOT_PS3` 原因），不 panic。
pub fn scan_path(path: &Path) -> Result<PlatformScan, PlatformError> {
    let scan = PS3_ADAPTER.scan(path)?;
    if scan.platform == PlatformKind::Unknown && scan.input_kind == ScanInputKind::IsoFile {
        if let Ok(found) = ps_disc::image::inspect(path) {
            return Ok(found.scan);
        }
    }
    Ok(scan)
}

// ─────────────────────────────────────────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────

fn default_true() -> bool {
    true
}

/// 平台支持设置（`platform_support_config_get/set`；camelCase 持久化）。
///
/// 安全默认：`raw_only = true`、`external_tools_enabled = false`、所有路径 `None`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PlatformSupportSettings {
    /// 默认拒绝盘级解密，仍允许备份原盘和导出已解密的文件。
    #[serde(default = "default_true")]
    pub raw_only: bool,
    #[serde(default)]
    pub key_dir: Option<String>,
    #[serde(default)]
    pub ps3_output_root: Option<String>,
    /// 允许 PS1 / PS2 备份使用 redumper，与 PS3 内置解密独立。
    #[serde(default)]
    pub external_tools_enabled: bool,
}

impl Default for PlatformSupportSettings {
    fn default() -> Self {
        Self {
            raw_only: true,
            key_dir: None,
            ps3_output_root: None,
            external_tools_enabled: false,
        }
    }
}

/// PS3 本地密钥目录的只读检测结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStatus {
    /// `keyDir`。
    pub id: String,
    pub label: String,
    /// `directory`。
    pub kind: String,
    /// 用户配置的路径（未配置为 `None`）。
    pub configured_path: Option<String>,
    pub exists: bool,
    /// 路径是否为目录。
    pub kind_matches: bool,
    /// `notConfigured` / `detected` / `missing` / `invalidKind`。
    pub status: String,
    pub note: String,
}

/// `platform_support_config_get/set` 返回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformSupportConfigDto {
    pub settings: PlatformSupportSettings,
    /// 设置文件绝对路径（只读展示）。
    pub settings_path: String,
    /// 设置文件损坏/字段修复等非致命提示。
    pub warning: Option<String>,
    /// 沿用原有 IPC 列表格式，仅检查 `keyDir`。
    pub tools: Vec<ToolStatus>,
    /// 平台能力目录（PS3 + 未来平台占位）。
    pub platforms: Vec<PlatformCatalogEntry>,
    pub legal_notice: String,
}

/// 读取结果：设置 + 实际路径 + 非致命警告。
struct LoadedConfig {
    settings: PlatformSupportSettings,
    path: PathBuf,
    warning: Option<String>,
}

/// 设置文件路径：`%LOCALAPPDATA%\Blushift\platform-support-settings.json`；无法定位时跟随便携布局。
fn settings_path(env: &ProbeEnv) -> PathBuf {
    match env.blushift_root() {
        Some(root) => root.join(SETTINGS_FILE_NAME),
        None => env.portable_data_dir().join(SETTINGS_FILE_NAME),
    }
}

/// 设置文件读写串行锁（进程内；命令很少，避免并发读到半截文件）。
fn settings_lock() -> MutexGuard<'static, ()> {
    static SETTINGS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    SETTINGS_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 路径字段规范化（读取路径：trim、空串 → `None`；不擅自丢弃超长值，只给警告）。
fn normalize_path_field(
    value: &Option<String>,
    label: &str,
    warnings: &mut Vec<String>,
) -> Option<String> {
    let trimmed = value.as_deref()?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() > MAX_PATH_CHARS {
        warnings.push(format!(
            "[PLATFORM_SETTINGS_INVALID] {label} 路径过长（> {MAX_PATH_CHARS} 字符），已保留但可能不可用"
        ));
    }
    Some(trimmed.to_string())
}

/// 清洗从磁盘读到的设置（不拒绝：无效值保留原样，由检测结果显示 missing/invalidKind）。
fn normalize_loaded(settings: &mut PlatformSupportSettings) -> Vec<String> {
    let mut warnings = Vec::new();
    settings.key_dir = normalize_path_field(&settings.key_dir, "keyDir", &mut warnings);
    settings.ps3_output_root =
        normalize_path_field(&settings.ps3_output_root, "ps3OutputRoot", &mut warnings);
    warnings
}

/// 校验「保存」请求：已填写的路径必须是已存在目录的绝对路径。
///
/// 严格校验而不是静默保存，避免用户误以为配置已可用；未配置（空）始终允许。
fn validate_incoming(settings: &mut PlatformSupportSettings) -> Result<(), String> {
    let normalize = |value: &mut Option<String>, label: &str| {
        *value = value
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        if let Some(path) = value.as_deref() {
            if path.contains('\0') {
                return Err(format!("[PLATFORM_INVALID] {label} 含非法 NUL 字符"));
            }
            if path.chars().count() > MAX_PATH_CHARS {
                return Err(format!(
                    "[PLATFORM_INVALID] {label} 路径过长（>{MAX_PATH_CHARS} 字符）"
                ));
            }
            if !Path::new(path).is_absolute() {
                return Err(format!(
                    "[PLATFORM_INVALID] {label} 必须是绝对路径（收到 {path:?}）"
                ));
            }
        }
        Ok(())
    };
    normalize(&mut settings.key_dir, "keyDir")?;
    normalize(&mut settings.ps3_output_root, "ps3OutputRoot")?;

    if let Some(path) = settings.key_dir.as_deref() {
        validate_directory(path, "keyDir")?;
    }
    if let Some(path) = settings.ps3_output_root.as_deref() {
        if !local_path_syntax(Path::new(path)) {
            return Err("[PLATFORM_INVALID] ps3OutputRoot 必须是本机目录".into());
        }
        validate_directory(path, "ps3OutputRoot")?;
    }
    Ok(())
}

pub(crate) fn local_path_syntax(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };
    if text.trim().is_empty()
        || matches!(text.as_bytes(), [b'/' | b'\\', b'/' | b'\\', ..])
        || text.chars().any(char::is_control)
    {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        path.components().all(|part| match part {
            Component::Prefix(prefix) => {
                matches!(prefix.kind(), Prefix::Disk(_)) && path.is_absolute()
            }
            Component::RootDir => path.is_absolute(),
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                !name.contains(':')
                    && !name.ends_with([' ', '.'])
                    && !windows_device_name(&name.to_ascii_uppercase())
            }
            _ => true,
        })
    }
    #[cfg(not(windows))]
    true
}

fn windows_device_name(upper: &str) -> bool {
    let stem = upper.split('.').next().unwrap_or_default().trim_end();
    matches!(
        stem,
        "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn validate_directory(path: &str, label: &str) -> Result<(), String> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        format!("[PLATFORM_INVALID] {label} 路径不存在或不可访问（{path}）：{error}")
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "[PLATFORM_INVALID] {label} 必须是目录（收到 {path}）"
        ));
    }
    Ok(())
}

/// 读取设置：文件不存在 → 生成安全默认值并落盘；损坏/字段非法 → 回退默认并返回 warning。
fn load_settings(env: &ProbeEnv) -> LoadedConfig {
    let _guard = settings_lock();
    let path = settings_path(env);
    let mut warnings: Vec<String> = Vec::new();
    let mut settings = match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<PlatformSupportSettings>(&bytes) {
            Ok(loaded) => loaded,
            Err(error) => {
                warnings.push(format!(
                    "[PLATFORM_SETTINGS_CORRUPT] 设置文件损坏（{}）：{error}；已回退安全默认（rawOnly=true，\
                     externalToolsEnabled=false）",
                    path.display()
                ));
                PlatformSupportSettings::default()
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            PlatformSupportSettings::default()
        }
        Err(error) => {
            warnings.push(format!(
                "[PLATFORM_SETTINGS_UNAVAILABLE] 读取设置文件失败（{}）：{error}；本次使用安全默认值",
                path.display()
            ));
            PlatformSupportSettings::default()
        }
    };
    warnings.extend(normalize_loaded(&mut settings));
    if !warnings.is_empty() {
        if let Err(error) = save_settings_locked(&path, &settings) {
            warnings.push(format!("设置文件修复失败：{error}"));
        }
    } else if !path.exists() {
        if let Err(error) = save_settings_locked(&path, &settings) {
            warnings.push(format!("设置文件首次写入失败：{error}"));
        }
    }
    LoadedConfig {
        settings,
        path,
        warning: (!warnings.is_empty()).then(|| warnings.join("；")),
    }
}

/// 保存设置（先校验；失败返回 `[PLATFORM_INVALID]`，不落盘）。
fn save_settings(
    env: &ProbeEnv,
    incoming: &PlatformSupportSettings,
) -> Result<LoadedConfig, String> {
    let mut settings = incoming.clone();
    validate_incoming(&mut settings)?;
    let warnings = normalize_loaded(&mut settings);
    let _guard = settings_lock();
    let path = settings_path(env);
    save_settings_locked(&path, &settings)?;
    Ok(LoadedConfig {
        settings,
        path,
        warning: (!warnings.is_empty()).then(|| warnings.join("；")),
    })
}

/// 原子写入设置（同目录临时文件 + rename；失败不留下半截 JSON）。
fn save_settings_locked(path: &Path, settings: &PlatformSupportSettings) -> Result<(), String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "[PLATFORM_SETTINGS_UNAVAILABLE] 无法创建设置目录（{}）：{error}",
                parent.display()
            )
        })?;
    }
    // 在同一把锁下合并磁盘上的扩展字段，不经 IPC 暴露或回写已废弃的程序路径。
    let mut stored = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes)
            .unwrap_or_default(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(error) => {
            return Err(format!(
                "[PLATFORM_SETTINGS_UNAVAILABLE] 读取设置文件失败（{}）：{error}",
                path.display()
            ));
        }
    };
    stored.remove("ps3decPath");
    stored.remove("rpcs3Path");
    let serialize_error =
        |error| format!("[PLATFORM_SETTINGS_UNAVAILABLE] 设置序列化失败：{error}");
    if let serde_json::Value::Object(current) =
        serde_json::to_value(settings).map_err(serialize_error)?
    {
        stored.extend(current);
    }
    let mut json = serde_json::to_string_pretty(&stored).map_err(serialize_error)?;
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{SETTINGS_FILE_NAME}.tmp-{}",
        crate::deps::manifest::unique_suffix()
    ));
    let write = (|| -> std::io::Result<()> {
        std::fs::write(&tmp, json.as_bytes())?;
        std::fs::rename(&tmp, path)
    })();
    match write {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(format!(
                "[PLATFORM_SETTINGS_UNAVAILABLE] 写入设置文件失败（{}）：{error}",
                path.display()
            ))
        }
    }
}

/// `.dkey` 目录检测：**只看目录是否存在**，不列举、不读取、不复制内容。
fn key_dir_status(path: Option<&str>) -> ToolStatus {
    let mut status = ToolStatus {
        id: "keyDir".to_string(),
        label: "PS3 光盘 key 目录（用户自备 .dkey）".to_string(),
        kind: "directory".to_string(),
        configured_path: path.map(str::to_string),
        exists: false,
        kind_matches: false,
        status: "notConfigured".to_string(),
        note: "未配置。保存路径不会读取密钥；仅在单盘任务选择本地自动匹配时查找。".to_string(),
    };
    let Some(path) = path else {
        return status;
    };
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            status.exists = true;
            status.kind_matches = true;
            status.status = "detected".to_string();
            status.note =
                "已保存路径。单盘任务可在此目录内匹配 .dkey、.key 或最新的 Sony Disc Keys ZIP。"
                    .to_string();
        }
        Ok(_) => {
            status.exists = true;
            status.status = "invalidKind".to_string();
            status.note = "路径存在但不是目录；请选择存放用户自备 .dkey 的目录。".to_string();
        }
        Err(error) => {
            status.status = "missing".to_string();
            status.note = format!("目录不存在或不可访问：{error}。请修正路径或取消本地自动匹配。");
        }
    }
    status
}

fn build_config_dto(loaded: LoadedConfig) -> PlatformSupportConfigDto {
    let tools = vec![key_dir_status(loaded.settings.key_dir.as_deref())];
    PlatformSupportConfigDto {
        settings: loaded.settings,
        settings_path: loaded.path.display().to_string(),
        warning: loaded.warning,
        tools,
        platforms: platform_catalog(),
        legal_notice: LEGAL_NOTICE.to_string(),
    }
}

/// 读取平台支持设置及密钥目录状态，不读密钥内容。
pub fn get_config(env: &ProbeEnv) -> PlatformSupportConfigDto {
    build_config_dto(load_settings(env))
}

pub fn set_config(
    env: &ProbeEnv,
    settings: &PlatformSupportSettings,
) -> Result<PlatformSupportConfigDto, String> {
    let loaded = save_settings(env, settings)?;
    logging::record_info(
        "platforms",
        format!(
            "平台支持设置已保存：rawOnly={}；externalToolsEnabled={}",
            loaded.settings.raw_only, loaded.settings.external_tools_enabled,
        ),
    );
    Ok(build_config_dto(loaded))
}

/// 校验并扫描一个输入路径（普通文件/目录；绝对路径；只读）。
fn scan_user_path(path: &str) -> Result<PlatformScan, PlatformError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(PlatformError::InvalidInput("路径为空".to_string()));
    }
    let path_buf = PathBuf::from(trimmed);
    if !path_buf.is_absolute() {
        return Err(PlatformError::InvalidInput(format!(
            "路径必须是绝对路径（收到 {trimmed:?}）"
        )));
    }
    let metadata = std::fs::metadata(&path_buf).map_err(|error| {
        PlatformError::InvalidInput(format!("路径不存在或不可访问（{trimmed}）：{error}"))
    })?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(PlatformError::InvalidInput(
            "路径既不是普通文件（raw ISO）也不是目录（PS3_GAME）".to_string(),
        ));
    }
    ps3::scan(&path_buf)
}

// ─────────────────────────────────────────────────────────────────────────────
// 统一内核 API（薄包装：纯文件/纯逻辑；不访问设备/不联网/不执行进程）
// ─────────────────────────────────────────────────────────────────────────────

/// 只读扫描一个 raw ISO 文件或 PS3 游戏目录（不访问物理光驱/不联网/不启动外部工具）。
///
/// - 文件：读取前 2 个 2048 字节扇区，识别 `PlayStation3` 盘头、TITLE_ID、加密区域表；
///   尝试读取 UDF / ISO9660 内可读的 `PARAM.SFO`。
/// - 目录：读取 `PS3_GAME/PARAM.SFO`（≤1 MiB）、`PS3_DISC.SFB`（≤4 KiB）与
///   ICON0/PIC0/PIC1 的存在性/大小/PNG 魔数；**不复制**任何文件。
///
/// 未识别为 PS3 时返回 `platform=unknown` + `error.code=PS3_PROBE_NOT_PS3`（不猜测）；
/// 路径非法/IO 失败才 reject。
pub fn ps3_scan_path(path: String) -> Result<PlatformScan, String> {
    scan_user_path(&path).map_err(|error| error.to_user_message())
}

/// 读取平台支持设置、密钥目录状态和能力目录。
pub fn platform_support_config_get() -> Result<PlatformSupportConfigDto, String> {
    Ok(get_config(&ProbeEnv::from_process()))
}

/// 保存平台支持设置（更新当前支持的字段，路径须指向已存在的目录）。
///
/// `[PLATFORM_INVALID]` = 路径/字段非法；`[PLATFORM_SETTINGS_UNAVAILABLE]` = 落盘失败。
/// 保存**不会**触发任何工具执行，也不会读取 `.dkey` 内容。
pub fn platform_support_config_set(
    settings: PlatformSupportSettings,
) -> Result<PlatformSupportConfigDto, String> {
    set_config(&ProbeEnv::from_process(), &settings)
}

// ─────────────────────────────────────────────────────────────────────────────
// 解密/导出任务状态 + 进度事件（单任务；可取消；事件不含密钥/路径内容）
// ─────────────────────────────────────────────────────────────────────────────

/// 解密/导出进度事件名（payload [`PlatformProgressEvent`]）。
pub const PLATFORM_PROGRESS_EVENT: &str = "platforms://progress";

/// 进度事件（UI 用；`fraction` 在总量未知的导出阶段为 0，看 `processedBytes`/`message`）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformProgressEvent {
    pub task_id: String,
    /// `decrypt` / `export`。
    pub operation: String,
    /// `starting` / `decrypting` / `verifying` / `exporting` / `done`。
    pub phase: String,
    /// 0.0–1.0（未知总量时为 0）。
    pub fraction: f64,
    pub processed_bytes: u64,
    /// 解密时=ISO 字节数；导出时=0（总量未知）。
    pub total_bytes: u64,
    /// 中文进度摘要（不含绝对路径/密钥）。
    pub message: String,
}

struct ActivePlatformTask {
    task_id: String,
    cancel: Arc<CancelToken>,
}

/// 进程级「同时只允许一个解密/导出任务」状态（构造不访问设备/不读密钥）。
#[derive(Clone, Default)]
pub struct PlatformTaskState {
    active: Arc<Mutex<Option<ActivePlatformTask>>>,
}

impl PlatformTaskState {
    fn lock(&self) -> MutexGuard<'_, Option<ActivePlatformTask>> {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 注册任务；已有任务在跑时拒绝（避免同时写盘/抢占）。
    fn register(&self, task_id: &str) -> Result<Arc<CancelToken>, String> {
        let task_id = task_id.trim();
        if task_id.is_empty() {
            return Err("[PLATFORM_INVALID] taskId 不能为空".to_string());
        }
        let mut active = self.lock();
        if let Some(current) = active.as_ref() {
            return Err(format!(
                "[PLATFORM_BUSY] 已有平台任务在运行（taskId={}）；请等待完成或先取消",
                current.task_id
            ));
        }
        let cancel = Arc::new(CancelToken::new());
        *active = Some(ActivePlatformTask {
            task_id: task_id.to_string(),
            cancel: cancel.clone(),
        });
        Ok(cancel)
    }

    /// 任务收尾（幂等；仅清除匹配 taskId，避免误清新任务）。
    fn finish(&self, task_id: &str) {
        let mut active = self.lock();
        if active
            .as_ref()
            .map(|current| current.task_id == task_id)
            .unwrap_or(false)
        {
            *active = None;
        }
    }

    /// 请求取消；返回是否找到匹配任务（找到即置位；任务轮询后退出）。
    fn cancel(&self, task_id: &str) -> bool {
        let active = self.lock();
        match active.as_ref() {
            Some(current) if current.task_id == task_id => {
                current.cancel.cancel();
                true
            }
            _ => false,
        }
    }
}

fn emit_platform_progress(
    runtime: &EngineRuntime,
    task_id: &str,
    operation: &str,
    phase: &str,
    fraction: f64,
    processed_bytes: u64,
    total_bytes: u64,
    message: String,
) {
    runtime.emit(
        PLATFORM_PROGRESS_EVENT,
        &PlatformProgressEvent {
            task_id: task_id.to_string(),
            operation: operation.to_string(),
            phase: phase.to_string(),
            fraction: fraction.clamp(0.0, 1.0),
            processed_bytes,
            total_bytes,
            message,
        },
    );
}

const LEGAL_CONFIRM_REQUIRED: &str = "[PS3_LEGAL_CONFIRM_REQUIRED] 需要先勾选「我确认这是我拥有/合法持有的 \
PS3 光盘的个人备份，仅在本机个人使用，并自行承担绕过技术措施的法律风险」。";

/// 校验命令参数里的路径：绝对路径 + 存在 + 类型（目录/文件）。
fn validate_absolute_path(
    path_text: &str,
    label: &str,
    expect_dir: bool,
) -> Result<PathBuf, String> {
    let trimmed = path_text.trim();
    if trimmed.is_empty() {
        return Err(format!("[PLATFORM_INVALID] {label}路径为空"));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(format!(
            "[PLATFORM_INVALID] {label}必须是绝对路径（收到 {trimmed:?}）"
        ));
    }
    let metadata = std::fs::metadata(&path).map_err(|error| {
        format!("[PLATFORM_INVALID] {label}不存在或不可访问（{trimmed}）：{error}")
    })?;
    if expect_dir && !metadata.is_dir() {
        return Err(format!("[PLATFORM_INVALID] {label}必须是目录"));
    }
    if !expect_dir && !metadata.is_file() {
        return Err(format!("[PLATFORM_INVALID] {label}必须是普通文件"));
    }
    Ok(path)
}

/// 解密输出文件名：`<输入文件名去扩展名>.dec.iso`（放在用户选择的输出目录）。
fn decrypted_output_path(input: &Path, output_dir: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|stem| stem.to_string_lossy().trim().to_string())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "ps3".to_string());
    output_dir.join(format!("{stem}.dec.iso"))
}

pub fn ps3_workflow_run(
    runtime: &EngineRuntime,
    task_id: String,
    request: ps3_workflow::Request,
    dry_run: bool,
) -> Result<serde_json::Value, String> {
    if !dry_run
        && request.requires_decryption()
        && load_settings(&ProbeEnv::from_process()).settings.raw_only
    {
        return Err("[PS3_DECRYPT_DISABLED] 请先关闭 raw-only 并保存设置".into());
    }
    run_platform_workflow(runtime, &task_id, |cancel, progress| {
        ps3_workflow::run(request, dry_run, cancel, progress)
    })
}

pub fn ps_disc_workflow_run(
    runtime: &EngineRuntime,
    task_id: String,
    request: ps_disc::Request,
    dry_run: bool,
) -> Result<serde_json::Value, String> {
    if !dry_run
        && !load_settings(&ProbeEnv::from_process())
            .settings
            .external_tools_enabled
    {
        return Err("[PS_CONFIRM_REQUIRED] 请先在设置中允许外部工具并保存".into());
    }
    run_platform_workflow(runtime, &task_id, |cancel, progress| {
        ps_disc::run(request, dry_run, cancel, progress)
    })
}

fn run_platform_workflow(
    runtime: &EngineRuntime,
    task_id: &str,
    run: impl FnOnce(
        &Arc<CancelToken>,
        &mut dyn FnMut(&str, u64, u64),
    ) -> Result<serde_json::Value, String>,
) -> Result<serde_json::Value, String> {
    struct Registration<'task>(&'task PlatformTaskState, &'task str);
    impl Drop for Registration<'_> {
        fn drop(&mut self) {
            self.0.finish(self.1);
        }
    }
    let task_id = task_id.trim();
    let cancel = runtime.platform_task.register(task_id)?;
    let _registration = Registration(&runtime.platform_task, task_id);
    let mut last = None::<(String, std::time::Instant)>;
    run(&cancel, &mut |phase, done, total| {
        if (total == 0 || done != total)
            && last.as_ref().is_some_and(|(name, at)| {
                phase == name && at.elapsed() < std::time::Duration::from_millis(200)
            })
        {
            return;
        }
        last = Some((phase.into(), std::time::Instant::now()));
        let fraction = done as f64 / total.max(1) as f64;
        let bytes = matches!(phase, "raw" | "decrypt" | "export");
        emit_platform_progress(
            runtime,
            task_id,
            "workflow",
            phase,
            if total == 0 { 0.0 } else { fraction },
            if bytes { done } else { 0 },
            if bytes { total } else { 0 },
            match phase {
                "wait" => format!("等待指定光驱插盘：{done}/{total} 秒"),
                "probe" => "核对光盘或文件来源".into(),
                "raw" => "只读备份原盘".into(),
                "split" => "整理光盘镜像与轨道".into(),
                "verify" => format!("校验备份文件：{done}/{total}"),
                "dependencies" => "准备并校验备份工具".into(),
                "keyLookup" => "查找并验证盘级密钥".into(),
                "decrypt" => "解密并校验镜像".into(),
                "export" => "导出游戏目录".into(),
                _ => format!("备份进度：{done}/{total}"),
            },
        );
    })
}

/// 解密 PS3 raw ISO 并校验 `PS3_GAME/PARAM.SFO`（用户自备 dkey；可取消/进度）。
///
/// 前置：`confirmOwnedDisc=true`；设置里 `rawOnly=false`（安全默认开启）；输入为相对/绝对路径
/// 中合法的 PS3 ISO；输出目录已存在；同名输出不存在。
///
/// reject：`[PS3_LEGAL_CONFIRM_REQUIRED]` / `[PS3_DECRYPT_DISABLED]` / `[PLATFORM_INVALID]` /
/// `[PS3_DKEY_INVALID]` / `[PS3_PROBE_NOT_PS3]` / `[PS3_DECRYPT_VERIFY_FAILED]` /
/// `[PS3_DECRYPT_CANCELLED]` / `[PLATFORM_BUSY]`。密钥内容绝不记录/回传。
pub fn ps3_decrypt_iso(
    runtime: &Arc<EngineRuntime>,
    task_id: String,
    input_path: String,
    output_dir: String,
    key_path: String,
    confirm_owned_disc: bool,
) -> Result<ps3_decrypt::DecryptReport, String> {
    if !confirm_owned_disc {
        return Err(LEGAL_CONFIRM_REQUIRED.to_string());
    }
    if load_settings(&ProbeEnv::from_process()).settings.raw_only {
        return Err(
            "[PS3_DECRYPT_DISABLED] 当前为 raw-only（安全默认）：不进行解密。若你确认仅处理自有盘的个人备份，\
             请先在设置中关闭「仅允许原盘备份」并保存。"
                .to_string(),
        );
    }
    let input = validate_absolute_path(&input_path, "输入 ISO ", false)?;
    let key_path = validate_absolute_path(&key_path, "dkey 文件", false)?;
    let output_dir = validate_absolute_path(&output_dir, "输出目录", true)?;
    let output = decrypted_output_path(&input, &output_dir);

    let cancel = runtime.platform_task.register(&task_id)?;
    let result = (|| -> Result<ps3_decrypt::DecryptReport, String> {
        emit_platform_progress(
            runtime,
            &task_id,
            "decrypt",
            "starting",
            0.0,
            0,
            0,
            "正在读取并校验 dkey 文件…".to_string(),
        );
        let key = crypto::load_disc_key(&key_path).map_err(|error| error.to_user_message())?;
        let mut last_fraction = -1.0f64;
        let mut progress = |progress: ps3_decrypt::DecryptProgress| {
            let fraction = if progress.total_bytes > 0 {
                progress.processed_bytes as f64 / progress.total_bytes as f64
            } else {
                0.0
            };
            if fraction - last_fraction >= 0.01 || progress.processed_bytes == progress.total_bytes
            {
                last_fraction = fraction;
                emit_platform_progress(
                    runtime,
                    &task_id,
                    "decrypt",
                    "decrypting",
                    fraction,
                    progress.processed_bytes,
                    progress.total_bytes,
                    format!(
                        "解密中：{} / {} 字节",
                        progress.processed_bytes, progress.total_bytes
                    ),
                );
            }
        };
        emit_platform_progress(
            runtime,
            &task_id,
            "decrypt",
            "decrypting",
            0.0,
            0,
            0,
            "开始按扇区 0 加密区域表解密…".to_string(),
        );
        ps3_decrypt::decrypt_iso(&input, &output, &key, true, cancel.flag(), &mut progress)
            .map_err(|error| error.to_user_message())
    })();
    runtime.platform_task.finish(&task_id);
    let report = result?;
    emit_platform_progress(
        runtime,
        &task_id,
        "decrypt",
        "done",
        1.0,
        report.decrypted_bytes,
        report.decrypted_bytes,
        format!(
            "解密完成并已通过 PARAM.SFO 校验：加密扇区 {}（{} 字节）",
            report.encrypted_sectors, report.decrypted_bytes
        ),
    );
    logging::record_info(
        "platforms",
        format!(
            "PS3 解密完成：titleId={:?}；加密扇区={}；耗时={}ms（未记录密钥/路径）",
            report.title_id, report.encrypted_sectors, report.elapsed_ms
        ),
    );
    Ok(report)
}

/// 导出解密后的 PS3 游戏文件（解密 ISO 或已解密目录 → 空输出目录；不覆盖；可取消/进度）。
///
/// reject：`[PS3_LEGAL_CONFIRM_REQUIRED]` / `[PLATFORM_INVALID]` / `[PS3_EXPORT_*]` /
/// `[PLATFORM_BUSY]`。导出结果包含 `PS3_GAME/**`、`PS3_DISC.SFB` 与 `ps3-export-manifest.json`；
/// 保留原始 EBOOT。
pub fn ps3_export_game(
    runtime: &Arc<EngineRuntime>,
    task_id: String,
    source_path: String,
    output_dir: String,
    confirm_owned_disc: bool,
) -> Result<ps3_export::ExportReport, String> {
    if !confirm_owned_disc {
        return Err(LEGAL_CONFIRM_REQUIRED.to_string());
    }
    let source = validate_absolute_any(&source_path, "导出源")?;
    let output_dir = validate_absolute_path(&output_dir, "输出目录", true)?;

    let cancel = runtime.platform_task.register(&task_id)?;
    let result = (|| -> Result<ps3_export::ExportReport, String> {
        // 预检（ISO 会挂载 UDF）先于导出；阻塞由宿主调度。
        ps3_export::precheck_export_source(&source).map_err(|error| error.to_user_message())?;
        let mut last_emit = std::time::Instant::now();
        let mut progress = |progress: ps3_export::ExportProgress| {
            if last_emit.elapsed().as_millis() >= 250 {
                last_emit = std::time::Instant::now();
                emit_platform_progress(
                    runtime,
                    &task_id,
                    "export",
                    "exporting",
                    0.0,
                    progress.processed_bytes,
                    0,
                    format!(
                        "导出中：{} 个文件 / {} 字节",
                        progress.files, progress.processed_bytes
                    ),
                );
            }
        };
        emit_platform_progress(
            runtime,
            &task_id,
            "export",
            "exporting",
            0.0,
            0,
            0,
            "正在读取导出源并复制 PS3_GAME…".to_string(),
        );
        ps3_export::export_ps3(&source, &output_dir, cancel.flag(), &mut progress)
            .map_err(|error| error.to_user_message())
    })();
    runtime.platform_task.finish(&task_id);
    let report = result?;
    emit_platform_progress(
        runtime,
        &task_id,
        "export",
        "done",
        1.0,
        report.total_bytes,
        report.total_bytes,
        format!(
            "导出完成：{} 个文件 / {} 字节；清单已写入 {}",
            report.files,
            report.total_bytes,
            ps3_export::MANIFEST_FILE_NAME
        ),
    );
    logging::record_info(
        "platforms",
        format!(
            "PS3 导出完成：源类型={}；文件数={}；字节={}（未记录路径）",
            report.source_kind, report.files, report.total_bytes
        ),
    );
    Ok(report)
}

fn validate_absolute_any(path_text: &str, label: &str) -> Result<PathBuf, String> {
    let trimmed = path_text.trim();
    if trimmed.is_empty() {
        return Err(format!("[PLATFORM_INVALID] {label}路径为空"));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(format!(
            "[PLATFORM_INVALID] {label}必须是绝对路径（收到 {trimmed:?}）"
        ));
    }
    Ok(path)
}

/// 取消当前解密/导出任务（置取消令牌；任务在下一次分块检查时退出）。
pub fn ps3_task_cancel(state: &PlatformTaskState, task_id: String) -> Result<bool, String> {
    Ok(state.cancel(task_id.trim()))
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 进程内唯一测试目录；`Drop` 时递归删除。
    pub(crate) struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        /// 创建 `<crate>/target/test-tmp/platforms/<label>-<pid>-<seq>`。
        pub(crate) fn new(label: &str) -> Self {
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("test-tmp")
                .join("platforms")
                .join(format!("{label}-{}-{sequence}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path)
                .expect("创建平台测试临时目录失败（检查 <crate>/target/test-tmp 写权限）");
            Self { path }
        }

        pub(crate) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platforms::test_support::TempDir;

    fn temp_env(label: &str) -> (TempDir, ProbeEnv) {
        let root = TempDir::new(label);
        let env = ProbeEnv::for_test(root.path());
        (root, env)
    }

    fn expected_settings_path(root: &Path) -> PathBuf {
        root.join("local").join("Blushift").join(SETTINGS_FILE_NAME)
    }

    #[test]
    fn default_settings_are_safe_persisted_and_detected() {
        let (root, env) = temp_env("platform-config-default");
        assert_eq!(settings_path(&env), expected_settings_path(root.path()));
        let dto = get_config(&env);
        assert!(dto.settings.raw_only, "默认必须 rawOnly=true");
        assert!(
            !dto.settings.external_tools_enabled,
            "PS1 / PS2 外部工具默认关闭"
        );
        assert!(dto.settings.key_dir.is_none());
        assert!(dto.settings.ps3_output_root.is_none());
        assert!(dto.warning.is_none(), "安全默认不应产生 warning");
        assert_eq!(
            dto.settings_path,
            expected_settings_path(root.path()).display().to_string()
        );
        assert!(Path::new(&dto.settings_path).exists(), "首次读取应立即落盘");
        assert!(!dto.legal_notice.is_empty());

        assert_eq!(dto.tools.len(), 1);
        assert_eq!(dto.tools[0].status, "notConfigured");
        assert_eq!(dto.tools[0].id, "keyDir");

        assert_eq!(dto.platforms.len(), 5);
        let ps3_entry = &dto.platforms[0];
        assert_eq!(ps3_entry.platform, PlatformKind::Ps3);
        assert_eq!(ps3_entry.status, "experimental");
        assert_eq!(
            ps3_entry.capabilities.probe.state,
            CapabilityState::Available
        );
        assert_eq!(
            ps3_entry.capabilities.decrypt.state,
            CapabilityState::Available,
            "P0 支持用户自备 dkey 的盘级解密"
        );
        assert_eq!(
            ps3_entry.capabilities.raw_dump.state,
            CapabilityState::Experimental,
            "物理光驱原始抓取需要兼容的硬件与权限"
        );
        for entry in &dto.platforms[1..3] {
            assert_eq!(entry.status, "experimental");
            assert_eq!(
                entry.capabilities.raw_dump.state,
                CapabilityState::ExternalTool
            );
            assert_eq!(
                entry.capabilities.decrypt.state,
                CapabilityState::Unsupported
            );
        }
        assert!(
            dto.platforms[3..]
                .iter()
                .all(|entry| entry.status == "planned")
        );

        // 第二次读取稳定一致。
        let again = get_config(&env);
        assert_eq!(dto.settings, again.settings);
    }

    #[test]
    fn legacy_tool_paths_are_ignored_and_saving_preserves_other_settings() {
        let (root, env) = temp_env("platform-config-legacy");
        let path = expected_settings_path(root.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let keys = root.path().join("keys");
        std::fs::create_dir(&keys).unwrap();
        let current = serde_json::json!({
            "rawOnly": false,
            "externalToolsEnabled": true,
            "keyDir": keys,
            "ps3OutputRoot": root.path(),
        });
        let mut legacy = current.clone();
        legacy["ps3decPath"] = serde_json::json!("x".repeat(MAX_PATH_CHARS + 1));
        legacy["rpcs3Path"] = serde_json::json!("relative/missing.exe");
        legacy["futureOption"] = serde_json::json!({"enabled": true, "items": [1, 2]});
        let bytes = serde_json::to_vec(&legacy).unwrap();
        std::fs::write(&path, &bytes).unwrap();

        let dto = get_config(&env);
        assert_eq!(dto.warning, None);
        assert_eq!(serde_json::to_value(&dto.settings).unwrap(), current);
        assert_eq!(dto.tools.len(), 1);
        assert_eq!(dto.tools[0].id, "keyDir");
        assert_eq!(dto.tools[0].status, "detected");
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "读取不改写旧配置");

        // 旧客户端提交的废弃字段即使类型不符，也不能阻止保存或重置其他设置。
        legacy["rpcs3Path"] = serde_json::json!(42);
        legacy["keyDir"] = serde_json::Value::Null;
        let incoming = serde_json::from_value(legacy.clone()).unwrap();
        let saved = set_config(&env, &incoming).unwrap();
        assert_eq!(saved.warning, None);
        assert_eq!(saved.tools[0].status, "notConfigured");
        let mut expected = current;
        expected["keyDir"] = serde_json::Value::Null;
        assert_eq!(serde_json::to_value(&saved.settings).unwrap(), expected);
        expected["futureOption"] = legacy["futureOption"].clone();
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored, expected);
        assert_eq!(get_config(&env).settings, saved.settings);
    }

    #[test]
    fn save_roundtrip_detects_existing_paths_without_execution() {
        let (root, env) = temp_env("platform-config-save");
        let key_dir = root.path().join("keys");
        std::fs::create_dir_all(&key_dir).expect("创建 keyDir");
        // 故意放一个“像密钥”的文件：检测逻辑不得读取/复制/报错。
        std::fs::write(key_dir.join("BCES01584.dkey"), b"super-secret-not-read")
            .expect("写入 dkey");

        let incoming = PlatformSupportSettings {
            raw_only: false,
            key_dir: Some(key_dir.display().to_string()),
            ps3_output_root: Some(root.path().display().to_string()),
            external_tools_enabled: true,
        };
        let dto = set_config(&env, &incoming).expect("合法路径应保存成功");
        assert_eq!(dto.settings, incoming, "保存应原样回传（仅 trim 路径）");
        assert!(dto.warning.is_none());

        let key_status = dto.tools.first().expect("keyDir 状态");
        assert_eq!(key_status.id, "keyDir");
        assert_eq!(key_status.status, "detected");
        assert!(key_status.exists && key_status.kind_matches);
        let serialized = serde_json::to_string(&dto).unwrap();
        assert!(!serialized.contains("BCES01584.dkey"));
        assert!(!serialized.contains("super-secret-not-read"));

        // 重新读取应与保存一致（持久化生效）。
        let reloaded = get_config(&env);
        assert_eq!(reloaded.settings, incoming);
    }

    #[test]
    fn save_rejects_invalid_paths_without_persisting() {
        let (_root, env) = temp_env("platform-config-invalid");
        let relative = PlatformSupportSettings {
            key_dir: Some("keys".to_string()),
            ..PlatformSupportSettings::default()
        };
        let error = set_config(&env, &relative).expect_err("相对路径必须拒绝");
        assert!(error.starts_with("[PLATFORM_INVALID]"), "{error}");

        let missing = PlatformSupportSettings {
            ps3_output_root: Some(
                env.blushift_root()
                    .expect("测试环境有 LOCALAPPDATA")
                    .join("nope")
                    .display()
                    .to_string(),
            ),
            ..PlatformSupportSettings::default()
        };
        let error = set_config(&env, &missing).expect_err("不存在的路径必须拒绝");
        assert!(error.starts_with("[PLATFORM_INVALID]"), "{error}");

        // 类型不匹配：keyDir 指向文件。
        let file = env
            .blushift_root()
            .expect("测试环境有 LOCALAPPDATA")
            .join("not-a-dir");
        std::fs::create_dir_all(file.parent().expect("父目录")).expect("创建父目录");
        std::fs::write(&file, b"x").expect("写入文件");
        let wrong_kind = PlatformSupportSettings {
            key_dir: Some(file.display().to_string()),
            ..PlatformSupportSettings::default()
        };
        let error = set_config(&env, &wrong_kind).expect_err("keyDir 必须是目录");
        assert!(error.contains("目录"), "{error}");

        // 失败不落盘：重新读取仍是默认值。
        let reloaded = get_config(&env);
        assert!(reloaded.settings.key_dir.is_none());
        assert!(reloaded.settings.ps3_output_root.is_none());
    }

    #[test]
    fn scan_path_validation_rejects_empty_relative_and_missing() {
        let (_root, env) = temp_env("platform-scan-invalid");
        let _ = env;
        let error = scan_user_path("   ").expect_err("空路径必须拒绝");
        assert_eq!(error.code(), "PLATFORM_INVALID");
        let error = scan_user_path("relative\\disc.iso").expect_err("相对路径必须拒绝");
        assert_eq!(error.code(), "PLATFORM_INVALID");
        let missing = env
            .blushift_root()
            .expect("测试环境有 LOCALAPPDATA")
            .join("missing.iso");
        let error = scan_user_path(&missing.display().to_string()).expect_err("不存在必须拒绝");
        assert_eq!(error.code(), "PLATFORM_INVALID");
    }

    #[test]
    fn corrupt_settings_file_falls_back_to_safe_defaults() {
        let (root, env) = temp_env("platform-config-corrupt");
        let path = expected_settings_path(root.path());
        std::fs::create_dir_all(path.parent().expect("父目录")).expect("创建设置目录");
        std::fs::write(&path, b"{not json").expect("写入损坏 JSON");
        let dto = get_config(&env);
        assert!(dto.settings.raw_only, "损坏回退后仍必须 rawOnly=true");
        assert!(!dto.settings.external_tools_enabled);
        assert!(
            dto.warning
                .as_deref()
                .unwrap_or("")
                .contains("PLATFORM_SETTINGS_CORRUPT"),
            "应返回损坏 warning：{:?}",
            dto.warning
        );
    }

    #[test]
    fn missing_raw_only_field_defaults_to_true() {
        // 旧/手写设置文件缺字段时，rawOnly 必须默认 true（而不是 bool::default()=false）。
        let (root, env) = temp_env("platform-config-missing-field");
        let path = expected_settings_path(root.path());
        std::fs::create_dir_all(path.parent().expect("父目录")).expect("创建设置目录");
        std::fs::write(&path, b"{}").expect("写入最小 JSON");
        let dto = get_config(&env);
        assert!(dto.settings.raw_only);
        assert!(!dto.settings.external_tools_enabled);
    }

    #[test]
    fn adapter_registry_exposes_all_platforms_and_placeholders_are_inert() {
        assert_eq!(
            adapter_for(PlatformKind::Ps3).map(|a| a.kind()),
            Some(PlatformKind::Ps3)
        );
        for kind in [PlatformKind::Saturn, PlatformKind::Xbox] {
            let adapter = adapter_for(kind).expect("占位适配器应注册");
            let error = adapter
                .scan(Path::new("Z:\\definitely-not-a-real-path"))
                .expect_err("占位平台不应扫描任何路径");
            assert_eq!(error.code(), "PLATFORM_UNSUPPORTED");
        }
        assert!(adapter_for(PlatformKind::Unknown).is_none());
        assert!(
            platform_catalog()
                .iter()
                .any(|entry| entry.platform == PlatformKind::Ps3)
        );
    }
}
