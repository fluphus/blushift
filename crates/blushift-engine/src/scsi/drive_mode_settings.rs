//! R115：驱动模式**可配置设置**（播放档 / 抓取档 / PureRead）的持久化与默认策略。
//!
//! R45–R114 的驱动模式是硬编码的「播放→安静档（transient）；抓取→性能档（transient）
//! + PureRead Perfect（NV 写入，需确认）」。R115 把这三项变成用户可配置设置，**默认值
//! 保持原策略**：
//!
//! | 设置 | wire 值 | 默认 | 写 NV | 播放场景是否使用 |
//! |---|---|---|---|---|
//! | [`DriveModeSettings::playback_speed`] | `quiet` / `performance` | `quiet` | 否（transient） | 是（播放档） |
//! | [`DriveModeSettings::rip_speed`] | `performance` / `quiet` | `performance` | 否（transient） | 否 |
//! | [`DriveModeSettings::rip_pure_read`] | `off` / `master` / `perfect` | `perfect` | `off`=不写；`master`/`perfect`=NV | 否（播放场景**永不**改 PureRead） |
//!
//! # 持久化
//!
//! `<Blushift 根>/drive-mode-settings.json`（`%LOCALAPPDATA%\Blushift\`；与依赖
//! `settings.json`、`mpv-settings.json`、`cd-metadata-settings.json` 等**分文件**，避免
//! 不同模块互相覆盖）。写入采用同目录临时文件 + rename 的原子写，失败不会留下半截 JSON。
//!
//! 读取语义：
//! - 文件不存在 → 默认设置（来源 `default`，无警告）；
//! - 文件损坏 / 未知 schema / 非法枚举值 → 回退默认设置 + 可展示 warning（来源
//!   `default`），**不阻断**驱动模式命令（apply 按默认策略执行）；
//! - 文件合法 → 使用文件值（来源 `user`）。
//!
//! 保存语义（[`update_for_root`]）：用户显式保存；枚举值严格校验（非法值返回
//! `[DRIVE_MODE_SETTINGS_INVALID]`），损坏的旧文件按默认值重建；`reset=true` 删除设置
//! 文件、恢复默认策略（不写入默认值文件，来源回到 `default`）。
//!
//! # 安全边界（不因本任务放宽）
//!
//! - 播放/抓取档都是 `BB 04` transient，**永不**写 NV；没有「NV 持久化 Quiet」开关；
//! - 只有 PureRead `master`/`perfect` 才写 NV，且必须用户显式 `confirm=true`；
//!   `off` = 不写 NV、无需确认；
//! - 不新增任意 SCSI CDB；设置只是选择既有 `set_quiet` / `set_pure_read` 的目标值；
//! - 非 NV 只读探测（probe/status）完全不受设置影响。

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::{PureReadMode, SpeedProfile};

// ─────────────────────────────────────────────────────────────────────────────
// 常量
// ─────────────────────────────────────────────────────────────────────────────

/// 设置文件名（位于 `<Blushift>` 根）。
pub const DRIVE_MODE_SETTINGS_FILE_NAME: &str = "drive-mode-settings.json";
/// 设置文件 schema（不兼容变更时递增；读到未知版本按损坏处理并回退默认值）。
pub const DRIVE_MODE_SETTINGS_SCHEMA: u32 = 1;
/// 非法设置值（保存校验失败）的稳定错误码。
pub const SETTINGS_INVALID_CODE: &str = "DRIVE_MODE_SETTINGS_INVALID";
/// 设置文件不可读/不可写（根目录不可用、IO 失败）的稳定错误码。
pub const SETTINGS_UNAVAILABLE_CODE: &str = "DRIVE_MODE_SETTINGS_UNAVAILABLE";

// ─────────────────────────────────────────────────────────────────────────────
// 枚举（wire 值与 helper 协议一致：小写严格匹配）
// ─────────────────────────────────────────────────────────────────────────────

/// 播放档（播放场景的 Quiet/Performance；transient，不写 NV）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackSpeed {
    /// 安静档（默认；降噪播放）。
    Quiet,
    /// 性能档（最大化读速）。
    Performance,
}

impl PlaybackSpeed {
    /// 白名单（顺序固定：错误信息/日志稳定）。
    pub const ALL: [Self; 2] = [Self::Quiet, Self::Performance];

