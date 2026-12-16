//! 依赖包安全解压 + staging → 目标目录的原子安装/回滚。
//!
//! 威胁模型（R34 硬约束）：
//! - 下载的 zip 来自网络，**不可信**：必须防路径穿越（`../`、绝对路径、盘符、UNC）、
//!   符号链接条目（解压后可能指向任意位置）、zip bomb（超大/超多条目）；
//! - 解压只写 **staging 临时目录**（调用方给的空目录），成功后再整体 rename 到目标目录；
//! - 安装采用「旧目录改名备份 → staging 改名目标 → 删备份」；任何一步失败都尝试把旧目录
//!   换回去（回滚），避免出现「目标目录半新半旧」的状态。
//!
//! 白名单：mpv/JRE 这类整包组件允许全部安全文件；libbluray jar 这类「从别的包里提取」
//! 的组件用 [`ExtractPolicy::exact`] 只取指定文件（其余文件计入 `skipped`）。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

use crate::deps::CancelToken;
use crate::deps::manifest::unique_suffix;

/// 默认单文件解压上限（1 GiB；正常依赖资产最大单文件远小于此）。
pub const DEFAULT_MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;
/// 默认解压总大小上限（4 GiB；mpv full 解压后约 200–300 MB）。
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// 默认条目数上限（防「百万空文件」zip bomb）。
pub const DEFAULT_MAX_ENTRIES: usize = 20_000;

/// 解压白名单/资源上限策略。
///
/// 语义：`allow_all = true`（默认）时允许所有通过安全校验的文件；否则只允许
/// `exact` 里列出的相对路径 + `dirs` 前缀下的文件（大小写不敏感，Windows 语义）。
///
/// R54 新增「子路径提取映射」（[`ExtractPolicy::mapped`] / [`ExtractPolicy::from_files`]）：
/// 把包内深层路径（如 `Win64/flac.exe`）以新名字（如 `flac.exe`）落到安装目录根部，
/// 并自动忽略单层包装目录（如 `flac-1.5.0-win/`）。映射非空时 `exact`/`dirs` 不参与匹配。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractPolicy {
    allow_all: bool,
    exact: Vec<String>,
    dirs: Vec<String>,
    /// 子路径提取映射（源路径 → 落盘相对路径；`from_files`/`mapped` 构造）。
    mappings: Vec<ExtractMapping>,
    /// 匹配映射时是否忽略单层包装目录（仅 mapped 策略启用）。
    strip_single_root: bool,
    /// 条目数上限。
    pub max_entries: usize,
    /// 单文件解压上限。
    pub max_file_bytes: u64,
    /// 总解压上限。
    pub max_total_bytes: u64,
}

/// 单条「zip 内子路径 → 安装目录相对路径」映射（R54）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractMapping {
    /// 包内相对路径（已规范化：正斜杠、小写、去 `./`；匹配时忽略单层包装目录）。
    pub source: String,
    /// 落盘相对路径（已通过 [`safe_relative_path`] 校验；保持调用方大小写）。
    pub destination: String,
}

impl Default for ExtractPolicy {
    fn default() -> Self {
        Self {
            allow_all: true,
            exact: Vec::new(),
            dirs: Vec::new(),
            mappings: Vec::new(),
            strip_single_root: true,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

impl ExtractPolicy {
    /// 允许所有安全文件（整包组件：mpv / JRE）。
    pub fn all() -> Self {
        Self::default()
    }

    /// 只允许列出的相对路径（如两个 libbluray jar）。
    pub fn exact(files: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            allow_all: false,
            exact: files
                .into_iter()
                .map(|file| normalize_for_match(&file.into()))
                .filter(|file| !file.is_empty())
                .collect(),
            dirs: Vec::new(),
            ..Self::default()
        }
    }

    /// 子路径提取映射（源路径 → 落盘路径）；同时忽略单层包装目录。
    ///
    /// 源路径按 [`normalize_for_match`] 规范化；落盘路径只允许安全的相对路径
    /// （调用方应优先用 [`ExtractPolicy::from_files`] 获得错误而不是 panic）。
    pub fn mapped(
        entries: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        Self {
            allow_all: false,
            exact: Vec::new(),
            dirs: Vec::new(),
            mappings: entries
                .into_iter()
                .map(|(source, destination)| ExtractMapping {
                    source: normalize_for_match(&source.into()),
                    destination: normalize_destination(&destination.into()),
                })
                .filter(|mapping| !mapping.source.is_empty() && !mapping.destination.is_empty())
                .collect(),
            strip_single_root: true,
            ..Self::default()
        }
    }

    /// 从 [`crate::deps::manifest::ComponentSpec::files`] 构造策略（R54 清单约定）：
    ///
    /// - 全部条目都不含 `=>`：等价于 [`ExtractPolicy::exact`]（保持 R34 行为）；
    /// - 任一条目含 `=>`：整体按映射解析（不含 `=>` 的条目视为「原路径 → 原路径」），
    ///   落盘路径必须是通过安全校验的相对路径，否则返回 [`ArchiveError::InvalidMapping`]。
    pub fn from_files(files: &[String]) -> Result<Self, ArchiveError> {
        if !files.iter().any(|file| file.contains("=>")) {
            return Ok(Self::exact(files.iter().cloned()));
        }
        let mut mappings = Vec::with_capacity(files.len());
        for file in files {
            let file = file.trim();
            if file.is_empty() {
                continue;
            }
            let (source, destination) = match file.split_once("=>") {
                Some((source, destination)) => (source.trim(), destination.trim()),
                None => (file, file),
            };
            if source.is_empty() || destination.is_empty() {
                return Err(ArchiveError::InvalidMapping {
                    entry: file.to_string(),
                    reason: "箭头两侧都不能为空".to_string(),
                });
            }
            // 落盘路径提前校验：拒绝 `..`、绝对路径、ADS/保留名等（宁可安装失败，
            // 也不能把 zip 内条目写到安装目录之外）。
            safe_relative_path(destination).map_err(|_| ArchiveError::InvalidMapping {
                entry: file.to_string(),
                reason: "落盘路径不是安全的相对路径（.. / 绝对路径 / 非法 Windows 名称）"
                    .to_string(),
            })?;
            mappings.push(ExtractMapping {
                source: normalize_for_match(source),
                destination: normalize_destination(destination),
            });
        }
        if mappings.is_empty() {
            return Err(ArchiveError::InvalidMapping {
                entry: String::new(),
                reason: "白名单为空".to_string(),
            });
        }
        Ok(Self {
            allow_all: false,
            exact: Vec::new(),
            dirs: Vec::new(),
            mappings,
            strip_single_root: true,
            ..Self::default()
        })
    }

    /// 追加一个目录前缀（`fonts/` 或 `fonts`），其下所有文件都允许。
    pub fn with_dir(mut self, dir: impl Into<String>) -> Self {
        let dir = normalize_for_match(&dir.into());
        if !dir.is_empty() {
            self.dirs.push(dir.trim_end_matches('/').to_string());
            self.allow_all = false;
        }
        self
    }

    /// 是否使用「子路径提取映射」策略。
    pub fn is_mapped(&self) -> bool {
        !self.mappings.is_empty()
    }

    /// 映射列表（只读；测试/诊断用）。
    pub fn mappings(&self) -> &[ExtractMapping] {
        &self.mappings
    }

    /// 按逻辑路径（已去掉单层包装目录）查映射。
    fn mapping_for(&self, logical_name: &str) -> Option<(usize, &ExtractMapping)> {
        let name = normalize_for_match(logical_name);
        self.mappings
            .iter()
            .enumerate()
            .find(|(_, mapping)| mapping.source == name)
    }

    /// 规范化后的相对路径是否在白名单内。
    pub fn permits(&self, relative_name: &str) -> bool {
        if self.allow_all {
            return true;
        }
        let name = normalize_for_match(relative_name);
        self.exact.iter().any(|exact| exact == &name)
            || self.dirs.iter().any(|dir| {
                name == *dir
                    || name
                        .strip_prefix(dir.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
    }
}

/// 映射落盘路径的规范化：正斜杠、去掉开头的 `./` 与结尾斜杠（保留大小写）。
fn normalize_destination(destination: &str) -> String {
    destination
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

/// 一次安全解压的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractReport {
    /// 实际写出的文件相对路径（正斜杠，保持 zip 内原始大小写）。
    pub extracted: Vec<String>,
    /// 因白名单跳过（安全校验仍通过）的条目。
    pub skipped: Vec<String>,
    /// 实际写出的总字节数。
    pub bytes: u64,
    /// 映射白名单中**未在包内找到**的源路径（R54；空 = 全部命中）。
    pub missing: Vec<String>,
}

/// 解压错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveError {
    /// 本地 IO 失败。
    Io { path: PathBuf, message: String },
    /// zip 结构/压缩数据损坏。
    Zip(String),
    /// 其他格式的固定资产损坏或不匹配。
    InvalidArchive(String),
    /// 路径穿越（`..`）。
    PathTraversal { entry: String },
    /// 绝对路径/盘符/UNC（如 `/etc/passwd`、`C:\Windows`、`\\server\share`）。
    AbsolutePath { entry: String },
    /// 符号链接条目（解压时可能指向 staging 之外）。
    SymlinkEntry { entry: String },
    /// 目录条目名非法（空、NUL、Windows 保留设备名、结尾点/空格等）。
    InvalidEntryName { entry: String, reason: String },
    /// 加密条目（依赖资产不应该加密；无法安全解压）。
    EncryptedEntry { entry: String },
    /// 同名条目重复（防止「先写安全文件再覆盖成恶意内容」）。
    DuplicateEntry { entry: String },
    /// 单文件超限。
    EntryTooLarge {
        entry: String,
        size: u64,
        limit: u64,
    },
    /// 总解压大小超限。
    ArchiveTooLarge { total: u64, limit: u64 },
    /// 条目数超限。
    TooManyEntries { count: usize, limit: usize },
    /// 解压出的实际字节数与 zip 声明不符。
    EntrySizeMismatch {
        entry: String,
        declared: u64,
        actual: u64,
    },
    /// 安装目标存在但不是目录。
    TargetNotDirectory(PathBuf),
    /// staging 目录不存在/不是目录。
    StagingMissing(PathBuf),
    /// 回滚失败（最坏情况：旧目录在 `.bak-*`，需要人工处理）。
    RollbackFailed { target: PathBuf, message: String },
    /// 子路径提取映射非法（如 `a=>`、`=>b`、落盘路径 `../evil`）。
    InvalidMapping { entry: String, reason: String },
    /// 用户请求取消（解压逐条目/逐块或 staging→目标 rename 前的检查点命中）。
    Cancelled,
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, message } => {
                write!(
                    formatter,
                    "解压/安装 IO 失败（{}）：{message}",
                    path.display()
                )
            }
            Self::Zip(message) => write!(formatter, "zip 压缩包损坏或格式不支持：{message}"),
            Self::InvalidArchive(message) => write!(formatter, "安装包无效：{message}"),
            Self::PathTraversal { entry } => write!(
                formatter,
                "拒绝解压：条目 \"{entry}\" 含路径穿越（..），可能写到依赖目录之外"
            ),
            Self::AbsolutePath { entry } => write!(
                formatter,
                "拒绝解压：条目 \"{entry}\" 是绝对路径/盘符/UNC 路径"
            ),
            Self::SymlinkEntry { entry } => {
                write!(formatter, "拒绝解压：条目 \"{entry}\" 是符号链接")
            }
            Self::InvalidEntryName { entry, reason } => {
                write!(formatter, "拒绝解压：条目 \"{entry}\" 名称非法（{reason}）")
            }
            Self::EncryptedEntry { entry } => {
                write!(formatter, "拒绝解压：条目 \"{entry}\" 被加密")
            }
            Self::DuplicateEntry { entry } => {
                write!(formatter, "拒绝解压：条目 \"{entry}\" 重复出现")
            }
            Self::EntryTooLarge { entry, size, limit } => write!(
                formatter,
                "拒绝解压：条目 \"{entry}\" 解压后 {size} 字节超过单文件上限 {limit} 字节"
            ),
            Self::ArchiveTooLarge { total, limit } => write!(
                formatter,
                "拒绝解压：解压总大小 {total} 字节超过上限 {limit} 字节"
            ),
            Self::TooManyEntries { count, limit } => {
                write!(formatter, "拒绝解压：压缩包条目数 {count} 超过上限 {limit}")
            }
            Self::EntrySizeMismatch {
                entry,
                declared,
                actual,
            } => write!(
                formatter,
                "解压条目 \"{entry}\" 大小不符：声明 {declared} 字节，实际 {actual} 字节"
            ),
            Self::TargetNotDirectory(path) => {
                write!(formatter, "安装目标已存在但不是目录：{}", path.display())
            }
            Self::StagingMissing(path) => {
                write!(
                    formatter,
                    "staging 目录不存在或不是目录：{}",
                    path.display()
                )
            }
            Self::RollbackFailed { target, message } => write!(
                formatter,
                "安装回滚失败（目标 {}）：{message}；原有版本可能保留在 .bak-* 目录，需要人工恢复",
                target.display()
            ),
            Self::InvalidMapping { entry, reason } => {
                write!(formatter, "解压白名单映射非法（{entry:?}）：{reason}")
            }
            Self::Cancelled => write!(formatter, "解压/安装已取消"),
        }
    }
}

impl std::error::Error for ArchiveError {}

impl ArchiveError {
    pub(super) fn io(path: &Path, error: &std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        }
    }
}

