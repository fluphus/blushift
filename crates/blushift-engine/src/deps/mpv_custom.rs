//! mpv 自定义能力（R82）：自定义 **mpv.exe 路径** + 自定义 **配置目录** + 附加参数。
//!
//! 背景：随包 mpv（固定 v0.42.0 full 构建）保持默认与兜底；高级用户可显式启用自己机器上的
//! mpv（例如升级到更新版本、使用不同渲染后端）。自定义能力**只在用户显式开启后**生效，
//! 且启动前必须通过**兼容性冒烟**；任一硬性检查失败 → 不启用并回退随包 mpv（播放不受阻断），
//! UI 展示明确错误与建议。
//!
//! # 安全边界（硬约束）
//!
//! - 冒烟**唯一**执行的外部命令是 `<mpv.exe> --no-config --version`（5s 超时、`CREATE_NO_WINDOW`、
//!   有界排空 stdout/stderr，复用 [`super::smoke::CommandRunner`]）；**绝不**加载媒体/访问光驱/
//!   加载配置目录；
//! - 所有文件检查都是只读元数据（`is_file`/`is_dir`/PE 头/jar 文件名），不扫描大目录；
//! - 单测一律注入 [`super::smoke::CommandRunner`] 的 Mock 实现，**不执行任何真实程序**；
//! - 自定义配置目录只在**目录存在**时以 `--config-dir=<dir>` 传给 mpv；不存在只告警并回退
//!   默认行为（不传该参数）。配置文件里的脚本/输入绑定属于用户显式选择，UI/文档已声明风险。
//! - **导入用户 mpv.conf**（[`import_mpv_config`]，命令 `mpv_custom_import_config`）：只把用户
//!   选择的 `mpv.conf` **作为纯字节复制**到 `%LOCALAPPDATA%\Blushift\mpv-config\mpv.conf`
//!   （覆盖前把旧文件备份为 `.bak-<时间>`）；不执行/不解析脚本、不跟随 include、不联网；
//!   导入源必须绝对路径、存在、普通文件、≤1 MiB、UTF-8 且无 NUL。
//!
//! # 冒烟检查项（[`run_custom_mpv_smoke`]）
//!
//! 1. `path`（硬）：`mpv.exe` 存在、是普通文件、文件名为 `mpv.exe`；
//! 2. `pe-x64`（硬）：PE 架构必须是 x64（32 位 mpv 无法加载 64 位 libbluray/解密库）；
//!    PE 头无法解析时**不执行**该文件（可能是脚本/其它程序改名）；
//! 3. `version-command`（硬）：能执行 `--no-config --version`、退出码 0、能解析 `mpv <版本>`；
//!    版本与应用固定验证版本 [`super::mpv::EXPECTED_VERSION`] 不同只给警告（升/降级均允许用户
//!    自行承担，但会记录到诊断）；
//! 4. `full-build`（硬）：必须检出 libbluray/BD-J 能力（`--version` 输出含 `libbluray`、
//!    或同目录含 BD-J jar、或同目录含 `libbluray*.dll` 之一）；普通 mpv 构建无法播放蓝光；
//! 5. `jar-version-match`（缺失/不一致分别处理）：
//!    - 缺少 `libbluray-j2se-<v>.jar` / `libbluray-awt-j2se-<v>.jar` → 警告（BD-J 菜单不可用，
//!      HDMV 仍可播放）；
//!    - 两个 jar 版本不一致 → 硬失败（BD-J 加载必失败）；
//!    - `--version` 暴露内置 libbluray 版本且与 jar 版本不一致 → 硬失败；
//!    - jar 版本与应用内置预期 [`super::mpv::JAR_VERSION`] 不同 → 警告（自定义 mpv 应自带同版
//!      jar；跨版本 jar 可能 BD-J 崩溃）。
//!
//! 与 `docs/DEPENDENCIES.md` 和 `docs/COMMAND-CONTRACT.md` 的契约一一对应。

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::deps::env::ProbeEnv;
use crate::deps::mpv::{EXPECTED_VERSION, JAR_VERSION, MPV_EXE};
use crate::deps::pe;
use crate::deps::smoke::{
    CommandRunner, SMOKE_COMMAND_TIMEOUT, SmokeCheck, SmokeReport, find_libbluray_jars,
    parse_libbluray_version,
};
use crate::deps::version::{self, VersionStatus};

// ─── 常量 ──────────────────────────────────────────────────────────────────

/// 自定义 mpv 设置文件名（位于 `<Blushift>` 根；与依赖 `settings.json`、
/// `makemkv-cli-settings.json` 分文件，互不影响）。
pub const SETTINGS_FILE_NAME: &str = "mpv-settings.json";
/// 设置文件 schema（不兼容变更时递增；读到未知版本按损坏处理并回退默认值）。
pub const SETTINGS_SCHEMA: u32 = 1;
/// 单个路径（mpv.exe / 配置目录）长度上限。
pub const MAX_PATH_LEN: usize = 4096;
/// 自定义附加参数条数上限（防止一次塞入过多参数）。
pub const MAX_EXTRA_ARGS: usize = 16;
/// 附加参数单项长度上限。
pub const MAX_EXTRA_ARG_LEN: usize = 1024;

/// 设置校验失败的稳定错误码（命令层/UI 按前缀识别）。
pub const INVALID_CODE: &str = "MPV_CUSTOM_INVALID";
/// 设置持久化不可用的稳定错误码（无法定位 `%LOCALAPPDATA%\Blushift` 等）。
pub const UNAVAILABLE_CODE: &str = "MPV_CUSTOM_SETTINGS_UNAVAILABLE";

/// 冒烟时允许执行的唯一 mpv 命令：`--no-config` 避免额外读取用户配置，`--version` 打印后退出。
pub const VERSION_PROBE_ARGS: [&str; 2] = ["--no-config", "--version"];

/// 冒烟要求 mpv 输出里可解析出 `mpv <版本>`。
fn parse_smoke_version(output: &str) -> Option<String> {
    version::parse_mpv_version(output)
}

// ─── 设置模型与持久化 ──────────────────────────────────────────────────────

/// 自定义 mpv 设置（`mpv_custom_settings_get/set` 持久化到 [`SETTINGS_FILE_NAME`]）。
///
/// 语义（全部字段都有默认值，磁盘/前端缺省字段按默认处理）：
/// - `use_custom_mpv`：**默认 false** = 完全使用随包/依赖探测的 mpv（[`Self::mpv_path`] 不生效）；
/// - `mpv_path`：空串 = 不指定；启用自定义后必须是 `mpv.exe` 的绝对路径；
/// - `mpv_config_dir`：空串 = 不传 `--config-dir`（保持 `--config=no` 默认行为）；非空且目录
///   存在时启动加 `--config=yes --config-dir=<dir>`；目录不存在只告警并回退默认；
/// - `mpv_extra_args`：每项 `--选项[=值]`，**仅自定义 mpv 生效**（随包兜底保持默认）；
///   危险选项（IPC/配置/脚本/写文件/设备租约类）由播放器模块拒绝。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MpvCustomSettings {
    /// 是否启用自定义 mpv（默认 false = 随包 mpv）。
    pub use_custom_mpv: bool,
    /// `mpv.exe` 绝对路径（空串 = 未指定）。
    pub mpv_path: String,
    /// 自定义配置目录绝对路径（空串 = 不使用）。
    pub mpv_config_dir: String,
    /// 自定义附加参数（仅自定义 mpv 生效；每行一个 `--选项[=值]`）。
    pub mpv_extra_args: Vec<String>,
}

impl MpvCustomSettings {
    /// 是否为默认值（未启用任何自定义能力）。
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

fn default_settings_schema() -> u32 {
    SETTINGS_SCHEMA
}

/// 设置文件错误（与 `deps::updates::SettingsError` / `makemkv::cli::CliSettingsError` 同构）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpvSettingsError {
    /// 文件 IO 失败。
    Io { path: PathBuf, message: String },
    /// JSON 解析失败。
    Json { path: PathBuf, message: String },
    /// schema 不受支持。
    UnsupportedSchema { found: u32, expected: u32 },
}

impl fmt::Display for MpvSettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => write!(
                formatter,
                "mpv 自定义设置文件读取/写入失败（{}）：{message}",
                path.display()
            ),
            Self::Json { path, message } => write!(
                formatter,
                "mpv 自定义设置文件格式错误（{}）：{message}",
                path.display()
            ),
            Self::UnsupportedSchema { found, expected } => write!(
                formatter,
                "mpv 自定义设置文件 schema={found} 不受支持（期望 {expected}）；已回退默认值"
            ),
        }
    }
}

impl std::error::Error for MpvSettingsError {}

/// `mpv-settings.json` 的磁盘形态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MpvSettingsFile {
    /// schema 版本。
    #[serde(default = "default_settings_schema")]
    schema: u32,
    /// 设置值。
    #[serde(default)]
    settings: MpvCustomSettings,
    /// 最近写入时间（UTC ISO-8601；仅展示/排障）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
}