    /// 解析 wire 字符串（只接受严格小写；其它值 `None`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "quiet" => Some(Self::Quiet),
            "performance" => Some(Self::Performance),
            _ => None,
        }
    }

    /// wire 字符串（与 [`profile_token`] 同源）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::Performance => "performance",
        }
    }

    /// 转成 helper 协议使用的 [`SpeedProfile`]。
    pub const fn speed_profile(self) -> SpeedProfile {
        match self {
            Self::Quiet => SpeedProfile::Quiet,
            Self::Performance => SpeedProfile::Performance,
        }
    }

    /// 中文展示名（确认/结果文案用）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Quiet => "安静档",
            Self::Performance => "性能档",
        }
    }
}

impl Default for PlaybackSpeed {
    fn default() -> Self {
        // 默认 = R45–R114 的既有策略：播放场景安静档。
        Self::Quiet
    }
}

/// 抓取档（抓取场景的 Quiet/Performance；transient，不写 NV）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RipSpeed {
    /// 性能档（默认；抓轨/备份最大化读速）。
    Performance,
    /// 安静档（降噪抓取；读速较低）。
    Quiet,
}

impl RipSpeed {
    /// 白名单（顺序固定：错误信息/日志稳定）。
    pub const ALL: [Self; 2] = [Self::Performance, Self::Quiet];

    /// 解析 wire 字符串（只接受严格小写；其它值 `None`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "performance" => Some(Self::Performance),
            "quiet" => Some(Self::Quiet),
            _ => None,
        }
    }

    /// wire 字符串（与 [`profile_token`] 同源）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Performance => "performance",
            Self::Quiet => "quiet",
        }
    }

    /// 转成 helper 协议使用的 [`SpeedProfile`]。
    pub const fn speed_profile(self) -> SpeedProfile {
        match self {
            Self::Performance => SpeedProfile::Performance,
            Self::Quiet => SpeedProfile::Quiet,
        }
    }

    /// 中文展示名（确认/结果文案用）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Performance => "性能档",
            Self::Quiet => "安静档",
        }
    }
}

impl Default for RipSpeed {
    fn default() -> Self {
        // 默认 = R45–R114 的既有策略：抓取场景性能档。
        Self::Performance
    }
}

/// 抓取场景的 PureRead 设置。
///
/// `off` = **不写光驱非易失配置（NV）**、无需确认（`DriveModePlan.pure_read = None`）；
/// `master` / `perfect` = 写 NV（`3B 01 FA`），必须用户显式确认。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RipPureRead {
    /// 关闭：抓取场景不修改 PureRead（不写 NV、无需确认）。
    Off,
    /// Master 模式（`0x4008`；NV 写入）。
    Master,
    /// Perfect 模式（`0x01FE`；NV 写入；默认）。
    Perfect,
}

impl RipPureRead {
    /// 白名单（顺序固定：错误信息/日志稳定）。
    pub const ALL: [Self; 3] = [Self::Off, Self::Master, Self::Perfect];

    /// 解析 wire 字符串（只接受严格小写；其它值 `None`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "off" => Some(Self::Off),
            "master" => Some(Self::Master),
            "perfect" => Some(Self::Perfect),
            _ => None,
        }
    }

    /// wire 字符串（与 helper 协议 `set_pure_read` 的 mode token 一致）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Master => "master",
            Self::Perfect => "perfect",
        }
    }

    /// helper 协议目标模式：`off` → `None`（不修改）；`master`/`perfect` → 对应模式。
    pub const fn pure_read_mode(self) -> Option<PureReadMode> {
        match self {
            Self::Off => None,
            Self::Master => Some(PureReadMode::Master),
            Self::Perfect => Some(PureReadMode::Perfect),
        }
    }

    /// 中文/英文展示名（文案用；与 F4 的 modeName 一致）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Master => "Master",
            Self::Perfect => "Perfect",
        }
    }

    /// 是否写 NV（`off` = 否；`master`/`perfect` = 是）。
    pub const fn requires_nv_write(self) -> bool {
        self.pure_read_mode().is_some()
    }
}

