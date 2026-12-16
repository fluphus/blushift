//! 全局运行日志（R116）：内存环形缓冲（≤2000 条）+ 持久化 JSONL。
//!
//! 设计目标（见 `docs/COMMAND-CONTRACT.md`）：
//! - **非致命**：日志目录定位/创建/写入失败只降级为内存日志，并把原因记在
//!   [`LogsStatus::warning`] 里由 `logs_tail` 返回给 UI；绝不阻断启动/命令。
//! - **有界**：内存最多 [`MAX_ENTRIES`] 条（FIFO 淘汰）；单文件最多 [`MAX_FILE_BYTES`]
//!   （5 MiB），按天分文件 `blushift-YYYYMMDD.jsonl`，滚动保留 [`MAX_ROLLED_FILES`] 个
//!   `blushift-YYYYMMDD.<n>.jsonl`（同日超限时把当前文件轮转为 `.1`，其余顺延，最旧删除）。
//! - **可测试**：时钟（[`NowFn`]）与目录（[`LoggerConfig::dir`]）均可注入；测试不发网络、
//!   不访问光驱、不写真实用户目录（全局 logger 在 `cfg(test)` 下强制内存模式）。
//! - **脱敏**：Authorization / token / cookie / KEYDB 行 / Discogs token / 用户家目录等
//!   在写入内存与磁盘前统一清洗（宁多勿漏；日志本身不应包含密钥/歌词/CD-TEXT 正文）。
//! - **线程安全**：单 `Mutex` 保护环形缓冲与写入状态；中毒锁按「恢复继续」处理，日志不能
//!   把进程拖垮。
//!
//! 时间戳统一为 UTC ISO-8601（`YYYY-MM-DDTHH:MM:SSZ`），文件名取其日期部分；这样不引入
//! 时区/chrono 依赖，单测可完全确定。
//!
//! 路径布局：
//! - 用户态：`%LOCALAPPDATA%\Blushift\logs`；
//! - 便携回退：`<exe>\data\logs`（无法定位/创建用户目录时自动尝试，仍失败则仅内存日志）。
//!
//! 单测完全离线：只使用 [`LoggerConfig::for_test`] 注入的临时目录 + 固定时钟。

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::deps::env::ProbeEnv;
use crate::deps::manifest::{system_time_to_iso8601, unique_suffix};

/// 内存环形缓冲上限（条）。
pub const MAX_ENTRIES: usize = 2000;
/// 单个 JSONL 文件上限（5 MiB）；超过后滚动。
pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// 同日滚动文件保留个数（不含当前文件）。
pub const MAX_ROLLED_FILES: usize = 3;
/// `logs_tail` 未传 limit 时的默认条数。
pub const DEFAULT_TAIL_LIMIT: usize = 200;
/// `logs_tail` 单次最多返回条数（契约上限 500）。
pub const MAX_TAIL_LIMIT: usize = 500;

/// 单条 message/context 的字符上限（防超长日志把环形缓冲/文件撑爆）。
const MAX_FIELD_CHARS: usize = 4000;
/// target 字段上限。
const MAX_TARGET_CHARS: usize = 64;
/// 导出路径长度上限（Windows 扩展路径上限内留余量）。
const MAX_EXPORT_PATH_BYTES: usize = 32_000;

const LOG_FILE_PREFIX: &str = "blushift-";
const LOG_FILE_SUFFIX: &str = ".jsonl";

/* ─── 错误码（`[LOG_*]` 稳定前缀，前端可直接分流）──────────────────────────── */

/// 清空日志时删除持久化文件失败（内存缓冲已清空）。
pub const LOG_CLEAR_IO: &str = "LOG_CLEAR_IO";
/// 日志持久化目录不可用（无 `%LOCALAPPDATA%` 且便携目录不可写）。
pub const LOG_DIR_UNAVAILABLE: &str = "LOG_DIR_UNAVAILABLE";
/// 导出路径非法（相对路径/`..`/不允许的扩展名/父目录不存在等）。
pub const LOG_EXPORT_INVALID_PATH: &str = "LOG_EXPORT_INVALID_PATH";
/// 导出路径命中受保护目录（系统目录 / 应用目录 / 日志目录）。
pub const LOG_EXPORT_PROTECTED_PATH: &str = "LOG_EXPORT_PROTECTED_PATH";
/// 导出写盘失败（父目录权限/磁盘满/目标被占用等）。
pub const LOG_EXPORT_IO: &str = "LOG_EXPORT_IO";
/// 内部序列化/状态错误（正常不应出现）。
pub const LOG_INTERNAL_ERROR: &str = "LOG_INTERNAL_ERROR";
/// `logs_tail` 的 level 过滤值非法。
pub const LOG_INVALID_LEVEL: &str = "LOG_INVALID_LEVEL";
/// 打开日志目录失败（系统 opener 失败）。
pub const LOG_OPEN_DIR_FAILED: &str = "LOG_OPEN_DIR_FAILED";

/// 结构化日志错误：`[CODE] 中文说明`（与其它命令层错误风格一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogError {
    /// 稳定错误码（不含方括号）。
    pub code: &'static str,
    /// 中文说明（可展示/可复制）。
    pub message: String,
}

impl LogError {
    /// 构造结构化错误。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for LogError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for LogError {}

/* ─── 等级 / 条目 ──────────────────────────────────────────────────────────── */

/// 日志等级（持久化/序列化为小写：`error`/`warn`/`info`/`debug`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// 错误（用户可见失败/关键路径失败）。
    Error,
    /// 警告（已降级/可重试的失败）。
    Warn,
    /// 常规信息（启动/关闭/操作完成）。
    Info,
    /// 调试细节（默认不写敏感数据）。
    Debug,
}

impl LogLevel {
    /// 序列化/展示用的小写名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }

    /// 解析等级（大小写不敏感；`warning` 兼容为 `warn`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "error" | "err" => Some(Self::Error),
            "warn" | "warning" => Some(Self::Warn),
            "info" => Some(Self::Info),
            "debug" => Some(Self::Debug),
            _ => None,
        }
    }

    /// 严重度 rank（越小越严重）；`logs_tail(level=warn)` 表示「warn 及以上」。
    pub fn severity_rank(self) -> u8 {
        match self {
            Self::Error => 0,
            Self::Warn => 1,
            Self::Info => 2,
            Self::Debug => 3,
        }
    }
}

/// 一条运行日志。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    /// 进程内自增 id（跨启动持久化后可继续递增；UI 用作 React key）。
    pub id: u64,
    /// UTC ISO-8601 时间戳（`YYYY-MM-DDTHH:MM:SSZ`）。
    pub ts: String,
    /// 等级。
    pub level: LogLevel,
    /// 来源模块（如 `player` / `deps` / `cd` / `makemkv` / `disc` / `logging`）。
    pub target: String,
    /// 主消息（已脱敏，不含密钥/歌词/CD-TEXT 正文）。
    pub message: String,
    /// 可选上下文（已脱敏；JSONL/文本导出原样保留）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

impl LogEntry {
    /// 是否命中关键词（大小写不敏感；message/target/context 任一包含即可）。
    pub fn matches_query(&self, needle_lower: &str) -> bool {
        if needle_lower.is_empty() {
            return true;
        }
        self.message.to_ascii_lowercase().contains(needle_lower)
            || self.target.to_ascii_lowercase().contains(needle_lower)
            || self
                .context
                .as_deref()
                .is_some_and(|context| context.to_ascii_lowercase().contains(needle_lower))
    }
}

/* ─── 可注入时钟 / 配置 ────────────────────────────────────────────────────── */

/// 可注入时钟：默认 `SystemTime::now`，单测用固定时间。
pub type NowFn = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// [`Logger`] 构造配置。
#[derive(Clone)]
pub struct LoggerConfig {
    /// 持久化目录；`None` = 仅内存日志。
    pub dir: Option<PathBuf>,
    /// 内存环形上限（最小 1）。
    pub max_entries: usize,
    /// 单文件上限（最小 1 KiB；测试可注入小值触发滚动）。
    pub max_file_bytes: u64,
    /// 同日滚动文件保留数。
    pub max_rolled_files: usize,
    /// 时钟。
    pub now: NowFn,
}

impl Default for LoggerConfig {
    fn default() -> Self {
        Self {
            dir: None,
            max_entries: MAX_ENTRIES,
            max_file_bytes: MAX_FILE_BYTES,
            max_rolled_files: MAX_ROLLED_FILES,
            now: Arc::new(SystemTime::now),
        }
    }
}

