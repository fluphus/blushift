//! 依赖下载器：HTTP 抽象 + ureq 实现 + 流式下载/断点续传/重试 + SHA256/大小校验。
//!
//! 为什么单独抽象 [`HttpFetcher`]：
//! - 生产用 [`UreqFetcher`]（ureq 3 + rustls，同步阻塞，只允许下载到**调用方给的 staging 路径**）；
//! - 单测用 [`MockFetcher`]（`#[cfg(test)]`）返回预置字节/错误，**零网络、零真实下载**；
//! - 安装器/命令层只依赖 trait，拿不到 socket，因此 `cargo test --lib` 里不可能意外联网。
//!
//! 安全与正确性约定（R34）：
//! - 固定版本资产必须同时给 `size` 与 `sha256`，两者都在本模块内校验，任何一项不符即失败；
//! - **响应头长度交叉校验**（R40）：即使调用方没有 `expected_size`，EOF 后也要核对 200 的
//!   `Content-Length` 与 206 的 `Content-Range` 区间/总长；截断响应（TCP FIN）绝不当成功；
//! - 下载写入调用方提供的 **staging 文件**（不是最终安装目录）；失败不会污染已安装目标；
//! - 断点续传用 `Range: bytes=N-`；服务器忽略 Range（回 200）或区间不匹配时自动从头重下；
//! - 哈希采用流式 SHA-256（`sha2` crate）：续传时先补算已有前缀，不把大文件读进内存；
//! - 失败清理策略：哈希不符/超过预期大小 → **删除**（不可续传的坏文件）；
//!   网络中断 → 保留 partial（下次可续传），由 staging 生命周期兜底清理。

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// 生产下载的 User-Agent（GitHub/Adoptium 都要求可识别 UA，避免被限流/拒绝）。
pub const USER_AGENT: &str = concat!("Blushift/", env!("CARGO_PKG_VERSION"), " (deps-installer)");
/// 连接（含 TLS 握手）超时。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 单次 socket 读超时（大文件不能用「整请求超时」，否则慢速网络必然失败）。
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// 默认读写缓冲（也是进度回调的最小粒度）。
pub const DEFAULT_CHUNK_SIZE: usize = 256 * 1024;

/// 一次 GET 请求的可选断点范围（`Range: bytes=<start>-[end]`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// 起始字节（0 基，含）。
    pub start: u64,
    /// 结束字节（含）；`None` 表示到文件末尾。
    pub end_inclusive: Option<u64>,
}

impl ByteRange {
    /// 从 `start` 到文件末尾。
    pub const fn from(start: u64) -> Self {
        Self {
            start,
            end_inclusive: None,
        }
    }

    /// `Range` 请求头的值（`bytes=123-` / `bytes=0-99`）。
    pub fn header_value(&self) -> String {
        match self.end_inclusive {
            Some(end) => format!("bytes={}-{}", self.start, end),
            None => format!("bytes={}-", self.start),
        }
    }
}

/// `Content-Range` 响应头（仅 206 有意义）：`bytes 200-1000/1234`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    /// 本次响应体起始字节（含）。
    pub start: u64,
    /// 本次响应体结束字节（含）。
    pub end: u64,
    /// 资源总大小；`*` 时为 `None`。
    pub total: Option<u64>,
}

impl ContentRange {
    /// 解析 `Content-Range`；格式非法返回 `None`（调用方按「无区间信息」处理）。
    pub fn parse(value: &str) -> Option<Self> {
        let rest = value.trim().strip_prefix("bytes")?.trim_start();
        let (range, total) = rest.split_once('/')?;
        let (start, end) = range.trim().split_once('-')?;
        let start = start.trim().parse::<u64>().ok()?;
        let end = end.trim().parse::<u64>().ok()?;
        if end < start {
            return None;
        }
        let total = if total.trim() == "*" {
            None
        } else {
            Some(total.trim().parse::<u64>().ok()?)
        };
        Some(Self { start, end, total })
    }
}

/// 一次 GET 响应（与具体 HTTP 客户端无关的最小信息集）。
pub struct FetchResponse {
    /// HTTP 状态码（200/206/404/...）。
    pub status: u16,
    /// `Content-Length`（对 206 是本次区间长度，不是总大小）。
    pub content_length: Option<u64>,
    /// 解析后的 `Content-Range`。
    pub content_range: Option<ContentRange>,
    /// `Content-Type` 响应头（R67：识别代理/登录页劫持返回的 `text/html`）。
    pub content_type: Option<String>,
    /// 响应体流（调用方按块读取；读错误视为可重试的网络中断）。
    pub body: Box<dyn Read>,
}

impl fmt::Debug for FetchResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `body`（trait object）不实现 Debug，这里只打印协议元信息。
        formatter
            .debug_struct("FetchResponse")
            .field("status", &self.status)
            .field("content_length", &self.content_length)
            .field("content_range", &self.content_range)
            .field("content_type", &self.content_type)
            .finish_non_exhaustive()
    }
}

/// HTTP 传输错误：只有「没拿到响应」才算错误（4xx/5xx 是正常响应，由下载器按状态码分类）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchError {
    message: String,
}

impl FetchError {
    /// 构造传输错误。
    pub fn transport(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// 错误描述。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "下载请求失败：{}", self.message)
    }
}

impl std::error::Error for FetchError {}

/// HTTP 传输层抽象（同步 GET，可选 Range）。
///
/// 实现必须 `Send + Sync`（安装器会被 `spawn_blocking` 在线程池里调用）。约定：
/// 4xx/5xx **不要**映射成 [`FetchError`]，原样放进 [`FetchResponse::status`]。
pub trait HttpFetcher: Send + Sync {
    /// GET `url`；`range` 为 `Some` 时附加 `Range` 头。
    fn get(&self, url: &str, range: Option<ByteRange>) -> Result<FetchResponse, FetchError>;
}

/// 生产用下载器：ureq 3 + rustls。
///
/// - 关闭 `http_status_as_error`（404/416/503 都要作为响应交给下载器分类）；
/// - 禁用自动压缩（追加 `Accept-Encoding: identity`）：zip 资产必须按字节原样落盘，
///   否则 `Content-Length`/SHA256 都会失真；
/// - 只设「连接超时 + 单次读超时」，不设整请求超时（65MB 在慢网下需要数分钟）。
#[derive(Debug, Clone)]
pub struct UreqFetcher {
    agent: ureq::Agent,
}

impl UreqFetcher {
    /// 默认超时。
    pub fn new() -> Self {
        Self::with_timeouts(DEFAULT_CONNECT_TIMEOUT, DEFAULT_READ_TIMEOUT)
    }

    /// 自定义连接/单次读超时（测试只构造、不发请求）。
    pub fn with_timeouts(connect_timeout: Duration, read_timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // 只允许 HTTPS（含重定向）：302 降级到明文 HTTP 会把资产 SHA256 之外的元数据暴露给
            // 中间人，固定版本资产必须端到端加密（R40 Nit）。
            .https_only(true)
            .user_agent(USER_AGENT)
            .timeout_connect(Some(connect_timeout))
            .timeout_per_read(Some(read_timeout))
            .build();
        Self {
            agent: config.into(),
        }
    }
}

impl Default for UreqFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpFetcher for UreqFetcher {
    fn get(&self, url: &str, range: Option<ByteRange>) -> Result<FetchResponse, FetchError> {
        let mut request = self
            .agent
            .get(url)
            // 二进制资产不接受服务端压缩（会破坏字节数与哈希）。
            .header("Accept-Encoding", "identity");
        if let Some(range) = range {
            request = request.header("Range", &range.header_value());
        }

        let response = request
            .call()
            .map_err(|error| FetchError::transport(format!("GET {url} 失败：{error}")))?;

        let status = response.status().as_u16();
        let content_length = response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok());
        let content_range = response
            .headers()
            .get("content-range")
            .and_then(|value| value.to_str().ok())
            .and_then(ContentRange::parse);
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_string());

        let (_parts, body) = response.into_parts();
        Ok(FetchResponse {
            status,
            content_length,
            content_range,
            content_type,
            body: Box::new(body.into_reader()),
        })
    }
}

/// 下载请求（固定版本资产：URL + 期望大小 + 期望 SHA256）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadRequest<'a> {
    /// 下载 URL。
    pub url: &'a str,
    /// 期望字节数（`None` = 服务器说了算；固定版本资产不允许为空）。
    pub expected_size: Option<u64>,
    /// 期望 SHA256（小写/大写 hex 均可；`None` = 只下载不校验，仅限用户显式选择的数据组件）。
    pub expected_sha256: Option<&'a str>,
}

impl<'a> DownloadRequest<'a> {
    /// 只带 URL 的请求（不校验；生产安装器不要这么用）。
    pub const fn new(url: &'a str) -> Self {
        Self {
            url,
            expected_size: None,
            expected_sha256: None,
        }
    }

    /// 带完整校验信息的请求。
    pub const fn verified(
        url: &'a str,
        expected_size: Option<u64>,
        expected_sha256: Option<&'a str>,
    ) -> Self {
        Self {
            url,
            expected_size,
            expected_sha256,
        }
    }
}

/// 下载行为配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOptions {
    /// 最大尝试次数（含首次；1 = 不重试）。
    pub max_attempts: u32,
    /// 重试基础退避（线性递增；测试用 `Duration::ZERO` 避免 sleep）。
    pub retry_delay: Duration,
    /// 读缓冲/进度粒度。
    pub chunk_size: usize,
    /// 是否允许断点续传（`false` 时每次从 0 重下）。
    pub allow_resume: bool,
    /// 额外大小上限（`None` = 只用 `expected_size` 做上限）。
    pub max_bytes: Option<u64>,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            retry_delay: Duration::from_millis(500),
            chunk_size: DEFAULT_CHUNK_SIZE,
            allow_resume: true,
            max_bytes: None,
        }
    }
}

/// 一次成功下载的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadReport {
    /// 最终文件字节数。
    pub bytes: u64,
    /// 文件 SHA256（小写 hex；即使未要求校验也会计算并返回）。
    pub sha256: String,
    /// 本次从多少字节处续传（0 = 完整下载）。
    pub resumed_from: u64,
    /// 实际尝试次数。
    pub attempts: u32,
}

/// 多源尝试失败记录（`AllMirrorsFailed` 的结构化明细；UI「复制详细诊断」用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorAttempt {
    /// 失败地址。
    pub url: String,
    /// 结构化错误类型（`errorKind`：与 `DownloadError::error_kind` 一致）。
    pub error_kind: &'static str,
    /// 中文错误摘要（含状态码/期望与实际哈希等）。
    pub message: String,
}