impl Default for RipPureRead {
    fn default() -> Self {
        // 默认 = R45–R114 的既有策略：抓取场景 PureRead Perfect（NV 写入需确认）。
        Self::Perfect
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 设置主体 / 来源
// ─────────────────────────────────────────────────────────────────────────────

/// 驱动模式可配置设置（持久化 JSON；camelCase）。
///
/// 默认值 = 当前策略（playback quiet / rip performance / ripPureRead perfect）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DriveModeSettings {
    /// schema 版本（缺失时按当前版本；未知版本读取时回退默认值）。
    #[serde(default = "default_settings_schema")]
    pub schema: u32,
    /// 播放档（transient；默认 quiet）。
    pub playback_speed: PlaybackSpeed,
    /// 抓取档（transient；默认 performance）。
    pub rip_speed: RipSpeed,
    /// 抓取场景的 PureRead（默认 perfect = NV 写入 + 确认）。
    pub rip_pure_read: RipPureRead,
    /// 最近一次保存时间（UTC ISO-8601；仅展示/排障）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

fn default_settings_schema() -> u32 {
    DRIVE_MODE_SETTINGS_SCHEMA
}

impl Default for DriveModeSettings {
    fn default() -> Self {
        Self {
            schema: DRIVE_MODE_SETTINGS_SCHEMA,
            playback_speed: PlaybackSpeed::default(),
            rip_speed: RipSpeed::default(),
            rip_pure_read: RipPureRead::default(),
            updated_at: None,
        }
    }
}

impl DriveModeSettings {
    /// 默认设置（= R115 之前硬编码的当前策略）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 是否与默认策略完全一致（不含 `updated_at`；UI 展示/提示用）。
    pub fn is_default(&self) -> bool {
        self.playback_speed == PlaybackSpeed::default()
            && self.rip_speed == RipSpeed::default()
            && self.rip_pure_read == RipPureRead::default()
    }

    /// 设置值是否全部在合法枚举范围内（反序列化已保证；手工构造时兜底）。
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != DRIVE_MODE_SETTINGS_SCHEMA {
            return Err(format!(
                "[{SETTINGS_INVALID_CODE}] 驱动模式设置 schema={} 不受支持（期望 {DRIVE_MODE_SETTINGS_SCHEMA}）",
                self.schema
            ));
        }
        Ok(())
    }
}

/// 生效设置来源：默认策略（无设置文件/文件损坏回退）或用户设置（合法设置文件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriveModeSettingsSource {
    /// 默认策略（没有可用的用户设置文件）。
    Default,
    /// 用户保存的设置。
    User,
}

impl DriveModeSettingsSource {
    /// wire 字符串（DTO `effectiveSource`）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::User => "user",
        }
    }

    /// 中文展示名（UI 提示用）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "默认策略",
            Self::User => "用户设置",
        }
    }
}

/// 一次「读取设置」的结果：设置 + 来源 + 路径 + 警告（损坏回退时非空）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedDriveModeSettings {
    /// 生效设置（损坏/缺失时是默认值）。
    pub settings: DriveModeSettings,
    /// 生效来源。
    pub source: DriveModeSettingsSource,
    /// 设置文件路径（即使文件不存在/损坏也返回预期路径，供 UI/排障展示）。
    pub path: PathBuf,
    /// 读取警告（损坏回退默认值、schema 未知等；成功为 `None`）。
    pub warning: Option<String>,
}

// ─────────────────────────────────────────────────────────────────────────────
// 持久化
// ─────────────────────────────────────────────────────────────────────────────

/// 设置文件错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveModeSettingsError {
    /// 文件 IO 失败。
    Io {
        /// 路径。
        path: PathBuf,
        /// 错误描述。
        message: String,
    },
    /// JSON 解析失败（含非法枚举值）。
    Json {
        /// 路径。
        path: PathBuf,
        /// 错误描述。
        message: String,
    },
    /// schema 不受支持。
    UnsupportedSchema {
        /// 文件中的 schema。
        found: u32,
        /// 期望 schema。
        expected: u32,
    },
}

impl fmt::Display for DriveModeSettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => write!(
                formatter,
                "驱动模式设置读取/写入失败（{}）：{message}",
                path.display()
            ),
            Self::Json { path, message } => write!(
                formatter,
                "驱动模式设置格式错误（{}）：{message}",
                path.display()
            ),
            Self::UnsupportedSchema { found, expected } => write!(
                formatter,
                "驱动模式设置 schema={found} 不受支持（期望 {expected}）；已回退默认策略"
            ),
        }
    }
}

impl std::error::Error for DriveModeSettingsError {}

/// 设置文件路径：`<Blushift 根>/drive-mode-settings.json`。
pub fn settings_path(blushift_root: &Path) -> PathBuf {
    blushift_root.join(DRIVE_MODE_SETTINGS_FILE_NAME)
}

/// 读取设置（文件不存在 → 默认值；损坏/未知 schema/非法枚举 → 结构化错误，由调用方回退）。
pub fn load_settings(path: &Path) -> Result<DriveModeSettings, DriveModeSettingsError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DriveModeSettings::default());
        }
        Err(error) => {
            return Err(DriveModeSettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            });
        }
    };
    let settings: DriveModeSettings =
        serde_json::from_slice(&bytes).map_err(|error| DriveModeSettingsError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    if settings.schema != DRIVE_MODE_SETTINGS_SCHEMA {
        return Err(DriveModeSettingsError::UnsupportedSchema {
            found: settings.schema,
            expected: DRIVE_MODE_SETTINGS_SCHEMA,
        });
    }
    Ok(settings)
}

