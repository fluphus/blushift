//! Unified Headless V2：Headless 自动抓取配置
//!（`%LOCALAPPDATA%\Blushift\headless-settings.json`）。
//!
//! 口径与 Linux Headless V2 一一对应（camelCase 字段）：
//! - 主开关 `enabled`、输出根 `outputDir`、并发 `maxConcurrent`（1..=4，FIFO 排队）、
//!   `startDelaySeconds`、`processExistingOnLaunch`；
//! - 视频：`videoEnabled`（旧名 `autoStartOnInsert`）、`allowedDiscKinds`、`mode`
//!   （`backup` / `mkv`）、`decrypt`（默认 `true`）、`mkvScope`（`all` / `main` / `smart`）、
//!   `minLengthSeconds`、`cacheMb`；
//! - 弹仓：`ejectOnComplete` / `ejectOnFailure`（取代旧三态 `failureEject`）；
//! - Audio CD：`cdEnabled`（旧名 `autoRipCd`）、`cdAudioMode`、`cdWholeImage`、
//!   `cdSplitTracks`、`cdAutoMetadata`、`cdEjectOnComplete`；
//! - 系统：`minFreeSpaceGb`（0 = 按盘型自动阈值；0..=10000）、`webhookUrl`、
//!   `closeToTray`、`startOnLogin`。
//!
//! 旧 `dryRun` 由 `--dry-run` 取代。读取旧配置时，`dryRun=true` 会关闭自动抓取。
//! 旧 Linux 专用字段会返回迁移提示。
//!
//! 向后兼容（反序列化期）：
//! - `autoStartOnInsert` → `videoEnabled`；`autoRipCd` → `cdEnabled`（serde alias）；
//! - 未设置 `ejectOnFailure` 时，旧 `failureEject=always` 迁移为 `true`，其余为 `false`。
//!
//! 容错口径：未知字段忽略；坏枚举/越界数值逐字段回退/钳制并返回可展示 warning，
//! 不让一个坏字段毁掉整份配置。写入使用同目录临时文件 + rename 原子替换。
//!
//! 路径跟随 [`ProbeEnv`]：`%LOCALAPPDATA%` 不可用时跟随便携布局 `<exe>\data`。
//!
//! 显式配置路径（`--config` / `BLUSHIFT_HEADLESS_CONFIG`）由统一
//! [`crate::headless_runner`] 通过 [`set_settings_path_override`] 注入：之后本进程内的
//! 状态读取、WebUI 设置卡与 Headless 触发决策都使用同一份 V2 配置（同一个解析器与
//! legacy 迁移逻辑），不会出现「CLI 读一份、守护线程读另一份」的割裂。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use blushift_core::headless::HEADLESS_SCHEMA_VERSION;
use serde::{Deserialize, Deserializer, Serialize, de::IgnoredAny};

use crate::deps::env::ProbeEnv;
use crate::disc::DiscKind;
use crate::makemkv::cli::{CLI_CACHE_MB_MAX, CLI_CACHE_MB_MIN};

/// 设置文件名（与 `webui-settings.json` 等分文件，互不影响）。
pub(crate) const SETTINGS_FILE_NAME: &str = "headless-settings.json";

/// 默认模式：整盘备份（`backup`）。
pub(crate) const DEFAULT_MODE: &str = "backup";
/// 默认 MKV 抓取范围：全部标题（`all`）。
pub(crate) const DEFAULT_MKV_SCOPE: &str = "all";
/// 默认插盘后延迟（秒）：给文件系统挂载/盘片稳定留时间。
pub(crate) const DEFAULT_START_DELAY_SECONDS: u32 = 8;
/// 默认最短标题时长（秒；V2 默认 120，与 Linux Headless V2 一致）。
pub(crate) const DEFAULT_MIN_LENGTH_SECONDS: u32 = 120;
/// 默认 `--cache`（MB）；与 MakeMKV 备份建议值一致。
pub(crate) const DEFAULT_CACHE_MB: u32 = 128;
/// 默认最大并发光驱数（1..=4；其余到期光驱 FIFO 排队）。
pub(crate) const DEFAULT_MAX_CONCURRENT: u32 = 1;
/// 最大并发光驱数上限。
pub(crate) const MAX_CONCURRENT: u32 = 4;
/// 延迟上限（秒）：用户误填极大值时仍能触发，不会永久等待。
pub(crate) const MAX_START_DELAY_SECONDS: u32 = 600;
/// 最小标题时长上限（秒）。
pub(crate) const MAX_MIN_LENGTH_SECONDS: u32 = 86_400;
/// 最小可用空间上限（GB）。
pub(crate) const MAX_MIN_FREE_SPACE_GB: u32 = 10_000;
/// 默认允许的盘类型：蓝光 / UHD 蓝光 / DVD（Audio CD 由 `cdEnabled` 单独控制，绝不混入此列表）。
pub(crate) const DEFAULT_ALLOWED_DISC_KINDS: [&str; 3] = ["bd", "uhd", "dvd"];
/// 默认 CD 音质档位：`perfect`（AccurateRip + CTDB 校验）。
pub(crate) const DEFAULT_CD_AUDIO_MODE: &str = "perfect";

// ─────────────────────────────────────────────────────────────────────────────
// 枚举（配置里存字符串；手工改坏时按字段回退，不因一个坏字段重建整个文件）
// ─────────────────────────────────────────────────────────────────────────────

/// 自动抓取模式：整盘备份（保留原盘结构）或 MKV（按 `mkvScope` 抓标题）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadlessMode {
    /// MakeMKV `backup`（整盘备份到输出目录）。
    Backup,
    /// MakeMKV `mkv`（按 `mkvScope` 抓取为 MKV）。
    Mkv,
}

impl HeadlessMode {
    /// 稳定字符串（设置文件 / IPC DTO 共用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::Mkv => "mkv",
        }
    }

    /// 解析设置/DTO 字符串（trim + 小写；只接受 `backup` / `mkv`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "backup" => Some(Self::Backup),
            "mkv" => Some(Self::Mkv),
            _ => None,
        }
    }
}

pub use blushift_core::headless::config::MkvScope;

/// CD 自动抓轨音质档位（`perfect` / `master`）。
///
/// **不做伪装**：`perfect` / `master` 源自光驱 PureRead 的两种校验档位；自动抓轨**不会写光驱
/// NV**（NV 写入需要 UAC helper + 用户显式确认，见「光驱工作区 → 驱动模式」）。这里把档位
/// 映射到既有 `CdRipRequestDto` 的读盘校验字段（[`cd_verify_preset`]），让无人值守抓轨取
/// 更稳妥的校验强度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CdAudioMode {
    /// 最高校验：AccurateRip + CTDB verify，更高的 paranoid/重复校验次数。
    Perfect,
    /// 单遍校验：AccurateRip（不额外依赖 CTDB 在线库），**不启用 `-Z` 多遍重复读**；
    /// 适合无法多遍重复读的 USB 光驱（真机 ASUS USB 读第 2 遍会 `CD_READ_STALL`）。
    Master,
}

impl CdAudioMode {
    /// 稳定字符串（设置文件 / IPC DTO 共用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Perfect => "perfect",
            Self::Master => "master",
        }
    }

    /// 解析设置/DTO 字符串（trim + 小写；只接受 `perfect` / `master`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "perfect" => Some(Self::Perfect),
            "master" => Some(Self::Master),
            _ => None,
        }
    }

    /// 中文标签（UI/日志用）。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Perfect => "Perfect（最高校验）",
            Self::Master => "Master（单遍校验）",
        }
    }
}

/// [`CdAudioMode`] 映射到既有 `CdRipRequestDto` 的读盘校验字段（纯数据；不访问设备）。
///
/// 字段来源（`CdRipRequestDto`）：`accurate_rip` / `ctdb` / `paranoia_level` /
/// `max_retries` / `repeat_rips` / `max_retry_rounds`；取值都在流水线允许范围内。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CdVerifyPreset {
    /// 是否做 AccurateRip 校验。
    pub accurate_rip: bool,
    /// 是否做 CTDB verify（联网查库；失败不阻断，仅 warning）。
    pub ctdb: bool,
    /// paranoid 级别（0..=3）。
    pub paranoia_level: u8,
    /// 单扇区最大重读次数（5..=50）。
    pub max_retries: u32,
    /// 整轨重复校验次数（`0` = 禁用 `-Z` 单遍读取，或 `2..=5`；`1` 非法）。
    pub repeat_rips: u8,
    /// 首轮失败后的整盘重抓轮数（0..=2）。
    pub max_retry_rounds: u8,
}

/// 把 CD 音质档位映射到既有抓轨校验字段（纯函数；单测覆盖）。
pub fn cd_verify_preset(mode: CdAudioMode) -> CdVerifyPreset {
    use crate::cd::pipeline::CD_MAX_RETRY_ROUNDS;
    use blushift_core::headless::config::CdAudioMode as CoreMode;
    let (preset, ctdb, max_retry_rounds) = match mode {
        CdAudioMode::Perfect => (CoreMode::Perfect.verify_params(), true, CD_MAX_RETRY_ROUNDS),
        CdAudioMode::Master => (CoreMode::Master.verify_params(), false, 0),
    };
    CdVerifyPreset {
        accurate_rip: true,
        ctdb,
        paranoia_level: preset.paranoia,
        max_retries: preset.max_retries,
        repeat_rips: preset.repeat_rips,
        max_retry_rounds,
    }
}

/// 允许自动处理的盘类型标识（配置里的小写 token）。
fn canonical_disc_kind_token(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "bd" | "bluray" | "blu_ray" | "blu-ray" => Some("bd"),
        "uhd" | "uhdbluray" | "uhd_blu_ray" | "uhd-blu-ray" => Some("uhd"),
        "dvd" => Some("dvd"),
        _ => None,
    }
}

