//! MakeMKV `backup`（整盘备份）编排（R79）：命令构造、进度信号、取消、**partial 保留**。
//!
//! ## 命令形态
//!
//! `backup` 使用 robot 模式（`-r --messages=-stdout --progress=-same`），开关全部在
//! `backup` 动词**之前**（R64 真机修正同样适用）：
//!
//! ```text
//! makemkvcon64 -r --messages=-stdout --progress=-same --noscan --cache=128 \
//!   [--directio=…] [--upnp=…] [--bindip=…] [--bindport=…] [--debug…] \
//!   [--decrypt] backup <source> <destination>
//! ```
//!
//! - `--decrypt` 只有 backup 有意义（默认不解密）；
//! - `--minlength` 不适用于 backup（本模块强制不输出，即使设置里配置了）；
//! - source **仅支持 `disc:<index>`**（真机实测：iso/file/dev 会直接报
//!   `Backup source must start with "disc:"`；命令层在启动前即以
//!   `[MAKEMKV_BACKUP_SOURCE_UNSUPPORTED]` 拒绝）。R86 W5：本模块入口
//!   [`BackupPlan::validate_source`]/[`run_backup`] **再校验一次**，非 disc 来源不 spawn
//!   进程、直接以同码失败（防御纵深，防止其它调用点绕过命令层）。
//!
//! ## 进度信号（命令层转发为 `makemkvbackup://event`）
//!
//! [`BackupSignal`] 是**纯数据**（不依赖 Tauri）：
//! - `Progress`：`PRGV` 换算整体百分比 + 当前阶段文本（`PRGC`/`PRGT`，可能已本地化）；
//! - `Hk`：HK 下载异常（3338/3339、停滞/恢复；与抓取同源逻辑）；
//! - `Stall`：通用停滞（无输出）横幅/恢复；
//! - `Warning`：非致命 MSG 警告。
//!
//! ## 结果与 partial 保留
//!
//! 备份产物有**两种形态**（取决于 MakeMKV 对盘型的处理）：
//! - BD/整盘目录树：`AACS/`、`BDMV/`、`CERTIFICATE/`、`discatt.dat` 等；
//! - DVD/单文件 ISO：MakeMKV 对 DVD 的 `backup` 直接把**目标路径本身**写成 ISO 文件
//!   （真机实测 188,121,088 B），而不是目录。
//!
//! 运行前扫描目标指纹（目录 = 顶层条目；文件 = 大小 + mtime），结束后对比得到本次
//! 新建/变化的条目（[`BackupOutcome::created_entries`]）；单文件产物成功时始终作为
//! 文件条目上报（headless 结果 / archive 记录依赖该条目）。
//! - **取消/失败/停滞一律不删除任何文件**：变化条目原样列入
//!   [`BackupOutcome::retained_partials`]（partial 保留，UI 明确告知可手动清理）；
//! - R86 W6 **产物校验**：退出码 0 只是必要条件；成功还要求目标**有有效产物**：
//!   目录且**至少有 1 个顶层条目**（AACS/BDMV/discatt.dat 等），或普通文件且
//!   **大小 > 0**（DVD ISO）；目标不存在 / 空目录 / 0 字节文件一律判
//!   `MAKEMKV_NO_OUTPUT` 失败（防「静默空备份」）。（目录非空不要求本次有新变化：
//!   覆盖写既有目录时指纹不变属正常。）
//! - R86 W7：[`BackupOutcome::kill_unconfirmed`] 透传 runner 的终止确认标志；`status` 与之
//!   正交（成功仍要求退出码 0 + 产物校验），warnings 同时附 `[MAKEMKV_KILL_UNCONFIRMED]`；
//! - `status`：`success`（进程正常退出、退出码 0 且产物校验通过）/ `failed` / `cancelled`。
//!
//! ## 失败映射（稳定错误码）
//!
//! | code | 触发 |
//! |---|---|
//! | `[MAKEMKV_SPAWN_FAILED]` | 进程 spawn 失败 |
//! | `[MAKEMKV_CANCELLED]` | 用户取消（kill + Job Object 回收） |
//! | `[MAKEMKV_TIMEOUT]` | 整体/空闲超时 |
//! | `[MAKEMKV_HK_UNAVAILABLE]` | HK 下载停滞超过硬失败阈值 |
//! | `[MAKEMKV_STALLED]` | 通用停滞超过硬失败阈值 |
//! | `[MAKEMKV_OPEN_FAILED]` | `MSG:5010` 打开光盘失败 |
//! | `[MAKEMKV_EXIT_FAILED]` | 退出码非 0 |
//! | `[MAKEMKV_NO_OUTPUT]` | R86 W6：退出码 0 但目标不存在/空目录/0 字节文件（产物校验失败） |
//! | `[MAKEMKV_BACKUP_SOURCE_UNSUPPORTED]` | R86 W5：非 `disc:` 来源（模块内防线） |
//!
//! 本模块**不启动真实进程**：进程通过注入的 [`ProcessSpawner`] 提供；单测使用
//! `fake_runner`（虚拟时钟 + 脚本化进程），不访问光驱。

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::makemkv::cli::EffectiveSwitches;
use crate::makemkv::command::DiscSource;
use crate::makemkv::hk::{HkSignal, HkSnapshot};
use crate::makemkv::message::{MessageInfo, MsgSeverity};
use crate::makemkv::model::Progress;
use crate::makemkv::parser::RobotEvent;
use crate::makemkv::runner::{
    AbortReason, CancelFlag, Clock, ProcessSpawner, RunLimits, note_kill_unconfirmed, run_command,
};

/// 一个整盘备份计划（命令层校验后构造；纯数据）。
#[derive(Debug, Clone)]
pub struct BackupPlan {
    /// robot source（`disc:<index>` / `dev:<device>` / `iso:<file>` / `file:<dir>`）。
    pub source: DiscSource,
    /// 备份目标目录（绝对路径；命令层负责创建）。
    pub destination: PathBuf,
    /// 是否 `--decrypt`。
    pub decrypt: bool,
    /// `--cache=<MB>`。
    pub cache_mb: u32,
    /// 是否 `--noscan`。
    pub noscan: bool,
    /// 其它全局开关（`--directio` / `--upnp` / `--bindip` / `--bindport` / `--debug`）。
    pub extra_options: Vec<String>,
    /// 运行限制（空闲/停滞/HK 阈值）。
    pub limits: RunLimits,
}

impl BackupPlan {
    /// 构造本计划的命令（开关全部在 `backup` 动词之前；不带 `--minlength`）。
    pub fn command(&self) -> crate::makemkv::command::MakemkvCommand {
        let switches = EffectiveSwitches {
            cache_mb: self.cache_mb,
            minlength: None,
            noscan: self.noscan,
            decrypt: self.decrypt,
            extras: self.extra_options.clone(),
        };
        crate::makemkv::cli::backup_command(self.source.clone(), &self.destination, &switches)
    }

