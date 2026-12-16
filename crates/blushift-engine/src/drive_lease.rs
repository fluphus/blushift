//! 进程级「每光驱设备租约」（R56）——同盘并发的唯一互斥点。
//!
//! ## 背景
//! 同盘并发限制：mpv + libmmbd 播放 UHD 时并发
//! `makemkvcon info` 同一光驱 → MakeMKV 挂起 >300s。物理设备争用不能依赖两个进程各自
//! 重试解决，必须在产品层强制**每盘互斥**：播放、抓取、备份、读盘类探测在访问光驱前先
//! 申请该盘符的租约；同一光驱同一时间只允许一个持有者，不同光驱互相独立（可并行）。
//!
//! ## 语义
//! - **进程级单例**：生产路径统一用 [`DriveLeaseManager::global`]；测试用
//!   [`DriveLeaseManager::new`] 构造隔离实例（纯逻辑，不访问任何设备）。
//! - [`LeaseKind`]：`playback` / `cd_rip` / `bd_rip` / `backup` / `probe`。同一盘符上**所有
//!   kind 互斥**（物理争用与业务类型无关）；不同盘符互不影响。
//! - [`LeasePolicy`]：默认 [`LeasePolicy::Reject`]（立即失败，产品路径使用）；
//!   [`LeasePolicy::Wait`] 带超时排队（`Condvar` 唤醒），为「排队等播放结束」策略预留。
//! - 失败：稳定错误码 `[DRIVE_BUSY]` + 占用者信息（kind / job id / pid / 已持有时长）与
//!   可操作建议；非法盘符返回 `[DRIVE_INVALID]`。
//! - RAII：[`DriveLease`] 在 `Drop` 时释放（命令失败/取消/线程 panic 路径自动回收）；内部按
//!   `(盘符, token)` 精确释放——**过期/重复释放安全**，不会误删后来者的租约。
//! - 占用者信息可在持有期间更新（[`DriveLease::set_pid`] / [`DriveLease::set_job_id`]），
//!   冲突错误文案能直接定位到播放进程或抓轨任务。
//!
//! ## 跨进程互斥（R120 P0-3，审计 R119 §4.3/§4.6）
//! 进程内租约表只能约束**本进程**：第二个 app 实例、或上一个实例残留但本实例看不见的进程，
//! 都不在表里。R120 在进程内租约之外再叠加一层 **跨进程命名锁**
//! （Windows `Local\Blushift.Drive.<letter>` 命名互斥 / Linux 真实 `flock` 文件锁，见
//! [`crate::win_named_lock`]，只含盘符/槽位、不泄漏路径）：
//! - 获取顺序：先检查进程内租约表（保持原有 `[DRIVE_BUSY]` 语义/优先级不变），表空闲时再
//!   获取命名锁；已被占用 → 稳定错误码 `[DRIVE_BUSY_CROSS_PROCESS]`；
//! - RAII：命名锁句柄/文件存放在 [`DriveLease`] 内，租约 `Drop` 时随进程内记录一起释放；
//! - 崩溃/强杀兜底：进程退出时内核自动关闭句柄/fd → 锁自动释放（不会留下永久锁）；
//! - 只对**物理盘符/槽位**申请；ISO/目录不经过本管理器；命名锁创建失败（异常）时降级为仅
//!   进程内互斥并记录警告（不阻断正常业务）。
//!
//! ## 测试边界
//! 本模块单测跑**纯逻辑 + std 线程/Condvar + 命名互斥子进程 helper**，不访问真实光驱、
//! 不启动任何外部程序（跨进程 helper 复用测试二进制自身，见 [`crate::win_named_lock`]）。
//!
//! 模块级 `allow(dead_code)`：`bd_rip`/`backup`/`active_leases` 等接口是给 M2 抓取
//! 编排预留的公共面（R56 只接线 playback/cd_rip/probe），避免逐项 allow 淹没信息。

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use blushift_core::linux_sys;

use crate::win_named_lock::{drive_lock_name, NamedLock};

/// 设备租约的业务类型（同一盘符上互斥）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeaseKind {
    /// 播放（mpv + libmmbd/libbluray；`bd://`/`dvd://`/光驱路径）。
    Playback,
    /// CD 音频抓轨（cyanrip 读盘）。
    CdRip,
    /// 蓝光/DVD 抓取（MakeMKV；M2 接线，当前仅类型预留）。
    BdRip,
    /// 整盘备份（MakeMKV backup；R79 已接线：`makemkv_backup_start` 在源为物理盘/`dev:`
    /// 设备时持有该租约直到任务结束/取消）。
    Backup,
    /// 读盘类只读探测（SPTI INQUIRY / READ TOC 等；短暂持有）。
    Probe,
}

impl LeaseKind {
    /// 稳定小写标识（日志/诊断用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playback => "playback",
            Self::CdRip => "cd_rip",
            Self::BdRip => "bd_rip",
            Self::Backup => "backup",
            Self::Probe => "probe",
        }
    }

    /// 中文标签（冲突错误/UI 可直接展示）。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Playback => "播放",
            Self::CdRip => "CD 抓取",
            Self::BdRip => "蓝光抓取",
            Self::Backup => "备份",
            Self::Probe => "探测",
        }
    }

    /// 冲突时的可操作建议（按占用者类型给出）。
    fn stop_hint_zh(self) -> &'static str {
        match self {
            Self::Playback => "请先停止播放后重试",
            Self::CdRip | Self::BdRip | Self::Backup => "请等待抓取完成或取消抓取后重试",
            Self::Probe => "请等待探测结束后重试",
        }
    }
}

/// 租约申请策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeasePolicy {
    /// 立即失败（默认；产品路径使用）。
    Reject,
    /// 排队等待，超过 `timeout` 仍被占用则失败。
    Wait {
        /// 最长等待时间。
        timeout: Duration,
    },
}

/// `Wait` 策略的等待上限（R60 Minor 8：`Instant::now() + Duration::MAX` 会 panic）。
///
/// 业务上排队等一盘播放/抓取结束不需要超过一天；超长 timeout 在这里安全钳制。
const MAX_WAIT_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

impl LeasePolicy {
    /// 立即失败策略。
    pub const fn reject() -> Self {
        Self::Reject
    }

    /// 带超时的排队策略。
    pub const fn wait(timeout: Duration) -> Self {
        Self::Wait { timeout }
    }

    fn timeout(self) -> Option<Duration> {
        match self {
            Self::Reject => None,
            Self::Wait { timeout } => Some(timeout),
        }
    }
}

/// 当前持有一个盘符租约的占用者信息（快照，可克隆）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseOwner {
    kind: LeaseKind,
    job_id: Option<String>,
    pid: Option<u32>,
    /// 任务描述（R78：如「播放 UHD 菜单」「BD 抓取 3 个标题」；冲突文案帮助定位「任务」）。
    note: Option<String>,
    started_at: Instant,
}