impl LoggerConfig {
    /// 生产配置：`%LOCALAPPDATA%\Blushift\logs`，不可用时回退 `<exe>\data\logs`。
    pub fn for_process() -> Self {
        Self {
            dir: resolve_process_log_dir(),
            ..Self::default()
        }
    }

    /// 测试配置：显式目录 + 固定时钟（绝不读写真实用户目录）。
    #[cfg(test)]
    pub fn for_test(dir: PathBuf, now: NowFn) -> Self {
        Self {
            dir: Some(dir),
            now,
            ..Self::default()
        }
    }
}

/// 解析日志目录：用户态优先，便携回退；都不可创建则 `None`（仅内存日志）。
pub(crate) fn resolve_log_dir_with(env: &ProbeEnv) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(root) = env.blushift_root() {
        candidates.push(root.join("logs"));
    }
    candidates.push(env.portable_data_dir().join("logs"));
    for candidate in candidates {
        if fs::create_dir_all(&candidate).is_ok() {
            return Some(candidate);
        }
    }
    None
}

fn resolve_process_log_dir() -> Option<PathBuf> {
    resolve_log_dir_with(&ProbeEnv::from_process())
}

/* ─── 内部状态 ─────────────────────────────────────────────────────────────── */

struct Inner {
    entries: VecDeque<LogEntry>,
    next_id: u64,
    dir: Option<PathBuf>,
    /// 初始化/写盘降级原因（非致命；UI 通过 `logs_tail` 展示）。
    persist_warning: Option<String>,
}

/// 全局日志器：线程安全、可注入时钟/目录。
pub struct Logger {
    inner: Mutex<Inner>,
    max_entries: usize,
    max_file_bytes: u64,
    max_rolled_files: usize,
    now: NowFn,
}

impl Logger {
    /// 构造日志器；目录创建失败自动降级为内存日志（非致命）。
    pub fn new(config: LoggerConfig) -> Self {
        let max_entries = config.max_entries.max(1);
        let max_file_bytes = config.max_file_bytes.max(1024);
        let (dir, warning) = match config.dir {
            Some(raw) => match fs::create_dir_all(&raw) {
                Ok(()) => (Some(raw), None),
                Err(error) => (
                    None,
                    Some(format!(
                        "无法创建日志目录 {}：{error}；本次仅保留内存日志（上限 {max_entries} 条）",
                        raw.display()
                    )),
                ),
            },
            None => (None, None),
        };
        let logger = Self {
            inner: Mutex::new(Inner {
                entries: VecDeque::new(),
                next_id: 1,
                dir,
                persist_warning: warning,
            }),
            max_entries,
            max_file_bytes,
            max_rolled_files: config.max_rolled_files,
            now: config.now,
        };
        logger.hydrate_recent();
        logger
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // 日志的锁中毒不应传播：恢复内部数据继续记录（日志是诊断手段，不能反过来崩溃）。
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 启动时从最近持久化文件恢复环形缓冲（损坏行跳过；不影响启动）。
    fn hydrate_recent(&self) {
        let Some(dir) = self.lock().dir.clone() else {
            return;
        };
        let mut files = list_log_files(&dir);
        // 升序「年龄」：日期升序；同一天里滚动序号大的更旧（.3 < .2 < .1 < 当前）。
        files.sort_by(|left, right| {
            left.date
                .cmp(&right.date)
                .then(right.roll.cmp(&left.roll))
        });
        let mut collected: VecDeque<LogEntry> = VecDeque::new();
        let mut skipped = 0usize;
        // 从最新文件往回读，够上限即停。
        for file in files.iter().rev() {
            let Ok(text) = fs::read_to_string(&file.path) else {
                continue;
            };
            let mut entries = parse_jsonl_entries(&text, &mut skipped);
            entries.sort_by_key(|entry| entry.id);
            for entry in entries.into_iter().rev() {
                collected.push_front(entry);
            }
            while collected.len() > self.max_entries {
                collected.pop_front();
            }
            if collected.len() >= self.max_entries {
                break;
            }
        }
        let mut inner = self.lock();
        inner.next_id = collected
            .iter()
            .map(|entry| entry.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        inner.entries = collected;
        if skipped > 0 {
            let warning = format!("启动加载日志时跳过 {skipped} 行损坏/不兼容内容（其它行已加载）");
            inner.persist_warning = Some(match inner.persist_warning.take() {
                Some(existing) => format!("{existing}；{warning}"),
                None => warning,
            });
        }
    }

    /// 记录一条日志（脱敏后写内存；持久化失败只置警告标志，不回滚内存条目）。
    pub fn record(
        &self,
        level: LogLevel,
        target: &str,
        message: impl AsRef<str>,
        context: Option<&str>,
    ) {
        let target = sanitize_target(target);
        let message = redact(&truncate_chars(message.as_ref(), MAX_FIELD_CHARS));
        let context = context.map(|value| redact(&truncate_chars(value, MAX_FIELD_CHARS)));
        let (entry, dir) = {
            let mut inner = self.lock();
            let id = inner.next_id;
            inner.next_id = inner.next_id.saturating_add(1);
            let entry = LogEntry {
                id,
                ts: system_time_to_iso8601((self.now)()),
                level,
                target,
                message,
                context,
            };
            inner.entries.push_back(entry.clone());
            while inner.entries.len() > self.max_entries {
                inner.entries.pop_front();
            }
            (entry, inner.dir.clone())
        };
        if let Some(dir) = dir {
            if let Err(error) = self.append_line(&dir, &entry) {
                let mut inner = self.lock();
                inner.persist_warning =
                    Some(format!("日志写入失败（内存日志仍可用）：{error}"));
            }
        }
    }

    /// 追加一行 JSONL（先检查滚动阈值；单行超限不拆分，其它行继续）。
    fn append_line(&self, dir: &Path, entry: &LogEntry) -> std::io::Result<()> {
        let line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
        let date = log_date(&entry.ts)
            .ok_or_else(|| std::io::Error::other("日志时间戳缺少日期部分"))?;
        let current = dir.join(current_log_file_name(&date));
        let existing = fs::metadata(&current).map(|meta| meta.len()).unwrap_or(0);
        if existing > 0 && existing.saturating_add(line.len() as u64 + 1) > self.max_file_bytes {
            rotate_log_files(dir, &date, self.max_rolled_files)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(&current)?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()
    }

    /// 最新在前的过滤查询。
    pub fn tail(
        &self,
        limit: Option<usize>,
        level: Option<LogLevel>,
        query: Option<&str>,
    ) -> Vec<LogEntry> {
        let limit = normalize_tail_limit(limit);
        let needle = normalize_query(query);
        let inner = self.lock();
        let mut out = Vec::new();
        for entry in inner.entries.iter().rev() {
            if !level_matches(entry, level) || !query_matches(entry, needle.as_deref()) {
                continue;
            }
            out.push(entry.clone());
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// 过滤后（不受 limit 截断）的匹配条数。
    pub fn matched_count(&self, level: Option<LogLevel>, query: Option<&str>) -> usize {
        let needle = normalize_query(query);
        let inner = self.lock();
        inner
            .entries
            .iter()
            .filter(|entry| level_matches(entry, level))
            .filter(|entry| query_matches(entry, needle.as_deref()))
            .count()
    }

    /// 全部内存条目（最旧在前；导出用）。
    pub fn snapshot_all(&self) -> Vec<LogEntry> {
        self.lock().entries.iter().cloned().collect()
    }

    /// 当前日志目录（仅内存模式为 `None`）。
    pub fn log_dir(&self) -> Option<PathBuf> {
        self.lock().dir.clone()
    }

    /// 确保持久化目录可用（目录被删后重建；失败返回 `[LOG_DIR_UNAVAILABLE]`）。
    pub fn ensure_dir(&self) -> Result<PathBuf, LogError> {
        {
            let inner = self.lock();
            if let Some(dir) = &inner.dir {
                if fs::create_dir_all(dir).is_ok() {
                    return Ok(dir.clone());
                }
            }
        }
        if cfg!(test) {
            // 单测禁止回退到真实用户目录（全局 logger 在测试中为内存模式）。
            return Err(LogError::new(
                LOG_DIR_UNAVAILABLE,
                "日志持久化目录不可用（当前为内存日志模式）",
            ));
        }
        match resolve_process_log_dir() {
            Some(dir) => {
                let mut inner = self.lock();
                inner.dir = Some(dir.clone());
                Ok(dir)
            }
            None => Err(LogError::new(
                LOG_DIR_UNAVAILABLE,
                "无法定位日志目录（%LOCALAPPDATA% 未设置且 <exe>\\data 不可写）；当前仅内存日志",
            )),
        }
    }

    /// 清空内存环形缓冲 + 删除本应用管理的全部持久化日志文件。
    ///
    /// 内存始终清空；若部分文件删除失败返回 `[LOG_CLEAR_IO]`（错误里列出失败文件）。
    pub fn clear(&self) -> Result<LogsClearDto, LogError> {
        let (cleared_entries, dir, warning) = {
            let mut inner = self.lock();
            let count = inner.entries.len();
            inner.entries.clear();
            (count, inner.dir.clone(), inner.persist_warning.clone())
        };
        let Some(dir) = dir else {
            return Ok(LogsClearDto {
                cleared_entries,
                deleted_files: Vec::new(),
                warning: Some(
                    warning.unwrap_or_else(|| "当前为内存日志模式：没有持久化文件可删除".to_string()),
                ),
            });
        };
        let mut deleted_files = Vec::new();
        let mut failures = Vec::new();
        for file in list_log_files(&dir) {
            match fs::remove_file(&file.path) {
                Ok(()) => deleted_files.push(file.path.display().to_string()),
                Err(error) => failures.push(format!("{}：{error}", file.path.display())),
            }
        }
        if failures.is_empty() {
            Ok(LogsClearDto {
                cleared_entries,
                deleted_files,
                warning,
            })
        } else {
            Err(LogError::new(
                LOG_CLEAR_IO,
                format!(
                    "内存日志已清空，但删除 {} 个持久化文件失败：{}",
                    failures.len(),
                    failures.join("；")
                ),
            ))
        }
    }

    /// 导出当前内存日志到 `path`（JSONL 或文本；路径经安全校验；同目录临时文件 + 原子替换）。
    pub fn export(
        &self,
        raw_path: &str,
        protected_roots: &[PathBuf],
    ) -> Result<LogsExportDto, LogError> {
        let log_dir = self.log_dir();
        let (path, format) = validate_export_path(raw_path, protected_roots, log_dir.as_deref())?;
        let entries = self.snapshot_all();
        let rendered = render_entries(&entries, format)?;
        write_atomic(&path, rendered.as_bytes()).map_err(|error| {
            LogError::new(
                LOG_EXPORT_IO,
                format!("写入导出文件失败（{}）：{error}", path.display()),
            )
        })?;
        Ok(LogsExportDto {
            path: path.display().to_string(),
            format: format.as_str().to_string(),
            entries: entries.len(),
            bytes: rendered.len(),
        })
    }

    /// 状态快照（目录/是否持久化/降级警告/内存条数）。
    pub fn status(&self) -> LogsStatus {
        let inner = self.lock();
        LogsStatus {
            log_dir: inner.dir.as_ref().map(|dir| dir.display().to_string()),
            persistent: inner.dir.is_some(),
            warning: inner.persist_warning.clone(),
            entries: inner.entries.len(),
            max_entries: self.max_entries,
        }
    }
}

/* ─── DTO（命令层直接序列化；camelCase）────────────────────────────────────── */

/// `logs_tail` 返回：最新在前的过滤结果 + 持久化状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogsTailDto {
    /// 条目（最新在前）。
    pub entries: Vec<LogEntry>,
    /// 内存环形缓冲总条数（未过滤）。
    pub total: usize,
    /// 过滤后匹配总条数（不受 limit 截断，便于 UI 显示「匹配 N 条」）。
    pub matched: usize,
    /// 实际生效的 limit（1..=500）。
    pub limit: usize,
    /// 内存环形缓冲上限（条）。
    pub capacity: usize,
    /// 生效的等级过滤（`error`/`warn`/`info`/`debug`；无过滤为 `null`）。
    pub level: Option<String>,
    /// 生效的关键词（trim 后；无过滤为 `null`）。
    pub query: Option<String>,
    /// 日志目录（仅内存模式为 `null`）。
    pub log_dir: Option<String>,
    /// 是否持久化到磁盘。
    pub persistent: bool,
    /// 持久化降级/写盘警告（正常为 `null`）。
    pub warning: Option<String>,
    /// 本次查询时间（UTC ISO-8601）。
    pub generated_at: String,
}

/// `logs_export` 返回：实际写入路径/格式/条数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogsExportDto {
    /// 写入的绝对路径。
    pub path: String,
    /// 格式：`jsonl` / `text`。
    pub format: String,
    /// 导出的条目数。
    pub entries: usize,
    /// 文件字节数。
    pub bytes: usize,
}

/// `logs_clear` 返回：清空的内存条数与删除的文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogsClearDto {
    /// 清空的内存条数。
    pub cleared_entries: usize,
    /// 已删除的持久化文件（绝对路径）。
    pub deleted_files: Vec<String>,
    /// 非致命警告（如仅内存模式）。
    pub warning: Option<String>,
}

/// `logs_open_dir` 返回：实际打开的目录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogsOpenDirDto {
    /// 已打开的日志目录。
    pub path: String,
    /// 中文提示（toast 展示）。
    pub message: String,
}

/// 日志持久化状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogsStatus {
    /// 日志目录（仅内存模式为 `null`）。
    pub log_dir: Option<String>,
    /// 是否持久化到磁盘。
    pub persistent: bool,
    /// 降级/写盘警告。
    pub warning: Option<String>,
    /// 当前内存条数。
    pub entries: usize,
    /// 内存上限。
    pub max_entries: usize,
}