/// 设置文件路径：`<Blushift 根>/mpv-settings.json`。
pub fn settings_path(blushift_root: &Path) -> PathBuf {
    blushift_root.join(SETTINGS_FILE_NAME)
}

/// 从探测环境解析设置文件路径（无法定位 `%LOCALAPPDATA%\Blushift` 时为 `None`）。
pub fn settings_path_for_env(env: &ProbeEnv) -> Option<PathBuf> {
    env.blushift_root().map(|root| settings_path(&root))
}

/// 读取设置（文件不存在 → 默认值；损坏/未知 schema → 结构化错误，由调用方回退）。
pub fn load_settings(path: &Path) -> Result<MpvCustomSettings, MpvSettingsError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MpvCustomSettings::default());
        }
        Err(error) => {
            return Err(MpvSettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            });
        }
    };
    let file: MpvSettingsFile =
        serde_json::from_slice(&bytes).map_err(|error| MpvSettingsError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    if file.schema != SETTINGS_SCHEMA {
        return Err(MpvSettingsError::UnsupportedSchema {
            found: file.schema,
            expected: SETTINGS_SCHEMA,
        });
    }
    // 防御：磁盘上可能被手工改坏（超长路径/巨量参数）；读取时钳制（写入口另有严格校验）。
    Ok(sanitize_settings(file.settings))
}

/// 生产入口：从探测环境读取设置并附加可读警告。
///
/// 返回 `(settings, warning)`：无法定位根目录/文件损坏时回退默认值（= 随包 mpv），
/// `warning` 供播放诊断/设置 UI 展示。
pub fn load_settings_for_env(env: &ProbeEnv) -> (MpvCustomSettings, Option<String>) {
    let Some(path) = settings_path_for_env(env) else {
        return (
            MpvCustomSettings::default(),
            Some(
                "无法定位 %LOCALAPPDATA%\\Blushift：自定义 mpv 设置不可持久化，本次使用随包 mpv"
                    .to_string(),
            ),
        );
    };
    match load_settings(&path) {
        Ok(settings) => (settings, None),
        Err(error) => (
            MpvCustomSettings::default(),
            Some(format!("{error}（已回退默认：随包 mpv）")),
        ),
    }
}

/// 把设置钳制到安全范围（应用侧兜底；**不用于**校验用户输入）。
pub fn sanitize_settings(mut settings: MpvCustomSettings) -> MpvCustomSettings {
    settings.mpv_path = settings.mpv_path.trim().to_string();
    settings.mpv_config_dir = settings.mpv_config_dir.trim().to_string();
    settings.mpv_extra_args = settings
        .mpv_extra_args
        .into_iter()
        .map(|arg| arg.trim().to_string())
        .filter(|arg| !arg.is_empty())
        .take(MAX_EXTRA_ARGS)
        .collect();
    settings
}

/// 原子写入设置（同目录临时文件 + rename；失败不会留下半截 JSON）。
pub fn save_settings(
    path: &Path,
    settings: &MpvCustomSettings,
    now: SystemTime,
) -> Result<(), MpvSettingsError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| MpvSettingsError::Io {
            path: parent.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let file = MpvSettingsFile {
        schema: SETTINGS_SCHEMA,
        settings: settings.clone(),
        updated_at: Some(crate::deps::manifest::system_time_to_iso8601(now)),
    };
    let mut json = serde_json::to_string_pretty(&file).map_err(|error| MpvSettingsError::Json {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    json.push('\n');
    let tmp = path.with_file_name(format!(
        "{}.tmp-{}",
        SETTINGS_FILE_NAME,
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
            Err(MpvSettingsError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })
        }
    }
}

// ─── 设置校验（仅路径/附加参数的语法层；文件存在性由冒烟/解析检查）────────────

/// 校验设置的**路径语法**（不检查文件/目录是否存在，避免保存被环境状态卡住）。
///
/// 规则：
/// - 启用自定义 mpv 时 `mpvPath` 必填；
/// - 非空的 `mpvPath` / `mpvConfigDir` 必须是**绝对路径**、无 NUL、≤ [`MAX_PATH_LEN`] 字节、
///   无首尾空白；`mpvPath` 文件名必须是 `mpv.exe`（大小写不敏感）；
/// - 附加参数由播放器模块校验（`player::validate_custom_mpv_extra_args`，见命令层组合校验）。
pub fn validate_settings_paths(settings: &MpvCustomSettings) -> Result<(), String> {
    // 首尾空白：明确报错而不是静默 trim（前端粘贴路径常带引号/空格，静默修正会掩盖输入问题）。
    validate_no_outer_whitespace(&settings.mpv_path, "mpvPath")?;
    validate_no_outer_whitespace(&settings.mpv_config_dir, "mpvConfigDir")?;
    let mpv_path = settings.mpv_path.trim();
    if settings.use_custom_mpv && mpv_path.is_empty() {
        return Err(format!(
            "[{INVALID_CODE}] 启用自定义 mpv 时必须填写 mpv.exe 的完整绝对路径；\
             不使用自定义 mpv 请关闭开关（留空 = 随包 mpv）"
        ));
    }
    if !mpv_path.is_empty() {
        validate_absolute_path(mpv_path, "mpvPath")?;
        let file_name = Path::new(mpv_path)
            .file_name()
            .and_then(|name| name.to_str());
        if !file_name.is_some_and(|name| name.eq_ignore_ascii_case(MPV_EXE)) {
            return Err(format!(
                "[{INVALID_CODE}] mpvPath 的文件名必须是 {MPV_EXE}（收到 {mpv_path:?}）；请选择 mpv 安装目录里的 mpv.exe"
            ));
        }
    }
    let config_dir = settings.mpv_config_dir.trim();
    if !config_dir.is_empty() {
        validate_absolute_path(config_dir, "mpvConfigDir")?;
    }
    Ok(())
}

/// 首尾空白校验（空串放行；`"  "` 也算与非空白形式不同）。
fn validate_no_outer_whitespace(value: &str, field: &str) -> Result<(), String> {
    if value.trim() != value {
        return Err(format!(
            "[{INVALID_CODE}] {field} 不能包含首尾空白（收到 {value:?}）；请粘贴去掉引号的路径"
        ));
    }
    Ok(())
}

/// 绝对路径语法校验（NUL/长度/首尾空白/绝对路径）。
fn validate_absolute_path(value: &str, field: &str) -> Result<(), String> {
    if value.contains('\0') {
        return Err(format!("[{INVALID_CODE}] {field} 包含非法字符（NUL）"));
    }
    if value.len() > MAX_PATH_LEN {
        return Err(format!(
            "[{INVALID_CODE}] {field} 过长（上限 {MAX_PATH_LEN} 字节）"
        ));
    }
    if value.trim() != value {
        return Err(format!(
            "[{INVALID_CODE}] {field} 不能包含首尾空白（收到 {value:?}）；请粘贴去掉引号的路径"
        ));
    }
    if !Path::new(value).is_absolute() {
        return Err(format!(
            "[{INVALID_CODE}] {field} 必须是绝对路径（收到 {value:?}）；相对路径会随工作目录变化"
        ));
    }
    Ok(())
}

// ─── 自定义配置目录解析 ────────────────────────────────────────────────────

/// 配置目录解析结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigDirResolution {
    /// 实际生效目录（`None` = 不传 `--config-dir`，保持默认行为）。
    pub effective: Option<PathBuf>,
    /// 回退/忽略原因（`None` = 无问题）。
    pub warning: Option<String>,
}

/// 解析自定义配置目录（只读 `is_dir`，**不读取目录内容**）。
///
/// 规则（与需求 2 一致）：空串 = 不使用；语法非法或目录不存在 → 只告警并回退默认行为
/// （不传 `--config-dir`，播放不受影响）；目录存在 → 生效。
pub fn resolve_config_dir(settings: &MpvCustomSettings) -> ConfigDirResolution {
    let raw = settings.mpv_config_dir.trim();
    if raw.is_empty() {
        return ConfigDirResolution::default();
    }
    if let Err(error) = validate_absolute_path(raw, "mpvConfigDir") {
        return ConfigDirResolution {
            effective: None,
            warning: Some(format!("{error}；已忽略自定义配置目录")),
        };
    }
    let path = PathBuf::from(raw);
    if !path.is_dir() {
        return ConfigDirResolution {
            effective: None,
            warning: Some(format!(
                "自定义 mpv 配置目录不存在或不可访问：{}；本次回退默认行为（不传 --config-dir）",
                path.display()
            )),
        };
    }
    ConfigDirResolution {
        effective: Some(path),
        warning: None,
    }
}

// ─── 导入用户 mpv.conf 到应用管理目录 ──────────────────────────────────────

