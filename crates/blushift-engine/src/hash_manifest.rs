//! R128：抓取后 SHA-256 清单（BD/DVD `.mkv` 与 CD FLAC/CUE/log 共用）。
//!
//! ## 目标（产品契约）
//!
//! - **成功抓取后**才允许生成清单；失败/部分完成/取消/verify 不通过都**不写**「成功清单」，
//!   由调用方按 [`ManifestSkip`] 明确展示原因（绝不静默）；
//! - **流式**：按 [`HASH_BUFFER_BYTES`]（1 MiB）分块读取，内存占用与文件大小无关；
//! - **可取消**：每个分块检查取消闭包；取消后不写任何清单（已抓取产物不受影响）；
//! - **原子写**：同目录临时文件 + `rename` 覆盖，避免半截清单；失败会清理临时文件；
//! - **Unicode/空格安全**：清单 UTF-8 无 BOM；相对文件名原样写（空格/中文/emoji 都不转义），
//!   但**无法无损转 UTF-8 的 Windows 文件名**（未配对代理）会拒绝写清单并给出原因，
//!   绝不用替换字符伪造哈希清单；
//! - **同目录多任务不互相覆盖**：视频输出目录使用聚合模式（[`ManifestOptions::aggregate`]）：
//!   读取已有 `SHA256SUMS.txt` 合并本次条目（同名以本次为准）、剔除已不存在的旧文件，
//!   全程有界跨进程锁（`.blushift-SHA256SUMS.lock`）串行化 read-merge-write；锁竞争超时
//!   时退化为 `SHA256SUMS.<jobId>.txt`（报告真实路径），绝不丢本次哈希；
//! - **哈希/写盘失败只降级为报告**（`error`/`warnings`），由调用方写 warning；**不伪造清单**。
//!
//! ## 格式（与 GNU coreutils 兼容）
//!
//! 每行 `<sha256> *<relative-name>`（64 位小写十六进制 + 单空格 + `*` + 文件名；即
//! `sha256sum -b` 的二进制模式）。用真实 `sha256sum -c` 验证过：任务书里的
//! `sha256  *filename`（两个空格再星号）**不是**合法格式（coreutils 会把 `*filename`
//! 当文件名字符，校验失败），因此这里采用单空格 + `*` 的标准写法。
//!
//! 清单**只有**校验行（不写注释/元数据行，避免 `sha256sum -c` 报格式错误）；生成时间/工具
//! 版本/大小由命令层结果 DTO 展示（见 `BdRipResultDto.manifest*` / `CdRipResultDto.manifest*`）。

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 清单文件名（输出目录内；稳定名，聚合更新）。
pub const MANIFEST_FILE_NAME: &str = "SHA256SUMS.txt";
/// 聚合模式跨进程锁文件名（输出目录内；生成完成后删除）。
pub const MANIFEST_LOCK_FILE_NAME: &str = ".blushift-SHA256SUMS.lock";
/// 哈希分块大小（1 MiB）。
pub const HASH_BUFFER_BYTES: usize = 1024 * 1024;
/// 原子写临时文件前缀（同目录；成功后 rename 为清单）。
const MANIFEST_TMP_PREFIX: &str = ".SHA256SUMS.tmp-";
/// 锁文件超过该时长视为崩溃残留（可安全清理）。
const LOCK_STALE_AFTER: Duration = Duration::from_secs(120);
/// 默认锁等待上限（有界；超时退化为 job 级清单）。
pub const DEFAULT_LOCK_WAIT: Duration = Duration::from_secs(5);
/// 锁等待轮询间隔。
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// 待写入清单的文件（本次任务确认成功的产物）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestFile {
    /// 与清单所在目录的相对路径（`/` 分隔；顶层文件即文件名）。
    pub relative_name: String,
    /// 绝对路径（读取用）。
    pub absolute_path: PathBuf,
    /// 字节数（进度/报告用；读取失败时以实际读到的字节为准）。
    pub size_bytes: u64,
}

/// 清单中的一条校验记录（写入后的最终形态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    /// 相对文件名（`/` 分隔；UTF-8）。
    pub relative_name: String,
    /// SHA-256（64 位小写十六进制）。
    pub sha256: String,
    /// 字节数。
    pub size_bytes: u64,
}

/// 未生成清单的明确原因（命令层转成中文说明；**绝不静默成功**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestSkip {
    /// 用户/设置在请求里关闭了清单生成。
    Disabled,
    /// 抓取终态不是 Success（失败/部分完成/取消）。
    NotSuccess,
    /// 没有可用于清单的产物。
    NoOutputs,
    /// 校验（AR/CTDB/repair 复核）未通过：不得生成「成功」清单。
    VerifyNotPassed(String),
    /// 哈希过程中用户取消（产物完整保留，只是不写清单）。
    Cancelled,
}

