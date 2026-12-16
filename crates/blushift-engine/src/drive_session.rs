//! 设备会话预检（R121）：每次独占光驱操作开始前统一的「按盘清状态 + 固定顺序加锁 + 有界静默」。
//!
//! ## 背景与目标
//! R120 为每盘增加了跨进程命名互斥；本模块把所有独占操作（probe/play/preview/thumbnail/
//! rip/backup/CD rip/calibration/raw）接到同一个 preflight 入口，并保证：
//! 1. **按盘隔离**：只处理本次 `drive` 对应的租约/瞬态状态；其它盘的活动、租约、日志、缓存
//!    一律不动；不按进程名 kill 任何东西，绝不清理其它盘。
//! 2. **固定加锁顺序（禁止反向）**：同 kind 残留清理（可选）→ `DriveLeaseManager::global()
//!    .acquire(drive, kind, Wait(≤1.5s))`（单次调用内先进程内租约表锁、再非阻塞
//!    `CreateMutexW`，从不「持跨进程锁等进程内锁」）→ 有界静默 → 返回 RAII 租约。
//! 3. **不误杀 active 合法操作**：加锁失败即返回 `[DRIVE_BUSY]`/`[DRIVE_BUSY_CROSS_PROCESS]`，
//!    由 UI 询问「先停止并继续」；只有本次 drive 的「已结束/失败/孤儿」瞬态状态才允许清理。
//! 4. **失败/取消/panic 不留锁**：租约由 `DriveLease::Drop` 释放（含跨进程命名锁句柄）。
//!
//! ## 未落地（报告列给 root）
//! 本应用 own child（makemkvcon/mpv）的 **PID→drive 注册表**尚未建立（R119 建议 P0-2）；
//! 因此本模块**不做任何子进程 kill**（宁可不杀也不误杀），孤儿兜底仍靠任务槽位 Job Object
//! (`KILL_ON_JOB_CLOSE`) 与 R117 probe preflight。数据模型里已有 drive 关联的 active 会话：
//! `ActiveProbe.drive` / `ActiveBdRip.drive` / `ActiveBdBackup.drive` / 播放会话 lease drive。

use std::time::{Duration, Instant};

use crate::drive_lease::{DriveLease, DriveLeaseManager, LeaseKind, LeasePolicy};

/// 独占操作类型（决定进程内租约 kind + 报告文案）。
///
/// `Preview`/`Thumbnail`/`Calibration`/`RawCli` 目前由播放/缩略图/校准/raw 路径的
/// `LeaseKind` 映射覆盖（`from_lease_kind`），保留完整枚举供后续按 kind 细分清理策略。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriveSessionKind {
    /// 读盘类探测（光盘识别/TOC/BD 标题探测）。
    Probe,
    /// 播放/菜单（mpv + libmmbd）。
    Playback,
    /// 抓取页标题预览（复用播放会话）。
    Preview,
    /// 逐轨缩略图批次（复用播放会话抽帧）。
    Thumbnail,
    /// BD/DVD 抓取（MakeMKV mkv）。
    BdRip,
    /// 整盘备份（MakeMKV backup）。
    Backup,
    /// CD 音频抓轨（cyanrip）。
    CdRip,
    /// 读偏移校准（cyanrip）。
    Calibration,
    /// 专家 raw/firmware/disc:N 原样命令。
    RawCli,
}

impl DriveSessionKind {
    /// 对应的进程内租约类型。
    pub(crate) fn lease_kind(self) -> LeaseKind {
        match self {
            Self::Probe | Self::Preview | Self::Thumbnail | Self::RawCli => LeaseKind::Probe,
            Self::Playback => LeaseKind::Playback,
            Self::BdRip => LeaseKind::BdRip,
            Self::Backup => LeaseKind::Backup,
            Self::CdRip | Self::Calibration => LeaseKind::CdRip,
        }
    }