/// 把 zip 条目名转成安全的**相对路径**（拒绝穿越/绝对路径/非法 Windows 名）。
///
/// 规则（宁可误拒，不可放过）：
/// - `\` 与 `/` 都视为分隔符（Windows 语义，防止 `a\..\..\evil`）；
/// - 拒绝 `..`、空路径、NUL、含 `:` 的段（盘符/ADS）、结尾空格/点、Windows 保留设备名；
/// - 忽略 `.` 与空段（`a//b` → `a/b`），但整体为空则拒绝。
pub fn safe_relative_path(entry_name: &str) -> Result<PathBuf, ArchiveError> {
    let reject = |reason: &str| ArchiveError::InvalidEntryName {
        entry: entry_name.to_string(),
        reason: reason.to_string(),
    };
    if entry_name.is_empty() {
        return Err(reject("空名称"));
    }
    if entry_name.contains('\0') {
        return Err(reject("含 NUL 字符"));
    }

    let normalized = entry_name.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(ArchiveError::AbsolutePath {
            entry: entry_name.to_string(),
        });
    }

    let mut path = PathBuf::new();
    let mut components = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(ArchiveError::PathTraversal {
                entry: entry_name.to_string(),
            });
        }
        // 盘符（`C:`）、UNC 段、NTFS 备用数据流（`file:stream`）都含冒号。
        if part.contains(':') {
            return Err(ArchiveError::AbsolutePath {
                entry: entry_name.to_string(),
            });
        }
        if part.ends_with(' ') || part.ends_with('.') {
            return Err(reject("Windows 不允许文件名以空格或点结尾"));
        }
        if is_reserved_device_name(part) {
            return Err(reject("Windows 保留设备名"));
        }
        components.push(part);
    }
    if components.is_empty() {
        return Err(reject("规范化后为空路径"));
    }
    for component in components {
        path.push(component);
    }
    Ok(path)
}