    /// R86 W5：**模块内来源类型防线**（防御纵深）。
    ///
    /// MakeMKV `backup` 只接受 `disc:<index>`（真机实测 iso/file/dev 直接报
    /// `Backup source must start with "disc:"`）；命令层 `commands.rs` 启动前已拒绝并返回
    /// `[MAKEMKV_BACKUP_SOURCE_UNSUPPORTED]`，但本模块是**纯编排层**、可能被其它调用点
    /// （测试/将来复用）直接调用，因此在 [`run_backup`] 入口再校验一次：
    /// 非 `disc:` 来源不 spawn 任何进程，直接以稳定错误码失败。
    pub fn validate_source(&self) -> Result<(), BackupFailure> {
        if matches!(self.source, DiscSource::Disc { .. }) {
            return Ok(());
        }
        Err(BackupFailure {
            code: "MAKEMKV_BACKUP_SOURCE_UNSUPPORTED",
            message: format!(
                "整盘备份只支持物理光盘来源（disc:<index>），当前收到 `{}`：MakeMKV 的 backup \
                 命令不接受 iso: / file: / dev:（会报 Backup source must start with \"disc:\"）。\
                 ISO/BDMV 文件夹请改用「抓取」页（info/mkv）处理",
                self.source
            ),
            hk_stalled: false,
        })
    }
}

/// 备份过程中的纯数据信号（命令层转成 `makemkvbackup://event`）。
#[derive(Debug, Clone, PartialEq)]
pub enum BackupSignal {
    /// 进度（`percent` 整体 0..=100）。
    Progress {
        /// 整体百分比。
        percent: f64,
        /// 展示文本（优先 MakeMKV 阶段标题，可能已本地化）。
        message: String,
        /// 当前是否处于 HK 下载停滞。
        hk_stalled: bool,
        /// 当前是否处于任意停滞（HK 或通用）。
        stalled: bool,
        /// 停滞类别：`"hk"` / `"generic"`；无停滞为 `None`。
        stall_kind: Option<String>,
        /// 停滞已静默秒数（无停滞为 `None`）。
        stalled_seconds: Option<u64>,
    },
    /// HK 下载状态变化（开始/失败/停滞/恢复）。
    Hk {
        /// 是否处于停滞。
        stalled: bool,
        /// 已静默秒数。
        silent_seconds: Option<u64>,
        /// 展示文本。
        message: String,
    },
    /// 通用停滞（与 HK 无关）横幅/恢复。
    Stall {
        /// 当前是否停滞（`false` = 恢复）。
        stalled: bool,
        /// 已静默秒数。
        silent_seconds: u64,
        /// 展示文本。
        message: String,
    },
    /// 非致命警告（读错误/试用水印等）。
    Warning {
        /// 展示文本。
        message: String,
    },
}

/// 备份终态分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupStatus {
    /// 进程正常退出且退出码 0。
    Success,
    /// 失败（spawn/超时/停滞/HK/退出码非 0/打开光盘失败）。
    Failed,
    /// 用户取消。
    Cancelled,
}

impl BackupStatus {
    /// 稳定小写标签（DTO 用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// 是否成功。
    pub fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }
}

/// 备份失败信息（命令层转成 `[CODE] 中文说明` 或错误 DTO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupFailure {
    /// 稳定错误码（无方括号）。
    pub code: &'static str,
    /// 中文说明（含 MakeMKV 原始文本，可复制）。
    pub message: String,
    /// 失败时是否处于 HK 停滞。
    pub hk_stalled: bool,
}

impl BackupFailure {
    /// 是否「用户取消」（命令层按 cancelled 终态处理）。
    pub fn is_cancelled(&self) -> bool {
        self.code == "MAKEMKV_CANCELLED"
    }
}

/// 备份目标目录里的一个顶层条目（产物/残留）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupEntry {
    /// 绝对路径。
    pub path: PathBuf,
    /// 条目类型。
    pub kind: BackupEntryKind,
}

/// 备份条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupEntryKind {
    /// 文件。
    File,
    /// 目录。
    Dir,
}

impl BackupEntryKind {
    /// 稳定小写标签（DTO 用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
        }
    }
}

/// 备份结果。
#[derive(Debug, Clone, PartialEq)]
pub struct BackupOutcome {
    /// 终态分类。
    pub status: BackupStatus,
    /// 失败/取消信息（成功为 `None`）。
    pub error: Option<BackupFailure>,
    /// 非致命警告。
    pub warnings: Vec<String>,
    /// 本次新建/变化的顶层条目（成功时 = 产物）。
    pub created_entries: Vec<BackupEntry>,
    /// **未删除**的未完成/部分产物（失败/取消时 = 变化条目；成功时为空）。
    ///
    /// R79 产品策略：备份是用户数据，任何情况下都**不自动删除**目标目录内容。
    pub retained_partials: Vec<BackupEntry>,
    /// 运行前目标目录是否已存在（UI 提示「已保留原有内容」）。
    pub destination_existed_before: bool,
    /// 结束时刻的 HK 快照。
    pub hk: HkSnapshot,
    /// 总耗时。
    pub elapsed: Duration,
    /// 进程退出码（被 kill 时可能为 `None`）。
    pub exit_code: Option<i32>,
    /// R86 W7：终止请求已发出、但在有界预算内未确认 makemkvcon 退出
    /// （Windows 内核驱动 IRP 挂起场景；进程由 Job Object/句柄关闭兜底回收）。
    ///
    /// 与 `status` 正交：`Success` 仍要求进程退出码 0 + 目标目录产物校验通过（R86 W6），
    /// 本标志只说明终止确认不完整（warnings 里同时有 `[MAKEMKV_KILL_UNCONFIRMED]` 说明）。
    pub kill_unconfirmed: bool,
}

impl BackupOutcome {
    /// 合成内部错误结果（工作线程 panic 收尾用；不伪造产物）。
    pub fn internal_error(plan: &BackupPlan, hk_stalled: bool) -> Self {
        Self {
            status: BackupStatus::Failed,
            error: Some(BackupFailure {
                code: "MAKEMKV_INTERNAL_ERROR",
                message: "备份工作线程异常终止（panic）：请重试；持续出现请复制错误原文反馈"
                    .to_string(),
                hk_stalled,
            }),
            warnings: vec![
                "备份工作线程异常终止（panic）；任务槽位与设备租约已由守卫释放，请重试".to_string(),
            ],
            created_entries: Vec::new(),
            retained_partials: Vec::new(),
            // 目录树 / 单文件 ISO 两种目标形态都算「已存在」。
            destination_existed_before: destination_exists(&plan.destination),
            hk: HkSnapshot::default(),
            elapsed: Duration::ZERO,
            exit_code: None,
            kill_unconfirmed: false,
        }
    }
}