/// 读取设置（**永不失败**）：损坏 → 默认策略 + warning；返回来源/路径供 DTO 展示。
pub fn load_for_root(blushift_root: &Path) -> LoadedDriveModeSettings {
    let path = settings_path(blushift_root);
    match load_settings(&path) {
        Ok(settings) => LoadedDriveModeSettings {
            settings,
            // 文件存在且合法 = 用户设置；不存在 = 默认策略（load_settings 返回默认值）。
            source: if path.is_file() {
                DriveModeSettingsSource::User
            } else {
                DriveModeSettingsSource::Default
            },
            path,
            warning: None,
        },
        Err(error) => LoadedDriveModeSettings {
            settings: DriveModeSettings::default(),
            source: DriveModeSettingsSource::Default,
            path,
            warning: Some(error.to_string()),
        },
    }
}

/// 原子写入设置（同目录临时文件 + rename；失败不会留下半截 JSON）。
pub fn save_settings(
    path: &Path,
    settings: &DriveModeSettings,
    now: SystemTime,
) -> Result<(), DriveModeSettingsError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| DriveModeSettingsError::Io {
            path: parent.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let mut persisted = settings.clone();
    persisted.schema = DRIVE_MODE_SETTINGS_SCHEMA;
    persisted.updated_at = Some(crate::deps::manifest::system_time_to_iso8601(now));
    let mut json =
        serde_json::to_string_pretty(&persisted).map_err(|error| DriveModeSettingsError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{}.tmp-{}",
        DRIVE_MODE_SETTINGS_FILE_NAME,
        crate::deps::manifest::unique_suffix()
    ));
    let write = (|| -> std::io::Result<()> {
        fs::write(&tmp, json.as_bytes())?;
        fs::rename(&tmp, path)
    })();
    match write {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(DriveModeSettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })
        }
    }
}

/// 删除设置文件（「恢复默认」：删除用户覆盖，来源回到 `default`；幂等）。
pub fn reset_settings(path: &Path) -> Result<(), DriveModeSettingsError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DriveModeSettingsError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        }),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 设置更新（保存入口）
// ─────────────────────────────────────────────────────────────────────────────

/// 设置更新请求（命令层 DTO → 本结构；`None` = 保持原值，`reset` = 恢复默认）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DriveModeSettingsUpdate {
    /// 新播放档 wire 值（`quiet` / `performance`；非法值拒绝）。
    pub playback_speed: Option<String>,
    /// 新抓取档 wire 值（`performance` / `quiet`；非法值拒绝）。
    pub rip_speed: Option<String>,
    /// 新 PureRead wire 值（`off` / `master` / `perfect`；非法值拒绝）。
    pub rip_pure_read: Option<String>,
    /// 恢复默认策略（删除设置文件；此时不能再同时指定其它字段）。
    pub reset: bool,
}

/// 枚举字段的校验错误文案（含字段名/允许值/收到的值）。
fn invalid_enum_message(field: &str, allowed: &str, raw: &str) -> String {
    format!("[{SETTINGS_INVALID_CODE}] {field} 取值非法：只接受 {allowed}（严格小写；收到 {raw:?}）")
}

impl DriveModeSettingsUpdate {
    /// 应用更新（纯函数；不写盘）。
    ///
    /// `reset=true` → 返回默认设置（同时指定字段会拒绝，避免“恢复默认却悄悄改了某项”的歧义）。
    pub fn apply(
        &self,
        current: &DriveModeSettings,
        now: SystemTime,
    ) -> Result<DriveModeSettings, String> {
        if self.reset {
            if self.playback_speed.is_some()
                || self.rip_speed.is_some()
                || self.rip_pure_read.is_some()
            {
                return Err(format!(
                    "[{SETTINGS_INVALID_CODE}] reset=true 恢复默认策略时不能再同时指定 playbackSpeed / ripSpeed / ripPureRead"
                ));
            }
            return Ok(DriveModeSettings::default());
        }
        let mut next = current.clone();
        if let Some(raw) = &self.playback_speed {
            next.playback_speed = PlaybackSpeed::parse(raw).ok_or_else(|| {
                invalid_enum_message("playbackSpeed", "\"quiet\" / \"performance\"", raw)
            })?;
        }
        if let Some(raw) = &self.rip_speed {
            next.rip_speed = RipSpeed::parse(raw).ok_or_else(|| {
                invalid_enum_message("ripSpeed", "\"performance\" / \"quiet\"", raw)
            })?;
        }
        if let Some(raw) = &self.rip_pure_read {
            next.rip_pure_read = RipPureRead::parse(raw).ok_or_else(|| {
                invalid_enum_message("ripPureRead", "\"off\" / \"master\" / \"perfect\"", raw)
            })?;
        }
        next.schema = DRIVE_MODE_SETTINGS_SCHEMA;
        next.updated_at = Some(crate::deps::manifest::system_time_to_iso8601(now));
        next.validate()?;
        Ok(next)
    }
}

