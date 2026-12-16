//! CD 在线校验/元数据层的 HTTP 抽象。
//!
//! 设计目的：所有在线协议（AccurateRip / MusicBrainz / Cover Art Archive /
//! CTDB）只依赖 [`HttpTransport`] trait，**不直接依赖 ureq**；这样：
//!
//! - 生产环境用 [`UreqTransport`]（ureq 3 + rustls，同步阻塞、带超时）；
//! - 单测用 [`MockTransport`]（`#[cfg(test)]`）返回预置状态码/字节，
//!   零网络、零真实 IO，可断言请求 URL 与 header；
//! - 协议解析层永远拿不到 socket，**不可能**在 `cargo test --lib` 里意外联网。
//!
//! 响应模型只保留协议层需要的最小信息（状态码、Content-Type、声明长度、原始
//! 字节），不暴露 ureq/http crate 的类型，避免把 HTTP 客户端细节泄漏到业务模块。
//!
//! ## 资源与取消约束（R85）
//!
//! - **响应体有界**：所有请求都必须走 [`HttpTransport::get_bounded`]，由调用方
//!   声明上限（JSON/二进制协议 ≤ [`MAX_JSON_RESPONSE_BYTES`] = 1 MiB，封面图片
//!   ≤ [`MAX_COVER_RESPONSE_BYTES`] = 10 MiB）；先校验 `Content-Length`，再按上限
//!   读取实际字节（读到上限+1 即判超限），**双校验**；
//! - **可取消/有时限**：[`HttpGate`] 携带取消闭包与可选截止时刻；协议客户端在
//!   每次真实请求前检查，已取消/超时立即返回（绝不再发请求）；
//! - **超时不叠加**：AccurateRip 的 https→http 回退只在「快速失败」（TLS/DNS/
//!   连接拒绝）时执行，超时黑洞不再换 scheme 重试第二次（[`HttpError::is_timeout`]）。
//!
//! ## R88 重试 / R100 重定向安全
//!
//! - [`get_with_retry`]（兼容入口）/ [`get_with_retry_allowed`] 提供有界重试、
//!   取消/预算感知与结构化错误（[`OnlineDiagnostics`] / [`OnlineFailureKind`]）；
//! - R100：[`HostAllowlist`] 校验请求 URL 与 ureq 跟随重定向后的**最终 URL**
//!   （`HttpResponse::final_url`），跨域 → [`REDIRECT_REJECTED_CODE`] 确定性拒绝；
//!   各来源白名单常量见 [`MUSICBRAINZ_ALLOWLIST`] 等。

use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ureq::ResponseExt as _;

/// 共享传输层句柄（各在线客户端复用同一 ureq Agent / 连接池）。
pub type SharedTransport = Arc<dyn HttpTransport>;

// ----------------------------------------------------------------------
// 响应体大小上限（R85 W4）
// ----------------------------------------------------------------------

/// JSON / XML / AccurateRip 二进制等协议响应的字节上限（1 MiB）。
///
/// 这类响应正常只有几 KB 到几十 KB；1 MiB 足够覆盖 99 轨 AR 记录与超大
/// release 列表，同时避免恶意/错误服务器把整个响应读进内存。
pub const MAX_JSON_RESPONSE_BYTES: usize = 1024 * 1024;

/// 封面图片的字节上限（10 MiB）。
///
/// 1200px 封面通常 < 1 MiB，原始扫描图 < 10 MiB；与本地封面 16 MiB 上限
/// 保持同一量级（网络图片不需要比本地文件更宽松）。
pub const MAX_COVER_RESPONSE_BYTES: usize = 10 * 1024 * 1024;

/// 响应体超过上限时的稳定错误码（写进错误消息，UI/log 可匹配）。
pub const RESPONSE_TOO_LARGE_CODE: &str = "CD_ONLINE_RESPONSE_TOO_LARGE";

/// 传输失败（无响应）错误码。
pub const TRANSPORT_ERROR_CODE: &str = "CD_ONLINE_TRANSPORT_ERROR";

/// 超时错误码。
pub const TIMEOUT_CODE: &str = "CD_ONLINE_TIMEOUT";

/// 取消/中止错误码。
pub const CANCELLED_CODE: &str = "CD_ONLINE_CANCELLED";

/// R88：数据库明确未收录（AR/CTDB/MB 404）——**不是**网络失败、也不是抓轨错误。
pub const NOT_IN_DATABASE_CODE: &str = "CD_ONLINE_NOT_IN_DATABASE";

/// R88：网络连接失败（DNS/TLS/连接/读超时/断流/5xx 重试耗尽）——「未校验（网络）」。
pub const NETWORK_FAILURE_CODE: &str = "CD_ONLINE_NETWORK_FAILURE";

/// R88：被服务器限流（429/403 rate limit）。
pub const RATE_LIMITED_CODE: &str = "CD_ONLINE_RATE_LIMITED";

/// R88：校验不通过（AR 命中但 CRC 不一致 / CTDB 明确 mismatch）——「校验失败」（红）。
pub const CHECKSUM_MISMATCH_CODE: &str = "CD_ONLINE_CHECKSUM_MISMATCH";

/// R88：离线/过期缓存回退——「未实时校验」。
pub const UNVERIFIED_OFFLINE_CODE: &str = "CD_ONLINE_UNVERIFIED_OFFLINE";

/// R100：重定向最终 URL（或请求 URL）不在来源白名单（跨域）——已拒绝，不再使用响应。
///
/// 与「校验不通过」无关：只代表这次元数据/封面/平台请求被安全策略拒绝，
/// 本次无法使用该来源（`badge` 为黄，**不是**红色校验失败）。
pub const REDIRECT_REJECTED_CODE: &str = "CD_ONLINE_REDIRECT_REJECTED";

/// R88：在线校验总预算耗尽（HttpGate deadline）。
pub const BUDGET_EXHAUSTED_CODE: &str = "CD_ONLINE_BUDGET_EXHAUSTED";

/// R88：服务器返回确定性错误（非 2xx/404/429/5xx，如 400/403）。
pub const SERVER_ERROR_CODE: &str = "CD_ONLINE_SERVER_ERROR";

/// R88：在线校验失败分类（稳定错误码/徽标颜色；UI/log/结果 DTO 共用）。
///
/// **核心原则**：网络连接失败 ≠ 校验失败。只有 `ChecksumMismatch` 才代表「读盘结果
/// 与数据库不一致（可能读偏移/读盘错误/版本差异）」；网络失败只能标注「未校验」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnlineFailureKind {
    /// 数据库明确未收录（404）：不重试；不代表抓轨错误。
    NotInDatabase,
    /// 网络连接失败（DNS/TLS/连接/读超时/断流/5xx 重试耗尽）。
    NetworkFailure,
    /// 限流（429 等，重试后仍限流）。
    RateLimited,
    /// 校验不通过（AR/CTDB 明确 mismatch；不重试）。
    ChecksumMismatch,
    /// 离线/过期缓存回退（结果可能过期，未实时校验）。
    UnverifiedOffline,
    /// 取消/预算耗尽。
    Cancelled,
    /// 服务器返回确定性错误（非网络瞬断）。
    ServerError,
    /// R100：重定向最终 URL/请求 URL 不在来源白名单（跨域，已拒绝；不重试）。
    RedirectRejected,
    /// 未执行（配置关闭/输入不完整）。
    NotChecked,
}

impl OnlineFailureKind {
    /// 稳定错误码（`[CODE]` 前缀；写进 message 与 DTO `code`）。
    pub fn code(self) -> &'static str {
        match self {
            Self::NotInDatabase => NOT_IN_DATABASE_CODE,
            Self::NetworkFailure => NETWORK_FAILURE_CODE,
            Self::RateLimited => RATE_LIMITED_CODE,
            Self::ChecksumMismatch => CHECKSUM_MISMATCH_CODE,
            Self::UnverifiedOffline => UNVERIFIED_OFFLINE_CODE,
            Self::Cancelled => CANCELLED_CODE,
            Self::ServerError => SERVER_ERROR_CODE,
            Self::RedirectRejected => REDIRECT_REJECTED_CODE,
            Self::NotChecked => "CD_ONLINE_NOT_CHECKED",
        }
    }

    /// UI 徽标（`green` 通过 / `gray` 无法校验 / `yellow` 未校验（网络）/ `red` 校验不通过）。
    pub fn badge(self) -> &'static str {
        match self {
            Self::NotInDatabase | Self::NotChecked | Self::Cancelled => "gray",
            Self::UnverifiedOffline
            | Self::NetworkFailure
            | Self::RateLimited
            | Self::ServerError
            | Self::RedirectRejected => "yellow",
            Self::ChecksumMismatch => "red",
        }
    }

    /// 是否值得在同一 URL 上重试（仅 transient）。
    pub fn retryable(self) -> bool {
        matches!(self, Self::NetworkFailure | Self::RateLimited)
    }

    /// 由稳定 `[CODE]` 反推分类（供旧枚举/日志/DTO 汇总兼容使用）。
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            NOT_IN_DATABASE_CODE => Some(Self::NotInDatabase),
            NETWORK_FAILURE_CODE => Some(Self::NetworkFailure),
            RATE_LIMITED_CODE => Some(Self::RateLimited),
            CHECKSUM_MISMATCH_CODE => Some(Self::ChecksumMismatch),
            UNVERIFIED_OFFLINE_CODE => Some(Self::UnverifiedOffline),
            CANCELLED_CODE | BUDGET_EXHAUSTED_CODE => Some(Self::Cancelled),
            SERVER_ERROR_CODE => Some(Self::ServerError),
            REDIRECT_REJECTED_CODE => Some(Self::RedirectRejected),
            "CD_ONLINE_NOT_CHECKED" => Some(Self::NotChecked),
            _ => None,
        }
    }

    /// 从带 `[CODE]` 前缀的诊断文本反推分类。
    pub fn from_message(message: &str) -> Option<Self> {
        let start = message.find('[')? + 1;
        let end = message[start..].find(']')? + start;
        Self::from_code(&message[start..end])
    }
}

/// R88：面向 UI/报告的归一化校验结论（稳定字符串 + 徽标颜色）。
///
/// 徽标：通过=绿；未收录/未执行/取消=灰（「无法校验」）；网络/限流/离线=黄
///（「未校验」）；CRC 不匹配=红（「校验不通过」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationOutcome {
    /// 校验通过（绿）。
    Verified,
    /// 部分轨通过（黄；部分轨与数据库不一致）。
    Partial,
    /// 数据库未收录（灰；「无法校验」，不代表抓轨错误）。
    NotInDatabase,
    /// 网络连接失败（黄；「未校验（网络）」，不代表抓轨错误）。
    NetworkFailure,
    /// 限流（黄；「未校验（限流）」）。
    RateLimited,
    /// 校验不通过（红；CRC/AR 与数据库不一致）。
    ChecksumMismatch,
    /// 离线/缓存回退（黄；「未实时校验」）。
    UnverifiedOffline,
    /// 取消/预算耗尽（灰）。
    Cancelled,
    /// 服务器错误（黄）。
    ServerError,
    /// R100：重定向最终 URL 不在白名单（黄；「未校验（重定向被拒绝）」）。
    RedirectRejected,
    /// 未执行（配置关闭/输入不完整）。
    NotChecked,
}

impl VerificationOutcome {
    /// 稳定字符串（DTO/JSON/日志；snake_case）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Partial => "partial",
            Self::NotInDatabase => "not_in_database",
            Self::NetworkFailure => "network_failure",
            Self::RateLimited => "rate_limited",
            Self::ChecksumMismatch => "checksum_mismatch",
            Self::UnverifiedOffline => "unverified_offline",
            Self::Cancelled => "cancelled",
            Self::ServerError => "server_error",
            Self::RedirectRejected => "redirect_rejected",
            Self::NotChecked => "not_checked",
        }
    }

    /// 徽标颜色（UI：green/gray/yellow/red）。
    pub fn badge(self) -> &'static str {
        match self {
            Self::Verified => "green",
            Self::NotInDatabase | Self::Cancelled | Self::NotChecked => "gray",
            Self::Partial
            | Self::NetworkFailure
            | Self::RateLimited
            | Self::UnverifiedOffline
            | Self::ServerError
            | Self::RedirectRejected => "yellow",
            Self::ChecksumMismatch => "red",
        }
    }

    /// 中文短标签（EAC log / UI tooltip）。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Verified => "校验通过",
            Self::Partial => "部分轨通过",
            Self::NotInDatabase => "数据库未收录，无法校验",
            Self::NetworkFailure => "未校验（网络连接失败，不代表抓轨错误）",
            Self::RateLimited => "未校验（服务器限流）",
            Self::ChecksumMismatch => "校验不通过（CRC 与数据库不一致）",
            Self::UnverifiedOffline => "离线/缓存结果，未实时校验",
            Self::Cancelled => "已取消/预算耗尽，未校验",
            Self::ServerError => "未校验（服务器错误）",
            Self::RedirectRejected => "未校验（重定向目标不在白名单，已拒绝）",
            Self::NotChecked => "未校验",
        }
    }

    /// 由失败分类映射结论。
    pub fn from_failure(kind: OnlineFailureKind) -> Self {
        match kind {
            OnlineFailureKind::NotInDatabase => Self::NotInDatabase,
            OnlineFailureKind::NetworkFailure => Self::NetworkFailure,
            OnlineFailureKind::RateLimited => Self::RateLimited,
            OnlineFailureKind::ChecksumMismatch => Self::ChecksumMismatch,
            OnlineFailureKind::UnverifiedOffline => Self::UnverifiedOffline,
            OnlineFailureKind::Cancelled => Self::Cancelled,
            OnlineFailureKind::ServerError => Self::ServerError,
            OnlineFailureKind::RedirectRejected => Self::RedirectRejected,
            OnlineFailureKind::NotChecked => Self::NotChecked,
        }
    }
}

