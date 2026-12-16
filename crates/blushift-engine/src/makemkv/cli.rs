//! MakeMKV **完整 CLI 能力**接入（R79）：全局开关设置、`f`（内置 sdftool）/`reg`/专家
//! `raw` 原样执行、隐藏 `list` 命令的 `DRV` 解析。
//!
//! 背景：R79 前只接入了 `info` / `mkv` / `backup` 三条 robot 命令；User 明确要求把
//! MakeMKV v2.0.0 的**全部 CLI 能力**接入后端。本模块只做**可离线单测**的
//! 纯逻辑 + 进程抽象，不运行真实 `makemkvcon`、不访问光驱、不联网：
//!
//! ## 1. 全局开关默认值（`makemkv_cli_settings_get/set`）
//!
//! 官方 `usage.txt` 的全局开关（`--directio` / `--noscan` / `--cache` / `--minlength` /
//! `--upnp` / `--bindip` / `--bindport` / `--debug` / `--decrypt`）作为**默认值**持久化在
//! `<Blushift>/makemkv-cli-settings.json`（原子写入；与 `deps` 的 `settings.json` 分文件，
//! 避免更新频道写入时丢掉本模块字段——`AppSettings` 不保留未知字段）。`info` / `mkv` /
//! `backup` 统一按「请求显式值 > 全局默认 > 产品缺省」解析后应用；`-r`（robot）在本产品
//! 的三条 robot 命令上**始终为 true**（调用方保证）。
//!
//! ## 2. `f`（内置 sdftool）/ `reg` / `raw`（专家模式）
//!
//! - 命令语法（R79 实测）：`makemkvcon [全局开关] f [f 开关] <动作|SDF 子命令> [参数]`；
//!   f 开关必须在动作之前：`-d/--drive=NAME`、`-n/--no-drive`、`-i/--in=PATH`（可多次）、
//!   `-o/--out=PATH`、`-v/--verbose`、`--all-yes`；动作：`-l/--list`、`--info`、
//!   `--version`、`--tips[=addr]`；SDF 自定义命令为位置式子命令 + `extraArgs`。
//! - `reg <key>`：注册码透传；
//! - `raw <args...>`：专家模式直接 `makemkvcon <args...>`（**只允许固定 exe、无 shell、
//!   参数数组**），允许任意 CLI 命令/开关。
//! - 三者都**必须** `confirmRisk=true` 才执行（`[MAKEMKV_RISK_NOT_CONFIRMED]`）；本模块
//!   只构造 [`CliInvocation`]（`program + args`），真实执行走注入的
//!   [`RawProcessSpawner`]，单测使用脚本化 fake（[`run_raw_command`]），**不 spawn 任何
//!   真实进程**。
//!
//! ## 3. 原样输出捕获（[`run_raw_command`]）
//!
//! f/reg/raw 的输出不是 robot 行格式，需要**分开**捕获 stdout/stderr（`RealRawSpawner`
//! 两路行通道带 [`RawStream`] 标签）+ 退出码 + 耗时；超时/取消 → 立即 kill + 有界回收
//! （与 `runner` 同策略：绝不 `wait()`），并**保留已捕获的 raw 输出**（不因超时丢弃）。
//!
//! 安全边界：`confirmRisk` 门禁在命令层（`commands.rs`）；本模块永远只执行 resolver
//! 解析出的固定 `makemkvcon64.exe`，不接受前端指定可执行文件；不拼接 shell 字符串。

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::cd::job_guard::ProcessJob;
use crate::child_registry::{self, ChildKind};
use crate::makemkv::command::{CACHE_MB_STREAM, DEFAULT_MAKEMKVCON, DiscSource, MakemkvCommand};
use crate::makemkv::model::{
    DriveEntry, parse_drive_letter_token, strip_dev_prefix,
};
use crate::makemkv::parser::{RobotEvent, RobotParser};
use crate::makemkv::runner::{
    CancelFlag, Clock, KILL_DRAIN_BUDGET, KILL_POLL_INTERVAL, KILL_REAP_BUDGET, ProcessState,
    RawStream, SpawnFailure, spawn_stream_line_reader,
};

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// CLI 设置文件名（位于 `<Blushift>` 根；与依赖的 `settings.json` 分开，见模块文档）。
pub const CLI_SETTINGS_FILE_NAME: &str = "makemkv-cli-settings.json";
/// CLI 设置文件 schema（不兼容变更时递增，读到未知版本按损坏处理并回退默认值）。
pub const CLI_SETTINGS_SCHEMA: u32 = 1;

/// `--cache` 允许范围（MB）：与 BD/DVD 抓取命令层的钳制一致。
pub const CLI_CACHE_MB_MIN: u32 = 1;
/// `--cache` 上限（MB）。
pub const CLI_CACHE_MB_MAX: u32 = 4096;
/// `--minlength` 上限（秒，24h）。
pub const CLI_MINLENGTH_MAX_SECONDS: u32 = 24 * 60 * 60;

/// f/reg 默认整体超时。
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
/// 专家 `raw` 默认整体超时。
pub const DEFAULT_RAW_TIMEOUT: Duration = Duration::from_secs(120);
/// f/reg 超时下限（防误传 0/极小值立即杀进程）。
pub const TOOL_TIMEOUT_MIN: Duration = Duration::from_secs(5);
/// 专家 `raw` 超时下限。
pub const RAW_TIMEOUT_MIN: Duration = Duration::from_secs(1);
/// f/reg/raw 超时上限（30 分钟；固件刷写/全盘操作可能较久）。
pub const TOOL_TIMEOUT_MAX: Duration = Duration::from_secs(30 * 60);
/// 专家 `raw` 参数个数上限（防御误传巨大数组）。
pub const MAX_RAW_ARGS: usize = 256;
/// 单个参数最大字节数（防超长 argv 拖垮进程启动/日志）。
pub const MAX_ARG_BYTES: usize = 8 * 1024;
/// raw 捕获总上限（stdout + stderr 合计；超出部分保留前缀并标记 `truncated`）。
pub const MAX_RAW_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
/// 原样捕获的轮询间隔（超时/取消响应粒度）。
pub const RAW_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// 终止后 drain 的最大行数。
const MAX_RAW_DRAINED_LINES: usize = 512;

/// 危险操作未确认风险时的稳定错误码（`f` / `reg` / `raw` 共用）。
pub const RISK_NOT_CONFIRMED_CODE: &str = "MAKEMKV_RISK_NOT_CONFIRMED";
/// 非法参数稳定错误码。
pub const INVALID_ARGUMENT_CODE: &str = "MAKEMKV_INVALID_ARGUMENT";

/// 要求显式风险确认（`confirmRisk=true`），否则返回稳定错误串。
pub fn require_risk_confirmation(confirm_risk: Option<bool>) -> Result<(), String> {
    if confirm_risk == Some(true) {
        return Ok(());
    }
    Err(format!(
        "[{RISK_NOT_CONFIRMED_CODE}] 该操作会直接访问/修改光驱固件或执行未经验证的 MakeMKV 命令，\
         必须由前端在用户二次确认后传 confirmRisk=true 才允许执行；若只是查询信息请改用只读命令"
    ))
}

/// 参数超时解析：`None` = 默认值；钳制到 `[min, max]`。
pub fn resolve_timeout(
    requested_ms: Option<u64>,
    default: Duration,
    minimum: Duration,
    maximum: Duration,
) -> Duration {
    let timeout = requested_ms.map(Duration::from_millis).unwrap_or(default);
    timeout.clamp(minimum, maximum)
}

// ---------------------------------------------------------------------------
// 全局开关默认值（settings）
// ---------------------------------------------------------------------------

/// MakeMKV 全局开关的**产品默认值**（`makemkv_cli_settings_get/set` 持久化；全部可空）。
///
/// 语义：`None` = 不追加该开关（让 MakeMKV 用自身默认/偏好设置）；`Some` = 显式覆盖。
/// `info` / `mkv` / `backup` 请求里的同名字段优先于这里（请求 > 全局默认 > 产品缺省）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MakemkvCliSettings {
    /// `--cache=<MB>`（`None` = 用命令产品缺省：info 128 / mkv 1024 / backup 128）。
    pub cache_mb: Option<u32>,
    /// `--minlength=<秒>`（`None` = 用命令产品缺省：info/mkv 0）。
    pub minlength: Option<u32>,
    /// `--directio=true|false`（直读光盘，绕过系统缓存）。
    pub directio: Option<bool>,
    /// `--noscan`（不主动扫描其它盘；产品缺省为 true，与其它程序共存）。
    pub noscan: Option<bool>,
    /// `--debug[=file]`：`Some("")` = 只启用调试；`Some("<path>")` = 同时指定调试文件。
    pub debug: Option<String>,
    /// `--upnp=true|false`（流媒体服务器；默认关闭）。
    pub upnp: Option<bool>,
    /// `--bindip=<addr>`（UPNP/web 服务器绑定地址）。
    pub bind_ip: Option<String>,
    /// `--bindport=<port>`（web 服务器端口）。
    pub bind_port: Option<u16>,
    /// backup 默认是否 `--decrypt`。
    pub decrypt: Option<bool>,
}

fn default_settings_schema() -> u32 {
    CLI_SETTINGS_SCHEMA
}

/// 校验设置值（set 命令返回 `[MAKEMKV_INVALID_SETTINGS]`；应用侧另有钳制兜底）。
pub fn validate_cli_settings(settings: &MakemkvCliSettings) -> Result<(), String> {
    if let Some(cache) = settings.cache_mb {
        if !(CLI_CACHE_MB_MIN..=CLI_CACHE_MB_MAX).contains(&cache) {
            return Err(format!(
                "[MAKEMKV_INVALID_SETTINGS] cacheMb 必须在 {CLI_CACHE_MB_MIN}–{CLI_CACHE_MB_MAX} MB 之间（收到 {cache}）"
            ));
        }
    }
    if let Some(minlength) = settings.minlength {
        if minlength > CLI_MINLENGTH_MAX_SECONDS {
            return Err(format!(
                "[MAKEMKV_INVALID_SETTINGS] minlength 不能超过 {CLI_MINLENGTH_MAX_SECONDS} 秒（收到 {minlength}）"
            ));
        }
    }
    if let Some(port) = settings.bind_port {
        if port == 0 {
            return Err("[MAKEMKV_INVALID_SETTINGS] bindPort 不能为 0（1–65535）".to_string());
        }
    }
    if let Some(ip) = settings.bind_ip.as_deref() {
        validate_bind_ip(ip, "MAKEMKV_INVALID_SETTINGS")?;
    }
    if let Some(debug) = settings.debug.as_deref() {
        validate_debug_value(debug, "MAKEMKV_INVALID_SETTINGS")?;
    }
    Ok(())
}

