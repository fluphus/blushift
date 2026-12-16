//! CD 元数据源设置（R89–R92）：本地 JSON 持久化 + 自动查询/多源开关。
//!
//! 设置文件：`%LOCALAPPDATA%\Blushift\cd-metadata-settings.json`（便携布局回退
//! `<exe>\data\cd-metadata-settings.json`）。与依赖设置（`settings.json`）、mpv
//! 设置（`mpv-settings.json`）分文件，避免不同模块互相覆盖。
//!
//! ## 安全边界（Discogs token）
//!
//! - `discogsToken` 是**个人 access token**：只存本地设置文件、只在请求头
//!   `Authorization: Discogs token=…` 中使用，**绝不写日志/错误消息/遥测**；
//! - 本模块的 `Debug` 实现把 token 替换为 `<redacted>`；错误消息只含路径/格式，
//!   不含 token 内容；
//! - 前端 DTO 只返回 `discogsTokenConfigured: bool`（不回传明文 token），保存/
//!   清除都是显式操作。

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::cd::online::metadata::{AUTO_LOOKUP_BEFORE_RIP_TIMEOUT_MS, MetadataSource};
use crate::deps::env::ProbeEnv;
use crate::deps::manifest;

/// 设置文件 schema 版本（未来不兼容变更时递增）。
pub const METADATA_SETTINGS_SCHEMA: u32 = 1;
/// 设置文件名。
pub const METADATA_SETTINGS_FILE_NAME: &str = "cd-metadata-settings.json";
/// Discogs token 最大长度（官方 token 远短于此；防超长垃圾写入）。
pub const MAX_DISCOGS_TOKEN_LEN: usize = 256;
/// 抓轨前自动查询的有界超时（15 s；与 metadata.rs `AUTO_LOOKUP_BEFORE_RIP_TIMEOUT_MS` 同源）。
pub const AUTO_LOOKUP_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(AUTO_LOOKUP_BEFORE_RIP_TIMEOUT_MS);
/// 默认 iTunes storefront（无法判定系统区域时）。
pub const DEFAULT_ITUNES_STOREFRONT: &str = "us";
/// 默认来源优先级（MusicBrainz 优先）。
pub const DEFAULT_SOURCE_PRIORITY: [&str; 3] = ["musicbrainz", "discogs", "itunes"];

/// CD 元数据源设置（持久化 JSON；camelCase）。
///
/// **`Debug` 手工实现**：`discogs_token` 永远输出 `<redacted>`，防止设置结构被
/// `{:?}` 写进日志/错误面板时泄漏个人 token。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CdMetadataSettings {
    /// schema 版本。
    pub schema: u32,
    /// 探测 TOC 成功后自动查询元数据（默认 false）。
    pub auto_lookup_metadata: bool,
    /// 开始抓轨时若元数据为空，用有界超时（15 s）自动查询（默认 false）。
    pub auto_lookup_before_rip: bool,
    /// 是否启用 Discogs 第二源（默认 false；需要 token）。
    pub discogs_enabled: bool,
    /// Discogs token 的 **DPAPI 密文**（base64；持久化字段；明文不落盘）。
    #[serde(
        default,
        rename = "discogsTokenEncrypted",
        skip_serializing_if = "Option::is_none"
    )]
    pub discogs_token_encrypted: Option<String>,
    /// Discogs 个人 access token **明文（仅内存）**：绝不序列化/写日志/回传前端。
    #[serde(skip)]
    pub discogs_token: Option<String>,
    /// token 解密/迁移警告（不包含 token 内容）。
    #[serde(skip)]
    pub token_warning: Option<String>,
    /// R89 旧版明文 token 字段（只读迁移；保存时删除）。
    #[serde(default, rename = "discogsToken", skip_serializing)]
    pub(crate) legacy_discogs_token: Option<String>,
    /// 是否启用 iTunes Search API（默认 true；公开无需 key）。
    pub itunes_enabled: bool,
    /// iTunes storefront（小写两位国家码；默认跟随系统区域）。
    pub itunes_storefront: String,
    /// iTunes 是否作为封面候选源（默认 true；仍需用户确认/fetchCover 才下载）。
    pub itunes_cover_candidates: bool,
    /// 实验性平台 URL 源（默认 false；开启需二次确认风险）。
    pub experimental_platform_sources: bool,
    /// 来源优先级（来源 id；默认 MusicBrainz > Discogs > iTunes）。
    pub source_priority: Vec<String>,
    /// 最近更新时间（UTC ISO-8601）。
    pub updated_at: Option<String>,
}

impl fmt::Debug for CdMetadataSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CdMetadataSettings")
            .field("schema", &self.schema)
            .field("auto_lookup_metadata", &self.auto_lookup_metadata)
            .field("auto_lookup_before_rip", &self.auto_lookup_before_rip)
            .field("discogs_enabled", &self.discogs_enabled)
            .field(
                "discogs_token_encrypted",
                &self
                    .discogs_token_encrypted
                    .as_ref()
                    .map(|_| "<redacted-dpapi>"),
            )
            .field(
                "discogs_token",
                &redacted_token(self.discogs_token.as_deref()),
            )
            .field("token_warning", &self.token_warning)
            .field("itunes_enabled", &self.itunes_enabled)
            .field("itunes_storefront", &self.itunes_storefront)
            .field("itunes_cover_candidates", &self.itunes_cover_candidates)
            .field(
                "experimental_platform_sources",
                &self.experimental_platform_sources,
            )
            .field("source_priority", &self.source_priority)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl Default for CdMetadataSettings {
    fn default() -> Self {
        Self {
            schema: METADATA_SETTINGS_SCHEMA,
            auto_lookup_metadata: false,
            auto_lookup_before_rip: false,
            discogs_enabled: false,
            discogs_token_encrypted: None,
            discogs_token: None,
            token_warning: None,
            legacy_discogs_token: None,
            itunes_enabled: true,
            itunes_storefront: DEFAULT_ITUNES_STOREFRONT.to_owned(),
            itunes_cover_candidates: true,
            experimental_platform_sources: false,
            source_priority: DEFAULT_SOURCE_PRIORITY
                .iter()
                .map(|id| (*id).to_owned())
                .collect(),
            updated_at: None,
        }
    }
}