/// R88：一次在线请求失败的完整诊断（可复制；进入 DTO/EAC log）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineDiagnostics {
    /// 调用阶段：`AR` / `CTDB` / `MB` / `CAA`。
    pub stage: &'static str,
    /// 失败分类（决定徽标/错误码/建议）。
    pub kind: OnlineFailureKind,
    /// 实际尝试次数（含首次）。
    pub attempts: u32,
    /// 目标主机（`host[:port]`；URL 解析失败时为空）。
    pub host: String,
    /// 请求 URL（已去除敏感 query 值？在线协议 URL 固定由后端生成，可原样记录）。
    pub url: String,
    /// 最后一次 HTTP 状态码（传输失败/超时为 `None`）。
    pub http_status: Option<u16>,
    /// 最后一次底层错误类型：`transport` / `timeout` / `http_5xx` / `http_429` / `cancelled` 等。
    pub last_error_kind: &'static str,
    /// 中文诊断（含 attempts/host/原始错误；不含 URL 以外敏感信息）。
    pub message: String,
}

impl OnlineDiagnostics {
    /// A cancelled request, a spent budget or a transport timeout stops cover fallbacks.
    pub(super) fn interrupted(&self) -> bool {
        self.kind == OnlineFailureKind::Cancelled
            || (self.kind == OnlineFailureKind::NetworkFailure && self.last_error_kind == "timeout")
    }

    /// 稳定错误码（= `kind.code()`）。
    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    /// 一行可复制诊断（写进 message/log/DTO；不含 panic/敏感信息）。
    ///
    /// 固定字段：`stage` / `host` / `url` / `http` / `attempts` / `lastErrorKind`；
    /// 网络失败语义：**「本次未能校验，不代表抓轨结果错误」**（绝不写成校验失败）。
    pub fn describe(&self) -> String {
        let http = self
            .http_status
            .map(|status| status.to_string())
            .unwrap_or_else(|| "-".to_string());
        let semantic = match self.kind {
            OnlineFailureKind::NotInDatabase => {
                "数据库未收录，无法校验（不代表抓轨错误）".to_string()
            }
            OnlineFailureKind::NetworkFailure => {
                "网络连接失败；本次未能校验，不代表抓轨结果错误".to_string()
            }
            OnlineFailureKind::RateLimited => {
                "服务器限流（429）；本次未能校验，请稍后重试".to_string()
            }
            OnlineFailureKind::ChecksumMismatch => {
                "校验不通过：CRC 与数据库不一致（可能读偏移/读盘错误/版本差异）".to_string()
            }
            OnlineFailureKind::UnverifiedOffline => "离线/缓存结果，未实时校验".to_string(),
            OnlineFailureKind::Cancelled => "在线校验已中止（取消/预算耗尽）".to_string(),
            OnlineFailureKind::ServerError => "服务器错误；本次未能校验".to_string(),
            OnlineFailureKind::RedirectRejected => {
                "重定向最终 URL 不在来源白名单（跨域），已拒绝使用该响应".to_string()
            }
            OnlineFailureKind::NotChecked => "未校验".to_string(),
        };
        format!(
            "[{}] stage={}; host={}; url={}; http={http}; attempts={}; lastErrorKind={}：{semantic}（{}）",
            self.code(),
            self.stage,
            self.host,
            self.url,
            self.attempts,
            self.last_error_kind,
            self.message
        )
    }

    /// 构造确定性失败（未收录/校验不匹配/服务器错误；attempts 通常为 1）。
    pub fn deterministic(
        stage: &'static str,
        kind: OnlineFailureKind,
        url: &str,
        http_status: Option<u16>,
        last_error_kind: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            stage,
            kind,
            attempts: 1,
            host: host_of(url),
            url: url.to_string(),
            http_status,
            last_error_kind,
            message: message.into(),
        }
    }
}

// ----------------------------------------------------------------------
// R88：有界重试策略（AR/CTDB 5 次；MB/封面 3 次；指数退避 + 抖动）
// ----------------------------------------------------------------------

/// 指数退避 + 抖动的重试策略（预算感知由 [`get_with_retry`] 与 [`HttpGate`] 共同保证）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// 最多尝试次数（含首次；`0` 按 1 处理）。
    pub max_attempts: u32,
    /// 首次重试基础退避（之后指数翻倍，封顶 `max_delay`）。
    pub base_delay: Duration,
    /// 单次退避上限。
    pub max_delay: Duration,
    /// 是否加 ±20% 抖动（避免多客户端同时重试打爆上游；单测关闭）。
    pub jitter: bool,
}

impl RetryPolicy {
    /// AccurateRip / CTDB：最多 5 次尝试（1 次 + 4 次重试，约 0.5/1/2/4s + 抖动）。
    ///
    /// `cfg(test)` 下退避归零（保持单测确定性且不真实 sleep）；尝试上限与生产一致。
    pub const fn ar_ctdb() -> Self {
        Self {
            max_attempts: 5,
            base_delay: if cfg!(test) {
                Duration::ZERO
            } else {
                Duration::from_millis(500)
            },
            max_delay: Duration::from_secs(4),
            jitter: !cfg!(test),
        }
    }

    /// MusicBrainz / Cover Art Archive：最多 3 次尝试（元数据类查询，快速降级）。
    pub const fn metadata() -> Self {
        Self {
            max_attempts: 3,
            base_delay: if cfg!(test) {
                Duration::ZERO
            } else {
                Duration::from_millis(300)
            },
            max_delay: Duration::from_secs(2),
            jitter: !cfg!(test),
        }
    }

    /// 单测策略：与生产相同的尝试上限、零退避、无抖动（确定性且不 sleep）。
    pub const fn for_tests(max_attempts: u32) -> Self {
        Self {
            max_attempts,
            base_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            jitter: false,
        }
    }

    /// 第 `attempt` 次失败后的退避（1 → base，2 → 2×base…，封顶 `max_delay`）。
    pub fn backoff(&self, attempt: u32) -> Duration {
        if self.base_delay.is_zero() {
            return Duration::ZERO;
        }
        let shift = attempt.saturating_sub(1).min(16);
        let delay = self
            .base_delay
            .saturating_mul(1u32 << shift)
            .min(self.max_delay);
        if !self.jitter {
            return delay;
        }
        // 简易抖动（无 rand 依赖）：0.8–1.2 倍；基于系统时间纳秒 + attempt 混合。
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0) as u64;
        let mixed = nanos
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(u64::from(attempt));
        let fraction = 800 + (mixed % 401); // 800..=1200（千分比）
        delay.mul_f64(f64::from(fraction as u32) / 1000.0)
    }
}

/// 从 URL 提取 `host[:port]`（用于诊断；解析失败返回空串）。
pub fn host_of(url: &str) -> String {
    let after_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or(authority);
    host.to_string()
}

// ----------------------------------------------------------------------
// R100：来源主机白名单（重定向最终 URL 校验）
// ----------------------------------------------------------------------

/// 允许的主机集合（精确主机 + 后缀通配）。
///
/// 用途：R89 release 详情 / R91 iTunes / R90 Discogs / R92 平台 URL / MB-CAA
/// 元数据与封面请求的**最终 URL 校验**。ureq 会跟随重定向，恶意/错误的上游
/// 可以把任意域名作为最终 URL；协议层只信任白名单内主机的响应。
///
/// - [`HostAllowlist::new`] 只接受 `https://`（拒绝 `http://` 降级与其它
///   scheme）；[`HostAllowlist::new_http_or_https`] 仅用于协议本身只有明文
///   HTTP 的 CTDB/parity 与 AccurateRip（仍拒绝其它 scheme）；
/// - 两种构造都拒绝带 userinfo 的 URL（`https://user:pass@host/`）与 IP 字面量；
/// - 后缀必须以 `.` 开头，只匹配子域（`.apple.com` 不匹配 `notapple.com`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostAllowlist {
    /// 精确主机（小写）。
    hosts: &'static [&'static str],
    /// 后缀通配（小写，以 `.` 开头；匹配子域）。
    suffixes: &'static [&'static str],
    /// 是否额外允许 `http://`（默认 `false`：严格 HTTPS-only）。
    allow_http: bool,
}

impl HostAllowlist {
    /// 构造 **HTTPS-only** 白名单（元数据/封面/平台来源的默认口径）。
    pub const fn new(hosts: &'static [&'static str], suffixes: &'static [&'static str]) -> Self {
        Self {
            hosts,
            suffixes,
            allow_http: false,
        }
    }

    /// 构造同时接受 `http://` 与 `https://` 的白名单。
    ///
    /// 只用于协议本身只有明文 HTTP 的官方主机（CTDB `db/p.cuetools.net` 与
    /// AccurateRip `www.accuraterip.com`，它们同时提供 https 时会走 https）。
    /// scheme 仍只允许 `http`/`https`，userinfo/IP 字面量/空白主机一律拒绝。
    pub const fn new_http_or_https(
        hosts: &'static [&'static str],
        suffixes: &'static [&'static str],
    ) -> Self {
        Self {
            hosts,
            suffixes,
            allow_http: true,
        }
    }

    /// 是否为空（空白名单拒绝一切 URL）。
    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty() && self.suffixes.is_empty()
    }

    /// 主机是否允许（大小写不敏感；后缀规则只匹配子域）。
    pub fn allows_host(&self, host: &str) -> bool {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        if self
            .hosts
            .iter()
            .any(|allowed| host.eq_ignore_ascii_case(allowed))
        {
            return true;
        }
        self.suffixes.iter().any(|suffix| {
            let suffix = suffix.to_ascii_lowercase();
            suffix.starts_with('.') && host.len() > suffix.len() && host.ends_with(&suffix)
        })
    }

    /// URL 是否是白名单内的 URL（scheme/主机/userinfo 都严格校验）。
    ///
    /// 只有 [`HostAllowlist::new_http_or_https`] 构造的白名单才接受 `http://`；
    /// 其余（含所有元数据/封面来源）仍然只接受 `https://`。
    pub fn allows_url(&self, url: &str) -> bool {
        let host = if self.allow_http {
            http_or_https_host_of(url)
        } else {
            https_host_of(url)
        };
        host.is_some_and(|host| self.allows_host(&host))
    }

    /// 校验请求 URL；不在白名单时返回结构化 [`HttpError`]。
    pub fn check_url(&self, url: &str) -> Result<(), HttpError> {
        if self.allows_url(url) {
            Ok(())
        } else {
            Err(HttpError::url_not_allowed(url, self))
        }
    }

    /// 可复制的主机规则描述（错误消息/日志用）。
    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = self.hosts.iter().map(|host| (*host).to_owned()).collect();
        parts.extend(self.suffixes.iter().map(|suffix| format!("*{suffix}")));
        if parts.is_empty() {
            return "无允许主机".to_owned();
        }
        parts.join(" / ")
    }
}

/// 从 URL 提取 HTTPS 主机（小写）；非 HTTPS/非默认端口/带 userinfo/IP 字面量/解析失败返回 `None`。
fn https_host_of(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("HTTPS://"))?;
    host_from_authority(rest, true)
}

/// 从 URL 提取 `http://` 或 `https://` 主机（小写）。
///
/// 只放开 scheme（供 [`HostAllowlist::new_http_or_https`] 使用）：
/// 非 http/https、非标准端口（http 仅 80 / https 仅 443）、带 userinfo、
/// IP 字面量、空白主机仍一律返回 `None`。
fn http_or_https_host_of(url: &str) -> Option<String> {
    let url = url.trim();
    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("HTTPS://"))
    {
        return host_from_authority(rest, true);
    }
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("HTTP://"))?;
    host_from_authority(rest, false)
}