impl ManifestSkip {
    /// 稳定短标签（日志/DTO 用）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NotSuccess => "notSuccess",
            Self::NoOutputs => "noOutputs",
            Self::VerifyNotPassed(_) => "verifyNotPassed",
            Self::Cancelled => "cancelled",
        }
    }

    /// 面向用户的中文原因（可直接展示/复制）。
    pub fn message(&self) -> String {
        match self {
            Self::Disabled => "已在抓取设置中关闭「生成 SHA256 清单」".to_string(),
            Self::NotSuccess => "抓取未全部成功：不生成成功清单（已完成的产物保留，见结果）".to_string(),
            Self::NoOutputs => "没有可用于 SHA256 清单的产物".to_string(),
            Self::VerifyNotPassed(reason) => {
                format!("校验未通过（{reason}）：不生成成功清单；抓取产物已保留，请先复核")
            }
            Self::Cancelled => "已取消 SHA256 清单生成（已抓取产物不受影响）".to_string(),
        }
    }
}

/// 哈希进度（命令层转事件/进度条；`percent` 0..=100）。
#[derive(Debug, Clone, PartialEq)]
pub struct HashProgress {
    /// 当前文件序号（1 起）。
    pub file_index: usize,
    /// 文件总数。
    pub file_count: usize,
    /// 当前文件名（展示用）。
    pub file_name: String,
    /// 已哈希字节数（总）。
    pub bytes_hashed: u64,
    /// 计划哈希总字节数（元数据之和不含被取消部分）。
    pub bytes_total: u64,
    /// 总进度 0..=100。
    pub percent: f64,
}

/// 哈希/写清单失败分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashError {
    /// 用户取消（不写清单）。
    Cancelled,
    /// 读取/哈希失败（不写清单）。
    Io {
        /// 出错路径。
        path: PathBuf,
        /// 可复制原因。
        message: String,
    },
}

impl HashError {
    /// 中文说明。
    pub fn message(&self) -> String {
        match self {
            Self::Cancelled => "哈希阶段已取消".to_string(),
            Self::Io { path, message } => {
                format!("计算 SHA-256 失败（{}）：{message}", path.display())
            }
        }
    }
}

/// 清单生成报告（成功/跳过/失败都是明确状态；命令层原样映射 DTO/warning）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ManifestReport {
    /// 实际清单路径（成功时 `Some`；失败/跳过为 `None`）。
    pub path: Option<PathBuf>,
    /// 写入清单的最终条目（含聚合的其它任务条目；按文件名排序）。
    pub entries: Vec<ManifestEntry>,
    /// 本次任务实际哈希的字节数。
    pub bytes_hashed: u64,
    /// 本次任务哈希/写清单耗时。
    pub elapsed: Duration,
    /// 未生成清单的明确原因（`error` 为 `Some` 时表示尝试失败）。
    pub skipped: Option<ManifestSkip>,
    /// 哈希/写盘失败原因（只 warning，不影响已抓取产物；`None` = 无失败）。
    pub error: Option<String>,
    /// 非致命提示（锁竞争退化、清理失效旧条目等）。
    pub warnings: Vec<String>,
}

impl ManifestReport {
    /// 是否成功写入清单（可用于 UI 徽标）。
    pub fn written(&self) -> bool {
        self.path.is_some()
    }
}

/// [`generate_manifest`] 的输入选项。
pub struct ManifestOptions<'a> {
    /// 清单所在目录（视频输出目录 / CD 专辑目录）。
    pub output_dir: PathBuf,
    /// 本次确认成功的产物（**必须全部可读**；任一失败则整体不写清单）。
    pub files: Vec<ManifestFile>,
    /// 聚合模式（true = 合并已有 `SHA256SUMS.txt`；false = 直接覆盖单个专辑目录的清单）。
    pub aggregate: bool,
    /// 任务 id（锁竞争超时时的 job 级清单名 `SHA256SUMS.<jobId>.txt`）。
    pub job_id: String,
    /// 取消检查（每个 1 MiB 分块检查一次；取消 → 不写清单）。
    pub cancel: &'a dyn Fn() -> bool,
    /// 锁等待上限（默认 [`DEFAULT_LOCK_WAIT`]；单测可注入更短值）。
    pub lock_wait: Duration,
}

