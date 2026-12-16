//! MakeMKV「HK 下载」异常判定（R58：HK 卡死产品化）。
//!
//! ## 背景（真机证据）
//!
//! `makemkvcon64 backup --decrypt` / `mkv`
//! 在 `MSG:3338`（`正在下载最新 HK 至 …`）后**永久卡住**（进程 CPU/IO 归零、目标目录不创建）；
//! 网络代理可能把 `hk.makemkv.com` / `download.makemkv.com` 解析到
//! `198.18.x.x`，MakeMKV 的 HK 下载连接挂起。`info` 命令会快速失败并继续，但 `backup`/`mkv`
//! 会一直等。
//!
//! ## 判定策略（按 `MSG.code`，不按本地化文本）
//!
//! - `MSG:3338` = 开始下载最新 HK → 进入 [`HkState::Downloading`]，记录活动时间；
//! - `MSG:3339` = 自动 HK 下载已禁用或失败 → 进入 [`HkState::Failed`]（MakeMKV 通常仍继续，
//!   只是可能影响 AACS2 解密；flags 也可能随 3339 出现）；
//! - 一旦明确进入盘片解析/抓取/落盘阶段（`PRGV`/`PRGC`/`PRGT`/`CINFO`/`TINFO`/`SINFO`，
//!   或 `MSG:3007`/`MSG:3307`/`MSG:5014`/完成类消息），或命令正常结束 → 进入
//!   [`HkState::Completed`]：HK 阶段已越过，之后**不再**判定停滞/硬失败（R63：修复
//!   「3338 成功但无 3339 时状态永久停在 Downloading，抓盘中途划痕重试静默 35s 被误杀」）；
//! - 之后**任何** robot 行（MSG/PRGV/PRGC/PRGT…）都算「有进展」，刷新 `last_activity`；
//! - 若 3338 后连续 `stall_threshold`（默认 35s，产品取值 30–45s）**没有任何新输出**且尚未
//!   收到 3339 → 标记 [`HkTracker::is_stalled`] 并只发一次 [`HkSignal::Stalled`]；后续恢复
//!   输出时发一次 [`HkSignal::Recovered`]（不误报为失败；`silent_for` 从最后一次实际输出
//!   起算，R86 修正为真实静默时长，旧实现少算停滞判定前的一段）；
//! - 可选硬超时：停滞超过 `abort_after` 仍未恢复 → [`HkTracker::abort_due`] 为真，调用方
//!   可 kill 子进程并以 `[MAKEMKV_HK_UNAVAILABLE]` 失败退出（需求「可选超时失败」）。
//!
//! **产品绝不自行修改 hosts / 代理 / 网络设置**：这里只产出诊断信号，前端展示手动排查指引。
//!
//! ## 时钟注入（离线单测）
//!
//! 所有 API 接收 `now: Instant`，不读系统时钟；单测用 `t0 + Duration` 构造时间线
//! （30–45s 停滞、恢复、硬超时）而**不真的等待**。

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::makemkv::message::MessageInfo;

/// `MSG:3338`：开始下载最新 HK（`正在下载最新 %1 至 %2 ...`，真机实测值）。
pub const MSG_HK_DOWNLOAD_STARTED: u32 = 3338;
/// `MSG:3339`：自动 HK 下载已禁用或失败（真机实测值）。
pub const MSG_HK_DOWNLOAD_FAILED: u32 = 3339;

/// 默认停滞阈值：3338 后无任何输出达到该时长即判定 stalled。
///
/// 取 35s（需求给的范围 30–45s 的中间值）：MakeMKV 正常 HK 下载在本机实测耗时很短
/// （workaround 下直接快速失败），35s 足够区分「慢」与「挂死」，又不至于误报慢网络。
pub const DEFAULT_STALL_THRESHOLD: Duration = Duration::from_secs(35);
/// 默认硬失败超时：从最后一次活动算起，超过该时长仍无输出则允许 kill 并以
/// `[MAKEMKV_HK_UNAVAILABLE]` 失败（需求「可选超时失败」）。
pub const DEFAULT_ABORT_AFTER: Duration = Duration::from_secs(120);

/// R64：`hkFailTimeout` 的语义别名（默认 120s，可配置）。
///
/// 旧字段名 `DEFAULT_ABORT_AFTER` 保持不变；R64 起同一阈值同时作为**通用停滞**
/// （非 HK 的「进程存活但无任何新输出」）的主动 kill 阈值（见 [`crate::makemkv::runner`]），
/// 因此新增本别名便于契约/报告统一用 `hkFailTimeout` 描述。
pub const DEFAULT_HK_FAIL_TIMEOUT: Duration = DEFAULT_ABORT_AFTER;
/// 停滞阈值允许的最小/最大值（请求参数钳制用；需求：30–45s）。
pub const MIN_STALL_THRESHOLD: Duration = Duration::from_secs(30);
pub const MAX_STALL_THRESHOLD: Duration = Duration::from_secs(45);
/// 硬失败超时下限（必须大于停滞阈值才有意义）。
pub const MIN_ABORT_AFTER: Duration = Duration::from_secs(60);