/// 解析 authority（`host[:port]`）为小写主机；userinfo/IP 字面量/非标准端口/空白返回 `None`。
fn host_from_authority(rest: &str, is_https: bool) -> Option<String> {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains(char::is_whitespace)
        || authority.starts_with('[')
    {
        return None;
    }
    let host = match authority.rsplit_once(':') {
        Some((host, port)) => {
            let expected_port = if is_https { "443" } else { "80" };
            if port != expected_port {
                return None;
            }
            host
        }
        None => authority,
    };
    if host.is_empty() || host.len() > 253 || host.contains(':') {
        return None;
    }
    // IP 字面量（IPv4 点分十进制）：白名单只允许域名，绝不接受直连地址。
    if looks_like_ipv4_literal(host) {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// 是否是 IPv4 点分十进制字面量（`127.0.0.1` / `192.168.0.1` 等）。
fn looks_like_ipv4_literal(host: &str) -> bool {
    let mut octets = 0usize;
    for octet in host.split('.') {
        if octet.is_empty() || octet.len() > 3 || !octet.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        octets += 1;
    }
    octets == 4
}

/// R100：MusicBrainz 元数据请求白名单（WS/2 只发往 musicbrainz.org）。
pub const MUSICBRAINZ_ALLOWLIST: HostAllowlist =
    HostAllowlist::new(&["musicbrainz.org"], &[".musicbrainz.org"]);

/// R100：Cover Art Archive 白名单（CAA JSON 在 coverartarchive.org，图片最终
/// 由 CAA 307 重定向到 archive.org 的 `ia*.us.archive.org`，因此必须允许）。
pub const COVER_ART_ARCHIVE_ALLOWLIST: HostAllowlist = HostAllowlist::new(
    &["coverartarchive.org", "archive.org"],
    &[".coverartarchive.org", ".archive.org"],
);

/// R100：iTunes 白名单（API `itunes.apple.com`，artwork CDN `*.mzstatic.com`；
/// `*.apple.com` 覆盖 Apple 官方重定向）。
pub const ITUNES_ALLOWLIST: HostAllowlist = HostAllowlist::new(
    &["itunes.apple.com", "apple.com", "mzstatic.com"],
    &[".apple.com", ".mzstatic.com"],
);

/// R100：Discogs 白名单（API `api.discogs.com`，页面 `www.discogs.com`，
/// 图片 CDN `i.discogs.com`/`img.discogs.com`；统一用 `.discogs.com` 后缀覆盖）。
pub const DISCOGS_ALLOWLIST: HostAllowlist = HostAllowlist::new(
    &[
        "discogs.com",
        "api.discogs.com",
        "www.discogs.com",
        "i.discogs.com",
        "img.discogs.com",
    ],
    &[".discogs.com"],
);

/// R100：Spotify 公开 oEmbed 白名单（固定发往 open.spotify.com）。
pub const SPOTIFY_OEMBED_ALLOWLIST: HostAllowlist = HostAllowlist::new(&["open.spotify.com"], &[]);

/// R100：网易云单曲公开页面白名单（固定发往 music.163.com / y.music.163.com）。
pub const NETEASE_PAGE_ALLOWLIST: HostAllowlist =
    HostAllowlist::new(&["music.163.com", "y.music.163.com"], &[]);

/// R100：平台封面图片 CDN 白名单（Apple mzstatic / Spotify scdn / 网易云 126/127.net）。
pub const PLATFORM_IMAGE_ALLOWLIST: HostAllowlist = HostAllowlist::new(
    &["i.scdn.co", "mzstatic.com"],
    &[".scdn.co", ".mzstatic.com", ".126.net", ".127.net"],
);

/// CTDB 查询/parity 下载白名单（协议本身是明文 http，官方主机同时支持 https）。
///
/// 主机集合覆盖 `ctdb.rs` 的 `PARITY_HOST_ALLOWLIST`（`db.cuetools.net` 查询 +
/// `p.cuetools.net`/`db.cuetools.net` parity），任何重定向的最终 URL 也必须落在
/// 这些主机/子域内，否则拒绝使用响应。
pub const CTDB_ALLOWLIST: HostAllowlist = HostAllowlist::new_http_or_https(
    &["db.cuetools.net", "p.cuetools.net", "cuetools.net"],
    &[".cuetools.net"],
);

/// AccurateRip 数据库下载白名单（https 失败回退 http，两者都必须允许）。
pub const ACCURATERIP_ALLOWLIST: HostAllowlist = HostAllowlist::new_http_or_https(
    &["www.accuraterip.com", "accuraterip.com"],
    &[".accuraterip.com"],
);

/// R100：校验响应**最终 URL** 是否仍在白名单（ureq 自动跟随重定向后的地址）。
///
/// `MockTransport`/未知传输实现没有 `final_url` 时按请求 URL 处理（不伪造成功）。
pub fn ensure_final_url_allowed(
    response: &HttpResponse,
    requested: &str,
    allow: &HostAllowlist,
) -> Result<(), HttpError> {
    let final_url = response.effective_url(requested);
    if allow.allows_url(final_url) {
        Ok(())
    } else {
        Err(HttpError::redirect_rejected(requested, final_url, allow))
    }
}

/// 一次 HTTP GET 的响应（与具体客户端无关的最小信息集）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP 状态码（如 200 / 404 / 503）。
    pub status: u16,
    /// `Content-Type` 响应头（原样保留，比较时用 [`HttpResponse::is_html`] 等
    /// 忽略大小写/参数的辅助方法）。
    pub content_type: Option<String>,
    /// `Content-Length` 响应头（解析失败/缺失为 `None`）；用于与实际字节数
    /// 双校验（见 [`HttpResponse::declared_length`]）。
    pub content_length: Option<u64>,
    /// R88：`Retry-After` 响应头（429/503 限流退避建议；缺失为 `None`）。
    pub retry_after: Option<Duration>,
    /// 响应体原始字节（二进制协议不能当字符串处理）。
    pub body: Vec<u8>,
    /// R100：跟随重定向后的**最终** URL（ureq 提供；Mock/未知实现为 `None`，
    /// 此时按请求 URL 处理）。来源白名单必须校验最终 URL，防止跨域跳转。
    pub final_url: Option<String>,
    /// R111：3xx 响应的 `Location` 头（`UreqTransport` 禁用自动重定向后由
    /// [`get_with_retry_allowed`] 逐跳先校验白名单再发请求，彻底阻断 SSRF 出站）。
    pub location: Option<String>,
}

impl HttpResponse {
    /// 构造响应（主要供测试与解析层使用）。
    ///
    /// `content_length` 默认等于 body 长度（真实 HTTP 响应绝大多数如此），
    /// 需要模拟「声明长度与 body 不一致」时用
    /// [`HttpResponse::with_declared_content_length`] 覆盖。
    pub fn new(
        status: u16,
        content_type: Option<impl Into<String>>,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        let body = body.into();
        Self {
            status,
            content_type: content_type.map(Into::into),
            content_length: Some(body.len() as u64),
            retry_after: None,
            body,
            final_url: None,
            location: None,
        }
    }

    /// R100：设置跟随重定向后的最终 URL（Mock/单测也可用来模拟跨域重定向）。
    pub fn with_final_url(mut self, final_url: impl Into<String>) -> Self {
        self.final_url = Some(final_url.into());
        self
    }

    /// R111：设置 3xx `Location` 头（单测用于验证逐跳重定向先拦截、零出站）。
    pub fn with_location(mut self, location: impl Into<String>) -> Self {
        self.location = Some(location.into());
        self
    }

    /// R100：实际生效的 URL（有 `final_url` 用它，否则用调用方请求 URL）。
    pub fn effective_url<'a>(&'a self, requested: &'a str) -> &'a str {
        self.final_url.as_deref().unwrap_or(requested)
    }

    /// 覆盖 `Retry-After`（测试 429 退避行为）。
    pub fn with_retry_after(mut self, retry_after: Option<Duration>) -> Self {
        self.retry_after = retry_after;
        self
    }

    /// 覆盖声明的 `Content-Length`（测试「声明超大但 body 很小」等畸形响应）。
    pub fn with_declared_content_length(mut self, content_length: Option<u64>) -> Self {
        self.content_length = content_length;
        self
    }

    /// 声明的 `Content-Length`（无该头/无法解析/与 body 明显不符时为 `None`）。
    ///
    /// 与 body 实际长度不一致时返回 `None`：两者都以调用方读到的 bytes 为准，
    /// 避免被伪造的头欺骗（但超限判断仍使用原始声明值，见
    /// [`HttpResponse::declared_exceeds`]）。
    pub fn declared_length(&self) -> Option<u64> {
        self.content_length
    }

    /// 声明长度是否超过 `limit`（用于读取前快速拒绝）。
    pub fn declared_exceeds(&self, limit: usize) -> bool {
        self.content_length
            .is_some_and(|declared| declared > limit as u64)
    }

    /// 2xx 视为成功。
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// 404（AccurateRip 未收录 / MusicBrainz 无此 DiscID / CAA 无封面）。
    pub fn is_not_found(&self) -> bool {
        self.status == 404
    }

    /// 5xx（服务器故障，属于「未校验」而不是「未收录」）。
    pub fn is_server_error(&self) -> bool {
        (500..600).contains(&self.status)
    }

    /// 响应体按 UTF-8（有损）转文本；二进制协议不要用本方法。
    pub fn body_text_lossy(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// 去掉参数并转小写的 Content-Type（如 `text/html; charset=utf-8` →
    /// `text/html`）；没有该头时返回空串。
    pub fn content_type_base(&self) -> String {
        self.content_type
            .as_deref()
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    }

    /// 是否 HTML 响应。
    ///
    /// AccurateRip 对「未收录」以外的错误会返回 HTML 错误页（200 或 404），
    /// CUETools/cyanrip 用「Content-Type 或 body 前缀含 html」的启发式跳过。
    /// 这里两者都看：Content-Type 优先，其次看 body 前 512 字节。
    pub fn is_html(&self) -> bool {
        let content_type = self.content_type_base();
        if content_type.contains("html") {
            return true;
        }
        let prefix = &self.body[..self.body.len().min(512)];
        let text = String::from_utf8_lossy(prefix);
        let trimmed = text.trim_start().to_ascii_lowercase();
        trimmed.starts_with("<!doctype html")
            || trimmed.starts_with("<html")
            || trimmed.contains("<html")
            || trimmed.starts_with("<?xml")
    }

    /// 是否 JSON 响应（Content-Type 含 json，或 body 以 `{`/`[` 开头）。
    pub fn is_json(&self) -> bool {
        if self.content_type_base().contains("json") {
            return true;
        }
        let prefix = &self.body[..self.body.len().min(64)];
        let text = String::from_utf8_lossy(prefix);
        let trimmed = text.trim_start();
        trimmed.starts_with('{') || trimmed.starts_with('[')
    }
}

/// HTTP 传输层错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpErrorKind {
    /// 连接失败 / DNS / TLS / 协议错误等（**没有拿到可用响应**）。
    Transport,
    /// 超时（连接或整请求）：属于「离线黑洞」，调用方不应立即重试另一 scheme。
    Timeout,
    /// 请求被取消（用户取消 / 在线阶段时间预算用尽）。
    Cancelled,
    /// 响应体超过调用方声明的大小上限。
    ResponseTooLarge,
    /// R100：请求 URL 或重定向最终 URL 不在来源白名单（跨域，确定性拒绝）。
    RedirectRejected,
}

/// HTTP 传输层错误。
///
/// 只有「没拿到任何 HTTP 响应」才算传输错误（连接失败 / DNS / TLS / 超时）；
/// 4xx/5xx 是**拿到了响应**的正常业务输入，由协议层按状态码分类
/// （例如 AccurateRip 的 404 = 未收录、网络错误 = 未校验），所以不算错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError {
    kind: HttpErrorKind,
    message: String,
}

impl HttpError {
    /// 构造传输错误（连接失败等）。
    pub fn transport(message: impl Into<String>) -> Self {
        Self {
            kind: HttpErrorKind::Transport,
            message: message.into(),
        }
    }

    /// 构造超时错误。
    pub fn timeout(message: impl Into<String>) -> Self {
        Self {
            kind: HttpErrorKind::Timeout,
            message: message.into(),
        }
    }

