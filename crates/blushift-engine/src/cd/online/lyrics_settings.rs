//! CD 歌词设置（R107）：`lyricsEnabled` / `lyricsMode` / `lyricsEmbedPlain` /
//! `lyricsWriteLrc` 的持久化与法律风险确认。
//!
//! ## 默认值（产品契约）
//!
//! - [`LyricsSettings::default`]：**关闭**（`enabled = false`）、`mode = Plain`、
//!   `embed_plain = true`、`write_lrc = true`；两个可选兼容标签默认关闭
//!   （`UNSYNCEDLYRICS` / `SYNCEDLYRICS`，部分播放器/工具才认，默认不增加体积）。
//! - 打开 `enabled` 必须同时传 `confirmLegal = true`（前端勾选法律提示），
//!   后端强校验（UI 不是唯一防线）；错误码 `CD_LYRICS_RISK_CONFIRM_REQUIRED`。
//!
//! ## 文件
//!
//! `<Blushift 配置根>/cd-lyrics-settings.json`（与 `cd-metadata-settings.json` 同目录；
//! 便携布局回退 `<exe>\data`），原子写（临时文件 + rename）。
//!
//! 详见 [`LYRICS_LEGAL_NOTICE`]。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::deps::env::ProbeEnv;
use crate::deps::manifest;

/// 设置 JSON schema 版本。
pub const LYRICS_SETTINGS_SCHEMA: u32 = 1;
/// 设置文件名。
pub const LYRICS_SETTINGS_FILE_NAME: &str = "cd-lyrics-settings.json";
/// 法律提示（设置卡/文档/README 共用；不内置歌词库、不做镜像/再分发）。
pub const LYRICS_LEGAL_NOTICE: &str = "LRCLIB 歌词来自社区数据库，版权归原作者/权利人所有。歌词功能\
仅用于个人本地归档：Blushift 不内置、不转存、不批量下载、不再分发歌词库；是否获取/写入歌词由你自行\
决定并承担合规责任，请遵守当地著作权法律与 LRCLIB 服务条款。";
/// 每个歌词标签/文件的来源说明（写入 EAC log/JSON 的来源字段）。
pub const LYRICS_SOURCE_LABEL: &str = "LRCLIB (https://lrclib.net)";

/// 歌词写入模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LyricsMode {
    /// 只写纯文本（FLAC `LYRICS`，无时间戳）。
    #[default]
    Plain,
    /// 只写同步歌词（`.lrc` sidecar，可选 `SYNCEDLYRICS` 标签）。
    Synced,
    /// 两者都写（推荐：播放器显示同步、归档保留纯文本）。
    Both,
}

impl LyricsMode {
    /// 稳定字符串（设置文件/前端/日志）。
    pub fn as_str(self) -> &'static str {
        match self {
            LyricsMode::Plain => "plain",
            LyricsMode::Synced => "synced",
            LyricsMode::Both => "both",
        }
    }

    /// 解析（大小写不敏感；未知返回 `None`）。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "plain" | "text" | "unsynced" => Some(LyricsMode::Plain),
            "synced" | "lrc" => Some(LyricsMode::Synced),
            "both" | "all" => Some(LyricsMode::Both),
            _ => None,
        }
    }

    /// 是否包含纯文本歌词。
    pub fn includes_plain(self) -> bool {
        matches!(self, LyricsMode::Plain | LyricsMode::Both)
    }

    /// 是否包含同步歌词。
    pub fn includes_synced(self) -> bool {
        matches!(self, LyricsMode::Synced | LyricsMode::Both)
    }

    /// 中文标签（设置卡/结果页）。
    pub fn label_zh(self) -> &'static str {
        match self {
            LyricsMode::Plain => "纯文本（LYRICS）",
            LyricsMode::Synced => "同步歌词（.lrc）",
            LyricsMode::Both => "两者都写",
        }
    }
}

/// CD 歌词设置（持久化 JSON）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LyricsSettings {
    /// schema 版本（未知版本 → 回退默认并 warning，不静默吞掉）。
    pub schema: u32,
    /// 是否启用可选歌词源（默认 false；启用须法律确认）。
    pub enabled: bool,
    /// 写入模式。
    pub mode: LyricsMode,
    /// 分轨 FLAC 是否写 `LYRICS`（纯文本；默认 true）。
    pub embed_plain: bool,
    /// 同步歌词是否写 `<track>.lrc` sidecar（默认 true）。
    pub write_lrc: bool,
    /// 是否额外写 `UNSYNCEDLYRICS` 兼容标签（默认 false；部分播放器兼容用）。
    pub embed_unsynced_compat: bool,
    /// 是否额外把同步歌词写进 `SYNCEDLYRICS` 标签（默认 false；体积较大）。
    pub embed_synced_tag: bool,
}