impl LeaseOwner {
    /// 租约类型。
    pub fn kind(&self) -> LeaseKind {
        self.kind
    }

    /// 关联任务 id（抓轨用）。
    pub fn job_id(&self) -> Option<&str> {
        self.job_id.as_deref()
    }

    /// 关联进程 id（播放用）。
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// 任务描述（R78：诊断/冲突 UI；如「播放 UHD 菜单」「BD 抓取 job: …」）。
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    /// 已持有时长（错误文案用）。
    pub fn held_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started_at)
    }

    /// 占用者描述（错误文案；如 `pid 1234，已持续 3s`）。
    ///
    /// R60 Minor 9：**不重复拼占用者类型**——外层 [`DriveBusyError::message`] 已输出
    /// `正被「播放」占用（…）`，旧实现会得到 `「播放」占用（「播放」pid 1234…）`。
    ///
    /// R78：`note`（任务描述）以 `；任务「…」` 追加，让同盘冲突文案同时包含
    /// **盘符 / 占用类型 / 任务**。
    pub fn describe(&self, now: Instant) -> String {
        let held = format_duration(self.held_for(now));
        let mut parts: Vec<String> = Vec::new();
        match (self.pid, self.job_id.as_deref()) {
            (Some(pid), Some(job)) => parts.push(format!("pid {pid}，jobId {job}")),
            (Some(pid), None) => parts.push(format!("pid {pid}")),
            (None, Some(job)) => parts.push(format!("jobId {job}")),
            (None, None) => {}
        }
        if let Some(note) = &self.note {
            parts.push(format!("任务「{note}」"));
        }
        parts.push(format!("已持续 {held}"));
        parts.join("，")
    }
}

/// 租约申请失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveLeaseError {
    /// 目标光驱已被**本进程**其它持有者占用（`[DRIVE_BUSY]`）。
    Busy(DriveBusyError),
    /// R120：目标光驱已被**其它进程/实例**通过命名互斥占用（`[DRIVE_BUSY_CROSS_PROCESS]`）。
    ///
    /// 审计 R119 §7-P0-3：进程内租约表对第二个 app 实例/残留进程不可见，需要跨进程互斥层。
    BusyCrossProcess(DriveCrossProcessBusyError),
    /// 盘符非法（`[DRIVE_INVALID]`）。
    InvalidDrive(char),
}

impl DriveLeaseError {
    /// 稳定错误码（不含方括号；`[CODE]` 前缀由 [`Display`] 生成）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Busy(_) => "DRIVE_BUSY",
            Self::BusyCrossProcess(_) => "DRIVE_BUSY_CROSS_PROCESS",
            Self::InvalidDrive(_) => "DRIVE_INVALID",
        }
    }

    /// 是否为跨进程互斥冲突（调用方可据此给出「关闭另一个实例」的专项提示）。
    pub fn is_cross_process(&self) -> bool {
        matches!(self, Self::BusyCrossProcess(_))
    }

    /// 错误文本（`[CODE] 中文说明`，与命令层错误格式一致）。
    pub fn message(&self) -> String {
        match self {
            Self::Busy(busy) => busy.message(),
            Self::BusyCrossProcess(busy) => busy.message(),
            Self::InvalidDrive(drive) => {
                #[cfg(windows)]
                let accepted = "A-Z 字母（可带冒号，如 \"F\" / \"F:\"）";
                #[cfg(not(windows))]
                let accepted =
                    "A-Z 字母（Windows 兼容）、Linux 槽位 0-9 / a-z，或 /dev/srN、srN";
                format!("[DRIVE_INVALID] 非法盘符 {drive:?}：设备租约只接受 {accepted}")
            }
        }
    }
}

impl fmt::Display for DriveLeaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for DriveLeaseError {}

/// 光驱被占用错误：携带盘符、申请类型与占用者快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveBusyError {
    drive: char,
    requested: LeaseKind,
    owner: LeaseOwner,
}

impl DriveBusyError {
    /// 目标盘符（大写）。
    pub fn drive(&self) -> char {
        self.drive
    }

    /// 本次申请的类型。
    pub fn requested(&self) -> LeaseKind {
        self.requested
    }

    /// 当前占用者快照。
    pub fn owner(&self) -> &LeaseOwner {
        &self.owner
    }

    /// 错误文本：`[DRIVE_BUSY] 光驱 F: 正被「播放」占用（pid 1234，已持续 3s）；请先停止播放后重试`。
    ///
    /// R60 Minor 9：占用者类型只在这里出现一次（`describe()` 不再拼类型名）。
    /// 盘符统一经 [`blushift_core::linux_sys::display_drive_slot`] 展示：Windows `F:`，
    /// Linux `"/dev/sr0"`。
    pub fn message(&self) -> String {
        let now = Instant::now();
        format!(
            "[DRIVE_BUSY] 光驱 {} 正被「{}」占用（{}）；{}",
            linux_sys::display_drive_slot(self.drive),
            self.owner.kind.label_zh(),
            self.owner.describe(now),
            self.owner.kind.stop_hint_zh()
        )
    }
}

impl fmt::Display for DriveBusyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for DriveBusyError {}

/// 光驱被**其它进程/实例**占用错误（R120 跨进程命名互斥层）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveCrossProcessBusyError {
    drive: char,
    requested: LeaseKind,
}

impl DriveCrossProcessBusyError {
    /// 目标盘符（大写）。
    pub fn drive(&self) -> char {
        self.drive
    }

    /// 本次申请的类型。
    pub fn requested(&self) -> LeaseKind {
        self.requested
    }

    /// 本次使用的命名互斥名（只含固定前缀 + 盘符，不含路径）。
    pub fn mutex_name(&self) -> String {
        drive_lock_name(self.drive).unwrap_or_default()
    }

    /// 错误文本：`[DRIVE_BUSY_CROSS_PROCESS] 光驱 F: 正被另一个 Blushift 实例/进程占用…`。
    pub fn message(&self) -> String {
        format!(
            "[DRIVE_BUSY_CROSS_PROCESS] 光驱 {} 正被另一个 Blushift 实例或残留进程占用\
             （本次请求「{}」；跨进程命名互斥 `{}`，占用进程退出/任务结束后由内核自动释放）；\
             请关闭其它 Blushift 实例或等待其任务结束后重试",
            linux_sys::display_drive_slot(self.drive),
            self.requested.label_zh(),
            self.mutex_name()
        )
    }
}

impl fmt::Display for DriveCrossProcessBusyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for DriveCrossProcessBusyError {}

/// 把盘符/槽位规范化（纯函数；非法返回 `None`）。
///
/// - **Windows**：只接受 `A-Z` 字母，`F`/`f` 归一为 `F`；
/// - **Linux**：接受 `A-Z`（Windows 兼容）、`0-9` 与 `a-z`（`sr0..sr35` 槽位，大小写敏感：
///   `'a'` = sr10，绝不能折叠成 `'A'`）。
pub fn normalize_drive(drive: char) -> Option<char> {
    #[cfg(windows)]
    {
        let upper = drive.to_ascii_uppercase();
        upper.is_ascii_alphabetic().then_some(upper)
    }
    #[cfg(not(windows))]
    {
        match drive {
            'A'..='Z' | '0'..='9' | 'a'..='z' => Some(drive),
            _ => None,
        }
    }
}