/// Windows 保留设备名（`CON`/`NUL`/`COM1`/`LPT9` 等，大小写不敏感，忽略扩展名）。
fn is_reserved_device_name(part: &str) -> bool {
    // `"CON .txt"`/`"NUL ."` 这类「设备名 + 空格 + 扩展名」的写法在 Win32 上同样命中设备名，
    // 需要在取 stem 后 trim 尾随空格（R40 Minor）。
    let stem = part
        .split('.')
        .next()
        .unwrap_or(part)
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// 白名单匹配用的规范化：正斜杠、小写、去掉 `./` 前缀与结尾斜杠。
fn normalize_for_match(name: &str) -> String {
    let normalized = name.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./").trim_end_matches('/');
    trimmed.to_ascii_lowercase()
}

/// 是否为 zip 的「根目录」条目（`"/"`、`"./"`、`"."`、`"//"` 等）。
///
/// 合法打包工具会用 `"./"` 显式表示根目录；目录条目本身不写盘，允许跳过而不是判定为非法路径
/// （R40 Minor：`safe_relative_path` 仍保持「必须有实际路径段」的严格语义）。
fn is_zip_root_dir_entry(name: &str) -> bool {
    let normalized = name.replace('\\', "/");
    let trimmed = normalized.trim_matches('/');
    trimmed.is_empty()
        || trimmed
            .split('/')
            .all(|part| part.is_empty() || part == ".")
}

/// 从 zip 文件解压到 `destination`（调用方保证是空 staging 目录）。
pub fn extract_zip(
    zip_path: &Path,
    destination: &Path,
    policy: &ExtractPolicy,
) -> Result<ExtractReport, ArchiveError> {
    extract_zip_cancellable(zip_path, destination, policy, None)
}

/// [`extract_zip`] 的可取消版本（生产安装器使用）。
///
/// 取消检查点：每个 zip 条目开始前 + 每个条目内容分块写入时；命中即返回
/// [`ArchiveError::Cancelled`]（已写出的文件留在调用方的 staging 目录，由安装器统一清理）。
pub fn extract_zip_cancellable(
    zip_path: &Path,
    destination: &Path,
    policy: &ExtractPolicy,
    cancel: Option<&CancelToken>,
) -> Result<ExtractReport, ArchiveError> {
    if is_cancelled(cancel) {
        return Err(ArchiveError::Cancelled);
    }
    let file = File::open(zip_path).map_err(|error| ArchiveError::io(zip_path, &error))?;
    extract_zip_reader_cancellable(file, destination, policy, cancel)
}

/// 从任意 `Read + Seek`（文件/内存 Cursor）解压到 `destination`。
///
/// 成功返回报告；失败时可能留下部分文件，由调用方清理整个 staging 目录。
pub fn extract_zip_reader<R: Read + Seek>(
    reader: R,
    destination: &Path,
    policy: &ExtractPolicy,
) -> Result<ExtractReport, ArchiveError> {
    extract_zip_reader_cancellable(reader, destination, policy, None)
}

/// [`extract_zip_reader`] 的可取消版本。
pub fn extract_zip_reader_cancellable<R: Read + Seek>(
    reader: R,
    destination: &Path,
    policy: &ExtractPolicy,
    cancel: Option<&CancelToken>,
) -> Result<ExtractReport, ArchiveError> {
    if is_cancelled(cancel) {
        return Err(ArchiveError::Cancelled);
    }
    let mut archive =
        zip::ZipArchive::new(reader).map_err(|error| ArchiveError::Zip(error.to_string()))?;
    if archive.len() > policy.max_entries {
        return Err(ArchiveError::TooManyEntries {
            count: archive.len(),
            limit: policy.max_entries,
        });
    }

    // R54 映射策略：真实发行包常见「单层包装目录」（如 `flac-1.5.0-win/`、`jdk8u512-b09-jre/`），
    // 映射里的源路径按「包装目录之内」的相对路径书写；先探测公共前缀，提取时自动剥掉，
    // 避免把版本目录名写死进清单（升级资产时只需改版本/URL/SHA）。
    let root_prefix = if policy.is_mapped() && policy.strip_single_root {
        single_root_prefix(&mut archive)
    } else {
        None
    };

    fs::create_dir_all(destination).map_err(|error| ArchiveError::io(destination, &error))?;
    let root = destination
        .canonicalize()
        .map_err(|error| ArchiveError::io(destination, &error))?;

    let mut report = ExtractReport::default();
    let mut matched_mappings = vec![false; policy.mappings.len()];
    for index in 0..archive.len() {
        // 解压阶段取消检查点：每个条目开始前检查一次（已写文件留在 staging，由调用方清理）。
        if is_cancelled(cancel) {
            return Err(ArchiveError::Cancelled);
        }
        // 第一遍只读中央目录元信息：加密/符号链接/目录条目必须在**不触发解压**的情况下识别。
        // zip 9.x 的 `by_index()` 遇到加密条目会直接返回 ZipError，随后 `entry.encrypted()`
        // 永远不可达；`by_index_data()` 不打开数据流，可以安全地先做判定（R40 Minor）。
        let (raw_name, declared, is_dir, is_symlink, encrypted) = {
            let metadata = archive
                .by_index_data(index)
                .map_err(|error| ArchiveError::Zip(error.to_string()))?;
            let raw_name = metadata
                .name()
                .map_err(|error| ArchiveError::Zip(format!("条目名不是合法 UTF-8：{error}")))?
                .into_owned();
            (
                raw_name,
                metadata.size(),
                metadata.is_dir(),
                metadata.is_symlink(),
                metadata.encrypted(),
            )
        };

        // 合法 zip 的根目录条目（`"./"`）不写盘、也不参与路径规范化（R40 Minor）。
        if is_dir && is_zip_root_dir_entry(&raw_name) {
            continue;
        }
        // 安全检查对所有条目都做（包括目录/白名单外条目），先验证再决定是否写。
        let relative = safe_relative_path(&raw_name)?;
        if is_symlink {
            return Err(ArchiveError::SymlinkEntry {
                entry: raw_name.clone(),
            });
        }
        if encrypted {
            return Err(ArchiveError::EncryptedEntry {
                entry: raw_name.clone(),
            });
        }
        if is_dir {
            // 目录条目本身不写文件（父目录会按需创建），只做安全检查。
            continue;
        }

        let canonical_name = relative.to_string_lossy().replace('\\', "/");

        // 决定该条目的落盘路径：映射策略 → 逻辑路径（剥掉单层包装目录）查映射并改名为
        // 目标相对路径；普通白名单策略 → 保持原相对路径。
        let output_name = if policy.is_mapped() {
            let logical_name = strip_single_root_prefix(&canonical_name, root_prefix.as_deref());
            match policy.mapping_for(logical_name) {
                Some((mapping_index, mapping)) => {
                    matched_mappings[mapping_index] = true;
                    safe_relative_path(&mapping.destination)?
                        .to_string_lossy()
                        .replace('\\', "/")
                }
                None => {
                    report.skipped.push(canonical_name);
                    continue;
                }
            }
        } else {
            if !policy.permits(&canonical_name) {
                report.skipped.push(canonical_name);
                continue;
            }
            canonical_name
        };

        if declared > policy.max_file_bytes {
            return Err(ArchiveError::EntryTooLarge {
                entry: output_name,
                size: declared,
                limit: policy.max_file_bytes,
            });
        }
        let total_after = report.bytes.saturating_add(declared);
        if total_after > policy.max_total_bytes {
            return Err(ArchiveError::ArchiveTooLarge {
                total: total_after,
                limit: policy.max_total_bytes,
            });
        }

        let mut entry = archive
            .by_index(index)
            .map_err(|error| ArchiveError::Zip(error.to_string()))?;
        // 中央目录与本地文件头不一致时上面可能漏判，这里再拒绝一次。
        if entry.encrypted() {
            return Err(ArchiveError::EncryptedEntry { entry: raw_name });
        }
        write_entry(&root, &output_name, &mut entry, declared, cancel)?;
        report.bytes = total_after;
        report.extracted.push(output_name);
    }

    if policy.is_mapped() {
        // 白名单里写了但包内不存在的条目（如资产结构变更/离线包裁剪）：由调用方决定是否致命
        // （安装器用 required_files 拒绝安装，许可证文件缺失只记录）。
        report.missing = policy
            .mappings
            .iter()
            .enumerate()
            .filter(|(index, _)| !matched_mappings[*index])
            .map(|(_, mapping)| mapping.source.clone())
            .collect();
    }

    if report.extracted.is_empty() && report.skipped.is_empty() && report.missing.is_empty() {
        return Err(ArchiveError::Zip(
            "压缩包为空（没有可解压文件）".to_string(),
        ));
    }
    Ok(report)
}

pub(super) fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    metadata.is_symlink()
}

/// staging 和版本目录不能是链接或 Windows 目录联接。
pub(super) fn check_directory(path: &Path) -> io::Result<()> {
    let metadata = path.symlink_metadata()?;
    if metadata.is_dir() && !is_link(&metadata) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "依赖目录不是普通目录或指向链接",
        ))
    }
}

/// 各解包器共用的落盘入口。root 是规范化的 staging 根，禁止覆盖或沿链接越界。
pub(super) fn write_entry(
    root: &Path,
    name: &str,
    reader: &mut dyn Read,
    declared: u64,
    cancel: Option<&CancelToken>,
) -> Result<(), ArchiveError> {
    let relative = safe_relative_path(name)?;
    let mut parent = root.to_path_buf();
    for part in relative.parent().unwrap_or(Path::new("")).iter() {
        parent.push(part);
        if let Err(error) = fs::create_dir(&parent)
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(ArchiveError::io(&parent, &error));
        }
        check_directory(&parent).map_err(|error| ArchiveError::io(&parent, &error))?;
        let resolved = parent
            .canonicalize()
            .map_err(|error| ArchiveError::io(&parent, &error))?;
        if !resolved.starts_with(root) {
            return Err(ArchiveError::PathTraversal { entry: name.into() });
        }
    }
    let path = root.join(relative);
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                ArchiveError::DuplicateEntry { entry: name.into() }
            } else {
                ArchiveError::io(&path, &error)
            }
        })?;
    if let Err(error) = copy_entry(reader, &mut output, declared, cancel) {
        drop(output);
        let _ = fs::remove_file(&path);
        return Err(match error {
            CopyError::Io(error) => ArchiveError::io(&path, &error),
            CopyError::TooMuch { actual } => ArchiveError::EntrySizeMismatch {
                entry: name.into(),
                declared,
                actual,
            },
            CopyError::Cancelled => ArchiveError::Cancelled,
        });
    }
    Ok(())
}