impl CdMetadataSettings {
    /// 默认设置。
    pub fn new() -> Self {
        Self::default()
    }

    /// Discogs token 是否已配置（内存明文可用，或已有 DPAPI 密文待解密）。
    pub fn discogs_token_configured(&self) -> bool {
        self.discogs_token
            .as_deref()
            .map(str::trim)
            .is_some_and(|token| !token.is_empty())
            || self.discogs_token_encrypted.is_some()
    }

    /// 规范化后的来源优先级（未知 id 丢弃，缺失的已知来源按默认顺序补到末尾）。
    pub fn effective_source_priority(&self) -> Vec<MetadataSource> {
        normalize_source_priority(&self.source_priority)
    }

    /// 规范化（加载/保存前统一调用；不改变语义；迁移 R89 旧版明文 token）。
    pub fn normalized(mut self) -> Self {
        self.schema = METADATA_SETTINGS_SCHEMA;
        self.itunes_storefront = normalize_storefront(&self.itunes_storefront)
            .unwrap_or_else(|| DEFAULT_ITUNES_STOREFRONT.to_owned());
        if self.discogs_token.is_none() {
            if let Some(legacy) = self.legacy_discogs_token.take() {
                self.discogs_token = Some(legacy);
                self.token_warning = Some(
                    {
                        #[cfg(windows)]
                        {
                            "检测到尚未加密的 Discogs token：已加载到内存，保存设置后将使用 Windows DPAPI 加密存储"
                        }
                        #[cfg(not(windows))]
                        {
                            "检测到尚未加密的 Discogs token：已加载到内存，保存设置后将使用 Linux owner-only（0600）存储"
                        }
                    }
                    .to_owned(),
                );
            }
        }
        self.discogs_token = normalize_discogs_token(self.discogs_token);
        self.source_priority = self
            .effective_source_priority()
            .into_iter()
            .map(|source| source.id().to_owned())
            .collect();
        self
    }

    /// 把内存明文 token 加密进 `discogs_token_encrypted` 并清除明文（保存前调用）。
    fn encrypt_token(&mut self) -> Result<(), String> {
        let Some(token) = self.discogs_token.take() else {
            return Ok(());
        };
        let token = token.trim().to_owned();
        if token.is_empty() {
            self.discogs_token_encrypted = None;
            return Ok(());
        }
        let encrypted = dpapi::protect(&token).map_err(|error| {
            format!(
                "[CD_METADATA_TOKEN_PROTECT_FAILED] Discogs token 无法用平台安全存储编码（{error}）：为避免明文落盘，已拒绝保存 token"
            )
        })?;
        self.discogs_token_encrypted = Some(encrypted);
        self.discogs_token = None;
        self.legacy_discogs_token = None;
        Ok(())
    }

    /// 把持久化的 DPAPI 密文解密到内存明文（加载后调用；失败只写 warning）。
    fn decrypt_token(&mut self) {
        let Some(encrypted) = self.discogs_token_encrypted.clone() else {
            return;
        };
        match dpapi::unprotect(&encrypted) {
            Ok(token) => {
                self.discogs_token = normalize_discogs_token(Some(token));
            }
            Err(error) => {
                self.token_warning = Some(format!(
                    "Discogs token 解密失败（{error}）：请到设置中重新保存 token（密文保留，不会回退明文）"
                ));
            }
        }
    }

    /// 校验（保存前；错误消息不含 token 内容）。
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != METADATA_SETTINGS_SCHEMA {
            return Err(format!(
                "[CD_METADATA_SETTINGS_INVALID] 设置 schema={} 不受支持（期望 {METADATA_SETTINGS_SCHEMA}）",
                self.schema
            ));
        }
        if let Some(token) = &self.discogs_token {
            if !is_valid_discogs_token(token) {
                return Err(
                    "[CD_METADATA_SETTINGS_INVALID] Discogs token 格式非法（只允许 1–256 个可见 ASCII 字符，不能含空白）"
                        .to_owned(),
                );
            }
        }
        normalize_storefront(&self.itunes_storefront).ok_or_else(|| {
            format!(
                "[CD_METADATA_SETTINGS_INVALID] iTunes storefront 必须是两位国家码（如 us / jp / gb；收到 {:?}）",
                self.itunes_storefront
            )
        })?;
        if self.discogs_enabled && !self.discogs_token_configured() {
            // 允许保存（用户可能稍后填 token），但 UI/查询时按禁用处理。
        }
        Ok(())
    }
}