/* ─── 查询/命令层可注入实现（单测直接调用）────────────────────────────────── */

/// 归一化 limit：缺省/0 → 默认 200；上限 500。
pub fn normalize_tail_limit(limit: Option<usize>) -> usize {
    match limit {
        None | Some(0) => DEFAULT_TAIL_LIMIT,
        Some(value) => value.min(MAX_TAIL_LIMIT),
    }
}

/// 解析 level 过滤参数（`None`/空白 = 不过滤；非法值 → `[LOG_INVALID_LEVEL]`）。
pub fn parse_level_filter(level: Option<&str>) -> Result<Option<LogLevel>, LogError> {
    match level {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Ok(None),
        Some(raw) => LogLevel::parse(raw).map(Some).ok_or_else(|| {
            LogError::new(
                LOG_INVALID_LEVEL,
                format!(
                    "未知日志等级 {raw:?}：只接受 error / warn / info / debug（可省略或留空表示全部）"
                ),
            )
        }),
    }
}

fn normalize_query(query: Option<&str>) -> Option<String> {
    query
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase())
}

fn level_matches(entry: &LogEntry, level: Option<LogLevel>) -> bool {
    level.is_none_or(|minimum| entry.level.severity_rank() <= minimum.severity_rank())
}

fn query_matches(entry: &LogEntry, needle: Option<&str>) -> bool {
    needle.is_none_or(|needle| entry.matches_query(needle))
}

/// `logs_tail` 的可注入实现。
pub fn tail_dto(
    logger: &Logger,
    limit: Option<usize>,
    level: Option<&str>,
    query: Option<&str>,
) -> Result<LogsTailDto, LogError> {
    let parsed_level = parse_level_filter(level)?;
    let effective_limit = normalize_tail_limit(limit);
    let normalized_query = normalize_query(query);
    let entries = logger.tail(Some(effective_limit), parsed_level, query);
    let status = logger.status();
    let total = status.entries;
    let matched = logger.matched_count(parsed_level, query);
    Ok(LogsTailDto {
        entries,
        total,
        matched,
        limit: effective_limit,
        capacity: status.max_entries,
        level: parsed_level.map(|value| value.as_str().to_string()),
        query: normalized_query,
        log_dir: status.log_dir,
        persistent: status.persistent,
        warning: status.warning,
        generated_at: system_time_to_iso8601((logger.now)()),
    })
}

/* ─── 全局日志器（生产单例）───────────────────────────────────────────────── */

static GLOBAL_LOGGER: OnceLock<Logger> = OnceLock::new();