/// Linux：把 `/dev/srN` / `srN` / 裸槽位字符解析为 Linux 槽位字符。
///
/// 只接受「光驱根」：`/dev/sr0`、`/dev/sr0/`、`sr0`、`0`、`a`；**不接受**光驱上的子路径
/// （`/dev/sr0/BDMV/...` 是目录/ISO 类播放，不占整设备租约）。
#[cfg(not(windows))]
fn linux_slot_from_root(value: &str) -> Option<char> {
    let trimmed = value.trim();
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let name = trimmed.strip_prefix("/dev/").unwrap_or(trimmed);
    if name.starts_with('/') {
        return None;
    }
    // `srN` / 纯数字（`sr_index_from_name` 也接受裸数字）。
    if let Some(index) = linux_sys::sr_index_from_name(name) {
        return linux_sys::slot_char_for_sr(index);
    }
    // 单个槽位字符：`0..9` / `a..z`（`A..Z` 由下面 Windows 兼容分支处理）。
    let mut chars = trimmed.chars();
    match (chars.next(), chars.next()) {
        (Some(slot), None) => linux_sys::sr_index_from_slot(slot).map(|_| slot),
        _ => None,
    }
}

/// 解析「光驱根」字符串为盘符/槽位（纯函数）：只接受根本身，**不接受带子路径的值**。
///
/// - Windows（保持原契约）：`"F"` / `"F:"` / `"f:\\"` / `"F:/"`（mpv `--bluray-device=F:` 的
///   常见写法）、`"\\\\.\\F:"` / `"\\\\?\\F:"`（Win32 设备/verbatim 设备路径）；
/// - Linux（`#[cfg(not(windows))]`）：额外接受 `"/dev/sr0"` / `"sr0"` / `"0"` / `"a"`，
///   返回 Linux 槽位字符（`'0'..='9'` / `'a'..='z'`）；`"A".."Z"` 仍按 Windows 兼容盘符处理。
/// - 拒绝：`"F:\\Movies\\disc"`（HDD 上的 BDMV 目录，不是整设备访问）、`"D:/iso/a.iso"`、
///   UNC 路径、非字母/槽位字符；也拒绝**无冒号**的 Windows 写法（`"F/"` / `"f\\"`）——
///   R60 Minor 7 修正：旧实现把它们误判成光驱根。
///
/// 供 `player_start` 从 url/extra_args 解析播放设备；是否真的是**光驱**由调用方确认后再申请租约。
pub fn parse_drive_root(value: &str) -> Option<char> {
    let trimmed = value.trim();
    #[cfg(not(windows))]
    if let Some(slot) = linux_slot_from_root(trimmed) {
        return Some(slot);
    }
    // R60 Major 4：支持 `\\.\F:` / `\\?\F:` 设备路径前缀（Windows 整设备写法）。
    let trimmed = trimmed
        .strip_prefix(r"\\.\")
        .or_else(|| trimmed.strip_prefix(r"\\?\"))
        .unwrap_or(trimmed);
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let rest = chars.as_str();
    // R60 Minor 7：只允许「裸盘符」或「盘符:」+ 单个根分隔符；`F/`、`f\` 等无冒号写法不是
    // 光驱根（可能是相对目录），必须拒绝。
    if !(rest.is_empty() || matches!(rest, ":" | ":\\" | ":/")) {
        return None;
    }
    if rest.is_empty() {
        normalize_drive(first)
    } else {
        // 带冒号的写法明确是 Windows 盘符（Linux 上 `f` 是槽位 sr15，`f:` 仍是盘符 `F`）。
        Some(first.to_ascii_uppercase())
    }
}

/// 格式化时长（秒级；错误文案用）。
fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m{}s", seconds / 60, seconds % 60)
    }
}

/// 单个盘符的租约记录。
#[derive(Debug)]
struct LeaseRecord {
    token: u64,
    owner: LeaseOwner,
}

/// 租约表（只在短暂临界区内访问）。
#[derive(Debug, Default)]
struct LeaseState {
    leases: BTreeMap<char, LeaseRecord>,
    next_token: u64,
}

/// 共享内部状态：租约表 + 等待释放的 Condvar。
#[derive(Debug, Default)]
struct LeaseInner {
    state: Mutex<LeaseState>,
    released: Condvar,
}

impl LeaseInner {
    /// 按精确 `(盘符, token)` 释放（幂等；过期 token 不会误删后来者的租约）。
    ///
    /// R60 Nit 2：`DriveLease::Drop` 直接走这里，不再为每次释放 `Arc::clone` 一个管理器视图。
    fn release_token(&self, drive: char, token: u64) {
        let removed = {
            let mut state = lock_state(self);
            let matched = state
                .leases
                .get(&drive)
                .is_some_and(|record| record.token == token);
            if matched {
                state.leases.remove(&drive);
            }
            matched
        };
        if removed {
            self.released.notify_all();
        }
    }
}

/// 进程级设备租约管理器（可克隆；全部克隆共享同一张租约表）。
///
/// 生产路径统一用 [`DriveLeaseManager::global`]（**带跨进程命名互斥**）；单测构造隔离实例
/// （默认仅进程内，避免并行测试之间通过同名 Win32 对象互相干扰）。
#[derive(Debug, Clone)]
pub struct DriveLeaseManager {
    inner: Arc<LeaseInner>,
    /// R120：跨进程命名互斥前缀（`None` = 仅进程内）。生产单例固定为
    /// [`crate::win_named_lock::DRIVE_LOCK_PREFIX`]；隔离实例在单测里用独立前缀。
    cross_process_prefix: Option<Arc<str>>,
}

impl Default for DriveLeaseManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DriveLeaseManager {
    /// 构造隔离实例（不访问设备；单测/嵌入式使用；**仅进程内互斥**）。
    ///
    /// 单测/嵌入式实例不参与生产命名互斥，避免单元测试并行运行时通过
    /// `Local\Blushift.Drive.<letter>` 互相干扰；需要跨进程互斥的隔离实例用
    /// [`DriveLeaseManager::with_cross_process_prefix`]（单测）。
    pub fn new() -> Self {
        Self {
            inner: Arc::new(LeaseInner::default()),
            cross_process_prefix: None,
        }
    }

    /// 进程级单例（播放/CD 抓取/探测/抓取/备份命令共用；**含跨进程命名互斥**）。
    pub fn global() -> &'static DriveLeaseManager {
        static GLOBAL: OnceLock<DriveLeaseManager> = OnceLock::new();
        GLOBAL.get_or_init(|| Self {
            inner: Arc::new(LeaseInner::default()),
            cross_process_prefix: Some(Arc::from(crate::win_named_lock::DRIVE_LOCK_PREFIX)),
        })
    }

    /// 构造**带跨进程命名互斥**的隔离实例（仅单测；`prefix` 形如
    /// `Local\BlushiftTest.Drive.`，须以分隔符结尾）。
    #[cfg(test)]
    pub(crate) fn with_cross_process_prefix(prefix: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(LeaseInner::default()),
            cross_process_prefix: Some(Arc::from(prefix.into())),
        }
    }

    /// 跨进程命名互斥前缀（诊断/单测断言；`None` = 仅进程内）。
    #[cfg(test)]
    pub(crate) fn cross_process_prefix(&self) -> Option<&str> {
        self.cross_process_prefix.as_deref()
    }

    /// 申请 `drive` 的租约（进程内互斥 + R120 跨进程命名互斥）。
    ///
    /// 获取顺序：先检查**进程内**租约表（保持 R56 语义/优先级：同进程冲突仍是 `[DRIVE_BUSY]`
    /// 且带占用者信息）；进程内空闲时再获取 `Local\Blushift.Drive.<letter>` 命名互斥
    /// （仅 [`DriveLeaseManager::global`] / 跨进程隔离实例；失败 → `[DRIVE_BUSY_CROSS_PROCESS]`）。
    ///
    /// # 错误
    /// - 本进程其它持有者占用：`[DRIVE_BUSY]`（含占用者信息）；
    /// - 其它进程/实例占用：`[DRIVE_BUSY_CROSS_PROCESS]`；
    /// - 盘符非法：`[DRIVE_INVALID]`。
    pub fn acquire(
        &self,
        drive: char,
        kind: LeaseKind,
        policy: LeasePolicy,
    ) -> Result<DriveLease, DriveLeaseError> {
        let Some(drive) = normalize_drive(drive) else {
            return Err(DriveLeaseError::InvalidDrive(drive));
        };
        // R60 Minor 8：`Instant::now() + timeout` 对超大 `Duration`（如 `Duration::MAX`）会
        // panic。等待上限钳制到约一天（业务上不需要更长的排队），`checked_add` 兜底为立即失败。
        let deadline = match policy.timeout() {
            None => None,
            Some(timeout) => Some(
                Instant::now()
                    .checked_add(timeout.min(MAX_WAIT_TIMEOUT))
                    .unwrap_or_else(Instant::now),
            ),
        };
        let mut state = lock_state(&self.inner);
        loop {
            if let Some(record) = state.leases.get(&drive) {
                let busy = DriveLeaseError::Busy(DriveBusyError {
                    drive,
                    requested: kind,
                    owner: record.owner.clone(),
                });
                let Some(deadline) = deadline else {
                    return Err(busy);
                };
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(busy);
                };
                if remaining.is_zero() {
                    return Err(busy);
                }
                // SAFETY（逻辑）：Condvar 只在本函数持锁期间等待；被唤醒后重新检查租约表。
                let (guard, _timed_out) = self
                    .inner
                    .released
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state = guard;
                continue;
            }
            // 进程内租约表空闲：尝试跨进程命名互斥（不改变上面进程内冲突的语义/优先级）。
            let named = match self.try_acquire_cross_process(drive, kind) {
                Ok(named) => named,
                Err(error) => {
                    // `Wait` 策略：跨进程占用时在 deadline 内有界重试（不持锁睡眠）；Reject 立即失败。
                    let retry_deadline = match &error {
                        DriveLeaseError::BusyCrossProcess(_) => deadline,
                        _ => None,
                    };
                    let Some(retry_deadline) = retry_deadline else {
                        return Err(error);
                    };
                    let Some(remaining) =
                        retry_deadline.checked_duration_since(Instant::now())
                    else {
                        return Err(error);
                    };
                    if remaining.is_zero() {
                        return Err(error);
                    }
                    drop(state);
                    std::thread::sleep(remaining.min(Duration::from_millis(50)));
                    state = lock_state(&self.inner);
                    continue;
                }
            };
            let token = state.next_token;
            state.next_token = state.next_token.wrapping_add(1);
            let owner = LeaseOwner {
                kind,
                job_id: None,
                pid: None,
                note: None,
                started_at: Instant::now(),
            };
            state.leases.insert(drive, LeaseRecord { token, owner });
            return Ok(DriveLease {
                inner: Arc::clone(&self.inner),
                drive,
                token,
                named,
            });
        }
    }

    /// 尝试获取 `drive` 的跨进程命名互斥（进程内租约表已确认空闲后调用）。
    ///
    /// - 未启用跨进程层（隔离实例）→ `Ok(None)`；
    /// - 获取成功 → `Ok(Some(lock))`（随 [`DriveLease`] Drop 释放）；
    /// - 其它进程/实例已持有 → `Err(BusyCrossProcess)`；`Wait` 策略会在 deadline 内反复
    ///   重试（不持有租约表锁等待）；
    /// - 命名互斥创建异常（权限/系统限制）→ 记录警告并降级为仅进程内互斥（`Ok(None)`）。
    fn try_acquire_cross_process(
        &self,
        drive: char,
        kind: LeaseKind,
    ) -> Result<Option<NamedLock>, DriveLeaseError> {
        let Some(prefix) = self.cross_process_prefix.as_deref() else {
            return Ok(None);
        };
        debug_assert!(
            prefix.ends_with('.'),
            "跨进程命名空间前缀必须以 '.' 结尾：{prefix:?}"
        );
        // 生产前缀固定为 `Local\Blushift.Drive.`（只追加盘符字母，不泄漏任何路径）。
        let name = format!("{prefix}{drive}");
        match NamedLock::try_acquire(&name) {
            Ok(Some(lock)) => Ok(Some(lock)),
            Ok(None) => Err(DriveLeaseError::BusyCrossProcess(
                DriveCrossProcessBusyError {
                    drive,
                    requested: kind,
                },
            )),
            Err(error) => {
                // 降级：跨进程互斥不可用（不阻断主业务；进程内租约仍然生效）。
                eprintln!(
                    "[drive_lease][warn] 跨进程命名互斥 `{name}` 创建失败（降级为仅进程内互斥）：{error}"
                );
                Ok(None)
            }
        }
    }

    /// 按精确 `(盘符, token)` 释放（幂等；过期 token 不会误删后来者的租约）。
    fn release_token(&self, drive: char, token: u64) {
        self.inner.release_token(drive, token);
    }

    /// 当前占用者快照（无占用返回 `None`）。
    pub fn owner(&self, drive: char) -> Option<LeaseOwner> {
        let drive = normalize_drive(drive)?;
        lock_state(&self.inner)
            .leases
            .get(&drive)
            .map(|record| record.owner.clone())
    }

    /// 该盘符是否被占用。
    pub fn is_leased(&self, drive: char) -> bool {
        self.owner(drive).is_some()
    }

    /// 所有活动租约（盘符升序；诊断/冲突 UI 用）。
    pub fn active_leases(&self) -> Vec<(char, LeaseOwner)> {
        lock_state(&self.inner)
            .leases
            .iter()
            .map(|(drive, record)| (*drive, record.owner.clone()))
            .collect()
    }

    /// 活动租约数量。
    pub fn len(&self) -> usize {
        lock_state(&self.inner).leases.len()
    }

    /// 是否没有任何活动租约。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 取租约表锁（中毒恢复：租约表不是安全边界，一次 panic 不应永久锁死光驱）。