/// 盘类型是否在允许列表里（纯函数；未知/非视频类型返回 `false`）。
///
/// 只映射 V2 支持的 BD / UHD / DVD；Audio CD、数据盘、空白介质一律不自动处理。
pub fn disc_kind_allowed(settings: &HeadlessSettings, kind: DiscKind) -> bool {
    let Some(token) = (match kind {
        DiscKind::BluRay => Some("bd"),
        DiscKind::UhdBluRay => Some("uhd"),
        DiscKind::Dvd => Some("dvd"),
        _ => None,
    }) else {
        return false;
    };
    settings
        .allowed_disc_kinds
        .iter()
        .filter_map(|value| canonical_disc_kind_token(value))
        .any(|allowed| allowed == token)
}

// ─────────────────────────────────────────────────────────────────────────────
// 设置模型
// ─────────────────────────────────────────────────────────────────────────────

/// `headless-settings.json` 的内容（camelCase；未知字段忽略，缺省字段用默认值）。
///
/// `mode` / `mkvScope` / `cdAudioMode` 存字符串而不是枚举：手工改坏时按字段回退
/// （见 [`normalize`]）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessSettings {
    /// 是否启用 Headless 自动抓取（总开关；默认 `false`）。
    #[serde(default)]
    pub enabled: bool,
    /// 输出目录绝对路径（空串 = 未设置；触发真实任务时拒绝）。
    #[serde(default)]
    pub output_dir: String,
    /// 最大并发抓取/备份光驱数（默认 1；钳制 1..=4）；其余到期光驱 FIFO 排队。
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,
    /// 插盘后延迟启动秒数（默认 8；钳制 0..=600）。
    #[serde(default = "default_start_delay_seconds")]
    pub start_delay_seconds: u32,
    /// 应用启动时处理已放入的光驱（默认 `false`：首轮只做基线，不自动抓）。
    #[serde(default)]
    pub process_existing_on_launch: bool,
    /// 匿名设备键或平台槽位 → 本光驱的策略。缺省沿用全局设置。
    #[serde(default)]
    pub drive_policies: BTreeMap<String, String>,
    /// 视频盘自动开始开关（默认 `true`；旧名 `autoStartOnInsert`）。
    #[serde(default = "default_true", alias = "autoStartOnInsert")]
    pub video_enabled: bool,
    /// 允许自动处理的视频盘类型（`bd` / `uhd` / `dvd`；默认三者全开）。
    #[serde(default = "default_allowed_disc_kinds")]
    pub allowed_disc_kinds: Vec<String>,
    /// 抓取模式字符串（`backup` / `mkv`；默认 `backup`）。
    #[serde(default = "default_mode")]
    pub mode: String,
    /// MakeMKV `backup` 是否解密（默认 `true`；参数 `--decrypt` 位于动词之前）。
    #[serde(default = "default_true")]
    pub decrypt: bool,
    /// MKV 抓取范围字符串（`all` / `main` / `smart`；默认 `all`）。
    #[serde(default = "default_mkv_scope")]
    pub mkv_scope: String,
    /// MKV 模式 `--minlength` 秒（默认 120；钳制 0..=86400）。
    #[serde(default = "default_min_length_seconds")]
    pub min_length_seconds: u32,
    /// `--cache` MB（默认 128；钳制 1..=4096）。
    #[serde(default = "default_cache_mb")]
    pub cache_mb: u32,
    /// 成功后是否自动弹仓（默认 `true`）。
    #[serde(default = "default_true")]
    pub eject_on_complete: bool,
    /// 失败/取消后是否弹仓（默认 `false`）。
    #[serde(default)]
    pub eject_on_failure: bool,
    /// 旧三态 `failureEject`（仅反序列化兼容；`always` → `ejectOnFailure=true`；
    /// 迁移后不再序列化）。
    #[serde(default, skip_serializing, rename = "failureEject")]
    pub legacy_failure_eject: Option<String>,
    /// Audio CD 自动抓轨开关（默认 `false`；旧名 `autoRipCd`）。
    #[serde(default, alias = "autoRipCd")]
    pub cd_enabled: bool,
    /// CD 音质档位字符串（`perfect` / `master`；默认 `perfect`）。
    #[serde(default = "default_cd_audio_mode")]
    pub cd_audio_mode: String,
    /// CD 是否输出整轨 FLAC + 外部 CUE（默认 `true`，与 CD 抓轨页默认一致）。
    #[serde(default = "default_true")]
    pub cd_whole_image: bool,
    /// CD 是否另导出分轨 FLAC（默认 `false`，与 CD 抓轨页默认一致）。
    #[serde(default)]
    pub cd_split_tracks: bool,
    /// CD 抓轨前是否做 MusicBrainz DiscID 元数据查询（默认 `true`；非阻塞、失败降级）。
    #[serde(default = "default_true")]
    pub cd_auto_metadata: bool,
    /// CD 成功后是否自动弹仓（默认 `true`）。
    #[serde(default = "default_true")]
    pub cd_eject_on_complete: bool,
    /// 最小可用磁盘 GB（0 = 按盘型自动阈值；钳制 0..=10000）。
    #[serde(default)]
    pub min_free_space_gb: u32,
    /// 可选 Webhook URL（`http://` 或 `https://`；空 = 不通知）。
    #[serde(default)]
    pub webhook_url: String,
    /// 关闭主窗口时最小化到托盘（默认 `false`；托盘菜单「显示主窗口 / 退出」）。
    #[serde(default)]
    pub close_to_tray: bool,
    /// 开机自启（Windows HKCU Run；默认 `false`；`--autostart` 启动时隐藏主窗口）。
    #[serde(default)]
    pub start_on_login: bool,
}

fn default_true() -> bool {
    true
}

fn default_mode() -> String {
    DEFAULT_MODE.to_string()
}

fn default_mkv_scope() -> String {
    DEFAULT_MKV_SCOPE.to_string()
}

fn default_start_delay_seconds() -> u32 {
    DEFAULT_START_DELAY_SECONDS
}

fn default_min_length_seconds() -> u32 {
    DEFAULT_MIN_LENGTH_SECONDS
}

fn default_cache_mb() -> u32 {
    DEFAULT_CACHE_MB
}

fn default_max_concurrent() -> u32 {
    DEFAULT_MAX_CONCURRENT
}

fn default_allowed_disc_kinds() -> Vec<String> {
    DEFAULT_ALLOWED_DISC_KINDS
        .iter()
        .map(|token| (*token).to_string())
        .collect()
}

fn default_cd_audio_mode() -> String {
    DEFAULT_CD_AUDIO_MODE.to_string()
}

impl Default for HeadlessSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            output_dir: String::new(),
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            start_delay_seconds: DEFAULT_START_DELAY_SECONDS,
            process_existing_on_launch: false,
            drive_policies: BTreeMap::new(),
            video_enabled: true,
            allowed_disc_kinds: default_allowed_disc_kinds(),
            mode: default_mode(),
            decrypt: true,
            mkv_scope: default_mkv_scope(),
            min_length_seconds: DEFAULT_MIN_LENGTH_SECONDS,
            cache_mb: DEFAULT_CACHE_MB,
            eject_on_complete: true,
            eject_on_failure: false,
            legacy_failure_eject: None,
            cd_enabled: false,
            cd_audio_mode: default_cd_audio_mode(),
            cd_whole_image: true,
            cd_split_tracks: false,
            cd_auto_metadata: true,
            cd_eject_on_complete: true,
            min_free_space_gb: 0,
            webhook_url: String::new(),
            close_to_tray: false,
            start_on_login: false,
        }
    }
}

impl HeadlessSettings {
    /// 解析后的模式（[`normalize`] 保证落盘/内存中为合法值；兜底 `backup`）。
    pub fn mode(&self) -> HeadlessMode {
        HeadlessMode::parse(&self.mode).unwrap_or(HeadlessMode::Backup)
    }

    /// 解析后的 MKV 抓取范围（[`normalize`] 保证合法值；兜底 `all`）。
    pub fn mkv_scope(&self) -> MkvScope {
        MkvScope::parse(&self.mkv_scope).unwrap_or(MkvScope::All)
    }

    /// 解析后的 CD 音质档位（[`normalize`] 保证合法值；兜底 `perfect`）。
    pub fn cd_audio_mode(&self) -> CdAudioMode {
        CdAudioMode::parse(&self.cd_audio_mode).unwrap_or(CdAudioMode::Perfect)
    }

    /// 输出目录（trim 后为空 → `None`）。
    pub fn output_path(&self) -> Option<PathBuf> {
        let trimmed = self.output_dir.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    }