/// 应用管理的 mpv 配置目录名（位于 `<Blushift 根>` 下，与设置文件同级）。
pub const IMPORT_CONFIG_DIR_NAME: &str = "mpv-config";
/// 导入后的目标文件名（固定为 mpv.conf，mpv 才会自动读取）。
pub const IMPORT_CONFIG_FILE_NAME: &str = "mpv.conf";
/// 允许导入的 mpv.conf 大小上限（1 MiB；真实配置通常只有几 KiB）。
pub const MAX_IMPORT_CONFIG_BYTES: u64 = 1024 * 1024;
/// 导入源校验失败（路径语法/存在性/普通文件/大小/UTF-8/NUL）的稳定错误码。
pub const IMPORT_INVALID_CODE: &str = "MPV_CONFIG_IMPORT_INVALID";
/// 导入落盘失败的稳定错误码（无法定位应用根目录/创建目录/备份/写入）。
pub const IMPORT_FAILED_CODE: &str = "MPV_CONFIG_IMPORT_FAILED";

/// 一次 mpv.conf 导入的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedMpvConfig {
    /// 应用管理的配置目录（`<Blushift 根>\mpv-config`）。
    pub config_dir: PathBuf,
    /// 导入后的配置文件绝对路径（`<config_dir>\mpv.conf`）。
    pub imported_path: PathBuf,
    /// 覆盖前旧文件的备份路径（首次导入/目标不存在时为 `None`）。
    pub backup_path: Option<PathBuf>,
}

/// 应用管理的 mpv 配置目录：`<Blushift 根>\mpv-config`。
pub fn import_config_dir(blushift_root: &Path) -> PathBuf {
    blushift_root.join(IMPORT_CONFIG_DIR_NAME)
}

/// 导入用户 `mpv.conf` 到应用管理目录（**只复制字节，不执行/不解析任何配置/脚本**）。
///
/// 校验顺序与规则：
/// 1. 源路径是**绝对路径**、无首尾空白/NUL、≤ [`MAX_PATH_LEN`] 字节；
/// 2. 源必须存在且是**普通文件**（目录/设备/符号链接一律拒绝）；
/// 3. 大小 ≤ [`MAX_IMPORT_CONFIG_BYTES`]（先看元数据，读取时再用 `take(上限+1)` 防 TOCTOU）；
/// 4. 内容必须是 **UTF-8** 且**不含 NUL**（二进制/损坏文件拒绝）。
///
/// 落盘：创建 `<root>\mpv-config`；目标已存在时先复制为 `.bak-<时间>` 备份（**不覆盖旧备份**），
/// 再用同目录临时文件 + rename 原子替换；任何一步失败都不会留下半截目标文件。
/// `now` 供单测注入稳定时间戳；生产入口由命令层传 `SystemTime::now()`。
pub fn import_mpv_config(
    source: &str,
    blushift_root: &Path,
    now: SystemTime,
) -> Result<ImportedMpvConfig, String> {
    let source_path = validate_import_source_path(source)?;
    let bytes = read_import_source(&source_path)?;

    let config_dir = import_config_dir(blushift_root);
    std::fs::create_dir_all(&config_dir).map_err(|error| {
        import_failed(format!(
            "无法创建应用管理配置目录（{}）：{error}",
            config_dir.display()
        ))
    })?;
    let imported_path = config_dir.join(IMPORT_CONFIG_FILE_NAME);
    let backup_path = backup_existing_config(&imported_path, now)?;
    write_config_atomically(&imported_path, &bytes)?;
    Ok(ImportedMpvConfig {
        config_dir,
        imported_path,
        backup_path,
    })
}

/// 导入源字符串校验（只做语法层；不读取文件内容）。
fn validate_import_source_path(source: &str) -> Result<PathBuf, String> {
    if source.is_empty() {
        return Err(import_invalid(
            "未选择 mpv.conf 文件；请用「导入 mpv.conf…」选择要导入的配置文件",
        ));
    }
    if source.trim() != source {
        return Err(import_invalid(format!(
            "导入源路径不能包含首尾空白（收到 {source:?}）；请重新选择或去掉引号/空格"
        )));
    }
    if source.contains('\0') {
        return Err(import_invalid("导入源路径包含非法字符（NUL）"));
    }
    if source.len() > MAX_PATH_LEN {
        return Err(import_invalid(format!(
            "导入源路径过长（上限 {MAX_PATH_LEN} 字节）"
        )));
    }
    let path = PathBuf::from(source);
    if !path.is_absolute() {
        return Err(import_invalid(format!(
            "导入源必须是绝对路径（收到 {source:?}）；相对路径会随工作目录变化"
        )));
    }
    Ok(path)
}

/// 读取并校验导入源（存在性/普通文件/大小/UTF-8/NUL；不解析内容）。
fn read_import_source(path: &Path) -> Result<Vec<u8>, String> {
    let metadata = std::fs::metadata(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => import_invalid(format!(
            "导入源不存在：{}；请重新选择 mpv.conf",
            path.display()
        )),
        _ => import_failed(format!(
            "读取导入源元数据失败（{}）：{error}",
            path.display()
        )),
    })?;
    if !metadata.is_file() {
        return Err(import_invalid(format!(
            "导入源不是普通文件：{}；请选择 mpv.conf 文件而不是目录/设备",
            path.display()
        )));
    }
    if metadata.len() > MAX_IMPORT_CONFIG_BYTES {
        return Err(import_invalid(format!(
            "mpv.conf 过大（{} 字节，上限 1 MiB）：请确认选择的是配置文件而不是媒体/日志文件",
            metadata.len()
        )));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| import_failed(format!("打开导入源失败（{}）：{error}", path.display())))?;
    let mut bytes = Vec::new();
    // `take(上限 + 1)`：文件可能在元数据检查后被追加，读取阶段仍然有界。
    file.take(MAX_IMPORT_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| import_failed(format!("读取导入源失败（{}）：{error}", path.display())))?;
    if bytes.len() as u64 > MAX_IMPORT_CONFIG_BYTES {
        return Err(import_invalid(format!(
            "mpv.conf 过大（读取到 {} 字节，上限 1 MiB）",
            bytes.len()
        )));
    }
    if bytes.contains(&0) {
        return Err(import_invalid(
            "mpv.conf 包含 NUL 字符（疑似二进制/损坏文件）；请另存为 UTF-8 文本后重试",
        ));
    }
    std::str::from_utf8(&bytes).map_err(|error| {
        import_invalid(format!(
            "mpv.conf 不是有效 UTF-8（{error}）；请用 UTF-8 编码另存后重试"
        ))
    })?;
    Ok(bytes)
}

/// 覆盖前备份现有目标文件（存在时）；返回备份路径。**不覆盖已有备份**。
fn backup_existing_config(target: &Path, now: SystemTime) -> Result<Option<PathBuf>, String> {
    // 用 `symlink_metadata`：目标位置若是符号链接/目录，明确拒绝而不是顺链路写穿。
    let metadata = match std::fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(import_failed(format!(
                "检查现有 mpv.conf 失败（{}）：{error}",
                target.display()
            )));
        }
    };
    if !metadata.is_file() {
        return Err(import_failed(format!(
            "目标位置已存在但不是普通文件：{}；请手动处理后重试",
            target.display()
        )));
    }
    let stamp = backup_timestamp(now);
    let backup = unique_backup_path(target, &stamp)?;
    std::fs::copy(target, &backup).map_err(|error| {
        import_failed(format!(
            "备份现有 mpv.conf 失败（{} → {}）：{error}",
            target.display(),
            backup.display()
        ))
    })?;
    Ok(Some(backup))
}

/// 备份文件名：`mpv.conf.bak-<时间>`；同一时间戳已有备份时追加 `-2`、`-3`…（绝不覆盖旧备份）。
fn unique_backup_path(target: &Path, stamp: &str) -> Result<PathBuf, String> {
    let base_name = format!("{IMPORT_CONFIG_FILE_NAME}.bak-{stamp}");
    let mut candidate = target.with_file_name(&base_name);
    let mut counter = 2u32;
    while candidate.exists() {
        candidate = target.with_file_name(format!("{base_name}-{counter}"));
        counter += 1;
        if counter > 1000 {
            return Err(import_failed(
                "备份文件名冲突过多；请清理应用管理目录里的 mpv.conf.bak-* 后重试",
            ));
        }
    }
    Ok(candidate)
}

/// `.bak-<时间>` 中的时间戳（UTC ISO-8601 秒级；Windows 文件名不允许冒号，替换为 `-`）。
fn backup_timestamp(now: SystemTime) -> String {
    crate::deps::manifest::system_time_to_iso8601(now).replace(':', "-")
}

