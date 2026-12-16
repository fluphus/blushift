//! 无管理员权限的真实回退后端（R51）+ 显式 SPTI 判型后端（R136）。
//!
//! ## 背景（R51 E2E 阻断）
//! `classify_drive` 原默认后端 [`super::classify::PendingSptiBackend`] 是**零设备访问占位**：
//! `current_profile` 返回 `Unsupported`、`volume_hint` 返回 `None`，于是真实 UHD 盘被识别成
//! `unknown`（detail「SPTI GET CONFIGURATION 失败（未实现…）；无卷标/容量可用」），
//! 「播放菜单」永久禁用、UHD 菜单无法从 UI 启动。
//!
//! ## 两个后端
//! 1. [`RealFsBackend`]（R51）：**免管理员**文件系统观测（本模块下半部分）；
//! 2. [`HelperSptiBackend`]（R136）：**用户显式「识别光盘」且调用方显式允许 SPTI** 时使用。
//!    命令层先经提权 `blushift-drive-helper.exe` 的只读 `query_standard` 取得 profile/
//!    容量/UDF 卷标/BD DI 盘类型（[`SptiProbeSnapshot`]），再交给本后端组合判型：
//!    - `current_profile`/`media_metadata` 来自 helper 快照（`detection = Spti`）；
//!    - CD 家族的 `read_toc` 走主进程免提权 `CDROM READ TOC` 回退链（[`Win32TocProbe`]，
//!      **不弹 UAC**；helper `query_standard` 协议当前不含 READ TOC，detail 如实标注来源）；
//!    - helper 不可用/UAC 取消/超时/本次调用未允许 SPTI 时，[`HelperSptiBackend::without_helper`]
//!      返回 `NotAvailable(真实原因)`，分类层无缝回退文件系统（`detection = VolumeFallback`）。
//!
//! 本模块的文件系统观测（[`RealFsBackend`]）：
//! 1. `GetVolumeInformationW("X:\\")`：卷标 + 文件系统名（`UDF`/`CDFS`/`NTFS`…）；
//! 2. `GetDiskFreeSpaceExW("X:\\")`：卷总字节数——**必须取第 2 个 out 参数
//!    `lpTotalNumberOfBytes`**：光驱是只读介质，空闲字节恒为 0，不能用空闲字节判容量；
//!    对已挂载的 UDF 光驱该值是卷空间大小（UHD BD 约 66/100 GB，见容量启发式）；
//! 3. 只 stat 结构标记（`BDMV\index.bdmv` / `VIDEO_TS\VIDEO_TS.IFO` / `AUDIO_TS` /
//!    `PS3_GAME` / `PS3_DISC.SFB`），不读文件内容或原始扇区；
//! 4. 仅 `disc_probe_drive` 的 [`HelperSptiBackend`] 在已挂载的光盘卷限长校验 PS1/PS2 启动结构。
//!
//! 以上全部是内核文件系统层的只读查询，**asInvoker（无需管理员权限）即可执行**；
//! SPTI 直通（`GET CONFIGURATION`/`READ TOC`）由提权 helper 的 `query_standard` 提供
//! （R136 接线；只在用户显式探测且调用方允许 SPTI 时使用，自动/后台路径绝不启动 UAC）。
//!
//! ## 失败语义
//! 观测结果用 [`VolumeProbe`] 区分四种情况，判定逻辑在 [`super::classify`]：
//! - [`VolumeProbe::Readable`]：文件系统可读（卷标/文件系统名/容量/结构标记均尽力获取）；
//! - [`VolumeProbe::NoFilesystem`]：光驱有介质但 Windows 未挂载可识别文件系统
//!   （Audio CD、或未被系统挂载的 UDF 蓝光/UHD 盘）——只能给 Audio CD 启发式候选；
//! - [`VolumeProbe::NoMedia`]：空托盘/设备未就绪（Win32 `ERROR_NOT_READY` 等）；
//! - [`VolumeProbe::Failed`]：查询失败（拒绝访问、非光驱盘符等）。
//!
//! 空托盘上查询文件系统可能触发「驱动器中没有磁盘」关键错误系统弹窗：查询期间用
//! `SetThreadErrorMode(SEM_FAILCRITICALERRORS)` 抑制，RAII 在 Drop 恢复线程原值。
//!
//! ## 安全边界
//! - Windows 文件系统/卷查询不打开 SCSI 设备、不发 SCSI 命令，光驱枚举和 watcher 只查元数据。
//! - **R84 WARN1：`NoFilesystem` 的介质提示（[`attach_media_hint`]）会打开光驱设备**
//!   （`cd::probe_win32::probe_media_hint`：CDROM READ TOC + SPTI 回退）。因此由
//!   [`MediaHintPolicy`] 严格限定，且调用前还要复核进程内租约：
//!   - [`MediaHintPolicy::WithProbeLease`]（默认，[`RealFsBackend::new`]）：用于
//!     `disc_probe_drive`（命令层已持有该盘 `LeaseKind::Probe` 租约）——复核不到租约就
//!     降级为「无 hint」，绝不无租约打开设备；
//!   - [`MediaHintPolicy::VolumeOnly`]（[`RealFsBackend::volume_only`]，R56 `disc/watcher.rs`
//!     后台识别）：只做文件系统/卷信息分类，**绝不打开设备**（后台路径不得抢忙盘/干扰播放抓取）。
//! - **单元测试全部注入 [`FsVolumeQuery`] Mock 或只测纯决策函数，绝不访问真实光驱**
//!   （驱动盘符只由分类层纯逻辑使用；本模块测试只验证 FFI 之外的错误码映射/路径拼装/
//!   委托关系/介质提示策略）。
//! - 用户抓盘期间本入口只在用户点击「探测光盘」时执行；R56 的 `disc/watcher.rs` 只在
//!   介质状态变化（或未知类型重试）时调用一次后台识别，不启动轮询读盘。

use super::classify::{
    CdTocKind, CdTocProbe, DiscProbeBackend, MediaMetadata, PlayStation, ProbeError, ProfileFamily,
    Ps3Marker, SptiProbeSnapshot, StructureMarkers, TocProbe, VolumeHint, VolumeProbe,
    family_from_profile,
};
use super::drives;
use crate::cd::probe_win32::MediaHint;

/// 可注入的「卷/文件系统观测」抽象（生产实现 = Win32；单测 = Mock，不访问任何设备）。
///
/// 只负责**观测**（卷标/容量/文件系统/结构标记），判型决策在 [`super::classify`]。
pub trait FsVolumeQuery: Send + Sync {
    /// 查询一个光驱盘符的卷/文件系统信息（只读）。
    fn query(&self, drive_letter: char) -> VolumeProbe;
}

/// 介质提示（设备探测）策略（R84 WARN1）。
///
/// `NoFilesystem`（有介质但 Windows 未挂载文件系统）时是否允许打开光驱设备做 TOC/profile
/// 提示，由调用场景决定：
/// - 命令层识别光盘（[`RealFsBackend::new`]）：可以在持有 `LeaseKind::Probe`
///   租约时做设备提示（命令层已申请；[`attach_media_hint`] 还会复核租约）；
/// - **后台 watcher**（[`RealFsBackend::volume_only`]）：只用文件系统/卷信息分类，
///   **绝不打开设备**——后台路径不得在播放/抓取期间抢设备或产生无租约的设备 I/O。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaHintPolicy {
    /// 允许设备提示；调用方必须已持有该盘租约（生产路径 = `disc_probe_drive`）。
    WithProbeLease,
    /// 纯文件系统/卷信息分类：不打开光驱设备（后台 watcher 路径）。
    VolumeOnly,
}

/// 生产实现：Win32 文件系统查询（`GetVolumeInformationW` + `GetDiskFreeSpaceExW` + `metadata`）。
///
/// `media_hint` 决定 `NoFilesystem` 时是否允许打开设备补 TOC/profile 提示（见
/// [`MediaHintPolicy`]）。默认 [`Self::with_media_hint`]（命令层识别路径）；后台轮询必须用
/// [`Self::volume_only`]。
#[derive(Debug, Clone, Copy)]
pub struct Win32FsVolumeQuery {
    media_hint: MediaHintPolicy,
    /// 与设备访问策略独立，仅 disc_probe_drive 允许读取挂载卷上的启动配置。
    probe_boot: bool,
}

impl Win32FsVolumeQuery {
    /// 允许介质提示设备探测（**调用方必须已持有该盘 `LeaseKind::Probe` 租约**）。
    pub fn with_media_hint() -> Self {
        Self {
            media_hint: MediaHintPolicy::WithProbeLease,
            probe_boot: false,
        }
    }

    /// 纯文件系统/卷信息分类（后台 watcher；`NoFilesystem` 时也**不打开设备**）。
    pub fn volume_only() -> Self {
        Self {
            media_hint: MediaHintPolicy::VolumeOnly,
            probe_boot: false,
        }
    }

    #[cfg(any(windows, target_os = "linux", test))]
    fn mounted_markers(
        self,
        root: &std::path::Path,
        file_system: &str,
        mut markers: StructureMarkers,
    ) -> StructureMarkers {
        markers.play_station = ps3_marker_at(root).map(PlayStation::Ps3);
        if self.probe_boot
            && !markers.any()
            && matches!(
                file_system.to_ascii_uppercase().as_str(),
                "CDFS" | "ISO9660" | "UDF"
            )
        {
            markers.play_station = crate::platforms::ps_disc::probe_mounted(root);
        }
        markers
    }

    /// 当前介质提示策略（测试/诊断用）。
    pub(crate) fn media_hint_policy(self) -> MediaHintPolicy {
        self.media_hint
    }
}

impl Default for Win32FsVolumeQuery {
    fn default() -> Self {
        Self::with_media_hint()
    }
}

impl FsVolumeQuery for Win32FsVolumeQuery {
    fn query(&self, drive_letter: char) -> VolumeProbe {
        query_win32(drive_letter, *self)
    }
}