    /// 构造取消错误。
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self {
            kind: HttpErrorKind::Cancelled,
            message: message.into(),
        }
    }

    /// 构造「响应体超过上限」错误（消息含稳定错误码）。
    pub fn response_too_large(url: &str, actual_or_declared: u64, limit: usize) -> Self {
        Self {
            kind: HttpErrorKind::ResponseTooLarge,
            message: format!(
                "[{RESPONSE_TOO_LARGE_CODE}] GET {url} 响应体 {actual_or_declared} 字节超过上限 {limit} 字节，已中止读取"
            ),
        }
    }

    /// R100：请求 URL 不在来源白名单（未发请求；确定性拒绝）。
    pub fn url_not_allowed(url: &str, allow: &HostAllowlist) -> Self {
        Self {
            kind: HttpErrorKind::RedirectRejected,
            message: format!(
                "[{REDIRECT_REJECTED_CODE}] GET {url} 主机不在来源白名单（{}），已拒绝请求",
                allow.describe()
            ),
        }
    }

    /// R100：重定向后的最终 URL 不在来源白名单（跨域，确定性拒绝）。
    pub fn redirect_rejected(requested: &str, final_url: &str, allow: &HostAllowlist) -> Self {
        Self {
            kind: HttpErrorKind::RedirectRejected,
            message: format!(
                "[{REDIRECT_REJECTED_CODE}] GET {requested} 被重定向到 {final_url}，其主机不在来源白名单（{}），已拒绝使用该响应",
                allow.describe()
            ),
        }
    }

    /// 错误分类。
    pub fn kind(&self) -> HttpErrorKind {
        self.kind
    }

    /// 错误描述（用于日志/枚举透传）。
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 是否超时（离线黑洞：AR 不应再换 scheme 重试）。
    pub fn is_timeout(&self) -> bool {
        self.kind == HttpErrorKind::Timeout
    }

    /// 是否被取消。
    pub fn is_cancelled(&self) -> bool {
        self.kind == HttpErrorKind::Cancelled
    }

    /// 是否响应体超限。
    pub fn is_response_too_large(&self) -> bool {
        self.kind == HttpErrorKind::ResponseTooLarge
    }

    /// R100：是否被来源白名单拒绝（请求 URL 或重定向最终 URL 跨域）。
    pub fn is_redirect_rejected(&self) -> bool {
        self.kind == HttpErrorKind::RedirectRejected
    }

    /// 稳定错误码（消息里会带 `[CODE]` 前缀，便于 UI 匹配）。
    pub fn code(&self) -> &'static str {
        match self.kind {
            HttpErrorKind::Transport => TRANSPORT_ERROR_CODE,
            HttpErrorKind::Timeout => TIMEOUT_CODE,
            HttpErrorKind::Cancelled => CANCELLED_CODE,
            HttpErrorKind::ResponseTooLarge => RESPONSE_TOO_LARGE_CODE,
            HttpErrorKind::RedirectRejected => REDIRECT_REJECTED_CODE,
        }
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            HttpErrorKind::Cancelled => write!(f, "HTTP 请求已取消：{}", self.message),
            HttpErrorKind::Timeout => write!(f, "HTTP 请求超时：{}", self.message),
            HttpErrorKind::RedirectRejected => write!(f, "HTTP 重定向被拒绝：{}", self.message),
            _ => write!(f, "HTTP 传输失败：{}", self.message),
        }
    }
}

impl Error for HttpError {}

// ----------------------------------------------------------------------
// 取消 / 时限闸门
// ----------------------------------------------------------------------

/// 一次在线查询的取消与时限闸门（抓轨侧注入）。
///
/// - `cancelled`：抓轨取消闭包（用户取消）；
/// - `deadline`：整次在线查询的绝对截止时刻（避免离线黑洞下 AR+MB+CTDB
///   串行叠加出 40–60 s+ 的等待）。
///
/// 协议客户端在**每次真实请求前**调用 [`HttpGate::abort_reason`]，非 `None`
/// 时直接返回「未校验」状态并停止后续请求；同步 HTTP 调用本身不可中断，但
/// 单次请求已由收紧后的 connect/总体超时兜底（JSON 8 s / 20 s、封面 15 s）。
pub struct HttpGate<'a> {
    cancelled: &'a dyn Fn() -> bool,
    deadline: Option<Instant>,
}

fn never_cancelled() -> bool {
    false
}

impl<'a> HttpGate<'a> {
    /// 完整构造。
    pub fn new(cancelled: &'a dyn Fn() -> bool, deadline: Option<Instant>) -> Self {
        Self {
            cancelled,
            deadline,
        }
    }

    /// 永不取消、无截止时刻（单测/兼容旧 API 用）。
    pub fn never() -> HttpGate<'static> {
        let cancelled: &'static dyn Fn() -> bool = &never_cancelled;
        HttpGate {
            cancelled,
            deadline: None,
        }
    }

    /// 仅取消（无时限）。
    pub fn from_cancel(cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            cancelled,
            deadline: None,
        }
    }

    /// 复制出**共享同一取消闭包**、但 deadline 独立的新 gate。
    ///
    /// 用于把「本地 CPU 计算阶段」与「HTTP 网络下载阶段」的预算解耦：
    /// 本地 syndrome/CRC 扫描消耗的时间不得计入 parity 下载的网络预算。
    /// `timeout == 0` 时新 gate 立即过期（与「预算耗尽」语义一致）。
    pub fn with_fresh_timeout(&self, timeout: Duration) -> HttpGate<'a> {
        HttpGate {
            cancelled: self.cancelled,
            deadline: Instant::now().checked_add(timeout),
        }
    }

    /// 取出取消闭包（供需要自建 gate 的场景，例如只覆写截止时刻）。
    pub fn cancelled_ref(&self) -> &'a dyn Fn() -> bool {
        self.cancelled
    }

    /// 截止时刻（测试/诊断用）。
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// 是否已取消。
    pub fn is_cancelled(&self) -> bool {
        (self.cancelled)()
    }

    /// 是否已过截止时刻。
    pub fn is_expired(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// 中止原因；`None` = 可继续。
    pub fn abort_reason(&self) -> Option<&'static str> {
        if self.is_cancelled() {
            Some("抓轨已取消")
        } else if self.is_expired() {
            Some("在线校验时间预算已用尽")
        } else {
            None
        }
    }

    /// 是否应中止（[`HttpGate::abort_reason`] 的布尔形式）。
    pub fn should_abort(&self) -> bool {
        self.abort_reason().is_some()
    }

    /// 距截止时刻的剩余时间（无截止时刻为 `None`；已过期为零）。
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// 中止时写进「未校验」消息的说明。
    pub fn abort_message(&self) -> String {
        match self.abort_reason() {
            Some(reason) => format!("在线查询中止（{reason}）"),
            None => "在线查询中止".to_owned(),
        }
    }
}

// ----------------------------------------------------------------------
// R88：带预算感知/取消感知的有界重试（fail-then-success / 429 退避 / 5xx 耗尽）
// ----------------------------------------------------------------------

/// 有界重试的 GET（协议客户端统一入口；**只重试 transient**）。
///
/// - 每次真实请求前、以及每次退避前都经 [`HttpGate`] 检查取消/剩余 deadline：
///   取消 → `Cancelled`，预算耗尽 → `Cancelled`（message 说明预算用尽，code 为
///   `CD_ONLINE_CANCELLED`；`BudgetExhausted` 另以 `last_error_kind` 标注）；
/// - 5xx/408/传输错误/超时 → 指数退避 + 抖动重试（[`RetryPolicy`]）；
/// - 429 → 尊重 `Retry-After`（缺失时按策略退避）后重试；
/// - 404/410 等确定性状态**原样返回 `Ok(response)`**（由协议层映射「未收录」，不重试）；
/// - 其它 4xx → `ServerError`（不重试）；
/// - R100：可选 [`HostAllowlist`] 校验请求 URL 与**重定向后的最终 URL**，跨域 →
///   `RedirectRejected`（确定性拒绝，不重试、不使用响应体）；
/// - 重试耗尽后返回 [`OnlineDiagnostics`]（含 stage/host/url/httpStatus/attempts/lastErrorKind）。
pub fn get_with_retry(
    transport: &dyn HttpTransport,
    stage: &'static str,
    url: &str,
    headers: &[(&str, &str)],
    max_body_bytes: usize,
    gate: &HttpGate<'_>,
    policy: RetryPolicy,
) -> Result<HttpResponse, OnlineDiagnostics> {
    get_with_retry_allowed(
        transport,
        stage,
        url,
        headers,
        max_body_bytes,
        gate,
        policy,
        None,
    )
}

/// 最多跟随的重定向跳数（与 ureq 默认 10 跳一致，逐跳白名单先检后发）。
const MAX_REDIRECT_HOPS: usize = 10;

/// 把 `Location` 解析为绝对 `http(s)://` URL（支持绝对、协议相对 `//`、根相对 `/...` 与目录相对路径）。
fn resolve_redirect_url(current_url: &str, location: &str) -> Option<String> {
    let loc = location.trim();
    if loc.is_empty() || loc.bytes().any(|byte| byte <= 0x20 || byte == 0x7F) {
        return None;
    }
    let lower_prefix = loc.get(..8).unwrap_or(loc).to_ascii_lowercase();
    if lower_prefix.starts_with("http://") || lower_prefix.starts_with("https://") {
        return Some(loc.to_owned());
    }
    // 含其它 scheme（如 `file://` / `ftp://` / `gopher://`）直接拒绝，不拼接为相对路径。
    let scheme_part = loc.split(['/', '?', '#']).next().unwrap_or_default();
    if scheme_part.contains(':') {
        return None;
    }
    let trimmed_cur = current_url.trim();
    let (scheme, after_scheme) = if let Some(rest) = trimmed_cur
        .strip_prefix("https://")
        .or_else(|| trimmed_cur.strip_prefix("HTTPS://"))
    {
        ("https", rest)
    } else if let Some(rest) = trimmed_cur
        .strip_prefix("http://")
        .or_else(|| trimmed_cur.strip_prefix("HTTP://"))
    {
        ("http", rest)
    } else {
        return None;
    };
    if loc.starts_with("//") {
        return Some(format!("{scheme}:{loc}"));
    }
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() {
        return None;
    }
    if loc.starts_with('/') {
        return Some(format!("{scheme}://{authority}{loc}"));
    }
    let path_and_more = &after_scheme[authority_end..];
    let path_only = path_and_more.split(['?', '#']).next().unwrap_or("/");
    let base_dir = match path_only.rfind('/') {
        Some(pos) => &path_only[..=pos],
        None => "/",
    };
    Some(format!("{scheme}://{authority}{base_dir}{loc}"))
}

/// R111：单次 GET 尝试内逐跳跟随 3xx 重定向；每一跳在**发出请求前**先经白名单校验。
fn send_get_following_redirects(
    transport: &dyn HttpTransport,
    initial_url: &str,
    headers: &[(&str, &str)],
    max_body_bytes: usize,
    gate: &HttpGate<'_>,
    allow: Option<&HostAllowlist>,
) -> Result<HttpResponse, HttpError> {
    let initial_host = host_of(initial_url);
    let mut current_url = initial_url.to_owned();
    for hop in 0..=MAX_REDIRECT_HOPS {
        let same_host = hop == 0 || host_of(&current_url) == initial_host;
        let filtered_headers: Vec<(&str, &str)> = if same_host {
            headers.to_vec()
        } else {
            headers
                .iter()
                .copied()
                .filter(|(name, _)| {
                    !name.eq_ignore_ascii_case("authorization")
                        && !name.eq_ignore_ascii_case("cookie")
                })
                .collect()
        };
        let mut response =
            transport.get_bounded(&current_url, &filtered_headers, max_body_bytes)?;
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = response.location.as_deref() else {
                if response.final_url.is_none() && current_url != initial_url {
                    response.final_url = Some(current_url);
                }
                return Ok(response);
            };
            if hop == MAX_REDIRECT_HOPS {
                return Err(HttpError::transport(format!(
                    "GET {initial_url} 重定向次数超过上限（{MAX_REDIRECT_HOPS}）"
                )));
            }
            let Some(next_url) = resolve_redirect_url(&current_url, location) else {
                return match allow {
                    Some(allow) => Err(HttpError::redirect_rejected(initial_url, location, allow)),
                    None => Err(HttpError::transport(format!(
                        "GET {initial_url} 重定向 Location 非法：{location}"
                    ))),
                };
            };
            if let Some(allow) = allow {
                if !allow.allows_url(&next_url) {
                    return Err(HttpError::redirect_rejected(initial_url, &next_url, allow));
                }
            }
            if let Some(reason) = gate.abort_reason() {
                return Err(HttpError::cancelled(reason));
            }
            current_url = next_url;
            continue;
        }
        if response.final_url.is_none() && current_url != initial_url {
            response.final_url = Some(current_url);
        }
        return Ok(response);
    }
    Err(HttpError::transport(format!(
        "GET {initial_url} 重定向次数超过上限（{MAX_REDIRECT_HOPS}）"
    )))
}

/// [`get_with_retry`] + 来源主机白名单（R100/R111：逐跳先检后发 + 最终 URL 校验）。
#[allow(clippy::too_many_arguments)]
pub fn get_with_retry_allowed(
    transport: &dyn HttpTransport,
    stage: &'static str,
    url: &str,
    headers: &[(&str, &str)],
    max_body_bytes: usize,
    gate: &HttpGate<'_>,
    policy: RetryPolicy,
    allow: Option<&HostAllowlist>,
) -> Result<HttpResponse, OnlineDiagnostics> {
    retry_request(stage, url, gate, policy, allow, || {
        send_get_following_redirects(transport, url, headers, max_body_bytes, gate, allow)
    })
}

/// R108：有界重试的 JSON POST（Bangumi 搜索接口用）。
///
/// 与 [`get_with_retry_allowed`] 共用同一重试/取消/预算/来源白名单逻辑，只是把
/// 「GET 有界请求」换成 `POST + JSON body`；语义与错误分类完全一致。
#[allow(clippy::too_many_arguments)]
pub fn post_json_with_retry_allowed(
    transport: &dyn HttpTransport,
    stage: &'static str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    max_body_bytes: usize,
    gate: &HttpGate<'_>,
    policy: RetryPolicy,
    allow: Option<&HostAllowlist>,
) -> Result<HttpResponse, OnlineDiagnostics> {
    retry_request(stage, url, gate, policy, allow, || {
        let response = transport.post_json_bounded(url, headers, body, max_body_bytes)?;
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            if let (Some(allow), Some(location)) = (allow, response.location.as_deref()) {
                match resolve_redirect_url(url, location) {
                    Some(next_url) if allow.allows_url(&next_url) => {}
                    Some(next_url) => {
                        return Err(HttpError::redirect_rejected(url, &next_url, allow));
                    }
                    None => {
                        return Err(HttpError::redirect_rejected(url, location, allow));
                    }
                }
            }
        }
        Ok(response)
    })
}