/// 设置更新请求（命令层；`None` = 保持原值）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CdMetadataSettingsUpdate {
    /// 自动查询（TOC 成功后）。
    pub auto_lookup_metadata: Option<bool>,
    /// 抓轨前自动查询。
    pub auto_lookup_before_rip: Option<bool>,
    /// Discogs 开关。
    pub discogs_enabled: Option<bool>,
    /// 新 Discogs token（`Some("")` = 清除；`None` = 保持不变）。
    pub discogs_token: Option<String>,
    /// 显式清除 Discogs token（优先于 `discogs_token`）。
    pub clear_discogs_token: bool,
    /// iTunes 开关。
    pub itunes_enabled: Option<bool>,
    /// iTunes storefront。
    pub itunes_storefront: Option<String>,
    /// iTunes 封面候选。
    pub itunes_cover_candidates: Option<bool>,
    /// 实验性平台源开关（开启必须同时 `confirm_experimental_risk=true`）。
    pub experimental_platform_sources: Option<bool>,
    /// 风险二次确认（仅开启实验性源时必填）。
    pub confirm_experimental_risk: bool,
    /// 来源优先级（来源 id 列表；可只传部分列表，缺失来源按默认顺序补齐）。
    pub source_priority: Option<Vec<String>>,
}

impl CdMetadataSettingsUpdate {
    /// 应用更新（纯函数；不写盘）。
    pub fn apply(
        &self,
        current: &CdMetadataSettings,
        now: SystemTime,
    ) -> Result<CdMetadataSettings, String> {
        let mut next = current.clone();
        if let Some(value) = self.auto_lookup_metadata {
            next.auto_lookup_metadata = value;
        }
        if let Some(value) = self.auto_lookup_before_rip {
            next.auto_lookup_before_rip = value;
        }
        if let Some(value) = self.itunes_enabled {
            next.itunes_enabled = value;
        }
        if let Some(value) = self.itunes_cover_candidates {
            next.itunes_cover_candidates = value;
        }
        if let Some(value) = self.discogs_enabled {
            next.discogs_enabled = value;
        }
        if let Some(storefront) = &self.itunes_storefront {
            next.itunes_storefront = storefront.clone();
        }
        if self.clear_discogs_token {
            // 显式清除：明文与密文都清掉（否则密文残留会让「已配置」继续为真）。
            next.discogs_token = None;
            next.discogs_token_encrypted = None;
        } else if let Some(token) = &self.discogs_token {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                next.discogs_token = None;
                next.discogs_token_encrypted = None;
            } else {
                next.discogs_token = Some(trimmed.to_owned());
                // 新 token 保存时重新 DPAPI 加密（旧密文作废）。
                next.discogs_token_encrypted = None;
            }
        }
        if let Some(priority) = &self.source_priority {
            next.source_priority = normalize_source_priority_ids(priority);
        }
        if let Some(enabled) = self.experimental_platform_sources {
            if enabled && !self.confirm_experimental_risk {
                return Err(
                    "[CD_METADATA_RISK_CONFIRM_REQUIRED] 开启实验性平台 URL 源需要二次确认风险：仅在你理解平台 ToS/页面结构变化/可能被限流、且仅用于个人离线元数据整理时继续"
                        .to_owned(),
                );
            }
            next.experimental_platform_sources = enabled;
        }
        next.schema = METADATA_SETTINGS_SCHEMA;
        next.updated_at = Some(manifest::system_time_to_iso8601(now));
        let next = next.normalized();
        next.validate()?;
        Ok(next)
    }
}

/// 设置读取/写入错误（消息不含 token）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataSettingsError {
    /// 文件 IO 失败。
    Io {
        /// 路径。
        path: PathBuf,
        /// 错误描述。
        message: String,
    },
    /// JSON 解析失败。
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

impl fmt::Display for MetadataSettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => {
                write!(
                    formatter,
                    "CD 元数据设置读取/写入失败（{}）：{message}",
                    path.display()
                )
            }
            Self::Json { path, message } => {
                write!(
                    formatter,
                    "CD 元数据设置格式错误（{}）：{message}",
                    path.display()
                )
            }
            Self::UnsupportedSchema { found, expected } => write!(
                formatter,
                "CD 元数据设置 schema={found} 不受支持（期望 {expected}）；已回退默认设置"
            ),
        }
    }
}

impl std::error::Error for MetadataSettingsError {}

/// 设置文件路径：优先 `%LOCALAPPDATA%\Blushift`，便携布局回退 `<exe>\data`。
pub fn settings_path(env: &ProbeEnv) -> PathBuf {
    env.blushift_root()
        .unwrap_or_else(|| env.portable_data_dir())
        .join(METADATA_SETTINGS_FILE_NAME)
}

/// 读取设置（文件不存在 → 默认值；损坏 → 结构化错误，由调用方回退）。
pub fn load_settings(path: &Path) -> Result<CdMetadataSettings, MetadataSettingsError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CdMetadataSettings::default());
        }
        Err(error) => {
            return Err(MetadataSettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            });
        }
    };
    let mut settings: CdMetadataSettings =
        serde_json::from_slice(&bytes).map_err(|error| MetadataSettingsError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    if settings.schema != METADATA_SETTINGS_SCHEMA {
        return Err(MetadataSettingsError::UnsupportedSchema {
            found: settings.schema,
            expected: METADATA_SETTINGS_SCHEMA,
        });
    }
    settings.decrypt_token();
    Ok(settings.normalized())
}

/// 原子写入设置（同目录临时文件 + rename；失败不留半截 JSON）。
pub fn save_settings(
    path: &Path,
    settings: &CdMetadataSettings,
) -> Result<(), MetadataSettingsError> {
    let mut settings = settings.clone().normalized();
    settings
        .validate()
        .map_err(|message| MetadataSettingsError::Json {
            path: path.to_path_buf(),
            message,
        })?;
    // 明文 token 只存在于内存；落盘前必须 DPAPI 加密（失败则拒绝保存，绝不写明文）。
    settings
        .encrypt_token()
        .map_err(|message| MetadataSettingsError::Json {
            path: path.to_path_buf(),
            message,
        })?;
    self::write_settings_json(path, &settings)
}