/// 流式计算文件 SHA-256（1 MiB 分块；每块检查取消）。
///
/// `on_chunk(bytes_done_in_file, file_total_bytes)` 在每个分块后回调（节流由调用方决定）。
pub fn hash_file_streaming(
    path: &Path,
    cancel: &dyn Fn() -> bool,
    on_chunk: &mut dyn FnMut(u64, u64),
) -> Result<String, HashError> {
    let io_error = |message: String| HashError::Io {
        path: path.to_path_buf(),
        message,
    };
    let mut file = fs::File::open(path).map_err(|error| io_error(error.to_string()))?;
    let total = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_BUFFER_BYTES];
    let mut done = 0u64;
    loop {
        if cancel() {
            return Err(HashError::Cancelled);
        }
        let read = file
            .read(&mut buffer)
            .map_err(|error| io_error(error.to_string()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        done = done.saturating_add(read as u64);
        on_chunk(done, total);
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// 生成/聚合清单（原子写；失败只返回报告，不写伪造清单）。
///
/// 行为：
/// 1. 逐个文件流式哈希（取消检查）；任一失败/取消 → `error`/`skipped`，**不写清单**；
/// 2. 聚合模式先取有界跨进程锁，读取已有清单合并（同名本次覆盖、剔除不存在旧文件）；
/// 3. 写同目录临时文件 → `rename` 覆盖目标；失败清理临时文件；
/// 4. 返回最终路径 / 条目 / 哈希字节数 / 提示。
pub fn generate_manifest(
    options: &ManifestOptions<'_>,
    on_progress: &mut dyn FnMut(HashProgress),
) -> ManifestReport {
    let started = Instant::now();
    let mut report = ManifestReport::default();
    if options.files.is_empty() {
        report.skipped = Some(ManifestSkip::NoOutputs);
        report.elapsed = started.elapsed();
        return report;
    }
    let file_count = options.files.len();
    let bytes_total: u64 = options.files.iter().map(|file| file.size_bytes).sum();
    let mut entries: Vec<ManifestEntry> = Vec::with_capacity(file_count);
    let mut bytes_hashed = 0u64;
    for (index, file) in options.files.iter().enumerate() {
        if (options.cancel)() {
            report.skipped = Some(ManifestSkip::Cancelled);
            report.bytes_hashed = bytes_hashed;
            report.elapsed = started.elapsed();
            return report;
        }
        // 每个文件开始先发一次进度（空文件也能显示阶段推进）。
        on_progress(HashProgress {
            file_index: index + 1,
            file_count,
            file_name: file.relative_name.clone(),
            bytes_hashed,
            bytes_total,
            percent: if bytes_total == 0 {
                0.0
            } else {
                (bytes_hashed as f64 / bytes_total as f64 * 100.0).clamp(0.0, 100.0)
            },
        });
        // 进度节流：文件内按 1% 或 8 MiB 粒度回调，避免大视频每块都发事件。
        let mut last_emitted_percent = -1.0_f64;
        let mut last_emitted_bytes = 0u64;
        let mut on_chunk = |file_done: u64, _file_total: u64| {
            let total_done = bytes_hashed.saturating_add(file_done);
            let percent = if bytes_total == 0 {
                0.0
            } else {
                (total_done as f64 / bytes_total as f64 * 100.0).clamp(0.0, 100.0)
            };
            let emit = percent - last_emitted_percent >= 1.0
                || total_done.saturating_sub(last_emitted_bytes) >= 8 * 1024 * 1024
                || file_done == file.size_bytes;
            if emit {
                last_emitted_percent = percent;
                last_emitted_bytes = total_done;
                on_progress(HashProgress {
                    file_index: index + 1,
                    file_count,
                    file_name: file.relative_name.clone(),
                    bytes_hashed: total_done,
                    bytes_total,
                    percent,
                });
            }
        };
        match hash_file_streaming(&file.absolute_path, options.cancel, &mut on_chunk) {
            Ok(sha256) => {
                bytes_hashed = bytes_hashed.saturating_add(file.size_bytes);
                entries.push(ManifestEntry {
                    relative_name: file.relative_name.clone(),
                    sha256,
                    size_bytes: file.size_bytes,
                });
            }
            Err(HashError::Cancelled) => {
                report.skipped = Some(ManifestSkip::Cancelled);
                report.bytes_hashed = bytes_hashed;
                report.elapsed = started.elapsed();
                return report;
            }
            Err(error) => {
                report.bytes_hashed = bytes_hashed;
                report.error = Some(error.message());
                report.elapsed = started.elapsed();
                return report;
            }
        }
    }
    report.bytes_hashed = bytes_hashed;
    if (options.cancel)() {
        report.skipped = Some(ManifestSkip::Cancelled);
        report.elapsed = started.elapsed();
        return report;
    }

    let (target, lock, lock_warning) = match manifest_target(options) {
        Ok(value) => value,
        Err(error) => {
            report.error = Some(error);
            report.elapsed = started.elapsed();
            return report;
        }
    };
    if let Some(warning) = lock_warning {
        report.warnings.push(warning);
    }
    // 聚合模式：合并已有清单（同名以本次为准；剔除已不存在的旧条目）。
    if options.aggregate {
        match read_existing_manifest(&options.output_dir) {
            Ok(existing) => {
                let stale = merge_entries(&mut entries, existing, &options.output_dir);
                if stale > 0 {
                    report.warnings.push(format!(
                        "S256 清单聚合：已移除 {stale} 条指向不存在文件的旧记录"
                    ));
                }
            }
            Err(error) => {
                // 已有清单读取失败不阻断本次写清单（旧内容无法保留，需显式提示）。
                report.warnings.push(format!(
                    "读取已有 {MANIFEST_FILE_NAME} 失败（将以本次结果重写，不保留旧条目）：{error}"
                ));
            }
        }
    }
    entries.sort_by(|left, right| {
        left.relative_name
            .to_lowercase()
            .cmp(&right.relative_name.to_lowercase())
            .then_with(|| left.relative_name.cmp(&right.relative_name))
    });
    match write_manifest_atomic(&target, &entries) {
        Ok(()) => {
            report.path = Some(target);
            report.entries = entries;
        }
        Err(error) => {
            report.error = Some(format!("写入 {MANIFEST_FILE_NAME} 失败（原子写已回滚）：{error}"));
        }
    }
    drop(lock);
    report.elapsed = started.elapsed();
    report
}

/// 清单目标路径与（可选）聚合锁。
///
/// 聚合模式：尝试 [`MANIFEST_LOCK_FILE_NAME`] 有界等待；超时退化为
/// `SHA256SUMS.<jobId>.txt`（非聚合、无需锁），并在报告 warning 说明。
fn manifest_target(
    options: &ManifestOptions<'_>,
) -> Result<(PathBuf, Option<ManifestLock>, Option<String>), String> {
    let default_target = options.output_dir.join(MANIFEST_FILE_NAME);
    if !options.aggregate {
        return Ok((default_target, None, None));
    }
    match ManifestLock::acquire(&options.output_dir, options.lock_wait) {
        Ok(lock) => Ok((default_target, Some(lock), None)),
        Err(reason) => {
            let job = sanitize_job_id(&options.job_id);
            let fallback = options
                .output_dir
                .join(format!("SHA256SUMS.{job}.txt"));
            Ok((
                fallback,
                None,
                Some(format!(
                    "聚合清单锁竞争失败（{reason}）：本次写入任务级清单 SHA256SUMS.{job}.txt，\
                     不覆盖其它任务的 SHA256SUMS.txt"
                )),
            ))
        }
    }
}

/// 聚合锁（RAII：Drop 删除锁文件）。
struct ManifestLock {
    path: PathBuf,
}

impl ManifestLock {
    /// 有界获取锁；超时返回可展示原因。
    fn acquire(output_dir: &Path, wait: Duration) -> Result<Self, String> {
        let path = output_dir.join(MANIFEST_LOCK_FILE_NAME);
        let started = Instant::now();
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    let _ = write!(
                        file,
                        "pid={} at={}",
                        std::process::id(),
                        iso8601_now()
                    );
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    // 崩溃残留锁：超过阈值且有权限时清理，再重试。
                    if is_stale_lock(&path) {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if started.elapsed() >= wait {
                        return Err(format!(
                            "等待清单锁超时（{} 已被占用 {}ms）",
                            path.display(),
                            started.elapsed().as_millis()
                        ));
                    }
                    std::thread::sleep(LOCK_RETRY_INTERVAL);
                }
                Err(error) => return Err(format!("创建清单锁失败（{}）：{error}", path.display())),
            }
        }
    }
}

impl Drop for ManifestLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// 锁文件是否为崩溃残留（mtime 超过 [`LOCK_STALE_AFTER`]）。
fn is_stale_lock(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age >= LOCK_STALE_AFTER)
}