/// 无管理员权限的真实回退后端：实现 [`DiscProbeBackend`]，用文件系统查询代替 SPTI。
///
/// - `current_profile` 明确返回 [`ProbeError::NotAvailable`]（本入口不启动提权 helper/UAC）；
/// - `is_audio_cd`：Windows 走主进程免提权 `CDROM READ TOC`（零 UAC/零 SPTI），Linux 走
///   `CDROM_DISC_STATUS`；其它平台返回 `NotAvailable`。失败由分类层回退卷标分类；
/// - `volume_hint` 委托注入的 [`FsVolumeQuery`]（生产 = [`Win32FsVolumeQuery`]）。
///
/// 泛型参数带默认值，生产代码直接 `RealFsBackend::default()`；单测用
/// `RealFsBackend::with_query(Mock)` 注入，**不会碰到真实设备**。
pub struct RealFsBackend<Q: FsVolumeQuery = Win32FsVolumeQuery> {
    query: Q,
}

impl RealFsBackend<Win32FsVolumeQuery> {
    /// 生产后端（真实 Win32 文件系统查询；允许在持有 Probe 租约时做介质提示设备探测）。
    pub fn new() -> Self {
        Self {
            query: Win32FsVolumeQuery::with_media_hint(),
        }
    }

    /// 后台/纯文件系统后端（R84 WARN1）：`NoFilesystem` 时**不打开光驱设备**、不做
    /// TOC/profile 介质提示。`disc/watcher.rs` 的后台识别必须用此入口。
    pub fn volume_only() -> Self {
        Self {
            query: Win32FsVolumeQuery::volume_only(),
        }
    }
}

impl Default for RealFsBackend<Win32FsVolumeQuery> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Q: FsVolumeQuery> RealFsBackend<Q> {
    /// 注入自定义查询（单测/未来替换实现用）。
    pub fn with_query(query: Q) -> Self {
        Self { query }
    }

    /// 只读访问注入的查询实现（诊断用）。
    pub fn query_backend(&self) -> &Q {
        &self.query
    }
}

impl<Q: FsVolumeQuery> DiscProbeBackend for RealFsBackend<Q> {
    fn current_profile(&self, _drive_letter: char) -> Result<u16, ProbeError> {
        #[cfg(target_os = "linux")]
        {
            Err(ProbeError::NotAvailable(
                "Linux 文件系统回退后端未启用 SCSI GET CONFIGURATION；\
                 介质类型由 CDROM_DRIVE_STATUS/CDROM_DISC_STATUS 与 /proc/self/mounts 判定"
                    .to_string(),
            ))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(ProbeError::NotAvailable(
                "文件系统回退后端未启用 SPTI（不启动提权 helper/UAC；显式「识别光盘」由命令层经 helper 查询）"
                    .to_string(),
            ))
        }
    }

    fn is_audio_cd(&self, _drive_letter: char) -> Result<bool, ProbeError> {
        #[cfg(target_os = "linux")]
        {
            use blushift_core::linux_sys::{CDS_AUDIO, CDS_MIXED};
            let Some(device) = crate::linux_hw::slot_device_path(_drive_letter) else {
                return Err(ProbeError::InvalidDrive(_drive_letter));
            };
            match crate::linux_hw::query_disc_status(std::path::Path::new(&device)) {
                // CDS_MIXED 含音频轨（mixed-mode CD），对抓轨入口按 Audio CD 处理。
                Ok(CDS_AUDIO | CDS_MIXED) => Ok(true),
                Ok(_) => Ok(false),
                Err(error) => Err(ProbeError::Device {
                    operation: "CDROM_DISC_STATUS",
                    message: format!("Linux CDROM_DISC_STATUS 查询失败（{device}）：{error}"),
                }),
            }
        }
        #[cfg(windows)]
        {
            // Windows WebUI/自动路径（allowSpti=false）：免提权 `IOCTL_CDROM_READ_TOC_EX`/
            // `READ_TOC`（零 UAC、零 SPTI）。纯数据 CD / DVD / BD 的 TOC 没有音频轨 →
            // `false`，绝不把视频/数据盘误判为 Audio CD；TOC 失败返回错误，由分类层回退
            // 卷标/文件系统分类（不得把「探测失败」当成 Audio CD）。
            let letter = _drive_letter.to_ascii_uppercase();
            if !letter.is_ascii_alphabetic() {
                return Err(ProbeError::InvalidDrive(_drive_letter));
            }
            match Win32TocProbe.read_toc(letter) {
                Ok(toc) => Ok(toc_is_audio_cd(&toc)),
                Err(error) => Err(error),
            }
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            Err(ProbeError::NotAvailable(
                "文件系统回退后端未启用 READ TOC（不启动提权 helper/UAC）".to_string(),
            ))
        }
    }

    fn volume_hint(&self, drive_letter: char) -> VolumeProbe {
        self.query.query(drive_letter)
    }
}

// ─── R136：显式 SPTI 判型后端（helper 只读快照 + 免提权 READ TOC + 文件系统回退）──────

/// 生产 READ TOC 源：主进程免提权 `CDROM` IOCTL 回退链（只读；**不启动 UAC**）。
///
/// 实现委托 `cd::probe_win32::read_standard_toc_with_fallback`（`IOCTL_CDROM_READ_TOC_EX` →
/// 传统 `READ_TOC` → 会话/Full TOC → 进程内 SCSI 只读回退）；调用方必须在用户显式探测
/// 路径且已持有该盘 `LeaseKind::Probe` 租约时使用。
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32TocProbe;

impl TocProbe for Win32TocProbe {
    fn read_toc(&self, drive_letter: char) -> Result<CdTocProbe, ProbeError> {
        // Windows：盘符统一大写；Linux：槽位 `0-9`/`a-z` 原样保留（'a' = sr10，
        // 不能折叠成 'A' 这个 Windows 盘符）。
        #[cfg(target_os = "linux")]
        let letter = crate::linux_hw::normalize_slot_char(drive_letter).unwrap_or(drive_letter);
        #[cfg(not(target_os = "linux"))]
        let letter = drive_letter.to_ascii_uppercase();
        #[cfg(any(windows, target_os = "linux"))]
        {
            match crate::cd::probe_win32::read_standard_toc_with_fallback(letter) {
                Ok(readout) => Ok(toc_probe_from_standard(
                    &readout.data,
                    readout.source.label_zh(),
                )),
                Err(error) => Err(ProbeError::Device {
                    operation: "READ TOC",
                    message: format!("{}（[{}]）", error.message, error.code()),
                }),
            }
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = letter;
            Err(ProbeError::NotAvailable(
                "当前平台没有 CDROM/SCSI READ TOC".to_string(),
            ))
        }
    }
}

/// 标准 TOC 轨道统计 → READ TOC 判型结论（**纯函数**；单测直接喂数据，不访问设备）。
///
/// 轨道类型来自 `cd::probe_win32::StandardTocData`（`(control & 0x04) != 0` = 数据轨），
/// 无一轨 = 空白可写介质；全音频 = CD-DA；含数据轨 = 数据 CD / Enhanced CD。
pub fn toc_probe_from_standard(
    data: &crate::cd::probe_win32::StandardTocData,
    source: impl Into<String>,
) -> CdTocProbe {
    CdTocProbe::new(
        CdTocKind::from_track_counts(data.audio_track_count(), data.data_track_count()),
        source,
    )
}

/// READ TOC 判型 → `is_audio_cd` 布尔（**纯函数**；仅 `AudioOnly` 为 true）。
///
/// `WithDataTracks`（含数据轨的 CD/DVD/BD）与 `Blank`（空白可写介质）都必须为 false，
/// 严禁把 DVD/BD/数据 CD 误判成 Audio CD。仅 Windows 生产路径与跨平台单测使用。
#[cfg(any(windows, test))]
pub(crate) fn toc_is_audio_cd(toc: &CdTocProbe) -> bool {
    toc.kind.is_audio_only()
}

/// 显式 SPTI 判型后端：**请求层已取得的 helper 只读快照** + 免提权 TOC + 文件系统回退。
///
/// 组合语义（分类层 [`super::classify::classify_with_backend`] 直接复用）：
/// - helper 快照可用：`current_profile`/`media_metadata` 来自快照（`detection = Spti`）；
///   文件系统只用 volume-only 查询（避免与 helper/TOC 重复打开设备）；
/// - helper 不可用（UAC 取消/超时/未部署/非光驱/本次未允许 SPTI）：`current_profile` 返回
///   `NotAvailable(真实原因)`，分类层自动走 [`RealFsBackend`]（media-hint 策略，允许在
///   持有 Probe 租约时补免提权 TOC 提示）。
///
/// **构造本身不访问任何设备**；设备访问只发生在分类层调用 `volume_hint`/`read_toc` 时，
/// 调用时命令层已取得该盘的探测租约。
pub struct HelperSptiBackend<Q: FsVolumeQuery = Win32FsVolumeQuery, T: TocProbe = Win32TocProbe> {
    /// 文件系统观测（helper 成功时用 volume-only，失败时用默认 media-hint 策略）。
    fs: RealFsBackend<Q>,
    /// READ TOC 判型源（CD 家族）。
    toc: T,
    /// helper `query_standard` 快照（`None` = 查询失败/本次未启用 SPTI）。
    snapshot: Option<SptiProbeSnapshot>,
    /// `snapshot == None` 时的真实原因（UAC 取消/超时/未启用 SPTI…）。
    unavailable: Option<String>,
}

impl HelperSptiBackend<Win32FsVolumeQuery, Win32TocProbe> {
    /// helper 查询成功：用快照判型；文件系统仅做 volume-only 观测（不重复打开设备）。
    pub fn from_helper(snapshot: SptiProbeSnapshot) -> Self {
        // 已知为蓝光时只沿用 PS3 结构标记，跳过 PS1/PS2 文件查询。
        let probe_boot = !matches!(
            snapshot.profile.map(family_from_profile),
            Some(ProfileFamily::BluRay | ProfileFamily::NoMedia)
        );
        Self {
            fs: RealFsBackend::with_query(Win32FsVolumeQuery {
                probe_boot,
                ..Win32FsVolumeQuery::volume_only()
            }),
            toc: Win32TocProbe,
            snapshot: Some(snapshot),
            unavailable: None,
        }
    }