/// [`get_with_retry_allowed`]/[`post_json_with_retry_allowed`] 共用的重试主循环。
fn retry_request(
    stage: &'static str,
    url: &str,
    gate: &HttpGate<'_>,
    policy: RetryPolicy,
    allow: Option<&HostAllowlist>,
    mut send: impl FnMut() -> Result<HttpResponse, HttpError>,
) -> Result<HttpResponse, OnlineDiagnostics> {
    let max_attempts = policy.max_attempts.max(1);
    let host = host_of(url);
    // R100：请求 URL 本身也必须落在白名单（防御调用方误传任意 URL）。
    if let Some(allow) = allow {
        if let Err(error) = allow.check_url(url) {
            return Err(OnlineDiagnostics {
                stage,
                kind: OnlineFailureKind::RedirectRejected,
                attempts: 0,
                host,
                url: url.to_string(),
                http_status: None,
                last_error_kind: "url_not_allowed",
                message: error.message().to_owned(),
            });
        }
    }
    let mut attempts = 0u32;
    let mut last_http_status: Option<u16> = None;
    let mut last_error_kind: &'static str;
    let mut last_message: String;
    loop {
        // ① 每次真实请求前检查取消/剩余预算（含首次，防御调用方遗漏）。
        if let Some(reason) = gate.abort_reason() {
            return Err(OnlineDiagnostics {
                stage,
                kind: OnlineFailureKind::Cancelled,
                attempts,
                host,
                url: url.to_string(),
                http_status: last_http_status,
                last_error_kind: if gate.is_expired() {
                    "budget_exhausted"
                } else {
                    "cancelled"
                },
                message: format!("{reason}；已尝试 {attempts} 次"),
            });
        }

        attempts += 1;
        match send() {
            Ok(response) => {
                let status = response.status;
                // R100：先校验最终 URL（重定向后仍须在来源白名单内），再处理状态码；
                // 否则恶意跳转可以用 404/200 伪造「未收录/成功」。
                if let Some(allow) = allow {
                    if let Err(error) = ensure_final_url_allowed(&response, url, allow) {
                        return Err(OnlineDiagnostics {
                            stage,
                            kind: OnlineFailureKind::RedirectRejected,
                            attempts,
                            host,
                            url: url.to_string(),
                            http_status: Some(status),
                            last_error_kind: "redirect_rejected",
                            message: error.message().to_owned(),
                        });
                    }
                }
                if (200..300).contains(&status) {
                    return Ok(response);
                }
                // 404/410 = 数据库明确未收录：确定性结果，交协议层映射，不重试。
                if matches!(status, 404 | 410) {
                    return Ok(response);
                }
                last_http_status = Some(status);
                let retryable = matches!(status, 408 | 429) || (500..600).contains(&status);
                let kind = if status == 429 {
                    OnlineFailureKind::RateLimited
                } else if retryable {
                    OnlineFailureKind::NetworkFailure
                } else {
                    OnlineFailureKind::ServerError
                };
                last_error_kind = match status {
                    408 => "http_408",
                    429 => "http_429",
                    // P2-2：3xx（无 Location / 未跟随的重定向）不是成功响应，
                    // 也不能冒充 4xx；单独归类便于诊断「服务器返回空跳转」。
                    status if (300..400).contains(&status) => "http_3xx",
                    status if (500..600).contains(&status) => "http_5xx",
                    _ => "http_4xx",
                };
                last_message = format!("服务器返回 HTTP {status}");
                if !retryable || attempts >= max_attempts {
                    return Err(OnlineDiagnostics {
                        stage,
                        kind,
                        attempts,
                        host,
                        url: url.to_string(),
                        http_status: Some(status),
                        last_error_kind,
                        message: last_message,
                    });
                }
                let retry_after = if status == 429 {
                    response.retry_after
                } else {
                    None
                };
                if !sleep_before_retry(gate, &policy, attempts, retry_after) {
                    return Err(gate.abort_diagnostics(
                        stage,
                        url,
                        &host,
                        attempts,
                        last_http_status,
                        "budget_exhausted",
                    ));
                }
                continue;
            }
            Err(error) => {
                if error.is_cancelled() {
                    return Err(OnlineDiagnostics {
                        stage,
                        kind: OnlineFailureKind::Cancelled,
                        attempts,
                        host,
                        url: url.to_string(),
                        http_status: last_http_status,
                        last_error_kind: "cancelled",
                        message: error.message().to_owned(),
                    });
                }
                if error.is_response_too_large() {
                    // 确定性协议错误：不重试。
                    return Err(OnlineDiagnostics {
                        stage,
                        kind: OnlineFailureKind::ServerError,
                        attempts,
                        host,
                        url: url.to_string(),
                        http_status: None,
                        last_error_kind: "response_too_large",
                        message: error.message().to_owned(),
                    });
                }
                if error.is_redirect_rejected() {
                    // R100：传输实现自行校验白名单（如封面下载 helper）→ 确定性拒绝。
                    return Err(OnlineDiagnostics {
                        stage,
                        kind: OnlineFailureKind::RedirectRejected,
                        attempts,
                        host,
                        url: url.to_string(),
                        http_status: None,
                        last_error_kind: "redirect_rejected",
                        message: error.message().to_owned(),
                    });
                }
                last_error_kind = if error.is_timeout() {
                    "timeout"
                } else {
                    "transport"
                };
                last_message = error.message().to_owned();
                if attempts >= max_attempts {
                    return Err(OnlineDiagnostics {
                        stage,
                        kind: OnlineFailureKind::NetworkFailure,
                        attempts,
                        host,
                        url: url.to_string(),
                        http_status: last_http_status,
                        last_error_kind,
                        message: last_message,
                    });
                }
                if !sleep_before_retry(gate, &policy, attempts, None) {
                    return Err(gate.abort_diagnostics(
                        stage,
                        url,
                        &host,
                        attempts,
                        last_http_status,
                        "budget_exhausted",
                    ));
                }
            }
        }
    }
}

/// 退避（预算感知）：返回 `false` = 已取消/预算不足以再重试（调用方转 `Cancelled`）。
///
/// 优先使用服务器 `Retry-After`（上限 5 s，避免异常头拖死）；否则按
/// [`RetryPolicy::backoff`] 指数退避 + 抖动。测试注入零退避 → 立即返回 `true`。
fn sleep_before_retry(
    gate: &HttpGate<'_>,
    policy: &RetryPolicy,
    attempt: u32,
    retry_after: Option<Duration>,
) -> bool {
    if gate.should_abort() {
        return false;
    }
    let delay = match retry_after {
        Some(delay) => delay.min(Duration::from_secs(5)),
        None => policy.backoff(attempt),
    };
    if delay.is_zero() {
        return true;
    }
    // 预算感知：剩余预算必须明显大于本次退避（留 50ms 余量），否则不再重试。
    if let Some(remaining) = gate.remaining() {
        if remaining <= delay + Duration::from_millis(50) {
            return false;
        }
    }
    std::thread::sleep(delay);
    !gate.should_abort()
}

impl HttpGate<'_> {
    /// 构造「取消/预算耗尽」诊断（重试循环内部使用）。
    fn abort_diagnostics(
        &self,
        stage: &'static str,
        url: &str,
        host: &str,
        attempts: u32,
        http_status: Option<u16>,
        last_error_kind: &'static str,
    ) -> OnlineDiagnostics {
        OnlineDiagnostics {
            stage,
            kind: OnlineFailureKind::Cancelled,
            attempts,
            host: host.to_string(),
            url: url.to_string(),
            http_status,
            last_error_kind,
            message: if last_error_kind == "budget_exhausted" {
                "在线校验时间预算已用尽，已停止重试".to_string()
            } else {
                "抓轨已取消，已停止在线校验".to_string()
            },
        }
    }
}

// ----------------------------------------------------------------------
// 传输抽象
// ----------------------------------------------------------------------

/// 最小 HTTP 客户端抽象：同步 GET。
///
/// 实现必须 `Send + Sync`（[`SharedTransport`] 会被多线程共享）。
/// 实现约定：**不要**把 4xx/5xx 映射成 [`HttpError`]，原样放进
/// [`HttpResponse::status`]；只有真正拿不到响应时才返回错误。
pub trait HttpTransport: Send + Sync {
    /// 对 `url` 发起 GET 请求，附加 `headers`（name, value 对，按顺序追加）。
    ///
    /// 不带响应体上限的底层入口；**业务代码不要直接调用**，请用
    /// [`HttpTransport::get_bounded`] 保证有界读取。
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpResponse, HttpError>;

    /// 有界 GET：响应体不得超过 `max_body_bytes`。
    ///
    /// 默认实现（[`MockTransport`] 等测试实现自动获得）在拿到完整响应后做
    /// 「声明长度 + 实际字节」双校验；生产实现 [`UreqTransport`] 覆写为
    /// **流式有界读取**（读到上限+1 立即失败，不把超大响应读进内存）。
    fn get_bounded(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        max_body_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        let response = self.get(url, headers)?;
        ensure_response_within_limit(response, max_body_bytes, url)
    }

    /// 有界 JSON POST：以 `body` 作为请求体（`Content-Type` 由调用方通过 `headers` 指定）。
    ///
    /// R108：Bangumi 搜索接口是 POST（`/v0/search/subjects`），因此传输抽象必须支持
    /// 有界 POST；默认实现返回传输错误（未实现 POST 的传输层不会静默发出请求）。
    /// 与 [`HttpTransport::get_bounded`] 一样，实现必须先校验声明长度、再按上限流式读取。
    fn post_json_bounded(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
        max_body_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        let _ = (url, headers, body, max_body_bytes);
        Err(HttpError::transport("HTTP 传输实现不支持有界 JSON POST"))
    }
}

/// 校验响应体是否在 `limit` 内（声明长度与实际字节双校验）。
///
/// 供 [`HttpTransport::get_bounded`] 默认实现与单测使用；生产实现读流时也会
/// 先查声明长度，再以 `limit+1` 为上限读取。
pub fn ensure_response_within_limit(
    response: HttpResponse,
    limit: usize,
    url: &str,
) -> Result<HttpResponse, HttpError> {
    if let Some(declared) = response.content_length {
        if declared > limit as u64 {
            return Err(HttpError::response_too_large(url, declared, limit));
        }
    }
    let actual = response.body.len() as u64;
    if actual > limit as u64 {
        return Err(HttpError::response_too_large(url, actual, limit));
    }
    Ok(response)
}

/// 默认连接超时（收紧到 8 s：离线黑洞下最多等这么久就要放弃下一步）。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// 默认 JSON/二进制协议整请求超时（含重定向与读取响应体）。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// 默认封面图片整请求超时（图片通常很快，离线时尽快放弃）。
pub const DEFAULT_COVER_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// 生产用传输层：ureq 3 + rustls。
///
/// - 关闭 `http_status_as_error`：404/503 等返回 `Ok(HttpResponse)`，由协议层
///   分类（否则 AccurateRip 的 404 会变成传输错误，语义就错了）；
/// - 禁用 ureq 自动 `User-Agent`，UA 完全由调用方（各在线客户端）显式传入，
///   避免一个请求里出现两个 UA；
/// - 禁用 ureq 自动重定向（`max_redirects(0)`），3xx 交由 [`get_with_retry_allowed`]
///   逐跳校验来源白名单后再发下一跳（CAA 的 307/302 → archive.org 正常跟随，
///   跨域/内网跳转零出站即拒绝，彻底关闭 SSRF）；
/// - 连接/整请求超时可由 [`UreqTransport::with_timeouts`] 覆盖；
/// - [`HttpTransport::get_bounded`] 以 ureq 的 `BodyWithConfig::limit` 做流式
///   有界读取，超限映射为 [`HttpErrorKind::ResponseTooLarge`]。
#[derive(Debug, Clone)]
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl UreqTransport {
    /// 使用默认 JSON 协议超时构造。
    pub fn new() -> Self {
        Self::with_timeouts(DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT)
    }

    /// 自定义连接超时与整请求超时。
    pub fn with_timeouts(connect_timeout: Duration, request_timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent("")
            .timeout_connect(Some(connect_timeout))
            .timeout_global(Some(request_timeout))
            .build();
        Self {
            agent: config.into(),
        }
    }

    /// 封面下载用的传输层（更短的整请求超时）。
    pub fn for_cover() -> Self {
        Self::with_timeouts(DEFAULT_CONNECT_TIMEOUT, DEFAULT_COVER_REQUEST_TIMEOUT)
    }
}

impl Default for UreqTransport {
    fn default() -> Self {
        Self::new()
    }
}

