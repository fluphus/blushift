//! W1：应用同款 UI 的 WebUI（设置持久化 + 服务生命周期 + 宿主 API）。
//!
//! # 产品边界
//!
//! WebUI 是给 **NAS 用户**的远程面板：直接服务应用自己的 React 前端（同一套页面/布局/
//! 文案），通过 `POST /api/v1/ipc` 白名单转发既有命令（见 `ipc.rs`）：
//! - 只读：光驱/盘片、任务状态、档案列表/详情、Headless 设置/状态、日志尾部、运行环境；
//! - 写：启动 MKV 抓取 / BDMV 备份、取消、Headless 设置/实跑/取消、档案标题/侧脊/备注/
//!   封面编辑（业务写操作；高风险子集在页面 `confirm` 二次确认）；
//! - **所有** `POST /api/v1/ipc`（包括上面的只读命令）都要求 Bearer token 与
//!   `X-Blushift-Confirm: true` 传输头（强制非简单请求/CSRF 预检）；该头不是业务二次确认，
//!   能力快照的 `confirmRequired` 是写操作的业务分类，页面只对高风险子集弹窗；只读命令
//!   不弹窗；
//! - **不开放** raw / firmware / NV / 驱动模式 / UAC helper / 依赖安装 / 远程播放 / 任意
//!   文件读写 / 删除等桌面能力；
//! - 无 cookie、无 CORS 通配；token 只在页面 `sessionStorage`，所有 API 都要 Bearer token。
//!
//! # 绑定模式（`bindMode`）
//!
//! | 模式 | 监听地址 | 说明 |
//! |---|---|---|
//! | `local`（默认） | `127.0.0.1` | 仅本机；Host 必须是回环名 |
//! | `lan` | `0.0.0.0` | 同网段设备可访问（仍必须带 token）；UI 明确提示 |
//! | `public` | `0.0.0.0` | 实验/需反代：裸 HTTP 暴露公网**不安全**，仅建议配合 HTTPS 反向代理、防火墙或 WireGuard |
//!
//! `public` 只是把“监听所有 IPv4 网卡”的意图显式化（与 `lan` 的 bind 相同），不会绕过 token、
//! 不会自动开 CORS、不会提供写接口；公网可达性还取决于路由器/防火墙/端口映射，本应用不承诺
//! 公网裸 HTTP 的安全性（见 UI 强警告与 `exposure_warning`）。
//!
//! # 设置文件
//!
//! `%LOCALAPPDATA%\Blushift\webui-settings.json`（`%LOCALAPPDATA%` 不可用时跟随便携布局
//! `<exe>\data\webui-settings.json`，与归档/依赖模块的 ProbeEnv 语义一致）：
//!
//! ```json
//! { "enabled": true, "bindMode": "local", "port": 17890, "token": "32 位小写十六进制",
//!   "smbBaseUrl": "smb://nas/media" }
//! ```
//!
//! - `enabled`：**默认开启**（仍只绑定回环 `127.0.0.1` + 强制 Bearer token）；已存在的
//!   文件显式 `"enabled": false` 会被尊重（不会因默认值被翻回 true）；
//! - `bindMode`：`local` / `lan` / `public`（非法值回退 `local` 并返回 warning）；
//! - `port`：1024–65535，默认 17890（低于 1024 需要管理员/系统保留，W0 禁止）；
//! - `token`：首次生成 32 位十六进制（16 字节 OS 随机数）。运行中显示当前监听使用的 token。
//!   手工更改文件中的 token 后，重启监听时生效；
//! - `smbBaseUrl`：外部播放器交接的 SMB 根地址（`smb://host/share` / `\\host\share`；空 = 不提供）；
//!   经 `blushift_core::media_access::validate_smb_base_url` 校验，危险协议/路径穿越一律拒绝。
//!
//! # 能力注册表与外部播放器交接
//!
//! - `host_capabilities` 返回 `blushift_core::capability::snapshot_for_host`：桌面 GUI 与
//!   WebUI 共用同一张能力表（`hostKind = desktop_gui` / `webui`），前端据此隐藏桌面专属能力；
//! - `/api/v1/ipc` 的白名单/写分类直接来自 `is_webui_allowed` / `is_webui_mutating`；
//! - `webui_media_handoff` + `POST /api/v1/media/ticket` 为**允许媒体根内的单个文件**铸
//!   15 分钟票据，返回 HTTP Range 流（`/api/v1/media/stream`）与 `.m3u`
//!   （`/api/v1/media/playlist.m3u`）；本地 mpv/PotPlayer/VLC/Infuse 可凭票据直接打开。
//!
//! # 运行时状态
//!
//! 进程级单例（[`MANAGER`]）；启动失败保留 `lastError` 供 `webui_status` 展示；保存时若绑定模式、
//! 端口或磁盘 token 已更改，运行中的监听会按新设置重启。退出时由宿主退出路径
//! 调用 [`shutdown`] 停止监听线程（幂等）。

mod assets;
mod chapter_ai;
mod bridge;
mod events;
mod http;
pub mod ipc;
mod media;
mod page;

pub use assets::AssetSource;
pub use media::{AllowedMediaRoots, MediaHandoffDto, register_media_root};

use std::net::{Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};

use crate::deps::env::ProbeEnv;
use crate::runtime::EngineRuntime;

use events::EventQueue;
use http::{ServerConfig, ServerHandle};

/// 设置文件名（与 `mpv-settings.json` 等分文件，互不影响）。
pub(crate) const SETTINGS_FILE_NAME: &str = "webui-settings.json";
/// 默认监听端口（高位端口，避免与常见服务冲突）。
pub(crate) const DEFAULT_PORT: u16 = 17890;
/// 允许的最小端口（1024 以下为系统保留/需管理员，W0 直接拒绝）。
pub(crate) const MIN_PORT: u16 = 1024;
/// 允许的最大端口（u16 上限；实际监听失败仍会返回 `[WEBUI_BIND_FAILED]`）。
pub(crate) const MAX_PORT: u16 = 65535;
/// token 字节数（16 字节 → 32 位十六进制）。
const TOKEN_BYTES: usize = 16;
/// 默认 bindMode 字符串（设置文件缺省字段时使用）。
const DEFAULT_BIND_MODE: &str = "local";

// ─────────────────────────────────────────────────────────────────────────────
// 绑定模式
// ─────────────────────────────────────────────────────────────────────────────

/// 监听范围（决定 bind 地址与 URL 展示；**不改变鉴权要求**）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BindMode {
    /// 仅本机回环 `127.0.0.1`（默认）。
    #[default]
    Local,
    /// 所有 IPv4 网卡 `0.0.0.0`（同网段可访问，仍需 Bearer token）。
    Lan,
    /// 所有 IPv4 网卡 `0.0.0.0`（实验/需反代；裸 HTTP 公网不安全，UI 强警告）。
    Public,
}