/// 执行一次备份（纯编排；进程由 `spawner` 注入）。
///
/// - 进度/HK/停滞/警告通过 `on_signal` 在调用线程同步回调；
/// - 结束前扫描目标目录差异；**任何失败路径都不删除文件**（partial 保留）；
/// - 返回 [`BackupOutcome`]（含稳定错误码）。
pub fn run_backup(
    plan: &BackupPlan,
    spawner: &dyn ProcessSpawner,
    clock: &dyn Clock,
    cancel: &CancelFlag,
    on_signal: &mut dyn FnMut(BackupSignal),
) -> BackupOutcome {
    let started = clock.now();
    // 目标可能是目录（BD）也可能是单文件（DVD ISO）：存在性两种都算。
    let destination_existed_before = destination_exists(&plan.destination);
    // R86 W5：模块内防线——非 disc 来源直接失败，不 spawn、不白跑一次 makemkvcon。
    if let Err(failure) = plan.validate_source() {
        return BackupOutcome {
            status: BackupStatus::Failed,
            error: Some(failure),
            warnings: Vec::new(),
            created_entries: Vec::new(),
            retained_partials: Vec::new(),
            destination_existed_before,
            hk: HkSnapshot::default(),
            elapsed: clock.now().saturating_duration_since(started),
            exit_code: None,
            kill_unconfirmed: false,
        };
    }
    let known = snapshot_destination(&plan.destination);
    let command = plan.command();
    let sink = RefCell::new(on_signal);
    let mut warnings: Vec<String> = Vec::new();
    let mut last_hk = HkSnapshot::default();
    let mut disc_open_failed = false;
    let mut last_percent = -1.0_f64;
    let mut last_stage: Option<String> = None;
    // 两个回调（on_event / on_hk）都需要上下文停滞信息：用 RefCell 共享。
    #[derive(Default)]
    struct StallState {
        hk_stalled: bool,
        stall_kind: Option<String>,
        stalled_seconds: Option<u64>,
    }
    let stall_state = RefCell::new(StallState::default());
    // 避免同一 code 的警告刷屏（如每条读错误）。
    let mut warned_codes: Vec<u32> = Vec::new();

    let run = run_command(
        &command,
        spawner,
        &plan.limits,
        clock,
        cancel,
        &mut |event, _now| match event {
            RobotEvent::Progress {
                current,
                total,
                max,
            } => {
                let progress = Progress {
                    current: *current,
                    total: *total,
                    max: *max,
                };
                let percent = progress.percent();
                if (percent - last_percent).abs() < 0.01 && last_percent >= 0.0 {
                    return;
                }
                last_percent = percent;
                let message = last_stage.clone().unwrap_or_else(|| "备份中…".to_string());
                let stall = stall_state.borrow();
                (&mut **sink.borrow_mut())(BackupSignal::Progress {
                    percent,
                    message,
                    hk_stalled: stall.hk_stalled,
                    stalled: stall.stall_kind.is_some(),
                    stall_kind: stall.stall_kind.clone(),
                    stalled_seconds: stall.stalled_seconds,
                });
            }
            RobotEvent::ProgressStage { text, .. } => {
                let trimmed = text.trim();
                if trimmed.is_empty() || last_stage.as_deref() == Some(trimmed) {
                    return;
                }
                last_stage = Some(trimmed.to_string());
                let percent = last_percent.max(0.0);
                let stall = stall_state.borrow();
                (&mut **sink.borrow_mut())(BackupSignal::Progress {
                    percent,
                    message: trimmed.to_string(),
                    hk_stalled: stall.hk_stalled,
                    stalled: stall.stall_kind.is_some(),
                    stall_kind: stall.stall_kind.clone(),
                    stalled_seconds: stall.stalled_seconds,
                });
            }
            RobotEvent::Msg {
                code,
                flags,
                text,
                params,
                ..
            } => {
                let info = MessageInfo::new(*code, *flags, text.clone(), params.clone());
                if info.is_disc_open_failure() {
                    disc_open_failed = true;
                }
                let is_warning = matches!(
                    info.severity,
                    MsgSeverity::Warning | MsgSeverity::Error | MsgSeverity::Fatal
                );
                if is_warning && !warned_codes.contains(code) {
                    warned_codes.push(*code);
                    let label = info
                        .label
                        .clone()
                        .map(|label| format!("{label}："))
                        .unwrap_or_default();
                    let message = format!("{label}{text}");
                    warnings.push(message.clone());
                    (&mut **sink.borrow_mut())(BackupSignal::Warning { message });
                }
            }
            _ => {}
        },
        &mut |signal, snapshot| {
            last_hk = snapshot.clone();
            let mut stall = stall_state.borrow_mut();
            let (message, stalled, silent) = match &signal {
                HkSignal::DownloadStarted => (
                    "MakeMKV 正在下载最新 HK（在线解密密钥）…".to_string(),
                    false,
                    None,
                ),
                HkSignal::DownloadFailed => (
                    "MakeMKV 报告自动 HK 下载已禁用或失败；通常可继续，但 AACS2/UHD 解密可能受影响"
                        .to_string(),
                    false,
                    None,
                ),
                HkSignal::Stalled { silent_for } => {
                    stall.hk_stalled = true;
                    stall.stall_kind = Some("hk".to_string());
                    stall.stalled_seconds = Some(silent_for.as_secs());
                    (
                        format!(
                            "MakeMKV 在下载 HK 时已 {}s 没有任何进展：可能被网络/代理阻断\
                             （应用不会自行修改 hosts/网络设置，请按提示手动排查 workaround）",
                            silent_for.as_secs()
                        ),
                        true,
                        Some(silent_for.as_secs()),
                    )
                }
                HkSignal::Recovered { silent_for } => {
                    stall.hk_stalled = false;
                    if stall.stall_kind.as_deref() == Some("hk") {
                        stall.stall_kind = None;
                        stall.stalled_seconds = None;
                    }
                    (
                        format!(
                            "HK 下载/备份已恢复输出（此前静默 {}s）",
                            silent_for.as_secs()
                        ),
                        false,
                        Some(silent_for.as_secs()),
                    )
                }
                HkSignal::SilenceStalled { silent_for } => {
                    stall.stall_kind = Some("generic".to_string());
                    stall.stalled_seconds = Some(silent_for.as_secs());
                    stall.hk_stalled = false;
                    (
                        format!(
                            "MakeMKV 停滞 {}s（无任何输出）：继续静默到阈值会自动终止备份",
                            silent_for.as_secs()
                        ),
                        true,
                        Some(silent_for.as_secs()),
                    )
                }
                HkSignal::SilenceRecovered { silent_for } => {
                    if stall.stall_kind.as_deref() == Some("generic") {
                        stall.stall_kind = None;
                        stall.stalled_seconds = None;
                    }
                    (
                        format!("MakeMKV 已恢复输出（此前静默 {}s）", silent_for.as_secs()),
                        false,
                        Some(silent_for.as_secs()),
                    )
                }
            };
            (&mut **sink.borrow_mut())(BackupSignal::Hk {
                stalled,
                silent_seconds: silent,
                message,
            });
        },
    );

    // R86 W6：产物校验用「运行后目标指纹」；目录 = 顶层条目，文件 = 单文件 ISO。
    // 空目录 / 0 字节文件 + 退出码 0 不再判成功。
    let now = snapshot_destination(&plan.destination);
    let mut changed = changed_entries(&known, &now, &plan.destination);
    let elapsed = clock.now().saturating_duration_since(started);

    let run = match run {
        Ok(run) => run,
        Err(failure) => {
            return BackupOutcome {
                status: BackupStatus::Failed,
                error: Some(BackupFailure {
                    code: "MAKEMKV_SPAWN_FAILED",
                    message: failure.message,
                    hk_stalled: last_hk.stalled,
                }),
                warnings,
                created_entries: changed.clone(),
                retained_partials: changed,
                destination_existed_before,
                hk: last_hk,
                elapsed,
                exit_code: None,
                kill_unconfirmed: false,
            };
        }
    };
    last_hk = run.hk.clone();
    // R86 W7：把 runner 的 kill_unconfirmed 透传到备份结果 + warnings 稳定标记。
    let kill_unconfirmed = run.kill_unconfirmed;
    if kill_unconfirmed {
        note_kill_unconfirmed(&mut warnings);
    }
    let (mut status, mut error) = classify(&run, disc_open_failed);
    // R86 W6：备份成功不能只信退出码——MakeMKV 异常时也可能返回 0。成功必须目标有
    // **有效产物**：目录且至少有 1 个顶层条目（AACS/BDMV/discatt.dat 等），或普通文件
    // 且大小 > 0（MakeMKV 对 DVD 的 backup 产物是**目标路径本身**的 ISO 文件）；否则
    // 按失败处理并给出诊断，避免「静默空备份」被当成成功。（目录非空不等于本次有新
    // 产物；覆盖写既有目录时指纹不变属正常，故不强制 created_entries 非空。）
    if status.is_success() && !snapshot_has_product(&now) {
        status = BackupStatus::Failed;
        let detail = match &now {
            DestinationSnapshot::Directory(_) => "目标目录没有任何顶层条目".to_string(),
            DestinationSnapshot::File(_) => "目标文件为 0 字节".to_string(),
            DestinationSnapshot::Missing => "目标不存在（或无法读取）".to_string(),
        };
        error = Some(BackupFailure {
            code: "MAKEMKV_NO_OUTPUT",
            message: format!(
                "备份进程退出码 0，但目标 `{}` 没有有效产物：{detail}（没有任何顶层条目/\
                 有效文件，产物校验未通过）：不能判定备份成功；请检查目标路径、磁盘空间与\
                 安全软件隔离区（日志尾部：{}）",
                plan.destination.display(),
                log_tail(&run.log, 6)
            ),
            hk_stalled: last_hk.stalled,
        });
    }
    // 单文件产物（DVD ISO）成功时始终作为产物条目上报：即使运行前目标已存在、本次指纹
    // 未变化，它也是本次备份的产物（headless 结果 / archive 记录需要该文件条目）。
    if status.is_success() {
        if let DestinationSnapshot::File(file) = &now {
            if !changed.iter().any(|entry| entry.path == plan.destination) {
                changed.push(BackupEntry {
                    path: plan.destination.clone(),
                    kind: file.kind,
                });
            }
        }
    }
    let retained_partials = if status.is_success() {
        Vec::new()
    } else {
        changed.clone()
    };
    BackupOutcome {
        status,
        error,
        warnings,
        created_entries: changed,
        retained_partials,
        destination_existed_before,
        hk: last_hk,
        elapsed,
        exit_code: run.exit_code,
        kill_unconfirmed,
    }
}