    /// 稳定小写标识（日志/报告）。
    #[allow(dead_code)]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Playback => "playback",
            Self::Preview => "preview",
            Self::Thumbnail => "thumbnail",
            Self::BdRip => "bd_rip",
            Self::Backup => "backup",
            Self::CdRip => "cd_rip",
            Self::Calibration => "calibration",
            Self::RawCli => "raw_cli",
        }
    }

    /// 中文标签。
    pub(crate) fn label_zh(self) -> &'static str {
        match self {
            Self::Probe => "探测",
            Self::Playback => "播放",
            Self::Preview => "预览",
            Self::Thumbnail => "缩略图",
            Self::BdRip => "蓝光抓取",
            Self::Backup => "整盘备份",
            Self::CdRip => "CD 抓取",
            Self::Calibration => "偏移校准",
            Self::RawCli => "专家命令",
        }
    }

    /// 从既有 `LeaseKind` 映射（`disc:N` 保守租约/兼容旧调用点用；Playback/CdRip 归入本
    /// 业务类型）。仅用于报告文案，不改变租约 kind。
    #[allow(dead_code)]
    pub(crate) fn from_lease_kind(kind: LeaseKind) -> Self {
        match kind {
            LeaseKind::Playback => Self::Playback,
            LeaseKind::BdRip => Self::BdRip,
            LeaseKind::Backup => Self::Backup,
            LeaseKind::CdRip => Self::CdRip,
            LeaseKind::Probe => Self::Probe,
        }
    }

    /// 默认静默等待（播放类由 mpv 自己打开设备，只需很短缓冲）。
    fn default_settle(self) -> Duration {
        match self {
            Self::Playback | Self::Preview | Self::Thumbnail => Duration::from_millis(40),
            _ => Duration::from_millis(120),
        }
    }
}

/// 等锁上限（≤1.5s；超时返回 stable busy 错误，绝不无限阻塞）。
pub(crate) const DRIVE_SESSION_LOCK_WAIT: Duration = Duration::from_millis(1500);

/// 静默探活失败后的重试间隔。
const QUIET_RETRY_DELAY: Duration = Duration::from_millis(100);

/// preflight 请求。
pub(crate) struct DriveSessionRequest<'a> {
    /// 物理盘符（大小写均可，内部规范化）。
    pub(crate) drive: char,
    /// 操作类型。
    pub(crate) kind: DriveSessionKind,
    /// 等锁上限。
    pub(crate) lock_wait: Duration,
    /// 同 kind 本应用残留清理回调：**加锁前**执行（避免旧会话自己持租约导致自锁）；只允许清理
    /// 「已结束/失败/孤儿」瞬态状态，返回清理项描述。禁止 kill 其它 active 合法操作（返回
    /// `Err` 即中止 preflight，由 UI 询问用户）。
    pub(crate) cleanup: Option<&'a dyn Fn(char) -> Result<Vec<String>, String>>,
    /// 设备静默探活回调（可选；Err = 未静默）。失败重试 1 次，仍失败返回明确错误。
    pub(crate) quiet: Option<&'a dyn Fn(char) -> Result<(), String>>,
    /// 静默等待时长（`None` = 按 kind 默认；单测传 `Some(Duration::ZERO)`）。
    pub(crate) settle: Option<Duration>,
}

impl<'a> DriveSessionRequest<'a> {
    /// 最小请求（等锁 1.5s、按 kind 静默、无 cleanup/quiet）。
    pub(crate) fn new(drive: char, kind: DriveSessionKind) -> Self {
        Self {
            drive,
            kind,
            lock_wait: DRIVE_SESSION_LOCK_WAIT,
            cleanup: None,
            quiet: None,
            settle: None,
        }
    }
}