/// 下载/校验错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadError {
    /// 网络传输失败（重试耗尽后返回）。
    Transport(String),
    /// 非 200/206 的 HTTP 状态码。
    HttpStatus { url: String, status: u16 },
    /// 服务器返回的区间与请求不符（会自动重试；重试耗尽后抛出）。
    ResumeMismatch {
        expected_start: u64,
        actual: Option<u64>,
    },
    /// 实际字节数与期望不符。
    SizeMismatch { expected: u64, actual: u64 },
    /// SHA256 不符（**已删除**目标文件，防止把坏文件当成功）。
    Sha256Mismatch { expected: String, actual: String },
    /// 响应 `Content-Type` 为 `text/html`（代理/校园网/登录页劫持；R67）。
    ///
    /// 典型现象：下载「成功」但字节其实是 HTML 登录页，随后大小/哈希必然不符；
    /// 提前按类型识别，给用户明确诊断（`html_or_invalid_format`）。
    UnexpectedContentType { url: String, content_type: String },
    /// 超过大小上限。
    TooLarge { limit: u64 },
    /// 本地文件 IO 失败（建目录/写盘/哈希读取）。
    Io { path: PathBuf, message: String },
    /// 全部下载地址均失败（R67 多源 fallback 的最终错误；`attempts` 按尝试顺序）。
    AllMirrorsFailed { attempts: Vec<MirrorAttempt> },
    /// 用户请求取消（协作式取消：分块循环检查令牌；**不重试、不切源**，部分下载文件已删除）。
    Cancelled,
}

impl fmt::Display for DownloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(message) => write!(formatter, "网络下载失败：{message}"),
            Self::HttpStatus { url, status } => {
                write!(formatter, "服务器返回异常状态码 HTTP {status}（{url}）")
            }
            Self::ResumeMismatch {
                expected_start,
                actual,
            } => write!(
                formatter,
                "断点续传区间不匹配（期望从 {expected_start} 字节开始，服务器返回 {actual:?}）"
            ),
            Self::SizeMismatch { expected, actual } => write!(
                formatter,
                "文件大小校验失败：期望 {expected} 字节，实际 {actual} 字节"
            ),
            Self::Sha256Mismatch { expected, actual } => write!(
                formatter,
                "SHA256 校验失败：期望 {expected}，实际 {actual}（已删除损坏的下载文件）"
            ),
            Self::UnexpectedContentType { url, content_type } => write!(
                formatter,
                "服务器返回的 Content-Type 为 {content_type}（{url}）：疑似代理/登录页劫持，\
                 不是可用的二进制资产"
            ),
            Self::TooLarge { limit } => {
                write!(formatter, "下载内容超过大小上限（{limit} 字节）")
            }
            Self::Io { path, message } => {
                write!(
                    formatter,
                    "下载文件读写失败（{}）：{message}",
                    path.display()
                )
            }
            Self::AllMirrorsFailed { attempts } => {
                write!(
                    formatter,
                    "全部 {} 个下载地址均失败（已自动切换镜像）：{}",
                    attempts.len(),
                    attempts
                        .iter()
                        .map(|attempt| format!(
                            "{} [{}] {}",
                            attempt.url, attempt.error_kind, attempt.message
                        ))
                        .collect::<Vec<_>>()
                        .join("；")
                )
            }
            Self::Cancelled => write!(formatter, "下载已取消"),
        }
    }
}

impl std::error::Error for DownloadError {}

impl DownloadError {
    /// 是否值得在**同一 URL** 上重试（网络类错误；4xx 客户端错误/哈希不符不重试）。
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(_) | Self::ResumeMismatch { .. } => true,
            Self::HttpStatus { status, .. } => matches!(*status, 408 | 416 | 429) || *status >= 500,
            Self::SizeMismatch { .. }
            | Self::Sha256Mismatch { .. }
            | Self::UnexpectedContentType { .. }
            | Self::TooLarge { .. }
            | Self::Io { .. }
            | Self::AllMirrorsFailed { .. }
            | Self::Cancelled => false,
        }
    }

    /// 结构化错误类型（前端 `errorKind`；见 `DEPENDENCIES.md` §7 / `COMMAND-CONTRACT`）。
    ///
    /// 取值：`network_transient` / `link_unavailable` / `html_or_invalid_format` /
    /// `checksum_mismatch` / `archive_unsafe` / `missing_required_files` / `local_io`。
    pub fn error_kind(&self) -> &'static str {
        match self {
            Self::Transport(_) | Self::ResumeMismatch { .. } => "network_transient",
            Self::HttpStatus { status, .. } => {
                if matches!(*status, 403 | 404 | 410) {
                    "link_unavailable"
                } else {
                    "network_transient"
                }
            }
            Self::UnexpectedContentType { .. } => "html_or_invalid_format",
            Self::SizeMismatch { .. } | Self::Sha256Mismatch { .. } => "checksum_mismatch",
            Self::TooLarge { .. } => "checksum_mismatch",
            // Major R73：本地 IO（磁盘满/无权限/路径被占用）不是网络瞬断——换源/检查网络
            // 都没有意义，必须是独立分类，前端给「检查磁盘/权限」建议。
            Self::Io { .. } => "local_io",
            // 用户主动取消：不属于网络/校验失败，前端不提示「重试/切源」。
            Self::Cancelled => "cancelled",
            Self::AllMirrorsFailed { attempts } => {
                // 全部同类型时直接沿用；混合失败取「最贴近根因」的一类（按严重度优先）。
                let first = attempts.first().map(|attempt| attempt.error_kind);
                let all_same = attempts
                    .iter()
                    .all(|attempt| Some(attempt.error_kind) == first);
                if all_same {
                    first.unwrap_or("network_transient")
                } else if attempts
                    .iter()
                    .any(|attempt| attempt.error_kind == "checksum_mismatch")
                {
                    "checksum_mismatch"
                } else if attempts
                    .iter()
                    .any(|attempt| attempt.error_kind == "html_or_invalid_format")
                {
                    "html_or_invalid_format"
                } else if attempts
                    .iter()
                    .any(|attempt| attempt.error_kind == "local_io")
                {
                    "local_io"
                } else {
                    "network_transient"
                }
            }
        }
    }

    /// 是否为「客户端明确不可用」的 403/404/410（多源 fallback 的立即切换条件之一）。
    pub fn is_link_unavailable(&self) -> bool {
        self.error_kind() == "link_unavailable"
    }
}

/// 判断响应是否值得在**同 URL** 重试/切源：除本地 IO 外都可切下一个 URL。
fn should_try_next_url(error: &DownloadError) -> bool {
    !matches!(
        error,
        DownloadError::Io { .. } | DownloadError::Cancelled
    )
}

/// `Content-Type` 是否为 HTML 页面（代理/登录页劫持识别；大小写不敏感）。
pub fn is_html_content_type(content_type: Option<&str>) -> bool {
    match content_type {
        Some(value) => {
            let lower = value.to_ascii_lowercase();
            lower.contains("text/html") || lower.contains("application/xhtml")
        }
        None => false,
    }
}

/// 内部：单次尝试失败（区分可重试/终止）。
struct AttemptFailure {
    error: DownloadError,
    retryable: bool,
}

impl AttemptFailure {
    fn retryable(error: DownloadError) -> Self {
        Self {
            error,
            retryable: true,
        }
    }

    fn fatal(error: DownloadError) -> Self {
        Self {
            error,
            retryable: false,
        }
    }
}

/// 内部：单次尝试成功。
struct AttemptOk {
    bytes: u64,
    sha256: String,
    resumed_from: u64,
}

/// 内部：本次 HTTP 响应的形态（EOF 后据此校验服务器声明的长度，R40 Blocking）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseShape {
    /// 200（或 offset=0 的无 Content-Range 206）：完整资源；`declared` 为 `Content-Length`。
    Full { declared: Option<u64> },
    /// 206 + `Content-Range`：本次区间响应。
    Partial(ContentRange),
}

use crate::deps::CancelToken;

/// 流式下载到 `destination`（调用方应传 staging 路径，而不是最终安装位置）。
///
/// - 返回前完成 `expected_size` + `expected_sha256` 校验（缺失的校验项跳过）；
/// - `progress(downloaded, total)` 按块回调（首块之前会先回调一次已有进度，供 UI 显示 0%）；
/// - 网络错误按 [`DownloadOptions`] 重试/退避，`destination` 中已下载部分会被续传复用；
/// - 校验失败/超限会删除 `destination`（坏文件不可续传），网络失败保留 partial 供续传。
pub fn download(
    fetcher: &dyn HttpFetcher,
    request: &DownloadRequest<'_>,
    destination: &Path,
    options: &DownloadOptions,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<DownloadReport, DownloadError> {
    download_with_cancel(fetcher, request, destination, options, None, progress)
}

/// [`download`] 的可取消版本（生产安装器使用）：每个分块、每次重试/请求前检查
/// [`CancelToken::is_cancelled`]；取消时删除未完成的 `destination` 并返回
/// [`DownloadError::Cancelled`]（不重试、不切源）。
pub fn download_with_cancel(
    fetcher: &dyn HttpFetcher,
    request: &DownloadRequest<'_>,
    destination: &Path,
    options: &DownloadOptions,
    cancel: Option<&CancelToken>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<DownloadReport, DownloadError> {
    if is_cancelled(cancel) {
        remove_file_if_exists(destination);
        return Err(DownloadError::Cancelled);
    }
    if let Some(parent) = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| DownloadError::Io {
            path: parent.to_path_buf(),
            message: error.to_string(),
        })?;
    }

    let max_attempts = options.max_attempts.max(1);
    let mut attempts = 0u32;
    loop {
        if is_cancelled(cancel) {
            remove_file_if_exists(destination);
            return Err(DownloadError::Cancelled);
        }
        attempts += 1;
        match download_attempt(fetcher, request, destination, options, cancel, progress) {
            Ok(ok) => {
                return Ok(DownloadReport {
                    bytes: ok.bytes,
                    sha256: ok.sha256,
                    resumed_from: ok.resumed_from,
                    attempts,
                });
            }
            Err(failure) => {
                // 单次尝试内部已经把错误分成「可续传/可重试」与「终止」两类：
                // 例如短读（服务器提前 EOF）属于可重试（下一次 Range 续传），
                // 而 SHA256 不符/超限属于终止（文件已删除/不可续传）。
                if !failure.retryable
                    || attempts >= max_attempts
                    || matches!(failure.error, DownloadError::Cancelled)
                {
                    return Err(failure.error);
                }
                if !options.retry_delay.is_zero() {
                    // 线性退避（500ms / 1s / 1.5s…）；测试传 ZERO 避免真实等待。
                    std::thread::sleep(options.retry_delay.saturating_mul(attempts));
                }
            }
        }
    }
}