impl BindMode {
    /// 稳定字符串（设置文件 / IPC DTO 共用）。
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Lan => "lan",
            Self::Public => "public",
        }
    }

    /// 解析设置/DTO 字符串（严格小写，trim 后比较）。
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "local" => Some(Self::Local),
            "lan" => Some(Self::Lan),
            "public" => Some(Self::Public),
            _ => None,
        }
    }

    /// bind 地址：local → 127.0.0.1；lan/public → 0.0.0.0（所有 IPv4 网卡）。
    pub(crate) fn bind_ip(self) -> Ipv4Addr {
        match self {
            Self::Local => Ipv4Addr::LOCALHOST,
            Self::Lan | Self::Public => Ipv4Addr::UNSPECIFIED,
        }
    }

    /// 中文标签（UI 提示/日志用）。
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Local => "仅本机（127.0.0.1）",
            Self::Lan => "局域网（0.0.0.0，同网段可访问）",
            Self::Public => "公网（0.0.0.0，实验/需反代）",
        }
    }

    /// 暴露风险提示（local 无；lan 提醒同网段；public 强警告裸 HTTP）。
    pub(crate) fn exposure_warning(self) -> Option<&'static str> {
        match self {
            Self::Local => None,
            Self::Lan => Some(
                "局域网模式：Blushift 会在所有 IPv4 网卡监听 0.0.0.0，同网段设备可直接访问本面板（仍必须输入 Bearer token）。请只在可信局域网使用。",
            ),
            Self::Public => Some(
                "公网模式（实验）：裸 HTTP 暴露到公网不安全——token 会以明文在网络上传输，且没有 TLS/防重放。仅建议在已配置 HTTPS 反向代理、防火墙白名单或 WireGuard/Tailscale 等加密隧道时使用；本应用不承诺公网裸 HTTP 的安全性。",
            ),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 设置模型与持久化
// ─────────────────────────────────────────────────────────────────────────────

/// `webui-settings.json` 的内容（camelCase；未知字段忽略，缺省字段用默认值）。
///
/// `bind_mode` 存字符串而不是枚举：手工改坏时按字段回退（不因一个坏字段重建整个文件）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebUiSettings {
    /// 是否随应用启动自动监听（默认 `true`；仍只绑定回环 `127.0.0.1`）。
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 监听范围字符串（`local` / `lan` / `public`；默认 `local`）。
    #[serde(default = "default_bind_mode")]
    pub bind_mode: String,
    /// 监听端口（1024–65535；默认 17890）。
    #[serde(default = "default_port")]
    pub port: u16,
    /// Bearer token（32 位小写十六进制；空串表示尚未配置）。
    #[serde(default)]
    pub token: String,
    /// 外部播放器交接的 SMB 根地址（`smb://host/share` 或 `\\host\share`；空 = 不提供）。
    #[serde(default)]
    pub smb_base_url: String,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_bind_mode() -> String {
    DEFAULT_BIND_MODE.to_string()
}

fn default_enabled() -> bool {
    true
}

impl Default for WebUiSettings {
    fn default() -> Self {
        Self {
            // 默认开启，但只监听回环（127.0.0.1）且必须 Bearer token；
            // 已存在的 `webui-settings.json` 里显式 `"enabled": false` 会被尊重（serde 读取）。
            enabled: true,
            bind_mode: default_bind_mode(),
            port: DEFAULT_PORT,
            token: String::new(),
            smb_base_url: String::new(),
        }
    }
}

impl WebUiSettings {
    /// 解析后的绑定模式（`normalize_settings` 保证落盘/内存中为合法值；兜底 `local`）。
    pub(crate) fn bind_mode(&self) -> BindMode {
        BindMode::parse(&self.bind_mode).unwrap_or_default()
    }
}

/// 读取结果：设置 + 实际路径 + 非致命警告（读写失败/字段规范化）。
#[derive(Debug, Clone)]
pub(crate) struct LoadedSettings {
    pub settings: WebUiSettings,
    pub path: PathBuf,
    pub warning: Option<String>,
}

/// 设置文件路径：`%LOCALAPPDATA%\Blushift\webui-settings.json`；不可用时跟随便携布局。
pub(crate) fn settings_path(env: &ProbeEnv) -> PathBuf {
    match env.blushift_root() {
        Some(root) => root.join(SETTINGS_FILE_NAME),
        None => env.portable_data_dir().join(SETTINGS_FILE_NAME),
    }
}

/// 端口合法性（1024–65535；低于 1024 需要管理员，W0 禁止）。
pub(crate) fn is_valid_port(port: u16) -> bool {
    (MIN_PORT..=MAX_PORT).contains(&port)
}

/// token 合法性：恰好 32 位小写十六进制。
pub(crate) fn is_valid_token(token: &str) -> bool {
    token.len() == TOKEN_BYTES * 2
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 规范化 token：trim + 小写；非法返回 `None`。
fn normalize_token(token: &str) -> Option<String> {
    let trimmed = token.trim().to_ascii_lowercase();
    is_valid_token(&trimmed).then_some(trimmed)
}

/// 生成 32 位小写十六进制 token（16 字节 OS 随机数；非 Windows 用 `/dev/urandom` 兜底）。
pub(crate) fn new_token() -> String {
    let mut bytes = [0u8; TOKEN_BYTES];
    fill_random(&mut bytes);
    bytes.iter().fold(String::with_capacity(TOKEN_BYTES * 2), |mut out, byte| {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// 尽量用 OS 随机源填充；失败时用时间/进程信息兜底（token 仍每进程不同）。
fn fill_random(bytes: &mut [u8]) {
    if let Some(filled) = os_random(bytes) {
        bytes.copy_from_slice(&filled);
        return;
    }
    fallback_random(bytes);
}

#[cfg(windows)]
fn os_random(bytes: &mut [u8]) -> Option<Vec<u8>> {
    use std::ffi::c_void;

    // BCRYPT_USE_SYSTEM_PREFERRED_RNG：无需算法句柄，直接取系统 CSPRNG。
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }

    let length = u32::try_from(bytes.len()).ok()?;
    let status = unsafe {
        // SAFETY: `bytes` 是本次调用的有效可写缓冲；algorithm 传 NULL 是
        // BCRYPT_USE_SYSTEM_PREFERRED_RNG 的文档化用法；返回值 0 = STATUS_SUCCESS。
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            length,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    (status == 0).then(|| bytes.to_vec())
}

#[cfg(not(windows))]
fn os_random(bytes: &mut [u8]) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut file = std::fs::File::open("/dev/urandom").ok()?;
    file.read_exact(bytes).ok()?;
    Some(bytes.to_vec())
}

/// 随机源不可用时的兜底（SystemTime + 进程/线程 id + 单调计数器 → 确定性扩散）。
fn fallback_random(bytes: &mut [u8]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut state = now
        ^ (u64::from(std::process::id()) << 32)
        ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for chunk in bytes.chunks_mut(8) {
        // SplitMix64：足够把时间/pid 扩散成不可预测的字节（仅兜底路径）。
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^= mixed >> 31;
        let value = mixed.to_le_bytes();
        chunk.copy_from_slice(&value[..chunk.len()]);
    }
}

/// 读取设置。首次初始化落盘 token，运行中的读取使用监听时的 token。
pub(crate) fn load_settings(env: &ProbeEnv) -> LoadedSettings {
    load_settings_for_state(env, &manager())
}

fn load_settings_for_state(env: &ProbeEnv, state: &ManagerState) -> LoadedSettings {
    let path = settings_path(env);
    load_settings_locked(&path, state.active_token(&path))
}

/// CLI 客户端仅读取正在运行服务的配置。缺失或损坏时绝不新建、轮换或修复令牌。
pub(crate) fn read_settings(path: &Path) -> Result<Option<WebUiSettings>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && std::fs::symlink_metadata(path)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => {
            return Err(format!(
                "[WEBUI_SETTINGS_UNAVAILABLE] 读取设置文件失败（{}）：{error}。请检查路径及读取权限后重试",
                path.display()
            ));
        }
    };
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(format!(
            "[WEBUI_SETTINGS_CORRUPT] 设置文件必须是 JSON 对象（{}）。原文件已保留，请修正后重试",
            path.display()
        ));
    }
    serde_json::from_slice(&bytes).map(Some).map_err(|error| {
        // Serde 的错误文本可能含有原始字段值，包括访问 token。
        format!(
            "[WEBUI_SETTINGS_CORRUPT] 无法解析设置文件（{}，第 {} 行，第 {} 列）。原文件已保留，请修正 JSON 或字段类型后重试",
            path.display(),
            error.line(),
            error.column()
        )
    })
}

fn load_settings_locked(path: &Path, active_token: Option<&str>) -> LoadedSettings {
    let (mut settings, mut warnings, needs_write) = match read_settings(path) {
        Ok(Some(mut settings)) => {
            let warnings = normalize_settings(&mut settings);
            let needs_repair = !warnings.is_empty();
            (settings, warnings, needs_repair)
        }
        Ok(None) if active_token.is_none() => (WebUiSettings::default(), Vec::new(), true),
        result => {
            let warning = result.err().unwrap_or_else(|| {
                format!(
                    "[WEBUI_SETTINGS_UNAVAILABLE] 设置文件不存在（{}）",
                    path.display()
                )
            });
            let fallback = WebUiSettings {
                enabled: false,
                ..WebUiSettings::default()
            };
            (fallback, vec![warning], false)
        }
    };

    if let Some(token) = active_token {
        if settings.token != token {
            warnings.push(if settings.token.is_empty() {
                "当前监听继续使用原访问 token".to_string()
            } else {
                "[WEBUI_SETTINGS_TOKEN_CHANGED] 文件中的访问 token 已更改，重启监听后生效"
                    .to_string()
            });
            settings.token = token.to_string();
        }
    } else if needs_write {
        let new_token_needed = settings.token.is_empty();
        if new_token_needed {
            settings.token = new_token();
        }
        match save_settings_locked(path, &settings) {
            Ok(()) if new_token_needed && !warnings.is_empty() => {
                warnings.push("已生成并保存新的访问 token".to_string());
            }
            Ok(()) => {}
            Err(error) => {
                if new_token_needed {
                    settings.token.clear();
                }
                warnings.push(error);
            }
        }
    }

    LoadedSettings {
        settings,
        path: path.to_path_buf(),
        warning: (!warnings.is_empty()).then(|| warnings.join("；")),
    }
}

/// 清洗从磁盘读到的设置，返回非致命警告列表。
fn normalize_settings(settings: &mut WebUiSettings) -> Vec<String> {
    let mut warnings = Vec::new();
    if !is_valid_port(settings.port) {
        warnings.push(format!(
            "[WEBUI_SETTINGS_INVALID] 端口 {} 不在 {MIN_PORT}–{MAX_PORT} 范围，已回退默认 {DEFAULT_PORT}",
            settings.port
        ));
        settings.port = DEFAULT_PORT;
    }
    match BindMode::parse(&settings.bind_mode) {
        Some(mode) => settings.bind_mode = mode.as_str().to_string(),
        None => {
            warnings.push(format!(
                "[WEBUI_SETTINGS_INVALID] bindMode {:?} 非法（只接受 local / lan / public），已回退 local",
                settings.bind_mode
            ));
            settings.bind_mode = DEFAULT_BIND_MODE.to_string();
        }
    }
    match normalize_token(&settings.token) {
        Some(token) => settings.token = token,
        None => {
            warnings.push(
                "[WEBUI_SETTINGS_INVALID] 访问 token 缺失或格式非法（应为 32 位十六进制）"
                    .to_string(),
            );
            settings.token.clear();
        }
    }
    match blushift_core::media_access::validate_smb_base_url(&settings.smb_base_url) {
        Ok(url) => settings.smb_base_url = url,
        Err(error) => {
            warnings.push(format!(
                "[WEBUI_SETTINGS_INVALID] smbBaseUrl 非法（{error}），已回退为空（不提供 SMB 交接）"
            ));
            settings.smb_base_url = String::new();
        }
    }
    warnings
}

/// 原子写入设置（同目录临时文件 + rename；失败不留下半截 JSON）。
fn save_settings_locked(path: &Path, settings: &WebUiSettings) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "[WEBUI_SETTINGS_UNAVAILABLE] 无法创建设置目录（{}）：{error}",
                parent.display()
            )
        })?;
    }
    let mut json = serde_json::to_string_pretty(settings)
        .map_err(|error| format!("[WEBUI_SETTINGS_UNAVAILABLE] 设置序列化失败：{error}"))?;
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{SETTINGS_FILE_NAME}.tmp-{}",
        crate::deps::manifest::unique_suffix()
    ));
    let write = (|| -> std::io::Result<()> {
        // This file contains the WebUI bearer token. Use private permissions
        // from creation, even on NAS hosts whose default umask is permissive.
        use std::io::Write as _;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(json.as_bytes())?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    match write {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(format!(
                "[WEBUI_SETTINGS_UNAVAILABLE] 写入设置文件失败（{}）：{error}",
                path.display()
            ))
        }
    }
}