impl Default for LyricsSettings {
    fn default() -> Self {
        Self {
            schema: LYRICS_SETTINGS_SCHEMA,
            enabled: false,
            mode: LyricsMode::Plain,
            embed_plain: true,
            write_lrc: true,
            embed_unsynced_compat: false,
            embed_synced_tag: false,
        }
    }
}

impl LyricsSettings {
    /// 默认设置（关闭）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 规范化（schema 回填；未知枚举值由 serde 默认值兜底）。
    pub fn normalized(mut self) -> Self {
        self.schema = LYRICS_SETTINGS_SCHEMA;
        self
    }

    /// 设置校验（当前无非法组合；保留接口给命令层统一错误处理）。
    pub fn validate(&self) -> Result<(), String> {
        Ok(())
    }

    /// 是否真正会产生任何歌词写入（关闭或全部关闭时跳过整条歌词路径）。
    pub fn has_effect(&self) -> bool {
        self.enabled && (self.embed_plain || self.write_lrc)
    }

    /// 一行摘要（设置卡/结果页；不含歌词正文）。
    pub fn summary_line(&self) -> String {
        if !self.enabled {
            return "歌词：已关闭（默认；仅个人使用，不内置歌词库）".to_string();
        }
        let mut parts = vec![format!("歌词：已启用（{}）", self.mode.as_str())];
        if self.embed_plain {
            parts.push("LYRICS 标签".to_string());
        }
        if self.write_lrc {
            parts.push(".lrc sidecar".to_string());
        }
        if self.embed_unsynced_compat {
            parts.push("UNSYNCEDLYRICS".to_string());
        }
        if self.embed_synced_tag {
            parts.push("SYNCEDLYRICS".to_string());
        }
        parts.join(" / ")
    }
}

/// 设置更新（`None` = 保持原值）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LyricsSettingsUpdate {
    /// 启用/关闭歌词。
    pub enabled: Option<bool>,
    /// 写入模式（`plain`/`synced`/`both`）。
    pub mode: Option<String>,
    /// 是否写 `LYRICS`。
    pub embed_plain: Option<bool>,
    /// 是否写 `.lrc`。
    pub write_lrc: Option<bool>,
    /// 是否写 `UNSYNCEDLYRICS`。
    pub embed_unsynced_compat: Option<bool>,
    /// 是否写 `SYNCEDLYRICS`。
    pub embed_synced_tag: Option<bool>,
    /// 法律提示确认（首次启用必填 true）。
    pub confirm_legal: bool,
    /// 现在（审计字段；当前不落盘，保留给后续扩展）。
    pub now: Option<SystemTime>,
}

impl LyricsSettingsUpdate {
    /// 应用到当前设置（校验模式/风险确认；失败返回 `[CODE] message`）。
    pub fn apply(&self, current: &LyricsSettings) -> Result<LyricsSettings, String> {
        let mut next = current.clone().normalized();
        if let Some(enabled) = self.enabled {
            if enabled && !current.enabled && !self.confirm_legal {
                return Err(format!(
                    "[CD_LYRICS_RISK_CONFIRM_REQUIRED] 启用歌词功能必须确认法律提示（仅个人使用、不内置歌词库）：{LYRICS_LEGAL_NOTICE}"
                ));
            }
            next.enabled = enabled;
        }
        if let Some(mode) = self.mode.as_deref() {
            next.mode = LyricsMode::parse(mode).ok_or_else(|| {
                format!(
                    "[CD_LYRICS_SETTINGS_INVALID] 歌词模式 {mode:?} 非法（只接受 plain/synced/both）"
                )
            })?;
        }
        if let Some(value) = self.embed_plain {
            next.embed_plain = value;
        }
        if let Some(value) = self.write_lrc {
            next.write_lrc = value;
        }
        if let Some(value) = self.embed_unsynced_compat {
            next.embed_unsynced_compat = value;
        }
        if let Some(value) = self.embed_synced_tag {
            next.embed_synced_tag = value;
        }
        next.validate()?;
        Ok(next)
    }
}

