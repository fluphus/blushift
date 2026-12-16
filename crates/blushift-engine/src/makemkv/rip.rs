//! `makemkvcon mkv` 抓取计划编排（R58）：多标题顺序抓取 + 进度/事件 + 取消/产物清理。
//!
//! ## 命令形态（R64 真机修正）
//!
//! 所有开关必须排在 `mkv` 动词**之前**，且**每个** `mkv` 命令都显式带
//! `--minlength=<plan.minlength>`（默认 0）：
//!
//! ```text
//! makemkvcon64 -r --messages=-stdout --progress=-same --noscan \
//!   --cache=16 --minlength=0 mkv disc:0 <titleId|all> <outDir>
//! ```
//!
//! 真机证据（2026-11-28 冒烟）：旧实现（`mkv` 在开关前、显式标题不带 `--minlength`）→
//! MakeMKV 用默认 `--minlength=120` 把 7s 短标题按 `MSG:3025` 跳过，90s 无产物且
//! PRGV 到 100% 后挂死；手动把开关前移并加 `--minlength=0` 后成功产出
//! `title_t01.mkv`（4,223,787 B）。`all` 模式同样带 `--minlength`（不依赖 MakeMKV 默认值）。
//!
//! ## 产物校验（R64：目录文件 + MSG:5005/5036 双校验）
//!
//! - 产物发现以**实际输出目录**的顶层 `*.mkv` 差异为准（不伪造、不吞旧文件），
//!   并要求**文件大小 > 0**（0 字节 `.mkv` 不算产物）；
//! - MakeMKV 的保存完成消息（`MSG:5005` / `MSG:5036`，以及 `MSG:5004` 保存数 > 0）
//!   作为第二重校验：两者矛盾时如实体现在失败原因/警告里（例如「声称已保存但目录无
//!   文件」→ `[MAKEMKV_NO_OUTPUT]`；「目录有文件但无完成消息」→ 成功 + 警告）。
//!
//! ## 结果归类（R65：保存完成消息为主判定）
//!
//! 真机最终冒烟发现：MakeMKV 已完整写出 `title_t01.mkv` 并输出保存完成消息，但进程随后
//! 卡住不退出，被停滞 watchdog 主动 kill；旧实现把「被 kill」直接判失败，导致已完成的
//! 产物被列进「未完成产物」。R65 起结果分类为 [`RipStatus`]：
//!
//! - **保存完成消息覆盖本次请求的全部标题**（`MSG:5005`/`MSG:5036`/`MSG:5004(saved>0)`
//!   的保存数与请求标题数一致）**且文件存在 + 大小 > 0** → [`RipStatus::Success`]，
//!   **即使进程随后停滞被 kill**；此时附警告 `[MAKEMKV_TERMINATED_AFTER_SAVE]`
//!   （产物已完成，MakeMKV 残留进程已终止）；
//! - 只有部分标题保存完成 → [`RipStatus::Partial`]：已保存文件归入 `outputs`
//!   （**绝不列入 `partial_outputs`**），未完成标题见 `pending_titles`，
//!   错误信息带 `[MAKEMKV_PARTIAL]` 说明；
//! - 无保存完成消息 / 声称保存但文件不存在（文件存在+大小校验失败）→
//!   [`RipStatus::Failed`]（维持失败）；
//! - 用户取消 → [`RipStatus::Cancelled`]；已由保存消息+文件确认的产物同样归入
//!   `outputs`，不列入未完成；
//! - 正常退出（无 kill）且保存消息覆盖全部标题 → Success（回归）；
//!   无保存消息但目录有非空产物 → 沿用 R64 策略（成功 + 警告，文件为主证据）。
//!
//! ## 抓取形态
//!
//! - `titleIds = [0, 2]`（显式多选）→ **每个标题一次** `mkv <source> <id> <dir>`
//!   （MakeMKV 的 `mkv` 一次只接受一个 title id），整体进度按「已完成标题数 +
//!   当前标题进度」加权；每个标题完成后扫描输出目录差异得到产物；
//! - `titles = []`（`all`）→ 单次 `mkv <source> all <dir>`（带 `--minlength`），
//!   进度用 MakeMKV 的总体进度（PRGV total/max）。
//!
//! ## 停滞 watchdog（R64）
//!
//! 进程存活但**无任何新输出**超过 35s（即使进度已 100%）→ 通用停滞横幅；到
//! `hkFailTimeout`（默认 120s，可配置）→ `runner` 主动 kill，本模块映射为
//! `[MAKEMKV_STALLED]`（HK 下载仍在进行时由 HK 状态机映射 `[MAKEMKV_HK_UNAVAILABLE]`）。
//!
//! ## 事件（命令层转发为 `bdrip://event`）
//!
//! [`RipSignal`] 是**纯数据**信号（不依赖 Tauri）：标题开始/进度/结束、HK 停滞/恢复、
//! 警告。命令层负责附带 `jobId` 与 UTC 时间戳后发事件。HK 信号在进程运行期间**实时**
//! 透传（前端横幅不用等命令结束）。
//!
//! ## 失败映射（稳定错误码）
//!
//! | code | 触发 |
//! |---|---|
//! | `[MAKEMKV_SPAWN_FAILED]` | 进程 spawn 失败（路径/权限/安全软件） |
//! | `[MAKEMKV_CANCELLED]` | 用户取消（kill + Job Object 回收） |
//! | `[MAKEMKV_TIMEOUT]` | 空闲超时（600s 无输出）/整体超时 |
//! | `[MAKEMKV_HK_UNAVAILABLE]` | HK 停滞超过硬失败阈值（含指引文本） |
//! | `[MAKEMKV_STALLED]` | 通用停滞超过 `hkFailTimeout`（与 HK 无关；如 100% 后不退出） |
//! | `[MAKEMKV_OPEN_FAILED]` | `MSG:5010` 打开光盘失败（空托盘/被占用） |
//! | `[MAKEMKV_EXIT_FAILED]` | 退出码非 0 |
//! | `[MAKEMKV_NO_OUTPUT]` | 退出码 0 但没有生成任何 `.mkv`（被跳过/0 保存），或保存消息声称完成但目录无文件 |
//! | `[MAKEMKV_FAILED_MESSAGE]` | **R128**：退出码 0 且目录有非空 `.mkv`，但 MakeMKV 报告 Error/Fatal 消息且**无**保存完成消息（旧实现会误报 Success） |
//! | `[MAKEMKV_PARTIAL]` | **R65**：部分标题已保存完成（保存消息+文件双校验通过），其余未完成（进程停滞被 kill/剩余标题未抓取） |
//!
//! 本模块**不启动真实进程**：进程通过注入的 [`ProcessSpawner`] 提供，单测使用
//! `fake_runner`（虚拟时钟 + 脚本化进程），不访问光驱。

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::makemkv::command::{DiscSource, MakemkvCommand, TitleSelection};
use crate::makemkv::hk::{HkSignal, HkSnapshot};
use crate::makemkv::message::{MessageInfo, MsgSeverity};
use crate::makemkv::model::{MediaKind, Progress};
use crate::makemkv::parser::{RobotEvent, RobotParser};
use crate::makemkv::runner::{
    AbortReason, CancelFlag, Clock, ProcessSpawner, RunLimits, note_kill_unconfirmed, run_command,
};

/// 抓取产物扩展名（只扫描输出目录顶层的 `.mkv`；MakeMKV mkv 不产出子目录）。
pub const OUTPUT_EXTENSION: &str = "mkv";

/// 一个抓取计划（命令层校验后构造；纯数据）。
#[derive(Debug, Clone)]
pub struct RipPlan {
    /// robot source（`disc:<index>` / `iso:<file>` / `file:<dir>`）。
    pub source: DiscSource,
    /// 显式标题 id 列表；空 = `all`。
    pub titles: Vec<u32>,
    /// 输出目录（绝对路径；命令层负责创建）。
    pub output_dir: PathBuf,
    /// 媒体类型（用于报告/缓存折算；命令层已折算到 `cache_mb`）。
    pub media_kind: MediaKind,
    /// `--cache=<MB>`。
    pub cache_mb: u32,
    /// `--minlength=<秒>`。R64：**所有模式都输出**（显式标题也必须带），
    /// 与标题列表同口径（默认 0），否则 MakeMKV 默认 120s 会静默跳过短标题。
    pub minlength: u32,
    /// `all` 模式展示用的标题数（来自标题列表；未知为 `None`）。
    pub all_title_count: Option<u32>,
    /// 运行限制（超时/HK 阈值）。
    pub limits: RunLimits,
    /// 取消/失败时是否删除本次新出现但未完成的 `.mkv` 文件。
    pub clean_partial: bool,
    /// R128：抓取全部成功（`RipStatus::Success`）后是否生成 `SHA256SUMS.txt`
    /// （流式哈希/可取消/原子写；失败只 warning，绝不伪造清单）。
    ///
    /// 默认由请求层决定（产品缺省 true；大文件用户可在抓取设置关闭）。
    pub generate_sha256_manifest: bool,
}

impl RipPlan {
    /// 本次计划要跑的进程数（显式标题 = 标题数；all = 1）。
    pub fn process_count(&self) -> usize {
        if self.titles.is_empty() {
            1
        } else {
            self.titles.len()
        }
    }

    /// 展示用标题总数。
    pub fn title_count(&self) -> u32 {
        if self.titles.is_empty() {
            self.all_title_count.unwrap_or(1).max(1)
        } else {
            u32::try_from(self.titles.len()).unwrap_or(u32::MAX)
        }
    }
}

/// 抓取过程中的纯数据信号（命令层转成 `bdrip://event`）。
#[derive(Debug, Clone, PartialEq)]
pub enum RipSignal {
    /// 某个标题开始抓取。
    TitleStarted {
        /// title id（all 模式为 `None`）。
        title: Option<u32>,
        /// 从 0 开始的下标。
        title_index: u32,
        /// 计划标题总数。
        title_count: u32,
    },
    /// 进度（`percent` 为整体 0..=100；`title_percent` 为当前标题/当前进程 0..=100）。
    Progress {
        /// title id（all 模式为 `None`）。
        title: Option<u32>,
        /// 从 0 开始的下标。
        title_index: u32,
        /// 计划标题总数。
        title_count: u32,
        /// 整体百分比。
        percent: f64,
        /// 当前标题百分比。
        title_percent: f64,
        /// 展示文本（优先 MakeMKV 的阶段标题，可能已本地化）。
        message: String,
        /// 当前是否处于 HK 停滞。
        hk_stalled: bool,
    },
    /// 某个标题完成（附本次新出现的产物）。
    TitleFinished {
        /// title id。
        title: Option<u32>,
        /// 下标。
        title_index: u32,
        /// 计划标题总数。
        title_count: u32,
        /// 本次新出现的产物。
        outputs: Vec<PathBuf>,
    },
    /// HK 下载状态变化（开始/停滞/恢复/失败）。
    Hk {
        /// 是否处于停滞。
        stalled: bool,
        /// 已静默秒数（停滞/恢复时）。
        silent_seconds: Option<u64>,
        /// 展示文本。
        message: String,
    },
    /// **通用停滞**（R64，与 HK 无关）：进程存活但长时间无任何新输出。
    ///
    /// 命令层据此发 `bdrip://event` 的 `stalled`/`stallKind="generic"`，UI 显示
    /// 「MakeMKV 无响应（停滞）」横幅；恢复时 `stalled=false` 清横幅。
    Stall {
        /// 当前是否停滞（`false` = 恢复）。
        stalled: bool,
        /// 已静默秒数（停滞/恢复时）。
        silent_seconds: u64,
        /// 展示文本。
        message: String,
    },
    /// 非致命警告（读错误/标题跳过等）。
    Warning {
        /// 展示文本。
        message: String,
    },
    /// R95：已决定自动重试失败标题（冷却开始前发出；UI 展示轮次/原因）。
    RetryScheduled {
        /// 即将开始的重试轮次（1 起）。
        round: u8,
        /// 最大自动重试轮数。
        max_rounds: u8,
        /// 本轮要重试的 title id（`all` 模式为空 = 整个 all 进程重跑）。
        titles: Vec<u32>,
        /// 冷却秒数（展示用）。
        cooldown_secs: u64,
        /// 失败分类（`readError` 等）。
        error_kind: &'static str,
        /// 是否可重试（恒为 true；保留字段供通用事件映射）。
        retryable: bool,
        /// 展示文本（含原因摘要）。
        message: String,
    },
    /// R95：冷却结束、正式进入第 N 轮重试（重新读取失败标题）。
    RetryRoundStarted {
        /// 重试轮次（1 起）。
        round: u8,
        /// 最大自动重试轮数。
        max_rounds: u8,
        /// 本轮重试的 title id（`all` 模式为空）。
        titles: Vec<u32>,
        /// 展示文本。
        message: String,
    },
    /// R128：抓取成功后的 SHA-256 清单阶段（非终态；命令层映射为 `phase="hashing"`）。
    Hashing {
        /// 当前文件序号（1 起）。
        file_index: usize,
        /// 文件总数。
        file_count: usize,
        /// 已哈希字节数。
        bytes_hashed: u64,
        /// 计划哈希总字节数。
        bytes_total: u64,
        /// 清单总进度 0..=100。
        percent: f64,
        /// 展示文本。
        message: String,
    },
}

/// 抓取失败（命令层映射为 `[CODE] 中文说明`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RipFailure {
    /// 稳定错误码（无方括号）。
    pub code: &'static str,
    /// 中文说明（含 MakeMKV 原始错误文本，可复制）。
    pub message: String,
    /// 失败时是否处于 HK 停滞（命令层可附 workaround 指引）。
    pub hk_stalled: bool,
}

impl RipFailure {
    /// 是否「用户取消」（命令层按 cancelled 终态处理而不是 error）。
    pub fn is_cancelled(&self) -> bool {
        self.code == "MAKEMKV_CANCELLED"
    }
}

/// 抓取结果（R65：`status` 为终态分类；`ok` 等价于 `status == Success`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RipStatus {
    /// 本次请求的所有标题都已保存完成（保存消息 + 文件双校验通过；即使进程随后被 kill）。
    Success,
    /// 只有部分标题保存完成（已完成产物保留，未完成标题/文件单独呈现）。
    Partial,
    /// 没有任何经双校验通过的产物（无保存消息 / 文件不存在或 0 字节）。
    Failed,
    /// 用户取消（已由保存消息+文件确认的产物仍归入 `outputs`）。
    Cancelled,
}

impl RipStatus {
    /// 稳定短标签（日志/契约用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// 是否全部成功。
    pub fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }
}

/// 抓取结果。
#[derive(Debug, Clone, PartialEq)]
pub struct RipOutcome {
    /// 是否全部成功（等价于 `status == RipStatus::Success`；保留供既有断言使用）。
    pub ok: bool,
    /// R65 终态分类（Success / Partial / Failed / Cancelled）。
    pub status: RipStatus,
    /// 成功产物（绝对路径；按标题顺序累加）。
    pub outputs: Vec<PathBuf>,
    /// 已清理的未完成产物（`clean_partial = true` 时）。
    pub removed_partials: Vec<PathBuf>,
    /// 未清理的未完成产物（`clean_partial = false` 时如实列出，绝不静默删除）。
    ///
    /// R65：**已由保存完成消息 + 文件双校验确认的产物绝不进入本清单**。
    pub partial_outputs: Vec<PathBuf>,
    /// 已成功完成的标题数。
    pub titles_completed: u32,
    /// 计划标题总数。
    pub titles_total: u32,
    /// 未完成的显式标题 id（all 模式为空；剩余数量见 `titles_completed/titles_total`）。
    pub pending_titles: Vec<u32>,
    /// 警告文本（非致命）。
    pub warnings: Vec<String>,
    /// 失败信息（成功为 `None`；Partial 时为失败原因，如 `[MAKEMKV_PARTIAL]`）。
    pub error: Option<RipFailure>,
    /// R86 W7：是否**至少一次**终止请求已发出、但在有界预算内未确认 makemkvcon 退出
    /// （Windows 内核驱动 IRP 挂起场景；进程由 Job Object/句柄关闭兜底回收）。
    ///
    /// 与 `status` 正交：`Success`/`Partial` 仍按「已捕获输出 + 产物双校验」判定，本标志只
    /// 说明终止确认不完整（结果 warnings 里同时有 `[MAKEMKV_KILL_UNCONFIRMED]` 说明）。
    pub kill_unconfirmed: bool,
    /// 结束时刻的 HK 快照。
    pub hk: HkSnapshot,
    /// 总耗时。
    pub elapsed: Duration,
    /// R95：逐标题「尝试次数 + 最终原因」（自动重试后由 [`run_plan_with_retry`] 汇总；
    /// 直接调用 [`run_plan_with`] 时为空）。
    pub title_attempts: Vec<TitleAttemptInfo>,
    /// R95：实际执行的自动重试轮数（0 = 未触发自动重试）。
    pub retry_rounds_used: u8,
}

/// R95：逐标题尝试记录（最终失败时给出精确原因与已尝试次数）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleAttemptInfo {
    /// title id（`all` 模式为 `None`）。
    pub title: Option<u32>,
    /// 已尝试次数（1 = 只试过一次；包含首次与自动重试轮次）。
    pub attempts: u8,
    /// 最终状态：`success` / `failed` / `cancelled`。
    pub status: &'static str,
    /// 失败分类（`readError` / `discRemoved` / `drmOrKey` / `cancelled` / `tool` / `unknown`；
    /// 成功为 `None`）。
    pub error_kind: Option<&'static str>,
    /// 最终失败是否可自动重试（已用尽轮次后仍为 true 表示「换盘/清洁后可再试」）。
    pub retryable: bool,
    /// 最终原因（可直接展示/复制；成功为 `None`）。
    pub reason: Option<String>,
}

impl TitleAttemptInfo {
    /// 稳定状态字符串。
    pub fn status_str(&self) -> &'static str {
        self.status
    }
}

/// R95：BD/DVD 失败标题自动重试策略（默认 1 轮、冷却 5s；范围 0..=2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TitleRetryPolicy {
    /// 自动重试轮数（0 = 关闭；最多 [`MAX_AUTO_RETRY_ROUNDS`]）。
    pub auto_retry_failed_titles: u8,
    /// 两轮之间的冷却时间（避免立刻重复打盘；可注入测试用 0）。
    pub cooldown: Duration,
}