/// 取消检查辅助（`None` = 不可取消，恒返回 `false`）。
fn is_cancelled(cancel: Option<&CancelToken>) -> bool {
    cancel.is_some_and(CancelToken::is_cancelled)
}

/// 多源 fallback 的切源回调参数（UI 提示「主源不可用，正在切换镜像…」）。
#[derive(Debug)]
pub struct MirrorFallback<'a> {
    /// 刚刚失败的地址。
    pub failed_url: &'a str,
    /// 即将尝试的下一个地址。
    pub next_url: &'a str,
    /// 失败原因（结构化类型见 [`DownloadError::error_kind`]）。
    pub error: &'a DownloadError,
}

/// 多源下载成功结果（在 [`DownloadReport`] 基础上记录实际命中的源与失败源明细）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackDownloadReport {
    /// 实际成功那次下载的报告。
    pub report: DownloadReport,
    /// 实际命中成功的 URL（供 manifest `downloadUrl` / UI 排障）。
    pub used_url: String,
    /// 切源前失败的尝试（按发生顺序；镜像切换次数 = `failed_attempts.len()`）。
    pub failed_attempts: Vec<MirrorAttempt>,
}

/// 按顺序尝试多个下载地址（R67 多源 fallback）。
///
/// 切换条件（任一命中即清空 staging 并尝试下一个 URL）：
/// - HTTP `403`/`404`/`410`（上游删链/资产被删，`link_unavailable`）；
/// - `Sha256Mismatch` / `SizeMismatch`（上游静默改包/网络污染，`checksum_mismatch`）；
/// - 重试耗尽的 `Transport`/`5xx`（`network_transient`）；
/// - `Content-Type: text/html`（代理/登录页劫持，`html_or_invalid_format`）。
///
/// 本地 IO 错误（磁盘满/权限）**不切源**（换 URL 无意义，直接返回）。
/// 单个 URL 时保持历史错误类型不变（命令层兼容）；多个 URL 全部失败返回结构化
/// [`DownloadError::AllMirrorsFailed`]（含逐源 `errorKind`/中文摘要，供诊断卡片复制）。
pub fn download_with_fallbacks(
    fetcher: &dyn HttpFetcher,
    urls: &[&str],
    expected_size: Option<u64>,
    expected_sha256: Option<&str>,
    destination: &Path,
    options: &DownloadOptions,
    progress: &mut dyn FnMut(u64, Option<u64>),
    on_fallback: &mut dyn FnMut(MirrorFallback<'_>),
) -> Result<FallbackDownloadReport, DownloadError> {
    download_with_fallbacks_cancel(
        fetcher,
        urls,
        expected_size,
        expected_sha256,
        destination,
        options,
        None,
        progress,
        on_fallback,
    )
}

/// [`download_with_fallbacks`] 的可取消版本（生产安装器使用）。
///
/// 取消语义：切源循环与单源下载都会检查取消令牌；一旦取消立即返回
/// [`DownloadError::Cancelled`] 并清掉 `destination`（**不再尝试下一个镜像**）。
#[allow(clippy::too_many_arguments)]
pub fn download_with_fallbacks_cancel(
    fetcher: &dyn HttpFetcher,
    urls: &[&str],
    expected_size: Option<u64>,
    expected_sha256: Option<&str>,
    destination: &Path,
    options: &DownloadOptions,
    cancel: Option<&CancelToken>,
    progress: &mut dyn FnMut(u64, Option<u64>),
    on_fallback: &mut dyn FnMut(MirrorFallback<'_>),
) -> Result<FallbackDownloadReport, DownloadError> {
    if urls.is_empty() {
        return Err(DownloadError::AllMirrorsFailed {
            attempts: Vec::new(),
        });
    }
    let mut failed_attempts: Vec<MirrorAttempt> = Vec::new();
    let last_index = urls.len() - 1;
    for (index, url) in urls.iter().enumerate() {
        if is_cancelled(cancel) {
            remove_file_if_exists(destination);
            return Err(DownloadError::Cancelled);
        }
        if index > 0 {
            // 上一源可能留下 partial（哈希不符/截断）：换源必须从 0 重下，清 staging。
            remove_file_if_exists(destination);
            progress(0, expected_size);
        }
        let request = DownloadRequest::verified(url, expected_size, expected_sha256);
        match download_with_cancel(fetcher, &request, destination, options, cancel, progress) {
            Ok(report) => {
                return Ok(FallbackDownloadReport {
                    report,
                    used_url: (*url).to_string(),
                    failed_attempts,
                });
            }
            Err(error) => {
                // 用户取消不是「这个源失败」：直接返回，绝不切到下一个 URL。
                if matches!(error, DownloadError::Cancelled) {
                    return Err(DownloadError::Cancelled);
                }
                failed_attempts.push(MirrorAttempt {
                    url: (*url).to_string(),
                    error_kind: error.error_kind(),
                    message: error.to_string(),
                });
                let next_url = if index < last_index {
                    Some(urls[index + 1])
                } else {
                    None
                };
                // 本地 IO 错误换源无意义（磁盘满/无权限/路径冲突）：直接返回原始错误，
                // 不能包装成误导性的「已自动切换镜像，全部地址失败」（Major R73）。
                if !should_try_next_url(&error) {
                    return Err(error);
                }
                if next_url.is_none() {
                    if urls.len() == 1 {
                        return Err(error);
                    }
                    return Err(DownloadError::AllMirrorsFailed {
                        attempts: failed_attempts,
                    });
                }
                on_fallback(MirrorFallback {
                    failed_url: url,
                    next_url: next_url.unwrap_or_default(),
                    error: &error,
                });
            }
        }
    }
    Err(DownloadError::AllMirrorsFailed {
        attempts: failed_attempts,
    })
}

/// 单次下载尝试（断点续传 + 校验）。失败时按 `retryable` 决定上层是否重试。
fn download_attempt(
    fetcher: &dyn HttpFetcher,
    request: &DownloadRequest<'_>,
    destination: &Path,
    options: &DownloadOptions,
    cancel: Option<&CancelToken>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<AttemptOk, AttemptFailure> {
    if is_cancelled(cancel) {
        remove_file_if_exists(destination);
        return Err(AttemptFailure::fatal(DownloadError::Cancelled));
    }
    let mut offset = if options.allow_resume {
        match std::fs::metadata(destination) {
            Ok(metadata) if metadata.is_file() => metadata.len(),
            _ => 0,
        }
    } else {
        0
    };

    // 已有文件比期望还大：必然损坏，删掉重下。
    if let Some(expected) = request.expected_size
        && offset > expected
    {
        remove_file_if_exists(destination);
        offset = 0;
    }
    // 已有 partial 超过调用方给的硬上限：不可续传，清掉从头重下（R40 Minor）。
    if let Some(limit) = options.max_bytes
        && offset > limit
    {
        remove_file_if_exists(destination);
        offset = 0;
    }

    // 已有文件恰好完整：无需网络，直接校验（幂等/断点续传的「零请求」路径）。
    if let Some(expected) = request.expected_size
        && offset == expected
    {
        match verify_file(destination, Some(expected), request.expected_sha256) {
            Ok(verification) => {
                progress(offset, Some(expected));
                return Ok(AttemptOk {
                    bytes: offset,
                    sha256: verification.sha256,
                    resumed_from: offset,
                });
            }
            Err(error) => {
                // 已有文件长度正确但哈希不对：是坏文件，删掉后**在同一 attempt 内从 0 重下**
                // （Major R73：旧实现删文件后直接返回 fatal，调用方会看到「0 次请求即失败」）。
                if matches!(error, DownloadError::Sha256Mismatch { .. }) {
                    remove_file_if_exists(destination);
                    offset = 0;
                } else {
                    return Err(AttemptFailure::fatal(error));
                }
            }
        }
    }

    let total_hint = request.expected_size;
    if offset > 0 {
        progress(offset, total_hint);
    }

    if is_cancelled(cancel) {
        remove_file_if_exists(destination);
        return Err(AttemptFailure::fatal(DownloadError::Cancelled));
    }
    let range = (offset > 0).then(|| ByteRange::from(offset));
    let response = fetcher
        .get(request.url, range)
        .map_err(|error| AttemptFailure::retryable(DownloadError::Transport(error.to_string())))?;

    let status = response.status;
    let response_content_length = response.content_length;
    let response_content_range = response.content_range;
    let response_content_type = response.content_type;
    let mut total = total_hint;
    // 默认按「完整响应」处理；206 带 Content-Range 时切换为区间形态。
    let mut shape = ResponseShape::Full {
        declared: response_content_length,
    };
    match status {
        200 => {
            // 服务器忽略了 Range：从头写（truncate）。
            if offset > 0 {
                offset = 0;
            }
            total = total.or(response_content_length);
        }
        206 => match response_content_range {
            Some(response_range) => {
                if response_range.start != offset {
                    if offset > 0 {
                        remove_file_if_exists(destination);
                    }
                    // offset=0 时重试只会收到同一个非法响应：直接终止，不空转。
                    let error = DownloadError::ResumeMismatch {
                        expected_start: offset,
                        actual: Some(response_range.start),
                    };
                    return Err(if offset > 0 {
                        AttemptFailure::retryable(error)
                    } else {
                        AttemptFailure::fatal(error)
                    });
                }
                if total.is_none() {
                    total = response_range
                        .total
                        .or_else(|| response_range.end.checked_add(1));
                }
                shape = ResponseShape::Partial(response_range);
            }
            None if offset == 0 => {
                // 没有 Content-Range 的 206 不可信：当作完整响应从头写（按 Content-Length 校验）。
                total = total.or(response_content_length);
            }
            None => {
                // 缺 Content-Range 且已有 partial：无法确认区间起点，清掉 partial 让下次从头重下，
                // 否则会反复发同一个 Range 直到耗尽重试次数（R40 Minor）。
                remove_file_if_exists(destination);
                return Err(AttemptFailure::retryable(DownloadError::ResumeMismatch {
                    expected_start: offset,
                    actual: None,
                }));
            }
        },
        416 => {
            // 请求的区间不可满足：offset>0 时本地 partial 可能不是这个资源，清掉重来；
            // offset=0（没发 Range）时重试没有意义，直接失败。
            if offset > 0 {
                remove_file_if_exists(destination);
                return Err(AttemptFailure::retryable(DownloadError::HttpStatus {
                    url: request.url.to_string(),
                    status,
                }));
            }
            return Err(AttemptFailure::fatal(DownloadError::HttpStatus {
                url: request.url.to_string(),
                status,
            }));
        }
        status if (500..600).contains(&status) => {
            return Err(AttemptFailure::retryable(DownloadError::HttpStatus {
                url: request.url.to_string(),
                status,
            }));
        }
        // 408/429 是明确的「稍后再试」。
        status if status == 408 || status == 429 => {
            return Err(AttemptFailure::retryable(DownloadError::HttpStatus {
                url: request.url.to_string(),
                status,
            }));
        }
        status => {
            return Err(AttemptFailure::fatal(DownloadError::HttpStatus {
                url: request.url.to_string(),
                status,
            }));
        }
    }

    // R67：Content-Type 为 text/html 说明拿到的是代理/登录页而不是二进制资产。
    // 必须在写盘/校验之前识别（否则只会得到「大小不符」这种更难解释的错误），
    // 清理已存在的 partial 后按致命错误返回，交给外层多源 fallback 切下一个 URL。
    if is_html_content_type(response_content_type.as_deref()) {
        if offset > 0 {
            remove_file_if_exists(destination);
        }
        return Err(AttemptFailure::fatal(
            DownloadError::UnexpectedContentType {
                url: request.url.to_string(),
                content_type: response_content_type.unwrap_or_default(),
            },
        ));
    }

    // 先补算已有前缀的哈希（续传时不必把整个 partial 读进内存）。
    let mut hasher = Sha256::new();
    if offset > 0 {
        hash_prefix_into(destination, offset, &mut hasher)
            .map_err(|error| AttemptFailure::fatal(error))?;
    }

    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(offset == 0)
        .open(destination)
        .map_err(|error| {
            AttemptFailure::fatal(DownloadError::Io {
                path: destination.to_path_buf(),
                message: error.to_string(),
            })
        })?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).map_err(|error| {
            AttemptFailure::fatal(DownloadError::Io {
                path: destination.to_path_buf(),
                message: error.to_string(),
            })
        })?;
    }

    let mut body = response.body;
    let mut buffer = vec![0u8; options.chunk_size.max(1)];
    let mut downloaded = offset;
    loop {
        // 分块循环检查取消：用户取消后立刻停写、关闭句柄并删除未完成文件。
        if is_cancelled(cancel) {
            drop(file);
            remove_file_if_exists(destination);
            return Err(AttemptFailure::fatal(DownloadError::Cancelled));
        }
        let read = body.read(&mut buffer).map_err(|error| {
            // 连接提前关闭/超时：保留已写部分，下次 Range 续传。
            AttemptFailure::retryable(DownloadError::Transport(format!(
                "读取响应流失败（已下载 {downloaded} 字节）：{error}"
            )))
        })?;
        if read == 0 {
            break;
        }
        downloaded += read as u64;

        if let Some(expected) = request.expected_size
            && downloaded > expected
        {
            // 先关句柄再删：Windows 上 FAT32/exFAT/SMB/杀软 minifilter 会拒绝删除仍打开的句柄。
            drop(file);
            remove_file_if_exists(destination);
            return Err(AttemptFailure::fatal(DownloadError::SizeMismatch {
                expected,
                actual: downloaded,
            }));
        }
        if let Some(limit) = options.max_bytes
            && downloaded > limit
        {
            drop(file);
            remove_file_if_exists(destination);
            return Err(AttemptFailure::fatal(DownloadError::TooLarge { limit }));
        }

        file.write_all(&buffer[..read]).map_err(|error| {
            AttemptFailure::fatal(DownloadError::Io {
                path: destination.to_path_buf(),
                message: error.to_string(),
            })
        })?;
        hasher.update(&buffer[..read]);
        progress(downloaded, total);
    }

    if let Err(error) = file.flush() {
        return Err(AttemptFailure::fatal(DownloadError::Io {
            path: destination.to_path_buf(),
            message: error.to_string(),
        }));
    }
    drop(file);

    if let Some(expected) = request.expected_size
        && downloaded != expected
    {
        // 短读（服务器提前 EOF）通常可续传，交给上层重试。
        return Err(AttemptFailure::retryable(DownloadError::SizeMismatch {
            expected,
            actual: downloaded,
        }));
    }

    // R40 Blocking：即使 `expected_size == None`（RemoteData / DownloadRequest::new），也要核对
    // 服务器在响应头里声明的长度。否则服务端/代理中途发 TCP FIN 截断响应体时循环会正常 EOF，
    // 把残缺文件当成功返回。
    match shape {
        ResponseShape::Full {
            declared: Some(declared),
        } => {
            if downloaded > declared {
                // 声明的完整长度比实际收到的还小：数据不可信，删掉重下。
                remove_file_if_exists(destination);
                return Err(AttemptFailure::fatal(DownloadError::SizeMismatch {
                    expected: declared,
                    actual: downloaded,
                }));
            }
            if downloaded < declared {
                return Err(AttemptFailure::retryable(DownloadError::SizeMismatch {
                    expected: declared,
                    actual: downloaded,
                }));
            }
        }
        ResponseShape::Partial(content_range) => {
            let received_complete = content_range.end.saturating_add(1);
            if downloaded > received_complete {
                remove_file_if_exists(destination);
                return Err(AttemptFailure::fatal(DownloadError::SizeMismatch {
                    expected: received_complete,
                    actual: downloaded,
                }));
            }
            if downloaded < received_complete {
                return Err(AttemptFailure::retryable(DownloadError::SizeMismatch {
                    expected: received_complete,
                    actual: downloaded,
                }));
            }
            if let Some(total) = content_range.total {
                if downloaded > total {
                    remove_file_if_exists(destination);
                    return Err(AttemptFailure::fatal(DownloadError::SizeMismatch {
                        expected: total,
                        actual: downloaded,
                    }));
                }
                if downloaded < total {
                    // 服务器只回了区间的一部分：继续 Range 续传剩余字节。
                    return Err(AttemptFailure::retryable(DownloadError::SizeMismatch {
                        expected: total,
                        actual: downloaded,
                    }));
                }
            }
        }
        ResponseShape::Full { declared: None } => {}
    }

    let sha256 = hex_lower(&hasher.finalize());
    if let Some(expected) = request.expected_sha256
        && !sha256.eq_ignore_ascii_case(expected.trim())
    {
        // 哈希不符：partial 是坏数据，续传只会继续错，必须删除。
        remove_file_if_exists(destination);
        return Err(AttemptFailure::fatal(DownloadError::Sha256Mismatch {
            expected: expected.trim().to_ascii_lowercase(),
            actual: sha256,
        }));
    }

    Ok(AttemptOk {
        bytes: downloaded,
        sha256,
        resumed_from: offset,
    })
}

/// 本地文件校验结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVerification {
    /// 文件字节数。
    pub bytes: u64,
    /// 文件 SHA256（小写 hex）。
    pub sha256: String,
}