    /// 生效的最大并发（即使绕过 `normalize` 也强制钳制到 1..=4）。
    pub fn effective_max_concurrent(&self) -> u32 {
        self.max_concurrent.clamp(1, MAX_CONCURRENT)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Webhook URL 校验
// ─────────────────────────────────────────────────────────────────────────────

/// 校验 Webhook URL（委托 [`blushift_core::headless::webhook::validate_webhook_url`]）：
/// 空 → `Ok(None)`；必须是 `http://` / `https://` 且有主机名，且不含空白/控制字符。
/// 返回 trim 后的 URL（GUI/WebUI/CLI/Linux daemon 同一规则）。
pub(crate) fn validate_webhook_url(raw: &str) -> Result<Option<String>, String> {
    blushift_core::headless::webhook::validate_webhook_url(raw)
        .map_err(|_| "webhookUrl 必须是包含主机名且无空白或控制字符的 http(s) URL".to_string())
}

// ─────────────────────────────────────────────────────────────────────────────
// 规范化 / 读写
// ─────────────────────────────────────────────────────────────────────────────

/// 读取结果：设置 + 实际路径 + 非致命警告（损坏回退/字段修复/写盘失败）。
#[derive(Debug, Clone)]
pub struct LoadedSettings {
    pub settings: HeadlessSettings,
    pub path: PathBuf,
    pub warning: Option<String>,
}

/// 设置文件路径：`%LOCALAPPDATA%\Blushift\headless-settings.json`；不可用时跟随便携布局。
///
/// 若统一入口（`serve` / `daemon` / 桌面 `--headless`）用 `--config` 或
/// `BLUSHIFT_HEADLESS_CONFIG` 指定了显式路径，则返回该路径（见
/// [`set_settings_path_override`]）。
#[cfg(test)]
fn settings_path(env: &ProbeEnv) -> PathBuf {
    let override_path = settings_path_override();
    resolve_settings_path(env, override_path.as_deref())
}

/// 标准（未覆盖）设置文件路径（纯函数；单测覆盖）。
fn standard_settings_path(env: &ProbeEnv) -> PathBuf {
    match env.blushift_root() {
        Some(root) => root.join(SETTINGS_FILE_NAME),
        None => env.portable_data_dir().join(SETTINGS_FILE_NAME),
    }
}

/// 显式覆盖优先，否则标准路径（纯函数；不读全局状态，便于单测）。
fn resolve_settings_path(env: &ProbeEnv, override_path: Option<&Path>) -> PathBuf {
    match override_path {
        Some(path) => path.to_path_buf(),
        None => standard_settings_path(env),
    }
}

/// 进程级显式配置路径覆盖（`--config` / `BLUSHIFT_HEADLESS_CONFIG`）。
fn path_override_slot() -> &'static Mutex<Option<PathBuf>> {
    static PATH_OVERRIDE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    PATH_OVERRIDE.get_or_init(|| Mutex::new(None))
}

/// 设置/清除显式配置路径覆盖（`None` = 恢复标准路径）。
///
/// 由统一入口在启动时调用一次；之后同进程内所有 Headless 设置读取/保存都走该路径。
pub fn set_settings_path_override(path: Option<PathBuf>) {
    let mut guard = path_override_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = path;
}

/// 当前显式配置路径覆盖（无则 `None`）。
pub fn settings_path_override() -> Option<PathBuf> {
    path_override_slot()
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

/// 显式配置错误（统一入口据此映射退出码 3 与结构化 JSON）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigError {
    /// 稳定错误码（`HEADLESS_CONFIG_IO` / `HEADLESS_CONFIG_PARSE` / `HEADLESS_CONFIG_INVALID`）。
    pub code: &'static str,
    /// 人类可读说明（以 `[CODE]` 开头，便于 CLI 统一解析）。
    pub message: String,
}

impl ConfigError {
    fn io(path: &Path, error: &std::io::Error) -> Self {
        let reason = if error.kind() == std::io::ErrorKind::NotFound {
            "配置文件不存在".to_string()
        } else {
            format!("无法读取配置文件：{error}")
        };
        Self {
            code: "HEADLESS_CONFIG_IO",
            message: format!("[HEADLESS_CONFIG_IO] {reason}（{}）", path.display()),
        }
    }

    fn parse(path: &Path, error: &serde_json::Error) -> Self {
        // Serde 的类型错误可能包含原始字段内容。仅报告类型/结构与位置。
        let detail = if error.is_data() {
            format!(
                "需要 JSON 对象，字段类型须正确且已知字段不能重复（第 {} 行，第 {} 列）",
                error.line(),
                error.column()
            )
        } else {
            error.to_string()
        };
        Self {
            code: "HEADLESS_CONFIG_PARSE",
            message: format!(
                "[HEADLESS_CONFIG_PARSE] 配置不是合法的 Headless V2 JSON（{}）：{detail}",
                path.display()
            ),
        }
    }