/// 全局日志器（懒初始化）。
///
/// `cfg(test)` 下一律为**内存模式**：命令层/关键路径里遗留下来的 `record` 调用不会写真实
/// 用户目录，保证 `cargo test` 无副作用。
pub fn logger() -> &'static Logger {
    GLOBAL_LOGGER.get_or_init(|| {
        let config = if cfg!(test) {
            LoggerConfig::default()
        } else {
            LoggerConfig::for_process()
        };
        Logger::new(config)
    })
}

/// 启动时显式初始化并返回状态（非致命；失败只记录警告）。
pub fn init_global() -> LogsStatus {
    let status = logger().status();
    if let Some(warning) = status.warning.clone() {
        record_warn("logging", format!("日志持久化初始化警告：{warning}"));
    }
    status
}

/// 记录一条日志（全局单例入口）。
pub fn record(
    level: LogLevel,
    target: &str,
    message: impl AsRef<str>,
    context: Option<&str>,
) {
    logger().record(level, target, message, context);
}

/// 记录 error 级日志。
pub fn record_error(target: &str, message: impl AsRef<str>) {
    record(LogLevel::Error, target, message, None);
}

/// 记录 warn 级日志。
pub fn record_warn(target: &str, message: impl AsRef<str>) {
    record(LogLevel::Warn, target, message, None);
}

/// 记录 info 级日志。
pub fn record_info(target: &str, message: impl AsRef<str>) {
    record(LogLevel::Info, target, message, None);
}

/// 记录 debug 级日志。
pub fn record_debug(target: &str, message: impl AsRef<str>) {
    record(LogLevel::Debug, target, message, None);
}

/// 带上下文记录日志（上下文同样脱敏）。
pub fn record_with_context(
    level: LogLevel,
    target: &str,
    message: impl AsRef<str>,
    context: impl AsRef<str>,
) {
    record(level, target, message, Some(context.as_ref()));
}

/// 导出路径的受保护根（系统目录 + 应用目录 + Blushift 用户数据根）。
///
/// 便携日志目录（`<exe>\data\logs`）已被 `<exe>` 覆盖；日志目录本身另由
/// [`Logger::export`] 单独拒绝。
pub fn process_protected_roots() -> Vec<PathBuf> {
    let env = ProbeEnv::from_process();
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(root) = env.blushift_root() {
        roots.push(root);
    }
    if !env.exe_dir.as_os_str().is_empty() {
        roots.push(env.exe_dir.clone());
    }
    for name in [
        "SystemRoot",
        "windir",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
    ] {
        if let Some(value) = std::env::var_os(name) {
            let path = PathBuf::from(value);
            if !path.as_os_str().is_empty() {
                roots.push(path);
            }
        }
    }
    roots.push(PathBuf::from(r"C:\Windows"));
    roots.push(PathBuf::from(r"C:\Program Files"));
    roots.push(PathBuf::from(r"C:\Program Files (x86)"));
    roots.push(PathBuf::from(r"C:\ProgramData"));
    roots.sort();
    roots.dedup();
    roots
}

/* ─── 持久化文件管理 ───────────────────────────────────────────────────────── */

#[derive(Debug, Clone)]
struct LogFileRef {
    /// `YYYYMMDD`。
    date: String,
    /// 0 = 当前文件；1.. = 滚动文件（1 最新）。
    roll: u32,
    path: PathBuf,
}

fn current_log_file_name(date: &str) -> String {
    format!("{LOG_FILE_PREFIX}{date}{LOG_FILE_SUFFIX}")
}

fn rolled_log_file_name(date: &str, roll: u32) -> String {
    format!("{LOG_FILE_PREFIX}{date}.{roll}{LOG_FILE_SUFFIX}")
}

/// 解析日志文件名：`blushift-YYYYMMDD.jsonl` / `blushift-YYYYMMDD.<n>.jsonl`。
fn parse_log_file_name(name: &str) -> Option<(String, u32)> {
    let rest = name
        .strip_prefix(LOG_FILE_PREFIX)?
        .strip_suffix(LOG_FILE_SUFFIX)?;
    let (date, roll) = match rest.split_once('.') {
        None => (rest, 0u32),
        Some((date, raw_roll)) => {
            let roll: u32 = raw_roll.parse().ok()?;
            if roll == 0 {
                return None;
            }
            (date, roll)
        }
    };
    if date.len() != 8 || !date.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((date.to_string(), roll))
}

/// 列出目录下所有本应用日志文件（不递归；忽略损坏/无关文件名）。
fn list_log_files(dir: &Path) -> Vec<LogFileRef> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some((date, roll)) = parse_log_file_name(name) else {
            continue;
        };
        files.push(LogFileRef {
            date,
            roll,
            path: entry.path(),
        });
    }
    files
}

/// 解析 JSONL 文本：逐行解析，空行忽略、损坏行跳过并计数。
fn parse_jsonl_entries(text: &str, skipped: &mut usize) -> Vec<LogEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<LogEntry>(line) {
            Ok(entry) => entries.push(entry),
            Err(_) => *skipped = skipped.saturating_add(1),
        }
    }
    entries
}

/// 同日滚动：删除最旧，`.n` → `.n+1`，当前 → `.1`。`keep` = 保留的滚动文件数。
fn rotate_log_files(dir: &Path, date: &str, keep: usize) -> std::io::Result<()> {
    let keep = keep.max(1);
    let oldest = dir.join(rolled_log_file_name(date, keep as u32));
    let _ = fs::remove_file(&oldest);
    for roll in (1..keep).rev() {
        let from = dir.join(rolled_log_file_name(date, roll as u32));
        if !from.is_file() {
            continue;
        }
        let to = dir.join(rolled_log_file_name(date, roll as u32 + 1));
        // 目标可能因上次崩溃残留：先清掉再改名（改名本身仍在同目录，原子性足够）。
        let _ = fs::remove_file(&to);
        fs::rename(&from, &to)?;
    }
    let current = dir.join(current_log_file_name(date));
    if current.is_file() {
        let first = dir.join(rolled_log_file_name(date, 1));
        let _ = fs::remove_file(&first);
        fs::rename(&current, &first)?;
    }
    Ok(())
}

/// 从 ISO-8601 时间戳取 `YYYYMMDD` 日期（文件名用）。
fn log_date(timestamp: &str) -> Option<String> {
    let bytes = timestamp.as_bytes();
    if bytes.len() < 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[0..4].iter().all(|byte| byte.is_ascii_digit())
        || !bytes[5..7].iter().all(|byte| byte.is_ascii_digit())
        || !bytes[8..10].iter().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(format!(
        "{}{}{}",
        &timestamp[0..4],
        &timestamp[5..7],
        &timestamp[8..10]
    ))
}

/* ─── 导出（路径校验 / 渲染 / 原子写）─────────────────────────────────────── */

/// 导出格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    /// 一行一个 [`LogEntry`]（camelCase JSON）。
    Jsonl,
    /// 人读文本：`ts [LEVEL] target: message | context`。
    Text,
}

impl ExportFormat {
    /// 由扩展名推断（仅允许 `.jsonl`/`.ndjson`/`.txt`/`.log`）。
    fn from_path(path: &Path) -> Option<Self> {
        match path
            .extension()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("jsonl") | Some("ndjson") => Some(Self::Jsonl),
            Some("txt") | Some("log") => Some(Self::Text),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::Text => "text",
        }
    }
}