/// 探测 zip 的「单层包装目录」前缀（返回 `"flac-1.5.0-win/"` 形式）。
///
/// 仅在**所有文件条目**都在同一个首层目录下时返回前缀；根目录直接放文件（mpv 风格）返回
/// `None`。目录条目与 zip 根目录条目忽略；只是启发式判定，不写盘、不做安全校验。
fn single_root_prefix<R: Read + Seek>(archive: &mut zip::ZipArchive<R>) -> Option<String> {
    let mut prefix: Option<String> = None;
    for index in 0..archive.len() {
        let metadata = archive.by_index_data(index).ok()?;
        let name = metadata.name().ok()?;
        let normalized = name.replace('\\', "/");
        let trimmed = normalized.trim_matches('/');
        if trimmed.is_empty() || name.ends_with('/') || name.ends_with('\\') {
            continue;
        }
        let mut parts = trimmed.split('/');
        let first = parts.next()?;
        if parts.next().is_none() {
            // 顶层直接有文件：不是单层包装目录。
            return None;
        }
        match &prefix {
            Some(existing) if !existing.eq_ignore_ascii_case(first) => return None,
            Some(_) => {}
            None => prefix = Some(first.to_string()),
        }
    }
    prefix.map(|prefix| format!("{prefix}/"))
}

/// 剥掉单层包装目录前缀（大小写不敏感；不匹配时原样返回）。
fn strip_single_root_prefix<'a>(canonical_name: &'a str, prefix: Option<&str>) -> &'a str {
    let Some(prefix) = prefix else {
        return canonical_name;
    };
    if canonical_name.len() > prefix.len()
        && canonical_name
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    {
        &canonical_name[prefix.len()..]
    } else {
        canonical_name
    }
}

/// 解压单个条目的错误（内部）。
enum CopyError {
    Io(std::io::Error),
    TooMuch { actual: u64 },
    Cancelled,
}

/// 按块把条目内容写入文件，并交叉校验 zip 声明的解压大小。
///
/// `cancel` 命中时返回 [`CopyError::Cancelled`]（调用方关句柄、删半成品条目后返回取消）。
fn copy_entry<R: Read + ?Sized>(
    entry: &mut R,
    output: &mut File,
    declared: u64,
    cancel: Option<&CancelToken>,
) -> Result<(), CopyError> {
    let mut buffer = vec![0u8; 128 * 1024];
    let mut written = 0u64;
    loop {
        // 解压分块检查取消（大文件解压时用户不必等整包写完）。
        if is_cancelled(cancel) {
            return Err(CopyError::Cancelled);
        }
        let read = entry.read(&mut buffer).map_err(CopyError::Io)?;
        if read == 0 {
            break;
        }
        written = written.saturating_add(read as u64);
        if written > declared {
            return Err(CopyError::TooMuch { actual: written });
        }
        output.write_all(&buffer[..read]).map_err(CopyError::Io)?;
    }
    if written != declared {
        return Err(CopyError::TooMuch { actual: written });
    }
    Ok(())
}

pub(crate) fn extract_component(
    spec: &super::manifest::ComponentSpec,
    asset: &Path,
    staging: &Path,
    cancel: Option<&CancelToken>,
) -> Result<(), ArchiveError> {
    if spec.id == super::manifest::MKVTOOLNIX_ID {
        return super::mkvtoolnix::extract(spec, asset, staging, cancel);
    }
    let policy = if spec.files.is_empty() {
        ExtractPolicy::all()
    } else {
        ExtractPolicy::from_files(&spec.files)?
    };
    extract_zip_cancellable(asset, staging, &policy, cancel).map(|_| ())
}

fn is_cancelled(cancel: Option<&CancelToken>) -> bool {
    cancel.is_some_and(CancelToken::is_cancelled)
}

/// 解压结果如果是「单层包装目录」（如 Temurin JRE zip 的 `jdk8u512-b09-jre/`），
/// 把它的内容上提到 `directory` 根并删除包装目录，返回是否发生了上提。
///
/// 只在目录里**恰好只有一个子目录且没有其它文件**时触发；mpv 这类「根目录直接放文件」的
/// 包不会误触发。安装器在必需文件检查失败时调用一次（真实发行包常见结构，避免无谓安装失败）。
pub fn flatten_single_root(directory: &Path) -> Result<bool, ArchiveError> {
    let mut entries = Vec::new();
    let read_dir = fs::read_dir(directory).map_err(|error| ArchiveError::io(directory, &error))?;
    for entry in read_dir {
        entries.push(entry.map_err(|error| ArchiveError::io(directory, &error))?);
    }
    if entries.len() != 1 {
        return Ok(false);
    }
    let only = &entries[0];
    let file_type = only
        .file_type()
        .map_err(|error| ArchiveError::io(&only.path(), &error))?;
    if !file_type.is_dir() {
        return Ok(false);
    }
    let wrapper = only.path();
    // 先把包装目录整体改名为同级临时目录，再逐项上提：否则包装目录内若存在**与自身同名**的
    // 子项（如 `jre/JRE/`、`bin/bin/`），`destination == wrapper` 会让 rename 失败，且已移动的
    // 子项停留在半上提状态（R40 Major）。
    let temp = directory.join(format!(".flatten-{}", unique_suffix()));
    if fs::symlink_metadata(&temp).is_ok() {
        return Err(ArchiveError::io(
            &temp,
            &io::Error::new(io::ErrorKind::AlreadyExists, "上提临时目录已存在"),
        ));
    }
    fs::rename(&wrapper, &temp).map_err(|error| ArchiveError::io(&wrapper, &error))?;

    let children: Vec<_> = {
        let read_dir = match fs::read_dir(&temp) {
            Ok(read_dir) => read_dir,
            Err(error) => {
                let _ = fs::rename(&temp, &wrapper);
                return Err(ArchiveError::io(&temp, &error));
            }
        };
        match read_dir.collect::<Result<Vec<_>, _>>() {
            Ok(children) => children,
            Err(error) => {
                let _ = fs::rename(&temp, &wrapper);
                return Err(ArchiveError::io(&temp, &error));
            }
        }
    };
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for child in children {
        let source = temp.join(child.file_name());
        let destination = directory.join(child.file_name());
        if let Err(error) = fs::rename(&source, &destination) {
            // 回滚：已上提的子项放回临时目录，再把临时目录改回包装目录原名。
            for (moved_source, moved_destination) in moved.iter().rev() {
                let _ = fs::rename(moved_destination, moved_source);
            }
            let _ = fs::rename(&temp, &wrapper);
            return Err(ArchiveError::io(&destination, &error));
        }
        moved.push((source, destination));
    }
    // 子项已全部上提：临时目录应为空。删除失败只留下隐藏残留（staging 整体仍会被安装/清理），
    // 不影响必需文件检查。
    let _ = fs::remove_dir(&temp);
    Ok(true)
}

/// 返回 `required` 中在 `root` 下**缺失**的条目（相对路径用 `/` 分隔）。
pub fn missing_required_files(root: &Path, required: &[String]) -> Vec<String> {
    required
        .iter()
        .filter(|relative| {
            let mut path = root.to_path_buf();
            for part in relative.split('/').filter(|part| !part.is_empty()) {
                path.push(part);
            }
            !path.is_file()
        })
        .cloned()
        .collect()
}

/// 计算目录占用字节数（递归，只统计普通文件；链接/无权限项跳过）。
pub fn directory_size_bytes(root: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(root) else {
        return 0;
    };
    if metadata.is_file() {
        return metadata.len();
    }
    if !metadata.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        total = total.saturating_add(directory_size_bytes(&entry.path()));
    }
    total
}

/// staging 目录 → 目标目录的原子安装（含旧版本备份/回滚）。
///
/// 关键点：Windows 上 `rename` **不能**用新目录覆盖已存在的非空目录，所以先
/// `target → target.bak-<唯一后缀>`，再 `staging → target`；第二步失败时把备份换回去。
/// 成功后尽力删除备份（失败不影响安装结果，仅留下 `.bak-*` 供人工清理）。
pub fn install_dir(staging: &Path, target: &Path) -> Result<(), ArchiveError> {
    install_dir_cancellable(staging, target, None)
}