/// 原子写入设置 JSON（内部：临时文件 + rename）。
fn write_settings_json(
    path: &Path,
    settings: &CdMetadataSettings,
) -> Result<(), MetadataSettingsError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| MetadataSettingsError::Io {
            path: parent.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let mut json =
        serde_json::to_string_pretty(&settings).map_err(|error| MetadataSettingsError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{}.tmp-{}",
        METADATA_SETTINGS_FILE_NAME,
        manifest::unique_suffix()
    ));
    let write = (|| -> std::io::Result<()> {
        write_private_settings_file(&tmp, json.as_bytes())?;
        fs::rename(&tmp, path)?;
        // rename 保留临时文件权限；再强制一次（防御旧目标权限/文件系统差异）。
        #[cfg(unix)]
        enforce_owner_only_permissions(path)?;
        Ok(())
    })();
    match write {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(MetadataSettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })
        }
    }
}

/// 写设置临时文件：Unix 以 `0600` 创建（token 密文所在文件绝不 group/world 可读）。
fn write_private_settings_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes)
    }
}

/// Unix：把设置文件权限强制为 `0600`。
#[cfg(unix)]
fn enforce_owner_only_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

/// 读取当前环境设置（损坏/未知 schema → 默认值 + warning，不阻塞 CD 页）。
pub fn load_for_env(env: &ProbeEnv) -> (CdMetadataSettings, PathBuf, Option<String>) {
    let path = settings_path(env);
    match load_settings(&path) {
        Ok(settings) => (settings, path, None),
        Err(error) => (CdMetadataSettings::default(), path, Some(error.to_string())),
    }
}

/// 应用更新并落盘（返回新设置 + 路径）。
pub fn update_for_env(
    env: &ProbeEnv,
    update: &CdMetadataSettingsUpdate,
    now: SystemTime,
) -> Result<(CdMetadataSettings, PathBuf), String> {
    let path = settings_path(env);
    let current = load_settings(&path).unwrap_or_default();
    let next = update.apply(&current, now)?;
    save_settings(&path, &next).map_err(|error| error.to_string())?;
    Ok((next, path))
}

/// 规范化来源 id 列表：未知 id 丢弃、去重；缺失的已知来源按默认顺序补到末尾。
pub fn normalize_source_priority_ids(ids: &[String]) -> Vec<String> {
    normalize_source_priority(ids)
        .into_iter()
        .map(|source| source.id().to_owned())
        .collect()
}

/// 规范化来源优先级（[`MetadataSource`] 列表）。
pub fn normalize_source_priority(ids: &[String]) -> Vec<MetadataSource> {
    let mut normalized: Vec<MetadataSource> = Vec::new();
    for id in ids {
        if let Some(source) = MetadataSource::parse(id) {
            if !normalized.contains(&source) {
                normalized.push(source);
            }
        }
    }
    for source in MetadataSource::default_priority() {
        if !normalized.contains(&source) {
            normalized.push(source);
        }
    }
    normalized
}

/// 规范化 storefront：两位 ASCII 字母 → 小写；其它 → `None`。
pub fn normalize_storefront(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.len() == 2 && trimmed.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

/// 由系统区域设置推导 storefront（纯函数：`BCP-47` / `POSIX` locale → 两位国家码）。
///
/// 例：`zh-CN` → `cn`、`ja_JP.UTF-8` → `jp`、`en_US` → `us`、`C` → `None`。
pub fn storefront_for_locale(locale: &str) -> Option<String> {
    let locale = locale.trim();
    if locale.is_empty() || locale.eq_ignore_ascii_case("c") || locale.eq_ignore_ascii_case("posix")
    {
        return None;
    }
    let mut parts = locale.split(['-', '_']);
    let language = parts.next().unwrap_or_default();
    if let Some(region) = parts.next() {
        // `en-US-u-va-posix` / `zh-Hant-TW` 之类：优先找第一个两位字母的段。
        if let Some(storefront) = normalize_storefront(region) {
            return Some(storefront);
        }
        for part in parts {
            if let Some(storefront) = normalize_storefront(part) {
                return Some(storefront);
            }
        }
        // 中文（无区域）：优先大陆 storefront；日文 → jp。
        return match language.to_ascii_lowercase().as_str() {
            "zh" => Some("cn".to_owned()),
            "ja" => Some("jp".to_owned()),
            _ => None,
        };
    }
    match language.to_ascii_lowercase().as_str() {
        "zh" => Some("cn".to_owned()),
        "ja" => Some("jp".to_owned()),
        "ko" => Some("kr".to_owned()),
        "en" => Some("us".to_owned()),
        _ => None,
    }
}

/// 系统 storefront：只读注册表 `HKCU\Control Panel\International\LocaleName`，
/// 回退 `LANG`/`LC_ALL` 环境变量，最后回退 `us`。
///
/// 只读本地注册表/环境变量：不联网、不写任何位置。
pub fn system_storefront() -> String {
    // Linux/L0 平台化：注册表只在 Windows 目标编译；非 Windows 直接走下面的 LANG/LC_ALL 回退。
    #[cfg(windows)]
    let registry_locale = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey("Control Panel\\International")
        .ok()
        .and_then(|key| key.get_value::<String, _>("LocaleName").ok());
    #[cfg(not(windows))]
    let registry_locale: Option<String> = None;
    if let Some(storefront) = registry_locale.as_deref().and_then(storefront_for_locale) {
        return storefront;
    }
    for key in ["LANG", "LC_ALL", "LC_MESSAGES"] {
        if let Ok(value) = std::env::var(key) {
            if let Some(storefront) = storefront_for_locale(&value) {
                return storefront;
            }
        }
    }
    DEFAULT_ITUNES_STOREFRONT.to_owned()
}

/// Discogs token 规范化：trim；空 → `None`；超长截断（防御，不解析内容）。
pub fn normalize_discogs_token(token: Option<String>) -> Option<String> {
    token
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty())
        .map(|token| token.chars().take(MAX_DISCOGS_TOKEN_LEN).collect())
}