/// 词法路径前缀判断（Windows 大小写不敏感；逐组件比较，避免 `C:\foo` 误匹配 `C:\foobar`）。
fn is_under_path(path: &Path, root: &Path) -> bool {
    let normalize = |value: &Path| -> Vec<String> {
        value
            .components()
            .filter(|component| !matches!(component, Component::CurDir))
            .map(|component| component.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect()
    };
    let path_parts = normalize(path);
    let root_parts = normalize(root);
    !root_parts.is_empty()
        && path_parts.len() >= root_parts.len()
        && path_parts[..root_parts.len()] == root_parts[..]
}

fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn canonicalize_parent(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let file_name = path.file_name()?;
    let parent = fs::canonicalize(parent).ok()?;
    Some(parent.join(file_name))
}

/// 去掉资源管理器「复制为路径」可能带的一层双引号。
fn unquote_path(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(trimmed)
}

/// 校验导出路径：必须绝对、无 `..`、扩展名白名单、父目录存在、不命中受保护目录/日志目录。
pub fn validate_export_path(
    raw_path: &str,
    protected_roots: &[PathBuf],
    log_dir: Option<&Path>,
) -> Result<(PathBuf, ExportFormat), LogError> {
    let text = unquote_path(raw_path);
    if text.is_empty() {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            "导出路径为空：请选择完整的绝对文件路径（如 D:\\Blushift\\logs.jsonl）",
        ));
    }
    if text.contains('\0') || text.contains('\n') || text.contains('\r') {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            "导出路径包含非法控制字符（NUL/换行）",
        ));
    }
    if text.len() > MAX_EXPORT_PATH_BYTES {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            format!("导出路径过长（上限 {MAX_EXPORT_PATH_BYTES} 字节）"),
        ));
    }
    let path = PathBuf::from(text);
    if !path.is_absolute() {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            format!("导出路径必须是绝对路径（收到 {text:?}）"),
        ));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            "导出路径不允许包含 `..`（请直接给出规范化后的绝对路径）",
        ));
    }
    let Some(file_name) = path.file_name() else {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            "导出路径必须指向一个文件（不能是磁盘根目录）",
        ));
    };
    let file_name_text = file_name.to_string_lossy();
    if file_name_text.trim().is_empty() || file_name_text.starts_with('.') {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            "导出文件名不能为空或以 `.` 开头（隐藏文件不作为导出目标）",
        ));
    }
    let Some(format) = ExportFormat::from_path(&path) else {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            format!(
                "导出扩展名不受支持（{}）：只允许 .jsonl / .ndjson / .txt / .log",
                path.extension()
                    .and_then(OsStr::to_str)
                    .map(|value| format!(".{value}"))
                    .unwrap_or_else(|| "无扩展名".to_string())
            ),
        ));
    };
    if path.is_dir() {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            format!("导出目标是已存在的目录：{}（请指定文件名）", path.display()),
        ));
    }
    let Some(parent) = path.parent() else {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            "导出路径缺少父目录",
        ));
    };
    if parent.as_os_str().is_empty() || !parent.is_dir() {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            format!(
                "导出目录不存在或不可访问：{}（请先在资源管理器中创建目录）",
                parent.display()
            ),
        ));
    }
    // 规范化父目录后再做保护判断（尽力跟随短路径/junction）。
    let normalized = canonicalize_parent(&path).unwrap_or_else(|| path.clone());
    if normalized.to_string_lossy().len() > MAX_EXPORT_PATH_BYTES {
        return Err(LogError::new(
            LOG_EXPORT_INVALID_PATH,
            format!("导出路径规范化后过长（上限 {MAX_EXPORT_PATH_BYTES} 字节）"),
        ));
    }
    for root in protected_roots {
        if root.as_os_str().is_empty() {
            continue;
        }
        if is_under_path(&normalized, &canonical_or_self(root)) {
            return Err(LogError::new(
                LOG_EXPORT_PROTECTED_PATH,
                format!(
                    "拒绝导出到受保护目录 {}（系统目录/应用目录/Blushift 数据目录不允许覆盖；请选择「文档」或自建目录）",
                    root.display()
                ),
            ));
        }
    }
    if let Some(log_dir) = log_dir {
        if is_under_path(&normalized, &canonical_or_self(log_dir)) {
            return Err(LogError::new(
                LOG_EXPORT_PROTECTED_PATH,
                format!(
                    "拒绝导出到日志目录 {}（该目录的文件由应用管理；请选择其它目录）",
                    log_dir.display()
                ),
            ));
        }
    }
    Ok((path, format))
}

/// 渲染导出内容。
fn render_entries(entries: &[LogEntry], format: ExportFormat) -> Result<String, LogError> {
    let mut rendered = String::new();
    match format {
        ExportFormat::Jsonl => {
            for entry in entries {
                let line = serde_json::to_string(entry).map_err(|error| {
                    LogError::new(
                        LOG_INTERNAL_ERROR,
                        format!("序列化日志条目失败（id={}）：{error}", entry.id),
                    )
                })?;
                rendered.push_str(&line);
                rendered.push('\n');
            }
        }
        ExportFormat::Text => {
            for entry in entries {
                let message = entry.message.replace(['\r', '\n'], " ");
                let context = entry
                    .context
                    .as_deref()
                    .map(|context| format!(" | {}", context.replace(['\r', '\n'], " ")))
                    .unwrap_or_default();
                rendered.push_str(&format!(
                    "{} [{}] {}: {}{}\n",
                    entry.ts,
                    entry.level.as_str().to_ascii_uppercase(),
                    entry.target,
                    message,
                    context
                ));
            }
        }
    }
    Ok(rendered)
}

/// 同目录临时文件 + 原子替换写文件（Windows 用 `MoveFileExW(REPLACE_EXISTING)`）。
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "导出路径缺少父目录")
    })?;
    let file_name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("blushift-logs");
    let temp = parent.join(format!(".{file_name}.{}.tmp", unique_suffix()));
    let result = (|| {
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.flush()?;
        drop(file);
        replace_file(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(windows)]
fn replace_file(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// 移动/替换文件（`MOVEFILE_REPLACE_EXISTING` = 0x1）。
        fn MoveFileExW(existing_file_name: *const u16, new_file_name: *const u16, flags: u32) -> i32;
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    let source = wide(source);
    let target = wide(target);
    // SAFETY: 两个参数都是 NUL 结尾的有效宽字符串（存活到调用结束），无其它副作用。
    let ok = unsafe {
        MoveFileExW(
            source.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn replace_file(source: &Path, target: &Path) -> std::io::Result<()> {
    fs::rename(source, target)
}

/* ─── 脱敏 ─────────────────────────────────────────────────────────────────── */

/// 敏感键（小写；命中后「分隔符之后到行尾」整体替换为 `<redacted>`，宁多勿漏）。
const SENSITIVE_KEYS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "proxy_authorization",
    "cookie",
    "set-cookie",
    "set_cookie",
    "token",
    "access_token",
    "access-token",
    "refresh_token",
    "refresh-token",
    "id_token",
    "auth_token",
    "discogstoken",
    "discogs_token",
    "discogs token",
    "api_key",
    "api-key",
    "apikey",
    "x-api-key",
    "client_secret",
    "client-secret",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "session",
    "session_id",
    "keydb",
    "mkb",
];

/// 脱敏文本（使用进程环境推断用户家目录；测试请用 [`redact_with`]）。
pub fn redact(text: &str) -> String {
    let home = home_dir_from_env();
    redact_with(text, home.as_deref())
}

/// 脱敏文本（可注入家目录；逐行处理）。
pub fn redact_with(text: &str, home: Option<&Path>) -> String {
    let mut output = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            output.push('\n');
        }
        let mut line = line.to_string();
        if is_keydb_like_line(&line) {
            output.push_str("[redacted:keydb]");
            continue;
        }
        if let Some(home) = home {
            line = replace_home_dir(&line, home);
        }
        line = redact_sensitive_line(&line);
        line = redact_bearer_like(&line);
        output.push_str(&line);
    }
    output
}

fn home_dir_from_env() -> Option<PathBuf> {
    ["USERPROFILE", "HOME"].iter().find_map(|name| {
        let value = std::env::var_os(name)?;
        if value.is_empty() {
            None
        } else {
            Some(PathBuf::from(value))
        }
    })
}

/// KEYDB 行（`0x… = 0x…` 的 VUK/设备键、`| DK |`/`| MK |` 类记录）整体脱敏。
fn is_keydb_like_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with('|') && trimmed.matches('|').count() >= 2 {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("keydb.cfg") {
        return true;
    }
    // `0x00112233445566778899AABBCCDDEEFF = 0x...`：KEYDB 的典型键值行。
    let Some(equal_at) = lower.find(" = 0x") else {
        return false;
    };
    let left = lower[..equal_at].trim();
    left.starts_with("0x") && left.len() >= 18
}

/// 大小写不敏感替换（纯字符串；避免引入 regex 依赖）。
fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    let lower_haystack = haystack.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut output = String::with_capacity(haystack.len());
    let mut cursor = 0usize;
    while let Some(found) = lower_haystack[cursor..].find(&lower_needle) {
        let start = cursor + found;
        output.push_str(&haystack[cursor..start]);
        output.push_str(replacement);
        cursor = start + lower_needle.len();
    }
    output.push_str(&haystack[cursor..]);
    output
}

/// 用户家目录 → `%USERPROFILE%`（两种分隔符都替换；减少日志里的用户名泄漏）。
fn replace_home_dir(line: &str, home: &Path) -> String {
    let raw = home.display().to_string();
    if raw.is_empty() {
        return line.to_string();
    }
    let mut output = replace_case_insensitive(line, &raw, "%USERPROFILE%");
    let alternative = raw.replace('\\', "/");
    if alternative != raw {
        output = replace_case_insensitive(&output, &alternative, "%USERPROFILE%");
    }
    output
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn boundary_before(bytes: &[u8], index: usize) -> bool {
    index == 0 || !is_word_byte(bytes[index - 1])
}

fn boundary_after(bytes: &[u8], index: usize) -> bool {
    index >= bytes.len() || !is_word_byte(bytes[index])
}

/// 匹配 `key` 后的分隔符（可跳过引号/空白），返回「值起始位置」。
fn value_start_after_separator(bytes: &[u8], mut index: usize) -> Option<usize> {
    // JSON `"key": "value"` / `'key': value`：先跳过键闭合引号。
    if index < bytes.len() && (bytes[index] == b'"' || bytes[index] == b'\'') {
        index += 1;
    }
    while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
        index += 1;
    }
    if index >= bytes.len() || (bytes[index] != b':' && bytes[index] != b'=') {
        return None;
    }
    index += 1;
    while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
        index += 1;
    }
    Some(index)
}