/// HK 下载状态机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HkState {
    /// 日志里没有出现 3338（MakeMKV 认为不需要 HK，或还未走到该阶段）。
    #[default]
    NotAttempted,
    /// 已开始下载（3338），尚未收到 3339，也尚未判定停滞。
    Downloading,
    /// 已确认失败/禁用（3339）。
    Failed,
    /// 已越过 HK 下载阶段（R63）：出现明确的盘片解析/抓取/落盘事件，或命令正常结束。
    ///
    /// 进入后不再判定停滞/硬失败——3338 成功后长时间静默属于正常抓盘（划痕重试/刷盘），
    /// 不能按「HK 卡死」误杀；`downloading` 展示也随之为 `false`。
    Completed,
}

impl HkState {
    /// 英文短标签（日志/测试用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotAttempted => "not_attempted",
            Self::Downloading => "downloading",
            Self::Failed => "failed",
            Self::Completed => "completed",
        }
    }
}

/// HK 状态机对外发出的信号（每条最多一次，调用方据此更新 UI/决定是否 abort）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HkSignal {
    /// 首次看到 3338：开始下载（前端可显示「正在下载 HK」）。
    DownloadStarted,
    /// 看到 3339：自动下载失败/禁用（不是 stalled；不 abort）。
    DownloadFailed,
    /// 3338 后连续 `silent_for` 无输出 → 判定停滞（只发一次）。
    Stalled {
        /// 已静默时长。
        silent_for: Duration,
    },
    /// 停滞之后恢复输出（只发一次；不改变「曾停滞」的标记以便 UI 提示）。
    Recovered {
        /// 从最后一次实际输出到本次恢复输出的静默时长（R86 W3：含停滞判定前的阈值部分，
        /// 与 `SilenceRecovered` 口径一致；不是「判定停滞之后又持续了多久」）。
        silent_for: Duration,
    },
    /// **通用停滞**（R64，与 HK 无关）：进程存活但超过 `stall_after` 没有任何新输出。
    ///
    /// 用于覆盖「进度已到 100% 但进程不退出」等任意阶段挂死；HK 下载进行中时不发本信号
    /// （由 [`HkSignal::Stalled`] 负责 HK 文案）。UI 应展示「MakeMKV 无响应（停滞）」横幅。
    SilenceStalled {
        /// 已静默时长。
        silent_for: Duration,
    },
    /// 通用停滞恢复（重新出现任何输出）。
    SilenceRecovered {
        /// 本次停滞持续时长。
        silent_for: Duration,
    },
}

/// HK 下载异常跟踪器（纯状态机 + 注入时钟；不启动进程、不联网）。
///
/// 用法（见 [`crate::makemkv::runner`]）：
/// - 每收到一条 robot 事件/一行输出：先 `observe_activity(now)`，若该行是 MSG 再
///   `on_message(code, text, now)`（或直接对 MSG 调 `on_message`，内部也会刷新活动时间）；
/// - 无输出的轮询点（读超时）调 [`HkTracker::poll`]，把返回的 [`HkSignal`] 转给 UI；
/// - 轮询点同时可用 [`HkTracker::abort_due`] 决定是否 kill。
#[derive(Debug, Clone)]
pub struct HkTracker {
    stall_threshold: Duration,
    abort_after: Option<Duration>,
    state: HkState,
    started_at: Option<Instant>,
    failed_at: Option<Instant>,
    last_activity: Option<Instant>,
    /// 最近一次活动时间（对外展示用；与 `last_activity` 相同语义）。
    stall_reported: bool,
    stalled_since: Option<Instant>,
    /// 是否曾经判定过停滞（恢复后仍为 true）。
    ever_stalled: bool,
    last_message: Option<String>,
}

impl HkTracker {
    /// 用显式阈值构造（单测/命令参数用；`abort_after` 为 `None` 表示只标记不失败）。
    pub fn new(stall_threshold: Duration, abort_after: Option<Duration>) -> Self {
        Self {
            stall_threshold,
            abort_after,
            state: HkState::NotAttempted,
            started_at: None,
            failed_at: None,
            last_activity: None,
            stall_reported: false,
            stalled_since: None,
            ever_stalled: false,
            last_message: None,
        }
    }