/// Discogs token 合法性：1–256 个可见 ASCII 且无空白。
pub fn is_valid_discogs_token(token: &str) -> bool {
    let token = token.trim();
    !token.is_empty()
        && token.len() <= MAX_DISCOGS_TOKEN_LEN
        && token
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !byte.is_ascii_whitespace())
}

/// 打码后的 token 展示（诊断用，永不返回明文）。
pub fn redacted_token(token: Option<&str>) -> Option<String> {
    token.map(|token| {
        if token.is_empty() {
            "<empty>".to_owned()
        } else {
            "<redacted>".to_owned()
        }
    })
}

// ----------------------------------------------------------------------
// Windows DPAPI：Discogs token 加密存储（明文不落盘）
// ----------------------------------------------------------------------

/// Windows DPAPI 封装：`CryptProtectData`/`CryptUnprotectData`（当前用户绑定）。
///
/// - 密文只能由**同一 Windows 用户**解密；换用户/换机器无法解密（按「token 丢失，
///   请重新保存」处理，不回退明文）；
/// - 使用固定 entropy（应用内标识）提高隔离性，`CRYPTPROTECT_UI_FORBIDDEN` 保证
///   后台保存不会弹 UI；
/// - Linux 由下方非 Windows 子模块使用 `linux-0600:` 前缀 + base64 的 owner-only 存储
///   （文件权限由 [`write_settings_json`] 强制 `0600`）。
#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;
    use std::ptr;

    use base64::Engine as _;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    // 只链接系统 DLL 的 DPAPI 符号；不新增 Rust 依赖。
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    /// 应用内固定 entropy（与 token 一起参与加密；不随文件分发）。
    const ENTROPY: &[u8] = b"Blushift.CdMetadata.DiscogsToken.v1";

    fn blob(bytes: &[u8]) -> DataBlob {
        DataBlob {
            cb_data: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
            pb_data: bytes.as_ptr().cast_mut(),
        }
    }

    /// 释放 DPAPI 分配的输出了解内存（`LocalFree`）。
    ///
    /// # Safety
    /// `data` 必须是系统 API 成功返回的 DATA_BLOB（`pb_data` 由 `LocalAlloc` 分配）。
    unsafe fn free_output(data: &DataBlob) {
        if !data.pb_data.is_null() {
            // SAFETY: DPAPI 输出缓冲区由 LocalAlloc 分配，用 LocalFree 释放。
            unsafe {
                LocalFree(data.pb_data.cast::<c_void>());
            }
        }
    }

    fn last_error(context: &str) -> String {
        format!(
            "{context}（Win32 错误码 {}）",
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
        )
    }

    /// 加密明文 token → base64（DPAPI blob）。
    pub fn protect(plaintext: &str) -> Result<String, String> {
        let input = blob(plaintext.as_bytes());
        let entropy = blob(ENTROPY);
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        // SAFETY: 输入/输出均为有效指针；输出由系统分配，成功后 LocalFree。
        let ok = unsafe {
            CryptProtectData(
                &input,
                ptr::null(),
                &entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(last_error("CryptProtectData 失败"));
        }
        // SAFETY: 成功时 pb_data/cb_data 描述系统分配的缓冲区。
        let bytes = unsafe {
            if output.pb_data.is_null() || output.cb_data == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
            }
        };
        // SAFETY: 输出缓冲区由系统分配。
        unsafe { free_output(&output) };
        Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    /// base64（DPAPI blob）→ 明文 token。
    pub fn unprotect(encoded: &str) -> Result<String, String> {
        let ciphertext = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .map_err(|error| format!("DPAPI 密文 base64 解析失败：{error}"))?;
        if ciphertext.is_empty() {
            return Err("DPAPI 密文为空".to_owned());
        }
        let input = blob(&ciphertext);
        let entropy = blob(ENTROPY);
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let mut description: *mut u16 = ptr::null_mut();
        // SAFETY: 输入/输出均为有效指针；输出由系统分配，成功后 LocalFree。
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                &mut description,
                &entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if !description.is_null() {
            // SAFETY: 系统分配的说明字符串，用 LocalFree 释放。
            unsafe {
                LocalFree(description.cast::<c_void>());
            }
        }
        if ok == 0 {
            return Err(last_error("CryptUnprotectData 失败"));
        }
        // SAFETY: 成功时 pb_data/cb_data 描述系统分配的缓冲区。
        let bytes = unsafe {
            if output.pb_data.is_null() || output.cb_data == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
            }
        };
        // SAFETY: 输出缓冲区由系统分配。
        unsafe { free_output(&output) };
        String::from_utf8(bytes).map_err(|error| format!("DPAPI 明文不是 UTF-8：{error}"))
    }
}

/// 非 Windows：Linux owner-only（0600）本机存储。
///
/// 密文显式带 `linux-0600:` 前缀 + base64，落盘文件由 [`write_settings_json`] 强制 `0600`；
/// 读取时其它格式（例如迁移来的 Windows DPAPI base64）明确报错并提示重新保存，绝不回退明文。
#[cfg(not(windows))]
mod dpapi {
    use base64::Engine as _;