/// 保存用户可改字段。读取失败时，保留文件以便修复后重试。
fn update_settings_locked(
    path: &Path,
    update: &WebUiSettingsUpdateDto,
    active_token: Option<&str>,
) -> Result<LoadedSettings, String> {
    if !is_valid_port(update.port) {
        return Err(format!(
            "[WEBUI_INVALID] 端口需在 {MIN_PORT}–{MAX_PORT} 之间（收到 {}）；低于 1024 需要管理员权限，本面板不允许",
            update.port
        ));
    }
    let mode = BindMode::parse(&update.bind_mode).ok_or_else(|| {
        format!(
            "[WEBUI_INVALID] bindMode 只接受 local / lan / public（收到 {:?}）",
            update.bind_mode
        )
    })?;
    // smbBaseUrl：`None` = 保持当前值；`Some("")` = 清除；非法值在落盘前拒绝。
    let smb_base_url = match update.smb_base_url.as_deref() {
        None => None,
        Some(raw) => Some(blushift_core::media_access::validate_smb_base_url(raw).map_err(
            |error| format!("[WEBUI_INVALID] smbBaseUrl 非法：{error}"),
        )?),
    };
    let (mut settings, mut warnings) = match read_settings(path)? {
        Some(mut settings) => {
            let warnings = normalize_settings(&mut settings);
            (settings, warnings)
        }
        None => (WebUiSettings::default(), Vec::new()),
    };
    if settings.token.is_empty() {
        settings.token = active_token.map_or_else(new_token, str::to_owned);
    }
    settings.enabled = update.enabled;
    settings.bind_mode = mode.as_str().to_string();
    settings.port = update.port;
    if let Some(smb_base_url) = smb_base_url {
        settings.smb_base_url = smb_base_url;
    }
    save_settings_locked(path, &settings)?;
    if !warnings.is_empty() {
        warnings.push("设置已保存，非法字段已修复".to_string());
    }
    Ok(LoadedSettings {
        settings,
        path: path.to_path_buf(),
        warning: (!warnings.is_empty()).then(|| warnings.join("；")),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// URL 计算（本机 + 局域网地址）
// ─────────────────────────────────────────────────────────────────────────────

/// 面板根 URL（token 永远不放进 URL）。
pub(crate) fn panel_url(host: Ipv4Addr, port: u16) -> String {
    format!("http://{host}:{port}/")
}

/// 可用作“局域网访问地址”的 IPv4：排除回环/未指定/链路本地/组播/广播。
fn is_lan_usable(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
}

/// 把检测到的 IPv4 列表格式化为 LAN URL（纯函数，便于测试）。
fn lan_urls_from_ips(ips: &[Ipv4Addr], port: u16) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for ip in ips.iter().copied() {
        if !is_lan_usable(ip) {
            continue;
        }
        let url = panel_url(ip, port);
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

/// 尽力探测本机非回环 IPv4（UDP `connect` 只选路由、不发送任何数据包）。
///
/// 不保证覆盖多网卡全部地址：探测失败时 UI 提示“未检测到局域网地址”，用户可自行用
/// `ipconfig` 查看；这里不访问网络、不做 DNS。
fn detect_lan_ipv4() -> Vec<Ipv4Addr> {
    let mut found: Vec<Ipv4Addr> = Vec::new();
    for target in ["8.8.8.8:80", "1.1.1.1:53", "192.168.255.255:9"] {
        let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
            continue;
        };
        if socket.connect(target).is_err() {
            continue;
        }
        let Ok(std::net::SocketAddr::V4(address)) = socket.local_addr() else {
            continue;
        };
        let ip = *address.ip();
        if is_lan_usable(ip) && !found.contains(&ip) {
            found.push(ip);
        }
    }
    found
}

/// 按绑定模式计算 `(primary_url, local_url, lan_urls)`。
///
/// - `local`：主 URL = 本机回环；
/// - `lan`/`public`：主 URL 优先第一个检测到的局域网地址，检测不到时回退本机回环（本机仍可打开）；
///   `lan_urls` 供设置卡展示“同网段可访问”的完整地址。
fn urls_for_mode(mode: BindMode, port: u16) -> (String, String, Vec<String>) {
    let local = panel_url(Ipv4Addr::LOCALHOST, port);
    match mode {
        BindMode::Local => (local.clone(), local, Vec::new()),
        BindMode::Lan | BindMode::Public => {
            let lan = lan_urls_from_ips(&detect_lan_ipv4(), port);
            let primary = lan.first().cloned().unwrap_or_else(|| local.clone());
            (primary, local, lan)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 运行时单例
// ─────────────────────────────────────────────────────────────────────────────

/// 运行中的服务及本次监听使用的配置。
struct RunningServer {
    handle: ServerHandle,
    mode: BindMode,
    token: String,
    settings_path: PathBuf,
    /// `--web-dir` 覆盖（`None` = 内嵌前端）；重启时保持同一来源。
    web_dir: Option<PathBuf>,
    dry_run: bool,
}

/// 运行时状态：当前监听（`None` = 未启动）+ 最近一次启动/重启错误。
#[derive(Default)]
struct ManagerState {
    running: Option<RunningServer>,
    last_error: Option<String>,
}

impl ManagerState {
    fn active_token(&self, path: &Path) -> Option<&str> {
        self.running
            .as_ref()
            .filter(|running| running.settings_path.as_path() == path)
            .map(|running| running.token.as_str())
    }
}

/// 进程级单例（宿主 API 与退出清理共用；不依赖任何 GUI 状态，便于测试/退出路径复用）。
/// 配置读写和监听启停共用此锁，保证首次初始化和监听使用同一份 token。
static MANAGER: OnceLock<Mutex<ManagerState>> = OnceLock::new();

fn manager() -> MutexGuard<'static, ManagerState> {
    MANAGER
        .get_or_init(|| Mutex::new(ManagerState::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 用同一配置快照启动监听并记录实际生效的 token。
fn start_server_for_env(
    env: &ProbeEnv,
    settings: &WebUiSettings,
    mode: BindMode,
    runtime: Option<&Arc<EngineRuntime>>,
    web_dir: Option<PathBuf>,
    dry_run: bool,
) -> Result<RunningServer, String> {
    // 资源来源：显式 `--web-dir` 优先；否则使用编译期内嵌前端（app/dist）。
    let assets = web_dir
        .clone()
        .map(AssetSource::Dir)
        .or_else(|| crate::embedded_dist::has_assets().then_some(AssetSource::Embedded));
    let config = ServerConfig {
        token: settings.token.clone(),
        archive_hook: runtime.and_then(|runtime| runtime.host_hooks.archive_hook()),
        runtime: runtime.cloned(),
        dry_run,
        assets,
        // 实时事件队列：服务启动时由 `ServerHandle` 订阅内核 `EventBus` 写入
        // （无 runtime 的纯测试实例保持空队列，`GET /api/v1/events` 返回空批次）。
        events: Arc::new(EventQueue::new()),
        port: settings.port,
        bind_mode: mode,
        // 外部播放器交接白名单：显式注册的产出目录 + `headless.outputDir`（启动时快照）。
        media_roots: Arc::new(media::server_media_roots(env)),
        smb_base_url: media::validated_smb_base(settings),
    };
    Ok(RunningServer {
        handle: ServerHandle::start(config)?,
        mode,
        token: settings.token.clone(),
        settings_path: settings_path(env),
        web_dir,
        dry_run,
    })
}

fn status_from_state(settings: &WebUiSettings, state: &ManagerState) -> WebUiStatusDto {
    let (running, mode, port, token) = match &state.running {
        Some(running) => (true, running.mode, running.handle.port(), &running.token),
        None => (false, settings.bind_mode(), settings.port, &settings.token),
    };
    let (url, local_url, lan_urls) = if running {
        let (primary, local, lan) = urls_for_mode(mode, port);
        (Some(primary), Some(local), lan)
    } else {
        (None, None, Vec::new())
    };
    WebUiStatusDto {
        running,
        url,
        local_url,
        lan_urls,
        bind_mode: mode.as_str().to_string(),
        bind_address: mode.bind_ip().to_string(),
        port,
        token_configured: is_valid_token(token),
        enabled: settings.enabled,
        last_error: state.last_error.clone(),
        smb_base_url: settings.smb_base_url.clone(),
        exposure_warning: if running {
            mode.exposure_warning().map(str::to_string)
        } else {
            None
        },
    }
}

/// 读取当前状态（不启动/不停止；`running` 来自进程内单例）。
pub(crate) fn status_for_env(env: &ProbeEnv) -> WebUiStatusDto {
    let state = manager();
    let loaded = load_settings_for_state(env, &state);
    status_from_state(&loaded.settings, &state)
}

/// 启动 WebUI 的核心实现（仅自动启动遵循 `enabled`）。
///
/// - 启动要求持久化设置中的 token 可用；
/// - `bind_override` / `port_override` 只影响本次监听，不回写设置文件；
/// - `web_dir_override` 供 `serve`/`--web-dir` 使用；`runtime` 为命令转发与事件来源。
///
/// 失败时把错误写入运行时 `lastError`（`webui_status` 可继续展示），并返回错误字符串。
fn start_inner(
    env: &ProbeEnv,
    runtime: Option<&Arc<EngineRuntime>>,
    bind_override: Option<BindMode>,
    port_override: Option<u16>,
    web_dir_override: Option<PathBuf>,
    dry_run: bool,
    autostart: bool,
) -> Result<WebUiStatusDto, String> {
    let mut state = manager();
    let loaded = load_settings_for_state(env, &state);
    let mut settings = loaded.settings;
    if let Some(port) = port_override {
        if !is_valid_port(port) {
            return Err(format!(
                "[WEBUI_INVALID] 端口需在 {MIN_PORT}–{MAX_PORT} 之间（收到 {port}）；低于 1024 需要管理员权限，本面板不允许"
            ));
        }
        settings.port = port;
    }
    if let Some(running) = &state.running {
        if running.dry_run != dry_run {
            return Err("[WEBUI_START_FAILED] 当前监听的写入权限与请求不同".to_string());
        }
        return Ok(status_from_state(&settings, &state));
    }
    if !is_valid_token(&settings.token) {
        let error = loaded.warning.unwrap_or_else(|| {
            "[WEBUI_SETTINGS_INVALID] 缺少可用的访问 token，请修复设置后重试".to_string()
        });
        state.last_error = Some(error.clone());
        return Err(error);
    }
    if autostart && !settings.enabled {
        return Ok(status_from_state(&settings, &state));
    }

    let mode = bind_override.unwrap_or_else(|| settings.bind_mode());
    match start_server_for_env(env, &settings, mode, runtime, web_dir_override, dry_run) {
        Ok(running) => {
            state.running = Some(running);
            state.last_error = None;
            Ok(status_from_state(&settings, &state))
        }
        Err(error) => {
            state.last_error = Some(error.clone());
            Err(error)
        }
    }
}

/// 显式用持久化设置启动（`runtime = None` 时进程类命令返回 503）。
pub(crate) fn start_for_env(
    env: &ProbeEnv,
    runtime: Option<&Arc<EngineRuntime>>,
) -> Result<WebUiStatusDto, String> {
    start_inner(env, runtime, None, None, None, false, false)
}

/// 停止 WebUI（幂等；返回停止后的状态）。
pub(crate) fn stop_for_env(env: &ProbeEnv) -> WebUiStatusDto {
    let mut state = manager();
    if let Some(mut running) = state.running.take() {
        running.handle.stop();
    }
    let loaded = load_settings_for_state(env, &state);
    status_from_state(&loaded.settings, &state)
}

/// 退出清理入口（宿主退出路径调用；幂等且不返回错误）。
pub fn shutdown() {
    let mut state = manager();
    if let Some(mut running) = state.running.take() {
        running.handle.stop();
    }
}

/// 启动时按 `enabled` 自动监听（失败只记 warning，不阻断应用启动）。
pub fn autostart_if_enabled(runtime: Arc<EngineRuntime>) {
    let env = ProbeEnv::from_process();
    match start_inner(&env, Some(&runtime), None, None, None, false, true) {
        Ok(status) if status.running => crate::logging::record_info(
            "webui",
            format!(
                "WebUI 已随应用启动：{}（绑定：{} / {}，监听 {}；应用同款界面 + 命令白名单）",
                status.url.as_deref().unwrap_or("(未知地址)"),
                BindMode::parse(&status.bind_mode)
                    .unwrap_or_default()
                    .label(),
                status.bind_mode,
                status.bind_address
            ),
        ),
        Ok(_) => {}
        Err(error) => crate::logging::record_warn(
            "webui",
            format!("WebUI 自动启动失败（本次不监听，可在高级页手动重试）：{error}"),
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 命令 DTO
// ─────────────────────────────────────────────────────────────────────────────

/// `webui_settings_get` 返回：设置 + 运行时状态 + 持久化路径。
///
/// **含 token 明文**：仅返回给本机受信任的桌面前端（用户可复制到浏览器页面）；
/// `webui_status` 只返回 `tokenConfigured`，不回传 token。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebUiSettingsDto {
    pub enabled: bool,
    pub bind_mode: String,
    pub port: u16,
    pub token: String,
    pub token_configured: bool,
    pub settings_path: String,
    /// 外部播放器交接 SMB 根地址（空 = 未配置）。
    pub smb_base_url: String,
    pub running: bool,
    pub url: Option<String>,
    pub local_url: Option<String>,
    pub lan_urls: Vec<String>,
    pub last_error: Option<String>,
    pub warning: Option<String>,
}

/// `webui_settings_set` 的输入（只允许改 `enabled` / `bindMode` / `port` / `smbBaseUrl`；
/// token 不可由前端改写）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebUiSettingsUpdateDto {
    pub enabled: bool,
    pub bind_mode: String,
    pub port: u16,
    /// `None` = 保持现有值；`Some("")` = 清除；非绝对 `smb://`/UNC 地址会被拒绝。
    #[serde(default)]
    pub smb_base_url: Option<String>,
}

/// `webui_status` 返回（不含 token 明文）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebUiStatusDto {
    pub running: bool,
    pub url: Option<String>,
    pub local_url: Option<String>,
    pub lan_urls: Vec<String>,
    pub bind_mode: String,
    pub bind_address: String,
    pub port: u16,
    pub token_configured: bool,
    pub enabled: bool,
    pub last_error: Option<String>,
    /// 外部播放器交接 SMB 根地址（已校验；空 = 未配置）。
    pub smb_base_url: String,
    pub exposure_warning: Option<String>,
}

/// `webui_open_panel` 返回（系统默认浏览器打开后的实际地址）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebUiOpenResultDto {
    pub url: String,
    pub message: String,
}

/// `host_capabilities` 返回：能力注册表快照（flatten）+ 当前 WebUI SMB 根地址。
///
/// Desktop GUI 与 WebUI 共用同一份 [`blushift_core::capability::REGISTRY`]，不再各写
/// 一套白名单；宿主未注入 Archive hook 时，`group == "archive"` 的命令统一标记不可用。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostCapabilitiesResponse {
    #[serde(flatten)]
    pub capabilities: blushift_core::capability::HostCapabilitiesDto,
    /// 外部播放器交接 SMB 根地址（已校验；空 = 未配置）。
    pub smb_base_url: String,
}

/// 宿主未启用 Archive 时的稳定不可用原因（能力快照 UI 直接展示）。
const ARCHIVE_DISABLED_REASON: &str = "档案盒功能未在当前模式启用";
const DRY_RUN_WRITE_REASON: &str = "--dry-run 下 WebUI 写操作已禁用";

impl HostCapabilitiesResponse {
    fn restrict_to_read_only(&mut self) {
        for command in self.capabilities.commands.values_mut() {
            if command.available && command.mutating {
                command.available = false;
                command.unavailable_reason = Some(DRY_RUN_WRITE_REASON);
            }
        }
        self.capabilities.features.mkv_split = false;
        self.capabilities.features.mkv_split_flac = false;
        self.capabilities.features.mkv_split_subtitles = false;
        self.capabilities.features.mkv_split_true_hd_preroll = false;
    }

    fn for_host(
        host: blushift_core::capability::HostKind,
        settings: &WebUiSettings,
        archive_enabled: bool,
    ) -> Self {
        let mut capabilities = blushift_core::capability::snapshot_for_host(host);
        if !archive_enabled {
            for command in capabilities.commands.values_mut() {
                if command.group == "archive" {
                    command.available = false;
                    command.unavailable_reason = Some(ARCHIVE_DISABLED_REASON);
                }
            }
        }
        Self {
            capabilities,
            smb_base_url: settings.smb_base_url.clone(),
        }
    }
}

/// 能力快照（无副作用；测试/CLI 可注入任意 smbBaseUrl）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn capabilities_for(
    host: blushift_core::capability::HostKind,
    smb_base_url: &str,
) -> HostCapabilitiesResponse {
    let mut response =
        HostCapabilitiesResponse::for_host(host, &WebUiSettings::default(), true);
    response.smb_base_url = smb_base_url.to_string();
    response
}

/// 能力快照（读取当前 WebUI 设置的已验证 `smbBaseUrl`）。
///
/// `archive_enabled` 来自 `EngineRuntime::host_hooks.has_archive()`；为 `false` 时
/// `archive_*` 全部标记为不可用，前端据此隐藏入口而不是点下去报错。
pub fn capabilities_for_env(
    host: blushift_core::capability::HostKind,
    env: &ProbeEnv,
    archive_enabled: bool,
) -> HostCapabilitiesResponse {
    HostCapabilitiesResponse::for_host(host, &current_settings_for_env(env), archive_enabled)
}

/// 当前 WebUI 设置（供能力快照读取 smbBaseUrl；失败时回退默认值）。
fn current_settings_for_env(env: &ProbeEnv) -> WebUiSettings {
    load_settings(env).settings
}

/// 外部播放器交接的基地址：运行中优先使用主 URL（LAN 模式为局域网地址），
/// 未运行时回退回环地址 + 配置端口（不会猜测公网地址）。
fn handoff_base_url_for_env(env: &ProbeEnv) -> String {
    let status = status_for_env(env);
    if let Some(url) = status.url.as_deref() {
        return url.trim_end_matches('/').to_string();
    }
    format!("http://127.0.0.1:{}", status.port)
}

/// 为一个媒体文件铸票并返回外部播放器交接信息（校验允许根/绝对路径/扩展名）。
pub(crate) fn media_handoff_for_env(
    env: &ProbeEnv,
    runtime: Option<&Arc<EngineRuntime>>,
    raw_path: &str,
) -> Result<MediaHandoffDto, String> {
    let roots = media::allowed_media_roots(env, runtime);
    let settings = current_settings_for_env(env);
    media::handoff_for_path(
        &roots,
        raw_path,
        &handoff_base_url_for_env(env),
        &media::validated_smb_base(&settings),
    )
}

fn settings_dto_from(
    loaded: &LoadedSettings,
    state: &ManagerState,
    extra_warning: Option<String>,
) -> WebUiSettingsDto {
    let status = status_from_state(&loaded.settings, state);
    let mut warning_parts: Vec<String> = Vec::new();
    if let Some(warning) = &loaded.warning {
        warning_parts.push(warning.clone());
    }
    if let Some(extra) = extra_warning {
        warning_parts.push(extra);
    }
    WebUiSettingsDto {
        enabled: loaded.settings.enabled,
        bind_mode: loaded.settings.bind_mode.clone(),
        port: loaded.settings.port,
        token: loaded.settings.token.clone(),
        token_configured: status.token_configured,
        settings_path: loaded.path.display().to_string(),
        smb_base_url: loaded.settings.smb_base_url.clone(),
        running: status.running,
        url: status.url,
        local_url: status.local_url,
        lan_urls: status.lan_urls,
        last_error: status.last_error,
        warning: (!warning_parts.is_empty()).then(|| warning_parts.join("；")),
    }
}

fn settings_dto_for_env(env: &ProbeEnv) -> WebUiSettingsDto {
    let state = manager();
    let loaded = load_settings_for_state(env, &state);
    settings_dto_from(&loaded, &state, None)
}

/// 保存设置；监听的绑定模式、端口或磁盘上的 token 发生变化时，按新设置重启。
fn settings_dto_after_update(
    env: &ProbeEnv,
    update: &WebUiSettingsUpdateDto,
    runtime: Option<&Arc<EngineRuntime>>,
) -> Result<WebUiSettingsDto, String> {
    let mut state = manager();
    let path = settings_path(env);
    let saved = update_settings_locked(&path, update, state.active_token(&path))?;
    let mut restart_warning: Option<String> = None;
    if let Some(running) = state.running.take() {
        let mode = saved.settings.bind_mode();
        let changed = running.settings_path == path
            && (running.mode != mode
                || running.handle.port() != saved.settings.port
                || running.token != saved.settings.token);
        if changed {
            let RunningServer {
                mut handle,
                web_dir,
                dry_run,
                ..
            } = running;
            handle.stop();
            match start_server_for_env(env, &saved.settings, mode, runtime, web_dir, dry_run) {
                Ok(running) => {
                    state.running = Some(running);
                    state.last_error = None;
                }
                Err(error) => {
                    state.last_error = Some(error.clone());
                    restart_warning = Some(format!("设置已保存，但重启监听失败：{error}"));
                }
            }
        } else {
            state.running = Some(running);
        }
    }
    Ok(settings_dto_from(&saved, &state, restart_warning))
}

/// 打开面板前的 URL 计算（仅运行中；不打开任何进程/浏览器）。
fn open_plan_for_env(env: &ProbeEnv) -> Result<String, String> {
    let status = status_for_env(env);
    if !status.running {
        return Err(
            "[WEBUI_NOT_RUNNING] WebUI 尚未启动：请先点击「启动面板」再打开浏览器"
                .to_string(),
        );
    }
    status
        .url
        .ok_or_else(|| "[WEBUI_NOT_RUNNING] 面板运行中但地址不可用（内部状态异常）".to_string())
}

// ─────────────────────────────────────────────────────────────────────────────
// 宿主 API（GUI / CLI / headless 共用；全部同步，阻塞调用由宿主自行 spawn_blocking）
// ─────────────────────────────────────────────────────────────────────────────

/// 读取 WebUI 设置（含 token 明文，供设置卡复制）与运行状态。
pub fn webui_settings_get() -> Result<WebUiSettingsDto, String> {
    Ok(settings_dto_for_env(&ProbeEnv::from_process()))
}

/// 保存 WebUI 设置（`enabled` / `bindMode` / `port` / `smbBaseUrl`），保留有效的磁盘 token。
///
/// `runtime`：重启监听时继续注入统一内核（保证重启后 `/api/v1/ipc`、事件与 Archive hook
/// 仍可用）。
pub fn webui_settings_set(
    runtime: &Arc<EngineRuntime>,
    update: WebUiSettingsUpdateDto,
) -> Result<WebUiSettingsDto, String> {
    settings_dto_after_update(&ProbeEnv::from_process(), &update, Some(runtime))
}

/// 启动 WebUI（幂等；端口冲突返回 `[WEBUI_BIND_FAILED]`）。
pub fn webui_start(runtime: &Arc<EngineRuntime>) -> Result<WebUiStatusDto, String> {
    start_for_env(&ProbeEnv::from_process(), Some(runtime))
}

/// 停止 WebUI（幂等）。
pub fn webui_stop() -> Result<WebUiStatusDto, String> {
    Ok(stop_for_env(&ProbeEnv::from_process()))
}

/// 读取运行状态（不含 token 明文）。
pub fn webui_status() -> Result<WebUiStatusDto, String> {
    Ok(status_for_env(&ProbeEnv::from_process()))
}

/// 用系统默认浏览器打开 WebUI（**只打开运行中的面板 URL**，不接受任意 URL）。
pub fn webui_open_panel() -> Result<WebUiOpenResultDto, String> {
    let url = open_plan_for_env(&ProbeEnv::from_process())?;
    open_in_system_browser(&url)?;
    Ok(WebUiOpenResultDto {
        url: url.clone(),
        message: format!("已用系统默认浏览器打开 {url}（页面会要求输入访问 token）"),
    })
}

/// 用宿主机系统默认浏览器打开 URL（不经过 shell 拼接，URL 只来自运行中的回环/LAN 地址）。
fn open_in_system_browser(url: &str) -> Result<(), String> {
    use std::process::Command;
    let result = if cfg!(windows) {
        Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(url).spawn()
    } else {
        Command::new("xdg-open").arg(url).spawn()
    };
    result
        .map(|_| ())
        .map_err(|error| format!("[WEBUI_OPEN_FAILED] 打开系统浏览器失败：{error}"))
}

/// 能力注册表快照（桌面宿主：`hostKind = desktop_gui` + `smbBaseUrl` + Archive 可用性）。
///
/// WebUI 的 `/api/v1/ipc` 用同一份注册表返回 `hostKind = webui`；前端据此隐藏/禁用
/// 桌面专属或当前未启用的能力（播放器、固件、依赖安装、未启用 Archive 等），而不是在
/// 调用时才拿到 `command_not_allowed`。
pub fn host_capabilities(runtime: &Arc<EngineRuntime>) -> Result<HostCapabilitiesResponse, String> {
    Ok(capabilities_for_env(
        blushift_core::capability::HostKind::DesktopGui,
        &ProbeEnv::from_process(),
        runtime.host_hooks.has_archive(),
    ))
}

/// 外部播放器交接：为服务器本机媒体文件铸票并返回 HTTP Range 流 / `.m3u` 地址。
///
/// 仅接受允许媒体根（`headless.outputDir`、活动/最近抓取/备份/CD 产物目录）内的
/// **绝对路径**；根外路径/非白名单扩展名直接拒绝，绝不提供任意文件读取。
pub fn webui_media_handoff(
    runtime: &Arc<EngineRuntime>,
    path: String,
) -> Result<MediaHandoffDto, String> {
    media_handoff_for_env(&ProbeEnv::from_process(), Some(runtime), &path)
}

/// 显式启动（`serve` / daemon / `--web-dir`）：**即使设置文件 `enabled=false` 也立即监听**。
///
/// - `bind_override` / `port_override`：命令行覆盖，不回写设置文件；
/// - `web_dir_override`：用磁盘前端目录替代内嵌资源（`--web-dir`）；
/// - token 始终沿用 `webui-settings.json` 中的持久化值（首次使用时生成并落盘）。
pub fn start_with_override(
    runtime: Arc<EngineRuntime>,
    bind_override: Option<BindMode>,
    port_override: Option<u16>,
    web_dir_override: Option<PathBuf>,
) -> Result<WebUiStatusDto, String> {
    start_for_headless(runtime, bind_override, port_override, web_dir_override, false)
}

/// 由 `serve` / `daemon` 指定本次监听的 dry-run 策略。
pub(crate) fn start_for_headless(
    runtime: Arc<EngineRuntime>,
    bind_override: Option<BindMode>,
    port_override: Option<u16>,
    web_dir_override: Option<PathBuf>,
    dry_run: bool,
) -> Result<WebUiStatusDto, String> {
    let env = ProbeEnv::from_process();
    start_inner(
        &env,
        Some(&runtime),
        bind_override,
        port_override,
        web_dir_override,
        dry_run,
        false,
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（全部使用临时 `ProbeEnv`；不监听真实端口、不打开浏览器）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    fn temp_env(label: &str) -> (TempDir, ProbeEnv) {
        let root = TempDir::new(label);
        let env = ProbeEnv::for_test(root.path());
        (root, env)
    }

    fn update_settings(
        env: &ProbeEnv,
        update: &WebUiSettingsUpdateDto,
    ) -> Result<LoadedSettings, String> {
        update_settings_locked(&settings_path(env), update, None)
    }

    /// 进程级单例（`MANAGER`）的测试串行锁：只有真正读写运行状态的用例需要持有它，
    /// 避免与 `global_start_stop_and_restart_on_bind_change` 并行时互相看到对方的监听。
    fn global_state_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 从内核取一个临时回环端口；返回前 listener 已释放，调用方负责处理
    /// “释放后到真实 bind 之间被抢占”的窗口。
    fn ephemeral_loopback_port() -> u16 {
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("取临时端口失败");
        probe.local_addr().expect("读取端口失败").port()
    }

    /// 临时端口探测与实际监听之间存在释放/二次 bind 窗口；仅对真实的
    /// `[WEBUI_BIND_FAILED]` 有界换端口重试，不放宽生产端口校验、不跳过测试。
    fn retry_on_bind_conflict<T>(
        mut attempt: impl FnMut(u16) -> Result<T, String>,
    ) -> (u16, T) {
        const ATTEMPTS: usize = 8;
        let mut last_error = String::new();
        for _ in 0..ATTEMPTS {
            let port = ephemeral_loopback_port();
            match attempt(port) {
                Ok(value) => return (port, value),
                Err(error) if error.contains("[WEBUI_BIND_FAILED]") => last_error = error,
                Err(error) => panic!("启动失败：{error}"),
            }
        }
        panic!("临时端口连续 {ATTEMPTS} 次在二次 bind 时冲突：{last_error}");
    }

    /// 验证“保存设置触发的自动重启”：真实 bind 冲突时自动重启已停止旧监听，
    /// 先恢复 local 基线再换新端口重试；成功轮次仍走自动重启路径。
    fn restart_on_fresh_port(env: &ProbeEnv, avoid: u16) -> (u16, WebUiSettingsDto) {
        const ATTEMPTS: usize = 8;
        let mut last_error = String::new();
        for _ in 0..ATTEMPTS {
            let port = loop {
                let candidate = ephemeral_loopback_port();
                if candidate != avoid {
                    break candidate;
                }
            };
            let changed = settings_dto_after_update(
                env,
                &WebUiSettingsUpdateDto {
                    enabled: false,
                    bind_mode: "lan".to_string(),
                    port,
                    smb_base_url: None,
                },
                None,
            )
            .expect("保存并重启失败");
            if changed.running {
                return (port, changed);
            }
            let warning = changed.warning.unwrap_or_default();
            if !warning.contains("[WEBUI_BIND_FAILED]") {
                panic!("按新绑定设置重启监听失败：{warning}");
            }
            last_error = warning;
            // 自动重启失败时旧监听已停止；先恢复 local 基线，下一轮才能继续验证自动重启。
            let (_, restored) = retry_on_bind_conflict(|baseline_port| {
                start_inner(
                    env,
                    None,
                    Some(BindMode::Local),
                    Some(baseline_port),
                    None,
                    false,
                    false,
                )
            });
            assert!(restored.running, "恢复 local 基线失败");
        }
        panic!("自动重启连续 {ATTEMPTS} 次在二次 bind 时冲突：{last_error}");
    }

    #[test]
    fn default_settings_are_generated_and_persisted_stably() {
        let (root, env) = temp_env("webui-settings-default");
        let expected_path = root.path().join("local").join("Blushift").join(SETTINGS_FILE_NAME);
        assert_eq!(settings_path(&env), expected_path);

        let first = load_settings(&env);
        assert!(first.settings.enabled, "默认应开启 WebUI（仍只绑定回环）");
        assert_eq!(first.settings.bind_mode, "local");
        assert_eq!(first.settings.port, DEFAULT_PORT);
        assert_eq!(first.settings.smb_base_url, "");
        assert!(is_valid_token(&first.settings.token));
        assert_eq!(first.settings.token.len(), 32);
        assert!(first.warning.is_none(), "首次读取不应有警告：{:?}", first.warning);
        assert!(expected_path.is_file(), "首次读取应落盘默认设置");

        let second = load_settings(&env);
        assert_eq!(first.settings.token, second.settings.token, "token 必须稳定");
        assert_eq!(first.settings, second.settings);
    }

    #[test]
    fn existing_settings_with_enabled_false_are_respected() {
        let (root, env) = temp_env("webui-settings-opt-out");
        let path = settings_path(&env);
        std::fs::create_dir_all(path.parent().expect("应有父目录")).expect("创建目录失败");
        let token = new_token();
        std::fs::write(
            &path,
            format!(
                r#"{{ "enabled": false, "bindMode": "local", "port": 17890, "token": "{token}" }}"#
            ),
        )
        .expect("写入显式关闭设置失败");
        let _ = root;

        let loaded = load_settings(&env);
        assert!(
            !loaded.settings.enabled,
            "已存在的 enabled=false 必须被尊重（不得被默认值翻回 true）"
        );
        assert_eq!(loaded.settings.bind_mode, "local");
        assert_eq!(loaded.settings.token, token);
    }

    #[test]
    fn smb_base_url_is_validated_normalized_and_persisted() {
        let (_root, env) = temp_env("webui-settings-smb");
        let saved = update_settings(
            &env,
            &WebUiSettingsUpdateDto {
                enabled: true,
                bind_mode: "local".to_string(),
                port: DEFAULT_PORT,
                smb_base_url: Some(r"\\NAS\Shared\Movies".to_string()),
            },
        )
        .expect("合法 UNC 应保存");
        assert_eq!(saved.settings.smb_base_url, "smb://NAS/Shared/Movies");

        let loaded = load_settings(&env);
        assert_eq!(loaded.settings.smb_base_url, "smb://NAS/Shared/Movies");

        // `Some("")` 清除；`None` 保持当前值。
        let cleared = update_settings(
            &env,
            &WebUiSettingsUpdateDto {
                enabled: true,
                bind_mode: "local".to_string(),
                port: DEFAULT_PORT,
                smb_base_url: Some(String::new()),
            },
        )
        .expect("清空 SMB 地址应成功");
        assert_eq!(cleared.settings.smb_base_url, "");

        let preserved = update_settings(
            &env,
            &WebUiSettingsUpdateDto {
                enabled: true,
                bind_mode: "local".to_string(),
                port: DEFAULT_PORT,
                smb_base_url: None,
            },
        )
        .expect("None 应保持");
        assert_eq!(preserved.settings.smb_base_url, "");

        for invalid in [
            "ftp://host/share".to_string(),
            "smb://host/../secret".to_string(),
            "javascript:alert(1)".to_string(),
        ] {
            let error = update_settings(
                &env,
                &WebUiSettingsUpdateDto {
                    enabled: true,
                    bind_mode: "local".to_string(),
                    port: DEFAULT_PORT,
                    smb_base_url: Some(invalid),
                },
            )
            .expect_err("危险/非法 SMB 地址必须拒绝");
            assert!(error.contains("[WEBUI_INVALID]"), "{error}");
            assert!(error.contains("smbBaseUrl"), "{error}");
        }
    }

    #[test]
    fn settings_set_persists_enabled_bind_mode_and_port_but_keeps_token() {
        let (_root, env) = temp_env("webui-settings-save");
        let before = load_settings(&env).settings;
        let saved = update_settings(
            &env,
            &WebUiSettingsUpdateDto {
                enabled: true,
                bind_mode: "lan".to_string(),
                port: 18888,
                smb_base_url: None,
            },
        )
        .expect("保存设置失败");
        assert!(saved.settings.enabled);
        assert_eq!(saved.settings.bind_mode, "lan");
        assert_eq!(saved.settings.port, 18888);
        assert_eq!(saved.settings.token, before.token, "保存端口不得改变 token");

        let reloaded = load_settings(&env);
        assert!(reloaded.settings.enabled);
        assert_eq!(reloaded.settings.bind_mode, "lan");
        assert_eq!(reloaded.settings.port, 18888);
        assert_eq!(reloaded.settings.token, before.token);
    }

    #[test]
    fn invalid_port_and_bind_mode_are_rejected_with_stable_code() {
        let (_root, env) = temp_env("webui-settings-bad-update");
        for port in [0u16, 80, 1023] {
            let error = update_settings(
                &env,
                &WebUiSettingsUpdateDto {
                    enabled: false,
                    bind_mode: "local".to_string(),
                    port,
                    smb_base_url: None,
                },
            )
            .expect_err("非法端口必须拒绝");
            assert!(error.contains("[WEBUI_INVALID]"), "错误码不稳定：{error}");
        }
        let error = update_settings(
            &env,
            &WebUiSettingsUpdateDto {
                enabled: false,
                bind_mode: "everyone".to_string(),
                port: 17890,
                smb_base_url: None,
            },
        )
        .expect_err("非法 bindMode 必须拒绝");
        assert!(error.contains("[WEBUI_INVALID]"), "错误码不稳定：{error}");
    }

    #[test]
    fn bind_modes_parse_resolve_and_expose_expected_addresses() {
        assert_eq!(BindMode::parse("local"), Some(BindMode::Local));
        assert_eq!(BindMode::parse(" LAN "), Some(BindMode::Lan));
        assert_eq!(BindMode::parse("Public"), Some(BindMode::Public));
        assert_eq!(BindMode::parse(""), None);
        assert_eq!(BindMode::parse("0.0.0.0"), None);
        assert_eq!(BindMode::default(), BindMode::Local);

        assert_eq!(BindMode::Local.bind_ip(), Ipv4Addr::LOCALHOST);
        assert_eq!(BindMode::Lan.bind_ip(), Ipv4Addr::UNSPECIFIED);
        assert_eq!(BindMode::Public.bind_ip(), Ipv4Addr::UNSPECIFIED);
        assert!(BindMode::Local.exposure_warning().is_none());
        assert!(
            BindMode::Lan
                .exposure_warning()
                .is_some_and(|warning| warning.contains("局域网"))
        );
        assert!(
            BindMode::Public
                .exposure_warning()
                .is_some_and(|warning| warning.contains("HTTPS"))
        );
    }

    #[test]
    fn settings_read_failures_preserve_original_and_reject_updates() {
        let (_root, env) = temp_env("webui-settings-corrupt");
        let path = settings_path(&env);
        std::fs::create_dir_all(path.parent().expect("应有父目录")).expect("创建目录失败");
        let update = WebUiSettingsUpdateDto {
            enabled: true,
            bind_mode: "lan".to_string(),
            port: 18900,
            smb_base_url: None,
        };
        for original in [
            br#"{ "enabled": false, "token": "0123456789abcdef0123456789abcdef", "#.as_slice(),
            br#"{ "port": "synthetic-secret", "token": "0123456789abcdef0123456789abcdef" }"#
                .as_slice(),
            b"[]".as_slice(),
        ] {
            std::fs::write(&path, original).expect("写入测试设置");
            let loaded = load_settings(&env);
            let warning = loaded.warning.expect("解析错误需告警");
            assert!(warning.contains("[WEBUI_SETTINGS_CORRUPT]"), "{warning}");
            assert!(!warning.contains("synthetic-secret"));
            assert!(!loaded.settings.enabled);
            assert!(loaded.settings.token.is_empty());
            assert_eq!(
                std::fs::read(&path).expect("读取原配置").as_slice(),
                original
            );

            let error = update_settings(&env, &update).expect_err("解析错误应阻止局部保存");
            assert!(error.contains("[WEBUI_SETTINGS_CORRUPT]"), "{error}");
            assert!(!error.contains("synthetic-secret"));
            assert_eq!(
                std::fs::read(&path).expect("读取原配置").as_slice(),
                original
            );
        }

        std::fs::remove_file(&path).expect("移除测试文件");
        std::fs::create_dir(&path).expect("创建不可读取为文件的路径");
        let loaded = load_settings(&env);
        assert!(loaded.settings.token.is_empty());
        let warning = loaded.warning.expect("读文件失败应有 warning");
        assert!(
            warning.contains("[WEBUI_SETTINGS_UNAVAILABLE]"),
            "{warning}"
        );
        let error = update_settings(&env, &update).expect_err("读取错误应阻止局部保存");
        assert!(error.contains("读取设置文件失败"), "{error}");
        assert!(path.is_dir());
    }

    #[test]
    fn running_settings_reads_keep_current_token_and_file() {
        let root = TempDir::new("webui-running-settings");
        let path = root.path().join(SETTINGS_FILE_NAME);
        let active = "0123456789abcdef0123456789abcdef";

        let missing = load_settings_locked(&path, Some(active));
        assert_eq!(missing.settings.token, active);
        assert!(!path.exists(), "运行中读取缺失文件不应重新初始化");

        for original in [
            br#"{ "enabled": false, "token": "#.as_slice(),
            br#"{ "enabled": false, "token": "invalid", "port": 17000 }"#.as_slice(),
            br#"{ "enabled": false, "port": 17000 }"#.as_slice(),
        ] {
            std::fs::write(&path, original).expect("写入测试设置");
            let loaded = load_settings_locked(&path, Some(active));
            assert_eq!(loaded.settings.token, active);
            assert!(loaded.warning.is_some());
            assert_eq!(
                std::fs::read(&path).expect("读取原配置").as_slice(),
                original
            );
        }

        let saved = update_settings_locked(
            &path,
            &WebUiSettingsUpdateDto {
                enabled: false,
                bind_mode: "local".to_string(),
                port: 17892,
                smb_base_url: None,
            },
            Some(active),
        )
        .expect("局部保存");
        assert_eq!(saved.settings.token, active);
        assert_eq!(load_settings_locked(&path, None).settings.token, active);
    }

    #[test]
    fn explicit_webui_token_change_is_available_on_restart() {
        let root = TempDir::new("webui-explicit-token-change");
        let active = "0123456789abcdef0123456789abcdef";
        let replacement = "fedcba9876543210fedcba9876543210";
        let original = format!(r#"{{ "enabled": false, "token": "{replacement}" }}"#);
        let path = root.write(SETTINGS_FILE_NAME, original.as_bytes());

        let while_running = load_settings_locked(&path, Some(active));
        assert_eq!(while_running.settings.token, active);
        let warning = while_running.warning.expect("更换 token 需提示重启");
        assert!(
            warning.contains("[WEBUI_SETTINGS_TOKEN_CHANGED]"),
            "{warning}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("读取原配置"),
            original
        );

        let after_stop = load_settings_locked(&path, None);
        assert_eq!(after_stop.settings.token, replacement);
        assert!(after_stop.warning.is_none());

        let saved = update_settings_locked(
            &path,
            &WebUiSettingsUpdateDto {
                enabled: false,
                bind_mode: "local".to_string(),
                port: 17892,
                smb_base_url: None,
            },
            Some(active),
        )
        .expect("保存手工修改后的配置");
        assert_eq!(saved.settings.token, replacement);
    }

    #[test]
    fn invalid_fields_fall_back_with_warnings() {
        let (root, env) = temp_env("webui-settings-invalid-fields");
        let path = settings_path(&env);
        std::fs::create_dir_all(path.parent().expect("应有父目录")).expect("创建目录失败");
        std::fs::write(
            &path,
            br#"{ "enabled": true, "bindMode": "wide", "port": 80, "token": "not-a-token" }"#,
        )
        .expect("写入非法设置失败");
        let _ = root;

        let loaded = load_settings(&env);
        let warning = loaded.warning.expect("应返回警告");
        assert!(warning.contains("WEBUI_SETTINGS_INVALID"), "{warning}");
        assert!(loaded.settings.enabled, "enabled 是合法字段，应保留");
        assert_eq!(loaded.settings.bind_mode, "local", "非法 bindMode 回退 local");
        assert_eq!(loaded.settings.port, DEFAULT_PORT);
        assert!(is_valid_token(&loaded.settings.token), "token 应重新生成");
        assert_eq!(load_settings(&env).settings.token, loaded.settings.token);
    }

    #[test]
    fn missing_bind_mode_defaults_to_local() {
        let (root, env) = temp_env("webui-settings-missing-bind");
        let path = settings_path(&env);
        std::fs::create_dir_all(path.parent().expect("应有父目录")).expect("创建目录失败");
        let token = new_token();
        std::fs::write(
            &path,
            format!(r#"{{ "enabled": false, "port": 18000, "token": "{token}" }}"#),
        )
        .expect("写入旧版设置失败");

        let loaded = load_settings(&env);
        assert!(loaded.warning.is_none(), "缺 bindMode 不应算损坏：{:?}", loaded.warning);
        assert_eq!(loaded.settings.bind_mode, "local");
        assert_eq!(loaded.settings.port, 18000);
        assert_eq!(loaded.settings.token, token);
        let _ = root;
    }

    #[test]
    fn portable_layout_is_used_when_local_app_data_is_missing() {
        let root = TempDir::new("webui-settings-portable");
        let mut env = ProbeEnv::for_test(root.path());
        env.local_app_data = None;
        let expected = env.portable_data_dir().join(SETTINGS_FILE_NAME);
        assert_eq!(settings_path(&env), expected);

        let loaded = load_settings(&env);
        assert!(expected.is_file(), "便携布局也应落盘设置");
        assert!(is_valid_token(&loaded.settings.token));
        assert!(is_valid_port(loaded.settings.port));
    }

    #[test]
    fn tokens_are_lowercase_hex_and_unique() {
        let first = new_token();
        let second = new_token();
        assert!(is_valid_token(&first));
        assert!(is_valid_token(&second));
        assert_ne!(first, second, "两次生成不应相同");
        for invalid in [
            "",
            "0123",
            "0123456789abcdef0123456789abcdeG",
            "0123456789ABCDEF0123456789ABCDEF",
        ] {
            assert!(!is_valid_token(invalid), "非法 token 不应通过：{invalid}");
        }
    }

    #[test]
    fn url_helpers_are_loopback_or_lan_only() {
        assert_eq!(
            panel_url(Ipv4Addr::LOCALHOST, 17890),
            "http://127.0.0.1:17890/"
        );
        assert!(panel_url(Ipv4Addr::UNSPECIFIED, 17890).contains("0.0.0.0"));
        let ips = [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(192, 168, 1, 5),
            Ipv4Addr::new(10, 0, 0, 7),
            Ipv4Addr::new(169, 254, 1, 1),
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::UNSPECIFIED,
        ];
        assert_eq!(
            lan_urls_from_ips(&ips, 17890),
            vec![
                "http://192.168.1.5:17890/".to_string(),
                "http://10.0.0.7:17890/".to_string(),
            ],
            "只保留可用单播 IPv4（排除回环/链路本地/组播/未指定）"
        );
        let (primary, local, lan) = urls_for_mode(BindMode::Local, 17890);
        assert_eq!(primary, "http://127.0.0.1:17890/");
        assert_eq!(local, primary);
        assert!(lan.is_empty());
    }

    #[test]
    fn status_without_start_is_stopped_and_does_not_leak_token() {
        let _global = global_state_lock();
        let (_root, env) = temp_env("webui-settings-status");
        let status = status_for_env(&env);
        assert!(!status.running);
        assert!(status.enabled, "默认设置应开启 WebUI（回环）");
        assert_eq!(status.bind_mode, "local");
        assert_eq!(status.bind_address, "127.0.0.1");
        assert_eq!(status.port, DEFAULT_PORT);
        assert!(status.token_configured);
        assert!(status.url.is_none());
        assert!(status.local_url.is_none());
        assert!(status.lan_urls.is_empty());
        // `WebUiStatusDto` 结构没有 token 字段：序列化结果里也不能出现 token。
        let json = serde_json::to_value(&status).expect("状态序列化失败");
        assert!(json.get("token").is_none());
    }

    #[test]
    fn status_reports_configured_lan_mode_even_when_stopped() {
        let _global = global_state_lock();
        let (_root, env) = temp_env("webui-settings-status-lan");
        update_settings(
            &env,
            &WebUiSettingsUpdateDto {
                enabled: false,
                bind_mode: "lan".to_string(),
                port: 17891,
                smb_base_url: None,
            },
        )
        .expect("保存 lan 设置失败");
        let status = status_for_env(&env);
        assert!(!status.running);
        assert_eq!(status.bind_mode, "lan");
        assert_eq!(status.bind_address, "0.0.0.0");
        assert_eq!(status.port, 17891);
        assert!(status.exposure_warning.is_none(), "未运行时只警告配置选择");
    }

    #[test]
    fn settings_dto_includes_token_and_bind_mode_for_trusted_frontend_only() {
        let _global = global_state_lock();
        let (_root, env) = temp_env("webui-settings-dto");
        let dto = settings_dto_for_env(&env);
        assert!(is_valid_token(&dto.token));
        assert!(dto.token_configured);
        assert!(!dto.running);
        assert_eq!(dto.bind_mode, "local");
        assert_eq!(dto.port, DEFAULT_PORT);
        assert!(dto.settings_path.ends_with(SETTINGS_FILE_NAME));
        assert!(dto.last_error.is_none());
        assert!(dto.url.is_none());
    }

    #[test]
    fn open_plan_requires_running_server() {
        let _global = global_state_lock();
        let (_root, env) = temp_env("webui-settings-open");
        let error = open_plan_for_env(&env).expect_err("未启动时不应返回地址");
        assert!(error.contains("[WEBUI_NOT_RUNNING]"), "错误码不稳定：{error}");
    }

    #[test]
    fn startup_port_conflict_records_last_error_without_panicking() {
        let _global = global_state_lock();
        // 先用一个真实监听占住端口，再按同一端口启动 WebUI：必须返回稳定错误、
        // 记录 lastError（`webui_status` 可展示），且不 panic/不阻断 GUI 启动流程。
        let blocker =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("占用临时端口失败");
        let port = blocker.local_addr().expect("读取端口失败").port();
        let (_root, env) = temp_env("webui-port-conflict");
        update_settings(
            &env,
            &WebUiSettingsUpdateDto {
                enabled: true,
                bind_mode: "local".to_string(),
                port,
                smb_base_url: None,
            },
        )
        .expect("保存冲突端口设置失败");

        let error = start_for_env(&env, None).expect_err("端口冲突时不应启动成功");
        assert!(error.contains("[WEBUI_BIND_FAILED]"), "{error}");
        let status = status_for_env(&env);
        assert!(!status.running);
        assert!(
            status
                .last_error
                .as_deref()
                .is_some_and(|last| last.contains("[WEBUI_BIND_FAILED]")),
            "lastError 必须记录启动失败原因：{:?}",
            status.last_error
        );
        assert_eq!(status.bind_address, "127.0.0.1");
        drop(blocker);
        shutdown();
    }

    #[test]
    fn capabilities_for_env_marks_archive_unavailable_without_hook() {
        let (_root, env) = temp_env("webui-capabilities-archive");
        let host = blushift_core::capability::HostKind::DesktopGui;

        let disabled = capabilities_for_env(host, &env, false);
        let value = serde_json::to_value(&disabled).expect("能力快照序列化失败");
        assert_eq!(value["host"], "desktop_gui");
        assert_eq!(value["commands"]["archive_list"]["group"], "archive");
        assert_eq!(value["commands"]["archive_list"]["available"], false);
        assert_eq!(
            value["commands"]["archive_list"]["unavailableReason"],
            "档案盒功能未在当前模式启用"
        );
        // 非 Archive 能力不受影响。
        assert_eq!(value["commands"]["app_info"]["available"], true);

        let enabled = capabilities_for_env(host, &env, true);
        let value = serde_json::to_value(&enabled).expect("能力快照序列化失败");
        assert_eq!(value["commands"]["archive_list"]["available"], true);
        assert!(
            value["commands"]["archive_list"]["unavailableReason"].is_null(),
            "启用 Archive 后不应再给出不可用原因：{value}"
        );
    }

    #[test]
    fn dry_run_capabilities_preserve_read_and_unavailable_entries() {
        let mut dry_run = HostCapabilitiesResponse::for_host(
            blushift_core::capability::HostKind::WebUi,
            &WebUiSettings::default(),
            false,
        );
        let normal = dry_run.clone();
        dry_run.restrict_to_read_only();

        for (id, command) in &normal.capabilities.commands {
            let entry = &dry_run.capabilities.commands[id];
            if command.available && command.mutating {
                assert!(!entry.available, "{id}");
                assert_eq!(entry.unavailable_reason, Some(DRY_RUN_WRITE_REASON), "{id}");
            } else {
                assert_eq!(entry, command, "{id}");
            }
        }
        assert!(!dry_run.capabilities.features.mkv_split);
        assert!(!dry_run.capabilities.features.mkv_split_flac);
        assert!(!dry_run.capabilities.features.mkv_split_subtitles);
        assert!(!dry_run.capabilities.features.mkv_split_true_hd_preroll);
    }

    #[test]
    fn start_inner_starts_even_when_disabled_and_respects_overrides() {
        let _global = global_state_lock();
        let (_root, env) = temp_env("webui-start-override");
        // 先读取（并落盘）稳定 token，再模拟设置文件 enabled=false。
        let persisted_token = update_settings(
            &env,
            &WebUiSettingsUpdateDto {
                enabled: false,
                bind_mode: "local".to_string(),
                port: 19999, // 本次显式覆盖，不应使用该值
                smb_base_url: None,
            },
        )
        .expect("保存初始设置")
        .settings
        .token;

        // 必须验证“指定的端口覆盖”生效；临时端口探测释放后仍可能被其它测试/进程
        // 抢占，因此只对真实的 bind 冲突有界换端口，不跳过测试、不放宽生产校验。
        let (port, status) = retry_on_bind_conflict(|port| {
            start_inner(
                &env,
                None,
                Some(BindMode::Local),
                Some(port),
                None,
                false,
                false,
            )
        });
        assert!(status.running, "显式启动必须立即监听");
        assert_eq!(status.port, port, "portOverride 必须生效");
        assert_eq!(status.bind_mode, "local");
        assert_eq!(
            load_settings(&env).settings.token,
            persisted_token,
            "覆盖启动必须沿用 webui-settings.json 中的 token"
        );

        let stopped = stop_for_env(&env);
        assert!(!stopped.running);
        shutdown();
    }

    #[test]
    fn global_start_stop_and_restart_on_bind_change() {
        // 真实绑定两个临时端口（127.0.0.1:0）；测试内启动 → 改端口 → 自动重启 → 停止。
        // 只在此测试使用进程级单例，结束后 shutdown 清理，不留后台监听。
        let _global = global_state_lock();
        let (_root, env) = temp_env("webui-global-lifecycle");

        // 初始端口也走同一有界重选：探测释放后到真实 bind 之间可能被抢占。
        let (port_a, started) = retry_on_bind_conflict(|port| {
            update_settings(
                &env,
                &WebUiSettingsUpdateDto {
                    enabled: false,
                    bind_mode: "local".to_string(),
                    port,
                    smb_base_url: None,
                },
            )
            .expect("保存初始设置失败");
            start_for_env(&env, None)
        });
        assert!(started.running);
        assert_eq!(started.port, port_a);
        assert_eq!(started.bind_mode, "local");
        assert!(started.url.as_deref() == Some(format!("http://127.0.0.1:{port_a}/").as_str()));

        // 改端口 + 切 LAN：正在运行的服务应自动按新设置重启。
        let (port_b, changed) = restart_on_fresh_port(&env, port_a);
        assert_ne!(port_a, port_b, "两个临时端口必须不同");
        assert!(changed.running);
        assert_eq!(changed.bind_mode, "lan");
        assert_eq!(changed.port, port_b);
        let status = status_for_env(&env);
        assert_eq!(status.bind_address, "0.0.0.0");
        assert_eq!(status.port, port_b);
        assert!(status.exposure_warning.is_some(), "LAN 运行中应提示同网段可访问");

        let stopped = stop_for_env(&env);
        assert!(!stopped.running);
        assert!(stopped.url.is_none());
        shutdown();
    }
}