fn validate_bind_ip(ip: &str, code: &str) -> Result<(), String> {
    let trimmed = ip.trim();
    if trimmed.is_empty() {
        return Err(format!("[{code}] bindIp 不能为空串；不绑定请传 null"));
    }
    if trimmed != ip {
        return Err(format!("[{code}] bindIp 不能包含首尾空白（收到 {ip:?}）"));
    }
    if trimmed.len() > 45
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | ':' | '-' | '_' | '%'))
    {
        return Err(format!(
            "[{code}] bindIp 不是合法地址（只接受 IPv4/IPv6 字面量，如 192.168.1.102 / ::1；收到 {ip:?}）"
        ));
    }
    Ok(())
}

fn validate_debug_value(value: &str, code: &str) -> Result<(), String> {
    if value.len() > 1024 {
        return Err(format!("[{code}] debug 文件路径过长（>1024 字节）"));
    }
    if value.contains('\0') || value.contains('\r') || value.contains('\n') {
        return Err(format!(
            "[{code}] debug 不能包含 NUL/换行字符（收到 {value:?}）"
        ));
    }
    Ok(())
}

/// 设置文件错误（与 `deps::updates::SettingsError` 同构；单独类型避免跨模块耦合）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliSettingsError {
    /// 文件 IO 失败。
    Io { path: PathBuf, message: String },
    /// JSON 解析失败。
    Json { path: PathBuf, message: String },
    /// schema 不受支持。
    UnsupportedSchema { found: u32, expected: u32 },
}

impl fmt::Display for CliSettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => write!(
                formatter,
                "MakeMKV CLI 设置文件读取/写入失败（{}）：{message}",
                path.display()
            ),
            Self::Json { path, message } => write!(
                formatter,
                "MakeMKV CLI 设置文件格式错误（{}）：{message}",
                path.display()
            ),
            Self::UnsupportedSchema { found, expected } => write!(
                formatter,
                "MakeMKV CLI 设置文件 schema={found} 不受支持（期望 {expected}）；已回退默认值"
            ),
        }
    }
}

impl std::error::Error for CliSettingsError {}

/// `makemkv-cli-settings.json` 的磁盘形态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CliSettingsFile {
    /// schema 版本。
    #[serde(default = "default_settings_schema")]
    schema: u32,
    /// 设置值。
    #[serde(default)]
    settings: MakemkvCliSettings,
    /// 最近写入时间（UTC ISO-8601；仅展示/排障）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
}

/// CLI 设置文件路径：`<Blushift 根>/makemkv-cli-settings.json`。
pub fn cli_settings_path(blushift_root: &Path) -> PathBuf {
    blushift_root.join(CLI_SETTINGS_FILE_NAME)
}

/// 读取 CLI 设置（文件不存在 → 默认值；损坏/未知 schema → 结构化错误，由调用方回退）。
pub fn load_cli_settings(path: &Path) -> Result<MakemkvCliSettings, CliSettingsError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MakemkvCliSettings::default());
        }
        Err(error) => {
            return Err(CliSettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            });
        }
    };
    let file: CliSettingsFile =
        serde_json::from_slice(&bytes).map_err(|error| CliSettingsError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    if file.schema != CLI_SETTINGS_SCHEMA {
        return Err(CliSettingsError::UnsupportedSchema {
            found: file.schema,
            expected: CLI_SETTINGS_SCHEMA,
        });
    }
    // 防御：磁盘上可能有手工改坏的越界值；读取时钳制（写入口另有严格校验）。
    Ok(sanitize_settings(file.settings))
}

/// 把设置钳制到安全范围（应用侧兜底；不用于校验用户输入）。
pub fn sanitize_settings(mut settings: MakemkvCliSettings) -> MakemkvCliSettings {
    settings.cache_mb = settings
        .cache_mb
        .map(|value| value.clamp(CLI_CACHE_MB_MIN, CLI_CACHE_MB_MAX));
    settings.minlength = settings
        .minlength
        .map(|value| value.min(CLI_MINLENGTH_MAX_SECONDS));
    settings.bind_port = settings.bind_port.filter(|port| *port != 0);
    settings
}

/// 原子写入 CLI 设置（同目录临时文件 + rename；失败不会留下半截 JSON）。
pub fn save_cli_settings(
    path: &Path,
    settings: &MakemkvCliSettings,
    now: SystemTime,
) -> Result<(), CliSettingsError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| CliSettingsError::Io {
            path: parent.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let file = CliSettingsFile {
        schema: CLI_SETTINGS_SCHEMA,
        settings: settings.clone(),
        updated_at: Some(crate::deps::manifest::system_time_to_iso8601(now)),
    };
    let mut json = serde_json::to_string_pretty(&file).map_err(|error| CliSettingsError::Json {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{}.tmp-{}",
        CLI_SETTINGS_FILE_NAME,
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
            Err(CliSettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// 请求覆盖 + 生效开关
// ---------------------------------------------------------------------------

/// `info` / `mkv` / `backup` 请求可覆盖的全局开关（全部可选；`None` = 用设置默认）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MakemkvCliOverrides {
    /// `--cache=<MB>`。
    pub cache_mb: Option<u32>,
    /// `--minlength=<秒>`。
    pub minlength: Option<u32>,
    /// `--directio`。
    pub directio: Option<bool>,
    /// `--noscan`。
    pub noscan: Option<bool>,
    /// `--debug[=file]`。
    pub debug: Option<String>,
    /// `--upnp`。
    pub upnp: Option<bool>,
    /// `--bindip`。
    pub bind_ip: Option<String>,
    /// `--bindport`。
    pub bind_port: Option<u16>,
    /// backup `--decrypt`。
    pub decrypt: Option<bool>,
}

/// 校验请求级覆盖（命令层返回 `[MAKEMKV_INVALID_REQUEST]`）。
///
/// 与 settings 的严格校验不同：**数值范围按既有契约钳制**（R61/R79 兼容——请求里
/// `cacheMb=0`/`minlength` 超界只钳制不 reject），这里只校验无法安全钳制的格式
/// （bindIp/debug 的非法字符）。
pub fn validate_cli_overrides(overrides: &MakemkvCliOverrides) -> Result<(), String> {
    if let Some(ip) = overrides.bind_ip.as_deref() {
        if !ip.trim().is_empty() {
            validate_bind_ip(ip, "MAKEMKV_INVALID_REQUEST")?;
        }
    }
    if let Some(debug) = overrides.debug.as_deref() {
        validate_debug_value(debug, "MAKEMKV_INVALID_REQUEST")?;
    }
    Ok(())
}

/// 各命令的产品缺省值（settings/请求都未提供时使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchDefaults {
    /// 缺省 `--cache`（MB）。
    pub cache_mb: u32,
    /// 缺省 `--minlength`（秒；`None` = 不追加）。
    pub minlength: Option<u32>,
    /// 缺省是否 `--noscan`（产品策略：info/mkv/backup 默认 true）。
    pub noscan: bool,
    /// 缺省是否 `--decrypt`（仅 backup 有意义）。
    pub decrypt: bool,
}

impl SwitchDefaults {
    /// `info`：cache 128 / minlength 0 / noscan / 不解密。
    pub fn info() -> Self {
        Self {
            cache_mb: crate::makemkv::titles::DEFAULT_INFO_CACHE_MB,
            minlength: Some(crate::makemkv::titles::DEFAULT_MINLENGTH_SECONDS),
            noscan: true,
            decrypt: false,
        }
    }

    /// `mkv`：cache 1024 / minlength 0 / noscan / 不解密。
    pub fn mkv() -> Self {
        Self {
            cache_mb: crate::makemkv::command::CACHE_MB_BLURAY,
            minlength: Some(crate::makemkv::titles::DEFAULT_MINLENGTH_SECONDS),
            noscan: true,
            decrypt: false,
        }
    }

    /// `backup`：cache 128（流式/备份建议值），不追加 `--minlength`，noscan / 默认不解密。
    pub fn backup() -> Self {
        Self {
            cache_mb: CACHE_MB_STREAM,
            minlength: None,
            noscan: true,
            decrypt: false,
        }
    }
}

/// 解析后的生效全局开关（命令构造/VO 断言用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveSwitches {
    /// `--cache=<MB>`。
    pub cache_mb: u32,
    /// `--minlength=<秒>`（`None` = 不追加）。
    pub minlength: Option<u32>,
    /// 是否追加 `--noscan`。
    pub noscan: bool,
    /// 是否 `--decrypt`（只有 backup 的构建器会输出）。
    pub decrypt: bool,
    /// 附加开关（固定顺序：`--directio` → `--upnp` → `--bindip` → `--bindport` →
    /// `--debug`；每条都是完整 argv 元素）。
    pub extras: Vec<String>,
}

impl EffectiveSwitches {
    /// 附加开关（不含 `--noscan`/`--cache`/`--minlength`/`--decrypt`）。
    pub fn extra_options(&self) -> Vec<String> {
        self.extras.clone()
    }
}

/// 解析生效开关：`overrides > settings > defaults`；越界值钳制（设置已在写入口校验）。
pub fn resolve_switches(
    settings: &MakemkvCliSettings,
    overrides: &MakemkvCliOverrides,
    defaults: SwitchDefaults,
) -> EffectiveSwitches {
    let cache_mb = overrides
        .cache_mb
        .or(settings.cache_mb)
        .unwrap_or(defaults.cache_mb)
        .clamp(CLI_CACHE_MB_MIN, CLI_CACHE_MB_MAX);
    let minlength = overrides
        .minlength
        .or(settings.minlength)
        .or(defaults.minlength)
        .map(|value| value.min(CLI_MINLENGTH_MAX_SECONDS));
    let noscan = overrides
        .noscan
        .or(settings.noscan)
        .unwrap_or(defaults.noscan);
    let decrypt = overrides
        .decrypt
        .or(settings.decrypt)
        .unwrap_or(defaults.decrypt);
    let directio = overrides.directio.or(settings.directio);
    let upnp = overrides.upnp.or(settings.upnp);
    let bind_ip = overrides
        .bind_ip
        .clone()
        .or_else(|| settings.bind_ip.clone());
    let bind_port = overrides.bind_port.or(settings.bind_port);
    let debug = overrides.debug.clone().or_else(|| settings.debug.clone());
    let mut extras = Vec::new();
    if let Some(enabled) = directio {
        extras.push(format!("--directio={enabled}"));
    }
    if let Some(enabled) = upnp {
        extras.push(format!("--upnp={enabled}"));
    }
    if let Some(address) = bind_ip.filter(|value| !value.trim().is_empty()) {
        extras.push(format!("--bindip={}", address.trim()));
    }
    if let Some(port) = bind_port.filter(|port| *port != 0) {
        extras.push(format!("--bindport={port}"));
    }
    if let Some(debug) = debug {
        if debug.is_empty() {
            extras.push("--debug".to_string());
        } else {
            extras.push(format!("--debug={debug}"));
        }
    }
    EffectiveSwitches {
        cache_mb,
        minlength,
        noscan,
        decrypt,
        extras,
    }
}

/// 把生效开关应用到命令构造器（开关仍全部输出在动词之前）。
pub fn apply_switches(command: MakemkvCommand, switches: &EffectiveSwitches) -> MakemkvCommand {
    let mut command = command;
    if switches.noscan {
        command = command.noscan();
    }
    command = command.cache(switches.cache_mb);
    if let Some(minlength) = switches.minlength {
        command = command.minlength(minlength);
    }
    for option in &switches.extras {
        command = command.option(option.clone());
    }
    command
}

/// `info` 命令（robot + 全局开关；开关全部在 `info` 之前）。
pub fn info_command(source: DiscSource, switches: &EffectiveSwitches) -> MakemkvCommand {
    apply_switches(MakemkvCommand::default_program().robot_io(), switches).info(source)
}

/// `backup` 命令（robot + 全局开关；backup 不输出 `--minlength`，`--decrypt` 仅此处）。
pub fn backup_command(
    source: DiscSource,
    destination: impl AsRef<Path>,
    switches: &EffectiveSwitches,
) -> MakemkvCommand {
    let mut backup_switches = switches.clone();
    backup_switches.minlength = None;
    apply_switches(
        MakemkvCommand::default_program().robot_io(),
        &backup_switches,
    )
    .backup(source, destination, switches.decrypt)
}

/// 驱动器扫描命令：robot `info disc:9999`（MakeMKV 1.x / 2.0.0 均可用）。
///
/// MakeMKV 2.0.0 移除了隐藏的 `-r list` 动词（`Invalid command: list`，exit -2）；
/// `info disc:9999` 在两个大版本都输出相同的 `DRV:` robot 行，因此与
/// [`crate::makemkv::command::list_drives_command`] 同源。
pub fn cli_drives_command() -> MakemkvCommand {
    MakemkvCommand::default_program()
        .robot_io()
        .info(DiscSource::all_drives())
}

// ---------------------------------------------------------------------------
// 隐藏 `list` 的 DRV 解析（复用 robot parser）
// ---------------------------------------------------------------------------

/// 一条 `DRV` 行（解析后的 [`DriveEntry`] + 原始行文本）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliDriveEntry {
    /// 解析后的驱动器模型（与 `info disc:9999` 共用）。
    pub drive: DriveEntry,
    /// 原始 `DRV:` 行（前端展示/诊断用；未做任何改写）。
    pub raw: String,
}