    /// Linux 存储格式前缀（显式标记，避免与 Windows DPAPI base64 混淆）。
    pub(crate) const LINUX_PREFIX: &str = "linux-0600:";

    /// 明文 token → `linux-0600:<base64>`（不写明文；权限由设置写入函数强制 0600）。
    pub fn protect(plaintext: &str) -> Result<String, String> {
        if plaintext.is_empty() {
            return Err("token 为空".to_owned());
        }
        Ok(format!(
            "{LINUX_PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(plaintext.as_bytes())
        ))
    }

    /// `linux-0600:<base64>` → 明文 token（其它格式明确拒绝）。
    pub fn unprotect(encoded: &str) -> Result<String, String> {
        let trimmed = encoded.trim();
        let payload = trimmed.strip_prefix(LINUX_PREFIX).ok_or_else(|| {
            "当前平台不支持 Windows DPAPI 密文（期望 linux-0600: 前缀）：请重新保存 token"
                .to_owned()
        })?;
        if payload.is_empty() {
            return Err("token 密文为空".to_owned());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|error| format!("token base64 解析失败：{error}"))?;
        if bytes.is_empty() {
            return Err("token 明文为空".to_owned());
        }
        String::from_utf8(bytes).map_err(|error| format!("token 明文不是 UTF-8：{error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::env::ProbeEnv;
    use std::time::Duration;

    fn temp_env(name: &str) -> (ProbeEnv, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "blushift-cd-meta-settings-{name}-{}-{}",
            std::process::id(),
            manifest::unique_suffix()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let env = ProbeEnv::for_test(&root);
        (env, root)
    }

    #[test]
    fn defaults_are_conservative() {
        let settings = CdMetadataSettings::default();
        assert!(!settings.auto_lookup_metadata);
        assert!(!settings.auto_lookup_before_rip);
        assert!(!settings.discogs_enabled);
        assert!(!settings.discogs_token_configured());
        assert!(settings.itunes_enabled);
        assert_eq!(settings.itunes_storefront, "us");
        assert!(settings.itunes_cover_candidates);
        assert!(!settings.experimental_platform_sources);
        assert_eq!(
            settings.effective_source_priority(),
            vec![
                MetadataSource::MusicBrainz,
                MetadataSource::Discogs,
                MetadataSource::Itunes,
                MetadataSource::AppleMusic,
                MetadataSource::Spotify,
                MetadataSource::Netease,
            ]
        );
        assert_eq!(AUTO_LOOKUP_TIMEOUT, Duration::from_secs(15));
        // 设置不默认启用任何联网自动行为。
        assert!(!settings.auto_lookup_metadata && !settings.auto_lookup_before_rip);
    }

    #[test]
    fn roundtrip_save_load_and_corruption_fallback() {
        let (env, root) = temp_env("roundtrip");
        let path = settings_path(&env);
        assert_eq!(
            path,
            root.join("local")
                .join("Blushift")
                .join(METADATA_SETTINGS_FILE_NAME)
        );

        let (loaded, _, warning) = load_for_env(&env);
        assert_eq!(loaded, CdMetadataSettings::default());
        assert!(warning.is_none());

        let update = CdMetadataSettingsUpdate {
            auto_lookup_metadata: Some(true),
            auto_lookup_before_rip: Some(true),
            discogs_enabled: Some(true),
            discogs_token: Some("  token-abc_123  ".to_owned()),
            itunes_storefront: Some("JP".to_owned()),
            source_priority: Some(vec![
                "discogs".into(),
                "unknown".into(),
                "musicbrainz".into(),
            ]),
            ..CdMetadataSettingsUpdate::default()
        };
        let (saved, saved_path) = update_for_env(&env, &update, SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!(saved_path, path);
        assert!(saved.auto_lookup_metadata);
        assert!(saved.discogs_enabled);
        assert_eq!(saved.discogs_token.as_deref(), Some("token-abc_123"));
        assert_eq!(saved.itunes_storefront, "jp");
        assert_eq!(saved.discogs_token_configured(), true);
        assert_eq!(
            saved.effective_source_priority()[0],
            MetadataSource::Discogs
        );
        assert!(saved.updated_at.is_some());

        // 重新读取一致（token 解密回内存）。
        let loaded = load_settings(&path).unwrap();
        assert_eq!(loaded.discogs_token.as_deref(), Some("token-abc_123"));

        // 关键安全断言：设置文件里**没有任何明文 token**（只允许 DPAPI 密文字段）。
        let file_text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !file_text.contains("token-abc_123"),
            "token 明文不得落盘：{file_text}"
        );
        assert!(file_text.contains("discogsTokenEncrypted"));

        // 损坏文件 → 默认值 + warning（不阻塞 CD 页，也不丢用户 token 文件？后者属于用户手改，按默认回退）。
        std::fs::write(&path, b"{bad json").unwrap();
        let (fallback, _, warning) = load_for_env(&env);
        assert_eq!(fallback, CdMetadataSettings::default());
        assert!(warning.is_some());
        assert!(!warning.unwrap().contains("token-abc_123"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn token_is_redacted_in_debug_and_never_in_error() {
        let settings = CdMetadataSettings {
            discogs_token: Some("super-secret-token".to_owned()),
            ..CdMetadataSettings::default()
        };
        let debug = format!("{settings:?}");
        assert!(!debug.contains("super-secret-token"));
        assert!(debug.contains("<redacted>"));
        assert_eq!(redacted_token(Some("abc")), Some("<redacted>".to_owned()));
        assert_eq!(redacted_token(None), None);

        let error = CdMetadataSettings {
            discogs_token: Some("bad token with space".to_owned()),
            ..CdMetadataSettings::default()
        }
        .validate()
        .unwrap_err();
        assert!(!error.contains("bad token with space"));
        assert!(error.contains("CD_METADATA_SETTINGS_INVALID"));
    }

    #[test]
    fn risk_confirmation_is_required_only_for_experimental_sources() {
        let current = CdMetadataSettings::default();
        let blocked = CdMetadataSettingsUpdate {
            experimental_platform_sources: Some(true),
            ..CdMetadataSettingsUpdate::default()
        };
        let error = blocked.apply(&current, SystemTime::UNIX_EPOCH).unwrap_err();
        assert!(error.contains("CD_METADATA_RISK_CONFIRM_REQUIRED"));

        let confirmed = CdMetadataSettingsUpdate {
            experimental_platform_sources: Some(true),
            confirm_experimental_risk: true,
            ..CdMetadataSettingsUpdate::default()
        };
        let next = confirmed.apply(&current, SystemTime::UNIX_EPOCH).unwrap();
        assert!(next.experimental_platform_sources);
        // 关闭不需要确认。
        let disabled = CdMetadataSettingsUpdate {
            experimental_platform_sources: Some(false),
            ..CdMetadataSettingsUpdate::default()
        };
        assert!(
            !disabled
                .apply(&next, SystemTime::UNIX_EPOCH)
                .unwrap()
                .experimental_platform_sources
        );
    }

    #[test]
    fn token_update_semantics_clear_and_keep() {
        let current = CdMetadataSettings {
            discogs_token: Some("keep-me".to_owned()),
            ..CdMetadataSettings::default()
        };
        // None = 保持。
        let kept = CdMetadataSettingsUpdate::default()
            .apply(&current, SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(kept.discogs_token.as_deref(), Some("keep-me"));
        // Some("") = 清除。
        let cleared = CdMetadataSettingsUpdate {
            discogs_token: Some("   ".to_owned()),
            ..CdMetadataSettingsUpdate::default()
        }
        .apply(&current, SystemTime::UNIX_EPOCH)
        .unwrap();
        assert!(!cleared.discogs_token_configured());
        // clear 标志优先。
        let cleared2 = CdMetadataSettingsUpdate {
            discogs_token: Some("new".to_owned()),
            clear_discogs_token: true,
            ..CdMetadataSettingsUpdate::default()
        }
        .apply(&current, SystemTime::UNIX_EPOCH)
        .unwrap();
        assert!(!cleared2.discogs_token_configured());
        // 非法 token → 错误且不泄漏。
        let invalid = CdMetadataSettingsUpdate {
            discogs_token: Some("has space".to_owned()),
            ..CdMetadataSettingsUpdate::default()
        };
        let error = invalid.apply(&current, SystemTime::UNIX_EPOCH).unwrap_err();
        assert!(!error.contains("has space"));
    }

    #[test]
    fn storefront_helpers_are_pure_and_bounded() {
        assert_eq!(storefront_for_locale("zh-CN"), Some("cn".to_owned()));
        assert_eq!(storefront_for_locale("ja_JP.UTF-8"), Some("jp".to_owned()));
        assert_eq!(storefront_for_locale("en-US"), Some("us".to_owned()));
        assert_eq!(storefront_for_locale("zh-Hant-TW"), Some("tw".to_owned()));
        assert_eq!(storefront_for_locale("de"), None);
        assert_eq!(storefront_for_locale("C"), None);
        assert_eq!(storefront_for_locale(""), None);
        assert_eq!(normalize_storefront(" US "), Some("us".to_owned()));
        assert_eq!(normalize_storefront("usa"), None);
        assert_eq!(normalize_storefront("u1"), None);
        assert!(!system_storefront().is_empty());
        assert_eq!(system_storefront().len(), 2);
    }

    #[test]
    fn priority_normalization_dedupes_and_appends_missing() {
        let ids = vec![
            "itunes".to_owned(),
            "itunes".to_owned(),
            "bogus".to_owned(),
            "musicbrainz".to_owned(),
        ];
        let normalized = normalize_source_priority_ids(&ids);
        assert_eq!(
            normalized,
            vec![
                "itunes".to_owned(),
                "musicbrainz".to_owned(),
                "discogs".to_owned(),
                "appleMusic".to_owned(),
                "spotify".to_owned(),
                "netease".to_owned(),
            ]
        );
    }

    #[test]
    fn settings_debug_and_json_redact_plaintext_token() {
        let settings = CdMetadataSettings {
            discogs_token: Some("abc123".to_owned()),
            ..CdMetadataSettings::default()
        };
        // 明文 token 只存在内存：serde 不序列化明文（只有加密字段可落盘），Debug 打码。
        let json = serde_json::to_string(&settings).unwrap();
        assert!(!json.contains("abc123"), "明文 token 不得被序列化：{json}");
        assert!(!format!("{settings:?}").contains("abc123"));
    }

    #[test]
    fn dpapi_protect_unprotect_roundtrip_and_no_plaintext() {
        let token = "personal-access-token-测试-123";
        let encrypted = dpapi::protect(token).unwrap();
        assert!(!encrypted.contains(token));
        assert_ne!(encrypted, token);
        assert_eq!(dpapi::unprotect(&encrypted).unwrap(), token);
        // 损坏密文 → 错误（不回退明文）。
        assert!(dpapi::unprotect("not-base64!!").is_err());
        assert!(dpapi::unprotect("").is_err());
    }

    #[test]
    fn encrypted_token_roundtrip_and_clear_via_settings_file() {
        let (env, root) = temp_env("dpapi-token");
        let path = settings_path(&env);
        let update = CdMetadataSettingsUpdate {
            discogs_enabled: Some(true),
            discogs_token: Some("dpapi-secret-token".to_owned()),
            ..CdMetadataSettingsUpdate::default()
        };
        let (saved, _) = update_for_env(&env, &update, SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!(saved.discogs_token.as_deref(), Some("dpapi-secret-token"));

        let file_text = std::fs::read_to_string(&path).unwrap();
        assert!(!file_text.contains("dpapi-secret-token"));
        assert!(file_text.contains("discogsTokenEncrypted"));

        let loaded = load_settings(&path).unwrap();
        assert_eq!(loaded.discogs_token.as_deref(), Some("dpapi-secret-token"));
        assert!(loaded.discogs_token_configured());
        assert!(loaded.token_warning.is_none());

        // 清除：文件不再含加密字段，重新读取后未配置。
        let clear = CdMetadataSettingsUpdate {
            clear_discogs_token: true,
            ..CdMetadataSettingsUpdate::default()
        };
        let (cleared, _) = update_for_env(&env, &clear, SystemTime::UNIX_EPOCH).unwrap();
        assert!(!cleared.discogs_token_configured());
        let file_text = std::fs::read_to_string(&path).unwrap();
        assert!(!file_text.contains("discogsTokenEncrypted"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn legacy_plaintext_token_is_migrated_without_leaking_on_save() {
        let (env, root) = temp_env("legacy-token");
        let path = settings_path(&env);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            br#"{"schema":1,"discogsEnabled":true,"discogsToken":"legacy-token-xyz"}"#,
        )
        .unwrap();
        let loaded = load_settings(&path).unwrap();
        assert_eq!(loaded.discogs_token.as_deref(), Some("legacy-token-xyz"));
        let warning_text = loaded.token_warning.as_deref().unwrap_or_default();
        #[cfg(windows)]
        assert!(warning_text.contains("DPAPI"), "{warning_text}");
        #[cfg(not(windows))]
        assert!(warning_text.contains("0600"), "{warning_text}");
        // 保存后迁移为 DPAPI 密文、删除明文字段。
        save_settings(&path, &loaded).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("legacy-token-xyz"));
        assert!(text.contains("discogsTokenEncrypted"));
        assert_eq!(
            load_settings(&path).unwrap().discogs_token.as_deref(),
            Some("legacy-token-xyz")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn undecryptable_token_does_not_fall_back_to_plaintext() {
        let (env, root) = temp_env("bad-token");
        let path = settings_path(&env);
        use base64::Engine as _;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let garbage = base64::engine::general_purpose::STANDARD.encode(b"not a dpapi blob");
        std::fs::write(
            &path,
            format!(r#"{{"schema":1,"discogsEnabled":true,"discogsTokenEncrypted":"{garbage}"}}"#),
        )
        .unwrap();
        let loaded = load_settings(&path).unwrap();
        assert!(loaded.discogs_token.is_none());
        assert!(
            loaded.discogs_token_configured(),
            "密文仍在 = 已配置但不可用"
        );
        assert!(
            loaded
                .token_warning
                .as_deref()
                .unwrap_or_default()
                .contains("解密失败")
        );
        assert!(!format!("{loaded:?}").contains(&garbage));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Linux：`linux-0600:` 前缀 + 文件 0600；保存/加载/清除全链路。
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_token_save_load_clear_roundtrip_with_0600() {
        use std::os::unix::fs::PermissionsExt;

        let (env, root) = temp_env("linux-0600");
        let path = settings_path(&env);
        let update = CdMetadataSettingsUpdate {
            discogs_enabled: Some(true),
            discogs_token: Some("linux-secret-token".to_owned()),
            ..CdMetadataSettingsUpdate::default()
        };
        update_for_env(&env, &update, SystemTime::UNIX_EPOCH).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("linux-0600:"),
            "Linux 密文必须带显式 linux-0600: 前缀：{raw}"
        );
        assert!(!raw.contains("linux-secret-token"), "明文 token 不得落盘");
        let mode = std::fs::metadata(&path)
            .expect("设置文件元数据")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "Linux 设置文件必须 owner-only（0600）");

        let loaded = load_settings(&path).unwrap();
        assert_eq!(loaded.discogs_token.as_deref(), Some("linux-secret-token"));
        assert!(loaded.discogs_token_configured());
        assert!(loaded.token_warning.is_none());

        let clear = CdMetadataSettingsUpdate {
            clear_discogs_token: true,
            ..CdMetadataSettingsUpdate::default()
        };
        let (cleared, _) = update_for_env(&env, &clear, SystemTime::UNIX_EPOCH).unwrap();
        assert!(!cleared.discogs_token_configured());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("discogsTokenEncrypted"), "{raw}");
        let mode = std::fs::metadata(&path)
            .expect("设置文件元数据")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Linux：Windows DPAPI base64（无前缀）不得被误当新格式/明文。
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_token_codec_rejects_windows_dpapi_blob() {
        let token = "linux-token-测试-123";
        let encrypted = dpapi::protect(token).unwrap();
        assert!(encrypted.starts_with("linux-0600:"));
        assert!(!encrypted.contains(token));
        assert_eq!(dpapi::unprotect(&encrypted).unwrap(), token);
        use base64::Engine as _;
        let dpapi_blob = base64::engine::general_purpose::STANDARD.encode(b"windows-dpapi-blob");
        assert!(dpapi::unprotect(&dpapi_blob).is_err());
        assert!(dpapi::unprotect("not-base64!!").is_err());
        assert!(dpapi::unprotect("").is_err());
    }
}