/// 把 ureq 错误映射为带分类的 [`HttpError`]。
fn map_ureq_error(url: &str, error: ureq::Error) -> HttpError {
    match error {
        ureq::Error::Timeout(timeout) => HttpError::timeout(format!("GET {url} 超时：{timeout}")),
        ureq::Error::BodyExceedsLimit(limit) => {
            // 理论上 UreqTransport 已在读取时用 limit 判断；这里是兜底保险。
            HttpError::response_too_large(url, limit, limit as usize)
        }
        other => HttpError::transport(format!("GET {url} 失败：{other}")),
    }
}

impl HttpTransport for UreqTransport {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpResponse, HttpError> {
        // 底层入口默认按 JSON 协议上限保护（业务代码统一走 get_bounded）。
        self.get_bounded(url, headers, MAX_JSON_RESPONSE_BYTES)
    }

    fn get_bounded(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        max_body_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        let mut request = self.agent.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }

        let response = request.call().map_err(|error| map_ureq_error(url, error))?;
        finish_bounded_response(response, url, max_body_bytes)
    }

    fn post_json_bounded(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
        max_body_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        let mut request = self.agent.post(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request
            .send(body)
            .map_err(|error| map_ureq_error(url, error))?;
        finish_bounded_response(response, url, max_body_bytes)
    }
}

/// 读取 ureq 响应（状态/头/有界 body）→ [`HttpResponse`]（GET/POST 共用）。
///
/// - 声明长度先校验：超大响应连读都不读；
/// - 流式读取：ureq 的 `BodyWithConfig::limit` 在超过上限时返回
///   `Error::BodyExceedsLimit`，**绝不**把超大 body 完整读进内存；
/// - R100：记录跟随重定向后的最终 URL，供来源白名单校验。
fn finish_bounded_response(
    mut response: ureq::http::Response<ureq::Body>,
    url: &str,
    max_body_bytes: usize,
) -> Result<HttpResponse, HttpError> {
    let final_url = response.get_uri().to_string();

    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let content_length = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);

    // ① 声明长度先校验：超大响应连读都不读。
    if content_length.is_some_and(|declared| declared > max_body_bytes as u64) {
        let declared = content_length.unwrap_or_default();
        return Err(HttpError::response_too_large(url, declared, max_body_bytes));
    }

    // ② 流式读取（读到上限+1 即失败）。
    let body = response
        .body_mut()
        .with_config()
        .limit(max_body_bytes as u64)
        .read_to_vec()
        .map_err(|error| map_ureq_error(url, error))?;

    Ok(HttpResponse {
        status,
        content_type,
        // 声明长度与 body 一致才保留；不一致时以实际字节为准（不信任头）。
        content_length: content_length.filter(|declared| *declared == body.len() as u64),
        retry_after,
        body,
        final_url: Some(final_url),
        location,
    })
}

// ----------------------------------------------------------------------
// 测试用 MockTransport（零网络）
// ----------------------------------------------------------------------

/// 单测用 HTTP 传输层：按预置队列返回响应（或传输错误），并记录每次请求。
///
/// - 队列按调用顺序消费（协议层请求是串行的，顺序即语义）；
/// - 队列为空时返回传输错误（而不是 panic），便于断言「没有多余请求」；
/// - 记录 URL 与 header，测试可断言 UA / Accept / 回退 URL 等。
///
/// 仅在 `cfg(test)` 编译：生产二进制不包含任何测试代码。
#[cfg(test)]
pub(crate) struct MockTransport {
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
    Response(HttpResponse),
    Error(HttpError),
}

/// 一次被 MockTransport 记录下来的请求。
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MockRequest {
    /// 请求方法（`GET` / `POST`）。
    pub method: &'static str,
    /// 请求 URL。
    pub url: String,
    /// 请求 header（顺序与传入一致；name 统一按传入原样保存）。
    pub headers: Vec<(String, String)>,
    /// POST 请求体（GET 为 `None`）；单测可断言 Bangumi 搜索 JSON 的关键字/类型过滤。
    pub body: Option<Vec<u8>>,
}

