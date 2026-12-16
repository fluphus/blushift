//! Platform capability matrix: answers "supported / unverified / unsupported" per item so
//! that "it compiles" is never mistaken for "the feature is usable".
//!
//! This module only describes facts and plans; it does **not** probe hardware. Linux
//! conclusions stay "unverified" until there is real-machine / CI evidence, even when the
//! shared core / Linux platform layer already implements the mechanism. The reason text
//! therefore distinguishes:
//!
//! - **implemented on Linux, not yet verified on a real machine with a physical drive**
//!   (`已实现 …；未在 Linux 实机验证`), and
//! - **truly Windows-only / not ported** (Win32 registry, DPAPI, UAC `ShellExecuteExW`,
//!   NV write without an elevation-equivalent model).

use super::paths::OsFamily;

/// Capability item (key cut of the Linux migration review).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    /// Local file/ISO/BDMV playback planning (platform-independent code path).
    FileSourcePlayback,
    /// mpv JSON IPC (Windows named pipe / Unix domain socket).
    MpvIpcTransport,
    /// System mpv path discovery.
    SystemMpvDiscovery,
    /// System MakeMKV (`makemkvcon`) path discovery.
    SystemMakemkvDiscovery,
    /// System cyanrip/flac path discovery (CD ripping backend).
    SystemCdToolDiscovery,
    /// Drive enumeration (`/sys/class/block/sr*` etc.).
    DriveEnumeration,
    /// Optical drive insert/eject watcher (Win32 `WM_DEVICECHANGE` / sysfs polling).
    DriveChangeWatcher,
    /// Read-only SCSI/SG_IO passthrough (INQUIRY/TOC/GET CONFIG).
    ScsiReadOnlyPassthrough,
    /// Optical tray control (Win32 eject/load media ioctls / Linux `CDROM` ioctls).
    OpticalTrayControl,
    /// Drive mode read-only probe (Pioneer F1/F4).
    DriveModeReadProbe,
    /// Drive mode NV write (PureRead/Quiet persistence).
    DriveModeNvWrite,
    /// UAC elevation helper (Windows only).
    UacHelper,
    /// Named mutex / flock single instance.
    NamedMutexSingleInstance,
    /// Job Object / process-group child-process guard.
    JobObjectProcessGuard,
    /// Start-on-login integration (HKCU Run / XDG autostart).
    AutostartIntegration,
    /// DPAPI credential encryption.
    CredentialDpapi,
    /// Windows registry probing.
    WindowsRegistry,
    /// Windows webview runtime (desktop shell).
    WindowsWebRuntime,
    /// Desktop GUI shell runtime.
    DesktopGuiRuntime,
    /// Packaging / installer (NSIS etc.).
    PackagingInstaller,
}