/// 敏感键命中后：保留键与分隔符，值（到行尾）替换为 `<redacted>`。
fn redact_sensitive_line(line: &str) -> String {
    let bytes = line.as_bytes();
    let lower = line.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let mut best: Option<(usize, usize)> = None; // (键起点, 值起点)
    for key in SENSITIVE_KEYS {
        let key_bytes = key.as_bytes();
        let mut search_from = 0usize;
        while let Some(offset) = lower[search_from..].find(key) {
            let start = search_from + offset;
            let end = start + key_bytes.len();
            if boundary_before(lower_bytes, start) && boundary_after(lower_bytes, end) {
                if let Some(value_start) = value_start_after_separator(bytes, end) {
                    if best.is_none_or(|(best_start, _)| start <= best_start) {
                        best = Some((start, value_start));
                    }
                    break;
                }
            }
            search_from = end;
        }
    }
    let Some((_key_start, value_start)) = best else {
        return line.to_string();
    };
    // 保留键名与分隔符原样（键起点到值起点），值（到行尾）整体脱敏。
    let mut output = String::with_capacity(line.len());
    output.push_str(&line[..value_start]);
    output.push_str("<redacted>");
    output
}

/// 独立 `Bearer xxx` / `Basic xxx`（无键名时）：只替换疑似凭据（≥8 个 token 字符）。
fn redact_bearer_like(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    let lower_bytes = lower.as_bytes();
    let mut output = String::with_capacity(line.len());
    let mut cursor = 0usize;
    for scheme in ["bearer", "basic"] {
        let mut search_from = cursor;
        while let Some(offset) = lower[search_from..].find(scheme) {
            let start = search_from + offset;
            let end = start + scheme.len();
            search_from = end;
            if !boundary_before(lower_bytes, start) || !boundary_after(lower_bytes, end) {
                continue;
            }
            let mut value_start = end;
            while value_start < bytes.len()
                && (bytes[value_start] == b' ' || bytes[value_start] == b'\t')
            {
                value_start += 1;
            }
            let mut value_end = value_start;
            while value_end < bytes.len()
                && (bytes[value_end].is_ascii_alphanumeric()
                    || matches!(
                        bytes[value_end],
                        b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-'
                    ))
            {
                value_end += 1;
            }
            if value_end.saturating_sub(value_start) < 8 {
                continue;
            }
            if value_start < cursor {
                continue;
            }
            output.push_str(&line[cursor..value_start]);
            output.push_str("<redacted>");
            cursor = value_end;
        }
    }
    if cursor == 0 {
        line.to_string()
    } else {
        output.push_str(&line[cursor..]);
        output
    }
}

/* ─── 小工具 ───────────────────────────────────────────────────────────────── */

fn sanitize_target(target: &str) -> String {
    let cleaned: String = target
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_TARGET_CHARS)
        .collect();
    if cleaned.is_empty() {
        "app".to_string()
    } else {
        cleaned
    }
}