/// 设置读写错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LyricsSettingsError {
    /// IO 失败。
    Io {
        /// 路径。
        path: PathBuf,
        /// 原因。
        message: String,
    },
    /// JSON 解析/校验失败。
    Json {
        /// 路径。
        path: PathBuf,
        /// 原因。
        message: String,
    },
    /// schema 不受支持。
    UnsupportedSchema {
        /// 文件中的版本。
        found: u32,
        /// 期望版本。
        expected: u32,
    },
}

impl LyricsSettingsError {
    /// 稳定错误码（UI 分支/日志）。
    pub fn code(&self) -> &'static str {
        match self {
            LyricsSettingsError::Io { .. } => "CD_LYRICS_SETTINGS_IO",
            LyricsSettingsError::Json { .. } => "CD_LYRICS_SETTINGS_INVALID",
            LyricsSettingsError::UnsupportedSchema { .. } => "CD_LYRICS_SETTINGS_SCHEMA",
        }
    }
}

impl std::fmt::Display for LyricsSettingsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, message } => write!(
                formatter,
                "歌词设置读写失败（{}）：{message}",
                path.display()
            ),
            Self::Json { path, message } => {
                write!(
                    formatter,
                    "歌词设置格式错误（{}）：{message}",
                    path.display()
                )
            }
            Self::UnsupportedSchema { found, expected } => write!(
                formatter,
                "歌词设置 schema={found} 不受支持（期望 {expected}）；已回退默认设置"
            ),
        }
    }
}

impl std::error::Error for LyricsSettingsError {}

/// 设置文件路径：优先 `%LOCALAPPDATA%\Blushift`，便携布局回退 `<exe>\data`
/// （与 `cd-metadata-settings.json` 同目录）。
pub fn settings_path(env: &ProbeEnv) -> PathBuf {
    env.blushift_root()
        .unwrap_or_else(|| env.portable_data_dir())
        .join(LYRICS_SETTINGS_FILE_NAME)
}

/// 读取设置（文件不存在 → 默认值；损坏 → 结构化错误，由调用方回退）。
pub fn load_settings(path: &Path) -> Result<LyricsSettings, LyricsSettingsError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LyricsSettings::default());
        }
        Err(error) => {
            return Err(LyricsSettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            });
        }
    };
    let mut settings: LyricsSettings =
        serde_json::from_slice(&bytes).map_err(|error| LyricsSettingsError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    if settings.schema != LYRICS_SETTINGS_SCHEMA {
        return Err(LyricsSettingsError::UnsupportedSchema {
            found: settings.schema,
            expected: LYRICS_SETTINGS_SCHEMA,
        });
    }
    settings = settings.normalized();
    Ok(settings)
}

/// 原子写入设置（同目录临时文件 + rename；失败不留半截 JSON）。
pub fn save_settings(path: &Path, settings: &LyricsSettings) -> Result<(), LyricsSettingsError> {
    let settings = settings.clone().normalized();
    settings
        .validate()
        .map_err(|message| LyricsSettingsError::Json {
            path: path.to_path_buf(),
            message,
        })?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| LyricsSettingsError::Io {
            path: parent.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let mut json =
        serde_json::to_string_pretty(&settings).map_err(|error| LyricsSettingsError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{}.tmp-{}",
        LYRICS_SETTINGS_FILE_NAME,
        manifest::unique_suffix()
    ));
    let write = (|| -> std::io::Result<()> {
        fs::write(&tmp, json.as_bytes())?;
        fs::rename(&tmp, path)
    })();
    match write {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(LyricsSettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })
        }
    }
}

/// 读取当前环境设置（损坏/未知 schema → 默认值 + warning，不阻塞 CD 页）。
pub fn load_for_env(env: &ProbeEnv) -> (LyricsSettings, PathBuf, Option<String>) {
    let path = settings_path(env);
    match load_settings(&path) {
        Ok(settings) => (settings, path, None),
        Err(error) => (LyricsSettings::default(), path, Some(error.to_string())),
    }
}