impl Capability {
    pub fn id(self) -> &'static str {
        match self {
            Self::FileSourcePlayback => "file_source_playback",
            Self::MpvIpcTransport => "mpv_ipc_transport",
            Self::SystemMpvDiscovery => "system_mpv_discovery",
            Self::SystemMakemkvDiscovery => "system_makemkv_discovery",
            Self::SystemCdToolDiscovery => "system_cd_tool_discovery",
            Self::DriveEnumeration => "drive_enumeration",
            Self::DriveChangeWatcher => "drive_change_watcher",
            Self::ScsiReadOnlyPassthrough => "scsi_readonly_passthrough",
            Self::OpticalTrayControl => "optical_tray_control",
            Self::DriveModeReadProbe => "drive_mode_read_probe",
            Self::DriveModeNvWrite => "drive_mode_nv_write",
            Self::UacHelper => "uac_helper",
            Self::NamedMutexSingleInstance => "named_mutex_single_instance",
            Self::JobObjectProcessGuard => "job_object_process_guard",
            Self::AutostartIntegration => "autostart_integration",
            Self::CredentialDpapi => "credential_dpapi",
            Self::WindowsRegistry => "windows_registry",
            Self::WindowsWebRuntime => "windows_web_runtime",
            Self::DesktopGuiRuntime => "desktop_gui_runtime",
            Self::PackagingInstaller => "packaging_installer",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::FileSourcePlayback => "本地文件源播放",
            Self::MpvIpcTransport => "mpv JSON IPC 传输",
            Self::SystemMpvDiscovery => "系统 mpv 发现",
            Self::SystemMakemkvDiscovery => "系统 MakeMKV 发现",
            Self::SystemCdToolDiscovery => "系统 CD 工具发现",
            Self::DriveEnumeration => "光驱枚举",
            Self::DriveChangeWatcher => "光驱热插拔监听",
            Self::ScsiReadOnlyPassthrough => "只读 SCSI 直通",
            Self::OpticalTrayControl => "光驱仓门控制",
            Self::DriveModeReadProbe => "驱动模式只读探测",
            Self::DriveModeNvWrite => "驱动模式 NV 写入",
            Self::UacHelper => "UAC 提权 helper",
            Self::NamedMutexSingleInstance => "命名互斥单实例",
            Self::JobObjectProcessGuard => "Job Object 子进程兜底",
            Self::AutostartIntegration => "开机自启集成",
            Self::CredentialDpapi => "DPAPI 凭据加密",
            Self::WindowsRegistry => "Windows 注册表",
            Self::WindowsWebRuntime => "Windows Web 运行库",
            Self::DesktopGuiRuntime => "桌面 GUI 运行库",
            Self::PackagingInstaller => "打包/安装器",
        }
    }

    /// Status of this capability on the given OS.
    pub fn support(self, os: OsFamily) -> Support {
        match os {
            OsFamily::Windows => windows_support(self),
            OsFamily::Linux => linux_support(self),
            OsFamily::MacOs | OsFamily::OtherUnix => unix_like_support(self),
        }
    }

    /// All capability items in fixed order (UI / CLI listing).
    pub fn all() -> &'static [Capability] {
        &[
            Self::FileSourcePlayback,
            Self::MpvIpcTransport,
            Self::SystemMpvDiscovery,
            Self::SystemMakemkvDiscovery,
            Self::SystemCdToolDiscovery,
            Self::DriveEnumeration,
            Self::DriveChangeWatcher,
            Self::ScsiReadOnlyPassthrough,
            Self::OpticalTrayControl,
            Self::DriveModeReadProbe,
            Self::DriveModeNvWrite,
            Self::UacHelper,
            Self::NamedMutexSingleInstance,
            Self::JobObjectProcessGuard,
            Self::AutostartIntegration,
            Self::CredentialDpapi,
            Self::WindowsRegistry,
            Self::WindowsWebRuntime,
            Self::DesktopGuiRuntime,
            Self::PackagingInstaller,
        ]
    }
}

/// Capability status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    /// Implemented and verified with evidence.
    Supported,
    /// Implemented but **without** target-platform verification (must not be advertised).
    Unverified(&'static str),
    /// Explicitly unsupported (callers return a "not supported" error, never panic).
    Unsupported(&'static str),
}

impl Support {
    pub fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Unverified(_) => "unverified",
            Self::Unsupported(_) => "unsupported",
        }
    }

    pub fn detail(self) -> Option<&'static str> {
        match self {
            Self::Supported => None,
            Self::Unverified(reason) | Self::Unsupported(reason) => Some(reason),
        }
    }
}

fn windows_support(capability: Capability) -> Support {
    match capability {
        Capability::FileSourcePlayback
        | Capability::MpvIpcTransport
        | Capability::SystemMpvDiscovery
        | Capability::SystemMakemkvDiscovery
        | Capability::SystemCdToolDiscovery
        | Capability::DriveEnumeration
        | Capability::DriveChangeWatcher
        | Capability::ScsiReadOnlyPassthrough
        | Capability::OpticalTrayControl
        | Capability::DriveModeReadProbe
        | Capability::DriveModeNvWrite
        | Capability::UacHelper
        | Capability::NamedMutexSingleInstance
        | Capability::JobObjectProcessGuard
        | Capability::AutostartIntegration
        | Capability::CredentialDpapi
        | Capability::WindowsRegistry
        | Capability::WindowsWebRuntime
        | Capability::DesktopGuiRuntime
        | Capability::PackagingInstaller => Support::Supported,
    }
}