/// [`install_dir`] 的可取消版本（生产安装器使用）。
///
/// 取消检查点（最后一次机会）：**任何 rename 之前**、以及「旧目标已改名为备份、staging 尚未
/// 改名」的窗口内；后者取消时先把备份换回目标再返回 [`ArchiveError::Cancelled`]，
/// 保证磁盘上仍是旧的可用版本（绝不留下「目标目录不存在」的半安装状态）。
pub fn install_dir_cancellable(
    staging: &Path,
    target: &Path,
    cancel: Option<&CancelToken>,
) -> Result<(), ArchiveError> {
    if is_cancelled(cancel) {
        return Err(ArchiveError::Cancelled);
    }
    match fs::symlink_metadata(staging) {
        Ok(metadata) if metadata.is_dir() => {}
        _ => return Err(ArchiveError::StagingMissing(staging.to_path_buf())),
    }
    if let Some(parent) = target.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|error| ArchiveError::io(parent, &error))?;
    }

    match fs::symlink_metadata(target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if is_cancelled(cancel) {
                return Err(ArchiveError::Cancelled);
            }
            fs::rename(staging, target).map_err(|error| ArchiveError::io(target, &error))
        }
        Err(error) => Err(ArchiveError::io(target, &error)),
        Ok(metadata) if !metadata.is_dir() => {
            Err(ArchiveError::TargetNotDirectory(target.to_path_buf()))
        }
        Ok(_) => {
            let file_name = target
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "component".to_string());
            let backup = target.with_file_name(format!("{file_name}.bak-{}", unique_suffix()));
            // staging→目标原子 rename 前的最后检查：取消则旧目标完全不动。
            if is_cancelled(cancel) {
                return Err(ArchiveError::Cancelled);
            }
            fs::rename(target, &backup).map_err(|error| ArchiveError::io(target, &error))?;

            // 旧目标已移到备份、新目录尚未就位的窗口：取消必须回滚（把备份换回目标）。
            if is_cancelled(cancel) {
                return rollback_backup(&backup, target, ArchiveError::Cancelled);
            }
            match fs::rename(staging, target) {
                Ok(()) => {
                    // 备份删除失败不算安装失败：新版本已就位，残留目录可人工清理。
                    let _ = fs::remove_dir_all(&backup);
                    Ok(())
                }
                Err(rename_error) => {
                    rollback_backup(&backup, target, ArchiveError::io(target, &rename_error))
                }
            }
        }
    }
}

/// 把安装备份换回目标目录（rename 失败/取消时回滚；二次失败给出可人工恢复的明确错误）。
fn rollback_backup(
    backup: &Path,
    target: &Path,
    original: ArchiveError,
) -> Result<(), ArchiveError> {
    match fs::rename(backup, target) {
        Ok(()) => Err(original),
        Err(restore_error) => Err(ArchiveError::RollbackFailed {
            target: target.to_path_buf(),
            message: format!(
                "{}；恢复旧目录失败：{restore_error}；原有版本在 {}",
                original,
                backup.display()
            ),
        }),
    }
}

/// 删除目录（或文件）如果存在；不存在视为成功。
pub fn remove_path_if_exists(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
    }
}

/// 创建（或清空）一个 staging 目录。
pub fn fresh_directory(path: &Path) -> Result<(), ArchiveError> {
    remove_path_if_exists(path).map_err(|error| ArchiveError::io(path, &error))?;
    fs::create_dir_all(path).map_err(|error| ArchiveError::io(path, &error))
}

// ----------------------------------------------------------------------
// 测试辅助：在内存里构造 zip（仅 `cfg(test)`）
// ----------------------------------------------------------------------

/// 构造一个内存 zip（Stored，无压缩；测试用）。
#[cfg(test)]
pub(crate) fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o644);
    for (name, data) in entries {
        if name.ends_with('/') {
            writer
                .add_directory(*name, options)
                .expect("写入测试 zip 目录失败");
        } else {
            writer
                .start_file(*name, options)
                .expect("写入测试 zip 文件失败");
            writer.write_all(data).expect("写入测试 zip 内容失败");
        }
    }
    writer.finish().expect("结束测试 zip 失败").into_inner()
}

/// 构造带符号链接条目的内存 zip（测试用；链接目标写入条目内容）。
#[cfg(test)]
pub(crate) fn zip_bytes_with_symlink(entries: &[(&str, &[u8])], links: &[(&str, &str)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o644);
    for (name, data) in entries {
        if name.ends_with('/') {
            writer
                .add_directory(*name, options)
                .expect("写入测试 zip 目录失败");
        } else {
            writer
                .start_file(*name, options)
                .expect("写入测试 zip 文件失败");
            writer.write_all(data).expect("写入测试 zip 内容失败");
        }
    }
    for (name, target) in links {
        writer
            .add_symlink(*name, *target, options)
            .expect("写入测试 zip 符号链接失败");
    }
    writer.finish().expect("结束测试 zip 失败").into_inner()
}

/// 构造「声明加密」的内存 zip（测试用：只置通用标志位 bit0，不真正加密数据）。
///
/// zip 9.x 的 `by_index()` 遇到加密条目会直接报错，因此 `extract_zip_reader` 必须先用
/// `by_index_data()` 读取中央目录标志位才能稳定给出 [`ArchiveError::EncryptedEntry`]。
#[cfg(test)]
pub(crate) fn zip_bytes_with_encrypted_flag(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut bytes = zip_bytes(entries);
    patch_zip_flags(&mut bytes, b"PK\x03\x04", 6);
    patch_zip_flags(&mut bytes, b"PK\x01\x02", 8);
    bytes
}

/// 把 zip 里所有 `signature` 记录通用标志位的 bit0（加密位）置 1（仅测试构造用）。
#[cfg(test)]
fn patch_zip_flags(bytes: &mut [u8], signature: &[u8; 4], flags_offset: usize) {
    let mut index = 0;
    while index + flags_offset + 2 <= bytes.len() {
        if &bytes[index..index + 4] == signature {
            let flags =
                u16::from_le_bytes([bytes[index + flags_offset], bytes[index + flags_offset + 1]]);
            bytes[index + flags_offset..index + flags_offset + 2]
                .copy_from_slice(&(flags | 0x0001).to_le_bytes());
        }
        index += 1;
    }
}