/// `list` 日志解析结果（纯函数；不访问设备）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CliDrivesParse {
    /// 按出现顺序的驱动器。
    pub drives: Vec<CliDriveEntry>,
    /// 成功解析的非空行数。
    pub parsed_lines: u64,
    /// 未知/畸形行数。
    pub unknown_lines: u64,
    /// 最后一条未知行（诊断用）。
    pub last_unknown: Option<String>,
}

/// 从 `info disc:9999` 的 robot 日志解析 `DRV` 行（复用 [`RobotParser`]，与 `info` 扫描同源）。
pub fn parse_cli_drives(log: &str) -> CliDrivesParse {
    let mut parser = RobotParser::new();
    let mut drives = Vec::new();
    for line in log.lines() {
        let events = parser.push_line(line);
        for event in events {
            if let RobotEvent::Drive(drive) = event {
                drives.push(CliDriveEntry {
                    drive,
                    raw: line.to_string(),
                });
            }
        }
    }
    CliDrivesParse {
        drives,
        parsed_lines: parser.parsed_lines(),
        unknown_lines: parser.unknown_lines(),
        last_unknown: parser.last_unknown_line().map(str::to_string),
    }
}

// ---------------------------------------------------------------------------
// f / reg / raw 命令构造（只构造 program + args，从不执行）
// ---------------------------------------------------------------------------

/// 一次外部 CLI 调用（固定 exe 的完整 argv；**无 shell**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliInvocation {
    /// 可执行文件（命令层传 resolver 解析出的绝对路径；测试用默认名）。
    pub program: String,
    /// 参数数组（原样传给 `std::process::Command::args`）。
    pub args: Vec<String>,
}

impl CliInvocation {
    /// 构造（不校验；调用方/builder 负责校验）。
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
        }
    }

    /// 完整 argv（program 在首位）。
    pub fn build(&self) -> Vec<String> {
        let mut argv = Vec::with_capacity(1 + self.args.len());
        argv.push(self.program.clone());
        argv.extend(self.args.iter().cloned());
        argv
    }

    /// 供日志/错误展示的单行命令（简单引号；**不是** shell 转义）。
    pub fn command_line(&self) -> String {
        self.build()
            .iter()
            .map(|arg| {
                if arg.chars().any(|ch| matches!(ch, ' ' | '\t' | '"')) {
                    format!("\"{}\"", arg.replace('"', "\\\""))
                } else {
                    arg.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn validate_argv_element(value: &str, what: &str) -> Result<(), String> {
    if value.contains('\0') {
        return Err(format!(
            "[{INVALID_ARGUMENT_CODE}] {what} 不能包含 NUL 字符"
        ));
    }
    if value.len() > MAX_ARG_BYTES {
        return Err(format!(
            "[{INVALID_ARGUMENT_CODE}] {what} 过长（> {MAX_ARG_BYTES} 字节）"
        ));
    }
    Ok(())
}

fn validate_no_newlines(value: &str, what: &str) -> Result<(), String> {
    if value.contains('\r') || value.contains('\n') {
        return Err(format!("[{INVALID_ARGUMENT_CODE}] {what} 不能包含换行字符"));
    }
    Ok(())
}

/// f 动作（`-l` / `--info` / `--version` / `--tips[=addr]` / SDF 自定义子命令）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirmwareAction {
    /// `f -l`（列出 SDF 可访问的驱动器）。
    List,
    /// `f [-d NAME] --info`。
    Info,
    /// `f [-d NAME] --version`。
    Version,
    /// `f --tips[=addr]`。
    Tips {
        /// 可选地址（`--tips=<addr>`）。
        address: Option<String>,
    },
    /// SDF 自定义子命令（位置式；其后追加 `extraArgs`）。
    Custom {
        /// 子命令名（原样透传，如 `rawflash`）。
        command: String,
    },
}

/// `makemkv_firmware_run` 的规范化参数（命令层校验后传入；纯数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareOptions {
    /// 目标驱动器：盘符（`F` / `F:` → `-d F:`）或原始设备名（`\\.\F:` / `/dev/sr0`）。
    pub drive: Option<String>,
    /// `-n/--no-drive`（无驱动器模式）。
    pub no_drive: bool,
    /// 动作。
    pub action: FirmwareAction,
    /// `-i/--in=<PATH>`（可多次）。
    pub input_files: Vec<String>,
    /// `-o/--out=<PATH>`。
    pub output_dir: Option<String>,
    /// `-v/--verbose`。
    pub verbose: bool,
    /// `--all-yes`。
    pub all_yes: bool,
    /// 自定义子命令的附加位置参数（动作/开关之后原样追加）。
    pub extra_args: Vec<String>,
}

/// 把用户输入的动作字符串归一为 [`FirmwareAction`]（大小写/前导 `-` 容错）。
pub fn parse_firmware_action(
    command: &str,
    tips_address: Option<String>,
) -> Result<FirmwareAction, String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "[{INVALID_ARGUMENT_CODE}] firmware command 不能为空（list/info/version/tips 或 SDF 子命令）"
        ));
    }
    validate_argv_element(trimmed, "firmware command")?;
    validate_no_newlines(trimmed, "firmware command")?;
    let normalized = trimmed.trim_start_matches('-').trim().to_ascii_lowercase();
    if let Some(address) = tips_address.as_deref() {
        if normalized != "tips" {
            return Err(format!(
                "[{INVALID_ARGUMENT_CODE}] tipsAddr 只能与 command=tips 一起使用（收到 command={trimmed:?}）"
            ));
        }
        let address = address.trim();
        if address.is_empty() {
            return Err(format!(
                "[{INVALID_ARGUMENT_CODE}] tipsAddr 不能为空串（不需要地址请传 null）"
            ));
        }
        validate_argv_element(address, "tipsAddr")?;
        validate_no_newlines(address, "tipsAddr")?;
        if address.chars().any(char::is_whitespace) {
            return Err(format!(
                "[{INVALID_ARGUMENT_CODE}] tipsAddr 不能包含空白（收到 {address:?}）"
            ));
        }
    }
    let action = match normalized.as_str() {
        "list" | "l" => FirmwareAction::List,
        "info" => FirmwareAction::Info,
        "version" => FirmwareAction::Version,
        "tips" => FirmwareAction::Tips {
            address: tips_address.map(|value| value.trim().to_string()),
        },
        _ => FirmwareAction::Custom {
            command: trimmed.to_string(),
        },
    };
    Ok(action)
}