/// 应用更新并落盘（返回新设置 + 路径）。
pub fn update_for_env(
    env: &ProbeEnv,
    update: &LyricsSettingsUpdate,
) -> Result<(LyricsSettings, PathBuf), String> {
    let path = settings_path(env);
    let current = load_settings(&path).unwrap_or_default();
    let next = update.apply(&current)?;
    save_settings(&path, &next).map_err(|error| format!("[{}] {error}", error.code()))?;
    Ok((next, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "blushift-r107-lyrics-settings-{}-{name}.json",
            std::process::id()
        ))
    }

    #[test]
    fn r107_default_is_disabled_with_legal_safe_defaults() {
        let settings = LyricsSettings::default();
        assert!(!settings.enabled, "歌词默认必须关闭");
        assert_eq!(settings.mode, LyricsMode::Plain);
        assert!(settings.embed_plain);
        assert!(settings.write_lrc);
        assert!(!settings.embed_unsynced_compat);
        assert!(!settings.embed_synced_tag);
        assert!(!settings.has_effect());
        assert!(settings.summary_line().contains("已关闭"));
        assert!(LYRICS_LEGAL_NOTICE.contains("个人"));
        assert!(LYRICS_LEGAL_NOTICE.contains("不内置"));
    }

    #[test]
    fn r107_mode_parse_and_includes() {
        assert_eq!(LyricsMode::parse("plain"), Some(LyricsMode::Plain));
        assert_eq!(LyricsMode::parse("SYNCED"), Some(LyricsMode::Synced));
        assert_eq!(LyricsMode::parse("both"), Some(LyricsMode::Both));
        assert_eq!(LyricsMode::parse("bogus"), None);
        assert!(LyricsMode::Both.includes_plain() && LyricsMode::Both.includes_synced());
        assert!(LyricsMode::Synced.includes_synced() && !LyricsMode::Synced.includes_plain());
    }

    #[test]
    fn r107_enable_requires_legal_confirmation() {
        let current = LyricsSettings::default();
        let denied = LyricsSettingsUpdate {
            enabled: Some(true),
            confirm_legal: false,
            ..LyricsSettingsUpdate::default()
        };
        let error = denied.apply(&current).unwrap_err();
        assert!(
            error.starts_with("[CD_LYRICS_RISK_CONFIRM_REQUIRED]"),
            "{error}"
        );
        let allowed = LyricsSettingsUpdate {
            enabled: Some(true),
            confirm_legal: true,
            ..LyricsSettingsUpdate::default()
        };
        let next = allowed.apply(&current).unwrap();
        assert!(next.enabled && next.has_effect());
        // 已启用后调整其它字段不需要再次确认。
        let tweak = LyricsSettingsUpdate {
            mode: Some("both".to_string()),
            ..LyricsSettingsUpdate::default()
        };
        let next = tweak.apply(&next).unwrap();
        assert_eq!(next.mode, LyricsMode::Both);
        // 非法模式拒绝。
        let bad = LyricsSettingsUpdate {
            mode: Some("everything".to_string()),
            ..LyricsSettingsUpdate::default()
        };
        assert!(
            bad.apply(&current)
                .unwrap_err()
                .contains("CD_LYRICS_SETTINGS_INVALID")
        );
    }

    #[test]
    fn r107_save_and_load_roundtrip() {
        // 独立临时目录：断言原子写不残留临时文件（同目录只有一个设置文件）。
        let dir = std::env::temp_dir().join(format!(
            "blushift-r107-lyrics-settings-dir-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(LYRICS_SETTINGS_FILE_NAME);
        assert_eq!(load_settings(&path).unwrap(), LyricsSettings::default());
        let settings = LyricsSettings {
            enabled: true,
            mode: LyricsMode::Both,
            embed_plain: true,
            write_lrc: true,
            embed_unsynced_compat: true,
            embed_synced_tag: true,
            ..LyricsSettings::default()
        };
        save_settings(&path, &settings).unwrap();
        let loaded = load_settings(&path).unwrap();
        assert_eq!(loaded, settings);
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert_eq!(entries.len(), 1, "只应留下最终设置文件：{entries:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r107_corrupt_json_and_unknown_schema_are_errors() {
        let path = temp_path("corrupt");
        std::fs::write(&path, b"{not json").unwrap();
        let error = load_settings(&path).unwrap_err();
        assert_eq!(error.code(), "CD_LYRICS_SETTINGS_INVALID");
        std::fs::write(&path, br#"{"schema": 99, "enabled": true}"#).unwrap();
        let error = load_settings(&path).unwrap_err();
        assert_eq!(error.code(), "CD_LYRICS_SETTINGS_SCHEMA");
        assert!(error.to_string().contains("回退默认"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn r107_json_omitted_fields_use_defaults() {
        // 旧版本/手写文件缺字段时安全降级（而不是解析失败）。
        let path = temp_path("minimal");
        std::fs::write(&path, br#"{"schema": 1, "enabled": false}"#).unwrap();
        let loaded = load_settings(&path).unwrap();
        assert!(!loaded.enabled);
        assert_eq!(loaded.mode, LyricsMode::Plain);
        assert!(loaded.embed_plain && loaded.write_lrc);
        let _ = std::fs::remove_file(&path);
    }
}