    /// helper 查询失败/本次未启用 SPTI：分类层回退文件系统（media-hint 策略；调用方持有租约）。
    pub fn without_helper(reason: impl Into<String>) -> Self {
        Self {
            fs: RealFsBackend::with_query(Win32FsVolumeQuery {
                probe_boot: true,
                ..Win32FsVolumeQuery::with_media_hint()
            }),
            toc: Win32TocProbe,
            snapshot: None,
            unavailable: Some(reason.into()),
        }
    }
}

impl<Q: FsVolumeQuery, T: TocProbe> HelperSptiBackend<Q, T> {
    /// 注入自定义文件系统查询/TOC 源（单测用；**不访问真实设备**）。
    pub fn with_parts(
        fs: RealFsBackend<Q>,
        toc: T,
        snapshot: Option<SptiProbeSnapshot>,
        unavailable: Option<String>,
    ) -> Self {
        Self {
            fs,
            toc,
            snapshot,
            unavailable,
        }
    }

    /// helper 快照（`None` = 未取得）。
    pub fn snapshot(&self) -> Option<&SptiProbeSnapshot> {
        self.snapshot.as_ref()
    }

    /// helper 不可用原因（`None` = 快照可用）。
    pub fn unavailable_reason(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }

    /// 只读访问注入的 TOC 源（诊断/单测用；不触发设备访问）。
    pub fn toc_probe(&self) -> &T {
        &self.toc
    }
}

impl<Q: FsVolumeQuery, T: TocProbe> DiscProbeBackend for HelperSptiBackend<Q, T> {
    fn current_profile(&self, _drive_letter: char) -> Result<u16, ProbeError> {
        if let Some(snapshot) = self.snapshot.as_ref() {
            return snapshot.profile.ok_or_else(|| ProbeError::Device {
                operation: "提权 helper 标准查询（GET CONFIGURATION）",
                message: format!(
                    "helper 返回数据缺少当前 profile（诊断：{}）",
                    if snapshot.diagnostics.is_empty() {
                        "无 notes".to_string()
                    } else {
                        snapshot.diagnostics.join("；")
                    }
                ),
            });
        }
        Err(ProbeError::NotAvailable(
            self.unavailable
                .clone()
                .unwrap_or_else(|| "提权 helper 不可用（原因未知）".to_string()),
        ))
    }

    fn is_audio_cd(&self, drive_letter: char) -> Result<bool, ProbeError> {
        match self.read_toc(drive_letter)? {
            Some(toc) => Ok(toc.kind.is_audio_only()),
            None => Err(ProbeError::NotAvailable(
                "READ TOC 不可用（本后端未提供 TOC 源）".to_string(),
            )),
        }
    }

    fn read_toc(&self, drive_letter: char) -> Result<Option<CdTocProbe>, ProbeError> {
        self.toc.read_toc(drive_letter).map(Some)
    }

    fn media_metadata(&self, _drive_letter: char) -> Option<MediaMetadata> {
        let snapshot = self.snapshot.as_ref()?;
        let label = snapshot
            .volume_label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(str::to_string);
        let size_bytes = snapshot.capacity_bytes.filter(|bytes| *bytes > 0);
        let has_disc_type = snapshot.disc_type.is_some() || snapshot.disc_type_code.is_some();
        if label.is_none() && size_bytes.is_none() && !has_disc_type {
            return None;
        }
        Some(MediaMetadata {
            label,
            size_bytes,
            disc_type: snapshot.disc_type.clone(),
            disc_type_code: snapshot.disc_type_code,
            source: "提权 helper query_standard（READ CAPACITY(10) / READ(10) UDF VDS / \
                     READ DISC STRUCTURE 0x00）"
                .to_string(),
        })
    }

    fn volume_hint(&self, drive_letter: char) -> VolumeProbe {
        self.fs.volume_hint(drive_letter)
    }
}

// ─── 结构标记路径与 Win32 错误码映射（纯函数，可跨平台单测）──────────────────────────

/// Win32 `ERROR_NOT_READY`：设备未就绪（空托盘/无介质）。
pub(crate) const ERROR_NOT_READY: u32 = 21;
/// Win32 `ERROR_DEVICE_NOT_CONNECTED`：设备未连接。
pub(crate) const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
/// Win32 `ERROR_UNRECOGNIZED_VOLUME`：无法识别的卷（有介质但无 Windows 可挂载文件系统）。
///
/// R60 Blocking 2：值为 **1005**（0x3ED，见 `winerror.h`）；旧值 `1001` 实际是
/// `ERROR_STACK_OVERFLOW`，会让未挂载 UDF 的 UHD/蓝光被误判为 `Failed`，watcher 也永久
/// 漏报 `inserted`。
pub(crate) const ERROR_UNRECOGNIZED_VOLUME: u32 = 1005;
/// Win32 `ERROR_INVALID_FUNCTION`：函数错误（常见于 Audio CD 等无文件系统介质）。
pub(crate) const ERROR_INVALID_FUNCTION: u32 = 1;
/// Win32 `ERROR_NOT_SUPPORTED`：不支持该请求。
pub(crate) const ERROR_NOT_SUPPORTED: u32 = 50;

/// 结构标记的绝对路径（纯函数；Windows 路径分隔符，仅用于 `std::fs::metadata`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MarkerPaths {
    /// `X:\BDMV\index.bdmv`（蓝光/UHD 蓝光索引文件）。
    pub(crate) bdmv_index: String,
    /// `X:\VIDEO_TS\VIDEO_TS.IFO`（DVD-Video 导航文件）。
    pub(crate) video_ts_ifo: String,
    /// `X:\AUDIO_TS`（DVD-Audio 伴随目录；Audio CD **没有**文件系统，不会命中）。
    pub(crate) audio_ts_dir: String,
}

/// 盘符 → 结构标记路径（纯函数；非法盘符返回 `None`）。
pub(crate) fn marker_paths(drive_letter: char) -> Option<MarkerPaths> {
    let root = drives::drive_root(drive_letter)?;
    Some(MarkerPaths {
        bdmv_index: format!("{root}BDMV\\index.bdmv"),
        video_ts_ifo: format!("{root}VIDEO_TS\\VIDEO_TS.IFO"),
        audio_ts_dir: format!("{root}AUDIO_TS"),
    })
}

/// Win32 错误码的中文说明（detail 排障用；纯函数）。
pub(crate) fn win32_error_text(error_code: u32) -> &'static str {
    match error_code {
        1 => "ERROR_INVALID_FUNCTION：函数错误（常见于 Audio CD 等无文件系统介质）",
        5 => {
            "ERROR_ACCESS_DENIED：拒绝访问（该文件系统查询不需要管理员权限，通常是介质/文件系统不可用）"
        }
        21 => "ERROR_NOT_READY：设备未就绪（空托盘/无介质）",
        50 => "ERROR_NOT_SUPPORTED：不支持该请求（介质无 Windows 可识别文件系统）",
        1005 => "ERROR_UNRECOGNIZED_VOLUME：无法识别的卷（有介质但无 Windows 可挂载文件系统）",
        1167 => "ERROR_DEVICE_NOT_CONNECTED：设备未连接",
        _ => "未知 Win32 错误",
    }
}

/// `GetVolumeInformationW` 失败错误码 → 回退探测结果（纯函数，可单测）。
///
/// 区分「空托盘」（`NoMedia`，可提示用户放盘）与「有介质但无文件系统」
/// （`NoFilesystem`，Audio CD 候选 / 未挂载 UDF），避免把两者混成同一个 Unknown 文案。
pub(crate) fn volume_failure_probe(error_code: u32) -> VolumeProbe {
    match error_code {
        ERROR_NOT_READY | ERROR_DEVICE_NOT_CONNECTED => VolumeProbe::NoMedia,
        ERROR_UNRECOGNIZED_VOLUME | ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED => {
            VolumeProbe::NoFilesystem(VolumeHint::default())
        }
        code => VolumeProbe::Failed(ProbeError::Device {
            operation: "GetVolumeInformationW",
            message: format!(
                "读取卷信息失败：Win32 错误码 {code}（{}）",
                win32_error_text(code)
            ),
        }),
    }
}

// ─── Windows 实现（真实 Win32 调用；测试禁止执行）────────────────────────────────────

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    /// 读取卷信息（卷标/序列号/文件系统名）；返回 0 表示失败（错误码用 `GetLastError`）。
    ///
    /// 只读卷元数据查询，不读盘数据、不发 SCSI 命令。
    fn GetVolumeInformationW(
        root_path_name: *const u16,
        volume_name_buffer: *mut u16,
        volume_name_size: u32,
        volume_serial_number: *mut u32,
        maximum_component_length: *mut u32,
        file_system_flags: *mut u32,
        file_system_name_buffer: *mut u16,
        file_system_name_size: u32,
    ) -> i32;

    /// 读取卷容量/空闲空间（字节）。
    ///
    /// 光驱是只读介质：`lpFreeBytesAvailableToCaller`/`lpTotalNumberOfFreeBytes` 恒为 0，
    /// **容量必须取 `lpTotalNumberOfBytes`**（UDF 卷空间总字节数）。
    fn GetDiskFreeSpaceExW(
        directory_name: *const u16,
        free_bytes_available_to_caller: *mut u64,
        total_number_of_bytes: *mut u64,
        total_number_of_free_bytes: *mut u64,
    ) -> i32;

    /// 读取调用线程最近一次 Win32 错误码。
    fn GetLastError() -> u32;

    /// 设置当前线程的 Win32 错误模式（用于抑制「关键错误」系统对话框）。
    fn SetThreadErrorMode(new_mode: u32, old_mode: *mut u32) -> i32;

    /// 读取当前线程的 Win32 错误模式（与 `SetThreadErrorMode` 配套：先读再按位或叠加）。
    fn GetThreadErrorMode() -> u32;
}

/// `SEM_FAILCRITICALERRORS`：不让空光驱/坏介质等关键错误弹出系统模态对话框。
#[cfg(windows)]
const SEM_FAILCRITICALERRORS: u32 = 0x0001;