/// R95：`autoRetryFailedTitles` 上限（绝不无限循环）。
pub const MAX_AUTO_RETRY_ROUNDS: u8 = 2;
/// R95：默认自动重试轮数。
pub const DEFAULT_AUTO_RETRY_ROUNDS: u8 = 1;
/// R95：默认冷却时间（5s）。
pub const DEFAULT_RETRY_COOLDOWN: Duration = Duration::from_secs(5);
/// R95：冷却等待的检查步长（保证冷却期间取消响应及时）。
pub const RETRY_COOLDOWN_STEP: Duration = Duration::from_millis(250);

impl Default for TitleRetryPolicy {
    fn default() -> Self {
        Self {
            auto_retry_failed_titles: DEFAULT_AUTO_RETRY_ROUNDS,
            cooldown: DEFAULT_RETRY_COOLDOWN,
        }
    }
}

/// R95：自动重试决策（错误分类 + 是否可重试 + 可复制原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryDecision {
    /// 是否允许自动重试该失败。
    pub retryable: bool,
    /// 稳定错误分类（`readError` / `discRemoved` / `drmOrKey` / `cancelled` / `tool` /
    /// `openFailed` / `unknown`）。
    pub error_kind: &'static str,
    /// 展示原因（含原错误码/消息摘要）。
    pub reason: String,
}

/// R95：失败分类关键词（小写匹配）。
fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    let lower = haystack.to_lowercase();
    needles.iter().any(|needle| lower.contains(needle))
}

/// R95：把一次抓取结果分类为「可重试 / 不可重试」，并给出稳定错误分类。
///
/// 规则（与产品契约一致）：
/// - 取消、盘片被移除/无盘/打开失败 → **不重试**；
/// - DRM/密钥相关（AACS/BD+/解密/密钥/HK 下载失败）→ **不重试**（重试不会改变密钥状态）；
/// - 工具/启动失败 → **不重试**（重试同样会失败）；
/// - 其它 Partial/Failed（读错误、停滞、超时、非 0 退出、无产物）→ **可重试**。
pub fn classify_retry_decision(outcome: &RipOutcome) -> RetryDecision {
    if outcome.status == RipStatus::Success {
        return RetryDecision {
            retryable: false,
            error_kind: "none",
            reason: "抓取成功，无需重试".to_string(),
        };
    }
    if outcome.status == RipStatus::Cancelled
        || outcome
            .error
            .as_ref()
            .is_some_and(|failure| failure.is_cancelled())
    {
        return RetryDecision {
            retryable: false,
            error_kind: "cancelled",
            reason: "用户取消：不自动重试".to_string(),
        };
    }
    let Some(failure) = outcome.error.as_ref() else {
        return RetryDecision {
            retryable: false,
            error_kind: "unknown",
            reason: "失败但没有终态错误信息：不自动重试（请重试任务或反馈日志）".to_string(),
        };
    };
    let text = format!("[{}] {}", failure.code, failure.message);
    let reason_prefix = format!(
        "[{}] {}",
        failure.code,
        truncate_for_reason(&failure.message, 300)
    );
    if contains_any(
        &text,
        &[
            "disc removed",
            "disc has been removed",
            "disc is removed",
            "no disc",
            "no medium",
            "media changed",
            "drive media changed",
            "光盘已移除",
            "已弹出",
            "无光盘",
            "未检测到含有光盘",
            "打开光盘失败",
            "failed to open disc",
            "not ready",
        ],
    ) {
        return RetryDecision {
            retryable: false,
            error_kind: "discRemoved",
            reason: format!("盘片被移除/未就绪（换盘后请重新探测）：{reason_prefix}"),
        };
    }
    if failure.code == "MAKEMKV_HK_UNAVAILABLE"
        || contains_any(
            &text,
            &[
                "aacs",
                "bd+",
                "bdplus",
                "buskey",
                "copy protection",
                "decrypt",
                "encrypted",
                "drm",
                "hash key",
                "hk ",
                "keydb",
                "密钥",
                "解密",
                "加密",
                "无法解密",
            ],
        )
    {
        return RetryDecision {
            retryable: false,
            error_kind: "drmOrKey",
            reason: format!("DRM/密钥相关错误（重试不会改变密钥状态）：{reason_prefix}"),
        };
    }
    if failure.code == "MAKEMKV_SPAWN_FAILED" {
        return RetryDecision {
            retryable: false,
            error_kind: "tool",
            reason: format!("MakeMKV 启动失败（工具/权限问题）：{reason_prefix}"),
        };
    }
    RetryDecision {
        retryable: true,
        error_kind: "readError",
        reason: format!("读盘类失败（可自动重试）：{reason_prefix}"),
    }
}

/// R95：原因文本截断（按字符，避免切坏多字节中文）。
fn truncate_for_reason(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let truncated: String = text.chars().take(limit).collect();
    format!("{truncated}…")
}

/// R79：`mkv` 的 CLI 开关覆盖（全局设置/请求解析后的结果；不改变 [`RipPlan`] 既有字段）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RipCliOptions {
    /// `--cache` 覆盖（`None` = 用 `RipPlan.cache_mb`）。
    pub cache_mb: Option<u32>,
    /// `--minlength` 覆盖（`None` = 用 `RipPlan.minlength`）。
    pub minlength: Option<u32>,
    /// 是否 `--noscan`（`None` = 产品缺省 true）。
    pub noscan: Option<bool>,
    /// 其它全局开关（`--directio` / `--upnp` / `--bindip` / `--bindport` / `--debug`；
    /// 输出在 `--minlength` 之后、动词之前）。
    pub extra_options: Vec<String>,
}

/// 执行抓取计划（纯编排；进程由 `spawner` 注入）。
///
/// - 多标题：顺序执行，每个标题完成后扫描输出目录差异；
/// - 任一标题失败即停止（已成功产物保留；`clean_partial` 时清理当前标题未完成产物）；
/// - `on_signal` 在**调用线程**同步回调（命令层内部再发 Tauri 事件）。
pub fn run_plan(
    plan: &RipPlan,
    spawner: &dyn ProcessSpawner,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    on_signal: &mut dyn FnMut(RipSignal),
) -> RipOutcome {
    run_plan_with(
        plan,
        spawner,
        clock,
        cancel,
        &RipCliOptions::default(),
        on_signal,
    )
}

/// [`run_plan`] 的 R79 扩展版：额外应用全局 CLI 开关（设置/请求覆盖）。
pub fn run_plan_with(
    plan: &RipPlan,
    spawner: &dyn ProcessSpawner,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    cli: &RipCliOptions,
    on_signal: &mut dyn FnMut(RipSignal),
) -> RipOutcome {
    let started = clock.now();
    let title_count = plan.title_count();
    let selections: Vec<Option<u32>> = if plan.titles.is_empty() {
        vec![None]
    } else {
        plan.titles.iter().copied().map(Some).collect()
    };
    let mut outputs: Vec<PathBuf> = Vec::new();
    let mut removed_partials: Vec<PathBuf> = Vec::new();
    let mut partial_outputs: Vec<PathBuf> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut titles_completed = 0u32;
    // R86 W7：本次计划所有 `mkv` 进程的 kill 未确认标志（取或）。
    let mut kill_unconfirmed = false;
    let mut last_hk = HkSnapshot::default();
    let mut known_files = scan_outputs(&plan.output_dir);
    // 信号出口用 `RefCell` 共享给两个回调（on_event / on_hk）；避免两次可变借用冲突。
    let sink = RefCell::new(on_signal);

    for (index, title) in selections.iter().enumerate() {
        let title_index = u32::try_from(index).unwrap_or(u32::MAX);
        if cancel.is_cancelled() {
            let failure = cancelled_failure(&last_hk);
            return build_outcome(
                plan,
                started,
                clock,
                RipStatus::Cancelled,
                last_hk,
                outputs,
                removed_partials,
                partial_outputs,
                titles_completed,
                pending_titles_from(plan, index),
                warnings,
                Some(failure),
                kill_unconfirmed,
            );
        }
        let command = build_mkv_command_with(plan, *title, cli);
        (&mut **sink.borrow_mut())(RipSignal::TitleStarted {
            title: *title,
            title_index,
            title_count,
        });

        let monitor = RefCell::new(RipMonitor {
            title: *title,
            title_index,
            title_count,
            all_mode: plan.titles.is_empty(),
            stage_text: None,
            progress: None,
            last_percent: -1.0,
            last_message: None,
            messages: Vec::new(),
            hk_stalled: false,
            stall_kind: None,
            stalled_seconds: None,
            warned_codes: BTreeSet::new(),
        });
        let run = run_command(
            &command,
            spawner,
            &plan.limits,
            clock,
            cancel,
            &mut |event, now| {
                monitor
                    .borrow_mut()
                    .observe(event, now, &mut **sink.borrow_mut())
            },
            &mut |signal, _snapshot| {
                monitor
                    .borrow_mut()
                    .handle_hk_signal(signal, &mut **sink.borrow_mut())
            },
        );
        let monitor = monitor.into_inner();
        collect_warnings(&mut warnings, &monitor.messages);

        let run = match run {
            Ok(run) => run,
            Err(failure) => {
                let error = RipFailure {
                    code: "MAKEMKV_SPAWN_FAILED",
                    message: failure.message,
                    hk_stalled: last_hk.stalled,
                };
                let status = failure_status(&outputs);
                return build_outcome(
                    plan,
                    started,
                    clock,
                    status,
                    last_hk,
                    outputs,
                    removed_partials,
                    partial_outputs,
                    titles_completed,
                    pending_titles_from(plan, index),
                    warnings,
                    Some(error),
                    kill_unconfirmed,
                );
            }
        };
        last_hk = run.hk.clone();
        // R86 W7：runner 的 kill_unconfirmed 透传到抓取结果（多标题/多进程取或）。
        kill_unconfirmed |= run.kill_unconfirmed;

        // 产物差异：本次进程新出现或**被原地覆盖**的 .mkv（只算输出目录顶层）。
        // R63 Minor 10：同名覆盖时路径差集为空会误报 `[MAKEMKV_NO_OUTPUT]`，因此按
        // (路径, 长度, mtime) 指纹比对；覆盖写会让 mtime/长度变化 → 计入本次产物。
        let now_files = scan_outputs(&plan.output_dir);
        let mut new_files = now_files
            .iter()
            .filter(|(path, fingerprint)| {
                known_files
                    .get(*path)
                    .map_or(true, |known| known != *fingerprint)
            })
            .map(|(path, _)| path.clone())
            .collect::<Vec<PathBuf>>();
        new_files.sort();
        // R65：保存证据 = 运行中监控消息优先；若消息行在终止前才进入缓冲、未被事件回调看到，
        // 用 runner 捕获的日志（含 kill 后 drain 的尾部行）兜底解析。
        // R70 Minor 8：两者**合并取最大值**（旧实现 `.or_else()` 会让监控早期较小的保存数
        // 掩盖日志里更大的汇总值，例如监控只看到 1、日志里已有 4）。
        let saved_claim = merge_saved_claims(
            monitor.saved_titles_claim(),
            saved_titles_claim_from_log(&run.log),
        );
        // R65：文件存在 + 大小 > 0 校验——0 字节/元数据不可读的新文件不算产物（未完成）。
        let (confirmed_files, unconfirmed_files) = split_confirmed_files(&new_files, &now_files);
        // R70 Major 4：`all` 模式保存声明数量可能小于目录文件数（第 2 个标题写到一半即被 kill）。
        // 超出保存声明的文件绝不能算「已完成产物」：按落盘时间从早到晚取前 claim 个确认为
        // 已完成，其余归入未完成（默认不自动删除，附 `[MAKEMKV_CLAIM_MISMATCH]` 警告提醒
        // 逐一核验）——避免「1/4 个标题」却展示 2 个「已完成产物」的契约冲突。
        let (confirmed_files, over_claim_files) =
            split_all_mode_over_claim(plan, &confirmed_files, saved_claim, &now_files);
        if !over_claim_files.is_empty() {
            warnings.push(all_mode_claim_mismatch_warning(
                saved_claim.unwrap_or(0),
                confirmed_files.len() + over_claim_files.len(),
                &over_claim_files,
            ));
        }
        known_files = now_files;

        if let Some(abort) = run.abort {
            // ── R65：进程被 kill 时以「保存完成消息 + 文件（存在 + 大小 > 0）」为主判定 ──
            // 本次进程应覆盖的标题数：显式标题模式每个进程只抓 1 个；`all` 模式一次覆盖全部。
            let expected_here = expected_titles_for_process(plan, title_count);
            let confirmed_count = confirmed_files.len();
            let claim = saved_claim.unwrap_or(0);
            // R70 Blocking 2：显式保存数 `0` 不算「保存完成」证据（max_saved_claim 已把
            // `MSG:5005/5036` 的 `"0"` 解析为 None，这里再用 `> 0` 双保险）。
            let saved_any = saved_claim.is_some_and(|claim| claim > 0);
            let saved_covers_here = claim >= expected_here;
            let files_cover_here = if plan.titles.is_empty() {
                u32::try_from(confirmed_count).unwrap_or(u32::MAX) >= expected_here
            } else {
                confirmed_count > 0
            };
            let title_label = title.map_or_else(|| "all".to_string(), |id| format!("#{id}"));

            // ── 用户取消：终态保持 Cancelled（不因已保存而改成 Success），但已保存产物如实归类。
            if abort == AbortReason::Cancelled {
                let mut completed_now = 0u32;
                if saved_any && confirmed_count > 0 {
                    completed_now = if plan.titles.is_empty() {
                        u32::try_from(confirmed_count)
                            .unwrap_or(u32::MAX)
                            .min(claim)
                            .min(title_count.saturating_sub(titles_completed))
                    } else {
                        1
                    };
                    titles_completed = titles_completed
                        .saturating_add(completed_now)
                        .min(title_count);
                    outputs.extend(confirmed_files.iter().cloned());
                    if completed_now > 0 {
                        warnings.push(
                            "[MAKEMKV_CANCELLED_AFTER_SAVE] 取消发生在标题已保存完成之后：\
                             已保存产物已保留并归入「已完成产物」，不会列入「未完成产物」"
                                .to_string(),
                        );
                    }
                    (&mut **sink.borrow_mut())(RipSignal::TitleFinished {
                        title: *title,
                        title_index,
                        title_count,
                        outputs: confirmed_files.clone(),
                    });
                }
                // 未确认的新文件（无保存消息时的全部新文件 / 有保存消息时的大小异常文件）。
                let unconfirmed = if saved_any {
                    &unconfirmed_files
                } else {
                    &new_files
                };
                let (removed, kept) = handle_partial(plan, unconfirmed);
                removed_partials.extend(removed);
                partial_outputs.extend(kept.clone());
                // R70 Major 4：超出保存声明的文件归入未完成（绝不删除、绝不算已完成）。
                partial_outputs.extend(over_claim_files.iter().cloned());
                if !kept.is_empty() {
                    warnings.push(unfinished_files_warning("取消", &kept));
                }
                let pending_index = index + usize::try_from(completed_now).unwrap_or(0);
                let failure = cancelled_failure(&last_hk);
                return build_outcome(
                    plan,
                    started,
                    clock,
                    RipStatus::Cancelled,
                    last_hk,
                    outputs,
                    removed_partials,
                    partial_outputs,
                    titles_completed,
                    pending_titles_from(plan, pending_index),
                    warnings,
                    Some(failure),
                    kill_unconfirmed,
                );
            }

            // ── 保存完成消息覆盖本进程的全部标题 + 文件双校验通过 → 该标题已完成。
            // 即使 makemkvcon 随后停滞/超时被 kill，也不能推翻「已保存完成」的事实（R65）。
            if saved_covers_here && files_cover_here {
                outputs.extend(confirmed_files.iter().cloned());
                titles_completed = titles_completed
                    .saturating_add(expected_here)
                    .min(title_count);
                let (removed, kept) = handle_partial(plan, &unconfirmed_files);
                removed_partials.extend(removed);
                partial_outputs.extend(kept.clone());
                partial_outputs.extend(over_claim_files.iter().cloned());
                if !kept.is_empty() {
                    warnings.push(unfinished_files_warning("保存完成", &kept));
                }
                (&mut **sink.borrow_mut())(RipSignal::TitleFinished {
                    title: *title,
                    title_index,
                    title_count,
                    outputs: confirmed_files.clone(),
                });
                if titles_completed >= title_count {
                    // 全部请求标题都已保存完成 → Success + 「保存完成后被终止」警告。
                    warnings.push(terminated_after_save_warning(abort));
                    return build_outcome(
                        plan,
                        started,
                        clock,
                        RipStatus::Success,
                        last_hk,
                        outputs,
                        removed_partials,
                        partial_outputs,
                        titles_completed,
                        Vec::new(),
                        warnings,
                        None,
                        kill_unconfirmed,
                    );
                }
                // 显式多标题：当前标题已保存完成，但进程已被 kill、后续标题未抓取 → Partial。
                warnings.push(partial_saved_warning(titles_completed, title_count));
                let error =
                    partial_after_abort_failure(abort, titles_completed, title_count, &last_hk);
                return build_outcome(
                    plan,
                    started,
                    clock,
                    RipStatus::Partial,
                    last_hk,
                    outputs,
                    removed_partials,
                    partial_outputs,
                    titles_completed,
                    pending_titles_from(plan, index + 1),
                    warnings,
                    Some(error),
                    kill_unconfirmed,
                );
            }

            // ── 保存消息只确认了部分标题：已保存文件归入 outputs（绝不列入未完成）。
            if saved_any && confirmed_count > 0 {
                let completed_now = if plan.titles.is_empty() {
                    u32::try_from(confirmed_count)
                        .unwrap_or(u32::MAX)
                        .min(claim)
                        .min(title_count.saturating_sub(titles_completed))
                } else {
                    1
                };
                titles_completed = titles_completed
                    .saturating_add(completed_now)
                    .min(title_count);
                outputs.extend(confirmed_files.iter().cloned());
                let (removed, kept) = handle_partial(plan, &unconfirmed_files);
                removed_partials.extend(removed);
                partial_outputs.extend(kept.clone());
                partial_outputs.extend(over_claim_files.iter().cloned());
                if !kept.is_empty() {
                    warnings.push(unfinished_files_warning("抓取", &kept));
                }
                warnings.push(partial_saved_warning(titles_completed, title_count));
                (&mut **sink.borrow_mut())(RipSignal::TitleFinished {
                    title: *title,
                    title_index,
                    title_count,
                    outputs: confirmed_files.clone(),
                });
                let pending_index = index + usize::try_from(completed_now).unwrap_or(0);
                let error =
                    partial_after_abort_failure(abort, titles_completed, title_count, &last_hk);
                return build_outcome(
                    plan,
                    started,
                    clock,
                    RipStatus::Partial,
                    last_hk,
                    outputs,
                    removed_partials,
                    partial_outputs,
                    titles_completed,
                    pending_titles_from(plan, pending_index),
                    warnings,
                    Some(error),
                    kill_unconfirmed,
                );
            }

            // ── 本次进程没有任何经双校验通过的产物：维持失败（R65 需求 3）。
            let (removed, kept) = handle_partial(plan, &new_files);
            removed_partials.extend(removed);
            partial_outputs.extend(kept.clone());
            partial_outputs.extend(over_claim_files.iter().cloned());
            if !kept.is_empty() {
                warnings.push(unfinished_files_warning("失败", &kept));
            }
            let error = if saved_any {
                // 双校验矛盾：MakeMKV 声称已保存，但输出目录没有（或只有 0 字节）文件。
                RipFailure {
                    code: "MAKEMKV_NO_OUTPUT",
                    message: format!(
                        "抓取标题 {title_label} 失败：MakeMKV 报告标题已保存（MSG:5005/5036/5004 \
                         saved>0）但输出目录未发现新的 .mkv 文件（文件存在 + 大小 > 0 校验未通过）：\
                         请检查输出目录路径、磁盘空间与安全软件隔离区；makemkvcon {}",
                        abort_cause(abort)
                    ),
                    hk_stalled: last_hk.stalled,
                }
            } else {
                abort_failure(abort, run.elapsed, &last_hk)
            };
            let status = failure_status(&outputs);
            return build_outcome(
                plan,
                started,
                clock,
                status,
                last_hk,
                outputs,
                removed_partials,
                partial_outputs,
                titles_completed,
                pending_titles_from(plan, index),
                warnings,
                Some(error),
                kill_unconfirmed,
            );
        }

        let exit_ok = run.exit_code == Some(0);
        // R64/R65 产物双校验：目录文件（存在 + 大小 > 0）为主证据，MSG:5005/5036/5004(saved>0)
        // 为保存完成消息（覆盖判定以消息为主）。
        let saw_saved_message = saved_claim.is_some();
        let expected_here = expected_titles_for_process(plan, title_count);
        let claim = saved_claim.unwrap_or(0);
        let saved_covers_here = saved_claim.is_some_and(|claim| claim >= expected_here);
        let saved_files_cover_here = if plan.titles.is_empty() {
            u32::try_from(confirmed_files.len()).unwrap_or(u32::MAX) >= expected_here
        } else {
            !confirmed_files.is_empty()
        };
        // R70 Minor 7：保存完成消息覆盖本次请求的全部标题 + 文件双校验通过时，**非 0 退出码
        // 不推翻「已完成」事实**（旧实现落入失败分支 → `Partial(1/1)` + 文案「抓取标题 #1
        // 失败」+ 不发 TitleFinished，自相矛盾）。按 R65 统一归 Success，附非 0 退出警告。
        let saved_confirms_nonzero_exit = !exit_ok && saved_covers_here && saved_files_cover_here;
        // R128：**静默成功修复**——进程退出 0、目录里有非空 .mkv，但 MakeMKV 已输出
        // Error/Fatal 消息（如 MSG:5003 保存失败、MSG:2019 写错误、未收录 code 的
        // `AP_UIMSG_OPERATION_FAILED`）且**没有任何保存完成消息**时，旧实现按「文件为主证据」
        // 判 Success（+ 无保存消息 warning），把实际失败伪装成成功。现在这类结果一律失败
        // （`[MAKEMKV_FAILED_MESSAGE]`）；有保存完成消息时仍按 R65 双校验判定。
        // 仅当确有非空新文件时才归入该码（无产物仍用既有 NO_OUTPUT/EXIT_FAILED/OPEN_FAILED）。
        let failed_message_without_save = !confirmed_files.is_empty()
            && saved_claim.is_none()
            && monitor.messages.iter().any(MessageInfo::is_failure);
        if (!exit_ok && !saved_confirms_nonzero_exit)
            || confirmed_files.is_empty()
            || failed_message_without_save
        {
            // 保存消息确认过部分标题时，已保存文件也归入已完成（不得列入未完成）。
            let mut completed_now = 0u32;
            if saw_saved_message && !confirmed_files.is_empty() {
                completed_now = if plan.titles.is_empty() {
                    u32::try_from(confirmed_files.len())
                        .unwrap_or(u32::MAX)
                        .min(saved_claim.unwrap_or(0))
                        .min(title_count.saturating_sub(titles_completed))
                } else {
                    1
                };
                titles_completed = titles_completed
                    .saturating_add(completed_now)
                    .min(title_count);
                outputs.extend(confirmed_files.iter().cloned());
            }
            let code = if monitor.saw_disc_open_failed() {
                "MAKEMKV_OPEN_FAILED"
            } else if !exit_ok {
                "MAKEMKV_EXIT_FAILED"
            } else if failed_message_without_save {
                "MAKEMKV_FAILED_MESSAGE"
            } else {
                "MAKEMKV_NO_OUTPUT"
            };
            let mut detail = monitor.failure_text(run.exit_code);
            if failed_message_without_save {
                // 双校验矛盾（致命）：进程 0 退出且有非空文件，但 MakeMKV 明确报告失败/错误，
                // 且没有保存完成消息——不把不完整文件当成功产物（文件仍在未完成清单，不自动删）。
                detail.push_str(
                    "；进程退出码为 0 且目录出现非空 .mkv，但 MakeMKV 报告了错误/致命消息、\
                     且没有任何保存完成消息（MSG:5005/5036/5004）：按失败处理，\
                     请播放确认该文件完整性（未完成文件不会自动删除）",
                );
            }
            if exit_ok && confirmed_files.is_empty() && saw_saved_message {
                // 双校验矛盾：MakeMKV 说保存完成，但输出目录没有可用新文件（输出到别处/被安全
                // 软件隔离/只有 0 字节文件）——如实说明，不伪造成成功。
                detail.push_str(
                    "；MakeMKV 报告标题已保存（MSG:5005/5036）但输出目录未发现新的 .mkv \
                     文件（文件存在 + 大小 > 0 校验未通过）：请检查输出目录路径、磁盘空间与\
                     安全软件隔离区",
                );
            } else if exit_ok && confirmed_files.is_empty() && !unconfirmed_files.is_empty() {
                detail.push_str("；输出目录只出现了 0 字节的 .mkv（大小校验未通过）");
            }
            let unconfirmed = if saw_saved_message {
                &unconfirmed_files
            } else {
                &new_files
            };
            let (removed, kept) = handle_partial(plan, unconfirmed);
            removed_partials.extend(removed);
            partial_outputs.extend(kept.clone());
            partial_outputs.extend(over_claim_files.iter().cloned());
            if !kept.is_empty() {
                warnings.push(unfinished_files_warning("失败", &kept));
            }
            let error = RipFailure {
                code,
                message: format!(
                    "抓取标题 {} 失败：{detail}",
                    title.map_or_else(|| "all".to_string(), |id| format!("#{id}"))
                ),
                hk_stalled: last_hk.stalled,
            };
            let status = failure_status(&outputs);
            return build_outcome(
                plan,
                started,
                clock,
                status,
                last_hk,
                outputs,
                removed_partials,
                partial_outputs,
                titles_completed,
                pending_titles_from(plan, index + usize::try_from(completed_now).unwrap_or(0)),
                warnings,
                Some(error),
                kill_unconfirmed,
            );
        }

        // R65：保存完成消息存在但**只覆盖部分请求标题**（如 all 模式请求 4 个只保存 2 个）
        // → Partial（已完成/未完成分开），不伪造成全部成功。
        // ⚠ 没有保存消息时维持 R64 策略（输出目录文件为主证据 → 成功 + 警告），不做覆盖判定。
        if saved_confirms_nonzero_exit {
            warnings.push(nonzero_exit_after_save_warning(
                run.exit_code,
                confirmed_files.len(),
            ));
        }
        let files_cover_here = if plan.titles.is_empty() {
            u32::try_from(confirmed_files.len()).unwrap_or(u32::MAX) >= title_count
        } else {
            true
        };
        if saved_claim.is_some() && (!saved_covers_here || !files_cover_here) {
            let completed_now = if plan.titles.is_empty() {
                u32::try_from(confirmed_files.len())
                    .unwrap_or(u32::MAX)
                    .min(claim)
                    .min(title_count.saturating_sub(titles_completed))
            } else {
                1
            };
            titles_completed = titles_completed
                .saturating_add(completed_now)
                .min(title_count);
            outputs.extend(confirmed_files.iter().cloned());
            let (removed, kept) = handle_partial(plan, &unconfirmed_files);
            removed_partials.extend(removed);
            partial_outputs.extend(kept.clone());
            partial_outputs.extend(over_claim_files.iter().cloned());
            if !kept.is_empty() {
                warnings.push(unfinished_files_warning("抓取", &kept));
            }
            warnings.push(partial_saved_warning(titles_completed, title_count));
            (&mut **sink.borrow_mut())(RipSignal::TitleFinished {
                title: *title,
                title_index,
                title_count,
                outputs: confirmed_files.clone(),
            });
            let error = RipFailure {
                code: "MAKEMKV_PARTIAL",
                message: format!(
                    "抓取部分完成：MakeMKV 报告本次仅保存 {} 个标题（请求 {} 个；\
                     MSG:5005/5036/5004），其余标题未完成（可能被跳过/读取失败/文件缺失）。\
                     已保存的 {} 个产物已保留（不会列入未完成产物）",
                    claim,
                    expected_here,
                    confirmed_files.len()
                ),
                hk_stalled: last_hk.stalled,
            };
            let pending_index = index + usize::try_from(completed_now).unwrap_or(0);
            return build_outcome(
                plan,
                started,
                clock,
                RipStatus::Partial,
                last_hk,
                outputs,
                removed_partials,
                partial_outputs,
                titles_completed,
                pending_titles_from(plan, pending_index),
                warnings,
                Some(error),
                kill_unconfirmed,
            );
        }

        outputs.extend(confirmed_files.iter().cloned());
        if !unconfirmed_files.is_empty() {
            warnings.push(format!(
                "输出目录出现了 {} 个 0 字节 .mkv（大小校验未通过，未计入产物，请自行清理）：{}",
                unconfirmed_files.len(),
                unconfirmed_files
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join("、")
            ));
        }
        if !saw_saved_message {
            // 双校验矛盾（非致命）：目录里确有非空产物，但 MakeMKV 没有输出保存完成消息
            // （版本差异/日志丢失/进程被提前结束）。产物保留，但如实给出警告供排查。
            warnings.push(format!(
                "标题 {} 的产物已由输出目录文件确认（{} 个），但 MakeMKV 未报告保存完成消息\
                 （MSG:5005/5036）：请播放确认文件完整性",
                title.map_or_else(|| "all".to_string(), |id| format!("#{id}")),
                confirmed_files.len()
            ));
        }
        // R63 Major 6：`all` 模式只启动 1 个进程，但完成数必须按**实际新增产物数**累计
        // （与 titles_total 对齐）；显式标题模式每个进程 = 1 个标题。
        let completed_now = if plan.titles.is_empty() {
            u32::try_from(confirmed_files.len()).unwrap_or(u32::MAX)
        } else {
            1
        };
        titles_completed = titles_completed
            .saturating_add(completed_now)
            .min(title_count);
        (&mut **sink.borrow_mut())(RipSignal::TitleFinished {
            title: *title,
            title_index,
            title_count,
            outputs: confirmed_files,
        });
    }

    build_outcome(
        plan,
        started,
        clock,
        RipStatus::Success,
        last_hk,
        outputs,
        removed_partials,
        partial_outputs,
        titles_completed,
        Vec::new(),
        warnings,
        None,
        kill_unconfirmed,
    )
}