/// 应用更新并落盘/删除设置文件（用户显式保存/恢复默认；返回保存后的生效快照）。
///
/// - 旧文件损坏/缺失：按默认值重建（这是用户显式操作，不阻断）；
/// - `reset=true`：删除设置文件（来源回到 `default`）；
/// - 保存失败/枚举非法：返回 `[CODE] 中文说明`（不会留下半截 JSON）。
pub fn update_for_root(
    blushift_root: &Path,
    update: &DriveModeSettingsUpdate,
    now: SystemTime,
) -> Result<LoadedDriveModeSettings, String> {
    let path = settings_path(blushift_root);
    if update.reset {
        let settings = DriveModeSettingsUpdate {
            reset: true,
            ..DriveModeSettingsUpdate::default()
        }
        .apply(&DriveModeSettings::default(), now)?;
        reset_settings(&path).map_err(|error| {
            format!("[{SETTINGS_UNAVAILABLE_CODE}] 恢复默认驱动模式设置失败：{error}")
        })?;
        return Ok(LoadedDriveModeSettings {
            settings,
            source: DriveModeSettingsSource::Default,
            path,
            warning: None,
        });
    }
    // 损坏/缺失的用户文件按默认值重建（用户显式保存；与其它设置模块一致）。
    let current = load_settings(&path).unwrap_or_default();
    let next = update.apply(&current, now)?;
    save_settings(&path, &next, now)
        .map_err(|error| format!("[{SETTINGS_UNAVAILABLE_CODE}] 保存驱动模式设置失败：{error}"))?;
    Ok(LoadedDriveModeSettings {
        settings: next,
        source: DriveModeSettingsSource::User,
        path,
        warning: None,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（全部离线：只用临时目录；不访问光驱/不启动 helper/不联网）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;
    use crate::scsi::helper_protocol::{
        parse_profile_token, parse_pure_read_mode_token, profile_token, pure_read_mode_token,
    };

    const NOW: SystemTime = SystemTime::UNIX_EPOCH;

    fn settings_file(root: &Path) -> PathBuf {
        settings_path(root)
    }

    /// 解析 helper 协议 profile token 为驱动模式枚举（非法返回 `None`；与协议同源的交叉校验）。
    fn parse_playback_speed(raw: &str) -> Option<PlaybackSpeed> {
        parse_profile_token(raw).and_then(|profile| match profile {
            SpeedProfile::Quiet => Some(PlaybackSpeed::Quiet),
            SpeedProfile::Performance => Some(PlaybackSpeed::Performance),
            SpeedProfile::Standard => None,
        })
    }

    /// 解析 helper 协议 PureRead token 为驱动模式枚举（非法返回 `None`）。
    fn parse_rip_pure_read(raw: &str) -> Option<RipPureRead> {
        parse_pure_read_mode_token(raw).map(|mode| match mode {
            PureReadMode::Off => RipPureRead::Off,
            PureReadMode::Master => RipPureRead::Master,
            PureReadMode::Perfect => RipPureRead::Perfect,
        })
    }

    // ── 默认值 = 当前策略 ───────────────────────────────────────────────

    #[test]
    fn defaults_match_current_hardcoded_policy() {
        let settings = DriveModeSettings::default();
        assert_eq!(settings.schema, DRIVE_MODE_SETTINGS_SCHEMA);
        assert_eq!(settings.playback_speed, PlaybackSpeed::Quiet);
        assert_eq!(settings.rip_speed, RipSpeed::Performance);
        assert_eq!(settings.rip_pure_read, RipPureRead::Perfect);
        assert!(settings.is_default());
        assert_eq!(settings.updated_at, None);

        // 当前策略的语义（与 R45–R114 的 plan_for_scenario 一致）。
        assert_eq!(
            PlaybackSpeed::default().speed_profile(),
            SpeedProfile::Quiet
        );
        assert_eq!(
            RipSpeed::default().speed_profile(),
            SpeedProfile::Performance
        );
        assert_eq!(
            RipPureRead::default().pure_read_mode(),
            Some(PureReadMode::Perfect)
        );
        assert!(RipPureRead::default().requires_nv_write());
    }

    #[test]
    fn settings_debug_and_clone_shape() {
        let settings = DriveModeSettings::new();
        let clone = settings.clone();
        assert_eq!(settings, clone);
        assert!(format!("{settings:?}").contains("playback_speed: Quiet"));
    }

    #[test]
    fn enum_wire_tokens_are_strict_and_roundtrip() {
        for value in PlaybackSpeed::ALL {
            assert_eq!(PlaybackSpeed::parse(value.as_str()), Some(value));
            assert_eq!(profile_token(value.speed_profile()), value.as_str());
        }
        for value in RipSpeed::ALL {
            assert_eq!(RipSpeed::parse(value.as_str()), Some(value));
            assert_eq!(profile_token(value.speed_profile()), value.as_str());
        }
        for value in RipPureRead::ALL {
            assert_eq!(RipPureRead::parse(value.as_str()), Some(value));
            match value.pure_read_mode() {
                Some(mode) => assert_eq!(pure_read_mode_token(mode), value.as_str()),
                None => assert_eq!(value.as_str(), "off"),
            }
        }
        for invalid in ["", "Quiet", "QUIET", "performance ", "silent", "自动"] {
            assert_eq!(PlaybackSpeed::parse(invalid), None, "{invalid:?}");
            assert_eq!(RipSpeed::parse(invalid), None, "{invalid:?}");
        }
        assert_eq!(RipPureRead::parse("Perfect"), None);
        assert_eq!(RipPureRead::parse("master "), None);
        assert!(!RipPureRead::Off.requires_nv_write());
        assert!(RipPureRead::Master.requires_nv_write());
        assert!(RipPureRead::Perfect.requires_nv_write());
        assert_eq!(RipPureRead::Off.pure_read_mode(), None);
        assert_eq!(RipPureRead::Master.pure_read_mode(), Some(PureReadMode::Master));
        // helper 协议 token 解析辅助与枚举一致。
        for value in PlaybackSpeed::ALL {
            assert_eq!(parse_playback_speed(value.as_str()), Some(value));
        }
        for value in RipPureRead::ALL {
            assert_eq!(parse_rip_pure_read(value.as_str()), Some(value));
        }
        assert_eq!(parse_playback_speed("standard"), None);
    }

    #[test]
    fn serialized_file_is_camel_case_with_lowercase_enums() {
        let root = TempDir::new("drive-settings-serialize");
        let path = settings_file(root.path());
        save_settings(&path, &DriveModeSettings::default(), NOW).expect("保存默认设置");
        let raw = std::fs::read_to_string(&path).expect("读设置文件");
        let value: serde_json::Value = serde_json::from_str(&raw).expect("合法 JSON");
        assert_eq!(value["schema"], DRIVE_MODE_SETTINGS_SCHEMA);
        assert_eq!(value["playbackSpeed"], "quiet");
        assert_eq!(value["ripSpeed"], "performance");
        assert_eq!(value["ripPureRead"], "perfect");
        assert!(value["updatedAt"].is_string(), "保存后应写入 updatedAt");
    }

    // ── 持久化 / 损坏回退 / 非法枚举 ────────────────────────────────────

    #[test]
    fn settings_roundtrip_and_source_user() {
        let root = TempDir::new("drive-settings-roundtrip");
        let update = DriveModeSettingsUpdate {
            playback_speed: Some("performance".to_string()),
            rip_speed: Some("quiet".to_string()),
            rip_pure_read: Some("master".to_string()),
            reset: false,
        };
        let loaded = update_for_root(root.path(), &update, NOW).expect("保存设置");
        assert_eq!(loaded.source, DriveModeSettingsSource::User);
        assert_eq!(loaded.settings.playback_speed, PlaybackSpeed::Performance);
        assert_eq!(loaded.settings.rip_speed, RipSpeed::Quiet);
        assert_eq!(loaded.settings.rip_pure_read, RipPureRead::Master);

        let reloaded = load_for_root(root.path());
        assert_eq!(reloaded.source, DriveModeSettingsSource::User);
        assert!(reloaded.warning.is_none());
        assert_eq!(reloaded.settings, loaded.settings);
        assert_eq!(reloaded.settings.playback_speed, PlaybackSpeed::Performance);
        assert_eq!(reloaded.path, settings_file(root.path()));
    }

    #[test]
    fn missing_file_loads_defaults_without_warning() {
        let root = TempDir::new("drive-settings-missing");
        let loaded = load_for_root(root.path());
        assert_eq!(loaded.source, DriveModeSettingsSource::Default);
        assert_eq!(loaded.settings, DriveModeSettings::default());
        assert!(loaded.warning.is_none());
        assert!(!loaded.path.exists(), "只读加载不得创建文件");
    }

    #[test]
    fn corrupt_json_falls_back_to_default_with_warning() {
        let root = TempDir::new("drive-settings-corrupt");
        std::fs::write(settings_file(root.path()), b"{not json").expect("写坏文件");
        let loaded = load_for_root(root.path());
        assert_eq!(loaded.source, DriveModeSettingsSource::Default);
        assert_eq!(loaded.settings, DriveModeSettings::default());
        let warning = loaded.warning.expect("损坏文件必须有 warning");
        assert!(warning.contains("格式错误"), "{warning}");
    }

    #[test]
    fn invalid_enum_value_in_file_falls_back_to_default() {
        let root = TempDir::new("drive-settings-invalid-enum");
        std::fs::write(
            settings_file(root.path()),
            br#"{"schema":1,"playbackSpeed":"turbo","ripSpeed":"performance","ripPureRead":"perfect"}"#,
        )
        .expect("写非法枚举文件");
        let loaded = load_for_root(root.path());
        assert_eq!(loaded.settings, DriveModeSettings::default(), "非法枚举必须回退默认值");
        assert_eq!(loaded.source, DriveModeSettingsSource::Default);
        assert!(loaded.warning.is_some());
    }

    #[test]
    fn unknown_schema_falls_back_to_default() {
        let root = TempDir::new("drive-settings-schema");
        std::fs::write(
            settings_file(root.path()),
            br#"{"schema":999,"playbackSpeed":"quiet","ripSpeed":"performance","ripPureRead":"perfect"}"#,
        )
        .expect("写未知 schema 文件");
        let loaded = load_for_root(root.path());
        assert_eq!(loaded.settings, DriveModeSettings::default());
        assert_eq!(loaded.source, DriveModeSettingsSource::Default);
        assert!(
            loaded.warning.expect("warning").contains("schema=999"),
            "必须说明 schema 不受支持"
        );
    }

    #[test]
    fn missing_fields_fall_back_to_defaults_but_keep_valid_values() {
        let root = TempDir::new("drive-settings-partial");
        std::fs::write(
            settings_file(root.path()),
            br#"{"ripPureRead":"off"}"#,
        )
        .expect("写部分字段文件");
        let loaded = load_for_root(root.path());
        assert_eq!(loaded.settings.playback_speed, PlaybackSpeed::Quiet);
        assert_eq!(loaded.settings.rip_speed, RipSpeed::Performance);
        assert_eq!(loaded.settings.rip_pure_read, RipPureRead::Off);
        // 文件存在且合法：来源仍是 user（用户显式保存的覆盖）。
        assert_eq!(loaded.source, DriveModeSettingsSource::User);
    }

    #[test]
    fn update_rejects_invalid_enum_values() {
        let current = DriveModeSettings::default();
        for (update, field) in [
            (
                DriveModeSettingsUpdate {
                    playback_speed: Some("turbo".to_string()),
                    ..DriveModeSettingsUpdate::default()
                },
                "playbackSpeed",
            ),
            (
                DriveModeSettingsUpdate {
                    rip_speed: Some("Perfect".to_string()),
                    ..DriveModeSettingsUpdate::default()
                },
                "ripSpeed",
            ),
            (
                DriveModeSettingsUpdate {
                    rip_pure_read: Some("auto".to_string()),
                    ..DriveModeSettingsUpdate::default()
                },
                "ripPureRead",
            ),
        ] {
            let error = update.apply(&current, NOW).expect_err("非法枚举必须拒绝");
            assert!(error.starts_with("[DRIVE_MODE_SETTINGS_INVALID]"), "{error}");
            assert!(error.contains(field), "错误必须指明字段：{error}");
        }
    }

    #[test]
    fn update_partial_fields_keep_other_values() {
        let current = DriveModeSettings {
            playback_speed: PlaybackSpeed::Performance,
            rip_speed: RipSpeed::Quiet,
            rip_pure_read: RipPureRead::Master,
            ..DriveModeSettings::default()
        };
        let update = DriveModeSettingsUpdate {
            rip_pure_read: Some("off".to_string()),
            ..DriveModeSettingsUpdate::default()
        };
        let next = update.apply(&current, NOW).expect("部分更新");
        assert_eq!(next.playback_speed, PlaybackSpeed::Performance);
        assert_eq!(next.rip_speed, RipSpeed::Quiet);
        assert_eq!(next.rip_pure_read, RipPureRead::Off);
    }

    #[test]
    fn reset_removes_file_and_returns_default_source() {
        let root = TempDir::new("drive-settings-reset");
        // 先保存非默认设置。
        update_for_root(
            root.path(),
            &DriveModeSettingsUpdate {
                playback_speed: Some("performance".to_string()),
                ..DriveModeSettingsUpdate::default()
            },
            NOW,
        )
        .expect("保存");
        assert!(settings_file(root.path()).is_file());

        let loaded = update_for_root(
            root.path(),
            &DriveModeSettingsUpdate {
                reset: true,
                ..DriveModeSettingsUpdate::default()
            },
            NOW,
        )
        .expect("恢复默认");
        assert_eq!(loaded.source, DriveModeSettingsSource::Default);
        assert_eq!(loaded.settings, DriveModeSettings::default());
        assert!(
            !settings_file(root.path()).exists(),
            "恢复默认应删除用户覆盖文件"
        );
        // 幂等：再次恢复默认不报错。
        update_for_root(
            root.path(),
            &DriveModeSettingsUpdate {
                reset: true,
                ..DriveModeSettingsUpdate::default()
            },
            NOW,
        )
        .expect("幂等恢复默认");
        // 只读加载也回到默认来源。
        let after = load_for_root(root.path());
        assert_eq!(after.source, DriveModeSettingsSource::Default);
        assert_eq!(after.settings, DriveModeSettings::default());
    }

    #[test]
    fn reset_with_explicit_fields_is_rejected() {
        let error = DriveModeSettingsUpdate {
            reset: true,
            playback_speed: Some("quiet".to_string()),
            ..DriveModeSettingsUpdate::default()
        }
        .apply(&DriveModeSettings::default(), NOW)
        .expect_err("reset 与字段混用必须拒绝");
        assert!(error.starts_with("[DRIVE_MODE_SETTINGS_INVALID]"), "{error}");
    }

    #[test]
    fn update_rebuilds_corrupt_file_from_defaults() {
        let root = TempDir::new("drive-settings-rebuild");
        std::fs::write(settings_file(root.path()), b"{bad").expect("写坏文件");
        let loaded = update_for_root(
            root.path(),
            &DriveModeSettingsUpdate {
                rip_pure_read: Some("off".to_string()),
                ..DriveModeSettingsUpdate::default()
            },
            NOW,
        )
        .expect("用户显式保存应重建");
        assert_eq!(loaded.source, DriveModeSettingsSource::User);
        assert_eq!(loaded.settings.rip_pure_read, RipPureRead::Off);
        // 其它字段回落到默认值（损坏文件不提供有效值）。
        assert_eq!(loaded.settings.playback_speed, PlaybackSpeed::Quiet);
        let reloaded = load_for_root(root.path());
        assert!(reloaded.warning.is_none(), "重建后文件必须合法：{:?}", reloaded.warning);
        assert_eq!(reloaded.settings, loaded.settings);
    }

    #[test]
    fn atomic_save_leaves_no_temporary_files() {
        let root = TempDir::new("drive-settings-atomic");
        let path = settings_file(root.path());
        save_settings(&path, &DriveModeSettings::default(), NOW).expect("保存");
        save_settings(
            &path,
            &DriveModeSettings {
                rip_pure_read: RipPureRead::Off,
                ..DriveModeSettings::default()
            },
            NOW,
        )
        .expect("覆盖保存");
        let names: Vec<String> = std::fs::read_dir(root.path())
            .expect("列目录")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![DRIVE_MODE_SETTINGS_FILE_NAME.to_string()]);
    }

    #[test]
    fn update_for_root_reports_unavailable_when_path_is_directory() {
        // 让设置路径成为目录 → rename 必然失败；必须返回稳定错误码而不是 panic。
        let root = TempDir::new("drive-settings-unavailable");
        std::fs::create_dir_all(settings_file(root.path())).expect("创建同名目录");
        let error = update_for_root(
            root.path(),
            &DriveModeSettingsUpdate {
                rip_speed: Some("quiet".to_string()),
                ..DriveModeSettingsUpdate::default()
            },
            NOW,
        )
        .expect_err("目录无法作为设置文件写入");
        assert!(
            error.starts_with("[DRIVE_MODE_SETTINGS_UNAVAILABLE]"),
            "{error}"
        );
    }
}