/// 校验本地文件的大小 + SHA256（离线包导入用；**只读，不删除用户文件**）。
pub fn verify_file(
    path: &Path,
    expected_size: Option<u64>,
    expected_sha256: Option<&str>,
) -> Result<FileVerification, DownloadError> {
    let metadata = std::fs::metadata(path).map_err(|error| DownloadError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    if !metadata.is_file() {
        return Err(DownloadError::Io {
            path: path.to_path_buf(),
            message: "不是普通文件".to_string(),
        });
    }
    let bytes = metadata.len();
    if let Some(expected) = expected_size
        && bytes != expected
    {
        return Err(DownloadError::SizeMismatch {
            expected,
            actual: bytes,
        });
    }
    let sha256 = sha256_file(path).map_err(|error| DownloadError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    if let Some(expected) = expected_sha256
        && !sha256.eq_ignore_ascii_case(expected.trim())
    {
        return Err(DownloadError::Sha256Mismatch {
            expected: expected.trim().to_ascii_lowercase(),
            actual: sha256,
        });
    }
    Ok(FileVerification { bytes, sha256 })
}

/// 计算字节切片 SHA256（小写 hex）。
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_lower(&hasher.finalize())
}

/// 流式计算文件 SHA256（1 MiB 块，不整文件读入内存）。
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// 把文件前 `prefix_len` 字节喂给 hasher；长度不符时报错（防御文件被并发修改）。
fn hash_prefix_into(
    path: &Path,
    prefix_len: u64,
    hasher: &mut Sha256,
) -> Result<(), DownloadError> {
    let mut file = File::open(path).map_err(|error| DownloadError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let mut remaining = prefix_len;
    let mut buffer = vec![0u8; 1024 * 1024];
    while remaining > 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        let read = file
            .read(&mut buffer[..want])
            .map_err(|error| DownloadError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
        if read == 0 {
            return Err(DownloadError::SizeMismatch {
                expected: prefix_len,
                actual: prefix_len - remaining,
            });
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    Ok(())
}

/// 小写 hex 编码（不引入 `hex` 依赖）。
fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0F) as usize] as char);
    }
    output
}

/// 删除文件（不存在视为成功；其它错误忽略——调用方正在处理原始错误）。
fn remove_file_if_exists(path: &Path) {
    let _ = std::fs::remove_file(path);
}

// ----------------------------------------------------------------------
// 测试用 MockFetcher（零网络）
// ----------------------------------------------------------------------

/// 单测用 HTTP 下载源：按预置队列返回响应/错误，并记录每次请求。
///
/// - 队列按调用顺序消费；队列为空时返回传输错误（而不是 panic），便于断言「没有多余请求」；
/// - 支持「读到第 N 字节后模拟断线」以及 200/206/任意状态码；
/// - 仅在 `cfg(test)` 编译：生产二进制不包含任何测试代码。
#[cfg(test)]
pub(crate) struct MockFetcher {
    state: std::sync::Mutex<MockState>,
}

#[cfg(test)]
#[derive(Default)]
struct MockState {
    replies: std::collections::VecDeque<MockReply>,
    requests: Vec<MockRequest>,
}

#[cfg(test)]
enum MockReply {
    Response {
        status: u16,
        content_length: Option<u64>,
        content_range: Option<ContentRange>,
        content_type: Option<String>,
        body: Vec<u8>,
        fail_after: Option<usize>,
    },
    Error(String),
}

/// 一次被 MockFetcher 记录下来的请求。
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MockRequest {
    /// 请求 URL。
    pub url: String,
    /// 请求的 Range（无则 `None`）。
    pub range: Option<ByteRange>,
}