/// 终态分类（纯函数；`disc_open_failed` = 运行中见过 `MSG:5010`）。
fn classify(
    run: &crate::makemkv::runner::CommandRun,
    disc_open_failed: bool,
) -> (BackupStatus, Option<BackupFailure>) {
    if let Some(abort) = run.abort {
        let hk_stalled = run.hk.stalled;
        let (status, code, message) = match abort {
            AbortReason::Cancelled => (
                BackupStatus::Cancelled,
                "MAKEMKV_CANCELLED",
                "备份已取消（已终止 makemkvcon；Job Object 兜底回收子孙进程；\
                 已写入的部分文件保留在目标目录，未自动删除）"
                    .to_string(),
            ),
            AbortReason::Timeout => (
                BackupStatus::Failed,
                "MAKEMKV_TIMEOUT",
                format!(
                    "备份超过 {}s 未完成（runshell 已 kill；已写入的部分文件保留在目标目录）",
                    run.elapsed.as_secs()
                ),
            ),
            AbortReason::HkUnavailable => (
                BackupStatus::Failed,
                "MAKEMKV_HK_UNAVAILABLE",
                "备份因 HK 下载停滞超过硬失败阈值被强制终止（makemkvcon 已被 kill）；\
                 已写入的部分文件保留，请按 HK 指引排查后重试"
                    .to_string(),
            ),
            AbortReason::Stalled => (
                BackupStatus::Failed,
                "MAKEMKV_STALLED",
                format!(
                    "备份因连续 {}s 没有任何输出被强制终止（makemkvcon 已被 kill）；\
                     已写入的部分文件保留",
                    run.hk
                        .silent_for
                        .map(|silent| silent.as_secs())
                        .unwrap_or(0)
                ),
            ),
            // R118：salvage 只由探测路径启用；备份命令防御性按「输出完整但退出阻塞」失败处理
            // （备份产物是否完整由 backup 自己的文件校验判定，不能仅凭 robot 输出回收）。
            AbortReason::Salvaged => (
                BackupStatus::Failed,
                "MAKEMKV_STALLED",
                "备份进程输出已完整但退出阻塞（光驱收尾），已终止残留进程；\
                 已写入的部分文件保留，请重试或查看诊断"
                    .to_string(),
            ),
        };
        return (
            status,
            Some(BackupFailure {
                code,
                message,
                hk_stalled,
            }),
        );
    }
    if disc_open_failed {
        return (
            BackupStatus::Failed,
            Some(BackupFailure {
                code: "MAKEMKV_OPEN_FAILED",
                message: "MakeMKV 报告「打开光盘失败」：光驱可能被其它程序占用、托盘未就绪或\
                          盘片无法识别；已写入的部分文件保留"
                    .to_string(),
                hk_stalled: run.hk.stalled,
            }),
        );
    }
    match run.exit_code {
        Some(0) => (BackupStatus::Success, None),
        Some(code) => (
            BackupStatus::Failed,
            Some(BackupFailure {
                code: "MAKEMKV_EXIT_FAILED",
                message: format!(
                    "makemkvcon 退出码 {code}，备份未正常完成；已写入的部分文件保留在目标目录\
                     （日志尾部：{}）",
                    log_tail(&run.log, 6)
                ),
                hk_stalled: run.hk.stalled,
            }),
        ),
        None => (
            BackupStatus::Failed,
            Some(BackupFailure {
                code: "MAKEMKV_EXIT_FAILED",
                message: "makemkvcon 未返回退出码（可能被外部终止）；已写入的部分文件保留"
                    .to_string(),
                hk_stalled: run.hk.stalled,
            }),
        ),
    }
}