/// 原子写清单：同目录临时文件 → fsync → rename 覆盖。
fn write_manifest_atomic(target: &Path, entries: &[ManifestEntry]) -> std::io::Result<()> {
    let directory = target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    let temp = directory.join(format!(
        "{MANIFEST_TMP_PREFIX}{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp)?;
        for entry in entries {
            writeln!(file, "{} *{}", entry.sha256, entry.relative_name)?;
        }
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    match fs::rename(&temp, target) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// 读取已有清单（无效行忽略；返回 `(sha256, relative_name)`）。
fn read_existing_manifest(output_dir: &Path) -> std::io::Result<Vec<(String, String)>> {
    let path = output_dir.join(MANIFEST_FILE_NAME);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(parse_manifest_lines(&text))
}

/// 解析 GNU 风格清单行（64 hex + 空格/星号 + 名字；无法解析的行忽略）。
fn parse_manifest_lines(text: &str) -> Vec<(String, String)> {
    let mut parsed = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // GNU 对含特殊字符的文件名用前导 `\` 转义；本模块自己从不写出该形式，
        // 读取时保守剥离前导 `\` 并按原样名字处理（不猜测反转义）。
        let line = line.strip_prefix('\\').unwrap_or(line);
        let Some(space) = line.find(' ') else {
            continue;
        };
        let digest = &line[..space];
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let mut rest = line[space..].trim_start_matches(' ');
        if let Some(stripped) = rest.strip_prefix('*') {
            rest = stripped;
        }
        let name = rest.trim_end_matches('\r');
        if name.is_empty() {
            continue;
        }
        parsed.push((digest.to_ascii_lowercase(), name.to_string()));
    }
    parsed
}

/// 合并已有条目：同名（Windows 大小写不敏感）以本次为准；剔除已不存在文件。
/// 返回被剔除的失效条目数。
fn merge_entries(
    current: &mut Vec<ManifestEntry>,
    existing: Vec<(String, String)>,
    output_dir: &Path,
) -> usize {
    let mut merged: BTreeMap<String, ManifestEntry> = BTreeMap::new();
    let mut stale = 0usize;
    for (sha256, name) in existing {
        let path = output_dir.join(&name);
        if !path.is_file() {
            stale += 1;
            continue;
        }
        let key = name.to_lowercase();
        let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        merged.insert(
            key,
            ManifestEntry {
                relative_name: name,
                sha256,
                size_bytes: size,
            },
        );
    }
    for entry in current.drain(..) {
        merged.insert(entry.relative_name.to_lowercase(), entry);
    }
    *current = merged.into_values().collect();
    stale
}

/// 由绝对路径构造与输出目录的相对名（`/` 分隔；UTF-8 无损，否则拒绝）。
pub fn relative_name_for(output_dir: &Path, path: &Path) -> Result<String, String> {
    let relative = path.strip_prefix(output_dir).map_err(|_| {
        format!(
            "产物不在输出目录内（无法生成相对路径）：{}（输出目录 {}）",
            path.display(),
            output_dir.display()
        )
    })?;
    let mut parts: Vec<String> = Vec::new();
    for component in relative.components() {
        let raw = component.as_os_str();
        let Some(text) = raw.to_str() else {
            return Err(format!(
                "产物文件名不是有效 UTF-8（无法无损写入清单，拒绝用替换字符伪造）：{}",
                raw.to_string_lossy()
            ));
        };
        if text.is_empty() || text == "." || text == ".." {
            return Err(format!("产物相对路径非法：{}", path.display()));
        }
        if text.chars().any(|ch| ch == '\n' || ch == '\r' || ch == '\0') {
            return Err(format!("产物文件名含控制字符，拒绝写入清单：{text:?}"));
        }
        parts.push(text.to_string());
    }
    if parts.is_empty() {
        return Err(format!("产物路径为空：{}", path.display()));
    }
    Ok(parts.join("/"))
}

/// 列出目录下的普通文件（不含清单/锁/临时文件；按文件名排序）。
pub fn list_regular_files(directory: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            // 非 UTF-8 文件名不能写清单；由 `relative_name_for` 在构造条目时再次拒绝，
            // 这里保留路径让调用方得到明确原因。
            let metadata = entry.metadata()?;
            if metadata.is_file() {
                files.push(entry.path());
            }
            continue;
        };
        if name_text == MANIFEST_FILE_NAME
            || name_text == MANIFEST_LOCK_FILE_NAME
            || name_text.starts_with(MANIFEST_TMP_PREFIX)
        {
            continue;
        }
        let metadata = entry.metadata()?;
        if metadata.is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

/// 把任务 id 规范化成安全文件名片段（只保留字母/数字/`-`/`_`）。
fn sanitize_job_id(job_id: &str) -> String {
    let sanitized: String = job_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
        .take(64)
        .collect();
    if sanitized.is_empty() {
        "job".to_string()
    } else {
        sanitized
    }
}

/// UTC ISO-8601（锁文件内容/诊断用；不依赖 chrono）。
fn iso8601_now() -> String {
    crate::deps::manifest::system_time_to_iso8601(SystemTime::now())
}

/// 小写十六进制。
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

// ── SHA-256（内联实现，与 `cd::log` 同一算法；避免依赖私有模块/重复引入 crate）──

/// 流式 SHA-256（FIPS 180-4；只在本模块内部使用）。
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffered: usize,
    length: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buffered: 0,
            length: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (self.buffer.len() - self.buffered).min(data.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&data[..take]);
            self.buffered += take;
            data = &data[take..];
            if self.buffered == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffered = 0;
            }
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.length.wrapping_mul(8);
        self.buffer[self.buffered] = 0x80;
        self.buffered += 1;
        if self.buffered > 56 {
            for slot in &mut self.buffer[self.buffered..] {
                *slot = 0;
            }
            let block = self.buffer;
            self.compress(&block);
            self.buffered = 0;
        }
        for slot in &mut self.buffer[self.buffered..56] {
            *slot = 0;
        }
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);
        let mut output = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            output[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        output
    }

    #[allow(clippy::too_many_lines)]
    fn compress(&mut self, block: &[u8; 64]) {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut w = [0u32; 64];
        for index in 0..16 {
            w[index] = u32::from_be_bytes([
                block[index * 4],
                block[index * 4 + 1],
                block[index * 4 + 2],
                block[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(prefix: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let sequence = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "blushift-r128-{prefix}-{}-{sequence}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("创建测试目录");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.path.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("创建父目录");
            }
            fs::write(&path, bytes).expect("写测试文件");
            path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn no_cancel() -> impl Fn() -> bool {
        || false
    }

    fn file(path: &Path, output_dir: &Path) -> ManifestFile {
        ManifestFile {
            relative_name: relative_name_for(output_dir, path).expect("相对名"),
            absolute_path: path.to_path_buf(),
            size_bytes: fs::metadata(path).map(|meta| meta.len()).unwrap_or(0),
        }
    }

    fn read_manifest(dir: &Path) -> String {
        fs::read_to_string(dir.join(MANIFEST_FILE_NAME)).expect("清单存在")
    }

    #[test]
    fn sha256_stream_matches_known_vectors_and_reports_bytes() {
        let dir = TestDir::new("vectors");
        let empty = dir.write("empty.bin", b"");
        let abc = dir.write("abc.bin", b"abc");
        let cancel = no_cancel();
        let mut chunks = Vec::new();
        assert_eq!(
            hash_file_streaming(&empty, &cancel, &mut |done, total| chunks.push((done, total)))
                .expect("空文件"),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            chunks,
            Vec::<(u64, u64)>::new(),
            "空文件没有分块，不应回调进度：{chunks:?}"
        );
        let mut chunks = Vec::new();
        assert_eq!(
            hash_file_streaming(&abc, &cancel, &mut |done, total| chunks.push((done, total)))
                .expect("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(chunks, vec![(3, 3)], "abc 一次读取即回调");
        assert!(matches!(
            hash_file_streaming(&dir.path().join("missing.bin"), &cancel, &mut |_, _| {}),
            Err(HashError::Io { .. })
        ));
    }

    #[test]
    fn sha256_matches_multi_block_payload() {
        let dir = TestDir::new("multiblock");
        let payload: Vec<u8> = (0..(HASH_BUFFER_BYTES * 2 + 12345))
            .map(|index| (index % 251) as u8)
            .collect();
        let path = dir.write("big.bin", &payload);
        let expected = crate::cd::log::sha256_hex(&payload);
        let mut progress = Vec::new();
        let hash = hash_file_streaming(&path, &no_cancel(), &mut |done, total| {
            progress.push((done, total));
        })
        .expect("大文件哈希");
        assert_eq!(hash, expected);
        assert_eq!(progress.last().copied(), Some((payload.len() as u64, payload.len() as u64)));
        assert!(progress.len() >= 3, "1 MiB 分块应多次回调：{}", progress.len());
    }

    #[test]
    fn manifest_file_is_utf8_gnu_binary_format_and_no_tmp_leftover() {
        let dir = TestDir::new("format");
        let unicode = dir.write("标题 01 [测试].mkv", b"unicode-payload");
        let files = vec![file(&unicode, dir.path())];
        let cancel = no_cancel();
        let options = ManifestOptions {
            output_dir: dir.path().to_path_buf(),
            files,
            aggregate: false,
            job_id: "job-format".to_string(),
            cancel: &cancel,
            lock_wait: Duration::from_millis(100),
        };
        let mut seen_progress = Vec::new();
        let report = generate_manifest(&options, &mut |progress| seen_progress.push(progress));
        assert!(report.written(), "{report:?}");
        assert!(report.error.is_none(), "{report:?}");
        assert!(seen_progress.iter().any(|progress| progress.percent >= 100.0));
        let text = read_manifest(dir.path());
        let expected_sha = crate::cd::log::sha256_hex(b"unicode-payload");
        assert_eq!(text, format!("{expected_sha} *标题 01 [测试].mkv\n"));
        assert!(!text.starts_with('\u{feff}'), "清单不得写 UTF-8 BOM");
        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].size_bytes, 15);
        // 不允许残留临时文件。
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("列目录")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(MANIFEST_TMP_PREFIX))
            .collect();
        assert!(leftovers.is_empty(), "原子写不得留下临时文件：{leftovers:?}");
        // 解析器可回读（聚合基础）。
        assert_eq!(
            parse_manifest_lines(&text),
            vec![(expected_sha, "标题 01 [测试].mkv".to_string())]
        );
    }

    #[test]
    fn hash_failure_does_not_write_manifest() {
        let dir = TestDir::new("hash-fail");
        let good = dir.write("good.mkv", b"good");
        let missing = ManifestFile {
            relative_name: "missing.mkv".to_string(),
            absolute_path: dir.path().join("missing.mkv"),
            size_bytes: 3,
        };
        let files = vec![file(&good, dir.path()), missing];
        let cancel = no_cancel();
        let options = ManifestOptions {
            output_dir: dir.path().to_path_buf(),
            files,
            aggregate: false,
            job_id: "job-hash-fail".to_string(),
            cancel: &cancel,
            lock_wait: Duration::from_millis(100),
        };
        let report = generate_manifest(&options, &mut |_| {});
        assert!(report.path.is_none(), "{report:?}");
        assert!(report.error.is_some(), "哈希失败必须给明确错误：{report:?}");
        assert!(!dir.path().join(MANIFEST_FILE_NAME).exists(), "失败不得写清单");
    }

    #[test]
    fn cancel_during_hashing_skips_manifest_without_failure_file() {
        let dir = TestDir::new("cancel");
        let file_path = dir.write("a.mkv", &vec![7u8; HASH_BUFFER_BYTES + 1]);
        let files = vec![file(&file_path, dir.path())];
        let calls = std::sync::atomic::AtomicU64::new(0);
        let cancel = || calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 1;
        let options = ManifestOptions {
            output_dir: dir.path().to_path_buf(),
            files,
            aggregate: false,
            job_id: "job-cancel".to_string(),
            cancel: &cancel,
            lock_wait: Duration::from_millis(100),
        };
        let report = generate_manifest(&options, &mut |_| {});
        assert_eq!(report.skipped, Some(ManifestSkip::Cancelled), "{report:?}");
        assert!(report.error.is_none(), "{report:?}");
        assert!(!dir.path().join(MANIFEST_FILE_NAME).exists(), "取消不得写清单");
    }

    #[test]
    fn aggregate_merges_jobs_and_prunes_missing_entries() {
        let dir = TestDir::new("aggregate");
        let first = dir.write("title_t00.mkv", b"first")
            ;
        let cancel = no_cancel();
        let run = |files: Vec<ManifestFile>| {
            let options = ManifestOptions {
                output_dir: dir.path().to_path_buf(),
                files,
                aggregate: true,
                job_id: "job-1".to_string(),
                cancel: &cancel,
                lock_wait: Duration::from_millis(200),
            };
            generate_manifest(&options, &mut |_| {})
        };
        let report = run(vec![file(&first, dir.path())]);
        assert!(report.written(), "{report:?}");
        let second = dir.write("title_t01.mkv", b"second");
        let report = run(vec![file(&second, dir.path())]);
        assert!(report.written(), "{report:?}");
        assert_eq!(report.entries.len(), 2, "第二次任务必须保留第一条：{report:?}");
        let text = read_manifest(dir.path());
        assert!(text.contains("title_t00.mkv"));
        assert!(text.contains("title_t01.mkv"));
        // 同名覆盖（内容变化）→ 记录更新且不重复。
        let updated_first = dir.write("title_t00.mkv", b"first-updated");
        let report = run(vec![file(&updated_first, dir.path())]);
        assert_eq!(report.entries.len(), 2, "{report:?}");
        let text = read_manifest(dir.path());
        let expected = crate::cd::log::sha256_hex(b"first-updated");
        assert!(
            text.lines().any(|line| line == format!("{expected} *title_t00.mkv")),
            "同名必须原子更新为新哈希：{text}"
        );
        // 删除文件后再聚合 → 失效旧条目被剔除。
        fs::remove_file(&second).expect("删除 second");
        let third = dir.write("title_t02.mkv", b"third");
        let report = run(vec![file(&third, dir.path())]);
        assert!(report.written(), "{report:?}");
        let text = read_manifest(dir.path());
        assert!(!text.contains("title_t01.mkv"), "不存在文件必须剔除：{text}");
        assert!(text.contains("title_t00.mkv") && text.contains("title_t02.mkv"));
        assert!(
            report.warnings.iter().any(|warning| warning.contains("已移除")),
            "{report:?}"
        );
        // 锁文件必须清理。
        assert!(!dir.path().join(MANIFEST_LOCK_FILE_NAME).exists());
    }

    #[test]
    fn repeated_job_with_lock_held_falls_back_to_job_manifest() {
        let dir = TestDir::new("lock-fallback");
        let first = dir.write("a.mkv", b"a");
        // 人为占用锁：聚合生成应退化为 SHA256SUMS.<jobId>.txt 并提示，不阻塞丢数据。
        let lock_path = dir.path().join(MANIFEST_LOCK_FILE_NAME);
        fs::write(&lock_path, "pid=test").expect("写锁文件");
        let cancel = no_cancel();
        let options = ManifestOptions {
            output_dir: dir.path().to_path_buf(),
            files: vec![file(&first, dir.path())],
            aggregate: true,
            job_id: "job-42".to_string(),
            cancel: &cancel,
            lock_wait: Duration::from_millis(80),
        };
        let report = generate_manifest(&options, &mut |_| {});
        assert!(report.written(), "{report:?}");
        assert_eq!(
            report.path.as_deref(),
            Some(dir.path().join("SHA256SUMS.job-42.txt").as_path())
        );
        assert!(report.warnings.iter().any(|warning| warning.contains("超时")), "{report:?}");
        assert!(!dir.path().join(MANIFEST_FILE_NAME).exists());
        let _ = fs::remove_file(&lock_path);
    }

    #[test]
    fn duplicate_tasks_in_same_directory_do_not_overwrite_hashes() {
        let dir = TestDir::new("duplicate");
        let a = dir.write("a.mkv", b"aaa");
        let b = dir.write("b.mkv", b"bbb");
        let cancel = no_cancel();
        let run = |files: Vec<ManifestFile>| {
            let options = ManifestOptions {
                output_dir: dir.path().to_path_buf(),
                files,
                aggregate: true,
                job_id: "job".to_string(),
                cancel: &cancel,
                lock_wait: Duration::from_millis(200),
            };
            generate_manifest(&options, &mut |_| {})
        };
        run(vec![file(&a, dir.path())]);
        let report = run(vec![file(&b, dir.path())]);
        assert_eq!(report.entries.len(), 2);
        let text = read_manifest(dir.path());
        let sha_a = crate::cd::log::sha256_hex(b"aaa");
        let sha_b = crate::cd::log::sha256_hex(b"bbb");
        assert!(text.contains(&format!("{sha_a} *a.mkv")));
        assert!(text.contains(&format!("{sha_b} *b.mkv")));
    }

    #[test]
    fn non_utf8_file_name_is_rejected_without_manifest() {
        // Windows 才能构造「未配对代理」文件名；其它平台跳过（CI 为 Windows）。
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt as _;
            let dir = TestDir::new("non-utf8");
            let raw_name: Vec<u16> = vec![0xD800, b'x' as u16]; // 孤立高代理
            let os_name = std::ffi::OsString::from_wide(&raw_name);
            let path = dir.path().join(&os_name);
            fs::write(&path, b"x").expect("写非 UTF-8 名文件");
            let error = relative_name_for(dir.path(), &path).expect_err("必须拒绝");
            assert!(error.contains("UTF-8"), "{error}");
            assert!(!dir.path().join(MANIFEST_FILE_NAME).exists());
        }
    }

    #[test]
    fn list_regular_files_excludes_manifest_and_lock() {
        let dir = TestDir::new("listing");
        dir.write("a.mkv", b"a");
        dir.write("b.mkv", b"b");
        fs::write(dir.path().join(MANIFEST_FILE_NAME), "old").expect("写旧清单");
        fs::write(dir.path().join(MANIFEST_LOCK_FILE_NAME), "lock").expect("写锁");
        fs::create_dir_all(dir.path().join("subdir")).expect("创建子目录");
        let files = list_regular_files(dir.path()).expect("列文件");
        let names: Vec<String> = files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.mkv", "b.mkv"]);
    }
}