/// 归一化 `f` 的驱动器参数：盘符 → `F:`；其它原始设备名原样（去空白）。
pub fn normalize_firmware_drive(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(format!("[{INVALID_ARGUMENT_CODE}] drive 为空串"));
    }
    validate_argv_element(trimmed, "drive")?;
    validate_no_newlines(trimmed, "drive")?;
    // sdftool `-d` 使用 Windows 风格盘符；Linux 设备路径（/dev/srN、srN）原样保留。
    // 单字符 `f` / `a` 在这里是盘符（→ `F:` / `A:`），绝不按 Linux 槽位折叠。
    let candidate = strip_dev_prefix(trimmed).unwrap_or(trimmed).trim();
    let candidate = candidate.strip_prefix(r"\\.\").unwrap_or(candidate);
    if let Some(letter) = parse_drive_letter_token(candidate.trim(), false) {
        return Ok(format!("{letter}:"));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(format!(
            "[{INVALID_ARGUMENT_CODE}] drive 不能包含空白（收到 {trimmed:?}）"
        ));
    }
    Ok(trimmed.to_string())
}

/// 构造 `f` 命令（内置 sdftool）：`program f [-d NAME] [-n] [-v] [--all-yes]
/// [-i PATH]... [-o PATH] <动作|SDF 子命令> [extraArgs...]`。
pub fn build_firmware_invocation(
    program: &str,
    options: &FirmwareOptions,
) -> Result<CliInvocation, String> {
    if program.trim().is_empty() {
        return Err(format!("[{INVALID_ARGUMENT_CODE}] program 不能为空"));
    }
    let mut args = vec!["f".to_string()];
    let drive = match options.drive.as_deref() {
        Some(raw) => Some(normalize_firmware_drive(raw)?),
        None => None,
    };
    if matches!(options.action, FirmwareAction::List) && drive.is_some() {
        return Err(format!(
            "[{INVALID_ARGUMENT_CODE}] command=list 不接受 drive（`f -l` 无目标；查询指定光驱请用 info/version）"
        ));
    }
    if options.no_drive && drive.is_some() {
        return Err(format!(
            "[{INVALID_ARGUMENT_CODE}] drive 与 noDrive 互斥：指定了驱动器就不能再传 -n/--no-drive"
        ));
    }
    if let Some(drive) = &drive {
        args.push("-d".to_string());
        args.push(drive.clone());
    }
    if options.no_drive {
        args.push("-n".to_string());
    }
    if options.verbose {
        args.push("-v".to_string());
    }
    if options.all_yes {
        args.push("--all-yes".to_string());
    }
    for input in &options.input_files {
        if input.trim().is_empty() {
            return Err(format!("[{INVALID_ARGUMENT_CODE}] inputFiles 不能包含空串"));
        }
        validate_argv_element(input, "inputFiles")?;
        args.push("-i".to_string());
        args.push(input.clone());
    }
    if let Some(output) = options.output_dir.as_deref() {
        let trimmed = output.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "[{INVALID_ARGUMENT_CODE}] outputDir 不能为空串（不需要请传 null）"
            ));
        }
        validate_argv_element(trimmed, "outputDir")?;
        validate_no_newlines(trimmed, "outputDir")?;
        args.push("-o".to_string());
        args.push(trimmed.to_string());
    }
    match &options.action {
        FirmwareAction::List => args.push("-l".to_string()),
        FirmwareAction::Info => args.push("--info".to_string()),
        FirmwareAction::Version => args.push("--version".to_string()),
        FirmwareAction::Tips {
            address: Some(address),
        } => {
            args.push(format!("--tips={address}"));
        }
        FirmwareAction::Tips { address: None } => args.push("--tips".to_string()),
        FirmwareAction::Custom { command } => args.push(command.clone()),
    }
    for extra in &options.extra_args {
        if extra.is_empty() {
            return Err(format!("[{INVALID_ARGUMENT_CODE}] extraArgs 不能包含空串"));
        }
        validate_argv_element(extra, "extraArgs")?;
        validate_no_newlines(extra, "extraArgs")?;
        args.push(extra.clone());
    }
    Ok(CliInvocation::new(program.to_string(), args))
}

/// 构造 `reg` 命令：`program reg <key>`（key 原样透传，不拆分空格）。
pub fn build_reg_invocation(program: &str, key: &str) -> Result<CliInvocation, String> {
    if program.trim().is_empty() {
        return Err(format!("[{INVALID_ARGUMENT_CODE}] program 不能为空"));
    }
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(format!("[{INVALID_ARGUMENT_CODE}] 注册码 key 不能为空"));
    }
    validate_argv_element(trimmed, "key")?;
    validate_no_newlines(trimmed, "key")?;
    Ok(CliInvocation::new(
        program.to_string(),
        vec!["reg".to_string(), trimmed.to_string()],
    ))
}

/// 构造专家 `raw` 命令：`program <args...>`（参数数组原样；无 shell/不重排）。
pub fn build_raw_invocation(program: &str, args: &[String]) -> Result<CliInvocation, String> {
    if program.trim().is_empty() {
        return Err(format!("[{INVALID_ARGUMENT_CODE}] program 不能为空"));
    }
    if args.is_empty() {
        return Err(format!(
            "[{INVALID_ARGUMENT_CODE}] args 不能为空：专家模式至少需要一个参数（如 \"info\"）"
        ));
    }
    if args.len() > MAX_RAW_ARGS {
        return Err(format!(
            "[{INVALID_ARGUMENT_CODE}] args 过多（{} > {MAX_RAW_ARGS}），请拆分为多次调用",
            args.len()
        ));
    }
    for arg in args {
        if arg.is_empty() {
            return Err(format!(
                "[{INVALID_ARGUMENT_CODE}] args 不能包含空串（如需传空值请说明理由并改用 f/info 等结构化命令）"
            ));
        }
        validate_argv_element(arg, "args")?;
        validate_no_newlines(arg, "args")?;
    }
    Ok(CliInvocation::new(program.to_string(), args.to_vec()))
}

/// 默认程序名（生产路径总会被 resolver 的绝对路径覆盖；测试/日志用）。
pub fn default_program() -> &'static str {
    DEFAULT_MAKEMKVCON
}

// ---------------------------------------------------------------------------
// 原样输出捕获（f / reg / raw）
// ---------------------------------------------------------------------------

/// 原样捕获的一次 CLI 执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawCommandRun {
    /// stdout（按行拼接，末尾带换行；超限截断见 [`RawCommandRun::truncated`]）。
    pub stdout: String,
    /// stderr（按行拼接，末尾带换行）。
    pub stderr: String,
    /// 退出码（超时/取消被 kill 时可能为 `None`）。
    pub exit_code: Option<i32>,
    /// 从 spawn 到结束的耗时。
    pub elapsed: Duration,
    /// 结束方式。
    pub outcome: RawOutcome,
    /// 输出是否因超过 [`MAX_RAW_CAPTURE_BYTES`] 被截断。
    pub truncated: bool,
    /// kill 已发出但 [`KILL_REAP_BUDGET`] 内未确认退出（内核 IRP 挂起场景）。
    pub kill_unconfirmed: bool,
}

/// 原样捕获的结束方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawOutcome {
    /// 进程正常结束（无论退出码是否 0）。
    Completed,
    /// 整体超时 → 已 kill。
    TimedOut,
    /// 用户取消 → 已 kill。
    Cancelled,
}

impl RawOutcome {
    /// 稳定小写标签（DTO 用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::TimedOut => "timedOut",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 子进程读一行原样输出等待的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawWait {
    /// 读到一行（带流标签）。
    Chunk(RawStream, String),
    /// 超时（无输出）。
    Timeout,
    /// 输出结束。
    Eof,
}

/// 非阻塞 drain 一行原样输出的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawDrain {
    /// 读到一行（带流标签）。
    Chunk(RawStream, String),
    /// 当前没有缓冲行，但读通道仍打开。
    Empty,
    /// 读通道已结束。
    Eof,
}

/// 可注入的原样输出子进程（生产：[`RealRawProcess`]；单测：脚本化 fake）。
pub trait RawProcess: Send {
    /// 最多等待 `timeout` 读一行。
    fn next_chunk(&mut self, timeout: Duration) -> RawWait;
    /// 非阻塞读一行（终止后回收缓冲输出；不得阻塞）。
    fn try_chunk(&mut self) -> RawDrain;
    /// 非阻塞查询是否已退出（不得阻塞；不得调用 `wait()`）。
    fn try_wait(&mut self) -> ProcessState;
    /// 立即请求终止（幂等且**不等待**）。
    fn kill(&mut self);
    /// R4：有界回收窗口过半仍 `Running` 时的**第二次**终止请求（默认空实现）。
    ///
    /// 与 [`Self::kill`] 分开是为了让离线 fake 保持「一次终止请求」的计数语义；
    /// [`RealRawProcess`] 覆盖为再次 `TerminateJobObject` + `TerminateProcess`。
    fn reissue_kill(&mut self) {}
    /// 退出码（仅在已确认退出后可读）。
    fn exit_code(&mut self) -> Option<i32>;
}

/// 可注入的原样输出进程工厂。
pub trait RawProcessSpawner: Send + Sync {
    /// 按固定 exe + argv 启动进程。
    fn spawn(&self, invocation: &CliInvocation) -> Result<Box<dyn RawProcess>, SpawnFailure>;
}

/// 原样捕获的运行限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawLimits {
    /// 整体超时（`None` = 不限制）。
    pub timeout: Option<Duration>,
    /// 轮询间隔（超时/取消响应粒度）。
    pub poll_interval: Duration,
}

impl RawLimits {
    /// 指定整体超时（轮询用 [`RAW_POLL_INTERVAL`]）。
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout: Some(timeout),
            poll_interval: RAW_POLL_INTERVAL,
        }
    }

    /// 不限制超时（仅供调用方自行取消；命令层不暴露）。
    pub fn unlimited() -> Self {
        Self {
            timeout: None,
            poll_interval: RAW_POLL_INTERVAL,
        }
    }
}

/// 行缓冲：stdout/stderr 分开、合计上限、UTF-8 边界安全截断。
struct CaptureBuffer {
    stdout: String,
    stderr: String,
    captured_bytes: usize,
    truncated: bool,
}

impl CaptureBuffer {
    fn new() -> Self {
        Self {
            stdout: String::new(),
            stderr: String::new(),
            captured_bytes: 0,
            truncated: false,
        }
    }