/// preflight 结果（调用方写日志；含等锁/清理/静默证据，不含路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DriveSessionReport {
    /// 大写盘符。
    pub(crate) drive: char,
    /// 操作类型。
    pub(crate) kind: DriveSessionKind,
    /// 等锁耗时（毫秒）。
    pub(crate) lock_wait_ms: u128,
    /// 清理项（无 = 空）。
    pub(crate) cleaned: Vec<String>,
    /// 静默等待耗时（毫秒）。
    pub(crate) quiet_wait_ms: u128,
    /// 是否做过一次静默探活重试。
    pub(crate) quiet_retried: bool,
}

impl DriveSessionReport {
    /// 单行日志文本（可复制；不含路径）。
    pub(crate) fn log_line(&self) -> String {
        let cleaned = if self.cleaned.is_empty() {
            "无".to_string()
        } else {
            self.cleaned.join("；")
        };
        format!(
            "设备会话预检通过：光驱 {}:（{}）等锁 {}ms，静默 {}ms{}，清理：{cleaned}",
            self.drive,
            self.kind.label_zh(),
            self.lock_wait_ms,
            self.quiet_wait_ms,
            if self.quiet_retried { "（重试 1 次）" } else { "" }
        )
    }
}

/// **独占光驱操作统一 preflight**：清理（可选）→ 固定顺序加锁（≤1.5s）→ 有界静默（可重试 1
/// 次）→ 返回 RAII 租约 + 报告。失败路径不残留租约。
///
/// # 错误
/// `[DRIVE_INVALID]` / `[DRIVE_BUSY]`（本进程占用，含占用者信息）/
/// `[DRIVE_BUSY_CROSS_PROCESS]`（其它实例/进程占用）/ `[DRIVE_SESSION_PREFLIGHT_FAILED]`
/// （设备两次未静默）/ cleanup 回调原样错误（如 R117 `[MAKEMKV_KILL_UNCONFIRMED]`）。
pub(crate) fn acquire_drive_session(
    request: DriveSessionRequest<'_>,
) -> Result<(DriveLease, DriveSessionReport), String> {
    let kind = request.kind;
    let drive = crate::drive_lease::normalize_drive(request.drive).ok_or_else(|| {
        format!(
            "[DRIVE_INVALID] 非法盘符 {:?}：设备会话预检只接受 A-Z 字母（可带冒号，如 \"F\" / \"F:\"）",
            request.drive
        )
    })?;

    // 1) 同 kind 本应用残留清理（加锁前；按本次 drive 传入，只允许清本盘瞬态状态）。
    let cleaned = match request.cleanup {
        Some(cleanup) => cleanup(drive)?,
        None => Vec::new(),
    };

    // 2) 固定顺序加锁：进程内租约表 + 跨进程命名互斥在同一次 acquire 内完成（见模块文档）。
    let lock_started = Instant::now();
    let lease = DriveLeaseManager::global()
        .acquire(
            drive,
            kind.lease_kind(),
            LeasePolicy::wait(request.lock_wait),
        )
        .map_err(|error| error.to_string())?;
    let lock_wait = lock_started.elapsed();
    lease.set_note(format!("{} 会话预检", kind.label_zh()));

    // 3) 有界设备静默：短睡眠 + 可选探活（失败重试 1 次；仍失败则释放租约并返回明确错误）。
    let settle = request.settle.unwrap_or_else(|| kind.default_settle());
    let quiet_started = Instant::now();
    let mut quiet_retried = false;
    let mut wait = settle;
    if let Some(quiet) = request.quiet {
        if let Err(first_error) = quiet(drive) {
            quiet_retried = true;
            std::thread::sleep(QUIET_RETRY_DELAY);
            wait = wait.max(QUIET_RETRY_DELAY);
            if let Err(second_error) = quiet(drive) {
                drop(lease);
                return Err(format!(
                    "[DRIVE_SESSION_PREFLIGHT_FAILED] 光驱 {drive}: 设备未在预检中静默\
                     （首次：{first_error}；重试：{second_error}）；已释放设备租约。\
                     请稍后重试/重新插盘，或重启应用后再试"
                ));
            }
        }
    }
    if !wait.is_zero() {
        std::thread::sleep(wait);
    }
    let quiet_wait = quiet_started.elapsed();

    Ok((
        lease,
        DriveSessionReport {
            drive,
            kind,
            lock_wait_ms: lock_wait.as_millis(),
            cleaned,
            quiet_wait_ms: quiet_wait.as_millis(),
            quiet_retried,
        },
    ))
}