fn linux_support(capability: Capability) -> Support {
    match capability {
        Capability::FileSourcePlayback => Support::Unverified(
            "参数规划与文件源探针已平台化；尚未在 Linux 实机用 mpv 播放验证",
        ),
        Capability::MpvIpcTransport => Support::Unverified(
            "Unix domain socket 传输层已实现；未在 Linux 上连接真实 mpv 验证",
        ),
        Capability::SystemMpvDiscovery => Support::Unverified(
            "已实现系统 mpv 发现（PATH/系统目录，可执行位检查）；未在 Linux 实机运行验证",
        ),
        Capability::SystemMakemkvDiscovery => Support::Unverified(
            "已实现 makemkvcon PATH 发现；MakeMKV Linux 版仅论坛页提供，需用户自装",
        ),
        Capability::SystemCdToolDiscovery => Support::Unverified(
            "已实现 cyanrip/flac PATH 发现；Linux 构建与真实抓轨未验证",
        ),
        Capability::DriveEnumeration => Support::Unverified(
            "已实现 /sys/class/block/sr* 枚举与 srN 槽位映射（共享核心 linux_sys）；未在真实 Linux 光驱验证",
        ),
        Capability::DriveChangeWatcher => Support::Unverified(
            "已实现 /sys/class/block/sr* 热插拔轮询检测；未在 Linux 实机验证",
        ),
        Capability::ScsiReadOnlyPassthrough => Support::Unverified(
            "已实现 /dev/sr* + SG_IO 只读直通常量与解析；未在真实 Linux 光驱验证",
        ),
        Capability::OpticalTrayControl => Support::Unverified(
            "已实现 Linux CDROM 弹出/收回命令常量与 disc_eject_tray/disc_close_tray 命令注册；未在真实 Linux 光驱验证",
        ),
        Capability::DriveModeReadProbe => Support::Unverified(
            "依赖 SG_IO 与 Pioneer 私有命令；Linux 侧未实现/未在真机验证",
        ),
        Capability::DriveModeNvWrite => Support::Unsupported(
            "Linux 无 UAC 等价提权模型；NV 写入（PureRead/Quiet 持久化）不提供",
        ),
        Capability::UacHelper => Support::Unsupported(
            "Linux 无 UAC 等价物（Windows 侧为 ShellExecuteExW 提权 helper）；不启动提权助手",
        ),
        Capability::NamedMutexSingleInstance => Support::Unverified(
            "已实现 flock 单实例锁（对应 Windows 命名互斥）；未在 Linux 实机验证",
        ),
        Capability::JobObjectProcessGuard => Support::Unverified(
            "已实现 /proc/<pid>/stat 生命周期解析与进程组终止（对应 Windows Job Object）；未在 Linux 实机验证",
        ),
        Capability::AutostartIntegration => Support::Unverified(
            "已实现 XDG autostart .desktop（对应 Windows HKCU Run）；未在 Linux 桌面实机验证",
        ),
        Capability::CredentialDpapi => Support::Unsupported(
            "DPAPI 为 Windows 用户绑定加密；Linux 无等价物，不承诺加密保存凭据",
        ),
        Capability::WindowsRegistry => {
            Support::Unsupported("Linux 无注册表；探测按“不适用”处理")
        }
        Capability::WindowsWebRuntime => {
            Support::Unsupported("Windows Web 运行库为 Windows 组件；Linux 使用系统 Web 引擎")
        }
        Capability::DesktopGuiRuntime => Support::Unverified(
            "Linux 桌面 GUI 已用系统 Web 引擎构建/启动（XDG 路径、系统对话框兜底）；播放/抓取链路仍无 Linux 真机验证",
        ),
        Capability::PackagingInstaller => Support::Unverified(
            "Linux 打包（deb/AppImage）未实现；现有脚本为 PowerShell/NSIS",
        ),
    }
}

fn unix_like_support(capability: Capability) -> Support {
    // Non-Linux Unix (macOS etc.) is not a release target: unverified unless explicit.
    match capability {
        Capability::FileSourcePlayback | Capability::SystemMpvDiscovery => {
            Support::Unverified("非发布目标平台，未验证")
        }
        _ => Support::Unsupported("非发布目标平台（仅 Windows/Linux 有计划）"),
    }
}