    fn push(&mut self, stream: RawStream, line: &str) {
        let needed = line.len() + 1;
        if self.captured_bytes + needed > MAX_RAW_CAPTURE_BYTES {
            let room = MAX_RAW_CAPTURE_BYTES.saturating_sub(self.captured_bytes);
            let prefix = truncate_utf8(line, room.saturating_sub(1));
            self.target(stream).push_str(prefix);
            if !prefix.is_empty() {
                self.target(stream).push('\n');
            }
            self.truncated = true;
            // 已到上限：后续输出不再累积（仍消耗管道，避免子进程因背压挂死）。
            self.captured_bytes = MAX_RAW_CAPTURE_BYTES;
            return;
        }
        self.target(stream).push_str(line);
        self.target(stream).push('\n');
        self.captured_bytes += needed;
    }

    fn target(&mut self, stream: RawStream) -> &mut String {
        match stream {
            RawStream::Stdout => &mut self.stdout,
            RawStream::Stderr => &mut self.stderr,
        }
    }
}

/// 在 UTF-8 字符边界处截断（`max_bytes` 未落在边界时向前收）。
fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// 执行一次原样捕获命令（f / reg / raw）。
///
/// - 每行输出通过 `on_chunk(stream, line)` 实时回调（命令层可用于日志/展示）；
/// - 超时/取消 → 立即 kill + 有界回收（[`KILL_REAP_BUDGET`] / [`KILL_DRAIN_BUDGET`]），
///   **已捕获输出保留**（不因超时丢弃）；
/// - 返回 [`RawCommandRun`]；spawn 失败返回 [`SpawnFailure`]。
pub fn run_raw_command(
    invocation: &CliInvocation,
    spawner: &dyn RawProcessSpawner,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    limits: &RawLimits,
    on_chunk: &mut dyn FnMut(RawStream, &str),
) -> Result<RawCommandRun, SpawnFailure> {
    let mut process = spawner.spawn(invocation)?;
    let start = clock.now();
    let mut capture = CaptureBuffer::new();
    let mut exit_code = None;
    let mut outcome = RawOutcome::Completed;
    loop {
        if cancel.is_cancelled() {
            outcome = RawOutcome::Cancelled;
            break;
        }
        let now = clock.now();
        if let Some(timeout) = limits.timeout {
            if now.saturating_duration_since(start) >= timeout {
                outcome = RawOutcome::TimedOut;
                break;
            }
        }
        match process.next_chunk(limits.poll_interval) {
            RawWait::Chunk(stream, line) => {
                on_chunk(stream, &line);
                capture.push(stream, &line);
            }
            RawWait::Timeout => {}
            RawWait::Eof => {
                exit_code = process.exit_code();
                break;
            }
        }
    }

    let mut kill_unconfirmed = false;
    if outcome != RawOutcome::Completed {
        kill_unconfirmed = terminate_and_drain_raw(&mut *process, &mut capture, on_chunk);
        if exit_code.is_none() {
            exit_code = process.exit_code();
        }
    }
    Ok(RawCommandRun {
        stdout: capture.stdout,
        stderr: capture.stderr,
        exit_code,
        elapsed: clock.now().saturating_duration_since(start),
        outcome,
        truncated: capture.truncated,
        kill_unconfirmed,
    })
}

/// kill 后有界回收（与 robot 执行泵同策略：绝不 `wait()`）。返回 `kill_unconfirmed`。
fn terminate_and_drain_raw(
    process: &mut dyn RawProcess,
    capture: &mut CaptureBuffer,
    on_chunk: &mut dyn FnMut(RawStream, &str),
) -> bool {
    process.kill();
    let mut exited = false;
    let reap_started = Instant::now();
    let reap_deadline = reap_started + KILL_REAP_BUDGET;
    // R4：预算过半仍未退出时补一次终止请求（整个窗口最多一次）。
    let reissue_at = reap_started + KILL_REAP_BUDGET / 2;
    let mut kill_reissued = false;
    loop {
        match process.try_wait() {
            ProcessState::Exited(_) => {
                exited = true;
                break;
            }
            ProcessState::Running => {
                let now = Instant::now();
                if now >= reap_deadline {
                    break;
                }
                if !kill_reissued && now >= reissue_at {
                    kill_reissued = true;
                    process.reissue_kill();
                }
                std::thread::sleep(KILL_POLL_INTERVAL);
            }
        }
    }
    let drain_deadline = Instant::now() + KILL_DRAIN_BUDGET;
    let mut drained = 0usize;
    loop {
        match process.try_chunk() {
            RawDrain::Chunk(stream, line) => {
                on_chunk(stream, &line);
                capture.push(stream, &line);
                drained += 1;
                if drained >= MAX_RAW_DRAINED_LINES {
                    break;
                }
            }
            RawDrain::Eof => break,
            RawDrain::Empty => {
                if Instant::now() >= drain_deadline {
                    break;
                }
                std::thread::sleep(KILL_POLL_INTERVAL);
            }
        }
    }
    !exited
}

/// 真正的原样捕获进程工厂（**单测禁止使用**；只由命令层在用户显式确认风险后构造）。
pub struct RealRawSpawner {
    exe: PathBuf,
    job: Option<Arc<ProcessJob>>,
    /// R4：spawn 后登记到自有子进程注册表（`None` = 不登记）。
    ///
    /// CLI 原样命令无法映射到具体光驱，因此登记为 `drive=None`（[`ChildKind::Cli`]），
    /// 由 [`child_registry::cleanup_stale_for_kinds`] 在下一轮 CLI 启动前清理残留。
    owned: Option<(ChildKind, Option<String>)>,
}

impl RealRawSpawner {
    /// 用 resolver 解析出的固定 `makemkvcon64.exe` 与可选 Job Object 构造。
    pub fn new(exe: impl Into<PathBuf>, job: Option<Arc<ProcessJob>>) -> Self {
        Self {
            exe: exe.into(),
            job,
            owned: None,
        }
    }

    /// R4：把 spawn 的子进程登记为**无盘 CLI 子进程**（`drive=None`）。
    ///
    /// 登记失败只影响残留清理能力，绝不阻断命令本身；退出/取消/失败由
    /// [`RealRawProcess::drop`] 调用 [`child_registry::unregister_if_exited`]。
    pub fn with_owned_cli_child(mut self, kind: ChildKind, job_id: Option<String>) -> Self {
        self.owned = Some((kind, job_id));
        self
    }

    /// 可执行文件路径。
    pub fn exe(&self) -> &Path {
        &self.exe
    }
}

impl RawProcessSpawner for RealRawSpawner {
    fn spawn(&self, invocation: &CliInvocation) -> Result<Box<dyn RawProcess>, SpawnFailure> {
        let mut command = Command::new(&self.exe);
        command
            .args(&invocation.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // R4：零竞态 Job 绑定（Windows x64：CREATE_SUSPENDED + assign + NtResumeProcess；
        // Linux：独立进程组 + PDEATHSIG）。assign 失败只告警，不阻断命令。
        let mut child = crate::cd::job_guard::spawn_in_job(&mut command, self.job.as_deref())
            .map_err(|error| {
                SpawnFailure::new(format!(
                    "启动 {} 失败：{error}（请确认 MakeMKV 安装完整且未被安全软件拦截）",
                    self.exe.display()
                ))
            })?;
        let registered_pid = match &self.owned {
            Some((kind, job_id)) => {
                let pid = child.id();
                match child_registry::register_spawned(pid, None, *kind, job_id.clone()) {
                    Ok(_) => Some(pid),
                    Err(error) => {
                        eprintln!(
                            "[makemkv][child-registry][warn] CLI 子进程登记失败（pid={pid}，\
                             kind={kind}）：{error}"
                        );
                        None
                    }
                }
            }
            None => None,
        };
        let (sender, receiver) = std::sync::mpsc::sync_channel::<(RawStream, String)>(4096);
        if let Some(stdout) = child.stdout.take() {
            spawn_stream_line_reader(stdout, RawStream::Stdout, sender.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_stream_line_reader(stderr, RawStream::Stderr, sender);
        }
        Ok(Box::new(RealRawProcess {
            child,
            receiver,
            job: self.job.clone(),
            exit_code: None,
            reaped: false,
            eof: false,
            registered_pid,
        }))
    }
}

/// 生产 [`RawProcess`] 实现：stdout/stderr 两路带标签行通道 + 进程句柄 + Job Object。
struct RealRawProcess {
    child: Child,
    receiver: Receiver<(RawStream, String)>,
    job: Option<Arc<ProcessJob>>,
    exit_code: Option<i32>,
    reaped: bool,
    eof: bool,
    /// R4：已登记到自有子进程注册表的 PID（`None` = 未登记/登记失败）。
    registered_pid: Option<u32>,
}

impl RealRawProcess {
    fn reap_bounded(&mut self) {
        if self.reaped {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            match self.try_wait() {
                ProcessState::Exited(_) => return,
                ProcessState::Running => {
                    if Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(KILL_POLL_INTERVAL);
                }
            }
        }
    }
}

impl RawProcess for RealRawProcess {
    fn next_chunk(&mut self, timeout: Duration) -> RawWait {
        if self.eof {
            return RawWait::Eof;
        }
        match self.receiver.recv_timeout(timeout) {
            Ok((stream, line)) => RawWait::Chunk(stream, line),
            Err(RecvTimeoutError::Timeout) => RawWait::Timeout,
            Err(RecvTimeoutError::Disconnected) => {
                self.eof = true;
                self.reap_bounded();
                RawWait::Eof
            }
        }
    }

    fn try_chunk(&mut self) -> RawDrain {
        if self.eof {
            return RawDrain::Eof;
        }
        match self.receiver.try_recv() {
            Ok((stream, line)) => RawDrain::Chunk(stream, line),
            Err(std::sync::mpsc::TryRecvError::Empty) => RawDrain::Empty,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.eof = true;
                RawDrain::Eof
            }
        }
    }

    fn try_wait(&mut self) -> ProcessState {
        if self.reaped {
            return ProcessState::Exited(self.exit_code);
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.reaped = true;
                self.exit_code = status.code();
                ProcessState::Exited(self.exit_code)
            }
            Ok(None) => ProcessState::Running,
            Err(_) => {
                self.reaped = true;
                self.exit_code = None;
                ProcessState::Exited(None)
            }
        }
    }