/// R95：带「失败标题自动重试」的抓取计划编排（在 [`run_plan_with`] 之上的有界包装）。
///
/// 语义（与产品契约一致）：
/// - 只重试 **Partial/Failed** 中**非取消、非盘片移除、非 DRM/密钥、非工具错误**的标题；
/// - 已成功标题**绝不重抓**：显式标题模式只把 `pending_titles` 交给下一轮；
///   `all` 模式只有「本次一个标题都没成功」时才整盘重跑（否则无法在不重抓成功标题的前提下
///   定位失败标题，如实写 warning 并跳过自动重试）；
/// - 轮数有界（`policy.auto_retry_failed_titles.clamp(0, MAX_AUTO_RETRY_ROUNDS)`），
///   轮间冷却（`policy.cooldown`，期间每 [`RETRY_COOLDOWN_STEP`] 检查取消）；
/// - 自动重试**不覆盖**首次已完成产物：已确认产物保留，失败标题的新产物覆盖同名旧文件；
/// - 最终每标题给出「尝试次数 + 状态 + 精确原因」（[`TitleAttemptInfo`]）。
///
/// `sleeper` 用于注入冷却等待（生产 = `std::thread::sleep`；单测 = 记录而不真等）。
pub fn run_plan_with_retry(
    plan: &RipPlan,
    spawner: &dyn ProcessSpawner,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    cli: &RipCliOptions,
    policy: &TitleRetryPolicy,
    sleeper: &dyn Fn(Duration),
    on_signal: &mut dyn FnMut(RipSignal),
) -> RipOutcome {
    let started = clock.now();
    let max_rounds = policy.auto_retry_failed_titles.min(MAX_AUTO_RETRY_ROUNDS);
    let mut combined = run_plan_with(plan, spawner, clock, cancel, cli, on_signal);

    // MakeMKV 2.0.0 + BD+ + `--minlength=0` 的已知崩溃：无产物时用 10s 下限重试一次。
    // 只拦截 0xC0000005 且仅在首次计划 minlength=0 时；不掩盖取消/磁盘错误/其它退出码。
    fn is_bdplus_minlength_crash(outcome: &RipOutcome) -> bool {
        outcome.outputs.is_empty()
            && outcome.status == RipStatus::Failed
            && outcome.error.as_ref().is_some_and(|failure| {
                failure.message.contains("-1073741819") || failure.message.contains("BD+")
            })
    }
    if plan.minlength == 0 && is_bdplus_minlength_crash(&combined) {
        on_signal(RipSignal::Warning {
            message: "MakeMKV 2.0.0 在 BD+ 处理阶段崩溃（--minlength=0）：已自动改用 --minlength=10 重试一次；10 秒以下花絮可能不显示。"
                .to_string(),
        });
        let mut fallback = plan.clone();
        fallback.minlength = 10;
        combined = run_plan_with(&fallback, spawner, clock, cancel, cli, on_signal);
        combined.warnings.push(
            "[MAKEMKV_BDPLUS_MINLENGTH0_CRASH] MakeMKV 2.0.0 在 --minlength=0 下处理 BD+ 崩溃，已用 --minlength=10 重试（10 秒以下花絮可能不显示）"
                .to_string(),
        );
        // 回退也失败：直接返回，避免再用原始 minlength=0 自动重试一次导致再次崩溃。
        if combined.status == RipStatus::Failed {
            return combined;
        }
    }

    // 每标题已尝试次数（键 `None` = all 模式）。
    let mut attempt_counts: BTreeMap<Option<u32>, u8> = BTreeMap::new();
    if plan.titles.is_empty() {
        attempt_counts.insert(None, 1);
    } else {
        for title in &plan.titles {
            attempt_counts.insert(Some(*title), 1);
        }
    }
    let mut rounds_used = 0u8;
    while rounds_used < max_rounds {
        if cancel.is_cancelled() {
            combined = cancelled_after_retry(combined, clock, started, rounds_used);
            break;
        }
        let decision = classify_retry_decision(&combined);
        if !decision.retryable {
            if combined.status != RipStatus::Success && combined.status != RipStatus::Cancelled {
                combined.warnings.push(format!(
                    "[MAKEMKV_RETRY_SKIPPED] 不自动重试：{}",
                    decision.reason
                ));
            }
            break;
        }
        // 计算本轮要重试的标题（显式标题模式可精确定位；all 模式仅在全失败时整盘重跑）。
        let retry_titles: Vec<u32> = if plan.titles.is_empty() {
            if combined.titles_completed > 0 {
                combined.warnings.push(format!(
                    "[MAKEMKV_RETRY_SKIPPED] all 模式本次已有 {} 个标题成功；为避免重抓已成功标题，\
                     不自动整盘重试（可在标题列表只勾选失败标题后手动重抓）",
                    combined.titles_completed
                ));
                break;
            }
            Vec::new()
        } else {
            let pending = combined.pending_titles.clone();
            if pending.is_empty() {
                combined.warnings.push(
                    "[MAKEMKV_RETRY_SKIPPED] 失败结果没有给出未完成标题清单，无法安全自动重试（不重抓未知标题）"
                        .to_string(),
                );
                break;
            }
            pending
        };
        let next_round = rounds_used + 1;
        let titles_label = if retry_titles.is_empty() {
            "全部标题（all 模式）".to_string()
        } else {
            retry_titles
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join("、")
        };
        let cooldown_secs = policy.cooldown.as_secs();
        on_signal(RipSignal::RetryScheduled {
            round: next_round,
            max_rounds,
            titles: retry_titles.clone(),
            cooldown_secs,
            error_kind: decision.error_kind,
            retryable: true,
            message: format!(
                "第 {next_round}/{max_rounds} 轮自动重试：{titles_label}；冷却 {cooldown_secs}s 后重抓（原因：{}）",
                decision.reason
            ),
        });
        // 冷却（分片等待并在每片检查取消；绝不无界阻塞）。
        let mut waited = Duration::ZERO;
        let mut cancelled = false;
        while waited < policy.cooldown {
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            let step = RETRY_COOLDOWN_STEP.min(policy.cooldown - waited);
            sleeper(step);
            waited += step;
        }
        if cancelled || cancel.is_cancelled() {
            combined = cancelled_after_retry(combined, clock, started, rounds_used);
            break;
        }
        rounds_used = next_round;
        for title in &retry_titles {
            *attempt_counts.entry(Some(*title)).or_insert(0) += 1;
        }
        if plan.titles.is_empty() {
            *attempt_counts.entry(None).or_insert(0) += 1;
        }
        on_signal(RipSignal::RetryRoundStarted {
            round: next_round,
            max_rounds,
            titles: retry_titles.clone(),
            message: format!("开始第 {next_round}/{max_rounds} 轮自动重试：{titles_label}"),
        });
        let mut retry_plan = plan.clone();
        retry_plan.titles = retry_titles.clone();
        // 事件适配：把重试子集的 title_index/title_count 映射回原计划；整体百分比按
        // 「已完成标题 + 本轮进度」折算，避免进度条倒退回 0%。
        let base_completed = combined.titles_completed;
        let total_titles = plan.title_count().max(1);
        let retry_count = u32::try_from(retry_titles.len()).unwrap_or(u32::MAX);
        let original_index: BTreeMap<u32, u32> = plan
            .titles
            .iter()
            .enumerate()
            .map(|(index, title)| (*title, u32::try_from(index).unwrap_or(u32::MAX)))
            .collect();
        let mut adapted = |signal: RipSignal| {
            let mapped = match signal {
                RipSignal::TitleStarted {
                    title,
                    title_index,
                    title_count,
                } => {
                    let (index, count) = if plan.titles.is_empty() {
                        (title_index, title_count)
                    } else {
                        (
                            title
                                .and_then(|id| original_index.get(&id).copied())
                                .unwrap_or(title_index),
                            total_titles,
                        )
                    };
                    RipSignal::TitleStarted {
                        title,
                        title_index: index,
                        title_count: count,
                    }
                }
                RipSignal::Progress {
                    title,
                    title_index,
                    title_count,
                    percent,
                    title_percent,
                    message,
                    hk_stalled,
                } => {
                    let (index, count, percent) = if plan.titles.is_empty() {
                        (title_index, title_count, percent)
                    } else {
                        let overall = ((f64::from(base_completed)
                            + percent / 100.0 * f64::from(retry_count))
                            / f64::from(total_titles)
                            * 100.0)
                            .clamp(0.0, 100.0);
                        (
                            title
                                .and_then(|id| original_index.get(&id).copied())
                                .unwrap_or(title_index),
                            total_titles,
                            overall,
                        )
                    };
                    RipSignal::Progress {
                        title,
                        title_index: index,
                        title_count: count,
                        percent,
                        title_percent,
                        message,
                        hk_stalled,
                    }
                }
                RipSignal::TitleFinished {
                    title,
                    title_index,
                    title_count,
                    outputs,
                } => {
                    let (index, count) = if plan.titles.is_empty() {
                        (title_index, title_count)
                    } else {
                        (
                            title
                                .and_then(|id| original_index.get(&id).copied())
                                .unwrap_or(title_index),
                            total_titles,
                        )
                    };
                    RipSignal::TitleFinished {
                        title,
                        title_index: index,
                        title_count: count,
                        outputs,
                    }
                }
                other => other,
            };
            on_signal(mapped);
        };
        let retry_outcome = run_plan_with(
            &retry_plan,
            spawner,
            clock,
            cancel,
            cli,
            &mut adapted,
        );
        combined = merge_retry_outcome(combined, retry_outcome, plan, clock, started);
        if combined.status == RipStatus::Cancelled || combined.status == RipStatus::Success {
            break;
        }
    }
    combined.retry_rounds_used = rounds_used;
    combined.title_attempts = build_title_attempts(plan, &combined, &attempt_counts);
    combined
}