    /// 用默认阈值（35s 标记 / 120s 硬失败）构造。
    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_STALL_THRESHOLD, Some(DEFAULT_ABORT_AFTER))
    }

    /// 只标记不硬失败（信息类命令用：整体超时由调用方控制）。
    pub fn marker_only(stall_threshold: Duration) -> Self {
        Self::new(stall_threshold, None)
    }

    /// 当前状态。
    pub fn state(&self) -> HkState {
        self.state
    }

    /// 是否看到过 3338。
    pub fn attempted(&self) -> bool {
        self.started_at.is_some() || self.state != HkState::NotAttempted
    }

    /// 是否确认自动下载失败/被禁用（3339）。
    pub fn is_failed(&self) -> bool {
        self.state == HkState::Failed
    }

    /// 是否处于「已判定停滞且尚未恢复」。
    pub fn is_stalled(&self) -> bool {
        self.stall_reported && self.state == HkState::Downloading
    }

    /// 是否正处于「HK 下载进行中」（3338 后、尚未出现盘片进度/3339/正常结束）。
    ///
    /// R64：runner 的通用停滞 watchdog 据此避让——HK 下载阶段的静默由 HK 状态机负责
    /// （HK 文案 + `[MAKEMKV_HK_UNAVAILABLE]`），避免同一段静默发两条横幅。
    pub fn is_downloading(&self) -> bool {
        self.state == HkState::Downloading
    }

    /// 是否曾判定过停滞（恢复后保持 true；UI 可继续展示提示）。
    pub fn stall_seen(&self) -> bool {
        self.ever_stalled
    }

    /// 开始下载的时间（未出现 3338 时为 `None`）。
    pub fn started_at(&self) -> Option<Instant> {
        self.started_at
    }

    /// 最近一次活动时间。
    pub fn last_activity(&self) -> Option<Instant> {
        self.last_activity
    }

    /// 最近一条 HK 相关消息原文（可能被本地化）。
    pub fn last_message(&self) -> Option<&str> {
        self.last_message.as_deref()
    }

    /// 从 `last_activity` 到 `now` 的静默时长（无活动记录为 `None`）。
    pub fn silent_for(&self, now: Instant) -> Option<Duration> {
        self.last_activity
            .map(|last| now.saturating_duration_since(last))
    }

    /// 停滞持续时长（未停滞/已恢复为 `None`）。
    pub fn stalled_for(&self, now: Instant) -> Option<Duration> {
        if !self.is_stalled() {
            return None;
        }
        self.stalled_since
            .map(|since| now.saturating_duration_since(since))
    }

    /// 普通活动（非 MSG 的 robot 行）：刷新活动时间；若之前报过停滞 → 发恢复信号。
    ///
    /// R86 W3：恢复信号的 `silent_for` 是「**从最后一次实际输出到本次恢复输出**」的
    /// 静默时长（含判定停滞阈值之后的全部静默），与通用停滞 `SilenceRecovered`
    /// 口径一致；旧实现从「判定停滞时刻」（`stalled_since`）起算，少算了阈值部分，
    /// UI「此前静默 Ns」偏小（如实际 36s 显示 1s）。
    pub fn observe_activity(&mut self, now: Instant) -> Option<HkSignal> {
        // 先按**更新前**的 `last_activity` 计算静默时长，再刷新活动时间。
        let silent_for = self
            .last_activity
            .map(|last| now.saturating_duration_since(last));
        self.last_activity = Some(now);
        if self.stall_reported && self.state == HkState::Downloading {
            self.stall_reported = false;
            self.stalled_since = None;
            return Some(HkSignal::Recovered {
                silent_for: silent_for.unwrap_or(self.stall_threshold),
            });
        }
        None
    }

    /// 明确进入盘片解析/抓取/落盘阶段（或命令正常结束）：把 `Downloading` 转为
    /// [`HkState::Completed`]（R63）。
    ///
    /// - 只在 `Downloading` 时生效（`NotAttempted`/`Failed`/已 `Completed` 一律无操作）；
    /// - 若此前已报停滞，返回一次 [`HkSignal::Recovered`] 让调用方清除停滞横幅
    ///   （`silent_for` 同 [`HkTracker::observe_activity`]：从最后一次实际输出起算，R86 W3）；
    /// - 进入 `Completed` 后 [`HkTracker::poll`] / [`HkTracker::abort_due`] 不再触发，
    ///   避免 3338 成功后正常抓盘的长静默被误判为 HK 卡死。
    pub fn mark_completed(&mut self, now: Instant) -> Option<HkSignal> {
        let silent_for = self
            .last_activity
            .map(|last| now.saturating_duration_since(last));
        self.last_activity = Some(now);
        if self.state != HkState::Downloading {
            return None;
        }
        let recovered = self.stall_reported.then(|| HkSignal::Recovered {
            silent_for: silent_for.unwrap_or(self.stall_threshold),
        });
        self.state = HkState::Completed;
        self.stall_reported = false;
        self.stalled_since = None;
        recovered
    }

    /// 一条 `MSG`：刷新活动时间并按 code 更新状态（**必须按 code**，文本可能本地化）。
    pub fn on_message(&mut self, code: u32, text: &str, now: Instant) -> Option<HkSignal> {
        let recovered = self.observe_activity(now);
        match code {
            MSG_HK_DOWNLOAD_STARTED => {
                if self.state == HkState::NotAttempted {
                    self.state = HkState::Downloading;
                    self.started_at = Some(now);
                    self.last_message = Some(text.to_string());
                    // 3338 本身是「开始」而不是异常；恢复信号（如果有）优先返回。
                    return recovered.or(Some(HkSignal::DownloadStarted));
                }
                if self.state == HkState::Downloading {
                    self.last_message = Some(text.to_string());
                }
                recovered
            }
            MSG_HK_DOWNLOAD_FAILED => {
                self.last_message = Some(text.to_string());
                if self.state != HkState::Failed {
                    self.state = HkState::Failed;
                    self.failed_at = Some(now);
                    self.stall_reported = false;
                    self.stalled_since = None;
                    return Some(HkSignal::DownloadFailed);
                }
                recovered
            }
            _ => recovered,
        }
    }

    /// 周期性轮询（读超时点）：首次跨过停滞阈值时返回 [`HkSignal::Stalled`]。
    ///
    /// 只有「已开始下载（3338）且未收到 3339」的状态才会判定停滞；`NotAttempted`/
    /// `Failed` 一律返回 `None`（不误报）。
    pub fn poll(&mut self, now: Instant) -> Option<HkSignal> {
        if self.state != HkState::Downloading || self.stall_reported {
            return None;
        }
        let Some(last) = self.last_activity else {
            return None;
        };
        let silent_for = now.saturating_duration_since(last);
        if silent_for >= self.stall_threshold {
            self.stall_reported = true;
            self.ever_stalled = true;
            self.stalled_since = Some(now);
            return Some(HkSignal::Stalled { silent_for });
        }
        None
    }

    /// 是否已到「可选硬失败」时刻：停滞且从最后一次活动起 ≥ `abort_after`。
    ///
    /// 未配置 `abort_after`、未停滞、或已收到 3339 时恒为 `false`。
    pub fn abort_due(&self, now: Instant) -> bool {
        let Some(abort_after) = self.abort_after else {
            return false;
        };
        if !self.is_stalled() {
            return false;
        }
        self.silent_for(now)
            .is_some_and(|silent| silent >= abort_after)
    }

    /// 快照（命令层构造 DTO / 历史任务结果用）。
    pub fn snapshot(&self, now: Instant) -> HkSnapshot {
        HkSnapshot {
            state: self.state,
            attempted: self.attempted(),
            failed: self.is_failed(),
            stalled: self.is_stalled(),
            stall_seen: self.stall_seen(),
            silent_for: self.silent_for(now),
            stalled_for: self.stalled_for(now),
            message: self.last_message.clone(),
        }
    }
}