    fn kill(&mut self) {
        if let Some(job) = &self.job {
            let _ = job.terminate();
        }
        let _ = self.child.kill();
        // 非阻塞回收：已退出时立即同步 `reaped`/`exit_code`，未退出时交给终止路径有界轮询。
        if let Ok(Some(status)) = self.child.try_wait() {
            self.reaped = true;
            self.exit_code = status.code();
        }
    }

    fn reissue_kill(&mut self) {
        // R4：预算过半仍 Running 时的第二次内核终止请求（幂等、不等待）。
        if let Some(job) = &self.job {
            let _ = job.terminate();
        }
        let _ = self.child.kill();
    }

    fn exit_code(&mut self) -> Option<i32> {
        match self.try_wait() {
            ProcessState::Exited(code) => code,
            ProcessState::Running => None,
        }
    }
}

impl Drop for RealRawProcess {
    fn drop(&mut self) {
        if !self.reaped {
            if let Some(job) = &self.job {
                let _ = job.terminate();
            }
            let _ = self.child.kill();
            let _ = self.child.try_wait();
            self.reaped = true;
        }
        // R4：确认退出/PID 已被复用 → 注销登记；仍存活（kill 未确认、卡内核 IRP 的残留）
        // → 保留登记，交给下一轮 `cleanup_stale_for_kinds` 识别并再清理。
        if let Some(pid) = self.registered_pid {
            child_registry::unregister_if_exited(pid);
        }
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makemkv::fake_runner::VirtualClock;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    // ─── 设置：校验/持久化/开关解析 ────────────────────────────────────────

    #[test]
    fn settings_validation_rejects_out_of_range_values() {
        assert!(validate_cli_settings(&MakemkvCliSettings::default()).is_ok());
        for (settings, code) in [
            (
                MakemkvCliSettings {
                    cache_mb: Some(0),
                    ..MakemkvCliSettings::default()
                },
                "cacheMb",
            ),
            (
                MakemkvCliSettings {
                    minlength: Some(CLI_MINLENGTH_MAX_SECONDS + 1),
                    ..MakemkvCliSettings::default()
                },
                "minlength",
            ),
            (
                MakemkvCliSettings {
                    bind_port: Some(0),
                    ..MakemkvCliSettings::default()
                },
                "bindPort",
            ),
            (
                MakemkvCliSettings {
                    bind_ip: Some("  ".to_string()),
                    ..MakemkvCliSettings::default()
                },
                "bindIp",
            ),
            (
                MakemkvCliSettings {
                    debug: Some("a\nb".to_string()),
                    ..MakemkvCliSettings::default()
                },
                "debug",
            ),
        ] {
            let error = validate_cli_settings(&settings).expect_err("必须拒绝");
            assert!(error.starts_with("[MAKEMKV_INVALID_SETTINGS]"), "{error}");
            assert!(error.contains(code), "{error}");
        }
    }

    #[test]
    fn settings_roundtrip_and_corruption_fallbacks() {
        let dir = crate::makemkv::fake_runner::TempDir::new("cli-settings");
        let path = cli_settings_path(dir.path());
        // 不存在 → 默认值（不是错误）。
        assert_eq!(
            load_cli_settings(&path).unwrap(),
            MakemkvCliSettings::default()
        );

        let settings = MakemkvCliSettings {
            cache_mb: Some(2048),
            minlength: Some(120),
            directio: Some(true),
            noscan: Some(false),
            debug: Some(r"D:\debug.txt".to_string()),
            upnp: Some(false),
            bind_ip: Some("192.168.1.102".to_string()),
            bind_port: Some(51000),
            decrypt: Some(true),
        };
        assert!(validate_cli_settings(&settings).is_ok());
        save_cli_settings(&path, &settings, SystemTime::now()).expect("保存");
        assert_eq!(load_cli_settings(&path).unwrap(), settings);
        // 磁盘 JSON 是 camelCase。
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"cacheMb\": 2048"), "{json}");
        assert!(json.contains("\"bindPort\": 51000"), "{json}");

        // 损坏 JSON → 结构化错误（调用方回退默认值）。
        std::fs::write(&path, b"{bad").unwrap();
        assert!(matches!(
            load_cli_settings(&path),
            Err(CliSettingsError::Json { .. })
        ));
        // 未知 schema → UnsupportedSchema。
        std::fs::write(&path, br#"{"schema":99,"settings":{}}"#).unwrap();
        assert!(matches!(
            load_cli_settings(&path),
            Err(CliSettingsError::UnsupportedSchema { found: 99, .. })
        ));
        // 越界值读取时钳制（手工改坏文件不阻断页面）。
        std::fs::write(
            &path,
            br#"{"schema":1,"settings":{"cacheMb":99999,"minlength":999999,"bindPort":0}}"#,
        )
        .unwrap();
        let sanitized = load_cli_settings(&path).unwrap();
        assert_eq!(sanitized.cache_mb, Some(CLI_CACHE_MB_MAX));
        assert_eq!(sanitized.minlength, Some(CLI_MINLENGTH_MAX_SECONDS));
        assert_eq!(sanitized.bind_port, None);
    }

    #[test]
    fn resolve_switches_prefers_request_then_settings_then_defaults() {
        let defaults = SwitchDefaults::mkv();
        let settings = MakemkvCliSettings {
            cache_mb: Some(2048),
            minlength: Some(120),
            directio: Some(true),
            noscan: Some(false),
            debug: Some(String::new()),
            upnp: Some(false),
            bind_ip: Some("192.168.1.102".to_string()),
            bind_port: Some(51000),
            decrypt: Some(true),
        };
        // 无请求覆盖：设置全量生效；extras 顺序固定。
        let effective = resolve_switches(&settings, &MakemkvCliOverrides::default(), defaults);
        assert_eq!(effective.cache_mb, 2048);
        assert_eq!(effective.minlength, Some(120));
        assert!(!effective.noscan);
        assert!(effective.decrypt);
        assert_eq!(
            effective.extras,
            vec![
                "--directio=true",
                "--upnp=false",
                "--bindip=192.168.1.102",
                "--bindport=51000",
                "--debug"
            ]
        );

        // 请求覆盖优先；未覆盖的继续用设置；设置没有的用产品缺省。
        let overrides = MakemkvCliOverrides {
            cache_mb: Some(256),
            minlength: Some(0),
            directio: Some(false),
            ..MakemkvCliOverrides::default()
        };
        let effective = resolve_switches(&settings, &overrides, defaults);
        assert_eq!(effective.cache_mb, 256);
        assert_eq!(effective.minlength, Some(0));
        assert_eq!(
            effective.extras[0], "--directio=false",
            "请求覆盖设置：{effective:?}"
        );
        assert!(effective.extras.iter().any(|option| option == "--debug"));
        assert!(!effective.noscan);

        // 设置/请求都没给：用产品缺省（mkv 1024 / 0 秒 / noscan）。
        let effective = resolve_switches(
            &MakemkvCliSettings::default(),
            &MakemkvCliOverrides::default(),
            defaults,
        );
        assert_eq!(effective.cache_mb, crate::makemkv::command::CACHE_MB_BLURAY);
        assert_eq!(effective.minlength, Some(0));
        assert!(effective.noscan);
        assert!(!effective.decrypt);
        assert!(effective.extras.is_empty());
        // 越界请求值钳制（命令层解析时已拒绝，此处只做防御）。
        let clamped = resolve_switches(
            &MakemkvCliSettings::default(),
            &MakemkvCliOverrides {
                cache_mb: Some(99_999),
                minlength: Some(u32::MAX),
                ..MakemkvCliOverrides::default()
            },
            defaults,
        );
        assert_eq!(clamped.cache_mb, CLI_CACHE_MB_MAX);
        assert_eq!(clamped.minlength, Some(CLI_MINLENGTH_MAX_SECONDS));
    }

    #[test]
    fn apply_switches_emits_options_before_verb() {
        let switches = EffectiveSwitches {
            cache_mb: 128,
            minlength: Some(0),
            noscan: true,
            decrypt: false,
            extras: vec!["--directio=true".to_string(), "--debug".to_string()],
        };
        let args = info_command(DiscSource::disc(0), &switches).build();
        assert_eq!(
            args,
            vec![
                "makemkvcon64.exe",
                "-r",
                "--messages=-stdout",
                "--progress=-same",
                "--noscan",
                "--cache=128",
                "--minlength=0",
                "--directio=true",
                "--debug",
                "info",
                "disc:0",
            ]
        );
        // noscan=false 时不输出 --noscan。
        let no_noscan = EffectiveSwitches {
            cache_mb: 128,
            minlength: None,
            noscan: false,
            decrypt: false,
            extras: Vec::new(),
        };
        let args = info_command(DiscSource::disc(0), &no_noscan).build();
        assert!(!args.iter().any(|arg| arg == "--noscan"), "{args:?}");
        assert!(!args.iter().any(|arg| arg.starts_with("--minlength")));
    }

    #[test]
    fn backup_command_places_decrypt_and_extras_before_verb_without_minlength() {
        let switches = EffectiveSwitches {
            cache_mb: 128,
            minlength: Some(60),
            noscan: true,
            decrypt: true,
            extras: vec!["--directio=false".to_string()],
        };
        let args = backup_command(DiscSource::disc(0), r"D:\Backups\Disc1", &switches).build();
        let verb = args.iter().position(|arg| arg == "backup").expect("backup");
        assert_eq!(verb, args.len() - 3, "backup 动词后只有 source+destination");
        assert_eq!(args[verb - 1], "--directio=false");
        assert!(args.contains(&"--decrypt".to_string()));
        assert!(
            !args.iter().any(|arg| arg.starts_with("--minlength")),
            "backup 不接受 interleaved --minlength：{args:?}"
        );
        assert_eq!(args.last().unwrap(), r"D:\Backups\Disc1");
    }

    // ─── 驱动器扫描（`info disc:9999`）的 DRV 解析 ─────────────────────────