/// 按字符截断（不破坏 UTF-8；超限追加 `…`）。
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::{Duration, UNIX_EPOCH};

    use crate::deps::test_support::TempDir;

    fn fixed_clock(seconds: u64) -> NowFn {
        Arc::new(move || UNIX_EPOCH + Duration::from_secs(seconds))
    }

    fn test_logger(root: &TempDir, seconds: u64) -> Logger {
        Logger::new(LoggerConfig::for_test(
            root.path().join("logs"),
            fixed_clock(seconds),
        ))
    }

    fn read_log_text(dir: &Path, file_name: &str) -> String {
        fs::read_to_string(dir.join(file_name)).expect("读取日志文件")
    }

    #[test]
    fn ring_buffer_is_bounded_and_keeps_newest() {
        let root = TempDir::new("log-ring");
        let config = LoggerConfig {
            max_entries: 10,
            ..LoggerConfig::for_test(root.path().join("logs"), fixed_clock(1_000))
        };
        let logger = Logger::new(config);
        for index in 0..25 {
            logger.record(LogLevel::Info, "test", format!("entry {index}"), None);
        }
        let entries = logger.tail(None, None, None);
        assert_eq!(entries.len(), 10, "环形上限必须生效");
        // 最新在前。
        assert_eq!(entries[0].message, "entry 24");
        assert_eq!(entries[9].message, "entry 15");
        assert_eq!(logger.status().entries, 10);
        // 后续 id 继续递增（不因淘汰回退）。
        logger.record(LogLevel::Info, "test", "entry 25", None);
        assert_eq!(logger.tail(Some(1), None, None)[0].id, 26);
    }

    #[test]
    fn level_and_query_filters_are_stable() {
        let root = TempDir::new("log-filter");
        let logger = test_logger(&root, 1_000);
        logger.record(LogLevel::Error, "player", "播放失败：mpv 退出", Some("code=1"));
        logger.record(LogLevel::Warn, "deps", "依赖安装降级", None);
        logger.record(LogLevel::Info, "cd", "抓轨完成", Some("AR 校验通过"));
        logger.record(LogLevel::Debug, "thumb", "抽帧细节", None);

        let errors = logger.tail(None, Some(LogLevel::Error), None);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].level, LogLevel::Error);

        // level=warn 表示 warn 及以上。
        let warned = logger.tail(None, Some(LogLevel::Warn), None);
        assert_eq!(warned.len(), 2);

        // 关键词大小写不敏感，覆盖 message/target/context。
        assert_eq!(logger.tail(None, None, Some("MPV")).len(), 1);
        assert_eq!(logger.tail(None, None, Some("校验通过")).len(), 1);
        assert_eq!(logger.tail(None, None, Some("cd")).len(), 1);
        assert_eq!(logger.tail(None, None, Some("不存在的关键词")).len(), 0);
        // 组合过滤。
        assert_eq!(
            logger.tail(None, Some(LogLevel::Info), Some("抓轨")).len(),
            1
        );

        let dto = tail_dto(&logger, Some(10), Some("warn"), Some("  ")).expect("tail dto");
        assert_eq!(dto.total, 4);
        assert_eq!(dto.matched, 2);
        assert_eq!(dto.entries.len(), 2);
        assert_eq!(dto.level.as_deref(), Some("warn"));
        assert_eq!(dto.query, None);
        assert_eq!(dto.limit, 10);
        assert!(dto.persistent);

        let error = tail_dto(&logger, None, Some("verbose"), None).unwrap_err();
        assert_eq!(error.code, LOG_INVALID_LEVEL);
        assert!(error.to_string().starts_with("[LOG_INVALID_LEVEL] "));
    }

    #[test]
    fn tail_limit_defaults_and_clamps() {
        assert_eq!(normalize_tail_limit(None), DEFAULT_TAIL_LIMIT);
        assert_eq!(normalize_tail_limit(Some(0)), DEFAULT_TAIL_LIMIT);
        assert_eq!(normalize_tail_limit(Some(7)), 7);
        assert_eq!(normalize_tail_limit(Some(9_999)), MAX_TAIL_LIMIT);
        let root = TempDir::new("log-limit");
        let logger = test_logger(&root, 1_000);
        for index in 0..MAX_TAIL_LIMIT + 5 {
            logger.record(LogLevel::Info, "test", format!("entry {index}"), None);
        }
        let dto = tail_dto(&logger, Some(9_999), None, None).expect("tail dto");
        assert_eq!(dto.limit, MAX_TAIL_LIMIT);
        assert_eq!(dto.entries.len(), MAX_TAIL_LIMIT);
        assert_eq!(dto.matched, MAX_TAIL_LIMIT + 5);
        // 最新在前。
        assert_eq!(dto.entries[0].message, format!("entry {}", MAX_TAIL_LIMIT + 4));
    }

    #[test]
    fn persists_daily_jsonl_and_hydrates_on_startup() {
        let root = TempDir::new("log-persist");
        let dir = root.path().join("logs");
        // 2026-11-30T01:02:03Z
        let logger = Logger::new(LoggerConfig::for_test(
            dir.clone(),
            fixed_clock(1_796_000_523),
        ));
        logger.record(LogLevel::Info, "app", "启动完成", Some("version=0.1.0"));
        let file = dir.join("blushift-20261130.jsonl");
        assert!(file.is_file(), "应按 UTC 日期写 JSONL：{file:?}");
        let text = fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(lines.len(), 1);
        let parsed: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(parsed["level"], "info");
        assert_eq!(parsed["target"], "app");
        assert_eq!(parsed["message"], "启动完成");
        assert_eq!(parsed["context"], "version=0.1.0");
        assert_eq!(parsed["id"], 1);
        assert_eq!(parsed["ts"], "2026-11-30T01:02:03Z");

        // 「重启」：同一目录新建 logger 应恢复条目并继续递增 id。
        let reloaded = Logger::new(LoggerConfig::for_test(dir.clone(), fixed_clock(1_796_000_600)));
        let entries = reloaded.snapshot_all();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "启动完成");
        reloaded.record(LogLevel::Warn, "app", "second run", None);
        let entries = reloaded.snapshot_all();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].id, 2, "恢复后 id 不能重复");
    }

    #[test]
    fn rotation_keeps_bounded_files_and_hydration_order() {
        let root = TempDir::new("log-rotate");
        let dir = root.path().join("logs");
        // 极小阈值：一行约 120~150 字节，每 2 行触发一次滚动。
        let config = LoggerConfig {
            max_file_bytes: 260,
            max_rolled_files: 3,
            ..LoggerConfig::for_test(dir.clone(), fixed_clock(1_796_000_523))
        };
        let logger = Logger::new(config);
        for index in 0..20 {
            logger.record(LogLevel::Info, "test", format!("rotation entry {index:02}"), None);
        }
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert!(names.contains(&"blushift-20261130.jsonl".to_string()));
        assert!(names.contains(&"blushift-20261130.1.jsonl".to_string()));
        assert!(!names.contains(&"blushift-20261130.4.jsonl".to_string()));
        assert!(
            names.len() <= 1 + 3,
            "最多当前文件 + 3 个滚动：{names:?}"
        );

        // 恢复：≤ max_entries（默认 2000）且顺序为旧→新。
        let reloaded = Logger::new(LoggerConfig::for_test(dir.clone(), fixed_clock(1_796_000_900)));
        let entries = reloaded.snapshot_all();
        assert!(!entries.is_empty());
        for pair in entries.windows(2) {
            assert!(pair[0].id <= pair[1].id, "恢复顺序必须旧→新");
        }
        // 新写入落在当前文件。
        reloaded.record(LogLevel::Info, "test", "after rotate", None);
        assert!(read_log_text(&dir, "blushift-20261130.jsonl").contains("after rotate"));
    }

    #[test]
    fn corrupt_jsonl_lines_are_skipped_on_hydration() {
        let root = TempDir::new("log-corrupt");
        let dir = root.path().join("logs");
        fs::create_dir_all(&dir).unwrap();
        let valid_a = serde_json::to_string(&LogEntry {
            id: 1,
            ts: "2026-11-30T01:02:03Z".to_string(),
            level: LogLevel::Info,
            target: "app".to_string(),
            message: "first".to_string(),
            context: None,
        })
        .unwrap();
        let valid_b = serde_json::to_string(&LogEntry {
            id: 2,
            ts: "2026-11-30T01:02:04Z".to_string(),
            level: LogLevel::Warn,
            target: "app".to_string(),
            message: "second".to_string(),
            context: Some("x".to_string()),
        })
        .unwrap();
        let contents = format!("{valid_a}\n{{ not json\n\n{valid_b}\n");
        fs::write(dir.join("blushift-20261130.jsonl"), contents).unwrap();

        let logger = Logger::new(LoggerConfig::for_test(dir, fixed_clock(1_796_000_900)));
        let entries = logger.snapshot_all();
        assert_eq!(entries.len(), 2, "损坏行必须跳过、空行忽略");
        assert_eq!(entries[0].message, "first");
        assert_eq!(entries[1].message, "second");
        let warning = logger.status().warning.unwrap_or_default();
        assert!(warning.contains("跳过 1 行"), "应提示损坏行数：{warning}");
    }

    #[test]
    fn write_failure_is_non_fatal_and_surfaces_warning() {
        let root = TempDir::new("log-writefail");
        // 目录位置被一个普通文件占住：create_dir_all 必失败 → 降级内存日志。
        let blocked = root.write("blocked", b"x");
        let logger = Logger::new(LoggerConfig::for_test(
            blocked,
            fixed_clock(1_000),
        ));
        logger.record(LogLevel::Error, "app", "仍应记录", None);
        let entries = logger.tail(None, None, None);
        assert_eq!(entries.len(), 1);
        let status = logger.status();
        assert!(!status.persistent);
        assert!(status.log_dir.is_none());
        assert!(status.warning.is_some());
        assert!(logger.ensure_dir().is_err(), "测试中不得回退真实用户目录");
    }

    #[test]
    fn redaction_covers_tokens_headers_keydb_and_home_dir() {
        let home = Path::new(r"C:\Users\Alice");
        let cases = [
            (
                "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.secret",
                "eyJhbGciOiJIUzI1NiJ9",
            ),
            (
                r#"{"token":"super-secret-token","name":"x"}"#,
                "super-secret-token",
            ),
            ("cookie: SESSION=abcdef123456", "abcdef123456"),
            ("Discogs token=discogs-secret-value", "discogs-secret-value"),
            (
                r"C:\Users\Alice\AppData\Local\Blushift\logs",
                r"C:\Users\Alice",
            ),
            ("access_token = abcdef", "abcdef"),
            ("api_key: zzzz", "zzzz"),
        ];
        for (input, secret) in cases {
            let output = redact_with(input, Some(home));
            assert!(
                !output.to_ascii_lowercase().contains(&secret.to_ascii_lowercase()),
                "输入 {input:?} 脱敏后仍包含 {secret:?}：{output:?}"
            );
            assert!(output.contains("<redacted>") || output.contains("%USERPROFILE%"));
        }
        // 正常文本不误伤。
        let normal = "依赖探测完成：8 项；token 读取失败（已回退默认）";
        assert_eq!(redact_with(normal, Some(home)), normal);

        // KEYDB 的 VUK 行整体脱敏。
        let keydb = "0x11223344556677889900AABBCCDDEEFF = 0xABCDEF0123456789 ; MKBv70";
        let redacted = redact_with(keydb, None);
        assert_eq!(redacted, "[redacted:keydb]");
        assert!(!redacted.contains("ABCDEF0123456789"));
    }

    #[test]
    fn export_writes_jsonl_and_text_via_validation() {
        let root = TempDir::new("log-export");
        let logger = test_logger(&root, 1_796_000_523);
        logger.record(LogLevel::Warn, "player", "播放失败", Some("code=1"));
        logger.record(LogLevel::Info, "app", "启动完成", None);

        let jsonl_path = root.path().join("out.jsonl");
        let dto = logger
            .export(jsonl_path.to_str().unwrap(), &[])
            .expect("export jsonl");
        assert_eq!(dto.path, jsonl_path.display().to_string());
        assert_eq!(dto.format, "jsonl");
        assert_eq!(dto.entries, 2);
        assert!(dto.bytes > 0);
        let text = fs::read_to_string(&jsonl_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        // 最旧在前。
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["message"], "播放失败");
        let last: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(last["message"], "启动完成");

        // 文本格式 + 覆盖已存在文件 + 不残留临时文件。
        let text_path = root.path().join("out.txt");
        fs::write(&text_path, "old").unwrap();
        let dto = logger
            .export(text_path.to_str().unwrap(), &[])
            .expect("export text");
        assert_eq!(dto.format, "text");
        let text = fs::read_to_string(&text_path).unwrap();
        assert!(text.contains("[WARN] player: 播放失败 | code=1"));
        assert!(!text.contains("old"));
        let leftovers: Vec<String> = fs::read_dir(root.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "原子写不得残留临时文件：{leftovers:?}");
    }

    #[test]
    fn export_path_validation_rejects_unsafe_targets() {
        let root = TempDir::new("log-export-guard");
        let logger = test_logger(&root, 1_000);
        logger.record(LogLevel::Info, "app", "line", None);
        let protected = root.mkdir("protected");
        let all_protected = vec![protected.clone()];

        let cases = vec![
            ("".to_string(), LOG_EXPORT_INVALID_PATH),
            ("relative.jsonl".to_string(), LOG_EXPORT_INVALID_PATH),
            (r"..\escape.jsonl".to_string(), LOG_EXPORT_INVALID_PATH),
            ("with\0nul.txt".to_string(), LOG_EXPORT_INVALID_PATH),
            (
                root.path().join("out.rs").display().to_string(),
                LOG_EXPORT_INVALID_PATH,
            ),
            (
                root.path()
                    .join("missing-dir")
                    .join("out.jsonl")
                    .display()
                    .to_string(),
                LOG_EXPORT_INVALID_PATH,
            ),
            (
                root.path().join(".hidden").display().to_string(),
                LOG_EXPORT_INVALID_PATH,
            ),
        ];
        for (path, code) in cases {
            let error = logger.export(&path, &all_protected).unwrap_err();
            assert_eq!(error.code, code, "路径 {path:?} 错误码");
        }
        // 受保护目录（即使扩展名合法）。
        let protected_file = protected.join("logs.txt");
        let error = logger.export(protected_file.to_str().unwrap(), &all_protected).unwrap_err();
        assert_eq!(error.code, LOG_EXPORT_PROTECTED_PATH);
        assert!(!protected_file.exists());

        // 日志目录自身拒绝导出（避免覆盖当前 JSONL）。
        let log_dir = logger.log_dir().unwrap();
        let error = logger
            .export(log_dir.join("copy.txt").to_str().unwrap(), &[])
            .unwrap_err();
        assert_eq!(error.code, LOG_EXPORT_PROTECTED_PATH);

        // 带引号的路径（资源管理器复制为路径）应可用。
        let quoted = format!("\"{}\"", root.path().join("quoted.jsonl").display());
        let dto = logger.export(&quoted, &[]).expect("quoted path export");
        assert!(Path::new(&dto.path).is_file());
    }

    #[test]
    fn clear_removes_memory_and_persisted_files() {
        let root = TempDir::new("log-clear");
        let dir = root.path().join("logs");
        let logger = Logger::new(LoggerConfig::for_test(dir.clone(), fixed_clock(1_796_000_523)));
        for index in 0..3 {
            logger.record(LogLevel::Info, "app", format!("entry {index}"), None);
        }
        assert!(dir.join("blushift-20261130.jsonl").is_file());
        let dto = logger.clear().expect("clear");
        assert_eq!(dto.cleared_entries, 3);
        assert_eq!(dto.deleted_files.len(), 1);
        assert!(logger.snapshot_all().is_empty());
        assert!(!dir.join("blushift-20261130.jsonl").is_file());
        // 清空后再记录会重新建文件。
        logger.record(LogLevel::Info, "app", "after clear", None);
        assert!(dir.join("blushift-20261130.jsonl").is_file());
        // 仅内存模式下 clear 也成功并给出提示。
        let memory = Logger::new(LoggerConfig::default());
        memory.record(LogLevel::Info, "app", "memory", None);
        let dto = memory.clear().expect("clear memory");
        assert_eq!(dto.cleared_entries, 1);
        assert!(dto.deleted_files.is_empty());
        assert!(dto.warning.is_some());
    }

    #[test]
    fn dto_serializes_camel_case_and_contract_fields() {
        let root = TempDir::new("log-dto");
        let logger = test_logger(&root, 1_796_000_523);
        logger.record(LogLevel::Error, "player", "失败", Some("code=1"));
        let dto = tail_dto(&logger, Some(5), Some("error"), Some("失败")).expect("dto");
        let value = serde_json::to_value(&dto).unwrap();
        for key in [
            "entries",
            "total",
            "matched",
            "limit",
            "capacity",
            "level",
            "query",
            "logDir",
            "persistent",
            "warning",
            "generatedAt",
        ] {
            assert!(value.get(key).is_some(), "缺少字段 {key}: {value}");
        }
        let entry = &value["entries"][0];
        for key in ["id", "ts", "level", "target", "message", "context"] {
            assert!(entry.get(key).is_some(), "条目缺少字段 {key}: {entry}");
        }
        assert_eq!(entry["level"], "error");
        assert_eq!(value["generatedAt"], "2026-11-30T01:02:03Z");

        let exported = LogsExportDto {
            path: r"D:\logs.jsonl".to_string(),
            format: "jsonl".to_string(),
            entries: 1,
            bytes: 10,
        };
        let value = serde_json::to_value(&exported).unwrap();
        assert!(value.get("path").is_some());
        assert!(value.get("bytes").is_some());

        let cleared = LogsClearDto {
            cleared_entries: 1,
            deleted_files: vec![r"D:\logs\a.jsonl".to_string()],
            warning: None,
        };
        let value = serde_json::to_value(&cleared).unwrap();
        assert!(value.get("clearedEntries").is_some());
        assert!(value.get("deletedFiles").is_some());

        let opened = LogsOpenDirDto {
            path: r"D:\logs".to_string(),
            message: "已打开".to_string(),
        };
        let value = serde_json::to_value(&opened).unwrap();
        assert_eq!(value["path"], r"D:\logs");
        assert_eq!(value["message"], "已打开");
    }

    #[test]
    fn ensure_dir_recreates_deleted_log_directory() {
        let root = TempDir::new("log-ensure-dir");
        let dir = root.path().join("logs");
        let logger = Logger::new(LoggerConfig::for_test(dir.clone(), fixed_clock(1_000)));
        logger.record(LogLevel::Info, "app", "before delete", None);
        fs::remove_dir_all(&dir).expect("删除日志目录");
        assert!(!dir.exists());
        let recreated = logger.ensure_dir().expect("重建日志目录");
        assert_eq!(recreated, dir);
        assert!(dir.is_dir());
        logger.record(LogLevel::Info, "app", "after recreate", None);
        assert!(dir.join("blushift-19700101.jsonl").is_file());
    }

    #[test]
    fn log_file_name_parsing_is_strict() {
        assert_eq!(
            parse_log_file_name("blushift-20261130.jsonl"),
            Some(("20261130".to_string(), 0))
        );
        assert_eq!(
            parse_log_file_name("blushift-20261130.1.jsonl"),
            Some(("20261130".to_string(), 1))
        );
        assert_eq!(parse_log_file_name("blushift-20261130.0.jsonl"), None);
        assert_eq!(parse_log_file_name("blushift-2026.jsonl"), None);
        assert_eq!(parse_log_file_name("other-20261130.jsonl"), None);
        assert_eq!(parse_log_file_name("blushift-20261130.log"), None);
        assert_eq!(parse_log_file_name("blushift-abcdefgh.jsonl"), None);
    }

    #[test]
    fn field_limits_and_target_sanitization() {
        let root = TempDir::new("log-limits");
        let logger = test_logger(&root, 1_000);
        let long = "x".repeat(MAX_FIELD_CHARS + 100);
        logger.record(LogLevel::Info, "tar\nget", long.as_str(), None);
        let entry = &logger.tail(Some(1), None, None)[0];
        assert_eq!(entry.target, "target", "控制字符必须被清洗");
        assert_eq!(entry.message.chars().count(), MAX_FIELD_CHARS + 1);
        assert!(entry.message.ends_with('…'));
        // 空 target 回退为 app。
        logger.record(LogLevel::Info, "", "x", None);
        assert_eq!(logger.tail(Some(1), None, None)[0].target, "app");
    }
}