/// 线程错误模式 RAII 守卫：仅在本 blocking 线程生效，Drop 恢复原值。
///
/// 与 `commands.rs::ThreadErrorModeGuard` 同一策略：先 `GetThreadErrorMode()` 再按位或
/// 叠加 `SEM_FAILCRITICALERRORS`，保留线程既有错误模式位。
#[cfg(windows)]
struct ThreadErrorModeGuard {
    /// 调用前的线程错误模式（仅在 `active` 为真时有效）。
    previous: u32,
    /// `SetThreadErrorMode` 是否成功（失败时不写 `previous`，也不要在 Drop 里恢复）。
    active: bool,
}

#[cfg(windows)]
impl ThreadErrorModeGuard {
    fn suppress_critical_errors() -> Self {
        // SAFETY: GetThreadErrorMode 无参数，只读取当前线程错误模式，无指针/生命周期问题。
        let current = unsafe { GetThreadErrorMode() };
        let mut previous = 0u32;
        // SAFETY: `previous` 指向本函数栈上的 u32；SetThreadErrorMode 不保留该指针。
        let ok = unsafe { SetThreadErrorMode(current | SEM_FAILCRITICALERRORS, &mut previous) };
        Self {
            previous,
            active: ok != 0,
        }
    }
}

#[cfg(windows)]
impl Drop for ThreadErrorModeGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // SAFETY: 恢复调用前保存的线程错误模式；old_mode 传 null（不关心旧值）。
        unsafe {
            SetThreadErrorMode(self.previous, std::ptr::null_mut());
        }
    }
}

/// UTF-16 定长缓冲 → 去掉首个 NUL 后 trim 的 String（纯函数）。
fn utf16z_to_string(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end]).trim().to_string()
}

/// 只 stat 结构标记（不读文件内容）；仅在文件系统可读时调用。
///
/// 用 `metadata` 的 `is_file`/`is_dir` 判定存在性：`index.bdmv`/`VIDEO_TS.IFO` 必须是文件，
/// `AUDIO_TS` 必须是目录。stat 失败（无权限/无介质/非 UDF）一律按「无该标记」降级。
#[cfg(windows)]
fn probe_structure_markers(drive_letter: char) -> StructureMarkers {
    let Some(paths) = marker_paths(drive_letter) else {
        return StructureMarkers::default();
    };
    StructureMarkers {
        has_bdmv_index: std::fs::metadata(&paths.bdmv_index)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false),
        has_video_ts_ifo: std::fs::metadata(&paths.video_ts_ifo)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false),
        has_audio_ts: std::fs::metadata(&paths.audio_ts_dir)
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false),
        ..StructureMarkers::default()
    }
}

/// 仅检查卷根目录里的 PS3 结构标记。
#[cfg(any(windows, target_os = "linux", test))]
fn ps3_marker_at(root: &std::path::Path) -> Option<Ps3Marker> {
    let game = root.join("PS3_GAME").symlink_metadata();
    if game.is_ok_and(|meta| meta.is_dir()) {
        return Some(Ps3Marker::GameDirectory);
    }
    let sfb = root.join("PS3_DISC.SFB").symlink_metadata();
    sfb.is_ok_and(|meta| meta.is_file())
        .then_some(Ps3Marker::DiscSfb)
}

/// 只复核已挂载卷的 PS3 标记，供未携带识别详情的事件和手动启动使用。
pub(crate) fn mounted_ps3_marker(drive: char) -> Option<Ps3Marker> {
    #[cfg(windows)]
    {
        if drives::real_drive_type(drive) != drives::DRIVE_CDROM {
            return None;
        }
        let root = drives::volume_root(drive)?;
        let _error_mode = ThreadErrorModeGuard::suppress_critical_errors();
        ps3_marker_at(std::path::Path::new(&root))
    }
    #[cfg(target_os = "linux")]
    {
        let device = crate::linux_hw::slot_device_path(drive)?;
        let mount = crate::linux_hw::find_mount_info(std::path::Path::new(&device))?;
        ps3_marker_at(&mount.mount_point)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = drive;
        None
    }
}

/// Windows CDFS Audio CD 候选判定（纯函数）：
///
/// Windows 对纯 Audio CD 会合成虚拟 `CDFS` 卷（卷标常为 `Audio CD`，`GetDiskFreeSpaceExW`
/// 返回 0 → `size_bytes = None`，且无 `BDMV`/`VIDEO_TS`/`AUDIO_TS` 目录标记）。
/// 只有满足该形态时，才在显式探测且持有 `Probe` 租约的前提下补一次免提权 `READ TOC` 复核；
/// 真实数据 CD/DVD/BD 要么有非零容量、要么有结构标记/UDF，均不触发额外设备调用。
fn is_cdfs_audio_cd_candidate(hint: &VolumeHint) -> bool {
    hint.file_system
        .as_deref()
        .is_some_and(|fs| fs.eq_ignore_ascii_case("CDFS"))
        && hint.size_bytes.is_none()
        && !hint.markers.any()
}

/// 是否执行「介质提示」设备探测（**纯决策函数**，不碰设备；单测直接覆盖）。
///
/// 只有同时满足才允许打开光驱设备：
/// 1. 观测结果是 `NoFilesystem`（有介质但系统未挂载）或 Windows 合成的无容量 `CDFS`
///    Audio CD 候选（无 `BDMV`/`VIDEO_TS`/`AUDIO_TS` 标记）；
/// 2. 策略为 [`MediaHintPolicy::WithProbeLease`]（后台 watcher 的 `VolumeOnly` 永不探测）；
/// 3. 当前**确实已持有**该盘租约（调用方 = `disc_probe_drive`，持有 Probe 租约）。
///
/// 任一不满足都降级为「无 hint」，绝不无租约打开光驱（R84 WARN1）。
fn should_probe_media_hint(probe: &VolumeProbe, policy: MediaHintPolicy, lease_held: bool) -> bool {
    let candidate = match probe {
        VolumeProbe::NoFilesystem(_) => true,
        VolumeProbe::Readable(hint) => is_cdfs_audio_cd_candidate(hint),
        _ => false,
    };
    candidate && policy == MediaHintPolicy::WithProbeLease && lease_held
}

/// 附加介质提示（注入版）：仅 [`should_probe_media_hint`] 通过时调用 `probe_hint`。
///
/// 生产 `probe_hint` = [`crate::cd::probe_win32::probe_media_hint`]（**会打开光驱设备**）；
/// 单测注入计数/panic 闭包即可证明「不满足条件时零设备调用」。
fn attach_media_hint_with<H>(
    probe: VolumeProbe,
    drive_letter: char,
    policy: MediaHintPolicy,
    lease_held: bool,
    probe_hint: H,
) -> VolumeProbe
where
    H: FnOnce(char) -> MediaHint,
{
    if !should_probe_media_hint(&probe, policy, lease_held) {
        return probe;
    }
    match probe {
        VolumeProbe::NoFilesystem(hint) => {
            VolumeProbe::NoFilesystem(hint.with_media_hint(probe_hint(drive_letter)))
        }
        VolumeProbe::Readable(hint) => {
            VolumeProbe::Readable(hint.with_media_hint(probe_hint(drive_letter)))
        }
        // `should_probe_media_hint` 已保证只有上述两类会走到这里；保留兜底不猜测。
        other => other,
    }
}

/// R78/R84：`NoFilesystem`（有介质但 Windows 未挂载文件系统）时补免提权 TOC/profile 介质提示。
///
/// **只有在策略允许且进程内确实持有该盘设备租约时才打开光驱设备**（命令层
/// `disc_probe_drive` 的 `LeaseKind::Probe`）；后台 watcher 使用
/// [`RealFsBackend::volume_only`]（策略 `VolumeOnly`）永不走到设备探测。复核失败/无租约时
/// 降级为「无 hint」，与 [`super::classify`] 的「不猜测」语义一致。
#[cfg(windows)]
fn attach_media_hint(
    probe: VolumeProbe,
    drive_letter: char,
    policy: MediaHintPolicy,
) -> VolumeProbe {
    let lease_held = crate::drive_lease::DriveLeaseManager::global().is_leased(drive_letter);
    attach_media_hint_with(probe, drive_letter, policy, lease_held, |letter| {
        crate::cd::probe_win32::probe_media_hint(letter)
    })
}

/// 读取卷总容量（`GetDiskFreeSpaceExW` 第 2 个 out 参数；0 视为不可用）。
///
/// 仅 Windows 编译：非 Windows 没有 Win32 API，调用方 [`query_win32`] 也整段 `cfg(windows)`。
#[cfg(windows)]
fn query_total_bytes(root_wide: &[u16]) -> Option<u64> {
    let mut free_to_caller = 0u64;
    let mut total_bytes = 0u64;
    let mut total_free = 0u64;
    // SAFETY: root_wide 以 NUL 结尾且在本调用期间存活；三个 out 参数指向本函数栈上
    // 的 u64，GetDiskFreeSpaceExW 不保留任何指针。
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            root_wide.as_ptr(),
            &mut free_to_caller,
            &mut total_bytes,
            &mut total_free,
        )
    };
    if ok == 0 {
        return None;
    }
    (total_bytes > 0).then_some(total_bytes)
}