/// 把第一条中央目录记录的「解压后大小」改小（模拟 zip bomb 声明长度与实际不符）。
#[cfg(test)]
pub(crate) fn zip_bytes_with_understated_central_size(
    entries: &[(&str, &[u8])],
    declared: u32,
) -> Vec<u8> {
    let mut bytes = zip_bytes(entries);
    let signature = b"PK\x01\x02";
    let mut index = 0;
    while index + 28 <= bytes.len() {
        if &bytes[index..index + 4] == signature {
            // 中央目录：解压后大小位于 +24..+28。
            bytes[index + 24..index + 28].copy_from_slice(&declared.to_le_bytes());
            break;
        }
        index += 1;
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    fn extract_into(
        root: &TempDir,
        zip: &[u8],
        policy: &ExtractPolicy,
    ) -> (PathBuf, Result<ExtractReport, ArchiveError>) {
        let destination = root.path().join("staging");
        let result = extract_zip_reader(std::io::Cursor::new(zip.to_vec()), &destination, policy);
        (destination, result)
    }

    #[test]
    fn safe_relative_path_normalizes_and_rejects_dangerous_names() {
        assert_eq!(
            safe_relative_path("dir/file.txt").unwrap(),
            PathBuf::from("dir").join("file.txt")
        );
        // 反斜杠按 Windows 分隔符处理。
        assert_eq!(
            safe_relative_path(r"dir\sub\file.dll").unwrap(),
            PathBuf::from("dir").join("sub").join("file.dll")
        );
        // `.`/空段折叠。
        assert_eq!(
            safe_relative_path("./a//b/./c").unwrap(),
            PathBuf::from("a").join("b").join("c")
        );

        for dangerous in [
            "../evil.txt",
            "dir/../../evil.txt",
            "dir/..",
            "..",
            r"dir\..\..\evil.txt",
        ] {
            assert!(
                matches!(
                    safe_relative_path(dangerous),
                    Err(ArchiveError::PathTraversal { .. })
                ),
                "{dangerous}"
            );
        }
        for absolute in [
            "/etc/passwd",
            "C:/Windows/system32",
            "C:",
            r"\\server\share\x",
        ] {
            assert!(
                matches!(
                    safe_relative_path(absolute),
                    Err(ArchiveError::AbsolutePath { .. })
                ),
                "{absolute}"
            );
        }
        for invalid in [
            "",
            "./",
            "  ",
            "dir/file:stream",
            "file.txt.",
            "trailing ",
            "NUL",
            "con.txt",
        ] {
            assert!(safe_relative_path(invalid).is_err(), "{invalid:?} 应被拒绝");
        }
        assert!(safe_relative_path("a\0b").is_err());
    }

    #[test]
    fn extract_all_files_successfully_and_reports_bytes() {
        let root = TempDir::new("zip-extract-all");
        let zip = zip_bytes(&[
            ("mpv.exe", b"exe-bytes"),
            ("libbluray-j2se-1.5.1.jar", b"jar"),
            ("doc/readme.txt", b"hello"),
            ("empty/", b""),
        ]);
        let (destination, result) = extract_into(&root, &zip, &ExtractPolicy::all());
        let report = result.unwrap();
        assert_eq!(
            report.bytes,
            (b"exe-bytes".len() + b"jar".len() + b"hello".len()) as u64
        );
        assert!(destination.join("mpv.exe").is_file());
        assert_eq!(fs::read(destination.join("mpv.exe")).unwrap(), b"exe-bytes");
        assert!(destination.join("doc/readme.txt").is_file());
        assert!(report.skipped.is_empty());
        assert!(!destination.join("empty").exists(), "空目录条目不需要落地");
    }

    #[test]
    fn extract_policy_exact_only_writes_whitelist() {
        let root = TempDir::new("zip-extract-whitelist");
        let zip = zip_bytes(&[
            ("mpv.exe", b"exe"),
            ("libbluray-j2se-1.5.1.jar", b"keep-j2se"),
            ("libbluray-awt-j2se-1.5.1.jar", b"keep-awt"),
            ("unrelated.dll", b"skip"),
        ]);
        let policy =
            ExtractPolicy::exact(["libbluray-j2se-1.5.1.jar", "libbluray-awt-j2se-1.5.1.jar"]);
        let (destination, result) = extract_into(&root, &zip, &policy);
        let report = result.unwrap();
        assert_eq!(report.extracted.len(), 2);
        assert_eq!(report.skipped.len(), 2);
        assert!(destination.join("libbluray-j2se-1.5.1.jar").is_file());
        assert!(!destination.join("mpv.exe").exists());
        assert!(!destination.join("unrelated.dll").exists());
    }

    #[test]
    fn extract_policy_dir_prefix_and_case_insensitive_matching() {
        let policy = ExtractPolicy::default().with_dir("FONTS/").with_dir("docs");
        assert!(policy.permits("fonts/a.ttf"));
        assert!(policy.permits("Fonts/sub/b.ttf"));
        assert!(policy.permits("docs/readme.txt"));
        assert!(!policy.permits("font/a.ttf"), "不能前缀误匹配相邻目录");
        assert!(ExtractPolicy::all().permits("anything"));
        assert!(ExtractPolicy::exact(["A.jar"]).permits("a.jar"));
        assert!(!ExtractPolicy::exact(["A.jar"]).permits("a.jar.bak"));
    }

    #[test]
    fn extract_policy_from_files_parses_subpath_mappings_and_plain_entries() {
        let policy = ExtractPolicy::from_files(&[
            "Win64/flac.exe=>flac.exe".to_string(),
            "Win64/libFLAC.dll=>libFLAC.dll".to_string(),
            "COPYING.GPL".to_string(),
        ])
        .unwrap();
        assert!(policy.is_mapped());
        assert_eq!(policy.mappings().len(), 3);
        assert_eq!(policy.mappings()[0].source, "win64/flac.exe");
        assert_eq!(policy.mappings()[0].destination, "flac.exe");
        // 不含 `=>` 的条目视为「原名 → 原名」。
        assert_eq!(policy.mappings()[2].source, "copying.gpl");
        assert_eq!(policy.mappings()[2].destination, "COPYING.GPL");

        // 全部不含 `=>` 时保持 R34 的精确白名单语义。
        let exact = ExtractPolicy::from_files(&["a.jar".to_string()]).unwrap();
        assert!(!exact.is_mapped());
        assert!(exact.permits("a.jar"));

        for bad in ["=>x", "a=>", "a=>../evil", "a=>C:/evil", "  =>  "] {
            let error = ExtractPolicy::from_files(&[bad.to_string()]).unwrap_err();
            assert!(
                matches!(error, ArchiveError::InvalidMapping { .. }),
                "{bad} -> {error}"
            );
        }
    }

    #[test]
    fn extract_mapped_policy_strips_single_wrapper_root_and_renames_subpaths() {
        let root = TempDir::new("zip-extract-mapped");
        let zip = zip_bytes(&[
            ("flac-1.5.0-win/", b""),
            ("flac-1.5.0-win/Win32/flac.exe", b"win32-should-skip"),
            ("flac-1.5.0-win/Win64/flac.exe", b"flac64"),
            ("flac-1.5.0-win/Win64/metaflac.exe", b"meta64"),
            ("flac-1.5.0-win/Win64/libFLAC.dll", b"libflac"),
            ("flac-1.5.0-win/Win64/libFLAC++.dll", b"skip-cxx"),
            ("flac-1.5.0-win/COPYING.GPL", b"gpl-text"),
            ("flac-1.5.0-win/manuals/flac.html", b"skip-manual"),
        ]);
        let policy = ExtractPolicy::from_files(&[
            "Win64/flac.exe=>flac.exe".to_string(),
            "Win64/metaflac.exe=>metaflac.exe".to_string(),
            "Win64/libFLAC.dll=>libFLAC.dll".to_string(),
            "COPYING.GPL=>COPYING.GPL".to_string(),
        ])
        .unwrap();
        let (destination, result) = extract_into(&root, &zip, &policy);
        let report = result.unwrap();

        assert_eq!(fs::read(destination.join("flac.exe")).unwrap(), b"flac64");
        assert_eq!(
            fs::read(destination.join("metaflac.exe")).unwrap(),
            b"meta64"
        );
        assert_eq!(
            fs::read(destination.join("libFLAC.dll")).unwrap(),
            b"libflac"
        );
        assert_eq!(
            fs::read(destination.join("COPYING.GPL")).unwrap(),
            b"gpl-text"
        );
        // 白名单外的 Win32/无关 DLL/文档全部跳过，也没有把包装目录原样落地。
        assert!(!destination.join("Win64").exists());
        assert!(!destination.join("flac-1.5.0-win").exists());
        assert!(!destination.join("libFLAC++.dll").exists());
        assert!(report.missing.is_empty(), "{:?}", report.missing);
        let mut extracted = report.extracted.clone();
        extracted.sort();
        assert_eq!(
            extracted,
            vec![
                "COPYING.GPL".to_string(),
                "flac.exe".to_string(),
                "libFLAC.dll".to_string(),
                "metaflac.exe".to_string(),
            ]
        );
        assert_eq!(report.skipped.len(), 3);
    }

    #[test]
    fn extract_mapped_policy_reports_missing_sources_and_keeps_traversal_guard() {
        let root = TempDir::new("zip-extract-mapped-missing");
        let zip = zip_bytes(&[("pkg/Win64/flac.exe", b"flac")]);
        let policy = ExtractPolicy::from_files(&[
            "Win64/flac.exe=>flac.exe".to_string(),
            "Win64/libFLAC.dll=>libFLAC.dll".to_string(),
        ])
        .unwrap();
        let (destination, result) = extract_into(&root, &zip, &policy);
        let report = result.unwrap();
        assert!(destination.join("flac.exe").is_file());
        assert!(!destination.join("libFLAC.dll").exists());
        assert_eq!(report.missing, vec!["win64/libflac.dll".to_string()]);

        // 路径穿越条目即使没有命中映射也必须先被安全校验拒绝。
        let evil_zip = zip_bytes(&[("pkg/../evil.txt", b"pwn")]);
        let error = extract_zip_reader(
            std::io::Cursor::new(evil_zip),
            &root.path().join("staging2"),
            &policy,
        )
        .unwrap_err();
        assert!(matches!(error, ArchiveError::PathTraversal { .. }));
    }

    #[test]
    fn extract_rejects_path_traversal_and_writes_nothing_outside() {
        let root = TempDir::new("zip-traversal");
        let zip = zip_bytes(&[("ok.txt", b"ok"), ("../evil.txt", b"pwned")]);
        let (destination, result) = extract_into(&root, &zip, &ExtractPolicy::all());
        assert!(matches!(
            result.unwrap_err(),
            ArchiveError::PathTraversal { .. }
        ));
        assert!(
            !root.path().join("evil.txt").exists(),
            "不得写到 staging 之外"
        );
        assert!(!destination.join("evil.txt").exists());
    }

    #[test]
    fn extract_rejects_absolute_path_entries() {
        let root = TempDir::new("zip-absolute");
        let zip = zip_bytes(&[("/tmp/evil.txt", b"pwned")]);
        let (_destination, result) = extract_into(&root, &zip, &ExtractPolicy::all());
        assert!(matches!(
            result.unwrap_err(),
            ArchiveError::AbsolutePath { .. }
        ));
    }

    #[test]
    fn extract_rejects_symlink_entries() {
        let root = TempDir::new("zip-symlink");
        let zip = zip_bytes_with_symlink(
            &[("data.txt", b"data")],
            &[("../link", r"C:\Windows\system32")],
        );
        let (_destination, result) = extract_into(&root, &zip, &ExtractPolicy::all());
        assert!(matches!(
            result.unwrap_err(),
            ArchiveError::SymlinkEntry { .. } | ArchiveError::PathTraversal { .. }
        ));
    }

    #[test]
    fn extract_rejects_symlink_even_with_benign_name() {
        let root = TempDir::new("zip-symlink-benign");
        // 名字本身安全（不穿越），但条目类型是符号链接：必须拒绝（解压后可能指向任意位置）。
        let zip = zip_bytes_with_symlink(
            &[("data.txt", b"data")],
            &[("link.dll", r"C:\Windows\system32\evil.dll")],
        );
        let (destination, result) = extract_into(&root, &zip, &ExtractPolicy::all());
        assert!(matches!(
            result.unwrap_err(),
            ArchiveError::SymlinkEntry { .. }
        ));
        assert!(!destination.join("link.dll").exists());
    }

    #[test]
    fn extract_allows_zip_root_directory_entry() {
        let root = TempDir::new("zip-root-dir-entry");
        // 部分打包工具会显式写 `"./"` 根目录条目：必须跳过而不是判成非法路径。
        let zip = zip_bytes(&[("./", b""), ("app.exe", b"ok")]);
        let (destination, result) = extract_into(&root, &zip, &ExtractPolicy::all());
        let report = result.unwrap();
        assert_eq!(report.extracted, vec!["app.exe".to_string()]);
        assert_eq!(fs::read(destination.join("app.exe")).unwrap(), b"ok");
        // 非目录条目名为 `"./"` 仍然拒绝（safe_relative_path 语义不变）。
        assert!(matches!(
            safe_relative_path("./"),
            Err(ArchiveError::InvalidEntryName { .. })
        ));
    }

    #[test]
    fn extract_rejects_encrypted_entries_before_decompressing() {
        let root = TempDir::new("zip-encrypted");
        let zip = zip_bytes_with_encrypted_flag(&[("secret.exe", b"payload")]);
        let (destination, result) = extract_into(&root, &zip, &ExtractPolicy::all());
        assert!(matches!(
            result.unwrap_err(),
            ArchiveError::EncryptedEntry { .. }
        ));
        assert!(!destination.join("secret.exe").exists());
    }

    #[test]
    fn safe_relative_path_rejects_device_name_with_trailing_space_stem() {
        for dangerous in ["CON .txt", "nul .", "COM1 .dll", "LPT9 ."] {
            assert!(
                matches!(
                    safe_relative_path(dangerous),
                    Err(ArchiveError::InvalidEntryName { .. })
                ),
                "{dangerous}"
            );
        }
        // 普通文件名不受影响。
        assert!(safe_relative_path("console.txt").is_ok());
    }

    #[test]
    fn extract_detects_understated_entry_size_as_zip_bomb() {
        let root = TempDir::new("zip-bomb-lie");
        // 中央目录声明解压后 1 字节，实际内容 1024 字节：流式写入超过声明值必须报错。
        let zip = zip_bytes_with_understated_central_size(&[("bomb.bin", &[7u8; 1024])], 1);
        let (destination, result) = extract_into(&root, &zip, &ExtractPolicy::all());
        // zip 9.x 的读取器可能先于我们自己的 `written > declared` 检查报 IO 错误；
        // 无论走哪条路径都必须失败且不留下超限文件。
        match result.unwrap_err() {
            ArchiveError::EntrySizeMismatch {
                declared, actual, ..
            } => {
                assert_eq!(declared, 1);
                assert!(actual > declared, "{actual}");
            }
            ArchiveError::Io { message, .. } => {
                assert!(
                    message.contains("declared") || message.contains("larger"),
                    "意外 IO 错误：{message}"
                );
            }
            other => panic!("期望 EntrySizeMismatch/Io，实际 {other:?}"),
        }
        assert!(!destination.join("bomb.bin").exists(), "损坏条目不能留下");
    }

    #[test]
    fn extract_enforces_single_file_and_total_size_limits() {
        let root = TempDir::new("zip-size-limits");
        let zip = zip_bytes(&[("big.bin", &vec![0u8; 1024])]);

        let mut policy = ExtractPolicy::all();
        policy.max_file_bytes = 512;
        let (_destination, result) = extract_into(&root, &zip, &policy);
        assert!(matches!(
            result.unwrap_err(),
            ArchiveError::EntryTooLarge { .. }
        ));

        let mut policy = ExtractPolicy::all();
        policy.max_total_bytes = 100;
        let (_destination, result) = extract_into(&root, &zip, &policy);
        assert!(matches!(
            result.unwrap_err(),
            ArchiveError::ArchiveTooLarge { .. }
        ));

        let mut policy = ExtractPolicy::all();
        policy.max_entries = 0;
        let (_destination, result) = extract_into(&root, &zip, &policy);
        assert!(matches!(
            result.unwrap_err(),
            ArchiveError::TooManyEntries { .. }
        ));
    }

    #[test]
    fn extract_allows_sizes_exactly_at_limits() {
        let root = TempDir::new("zip-size-boundary");
        let zip = zip_bytes(&[("a.bin", &[1u8; 100]), ("b.bin", &[2u8; 50])]);
        // 每次解压用独立目标目录（staging 由调用方保证为空）。
        let extract_case =
            |name: &str, policy: &ExtractPolicy| -> Result<ExtractReport, ArchiveError> {
                let destination = root.path().join(name);
                extract_zip_reader(std::io::Cursor::new(zip.clone()), &destination, policy)
            };
        let mut policy = ExtractPolicy::all();
        policy.max_file_bytes = 100; // 恰好等于最大文件
        policy.max_total_bytes = 150; // 恰好等于总和
        policy.max_entries = 2; // 恰好等于条目数
        assert_eq!(
            extract_case("ok", &policy).unwrap().bytes,
            150,
            "恰好等于上限必须允许"
        );

        // 少 1 字节就超限。
        policy.max_total_bytes = 149;
        assert!(matches!(
            extract_case("total-over", &policy).unwrap_err(),
            ArchiveError::ArchiveTooLarge { .. }
        ));
        policy.max_total_bytes = 150;
        policy.max_file_bytes = 99;
        assert!(matches!(
            extract_case("file-over", &policy).unwrap_err(),
            ArchiveError::EntryTooLarge { .. }
        ));
        policy.max_file_bytes = 100;
        policy.max_entries = 1;
        assert!(matches!(
            extract_case("entries-over", &policy).unwrap_err(),
            ArchiveError::TooManyEntries { .. }
        ));
    }

    #[test]
    fn extract_ignores_non_zip_bytes() {
        let root = TempDir::new("zip-garbage");
        let (_destination, result) =
            extract_into(&root, b"definitely not a zip", &ExtractPolicy::all());
        assert!(matches!(result.unwrap_err(), ArchiveError::Zip(_)));
    }

    #[test]
    fn empty_zip_is_rejected() {
        let root = TempDir::new("zip-empty");
        let zip = zip_bytes(&[("emptydir/", b"")]);
        let (_destination, result) = extract_into(&root, &zip, &ExtractPolicy::all());
        assert!(matches!(result.unwrap_err(), ArchiveError::Zip(_)));
    }

    #[test]
    fn flatten_single_root_hoists_wrapper_directory() {
        let root = TempDir::new("flatten-root");
        let staging = root.mkdir("staging");
        fs::create_dir_all(staging.join("jdk8u512-b09-jre/bin/server")).unwrap();
        fs::write(staging.join("jdk8u512-b09-jre/bin/java.exe"), b"java").unwrap();
        fs::write(staging.join("jdk8u512-b09-jre/bin/server/jvm.dll"), b"jvm").unwrap();

        assert!(flatten_single_root(&staging).unwrap());
        assert!(staging.join("bin/java.exe").is_file());
        assert!(staging.join("bin/server/jvm.dll").is_file());
        assert!(!staging.join("jdk8u512-b09-jre").exists());

        // 多个根条目：不触发（mpv 这类包不能误上提）。
        let mixed = root.mkdir("mixed");
        fs::create_dir_all(mixed.join("dir")).unwrap();
        fs::write(mixed.join("file.txt"), b"x").unwrap();
        assert!(!flatten_single_root(&mixed).unwrap());
        assert!(mixed.join("dir").is_dir());

        // 单文件 / 空目录：不触发。
        let single_file = root.mkdir("single-file");
        fs::write(single_file.join("a.txt"), b"x").unwrap();
        assert!(!flatten_single_root(&single_file).unwrap());
        let empty = root.mkdir("empty-dir");
        assert!(!flatten_single_root(&empty).unwrap());
    }

    #[test]
    fn flatten_single_root_handles_same_named_nested_directory() {
        let root = TempDir::new("flatten-same-name");
        // 包装目录 `jre` 里还有同名子目录 `jre`（Windows 大小写不敏感也无冲突）：
        // 先整体改名到临时目录再上提，不能出现 destination == wrapper 的 rename 失败。
        let staging = root.mkdir("staging");
        fs::create_dir_all(staging.join("jre/jre/bin/server")).unwrap();
        fs::write(staging.join("jre/jre/bin/server/jvm.dll"), b"jvm").unwrap();
        fs::write(staging.join("jre/release"), b"JAVA_VERSION=1.8.0_512").unwrap();

        assert!(flatten_single_root(&staging).unwrap());
        assert!(staging.join("jre/bin/server/jvm.dll").is_file());
        assert!(staging.join("release").is_file());
        // 不应残留任何 `.flatten-*` 临时目录。
        let leftovers: Vec<String> = fs::read_dir(&staging)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".flatten-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn missing_required_files_reports_relative_paths() {
        let root = TempDir::new("zip-required");
        let directory = root.mkdir("deps/mpv");
        root.write("deps/mpv/mpv.exe", b"stub");
        fs::create_dir_all(directory.join("bin/server")).unwrap();
        fs::write(directory.join("bin/server/jvm.dll"), b"dll").unwrap();

        let missing = missing_required_files(
            &directory,
            &[
                "mpv.exe".to_string(),
                "bin/server/jvm.dll".to_string(),
                "nope.txt".to_string(),
            ],
        );
        assert_eq!(missing, vec!["nope.txt".to_string()]);
    }

    #[test]
    fn directory_size_bytes_sums_regular_files_recursively() {
        let root = TempDir::new("dir-size");
        root.write("d/a.bin", &[1u8; 10]);
        root.write("d/sub/b.bin", &[2u8; 5]);
        assert_eq!(directory_size_bytes(&root.path().join("d")), 15);
        assert_eq!(directory_size_bytes(&root.path().join("nope")), 0);
    }

    #[test]
    fn install_dir_moves_staging_into_new_target() {
        let root = TempDir::new("install-new-target");
        let staging = root.mkdir("staging/new");
        fs::write(staging.join("mpv.exe"), b"new").unwrap();
        let target = root.path().join("deps/mpv/0.42.0");

        install_dir(&staging, &target).unwrap();
        assert!(!staging.exists(), "staging 应被移动");
        assert_eq!(fs::read(target.join("mpv.exe")).unwrap(), b"new");
    }

    #[test]
    fn install_dir_replaces_existing_target_and_cleans_backup() {
        let root = TempDir::new("install-replace");
        let target = root.mkdir("deps/mpv/0.42.0");
        fs::write(target.join("mpv.exe"), b"old").unwrap();
        let staging = root.mkdir("staging/new");
        fs::write(staging.join("mpv.exe"), b"new").unwrap();

        install_dir(&staging, &target).unwrap();
        assert_eq!(fs::read(target.join("mpv.exe")).unwrap(), b"new");
        // 备份目录应尽力清理（不残留 .bak-*）。
        let leftovers: Vec<String> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn install_dir_rolls_back_when_staging_is_missing() {
        let root = TempDir::new("install-rollback");
        let target = root.mkdir("deps/mpv/0.42.0");
        fs::write(target.join("mpv.exe"), b"old").unwrap();
        let missing_staging = root.path().join("staging/does-not-exist");

        let error = install_dir(&missing_staging, &target).unwrap_err();
        assert!(matches!(error, ArchiveError::StagingMissing(_)));
        // 旧目标必须原样保留。
        assert_eq!(fs::read(target.join("mpv.exe")).unwrap(), b"old");
    }

    #[test]
    fn install_dir_rolls_back_when_final_rename_fails() {
        let root = TempDir::new("install-rollback-real");
        let target = root.mkdir("deps/pkg/1.0");
        fs::write(target.join("old.txt"), b"old").unwrap();
        // 把 staging 放进 target 内部：target→backup 改名后 staging 路径失效，
        // 第二次 rename(staging→target) 必然失败，真正覆盖回滚分支（R40 补测）。
        let staging = target.join("incoming-staging");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("new.txt"), b"new").unwrap();

        let error = install_dir(&staging, &target).unwrap_err();
        assert!(matches!(error, ArchiveError::Io { .. }), "{error:?}");
        // 旧目录必须被恢复，且带着原来的 staging 内容（未产生半新半旧目录）。
        assert_eq!(fs::read(target.join("old.txt")).unwrap(), b"old");
        assert!(target.join("incoming-staging/new.txt").is_file());
        let leftovers: Vec<String> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".bak-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "回滚成功后不应残留备份: {leftovers:?}"
        );
    }

    #[test]
    fn install_dir_rejects_file_target_and_missing_staging() {
        let root = TempDir::new("install-bad-target");
        let target_file = root.write("deps/mpv/0.42.0", b"i-am-a-file");
        let staging = root.mkdir("staging/new");
        fs::write(staging.join("mpv.exe"), b"new").unwrap();
        let error = install_dir(&staging, &target_file).unwrap_err();
        assert!(matches!(error, ArchiveError::TargetNotDirectory(_)));
        // 原文件不受影响。
        assert_eq!(fs::read(&target_file).unwrap(), b"i-am-a-file");
    }

    #[test]
    fn install_dir_cancellable_before_rename_keeps_existing_target_intact() {
        let root = TempDir::new("install-cancel-rename");
        let target = root.mkdir("deps/mpv/0.42.0");
        fs::write(target.join("mpv.exe"), b"old").unwrap();
        let staging = root.mkdir("staging/new");
        fs::write(staging.join("mpv.exe"), b"new").unwrap();
        let cancel = CancelToken::new();

        // 取消发生在任何 rename 之前：旧目标完全不动。
        assert!(cancel.cancel());
        let error = install_dir_cancellable(&staging, &target, Some(&cancel)).unwrap_err();
        assert!(matches!(error, ArchiveError::Cancelled), "{error:?}");
        assert_eq!(fs::read(target.join("mpv.exe")).unwrap(), b"old");
        assert!(
            staging.join("mpv.exe").is_file(),
            "取消时 staging 保持原样（由调用方清理）"
        );
        // 不得残留备份目录。
        let leftovers: Vec<String> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        // 新目标尚不存在时同样在 rename 前取消。
        let fresh_target = root.path().join("deps/mpv/0.43.0");
        let staging2 = root.mkdir("staging/new2");
        fs::write(staging2.join("mpv.exe"), b"new").unwrap();
        let error = install_dir_cancellable(&staging2, &fresh_target, Some(&cancel)).unwrap_err();
        assert!(matches!(error, ArchiveError::Cancelled), "{error:?}");
        assert!(!fresh_target.exists());
    }

    #[test]
    fn extract_zip_cancellable_returns_cancelled_before_writing_files() {
        let root = TempDir::new("extract-cancel");
        let zip = zip_bytes(&[("a.txt", b"a"), ("b.txt", b"b")]);
        let zip_path = root.write("pkg.zip", &zip);
        let destination = root.path().join("staging");
        let cancel = CancelToken::new();

        assert!(cancel.cancel());
        let error = extract_zip_cancellable(
            &zip_path,
            &destination,
            &ExtractPolicy::all(),
            Some(&cancel),
        )
        .unwrap_err();
        assert!(matches!(error, ArchiveError::Cancelled), "{error:?}");
        assert!(
            !destination.exists(),
            "取消检查在创建 staging 之前，不应写出任何文件"
        );

        // 未取消时（None）行为不变。
        let report = extract_zip_cancellable(
            &zip_path,
            &destination,
            &ExtractPolicy::all(),
            Some(&CancelToken::new()),
        )
        .unwrap();
        assert_eq!(report.extracted.len(), 2);
    }

    #[test]
    fn remove_path_if_exists_handles_files_dirs_and_missing() {
        let root = TempDir::new("remove-path");
        let directory = root.mkdir("d");
        root.write("f.txt", b"x");
        remove_path_if_exists(&directory).unwrap();
        remove_path_if_exists(&root.path().join("f.txt")).unwrap();
        remove_path_if_exists(&root.path().join("nope")).unwrap();
        assert!(!directory.exists());
        assert!(!root.path().join("f.txt").exists());
    }

    #[test]
    fn fresh_directory_clears_previous_content() {
        let root = TempDir::new("fresh-dir");
        let directory = root.mkdir("staging");
        fs::write(directory.join("old.txt"), b"old").unwrap();
        fresh_directory(&directory).unwrap();
        assert!(directory.is_dir());
        assert!(fs::read_dir(&directory).unwrap().next().is_none());
    }
}