/// R95：取消发生在重试轮间时的终态（保留已有产物；终态 cancelled）。
fn cancelled_after_retry(
    mut outcome: RipOutcome,
    clock: &dyn Clock,
    started: Instant,
    rounds_used: u8,
) -> RipOutcome {
    outcome.status = RipStatus::Cancelled;
    outcome.ok = false;
    outcome.error = Some(cancelled_failure(&outcome.hk));
    outcome.retry_rounds_used = rounds_used;
    outcome.elapsed = clock.now().saturating_duration_since(started);
    outcome
}

/// R95：合并「首次 + 自动重试轮」的结果（保留已完成产物，失败标题用重试结果覆盖）。
fn merge_retry_outcome(
    previous: RipOutcome,
    retry: RipOutcome,
    plan: &RipPlan,
    clock: &dyn Clock,
    started: Instant,
) -> RipOutcome {
    let mut outputs: Vec<PathBuf> = previous.outputs;
    for path in retry.outputs {
        if !outputs.contains(&path) {
            outputs.push(path);
        }
    }
    let mut removed_partials = previous.removed_partials;
    for path in retry.removed_partials {
        if !removed_partials.contains(&path) {
            removed_partials.push(path);
        }
    }
    // 重试轮已成功产出的文件不再算「未完成」；本轮新出现的未完成清单优先。
    let mut partial_outputs: Vec<PathBuf> = previous
        .partial_outputs
        .into_iter()
        .filter(|path| !outputs.contains(path) && !removed_partials.contains(path))
        .collect();
    for path in retry.partial_outputs {
        if !outputs.contains(&path) && !partial_outputs.contains(&path) {
            partial_outputs.push(path);
        }
    }
    let mut warnings = previous.warnings;
    for warning in retry.warnings {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    let titles_total = plan.title_count();
    let titles_completed = previous
        .titles_completed
        .saturating_add(retry.titles_completed)
        .min(titles_total);
    let pending_titles = retry.pending_titles;
    let status = if retry.status == RipStatus::Cancelled {
        RipStatus::Cancelled
    } else if titles_completed >= titles_total && pending_titles.is_empty() {
        RipStatus::Success
    } else if outputs.is_empty() {
        retry.status
    } else {
        RipStatus::Partial
    };
    let error = if status == RipStatus::Success {
        None
    } else if retry.error.is_some() {
        retry.error
    } else {
        Some(RipFailure {
            code: "MAKEMKV_PARTIAL",
            message: format!(
                "抓取仍不完整：{titles_completed}/{titles_total} 个标题完成，自动重试已用尽"
            ),
            hk_stalled: retry.hk.stalled,
        })
    };
    RipOutcome {
        ok: status.is_success(),
        status,
        outputs,
        removed_partials,
        partial_outputs,
        titles_completed,
        titles_total,
        pending_titles,
        warnings,
        error,
        kill_unconfirmed: previous.kill_unconfirmed || retry.kill_unconfirmed,
        hk: retry.hk,
        elapsed: clock.now().saturating_duration_since(started),
        title_attempts: Vec::new(),
        retry_rounds_used: previous.retry_rounds_used.max(retry.retry_rounds_used),
    }
}

/// R95：生成逐标题「尝试次数 + 最终状态 + 原因」清单（最终结果 DTO/UI 用）。
fn build_title_attempts(
    plan: &RipPlan,
    outcome: &RipOutcome,
    attempt_counts: &BTreeMap<Option<u32>, u8>,
) -> Vec<TitleAttemptInfo> {
    let decision = classify_retry_decision(outcome);
    let make = |title: Option<u32>, failed: bool, cancelled: bool| {
        let attempts = attempt_counts.get(&title).copied().unwrap_or(1);
        let status = if cancelled {
            "cancelled"
        } else if failed {
            "failed"
        } else {
            "success"
        };
        TitleAttemptInfo {
            title,
            attempts,
            status,
            error_kind: failed.then_some(decision.error_kind),
            retryable: failed && decision.retryable,
            reason: failed.then(|| decision.reason.clone()),
        }
    };
    if plan.titles.is_empty() {
        // all 模式只有一个「伪标题」：状态取整体终态。
        let failed = outcome.status == RipStatus::Failed
            || outcome.status == RipStatus::Partial
            || outcome.status == RipStatus::Cancelled;
        return vec![make(
            None,
            failed && outcome.status != RipStatus::Cancelled,
            outcome.status == RipStatus::Cancelled,
        )];
    }
    plan.titles
        .iter()
        .map(|title| {
            let is_cancelled = outcome.status == RipStatus::Cancelled;
            let failed = outcome.pending_titles.contains(title);
            make(
                Some(*title),
                failed && !is_cancelled,
                is_cancelled && failed,
            )
        })
        .collect()
}

fn abort_failure(abort: AbortReason, elapsed: Duration, hk: &HkSnapshot) -> RipFailure {
    match abort {
        AbortReason::Cancelled => RipFailure {
            code: "MAKEMKV_CANCELLED",
            message: "抓取已取消（已终止 makemkvcon；Job Object 兜底回收子孙进程）".to_string(),
            hk_stalled: hk.stalled,
        },
        AbortReason::Timeout => {
            // R70 Minor 8：区分「本次运行总耗时」与「最后一条输出后的静默时长」，
            // 旧文案把总耗时说成静默时长（抓 20 分钟后空闲 600s 会误报「600s 无输出」）。
            let silent = hk.silent_for.unwrap_or(elapsed);
            RipFailure {
                code: "MAKEMKV_TIMEOUT",
                message: format!(
                    "makemkvcon 空闲超时/整体超时（本次运行累计 {}s；最后一条 robot 输出后已静默 \
                     {}s），已强制终止",
                    elapsed.as_secs(),
                    silent.as_secs()
                ),
                hk_stalled: hk.stalled,
            }
        }
        AbortReason::HkUnavailable => RipFailure {
            code: "MAKEMKV_HK_UNAVAILABLE",
            message: "MakeMKV 卡在 HK（在线解密密钥）下载：长时间没有任何进展，已强制终止。\
                      应用不会自行修改 hosts/网络设置；可按提示手动做 hosts fail-fast \
                      workaround 后重试"
                .to_string(),
            hk_stalled: true,
        },
        // R64：通用停滞（与 HK 无关）——真机「PRGV 到 100% 后进程不退出」必须主动失败。
        // 防御：若 HK 下载仍处于停滞（错误码应由 HkUnavailable 分支处理，理论上不可达），
        // 仍按需求归类 HK 文案，避免把 HK 卡死误报成通用停滞。
        AbortReason::Stalled if hk.stalled => RipFailure {
            code: "MAKEMKV_HK_UNAVAILABLE",
            message: "MakeMKV 卡在 HK（在线解密密钥）下载：长时间没有任何进展，已强制终止。\
                      应用不会自行修改 hosts/网络设置；可按提示手动做 hosts fail-fast \
                      workaround 后重试"
                .to_string(),
            hk_stalled: true,
        },
        // R118：salvage 只由探测路径启用；抓取命令防御性按收尾阻塞失败处理（产物完整性仍由
        // 保存完成消息 + 文件双校验判定，不能仅凭 robot 输出回收为成功）。
        AbortReason::Salvaged => RipFailure {
            code: "MAKEMKV_STALLED",
            message: "makemkvcon robot 输出已完整但进程未退出（光驱收尾阻塞），已终止残留进程；\
                      本次运行未确认全部产物保存完成，请检查输出目录后重试"
                .to_string(),
            hk_stalled: false,
        },
        AbortReason::Stalled => {
            // R70 Minor 8：`silent_for` 为最后一条 robot 输出后的真实静默时长；
            // 旧文案用总耗时（`elapsed`）冒充静默时长（抓 20 分钟后停滞 120s 会报 1320s）。
            let silent = hk.silent_for.unwrap_or(elapsed);
            RipFailure {
                code: "MAKEMKV_STALLED",
                message: format!(
                    "makemkvcon 仍在运行但已连续 {}s 没有任何输出（本次运行总耗时 {}s；可能卡在\
                     光驱读取/Windows 内核驱动/网络等待，含「进度 100% 后不退出」场景），已主动\
                     终止。若该标题在标题列表中时长正常，可重试或先播放该盘确认光驱状态；应用\
                     不会自行修改 hosts/网络设置",
                    silent.as_secs(),
                    elapsed.as_secs()
                ),
                hk_stalled: false,
            }
        }
    }
}

/// 处理未完成产物：`clean_partial` 时尽力删除本次新出现的文件。
fn handle_partial(plan: &RipPlan, files: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    if !plan.clean_partial {
        return (Vec::new(), files.to_vec());
    }
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for path in files {
        if std::fs::remove_file(path).is_ok() {
            removed.push(path.clone());
        } else {
            kept.push(path.clone());
        }
    }
    (removed, kept)
}

/// 取消失败信息（`[MAKEMKV_CANCELLED]`；已保存产物仍归入 `outputs`）。
fn cancelled_failure(hk: &HkSnapshot) -> RipFailure {
    RipFailure {
        code: "MAKEMKV_CANCELLED",
        message: "抓取已取消（已终止 makemkvcon；Job Object 兜底回收子孙进程）".to_string(),
        hk_stalled: hk.stalled,
    }
}

/// 本次进程应覆盖的标题数（显式标题模式每个进程只抓 1 个；`all` 模式一次覆盖全部）。
fn expected_titles_for_process(plan: &RipPlan, title_count: u32) -> u32 {
    if plan.titles.is_empty() {
        title_count
    } else {
        1
    }
}

/// 失败时的终态分类：已有完成产物 → Partial（部分成功），否则 Failed。
fn failure_status(outputs: &[PathBuf]) -> RipStatus {
    if outputs.is_empty() {
        RipStatus::Failed
    } else {
        RipStatus::Partial
    }
}

/// 未完成的显式标题（从 `next_index` 起的计划标题；all 模式为空，数量由计数表达）。
fn pending_titles_from(plan: &RipPlan, next_index: usize) -> Vec<u32> {
    plan.titles
        .get(next_index..)
        .map(<[u32]>::to_vec)
        .unwrap_or_default()
}

/// `AbortReason` → 可读原因短语（拼进警告/错误文案）。
fn abort_cause(abort: AbortReason) -> &'static str {
    match abort {
        AbortReason::Cancelled => "被用户取消",
        AbortReason::Timeout => "因空闲/整体超时未退出",
        AbortReason::HkUnavailable => "因 HK（在线解密密钥）下载停滞超时未退出",
        AbortReason::Stalled => "在保存完成后仍长时间没有任何新输出（通用停滞）",
        // R118：抓取路径不使用 salvage；防御性原因短语。
        AbortReason::Salvaged => "在输出完成后仍未退出（收尾阻塞）",
    }
}

/// R65：保存完成消息 + 文件双校验通过、但进程随后停滞/超时被 kill 时的成功警告。
fn terminated_after_save_warning(abort: AbortReason) -> String {
    format!(
        "[MAKEMKV_TERMINATED_AFTER_SAVE] 产物已完成（MakeMKV 保存完成消息与输出目录文件\
         双校验通过），但 makemkvcon {}，已被应用主动终止（残留进程已回收）：\
         已保存产物完整保留、不会计入「未完成产物」，建议播放抽检完整性",
        abort_cause(abort)
    )
}

/// R65：部分标题已保存完成时的警告（已完成/未完成必须分开呈现）。
fn partial_saved_warning(completed: u32, total: u32) -> String {
    format!(
        "[MAKEMKV_PARTIAL_SAVED] 本次已保存完成 {completed}/{total} 个标题\
         （MakeMKV 保存消息 + 输出目录文件双校验通过），其余标题未完成；\
         已保存产物已归入「已完成产物」，不会列入「未完成产物」"
    )
}

/// R65：部分保存后被 kill 的错误信息（`[MAKEMKV_PARTIAL]`，不是「抓取失败」）。
fn partial_after_abort_failure(
    abort: AbortReason,
    completed: u32,
    total: u32,
    hk: &HkSnapshot,
) -> RipFailure {
    let pending = total.saturating_sub(completed);
    RipFailure {
        code: "MAKEMKV_PARTIAL",
        message: format!(
            "抓取部分完成：{completed}/{total} 个标题已保存完成（MakeMKV 保存完成消息 + 输出目录\
             文件双校验通过）；makemkvcon {}，已被应用主动终止，剩余 {pending} 个标题未完成。\
             已保存产物已保留（不会列入未完成产物），请播放确认后重试剩余标题",
            abort_cause(abort)
        ),
        hk_stalled: hk.stalled,
    }
}

/// 未完成文件警告（`phase` = 失败/取消/抓取/保存完成 等场景词）。
fn unfinished_files_warning(phase: &str, files: &[PathBuf]) -> String {
    format!(
        "{phase}时输出目录出现了 {} 个未完成文件（未自动删除，请自行检查）：{}",
        files.len(),
        files
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("、")
    )
}

/// R65：新文件按「存在 + 大小 > 0」分成已确认产物与未确认文件。
///
/// 已确认产物 = 本次新出现（或原地覆盖）且文件大小 > 0；0 字节/元数据不可读的文件不算
/// 产物（MakeMKV 尚在写入或写失败）。
fn split_confirmed_files(
    new_files: &[PathBuf],
    now_files: &BTreeMap<PathBuf, OutputFingerprint>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut confirmed = Vec::new();
    let mut unconfirmed = Vec::new();
    for path in new_files {
        let non_empty = now_files
            .get(path)
            .is_some_and(|fingerprint| fingerprint.len > 0);
        if non_empty {
            confirmed.push(path.clone());
        } else {
            unconfirmed.push(path.clone());
        }
    }
    (confirmed, unconfirmed)
}

/// 从 runner 捕获的日志（含 kill 后 drain 的尾部行）兜底解析保存完成消息。
///
/// R65：主判定来自 [`RipMonitor::saved_titles_claim`]（实时事件）；但若保存消息行在进程被
/// 终止前才进入读通道缓冲、未及时交给事件回调，日志里仍会有，用它兜底，避免把已完成
/// 产物误判为失败。
fn saved_titles_claim_from_log(log: &str) -> Option<u32> {
    if log.is_empty() {
        return None;
    }
    let mut parser = RobotParser::new();
    let mut claim: Option<u32> = None;
    for line in log.lines() {
        for event in parser.push_line(line) {
            if let RobotEvent::Msg {
                code,
                flags,
                text,
                params,
                ..
            } = event
            {
                let message = MessageInfo::new(code, flags, text, params);
                claim = max_saved_claim(claim, &message);
            }
        }
    }
    claim
}

/// 合并「实时监控」与「runner 日志兜底」两处保存数（R70 Minor 8）。
///
/// 旧实现用 `.or_else()`：监控早期看到较小保存数（如 `1`）时会**跳过**日志里更大的
/// 汇总值（如 `4`），导致 all 模式误判 Partial。两处都是同一份输出的证据，取最大值。
fn merge_saved_claims(monitor: Option<u32>, log: Option<u32>) -> Option<u32> {
    match (monitor, log) {
        (Some(monitor), Some(log)) => Some(monitor.max(log)),
        (monitor, log) => monitor.or(log),
    }
}