/// 真实 Win32 文件系统查询（只读；**测试禁止调用**）。
///
/// `media_hint` 只影响 `NoFilesystem` 分支是否允许做介质提示设备探测（[`MediaHintPolicy`]）。
#[cfg(windows)]
fn query_win32(drive_letter: char, query: Win32FsVolumeQuery) -> VolumeProbe {
    let media_hint = query.media_hint;
    let drive_letter = drive_letter.to_ascii_uppercase();
    // 卷信息 API 要求根路径以 `\` 结尾（`G:\`），不能传 `G:` 或 `\\.\G:`；统一走
    // `drives::volume_root`（回归：错误路径会让 GetVolumeInformationW 返回 87/123）。
    let Some(root) = drives::volume_root(drive_letter) else {
        return VolumeProbe::Failed(ProbeError::InvalidDrive(drive_letter));
    };
    // GetDriveTypeW 只查设备类型、不访问介质，空托盘也安全；先排除非光驱盘符
    // （本命令只接受光驱；ISO/本地文件不是盘符，见 `disc_probe_drive` 参数校验）。
    let drive_type = drives::real_drive_type(drive_letter);
    if drive_type != drives::DRIVE_CDROM {
        return VolumeProbe::Failed(ProbeError::Device {
            operation: "GetDriveTypeW",
            message: format!(
                "盘符 {drive_letter}: 不是光驱（GetDriveTypeW={drive_type}，DRIVE_CDROM=5）；光盘识别只查询光驱"
            ),
        });
    }

    let root_wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
    let _error_mode = ThreadErrorModeGuard::suppress_critical_errors();

    let mut volume_name = [0u16; 261];
    let mut file_system_name = [0u16; 64];
    // SAFETY: root_wide 以 NUL 结尾且在本调用期间存活；两个缓冲为栈上定长数组且长度与
    // API 约定一致；serial/max-component/flags 三个未读出参按文档传 null（不保留指针）。
    let ok = unsafe {
        GetVolumeInformationW(
            root_wide.as_ptr(),
            volume_name.as_mut_ptr(),
            volume_name.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            file_system_name.as_mut_ptr(),
            file_system_name.len() as u32,
        )
    };
    if ok == 0 {
        // SAFETY: GetLastError 无参数、只读当前线程错误码。
        let error_code = unsafe { GetLastError() };
        return attach_media_hint(volume_failure_probe(error_code), drive_letter, media_hint);
    }

    let label = utf16z_to_string(&volume_name);
    let file_system = utf16z_to_string(&file_system_name);
    // 防御：个别驱动对 Audio CD 等介质会「成功」返回空卷标+空文件系统——按无文件系统处理，
    // 不能当成可读数据盘（否则 Audio CD 会被判成 Data）。
    if label.is_empty() && file_system.is_empty() {
        return attach_media_hint(
            VolumeProbe::NoFilesystem(VolumeHint::default()),
            drive_letter,
            media_hint,
        );
    }

    let size_bytes = query_total_bytes(&root_wide);
    let markers = query.mounted_markers(
        std::path::Path::new(&root),
        &file_system,
        probe_structure_markers(drive_letter),
    );
    let probe = VolumeProbe::Readable(
        VolumeHint::new(label, size_bytes)
            .with_file_system(file_system)
            .with_markers(markers),
    );
    attach_media_hint(probe, drive_letter, media_hint)
}

/// 非 Windows/Linux 构建：不提供任何文件系统探测（不 panic、不猜测）。
#[cfg(not(any(windows, target_os = "linux")))]
fn query_win32(drive_letter: char, query: Win32FsVolumeQuery) -> VolumeProbe {
    let _ = (drive_letter, query);
    VolumeProbe::Failed(ProbeError::NotAvailable(
        "当前平台没有可用的光驱文件系统查询".to_string(),
    ))
}

// ─── Linux 实现（内核 ioctl + /proc/self/mounts + 原始扇区探测）────────────────────
//
// 设计：
// 1. `CDROM_DRIVE_STATUS` 先判空托盘/托盘打开/未就绪（空盘不查卷、不读扇区）；
// 2. 已挂载：`/proc/self/mounts` → 挂载点 + `statvfs` 容量 + 文件系统类型 +
//    BDMV/VIDEO_TS/AUDIO_TS/AACS 及 PS3 结构标记，识别命令可再校验 PS1/PS2 启动结构；
// 3. 未挂载：`CDROM_DISC_STATUS` 区分 Audio/Mixed/Data；数据盘再以只读、
//    `O_NONBLOCK` 句柄调用 `blushift_core::platform::file_source::probe_raw_reader`
//    解析 ISO9660 PVD / UDF VRS 与根目录结构标记（不挂载、不写盘）。
//
// 空托盘打开设备不会阻塞（`O_NONBLOCK`）；所有错误都降级成 `VolumeProbe`，
// 绝不 panic，也绝不猜测类型。

#[cfg(target_os = "linux")]
fn query_win32(drive_letter: char, query: Win32FsVolumeQuery) -> VolumeProbe {
    query_linux(drive_letter, query)
}

/// Linux 光驱卷/介质观测（只读；空托盘安全）。
///
/// `policy = VolumeOnly`（后台 watcher）只做状态 ioctl + 挂载点元数据/结构 `stat`，
/// **不打开块设备读扇区**（R84 WARN1：后台路径不得干扰播放/抓取）；
/// `WithProbeLease`（持有租约的识别命令）才对未挂载数据盘做原始 ISO9660/UDF 只读探测。
#[cfg(target_os = "linux")]
fn query_linux(drive_letter: char, query: Win32FsVolumeQuery) -> VolumeProbe {
    use blushift_core::linux_sys::{
        CDS_AUDIO, CDS_DATA_1, CDS_DATA_2, CDS_DRIVE_NOT_READY, CDS_MIXED, CDS_NO_DISC,
        CDS_TRAY_OPEN,
    };

    let Some(device_path) = crate::linux_hw::slot_device_path(drive_letter) else {
        return VolumeProbe::Failed(ProbeError::InvalidDrive(drive_letter));
    };
    let device = std::path::Path::new(&device_path);
    if !device.exists() {
        return VolumeProbe::Failed(ProbeError::Device {
            operation: "stat /dev/sr*",
            message: format!(
                "光驱槽位 {drive_letter:?} 对应的设备节点 {device_path} 不存在\
                 （光驱未连接/未加载 sr_mod）"
            ),
        });
    }

    match crate::linux_hw::query_drive_status(device) {
        Ok(CDS_NO_DISC | CDS_TRAY_OPEN) => return VolumeProbe::NoMedia,
        Ok(CDS_DRIVE_NOT_READY) => {
            return VolumeProbe::Failed(ProbeError::Device {
                operation: "CDROM_DRIVE_STATUS",
                message: format!(
                    "光驱 {drive_letter:?}（{device_path}）未就绪（CDS_DRIVE_NOT_READY）：\
                     正在起转/换盘或驱动器忙；稍后重试"
                ),
            });
        }
        Ok(_) => {}
        Err(error) => {
            if matches!(error.raw_os_error(), Some(123 | 6 | 19 | 2)) {
                // ENOMEDIUM/ENXIO/ENODEV/ENOENT：没有介质或设备已移除。
                return VolumeProbe::NoMedia;
            }
            if matches!(error.raw_os_error(), Some(1 | 13)) {
                return VolumeProbe::Failed(ProbeError::Device {
                    operation: "CDROM_DRIVE_STATUS",
                    message: format!(
                        "无权查询光驱 {drive_letter:?}（{device_path}）：{error}；\
                         需要 /dev/sr* 读权限（可加入 cdrom/optical 组：\
                         sudo usermod -aG cdrom $USER）"
                    ),
                });
            }
            // 其它错误（老内核/USB 桥不实现该 ioctl）：继续用挂载/原始扇区探测。
        }
    }

    // 1) 已挂载：卷信息 + 结构标记。
    if let Some(mount) = crate::linux_hw::find_mount_info(device) {
        let label = mount
            .mount_point
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_default();
        let file_system = linux_file_system_label(&mount.fs_type);
        let size_bytes = crate::linux_hw::statvfs_capacity(&mount.mount_point)
            .map(|(total, _available)| total)
            .filter(|total| *total > 0);
        let markers = query.mounted_markers(
            &mount.mount_point,
            &file_system,
            probe_linux_structure_markers(&mount.mount_point),
        );
        return VolumeProbe::Readable(
            VolumeHint::new(label, size_bytes)
                .with_file_system(file_system)
                .with_markers(markers),
        );
    }

    // 2) 未挂载：先问内核盘片类型；Audio/Mixed 不做原始扇区读（无 ISO/UDF，且避免
    //    在音频盘上做无意义 I/O），数据/未知盘才做只读 ISO9660/UDF 探测。
    let disc_status = crate::linux_hw::query_disc_status(device).ok();
    let capacity = crate::linux_hw::sr_index_for_drive(drive_letter)
        .and_then(crate::linux_hw::read_sysfs_capacity_bytes);
    let mut hint = VolumeHint::default();
    hint.size_bytes = capacity;
    let is_audio_family = matches!(disc_status, Some(CDS_AUDIO | CDS_MIXED));
    if !is_audio_family && query.media_hint == MediaHintPolicy::WithProbeLease {
        if let Some(iso) = probe_linux_raw_volume(device) {
            if let Some(volume_id) = iso.volume_id.filter(|id| !id.trim().is_empty()) {
                hint.label = volume_id;
            }
            // 文件系统名：UDF VRS > ISO9660 PVD（两者都存在时优先 UDF，蓝光/UHD 常见）。
            if !iso.udf_descriptors.is_empty() {
                hint.file_system = Some("UDF".to_string());
            } else if iso.has_iso9660 {
                hint.file_system = Some("ISO9660".to_string());
            }
            hint.markers = iso9660_structure_markers(&iso.root_entries);
        }
    }

    match disc_status {
        Some(CDS_AUDIO | CDS_MIXED) => {
            // Audio CD/Mixed-mode：有音频轨；内核已确认，不依赖容量启发式。
            VolumeProbe::NoFilesystem(hint.with_media_hint(MediaHint::AudioCd))
        }
        Some(CDS_DATA_1 | CDS_DATA_2) => {
            if hint.has_signal() {
                // 已从原始扇区读到 ISO9660/UDF/结构标记：按可读卷判型
                // （`classify_volume` 会优先使用 BDMV/VIDEO_TS 标记）。
                VolumeProbe::Readable(hint)
            } else {
                VolumeProbe::NoFilesystem(hint.with_media_hint(MediaHint::DataCd))
            }
        }
        _ => {
            if hint.has_signal() {
                VolumeProbe::Readable(hint)
            } else {
                // 无法判定：交给分类层的保守 Audio CD 候选启发式（不猜测具体类型）。
                VolumeProbe::NoFilesystem(hint)
            }
        }
    }
}