    fn invalid(path: &Path, warning: &str) -> Self {
        Self {
            code: "HEADLESS_CONFIG_INVALID",
            message: format!(
                "[HEADLESS_CONFIG_INVALID] 配置文件字段非法（{}）：{warning}",
                path.display()
            ),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsFile {
    #[serde(default, alias = "version", deserialize_with = "deserialize_present")]
    schema_version: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_present")]
    dry_run: Option<bool>,
    // 区分缺省与显式 false，避免旧 failureEject 覆盖新的设置。
    #[serde(default, deserialize_with = "deserialize_present")]
    eject_on_failure: Option<bool>,
    #[serde(flatten)]
    settings: HeadlessSettings,
    #[serde(flatten)]
    extra: BTreeMap<String, IgnoredAny>,
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

struct ParsedSettings {
    settings: HeadlessSettings,
    warnings: Vec<String>,
    needs_repair: bool,
}

fn parse_settings(bytes: &[u8], path: &Path) -> Result<ParsedSettings, ConfigError> {
    let document: SettingsFile =
        serde_json::from_slice(bytes).map_err(|error| ConfigError::parse(path, &error))?;
    if let Some(version) = document.schema_version
        && version != HEADLESS_SCHEMA_VERSION
    {
        return Err(ConfigError::invalid(
            path,
            &format!(
                "schemaVersion={version} 不受支持，请使用 Headless V{HEADLESS_SCHEMA_VERSION} 配置"
            ),
        ));
    }

    let mut settings = document.settings;
    // 忽略一条损坏的 observe 规则可能误启自动抓取。保留原文件并安全禁用。
    super::policy::normalize_policies(&mut settings.drive_policies)
        .map_err(|message| ConfigError::invalid(path, message))?;
    let mut warnings = Vec::new();
    for (field, alternative) in [
        (
            "pollIntervalMs",
            "轮询间隔由服务决定。插盘后的启动延迟可用 startDelaySeconds 配置",
        ),
        (
            "cdOffset",
            "自动抓轨按光驱解析读偏移。手动 cd rip 可在请求中使用 offsetOverride",
        ),
        ("makemkvPath", "请使用环境变量 BLUSHIFT_MAKEMKV_EXE"),
        ("cyanripPath", "请使用环境变量 BLUSHIFT_CYANRIP_PATH"),
        ("flacPath", "请使用环境变量 BLUSHIFT_FLAC_PATH"),
        ("logFile", "请使用 daemon 或 serve 的 --log-file"),
        (
            "drivePerformanceMode",
            "Headless 无此配置项，请在光驱工作区设置设备模式",
        ),
    ] {
        if document.extra.contains_key(field) {
            warnings.push(format!(
                "[HEADLESS_CONFIG_DEPRECATED] {field} 已忽略。{alternative}"
            ));
        }
    }

    let legacy_eject = settings.legacy_failure_eject.take();
    settings.eject_on_failure = document.eject_on_failure.unwrap_or_else(|| {
        legacy_eject
            .as_deref()
            .is_some_and(|raw| raw.trim().eq_ignore_ascii_case("always"))
    });
    if legacy_eject.is_some() {
        warnings.push(format!(
            "[HEADLESS_CONFIG_DEPRECATED] 旧字段 failureEject 已弃用。请改用 ejectOnFailure（规范化结果为 {}）",
            settings.eject_on_failure
        ));
    }

    let disable = document.dry_run == Some(true) && settings.enabled;
    if let Some(dry_run) = document.dry_run {
        let note = if disable {
            "为避免自动真实抓取，规范化结果为 enabled=false。"
        } else {
            ""
        };
        warnings.push(format!(
            "[HEADLESS_DRYRUN_REMOVED] 旧配置 dryRun={dry_run} 已移除。{note}请使用 daemon 或 serve 的 --dry-run。"
        ));
    }
    if disable {
        settings.enabled = false;
    }

    let normalized_warnings = normalize(&mut settings);
    let needs_repair = legacy_eject.is_some() || disable || !normalized_warnings.is_empty();
    warnings.extend(normalized_warnings);
    Ok(ParsedSettings {
        settings,
        warnings,
        needs_repair,
    })
}

/// 严格读取显式配置文件（`--config` / `BLUSHIFT_HEADLESS_CONFIG`），只在内存中规范化。
pub(crate) fn load_settings_strict(path: &Path) -> Result<LoadedSettings, ConfigError> {
    let bytes = std::fs::read(path).map_err(|error| ConfigError::io(path, &error))?;
    parse_settings_strict(&bytes, path)
}

/// 标准输入和显式路径共用的只读解析入口。
pub(crate) fn parse_settings_strict(
    bytes: &[u8],
    path: &Path,
) -> Result<LoadedSettings, ConfigError> {
    let ParsedSettings {
        settings, warnings, ..
    } = parse_settings(bytes, path)?;
    if settings.cd_enabled && !settings.cd_whole_image && !settings.cd_split_tracks {
        return Err(ConfigError::invalid(
            path,
            "cdEnabled=true 但 cdWholeImage/cdSplitTracks 都为 false（至少选择一种输出格式）",
        ));
    }
    Ok(LoadedSettings {
        settings,
        path: path.to_path_buf(),
        warning: (!warnings.is_empty()).then(|| warnings.join("；")),
    })
}

/// 用标准配置的容错与修复策略读取指定路径的设置。
///
/// 与标准路径共用完全相同的 V2 解析器、字段规范化与 legacy 迁移；文件不存在时按标准
/// 首次读取行为落盘安全默认值（调用方通常已先用 [`load_settings_strict`] 拒绝缺文件）。
pub fn load_settings_from_path(path: &Path) -> LoadedSettings {
    let _guard = settings_lock();
    load_settings_locked(path, true)
}

/// 设置文件读写串行锁（进程内；命令很少，避免并发读到半截文件）。
fn settings_lock() -> MutexGuard<'static, ()> {
    static SETTINGS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    SETTINGS_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 清洗从磁盘读到的设置，返回非致命警告列表（数值钳制/枚举/URL 规范化）。
fn normalize(settings: &mut HeadlessSettings) -> Vec<String> {
    let mut warnings = Vec::new();

    if let Some(mode) = HeadlessMode::parse(&settings.mode) {
        settings.mode = mode.as_str().to_string();
    } else {
        warnings.push(format!(
            "[HEADLESS_SETTINGS_INVALID] mode {:?} 非法（只接受 backup / mkv），已回退 {DEFAULT_MODE}",
            settings.mode
        ));
        settings.mode = DEFAULT_MODE.to_string();
    }
    if let Some(scope) = MkvScope::parse(&settings.mkv_scope) {
        settings.mkv_scope = scope.as_str().to_string();
    } else {
        warnings.push(format!(
            "[HEADLESS_SETTINGS_INVALID] mkvScope {:?} 非法（只接受 all / main / smart），已回退 {DEFAULT_MKV_SCOPE}",
            settings.mkv_scope
        ));
        settings.mkv_scope = DEFAULT_MKV_SCOPE.to_string();
    }
    if let Some(mode) = CdAudioMode::parse(&settings.cd_audio_mode) {
        settings.cd_audio_mode = mode.as_str().to_string();
    } else {
        warnings.push(format!(
            "[HEADLESS_SETTINGS_INVALID] cdAudioMode {:?} 非法（只接受 perfect / master），已回退 {DEFAULT_CD_AUDIO_MODE}",
            settings.cd_audio_mode
        ));
        settings.cd_audio_mode = DEFAULT_CD_AUDIO_MODE.to_string();
    }
    if !(1..=MAX_CONCURRENT).contains(&settings.max_concurrent) {
        let clamped = settings.max_concurrent.clamp(1, MAX_CONCURRENT);
        warnings.push(format!(
            "[HEADLESS_SETTINGS_INVALID] maxConcurrent {} 不在 1–{MAX_CONCURRENT} 范围，已钳制为 {clamped}",
            settings.max_concurrent
        ));
        settings.max_concurrent = clamped;
    }
    if settings.start_delay_seconds > MAX_START_DELAY_SECONDS {
        warnings.push(format!(
            "[HEADLESS_SETTINGS_INVALID] startDelaySeconds {} 超出上限，已钳制为 {MAX_START_DELAY_SECONDS}",
            settings.start_delay_seconds
        ));
        settings.start_delay_seconds = MAX_START_DELAY_SECONDS;
    }
    if settings.min_length_seconds > MAX_MIN_LENGTH_SECONDS {
        warnings.push(format!(
            "[HEADLESS_SETTINGS_INVALID] minLengthSeconds {} 超出上限，已钳制为 {MAX_MIN_LENGTH_SECONDS}",
            settings.min_length_seconds
        ));
        settings.min_length_seconds = MAX_MIN_LENGTH_SECONDS;
    }
    if !(CLI_CACHE_MB_MIN..=CLI_CACHE_MB_MAX).contains(&settings.cache_mb) {
        let clamped = settings.cache_mb.clamp(CLI_CACHE_MB_MIN, CLI_CACHE_MB_MAX);
        warnings.push(format!(
            "[HEADLESS_SETTINGS_INVALID] cacheMb {} 不在 {CLI_CACHE_MB_MIN}–{CLI_CACHE_MB_MAX} 范围，已钳制为 {clamped}",
            settings.cache_mb
        ));
        settings.cache_mb = clamped;
    }
    if settings.min_free_space_gb > MAX_MIN_FREE_SPACE_GB {
        warnings.push(format!(
            "[HEADLESS_SETTINGS_INVALID] minFreeSpaceGb {} 超出上限，已钳制为 {MAX_MIN_FREE_SPACE_GB}",
            settings.min_free_space_gb
        ));
        settings.min_free_space_gb = MAX_MIN_FREE_SPACE_GB;
    }
    settings.output_dir = settings.output_dir.trim().to_string();
    if !settings.output_dir.is_empty() && !Path::new(&settings.output_dir).is_absolute() {
        warnings.push(format!(
            "[HEADLESS_SETTINGS_INVALID] outputDir 不是绝对路径（{:?}），已忽略。请使用本机绝对路径，真实任务需要输出目录",
            settings.output_dir
        ));
        settings.output_dir.clear();
    }

    let mut canonical: Vec<String> = Vec::new();
    let mut invalid: Vec<String> = Vec::new();
    for raw in &settings.allowed_disc_kinds {
        match canonical_disc_kind_token(raw) {
            Some(token) => {
                if !canonical.iter().any(|existing| existing == token) {
                    canonical.push(token.to_string());
                }
            }
            None => invalid.push(raw.clone()),
        }
    }
    if !invalid.is_empty() {
        warnings.push(format!(
            "[HEADLESS_SETTINGS_INVALID] allowedDiscKinds 含非法值 {invalid:?}（只接受 bd / uhd / dvd），已忽略"
        ));
    }
    settings.allowed_disc_kinds = canonical;

    match validate_webhook_url(&settings.webhook_url) {
        Ok(Some(url)) => settings.webhook_url = url,
        Ok(None) => settings.webhook_url = String::new(),
        Err(message) => {
            warnings.push(format!(
                "[HEADLESS_SETTINGS_INVALID] {message}。规范化结果为空（不发送 Webhook）"
            ));
            settings.webhook_url = String::new();
        }
    }
    warnings
}

/// 读取设置：首次读取落盘默认值；读取或解析失败时保留原文件，以安全默认值运行并返回 warning。
///
/// 公开给桌面 shell（启动时读取 closeToTray/startOnLogin 等初始化托盘）与 WebUI；
/// 保存仍必须走 [`crate::headless_daemon::headless_settings_set`]，以触发 host hook。
pub fn load_settings(env: &ProbeEnv) -> LoadedSettings {
    load_settings_with_policy(env, true)
}

pub(crate) fn read_settings(env: &ProbeEnv) -> LoadedSettings {
    load_settings_with_policy(env, false)
}

fn load_settings_with_policy(env: &ProbeEnv, persist: bool) -> LoadedSettings {
    let _guard = settings_lock();
    match settings_path_override() {
        Some(path) => reload_explicit_settings(&path),
        None => load_settings_locked(&standard_settings_path(env), persist),
    }
}

fn reload_explicit_settings(path: &Path) -> LoadedSettings {
    load_settings_strict(path).unwrap_or_else(|error| LoadedSettings {
        settings: HeadlessSettings::default(),
        path: path.to_path_buf(),
        warning: Some(format!("{}。本次禁用自动抓取。", error.message)),
    })
}

fn load_settings_locked(path: &Path, persist: bool) -> LoadedSettings {
    // Initialization and migration use the same lock as edits. Status reads
    // never open a lock file or create the data directory.
    let writer = persist.then(|| writer_lock(path));
    let mut warnings: Vec<String> = Vec::new();
    let mut needs_repair = false;
    let mut missing = false;
    let settings = match std::fs::read(path) {
        Ok(bytes) => match parse_settings(&bytes, path) {
            Ok(parsed) => {
                needs_repair = parsed.needs_repair;
                warnings = parsed.warnings;
                parsed.settings
            }
            Err(error) => {
                let code = if error.code == "HEADLESS_CONFIG_PARSE" {
                    "HEADLESS_SETTINGS_CORRUPT"
                } else {
                    "HEADLESS_SETTINGS_UNAVAILABLE"
                };
                warnings.push(format!(
                    "[{code}] {}。原文件已保留，本次禁用自动抓取",
                    error.message
                ));
                HeadlessSettings::default()
            }
        },
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && std::fs::symlink_metadata(path)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            missing = true;
            HeadlessSettings::default()
        }
        Err(error) => {
            warnings.push(format!(
                "[HEADLESS_SETTINGS_UNAVAILABLE] 读取设置文件失败（{}）：{error}。原路径已保留，本次禁用自动抓取",
                path.display()
            ));
            HeadlessSettings::default()
        }
    };

    if let Some(Err(error)) = &writer {
        if missing || needs_repair {
            warnings.push(error.clone());
        }
    } else if persist && needs_repair {
        // 只对成功解析后的字段规范化和旧字段迁移写回。
        if let Err(error) = save_settings_locked(path, &settings) {
            warnings.push(format!("设置文件修复失败：{error}"));
        }
    } else if persist && missing {
        // 首次读取：立即落盘，保证设置/安全默认值在重启后稳定。
        if let Err(error) = save_settings_locked(path, &settings) {
            warnings.push(format!("设置文件首次写入失败：{error}"));
        }
    }

    LoadedSettings {
        settings,
        path: path.to_path_buf(),
        warning: (!warnings.is_empty()).then(|| warnings.join("；")),
    }
}

pub(super) fn settings_revision(settings: &HeadlessSettings) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(settings).expect("headless settings are serializable");
    crate::hash_manifest::hex_lower(&Sha256::digest(bytes))
}

const SETTINGS_CONFLICT: &str =
    "[HEADLESS_SETTINGS_CONFLICT] 设置已在别处更改或正在保存，请重新载入。";

/// Lock a stable sibling, since replacing the JSON changes its file identity.
/// The OS releases the lock even if a writer exits before the rename.
fn writer_lock(path: &Path) -> Result<std::fs::File, String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "[HEADLESS_SETTINGS_UNAVAILABLE] 无法创建设置目录（{}）：{error}",
                parent.display()
            )
        })?;
    }
    let mut name = path
        .file_name()
        .ok_or("[HEADLESS_SETTINGS_UNAVAILABLE] 无效的设置文件名")?
        .to_owned();
    name.push(".lock");
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(path.with_file_name(name))
        .map_err(|error| format!("[HEADLESS_SETTINGS_UNAVAILABLE] 无法打开设置写入锁：{error}"))?;
    lock.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => SETTINGS_CONFLICT.to_owned(),
        std::fs::TryLockError::Error(error) => {
            format!("[HEADLESS_SETTINGS_UNAVAILABLE] 无法锁定设置：{error}")
        }
    })?;
    Ok(lock)
}