/// 日志尾部若干行（错误诊断）。
fn log_tail(log: &str, lines: usize) -> String {
    let mut tail = log
        .lines()
        .rev()
        .take(lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    if tail.is_empty() {
        tail = "（空）".to_string();
    }
    tail
}

/// 顶层条目指纹（目录用 mtime；文件用长度 + mtime）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryFingerprint {
    kind: BackupEntryKind,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

/// 目标产物形态快照：MakeMKV `backup` 对 BD 产出目录树，对 DVD 产出**目标路径本身**
/// 的单文件 ISO；校验与差异对比必须同时兼容两种形态。
#[derive(Debug, Clone, PartialEq, Eq)]
enum DestinationSnapshot {
    /// 目标不存在 / 无法读取（按无产物处理）。
    Missing,
    /// 目录：顶层条目指纹表（可能为空目录）。
    Directory(BTreeMap<PathBuf, EntryFingerprint>),
    /// 普通文件：文件本身的指纹（可能是 0 字节）。
    File(EntryFingerprint),
}

/// 读取目标当前形态（目录只扫顶层，不递归；不访问设备）。
fn snapshot_destination(path: &Path) -> DestinationSnapshot {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => DestinationSnapshot::Directory(scan_entries(path)),
        Ok(metadata) if metadata.is_file() => DestinationSnapshot::File(EntryFingerprint {
            kind: BackupEntryKind::File,
            size: metadata.len(),
            modified: metadata.modified().ok(),
        }),
        // 不存在 / 权限错误 / 其它类型（符号链接、设备等）：按无产物处理，不猜测。
        _ => DestinationSnapshot::Missing,
    }
}

/// 目标是否存在（目录树 / 单文件 ISO 都算；用于 `destination_existed_before`）。
fn destination_exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

/// 目标是否有**有效产物**（R86 W6 产物校验；兼容目录树与单文件 ISO）。
fn snapshot_has_product(snapshot: &DestinationSnapshot) -> bool {
    match snapshot {
        DestinationSnapshot::Directory(entries) => !entries.is_empty(),
        DestinationSnapshot::File(file) => file.size > 0,
        DestinationSnapshot::Missing => false,
    }
}

/// 扫描目标目录**顶层**条目指纹（不递归；目录不存在 → 空表；不访问设备）。
fn scan_entries(dir: &Path) -> BTreeMap<PathBuf, EntryFingerprint> {
    let mut entries = BTreeMap::new();
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return entries;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let kind = if metadata.is_dir() {
            BackupEntryKind::Dir
        } else {
            BackupEntryKind::File
        };
        entries.insert(
            path,
            EntryFingerprint {
                kind,
                size: metadata.len(),
                modified: metadata.modified().ok(),
            },
        );
    }
    entries
}