impl Default for HkTracker {
    fn default() -> Self {
        Self::with_defaults()
    }
}

/// HK 状态快照（内部结构；命令层再映射为秒数的前端 DTO）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HkSnapshot {
    /// 状态机状态。
    pub state: HkState,
    /// 是否出现过 3338（尝试过 HK 下载）。
    pub attempted: bool,
    /// 是否确认失败/被禁用（3339）。
    pub failed: bool,
    /// 当前是否处于停滞（3338 后长时间无输出）。
    pub stalled: bool,
    /// 是否曾经停滞过（恢复后仍为 true，便于 UI 提示）。
    pub stall_seen: bool,
    /// 从最后一次活动起的静默时长（无活动为 `None`）。
    pub silent_for: Option<Duration>,
    /// 停滞持续时长（未停滞为 `None`）。
    pub stalled_for: Option<Duration>,
    /// 最近一条 HK 消息原文。
    pub message: Option<String>,
}

/// hosts fail-fast 手动排查说明。
///
/// **仅用于展示/复制给用户手动操作**；产品运行时代码绝不写 hosts、不改代理或网络设置。
pub const HOSTS_WORKAROUND: &str = "# 临时 workaround（需要管理员权限编辑 C:\\Windows\\System32\\drivers\\etc\\hosts；完成/重试后请恢复原文件）\r\n127.0.0.1 hk.makemkv.com\r\n127.0.0.1 download.makemkv.com";