/// 原子写入设置（同目录临时文件 + rename；失败不留下半截 JSON）。
fn save_settings_locked(path: &Path, settings: &HeadlessSettings) -> Result<(), String> {
    let mut json = serde_json::to_string_pretty(settings)
        .map_err(|error| format!("[HEADLESS_SETTINGS_UNAVAILABLE] 设置序列化失败：{error}"))?;
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{SETTINGS_FILE_NAME}.tmp-{}",
        crate::deps::manifest::unique_suffix()
    ));
    let write = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut stream = options.open(&tmp)?;
        stream.write_all(json.as_bytes())?;
        stream.sync_all()?;
        drop(stream);
        std::fs::rename(&tmp, path)
    })();
    match write {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(format!(
                "[HEADLESS_SETTINGS_UNAVAILABLE] 写入设置文件失败（{}）：{error}",
                path.display()
            ))
        }
    }
}

/// 保存用户提交的完整设置（整体替换）。
///
/// 校验（失败 `[HEADLESS_INVALID]`）：
/// - `mode` / `mkvScope` / `cdAudioMode` 必须是已知值；
/// - 非空 `outputDir` 必须是绝对路径；
/// - 非空 `webhookUrl` 必须是 `http://` / `https://` 且无空白/控制字符；
/// - `cdEnabled=true` 时整轨/分轨至少选一个。
///
/// 空 `outputDir` 允许保存（用户可只保存 `closeToTray` / `startOnLogin`）；但
/// `enabled=true` 时会在返回 `warning` 里提示触发任务会被拒绝。数值越界按字段钳制。
pub(super) fn save_settings_checked(
    env: &ProbeEnv,
    incoming: &HeadlessSettings,
    expected_revision: Option<&str>,
    preserve_policies: bool,
) -> Result<(HeadlessSettings, LoadedSettings), String> {
    let mut settings = incoming.clone();
    super::policy::normalize_policies(&mut settings.drive_policies)
        .map_err(|message| format!("[HEADLESS_INVALID] {message}"))?;
    settings.legacy_failure_eject = None;
    settings.mode = HeadlessMode::parse(&settings.mode)
        .ok_or_else(|| {
            format!(
                "[HEADLESS_INVALID] mode 只接受 backup / mkv（收到 {:?}）",
                settings.mode
            )
        })?
        .as_str()
        .to_string();
    settings.mkv_scope = MkvScope::parse(&settings.mkv_scope)
        .ok_or_else(|| {
            format!(
                "[HEADLESS_INVALID] mkvScope 只接受 all / main / smart（收到 {:?}）",
                settings.mkv_scope
            )
        })?
        .as_str()
        .to_string();
    settings.cd_audio_mode = CdAudioMode::parse(&settings.cd_audio_mode)
        .ok_or_else(|| {
            format!(
                "[HEADLESS_INVALID] cdAudioMode 只接受 perfect / master（收到 {:?}）",
                settings.cd_audio_mode
            )
        })?
        .as_str()
        .to_string();
    if settings.cd_enabled && !settings.cd_whole_image && !settings.cd_split_tracks {
        return Err(
            "[HEADLESS_INVALID] 开启 CD 自动抓轨时至少要选择一种输出格式（整轨 FLAC 或分轨 FLAC）"
                .to_string(),
        );
    }
    settings.output_dir = settings.output_dir.trim().to_string();
    if !settings.output_dir.is_empty() && !Path::new(&settings.output_dir).is_absolute() {
        return Err(format!(
            "[HEADLESS_INVALID] outputDir 必须是绝对路径（收到 {:?}）；可在卡片里点「选择目录」",
            settings.output_dir
        ));
    }
    match validate_webhook_url(&settings.webhook_url) {
        Ok(Some(url)) => settings.webhook_url = url,
        Ok(None) => settings.webhook_url = String::new(),
        Err(message) => {
            return Err(format!("[HEADLESS_INVALID] {message}"));
        }
    }
    let mut warnings = normalize(&mut settings);
    if settings.enabled && settings.output_dir.is_empty() {
        warnings.push(
            "enabled=true 但 outputDir 为空：触发自动任务时会被拒绝（[HEADLESS_OUTPUT_MISSING]）"
                .to_string(),
        );
    }
    let _guard = settings_lock();
    let explicit = settings_path_override();
    let path = resolve_settings_path(env, explicit.as_deref());
    let _writer = writer_lock(&path)?;
    let previous = if explicit.is_some() {
        reload_explicit_settings(&path)
    } else {
        load_settings_locked(&path, false)
    }
    .settings;
    if expected_revision.is_some_and(|revision| revision != settings_revision(&previous)) {
        return Err(SETTINGS_CONFLICT.into());
    }
    if preserve_policies {
        settings.drive_policies.clone_from(&previous.drive_policies);
    }
    save_settings_locked(&path, &settings)?;
    Ok((previous, LoadedSettings {
        settings,
        path,
        warning: (!warnings.is_empty()).then(|| warnings.join("；")),
    }))
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（全部使用临时 `ProbeEnv`；不访问真实用户目录/光驱）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless_daemon::test_support::TempDir;

    fn save_settings(
        env: &ProbeEnv,
        incoming: &HeadlessSettings,
    ) -> Result<LoadedSettings, String> {
        save_settings_checked(env, incoming, None, false).map(|(_, saved)| saved)
    }

    #[test]
    fn stale_settings_and_competing_writers_cannot_erase_per_drive_rules() {
        let (_root, env) = temp_env("headless-compare-and-write");
        let initial = read_settings(&env);
        let revision = settings_revision(&initial.settings);
        let mut edited = initial.settings.clone();
        edited
            .drive_policies
            .insert("slot:sr0".into(), "observe".into());
        let (_, saved) = save_settings_checked(&env, &edited, Some(&revision), false).unwrap();
        assert_ne!(revision, settings_revision(&saved.settings));
        let conflict = save_settings_checked(&env, &initial.settings, Some(&revision), false);
        assert!(conflict.is_err_and(|error| error.contains("HEADLESS_SETTINGS_CONFLICT")));
        let writer = writer_lock(&saved.path).unwrap();
        assert!(
            save_settings(&env, &initial.settings)
                .is_err_and(|error| error.contains("HEADLESS_SETTINGS_CONFLICT"))
        );
        assert_eq!(read_settings(&env).settings, edited);
        drop(writer);
        let (_, legacy) = save_settings_checked(&env, &initial.settings, None, true).unwrap();
        assert_eq!(legacy.settings.drive_policies["slot:sr0"], "observe");
    }

    fn temp_env(label: &str) -> (TempDir, ProbeEnv) {
        let root = TempDir::new(label);
        let env = ProbeEnv::for_test(root.path());
        (root, env)
    }

    fn expected_path(root: &Path) -> PathBuf {
        root.join("local").join("Blushift").join(SETTINGS_FILE_NAME)
    }

    #[test]
    fn read_only_settings_neither_initialize_nor_migrate_on_disk() {
        let (root, env) = temp_env("headless-settings-preview");
        let path = expected_path(root.path());
        let preview = read_settings(&env);
        assert_eq!(preview.path, path);
        assert!(!preview.settings.enabled);
        assert!(!path.exists());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let legacy = br#"{ "enabled": true, "dryRun": true, "cacheMb": 99999 }"#;
        std::fs::write(&path, legacy).unwrap();
        let preview = read_settings(&env);
        assert!(!preview.settings.enabled);
        assert!(preview.warning.as_deref().unwrap().contains("dryRun"));
        assert_eq!(std::fs::read(&path).unwrap(), legacy);
        let loaded = load_settings(&env);
        assert_eq!(preview.settings, loaded.settings);
        assert_ne!(std::fs::read(&path).unwrap(), legacy);
    }

    #[test]
    fn default_settings_are_generated_persisted_and_v2_aligned() {
        let (root, env) = temp_env("headless-settings-default");
        assert_eq!(settings_path(&env), expected_path(root.path()));
        let first = load_settings(&env);
        let settings = &first.settings;
        assert!(!settings.enabled, "默认不启用");
        assert!(settings.video_enabled, "V2 默认 videoEnabled=true");
        assert_eq!(settings.mode, "backup");
        assert_eq!(settings.mkv_scope, "all");
        assert!(settings.drive_policies.is_empty());
        assert!(settings.decrypt, "V2 默认 decrypt=true");
        assert_eq!(settings.output_dir, "");
        assert!(settings.eject_on_complete, "默认成功后弹仓");
        assert!(!settings.eject_on_failure, "默认失败不弹仓");
        assert_eq!(settings.max_concurrent, 1);
        assert_eq!(settings.start_delay_seconds, 8);
        assert_eq!(settings.min_length_seconds, 120, "V2 默认 minLength=120");
        assert_eq!(settings.cache_mb, 128);
        assert_eq!(settings.min_free_space_gb, 0);
        assert_eq!(
            settings.allowed_disc_kinds,
            vec!["bd".to_string(), "uhd".to_string(), "dvd".to_string()]
        );
        assert!(!settings.close_to_tray, "默认不拦截关闭到托盘");
        assert!(!settings.start_on_login, "默认不开机自启");
        assert!(!settings.cd_enabled, "默认不自动抓轨 CD");
        assert_eq!(settings.cd_audio_mode, "perfect");
        assert!(settings.cd_whole_image, "默认输出整轨");
        assert!(!settings.cd_split_tracks, "默认不分轨");
        assert!(settings.cd_auto_metadata, "V2 默认 cdAutoMetadata=true");
        assert!(settings.cd_eject_on_complete, "默认 CD 成功后弹仓");
        assert!(!settings.process_existing_on_launch);
        assert_eq!(settings.webhook_url, "");
        assert!(first.warning.is_none(), "默认值不应产生 warning");
        assert!(settings_path(&env).exists(), "首次读取应立即落盘");

        // 第二次读取应稳定一致（不会每次重新随机/重置）。
        let second = load_settings(&env);
        assert_eq!(first.settings, second.settings);
        assert!(second.warning.is_none());

        // 已移除字段绝不写回（防止前端/旧版本误以为仍支持 dryRun）。
        let saved = std::fs::read_to_string(expected_path(root.path())).expect("读取设置");
        assert!(!saved.contains("dryRun"), "{saved}");
        assert!(!saved.contains("drivePerformanceMode"), "{saved}");
        assert!(!saved.contains("failureEject"), "{saved}");
    }

    #[cfg(windows)]
    #[test]
    fn legacy_config_fields_are_migrated_and_unknown_fields_ignored() {
        let (root, env) = temp_env("headless-settings-legacy");
        let path = expected_path(root.path());
        std::fs::create_dir_all(path.parent().expect("有父目录")).expect("创建目录失败");
        let output_dir = if cfg!(windows) {
            r"D:\Rips"
        } else {
            "/mnt/rips"
        };
        std::fs::write(
            &path,
            format!(
                r#"{{
                "enabled": true,
                "autoStartOnInsert": true,
                "autoRipCd": true,
                "mode": "backup",
                "failureEject": "always",
                "dryRun": false,
                "drivePerformanceMode": "quiet",
                "futureField": true,
                "outputDir": {}
            }}"#,
                serde_json::to_string(output_dir).expect("outputDir JSON")
            ),
        )
        .expect("写入旧配置失败");
        let loaded = load_settings(&env);
        let settings = &loaded.settings;
        let warning = loaded.warning.as_deref().expect("旧字段迁移提示");
        assert!(warning.contains("dryRun=false"), "{warning}");
        assert!(warning.contains("drivePerformanceMode"), "{warning}");
        assert!(!warning.contains("futureField"), "{warning}");
        assert!(settings.enabled, "旧配置合法字段应保留");
        assert!(settings.video_enabled, "autoStartOnInsert → videoEnabled");
        assert!(settings.cd_enabled, "autoRipCd → cdEnabled");
        assert!(
            settings.eject_on_failure,
            "failureEject=always → ejectOnFailure=true"
        );
        assert!(settings.decrypt, "旧配置缺少 decrypt → 默认 true");
        assert!(
            settings.cd_auto_metadata,
            "旧配置缺少 cdAutoMetadata → 默认 true"
        );
        assert_eq!(settings.max_concurrent, 1);
        assert_eq!(settings.min_length_seconds, 120);
        assert_eq!(settings.output_dir, output_dir);

        // 迁移 + 读取应重写文件：旧字段不再保留。
        let repaired = std::fs::read_to_string(&path).expect("迁移后应可读");
        assert!(repaired.contains("\"ejectOnFailure\": true"), "{repaired}");
        assert!(!repaired.contains("failureEject"), "{repaired}");
        assert!(!repaired.contains("dryRun"), "{repaired}");
        assert!(!repaired.contains("drivePerformanceMode"), "{repaired}");

        // 再读一次应稳定。
        let reloaded = load_settings(&env);
        assert_eq!(reloaded.settings, *settings);
        assert!(reloaded.warning.is_none());
    }

    #[test]
    fn explicit_eject_on_failure_wins_over_legacy_field() {
        let (root, env) = temp_env("headless-settings-legacy-explicit");
        let path = expected_path(root.path());
        std::fs::create_dir_all(path.parent().expect("有父目录")).expect("创建目录失败");
        for (legacy, explicit) in [("never", true), ("always", false)] {
            std::fs::write(
                &path,
                format!(r#"{{ "failureEject": "{legacy}", "ejectOnFailure": {explicit} }}"#),
            )
            .expect("写入配置失败");
            let strict = load_settings_strict(&path).expect("显式加载");
            let loaded = load_settings(&env);
            assert_eq!(strict.settings.eject_on_failure, explicit);
            assert_eq!(loaded.settings, strict.settings);
            assert!(loaded.settings.legacy_failure_eject.is_none(), "迁移后清空");
        }
    }

    #[test]
    fn save_roundtrip_persists_all_fields() {
        let (_root, env) = temp_env("headless-settings-save");
        let mut update = HeadlessSettings::default();
        update.enabled = true;
        update.video_enabled = false;
        update.mode = "mkv".to_string();
        update.mkv_scope = "main".to_string();
        update
            .drive_policies
            .insert("slot:F".into(), "review".into());
        update.decrypt = false;
        update.output_dir = env
            .blushift_root()
            .expect("测试环境应有 LOCALAPPDATA")
            .join("out")
            .display()
            .to_string();
        update.eject_on_complete = false;
        update.eject_on_failure = true;
        update.max_concurrent = 4;
        update.start_delay_seconds = 3;
        update.min_length_seconds = 90;
        update.cache_mb = 512;
        update.min_free_space_gb = 25;
        update.allowed_disc_kinds = vec!["dvd".to_string()];
        update.close_to_tray = true;
        update.start_on_login = true;
        update.cd_enabled = true;
        update.cd_audio_mode = "master".to_string();
        update.cd_whole_image = false;
        update.cd_split_tracks = true;
        update.cd_auto_metadata = false;
        update.cd_eject_on_complete = false;
        update.process_existing_on_launch = true;
        update.webhook_url = "https://example.test/hook?id=1".to_string();
        let saved = save_settings(&env, &update).expect("保存应成功");
        assert_eq!(saved.settings, update);
        assert!(saved.warning.is_none());

        let reloaded = load_settings(&env);
        assert_eq!(reloaded.settings, update);
    }

    #[test]
    fn drive_policies_round_trip_and_legacy_settings_still_inherit() {
        let (root, env) = temp_env("drive-policies");
        let path = expected_path(root.path());
        let legacy = parse_settings_strict(br#"{"mode":"mkv","mkvScope":"main"}"#, &path).unwrap();
        assert!(legacy.settings.drive_policies.is_empty());
        assert_eq!(legacy.settings.mkv_scope(), MkvScope::Main);
        let key = format!("device:{}", "a123".repeat(16));
        let mut settings = legacy.settings;
        settings.mkv_scope = " SMART ".into();
        settings.drive_policies = BTreeMap::from([
            (key.clone(), "review".into()),
            ("slot:F".into(), " Observe ".into()),
            ("slot:sr0".into(), "smart".into()),
            ("slot:sr35".into(), "backup".into()),
            ("slot:G".into(), "inherit".into()),
        ]);
        let saved = save_settings(&env, &settings).unwrap().settings;
        assert_eq!(saved.mkv_scope, "smart");
        assert_eq!(saved.drive_policies.len(), 4);
        assert_eq!(saved.drive_policies["slot:F"], "observe");
        assert_eq!(saved.drive_policies[&key], "review");
        assert_eq!(read_settings(&env).settings, saved);
        assert_eq!(load_settings_strict(&path).unwrap().settings, saved);
    }

    #[test]
    fn malformed_policies_never_enable_work_or_echo_private_input() {
        let (root, env) = temp_env("private-drive-policy");
        let path = expected_path(root.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (key, value) in [
            ("SN-PRIVATE-SERIAL", "observe"),
            ("device:PRIVATE-SERIAL", "smart"),
            ("slot:F", "PRIVATE-MODE"),
        ] {
            let settings = HeadlessSettings {
                enabled: true,
                drive_policies: BTreeMap::from([(key.into(), value.into())]),
                ..Default::default()
            };
            let error = save_settings(&env, &settings).unwrap_err();
            assert!(error.contains("HEADLESS_INVALID") && !error.contains("PRIVATE"));
            let bytes = serde_json::to_vec(&settings).unwrap();
            let error = parse_settings_strict(&bytes, &path).unwrap_err();
            assert_eq!(error.code, "HEADLESS_CONFIG_INVALID");
            assert!(!error.message.contains("PRIVATE"));
            std::fs::write(&path, &bytes).unwrap();
            let loaded = load_settings(&env);
            assert!(!loaded.settings.enabled);
            assert!(!loaded.warning.unwrap().contains("PRIVATE"));
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn save_rejects_invalid_enums_webhook_and_relative_output() {
        let (_root, env) = temp_env("headless-settings-reject");
        let mut update = HeadlessSettings::default();
        update.mode = "dvd".to_string();
        let error = save_settings(&env, &update).expect_err("非法 mode 必须拒绝");
        assert!(error.contains("HEADLESS_INVALID"), "{error}");

        update.mode = "backup".to_string();
        update.mkv_scope = "some".to_string();
        let error = save_settings(&env, &update).expect_err("非法 mkvScope 必须拒绝");
        assert!(error.contains("HEADLESS_INVALID"), "{error}");

        update.mkv_scope = "all".to_string();
        update.output_dir = "relative/out".to_string();
        let error = save_settings(&env, &update).expect_err("相对输出目录必须拒绝");
        assert!(error.contains("HEADLESS_INVALID"), "{error}");

        update.output_dir = String::new();
        update.cd_audio_mode = "turbo".to_string();
        let error = save_settings(&env, &update).expect_err("非法 cdAudioMode 必须拒绝");
        assert!(error.contains("HEADLESS_INVALID"), "{error}");

        update.cd_audio_mode = "perfect".to_string();
        update.webhook_url = "ftp://example.test/hook".to_string();
        let error = save_settings(&env, &update).expect_err("非法 webhookUrl 必须拒绝");
        assert!(error.contains("HEADLESS_INVALID"), "{error}");

        update.webhook_url = "https://example.test/hook with space".to_string();
        let error = save_settings(&env, &update).expect_err("webhook 含空白必须拒绝");
        assert!(error.contains("HEADLESS_INVALID"), "{error}");

        update.webhook_url = String::new();
        update.cd_enabled = true;
        update.cd_whole_image = false;
        update.cd_split_tracks = false;
        let error = save_settings(&env, &update).expect_err("CD 自动抓轨无输出格式必须拒绝");
        assert!(error.contains("HEADLESS_INVALID"), "{error}");
    }

    #[test]
    fn saving_without_output_dir_is_allowed_but_warns_when_enabled() {
        let (_root, env) = temp_env("headless-settings-no-output");
        let mut update = HeadlessSettings::default();
        update.close_to_tray = true;
        update.start_on_login = true;
        let saved = save_settings(&env, &update).expect("未启用时应允许空输出目录");
        assert!(saved.warning.is_none());
        assert!(saved.settings.close_to_tray);

        update.enabled = true;
        let saved = save_settings(&env, &update).expect("仍允许保存（由触发时拒绝）");
        assert!(
            saved
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("outputDir")),
            "{:?}",
            saved.warning
        );
    }

    #[test]
    fn invalid_fields_fall_back_individually_and_numbers_are_clamped() {
        let (root, env) = temp_env("headless-settings-invalid");
        let path = expected_path(root.path());
        std::fs::create_dir_all(path.parent().expect("有父目录")).expect("创建目录失败");
        std::fs::write(
            &path,
            br#"{
                "enabled": true,
                "outputDir": "relative/dir",
                "mode": "nope",
                "mkvScope": "some",
                "maxConcurrent": 99,
                "startDelaySeconds": 99999,
                "minLengthSeconds": 999999,
                "cacheMb": 999999,
                "minFreeSpaceGb": 999999,
                "allowedDiscKinds": ["BD", "dvd", "cd", "dvd"],
                "cdAudioMode": "turbo",
                "webhookUrl": "not-a-url",
                "dryRun": false
            }"#,
        )
        .expect("写入非法字段设置失败");

        let loaded = load_settings(&env);
        let settings = &loaded.settings;
        assert!(settings.enabled, "合法字段应保留");
        assert_eq!(settings.mode, "backup", "非法 mode 回退默认");
        assert_eq!(settings.mkv_scope, "all", "非法 mkvScope 回退默认");
        assert_eq!(
            settings.cd_audio_mode, "perfect",
            "非法 cdAudioMode 回退默认"
        );
        assert_eq!(settings.max_concurrent, MAX_CONCURRENT);
        assert_eq!(settings.start_delay_seconds, MAX_START_DELAY_SECONDS);
        assert_eq!(settings.min_length_seconds, MAX_MIN_LENGTH_SECONDS);
        assert_eq!(settings.cache_mb, CLI_CACHE_MB_MAX);
        assert_eq!(settings.min_free_space_gb, MAX_MIN_FREE_SPACE_GB);
        assert_eq!(
            settings.allowed_disc_kinds,
            vec!["bd".to_string(), "dvd".to_string()],
            "大小写归一、去重、非法 cd 丢弃"
        );
        assert_eq!(settings.webhook_url, "", "非法 URL 回退空串");
        assert_eq!(settings.output_dir, "", "相对 outputDir 应忽略");
        let warning = loaded.warning.expect("非法字段应有 warning");
        assert!(warning.contains("HEADLESS_SETTINGS_INVALID"), "{warning}");
        assert!(warning.contains("webhookUrl"), "{warning}");
        assert!(warning.contains("outputDir"), "{warning}");
    }

    #[test]
    fn settings_read_failures_use_safe_defaults_and_preserve_original() {
        let (root, env) = temp_env("headless-settings-corrupt");
        let path = expected_path(root.path());
        std::fs::create_dir_all(path.parent().expect("有父目录")).expect("创建目录失败");
        for (original, code) in [
            (
                br#"{ "enabled": true, "#.as_slice(),
                "[HEADLESS_SETTINGS_CORRUPT]",
            ),
            (
                br#"{ "enabled": "true" }"#.as_slice(),
                "[HEADLESS_SETTINGS_CORRUPT]",
            ),
            (
                br#"{ "enabled": true, "schemaVersion": 99 }"#.as_slice(),
                "[HEADLESS_SETTINGS_UNAVAILABLE]",
            ),
        ] {
            std::fs::write(&path, original).expect("写入测试设置");
            let loaded = load_settings(&env);
            assert_eq!(loaded.settings, HeadlessSettings::default());
            let warning = loaded.warning.expect("加载失败应有 warning");
            assert!(warning.contains(code), "{warning}");
            assert_eq!(
                std::fs::read(&path).expect("读取原配置").as_slice(),
                original
            );
        }

        std::fs::remove_file(&path).expect("移除测试文件");
        std::fs::create_dir(&path).expect("创建不可读取为文件的路径");
        let loaded = load_settings(&env);
        assert_eq!(loaded.settings, HeadlessSettings::default());
        let warning = loaded.warning.expect("读文件失败应有 warning");
        assert!(
            warning.contains("[HEADLESS_SETTINGS_UNAVAILABLE]"),
            "{warning}"
        );
        assert!(path.is_dir());
    }

    #[test]
    fn portable_layout_is_used_when_local_app_data_is_missing() {
        let root = TempDir::new("headless-settings-portable");
        let mut env = ProbeEnv::for_test(root.path());
        env.local_app_data = None;
        let expected = env.portable_data_dir().join(SETTINGS_FILE_NAME);
        assert_eq!(settings_path(&env), expected);
        let loaded = load_settings(&env);
        assert!(!loaded.settings.enabled);
        assert!(expected.exists(), "便携布局也应首次落盘");
    }

    #[test]
    fn allowed_disc_kinds_map_only_video_discs() {
        let mut settings = HeadlessSettings::default();
        assert!(disc_kind_allowed(&settings, DiscKind::BluRay));
        assert!(disc_kind_allowed(&settings, DiscKind::UhdBluRay));
        assert!(disc_kind_allowed(&settings, DiscKind::Dvd));
        assert!(!disc_kind_allowed(&settings, DiscKind::AudioCd));
        assert!(!disc_kind_allowed(&settings, DiscKind::Data));
        assert!(!disc_kind_allowed(&settings, DiscKind::BlankMedia));
        assert!(!disc_kind_allowed(&settings, DiscKind::Unknown));

        settings.allowed_disc_kinds = vec!["dvd".to_string()];
        assert!(disc_kind_allowed(&settings, DiscKind::Dvd));
        assert!(!disc_kind_allowed(&settings, DiscKind::BluRay));

        settings.allowed_disc_kinds.clear();
        assert!(!disc_kind_allowed(&settings, DiscKind::Dvd));
    }

    #[test]
    fn mode_mkv_scope_and_cd_audio_mode_parse_are_strict() {
        assert_eq!(HeadlessMode::parse(" Backup "), Some(HeadlessMode::Backup));
        assert_eq!(HeadlessMode::parse("MKV"), Some(HeadlessMode::Mkv));
        assert_eq!(HeadlessMode::parse("iso"), None);
        assert_eq!(MkvScope::parse(" ALL "), Some(MkvScope::All));
        assert_eq!(MkvScope::parse("Main"), Some(MkvScope::Main));
        assert_eq!(MkvScope::parse(" Smart "), Some(MkvScope::Smart));
        assert_eq!(MkvScope::parse(""), None);
        assert_eq!(CdAudioMode::parse(" Perfect "), Some(CdAudioMode::Perfect));
        assert_eq!(CdAudioMode::parse("MASTER"), Some(CdAudioMode::Master));
        assert_eq!(CdAudioMode::parse("auto"), None);
    }

    #[test]
    fn effective_max_concurrent_is_always_within_v2_bounds() {
        let mut settings = HeadlessSettings::default();
        assert_eq!(settings.effective_max_concurrent(), 1);
        settings.max_concurrent = 0;
        assert_eq!(settings.effective_max_concurrent(), 1);
        settings.max_concurrent = 4;
        assert_eq!(settings.effective_max_concurrent(), 4);
        settings.max_concurrent = 99;
        assert_eq!(settings.effective_max_concurrent(), MAX_CONCURRENT);
    }

    #[test]
    fn serialized_settings_expose_v2_camel_case_fields_only() {
        let value = serde_json::to_value(HeadlessSettings::default()).expect("序列化设置");
        for key in [
            "enabled",
            "outputDir",
            "maxConcurrent",
            "startDelaySeconds",
            "processExistingOnLaunch",
            "drivePolicies",
            "videoEnabled",
            "allowedDiscKinds",
            "mode",
            "decrypt",
            "mkvScope",
            "minLengthSeconds",
            "cacheMb",
            "ejectOnComplete",
            "ejectOnFailure",
            "cdEnabled",
            "cdAudioMode",
            "cdWholeImage",
            "cdSplitTracks",
            "cdAutoMetadata",
            "cdEjectOnComplete",
            "minFreeSpaceGb",
            "webhookUrl",
            "closeToTray",
            "startOnLogin",
        ] {
            assert!(value.get(key).is_some(), "缺少 V2 字段 {key}");
        }
        for removed in [
            "dryRun",
            "drivePerformanceMode",
            "failureEject",
            "autoStartOnInsert",
            "autoRipCd",
            "legacyFailureEject",
        ] {
            assert!(
                value.get(removed).is_none(),
                "已移除字段仍被序列化：{removed}"
            );
        }
        assert_eq!(value["videoEnabled"], true);
        assert_eq!(value["decrypt"], true);
        assert_eq!(value["minLengthSeconds"], 120);
    }

    #[test]
    fn webhook_url_validation_is_strict_but_allows_empty() {
        assert_eq!(validate_webhook_url("   "), Ok(None));
        assert_eq!(
            validate_webhook_url(" https://example.test/hook "),
            Ok(Some("https://example.test/hook".to_string()))
        );
        assert!(validate_webhook_url("http://localhost:8080/x").is_ok());
        assert!(validate_webhook_url("ftp://example.test/hook").is_err());
        assert!(validate_webhook_url("https://example.test/a b").is_err());
        assert!(validate_webhook_url("https://example.test/a\nb").is_err());
        assert!(validate_webhook_url("http://").is_err());
    }

    #[test]
    fn cd_audio_mode_maps_onto_existing_cd_rip_verification_fields() {
        use crate::cd::pipeline::{
            CD_DEFAULT_MAX_RETRIES, CD_DEFAULT_PARANOIA_LEVEL, CD_MAX_RETRIES_MAX,
            CD_MAX_RETRIES_MIN, CD_MAX_RETRY_ROUNDS, CD_PARANOIA_LEVEL_MAX,
            CD_REPEAT_RIPS_DISABLED, CD_REPEAT_RIPS_MAX, CD_REPEAT_RIPS_MIN,
        };

        let perfect = cd_verify_preset(CdAudioMode::Perfect);
        assert!(perfect.accurate_rip, "perfect 必须开启 AccurateRip");
        assert!(perfect.ctdb, "perfect 必须开启 CTDB verify");
        assert_eq!(perfect.paranoia_level, CD_PARANOIA_LEVEL_MAX);
        assert_eq!(perfect.repeat_rips, 3);
        assert_eq!(perfect.max_retries, 20);
        assert_eq!(perfect.max_retry_rounds, CD_MAX_RETRY_ROUNDS);
        assert_ne!(
            perfect.repeat_rips, CD_REPEAT_RIPS_DISABLED,
            "perfect 仍必须是多遍重复校验（-Z）"
        );
        assert!((CD_MAX_RETRIES_MIN..=CD_MAX_RETRIES_MAX).contains(&perfect.max_retries));
        assert!((CD_REPEAT_RIPS_MIN..=CD_REPEAT_RIPS_MAX).contains(&perfect.repeat_rips));

        let master = cd_verify_preset(CdAudioMode::Master);
        assert!(master.accurate_rip, "master 仍做 AccurateRip 校验");
        assert!(!master.ctdb, "master 不额外依赖 CTDB 在线库");
        assert_eq!(master.paranoia_level, CD_DEFAULT_PARANOIA_LEVEL);
        assert_eq!(master.max_retries, CD_DEFAULT_MAX_RETRIES);
        assert_eq!(
            master.repeat_rips, CD_REPEAT_RIPS_DISABLED,
            "master 必须关闭 -Z（单遍读取）"
        );
        assert!(master.max_retry_rounds == 0, "master 不做自动整盘重抓");
        assert_eq!(CdAudioMode::Master.label_zh(), "Master（单遍校验）");
    }

    // ── 显式配置路径（--config / BLUSHIFT_HEADLESS_CONFIG）──────────────────────

    #[test]
    fn explicit_path_resolution_prefers_override_then_standard_location() {
        let (root, env) = temp_env("headless-config-path-resolution");
        let standard = expected_path(root.path());
        assert_eq!(resolve_settings_path(&env, None), standard);
        let explicit = root.path().join("custom").join("headless.json");
        assert_eq!(
            resolve_settings_path(&env, Some(explicit.as_path())),
            explicit
        );
        // 标准路径函数本身不受进程级全局覆盖影响（测试可并行调用）。
        assert_eq!(standard_settings_path(&env), standard);
    }

    #[test]
    fn load_settings_from_path_uses_the_same_v2_parser_and_legacy_migration() {
        let (root, env) = temp_env("headless-config-explicit-load");
        let path = root.path().join("explicit-headless.json");
        let output_dir = if cfg!(windows) {
            r"D:\Rips"
        } else {
            "/mnt/rips"
        };
        std::fs::write(
            &path,
            format!(
                r#"{{
                    "enabled": true,
                    "autoStartOnInsert": true,
                    "autoRipCd": true,
                    "failureEject": "always",
                    "mode": "mkv",
                    "outputDir": {}
                }}"#,
                serde_json::to_string(output_dir).expect("outputDir JSON")
            ),
        )
        .expect("写入显式配置失败");

        let loaded = load_settings_from_path(&path);
        assert_eq!(loaded.path, path);
        assert!(loaded.settings.enabled);
        assert!(loaded.settings.video_enabled, "autoStartOnInsert 迁移");
        assert!(loaded.settings.cd_enabled, "autoRipCd 迁移");
        assert!(loaded.settings.eject_on_failure, "failureEject 迁移");
        assert_eq!(loaded.settings.mode, "mkv");
        assert_eq!(loaded.settings.output_dir, output_dir);
        assert!(
            !expected_path(root.path()).exists(),
            "显式路径读取不得写标准位置"
        );
        // 统计型测试仍需要 env 变量被消费（避免未使用告警）。
        assert_eq!(settings_path(&env), expected_path(root.path()));
    }

    #[test]
    fn strict_loader_returns_stable_codes_for_io_parse_and_invalid_fields() {
        let (root, _env) = temp_env("headless-config-strict");
        let missing = root.path().join("missing.json");
        let error = load_settings_strict(&missing).expect_err("缺文件必须报错");
        assert_eq!(error.code, "HEADLESS_CONFIG_IO", "{error:?}");
        assert!(error.message.starts_with("[HEADLESS_CONFIG_IO]"));

        let corrupt = root.path().join("corrupt.json");
        std::fs::write(&corrupt, b"{ not json").expect("写损坏配置");
        let error = load_settings_strict(&corrupt).expect_err("坏 JSON 必须报错");
        assert_eq!(error.code, "HEADLESS_CONFIG_PARSE", "{error:?}");
        assert!(error.message.starts_with("[HEADLESS_CONFIG_PARSE]"));

        let invalid = root.path().join("invalid.json");
        std::fs::write(
            &invalid,
            br#"{ "cdEnabled": true, "cdWholeImage": false, "cdSplitTracks": false }"#,
        )
        .expect("写非法字段配置");
        let error = load_settings_strict(&invalid).expect_err("CD 无输出格式必须报错");
        assert_eq!(error.code, "HEADLESS_CONFIG_INVALID", "{error:?}");
        assert!(
            error.message.contains("cdWholeImage") || error.message.contains("cdSplitTracks"),
            "{error:?}"
        );

        let repaired = root.path().join("repaired.json");
        std::fs::write(&repaired, br#"{ "mode": "iso", "mkvScope": "all" }"#)
            .expect("写可修复字段配置");
        let loaded = load_settings_strict(&repaired).expect("可修复字段不应致命");
        assert_eq!(loaded.settings.mode, "backup");
        assert!(
            loaded
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("HEADLESS_SETTINGS_INVALID")),
            "语义修复必须保留 warning"
        );
    }

    #[test]
    fn strict_loader_accepts_valid_v2_config_and_legacy_dry_run_is_safe() {
        let (root, _env) = temp_env("headless-config-strict-valid");
        let path = root.path().join("valid.json");
        std::fs::write(
            &path,
            br#"{ "enabled": true, "dryRun": true, "outputDir": null, "mode": "backup" }"#,
        )
        .expect("写合法配置失败");
        // outputDir=null 不是字符串 → PARSE（字段类型不匹配）。
        let error = load_settings_strict(&path).expect_err("outputDir=null 应报结构错误");
        assert_eq!(error.code, "HEADLESS_CONFIG_PARSE", "{error:?}");

        std::fs::write(
            &path,
            br#"{ "enabled": true, "dryRun": true, "mode": "backup", "cacheMb": 999999 }"#,
        )
        .expect("写合法配置失败");
        // dryRun=true：安全迁移强制 enabled=false；cacheMb 越界只钳制并告警，不阻断启动。
        let loaded = load_settings_strict(&path).expect("合法配置应通过");
        assert!(!loaded.settings.enabled, "dryRun=true 迁移后必须强制关闭");
        assert_eq!(loaded.settings.cache_mb, CLI_CACHE_MB_MAX);
        let warning = loaded.warning.expect("迁移/钳制应有 warning");
        assert!(warning.contains("HEADLESS_DRYRUN_REMOVED"), "{warning}");
    }

    #[test]
    fn explicit_reload_keeps_normalization_in_memory_and_fails_safe() {
        let root = TempDir::new("headless-config-reload");
        let path = root.path().join("explicit-headless.json");
        let config = br#"{
            "enabled": true,
            "dryRun": true,
            "webhookUrl": " https://example.test/private-hook?token=fixture "
        }"#;
        std::fs::write(&path, config).expect("写入配置");
        let initial = load_settings_strict(&path).expect("初次加载");
        let loaded = reload_explicit_settings(&path);
        assert_eq!(loaded.settings, initial.settings);
        assert_eq!(loaded.warning, initial.warning);
        assert!(!loaded.settings.enabled);
        assert_eq!(
            loaded.settings.webhook_url,
            "https://example.test/private-hook?token=fixture"
        );
        assert_eq!(std::fs::read(&path).expect("读取原配置").as_slice(), config);

        let invalid = br#"{ "enabled": true, "schemaVersion": 99 }"#;
        std::fs::write(&path, invalid).expect("写入不兼容版本");
        let loaded = reload_explicit_settings(&path);
        assert!(!loaded.settings.enabled);
        let warning = loaded.warning.expect("版本警告");
        assert!(warning.contains("HEADLESS_CONFIG_INVALID"), "{warning}");
        assert_eq!(
            std::fs::read(&path).expect("读取原配置").as_slice(),
            invalid
        );
    }
}