/// 本次新建/变化的产物条目（按路径排序；覆盖写也会因指纹变化计入）。
///
/// - 目录树：对比顶层条目指纹（保持 R86 W6 既有语义）；
/// - 单文件 ISO：对比文件指纹（不存在/大小/mtime 任一不同即计为变化）；
/// - 目标不存在（失败/取消路径）→ 空表。
fn changed_entries(
    known: &DestinationSnapshot,
    now: &DestinationSnapshot,
    destination: &Path,
) -> Vec<BackupEntry> {
    match now {
        DestinationSnapshot::Missing => Vec::new(),
        DestinationSnapshot::Directory(now_entries) => {
            let empty = BTreeMap::new();
            let known_entries = match known {
                DestinationSnapshot::Directory(entries) => entries,
                _ => &empty,
            };
            now_entries
                .iter()
                .filter(|(path, fingerprint)| {
                    known_entries
                        .get(*path)
                        .map_or(true, |previous| previous != *fingerprint)
                })
                .map(|(path, fingerprint)| BackupEntry {
                    path: path.clone(),
                    kind: fingerprint.kind,
                })
                .collect()
        }
        DestinationSnapshot::File(now_file) => {
            let changed = match known {
                DestinationSnapshot::File(known_file) => known_file != now_file,
                _ => true,
            };
            if changed {
                vec![BackupEntry {
                    path: destination.to_path_buf(),
                    kind: now_file.kind,
                }]
            } else {
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::makemkv::command::DiscSource;
    use crate::makemkv::fake_runner::{
        FakeScript, FakeSpawner, TempDir, VirtualClock, lines, secs,
    };
    use crate::makemkv::hk;
    use crate::makemkv::runner::{CancelFlag, DEFAULT_POLL_INTERVAL, DEFAULT_RIP_IDLE_TIMEOUT};
    use std::sync::Arc;

    fn plan(destination: &Path) -> BackupPlan {
        BackupPlan {
            source: DiscSource::disc(0),
            destination: destination.to_path_buf(),
            decrypt: true,
            cache_mb: 128,
            noscan: true,
            extra_options: vec!["--directio=true".to_string()],
            limits: RunLimits {
                poll_interval: DEFAULT_POLL_INTERVAL,
                overall_timeout: None,
                idle_timeout: Some(DEFAULT_RIP_IDLE_TIMEOUT),
                hk_stall_after: hk::DEFAULT_STALL_THRESHOLD,
                hk_abort_after: Some(hk::DEFAULT_ABORT_AFTER),
                stall_after: None,
                stall_abort_after: None,
                startup_stall_abort_after: None,
            },
        }
    }

    fn run(
        plan: &BackupPlan,
        script: FakeScript,
        cancel: CancelFlag,
    ) -> (
        BackupOutcome,
        Vec<BackupSignal>,
        Arc<FakeSpawner>,
        Arc<VirtualClock>,
    ) {
        let clock = Arc::new(VirtualClock::new());
        let spawner = Arc::new(FakeSpawner::new(clock.clone(), vec![script]));
        let mut signals = Vec::new();
        let outcome = run_backup(
            plan,
            spawner.as_ref(),
            clock.as_ref(),
            &cancel,
            &mut |signal| signals.push(signal),
        );
        (outcome, signals, spawner, clock)
    }

    #[test]
    fn backup_command_keeps_all_switches_before_verb_and_decrypt_once() {
        let plan = plan(Path::new(r"D:\Backups\Disc1"));
        let args = plan.command().build();
        assert_eq!(args[0], "makemkvcon64.exe");
        assert_eq!(args[1], "-r");
        let verb = args.iter().position(|arg| arg == "backup").expect("backup");
        assert_eq!(verb, args.len() - 3, "backup 后只有 source+destination");
        assert_eq!(args[verb + 1], "disc:0");
        assert_eq!(args[verb + 2], r"D:\Backups\Disc1");
        assert_eq!(args.iter().filter(|arg| *arg == "--decrypt").count(), 1);
        assert!(args[..verb].iter().any(|arg| arg == "--directio=true"));
        assert!(args[..verb].iter().any(|arg| arg == "--cache=128"));
        assert!(
            !args.iter().any(|arg| arg.starts_with("--minlength")),
            "backup 不得输出 --minlength：{args:?}"
        );
        let decrypt = args.iter().position(|arg| arg == "--decrypt").unwrap();
        assert!(decrypt < verb);
    }

    #[test]
    fn successful_backup_reports_created_entries_and_progress() {
        let dir = TempDir::new("backup-success");
        let destination = dir.path().join("out");
        let plan = plan(&destination);
        let script = FakeScript::new()
            .line(secs(0), lines::prgc(5000, 0, "Analyzing seamless segments"))
            .line(secs(0), lines::prgv(0, 0, 65535))
            .line(secs(1), lines::prgv(32767, 32768, 65535))
            .line(secs(2), lines::prgv(65535, 65535, 65535))
            .exit_with_files(
                0,
                vec![
                    destination.join("BDMV").join("index.bdmv"),
                    destination.join("discatt.dat"),
                ],
            );
        let (outcome, signals, _spawner, _clock) = run(&plan, script, CancelFlag::new());
        assert_eq!(outcome.status, BackupStatus::Success);
        assert!(outcome.error.is_none());
        assert_eq!(outcome.exit_code, Some(0));
        assert!(!outcome.destination_existed_before);
        assert!(outcome.retained_partials.is_empty(), "成功时没有残留");
        assert_eq!(
            outcome.created_entries.len(),
            2,
            "{:?}",
            outcome.created_entries
        );
        assert!(
            outcome
                .created_entries
                .iter()
                .any(|entry| entry.kind == BackupEntryKind::Dir)
        );
        // 阶段文本 + 百分比信号都收到。
        assert!(signals.iter().any(|signal| matches!(
            signal,
            BackupSignal::Progress { message, .. } if message.contains("Analyzing")
        )));
        assert!(signals.iter().any(|signal| matches!(
            signal,
            BackupSignal::Progress { percent, .. } if (*percent - 50.0).abs() < 0.1
        )));
        // 命令 argv 正确（robot + backup + decrypt）。
        let spawned = _spawner.spawned_commands();
        assert_eq!(spawned.len(), 1);
        let args = spawned[0].build();
        assert!(args.contains(&"backup".to_string()));
        assert!(args.contains(&"--decrypt".to_string()));
    }

    #[test]
    fn failed_backup_retains_partial_entries_and_maps_exit_code() {
        let dir = TempDir::new("backup-failed");
        let destination = dir.path().join("out");
        let plan = plan(&destination);
        let script = FakeScript::new()
            .line(secs(0), lines::prgv(100, 65535, 65535))
            .exit_with_files(7, vec![destination.join("BDMV").join("index.bdmv")]);
        let (outcome, _signals, _spawner, _clock) = run(&plan, script, CancelFlag::new());
        assert_eq!(outcome.status, BackupStatus::Failed);
        let error = outcome.error.expect("失败必须带错误");
        assert_eq!(error.code, "MAKEMKV_EXIT_FAILED");
        assert!(error.message.contains('7'), "{}", error.message);
        assert!(!outcome.created_entries.is_empty());
        assert_eq!(
            outcome.retained_partials, outcome.created_entries,
            "失败时变化条目必须原样保留（不自动删除）"
        );
        assert!(
            destination.join("BDMV").join("index.bdmv").is_file(),
            "partial 文件必须保留在磁盘上"
        );
    }

    #[test]
    fn cancelled_backup_reports_cancelled_and_retains_partial_entries() {
        let dir = TempDir::new("backup-cancel");
        let destination = dir.path().join("out");
        let plan = plan(&destination);
        // 预置一个已有文件：取消后必须还在（绝不删用户文件）。
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(destination.join("discatt.dat"), b"existing").unwrap();
        let cancel = CancelFlag::new();
        cancel.cancel();
        let script = FakeScript::new()
            .write_at(
                secs(0),
                vec![destination.join("AACS").join("Content000.cer")],
            )
            .hang();
        let (outcome, _signals, spawner, _clock) = run(&plan, script, cancel);
        assert_eq!(outcome.status, BackupStatus::Cancelled);
        assert_eq!(outcome.error.expect("取消原因").code, "MAKEMKV_CANCELLED");
        assert_eq!(spawner.kill_calls(), 1, "取消到点必须主动 kill 子进程");
        assert!(
            destination.join("discatt.dat").is_file(),
            "已有文件不得被删"
        );
        assert!(outcome.destination_existed_before);
        // cancel 前脚本还没写文件（run_command 在 spawn 后立即检查取消），因此没有新增条目；
        // 但结果必须是「保留」语义（retained_partials 是 created 的子集/相等）。
        assert_eq!(outcome.retained_partials, outcome.created_entries);
    }

    #[test]
    fn stalled_backup_is_killed_and_classified() {
        let dir = TempDir::new("backup-stalled");
        let destination = dir.path().join("out");
        let mut plan = plan(&destination);
        plan.limits.stall_after = Some(secs(30));
        plan.limits.stall_abort_after = Some(secs(60));
        plan.limits.overall_timeout = None;
        // 先正常输出,然后永久静默 → 通用停滞主动 kill。
        let script = FakeScript::new()
            .line(secs(0), lines::prgv(10, 100, 65535))
            .hang();
        let (outcome, signals, spawner, _clock) = run(&plan, script, CancelFlag::new());
        assert_eq!(outcome.status, BackupStatus::Failed);
        assert_eq!(outcome.error.unwrap().code, "MAKEMKV_STALLED");
        assert_eq!(spawner.kill_calls(), 1);
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, BackupSignal::Hk { stalled: true, .. })),
            "通用停滞横幅必须发出：{signals:?}"
        );
    }

    #[test]
    fn spawn_failure_is_reported_without_outputs() {
        let clock = Arc::new(VirtualClock::new());
        let spawner = FakeSpawner::failing(clock.clone(), "makemkvcon 缺失");
        let plan = plan(Path::new(r"D:\Backups\None"));
        let mut signals = Vec::new();
        let outcome = run_backup(
            &plan,
            &spawner,
            clock.as_ref(),
            &CancelFlag::new(),
            &mut |signal| signals.push(signal),
        );
        assert_eq!(outcome.status, BackupStatus::Failed);
        let error = outcome.error.expect("spawn 失败信息");
        assert_eq!(error.code, "MAKEMKV_SPAWN_FAILED");
        assert!(error.message.contains("缺失"));
        assert!(outcome.created_entries.is_empty());
        assert!(outcome.retained_partials.is_empty());
        assert!(signals.is_empty());
    }

    #[test]
    fn disc_open_failure_message_5010_maps_to_open_failed() {
        let dir = TempDir::new("backup-open-failed");
        let destination = dir.path().join("out");
        let plan = plan(&destination);
        let script = FakeScript::new()
            .line(secs(0), lines::msg(5010, 0x02, &[], "打开光盘失败"))
            .exit(1);
        let (outcome, signals, _spawner, _clock) = run(&plan, script, CancelFlag::new());
        assert_eq!(outcome.status, BackupStatus::Failed);
        let error = outcome.error.expect("错误");
        assert_eq!(error.code, "MAKEMKV_OPEN_FAILED");
        assert!(
            signals
                .iter()
                .any(|signal| matches!(signal, BackupSignal::Warning { message } if message.contains("打开光盘失败"))),
            "5010 必须作为警告展示：{signals:?}"
        );
    }

    #[test]
    fn existing_destination_entries_are_not_reported_as_created() {
        let dir = TempDir::new("backup-existing");
        let destination = dir.path().join("out");
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(destination.join("old.dat"), b"old").unwrap();
        let plan = plan(&destination);
        let script = FakeScript::new().exit(0);
        let (outcome, _signals, _spawner, _clock) = run(&plan, script, CancelFlag::new());
        assert_eq!(outcome.status, BackupStatus::Success);
        assert!(outcome.destination_existed_before);
        assert!(
            outcome.created_entries.is_empty(),
            "未变化的既有条目不得算产物：{:?}",
            outcome.created_entries
        );
        // R86 W6：目标目录非空 → 产物校验通过（不要求本次有新变化），仍为 Success。
        assert!(!outcome.kill_unconfirmed);
    }

    // ── R86 W5：模块内来源类型防线（非 disc 直接失败，不 spawn）─────────────

    #[test]
    fn non_disc_source_is_rejected_without_spawning() {
        for (index, source) in [
            DiscSource::iso(r"D:\movies\disc.iso"),
            DiscSource::file(r"D:\movies\BDMV"),
            DiscSource::dev_letter('F'),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = TempDir::new(&format!("backup-source-guard-{index}"));
            let destination = dir.path().join("out");
            let mut plan = plan(&destination);
            plan.source = source;
            // 纯校验入口给出稳定错误码。
            let failure = plan.validate_source().expect_err("非 disc 来源必须被拒绝");
            assert_eq!(failure.code, "MAKEMKV_BACKUP_SOURCE_UNSUPPORTED");
            assert!(failure.message.contains("disc:"), "{}", failure.message);
            // 编排入口：不 spawn 任何进程，直接失败（不白跑一次 makemkvcon）。
            let script = FakeScript::new().exit(0);
            let (outcome, signals, spawner, _clock) = run(&plan, script, CancelFlag::new());
            assert_eq!(outcome.status, BackupStatus::Failed);
            assert_eq!(
                outcome.error.expect("来源不支持错误").code,
                "MAKEMKV_BACKUP_SOURCE_UNSUPPORTED"
            );
            assert!(outcome.created_entries.is_empty());
            assert!(outcome.retained_partials.is_empty());
            assert!(signals.is_empty(), "未 spawn 不应有进度/HK 信号");
            assert!(
                spawner.spawned_commands().is_empty(),
                "非 disc 来源不得 spawn makemkvcon"
            );
            assert_eq!(spawner.kill_calls(), 0);
        }
        // disc: 来源通过防线（不误伤正常路径）。
        let dir = TempDir::new("backup-source-guard-ok");
        let ok_plan = plan(&dir.path().join("out"));
        assert!(ok_plan.validate_source().is_ok());
    }

    // ── R86 W6：退出码 0 但无任何产物 → 不得判 Success ─────────────────────

    #[test]
    fn exit_zero_with_empty_destination_is_failed_no_output() {
        let dir = TempDir::new("backup-empty-output");
        let destination = dir.path().join("out");
        let plan = plan(&destination);
        // 目标目录从未创建、进程正常退出 0（真机异常时可能出现）→ 产物校验失败。
        let script = FakeScript::new().exit(0);
        let (outcome, _signals, spawner, _clock) = run(&plan, script, CancelFlag::new());
        assert_eq!(
            outcome.status,
            BackupStatus::Failed,
            "退出码 0 + 空产物不得判成功：{outcome:?}"
        );
        let error = outcome.error.expect("空备份必须带诊断");
        assert_eq!(error.code, "MAKEMKV_NO_OUTPUT");
        assert!(
            error.message.contains("没有任何顶层条目"),
            "{}",
            error.message
        );
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(spawner.kill_calls(), 0);
        assert!(outcome.created_entries.is_empty());
        assert!(outcome.retained_partials.is_empty());
    }

    #[test]
    fn exit_zero_with_empty_directory_is_failed_no_output() {
        let dir = TempDir::new("backup-empty-dir");
        let destination = dir.path().join("out");
        // 目标目录存在但没有任何顶层条目（MakeMKV 对已存在目录可能早退）。
        std::fs::create_dir_all(&destination).unwrap();
        let plan = plan(&destination);
        let (outcome, _signals, _spawner, _clock) =
            run(&plan, FakeScript::new().exit(0), CancelFlag::new());
        assert_eq!(outcome.status, BackupStatus::Failed);
        let error = outcome.error.expect("空目录必须带诊断");
        assert_eq!(error.code, "MAKEMKV_NO_OUTPUT");
        assert!(
            error.message.contains("没有任何顶层条目"),
            "{}",
            error.message
        );
        assert!(outcome.created_entries.is_empty());
        assert!(outcome.retained_partials.is_empty());
    }

    #[test]
    fn missing_file_destination_is_failed_no_output() {
        let dir = TempDir::new("backup-missing-iso");
        let destination = dir.path().join("disc.iso");
        let plan = plan(&destination);
        let (outcome, _signals, _spawner, _clock) =
            run(&plan, FakeScript::new().exit(0), CancelFlag::new());
        assert_eq!(outcome.status, BackupStatus::Failed);
        let error = outcome.error.expect("目标不存在必须带诊断");
        assert_eq!(error.code, "MAKEMKV_NO_OUTPUT");
        assert!(error.message.contains("不存在"), "{}", error.message);
        assert!(!destination.exists());
        assert!(outcome.created_entries.is_empty());
        assert!(outcome.retained_partials.is_empty());
    }

    #[test]
    fn zero_byte_file_destination_is_failed_no_output() {
        let dir = TempDir::new("backup-zero-byte-iso");
        let destination = dir.path().join("disc.iso");
        // 运行前已有 0 字节文件：进程退出 0 也不能当成有效 ISO 产物。
        std::fs::write(&destination, b"").unwrap();
        let plan = plan(&destination);
        let (outcome, _signals, _spawner, _clock) =
            run(&plan, FakeScript::new().exit(0), CancelFlag::new());
        assert_eq!(outcome.status, BackupStatus::Failed);
        let error = outcome.error.expect("0 字节文件必须失败");
        assert_eq!(error.code, "MAKEMKV_NO_OUTPUT");
        assert!(error.message.contains("0 字节"), "{}", error.message);
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.created_entries.is_empty());
        // 运行前就存在的 0 字节文件指纹未变 → 不算本次变化条目，但绝不自动删除。
        assert!(outcome.retained_partials.is_empty());
        assert!(destination.is_file(), "0 字节文件不得被自动删除");
    }

    // ── DVD ISO 单文件产物（MakeMKV 对 DVD 的 backup 产物 = 目标路径本身）────

    #[test]
    fn dvd_iso_file_artifact_is_accepted_as_success() {
        let dir = TempDir::new("backup-iso-success");
        let destination = dir.path().join("disc.iso");
        let plan = plan(&destination);
        let script = FakeScript::new()
            .line(secs(0), lines::prgv(65535, 65535, 65535))
            .exit_with_files(0, vec![destination.clone()]);
        let (outcome, _signals, _spawner, _clock) = run(&plan, script, CancelFlag::new());
        assert_eq!(
            outcome.status,
            BackupStatus::Success,
            "DVD 单文件 ISO 产物必须判成功：{outcome:?}"
        );
        assert!(outcome.error.is_none());
        assert_eq!(outcome.exit_code, Some(0));
        assert!(!outcome.destination_existed_before);
        assert!(outcome.retained_partials.is_empty(), "成功时没有残留");
        assert_eq!(
            outcome.created_entries,
            vec![BackupEntry {
                path: destination.clone(),
                kind: BackupEntryKind::File,
            }],
            "产物必须是目标 ISO 文件本身（headless 结果 / archive 记录依赖该条目）"
        );
        let metadata = std::fs::metadata(&destination).expect("ISO 文件必须落盘");
        assert!(metadata.is_file());
        assert!(metadata.len() > 0);
        assert!(!destination.is_dir(), "DVD backup 产物不是目录");
    }

    #[test]
    fn failed_iso_backup_retains_partial_file_without_deleting() {
        let dir = TempDir::new("backup-iso-failed");
        let destination = dir.path().join("disc.iso");
        let plan = plan(&destination);
        let script = FakeScript::new().exit_with_files(7, vec![destination.clone()]);
        let (outcome, _signals, _spawner, _clock) = run(&plan, script, CancelFlag::new());
        assert_eq!(outcome.status, BackupStatus::Failed);
        assert_eq!(
            outcome.error.expect("失败必须带错误").code,
            "MAKEMKV_EXIT_FAILED"
        );
        assert_eq!(
            outcome.created_entries,
            vec![BackupEntry {
                path: destination.clone(),
                kind: BackupEntryKind::File,
            }],
            "失败时出现的 ISO 文件必须计入变化条目"
        );
        assert_eq!(
            outcome.retained_partials, outcome.created_entries,
            "失败时单文件产物必须原样保留（不自动删除）"
        );
        assert!(destination.is_file(), "partial ISO 必须保留在磁盘上");
        assert!(std::fs::metadata(&destination).unwrap().len() > 0);
    }

    #[test]
    fn preexisting_iso_file_is_still_reported_as_product_on_success() {
        let dir = TempDir::new("backup-iso-existing");
        let destination = dir.path().join("disc.iso");
        std::fs::write(&destination, b"existing iso payload").unwrap();
        let plan = plan(&destination);
        let (outcome, _signals, _spawner, _clock) =
            run(&plan, FakeScript::new().exit(0), CancelFlag::new());
        assert_eq!(outcome.status, BackupStatus::Success);
        assert!(
            outcome.destination_existed_before,
            "已存在的 ISO 文件也算运行前目标已存在"
        );
        // 指纹未变（文件原样），但成功时单文件产物仍必须上报给 headless/archive。
        assert_eq!(
            outcome.created_entries,
            vec![BackupEntry {
                path: destination,
                kind: BackupEntryKind::File,
            }]
        );
        assert!(outcome.retained_partials.is_empty());
    }

    // ── R86 W7：kill_unconfirmed 透传到备份结果 ─────────────────────────────

    #[test]
    fn cancelled_backup_propagates_kill_unconfirmed() {
        let dir = TempDir::new("backup-kill-unconfirmed");
        let destination = dir.path().join("out");
        let backup_plan = plan(&destination);
        let cancel = CancelFlag::new();
        cancel.cancel();
        // 模拟内核 IRP 挂起：TerminateProcess 只标记、进程不退出 → kill 未确认。
        let script = FakeScript::new().hang().ignore_kill();
        let (outcome, _signals, spawner, _clock) = run(&backup_plan, script, cancel);
        assert_eq!(outcome.status, BackupStatus::Cancelled);
        assert_eq!(spawner.kill_calls(), 1);
        assert!(
            outcome.kill_unconfirmed,
            "runner 的 kill_unconfirmed 必须透传到备份结果"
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
        let dir_ok = TempDir::new("backup-kill-confirmed");
        let plan_ok = plan(&dir_ok.path().join("out"));
        let cancel_ok = CancelFlag::new();
        cancel_ok.cancel();
        let (outcome_ok, _signals, _spawner, _clock) =
            run(&plan_ok, FakeScript::new().hang(), cancel_ok);
        assert_eq!(outcome_ok.status, BackupStatus::Cancelled);
        assert!(!outcome_ok.kill_unconfirmed);
        assert!(
            !outcome_ok
                .warnings
                .iter()
                .any(|warning| warning.starts_with("[MAKEMKV_KILL_UNCONFIRMED]"))
        );
    }
}