/// 生成 HK 异常的产品提示（中文，可直接展示；不含任何自动修改网络的指令）。
///
/// - `stalled`：明确提示「可能被网络/代理阻断」+ 可操作建议 + 手动 workaround；
/// - `failed`：说明通常仍可继续，但解密可能受影响；
/// - `attempted` 但未异常：提示已发起下载，长时间无进展会被标记。
pub fn guidance_for(snapshot: &HkSnapshot) -> Option<String> {
    if snapshot.stalled {
        let silent = snapshot
            .silent_for
            .map(|duration| duration.as_secs().to_string())
            .unwrap_or_else(|| "数秒".to_string());
        return Some(format!(
            "MakeMKV 正在下载最新 HK（在线解密密钥），已超过 {silent}s 没有任何进展：\n\
             很可能被网络/代理阻断。\n\
             建议：① 取消本次操作；② 检查系统代理/网络后重试；③ 若持续卡住，可在关闭本应用后\
             手动做 hosts fail-fast workaround（把 hk.makemkv.com / download.makemkv.com 指向\
             127.0.0.1），重试完成后恢复 hosts 原文件。\n\
             注意：应用不会自行修改 hosts 或网络设置，以上需用户手动完成。"
        ));
    }
    if snapshot.failed {
        return Some(
            "MakeMKV 报告「自动 HK 下载已禁用或者失败」。通常仍可继续抓取，但 AACS2/UHD 解密\
             可能受影响。若后续抓取失败，可先关闭本应用，手动做 hosts fail-fast workaround\
             （hk.makemkv.com / download.makemkv.com → 127.0.0.1）后重试，完成后恢复 hosts；\
             应用不会自行修改 hosts 或网络设置。"
                .to_string(),
        );
    }
    if snapshot.attempted && snapshot.state == HkState::Downloading {
        return Some(
            "MakeMKV 已发起 HK（在线解密密钥）下载；若长时间没有任何新进展，抓取页会标记\
             「HK 下载停滞」并给出网络/代理排查与手动 workaround 指引（应用不会自行修改\
             hosts 或网络设置）。"
                .to_string(),
        );
    }
    None
}