fn lock_state(inner: &LeaseInner) -> MutexGuard<'_, LeaseState> {
    inner
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 已申请的单个盘符租约（RAII）。`Drop` 时释放；可安全提前 `drop`。
#[derive(Debug)]
pub struct DriveLease {
    inner: Arc<LeaseInner>,
    drive: char,
    token: u64,
    /// R120：跨进程命名互斥句柄（`None` = 隔离实例/降级；Drop 时随租约关闭 → 自动释放）。
    #[allow(dead_code)]
    // 只用于 Drop 释放/生命周期持有；不直接读取（dead_code 分析看不到 Drop 隐式使用）。
    named: Option<NamedLock>,
}

impl DriveLease {
    /// 租约对应的盘符（大写）。
    pub fn drive(&self) -> char {
        self.drive
    }

    /// 本次租约的唯一 token（诊断用）。
    pub fn token(&self) -> u64 {
        self.token
    }

    /// 当前占用者快照（含持有期间更新的 pid/jobId）。
    pub fn owner(&self) -> Option<LeaseOwner> {
        let drive = self.drive;
        let token = self.token;
        lock_state(&self.inner)
            .leases
            .get(&drive)
            .filter(|record| record.token == token)
            .map(|record| record.owner.clone())
    }

    /// 更新关联进程 id（播放 start 拉到 mpv 后调用；用于冲突文案）。
    pub fn set_pid(&self, pid: u32) {
        self.update_owner(|owner| owner.pid = Some(pid));
    }