/// Linux 文件系统类型 → 展示名（与 Windows `GetVolumeInformationW` 风格一致）。
#[cfg(target_os = "linux")]
fn linux_file_system_label(fs_type: &str) -> String {
    match fs_type.to_ascii_lowercase().as_str() {
        "udf" => "UDF".to_string(),
        "iso9660" => "ISO9660".to_string(),
        "cdfs" => "CDFS".to_string(),
        other if !other.is_empty() => other.to_ascii_uppercase(),
        _ => String::new(),
    }
}

/// 已挂载光驱的结构标记（只 `stat` 路径，不读文件内容）。
///
/// - `BDMV/index.bdmv` 文件（蓝光/UHD）；
/// - `AACS/` 目录（沿用加密蓝光结构提示）；
/// - `VIDEO_TS/VIDEO_TS.IFO` 文件（DVD-Video）；
/// - `AUDIO_TS/` 目录（DVD-Audio/数据盘）。
#[cfg(target_os = "linux")]
fn probe_linux_structure_markers(root: &std::path::Path) -> StructureMarkers {
    StructureMarkers {
        has_bdmv_index: root.join("BDMV").join("index.bdmv").is_file()
            || root.join("AACS").is_dir(),
        has_video_ts_ifo: root.join("VIDEO_TS").join("VIDEO_TS.IFO").is_file(),
        has_audio_ts: root.join("AUDIO_TS").is_dir(),
        ..StructureMarkers::default()
    }
}

/// 现有 ISO9660 探针只返回根目录中的目录名，因此这里能识别 `PS3_GAME/`。
#[cfg(any(target_os = "linux", test))]
fn iso9660_structure_markers(entries: &[String]) -> StructureMarkers {
    let has = |name: &str| entries.iter().any(|entry| entry == name);
    StructureMarkers {
        has_bdmv_index: has("BDMV") || has("AACS"),
        has_video_ts_ifo: has("VIDEO_TS"),
        has_audio_ts: has("AUDIO_TS"),
        play_station: has("PS3_GAME").then_some(PlayStation::Ps3(Ps3Marker::GameDirectory)),
    }
}