/// Short capability summary for the current platform (CLI `paths` / diagnostics).
pub fn summary(os: OsFamily) -> String {
    let mut supported = 0;
    let mut unverified = Vec::new();
    let mut unsupported = Vec::new();
    for capability in Capability::all() {
        match capability.support(os) {
            Support::Supported => supported += 1,
            Support::Unverified(_) => unverified.push(capability.id()),
            Support::Unsupported(_) => unsupported.push(capability.id()),
        }
    }
    format!(
        "os={} supported={} unverified={} unsupported={}",
        os.name(),
        supported,
        unverified.len(),
        unsupported.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Capabilities whose Linux implementation exists but still lacks real-machine evidence.
    const LINUX_IMPLEMENTED_UNVERIFIED: &[Capability] = &[
        Capability::DriveEnumeration,
        Capability::DriveChangeWatcher,
        Capability::ScsiReadOnlyPassthrough,
        Capability::OpticalTrayControl,
        Capability::NamedMutexSingleInstance,
        Capability::JobObjectProcessGuard,
        Capability::AutostartIntegration,
    ];

    /// Capabilities that are Windows-only or intentionally not offered on Linux.
    const LINUX_UNSUPPORTED: &[Capability] = &[
        Capability::UacHelper,
        Capability::DriveModeNvWrite,
        Capability::CredentialDpapi,
        Capability::WindowsRegistry,
        Capability::WindowsWebRuntime,
    ];

    #[test]
    fn windows_matrix_is_all_supported() {
        for capability in Capability::all() {
            assert_eq!(
                capability.support(OsFamily::Windows),
                Support::Supported,
                "Windows 上 {capability:?} 应为 supported"
            );
        }
    }

    #[test]
    fn linux_never_claims_supported_without_evidence() {
        for capability in Capability::all() {
            let support = capability.support(OsFamily::Linux);
            assert!(
                !support.is_supported(),
                "Linux 上 {capability:?} 不得标为 supported（无真机/CI 证据）"
            );
        }
    }

    #[test]
    fn linux_windows_only_capabilities_are_explicitly_unsupported() {
        for capability in LINUX_UNSUPPORTED {
            let support = capability.support(OsFamily::Linux);
            assert!(matches!(support, Support::Unsupported(_)), "{capability:?}");
            assert!(support.detail().is_some(), "不支持项必须给出原因");
        }
    }

    #[test]
    fn linux_implemented_capabilities_are_unverified_but_documented() {
        for capability in LINUX_IMPLEMENTED_UNVERIFIED {
            let support = capability.support(OsFamily::Linux);
            let reason = match support {
                Support::Unverified(reason) => reason,
                other => panic!("{capability:?} 已实现但缺少真机证据，应为 unverified：{other:?}"),
            };
            assert!(
                reason.contains("已实现"),
                "{capability:?} 的原因必须说明 Linux 实现已存在：{reason}"
            );
            assert!(
                reason.contains("未") && (reason.contains("验证") || reason.contains("实机")),
                "{capability:?} 必须明确尚未实机验证：{reason}"
            );
        }
    }

    #[test]
    fn linux_planned_capabilities_say_they_are_not_implemented() {
        for capability in [
            Capability::DriveModeReadProbe,
            Capability::PackagingInstaller,
        ] {
            let support = capability.support(OsFamily::Linux);
            let reason = match support {
                Support::Unverified(reason) => reason,
                other => panic!("{capability:?} 应为 unverified：{other:?}"),
            };
            assert!(
                reason.contains("未实现"),
                "{capability:?} 尚未实现，原因必须如实说明：{reason}"
            );
        }
    }

    #[test]
    fn linux_file_source_and_ipc_are_unverified_but_reasoned() {
        for capability in [
            Capability::FileSourcePlayback,
            Capability::MpvIpcTransport,
            Capability::SystemMpvDiscovery,
        ] {
            let support = capability.support(OsFamily::Linux);
            assert!(matches!(support, Support::Unverified(_)), "{capability:?}");
            assert!(support.detail().is_some_and(|reason| !reason.is_empty()));
        }
    }

    #[test]
    fn linux_optical_stack_is_unverified_not_windows_only() {
        for capability in [
            Capability::DriveEnumeration,
            Capability::DriveChangeWatcher,
            Capability::ScsiReadOnlyPassthrough,
            Capability::OpticalTrayControl,
        ] {
            assert!(
                matches!(capability.support(OsFamily::Linux), Support::Unverified(_)),
                "{capability:?} 在 Linux 已实现，不能列为 unsupported"
            );
        }
    }

    #[test]
    fn capability_ids_are_unique_and_stable() {
        let mut ids: Vec<&str> = Capability::all().iter().map(|cap| cap.id()).collect();
        let total = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total);
        assert!(ids.contains(&"optical_tray_control"));
        assert!(ids.contains(&"drive_change_watcher"));
        assert!(ids.contains(&"autostart_integration"));
    }

    #[test]
    fn summary_counts_add_up() {
        let summary = super::summary(OsFamily::Linux);
        assert!(summary.starts_with("os=linux"));
        assert!(summary.contains("supported=0"));
        // 20 capabilities total: 15 implemented-but-unverified + 5 unsupported.
        assert!(summary.contains("unverified=15"), "{summary}");
        assert!(summary.contains("unsupported=5"), "{summary}");
    }
}