/// 便捷入口：preflight + 写全局日志（R116），返回租约（各既有 `acquire` 调用点直接替换）。
pub(crate) fn acquire_drive_session_logged(
    drive: char,
    kind: DriveSessionKind,
) -> Result<DriveLease, String> {
    match acquire_drive_session(DriveSessionRequest::new(drive, kind)) {
        Ok((lease, report)) => {
            crate::logging::record_info("drive.preflight", report.log_line());
            Ok(lease)
        }
        Err(error) => {
            crate::logging::record_warn(
                "drive.preflight",
                format!(
                    "设备会话预检失败：光驱 {drive}:（{}）：{error}",
                    kind.label_zh()
                ),
            );
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win_named_lock::test_support::run_with_watchdog;
    use std::sync::Mutex;

    /// helper 固定用生产 global 租约表；本模块测试串行执行，避免并行测试通过同名命名互斥
    /// 互相干扰（同时验证「同盘串行、不同盘并行」语义）。
    static TEST_SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        TEST_SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 本模块测试专用盘符（不与 commands/player 单测使用的盘符重合）。
    const DRIVE_A: char = 'K';
    const DRIVE_B: char = 'L';
    const DRIVE_C: char = 'M';
    const DRIVE_D: char = 'N';
    const DRIVE_E: char = 'O';
    const DRIVE_F: char = 'S';

    fn request(drive: char, kind: DriveSessionKind) -> DriveSessionRequest<'static> {
        DriveSessionRequest {
            settle: Some(Duration::ZERO),
            ..DriveSessionRequest::new(drive, kind)
        }
    }

    #[test]
    fn preflight_acquires_lock_and_returns_report_within_watchdog() {
        let _serial = serial();
        let (lease, report) = run_with_watchdog(
            "preflight 获取设备租约",
            Duration::from_secs(60),
            || acquire_drive_session(request(DRIVE_A, DriveSessionKind::BdRip)).expect("预检"),
        );
        assert_eq!(report.drive, DRIVE_A);
        assert_eq!(report.kind, DriveSessionKind::BdRip);
        assert!(report.lock_wait_ms < 1_500);
        assert!(report.cleaned.is_empty());
        assert!(lease.owner().is_some(), "必须真正持有租约");
        drop(lease);
        let again = acquire_drive_session(request(DRIVE_A, DriveSessionKind::BdRip))
            .expect("释放后应可再次预检");
        drop(again);
    }

    #[test]
    fn busy_returns_stable_error_without_killing_or_deadlock() {
        let _serial = serial();
        let first = acquire_drive_session(request(DRIVE_A, DriveSessionKind::Playback))
            .expect("首次预检")
            .0;
        let started = Instant::now();
        let error = run_with_watchdog("preflight 冲突返回", Duration::from_secs(60), || {
            acquire_drive_session(DriveSessionRequest {
                lock_wait: Duration::from_millis(120),
                settle: Some(Duration::ZERO),
                ..DriveSessionRequest::new(DRIVE_A, DriveSessionKind::BdRip)
            })
            .expect_err("同盘占用必须返回 busy")
        });
        let elapsed = started.elapsed();
        assert!(error.starts_with("[DRIVE_BUSY]"), "稳定错误码：{error}");
        assert!(
            error.contains("「播放」"),
            "必须指出占用者（UI 询问先停止并继续）：{error}"
        );
        assert!(elapsed < Duration::from_secs(2), "不得死等：{elapsed:?}");
        drop(first);
        let again = acquire_drive_session(request(DRIVE_A, DriveSessionKind::BdRip))
            .expect("占用释放后应成功");
        drop(again);
    }

    #[test]
    fn cleanup_runs_before_lock_is_drive_scoped_and_reported() {
        let _serial = serial();
        let seen_drives = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&seen_drives);
        let cleanup = move |drive: char| -> Result<Vec<String>, String> {
            seen.lock().unwrap().push(drive);
            Ok(vec![format!("光驱 {drive}: 旧探测槽位（已结束）")])
        };
        let (lease, report) = acquire_drive_session(DriveSessionRequest {
            cleanup: Some(&cleanup),
            ..request(DRIVE_C, DriveSessionKind::Probe)
        })
        .expect("清理后应成功");
        drop(lease);
        assert_eq!(*seen_drives.lock().unwrap(), vec![DRIVE_C]);
        assert!(report.cleaned[0].contains("光驱 M:"));
        assert!(report.log_line().contains("清理："));
    }

    #[test]
    fn cleanup_error_aborts_before_lock_and_leaves_no_placeholder() {
        let _serial = serial();
        let cleanup = |_drive: char| -> Result<Vec<String>, String> {
            Err("[MAKEMKV_KILL_UNCONFIRMED] 上一次探测未确认退出".to_string())
        };
        let error = acquire_drive_session(DriveSessionRequest {
            cleanup: Some(&cleanup),
            ..request(DRIVE_D, DriveSessionKind::Probe)
        })
        .expect_err("清理失败必须中止 preflight");
        assert!(error.starts_with("[MAKEMKV_KILL_UNCONFIRMED]"), "{error}");
        let lease = acquire_drive_session(request(DRIVE_D, DriveSessionKind::Probe))
            .expect("清理失败后租约表应干净");
        drop(lease);
    }

    #[test]
    fn quiet_probe_retries_once_then_reports_clear_error() {
        let _serial = serial();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let attempts_for_quiet = std::sync::Arc::clone(&attempts);
        let quiet = move |_drive: char| -> Result<(), String> {
            if attempts_for_quiet.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                Err("设备未就绪".to_string())
            } else {
                Ok(())
            }
        };
        let (lease, report) = acquire_drive_session(DriveSessionRequest {
            quiet: Some(&quiet),
            settle: Some(Duration::ZERO),
            ..DriveSessionRequest::new(DRIVE_E, DriveSessionKind::Playback)
        })
        .expect("重试一次后应成功");
        drop(lease);
        assert!(report.quiet_retried);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 2);

        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let attempts_for_quiet = std::sync::Arc::clone(&attempts);
        let quiet = move |_drive: char| -> Result<(), String> {
            attempts_for_quiet.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err("设备忙".to_string())
        };
        let error = run_with_watchdog("静默探活两次失败返回", Duration::from_secs(60), move || {
            acquire_drive_session(DriveSessionRequest {
                quiet: Some(&quiet),
                settle: Some(Duration::ZERO),
                ..DriveSessionRequest::new(DRIVE_E, DriveSessionKind::Playback)
            })
            .expect_err("两次静默失败必须报错")
        });
        assert!(
            error.starts_with("[DRIVE_SESSION_PREFLIGHT_FAILED]"),
            "明确错误码：{error}"
        );
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 2);
        let lease = acquire_drive_session(request(DRIVE_E, DriveSessionKind::Playback))
            .expect("静默失败后租约必须已释放");
        drop(lease);
    }

    #[test]
    fn panic_unwinding_releases_session_lock() {
        let _serial = serial();
        let result = std::panic::catch_unwind(|| {
            let (lease, _report) =
                acquire_drive_session(request(DRIVE_F, DriveSessionKind::BdRip)).expect("预检");
            panic!("模拟任务 panic（lease={:?} 在栈上）", lease.drive());
        });
        assert!(result.is_err(), "测试自身应捕获 panic");
        let lease = run_with_watchdog("panic 后重新获取", Duration::from_secs(60), || {
            acquire_drive_session(request(DRIVE_F, DriveSessionKind::BdRip))
                .expect("panic 展开后租约必须已释放")
        });
        drop(lease);
    }

    #[test]
    fn invalid_drive_rejected_without_lock_or_hang() {
        let _serial = serial();
        // '1' 是 Linux 合法数字槽位（sr1），只在 Windows 下作为非法输入覆盖。
        #[cfg(not(target_os = "linux"))]
        let invalid = vec!['!', '1'];
        #[cfg(target_os = "linux")]
        let invalid = vec!['!'];
        for drive in invalid {
            let error = run_with_watchdog(
                "非法盘符 preflight",
                Duration::from_secs(60),
                move || {
                    acquire_drive_session(DriveSessionRequest {
                        settle: Some(Duration::ZERO),
                        ..DriveSessionRequest::new(drive, DriveSessionKind::Probe)
                    })
                    .expect_err("非法盘符必须失败")
                },
            );
            assert!(error.starts_with("[DRIVE_INVALID]"), "{drive:?}: {error}");
        }
    }

    #[test]
    fn multi_drive_isolation_other_drive_session_is_untouched() {
        let _serial = serial();
        // 另一盘（L:）正在「播放」：preflight K: 不得释放/改动 L: 的租约，也不得阻塞。
        let other = crate::drive_lease::DriveLeaseManager::global()
            .acquire(
                DRIVE_B,
                crate::drive_lease::LeaseKind::Playback,
                crate::drive_lease::LeasePolicy::reject(),
            )
            .expect("模拟 L: 播放");
        other.set_pid(4242);
        other.set_note("播放 UHD 菜单");
        let before = crate::drive_lease::DriveLeaseManager::global()
            .owner(DRIVE_B)
            .expect("L: 占用者");

        let (lease, report) = run_with_watchdog("K: preflight 不影响 L: 播放", Duration::from_secs(60), || {
            acquire_drive_session(request(DRIVE_A, DriveSessionKind::BdRip))
                .expect("K: 预检应成功")
        });
        let after = crate::drive_lease::DriveLeaseManager::global()
            .owner(DRIVE_B)
            .expect("L: 租约必须仍在");
        assert_eq!(after.kind(), before.kind());
        assert_eq!(after.pid(), Some(4242), "L: 播放 pid 不得被改");
        assert_eq!(after.job_id(), before.job_id());
        assert_eq!(after.note(), before.note());
        assert_eq!(report.drive, DRIVE_A);
        assert!(
            crate::drive_lease::DriveLeaseManager::global().is_leased(DRIVE_B),
            "L: 租约不得被 K: preflight 释放"
        );
        drop(lease);
        assert!(
            crate::drive_lease::DriveLeaseManager::global().owner(DRIVE_A).is_none(),
            "K: 租约 Drop 释放"
        );
        assert!(
            crate::drive_lease::DriveLeaseManager::global().is_leased(DRIVE_B),
            "K: 释放不得影响 L:"
        );
        drop(other);
        assert!(
            crate::drive_lease::DriveLeaseManager::global().owner(DRIVE_B).is_none(),
            "L: 最后释放"
        );
    }

    #[test]
    fn report_log_line_has_evidence_without_paths() {
        let _serial = serial();
        let (lease, report) =
            acquire_drive_session(request(DRIVE_C, DriveSessionKind::CdRip)).expect("预检");
        drop(lease);
        let line = report.log_line();
        assert!(line.contains("光驱 M:"), "{line}");
        assert!(line.contains("CD 抓取"), "{line}");
        assert!(line.contains("等锁"), "{line}");
        assert!(!line.contains(r"D:\"), "不得泄漏任何路径：{line}");
    }
}