    #[test]
    fn cli_drives_command_is_robot_info_all_drives_and_parses_drv_rows() {
        // MakeMKV 2.0.0 已移除隐藏 `-r list`；两个大版本都支持 `info disc:9999`
        // （robot 三件套 + 与 `command::list_drives_command` 相同的 source）。
        assert_eq!(
            cli_drives_command().build(),
            vec![
                "makemkvcon64.exe",
                "-r",
                "--messages=-stdout",
                "--progress=-same",
                "info",
                "disc:9999"
            ]
        );
        let log = concat!(
            "DRV:0,2,999,12,\"BD-RE PIONEER BD-RW BDR-211M 1.53\",\"UHD_MOVIE\",\"F:\"\n",
            "DRV:1,0,999,0,\"DVD-ROM TEAC DV-28SV\",\"\",\"G:\"\n",
            "WEIRD:not-a-robot-line\n",
        );
        let parsed = parse_cli_drives(log);
        assert_eq!(parsed.drives.len(), 2);
        assert_eq!(parsed.unknown_lines, 1);
        assert_eq!(parsed.parsed_lines, 2);
        let first = &parsed.drives[0];
        assert_eq!(first.drive.index, 0);
        assert_eq!(first.drive.visible, 2);
        assert_eq!(first.drive.enabled, 999);
        assert_eq!(first.drive.flags, 12);
        assert!(first.drive.disc_name.contains("UHD_MOVIE"));
        assert_eq!(first.drive.drive_letter(), Some('F'));
        assert!(first.raw.starts_with("DRV:0,2,999,12,"));

        // 空行/空日志不 panic；空白日志返回空集合。
        assert!(parse_cli_drives("").drives.is_empty());
        assert!(parse_cli_drives("\n\n").drives.is_empty());
    }

    // ─── f / reg / raw argv 构造 ──────────────────────────────────────────

    fn firmware_options(action: FirmwareAction) -> FirmwareOptions {
        FirmwareOptions {
            drive: None,
            no_drive: false,
            action,
            input_files: Vec::new(),
            output_dir: None,
            verbose: false,
            all_yes: false,
            extra_args: Vec::new(),
        }
    }

    #[test]
    fn firmware_invocations_match_measured_sdftool_syntax() {
        // f -l
        let list =
            build_firmware_invocation(DEFAULT_MAKEMKVCON, &firmware_options(FirmwareAction::List))
                .unwrap();
        assert_eq!(list.build(), vec!["makemkvcon64.exe", "f", "-l"]);

        // f -d F: --info
        let mut options = firmware_options(FirmwareAction::Info);
        options.drive = Some("f".to_string());
        let info = build_firmware_invocation(DEFAULT_MAKEMKVCON, &options).unwrap();
        assert_eq!(
            info.build(),
            vec!["makemkvcon64.exe", "f", "-d", "F:", "--info"]
        );

        // f -d \\.\F: --version：可解析为盘符的设备路径统一规范为 `F:`。
        options.drive = Some(r"\\.\F:".to_string());
        options.action = FirmwareAction::Version;
        let version = build_firmware_invocation(DEFAULT_MAKEMKVCON, &options).unwrap();
        assert_eq!(
            version.build(),
            vec!["makemkvcon64.exe", "f", "-d", "F:", "--version"]
        );

        // f --tips / f --tips=addr
        let tips = build_firmware_invocation(
            DEFAULT_MAKEMKVCON,
            &firmware_options(FirmwareAction::Tips { address: None }),
        )
        .unwrap();
        assert_eq!(tips.build(), vec!["makemkvcon64.exe", "f", "--tips"]);
        let tips_addr = build_firmware_invocation(
            DEFAULT_MAKEMKVCON,
            &firmware_options(FirmwareAction::Tips {
                address: Some("0".to_string()),
            }),
        )
        .unwrap();
        assert_eq!(tips_addr.build(), vec!["makemkvcon64.exe", "f", "--tips=0"]);

        // 自定义 SDF 子命令：开关全部在子命令前，extraArgs 在子命令后。
        let custom = build_firmware_invocation(
            DEFAULT_MAKEMKVCON,
            &FirmwareOptions {
                drive: Some("G:".to_string()),
                no_drive: false,
                action: FirmwareAction::Custom {
                    command: "rawflash".to_string(),
                },
                input_files: vec![r"D:\fw.bin".to_string()],
                output_dir: Some(r"D:\out".to_string()),
                verbose: true,
                all_yes: true,
                extra_args: vec!["main".to_string()],
            },
        )
        .unwrap();
        assert_eq!(
            custom.build(),
            vec![
                "makemkvcon64.exe",
                "f",
                "-d",
                "G:",
                "-v",
                "--all-yes",
                "-i",
                r"D:\fw.bin",
                "-o",
                r"D:\out",
                "rawflash",
                "main",
            ]
        );

        // 非法组合：list + drive / drive 与 no-drive 互斥 / tipsAddr 配错 command。
        let mut bad = firmware_options(FirmwareAction::List);
        bad.drive = Some("F:".to_string());
        assert!(
            build_firmware_invocation(DEFAULT_MAKEMKVCON, &bad)
                .unwrap_err()
                .starts_with("[MAKEMKV_INVALID_ARGUMENT]")
        );
        let mut bad = firmware_options(FirmwareAction::Info);
        bad.drive = Some("F".to_string());
        bad.no_drive = true;
        assert!(build_firmware_invocation(DEFAULT_MAKEMKVCON, &bad).is_err());
        assert!(parse_firmware_action("list", Some("0".to_string())).is_err());
        // 动作归一：`-l` / `--INFO` / `version` 等写法都接受。
        assert_eq!(
            parse_firmware_action("--INFO", None).unwrap(),
            FirmwareAction::Info
        );
        assert_eq!(
            parse_firmware_action("-l", None).unwrap(),
            FirmwareAction::List
        );
        assert!(matches!(
            parse_firmware_action("rawflash", None).unwrap(),
            FirmwareAction::Custom { .. }
        ));
        // 自定义动作名不能为空。
        assert!(
            parse_firmware_action("   ", None)
                .unwrap_err()
                .starts_with("[MAKEMKV_INVALID_ARGUMENT]")
        );
    }