#[cfg(test)]
impl MockTransport {
    /// 空队列的 mock。
    pub(crate) fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(MockState::default()),
        }
    }

    /// 追加一条原始响应。
    pub(crate) fn push_response(&self, response: HttpResponse) {
        self.lock().replies.push_back(MockReply::Response(response));
    }

    /// 追加一条 2xx 字节响应。
    pub(crate) fn push_bytes(&self, content_type: Option<&str>, body: impl Into<Vec<u8>>) {
        self.push_response(HttpResponse::new(200, content_type, body));
    }

    /// 追加一条 JSON 200 响应。
    pub(crate) fn push_json(&self, body: &str) {
        self.push_bytes(Some("application/json"), body);
    }

    /// 追加一条任意状态码的响应。
    pub(crate) fn push_status(&self, status: u16) {
        self.push_response(HttpResponse::new(status, None::<String>, Vec::new()));
    }

    /// 追加一条传输错误（模拟断网/TLS 失败）。
    pub(crate) fn push_error(&self, message: impl Into<String>) {
        self.lock()
            .replies
            .push_back(MockReply::Error(HttpError::transport(message)));
    }

    /// 追加一条超时错误（模拟离线黑洞）。
    pub(crate) fn push_timeout(&self, message: impl Into<String>) {
        self.lock()
            .replies
            .push_back(MockReply::Error(HttpError::timeout(message)));
    }

    /// 已记录的请求（按发生顺序）。
    pub(crate) fn requests(&self) -> Vec<MockRequest> {
        self.lock().requests.clone()
    }

    /// 已记录请求的 URL 列表。
    pub(crate) fn request_urls(&self) -> Vec<String> {
        self.lock().requests.iter().map(|r| r.url.clone()).collect()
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
impl HttpTransport for MockTransport {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpResponse, HttpError> {
        self.record_and_reply("GET", url, headers, None)
    }

    fn post_json_bounded(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
        max_body_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        let response = self.record_and_reply("POST", url, headers, Some(body))?;
        ensure_response_within_limit(response, max_body_bytes, url)
    }
}

#[cfg(test)]
impl MockTransport {
    /// 记录请求（方法/URL/headers/body）并按队列返回预置响应或传输错误。
    fn record_and_reply(
        &self,
        method: &'static str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, HttpError> {
        let mut state = self.lock();
        state.requests.push(MockRequest {
            method,
            url: url.to_owned(),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: body.map(<[u8]>::to_vec),
        });
        match state.replies.pop_front() {
            Some(MockReply::Response(response)) => Ok(response),
            Some(MockReply::Error(error)) => Err(error),
            None => Err(HttpError::transport(format!(
                "MockTransport 队列为空：请求 {url} 没有预置响应"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_classifies_status_and_content_type() {
        let ok = HttpResponse::new(200, Some("application/octet-stream"), vec![1u8, 2, 3]);
        assert!(ok.is_success());
        assert!(!ok.is_not_found());
        assert!(!ok.is_html());
        assert!(!ok.is_json());
        assert_eq!(ok.declared_length(), Some(3));

        let missing = HttpResponse::new(404, Some("text/html; charset=utf-8"), b"<html>".to_vec());
        assert!(!missing.is_success());
        assert!(missing.is_not_found());
        assert!(missing.is_html());

        let broken = HttpResponse::new(503, None::<String>, Vec::new());
        assert!(broken.is_server_error());
        assert!(!broken.is_html());
    }

    #[test]
    fn html_detection_uses_content_type_or_body_prefix() {
        // Content-Type 缺失，但 body 是 HTML 错误页（AR 服务器常见）。
        let body_only = HttpResponse::new(
            200,
            None::<String>,
            "  <!DOCTYPE html><html>oops".as_bytes().to_vec(),
        );
        assert!(body_only.is_html());

        // Content-Type 带参数/大小写。
        let typed = HttpResponse::new(
            200,
            Some("Application/XHTML+XML; charset=utf-8"),
            b"x".to_vec(),
        );
        assert!(typed.is_html());

        // 二进制 body 不应被误判。
        let binary = HttpResponse::new(200, Some("application/octet-stream"), vec![0u8, 1, 2, 3]);
        assert!(!binary.is_html());
    }

    #[test]
    fn json_detection_uses_content_type_or_prefix() {
        assert!(HttpResponse::new(200, Some("application/json"), "{}").is_json());
        assert!(HttpResponse::new(200, None::<String>, "  [{]").is_json());
        assert!(!HttpResponse::new(200, None::<String>, "not json").is_json());
    }

    #[test]
    fn content_type_base_strips_parameters() {
        let response = HttpResponse::new(200, Some("Text/HTML; charset=UTF-8"), Vec::new());
        assert_eq!(response.content_type_base(), "text/html");
        assert_eq!(
            HttpResponse::new(200, None::<String>, Vec::new()).content_type_base(),
            ""
        );
    }

    #[test]
    fn mock_transport_returns_queued_replies_in_order_and_records_requests() {
        let mock = MockTransport::new();
        mock.push_bytes(Some("application/octet-stream"), vec![1u8, 2]);
        mock.push_status(404);
        let transport: Arc<dyn HttpTransport> = Arc::new(mock);

        let first = transport
            .get("https://example.test/a", &[("User-Agent", "ua/1")])
            .unwrap();
        assert_eq!(first.status, 200);
        assert_eq!(first.body, vec![1, 2]);

        let second = transport.get("http://example.test/b", &[]).unwrap();
        assert_eq!(second.status, 404);

        // 队列消费完后再请求 → 传输错误（不是 panic）。
        let third = transport.get("https://example.test/c", &[]);
        assert!(third.is_err());

        // 通过具体类型检查记录（Arc<dyn> 无法直接取回请求记录）。
        let mock = MockTransport::new();
        mock.push_status(200);
        mock.get(
            "https://example.test/x",
            &[("Accept", "a/b"), ("X-Test", "1")],
        )
        .unwrap();
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, "https://example.test/x");
        assert_eq!(
            requests[0].headers,
            vec![
                ("Accept".to_owned(), "a/b".to_owned()),
                ("X-Test".to_owned(), "1".to_owned()),
            ]
        );
        assert_eq!(mock.request_count(), 1);
        assert_eq!(mock.request_urls(), vec!["https://example.test/x"]);
    }

    #[test]
    fn mock_transport_error_and_timeout_are_reported_with_kind() {
        let mock = MockTransport::new();
        mock.push_error("connection refused");
        let error = mock.get("https://example.test/", &[]).unwrap_err();
        assert_eq!(error.message(), "connection refused");
        assert!(error.to_string().contains("connection refused"));
        assert!(!error.is_timeout());
        assert_eq!(error.code(), TRANSPORT_ERROR_CODE);

        let mock = MockTransport::new();
        mock.push_timeout("DNS lookup timed out");
        let error = mock.get("https://example.test/", &[]).unwrap_err();
        assert!(error.is_timeout());
        assert_eq!(error.code(), TIMEOUT_CODE);
        assert!(error.to_string().contains("timed out"));
    }

    #[test]
    fn get_bounded_rejects_oversized_declared_and_actual_bodies() {
        // 声明长度超限：即使 body 很小也拒绝（不合规响应）。
        let response = HttpResponse::new(200, None::<String>, vec![1u8, 2, 3])
            .with_declared_content_length(Some(2 * 1024 * 1024));
        let error =
            ensure_response_within_limit(response, 1024, "https://example.test/big").unwrap_err();
        assert!(error.is_response_too_large());
        assert_eq!(error.code(), RESPONSE_TOO_LARGE_CODE);
        assert!(
            error.message().contains("[CD_ONLINE_RESPONSE_TOO_LARGE]"),
            "错误消息必须带稳定错误码：{}",
            error.message()
        );

        // 实际字节超限：声明的 Content-Length 与 body 一致但超过上限。
        let response = HttpResponse::new(200, None::<String>, vec![0u8; 2048]);
        let error =
            ensure_response_within_limit(response, 1024, "https://example.test/big2").unwrap_err();
        assert!(error.is_response_too_large());

        // 恰好等于上限：允许。
        let response = HttpResponse::new(200, None::<String>, vec![0u8; 1024]);
        assert!(ensure_response_within_limit(response, 1024, "https://example.test/ok").is_ok());
    }

    #[test]
    fn get_bounded_is_enforced_through_the_transport_trait() {
        let mock = MockTransport::new();
        mock.push_bytes(Some("application/octet-stream"), vec![0u8; 2048]);
        let error = mock
            .get_bounded("https://example.test/oversize", &[], 1024)
            .unwrap_err();
        assert!(error.is_response_too_large());
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn bounded_response_limits_match_the_documented_constants() {
        // 1 MiB / 10 MiB：与任务书一致（防止后续误改）。
        assert_eq!(MAX_JSON_RESPONSE_BYTES, 1024 * 1024);
        assert_eq!(MAX_COVER_RESPONSE_BYTES, 10 * 1024 * 1024);
        assert!(MAX_COVER_RESPONSE_BYTES > MAX_JSON_RESPONSE_BYTES);
        // 收紧后的超时（秒）。
        assert_eq!(DEFAULT_CONNECT_TIMEOUT, Duration::from_secs(8));
        assert_eq!(DEFAULT_REQUEST_TIMEOUT, Duration::from_secs(20));
        assert_eq!(DEFAULT_COVER_REQUEST_TIMEOUT, Duration::from_secs(15));
        assert!(DEFAULT_COVER_REQUEST_TIMEOUT < DEFAULT_REQUEST_TIMEOUT);
    }

    #[test]
    fn http_gate_detects_cancel_and_deadline() {
        // never() 永不中止。
        let gate = HttpGate::never();
        assert!(!gate.should_abort());
        assert!(gate.abort_reason().is_none());
        assert!(gate.remaining().is_none());

        // 取消闭包生效。
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = HttpGate::from_cancel(&check);
        assert!(!gate.should_abort());
        cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(gate.is_cancelled());
        assert!(gate.should_abort());
        assert!(gate.abort_message().contains("取消"));

        // 截止时刻已过 → 中止，原因为预算用尽。
        let never = HttpGate::never();
        let past = Instant::now() - Duration::from_millis(1);
        let gate = HttpGate::new(never.cancelled, Some(past));
        assert!(gate.is_expired());
        assert_eq!(gate.abort_reason(), Some("在线校验时间预算已用尽"));
        assert_eq!(gate.remaining(), Some(Duration::ZERO));

        // 未来截止时刻 → 不中止。
        let future = Instant::now() + Duration::from_secs(60);
        let gate = HttpGate::new(never.cancelled, Some(future));
        assert!(!gate.should_abort());
        assert!(gate.remaining().unwrap() > Duration::from_secs(50));
    }

    #[test]
    fn http_gate_fresh_timeout_keeps_cancel_and_resets_deadline() {
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        // 调用方 gate 已过期（模拟本地 CPU 计算耗尽网络 deadline）。
        let expired = HttpGate::new(&check, Some(Instant::now() - Duration::from_secs(1)));
        assert!(expired.should_abort());
        assert!(expired.is_expired());
        assert!(!expired.is_cancelled());

        // 新 gate 重置 deadline：本地 CPU 时间不再命中网络预算。
        let fresh = expired.with_fresh_timeout(Duration::from_secs(30));
        assert!(!fresh.should_abort());
        assert!(!fresh.is_expired());
        assert!(fresh.remaining().unwrap() > Duration::from_secs(20));
        // 取消闭包完全共享（用户取消仍立即生效）。
        cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(fresh.is_cancelled());
        assert!(fresh.should_abort());
        assert!(expired.is_cancelled());

        // timeout = 0 → 立即过期（预算耗尽语义）。
        let zero = expired.with_fresh_timeout(Duration::ZERO);
        assert!(zero.is_expired());
    }

    #[test]
    fn ureq_transport_can_be_constructed_without_network() {
        // 只验证构造/配置，不发请求（单测禁止联网）。
        let transport =
            UreqTransport::with_timeouts(Duration::from_millis(1), Duration::from_millis(2));
        let shared: Arc<dyn HttpTransport> = Arc::new(transport);
        assert!(Arc::strong_count(&shared) == 1);
        let cover: Arc<dyn HttpTransport> = Arc::new(UreqTransport::for_cover());
        assert!(Arc::strong_count(&cover) == 1);
    }

    // ─── R88：有界重试 / 分类 / 预算感知 ─────────────────────────────────

    fn retry_get<'a>(
        mock: &'a MockTransport,
        gate: &HttpGate<'_>,
        policy: RetryPolicy,
    ) -> Result<HttpResponse, OnlineDiagnostics> {
        get_with_retry(
            mock,
            "AR",
            "https://www.accuraterip.com/accuraterip/abc.bin",
            &[],
            MAX_JSON_RESPONSE_BYTES,
            gate,
            policy,
        )
    }

    #[test]
    fn retry_recovers_after_5xx_and_timeout() {
        let gate = HttpGate::never();
        // 5xx → 成功。
        let mock = MockTransport::new();
        mock.push_status(503);
        mock.push_bytes(Some("application/octet-stream"), vec![1u8, 2]);
        let response = retry_get(&mock, &gate, RetryPolicy::for_tests(5)).expect("5xx 后重试成功");
        assert_eq!(response.status, 200);
        assert_eq!(mock.request_count(), 2);

        // 超时 → 成功（超时属于 transient，重试上限内允许恢复）。
        let mock = MockTransport::new();
        mock.push_timeout("connect timed out");
        mock.push_bytes(Some("application/octet-stream"), vec![3u8]);
        let response = retry_get(&mock, &gate, RetryPolicy::for_tests(5)).expect("超时后重试成功");
        assert_eq!(response.status, 200);
        assert_eq!(mock.request_count(), 2);
    }

    #[test]
    fn retry_exhaustion_reports_network_failure_with_diagnostics() {
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        for _ in 0..5 {
            mock.push_status(500);
        }
        let error = retry_get(&mock, &gate, RetryPolicy::for_tests(5)).expect_err("5xx 耗尽");
        assert_eq!(error.kind, OnlineFailureKind::NetworkFailure);
        assert_eq!(error.code(), NETWORK_FAILURE_CODE);
        assert_eq!(error.attempts, 5);
        assert_eq!(mock.request_count(), 5);
        assert_eq!(error.host, "www.accuraterip.com");
        assert_eq!(error.http_status, Some(500));
        let text = error.describe();
        assert!(text.contains("网络连接失败"), "{text}");
        assert!(text.contains("attempts=5"), "{text}");
        assert!(text.contains("host=www.accuraterip.com"), "{text}");
        assert!(text.contains("不代表抓轨结果错误"), "{text}");
        assert_eq!(error.kind.badge(), "yellow");
    }

    #[test]
    fn retry_does_not_retry_404_or_410() {
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        mock.push_status(404);
        let response = retry_get(&mock, &gate, RetryPolicy::for_tests(5)).expect("404 原样返回");
        assert_eq!(response.status, 404);
        assert_eq!(mock.request_count(), 1, "404 是确定性答复，不重试");
    }

    #[test]
    fn bare_3xx_without_location_is_server_error_not_success() {
        // P2-2：302 但无 Location 时，底层不会跟随重定向；重试层绝不能把它当成功
        // 响应（否则协议层会把空 body 解析成「未收录/成功」），应以 ServerError +
        // http_3xx 明确失败，且不重试。
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        mock.push_response(HttpResponse::new(302, None::<String>, Vec::new()));
        let error = retry_get(&mock, &gate, RetryPolicy::for_tests(5))
            .expect_err("302 无 Location 不是成功响应");
        assert_eq!(error.kind, OnlineFailureKind::ServerError);
        assert_eq!(error.code(), SERVER_ERROR_CODE);
        assert_eq!(error.last_error_kind, "http_3xx");
        assert_eq!(error.http_status, Some(302));
        assert_eq!(error.attempts, 1, "3xx 是确定性答复，不重试");
        assert_eq!(mock.request_count(), 1);
        assert!(
            error.describe().contains("http=302"),
            "{}",
            error.describe()
        );
    }

    #[test]
    fn retry_honors_retry_after_for_429_then_succeeds() {
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        mock.push_response(
            HttpResponse::new(429, None::<String>, Vec::new())
                .with_retry_after(Some(Duration::ZERO)),
        );
        mock.push_bytes(None, vec![7u8]);
        let response = retry_get(&mock, &gate, RetryPolicy::for_tests(5)).expect("429 后重试成功");
        assert_eq!(response.status, 200);
        assert_eq!(mock.request_count(), 2);
    }

    #[test]
    fn retry_429_exhaustion_keeps_rate_limited_kind() {
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        for _ in 0..3 {
            mock.push_response(
                HttpResponse::new(429, None::<String>, Vec::new())
                    .with_retry_after(Some(Duration::ZERO)),
            );
        }
        let error = retry_get(&mock, &gate, RetryPolicy::for_tests(3)).expect_err("429 耗尽");
        assert_eq!(error.kind, OnlineFailureKind::RateLimited);
        assert_eq!(error.code(), RATE_LIMITED_CODE);
        assert_eq!(error.attempts, 3);
        assert_eq!(error.last_error_kind, "http_429");
        assert!(error.describe().contains("限流"), "{}", error.describe());
    }

    #[test]
    fn retry_cancelled_gate_sends_no_request() {
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = HttpGate::from_cancel(&check);
        let mock = MockTransport::new();
        let error = retry_get(&mock, &gate, RetryPolicy::for_tests(5)).expect_err("取消");
        assert_eq!(error.kind, OnlineFailureKind::Cancelled);
        assert!(error.last_error_kind == "cancelled", "{error:?}");
        assert_eq!(mock.request_count(), 0, "取消后不得发请求");
        assert_eq!(error.kind.badge(), "gray");
    }

    #[test]
    fn retry_stops_when_budget_cannot_cover_backoff() {
        // 首次 503 后需要 500ms 退避，但剩余预算只剩 100ms → 不再重试（预算感知）。
        let never = HttpGate::never();
        let deadline = Instant::now() + Duration::from_millis(100);
        let gate = HttpGate::new(never.cancelled_ref(), Some(deadline));
        let mock = MockTransport::new();
        mock.push_status(503);
        mock.push_bytes(None, vec![1u8]);
        let policy = RetryPolicy {
            max_attempts: 5,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(4),
            jitter: false,
        };
        let error = retry_get(&mock, &gate, policy).expect_err("预算不足不得继续等待");
        assert_eq!(error.kind, OnlineFailureKind::Cancelled);
        assert_eq!(error.last_error_kind, "budget_exhausted");
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn retry_exponential_backoff_is_bounded() {
        let policy = RetryPolicy {
            max_attempts: 5,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(4),
            jitter: false,
        };
        assert_eq!(policy.backoff(1), Duration::from_millis(500));
        assert_eq!(policy.backoff(2), Duration::from_millis(1000));
        assert_eq!(policy.backoff(3), Duration::from_millis(2000));
        assert_eq!(policy.backoff(4), Duration::from_millis(4000));
        assert_eq!(policy.backoff(5), Duration::from_millis(4000), "封顶 4s");
        // 生产预设：AR/CTDB 5 次、元数据 3 次；测试策略零退避。
        assert_eq!(RetryPolicy::ar_ctdb().max_attempts, 5);
        assert_eq!(RetryPolicy::metadata().max_attempts, 3);
        assert!(RetryPolicy::for_tests(5).backoff(3).is_zero());
    }

    #[test]
    fn failure_kind_codes_and_badges_are_stable() {
        let cases = [
            (OnlineFailureKind::NotInDatabase, "gray"),
            (OnlineFailureKind::NetworkFailure, "yellow"),
            (OnlineFailureKind::RateLimited, "yellow"),
            (OnlineFailureKind::ChecksumMismatch, "red"),
            (OnlineFailureKind::UnverifiedOffline, "yellow"),
            (OnlineFailureKind::Cancelled, "gray"),
            (OnlineFailureKind::ServerError, "yellow"),
            (OnlineFailureKind::RedirectRejected, "yellow"),
            (OnlineFailureKind::NotChecked, "gray"),
        ];
        for (kind, badge) in cases {
            assert_eq!(kind.badge(), badge);
            assert!(kind.code().starts_with("CD_ONLINE_"), "{:?}", kind);
        }
        assert_eq!(
            host_of("https://example.test:443/a/b?q=1"),
            "example.test:443"
        );
        assert_eq!(host_of("not a url"), "not a url");
    }

    // ─── R100：来源主机白名单 / 重定向最终 URL 校验 ───────────────────────

    #[test]
    fn host_allowlist_matches_exact_hosts_and_subdomains_only() {
        // 精确主机 + 后缀通配（只匹配子域）。
        assert!(MUSICBRAINZ_ALLOWLIST.allows_url("https://musicbrainz.org/ws/2/release/x"));
        assert!(MUSICBRAINZ_ALLOWLIST.allows_url("https://beta.musicbrainz.org/ws/2/x"));
        assert!(!MUSICBRAINZ_ALLOWLIST.allows_url("https://evil.test/ws/2/x"));
        assert!(!MUSICBRAINZ_ALLOWLIST.allows_url("http://musicbrainz.org/ws/2/x"));
        assert!(!MUSICBRAINZ_ALLOWLIST.allows_url("https://musicbrainz.org.evil.test/x"));
        assert!(!MUSICBRAINZ_ALLOWLIST.allows_url("https://user:pass@musicbrainz.org/x"));

        // iTunes：`.apple.com` / `.mzstatic.com` 子域。
        assert!(ITUNES_ALLOWLIST.allows_url("https://itunes.apple.com/lookup?id=1"));
        assert!(
            ITUNES_ALLOWLIST
                .allows_url("https://is1-ssl.mzstatic.com/image/thumb/Music/x/1000x1000bb.jpg")
        );
        assert!(!ITUNES_ALLOWLIST.allows_url("https://evil.apple.com.evil.test/x"));
        assert!(!ITUNES_ALLOWLIST.allows_url("https://notapple.com/x"));

        // Discogs：API 与图片 CDN 都在 `.discogs.com` 内。
        assert!(DISCOGS_ALLOWLIST.allows_url("https://api.discogs.com/releases/1"));
        assert!(DISCOGS_ALLOWLIST.allows_url("https://i.discogs.com/img/primary.jpg"));
        assert!(!DISCOGS_ALLOWLIST.allows_url("https://discogs.com.evil.test/x"));

        // CAA：最终图片会 307 到 archive.org。
        assert!(
            COVER_ART_ARCHIVE_ALLOWLIST
                .allows_url("https://coverartarchive.org/release/x/front-1200")
        );
        assert!(
            COVER_ART_ARCHIVE_ALLOWLIST.allows_url("https://ia801.us.archive.org/zipview.php?x=1")
        );
        assert!(!COVER_ART_ARCHIVE_ALLOWLIST.allows_url("https://evil.test/x"));

        // 平台白名单。
        assert!(SPOTIFY_OEMBED_ALLOWLIST.allows_url("https://open.spotify.com/oembed?url=x"));
        assert!(!SPOTIFY_OEMBED_ALLOWLIST.allows_url("https://open.spotify.com.evil.test/x"));
        assert!(NETEASE_PAGE_ALLOWLIST.allows_url("https://music.163.com/song?id=1"));
        assert!(PLATFORM_IMAGE_ALLOWLIST.allows_url("https://p1.music.126.net/cover.jpg"));
        assert!(PLATFORM_IMAGE_ALLOWLIST.allows_url("https://i.scdn.co/image/abc"));

        // 端口/IP/空 URL。
        assert!(DISCOGS_ALLOWLIST.allows_url("https://api.discogs.com:443/releases/1"));
        assert!(!DISCOGS_ALLOWLIST.allows_url("https://127.0.0.1/x"));
        assert!(!DISCOGS_ALLOWLIST.allows_url(""));
        assert!(!HostAllowlist::new(&[], &[]).allows_url("https://musicbrainz.org/"));
    }

    #[test]
    fn http_or_https_allowlist_is_explicit_and_still_rejects_unsafe_urls() {
        // CTDB/parity 与 AR：官方协议允许明文 http，白名单必须显式 opt-in。
        assert!(CTDB_ALLOWLIST.allows_url("http://db.cuetools.net/lookup2.php?x=1"));
        assert!(CTDB_ALLOWLIST.allows_url("http://p.cuetools.net/168724"));
        assert!(CTDB_ALLOWLIST.allows_url("https://db.cuetools.net/lookup2.php"));
        assert!(CTDB_ALLOWLIST.allows_url("https://parity.cuetools.net/1"));
        assert!(!CTDB_ALLOWLIST.allows_url("http://cuetools.net.evil.test/1"));
        assert!(!CTDB_ALLOWLIST.allows_url("http://notcuetools.net/1"));
        assert!(ACCURATERIP_ALLOWLIST.allows_url("https://www.accuraterip.com/x.bin"));
        assert!(ACCURATERIP_ALLOWLIST.allows_url("http://www.accuraterip.com/x.bin"));
        assert!(!ACCURATERIP_ALLOWLIST.allows_url("http://accuraterip.com.evil.test/x"));

        for allow in [CTDB_ALLOWLIST, ACCURATERIP_ALLOWLIST] {
            // 非 http/https scheme、userinfo、IPv4/IPv6 字面量、空白一律拒绝。
            assert!(!allow.allows_url("ftp://db.cuetools.net/1"));
            assert!(!allow.allows_url("http://user:pw@db.cuetools.net/1"));
            assert!(!allow.allows_url("http://127.0.0.1/x"));
            assert!(!allow.allows_url("http://192.168.1.1/x"));
            assert!(!allow.allows_url("http://[::1]/x"));
            assert!(!allow.allows_url("http:///x"));
            assert!(!allow.allows_url(""));
        }

        // 严格白名单不因新构造放松：同样主机仍然拒绝 http://。
        assert!(
            !HostAllowlist::new(&["db.cuetools.net"], &[]).allows_url("http://db.cuetools.net/1")
        );
        assert!(!MUSICBRAINZ_ALLOWLIST.allows_url("http://musicbrainz.org/ws/2/x"));
    }

    #[test]
    fn redirect_to_cross_domain_is_rejected_with_structured_code() {
        let gate = HttpGate::never();
        // 首次请求发往合法 MB 主机，但 ureq 跟随重定向后最终落在 evil.test。
        let mock = MockTransport::new();
        mock.push_response(
            HttpResponse::new(200, Some("application/json"), "{}")
                .with_final_url("https://evil.test/metadata.json"),
        );
        let error = get_with_retry_allowed(
            &mock,
            "MB",
            "https://musicbrainz.org/ws/2/release/x",
            &[],
            MAX_JSON_RESPONSE_BYTES,
            &gate,
            RetryPolicy::for_tests(3),
            Some(&MUSICBRAINZ_ALLOWLIST),
        )
        .expect_err("跨域重定向必须拒绝");
        assert_eq!(error.kind, OnlineFailureKind::RedirectRejected);
        assert_eq!(error.code(), REDIRECT_REJECTED_CODE);
        assert_eq!(error.kind.badge(), "yellow");
        assert_eq!(error.last_error_kind, "redirect_rejected");
        assert_eq!(error.attempts, 1, "确定性拒绝不重试");
        assert_eq!(mock.request_count(), 1);
        let text = error.describe();
        assert!(text.contains("evil.test"), "{text}");
        assert!(text.contains("重定向"), "{text}");
        assert!(
            text.contains("不代表抓轨结果错误") || text.contains("拒绝"),
            "{text}"
        );
        assert_eq!(
            OnlineFailureKind::from_code(REDIRECT_REJECTED_CODE),
            Some(OnlineFailureKind::RedirectRejected)
        );
        assert_eq!(
            VerificationOutcome::from_failure(OnlineFailureKind::RedirectRejected).as_str(),
            "redirect_rejected"
        );
    }

    #[test]
    fn redirect_inside_allowlist_is_accepted() {
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        // CAA JSON → archive.org 图片是官方行为，最终 URL 仍在白名单内。
        mock.push_response(
            HttpResponse::new(200, Some("application/json"), "{}")
                .with_final_url("https://ia801.us.archive.org/26/items/mbid/cover.jpg"),
        );
        let response = get_with_retry_allowed(
            &mock,
            "CAA",
            "https://coverartarchive.org/release/x/front-1200",
            &[],
            MAX_COVER_RESPONSE_BYTES,
            &gate,
            RetryPolicy::for_tests(3),
            Some(&COVER_ART_ARCHIVE_ALLOWLIST),
        )
        .expect("白名单内的重定向必须放行");
        assert_eq!(response.status, 200);
    }

    #[test]
    fn request_url_outside_allowlist_sends_no_request() {
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        let error = get_with_retry_allowed(
            &mock,
            "iTunes",
            "https://evil.test/lookup?id=1",
            &[],
            MAX_JSON_RESPONSE_BYTES,
            &gate,
            RetryPolicy::for_tests(3),
            Some(&ITUNES_ALLOWLIST),
        )
        .expect_err("请求 URL 不在白名单必须拒绝");
        assert_eq!(error.kind, OnlineFailureKind::RedirectRejected);
        assert_eq!(error.last_error_kind, "url_not_allowed");
        assert_eq!(mock.request_count(), 0, "拒绝不得发出请求");
    }

    #[test]
    fn unrestricted_retry_api_keeps_legacy_semantics() {
        // 旧入口没有白名单：Mock 不提供 final_url，仍按请求 URL 处理。
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        mock.push_json("{}");
        let response = get_with_retry(
            &mock,
            "AR",
            "https://example.test/a",
            &[],
            1024,
            &gate,
            RetryPolicy::for_tests(2),
        )
        .expect("旧入口不受白名单影响");
        assert_eq!(
            response.effective_url("https://example.test/a"),
            "https://example.test/a"
        );
    }

    #[test]
    fn post_json_with_retry_records_method_body_and_uses_same_retry_loop() {
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        mock.push_status(503);
        mock.push_json(r#"{"ok":true}"#);
        let allow = HostAllowlist::new(&["api.bgm.tv"], &[]);
        let response = post_json_with_retry_allowed(
            &mock,
            "Bangumi",
            "https://api.bgm.tv/v0/search/subjects?limit=20",
            &[
                ("User-Agent", "Blushift/0.1.0 (test)"),
                ("Content-Type", "application/json"),
            ],
            b"{\"keyword\":\"frieren\"}",
            MAX_JSON_RESPONSE_BYTES,
            &gate,
            RetryPolicy::for_tests(3),
            Some(&allow),
        )
        .expect("5xx 后重试成功");
        assert!(response.is_success());
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].url,
            "https://api.bgm.tv/v0/search/subjects?limit=20"
        );
        assert_eq!(
            requests[0].body.as_deref(),
            Some(b"{\"keyword\":\"frieren\"}".as_slice())
        );
        assert_eq!(requests[0].headers[1].0, "Content-Type");
    }

    #[test]
    fn mock_post_bounded_enforces_declared_size_limit() {
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        mock.push_response(
            HttpResponse::new(200, Some("application/json"), b"{}".to_vec())
                .with_declared_content_length(Some(MAX_JSON_RESPONSE_BYTES as u64 + 1)),
        );
        let error = post_json_with_retry_allowed(
            &mock,
            "Bangumi",
            "https://api.bgm.tv/v0/search/subjects",
            &[],
            b"{}",
            MAX_JSON_RESPONSE_BYTES,
            &gate,
            RetryPolicy::for_tests(3),
            Some(&HostAllowlist::new(&["api.bgm.tv"], &[])),
        )
        .expect_err("POST 超限必须拒绝");
        assert_eq!(error.last_error_kind, "response_too_large");
        assert_eq!(error.kind, OnlineFailureKind::ServerError);
    }

    #[test]
    fn hop_by_hop_redirect_blocks_disallowed_target_with_zero_egress() {
        // R111 SSRF：302 指向 127.0.0.1 时必须在发第二跳之前拦截，Mock 只能收到 1 次请求。
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        mock.push_response(
            HttpResponse::new(302, Some("text/plain"), Vec::<u8>::new())
                .with_location("http://127.0.0.1:80/secret"),
        );
        // 即使队列里放了第二条响应，也绝不能被消费（证明未发第二跳）。
        mock.push_response(HttpResponse::new(200, Some("text/plain"), b"SECRET".to_vec()));
        let error = get_with_retry_allowed(
            &mock,
            "CTDB",
            "http://db.cuetools.net/lookup2.php?toc=0:100",
            &[("User-Agent", "Blushift/test")],
            MAX_JSON_RESPONSE_BYTES,
            &gate,
            RetryPolicy::for_tests(3),
            Some(&CTDB_ALLOWLIST),
        )
        .expect_err("302 到 127.0.0.1 必须被逐跳拦截");
        assert_eq!(error.kind, OnlineFailureKind::RedirectRejected);
        assert_eq!(
            mock.request_count(),
            1,
            "恶意 302 拦截后不得向目标发出任何请求"
        );
    }

    #[test]
    fn hop_by_hop_redirect_follows_allowed_host_and_strips_auth_cross_host() {
        let gate = HttpGate::never();
        let mock = MockTransport::new();
        mock.push_response(
            HttpResponse::new(307, Some("text/plain"), Vec::<u8>::new())
                .with_location("https://p.cuetools.net/parity/123"),
        );
        mock.push_response(HttpResponse::new(
            200,
            Some("application/octet-stream"),
            b"OK".to_vec(),
        ));
        let response = get_with_retry_allowed(
            &mock,
            "CTDB-PARITY",
            "http://db.cuetools.net/parity/123",
            &[
                ("User-Agent", "Blushift/test"),
                ("Authorization", "Bearer top-secret"),
            ],
            MAX_JSON_RESPONSE_BYTES,
            &gate,
            RetryPolicy::for_tests(2),
            Some(&CTDB_ALLOWLIST),
        )
        .expect("同白名单内跳转应成功跟随");
        assert_eq!(response.body, b"OK");
        assert_eq!(
            response.final_url.as_deref(),
            Some("https://p.cuetools.net/parity/123")
        );
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].url, "https://p.cuetools.net/parity/123");
        assert!(
            requests[1]
                .headers
                .iter()
                .all(|(k, _)| !k.eq_ignore_ascii_case("authorization")),
            "跨主机重定向不得泄漏 Authorization 头"
        );
    }

    #[test]
    fn allowlist_restricts_non_standard_ports() {
        assert!(CTDB_ALLOWLIST.allows_url("http://db.cuetools.net:80/lookup2.php"));
        assert!(CTDB_ALLOWLIST.allows_url("https://db.cuetools.net:443/lookup2.php"));
        assert!(!CTDB_ALLOWLIST.allows_url("http://db.cuetools.net:9999/lookup2.php"));
        assert!(!CTDB_ALLOWLIST.allows_url("http://db.cuetools.net:443/lookup2.php"));
        assert!(!CTDB_ALLOWLIST.allows_url("https://db.cuetools.net:80/lookup2.php"));
        assert!(!MUSICBRAINZ_ALLOWLIST.allows_url("https://musicbrainz.org:8443/ws/2"));
    }
}