/// 未挂载光驱的原始扇区探测（只读、`O_NONBLOCK`、不挂载）。
///
/// 返回 `None` 表示设备打不开/读不到任何卷描述符；解析由
/// `blushift_core::platform::file_source` 的共享实现完成（与 ISO 探针同一套逻辑）。
#[cfg(target_os = "linux")]
fn probe_linux_raw_volume(
    device: &std::path::Path,
) -> Option<blushift_core::platform::file_source::IsoVolume> {
    use std::os::fd::FromRawFd;

    let handle = crate::linux_hw::open_sr_nonblock(device, false).ok()?;
    // SAFETY: fd 由 open_sr_nonblock 独占持有，转移给 File 后由 File 负责关闭；
    // 不复制 fd（into_raw_fd 放弃原 wrapper 的所有权）。
    let mut file = unsafe { std::fs::File::from_raw_fd(handle.into_raw_fd()) };
    let iso = blushift_core::platform::file_source::probe_raw_reader(&mut file);
    if iso.has_iso9660 || !iso.udf_descriptors.is_empty() || !iso.root_entries.is_empty() {
        Some(iso)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 可配置的 Mock 文件系统查询：记录调用盘符，**不触碰任何设备**。
    struct MockFsQuery {
        probe: VolumeProbe,
        calls: Mutex<Vec<char>>,
    }

    impl MockFsQuery {
        fn new(probe: VolumeProbe) -> Self {
            Self {
                probe,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<char> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl FsVolumeQuery for MockFsQuery {
        fn query(&self, drive_letter: char) -> VolumeProbe {
            self.calls.lock().unwrap().push(drive_letter);
            self.probe.clone()
        }
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn default_backend_is_constructible_without_device_io() {
        // 构造默认后端不执行任何 Win32 调用（查询只在 volume_hint 时发生）。
        let backend = RealFsBackend::default();
        assert_send_sync::<RealFsBackend<Win32FsVolumeQuery>>();
        // 未调用 volume_hint；仅确认类型/默认构造可用。
        let _ = backend.query_backend();
    }

    #[test]
    fn spti_paths_report_not_available_for_fallback() {
        // 文件系统回退入口不启动 helper/UAC：SPTI 返回「不可用」而不是设备错误。
        let backend = RealFsBackend::with_query(MockFsQuery::new(VolumeProbe::NoMedia));
        assert!(matches!(
            backend.current_profile('F'),
            Err(ProbeError::NotAvailable(_))
        ));
        // `is_audio_cd` 在 Windows 走免提权 READ TOC、Linux 走 CDROM_DISC_STATUS；
        // 两平台都必须在打开设备前拒绝非法盘符（测试零设备访问）。
        assert!(matches!(
            backend.is_audio_cd('!'),
            Err(ProbeError::InvalidDrive('!'))
        ));
    }

    #[test]
    fn volume_hint_delegates_to_injected_query() {
        let probe = VolumeProbe::Readable(
            VolumeHint::new("UHD_DISC", Some(66_000_000_000))
                .with_file_system("UDF")
                .with_markers(StructureMarkers::bdmv()),
        );
        let backend = RealFsBackend::with_query(MockFsQuery::new(probe.clone()));
        assert_eq!(backend.volume_hint('F'), probe);
        // 委托只发生一次，且盘符按调用方传入（分类层已统一大写）。
        assert_eq!(backend.query_backend().calls(), vec!['F']);
    }

    #[test]
    fn volume_failure_error_codes_map_to_probe_variants() {
        // 空托盘/设备未就绪 → NoMedia（可提示放盘）。
        for code in [ERROR_NOT_READY, ERROR_DEVICE_NOT_CONNECTED] {
            assert_eq!(volume_failure_probe(code), VolumeProbe::NoMedia);
        }
        // 有介质但无 Windows 可挂载文件系统 → NoFilesystem（Audio CD 候选）。
        for code in [
            ERROR_UNRECOGNIZED_VOLUME,
            ERROR_INVALID_FUNCTION,
            ERROR_NOT_SUPPORTED,
        ] {
            assert!(
                matches!(volume_failure_probe(code), VolumeProbe::NoFilesystem(_)),
                "code {code} 应映射为 NoFilesystem"
            );
        }
        // 其它错误（如拒绝访问）→ Failed，且 detail 说明该查询不需要管理员权限。
        let failed = volume_failure_probe(5);
        match failed {
            VolumeProbe::Failed(ProbeError::Device { operation, message }) => {
                assert_eq!(operation, "GetVolumeInformationW");
                assert!(message.contains('5'), "{message}");
                assert!(message.contains("不需要管理员权限"), "{message}");
            }
            other => panic!("错误码 5 应映射为 Failed，实际 {other:?}"),
        }
        assert!(win32_error_text(1005).contains("UNRECOGNIZED_VOLUME"));
        assert_eq!(
            ERROR_UNRECOGNIZED_VOLUME, 1005,
            "与 winerror.h 一致（1001 是 STACK_OVERFLOW）"
        );
        assert!(win32_error_text(9999).contains("未知"));
    }

    #[test]
    fn marker_paths_are_built_from_drive_root() {
        // 大写 'F' 是 Windows 盘符（Linux 上也不会折叠成 sr15），因此两平台路径一致。
        let paths = marker_paths('F').expect("合法盘符");
        assert_eq!(paths.bdmv_index, r"F:\BDMV\index.bdmv");
        assert_eq!(paths.video_ts_ifo, r"F:\VIDEO_TS\VIDEO_TS.IFO");
        assert_eq!(paths.audio_ts_dir, r"F:\AUDIO_TS");
        #[cfg(not(target_os = "linux"))]
        assert!(marker_paths('1').is_none(), "Windows 数字不是盘符");
        assert!(marker_paths('\\').is_none());
    }

    #[test]
    fn mounted_ps3_marker_checks_root_entry_types() {
        let volume = crate::headless_daemon::test_support::TempDir::new("ps3-markers");
        let root = volume.path();
        let game = root.join("PS3_GAME");
        let sfb = root.join("PS3_DISC.SFB");
        std::fs::write(&game, b"").unwrap();
        std::fs::create_dir(&sfb).unwrap();
        assert_eq!(ps3_marker_at(root), None);

        std::fs::remove_file(&game).unwrap();
        std::fs::create_dir(&game).unwrap();
        assert_eq!(ps3_marker_at(root), Some(Ps3Marker::GameDirectory));

        std::fs::remove_dir(&game).unwrap();
        std::fs::remove_dir(&sfb).unwrap();
        std::fs::write(sfb, b"").unwrap();
        assert_eq!(ps3_marker_at(root), Some(Ps3Marker::DiscSfb));
    }

    #[test]
    fn existing_iso9660_root_distinguishes_ps3_directories_from_video() {
        let game = iso9660_structure_markers(&["PS3_GAME".to_string()]);
        assert_eq!(
            game.play_station,
            Some(PlayStation::Ps3(Ps3Marker::GameDirectory))
        );
        assert!(!game.has_bdmv_index);
        assert!(game.any());

        let bd = iso9660_structure_markers(&["AACS".to_string()]);
        assert!(bd.has_bdmv_index);
        assert_eq!(bd.play_station, None);
    }

    #[test]
    fn utf16_buffer_decoding_stops_at_nul_and_trims() {
        let wide = [b'U' as u16, b'D' as u16, b'F' as u16, 0, b'X' as u16];
        assert_eq!(utf16z_to_string(&wide), "UDF");
        assert_eq!(utf16z_to_string(&[0u16]), "");
        assert_eq!(utf16z_to_string(&[]), "");
    }

    // ─── R84 WARN1：介质提示的设备访问策略（纯决策，不打开设备）──────────────

    /// `NoFilesystem` 观测（有介质但 Windows 未挂载文件系统）。
    fn no_filesystem_probe() -> VolumeProbe {
        VolumeProbe::NoFilesystem(VolumeHint::default())
    }

    #[test]
    fn volume_only_policy_never_opens_device_for_media_hint() {
        // 后台 watcher 的 `volume_only` 策略：即使 NoFilesystem 且「有租约」，也绝不调用
        // 介质提示设备探测（探针闭包一旦被调用就计数/若真跑会打开光驱，测试禁止）。
        let probe = no_filesystem_probe();
        let mut device_probe_calls = 0usize;
        let result = attach_media_hint_with(
            probe.clone(),
            'F',
            MediaHintPolicy::VolumeOnly,
            true,
            |_letter| {
                device_probe_calls += 1;
                MediaHint::AudioCd
            },
        );
        assert_eq!(
            device_probe_calls, 0,
            "volume_only 策略不得打开光驱设备做介质提示"
        );
        assert_eq!(result, probe, "无 hint 的观测结果必须原样返回（不猜测）");
        assert!(
            result.hint().is_some_and(|hint| hint.media_hint.is_none()),
            "不得伪造 media_hint"
        );

        // `should_probe_media_hint` 的完整矩阵（含非 NoFilesystem 观测）。
        for (policy, lease_held, expected) in [
            (MediaHintPolicy::VolumeOnly, true, false),
            (MediaHintPolicy::VolumeOnly, false, false),
            (MediaHintPolicy::WithProbeLease, true, true),
            (MediaHintPolicy::WithProbeLease, false, false),
        ] {
            assert_eq!(
                should_probe_media_hint(&no_filesystem_probe(), policy, lease_held),
                expected,
                "policy={policy:?} lease_held={lease_held}"
            );
        }
        for other in [
            VolumeProbe::Readable(VolumeHint::new("DISC", Some(1))),
            VolumeProbe::NoMedia,
            VolumeProbe::Failed(ProbeError::InvalidDrive('1')),
        ] {
            for policy in [MediaHintPolicy::VolumeOnly, MediaHintPolicy::WithProbeLease] {
                assert!(
                    !should_probe_media_hint(&other, policy, true),
                    "非 NoFilesystem 观测不得触发设备提示: {other:?} / {policy:?}"
                );
            }
        }
    }

    #[test]
    fn media_hint_requires_held_probe_lease_and_attaches_when_present() {
        // 用户显式探测路径（WithProbeLease）：无租约 → 降级为无 hint、零设备调用；
        // 有租约 → 调用一次设备提示并附加结果。
        let mut calls_without_lease = 0usize;
        let without_lease = attach_media_hint_with(
            no_filesystem_probe(),
            'G',
            MediaHintPolicy::WithProbeLease,
            false,
            |_letter| {
                calls_without_lease += 1;
                MediaHint::AudioCd
            },
        );
        assert_eq!(
            calls_without_lease, 0,
            "无租约时绝不打开光驱设备（WARN1 根因回归）"
        );
        assert!(
            without_lease
                .hint()
                .is_some_and(|hint| hint.media_hint.is_none())
        );

        let mut calls_with_lease = Vec::new();
        let with_lease = attach_media_hint_with(
            no_filesystem_probe(),
            'G',
            MediaHintPolicy::WithProbeLease,
            true,
            |letter| {
                calls_with_lease.push(letter);
                MediaHint::AudioCd
            },
        );
        assert_eq!(calls_with_lease, vec!['G'], "有租约时应探测一次且盘符正确");
        assert_eq!(
            with_lease.hint().and_then(|hint| hint.media_hint),
            Some(MediaHint::AudioCd),
            "设备提示结果应附加到 NoFilesystem 观测"
        );
    }

    #[test]
    fn windows_cdfs_sizeless_audio_cd_candidate_attaches_toc_media_hint() {
        // Windows 合成的 Audio CD 虚拟 CDFS 卷（无容量、无结构标记）在持租约的显式探测下应复核 TOC。
        let cdfs_audio =
            VolumeProbe::Readable(VolumeHint::new("Audio CD", None).with_file_system("CDFS"));
        assert!(should_probe_media_hint(
            &cdfs_audio,
            MediaHintPolicy::WithProbeLease,
            true
        ));
        assert!(!should_probe_media_hint(
            &cdfs_audio,
            MediaHintPolicy::VolumeOnly,
            true
        ));
        assert!(!should_probe_media_hint(
            &cdfs_audio,
            MediaHintPolicy::WithProbeLease,
            false
        ));

        let enriched = attach_media_hint_with(
            cdfs_audio,
            'H',
            MediaHintPolicy::WithProbeLease,
            true,
            |_letter| MediaHint::AudioCd,
        );
        assert_eq!(
            enriched.hint().and_then(|hint| hint.media_hint),
            Some(MediaHint::AudioCd)
        );
        // 有容量的真实数据 CDFS 或带 BDMV/UDF 的盘片绝不触发额外 TOC 探测。
        let data_cd = VolumeProbe::Readable(
            VolumeHint::new("DATA_CD", Some(650_000_000)).with_file_system("CDFS"),
        );
        let udf_bd = VolumeProbe::Readable(
            VolumeHint::new("AK_BDRIP", None)
                .with_file_system("UDF")
                .with_markers(StructureMarkers {
                    has_bdmv_index: true,
                    ..Default::default()
                }),
        );
        assert!(!should_probe_media_hint(
            &data_cd,
            MediaHintPolicy::WithProbeLease,
            true
        ));
        assert!(!should_probe_media_hint(
            &udf_bd,
            MediaHintPolicy::WithProbeLease,
            true
        ));
    }

    #[test]
    fn backend_media_hint_policies_are_wired_for_watcher_and_explicit_probe() {
        // 默认构造（用户显式探测的 `RealFsBackend`）允许在租约保护下做设备提示；
        // `volume_only`（watcher 后台 / helper 成功后的 FS 观测）必须永远是纯文件系统策略。
        assert_eq!(
            RealFsBackend::default().query_backend().media_hint_policy(),
            MediaHintPolicy::WithProbeLease
        );
        assert_eq!(
            RealFsBackend::new().query_backend().media_hint_policy(),
            MediaHintPolicy::WithProbeLease
        );
        assert_eq!(
            RealFsBackend::volume_only()
                .query_backend()
                .media_hint_policy(),
            MediaHintPolicy::VolumeOnly
        );
        assert_send_sync::<RealFsBackend<Win32FsVolumeQuery>>();
    }

    // ─── R136：HelperSptiBackend（helper 快照 + 免提权 TOC + 回退；全部离线）────────

    /// 记录调用并返回固定 TOC 结论的 Mock（**不打开任何设备**）。
    struct MockTocProbe {
        result: Result<CdTocProbe, ProbeError>,
        calls: Mutex<Vec<char>>,
    }

    impl MockTocProbe {
        fn ok(kind: CdTocKind, source: &str) -> Self {
            Self {
                result: Ok(CdTocProbe::new(kind, source)),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn err(error: ProbeError) -> Self {
            Self {
                result: Err(error),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<char> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl TocProbe for MockTocProbe {
        fn read_toc(&self, drive_letter: char) -> Result<CdTocProbe, ProbeError> {
            self.calls.lock().unwrap().push(drive_letter);
            self.result.clone()
        }
    }

    /// 构造可注入的显式 SPTI 后端（不访问设备）。
    fn helper_backend(
        probe: VolumeProbe,
        toc: MockTocProbe,
        snapshot: Option<SptiProbeSnapshot>,
        unavailable: Option<String>,
    ) -> HelperSptiBackend<MockFsQuery, MockTocProbe> {
        HelperSptiBackend::with_parts(
            RealFsBackend::with_query(MockFsQuery::new(probe)),
            toc,
            snapshot,
            unavailable,
        )
    }

    fn snapshot(profile: u16) -> SptiProbeSnapshot {
        SptiProbeSnapshot {
            profile: Some(profile),
            helper_pid: Some(4321),
            ..SptiProbeSnapshot::default()
        }
    }

    #[test]
    fn mounted_playstation_boot_is_scoped_to_disc_probe_and_survives_helper_fallback() {
        use crate::disc::classify::{classify_with_ps3_marker, profiles};
        use std::fs;

        let temp = crate::platforms::test_support::TempDir::new("mounted-ps");
        let root = temp.path();
        fs::create_dir(root.join("game")).unwrap();
        let mut ps1 = [0u8; 4096];
        ps1[..8].copy_from_slice(b"PS-X EXE");
        ps1[28..32].copy_from_slice(&2048u32.to_le_bytes());
        let mut ps2 = [0u8; 4096];
        ps2[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        ps2[16..20].copy_from_slice(&[2, 0, 8, 0]);
        ps2[28..32].copy_from_slice(&52u32.to_le_bytes());
        ps2[40..46].copy_from_slice(&[52, 0, 32, 0, 1, 0]);
        for (version, directive, header, capacity) in [
            ("ps1", "BOOT = cdrom:", ps1, 650_000_000),
            ("ps2", "boot2 = CDROM0:", ps2, 4_700_000_000),
        ] {
            let config = format!("{directive}\\GAME\\SLUS_123.45;1\r\nVER = 1.00\r\n");
            fs::write(root.join("system.cnf"), config).unwrap();
            fs::write(root.join("game/slus_123.45"), header).unwrap();
            for query in [
                Win32FsVolumeQuery::default(),
                Win32FsVolumeQuery::volume_only(),
            ] {
                assert!(
                    !query
                        .mounted_markers(root, "CDFS", StructureMarkers::default())
                        .any()
                );
            }
            for profile in [
                None,
                Some(profiles::CD_ROM),
                Some(profiles::DVD_ROM),
                Some(profiles::BD_ROM),
            ] {
                let probe = match profile {
                    Some(profile) => HelperSptiBackend::from_helper(snapshot(profile)),
                    None => HelperSptiBackend::without_helper("offline"),
                };
                let query = probe.fs.query_backend();
                assert!(
                    !query
                        .mounted_markers(root, "NTFS", StructureMarkers::default())
                        .any()
                );
                assert_eq!(
                    query
                        .mounted_markers(root, "UDF", StructureMarkers::video_ts())
                        .play_station,
                    None
                );
                let markers = query.mounted_markers(root, "ISO9660", StructureMarkers::default());
                let hint = VolumeHint::new("DISC", Some(capacity)).with_markers(markers);
                let backend = helper_backend(
                    VolumeProbe::Readable(hint),
                    MockTocProbe::ok(CdTocKind::from_track_counts(2, 1), "mock"),
                    probe.snapshot,
                    probe.unavailable,
                );
                let (info, ps3) = classify_with_ps3_marker(&backend, 'F');
                assert_eq!(ps3, None);
                let json = serde_json::to_value(&info).unwrap();
                if profile == Some(profiles::BD_ROM)
                    || (profile == Some(profiles::DVD_ROM) && version == "ps1")
                {
                    assert!(json.get("playStation").is_none());
                } else {
                    assert_eq!(json["kind"], "data");
                    assert_eq!(json["playStation"], version);
                    assert_eq!(info.size_bytes, Some(capacity));
                    assert!(!info.detail.contains("SLUS_"));
                }
            }
        }
    }

    #[test]
    fn helper_backend_profile_and_metadata_come_from_helper_snapshot() {
        // helper 快照提供 profile + READ CAPACITY 容量 + UDF 卷标；文件系统未挂载也能判 DVD。
        let mut snapshot = snapshot(crate::disc::classify::profiles::DVD_ROM);
        snapshot.capacity_bytes = Some(4_700_000_000);
        snapshot.volume_label = Some("MOVIE".to_string());
        let backend = helper_backend(
            VolumeProbe::NoFilesystem(VolumeHint::default()),
            MockTocProbe::ok(CdTocKind::AudioOnly, "SHOULD_NOT_BE_CALLED"),
            Some(snapshot),
            None,
        );
        let info = crate::disc::classify::classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, crate::disc::DiscKind::Dvd);
        assert_eq!(info.detection, crate::disc::DetectionSource::Spti);
        assert_eq!(info.label, "MOVIE");
        assert_eq!(info.size_bytes, Some(4_700_000_000));
        assert!(
            info.detail.contains("提权 helper query_standard"),
            "{}",
            info.detail
        );
        // DVD profile 不需要 TOC。
        assert!(backend.toc_probe().calls().is_empty());
    }

    #[test]
    fn helper_backend_cd_profile_uses_existing_read_toc_source() {
        // helper 判 CD 家族 → 免提权 READ TOC 判 Audio CD（detail 标注真实来源）。
        let backend = helper_backend(
            VolumeProbe::NoFilesystem(VolumeHint::default()),
            MockTocProbe::ok(CdTocKind::AudioOnly, "READ_TOC_EX(Format 0)"),
            Some(snapshot(crate::disc::classify::profiles::CD_ROM)),
            None,
        );
        let info = crate::disc::classify::classify_with_backend(&backend, 'D');
        assert_eq!(info.kind, crate::disc::DiscKind::AudioCd);
        assert_eq!(info.detection, crate::disc::DetectionSource::Spti);
        assert!(
            info.detail.contains("READ_TOC_EX(Format 0)"),
            "{}",
            info.detail
        );
        assert_eq!(backend.toc_probe().calls(), vec!['D']);
    }

    #[test]
    fn helper_backend_cd_toc_failure_stays_unknown_within_cd_family() {
        // USB 桥不实现 READ TOC：CD 家族内 Unknown + 原因（不猜成 Audio CD/数据盘）。
        let backend = helper_backend(
            VolumeProbe::NoFilesystem(VolumeHint::default()),
            MockTocProbe::err(ProbeError::Device {
                operation: "READ TOC",
                message: "该光驱不支持任何 READ TOC 路径".to_string(),
            }),
            Some(snapshot(crate::disc::classify::profiles::CD_ROM)),
            None,
        );
        let info = crate::disc::classify::classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, crate::disc::DiscKind::Unknown);
        assert!(info.detail.contains("READ TOC 失败"), "{}", info.detail);
        assert!(info.detail.contains("CD 家族"), "{}", info.detail);
    }

    #[test]
    fn helper_backend_failure_falls_back_without_device_probe() {
        // UAC 取消/超时：不查 TOC、不打开设备，直接文件系统回退并保留真实原因。
        for reason in [
            "[UAC_CANCELLED] 已取消管理员权限请求（UAC）",
            "[HELPER_TIMEOUT] 等待驱动模式助手响应超时（设备可能忙/无响应）",
        ] {
            let readable = VolumeProbe::Readable(
                VolumeHint::new("UHD_DISC", Some(66_000_000_000))
                    .with_file_system("UDF")
                    .with_markers(StructureMarkers::bdmv()),
            );
            let backend = helper_backend(
                readable,
                MockTocProbe::ok(CdTocKind::AudioOnly, "SHOULD_NOT_BE_CALLED"),
                None,
                Some(reason.to_string()),
            );
            let info = crate::disc::classify::classify_with_backend(&backend, 'f');
            assert_eq!(info.kind, crate::disc::DiscKind::UhdBluRay);
            assert_eq!(info.detection, crate::disc::DetectionSource::VolumeFallback);
            assert!(info.detail.contains("SPTI 直通不可用"), "{}", info.detail);
            assert!(info.detail.contains(reason), "{}", info.detail);
            assert!(info.detail.contains("文件系统回退"), "{}", info.detail);
            assert!(
                backend.toc_probe().calls().is_empty(),
                "helper 失败时绝不打开设备读 TOC"
            );
        }
    }

    #[test]
    fn helper_backend_missing_profile_is_device_error_with_diagnostics() {
        let snapshot = SptiProbeSnapshot {
            profile: None,
            diagnostics: vec![
                "get_configuration_failed: GET CONFIG 失败（USB 桥不支持）".to_string(),
            ],
            ..SptiProbeSnapshot::default()
        };
        let backend = helper_backend(
            VolumeProbe::NoMedia,
            MockTocProbe::ok(CdTocKind::Blank, "SHOULD_NOT_BE_CALLED"),
            Some(snapshot),
            None,
        );
        match backend.current_profile('F') {
            Err(ProbeError::Device { operation, message }) => {
                assert!(operation.contains("GET CONFIGURATION"), "{operation}");
                assert!(message.contains("get_configuration_failed"), "{message}");
            }
            other => panic!("缺少 profile 应返回设备错误，实际 {other:?}"),
        }
    }

    #[test]
    fn helper_backend_unavailable_reason_is_preserved() {
        let backend = HelperSptiBackend::<MockFsQuery, MockTocProbe>::with_parts(
            RealFsBackend::with_query(MockFsQuery::new(VolumeProbe::NoMedia)),
            MockTocProbe::ok(CdTocKind::Blank, "SHOULD_NOT_BE_CALLED"),
            None,
            Some("[HELPER_EXE_NOT_FOUND] 未找到 blushift-drive-helper.exe".to_string()),
        );
        assert!(backend.snapshot().is_none());
        assert_eq!(
            backend.unavailable_reason(),
            Some("[HELPER_EXE_NOT_FOUND] 未找到 blushift-drive-helper.exe")
        );
        assert!(matches!(
            backend.current_profile('F'),
            Err(ProbeError::NotAvailable(reason)) if reason.contains("HELPER_EXE_NOT_FOUND")
        ));
    }

    #[test]
    fn helper_backend_types_are_send_sync_and_constructible() {
        // 生产泛型实例只构造、不访问设备（真实设备访问只在分类层调用时发生）。
        assert_send_sync::<HelperSptiBackend<Win32FsVolumeQuery, Win32TocProbe>>();
        assert_send_sync::<HelperSptiBackend<MockFsQuery, MockTocProbe>>();
    }

    // ─── READ TOC 标准数据 → 判型结论（纯函数）────────────────────────────────

    /// 构造标准 TOC 数据（测试用；`adr=1`，control bit2 = 数据轨）。
    fn toc_data(
        entries: Vec<(u8, bool)>,
        leadout_lba: Option<u32>,
    ) -> crate::cd::probe_win32::StandardTocData {
        use crate::cd::probe_win32::{StandardTocData, StandardTocEntry};
        let entries: Vec<StandardTocEntry> = entries
            .into_iter()
            .enumerate()
            .map(|(index, (track_number, is_data))| StandardTocEntry {
                track_number,
                adr: 1,
                control: if is_data { 0x04 } else { 0x00 },
                is_data,
                lba: index as u32 * 1000,
            })
            .collect();
        let last_track = entries.len() as u8;
        StandardTocData {
            first_track: 1,
            last_track,
            entries,
            leadout_lba,
        }
    }

    #[test]
    fn toc_probe_from_standard_maps_audio_data_and_blank() {
        let audio = toc_probe_from_standard(
            &toc_data(vec![(1, false), (2, false)], Some(9000)),
            "READ_TOC_EX(Format 0)",
        );
        assert_eq!(audio.kind, CdTocKind::AudioOnly);
        assert_eq!(audio.source, "READ_TOC_EX(Format 0)");
        assert!(toc_is_audio_cd(&audio), "全音频轨必须为 Audio CD");

        let mixed = toc_probe_from_standard(
            &toc_data(vec![(1, false), (2, true)], Some(9000)),
            "传统 READ_TOC",
        );
        assert_eq!(
            mixed.kind,
            CdTocKind::WithDataTracks {
                audio_tracks: 1,
                data_tracks: 1,
            }
        );
        assert!(!toc_is_audio_cd(&mixed), "mixed-mode CD 不是纯 Audio CD");

        let data_only = toc_probe_from_standard(&toc_data(vec![(1, true)], Some(9000)), "Full TOC");
        assert_eq!(
            data_only.kind,
            CdTocKind::WithDataTracks {
                audio_tracks: 0,
                data_tracks: 1,
            }
        );
        assert!(!toc_is_audio_cd(&data_only), "纯数据 CD 不得判成 Audio CD");

        let blank = toc_probe_from_standard(&toc_data(vec![], None), "SessionInfo");
        assert_eq!(blank.kind, CdTocKind::Blank);
        assert!(!toc_is_audio_cd(&blank), "空白介质不得判成 Audio CD");
    }
}