/// 从已解析的 `MSG` 历史推断 HK 摘要（信息类命令用：整段日志跑完后一次性判定）。
///
/// `stalled` 的判定条件（保守，避免把「慢但成功」误报成卡死）：
/// - 出现过 3338、未出现 3339；
/// - 命令**整体超时**（`timed_out = true`）；
/// - 总耗时 ≥ `stall_threshold`。
///
/// R63：命令**正常结束**（`timed_out = false`）且出现过 3338 时，说明 HK 阶段已被越过，
/// 状态归为 [`HkState::Completed`]（`downloading = false`），不再展示「正在下载 HK」。
pub fn summarize_messages(
    messages: &[MessageInfo],
    timed_out: bool,
    elapsed: Duration,
    stall_threshold: Duration,
) -> HkSnapshot {
    let mut tracker = HkTracker::marker_only(stall_threshold);
    // 复放 MSG 历史：用递增的「虚拟时间」只为驱动状态机（不依赖真实时钟）。
    let mut virtual_now = Instant::now();
    for message in messages {
        tracker.on_message(message.code, &message.text, virtual_now);
        virtual_now += Duration::from_millis(1);
    }
    let mut snapshot = tracker.snapshot(virtual_now);
    // 3339 只在其后没有其它 HK 活动时才算「最终失败」；这里状态机已保证：
    // 3339 之后的普通消息不会把 Failed 改回 Downloading。
    snapshot.stalled =
        snapshot.attempted && !snapshot.failed && timed_out && elapsed >= stall_threshold;
    snapshot.stall_seen = snapshot.stalled;
    snapshot.silent_for = snapshot.stalled.then_some(elapsed);
    // R63：命令正常结束 = HK 阶段已越过（设置 Completed，避免 downloading 残留误显）。
    if !timed_out && snapshot.attempted && !snapshot.failed {
        snapshot.state = HkState::Completed;
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makemkv::message::MessageInfo;

    fn t0() -> Instant {
        Instant::now()
    }

    fn assert_close(left: Duration, right: Duration) {
        let diff = left.abs_diff(right);
        assert!(diff <= Duration::from_millis(5), "{left:?} vs {right:?}");
    }

    #[test]
    fn message_codes_match_real_logs() {
        // 光盘信息样本中的两条相邻消息。
        assert_eq!(MSG_HK_DOWNLOAD_STARTED, 3338);
        assert_eq!(MSG_HK_DOWNLOAD_FAILED, 3339);
    }

    #[test]
    fn not_attempted_never_stalls() {
        let start = t0();
        let mut tracker = HkTracker::new(Duration::from_secs(35), Some(Duration::from_secs(120)));
        assert_eq!(tracker.state(), HkState::NotAttempted);
        assert!(!tracker.attempted());
        // 即使静默 5 分钟也不判定 HK 停滞（没有 3338 就没有 HK 卡死这回事）。
        assert_eq!(tracker.poll(start + Duration::from_secs(300)), None);
        assert!(!tracker.is_stalled());
        assert!(!tracker.abort_due(start + Duration::from_secs(300)));
        assert!(!tracker.stall_seen());
    }

    #[test]
    fn download_started_then_failure_does_not_stall() {
        let start = t0();
        let mut tracker = HkTracker::with_defaults();
        assert_eq!(
            tracker.on_message(
                3338,
                "正在下载最新 HK 至 C:\\Users\\ExampleUser/.MakeMKV ...",
                start
            ),
            Some(HkSignal::DownloadStarted)
        );
        assert_eq!(tracker.state(), HkState::Downloading);
        assert!(tracker.attempted());
        assert!(tracker.last_message().unwrap().contains("HK"));

        // 真机 info 日志：3338 后很快 3339（自动下载失败/禁用），之后正常继续。
        assert_eq!(
            tracker.on_message(
                3339,
                "自动 HK 下载已禁用或者失败。",
                start + Duration::from_secs(2)
            ),
            Some(HkSignal::DownloadFailed)
        );
        assert!(tracker.is_failed());
        assert_eq!(tracker.state(), HkState::Failed);
        // 失败后即使长时间无输出也不判 stalled（不是「卡死」而是「已知失败」）。
        assert_eq!(tracker.poll(start + Duration::from_secs(600)), None);
        assert!(!tracker.is_stalled());
        assert!(!tracker.abort_due(start + Duration::from_secs(600)));
    }

    #[test]
    fn stalled_after_threshold_once_then_recovered() {
        let start = t0();
        let mut tracker = HkTracker::new(Duration::from_secs(35), Some(Duration::from_secs(120)));
        assert_eq!(
            tracker.on_message(3338, "正在下载最新 HK ...", start),
            Some(HkSignal::DownloadStarted)
        );

        // 34.9s：还没到阈值。
        assert_eq!(tracker.poll(start + Duration::from_millis(34_900)), None);
        assert!(!tracker.is_stalled());
        // 35s：跨阈值 → 只报一次。
        match tracker.poll(start + Duration::from_secs(35)) {
            Some(HkSignal::Stalled { silent_for }) => {
                assert_close(silent_for, Duration::from_secs(35));
            }
            other => panic!("期望 Stalled，得到 {other:?}"),
        }
        assert!(tracker.is_stalled());
        assert!(tracker.stall_seen());
        assert_eq!(
            tracker.poll(start + Duration::from_secs(40)),
            None,
            "只报一次"
        );
        assert!(!tracker.abort_due(start + Duration::from_secs(60)));

        // 恢复输出（如 PRGV）：发 Recovered 并清掉「当前停滞」，但保留 stall_seen。
        // R86 W3：「此前静默」= 从最后一次实际输出（start 的 3338）到本次恢复的 50s，
        // 不是「判定停滞之后又过了 15s」。
        match tracker.observe_activity(start + Duration::from_secs(50)) {
            Some(HkSignal::Recovered { silent_for }) => {
                assert_close(silent_for, Duration::from_secs(50));
            }
            other => panic!("期望 Recovered，得到 {other:?}"),
        }
        assert!(!tracker.is_stalled());
        assert!(tracker.stall_seen());
        assert!(!tracker.abort_due(start + Duration::from_secs(100)));
    }

    #[test]
    fn abort_due_only_for_stalled_downloading_after_timeout() {
        let start = t0();
        let mut tracker = HkTracker::new(Duration::from_secs(35), Some(Duration::from_secs(120)));
        tracker.on_message(3338, "HK", start);
        // 未判定停滞前不 abort。
        assert!(!tracker.abort_due(start + Duration::from_secs(200)));
        tracker.poll(start + Duration::from_secs(35));
        assert!(tracker.is_stalled());
        // 最后一次活动起 119s：未到硬超时。
        assert!(!tracker.abort_due(start + Duration::from_secs(119)));
        assert!(tracker.abort_due(start + Duration::from_secs(120)));
        assert!(tracker.abort_due(start + Duration::from_secs(600)));

        // marker_only：永远不 abort。
        let mut marker = HkTracker::marker_only(Duration::from_secs(35));
        marker.on_message(3338, "HK", start);
        marker.poll(start + Duration::from_secs(35));
        assert!(marker.is_stalled());
        assert!(!marker.abort_due(start + Duration::from_secs(10_000)));
    }

    #[test]
    fn ordinary_activity_does_not_fake_stall() {
        let start = t0();
        let mut tracker = HkTracker::with_defaults();
        tracker.on_message(3338, "HK", start);
        // 每 10s 有输出：永远不 stalled。
        for second in (10..=300).step_by(10) {
            let now = start + Duration::from_secs(second);
            assert_eq!(tracker.poll(now), None);
            tracker.observe_activity(now);
        }
        assert!(!tracker.is_stalled());
        assert!(!tracker.abort_due(start + Duration::from_secs(10_000)));
    }

    #[test]
    fn repeated_3338_is_not_a_recovery_and_keeps_first_message() {
        let start = t0();
        let mut tracker = HkTracker::with_defaults();
        tracker.on_message(3338, "first", start);
        tracker.poll(start + Duration::from_secs(40));
        assert!(tracker.is_stalled());
        // 重复 3338 也算「活动」，会触发恢复（而不是再次 Started）。
        match tracker.on_message(3338, "second", start + Duration::from_secs(45)) {
            Some(HkSignal::Recovered { .. }) => {}
            other => panic!("期望 Recovered，得到 {other:?}"),
        }
        assert_eq!(tracker.last_message(), Some("second"));
        assert!(!tracker.is_stalled());
    }

    #[test]
    fn summarize_messages_flags_stall_only_on_timeout_without_3339() {
        let stalled_msgs = vec![MessageInfo::new(
            3338,
            0,
            "正在下载最新 HK 至 C:\\Users\\ExampleUser/.MakeMKV ...",
            vec![],
        )];
        let snapshot = summarize_messages(
            &stalled_msgs,
            true,
            Duration::from_secs(90),
            DEFAULT_STALL_THRESHOLD,
        );
        assert!(snapshot.attempted);
        assert!(!snapshot.failed);
        assert!(snapshot.stalled, "超时 + 3338 + 无 3339 → stalled");
        assert_eq!(snapshot.silent_for, Some(Duration::from_secs(90)));

        // 命令成功（未超时）：即使只有 3338 也不 marking stalled。
        let ok = summarize_messages(
            &stalled_msgs,
            false,
            Duration::from_secs(5),
            DEFAULT_STALL_THRESHOLD,
        );
        assert!(ok.attempted);
        assert!(!ok.stalled);

        // 3338+3339：已知失败，不是卡死。
        let failed_msgs = vec![
            MessageInfo::new(3338, 0, "正在下载最新 HK ...", vec![]),
            MessageInfo::new(3339, 0, "自动 HK 下载已禁用或者失败。", vec![]),
        ];
        let failed = summarize_messages(
            &failed_msgs,
            true,
            Duration::from_secs(90),
            DEFAULT_STALL_THRESHOLD,
        );
        assert!(failed.attempted);
        assert!(failed.failed);
        assert!(!failed.stalled);

        // 没有 HK 消息：不算尝试。
        let none = summarize_messages(&[], true, Duration::from_secs(90), DEFAULT_STALL_THRESHOLD);
        assert!(!none.attempted);
        assert!(!none.stalled);
    }

    #[test]
    fn progress_after_3338_marks_completed_and_never_stalls() {
        // R63 Blocking A：3338 成功后没有 3339，但开始出现盘片进度 → Completed；
        // 之后长时间静默（划痕重试/刷盘）不得再误报停滞或硬失败。
        let start = t0();
        let mut tracker = HkTracker::with_defaults();
        assert_eq!(
            tracker.on_message(3338, "HK", start),
            Some(HkSignal::DownloadStarted)
        );
        assert_eq!(tracker.state(), HkState::Downloading);
        assert_eq!(tracker.mark_completed(start + Duration::from_secs(2)), None);
        assert_eq!(tracker.state(), HkState::Completed);
        assert_eq!(tracker.state().as_str(), "completed");
        assert!(tracker.attempted());
        assert!(!tracker.is_failed());
        // 300s 无输出也不再判停滞/abort（Downloading 之外的正常抓盘静默）。
        assert_eq!(tracker.poll(start + Duration::from_secs(302)), None);
        assert!(!tracker.is_stalled());
        assert!(!tracker.abort_due(start + Duration::from_secs(302)));
        let snapshot = tracker.snapshot(start + Duration::from_secs(302));
        assert_eq!(snapshot.state, HkState::Completed);
        assert!(!snapshot.stalled);
        assert!(
            guidance_for(&snapshot).is_none(),
            "已越过 HK 后不应再展示「正在下载」指引"
        );
    }

    #[test]
    fn completed_after_stall_emits_one_recovery() {
        // R63：3338 → 停滞横幅 → 出现进度进入 Completed 时必须发一次恢复信号（清横幅）。
        let start = t0();
        let mut tracker = HkTracker::new(Duration::from_secs(35), Some(Duration::from_secs(120)));
        tracker.on_message(3338, "HK", start);
        tracker.poll(start + Duration::from_secs(36));
        assert!(tracker.is_stalled());
        // R86 W3：silent_for 从最后一次实际输出（start）到本次恢复（40s）共 40s，
        // 旧实现从判定停滞时刻（36s）起算只报 4s。
        match tracker.mark_completed(start + Duration::from_secs(40)) {
            Some(HkSignal::Recovered { silent_for }) => {
                assert_close(silent_for, Duration::from_secs(40));
            }
            other => panic!("期望 Recovered，得到 {other:?}"),
        }
        assert!(!tracker.is_stalled());
        assert!(tracker.stall_seen(), "曾停滞标记保留供 UI 提示");
        assert_eq!(tracker.state(), HkState::Completed);
        // 只发一次：再次 mark_completed 无信号。
        assert_eq!(
            tracker.mark_completed(start + Duration::from_secs(41)),
            None
        );
    }

    #[test]
    fn recovered_silent_for_is_full_silence_not_since_stall_detection() {
        // R86 W3 回归：3338 在 t0，静默 36s 后判定停滞，40s 时恢复输出 →
        // UI「此前静默 Ns」必须是 40s（真实静默），不是 4s（判定后的时长）。
        let start = t0();
        let mut tracker = HkTracker::new(Duration::from_secs(35), Some(Duration::from_secs(120)));
        tracker.on_message(3338, "HK", start);
        assert!(matches!(
            tracker.poll(start + Duration::from_secs(36)),
            Some(HkSignal::Stalled { .. })
        ));
        match tracker.observe_activity(start + Duration::from_secs(40)) {
            Some(HkSignal::Recovered { silent_for }) => {
                assert_close(silent_for, Duration::from_secs(40));
            }
            other => panic!("期望 Recovered，得到 {other:?}"),
        }

        // MSG 路径（on_message 内部先 observe_activity）同样按最后一次活动起算：
        // 3338 @0 → 停滞 @36 → 恢复 MSG @45 → 45s（旧实现 9s）。
        let mut tracker = HkTracker::new(Duration::from_secs(35), Some(Duration::from_secs(120)));
        tracker.on_message(3338, "HK", start);
        tracker.poll(start + Duration::from_secs(36));
        match tracker.on_message(3007, "已开始处理源文件", start + Duration::from_secs(45))
        {
            Some(HkSignal::Recovered { silent_for }) => {
                assert_close(silent_for, Duration::from_secs(45));
            }
            other => panic!("期望 Recovered，得到 {other:?}"),
        }
    }

    #[test]
    fn summarize_marks_completed_when_info_finishes_normally() {
        let messages = vec![MessageInfo::new(3338, 0, "正在下载最新 HK ...", vec![])];
        // 正常结束（未超时）→ Completed，不再显示下载中。
        let ok = summarize_messages(
            &messages,
            false,
            Duration::from_secs(9),
            DEFAULT_STALL_THRESHOLD,
        );
        assert_eq!(ok.state, HkState::Completed);
        assert!(ok.attempted);
        assert!(!ok.stalled);
        assert!(!ok.failed);
        let downloading = crate::makemkv::titles::HkDownloadDto::from_snapshot(&ok);
        assert!(
            !downloading.downloading,
            "正常结束后不得再显示「正在下载 HK」"
        );
        assert!(downloading.guidance.is_none());
        // 超时（无 3339）仍是 stalled，不误归 Completed。
        let timed_out = summarize_messages(
            &messages,
            true,
            Duration::from_secs(90),
            DEFAULT_STALL_THRESHOLD,
        );
        assert_eq!(timed_out.state, HkState::Downloading);
        assert!(timed_out.stalled);
    }

    #[test]
    fn stall_threshold_bounds_match_requirement() {
        // 需求：30–45s 无进展判定 stalled；默认值必须落在区间内。
        assert!(DEFAULT_STALL_THRESHOLD >= MIN_STALL_THRESHOLD);
        assert!(DEFAULT_STALL_THRESHOLD <= MAX_STALL_THRESHOLD);
        assert!(DEFAULT_ABORT_AFTER > DEFAULT_STALL_THRESHOLD);
        assert!(MIN_ABORT_AFTER > MAX_STALL_THRESHOLD);
    }

    #[test]
    fn guidance_never_suggests_automatic_network_changes() {
        let start = t0();
        // stalled
        let mut tracker = HkTracker::with_defaults();
        tracker.on_message(3338, "HK", start);
        tracker.poll(start + Duration::from_secs(40));
        let stalled = tracker.snapshot(start + Duration::from_secs(40));
        let text = guidance_for(&stalled).expect("stalled 必须有指引");
        assert!(text.contains("不会自行修改 hosts"), "{text}");
        assert!(text.contains("取消本次操作"), "{text}");
        assert!(text.contains("hk.makemkv.com"), "{text}");

        // failed
        tracker.on_message(3339, "auto HK disabled", start + Duration::from_secs(41));
        let failed = tracker.snapshot(start + Duration::from_secs(42));
        let text = guidance_for(&failed).expect("failed 必须有指引");
        assert!(text.contains("通常仍可继续"), "{text}");
        assert!(text.contains("不会自行修改 hosts"), "{text}");

        // attempted 但未异常
        let mut downloading = HkTracker::with_defaults();
        downloading.on_message(3338, "HK", start);
        let snapshot = downloading.snapshot(start + Duration::from_secs(1));
        assert!(guidance_for(&snapshot).unwrap().contains("下载停滞"));

        // 没有 HK → 无指引。
        assert!(guidance_for(&HkSnapshot::default()).is_none());

        // workaround 片段只包含 hosts 行（供用户手动复制）。
        assert!(HOSTS_WORKAROUND.contains("127.0.0.1 hk.makemkv.com"));
        assert!(HOSTS_WORKAROUND.contains("127.0.0.1 download.makemkv.com"));
    }
}