    /// 清空关联进程 id（R60 Nit 3：同盘 Reuse 重启期间旧 mpv 已退出、新 mpv 尚未拉起，
    /// 租约冲突文案不应再显示旧 PID）。
    pub fn clear_pid(&self) {
        self.update_owner(|owner| owner.pid = None);
    }

    /// 更新关联任务 id（抓轨占槽位后调用；用于冲突文案）。
    pub fn set_job_id(&self, job_id: impl Into<String>) {
        let job_id = job_id.into();
        self.update_owner(|owner| owner.job_id = Some(job_id));
    }

    /// 更新任务描述（R78：冲突文案同时含「盘符 / 占用类型 / 任务」）。
    pub fn set_note(&self, note: impl Into<String>) {
        let note = note.into();
        self.update_owner(|owner| owner.note = Some(note));
    }

    /// 在持有期间更新占用者信息（仅本次租约有效）。
    fn update_owner(&self, update: impl FnOnce(&mut LeaseOwner)) {
        let mut state = lock_state(&self.inner);
        if let Some(record) = state.leases.get_mut(&self.drive) {
            if record.token == self.token {
                update(&mut record.owner);
            }
        }
    }

    /// 内部释放入口（`Drop` 与「重复释放安全」测试共用；幂等）。
    fn release_token(&self) {
        self.inner.release_token(self.drive, self.token);
    }
}

impl Drop for DriveLease {
    fn drop(&mut self) {
        self.release_token();
    }
}

#[cfg(all(test, any(windows, target_os = "linux")))]
mod tests {
    use super::*;
    use std::thread;

    fn manager() -> DriveLeaseManager {
        DriveLeaseManager::new()
    }

    #[test]
    fn normalize_and_parse_drive_root_are_strict() {
        #[cfg(windows)]
        {
            assert_eq!(normalize_drive('f'), Some('F'));
            assert_eq!(normalize_drive('Z'), Some('Z'));
            assert_eq!(normalize_drive('1'), None);
            assert_eq!(normalize_drive('中'), None);
            assert_eq!(normalize_drive('\0'), None);
        }
        #[cfg(not(windows))]
        {
            // Linux：大写字母是 Windows 兼容盘符，小写/数字是 srN 槽位（大小写敏感）。
            assert_eq!(normalize_drive('F'), Some('F'));
            assert_eq!(normalize_drive('f'), Some('f'));
            assert_eq!(normalize_drive('0'), Some('0'));
            assert_eq!(normalize_drive('a'), Some('a'));
            assert_eq!(normalize_drive('?'), None);
            assert_eq!(normalize_drive('中'), None);
            assert_eq!(normalize_drive('\0'), None);
        }

        // 盘符本身/根路径：接受（大小写、正反斜杠、裸盘符、Win32 设备路径）。
        for value in [
            "F", "F:", "f:", "F:\\", "F:/", "  F:  ", r"\\.\F:", r"\\.\f:", r"\\?\F:\",
            r"\\?\F:",
        ] {
            assert_eq!(parse_drive_root(value), Some('F'), "value={value:?}");
        }
        // Linux：`/dev/srN` / `srN` / 裸槽位字符 → Linux 槽位（大写 `F` 仍是 Windows 兼容盘符）。
        #[cfg(not(windows))]
        {
            for (value, expected) in [
                ("/dev/sr0", '0'),
                ("/dev/sr0/", '0'),
                ("/dev/sr9", '9'),
                ("/dev/sr10", 'a'),
                ("/dev/sr35", 'z'),
                ("sr0", '0'),
                ("sr10", 'a'),
                ("0", '0'),
                ("a", 'a'),
                ("z", 'z'),
            ] {
                assert_eq!(parse_drive_root(value), Some(expected), "value={value:?}");
            }
            // 光驱上的子路径/非法序号不是「光驱根」。
            for value in ["/dev/sr0/BDMV/index.bdmv", "/dev/sr36", "sr36", "sr0x"] {
                assert_eq!(parse_drive_root(value), None, "value={value:?}");
            }
        }
        // 子路径/文件/UNC/非法盘符/**无冒号相对写法**（R60 Minor 7）：拒绝。
        for value in [
            "",
            r"F:\Movies\disc",
            "D:/iso/movie.iso",
            r"\\server\share",
            "1:",
            ":",
            "FF:",
            "F/",
            "f\\",
        ] {
            assert_eq!(parse_drive_root(value), None, "value={value:?}");
        }
    }

    #[test]
    fn huge_wait_timeout_never_panics() {
        // R60 Minor 8：`Instant::now() + Duration::MAX` 会 panic；Wait 策略必须安全钳制。
        let manager = manager();
        let lease = manager
            .acquire('F', LeaseKind::Playback, LeasePolicy::wait(Duration::MAX))
            .expect("空闲光驱 + 超大 timeout 应立即成功而不是 panic");
        assert_eq!(lease.drive(), 'F');
        drop(lease);
    }