#[cfg(test)]
impl MockFetcher {
    /// 空队列的 mock。
    pub(crate) fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(MockState::default()),
        }
    }

    /// 追加一条 200 完整响应（`Content-Length` 自动填 body 长度）。
    pub(crate) fn push_bytes(&self, body: impl Into<Vec<u8>>) {
        let body = body.into();
        let content_length = body.len() as u64;
        self.push_response(200, Some(content_length), None, body, None);
    }

    /// 追加一条 206 断点续传响应。
    pub(crate) fn push_partial(
        &self,
        body: impl Into<Vec<u8>>,
        content_range: ContentRange,
        fail_after: Option<usize>,
    ) {
        let body = body.into();
        let content_length = body.len() as u64;
        self.push_response(
            206,
            Some(content_length),
            Some(content_range),
            body,
            fail_after,
        );
    }

    /// 追加一条任意响应；`fail_after` 模拟「读到第 N 字节后断线」。
    pub(crate) fn push_response(
        &self,
        status: u16,
        content_length: Option<u64>,
        content_range: Option<ContentRange>,
        body: impl Into<Vec<u8>>,
        fail_after: Option<usize>,
    ) {
        self.push_response_with_content_type(
            status,
            content_length,
            content_range,
            body,
            None,
            fail_after,
        );
    }

    /// 追加一条带 `Content-Type` 的响应（R67：模拟代理/登录页返回 HTML）。
    pub(crate) fn push_response_with_content_type(
        &self,
        status: u16,
        content_length: Option<u64>,
        content_range: Option<ContentRange>,
        body: impl Into<Vec<u8>>,
        content_type: Option<&str>,
        fail_after: Option<usize>,
    ) {
        self.lock().replies.push_back(MockReply::Response {
            status,
            content_length,
            content_range,
            content_type: content_type.map(str::to_string),
            body: body.into(),
            fail_after,
        });
    }

    /// 追加一条 `200 text/html` 响应（代理/校园网登录页劫持的典型形态）。
    pub(crate) fn push_html(&self, body: impl Into<Vec<u8>>) {
        let body = body.into();
        let content_length = body.len() as u64;
        self.push_response_with_content_type(
            200,
            Some(content_length),
            None,
            body,
            Some("text/html; charset=utf-8"),
            None,
        );
    }

    /// 追加一条传输错误（模拟断网/超时/TLS 失败）。
    pub(crate) fn push_error(&self, message: impl Into<String>) {
        self.lock()
            .replies
            .push_back(MockReply::Error(message.into()));
    }

    /// 已记录的请求（按发生顺序）。
    pub(crate) fn requests(&self) -> Vec<MockRequest> {
        self.lock().requests.clone()
    }

    /// 请求次数。
    pub(crate) fn request_count(&self) -> usize {
        self.lock().requests.len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
impl HttpFetcher for MockFetcher {
    fn get(&self, url: &str, range: Option<ByteRange>) -> Result<FetchResponse, FetchError> {
        let mut state = self.lock();
        state.requests.push(MockRequest {
            url: url.to_string(),
            range,
        });
        match state.replies.pop_front() {
            Some(MockReply::Response {
                status,
                content_length,
                content_range,
                content_type,
                body,
                fail_after,
            }) => Ok(FetchResponse {
                status,
                content_length,
                content_range,
                content_type,
                body: Box::new(MockBody {
                    data: body,
                    position: 0,
                    fail_after,
                }),
            }),
            Some(MockReply::Error(message)) => Err(FetchError::transport(message)),
            None => Err(FetchError::transport(format!(
                "MockFetcher 队列为空：请求 {url} 没有预置响应"
            ))),
        }
    }
}

/// Mock 响应体：可模拟「读到第 N 字节后连接中断」。
#[cfg(test)]
struct MockBody {
    data: Vec<u8>,
    position: usize,
    fail_after: Option<usize>,
}

#[cfg(test)]
impl Read for MockBody {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Some(limit) = self.fail_after
            && self.position >= limit
        {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "MockFetcher: 模拟网络中断",
            ));
        }
        if self.position >= self.data.len() {
            return Ok(0);
        }
        let available = self.data.len() - self.position;
        let mut allowed = available.min(buffer.len());
        if let Some(limit) = self.fail_after {
            allowed = allowed.min(limit.saturating_sub(self.position));
        }
        buffer[..allowed].copy_from_slice(&self.data[self.position..self.position + allowed]);
        self.position += allowed;
        Ok(allowed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::manifest;
    use crate::deps::test_support::TempDir;

    fn zip_payload() -> Vec<u8> {
        // 内容无所谓（本模块只关心字节/哈希），但要足够长以触发多块读取。
        (0..1024u32).map(|index| (index % 251) as u8).collect()
    }

    fn read_all(path: &Path) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    #[test]
    fn byte_range_header_values() {
        assert_eq!(ByteRange::from(0).header_value(), "bytes=0-");
        assert_eq!(
            ByteRange {
                start: 100,
                end_inclusive: Some(199)
            }
            .header_value(),
            "bytes=100-199"
        );
    }

    #[test]
    fn content_range_parses_valid_and_rejects_invalid() {
        assert_eq!(
            ContentRange::parse("bytes 200-1000/1234"),
            Some(ContentRange {
                start: 200,
                end: 1000,
                total: Some(1234)
            })
        );
        assert_eq!(
            ContentRange::parse("bytes 0-0/*"),
            Some(ContentRange {
                start: 0,
                end: 0,
                total: None
            })
        );
        for invalid in [
            "",
            "items 0-1/2",
            "bytes 5-4/10",
            "bytes 0-1",
            "bytes a-b/2",
            "bytes 0-1/x",
        ] {
            assert_eq!(ContentRange::parse(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn sha256_helpers_match_known_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let root = TempDir::new("sha-file");
        let payload = zip_payload();
        let path = root.write("payload.bin", &payload);
        assert_eq!(sha256_file(&path).unwrap(), sha256_bytes(&payload));
        assert!(sha256_file(&root.path().join("missing.bin")).is_err());
    }

    #[test]
    fn download_success_writes_bytes_and_reports_hash() {
        let root = TempDir::new("dl-ok");
        let destination = root.path().join("staging/payload.bin");
        let payload = zip_payload();
        let expected_sha = sha256_bytes(&payload);

        let fetcher = MockFetcher::new();
        fetcher.push_bytes(payload.clone());
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            Some(&expected_sha),
        );

        let mut progress = Vec::new();
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions::default(),
            &mut |downloaded, total| progress.push((downloaded, total)),
        )
        .unwrap();

        assert_eq!(report.bytes, payload.len() as u64);
        assert_eq!(report.sha256, expected_sha);
        assert_eq!(report.resumed_from, 0);
        assert_eq!(report.attempts, 1);
        assert_eq!(read_all(&destination), payload);
        // 请求必须是完整 GET（无 Range），且只发一次。
        assert_eq!(fetcher.request_count(), 1);
        assert_eq!(fetcher.requests()[0].range, None);
        // 进度单调不减，最后一次等于总大小。
        assert!(!progress.is_empty());
        let mut last = 0;
        for (downloaded, total) in &progress {
            assert!(*downloaded >= last, "{progress:?}");
            assert_eq!(*total, Some(payload.len() as u64));
            last = *downloaded;
        }
        assert_eq!(last, payload.len() as u64);
    }

    #[test]
    fn download_rejects_sha_mismatch_and_deletes_corrupt_staging_file() {
        let root = TempDir::new("dl-sha-bad");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(payload.clone());
        let wrong_sha = "00".repeat(32);
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            Some(&wrong_sha),
        );

        let error = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions::default(),
            &mut |_, _| {},
        )
        .unwrap_err();
        match error {
            DownloadError::Sha256Mismatch { expected, actual } => {
                assert_eq!(expected, "00".repeat(32));
                assert_eq!(actual, sha256_bytes(&payload));
            }
            other => panic!("期望 SHA256 不符，实际 {other:?}"),
        }
        assert!(!destination.exists(), "哈希不符的下载文件必须删除");
    }

    #[test]
    fn download_rejects_size_mismatch_when_server_returns_short_body() {
        let root = TempDir::new("dl-size-short");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(payload[..100].to_vec());
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            None,
        );

        let error = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 1,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(
            error,
            DownloadError::SizeMismatch {
                expected: payload.len() as u64,
                actual: 100
            }
        );
    }

    #[test]
    fn download_removes_file_when_server_sends_more_than_expected() {
        let root = TempDir::new("dl-size-long");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let fetcher = MockFetcher::new();
        // body 超过 declared Content-Length 的模拟：expected 比实际小。
        fetcher.push_bytes(payload.clone());
        let request = DownloadRequest::verified("https://example.test/payload.bin", Some(10), None);

        let error = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 1,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(matches!(
            error,
            DownloadError::SizeMismatch { expected: 10, .. }
        ));
        assert!(!destination.exists(), "超限的下载文件必须删除");
    }

    #[test]
    fn download_resumes_after_mid_stream_disconnect_with_range() {
        let root = TempDir::new("dl-resume");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let expected_sha = sha256_bytes(&payload);

        let fetcher = MockFetcher::new();
        // 第一次：声称 200 完整响应，但读到 300 字节后断线。
        fetcher.push_response(
            200,
            Some(payload.len() as u64),
            None,
            payload.clone(),
            Some(300),
        );
        // 第二次：Range 续传，返回剩余部分。
        let remaining = payload[300..].to_vec();
        fetcher.push_partial(
            remaining,
            ContentRange {
                start: 300,
                end: payload.len() as u64 - 1,
                total: Some(payload.len() as u64),
            },
            None,
        );

        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            Some(&expected_sha),
        );
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions::default(),
            &mut |_, _| {},
        )
        .unwrap();

        assert_eq!(report.attempts, 2);
        assert_eq!(report.resumed_from, 300);
        assert_eq!(report.bytes, payload.len() as u64);
        assert_eq!(report.sha256, expected_sha);
        assert_eq!(read_all(&destination), payload);

        let requests = fetcher.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].range, None);
        assert_eq!(requests[1].range, Some(ByteRange::from(300)));
    }

    #[test]
    fn download_restarts_when_server_ignores_range() {
        let root = TempDir::new("dl-ignore-range");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        // 预置 300 字节 partial，模拟上次中断。
        root.write("payload.bin", &payload[..300]);

        let fetcher = MockFetcher::new();
        // 服务器返回 200 全量（忽略 Range）。
        fetcher.push_bytes(payload.clone());
        let expected_sha = sha256_bytes(&payload);
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            Some(&expected_sha),
        );
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.resumed_from, 0, "200 全量响应必须从头写");
        assert_eq!(read_all(&destination), payload);
        // 第一次请求仍带 Range（服务端决定是否支持），随后 200 让下载器重置。
        assert_eq!(fetcher.requests()[0].range, Some(ByteRange::from(300)));
    }

    #[test]
    fn download_verifies_existing_complete_file_without_network() {
        let root = TempDir::new("dl-already-complete");
        let payload = zip_payload();
        let destination = root.write("payload.bin", &payload);
        let fetcher = MockFetcher::new(); // 不预置任何响应：若发请求就会失败

        let expected_sha = sha256_bytes(&payload);
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            Some(&expected_sha),
        );
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.attempts, 1);
        assert_eq!(report.resumed_from, payload.len() as u64);
        assert_eq!(fetcher.request_count(), 0, "完整文件不应再联网");
    }

    #[test]
    fn download_retries_short_body_with_range_resume() {
        let root = TempDir::new("dl-short-body-resume");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let expected_sha = sha256_bytes(&payload);

        let fetcher = MockFetcher::new();
        // 第一次：服务器声明完整大小，但只发 100 字节就 EOF（模拟连接被中间设备截断）。
        fetcher.push_response(
            200,
            Some(payload.len() as u64),
            None,
            payload[..100].to_vec(),
            None,
        );
        // 第二次：Range 续传剩余部分。
        fetcher.push_partial(
            payload[100..].to_vec(),
            ContentRange {
                start: 100,
                end: payload.len() as u64 - 1,
                total: Some(payload.len() as u64),
            },
            None,
        );

        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            Some(&expected_sha),
        );
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                retry_delay: Duration::ZERO,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.attempts, 2);
        assert_eq!(report.resumed_from, 100);
        assert_eq!(read_all(&destination), payload);
        assert_eq!(fetcher.requests()[1].range, Some(ByteRange::from(100)));
    }

    #[test]
    fn complete_but_corrupt_existing_file_is_deleted_then_redownloaded() {
        let root = TempDir::new("dl-corrupt-complete");
        let payload = zip_payload();
        // 长度正确但内容错误的「完整」文件：不能凭长度直接当成功。
        let mut corrupt = payload.clone();
        corrupt[0] ^= 0xFF;
        let destination = root.write("payload.bin", &corrupt);

        let fetcher = MockFetcher::new();
        // R73 Major：坏文件删除后必须在**同一次 attempt** 内重下（旧行为是直接 fatal，
        // 会出现「0 次 HTTP 请求即失败」）。
        fetcher.push_bytes(payload.clone());
        let expected_sha = sha256_bytes(&payload);
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            Some(&expected_sha),
        );
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions::default(),
            &mut |_, _| {},
        )
        .expect("坏文件应被删除并重下");
        assert_eq!(report.sha256, expected_sha);
        assert_eq!(report.attempts, 1);
        assert_eq!(read_all(&destination), payload);
        assert_eq!(fetcher.request_count(), 1, "先校验已有文件，不合则重下");
    }

    #[test]
    fn download_retries_on_transport_error_then_succeeds() {
        let root = TempDir::new("dl-retry");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let fetcher = MockFetcher::new();
        fetcher.push_error("connection refused");
        fetcher.push_bytes(payload.clone());
        let expected_sha = sha256_bytes(&payload);
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            Some(&expected_sha),
        );
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 2,
                retry_delay: Duration::ZERO,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.attempts, 2);
        assert_eq!(fetcher.request_count(), 2);
        assert_eq!(read_all(&destination), payload);
    }

    #[test]
    fn download_does_not_retry_client_errors() {
        let root = TempDir::new("dl-404");
        let destination = root.path().join("payload.bin");
        let fetcher = MockFetcher::new();
        fetcher.push_response(404, Some(0), None, Vec::<u8>::new(), None);
        let request = DownloadRequest::new("https://example.test/missing.bin");
        let error = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions::default(),
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(
            error,
            DownloadError::HttpStatus {
                url: "https://example.test/missing.bin".to_string(),
                status: 404
            }
        );
        assert_eq!(fetcher.request_count(), 1, "4xx 不应重试");
    }

    #[test]
    fn download_retries_server_errors_then_reports_status() {
        let root = TempDir::new("dl-503");
        let destination = root.path().join("payload.bin");
        let fetcher = MockFetcher::new();
        fetcher.push_response(503, None, None, Vec::<u8>::new(), None);
        fetcher.push_response(503, None, None, Vec::<u8>::new(), None);
        let request = DownloadRequest::new("https://example.test/flaky.bin");
        let error = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 2,
                retry_delay: Duration::ZERO,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(
            error,
            DownloadError::HttpStatus {
                url: "https://example.test/flaky.bin".to_string(),
                status: 503
            }
        );
        assert_eq!(fetcher.request_count(), 2);
    }

    #[test]
    fn download_restarts_from_zero_on_unsatisfiable_range() {
        let root = TempDir::new("dl-416");
        let payload = zip_payload();
        // 本地 partial 来自「另一个文件」（长度超过资源）：不设 expected_size，避免请求前就被删掉，
        // 这样才真正覆盖「发了 Range → 416 → 清 partial → 从头重下」的路径（R40 修正无效单测）。
        let destination = root.write("payload.bin", &vec![0u8; payload.len() + 10]);
        let fetcher = MockFetcher::new();
        fetcher.push_response(416, None, None, Vec::<u8>::new(), None);
        fetcher.push_bytes(payload.clone());
        let expected_sha = sha256_bytes(&payload);
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            None,
            Some(&expected_sha),
        );
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 2,
                retry_delay: Duration::ZERO,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.resumed_from, 0);
        assert_eq!(read_all(&destination), payload);
        assert_eq!(fetcher.request_count(), 2);
        let requests = fetcher.requests();
        assert_eq!(
            requests[0].range,
            Some(ByteRange::from(payload.len() as u64 + 10)),
            "首次必须真的发 Range（否则 416 路径没被覆盖）"
        );
        assert_eq!(requests[1].range, None, "416 清掉 partial 后必须从头重下");
    }

    #[test]
    fn download_416_without_partial_is_fatal_and_not_retried() {
        let root = TempDir::new("dl-416-zero");
        let destination = root.path().join("payload.bin");
        let fetcher = MockFetcher::new();
        fetcher.push_response(416, None, None, Vec::<u8>::new(), None);
        fetcher.push_bytes(zip_payload());
        let request = DownloadRequest::new("https://example.test/payload.bin");
        let error = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 3,
                retry_delay: Duration::ZERO,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(
            error,
            DownloadError::HttpStatus {
                url: "https://example.test/payload.bin".to_string(),
                status: 416
            }
        );
        assert_eq!(fetcher.request_count(), 1, "offset=0 的 416 不应重试");
    }

    #[test]
    fn download_206_without_content_range_clears_partial_and_restarts() {
        let root = TempDir::new("dl-206-no-range");
        let payload = zip_payload();
        let destination = root.write("payload.bin", &payload[..100]);
        let fetcher = MockFetcher::new();
        // 首次：206 但没有 Content-Range，且已有 partial → 不可信，清掉重下。
        fetcher.push_response(206, Some(50), None, payload[..50].to_vec(), None);
        fetcher.push_bytes(payload.clone());
        let request = DownloadRequest::new("https://example.test/payload.bin");
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 2,
                retry_delay: Duration::ZERO,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.resumed_from, 0);
        assert_eq!(read_all(&destination), payload);
        let requests = fetcher.requests();
        assert_eq!(requests[0].range, Some(ByteRange::from(100)));
        assert_eq!(requests[1].range, None, "清掉 partial 后不能继续发 Range");
    }

    #[test]
    fn download_detects_truncated_body_via_content_length_without_expected_size() {
        let root = TempDir::new("dl-cl-truncated");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let fetcher = MockFetcher::new();
        // 服务器声明完整长度，但只发 100 字节就 EOF（expected_size=None：只能靠响应头发现）。
        fetcher.push_response(
            200,
            Some(payload.len() as u64),
            None,
            payload[..100].to_vec(),
            None,
        );
        // 第二次 Range 续传剩余字节。
        fetcher.push_partial(
            payload[100..].to_vec(),
            ContentRange {
                start: 100,
                end: payload.len() as u64 - 1,
                total: Some(payload.len() as u64),
            },
            None,
        );
        let request = DownloadRequest::new("https://example.test/payload.bin");
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 2,
                retry_delay: Duration::ZERO,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.attempts, 2);
        assert_eq!(report.resumed_from, 100);
        assert_eq!(read_all(&destination), payload);
        assert_eq!(fetcher.requests()[1].range, Some(ByteRange::from(100)));
    }

    #[test]
    fn download_rejects_content_length_smaller_than_received() {
        let root = TempDir::new("dl-cl-too-small");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let fetcher = MockFetcher::new();
        // 声明 100 字节却发 1024 字节：数据不可信，必须删掉并失败（不能当成功）。
        fetcher.push_response(200, Some(100), None, payload.clone(), None);
        let request = DownloadRequest::new("https://example.test/payload.bin");
        let error = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 1,
                retry_delay: Duration::ZERO,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(
            error,
            DownloadError::SizeMismatch {
                expected: 100,
                actual: payload.len() as u64
            }
        );
        assert!(!destination.exists(), "长度不符的文件必须删除");
    }

    #[test]
    fn download_206_checks_declared_range_and_total_length() {
        let root = TempDir::new("dl-206-short");
        let payload = zip_payload();
        let destination = root.path().join("payload.bin");
        let fetcher = MockFetcher::new();
        // 声明区间 0-1023/1024 但只发 100 字节就 EOF：靠 Content-Range 发现截断。
        fetcher.push_partial(
            payload[..100].to_vec(),
            ContentRange {
                start: 0,
                end: payload.len() as u64 - 1,
                total: Some(payload.len() as u64),
            },
            None,
        );
        fetcher.push_partial(
            payload[100..].to_vec(),
            ContentRange {
                start: 100,
                end: payload.len() as u64 - 1,
                total: Some(payload.len() as u64),
            },
            None,
        );
        let request = DownloadRequest::new("https://example.test/payload.bin");
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 2,
                retry_delay: Duration::ZERO,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.attempts, 2);
        assert_eq!(report.resumed_from, 100);
        assert_eq!(read_all(&destination), payload);
    }

    #[test]
    fn download_resets_partial_exceeding_max_bytes_before_requesting() {
        let root = TempDir::new("dl-max-bytes-partial");
        let payload = zip_payload();
        // 已有 partial 超过 max_bytes：请求前就必须清掉（不能继续 Range 续传超限文件）。
        let destination = root.write("payload.bin", &vec![0u8; 2000]);
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(payload.clone());
        let request = DownloadRequest::new("https://example.test/payload.bin");
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_bytes: Some(1024),
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.resumed_from, 0);
        assert_eq!(fetcher.requests()[0].range, None);
        assert_eq!(read_all(&destination), payload);
    }

    #[test]
    fn download_accepts_exact_size_and_max_bytes_boundaries() {
        let root = TempDir::new("dl-boundaries");
        let payload = zip_payload();
        let destination = root.path().join("payload.bin");
        let expected_sha = sha256_bytes(&payload);
        // 恰好等于 expected_size 且恰好等于 max_bytes：必须成功。
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(payload.clone());
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            Some(&expected_sha),
        );
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_bytes: Some(payload.len() as u64),
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.bytes, payload.len() as u64);

        // max_bytes 少 1 字节：超限必须删除并失败。
        let over = root.path().join("over.bin");
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(payload.clone());
        let error = download(
            &fetcher,
            &DownloadRequest::new("https://example.test/payload.bin"),
            &over,
            &DownloadOptions {
                max_bytes: Some(payload.len() as u64 - 1),
                max_attempts: 1,
                ..DownloadOptions::default()
            },
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(matches!(error, DownloadError::TooLarge { .. }), "{error:?}");
        assert!(!over.exists(), "超限文件必须删除");
    }

    #[test]
    fn sha256_expectations_accept_uppercase_and_whitespace() {
        let root = TempDir::new("dl-sha-case");
        let payload = zip_payload();
        let destination = root.path().join("payload.bin");
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(payload.clone());
        // 清单里的 SHA 大小写/首尾空白不应影响校验（防御手改 manifest 的场景）。
        let expected = format!("  {}  ", sha256_bytes(&payload).to_ascii_uppercase());
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            Some(&expected),
        );
        let report = download(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report.sha256, sha256_bytes(&payload));
        // 离线导入同理且不删除用户文件。
        let offline = root.write("offline.zip", &payload);
        let verified = verify_file(
            &offline,
            Some(payload.len() as u64),
            Some(&expected.to_ascii_lowercase()),
        )
        .unwrap();
        assert_eq!(verified.sha256, sha256_bytes(&payload));
        assert!(offline.exists());
    }

    #[test]
    fn error_classification_marks_transient_errors_retryable() {
        // 网络类/区间不符可重试；哈希不符/超限/本地 IO 不可重试。
        assert!(DownloadError::Transport("x".to_string()).is_retryable());
        assert!(
            DownloadError::ResumeMismatch {
                expected_start: 1,
                actual: None
            }
            .is_retryable()
        );
        assert!(
            DownloadError::HttpStatus {
                url: "u".to_string(),
                status: 503
            }
            .is_retryable()
        );
        assert!(
            DownloadError::HttpStatus {
                url: "u".to_string(),
                status: 408
            }
            .is_retryable()
        );
        assert!(
            DownloadError::HttpStatus {
                url: "u".to_string(),
                status: 429
            }
            .is_retryable()
        );
        assert!(
            !DownloadError::HttpStatus {
                url: "u".to_string(),
                status: 404
            }
            .is_retryable()
        );
        assert!(
            !DownloadError::SizeMismatch {
                expected: 2,
                actual: 1
            }
            .is_retryable()
        );
        assert!(
            !DownloadError::Sha256Mismatch {
                expected: "a".to_string(),
                actual: "b".to_string()
            }
            .is_retryable()
        );
        assert!(!DownloadError::TooLarge { limit: 1 }.is_retryable());
        assert!(
            !DownloadError::Io {
                path: PathBuf::from("x"),
                message: "y".to_string()
            }
            .is_retryable()
        );
    }

    #[test]
    fn verify_file_checks_size_and_hash_without_deleting() {
        let root = TempDir::new("verify-file");
        let payload = zip_payload();
        let path = root.write("offline.zip", &payload);

        let verified = verify_file(
            &path,
            Some(payload.len() as u64),
            Some(&sha256_bytes(&payload)),
        )
        .unwrap();
        assert_eq!(verified.bytes, payload.len() as u64);
        assert_eq!(verified.sha256, sha256_bytes(&payload));

        let error = verify_file(&path, Some(1), None).unwrap_err();
        assert!(matches!(
            error,
            DownloadError::SizeMismatch { expected: 1, .. }
        ));
        let error = verify_file(&path, None, Some(&"ff".repeat(32))).unwrap_err();
        assert!(matches!(error, DownloadError::Sha256Mismatch { .. }));
        // 校验失败不得删除用户提供的离线包。
        assert!(path.exists());
        assert!(root.path().join("offline.zip").exists());

        let missing = root.path().join("nope.zip");
        assert!(matches!(
            verify_file(&missing, None, None).unwrap_err(),
            DownloadError::Io { .. }
        ));
    }

    #[test]
    fn mock_fetcher_reports_empty_queue_without_panic() {
        let mock = MockFetcher::new();
        let error = mock.get("https://example.test/x", None).unwrap_err();
        assert!(error.message().contains("队列为空"));
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn ureq_fetcher_is_constructible_without_network() {
        let fetcher =
            UreqFetcher::with_timeouts(Duration::from_millis(1), Duration::from_millis(2));
        // R40 Nit：固定资产下载必须 HTTPS-only（302 重定向也不允许降到明文 HTTP）。
        assert!(fetcher.agent.config().https_only());
        let shared: std::sync::Arc<dyn HttpFetcher> = std::sync::Arc::new(fetcher);
        assert_eq!(std::sync::Arc::strong_count(&shared), 1);
        assert!(USER_AGENT.contains("Blushift"));
    }

    #[test]
    fn download_with_cancel_stops_mid_chunks_removes_partial_and_does_not_retry() {
        let root = TempDir::new("download-cancel");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(payload.clone());
        let cancel = CancelToken::new();
        let mut events = 0usize;
        let options = DownloadOptions {
            chunk_size: 128,
            max_attempts: 3,
            retry_delay: Duration::ZERO,
            ..DownloadOptions::default()
        };
        let request = DownloadRequest::verified(
            "https://example.test/payload.bin",
            Some(payload.len() as u64),
            None,
        );

        let error = download_with_cancel(
            &fetcher,
            &request,
            &destination,
            &options,
            Some(&cancel),
            &mut |_downloaded, _total| {
                events += 1;
                // 第一个分块写完后请求取消：下一轮分块循环检查命中。
                if events == 1 {
                    cancel.cancel();
                }
            },
        )
        .unwrap_err();

        assert!(matches!(error, DownloadError::Cancelled), "{error:?}");
        assert_eq!(error.error_kind(), "cancelled");
        assert!(!destination.exists(), "取消后必须删除未完成的 partial 文件");
        assert_eq!(fetcher.request_count(), 1, "取消不得触发重试请求");
    }

    #[test]
    fn download_with_cancel_before_start_makes_no_request() {
        let root = TempDir::new("download-cancel-early");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let fetcher = MockFetcher::new();
        fetcher.push_bytes(payload.clone());
        let cancel = CancelToken::new();
        assert!(cancel.cancel());
        let request =
            DownloadRequest::verified("https://example.test/x", Some(payload.len() as u64), None);

        let error = download_with_cancel(
            &fetcher,
            &request,
            &destination,
            &DownloadOptions {
                max_attempts: 1,
                retry_delay: Duration::ZERO,
                ..DownloadOptions::default()
            },
            Some(&cancel),
            &mut |_, _| {},
        )
        .unwrap_err();

        assert!(matches!(error, DownloadError::Cancelled), "{error:?}");
        assert_eq!(fetcher.request_count(), 0, "已取消时不得发起请求");
        assert!(!destination.exists());
    }

    #[test]
    fn download_with_fallbacks_cancel_does_not_try_next_mirror() {
        let root = TempDir::new("download-cancel-mirror");
        let destination = root.path().join("payload.bin");
        let payload = zip_payload();
        let fetcher = MockFetcher::new();
        fetcher.push_error("主源断开");
        fetcher.push_bytes(payload.clone());
        let cancel = CancelToken::new();
        assert!(cancel.cancel());
        let options = DownloadOptions {
            max_attempts: 1,
            retry_delay: Duration::ZERO,
            ..DownloadOptions::default()
        };

        let error = download_with_fallbacks_cancel(
            &fetcher,
            &["https://a.test/x", "https://b.test/x"],
            Some(payload.len() as u64),
            None,
            &destination,
            &options,
            Some(&cancel),
            &mut |_, _| {},
            &mut |_| panic!("取消后不得再切镜像"),
        )
        .unwrap_err();

        assert!(matches!(error, DownloadError::Cancelled), "{error:?}");
        assert_eq!(fetcher.request_count(), 0, "已取消时不得请求任何镜像");
    }

    #[test]
    fn download_options_defaults_are_conservative() {
        let options = DownloadOptions::default();
        assert_eq!(options.max_attempts, 3);
        assert!(options.allow_resume);
        assert!(options.chunk_size >= 64 * 1024);
        assert!(options.retry_delay > Duration::ZERO);
    }

    /// 真实网络下载测试：**默认不跑**（`#[ignore]`）。
    ///
    /// 手动验证：`$env:BLUSHIFT_DL_TEST=1; cargo test --lib deps::downloader -- --ignored`
    /// 该测试会真实下载 65MB mpv 资产并校验 size/SHA256（单测/CI 不允许联网）。
    #[test]
    #[ignore = "真实网络测试：需 BLUSHIFT_DL_TEST=1 且联网（下载 mpv 65MB）"]
    fn real_download_mpv_asset() {
        if std::env::var("BLUSHIFT_DL_TEST").ok().as_deref() != Some("1") {
            return;
        }
        let root = TempDir::new("dl-real-mpv");
        let destination = root.path().join("mpv.zip");
        let lock_component = manifest::lock_component("mpv").expect("deps-lock.json 缺 mpv");
        let url = manifest::lock_download_urls("mpv")
            .into_iter()
            .next()
            .expect("deps-lock.json 的 mpv 无可用 URL");
        let request =
            DownloadRequest::verified(url, lock_component.size, lock_component.sha256.as_deref());
        let report = download(
            &UreqFetcher::new(),
            &request,
            &destination,
            &DownloadOptions::default(),
            &mut |downloaded, total| {
                assert!(total.is_none_or(|total| downloaded <= total));
            },
        )
        .unwrap();
        assert_eq!(report.bytes, lock_component.size.unwrap());
        assert_eq!(
            Some(report.sha256.as_str()),
            lock_component.sha256.as_deref()
        );
    }

    // ── R67：多源 fallback（全部 Mock，零网络）──────────────────────────────

    fn download_options_single_attempt() -> DownloadOptions {
        DownloadOptions {
            max_attempts: 1,
            retry_delay: Duration::ZERO,
            allow_resume: true,
            ..DownloadOptions::default()
        }
    }

    #[test]
    fn fallback_switches_to_mirror_after_link_unavailable() {
        let root = TempDir::new("dl-fallback-404");
        let destination = root.path().join("asset.zip");
        let payload = zip_payload();
        let mock = MockFetcher::new();
        mock.push_response(404, None, None, Vec::new(), None);
        mock.push_bytes(payload.clone());

        let mut fallbacks = Vec::new();
        let report = download_with_fallbacks(
            &mock,
            &[
                "https://upstream.example/asset.zip",
                "https://mirror.example/asset.zip",
            ],
            Some(payload.len() as u64),
            Some(&sha256_bytes(&payload)),
            &destination,
            &download_options_single_attempt(),
            &mut |_, _| {},
            &mut |fallback| {
                fallbacks.push((
                    fallback.failed_url.to_string(),
                    fallback.next_url.to_string(),
                    fallback.error.error_kind(),
                ))
            },
        )
        .unwrap();

        assert_eq!(report.used_url, "https://mirror.example/asset.zip");
        assert_eq!(report.failed_attempts.len(), 1);
        assert_eq!(report.failed_attempts[0].error_kind, "link_unavailable");
        assert_eq!(fallbacks.len(), 1);
        assert_eq!(fallbacks[0].0, "https://upstream.example/asset.zip");
        assert_eq!(fallbacks[0].1, "https://mirror.example/asset.zip");
        assert_eq!(read_all(&destination), payload);
        assert_eq!(mock.request_count(), 2);
    }

    #[test]
    fn fallback_switches_to_mirror_after_sha_mismatch_and_clears_staging() {
        let root = TempDir::new("dl-fallback-sha");
        let destination = root.path().join("asset.zip");
        let payload = zip_payload();
        // 同长度的错误字节：只会触发 Sha256Mismatch（不会先被大小校验拦下）。
        let corrupt: Vec<u8> = payload.iter().map(|byte| byte.wrapping_add(1)).collect();
        let mock = MockFetcher::new();
        mock.push_bytes(corrupt);
        mock.push_bytes(payload.clone());

        let report = download_with_fallbacks(
            &mock,
            &[
                "https://upstream.example/asset.zip",
                "https://mirror.example/asset.zip",
            ],
            Some(payload.len() as u64),
            Some(&sha256_bytes(&payload)),
            &destination,
            &download_options_single_attempt(),
            &mut |_, _| {},
            &mut |_| {},
        )
        .unwrap();

        assert_eq!(report.used_url, "https://mirror.example/asset.zip");
        assert_eq!(report.failed_attempts[0].error_kind, "checksum_mismatch");
        assert!(
            report.failed_attempts[0].message.contains("SHA256"),
            "{}",
            report.failed_attempts[0].message
        );
        // 换源前必须清空坏 partial（第二源从 0 重下）。
        assert!(read_all(&destination) == payload);
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].range, None, "换源后必须从 0 重下");
    }

    #[test]
    fn fallback_switches_to_mirror_after_html_content_type() {
        let root = TempDir::new("dl-fallback-html");
        let destination = root.path().join("asset.zip");
        let payload = zip_payload();
        let mock = MockFetcher::new();
        mock.push_html(b"<html><body>Wi-Fi login</body></html>".to_vec());
        mock.push_bytes(payload.clone());

        let report = download_with_fallbacks(
            &mock,
            &[
                "https://upstream.example/asset.zip",
                "https://mirror.example/asset.zip",
            ],
            Some(payload.len() as u64),
            Some(&sha256_bytes(&payload)),
            &destination,
            &download_options_single_attempt(),
            &mut |_, _| {},
            &mut |_| {},
        )
        .unwrap();

        assert_eq!(report.used_url, "https://mirror.example/asset.zip");
        assert_eq!(
            report.failed_attempts[0].error_kind,
            "html_or_invalid_format"
        );
        assert_eq!(read_all(&destination), payload);
    }

    #[test]
    fn fallback_all_mirrors_failed_is_structured() {
        let root = TempDir::new("dl-fallback-all-failed");
        let destination = root.path().join("asset.zip");
        let mock = MockFetcher::new();
        mock.push_response(404, None, None, Vec::new(), None);
        mock.push_response(500, None, None, Vec::new(), None);

        let error = download_with_fallbacks(
            &mock,
            &[
                "https://upstream.example/asset.zip",
                "https://mirror.example/asset.zip",
            ],
            Some(1024),
            Some(&"00".repeat(32)),
            &destination,
            &download_options_single_attempt(),
            &mut |_, _| {},
            &mut |_| {},
        )
        .unwrap_err();

        let DownloadError::AllMirrorsFailed { attempts } = &error else {
            panic!("多源全部失败必须返回 AllMirrorsFailed：{error:?}");
        };
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].error_kind, "link_unavailable");
        assert_eq!(attempts[1].error_kind, "network_transient");
        assert_eq!(error.error_kind(), "network_transient");
        assert!(!destination.exists(), "全部失败不得留下 staging 文件");
        let message = error.to_string();
        assert!(message.contains("全部 2 个下载地址"), "{message}");
        assert!(message.contains("upstream.example"), "{message}");
        assert!(message.contains("mirror.example"), "{message}");
    }

    /// Major R73：本地 IO 错误不得被包装成 `AllMirrorsFailed`（不得误报「已切换镜像」），
    /// 也不得归类为 `network_transient`。
    #[test]
    fn fallback_returns_local_io_error_directly_without_mirror_switch() {
        let root = TempDir::new("dl-fallback-local-io");
        // destination 是一个已存在的目录：OpenOptions::open 必然 OSCreate 失败 → DownloadError::Io。
        let destination = root.mkdir("asset.zip");
        let payload = zip_payload();
        let mock = MockFetcher::new();
        mock.push_bytes(payload.clone());
        let mut fallbacks = 0usize;

        let error = download_with_fallbacks(
            &mock,
            &[
                "https://upstream.example/asset.zip",
                "https://mirror.example/asset.zip",
            ],
            Some(payload.len() as u64),
            Some(&sha256_bytes(&payload)),
            &destination,
            &download_options_single_attempt(),
            &mut |_, _| {},
            &mut |_| fallbacks += 1,
        )
        .unwrap_err();

        assert!(
            matches!(error, DownloadError::Io { .. }),
            "本地 IO 错误必须原样返回：{error:?}"
        );
        assert_eq!(error.error_kind(), "local_io");
        assert_eq!(fallbacks, 0, "本地 IO 错误不得触发换源提示");
        assert_eq!(mock.request_count(), 1, "换源没有意义，不得请求第二个地址");
    }

    /// Major R73：等长但 SHA256 不符的残留 partial 必须删除后在同一 attempt 内重下，
    /// 而不是「0 次请求即 fatal」。
    #[test]
    fn equal_length_corrupt_partial_is_deleted_and_redownloaded_in_same_attempt() {
        let root = TempDir::new("dl-equal-bad-partial");
        let destination = root.path().join("asset.zip");
        let payload = zip_payload();
        // 与期望等长的坏文件（只改 1 字节，大小校验先通过）。
        let mut corrupt = payload.clone();
        corrupt[0] ^= 0xFF;
        std::fs::write(&destination, &corrupt).unwrap();
        let mock = MockFetcher::new();
        mock.push_bytes(payload.clone());

        let report = download_with_fallbacks(
            &mock,
            &["https://upstream.example/asset.zip"],
            Some(payload.len() as u64),
            Some(&sha256_bytes(&payload)),
            &destination,
            &download_options_single_attempt(),
            &mut |_, _| {},
            &mut |_| {},
        )
        .expect("坏 partial 应自动重下而不是直接失败");

        assert_eq!(report.report.sha256, sha256_bytes(&payload));
        assert_eq!(read_all(&destination), payload);
        assert_eq!(mock.request_count(), 1, "应在同一 attempt 内请求一次并成功");
    }

    #[test]
    fn single_url_html_content_type_is_direct_error() {
        let root = TempDir::new("dl-html-single");
        let destination = root.path().join("asset.zip");
        let mock = MockFetcher::new();
        mock.push_html(b"<html>login</html>".to_vec());

        let error = download_with_fallbacks(
            &mock,
            &["https://upstream.example/asset.zip"],
            Some(1024),
            Some(&"00".repeat(32)),
            &destination,
            &download_options_single_attempt(),
            &mut |_, _| {},
            &mut |_| {},
        )
        .unwrap_err();
        assert!(matches!(
            error,
            DownloadError::UnexpectedContentType {
                ref content_type,
                ..
            } if content_type.contains("text/html")
        ));
        assert_eq!(error.error_kind(), "html_or_invalid_format");
        assert!(!destination.exists());
    }

    #[test]
    fn error_kind_classification_is_stable() {
        assert_eq!(
            DownloadError::Transport("t".to_string()).error_kind(),
            "network_transient"
        );
        assert_eq!(
            DownloadError::HttpStatus {
                url: "u".to_string(),
                status: 404
            }
            .error_kind(),
            "link_unavailable"
        );
        assert_eq!(
            DownloadError::HttpStatus {
                url: "u".to_string(),
                status: 403
            }
            .error_kind(),
            "link_unavailable"
        );
        assert_eq!(
            DownloadError::HttpStatus {
                url: "u".to_string(),
                status: 503
            }
            .error_kind(),
            "network_transient"
        );
        assert_eq!(
            DownloadError::Sha256Mismatch {
                expected: "a".to_string(),
                actual: "b".to_string()
            }
            .error_kind(),
            "checksum_mismatch"
        );
        assert_eq!(
            DownloadError::UnexpectedContentType {
                url: "u".to_string(),
                content_type: "text/html".to_string()
            }
            .error_kind(),
            "html_or_invalid_format"
        );
        // Major R73：本地 IO 是独立分类（不是网络瞬断）。
        assert_eq!(
            DownloadError::Io {
                path: PathBuf::from("x"),
                message: "磁盘已满".to_string()
            }
            .error_kind(),
            "local_io"
        );
        assert!(is_html_content_type(Some("TEXT/HTML; charset=utf-8")));
        assert!(is_html_content_type(Some("application/xhtml+xml")));
        assert!(!is_html_content_type(Some("application/zip")));
        assert!(!is_html_content_type(None));
    }
}