/// R70 Major 4：`all` 模式「保存声明数量 < 目录文件数」时拆分已确认/超声明文件。
///
/// 场景：保存完第 1 个标题（claim=1）后开始写第 2 个标题（非空残缺文件）并停滞被 kill；
/// 旧实现只按「大小 > 0」判定，把 2 个文件都当已完成产物（用户看到 1/4 标题却有 2 个
/// 「已完成产物」）。这里按落盘时间从早到晚取前 `claim` 个（MakeMKV 顺序写盘，先落盘的
/// 更可能已完成），其余作为「未完成」返回；调用方**不自动删除**、只列出并警告用户逐一核验。
///
/// 显式标题模式每个进程只抓 1 个标题，不做截断。
fn split_all_mode_over_claim(
    plan: &RipPlan,
    files: &[PathBuf],
    saved_claim: Option<u32>,
    fingerprints: &BTreeMap<PathBuf, OutputFingerprint>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    if !plan.titles.is_empty() {
        return (files.to_vec(), Vec::new());
    }
    let Some(claim) = saved_claim else {
        return (files.to_vec(), Vec::new());
    };
    let claim = usize::try_from(claim).unwrap_or(usize::MAX);
    if files.len() <= claim {
        return (files.to_vec(), Vec::new());
    }
    let modified = |path: &PathBuf| {
        fingerprints
            .get(path)
            .and_then(|fingerprint| fingerprint.modified)
    };
    let mut ordered = files.to_vec();
    ordered.sort_by(|left, right| {
        modified(left)
            .cmp(&modified(right))
            .then_with(|| left.cmp(right))
    });
    let (saved, over) = ordered.split_at(claim);
    let mut saved = saved.to_vec();
    saved.sort();
    let mut over = over.to_vec();
    over.sort();
    (saved, over)
}

/// R70 Major 4：保存声明数量与目录文件数不一致的警告（明确「未完成/请核验」）。
fn all_mode_claim_mismatch_warning(claim: u32, total_files: usize, over: &[PathBuf]) -> String {
    format!(
        "[MAKEMKV_CLAIM_MISMATCH] MakeMKV 保存完成消息只声明已保存 {claim} 个标题，但输出目录\
         出现了 {total_files} 个非空 .mkv：多出的 {} 个文件可能仍在写入/未完成，已按落盘时间\
         推测归入「未完成产物」（不是「已完成产物」；默认不自动删除），请逐一播放核验：{}",
        over.len(),
        over.iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("、")
    )
}

/// R70 Minor 7：保存消息 + 文件双校验通过但进程以非 0 码退出时的警告。
fn nonzero_exit_after_save_warning(exit_code: Option<i32>, confirmed: usize) -> String {
    format!(
        "[MAKEMKV_EXIT_AFTER_SAVE] makemkvcon 在保存完成后以非 0 退出码 {} 退出（保存完成消息 + \
         输出目录文件双校验通过，已确认 {} 个产物，不影响已保存产物）；如播放异常请重试该标题",
        exit_code.map_or_else(|| "未知".to_string(), |code| code.to_string()),
        confirmed
    )
}

/// 汇总单条 `MSG` 的保存标题数（`MSG:5005`/`MSG:5036` 缺参数按 1 个标题；`MSG:5004` 需 > 0）。
///
/// R70 Blocking 2：`MSG:5005`/`MSG:5036` 的 `%1` 参数为 `"0"` 时表示「0 个标题已保存」，
/// **不能**当作已保存证据（旧实现 `parse().ok().or(Some(1))` 把 `"0"` 解析成 `Some(0)`，
/// 使 `saved_any = is_some()` 为 true，残缺文件被误判为「已完成产物」）；只有参数缺失/
/// 不可解析时才保守按 1 个标题。
fn max_saved_claim(current: Option<u32>, message: &MessageInfo) -> Option<u32> {
    use crate::makemkv::message::{
        MSG_RIP_COMPLETED, MSG_RIP_COPY_COMPLETED, MSG_RIP_TITLES_SAVED,
    };
    let saved = match message.code {
        MSG_RIP_TITLES_SAVED | MSG_RIP_COPY_COMPLETED => {
            // R70 Blocking 2：显式区分「缺失/不可解析」与 `"0"`。
            match message
                .params
                .first()
                .and_then(|param| param.trim().parse::<u32>().ok())
            {
                Some(0) => None,
                Some(saved) => Some(saved),
                None => Some(1),
            }
        }
        MSG_RIP_COMPLETED => message
            .params
            .first()
            .and_then(|param| param.trim().parse::<u32>().ok())
            .filter(|saved| *saved > 0),
        _ => None,
    };
    match (current, saved) {
        (Some(current), Some(saved)) => Some(current.max(saved)),
        (None, saved) => saved,
        (current, None) => current,
    }
}

/// 汇总抓取结果（R65：所有返回路径统一走这里，保证 `ok`/`status` 一致）。
#[allow(clippy::too_many_arguments)]
fn build_outcome(
    plan: &RipPlan,
    started: Instant,
    clock: &dyn Clock,
    status: RipStatus,
    hk: HkSnapshot,
    outputs: Vec<PathBuf>,
    removed_partials: Vec<PathBuf>,
    partial_outputs: Vec<PathBuf>,
    titles_completed: u32,
    pending_titles: Vec<u32>,
    warnings: Vec<String>,
    error: Option<RipFailure>,
    kill_unconfirmed: bool,
) -> RipOutcome {
    // R86 W7：kill 未确认时在结果 warnings 里留稳定标记（前端 warnings 通道可展示；
    // 与 `kill_unconfirmed` 字段同源，保证「结果可见」与「结构可编程判断」一致）。
    let mut warnings = warnings;
    if kill_unconfirmed {
        note_kill_unconfirmed(&mut warnings);
    }
    RipOutcome {
        ok: status.is_success(),
        status,
        outputs,
        removed_partials,
        partial_outputs,
        titles_completed,
        titles_total: plan.title_count(),
        pending_titles,
        warnings,
        error,
        kill_unconfirmed,
        hk,
        elapsed: clock.now().saturating_duration_since(started),
        // R95：逐标题尝试记录与重试轮数由 `run_plan_with_retry` 汇总后填充
        // （直接调用 `run_plan_with` 时为空/0，语义 = 未触发自动重试）。
        title_attempts: Vec::new(),
        retry_rounds_used: 0,
    }
}

/// 构造单个 `mkv` 命令。
///
/// **R64 产品策略**：无论显式标题还是 `all` 模式，都显式追加 `--minlength=<plan.minlength>`
/// （默认 0，与标题列表探测同口径）。旧实现显式标题不传该选项 → MakeMKV 退回默认
/// `--minlength=120`，把用户在标题列表里选中的短标题（如 7s 花絮）按 `MSG:3025` 跳过，
/// 真机表现为 90s 无产物、PRGV 到 100% 后挂死。
///
/// 返回的命令由 [`MakemkvCommand::build`] 保证开关全部在 `mkv` 动词之前。
pub fn build_mkv_command(plan: &RipPlan, title: Option<u32>) -> MakemkvCommand {
    build_mkv_command_with(plan, title, &RipCliOptions::default())
}

/// [`build_mkv_command`] 的 R79 扩展版：应用全局 CLI 开关（`--noscan` 可关闭、
/// `--directio`/`--debug` 等附加开关），所有开关仍在 `mkv` 动词之前。
pub fn build_mkv_command_with(
    plan: &RipPlan,
    title: Option<u32>,
    cli: &RipCliOptions,
) -> MakemkvCommand {
    let mut command = MakemkvCommand::default_program().robot_io();
    if cli.noscan.unwrap_or(true) {
        command = command.noscan();
    }
    command = command
        .cache(cli.cache_mb.unwrap_or(plan.cache_mb))
        // R64：所有模式都带 --minlength（0 = 不跳过任何标题）。
        .minlength(cli.minlength.unwrap_or(plan.minlength));
    for option in &cli.extra_options {
        command = command.option(option.clone());
    }
    let selection = match title {
        Some(id) => TitleSelection::Title(id),
        None => TitleSelection::All,
    };
    command = command.mkv(plan.source.clone(), selection, plan.output_dir.clone());
    command
}

/// 单个 `.mkv` 的指纹（R63 Minor 10：同名覆盖会改变长度/mtime，需据此识别为「本次产物」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutputFingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

/// 扫描输出目录顶层的 `.mkv` 文件（不递归；目录不可读返回空集合）。
///
/// 返回 路径 → (长度, mtime) 指纹；`mtime` 在个别文件系统上不可得时为 `None`（仅靠长度，
/// 仍优于纯路径差集）。
fn scan_outputs(dir: &Path) -> BTreeMap<PathBuf, OutputFingerprint> {
    let mut files = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default();
        if !extension.eq_ignore_ascii_case(OUTPUT_EXTENSION) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        files.insert(
            path,
            OutputFingerprint {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            },
        );
    }
    files
}

fn collect_warnings(target: &mut Vec<String>, messages: &[MessageInfo]) {
    for message in messages {
        if message.severity != MsgSeverity::Warning && !message.is_failure() {
            continue;
        }
        let text = format!(
            "MakeMKV {}（MSG:{}）：{}",
            if message.is_failure() {
                "错误"
            } else {
                "警告"
            },
            message.code,
            message.text
        );
        if !target.contains(&text) {
            target.push(text);
        }
    }
}

// ---------------------------------------------------------------------------
// 监控
// ---------------------------------------------------------------------------

/// 单次 `mkv` 进程的事件监控（robot 事件 → 进度/警告/阶段文本）。
struct RipMonitor {
    title: Option<u32>,
    title_index: u32,
    title_count: u32,
    all_mode: bool,
    stage_text: Option<String>,
    progress: Option<Progress>,
    last_percent: f64,
    /// 上一条已发出的进度文案（R63 Minor 10：阶段文本变化时绕过百分比节流）。
    last_message: Option<String>,
    messages: Vec<MessageInfo>,
    hk_stalled: bool,
    /// R64：当前通用停滞类别（`Some("hk")` / `Some("generic")`；无停滞为 `None`）。
    stall_kind: Option<&'static str>,
    /// R64：当前停滞已静默秒数（无停滞为 `None`）。
    stalled_seconds: Option<u64>,
    warned_codes: BTreeSet<u32>,
}

impl RipMonitor {
    fn observe(&mut self, event: &RobotEvent, _now: Instant, on_signal: &mut dyn FnMut(RipSignal)) {
        match event {
            RobotEvent::Progress {
                current,
                total,
                max,
            } => {
                self.progress = Some(Progress {
                    current: *current,
                    total: *total,
                    max: *max,
                });
                self.emit_progress(on_signal);
            }
            RobotEvent::ProgressStage { text, .. } => {
                if !text.trim().is_empty() {
                    self.stage_text = Some(text.clone());
                }
                if self.progress.is_some() {
                    self.emit_progress(on_signal);
                }
            }
            RobotEvent::Msg {
                code,
                flags,
                text,
                params,
                ..
            } => {
                let message = MessageInfo::new(*code, *flags, text.clone(), params.clone());
                if message.severity == MsgSeverity::Warning && self.warned_codes.insert(*code) {
                    on_signal(RipSignal::Warning {
                        message: format!("MakeMKV 警告（MSG:{code}）：{}", message.text),
                    });
                }
                self.messages.push(message);
            }
            _ => {}
        }
    }

    fn emit_progress(&mut self, on_signal: &mut dyn FnMut(RipSignal)) {
        let Some(progress) = self.progress else {
            return;
        };
        // R86 W4：`title_percent` 夹紧 0..=100（`percent_of` 已夹紧，这里防御其它来源）。
        let title_percent = progress.current_percent().clamp(0.0, 100.0);
        let raw_percent = if self.all_mode {
            progress.total_percent()
        } else {
            let count = f64::from(self.title_count.max(1));
            let done = f64::from(self.title_index);
            ((done + title_percent / 100.0) / count * 100.0).clamp(0.0, 100.0)
        };
        // R86 W4：**整体进度单调不回退**。MakeMKV 在阶段切换（分析→保存→刷盘）或重试时
        // 可能重发更小的 `PRGV.total`，旧实现直接透传 → UI 进度条回跳（如 50% → 1.5%）。
        // 同一进程内取历史最大值；跨进程（多标题）由 `title_index` 加权，不会互相干扰。
        let percent = if self.last_percent < 0.0 {
            raw_percent.clamp(0.0, 100.0)
        } else {
            raw_percent.clamp(0.0, 100.0).max(self.last_percent)
        };
        let message = self
            .stage_text
            .clone()
            .unwrap_or_else(|| default_progress_message(self.title, title_percent));
        // R63 Minor 10：阶段文案变化必须绕过百分比节流（旧实现只看 `< 0.05` 的百分比差，
        // 阶段切换但百分比未变时文案被吞）。
        let percent_changed =
            self.last_percent < 0.0 || (percent - self.last_percent).abs() >= 0.05;
        let stage_changed = self.last_message.as_deref() != Some(message.as_str());
        if !percent_changed && !stage_changed {
            return;
        }
        self.last_percent = percent;
        self.last_message = Some(message.clone());
        on_signal(RipSignal::Progress {
            title: self.title,
            title_index: self.title_index,
            title_count: self.title_count,
            percent,
            title_percent,
            message,
            hk_stalled: self.hk_stalled,
        });
    }

    fn handle_hk_signal(&mut self, signal: HkSignal, on_signal: &mut dyn FnMut(RipSignal)) {
        match signal {
            HkSignal::DownloadStarted => on_signal(RipSignal::Hk {
                stalled: false,
                silent_seconds: None,
                message: "MakeMKV 正在下载最新 HK（在线解密密钥）…".to_string(),
            }),
            HkSignal::DownloadFailed => {
                // R63 Major 5：3339 覆盖了停滞状态，必须同步清除抓取监控里的 hk_stalled，
                // 否则后续 Progress/终态事件仍发 `hkStalled: true`，前端横幅误标停滞。
                self.hk_stalled = false;
                if self.stall_kind == Some("hk") {
                    self.stall_kind = None;
                    self.stalled_seconds = None;
                }
                on_signal(RipSignal::Hk {
                    stalled: false,
                    silent_seconds: None,
                    message:
                        "MakeMKV 报告自动 HK 下载已禁用或失败；通常可继续，但 AACS2/UHD 解密可能受影响"
                            .to_string(),
                })
            }
            HkSignal::Stalled { silent_for } => {
                self.hk_stalled = true;
                self.stall_kind = Some("hk");
                self.stalled_seconds = Some(silent_for.as_secs());
                on_signal(RipSignal::Hk {
                    stalled: true,
                    silent_seconds: Some(silent_for.as_secs()),
                    message: format!(
                        "MakeMKV 在下载 HK 时已 {}s 没有任何进展：可能被网络/代理阻断（应用不会自行修改 hosts/网络设置，请按提示手动排查/workaround）",
                        silent_for.as_secs()
                    ),
                });
            }
            HkSignal::Recovered { silent_for } => {
                self.hk_stalled = false;
                if self.stall_kind == Some("hk") {
                    self.stall_kind = None;
                    self.stalled_seconds = None;
                }
                on_signal(RipSignal::Hk {
                    stalled: false,
                    silent_seconds: Some(silent_for.as_secs()),
                    message: format!(
                        "HK 下载/抓取已恢复输出（此前静默 {}s）",
                        silent_for.as_secs()
                    ),
                });
            }
            // R64：通用停滞（与 HK 无关）横幅/恢复；命令层映射为事件 `stalled` +
            // `stallKind="generic"`（前端显示通用停滞文案，不展示 HK workaround）。
            HkSignal::SilenceStalled { silent_for } => {
                self.stall_kind = Some("generic");
                self.stalled_seconds = Some(silent_for.as_secs());
                on_signal(RipSignal::Stall {
                    stalled: true,
                    silent_seconds: silent_for.as_secs(),
                    message: format!(
                        "MakeMKV 已 {}s 没有任何输出（进程仍在运行）：可能卡在光驱读取/内核驱动或网络等待；继续停滞将被自动终止（可随时取消）",
                        silent_for.as_secs()
                    ),
                });
            }
            HkSignal::SilenceRecovered { silent_for } => {
                if self.stall_kind == Some("generic") {
                    self.stall_kind = None;
                    self.stalled_seconds = None;
                }
                on_signal(RipSignal::Stall {
                    stalled: false,
                    silent_seconds: silent_for.as_secs(),
                    message: format!("MakeMKV 已恢复输出（此前静默 {}s）", silent_for.as_secs()),
                });
            }
        }
    }

    /// R65：MakeMKV 保存完成消息声称的已保存标题数（`MSG:5005`/`MSG:5036`/`MSG:5004`
    /// 取最大值；无保存完成消息为 `None`）。与输出目录文件（存在 + 大小 > 0）一起做产物
    /// 双校验；保存数覆盖本次请求标题数时即使进程随后被 kill 也判成功。
    fn saved_titles_claim(&self) -> Option<u32> {
        self.messages.iter().fold(None, max_saved_claim)
    }

    fn saw_disc_open_failed(&self) -> bool {
        self.messages.iter().any(MessageInfo::is_disc_open_failure)
    }

    /// 失败原因文本：优先 MakeMKV 失败消息，其次阶段文本，最后退出码。
    fn failure_text(&self, exit_code: Option<i32>) -> String {
        if let Some(message) = self
            .messages
            .iter()
            .find(|message| message.severity == MsgSeverity::Fatal)
            .or_else(|| self.messages.iter().find(|message| message.is_failure()))
        {
            return format!("MakeMKV 错误（MSG:{}）：{}", message.code, message.text);
        }
        if let Some(stage) = &self.stage_text {
            return format!("MakeMKV 未生成产物（最后阶段：{stage}）");
        }
        match exit_code {
            Some(code) => format!("makemkvcon 退出码 {code}，且未生成任何 .mkv 产物"),
            None => "makemkvcon 未生成任何 .mkv 产物".to_string(),
        }
    }
}