    #[test]
    fn clear_pid_removes_stale_owner_pid() {
        // R60 Nit 3：同盘 Reuse 重启期间旧 mpv 已退出，冲突文案不得继续显示旧 PID。
        let manager = manager();
        let lease = manager
            .acquire('F', LeaseKind::Playback, LeasePolicy::reject())
            .expect("申请");
        lease.set_pid(1234);
        assert_eq!(manager.owner('F').and_then(|owner| owner.pid()), Some(1234));
        lease.clear_pid();
        assert_eq!(manager.owner('F').and_then(|owner| owner.pid()), None);
        let message = manager
            .acquire('F', LeaseKind::Probe, LeasePolicy::reject())
            .expect_err("冲突")
            .to_string();
        assert!(!message.contains("pid"), "{message}");
        assert_eq!(
            message.matches("「播放」").count(),
            1,
            "类型名不得重复：{message}"
        );
    }

    #[test]
    fn same_drive_is_mutually_exclusive_across_all_kinds_and_drives_are_independent() {
        let manager = manager();
        let playback = manager
            .acquire('F', LeaseKind::Playback, LeasePolicy::reject())
            .expect("F: 首次申请");
        assert!(manager.is_leased('F'));

        // 同盘：任何其它 kind 都被拒绝，错误稳定 `[DRIVE_BUSY]` 且带占用者信息。
        for kind in [
            LeaseKind::CdRip,
            LeaseKind::BdRip,
            LeaseKind::Backup,
            LeaseKind::Probe,
            LeaseKind::Playback,
        ] {
            let error = manager
                .acquire('F', kind, LeasePolicy::reject())
                .expect_err("同盘重复申请必须失败");
            assert_eq!(error.code(), "DRIVE_BUSY");
            let message = error.to_string();
            assert!(message.starts_with("[DRIVE_BUSY] 光驱 F:"), "{message}");
            assert!(
                message.contains("「播放」"),
                "错误应带占用者类型：{message}"
            );
            assert!(
                message.contains("请先停止播放"),
                "错误应带可操作建议：{message}"
            );
        }

        // 不同盘可并行（跨盘并发是允许的）。
        let cd = manager
            .acquire('E', LeaseKind::CdRip, LeasePolicy::reject())
            .expect("不同盘应可并行");
        assert_eq!(manager.len(), 2);
        assert!(
            manager
                .owner('E')
                .is_some_and(|owner| owner.kind() == LeaseKind::CdRip)
        );

        drop(playback);
        assert!(!manager.is_leased('F'), "Drop 必须释放租约");
        drop(cd);
        assert!(manager.is_empty());
    }