/// 同目录临时文件 + rename 原子替换（目标已存在时 Windows 的 rename 会替换，失败不留半截文件）。
fn write_config_atomically(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = target.with_file_name(format!(
        "{IMPORT_CONFIG_FILE_NAME}.tmp-{}",
        crate::deps::manifest::unique_suffix()
    ));
    let write = (|| -> std::io::Result<()> {
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, target)
    })();
    if let Err(error) = write {
        let _ = std::fs::remove_file(&tmp);
        return Err(import_failed(format!(
            "写入应用管理 mpv.conf 失败（{}）：{error}",
            target.display()
        )));
    }
    Ok(())
}

/// 导入源校验错误（统一 `[MPV_CONFIG_IMPORT_INVALID]` 前缀，前端可直接展示）。
fn import_invalid(message: impl fmt::Display) -> String {
    format!("[{IMPORT_INVALID_CODE}] {message}")
}

/// 导入落盘错误（统一 `[MPV_CONFIG_IMPORT_FAILED]` 前缀）。
fn import_failed(message: impl fmt::Display) -> String {
    format!("[{IMPORT_FAILED_CODE}] {message}")
}

// ─── 自定义 mpv 解析决策 ───────────────────────────────────────────────────

/// 自定义 mpv 的解析结果（只决定「是否使用自定义 + 冒烟信息」，随包路径由播放器模块解析）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomMpvDecision {
    /// 未启用自定义 mpv（走随包/依赖探测路径）。
    NotRequested,
    /// 冒烟通过：使用自定义 mpv。
    Verified(CustomMpvVerified),
    /// 已启用但冒烟失败：必须回退随包 mpv（附明确原因与建议）。
    Failed(CustomMpvFailure),
}

/// 冒烟通过的自定义 mpv。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomMpvVerified {
    /// 实际使用的 `mpv.exe` 路径（用户配置值，已去首尾空白）。
    pub exe: PathBuf,
    /// 冒烟解析出的版本（如 `0.43.0`）。
    pub version: String,
    /// 冒烟警告（版本不同/缺 jar 等；不阻断启用）。
    pub warnings: Vec<String>,
}

/// 冒烟失败的自定义 mpv。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomMpvFailure {
    /// 用户配置的路径（可能不存在）。
    pub exe: PathBuf,
    /// 一行可读原因（来自冒烟报告摘要）。
    pub reason: String,
    /// 可操作建议（UI 展示）。
    pub suggestions: Vec<String>,
}

/// 冒烟失败时的通用建议（稳定文案，供 UI/诊断复制）。
pub fn failure_suggestions() -> Vec<String> {
    vec![
        "确认路径指向 mpv.exe 本身（不是目录/压缩包/其它程序），且文件未被安全软件隔离。".to_string(),
        "必须是 x64 的 mpv full 构建（自带 libbluray/BD-J jar），普通构建无法播放蓝光。".to_string(),
        "冒烟只执行 `mpv.exe --no-config --version`，不会加载媒体/配置/光驱；失败不会影响随包 mpv 播放。".to_string(),
        "BD-J 菜单异常或崩溃时，请关闭自定义开关恢复随包 mpv（本应用固定验证 v0.42.0）。".to_string(),
    ]
}

/// 解析是否启用自定义 mpv；启用时**先跑兼容性冒烟**（可注入 runner）。
///
/// `settings` 为已从磁盘/前端读取的设置；本函数不做持久化。
pub fn resolve_custom_mpv(
    settings: &MpvCustomSettings,
    runner: &dyn CommandRunner,
) -> CustomMpvDecision {
    if !settings.use_custom_mpv {
        return CustomMpvDecision::NotRequested;
    }
    let raw = settings.mpv_path.trim();
    let exe = PathBuf::from(raw);
    if raw.is_empty() {
        return CustomMpvDecision::Failed(CustomMpvFailure {
            exe,
            reason: format!("[{INVALID_CODE}] 启用自定义 mpv 但 mpvPath 为空"),
            suggestions: failure_suggestions(),
        });
    }
    if let Err(error) = validate_settings_paths(settings) {
        return CustomMpvDecision::Failed(CustomMpvFailure {
            exe,
            reason: error,
            suggestions: failure_suggestions(),
        });
    }
    let smoke = run_custom_mpv_smoke(&exe, runner);
    if smoke.passed() {
        CustomMpvDecision::Verified(CustomMpvVerified {
            exe,
            version: smoke.version.clone().unwrap_or_default(),
            warnings: smoke.report.warnings.clone(),
        })
    } else {
        CustomMpvDecision::Failed(CustomMpvFailure {
            exe,
            reason: smoke.summary(),
            suggestions: failure_suggestions(),
        })
    }
}

// ─── 兼容性冒烟 ────────────────────────────────────────────────────────────

/// 一次自定义 mpv 兼容性冒烟的完整结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomMpvSmokeReport {
    /// 被测 `mpv.exe` 路径。
    pub exe: PathBuf,
    /// 解析出的 mpv 版本（`--version` 未通过时为 `None`）。
    pub version: Option<String>,
    /// 逐项检查（复用 [`SmokeReport`]：`checks` + `warnings` + `hard_failures`）。
    pub report: SmokeReport,
}

impl CustomMpvSmokeReport {
    /// 是否通过（无硬性失败）。
    pub fn passed(&self) -> bool {
        self.report.passed()
    }

    /// 一行中文摘要（错误文案/UI 标题）。
    pub fn summary(&self) -> String {
        self.report.summary()
    }
}

/// 执行自定义 mpv 兼容性冒烟（**唯一执行** `<exe> --no-config --version`）。
///
/// 单测注入 [`CommandRunner`] Mock，绝不执行真实程序、不访问光驱/媒体。
pub fn run_custom_mpv_smoke(exe: &Path, runner: &dyn CommandRunner) -> CustomMpvSmokeReport {
    let mut report = SmokeReport::new();

    // 1) 路径与文件名（失败即返回：不执行来源不明的文件）。
    let file_name_ok = exe
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(MPV_EXE));
    let exists = exe.is_file();
    if !exists || !file_name_ok {
        let detail = if !exists {
            format!(
                "mpv.exe 不存在或不可访问：{}；请重新选择（支持绝对路径）",
                exe.display()
            )
        } else {
            format!("路径文件名必须是 {MPV_EXE}：{}", exe.display())
        };
        report.record(SmokeCheck::hard("path", "mpv.exe 路径", false, detail));
        return CustomMpvSmokeReport {
            exe: exe.to_path_buf(),
            version: None,
            report,
        };
    }
    report.record(SmokeCheck::hard(
        "path",
        "mpv.exe 路径",
        true,
        format!("{} 存在且文件名正确", exe.display()),
    ));

    // 2) PE x64（无法解析 PE 头时不执行该文件）。
    match pe::arch_of(exe) {
        Some(arch) if arch.is_x64() => {
            report.record(SmokeCheck::hard(
                "pe-x64",
                "PE x64 架构",
                true,
                "mpv.exe 是可解析的 x64 PE".to_string(),
            ));
        }
        Some(arch) => {
            report.record(SmokeCheck::hard(
                "pe-x64",
                "PE x64 架构",
                false,
                format!(
                    "mpv.exe 是 {}；本项目只支持 x64 mpv（32 位进程无法加载 64 位 libbluray/解密库）",
                    arch.label()
                ),
            ));
            return CustomMpvSmokeReport {
                exe: exe.to_path_buf(),
                version: None,
                report,
            };
        }
        None => {
            report.record(SmokeCheck::hard(
                "pe-x64",
                "PE x64 架构",
                false,
                "无法解析 PE 头：该文件不是有效的 Windows 可执行文件（可能是脚本/占位文件/已损坏）"
                    .to_string(),
            ));
            return CustomMpvSmokeReport {
                exe: exe.to_path_buf(),
                version: None,
                report,
            };
        }
    }

    // 3) `--no-config --version` 可执行、退出码 0、版本可解析。
    let output = match runner.run_version(exe, &VERSION_PROBE_ARGS, SMOKE_COMMAND_TIMEOUT) {
        Ok(output) => output,
        Err(error) => {
            report.record(SmokeCheck::hard(
                "version-command",
                "运行 --version 并解析版本",
                false,
                format!("{error}（已拒绝启用该 mpv）"),
            ));
            return CustomMpvSmokeReport {
                exe: exe.to_path_buf(),
                version: None,
                report,
            };
        }
    };
    let combined = output.combined();
    if output.status_code != Some(0) {
        report.record(SmokeCheck::hard(
            "version-command",
            "运行 --version 并解析版本",
            false,
            format!(
                "进程退出码 {:?} 非 0（输出：{}）：打印版本后崩溃/被拦截的二进制不可启用",
                output.status_code,
                truncate_chars(combined.trim(), 240)
            ),
        ));
        return CustomMpvSmokeReport {
            exe: exe.to_path_buf(),
            version: None,
            report,
        };
    }
    let Some(version) = parse_smoke_version(&combined) else {
        report.record(SmokeCheck::hard(
            "version-command",
            "运行 --version 并解析版本",
            false,
            format!(
                "退出码 0 但无法从输出解析 `mpv <版本>`：{}",
                truncate_chars(combined.trim(), 240)
            ),
        ));
        return CustomMpvSmokeReport {
            exe: exe.to_path_buf(),
            version: None,
            report,
        };
    };
    report.record(SmokeCheck::hard(
        "version-command",
        "运行 --version 并解析版本",
        true,
        format!("mpv.exe 输出 v{version}（退出码 0）"),
    ));
    // 版本与应用固定验证版本不同：只警告（允许用户升级/降级，记录到诊断）。
    match version::compare_text(&version, EXPECTED_VERSION) {
        VersionStatus::Matches => {}
        VersionStatus::Newer => {
            report.record(SmokeCheck::warn(
                "version-known",
                "与固定验证版本的兼容性",
                false,
                format!(
                    "v{version} 高于应用固定验证版本 v{EXPECTED_VERSION}（未经本应用验证；\
                     如遇菜单/渲染异常请恢复随包 mpv）"
                ),
            ));
        }
        VersionStatus::Older => {
            report.record(SmokeCheck::warn(
                "version-known",
                "与固定验证版本的兼容性",
                false,
                format!(
                    "v{version} 低于应用固定验证版本 v{EXPECTED_VERSION}（可能缺少 gpu-next/BD-J 修复）"
                ),
            ));
        }
        VersionStatus::Unknown => {
            report.record(SmokeCheck::warn(
                "version-known",
                "与固定验证版本的兼容性",
                false,
                format!("无法比较版本 v{version}（期望 v{EXPECTED_VERSION}）"),
            ));
        }
    }

    let directory = exe.parent().unwrap_or_else(|| Path::new("."));
    let jars = find_libbluray_jars(directory);

    // 4) full 构建：必须检出 libbluray/BD-J 能力（版本输出/同目录 jar/同目录 DLL 任一）。
    let version_mentions_libbluray = combined.to_ascii_lowercase().contains("libbluray");
    let jar_evidence = !jars.is_empty();
    let dll_evidence = directory_has_libbluray_dll(directory);
    let mut evidence = Vec::new();
    if version_mentions_libbluray {
        evidence.push("--version 输出含 libbluray");
    }
    if jar_evidence {
        evidence.push("同目录含 libbluray BD-J jar");
    }
    if dll_evidence {
        evidence.push("同目录含 libbluray DLL");
    }
    if evidence.is_empty() {
        report.record(SmokeCheck::hard(
            "full-build",
            "mpv full 构建（libbluray/BD-J）",
            false,
            "未检出 libbluray/BD-J 能力：这不是 mpv full 构建，蓝光播放/BD-J 菜单不可用；\
             请改用官方 full 包（与随包 mpv 同来源）"
                .to_string(),
        ));
    } else {
        report.record(SmokeCheck::hard(
            "full-build",
            "mpv full 构建（libbluray/BD-J）",
            true,
            format!("检出 full 构建证据：{}", evidence.join("；")),
        ));
    }

    // 5) BD-J jar 版本：缺失只警告；两 jar 不一致/与内置 libbluray 不一致 → 硬失败。
    report.record(check_jar_versions(directory, &jars, &combined));

    CustomMpvSmokeReport {
        exe: exe.to_path_buf(),
        version: Some(version),
        report,
    }
}