fn default_progress_message(title: Option<u32>, title_percent: f64) -> String {
    match title {
        Some(id) => format!("正在抓取标题 #{id}（{title_percent:.0}%）"),
        None => format!("正在抓取全部标题（{title_percent:.0}%）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makemkv::fake_runner::{FakeScript, FakeSpawner, VirtualClock, lines, secs};
    use std::sync::Arc;

    fn plan(titles: Vec<u32>, output_dir: &Path) -> RipPlan {
        RipPlan {
            source: DiscSource::disc(0),
            titles,
            output_dir: output_dir.to_path_buf(),
            media_kind: MediaKind::BluRay,
            cache_mb: 128,
            minlength: 0,
            all_title_count: None,
            limits: RunLimits::rip_defaults(),
            clean_partial: false,
            generate_sha256_manifest: true,
        }
    }

    fn script_ok(file: PathBuf) -> FakeScript {
        FakeScript::new()
            .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
            .line(secs(1), lines::prgc(5014, 0, "正在保存标题"))
            .line(secs(1), lines::prgv(0, 0, 65535))
            .line(secs(2), lines::prgv(32768, 32768, 65535))
            .line(secs(3), lines::prgv(65535, 65535, 65535))
            .line(secs(3), lines::msg(5005, 0, &["1"], "1 个标题已保存"))
            .exit_with_files(0, vec![file])
    }

    fn temp_dir(name: &str) -> crate::makemkv::fake_runner::TempDir {
        crate::makemkv::fake_runner::TempDir::new(name)
    }

    #[test]
    fn single_title_success_reports_progress_outputs_and_finish() {
        let dir = temp_dir("bdrip-single");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(clock.clone(), vec![script_ok(output.clone())]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.outputs, vec![output.clone()]);
        assert_eq!(outcome.titles_completed, 1);
        assert_eq!(outcome.titles_total, 1);
        assert!(outcome.error.is_none());
        assert!(outcome.elapsed >= secs(3));

        assert!(matches!(
            signals.first(),
            Some(RipSignal::TitleStarted {
                title: Some(0),
                title_index: 0,
                title_count: 1,
            })
        ));
        assert!(signals.iter().any(|signal| matches!(
            signal,
            RipSignal::Progress { percent, title_percent, .. }
                if (*percent - 100.0).abs() < 0.01 && (*title_percent - 100.0).abs() < 0.01
        )));
        assert!(signals.iter().any(|signal| matches!(
            signal,
            RipSignal::TitleFinished { title: Some(0), outputs, .. }
                if outputs == &vec![output.clone()]
        )));
        // 无 HK 消息 → 不应有 HK 信号。
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::Hk { .. }))
        );
        // 命令使用 disc:0 + 显式 title id + 输出目录；R64：开关全部在 mkv 之前，
        // 且显式标题也必须带 --minlength=0（否则 MakeMKV 默认 120s 跳过短标题）。
        let commands = spawner.spawned_commands();
        assert_eq!(commands.len(), 1);
        let args = commands[0].build();
        assert!(
            args.iter().any(|arg| arg == "--minlength=0"),
            "显式标题抓取必须带 --minlength=0：{args:?}"
        );
        let verb = args
            .iter()
            .position(|arg| arg == "mkv")
            .expect("必须包含 mkv 动词");
        assert!(
            args.iter()
                .position(|arg| arg == "--minlength=0")
                .is_some_and(|index| index < verb),
            "所有开关必须在 mkv 之前：{args:?}"
        );
        assert_eq!(
            &args[args.len() - 3..],
            &["disc:0", "0", dir.path().to_str().unwrap()]
        );
    }

    #[test]
    fn exit_zero_with_error_message_and_nonempty_file_is_not_success() {
        // R128 回归：MakeMKV 退出码 0 + 目录出现非空 .mkv，但明确报告保存失败（MSG:5003）
        // 且没有保存完成消息 → 旧实现判 Success（静默）；现在必须 Failed，并给出稳定错误码。
        let dir = temp_dir("bdrip-silent-failure");
        let output = dir.path().join("title_t00.mkv");
        let script = FakeScript::new()
            .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
            .line(secs(1), lines::msg(5003, 0, &[], "保存标题失败：磁盘写入错误"))
            .exit_with_files(0, vec![output.clone()]);
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(!outcome.ok, "{outcome:?}");
        assert_eq!(outcome.status, RipStatus::Failed, "{outcome:?}");
        assert!(outcome.outputs.is_empty(), "错误消息 + 无保存消息不得计成功产物");
        assert!(
            outcome.partial_outputs.iter().any(|path| path == &output),
            "非空残文件必须进入未完成清单（不静默删除/不伪装成功）：{outcome:?}"
        );
        let error = outcome.error.expect("必须有失败信息");
        assert_eq!(error.code, "MAKEMKV_FAILED_MESSAGE", "{error:?}");
        assert!(
            error.message.contains("退出码为 0") && error.message.contains("按失败处理"),
            "失败原因必须说明退出 0/非空文件但实际失败：{}",
            error.message
        );
        // 不得发送 TitleFinished（该标题未成功）。
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::TitleFinished { .. })),
            "失败标题不得发 TitleFinished"
        );
    }

    #[test]
    fn explicit_titles_run_one_process_each_with_weighted_overall_progress() {
        let dir = temp_dir("bdrip-multi");
        let first = dir.path().join("title_t00.mkv");
        let second = dir.path().join("title_t01.mkv");
        let clock = Arc::new(VirtualClock::new());
        let second_script = FakeScript::new()
            .line(secs(0), lines::prgv(32768, 0, 65535))
            .line(secs(1), lines::prgv(65535, 0, 65535))
            .exit_with_files(0, vec![second.clone()]);
        let spawner =
            FakeSpawner::new(clock.clone(), vec![script_ok(first.clone()), second_script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![0, 1], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.outputs, vec![first, second]);
        assert_eq!(outcome.titles_completed, 2);
        assert_eq!(outcome.titles_total, 2);
        // 第二个标题 50% 时整体应为 (1 + 0.5)/2 = 75%。
        assert!(
            signals.iter().any(|signal| matches!(
                signal,
                RipSignal::Progress { percent, title_index: 1, .. } if (*percent - 75.0).abs() < 0.6
            )),
            "缺少 75% 整体进度：{signals:?}"
        );
        let commands = spawner.spawned_commands();
        assert_eq!(commands.len(), 2);
        assert!(commands[0].build().iter().any(|arg| arg == "0"));
        assert!(commands[1].build().iter().any(|arg| arg == "1"));
    }

    #[test]
    fn all_mode_is_single_process_and_uses_total_progress() {
        let dir = temp_dir("bdrip-all");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::prgv(1000, 2500, 10000))
            .exit_with_files(0, vec![output]);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let mut all_plan = plan(Vec::new(), dir.path());
        all_plan.all_title_count = Some(4);
        let outcome = run_plan(
            &all_plan,
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(outcome.ok);
        assert_eq!(outcome.titles_total, 4);
        let commands = spawner.spawned_commands();
        assert_eq!(commands.len(), 1);
        let args = commands[0].build();
        assert!(args.iter().any(|arg| arg == "all"));
        // all 模式带 --minlength。
        assert!(args.iter().any(|arg| arg == "--minlength=0"));
        // 总体进度 = total/max = 25%。
        assert!(signals.iter().any(|signal| matches!(
            signal,
            RipSignal::Progress { percent, title_index: 0, .. } if (*percent - 25.0).abs() < 0.6
        )));
    }

    #[test]
    fn generic_stall_after_100_percent_emits_stall_banner_and_fails_makemkv_stalled() {
        // R64 真机回归：PRGV 到 100% 后进程不退出（无任何新输出）。
        // 35s → 通用停滞横幅；120s（hkFailTimeout）→ 主动 kill → [MAKEMKV_STALLED]。
        let dir = temp_dir("bdrip-generic-stall");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(1), lines::prgv(65535, 65535, 65535))
            .hang();
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let mut stalled_plan = plan(vec![1], dir.path());
        stalled_plan.limits = RunLimits::rip_defaults();
        let outcome = run_plan(
            &stalled_plan,
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(!outcome.ok);
        let error = outcome.error.expect("应失败");
        assert_eq!(error.code, "MAKEMKV_STALLED", "{error:?}");
        // R70 Minor 8：文案必须区分「连续无输出时长」与「本次运行总耗时」。
        assert!(
            error.message.contains("已连续 120s"),
            "静默时长必须是真实静默（120s）而不是总耗时：{}",
            error.message
        );
        assert!(
            error.message.contains("本次运行总耗时 121s"),
            "总耗时另行如实给出：{}",
            error.message
        );
        assert!(!error.hk_stalled, "无 3338 → 不得标 HK 停滞");
        assert!(
            outcome.elapsed >= secs(120),
            "必须在 hkFailTimeout（120s）到点主动失败：{:?}",
            outcome.elapsed
        );
        // 通用停滞横幅（stalled=true + 非 HK 文案）。
        let banner = signals
            .iter()
            .find_map(|signal| match signal {
                RipSignal::Stall {
                    stalled: true,
                    silent_seconds,
                    message,
                } => Some((*silent_seconds, message)),
                _ => None,
            })
            .expect("必须发出通用停滞横幅信号");
        assert_eq!(banner.0, 35);
        assert!(
            !banner.1.contains("hosts"),
            "通用停滞不得给 HK workaround：{}",
            banner.1
        );
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::Hk { .. })),
            "无 3338 时不得发 HK 信号：{signals:?}"
        );
        assert_eq!(spawner.kill_calls(), 1, "到点必须主动 kill");
    }

    #[test]
    fn saved_message_without_output_file_maps_to_no_output_with_explanation() {
        // R64 双校验矛盾：MakeMKV 声称已保存（MSG:5005），但输出目录没有新 .mkv。
        let dir = temp_dir("bdrip-saved-no-file");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::msg(5005, 0, &["1"], "1 个标题已保存"))
            .exit(0);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![1], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        let error = outcome.error.expect("应失败");
        assert_eq!(error.code, "MAKEMKV_NO_OUTPUT");
        assert!(
            error.message.contains("未发现新的 .mkv"),
            "必须如实说明双校验矛盾：{}",
            error.message
        );
    }

    #[test]
    fn output_file_without_saved_message_succeeds_with_warning() {
        // R64 双校验矛盾（非致命）：目录有产物，但 MakeMKV 没有 5005/5036 完成消息。
        let dir = temp_dir("bdrip-file-no-msg");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::prgv(65535, 65535, 65535))
            .exit_with_files(0, vec![output.clone()]);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.outputs, vec![output]);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("未报告保存完成消息")),
            "缺完成消息必须给警告：{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn msg_5004_with_saved_count_also_confirms_products() {
        // R64 双校验：MSG:5004「%1 titles saved」保存数 > 0 也视为保存确认（无额外警告）。
        let dir = temp_dir("bdrip-5004-saved");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::prgv(65535, 65535, 65535))
            .line(
                secs(1),
                lines::msg(5004, 0, &["1", "0"], "1 titles saved, 0 failed"),
            )
            .exit_with_files(0, vec![output.clone()]);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.outputs, vec![output]);
        assert!(
            !outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("未报告保存完成消息")),
            "5004 保存数>0 不得误报缺完成消息：{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn hk_stall_emits_banner_signal_live_and_fails_with_hk_unavailable() {
        let dir = temp_dir("bdrip-hk-stall");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::hk_download_started())
            .hang();
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let mut stalled_plan = plan(vec![0], dir.path());
        stalled_plan.limits.hk_stall_after = secs(35);
        stalled_plan.limits.hk_abort_after = Some(secs(120));
        let outcome = run_plan(
            &stalled_plan,
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(!outcome.ok);
        let error = outcome.error.expect("应失败");
        assert_eq!(error.code, "MAKEMKV_HK_UNAVAILABLE");
        assert!(error.hk_stalled);
        assert!(outcome.hk.stalled || outcome.hk.stall_seen);
        assert!(outcome.elapsed >= secs(120), "硬超时应发生在 120s 后");
        // 前端横幅信号：stalled=true + 明确提示 + 手动指引（不改 hosts）。
        let banner = signals
            .iter()
            .find_map(|signal| match signal {
                RipSignal::Hk {
                    stalled: true,
                    silent_seconds,
                    message,
                } => Some((silent_seconds, message)),
                _ => None,
            })
            .expect("必须发出 stalled 信号");
        assert_eq!(*banner.0, Some(35));
        assert!(banner.1.contains("不会自行修改 hosts"), "{}", banner.1);
        // 失败说明里包含 HK 指引文案（命令层可再附 DTO guidance）。
        assert!(error.message.contains("hosts"));
    }

    #[test]
    fn hk_failure_message_does_not_abort_and_rip_can_succeed() {
        let dir = temp_dir("bdrip-hk-failed");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::hk_download_started())
            .line(secs(1), lines::hk_download_failed())
            .line(secs(2), lines::prgv(65535, 65535, 65535))
            .exit_with_files(0, vec![output]);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert!(outcome.hk.attempted);
        assert!(outcome.hk.failed);
        assert!(!outcome.hk.stalled);
        assert!(signals.iter().any(|signal| matches!(
            signal,
            RipSignal::Hk { stalled: false, message, .. } if message.contains("已禁用或失败")
        )));
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::Hk { stalled: true, .. }))
        );
    }

    #[test]
    fn cancel_before_start_returns_cancelled_without_outputs() {
        let dir = temp_dir("bdrip-cancel");
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(clock.clone(), vec![script_ok(dir.path().join("x.mkv"))]);
        let cancel = CancelFlag::new();
        cancel.cancel();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(!outcome.ok);
        let error = outcome.error.expect("应失败");
        assert_eq!(error.code, "MAKEMKV_CANCELLED");
        assert!(error.is_cancelled());
        assert!(outcome.outputs.is_empty());
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::TitleFinished { .. })),
            "取消后不应有完成信号"
        );
    }

    #[test]
    fn disc_open_failure_maps_to_open_failed_with_makemkv_text() {
        let dir = temp_dir("bdrip-open-failed");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::msg(5010, 0, &[], "打开光盘失败"))
            .exit(1);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        let error = outcome.error.expect("应失败");
        assert_eq!(error.code, "MAKEMKV_OPEN_FAILED");
        assert!(error.message.contains("打开光盘失败"), "{}", error.message);
    }

    #[test]
    fn exit_zero_without_output_maps_to_no_output() {
        let dir = temp_dir("bdrip-no-output");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(
                secs(0),
                lines::msg(5004, 0, &["0", "0"], "0 titles saved, 0 failed"),
            )
            .exit(0);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![2], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        let error = outcome.error.expect("应失败");
        assert_eq!(error.code, "MAKEMKV_NO_OUTPUT");
        assert!(error.message.contains("#2"), "{}", error.message);
    }

    #[test]
    fn spawn_failure_maps_to_spawn_failed() {
        let dir = temp_dir("bdrip-spawn-fail");
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::failing(clock.clone(), "模拟 spawn 失败");
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        let error = outcome.error.expect("应失败");
        assert_eq!(error.code, "MAKEMKV_SPAWN_FAILED");
        assert!(error.message.contains("模拟 spawn 失败"));
    }

    #[test]
    fn clean_partial_removes_new_files_on_failure_and_never_touches_old_files() {
        let dir = temp_dir("bdrip-clean-partial");
        let old = dir.path().join("existing_old.mkv");
        std::fs::write(&old, b"old").unwrap();
        let partial = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::msg(2003, 0, &[], "读错误"))
            .exit_with_files(1, vec![partial.clone()]);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut clean_plan = plan(vec![0], dir.path());
        clean_plan.clean_partial = true;
        let outcome = run_plan(&clean_plan, &spawner, clock.as_ref(), &cancel, &mut |_| {});
        assert!(!outcome.ok);
        assert_eq!(outcome.error.expect("应失败").code, "MAKEMKV_EXIT_FAILED");
        assert_eq!(outcome.removed_partials, vec![partial.clone()]);
        assert!(!partial.exists(), "未完成产物应被删除");
        assert!(old.exists(), "已存在的旧文件绝不删除");
        assert!(outcome.outputs.is_empty());
        assert!(outcome.partial_outputs.is_empty());
    }

    #[test]
    fn clean_partial_disabled_keeps_partial_and_reports_it() {
        let dir = temp_dir("bdrip-keep-partial");
        let partial = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::msg(2003, 0, &[], "读错误"))
            .exit_with_files(1, vec![partial.clone()]);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        assert!(!outcome.ok);
        assert_eq!(outcome.partial_outputs, vec![partial.clone()]);
        assert!(partial.exists());
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("未完成文件"))
        );
    }

    #[test]
    fn all_mode_counts_actual_outputs_and_reports_full_progress() {
        // R63 Major 6：all 模式只跑 1 个进程，完成数必须按实际新增产物累计（不是 +1）。
        let dir = temp_dir("bdrip-all-count");
        let outputs = vec![
            dir.path().join("title_t00.mkv"),
            dir.path().join("title_t01.mkv"),
            dir.path().join("title_t02.mkv"),
        ];
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::prgv(65535, 65535, 65535))
            .exit_with_files(0, outputs.clone());
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let mut all_plan = plan(Vec::new(), dir.path());
        all_plan.all_title_count = Some(4);
        let outcome = run_plan(
            &all_plan,
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.titles_completed, 3, "按实际新增产物数累计");
        assert_eq!(outcome.titles_total, 4);
        assert_eq!(outcome.outputs.len(), 3);
        let finished = signals
            .iter()
            .find_map(|signal| match signal {
                RipSignal::TitleFinished {
                    title: None,
                    outputs,
                    ..
                } => Some(outputs.clone()),
                _ => None,
            })
            .expect("all 模式必须发 TitleFinished(title=None)");
        assert_eq!(finished.len(), 3);
    }

    #[test]
    fn overwritten_same_name_output_counts_as_this_runs_product() {
        // R63 Minor 10：输出目录已有同名 .mkv 且被原地覆盖时，路径差集为空——旧实现会
        // 误报 `[MAKEMKV_NO_OUTPUT]`；按 (len, mtime) 指纹应识别为本次成功产物。
        let dir = temp_dir("bdrip-overwrite");
        let output = dir.write("title_t00.mkv", b"old partial");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new().exit_with_files(0, vec![output.clone()]);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        assert!(
            outcome.ok,
            "同名覆盖必须算成功而不是 NO_OUTPUT：{outcome:?}"
        );
        assert_eq!(outcome.outputs, vec![output]);
        assert_eq!(outcome.titles_completed, 1);
    }

    #[test]
    fn stage_text_change_bypasses_percent_throttle() {
        // R63 Minor 10：百分比未变但阶段文本变化时，进度事件不得被 `< 0.05` 节流吞掉。
        let dir = temp_dir("bdrip-stage-text");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::prgc(5014, 0, "阶段 A"))
            .line(secs(1), lines::prgv(1000, 0, 10000))
            .line(secs(2), lines::prgc(5014, 0, "阶段 B"))
            .line(secs(3), lines::prgc(5014, 0, "阶段 C"))
            .exit_with_files(0, vec![output]);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(outcome.ok, "{outcome:?}");
        let messages = signals
            .iter()
            .filter_map(|signal| match signal {
                RipSignal::Progress { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            messages.iter().any(|message| message == "阶段 A"),
            "{messages:?}"
        );
        assert!(
            messages.iter().any(|message| message == "阶段 B"),
            "阶段文本切换必须发出新事件：{messages:?}"
        );
    }

    #[test]
    fn hk_failure_signal_clears_stall_flag_for_later_progress() {
        // R63 Major 5：停滞横幅之后收到 3339，后续 Progress/终态不得再标 hk_stalled。
        let dir = temp_dir("bdrip-hk-3339-reset");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::hk_download_started())
            .line(secs(4), lines::hk_download_failed())
            .line(secs(5), lines::prgv(65535, 65535, 65535))
            .exit_with_files(0, vec![output]);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let mut hk_plan = plan(vec![0], dir.path());
        hk_plan.limits.hk_stall_after = secs(1);
        hk_plan.limits.hk_abort_after = Some(secs(120));
        let outcome = run_plan(&hk_plan, &spawner, clock.as_ref(), &cancel, &mut |signal| {
            signals.push(signal)
        });
        assert!(outcome.ok, "{outcome:?}");
        assert!(outcome.hk.failed);
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::Hk { stalled: true, .. })),
            "停滞横幅应实时发出：{signals:?}"
        );
        assert!(
            signals.iter().any(|signal| matches!(
                signal,
                RipSignal::Hk {
                    stalled: false,
                    message,
                    ..
                } if message.contains("已禁用或失败")
            )),
            "3339 必须发出失败/禁用信号：{signals:?}"
        );
        assert!(
            !signals.iter().any(|signal| matches!(
                signal,
                RipSignal::Progress {
                    hk_stalled: true,
                    ..
                }
            )),
            "3339 之后的进度事件不得再标 HK 停滞：{signals:?}"
        );
    }

    #[test]
    fn build_mkv_command_defaults_are_product_policy() {
        let command = build_mkv_command(&plan(vec![3], Path::new(r"D:\Rips")), Some(3));
        let args = command.build();
        // R64 真机修正：开关全部在 `mkv` 之前，且显式标题也带 --minlength=0。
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
                "mkv",
                "disc:0",
                "3",
                r"D:\Rips",
            ],
            "必须是 makemkvcon <options...> mkv <source> <title> <dir>（真机唯一可用形态）"
        );

        let all = build_mkv_command(&plan(Vec::new(), Path::new(r"D:\Rips")), None);
        let args = all.build();
        assert!(args.iter().any(|arg| arg == "all"));
        assert!(args.iter().any(|arg| arg == "--minlength=0"));
        assert!(
            args.iter().position(|arg| arg == "--minlength=0")
                < args.iter().position(|arg| arg == "mkv"),
            "all 模式的开关同样必须在 mkv 之前：{args:?}"
        );

        // 标题列表探测用的 --minlength 与抓取同口径（默认 0）：计划里传什么就输出什么。
        let mut short = plan(vec![7], Path::new(r"D:\Rips"));
        short.minlength = 0;
        let args = build_mkv_command(&short, Some(7)).build();
        assert!(args.contains(&"--minlength=0".to_string()), "{args:?}");
    }

    // ─── R65：保存完成消息为主的结果归类（真机最终冒烟回归）─────────────────────

    /// 构造「已保存完成消息 + 文件已落盘，然后进程挂起不退出」的 fake 脚本。
    fn script_saved_then_hang(output: PathBuf, saved_msg: String) -> FakeScript {
        FakeScript::new()
            .line(secs(0), saved_msg)
            .write_at(secs(1), vec![output])
            .line(secs(2), lines::prgv(65535, 65535, 65535))
            .hang()
    }

    #[test]
    fn saved_message_then_hang_is_success_with_terminated_after_save_warning() {
        // R65 真机回归（2026-11-28 20:50，UHD 盘 F:）：7s 标题已完整写出
        // `title_t01.mkv` 4,223,787 B 并输出 MSG:5005；makemkvcon 之后不再输出、不退出，
        // 停滞 watchdog 在 hkFailTimeout（120s）主动 kill。旧实现把「被 kill」直接判失败，
        // 并把已完成文件列进「未完成产物」；R65 必须判 Success + warning。
        let dir = temp_dir("bdrip-r65-saved-hang");
        let output = dir.path().join("title_t01.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = script_saved_then_hang(
            output.clone(),
            lines::msg(5005, 0, &["1"], "1 个标题已保存"),
        );
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![1], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.status, RipStatus::Success);
        assert!(outcome.status.is_success());
        assert_eq!(outcome.outputs, vec![output.clone()]);
        assert!(
            outcome.partial_outputs.is_empty(),
            "已保存文件绝不能列入「未完成产物」：{:?}",
            outcome.partial_outputs
        );
        assert_eq!(outcome.titles_completed, 1);
        assert_eq!(outcome.titles_total, 1);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("[MAKEMKV_TERMINATED_AFTER_SAVE]")),
            "保存完成后被 kill 必须带 [MAKEMKV_TERMINATED_AFTER_SAVE] 警告：{:?}",
            outcome.warnings
        );
        assert!(
            !outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("未完成文件")),
            "没有未完成文件时不得出现未完成警告：{:?}",
            outcome.warnings
        );
        assert_eq!(
            spawner.kill_calls(),
            1,
            "停滞到 hkFailTimeout 必须主动 kill"
        );
        assert!(outcome.elapsed >= secs(120), "{:?}", outcome.elapsed);
        // 已保存标题必须发 TitleFinished（前端可显示该标题完成）。
        assert!(signals.iter().any(|signal| matches!(
            signal,
            RipSignal::TitleFinished { outputs, .. } if outputs == &vec![output.clone()]
        )));
        // 终态不是失败：不能有 abort 失败码。
        assert!(
            !outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("MAKEMKV_STALLED"))
        );
    }

    #[test]
    fn msg_5036_then_hang_is_success() {
        // `MSG:5036`（复制完成，N 个标题已保存）同样覆盖全部请求标题 → Success。
        let dir = temp_dir("bdrip-r65-5036-hang");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = script_saved_then_hang(
            output.clone(),
            lines::msg(5036, 0, &["1"], "复制完成。1 个标题已保存。"),
        );
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.status, RipStatus::Success);
        assert_eq!(outcome.outputs, vec![output]);
        assert!(outcome.partial_outputs.is_empty());
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("[MAKEMKV_TERMINATED_AFTER_SAVE]"))
        );
    }

    #[test]
    fn msg_5004_saved_then_hang_is_success() {
        // `MSG:5004` 的保存数 > 0 也是保存完成证据（R64 双校验口径延续）。
        let dir = temp_dir("bdrip-r65-5004-hang");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = script_saved_then_hang(
            output.clone(),
            lines::msg(5004, 0, &["1", "0"], "1 titles saved, 0 failed"),
        );
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.status, RipStatus::Success);
        assert_eq!(outcome.outputs, vec![output]);
    }

    #[test]
    fn partial_saved_then_kill_is_partial_and_keeps_saved_out_of_unfinished() {
        // R65 需求 2：部分标题保存完成 → Partial；已完成产物归入 outputs，
        // **已保存文件绝不列入 partial_outputs**。
        let dir = temp_dir("bdrip-r65-partial-all");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = script_saved_then_hang(
            output.clone(),
            lines::msg(5036, 0, &["1"], "复制完成。1 个标题已保存。"),
        );
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let mut all_plan = plan(Vec::new(), dir.path());
        all_plan.all_title_count = Some(4);
        let outcome = run_plan(
            &all_plan,
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(!outcome.ok, "{outcome:?}");
        assert_eq!(outcome.status, RipStatus::Partial);
        assert_eq!(outcome.outputs, vec![output.clone()]);
        assert!(
            outcome.partial_outputs.is_empty(),
            "已保存文件不得列入未完成：{:?}",
            outcome.partial_outputs
        );
        assert_eq!(outcome.titles_completed, 1);
        assert_eq!(outcome.titles_total, 4);
        assert!(outcome.pending_titles.is_empty(), "all 模式无显式标题 id");
        let error = outcome.error.expect("Partial 必须带原因");
        assert_eq!(error.code, "MAKEMKV_PARTIAL", "{error:?}");
        assert!(
            error.message.contains("1/4"),
            "必须明确已完成/未完成数量：{}",
            error.message
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("[MAKEMKV_PARTIAL_SAVED]")),
            "{:?}",
            outcome.warnings
        );
        assert!(signals.iter().any(|signal| matches!(
            signal,
            RipSignal::TitleFinished { outputs, .. } if outputs == &vec![output.clone()]
        )));
        assert_eq!(spawner.kill_calls(), 1);
    }

    #[test]
    fn partial_saved_explicit_multi_title_reports_pending_titles() {
        // 显式 2 个标题：第 1 个已保存完成后进程停滞被 kill → Partial，
        // pendingTitles = [#1]（第 2 个标题未抓取）。
        let dir = temp_dir("bdrip-r65-partial-explicit");
        let first = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script =
            script_saved_then_hang(first.clone(), lines::msg(5005, 0, &["1"], "1 个标题已保存"));
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0, 1], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, RipStatus::Partial, "{outcome:?}");
        assert_eq!(outcome.outputs, vec![first]);
        assert!(outcome.partial_outputs.is_empty());
        assert_eq!(outcome.titles_completed, 1);
        assert_eq!(outcome.titles_total, 2);
        assert_eq!(outcome.pending_titles, vec![1]);
        assert_eq!(outcome.error.expect("应带原因").code, "MAKEMKV_PARTIAL");
        assert_eq!(
            spawner.spawned_commands().len(),
            1,
            "进程已被 kill，后续标题不得继续 spawn"
        );
    }

    #[test]
    fn no_saved_message_then_stall_is_failed_and_lists_files_as_unfinished() {
        // R65 需求 3：没有保存完成消息 → 维持失败；本次新文件只能算未完成（partial_outputs）。
        let dir = temp_dir("bdrip-r65-no-save");
        let unfinished = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .write_at(secs(1), vec![unfinished.clone()])
            .line(secs(2), lines::prgv(65535, 65535, 65535))
            .hang();
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert!(!outcome.ok, "{outcome:?}");
        assert_eq!(outcome.status, RipStatus::Failed);
        assert!(outcome.outputs.is_empty());
        assert_eq!(outcome.partial_outputs, vec![unfinished.clone()]);
        assert!(unfinished.exists(), "默认（cleanPartial=false）不得删除");
        let error = outcome.error.expect("失败必须有错误");
        assert_eq!(error.code, "MAKEMKV_STALLED", "{error:?}");
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("未完成文件")),
            "{:?}",
            outcome.warnings
        );
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::TitleFinished { .. })),
            "没有保存完成证据不得发标题完成信号"
        );
    }

    #[test]
    fn saved_claim_without_file_after_kill_maps_to_no_output() {
        // R65：保存消息声称已保存，但文件不存在（文件存在+大小校验失败）→ 维持失败，
        // 且在错误里如实说明双校验矛盾。
        let dir = temp_dir("bdrip-r65-claim-no-file");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::msg(5005, 0, &["1"], "1 个标题已保存"))
            .line(secs(2), lines::prgv(65535, 65535, 65535))
            .hang();
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, RipStatus::Failed, "{outcome:?}");
        let error = outcome.error.expect("失败必须有错误");
        assert_eq!(error.code, "MAKEMKV_NO_OUTPUT", "{error:?}");
        assert!(
            error.message.contains("未发现新的 .mkv"),
            "必须如实说明双校验矛盾：{}",
            error.message
        );
    }

    #[test]
    fn clean_partial_never_deletes_saved_output_after_kill() {
        // R65：cleanPartial 只清理未完成文件；已保存完成（保存消息+文件双校验）的产物绝不删除。
        let dir = temp_dir("bdrip-r65-clean-saved");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = script_saved_then_hang(
            output.clone(),
            lines::msg(5005, 0, &["1"], "1 个标题已保存"),
        );
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut clean_plan = plan(vec![0], dir.path());
        clean_plan.clean_partial = true;
        let outcome = run_plan(&clean_plan, &spawner, clock.as_ref(), &cancel, &mut |_| {});
        assert_eq!(outcome.status, RipStatus::Success, "{outcome:?}");
        assert!(output.exists(), "已保存完成产物不得被 cleanPartial 删除");
        assert_eq!(outcome.outputs, vec![output]);
        assert!(outcome.removed_partials.is_empty());
    }

    #[test]
    fn normal_exit_with_saved_message_is_success_regression() {
        // R65 需求 6d：保存消息 + 文件存在 + 进程**正常退出** → Success（无 TERMINATED 警告）。
        let dir = temp_dir("bdrip-r65-normal-exit");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(clock.clone(), vec![script_ok(output.clone())]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, RipStatus::Success, "{outcome:?}");
        assert!(outcome.ok);
        assert_eq!(outcome.outputs, vec![output]);
        assert_eq!(outcome.titles_completed, 1);
        assert!(
            !outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("[MAKEMKV_TERMINATED_AFTER_SAVE]")),
            "正常退出不得出现终止警告：{:?}",
            outcome.warnings
        );
    }

    // ─── R70：最终复审修复回归（Blocking 1/2、Major 4、Minor 7/8）──────────────

    #[test]
    fn buffered_saved_message_drained_after_kill_still_confirms_success() {
        // R70 Blocking 1（端到端）：kill 时保存完成消息还在读通道缓冲里、未被事件回调看到
        // （监控 claim=None）→ 必须靠 `run.log` 兜底解析出 claim；旧实现 kill 后 drain 因
        // reaped 立即 Eof 丢行，日志兜底失效 → 已保存文件被误判失败。
        let dir = temp_dir("bdrip-r70-drain-saved");
        let output = dir.path().join("title_t01.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::prgv(1000, 0, 65535))
            .write_at(secs(1), vec![output.clone()])
            // 两条同处 2s：第一条在整体超时前被消费，第二条（保存完成消息）留在缓冲里。
            .line(secs(2), lines::prgv(65535, 65535, 65535))
            .line(secs(2), lines::msg(5005, 0, &["1"], "1 个标题已保存"))
            .hang();
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut limited = plan(vec![1], dir.path());
        limited.limits.overall_timeout = Some(secs(2));
        let outcome = run_plan(&limited, &spawner, clock.as_ref(), &cancel, &mut |_| {});
        assert_eq!(
            outcome.status,
            RipStatus::Success,
            "kill 后 drain 的 MSG:5005 必须能确认已保存产物：{outcome:?}"
        );
        assert_eq!(outcome.outputs, vec![output]);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("[MAKEMKV_TERMINATED_AFTER_SAVE]")),
            "{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn saved_message_with_zero_count_is_not_saved_evidence() {
        // R70 Blocking 2：`MSG:5005` 参数为 `"0"` = 「0 个标题已保存」，绝不能当作保存证据。
        // 叠加非空残缺文件 + 停滞被 kill 时必须判 Failed，并把文件归入未完成产物。
        let dir = temp_dir("bdrip-r70-zero-claim");
        let unfinished = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::msg(5005, 0, &["0"], "0 个标题已保存"))
            .write_at(secs(1), vec![unfinished.clone()])
            .line(secs(2), lines::prgv(65535, 65535, 65535))
            .hang();
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert_eq!(outcome.status, RipStatus::Failed, "{outcome:?}");
        assert!(outcome.outputs.is_empty(), "claim=0 时不得归入已完成产物");
        assert_eq!(outcome.partial_outputs, vec![unfinished.clone()]);
        assert!(
            unfinished.exists(),
            "默认 cleanPartial=false 不得删除未完成文件"
        );
        let error = outcome.error.expect("应失败");
        assert_eq!(error.code, "MAKEMKV_STALLED", "{error:?}");
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::TitleFinished { .. })),
            "claim=0 不得发标题完成信号"
        );
    }

    #[test]
    fn zero_saved_message_on_clean_exit_does_not_claim_saved_without_output() {
        // R70 Blocking 2（正常退出分支）：`MSG:5036` 参数 `"0"` + 无产物 → 只能是
        // `[MAKEMKV_NO_OUTPUT]`，不得出现「MakeMKV 报告标题已保存」的自相矛盾说明。
        let dir = temp_dir("bdrip-r70-zero-claim-exit");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(
                secs(0),
                lines::msg(5036, 0, &["0"], "复制完成。0 个标题已保存。"),
            )
            .exit(0);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |_| {},
        );
        assert_eq!(outcome.status, RipStatus::Failed, "{outcome:?}");
        let error = outcome.error.expect("应失败");
        assert_eq!(error.code, "MAKEMKV_NO_OUTPUT", "{error:?}");
        assert!(
            !error.message.contains("报告标题已保存"),
            "claim=0 时不得声称 MakeMKV 报告已保存：{}",
            error.message
        );
    }

    #[test]
    fn max_saved_claim_distinguishes_zero_missing_and_unparsable_params() {
        use crate::makemkv::message::{
            MSG_RIP_COMPLETED, MSG_RIP_COPY_COMPLETED, MSG_RIP_TITLES_SAVED,
        };
        let info = |code: u32, params: &[&str]| {
            MessageInfo::new(
                code,
                0,
                "text".to_string(),
                params.iter().map(|param| (*param).to_string()).collect(),
            )
        };
        // `"0"` = 明确 0 个已保存 → 不作为证据。
        assert_eq!(
            max_saved_claim(None, &info(MSG_RIP_TITLES_SAVED, &["0"])),
            None
        );
        assert_eq!(
            max_saved_claim(None, &info(MSG_RIP_COPY_COMPLETED, &["0"])),
            None
        );
        // 缺参数/不可解析 → 保守按 1 个标题。
        assert_eq!(
            max_saved_claim(None, &info(MSG_RIP_TITLES_SAVED, &[])),
            Some(1)
        );
        assert_eq!(
            max_saved_claim(None, &info(MSG_RIP_TITLES_SAVED, &["abc"])),
            Some(1)
        );
        assert_eq!(
            max_saved_claim(None, &info(MSG_RIP_COPY_COMPLETED, &["3"])),
            Some(3)
        );
        assert_eq!(
            max_saved_claim(Some(2), &info(MSG_RIP_TITLES_SAVED, &["1"])),
            Some(2)
        );
        // MSG:5004 仍需 > 0。
        assert_eq!(
            max_saved_claim(None, &info(MSG_RIP_COMPLETED, &["0", "1"])),
            None
        );
        assert_eq!(
            max_saved_claim(None, &info(MSG_RIP_COMPLETED, &["2", "0"])),
            Some(2)
        );
        // R70 Minor 8：监控/日志兜底合并取最大值（旧 `.or_else()` 会被小值短路）。
        assert_eq!(merge_saved_claims(Some(1), Some(4)), Some(4));
        assert_eq!(merge_saved_claims(None, Some(4)), Some(4));
        assert_eq!(merge_saved_claims(Some(1), None), Some(1));
        assert_eq!(merge_saved_claims(None, None), None);
    }

    #[test]
    fn all_mode_over_claim_files_are_unfinished_with_mismatch_warning() {
        // R70 Major 4：all 模式保存完 1 个标题（claim=1）后开始写第 2 个标题（非空残缺文件）
        // 并停滞被 kill。目录里 2 个非空 .mkv 不能都算「已完成产物」：多出的 1 个必须归入
        // partial_outputs + `[MAKEMKV_CLAIM_MISMATCH]` 警告（不自动删除）。
        let dir = temp_dir("bdrip-r70-over-claim");
        let first = dir.path().join("title_t00.mkv");
        let second = dir.path().join("title_t01.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(
                secs(0),
                lines::msg(5036, 0, &["1"], "复制完成。1 个标题已保存。"),
            )
            .write_at(secs(1), vec![first.clone()])
            .write_at(secs(2), vec![second.clone()])
            .line(secs(3), lines::prgv(65535, 65535, 65535))
            .hang();
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut all_plan = plan(Vec::new(), dir.path());
        all_plan.all_title_count = Some(4);
        let outcome = run_plan(&all_plan, &spawner, clock.as_ref(), &cancel, &mut |_| {});
        assert_eq!(outcome.status, RipStatus::Partial, "{outcome:?}");
        assert_eq!(
            outcome.outputs,
            vec![first],
            "只有保存声明内容内的文件才算已完成产物"
        );
        assert_eq!(
            outcome.partial_outputs,
            vec![second.clone()],
            "超出保存声明的文件必须归入未完成产物"
        );
        assert!(second.exists(), "未确认是否完成的文件默认不得自动删除");
        assert_eq!(outcome.titles_completed, 1);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("[MAKEMKV_CLAIM_MISMATCH]")),
            "文件数与保存声明不一致必须显式警告：{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn nonzero_exit_after_confirmed_save_is_success_with_exit_warning() {
        // R70 Minor 7：单标题保存消息 + 文件双校验通过，但进程以非 0 码退出 → 旧实现落入
        // 失败分支产生自相矛盾的 `Partial(1/1)`（且不发 TitleFinished）；应统一归 Success +
        // `[MAKEMKV_EXIT_AFTER_SAVE]` 警告。
        let dir = temp_dir("bdrip-r70-exit-after-save");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::msg(5005, 0, &["1"], "1 个标题已保存"))
            .write_at(secs(1), vec![output.clone()])
            .exit_after(secs(1), 1);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        assert_eq!(outcome.status, RipStatus::Success, "{outcome:?}");
        assert!(outcome.ok);
        assert_eq!(outcome.outputs, vec![output.clone()]);
        assert_eq!(outcome.titles_completed, 1);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("[MAKEMKV_EXIT_AFTER_SAVE]")),
            "非 0 退出必须给警告：{:?}",
            outcome.warnings
        );
        assert!(
            signals.iter().any(|signal| matches!(
                signal,
                RipSignal::TitleFinished { outputs, .. } if outputs == &vec![output.clone()]
            )),
            "保存完成必须发 TitleFinished：{signals:?}"
        );
        assert!(
            !outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("[MAKEMKV_PARTIAL]")),
            "不得再出现自相矛盾的 Partial 文案：{:?}",
            outcome.warnings
        );
    }

    // ── R86 W4：进度回退不得让 UI 进度条回跳 ───────────────────────────────

    #[test]
    fn progress_never_regresses_when_prgv_total_drops() {
        // 真机阶段切换（分析→保存/刷盘）可能重发更小的 PRGV；旧实现 50% → 1.5% 回跳。
        let dir = temp_dir("bdrip-progress-monotonic");
        let output = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let script = FakeScript::new()
            .line(secs(0), lines::prgc(5014, 0, "正在保存标题"))
            .line(secs(1), lines::prgv(32768, 0, 65535))
            .line(secs(2), lines::prgv(1000, 0, 65535))
            .line(secs(3), lines::prgv(65535, 0, 65535))
            .line(secs(3), lines::msg(5005, 0, &["1"], "1 个标题已保存"))
            .exit_with_files(0, vec![output.clone()]);
        let spawner = FakeSpawner::new(clock.clone(), vec![script]);
        let cancel = CancelFlag::new();
        let mut signals = Vec::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        let percents: Vec<f64> = signals
            .iter()
            .filter_map(|signal| match signal {
                RipSignal::Progress { percent, .. } => Some(*percent),
                _ => None,
            })
            .collect();
        assert!(
            percents.len() >= 2,
            "应有多次进度信号（含回退那次）：{percents:?}"
        );
        assert!(
            percents.windows(2).all(|pair| pair[0] <= pair[1]),
            "整体进度必须单调不回退：{percents:?}"
        );
        assert!(
            percents
                .iter()
                .all(|percent| (0.0..=100.0).contains(percent)),
            "进度必须夹紧 0..=100：{percents:?}"
        );
        // 回退事件本身仍要发（阶段文案/标题百分比变化），但整体 percent 保持在 50%。
        assert!(
            percents
                .iter()
                .any(|percent| (*percent - 50.0).abs() < 0.01),
            "50% 必须出现：{percents:?}"
        );
        assert!(
            signals.iter().any(|signal| matches!(
                signal,
                RipSignal::Progress { title_percent, .. }
                    if (*title_percent - 50.0).abs() < 0.01
            )),
            "标题进度仍如实反映 PRGV（不被整体单调夹紧掩盖）：{signals:?}"
        );
        assert_eq!(outcome.status, RipStatus::Success, "{outcome:?}");
        assert!(!outcome.kill_unconfirmed);
    }

    // ── R86 W7：kill_unconfirmed 透传到抓取结果 ─────────────────────────────

    #[test]
    fn cancelled_rip_propagates_kill_unconfirmed() {
        // 在 TitleStarted 信号里取消：run_command 已 spawn 进程 → kill 路径可达。
        let dir = temp_dir("bdrip-kill-unconfirmed");
        let clock = Arc::new(VirtualClock::new());
        let spawner = Arc::new(FakeSpawner::new(
            clock.clone(),
            vec![FakeScript::new().hang().ignore_kill()],
        ));
        let cancel = CancelFlag::new();
        let outcome = run_plan(
            &plan(vec![0], dir.path()),
            spawner.as_ref(),
            clock.as_ref(),
            &cancel,
            &mut |signal| {
                if matches!(signal, RipSignal::TitleStarted { .. }) {
                    cancel.cancel();
                }
            },
        );
        assert_eq!(outcome.status, RipStatus::Cancelled, "{outcome:?}");
        assert_eq!(spawner.kill_calls(), 1);
        assert!(
            outcome.kill_unconfirmed,
            "runner 的 kill_unconfirmed 必须透传到 RipOutcome"
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.starts_with("[MAKEMKV_KILL_UNCONFIRMED]")),
            "结果 warnings 必须带稳定标记：{:?}",
            outcome.warnings
        );

        // 正常 kill 确认路径不误报。
        let dir_ok = temp_dir("bdrip-kill-confirmed");
        let clock_ok = Arc::new(VirtualClock::new());
        let spawner_ok = Arc::new(FakeSpawner::new(
            clock_ok.clone(),
            vec![FakeScript::new().hang()],
        ));
        let cancel_ok = CancelFlag::new();
        let outcome_ok = run_plan(
            &plan(vec![0], dir_ok.path()),
            spawner_ok.as_ref(),
            clock_ok.as_ref(),
            &cancel_ok,
            &mut |signal| {
                if matches!(signal, RipSignal::TitleStarted { .. }) {
                    cancel_ok.cancel();
                }
            },
        );
        assert_eq!(outcome_ok.status, RipStatus::Cancelled);
        assert!(!outcome_ok.kill_unconfirmed);
        assert!(
            !outcome_ok
                .warnings
                .iter()
                .any(|warning| warning.starts_with("[MAKEMKV_KILL_UNCONFIRMED]"))
        );
    }

    /* ─── R95：失败标题自动重试（fake MakeMKV，不访问光驱）──────────────── */

    fn script_fail() -> FakeScript {
        // 模拟 makemkvcon 非 0 退出、无任何产物 → `[MAKEMKV_EXIT_FAILED]`（可重试读盘类）。
        FakeScript::new()
            .line(secs(0), lines::msg(1005, 0, &[], "MakeMKV started"))
            .exit(1)
    }

    fn policy(rounds: u8) -> TitleRetryPolicy {
        TitleRetryPolicy {
            auto_retry_failed_titles: rounds,
            cooldown: Duration::ZERO,
        }
    }

    /// R95：显式多标题部分成功 → 只重抓失败标题，已成功标题绝不重抓。
    #[test]
    fn retry_only_retries_pending_titles_and_never_refetches_successes() {
        let dir = temp_dir("bdrip-retry-pending");
        let first = dir.path().join("title_t00.mkv");
        let second = dir.path().join("title_t01.mkv");
        let third = dir.path().join("title_t02.mkv");
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(
            clock.clone(),
            vec![
                script_ok(first.clone()),
                script_ok(second.clone()),
                script_fail(),
                // 第 1 轮自动重试只应抓标题 #2 → 只需一个成功脚本。
                script_ok(third.clone()),
            ],
        );
        let cancel = CancelFlag::new();
        let sleeper = |_duration: Duration| {};
        let mut signals = Vec::new();
        let outcome = run_plan_with_retry(
            &plan(vec![0, 1, 2], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &RipCliOptions::default(),
            &policy(1),
            &sleeper,
            &mut |signal| signals.push(signal),
        );
        assert_eq!(outcome.status, RipStatus::Success, "{outcome:?}");
        assert_eq!(outcome.retry_rounds_used, 1);
        assert_eq!(outcome.titles_completed, 3);
        assert_eq!(outcome.outputs.len(), 3);
        // 4 次 mkvmcon 调用：首轮 3 个标题 + 重试 1 个标题（没有重抓标题 0/1）。
        let commands = spawner.spawned_commands();
        assert_eq!(commands.len(), 4);
        assert!(
            commands[3].build().iter().any(|arg| arg == "2"),
            "第 4 次进程必须只抓失败标题 #2：{:?}",
            commands[3].build()
        );
        // 轮次事件：RetryScheduled + RetryRoundStarted 都要出现。
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::RetryScheduled { round: 1, .. })),
            "{signals:?}"
        );
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::RetryRoundStarted { round: 1, .. })),
            "{signals:?}"
        );
        // 逐标题尝试次数：失败标题 2 次、成功标题各 1 次。
        assert_eq!(outcome.title_attempts.len(), 3);
        assert_eq!(outcome.title_attempts[0].attempts, 1);
        assert_eq!(outcome.title_attempts[1].attempts, 1);
        assert_eq!(outcome.title_attempts[2].attempts, 2);
        assert!(outcome.title_attempts.iter().all(|attempt| attempt.status == "success"));
        assert!(outcome.title_attempts.iter().all(|attempt| attempt.reason.is_none()));
    }

    /// R95：重试用尽仍失败 → Partial + 每标题「尝试次数 + 精确原因」，失败标题才 2 次。
    #[test]
    fn retry_exhaustion_reports_partial_and_per_title_reasons() {
        let dir = temp_dir("bdrip-retry-exhausted");
        let first = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(
            clock.clone(),
            vec![script_ok(first), script_fail(), script_fail()],
        );
        let cancel = CancelFlag::new();
        let sleeper = |_duration: Duration| {};
        let outcome = run_plan_with_retry(
            &plan(vec![0, 1], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &RipCliOptions::default(),
            &policy(1),
            &sleeper,
            &mut |_signal| {},
        );
        assert_eq!(outcome.status, RipStatus::Partial, "{outcome:?}");
        assert_eq!(outcome.retry_rounds_used, 1);
        assert_eq!(outcome.pending_titles, vec![1]);
        assert_eq!(spawner.spawned_commands().len(), 3);
        let attempts = &outcome.title_attempts;
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].attempts, 1);
        assert_eq!(attempts[0].status, "success");
        assert_eq!(attempts[1].attempts, 2, "失败标题应记录 2 次尝试");
        assert_eq!(attempts[1].status, "failed");
        assert_eq!(attempts[1].error_kind, Some("readError"));
        assert!(attempts[1].retryable);
        assert!(
            attempts[1]
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("[MAKEMKV_EXIT_FAILED]")),
            "最终原因必须包含稳定错误码：{:?}",
            attempts[1].reason
        );
        // 已保存产物必须保留（Partial 不丢已完成产物）。
        assert_eq!(outcome.outputs.len(), 1);
    }

    /// R95：DRM/密钥错误不自动重试（只跑一次），并如实给出不可重试原因。
    #[test]
    fn drm_or_key_errors_are_not_auto_retried() {
        let dir = temp_dir("bdrip-retry-drm");
        let clock = Arc::new(VirtualClock::new());
        let drm_script = FakeScript::new()
            .line(
                secs(0),
                lines::msg(5010, 0, &[], "AACS key not found: cannot decrypt disc"),
            )
            .exit(1);
        let spawner = FakeSpawner::new(clock.clone(), vec![drm_script]);
        let cancel = CancelFlag::new();
        let sleeper = |_duration: Duration| {};
        let mut signals = Vec::new();
        let outcome = run_plan_with_retry(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &RipCliOptions::default(),
            &policy(2),
            &sleeper,
            &mut |signal| signals.push(signal),
        );
        assert_ne!(outcome.status, RipStatus::Success);
        assert_eq!(outcome.retry_rounds_used, 0, "DRM/密钥错误不得自动重试");
        assert_eq!(spawner.spawned_commands().len(), 1);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("[MAKEMKV_RETRY_SKIPPED]")),
            "必须如实说明为何不重试：{:?}",
            outcome.warnings
        );
        assert_eq!(outcome.title_attempts[0].error_kind, Some("drmOrKey"));
        assert!(!outcome.title_attempts[0].retryable);
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, RipSignal::RetryRoundStarted { .. })),
            "不得发出重试开始信号"
        );
    }

    /// R95：用户取消后绝不重试。
    #[test]
    fn cancelled_rip_is_never_auto_retried() {
        let dir = temp_dir("bdrip-retry-cancelled");
        let clock = Arc::new(VirtualClock::new());
        let cancel = CancelFlag::new();
        cancel.cancel();
        let spawner = FakeSpawner::new(clock.clone(), Vec::new());
        let sleeper = |_duration: Duration| {};
        let outcome = run_plan_with_retry(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &RipCliOptions::default(),
            &policy(2),
            &sleeper,
            &mut |_signal| {},
        );
        assert_eq!(outcome.status, RipStatus::Cancelled);
        assert_eq!(outcome.retry_rounds_used, 0);
        assert_eq!(spawner.spawned_commands().len(), 0);
    }

    /// R95：all 模式有成功标题时不整盘重跑（避免重抓已成功标题），如实写 warning。
    #[test]
    fn all_mode_partial_success_skips_auto_retry_with_warning() {
        let dir = temp_dir("bdrip-retry-all-partial");
        let first = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        // 请求 2 个标题，只保存 1 个（MSG:5005 声称 1）→ Partial。
        let partial_script = FakeScript::new()
            .line(secs(0), lines::msg(5005, 0, &["1"], "1 个标题已保存"))
            .exit_with_files(0, vec![first]);
        let spawner = FakeSpawner::new(clock.clone(), vec![partial_script]);
        let cancel = CancelFlag::new();
        let sleeper = |_duration: Duration| {};
        let mut all_plan = plan(Vec::new(), dir.path());
        all_plan.all_title_count = Some(2);
        let outcome = run_plan_with_retry(
            &all_plan,
            &spawner,
            clock.as_ref(),
            &cancel,
            &RipCliOptions::default(),
            &policy(2),
            &sleeper,
            &mut |_signal| {},
        );
        assert_ne!(outcome.status, RipStatus::Success);
        assert_eq!(outcome.retry_rounds_used, 0);
        assert_eq!(spawner.spawned_commands().len(), 1);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("[MAKEMKV_RETRY_SKIPPED]")
                    && warning.contains("all 模式")),
            "{:?}",
            outcome.warnings
        );
    }

    /// R95：重试前有冷却（可注入 sleeper；分片等待且总时长符合策略）。
    #[test]
    fn retry_cooldown_is_bounded_and_injectable() {
        let dir = temp_dir("bdrip-retry-cooldown");
        let first = dir.path().join("title_t00.mkv");
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::new(clock.clone(), vec![script_fail(), script_ok(first)]);
        let cancel = CancelFlag::new();
        let sleeps = std::sync::Mutex::new(Vec::new());
        let sleeper = |duration: Duration| {
            sleeps.lock().unwrap().push(duration);
        };
        let cooldown_policy = TitleRetryPolicy {
            auto_retry_failed_titles: 1,
            cooldown: Duration::from_secs(5),
        };
        let outcome = run_plan_with_retry(
            &plan(vec![0], dir.path()),
            &spawner,
            clock.as_ref(),
            &cancel,
            &RipCliOptions::default(),
            &cooldown_policy,
            &sleeper,
            &mut |_signal| {},
        );
        assert_eq!(outcome.status, RipStatus::Success, "{outcome:?}");
        let sleeps = sleeps.into_inner().unwrap();
        assert!(!sleeps.is_empty(), "冷却必须经过注入的 sleeper");
        assert_eq!(sleeps.iter().sum::<Duration>(), Duration::from_secs(5));
        assert!(
            sleeps.iter().all(|duration| *duration <= RETRY_COOLDOWN_STEP),
            "冷却必须分片等待（保证取消响应）：{sleeps:?}"
        );
    }
}