    #[test]
    fn multi_drive_parallel_play_and_probe_are_isolated() {
        // R78：双光驱真机场景（F: 播放 UHD + G: 探测/抓取）——租约必须跨盘放行、
        // 同盘拒绝，且释放一台不影响另一台。
        let manager = manager();
        let play_f = manager
            .acquire('F', LeaseKind::Playback, LeasePolicy::reject())
            .expect("F: 播放租约");
        play_f.set_pid(4242);
        play_f.set_note("播放 UHD 菜单");
        // G: 的探测与抓取都能同时申请（跨盘并行）。
        let probe_g = manager
            .acquire('G', LeaseKind::Probe, LeasePolicy::reject())
            .expect("F: 播放时 G: 探测必须放行");
        let rip_g = {
            // 同盘仍互斥：探测持有 G: 时抓取被拒绝，且文案含盘符/类型/任务。
            let error = manager
                .acquire('G', LeaseKind::BdRip, LeasePolicy::reject())
                .expect_err("G: 探测期间抓取必须被拒绝");
            assert_eq!(error.code(), "DRIVE_BUSY");
            let message = error.to_string();
            assert!(message.starts_with("[DRIVE_BUSY] 光驱 G:"), "{message}");
            assert!(message.contains("「探测」"), "{message}");
            assert!(message.contains("已持续"), "占位者信息缺失：{message}");
            assert!(manager.is_leased('G'));
            drop(probe_g);
            manager
                .acquire('G', LeaseKind::BdRip, LeasePolicy::reject())
                .expect("探测结束后 G: 抓取可申请")
        };
        rip_g.set_job_id("bdrip-1");
        assert_eq!(manager.len(), 2, "F: 播放 + G: 抓取应同时持有");

        // 同盘冲突文案：F: 播放占用时探测被拒绝，文案含盘符/类型/pid/任务。
        let busy = manager
            .acquire('F', LeaseKind::Probe, LeasePolicy::reject())
            .expect_err("F: 播放期间探测必须被拒绝");
        let message = busy.to_string();
        assert!(message.contains("光驱 F:"), "{message}");
        assert!(message.contains("「播放」"), "{message}");
        assert!(message.contains("pid 4242"), "{message}");
        assert!(message.contains("播放 UHD 菜单"), "{message}");

        // 释放 F: 不影响 G:。
        drop(play_f);
        assert!(!manager.is_leased('F'));
        assert!(manager.is_leased('G'), "释放 F: 不得误释放 G:");
        assert_eq!(manager.len(), 1);
        // 快照按盘符排序且包含任务描述。
        let snapshot = manager.active_leases();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].0, 'G');
        assert_eq!(snapshot[0].1.job_id(), Some("bdrip-1"));
        drop(rip_g);
        assert!(manager.is_empty());
    }

    #[test]
    fn owner_details_are_updated_for_conflict_messages() {
        let manager = manager();
        let lease = manager
            .acquire('G', LeaseKind::Playback, LeasePolicy::reject())
            .expect("申请");
        assert_eq!(lease.drive(), 'G', "盘符统一大写");
        lease.set_pid(4321);
        lease.set_job_id("job-1");

        let busy = manager.acquire('G', LeaseKind::Probe, LeasePolicy::reject());
        let message = busy.expect_err("冲突").to_string();
        assert!(message.contains("pid 4321"), "{message}");
        assert!(message.contains("jobId job-1"), "{message}");
        // R60 Minor 9：占用者类型只在「正被…占用」处出现一次（旧实现重复拼 label）。
        assert_eq!(message.matches("「播放」").count(), 1, "{message}");
        assert!(message.contains("请先停止播放"), "{message}");

        // 持有者快照可读，且 pid/jobId 已写入。
        let owner = manager.owner('G').expect("占用者");
        assert_eq!(owner.kind(), LeaseKind::Playback);
        assert_eq!(owner.pid(), Some(4321));
        assert_eq!(owner.job_id(), Some("job-1"));
        // set_* 之后 lease.owner() 也能看到更新。
        assert_eq!(lease.owner().and_then(|owner| owner.pid()), Some(4321));
    }

    #[test]
    fn invalid_drive_is_rejected_without_touching_lease_table() {
        let manager = manager();
        // Linux 的 `'1'` 是合法 sr0 槽位；用两种平台都非法的字符验证 `[DRIVE_INVALID]`。
        let error = manager
            .acquire('?', LeaseKind::Playback, LeasePolicy::reject())
            .expect_err("非法盘符");
        assert_eq!(error.code(), "DRIVE_INVALID");
        assert!(error.to_string().starts_with("[DRIVE_INVALID]"), "{error}");
        assert!(manager.is_empty());
    }

    /// Linux：`srN` 槽位租约与 `/dev/srN` 冲突文案/跨进程锁名。
    #[cfg(not(windows))]
    #[test]
    fn linux_slot_leases_use_device_paths_and_slot_lock_names() {
        let manager = manager();
        let lease = manager
            .acquire('0', LeaseKind::Playback, LeasePolicy::reject())
            .expect("sr0 槽位应可申请租约");
        assert_eq!(lease.drive(), '0');
        // 同一物理槽位的不同写法（`/dev/sr0` / `sr0`）解析到同一槽位，冲突文案用设备路径。
        assert_eq!(parse_drive_root("/dev/sr0"), Some('0'));
        assert_eq!(parse_drive_root("sr0"), Some('0'));
        let error = manager
            .acquire('0', LeaseKind::Probe, LeasePolicy::reject())
            .expect_err("同盘冲突");
        let message = error.to_string();
        assert!(message.starts_with("[DRIVE_BUSY] 光驱 /dev/sr0"), "{message}");
        assert_eq!(
            drive_lock_name('0').as_deref(),
            Some(r"Local\Blushift.Drive.0")
        );
        drop(lease);
        // `sr10` → 槽位 `'a'`，仍可独立申请。
        let ten = manager
            .acquire('a', LeaseKind::CdRip, LeasePolicy::reject())
            .expect("sr10 槽位应可申请租约");
        assert_eq!(ten.drive(), 'a');
        assert_eq!(parse_drive_root("/dev/sr10"), Some('a'));
    }

    #[test]
    fn stale_release_is_idempotent_and_never_removes_a_newer_lease() {
        let manager = manager();
        let first = manager
            .acquire('F', LeaseKind::Playback, LeasePolicy::reject())
            .expect("第一份租约");
        let first_token = first.token();
        let inner = Arc::clone(&first.inner);
        let drive = first.drive();
        drop(first);
        assert!(!manager.is_leased('F'));

        let second = manager
            .acquire('F', LeaseKind::CdRip, LeasePolicy::reject())
            .expect("第二份租约");
        // 过期 token 释放（模拟重复/迟到释放）：不得删除当前租约。
        DriveLeaseManager {
            inner,
            cross_process_prefix: None,
        }
        .release_token(drive, first_token);
        assert!(
            manager.is_leased('F'),
            "过期 token 释放必须幂等且不得误删后来者"
        );
        assert_eq!(
            manager.owner('F').map(|owner| owner.kind()),
            Some(LeaseKind::CdRip)
        );
        // 当前 token 重复释放两次也安全。
        second.release_token();
        second.release_token();
        assert!(!manager.is_leased('F'));
    }

    #[test]
    fn wait_policy_queues_until_release_and_respects_timeout() {
        let manager = manager();
        let holder = manager
            .acquire('F', LeaseKind::Playback, LeasePolicy::reject())
            .expect("占用 F:");
        let waiter_manager = manager.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let result = waiter_manager.acquire(
                'F',
                LeaseKind::CdRip,
                LeasePolicy::wait(Duration::from_secs(2)),
            );
            let _ = sender.send(result.map(|lease| lease.drive()));
            // 让租约在子线程结束时释放。
        });

        // 先确认申请在排队（短时间未返回），再释放占用者。
        assert!(
            receiver.recv_timeout(Duration::from_millis(80)).is_err(),
            "Wait 策略应在占用期间排队而不是立即失败"
        );
        drop(holder);
        let acquired = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("释放后等待者应被唤醒");
        assert_eq!(acquired.expect("等待者应成功"), 'F');
        handle.join().expect("wait thread");

        // 超时：占用未释放时 Wait 必须在 timeout 后返回 DRIVE_BUSY。
        let holder = manager
            .acquire('F', LeaseKind::Playback, LeasePolicy::reject())
            .expect("重新占用");
        let started = Instant::now();
        let error = manager
            .acquire(
                'F',
                LeaseKind::Probe,
                LeasePolicy::wait(Duration::from_millis(60)),
            )
            .expect_err("超时应失败");
        assert_eq!(error.code(), "DRIVE_BUSY");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "超时策略应在 timeout 附近返回，实际 {:?}",
            started.elapsed()
        );
        drop(holder);
    }

    #[test]
    fn active_leases_snapshot_is_drive_sorted_and_isolated_between_managers() {
        let first = manager();
        let second = manager();
        let _a = first
            .acquire('F', LeaseKind::Playback, LeasePolicy::reject())
            .expect("F");
        let _b = first
            .acquire('D', LeaseKind::Probe, LeasePolicy::reject())
            .expect("D");
        let leases = first.active_leases();
        assert_eq!(
            leases.iter().map(|(drive, _)| *drive).collect::<Vec<_>>(),
            vec!['D', 'F']
        );
        // 隔离实例互不影响（单测不污染进程级全局表）。
        assert!(second.is_empty());
        assert!(!DriveLeaseManager::global().is_leased('D'));
    }

    // ── R120：跨进程命名互斥（`Local\Blushift.Drive.<letter>`）────────────────

    /// 生成带唯一 token 的跨进程命名空间前缀（并行测试/生产名互不干扰）。
    fn cross_process_test_prefix() -> String {
        use crate::win_named_lock::test_support::unique_token;
        format!(r"Local\BlushiftTest.Drive.{}.", unique_token())
    }

    #[test]
    fn global_manager_uses_production_cross_process_prefix() {
        // 生产单例必须带跨进程层（只读断言，不创建命名对象）。
        assert_eq!(
            DriveLeaseManager::global().cross_process_prefix(),
            Some(crate::win_named_lock::DRIVE_LOCK_PREFIX)
        );
        // 隔离实例（单测/嵌入式）默认只做进程内互斥，避免并行测试通过同名 Win32 对象串扰。
        assert_eq!(manager().cross_process_prefix(), None);
    }

    #[test]
    fn cross_process_holder_is_detected_and_auto_released_after_exit() {
        use crate::win_named_lock::test_support::HolderProcess;

        let prefix = cross_process_test_prefix();
        let manager = DriveLeaseManager::with_cross_process_prefix(prefix.clone());
        assert_eq!(manager.cross_process_prefix(), Some(prefix.as_str()));
        {
            // 子进程持有 `Local\BlushiftTest.Drive.<token>.F` → 本进程申请 F: 必须失败。
            let _holder = HolderProcess::spawn(&format!("{prefix}F"));
            let error = manager
                .acquire('F', LeaseKind::Probe, LeasePolicy::reject())
                .expect_err("其它进程持有命名互斥时必须拒绝");
            assert_eq!(error.code(), "DRIVE_BUSY_CROSS_PROCESS");
            assert!(error.is_cross_process());
            let message = error.to_string();
            assert!(
                message.starts_with("[DRIVE_BUSY_CROSS_PROCESS]"),
                "稳定错误码前缀：{message}"
            );
            assert!(message.contains("光驱 F:"), "{message}");
            assert!(
                message.contains("另一个 Blushift 实例"),
                "必须说明可能原因：{message}"
            );
            assert!(
                message.contains("请关闭其它 Blushift 实例"),
                "必须给出可操作建议：{message}"
            );
            assert!(
                message.contains("Local\\Blushift.Drive.F"),
                "文案应点明命名互斥（只含盘符）：{message}"
            );
            assert!(
                !manager.is_leased('F'),
                "跨进程冲突不得在进程内租约表留下占位（否则后续重试会误报 DRIVE_BUSY）"
            );
            assert!(manager.is_empty());
        }
        // 子进程退出（或被杀）→ 内核关闭命名对象 → 锁自动释放（无永久残留锁）。
        let lease = manager
            .acquire('F', LeaseKind::Probe, LeasePolicy::reject())
            .expect("持有进程退出后应可获取");
        assert!(manager.is_leased('F'));
        drop(lease);
        // RAII：Drop 关闭句柄 → 同前缀的另一个管理器可立即获取。
        let another = DriveLeaseManager::with_cross_process_prefix(prefix);
        let lease = another
            .acquire('F', LeaseKind::Playback, LeasePolicy::reject())
            .expect("Drop 后同前缀应可重新获取");
        drop(lease);
        assert!(another.is_empty());
    }

    #[test]
    fn in_process_conflict_keeps_drive_busy_semantics_with_cross_process_layer() {
        // R120 要求「不改变现有租约语义/优先级」：同一管理器/进程内冲突仍是 [DRIVE_BUSY]，
        // 不是 [DRIVE_BUSY_CROSS_PROCESS]；跨进程层只用于进程内表空闲的情况。
        let prefix = cross_process_test_prefix();
        let manager = DriveLeaseManager::with_cross_process_prefix(prefix.clone());
        let holder = manager
            .acquire('G', LeaseKind::Playback, LeasePolicy::reject())
            .expect("首次申请");
        let error = manager
            .acquire('G', LeaseKind::Probe, LeasePolicy::reject())
            .expect_err("同进程冲突");
        assert_eq!(error.code(), "DRIVE_BUSY");
        assert!(!error.is_cross_process());
        assert!(error.to_string().contains("「播放」"), "{error}");
        // 共享同一命名空间的另一个管理器（等价于「第二个 app 实例的进程内表」）在进程内表
        // 空闲时才会走到命名互斥 → 稳定跨进程错误码。
        let second = DriveLeaseManager::with_cross_process_prefix(prefix);
        let error = second
            .acquire('G', LeaseKind::Probe, LeasePolicy::reject())
            .expect_err("命名互斥已被同命名空间的另一管理器持有");
        assert_eq!(error.code(), "DRIVE_BUSY_CROSS_PROCESS");
        // 持有者释放（Drop 关闭句柄）后第二个管理器可获取。
        drop(holder);
        let lease = second
            .acquire('G', LeaseKind::Probe, LeasePolicy::reject())
            .expect("释放后第二管理器应可获取");
        drop(lease);
    }

    #[test]
    fn cross_process_wait_policy_times_out_with_stable_error() {
        use crate::win_named_lock::test_support::HolderProcess;

        let prefix = cross_process_test_prefix();
        let manager = DriveLeaseManager::with_cross_process_prefix(prefix.clone());
        let _holder = HolderProcess::spawn(&format!("{prefix}H"));
        let started = Instant::now();
        let error = manager
            .acquire(
                'H',
                LeaseKind::Probe,
                LeasePolicy::wait(Duration::from_millis(120)),
            )
            .expect_err("跨进程占用 + Wait 策略应在超时后失败");
        assert_eq!(error.code(), "DRIVE_BUSY_CROSS_PROCESS");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "Wait 策略必须有界返回，实际 {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn drive_lease_and_manager_are_send_for_tauri_managed_state() {
        // 命名互斥句柄以整数保存 → DriveLease 必须保持 Send（ActiveBdRip 存在 Mutex 里，
        // Tauri managed state 要求 Send + Sync；这里做编译期断言防回归）。
        fn assert_send<T: Send>() {}
        assert_send::<DriveLease>();
        assert_send::<DriveLeaseManager>();
        assert_send::<DriveLeaseError>();
    }

    #[test]
    fn opposite_acquisition_orders_never_deadlock() {
        // R121 边界⑩：两线程按相反顺序尝试获取 F→G / G→F（同一跨进程命名空间）。
        // 设计上 acquire 单次调用内完成「进程内表锁（不等待）→ CreateMutexW（非阻塞）」，
        // 不存在「持跨进程锁等进程内租约表」的反向路径；Reject 策略下冲突立即失败。
        // 用 watchdog 把「意外死锁」变成明确失败（60s 未返回即 panic）。
        use crate::win_named_lock::test_support::run_with_watchdog;
        let prefix_a = cross_process_test_prefix();
        let prefix_b = prefix_a.clone();
        let (first_a, first_b, second_a, second_b) = run_with_watchdog(
            "相反顺序获取两个盘锁",
            Duration::from_secs(60),
            move || {
                let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
                let a_barrier = std::sync::Arc::clone(&barrier);
                let manager_a = DriveLeaseManager::with_cross_process_prefix(prefix_a);
                let thread_a = std::thread::spawn(move || {
                    let first = manager_a
                        .acquire('F', LeaseKind::Probe, LeasePolicy::reject())
                        .expect("F 首次");
                    a_barrier.wait();
                    let second = manager_a.acquire('G', LeaseKind::Probe, LeasePolicy::reject());
                    (first, second)
                });
                let manager_b = DriveLeaseManager::with_cross_process_prefix(prefix_b);
                let first_b = manager_b
                    .acquire('G', LeaseKind::Probe, LeasePolicy::reject())
                    .expect("G 首次");
                barrier.wait();
                let second_b = manager_b.acquire('F', LeaseKind::Probe, LeasePolicy::reject());
                let (first_a, second_a) = thread_a.join().expect("thread A");
                (first_a, first_b, second_a, second_b)
            },
        );
        // 至少一方第二步失败（两管理器命名空间相同 → 跨进程命名锁互斥），且都不 panic。
        assert!(
            second_a.is_err() || second_b.is_err(),
            "相反顺序第二步必须至少一方被拒绝（不得双双静默成功）"
        );
        drop(second_a);
        drop(second_b);
        drop(first_a);
        drop(first_b);
    }
}