/// 同目录是否存在 `libbluray*.dll`（只读目录项名，不加载 DLL）。
fn directory_has_libbluray_dll(directory: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .map(|name| {
                let lower = name.to_ascii_lowercase();
                lower.starts_with("libbluray") && lower.ends_with(".dll")
            })
            .unwrap_or(false)
    })
}

/// 校验 BD-J jar（`jars` 来自 [`find_libbluray_jars`]：`(文件名, 版本)`）。
///
/// 严重级别见模块文档第 5 项：缺失 → 警告；两 jar 版本不一致 / 与 `--version` 暴露的
/// libbluray 版本不一致 → 硬失败；与应用内置预期版本不同 → 警告。
fn check_jar_versions(
    directory: &Path,
    jars: &[(String, String)],
    version_output: &str,
) -> SmokeCheck {
    let j2se = jars
        .iter()
        .find(|(name, _)| name.to_ascii_lowercase().starts_with("libbluray-j2se-"));
    let awt = jars
        .iter()
        .find(|(name, _)| name.to_ascii_lowercase().starts_with("libbluray-awt-j2se-"));
    let Some((j2se_name, j2se_version)) = j2se else {
        return SmokeCheck::warn(
            "jar-version-match",
            "libbluray BD-J jar 版本",
            false,
            format!(
                "同目录未找到 libbluray-j2se-*.jar（{}）：BD-J 菜单不可用（HDMV 菜单/直接播放仍可用）",
                directory.display()
            ),
        );
    };
    let Some((awt_name, awt_version)) = awt else {
        return SmokeCheck::warn(
            "jar-version-match",
            "libbluray BD-J jar 版本",
            false,
            format!(
                "找到 {j2se_name} 但缺少 libbluray-awt-j2se-*.jar（AWT 菜单可能异常；HDMV/直接播放仍可用）"
            ),
        );
    };
    if j2se_version != awt_version {
        return SmokeCheck::hard(
            "jar-version-match",
            "libbluray BD-J jar 版本",
            false,
            format!("{j2se_name} 与 {awt_name} 版本不一致，BD-J 加载必失败"),
        );
    }
    if let Some(bundled) = parse_libbluray_version(version_output) {
        if bundled != *j2se_version {
            return SmokeCheck::hard(
                "jar-version-match",
                "libbluray BD-J jar 版本",
                false,
                format!(
                    "mpv --version 显示内置 libbluray v{bundled}，但同目录 jar 为 v{j2se_version}：\
                     版本必须严格一致（否则 BD-J 崩溃/白屏）"
                ),
            );
        }
        return SmokeCheck::hard(
            "jar-version-match",
            "libbluray BD-J jar 版本",
            true,
            format!("jar 与 mpv 内置 libbluray 均为 v{bundled}"),
        );
    }
    if *j2se_version != JAR_VERSION {
        return SmokeCheck::warn(
            "jar-version-match",
            "libbluray BD-J jar 版本",
            false,
            format!(
                "同目录 jar 为 v{j2se_version}，与应用内置预期 v{JAR_VERSION} 不同\
                 （自定义 mpv 自带同版 jar 时可忽略；跨版本 jar 可能导致 BD-J 崩溃）"
            ),
        );
    }
    SmokeCheck::hard(
        "jar-version-match",
        "libbluray BD-J jar 版本",
        true,
        format!(
            "jar 版本一致（v{j2se_version}）；mpv --version 未暴露内置 libbluray 版本，跳过交叉比对"
        ),
    )
}