    #[test]
    fn reg_and_raw_invocations_are_passthrough_without_shell() {
        let reg = build_reg_invocation(DEFAULT_MAKEMKVCON, "  T-1234 5678 9012 3456  ").unwrap();
        assert_eq!(
            reg.build(),
            vec!["makemkvcon64.exe", "reg", "T-1234 5678 9012 3456"]
        );
        assert!(build_reg_invocation(DEFAULT_MAKEMKVCON, "  ").is_err());
        assert!(build_reg_invocation(DEFAULT_MAKEMKVCON, "a\0b").is_err());

        let raw = build_raw_invocation(
            DEFAULT_MAKEMKVCON,
            &[
                "-r".to_string(),
                "--cache=1".to_string(),
                "info".to_string(),
                "disc:9999".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(
            raw.build(),
            vec!["makemkvcon64.exe", "-r", "--cache=1", "info", "disc:9999"]
        );
        // 原始参数「原样」保留：带空格/分号的参数不会被拆分（无 shell）。
        let tricky = build_raw_invocation(
            DEFAULT_MAKEMKVCON,
            &["info; rm -rf /".to_string(), "a b".to_string()],
        )
        .unwrap();
        assert_eq!(tricky.args[0], "info; rm -rf /");
        assert_eq!(tricky.args[1], "a b");
        assert!(build_raw_invocation(DEFAULT_MAKEMKVCON, &[]).is_err());
        assert!(build_raw_invocation(DEFAULT_MAKEMKVCON, &["".to_string()]).is_err());
    }

    #[test]
    fn risk_gate_requires_explicit_confirmation() {
        assert!(require_risk_confirmation(Some(true)).is_ok());
        for value in [None, Some(false)] {
            let error = require_risk_confirmation(value).unwrap_err();
            assert!(error.starts_with("[MAKEMKV_RISK_NOT_CONFIRMED]"), "{error}");
        }
    }

    // ─── 原样输出捕获（脚本化 fake，不 spawn 真实进程）─────────────────────

    enum FakeRawEnd {
        Exit(i32),
        Hang,
    }

    #[derive(Default)]
    struct FakeRawScript {
        chunks: Vec<(Duration, RawStream, String)>,
        end: Option<FakeRawEnd>,
    }

    struct FakeRawSpawner {
        clock: Arc<VirtualClock>,
        scripts: Mutex<VecDeque<FakeRawScript>>,
        spawn_error: Option<String>,
        spawned: Mutex<Vec<CliInvocation>>,
    }

    impl FakeRawSpawner {
        fn new(clock: Arc<VirtualClock>, scripts: Vec<FakeRawScript>) -> Self {
            Self {
                clock,
                scripts: Mutex::new(scripts.into()),
                spawn_error: None,
                spawned: Mutex::new(Vec::new()),
            }
        }

        fn failing(clock: Arc<VirtualClock>, message: &str) -> Self {
            Self {
                clock,
                scripts: Mutex::new(VecDeque::new()),
                spawn_error: Some(message.to_string()),
                spawned: Mutex::new(Vec::new()),
            }
        }

        fn spawned(&self) -> Vec<CliInvocation> {
            self.spawned.lock().unwrap().clone()
        }
    }

    impl RawProcessSpawner for FakeRawSpawner {
        fn spawn(&self, invocation: &CliInvocation) -> Result<Box<dyn RawProcess>, SpawnFailure> {
            self.spawned.lock().unwrap().push(invocation.clone());
            if let Some(message) = &self.spawn_error {
                return Err(SpawnFailure::new(message.clone()));
            }
            let script = self
                .scripts
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| SpawnFailure::new("fake raw spawner 没有剩余脚本"))?;
            Ok(Box::new(FakeRawProcess {
                script,
                index: 0,
                base: self.clock.elapsed(),
                clock: Arc::clone(&self.clock),
                killed: false,
                ended: false,
                exit_code: None,
            }))
        }
    }

    struct FakeRawProcess {
        script: FakeRawScript,
        index: usize,
        base: Duration,
        clock: Arc<VirtualClock>,
        killed: bool,
        ended: bool,
        exit_code: Option<i32>,
    }

    impl RawProcess for FakeRawProcess {
        fn next_chunk(&mut self, timeout: Duration) -> RawWait {
            if self.killed || self.ended {
                return RawWait::Eof;
            }
            if self.index < self.script.chunks.len() {
                let (offset, stream, line) = self.script.chunks[self.index].clone();
                let target = self.base + offset;
                let now = self.clock.elapsed();
                if target <= now {
                    self.index += 1;
                    return RawWait::Chunk(stream, line);
                }
                if target <= now + timeout {
                    self.clock.advance_to(target);
                    self.index += 1;
                    return RawWait::Chunk(stream, line);
                }
                self.clock.advance_to(now + timeout);
                return RawWait::Timeout;
            }
            match self.script.end.take().unwrap_or(FakeRawEnd::Hang) {
                FakeRawEnd::Exit(code) => {
                    self.ended = true;
                    self.exit_code = Some(code);
                    RawWait::Eof
                }
                FakeRawEnd::Hang => {
                    let now = self.clock.elapsed();
                    self.clock.advance_to(now + timeout);
                    RawWait::Timeout
                }
            }
        }

        fn try_chunk(&mut self) -> RawDrain {
            if self.killed || self.ended {
                return RawDrain::Eof;
            }
            if self.index < self.script.chunks.len() {
                let (offset, stream, line) = self.script.chunks[self.index].clone();
                if self.base + offset <= self.clock.elapsed() {
                    self.index += 1;
                    return RawDrain::Chunk(stream, line);
                }
            }
            RawDrain::Empty
        }

        fn try_wait(&mut self) -> ProcessState {
            if self.ended || self.killed {
                return ProcessState::Exited(self.exit_code);
            }
            ProcessState::Running
        }

        fn kill(&mut self) {
            self.killed = true;
            self.ended = true;
        }

        fn exit_code(&mut self) -> Option<i32> {
            self.exit_code
        }
    }

    #[test]
    fn raw_run_captures_stdout_stderr_separately_and_reports_exit_code() {
        let clock = Arc::new(VirtualClock::new());
        let script = FakeRawScript {
            chunks: vec![
                (
                    Duration::ZERO,
                    RawStream::Stdout,
                    "SDF tool 2.6".to_string(),
                ),
                (
                    Duration::from_millis(100),
                    RawStream::Stderr,
                    "warning: drive busy".to_string(),
                ),
                (
                    Duration::from_millis(200),
                    RawStream::Stdout,
                    "done".to_string(),
                ),
            ],
            end: Some(FakeRawEnd::Exit(0)),
        };
        let spawner = FakeRawSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut streamed = Vec::new();
        let run = run_raw_command(
            &CliInvocation::new("makemkvcon64.exe", vec!["f".to_string(), "-l".to_string()]),
            &spawner,
            clock.as_ref(),
            &cancel,
            &RawLimits::with_timeout(Duration::from_secs(30)),
            &mut |stream, line| streamed.push((stream, line.to_string())),
        )
        .expect("fake spawn");
        assert_eq!(run.outcome, RawOutcome::Completed);
        assert_eq!(run.exit_code, Some(0));
        assert_eq!(run.stdout, "SDF tool 2.6\ndone\n");
        assert_eq!(run.stderr, "warning: drive busy\n");
        assert!(!run.truncated);
        assert_eq!(streamed.len(), 3);
        assert_eq!(run.elapsed, Duration::from_millis(200));
        assert_eq!(spawner.spawned()[0].args, vec!["f", "-l"]);
    }

    #[test]
    fn raw_run_times_out_and_kills_while_keeping_captured_output() {
        let clock = Arc::new(VirtualClock::new());
        let script = FakeRawScript {
            chunks: vec![(
                Duration::ZERO,
                RawStream::Stdout,
                "talking to drive...".to_string(),
            )],
            end: Some(FakeRawEnd::Hang),
        };
        let spawner = FakeRawSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let run = run_raw_command(
            &CliInvocation::new("makemkvcon64.exe", vec!["f".to_string()]),
            &spawner,
            clock.as_ref(),
            &cancel,
            &RawLimits::with_timeout(Duration::from_secs(5)),
            &mut |_, _| {},
        )
        .expect("fake spawn");
        assert_eq!(run.outcome, RawOutcome::TimedOut);
        assert!(!run.kill_unconfirmed, "fake kill 会立即确认退出");
        assert_eq!(run.elapsed, Duration::from_secs(5));
        assert!(
            run.stdout.contains("talking to drive"),
            "超时也必须保留已捕获输出：{:?}",
            run.stdout
        );
    }

    #[test]
    fn raw_run_cancellation_and_spawn_failure() {
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeRawSpawner::new(
            clock.clone(),
            vec![FakeRawScript {
                chunks: Vec::new(),
                end: Some(FakeRawEnd::Hang),
            }],
        );
        let cancel = CancelFlag::new();
        cancel.cancel();
        let run = run_raw_command(
            &CliInvocation::new("makemkvcon64.exe", vec!["reg".to_string()]),
            &spawner,
            clock.as_ref(),
            &cancel,
            &RawLimits::with_timeout(Duration::from_secs(30)),
            &mut |_, _| {},
        )
        .expect("fake spawn");
        assert_eq!(run.outcome, RawOutcome::Cancelled);
        assert_eq!(run.elapsed, Duration::ZERO);

        let failing = FakeRawSpawner::failing(clock.clone(), "不存在 makemkvcon");
        let error = run_raw_command(
            &CliInvocation::new("makemkvcon64.exe", vec!["reg".to_string()]),
            &failing,
            clock.as_ref(),
            &CancelFlag::new(),
            &RawLimits::with_timeout(Duration::from_secs(1)),
            &mut |_, _| {},
        )
        .expect_err("spawn 失败");
        assert!(error.message.contains("不存在"));
    }

    #[test]
    fn raw_run_truncates_huge_output_but_keeps_prefix() {
        let clock = Arc::new(VirtualClock::new());
        let big_line = "X".repeat(1024 * 1024);
        let mut chunks = Vec::new();
        for index in 0..6u32 {
            chunks.push((
                Duration::from_millis(u64::from(index)),
                RawStream::Stdout,
                big_line.clone(),
            ));
        }
        let spawner = FakeRawSpawner::new(
            clock.clone(),
            vec![FakeRawScript {
                chunks,
                end: Some(FakeRawEnd::Exit(0)),
            }],
        );
        let run = run_raw_command(
            &CliInvocation::new("makemkvcon64.exe", vec!["f".to_string()]),
            &spawner,
            clock.as_ref(),
            &CancelFlag::new(),
            &RawLimits::with_timeout(Duration::from_secs(30)),
            &mut |_, _| {},
        )
        .expect("fake spawn");
        assert_eq!(run.outcome, RawOutcome::Completed);
        assert!(run.truncated, "超过捕获上限必须标记 truncated");
        assert!(run.stdout.len() <= MAX_RAW_CAPTURE_BYTES + 2);
    }

    // ─── R4：CLI 终止补杀（有界回收窗口过半再发一次 kill）────────────────────

    /// 直接驱动 [`terminate_and_drain_raw`] 的最小假体（不启动真实进程）。
    struct DrainProbe {
        kill_calls: usize,
        reissue_calls: usize,
        exit_on_reissue: bool,
        exited: bool,
    }

    impl DrainProbe {
        fn new(exit_on_reissue: bool) -> Self {
            Self {
                kill_calls: 0,
                reissue_calls: 0,
                exit_on_reissue,
                exited: false,
            }
        }
    }

    impl RawProcess for DrainProbe {
        fn next_chunk(&mut self, _timeout: Duration) -> RawWait {
            RawWait::Eof
        }

        fn try_chunk(&mut self) -> RawDrain {
            RawDrain::Eof
        }

        fn try_wait(&mut self) -> ProcessState {
            if self.exited {
                ProcessState::Exited(Some(0))
            } else {
                ProcessState::Running
            }
        }

        fn kill(&mut self) {
            self.kill_calls += 1;
        }

        fn reissue_kill(&mut self) {
            self.reissue_calls += 1;
            if self.exit_on_reissue {
                self.exited = true;
            }
        }

        fn exit_code(&mut self) -> Option<i32> {
            self.exited.then_some(0)
        }
    }

    #[test]
    fn terminate_and_drain_raw_reissues_kill_mid_reap() {
        let mut capture = CaptureBuffer::new();
        let mut probe = DrainProbe::new(true);
        let started = Instant::now();
        let unconfirmed = terminate_and_drain_raw(&mut probe, &mut capture, &mut |_, _| {});
        assert_eq!(probe.kill_calls, 1, "首次 kill 只发一次");
        assert_eq!(
            probe.reissue_calls, 1,
            "回收预算过半仍 Running 时必须补一次终止请求"
        );
        assert!(!unconfirmed, "补杀后确认退出，不得标记未确认");
        assert!(
            started.elapsed() >= KILL_REAP_BUDGET / 2,
            "补杀必须发生在预算过半之后"
        );

        // 补杀后仍不退出 → deadline 处如实标记未确认。
        let mut capture = CaptureBuffer::new();
        let mut probe = DrainProbe::new(false);
        let unconfirmed = terminate_and_drain_raw(&mut probe, &mut capture, &mut |_, _| {});
        assert_eq!(probe.reissue_calls, 1, "整个窗口最多补杀一次");
        assert!(unconfirmed, "deadline 仍 Running 必须标记 kill 未确认");
    }

    #[test]
    fn timeout_resolution_clamps() {
        assert_eq!(
            resolve_timeout(None, DEFAULT_RAW_TIMEOUT, RAW_TIMEOUT_MIN, TOOL_TIMEOUT_MAX),
            DEFAULT_RAW_TIMEOUT
        );
        assert_eq!(
            resolve_timeout(
                Some(1),
                DEFAULT_RAW_TIMEOUT,
                RAW_TIMEOUT_MIN,
                TOOL_TIMEOUT_MAX
            ),
            RAW_TIMEOUT_MIN
        );
        assert_eq!(
            resolve_timeout(
                Some(u64::MAX),
                DEFAULT_RAW_TIMEOUT,
                RAW_TIMEOUT_MIN,
                TOOL_TIMEOUT_MAX
            ),
            TOOL_TIMEOUT_MAX
        );
        assert_eq!(
            parse_firmware_action("-l", None).unwrap(),
            FirmwareAction::List
        );
        assert_eq!(default_program(), "makemkvcon64.exe");
    }
}