/// 截断文本（UTF-8 安全；错误信息不无限长）。
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max).collect();
    format!("{truncated}…")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::deps::smoke::{CommandOutput, SmokeSeverity};
    use crate::deps::test_support::{MACHINE_X64, MACHINE_X86, TempDir, fake_pe};
    use std::cell::RefCell;

    /// 预置输出的 Mock 版本命令执行器（记录调用参数；绝不执行真实程序）。
    struct MockRunner {
        output: Result<CommandOutput, String>,
        calls: RefCell<Vec<(String, Vec<String>)>>,
    }

    impl MockRunner {
        fn ok(stdout: &str) -> Self {
            Self {
                output: Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: stdout.to_string(),
                    stderr: String::new(),
                }),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn nonzero(stdout: &str) -> Self {
            Self {
                output: Ok(CommandOutput {
                    status_code: Some(1),
                    stdout: stdout.to_string(),
                    stderr: "fatal: boom".to_string(),
                }),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn error(message: &str) -> Self {
            Self {
                output: Err(message.to_string()),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for MockRunner {
        fn run_version(
            &self,
            exe: &Path,
            args: &[&str],
            _timeout: std::time::Duration,
        ) -> std::io::Result<CommandOutput> {
            self.calls.borrow_mut().push((
                exe.display().to_string(),
                args.iter().map(|arg| arg.to_string()).collect(),
            ));
            self.output.clone().map_err(std::io::Error::other)
        }
    }

    /// 写一套「完整 mpv full 包」目录：x64 PE + 两个 1.5.1 jar。
    fn write_mpv_dir(root: &TempDir, relative: &str) -> PathBuf {
        root.write(&format!("{relative}/mpv.exe"), &fake_pe(MACHINE_X64));
        root.write(&format!("{relative}/libbluray-j2se-1.5.1.jar"), b"jar-j2se");
        root.write(
            &format!("{relative}/libbluray-awt-j2se-1.5.1.jar"),
            b"jar-awt",
        );
        root.path().join(relative)
    }

    fn smoke_output(full: bool) -> String {
        if full {
            "mpv 0.42.0 Copyright © 2000-2025 mpv/MPlayer/mplayer2 projects\n\
             libbluray 1.5.1\n\
             FFmpeg version: n7.1.1\n"
                .to_string()
        } else {
            "mpv 0.42.0 Copyright © 2000-2025 mpv/MPlayer/mplayer2 projects\n\
             FFmpeg version: n7.1.1\n"
                .to_string()
        }
    }

    // ─── 设置：持久化/校验/钳制 ───────────────────────────────────────────

    #[test]
    fn settings_roundtrip_and_atomic_save() {
        let root = TempDir::new("mpv-custom-settings");
        let path = settings_path(root.path());
        assert_eq!(load_settings(&path).unwrap(), MpvCustomSettings::default());

        let settings = MpvCustomSettings {
            use_custom_mpv: true,
            mpv_path: r"C:\Tools\mpv-full\mpv.exe".to_string(),
            mpv_config_dir: r"C:\Tools\mpv-full\config".to_string(),
            mpv_extra_args: vec!["--vo=gpu-next".to_string(), "--hwdec=auto-safe".to_string()],
        };
        save_settings(&path, &settings, SystemTime::UNIX_EPOCH).unwrap();
        assert!(path.is_file());
        assert_eq!(load_settings(&path).unwrap(), settings);
        // 原子写：同目录不留 .tmp-* 残留。
        let leftovers: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "临时文件残留: {leftovers:?}");
    }

    #[test]
    fn settings_load_errors_are_structured() {
        let root = TempDir::new("mpv-custom-settings-bad");
        let path = settings_path(root.path());
        std::fs::write(&path, b"{not-json").unwrap();
        assert!(matches!(
            load_settings(&path),
            Err(MpvSettingsError::Json { .. })
        ));

        std::fs::write(&path, br#"{"schema":99,"settings":{}}"#).unwrap();
        assert_eq!(
            load_settings(&path),
            Err(MpvSettingsError::UnsupportedSchema {
                found: 99,
                expected: SETTINGS_SCHEMA
            })
        );

        // 损坏/未知 schema 时生产入口回退默认（随包 mpv），但保留 warning。
        let env = ProbeEnv::for_test(root.path());
        let env_path = settings_path_for_env(&env).expect("测试环境应有 Blushift 根");
        std::fs::create_dir_all(env_path.parent().expect("设置文件必须有父目录")).unwrap();
        std::fs::write(&env_path, b"{bad").unwrap();
        let (settings, warning) = load_settings_for_env(&env);
        assert_eq!(settings, MpvCustomSettings::default());
        assert!(warning.is_some());
    }

    #[test]
    fn settings_sanitize_trims_and_caps_extra_args() {
        let mut extra = vec!["  ".to_string(), " --vo=gpu-next ".to_string()];
        for _ in 0..(MAX_EXTRA_ARGS + 5) {
            extra.push("--hwdec=no".to_string());
        }
        let sanitized = sanitize_settings(MpvCustomSettings {
            use_custom_mpv: true,
            mpv_path: "  C:\\mpv\\mpv.exe  ".to_string(),
            mpv_config_dir: "  ".to_string(),
            mpv_extra_args: extra,
        });
        assert_eq!(sanitized.mpv_path, r"C:\mpv\mpv.exe");
        assert_eq!(sanitized.mpv_config_dir, "");
        assert_eq!(sanitized.mpv_extra_args.len(), MAX_EXTRA_ARGS);
        assert_eq!(sanitized.mpv_extra_args[0], "--vo=gpu-next");
    }

    #[test]
    fn settings_path_validation_rejects_bad_paths() {
        // 启用自定义但路径为空 → 拒绝（并提示关闭开关）。
        let error = validate_settings_paths(&MpvCustomSettings {
            use_custom_mpv: true,
            ..MpvCustomSettings::default()
        })
        .unwrap_err();
        assert!(error.contains(INVALID_CODE), "{error}");

        let cases = [
            (r"mpv.exe".to_string(), "相对路径"),
            (r"C:\Tools\not-mpv.exe".to_string(), "文件名"),
            (" C:\\Tools\\mpv.exe".to_string(), "首尾空白"),
            ("C:\\Tools\\mpv.exe\0".to_string(), "NUL"),
            (
                format!(r"C:\Tools\{}x.exe", "x".repeat(MAX_PATH_LEN)),
                "过长",
            ),
        ];
        for (mpv_path, expected) in cases {
            let result = validate_settings_paths(&MpvCustomSettings {
                use_custom_mpv: true,
                mpv_path: mpv_path.clone(),
                ..MpvCustomSettings::default()
            });
            let error = result.expect_err(&format!("应拒绝 {expected} 的路径: {mpv_path:?}"));
            assert!(
                error.contains(expected),
                "应拒绝 {expected} 的路径：{error}"
            );
        }

        // 合法路径（即使文件暂不存在也只做语法校验，存在性交给冒烟）。
        validate_settings_paths(&MpvCustomSettings {
            use_custom_mpv: true,
            mpv_path: r"C:\Tools\mpv-full\MPV.EXE".to_string(),
            mpv_config_dir: r"C:\Tools\mpv-full\config".to_string(),
            mpv_extra_args: Vec::new(),
        })
        .expect("合法设置");

        // 关闭开关时路径可留空；但非空仍要求绝对路径。
        validate_settings_paths(&MpvCustomSettings::default()).expect("默认设置");
        assert!(
            validate_settings_paths(&MpvCustomSettings {
                mpv_config_dir: "relative/config".to_string(),
                ..MpvCustomSettings::default()
            })
            .is_err()
        );
    }

    // ─── 配置目录解析 ────────────────────────────────────────────────────

    #[test]
    fn config_dir_resolution_requires_existing_absolute_dir() {
        let root = TempDir::new("mpv-custom-config");
        let missing = root.path().join("no-such-config");
        let existing = root.mkdir("config");

        // 空串 = 不使用（无警告）。
        assert_eq!(
            resolve_config_dir(&MpvCustomSettings::default()),
            ConfigDirResolution::default()
        );

        // 目录不存在：只告警 + 回退默认（不传 --config-dir）。
        let missing_text = missing.display().to_string();
        let resolved = resolve_config_dir(&MpvCustomSettings {
            mpv_config_dir: missing_text.clone(),
            ..MpvCustomSettings::default()
        });
        assert!(resolved.effective.is_none());
        assert!(
            resolved
                .warning
                .as_deref()
                .unwrap_or("")
                .contains(&missing_text)
        );

        // 相对路径：告警 + 回退。
        let relative = resolve_config_dir(&MpvCustomSettings {
            mpv_config_dir: "config".to_string(),
            ..MpvCustomSettings::default()
        });
        assert!(relative.effective.is_none());
        assert!(relative.warning.is_some());

        // 存在目录：生效。
        let effective = resolve_config_dir(&MpvCustomSettings {
            mpv_config_dir: existing.display().to_string(),
            ..MpvCustomSettings::default()
        });
        assert_eq!(effective.effective, Some(existing));
        assert!(effective.warning.is_none());
    }

    // ─── 兼容性冒烟：通过/失败分支 ────────────────────────────────────────

    #[test]
    fn smoke_passes_for_x64_full_build_with_matching_jars() {
        let root = TempDir::new("mpv-custom-smoke-ok");
        let dir = write_mpv_dir(&root, "mpv-full");
        let exe = dir.join("mpv.exe");
        let runner = MockRunner::ok(&smoke_output(true));

        let smoke = run_custom_mpv_smoke(&exe, &runner);
        assert!(smoke.passed(), "{}", smoke.summary());
        assert_eq!(smoke.version.as_deref(), Some("0.42.0"));
        let ids: Vec<&str> = smoke
            .report
            .checks
            .iter()
            .map(|check| check.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "path",
                "pe-x64",
                "version-command",
                "full-build",
                "jar-version-match"
            ]
        );
        // 唯一执行的命令必须是 `--no-config --version`（不加载配置/媒体）。
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, VERSION_PROBE_ARGS.map(str::to_string).to_vec());
    }

    #[test]
    fn smoke_fails_for_missing_non_pe_and_x86_files_without_executing() {
        let root = TempDir::new("mpv-custom-smoke-bad-file");

        // 不存在：硬失败，且不执行任何命令。
        let missing = root.path().join("mpv.exe");
        let runner = MockRunner::ok(&smoke_output(true));
        let smoke = run_custom_mpv_smoke(&missing, &runner);
        assert!(!smoke.passed());
        assert!(smoke.report.hard_failures[0].contains("不存在"));
        assert!(
            runner.calls.borrow().is_empty(),
            "文件不存在时不得执行任何程序"
        );

        // 文件名不是 mpv.exe：硬失败（不执行）。
        let wrong_name = root.write("tools/other.exe", &fake_pe(MACHINE_X64));
        let runner = MockRunner::ok(&smoke_output(true));
        let smoke = run_custom_mpv_smoke(&wrong_name, &runner);
        assert!(!smoke.passed());
        assert!(smoke.report.hard_failures[0].contains("mpv.exe"));
        assert!(runner.calls.borrow().is_empty());

        // 非 PE（脚本/占位）：硬失败（不执行）。
        let not_pe = root.write("mpv/mpv.exe", b"not a pe");
        let runner = MockRunner::ok(&smoke_output(true));
        let smoke = run_custom_mpv_smoke(&not_pe, &runner);
        assert!(!smoke.passed());
        assert!(
            smoke
                .report
                .hard_failures
                .iter()
                .any(|line| line.contains("PE"))
        );
        assert!(runner.calls.borrow().is_empty());

        // 32 位 PE：硬失败（不执行）。
        let x86 = root.write("mpv86/mpv.exe", &fake_pe(MACHINE_X86));
        let runner = MockRunner::ok(&smoke_output(true));
        let smoke = run_custom_mpv_smoke(&x86, &runner);
        assert!(!smoke.passed());
        assert!(
            smoke
                .report
                .hard_failures
                .iter()
                .any(|line| line.contains("32 位"))
        );
        assert!(runner.calls.borrow().is_empty());
    }

    #[test]
    fn smoke_fails_when_version_command_fails_or_is_unparseable_or_nonzero() {
        let root = TempDir::new("mpv-custom-smoke-version");
        let dir = write_mpv_dir(&root, "mpv");
        let exe = dir.join("mpv.exe");

        for runner in [
            MockRunner::error("spawn failed"),
            MockRunner::ok("hello world\n"),
            MockRunner::nonzero(&smoke_output(true)),
        ] {
            let smoke = run_custom_mpv_smoke(&exe, &runner);
            assert!(!smoke.passed(), "应硬失败: {}", smoke.summary());
            assert!(
                smoke
                    .report
                    .checks
                    .iter()
                    .any(|check| check.id == "version-command" && !check.ok)
            );
        }
    }

    #[test]
    fn smoke_requires_libbluray_full_build_evidence() {
        // 版本输出不含 libbluray + 同目录无 jar/DLL → full 构建硬失败。
        let root = TempDir::new("mpv-custom-smoke-not-full");
        root.write("mpv/mpv.exe", &fake_pe(MACHINE_X64));
        let exe = root.path().join("mpv").join("mpv.exe");
        let runner = MockRunner::ok(&smoke_output(false));
        let smoke = run_custom_mpv_smoke(&exe, &runner);
        assert!(!smoke.passed());
        assert!(
            smoke
                .report
                .hard_failures
                .iter()
                .any(|line| line.contains("full 构建"))
        );

        // 同目录含 libbluray DLL → 视为 full 构建（jar 缺失只警告）。
        let dll_root = TempDir::new("mpv-custom-smoke-dll");
        dll_root.write("mpv/mpv.exe", &fake_pe(MACHINE_X64));
        dll_root.write("mpv/libbluray-1.5.1.dll", b"dll");
        let exe = dll_root.path().join("mpv").join("mpv.exe");
        let runner = MockRunner::ok(&smoke_output(false));
        let smoke = run_custom_mpv_smoke(&exe, &runner);
        assert!(smoke.passed(), "{}", smoke.summary());
        assert!(
            smoke
                .report
                .warnings
                .iter()
                .any(|line| line.contains("BD-J")),
            "{:?}",
            smoke.report.warnings
        );
    }

    #[test]
    fn smoke_jar_checks_warn_on_version_drift_and_fail_on_inconsistency() {
        // 两 jar 版本不一致 → 硬失败。
        let root = TempDir::new("mpv-custom-smoke-jars");
        root.write("mpv/mpv.exe", &fake_pe(MACHINE_X64));
        root.write("mpv/libbluray-j2se-1.5.1.jar", b"jar");
        root.write("mpv/libbluray-awt-j2se-1.6.0.jar", b"jar");
        let exe = root.path().join("mpv").join("mpv.exe");
        let runner = MockRunner::ok(&smoke_output(true));
        let smoke = run_custom_mpv_smoke(&exe, &runner);
        assert!(!smoke.passed());
        assert!(
            smoke
                .report
                .hard_failures
                .iter()
                .any(|line| line.contains("版本不一致"))
        );

        // jar 版本与内置预期不同（且 --version 不暴露 libbluray 版本）→ 只警告。
        let drift = TempDir::new("mpv-custom-smoke-jar-drift");
        drift.write("mpv/mpv.exe", &fake_pe(MACHINE_X64));
        drift.write("mpv/libbluray-j2se-1.6.0.jar", b"jar");
        drift.write("mpv/libbluray-awt-j2se-1.6.0.jar", b"jar");
        let exe = drift.path().join("mpv").join("mpv.exe");
        let runner = MockRunner::ok(&smoke_output(false));
        let smoke = run_custom_mpv_smoke(&exe, &runner);
        assert!(smoke.passed(), "{}", smoke.summary());
        assert!(
            smoke
                .report
                .warnings
                .iter()
                .any(|line| line.contains(JAR_VERSION)),
            "{:?}",
            smoke.report.warnings
        );

        // --version 暴露的 libbluray 版本与 jar 不一致 → 硬失败。
        let mismatch = TempDir::new("mpv-custom-smoke-jar-mismatch");
        write_mpv_dir(&mismatch, "mpv");
        let exe = mismatch.path().join("mpv").join("mpv.exe");
        let runner = MockRunner::ok("mpv 0.42.0\nlibbluray 1.4.0\n");
        let smoke = run_custom_mpv_smoke(&exe, &runner);
        assert!(!smoke.passed());
        assert!(
            smoke
                .report
                .hard_failures
                .iter()
                .any(|line| line.contains("内置 libbluray"))
        );
    }

    #[test]
    fn smoke_version_drift_is_warning_only() {
        let root = TempDir::new("mpv-custom-smoke-newer");
        write_mpv_dir(&root, "mpv");
        let exe = root.path().join("mpv").join("mpv.exe");
        let runner = MockRunner::ok("mpv 0.43.0\nlibbluray 1.5.1\n");
        let smoke = run_custom_mpv_smoke(&exe, &runner);
        assert!(smoke.passed(), "{}", smoke.summary());
        assert!(
            smoke
                .report
                .warnings
                .iter()
                .any(|line| line.contains(EXPECTED_VERSION))
        );
        assert_eq!(smoke.version.as_deref(), Some("0.43.0"));
    }

    // ─── 解析决策：未启用/通过/失败回退 ───────────────────────────────────

    #[test]
    fn resolve_custom_decision_covers_not_requested_and_failed() {
        let root = TempDir::new("mpv-custom-decision");
        let dir = write_mpv_dir(&root, "mpv");

        assert_eq!(
            resolve_custom_mpv(
                &MpvCustomSettings::default(),
                &MockRunner::ok("mpv 0.42.0\n")
            ),
            CustomMpvDecision::NotRequested
        );

        // 启用但路径为空 → Failed（不执行命令）。
        let runner = MockRunner::ok("mpv 0.42.0\n");
        match resolve_custom_mpv(
            &MpvCustomSettings {
                use_custom_mpv: true,
                ..MpvCustomSettings::default()
            },
            &runner,
        ) {
            CustomMpvDecision::Failed(failure) => {
                assert!(failure.reason.contains(INVALID_CODE));
                assert!(!failure.suggestions.is_empty());
            }
            other => panic!("期望 Failed，实际 {other:?}"),
        }
        assert!(runner.calls.borrow().is_empty());

        // 启用且冒烟失败（非 full 构建）→ Failed + 明确原因。
        // 先移除同目录 jar/DLL：否则「同目录含 BD-J jar」本身就是 full 构建证据。
        std::fs::remove_file(dir.join("libbluray-j2se-1.5.1.jar")).unwrap();
        std::fs::remove_file(dir.join("libbluray-awt-j2se-1.5.1.jar")).unwrap();
        let exe = dir.join("mpv.exe");
        let runner = MockRunner::ok(&smoke_output(false));
        match resolve_custom_mpv(
            &MpvCustomSettings {
                use_custom_mpv: true,
                mpv_path: exe.display().to_string(),
                ..MpvCustomSettings::default()
            },
            &runner,
        ) {
            CustomMpvDecision::Failed(failure) => {
                assert!(failure.reason.contains("full 构建"), "{}", failure.reason);
            }
            other => panic!("期望 Failed，实际 {other:?}"),
        }
    }

    #[test]
    fn resolve_custom_decision_verified_records_version_and_warnings() {
        let root = TempDir::new("mpv-custom-verified");
        let dir = write_mpv_dir(&root, "mpv");
        let exe = dir.join("mpv.exe");
        // 版本高于固定验证版本：通过但带警告。
        let runner = MockRunner::ok("mpv 0.43.0\nlibbluray 1.5.1\n");
        let decision = resolve_custom_mpv(
            &MpvCustomSettings {
                use_custom_mpv: true,
                mpv_path: exe.display().to_string(),
                ..MpvCustomSettings::default()
            },
            &runner,
        );
        match decision {
            CustomMpvDecision::Verified(verified) => {
                assert_eq!(verified.exe, exe);
                assert_eq!(verified.version, "0.43.0");
                assert!(!verified.warnings.is_empty());
            }
            other => panic!("期望 Verified，实际 {other:?}"),
        }
        // 冒烟执行的参数固定为 `--no-config --version`。
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, VERSION_PROBE_ARGS.map(str::to_string).to_vec());
    }

    /// 断言冒烟检查的严重级别都来自预期集合（防止误把警告升级为硬失败）。
    #[test]
    fn smoke_severity_contract_is_stable() {
        let root = TempDir::new("mpv-custom-severity");
        write_mpv_dir(&root, "mpv");
        let exe = root.path().join("mpv").join("mpv.exe");
        let smoke = run_custom_mpv_smoke(&exe, &MockRunner::ok(&smoke_output(true)));
        for check in &smoke.report.checks {
            assert!(
                matches!(check.severity, SmokeSeverity::Hard | SmokeSeverity::Warn),
                "{check:?}"
            );
        }
    }

    // ─── 导入用户 mpv.conf ────────────────────────────────────────────────

    /// 临时目录下的 `<Blushift 根>`（`%LOCALAPPDATA%\Blushift` 的测试替身）。
    fn import_root(root: &TempDir) -> PathBuf {
        root.mkdir("local/Blushift")
    }

    /// 应用管理目录里的文件名清单（验证无 `.tmp-*` 残留/备份数量）。
    fn managed_names(config_dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(config_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn import_mpv_config_copies_utf8_config_into_managed_dir() {
        let root = TempDir::new("mpv-import-ok");
        let blushift_root = import_root(&root);
        let contents = "# 用户配置\nvo=gpu-next\n".as_bytes();
        let source = root.write("user/mpv.conf", contents);

        let imported = import_mpv_config(
            source.to_str().expect("测试路径应为 UTF-8"),
            &blushift_root,
            SystemTime::UNIX_EPOCH,
        )
        .expect("合法 UTF-8 配置应导入成功");

        assert_eq!(imported.config_dir, blushift_root.join("mpv-config"));
        assert_eq!(
            imported.imported_path,
            blushift_root.join("mpv-config").join("mpv.conf")
        );
        assert_eq!(std::fs::read(&imported.imported_path).unwrap(), contents);
        assert!(imported.backup_path.is_none(), "首次导入没有旧文件可备份");
        assert_eq!(managed_names(&imported.config_dir), vec!["mpv.conf"]);
    }

    #[test]
    fn import_mpv_config_backs_up_then_overwrites_without_losing_old_backups() {
        let root = TempDir::new("mpv-import-overwrite");
        let blushift_root = import_root(&root);
        let old = root.write("old/mpv.conf", b"vo=old\n");
        let new = root.write("new/mpv.conf", b"vo=new\n");
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);

        let first = import_mpv_config(
            old.to_str().unwrap(),
            &blushift_root,
            SystemTime::UNIX_EPOCH,
        )
        .expect("首次导入");
        assert!(first.backup_path.is_none());

        // 覆盖导入：旧内容必须备份到 `.bak-<时间>`，目标替换为新内容。
        let second =
            import_mpv_config(new.to_str().unwrap(), &blushift_root, now).expect("覆盖导入");
        let backup = second.backup_path.expect("覆盖前必须备份旧文件");
        assert_eq!(backup.parent(), Some(second.config_dir.as_path()));
        assert!(
            backup
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("mpv.conf.bak-")),
            "备份名应为 mpv.conf.bak-<时间>：{}",
            backup.display()
        );
        assert_eq!(std::fs::read(&backup).unwrap(), b"vo=old\n");
        assert_eq!(std::fs::read(&second.imported_path).unwrap(), b"vo=new\n");

        // 同一秒再次覆盖：生成第二个备份，绝不覆盖第一个备份。
        let third =
            import_mpv_config(new.to_str().unwrap(), &blushift_root, now).expect("再次覆盖导入");
        let second_backup = third.backup_path.expect("第二次覆盖也必须备份");
        assert_ne!(backup, second_backup, "不得覆盖已有备份");
        assert_eq!(std::fs::read(&backup).unwrap(), b"vo=old\n");
        assert_eq!(std::fs::read(&second_backup).unwrap(), b"vo=new\n");
        let names = managed_names(&third.config_dir);
        assert!(
            names.iter().all(|name| !name.contains(".tmp-")),
            "不应残留临时文件：{names:?}"
        );
        assert_eq!(
            names.iter().filter(|name| name.contains(".bak-")).count(),
            2,
            "{names:?}"
        );
    }

    #[test]
    fn import_mpv_config_rejects_oversized_file_and_keeps_existing_target() {
        let root = TempDir::new("mpv-import-too-large");
        let blushift_root = import_root(&root);
        let seed = root.write("seed/mpv.conf", b"vo=seed\n");
        let first = import_mpv_config(
            seed.to_str().unwrap(),
            &blushift_root,
            SystemTime::UNIX_EPOCH,
        )
        .expect("首次导入");
        let target_before = std::fs::read(&first.imported_path).unwrap();

        let oversized = root.write(
            "too-large/mpv.conf",
            &vec![b'a'; MAX_IMPORT_CONFIG_BYTES as usize + 1],
        );
        let error = import_mpv_config(
            oversized.to_str().unwrap(),
            &blushift_root,
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60),
        )
        .expect_err("超过 1 MiB 必须拒绝");
        assert!(error.contains(IMPORT_INVALID_CODE), "{error}");
        assert!(error.contains("1 MiB") || error.contains("过大"), "{error}");

        // 失败不得改动现有目标，也不得产生备份。
        assert_eq!(std::fs::read(&first.imported_path).unwrap(), target_before);
        assert_eq!(managed_names(&first.config_dir), vec!["mpv.conf"]);
    }

    #[test]
    fn import_mpv_config_rejects_non_utf8_and_nul_contents() {
        let root = TempDir::new("mpv-import-bad-content");
        let blushift_root = import_root(&root);

        // 0xC3 0x28 是经典非法 UTF-8 序列（不包含 NUL，确保命中 UTF-8 分支）。
        let non_utf8 = root.write("non-utf8/mpv.conf", &[0xC3, 0x28, b'\n']);
        let error = import_mpv_config(
            non_utf8.to_str().unwrap(),
            &blushift_root,
            SystemTime::UNIX_EPOCH,
        )
        .expect_err("非 UTF-8 必须拒绝");
        assert!(error.contains(IMPORT_INVALID_CODE), "{error}");
        assert!(error.contains("UTF-8"), "{error}");
        assert!(!blushift_root.join("mpv-config").join("mpv.conf").exists());

        // `nul` 是 Windows 保留设备名，目录名改用 `nul-byte` 避免路径解析成设备。
        let with_nul = root.write("nul-byte/mpv.conf", b"vo=gpu-next\n\0");
        let error = import_mpv_config(
            with_nul.to_str().unwrap(),
            &blushift_root,
            SystemTime::UNIX_EPOCH,
        )
        .expect_err("含 NUL 必须拒绝");
        assert!(error.contains(IMPORT_INVALID_CODE), "{error}");
        assert!(error.contains("NUL"), "{error}");
    }

    #[test]
    fn import_mpv_config_rejects_relative_missing_and_directory_sources() {
        let root = TempDir::new("mpv-import-bad-path");
        let blushift_root = import_root(&root);

        // 相对路径：明确提示必须绝对路径（不读取任何文件）。
        for relative in ["mpv.conf", "configs/mpv.conf", ""] {
            let error = import_mpv_config(relative, &blushift_root, SystemTime::UNIX_EPOCH)
                .expect_err("相对/空路径必须拒绝");
            assert!(error.contains(IMPORT_INVALID_CODE), "{error}");
            assert!(
                error.contains("绝对路径") || error.contains("未选择"),
                "{error}"
            );
        }

        // 不存在：拒绝且不创建应用管理目录。
        let missing = root.path().join("missing/mpv.conf");
        let error = import_mpv_config(
            missing.to_str().unwrap(),
            &blushift_root,
            SystemTime::UNIX_EPOCH,
        )
        .expect_err("不存在的文件必须拒绝");
        assert!(error.contains(IMPORT_INVALID_CODE), "{error}");
        assert!(error.contains("不存在"), "{error}");
        assert!(!blushift_root.join("mpv-config").exists());

        // 目录：不是普通文件。
        let directory = root.mkdir("user/config-dir");
        let error = import_mpv_config(
            directory.to_str().unwrap(),
            &blushift_root,
            SystemTime::UNIX_EPOCH,
        )
        .expect_err("目录必须拒绝");
        assert!(error.contains(IMPORT_INVALID_CODE), "{error}");
        assert!(error.contains("普通文件"), "{error}");
    }
}
