//! 光盘类型识别：**SPTI 判型（经提权 helper，仅用户显式探测）+ 免管理员文件系统回退**。
//!
//! ## 两条路径
//! - **SPTI 权威路径（R136 接线）**：用户显式「识别光盘」时（`disc_probe_drive` 且调用方
//!   显式允许 SPTI），命令层经提权 `blushift-drive-helper.exe` 的只读 `query_standard` 取得
//!   `GET CONFIGURATION` 当前 profile（CD/DVD/BD 家族）、`READ CAPACITY(10)` 容量、
//!   `READ DISC STRUCTURE 0x00`（BD DI，UHD 盘类型）与 UDF LVD 卷标，再交给本模块判型
//!   （[`SptiProbeSnapshot`] / [`super::fs_backend::HelperSptiBackend`]）。CD 家族另外由
//!   本进程免提权 `CDROM READ TOC` 回退链判定 Audio CD（helper `query_standard` 目前不含
//!   READ TOC，detail 会如实标注 TOC 来源）。成功时 `detection = Spti`。
//! - **文件系统回退（R51）**：helper 不可用/UAC 取消/超时/非光驱/本次调用未允许 SPTI 时，
//!   [`RealFsBackend`]（见 [`super::fs_backend`]）用 `GetVolumeInformationW` +
//!   `GetDiskFreeSpaceExW` + 结构标记 stat 判型，`detection = VolumeFallback`，detail 如实
//!   说明 SPTI 状态。**自动插盘刷新/watcher/启动/定时器路径不启用 SPTI**：不启动 UAC、
//!   不打开设备。
//!
//! 文件系统回退观测（**无需管理员权限**、只读、不读扇区数据）：
//! - `GetVolumeInformationW`：卷标 + 文件系统名（UDF/CDFS/NTFS…）；
//! - `GetDiskFreeSpaceExW`：容量（取 `lpTotalNumberOfBytes`；光驱为只读介质，空闲字节恒 0）；
//! - `std::fs::metadata`：只 stat 结构标记 `X:\BDMV\index.bdmv`、`X:\VIDEO_TS\VIDEO_TS.IFO`、
//!   `X:\AUDIO_TS`、`X:\PS3_GAME` 和 `X:\PS3_DISC.SFB`。
//! - `disc_probe_drive` 还可在已挂载卷限长校验 `SYSTEM.CNF` 和对应启动文件头。
//!
//! 判型顺序（[`classify_volume`]，**结构标记优先于容量**）：
//! 有明确 PlayStation 游戏结构时先按数据盘处理。
//! 1. `BDMV\index.bdmv` → 蓝光家族；容量 ≥ [`UHD_MIN_SIZE_BYTES`]（55 GB，介于 BD-50 与
//!    UHD-66 之间）→ [`DiscKind::UhdBluRay`]，否则 [`DiscKind::BluRay`]；
//! 2. `VIDEO_TS\VIDEO_TS.IFO` → [`DiscKind::Dvd`]（即使容量很大也不升蓝光）；
//! 3. 仅 `AUDIO_TS` → 数据盘（DVD-Audio 伴随目录；**Audio CD 没有文件系统**，不会命中目录标记）；
//! 4. 无结构标记：容量 ≥ [`BLURAY_MIN_SIZE_BYTES`] → BluRay（**不升 UHD**，避免 66/100 GB
//!    BDXL 数据/刻录盘误报 UHD）；≥ [`DVD_MIN_SIZE_BYTES`] → Dvd；更小的可挂载卷 → Data；
//! 5. 无容量时用卷标词边界标记（`UHD`/`BLURAY`/`BDROM`/`DVD`，宽泛子串不作判据）；
//! 6. 文件系统不可读（Windows 未挂载）：CD 容量区间或卷标 `AUDIO CD`/`CD-DA` → Audio CD
//!    **候选**；否则 Unknown + detail（可能是 Audio CD 或未挂载 UDF 的蓝光/UHD，需更可靠判定）。
//!
//! ## SPTI 判型细节（helper 只读查询 + 免提权 TOC）
//! [`DiscProbeBackend`] 仍是权威路径：`GET CONFIGURATION` 的 MMC profile 决定 CD/DVD/BD 家族，
//! UHD 与 BD 共用 `BD-ROM (0x0040)` profile，因此 UHD 走两条证据（见下）。实现要点：
//! 1. 提权 helper（`blushift-drive-helper.exe`，SPTI `IOCTL_SCSI_PASS_THROUGH_DIRECT`，
//!    IOCTL 值 **`0x0004_D014`**）执行 `query_standard`：
//!    - `INQUIRY (0x12)` 拿厂商/型号/固件（同时做「是光驱」门禁）；
//!    - `GET CONFIGURATION (0x46)` 取 `Current Profile`（空托盘 `0x0000`）；
//!    - `READ CAPACITY(10) (0x25)` 取原始容量（UDF 未挂载时的 UHD 容量证据）；
//!    - `READ DISC STRUCTURE 0x00`（BD DI）取盘类型/层数（**Disc Type=9 = BD-ROM UHD**，
//!      真机校准，可作为 UHD 的权威证据）；
//!    - `READ(10)` 读 UDF VDS（LBA 32×16）取卷标（只读 16 个扇区，不读正片数据）。
//! 2. CD 家族另需 `READ TOC`（MMC 0x43 / `IOCTL_CDROM_READ_TOC_EX` Format 0）：TOC 描述符
//!    byte1 高 4 位 `Control`，**`(control & 0x04) == 0` 即音频轨**（bit 2 = data track）；
//!    CD-DA 判定 = 有轨道且**全部轨道** `(control & 0x04) == 0`；Enhanced CD（含数据轨）不是
//!    纯 CD-DA。**helper `query_standard` 当前不包含 READ TOC**，因此 TOC 由主进程免提权
//!    `CDROM` IOCTL 回退链读取（`detection` 仍为 SPTI，因为 CD 家族 profile 来自提权 SPTI；
//!    detail 会如实标注 TOC 的实际来源）。
//! 3. 失败（无介质/权限/非 SCSI 设备/UAC 取消/超时）→ [`ProbeError`]，由调用方回退文件系统/
//!    卷标/容量；**绝不伪造 profile/TOC**。
//! 4. **查询顺序（R19 审查 Major 修正）**：先发 GET CONFIGURATION（只读配置、不碰文件系统）；
//!    `profile == 0x0000` 直接判 Unknown（无介质）**不查卷标**（空托盘上查文件系统会起转/弹窗）；
//!    Audio CD **不查卷标**（无文件系统，同样会阻塞）。
//!
//! ## UHD 判定（R19 审查 Major 修正；R136 增补 BD DI 证据）
//! UHD BD 与 BD 共用 `BD-ROM (0x0040)` profile 与 UDF/BDMV 结构，**结构无法区分 UHD**：
//! 1. helper BD DI 的 Disc Type 代码 **9 = BD-ROM UHD**（真机校准）→ 直接判 UHD；
//! 2. 否则容量启发式（UHD 66/100 GB，普通 BD ≤ 50 GB，阈值 55 GB；容量来自 helper
//!    `READ CAPACITY` 或文件系统卷容量）；
//! 最终仍应以 libbluray/`disc_info` 的 UHD 标志或 MakeMKV 输出为准（M0 未决）。
//! **BD-R/BD-RE（含 100 GB BDXL 可录盘）不参与 UHD 细化**（BDXL 只是大容量刻录盘，不是 UHD）。

use super::drives;
use super::fs_backend::RealFsBackend;
use super::{DetectionSource, DiscInfo, DiscKind};
use crate::cd::probe_win32::MediaHint;

/// GET CONFIGURATION 当前的 MMC profile（MMC-5/6/7；光驱窗口实测再校正）。
///
/// 只列识别需要的常用值；`0x0002`（可移动盘）等逻辑单元 profile 不参与介质判定。
pub mod profiles {
    /// 无介质/空托盘（GET CONFIGURATION 的 Current Profile 返回 `0x0000`）。
    ///
    /// 不是真正的盘片 profile，但必须单独识别：旧实现把它当「未知 profile」→ 回退卷标查询，
    /// 会在空托盘上触发文件系统 I/O/起转。
    pub const NO_CURRENT_PROFILE: u16 = 0x0000;

    // CD 家族（注意：**CD-ROM profile 不区分 CD-DA 与数据 CD**，需 READ TOC 判定）。
    /// CD-ROM。
    pub const CD_ROM: u16 = 0x0008;
    /// CD-R。
    pub const CD_R: u16 = 0x0009;
    /// CD-RW。
    pub const CD_RW: u16 = 0x000A;

    // DVD 家族。
    /// DVD-ROM。
    pub const DVD_ROM: u16 = 0x0010;
    /// DVD-R（sequential）。
    pub const DVD_R: u16 = 0x0011;
    /// DVD-RAM。
    pub const DVD_RAM: u16 = 0x0012;
    /// DVD-RW（restricted overwrite）。
    pub const DVD_RW_RO: u16 = 0x0013;
    /// DVD-RW（sequential）。
    pub const DVD_RW_SEQ: u16 = 0x0014;
    /// DVD-R dual layer（sequential）。
    pub const DVD_R_DL_SEQ: u16 = 0x0015;
    /// DVD-R dual layer（jump）。
    pub const DVD_R_DL_JUMP: u16 = 0x0016;
    /// DVD-RW dual layer（MMC profile `0x0017`）。
    pub const DVD_RW_DL: u16 = 0x0017;
    /// DVD+RW。
    pub const DVD_PLUS_RW: u16 = 0x001A;
    /// DVD+R。
    pub const DVD_PLUS_R: u16 = 0x001B;
    /// DVD+RW dual layer（MMC profile `0x002A`）。
    pub const DVD_PLUS_RW_DL: u16 = 0x002A;
    /// DVD+R dual layer。
    pub const DVD_PLUS_R_DL: u16 = 0x002B;

    // 蓝光家族。
    /// BD-ROM（零售蓝光/UHD 蓝光共用该 profile）。
    pub const BD_ROM: u16 = 0x0040;
    /// BD-R（SRM）。
    pub const BD_R_SRM: u16 = 0x0041;
    /// BD-R（RRM）。
    pub const BD_R_RRM: u16 = 0x0042;
    /// BD-RE。
    pub const BD_RE: u16 = 0x0043;

    /// 把所有已知 profile 编号列出来（诊断页/单测覆盖用；含特殊值 `NO_CURRENT_PROFILE`）。
    pub const ALL: &[u16] = &[
        NO_CURRENT_PROFILE,
        CD_ROM,
        CD_R,
        CD_RW,
        DVD_ROM,
        DVD_R,
        DVD_RAM,
        DVD_RW_RO,
        DVD_RW_SEQ,
        DVD_R_DL_SEQ,
        DVD_R_DL_JUMP,
        DVD_RW_DL,
        DVD_PLUS_RW,
        DVD_PLUS_R,
        DVD_PLUS_RW_DL,
        DVD_PLUS_R_DL,
        BD_ROM,
        BD_R_SRM,
        BD_R_RRM,
        BD_RE,
    ];
}

/// GET CONFIGURATION profile 的介质家族归类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileFamily {
    /// 无介质/空托盘（profile `0x0000`；不查询卷标/容量）。
    NoMedia,
    /// CD 家族（CD-DA/数据 CD 需进一步 READ TOC 判定）。
    Cd,
    /// DVD 家族（含可录制 DVD）。
    Dvd,
    /// 蓝光家族（BD-ROM/BD-R/BD-RE；UHD 需容量或上层标志进一步判定）。
    BluRay,
    /// 未收录的 profile（诊断保留原始值）。
    Unknown(u16),
}

impl ProfileFamily {
    /// 该家族最保守的基础类型（CD → [`DiscKind::Data`]，音频判定必须走 TOC）。
    pub fn base_kind(self) -> DiscKind {
        match self {
            Self::NoMedia => DiscKind::Unknown,
            Self::Cd => DiscKind::Data,
            Self::Dvd => DiscKind::Dvd,
            Self::BluRay => DiscKind::BluRay,
            Self::Unknown(_) => DiscKind::Unknown,
        }
    }
}

/// profile 编号 → 介质家族（纯函数）。
pub fn family_from_profile(profile: u16) -> ProfileFamily {
    use profiles::*;
    match profile {
        NO_CURRENT_PROFILE => ProfileFamily::NoMedia,
        CD_ROM | CD_R | CD_RW => ProfileFamily::Cd,
        DVD_ROM | DVD_R | DVD_RAM | DVD_RW_RO | DVD_RW_SEQ | DVD_R_DL_SEQ | DVD_R_DL_JUMP
        | DVD_RW_DL | DVD_PLUS_RW | DVD_PLUS_R | DVD_PLUS_RW_DL | DVD_PLUS_R_DL => {
            ProfileFamily::Dvd
        }
        BD_ROM | BD_R_SRM | BD_R_RRM | BD_RE => ProfileFamily::BluRay,
        other => ProfileFamily::Unknown(other),
    }
}

/// 容量启发式阈值（十进制字节，近似规格容量）。
/// UHD BD 66/100 GB；普通 BD 25/50 GB；DVD 4.7/8.5 GB（双层）。
///
/// UHD 阈值取 **55 GB**：介于 BD-50（≈50e9 B）与 UHD-66（≈66e9 B）之间，
/// 对 `GetDiskFreeSpaceExW` 的卷空间四舍五入留余量（36/66/100 GB 均能正确落档）。
pub const UHD_MIN_SIZE_BYTES: u64 = 55_000_000_000;
/// 蓝光最小容量（DVD 双层 8.5 GB 之上）。
pub const BLURAY_MIN_SIZE_BYTES: u64 = 9_000_000_000;
/// DVD 启发式下限（再小的盘无法仅凭容量与 CD 数据盘区分）。
pub const DVD_MIN_SIZE_BYTES: u64 = 1_500_000_000;

/// Audio CD 容量区间下限（文件系统不可读时的 Audio CD 候选启发式；约 74 分钟 ≈ 650 MB）。
pub const AUDIO_CD_MIN_SIZE_BYTES: u64 = 600_000_000;
/// Audio CD 容量区间上限（约 99 分钟 ≈ 900 MB；超过则更像 DVD/蓝光小盘，不作 CD 候选）。
pub const AUDIO_CD_MAX_SIZE_BYTES: u64 = 950_000_000;

/// 把 **BD-ROM / BDMV 结构**按容量细化为 BD / UHD BD（UHD 与 BD 共享结构，只能靠容量启发式）。
///
/// **只对已确认的蓝光家族（BDMV 结构或 BD-ROM profile）调用**：BD-R/BD-RE（含 100 GB BDXL
/// 可录盘）不得据此升级 UHD，否则会把 BDXL 刻录盘误报为 UHD（R19 审查 Major 修正）。
pub fn refine_bluray(kind: DiscKind, size_bytes: Option<u64>) -> DiscKind {
    if kind != DiscKind::BluRay {
        return kind;
    }
    match size_bytes {
        Some(size) if size >= UHD_MIN_SIZE_BYTES => DiscKind::UhdBluRay,
        _ => DiscKind::BluRay,
    }
}

/// 卷标/容量启发式（**仅容量/卷标可用、没有结构标记时**的兜底；可能误判，必须带提示）。
///
/// 规则顺序（R19 审查 Major 修正；容量优先于卷标）：
/// 1. 容量可用（`Some(n)` 且 `n > 0`）时**只信容量**：≥ [`UHD_MIN_SIZE_BYTES`] → UHD BD；
///    ≥ [`BLURAY_MIN_SIZE_BYTES`] → BD；≥ [`DVD_MIN_SIZE_BYTES`] → DVD；
///    更小（CD 尺寸）→ [`DiscKind::Unknown`]（容量无法区分 CD-DA/数据 CD）。
///    容量不会因卷标含 `"BLU"`/`"CD"` 等宽泛子串而被降级成 `Data`；
/// 2. 容量不可用（`None`/0）时才看卷标**词边界标记**：`UHD` → UHD BD；
///    `BLURAY`/`BLU-RAY`/`BDROM`/`BD-ROM` → BD；`DVD` → DVD；
/// 3. 宽泛子串（`BLU`、`BLUE`、`CD`）一律不作为判据：真实盘标如 `ACDC_LIVE`（45 GB 蓝光）
///    会被 `CD` 误判成数据盘、`BLUE_PLANET`/`PERFECT_BLUE`（DVD/CD）会被 `BLU` 误判成蓝光；
/// 4. 其它 → [`DiscKind::Unknown`]（**不猜测**）。
pub fn classify_fallback(label: &str, size_bytes: Option<u64>) -> DiscKind {
    // 1) 容量权威（卷标在 asInvoker 回退路径里最不可靠）。
    if let Some(size) = size_bytes.filter(|size| *size > 0) {
        if size >= UHD_MIN_SIZE_BYTES {
            return DiscKind::UhdBluRay;
        }
        if size >= BLURAY_MIN_SIZE_BYTES {
            return DiscKind::BluRay;
        }
        if size >= DVD_MIN_SIZE_BYTES {
            return DiscKind::Dvd;
        }
        return DiscKind::Unknown;
    }

    // 2) 无容量信号时才用卷标的精确标记（词边界，不用宽泛子串）。
    let tokens = tokenize_label(label);
    if tokens.iter().any(|token| token.as_str() == "UHD") {
        return DiscKind::UhdBluRay;
    }
    if contains_token_phrase(&tokens, &["BLURAY"])
        || contains_token_phrase(&tokens, &["BLU", "RAY"])
        || contains_token_phrase(&tokens, &["BDROM"])
        || contains_token_phrase(&tokens, &["BD", "ROM"])
    {
        return DiscKind::BluRay;
    }
    if tokens.iter().any(|token| token.as_str() == "DVD") {
        return DiscKind::Dvd;
    }
    DiscKind::Unknown
}

/// 卷标按非字母数字切词并大写（`"BLU-RAY DISC"` → `["BLU", "RAY", "DISC"]`）。
fn tokenize_label(label: &str) -> Vec<String> {
    label
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_ascii_uppercase())
        .collect()
}

/// `phrase` 是否作为**连续词序列**出现在 `tokens` 中（词边界匹配）。
fn contains_token_phrase(tokens: &[String], phrase: &[&str]) -> bool {
    if phrase.is_empty() || tokens.len() < phrase.len() {
        return false;
    }
    tokens.windows(phrase.len()).any(|window| {
        window
            .iter()
            .zip(phrase.iter())
            .all(|(token, expected)| token.as_str() == *expected)
    })
}

/// 根目录中可确认 PS3 游戏盘的结构标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ps3Marker {
    GameDirectory,
    DiscSfb,
}

impl Ps3Marker {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::GameDirectory => "PS3_GAME/",
            Self::DiscSfb => "PS3_DISC.SFB",
        }
    }
}

/// 已核实的游戏盘结构。PS3 的具体标记只供 Headless 和诊断使用，JSON 只传平台名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PlayStation {
    Ps1,
    Ps2,
    Ps3(#[serde(skip)] Ps3Marker),
}

/// 文件系统结构标记（见 [`super::fs_backend`]）。
///
/// 这些标记是免管理员识别里**最可靠**的信号（文件系统可读时才可能为真）：
/// - `BDMV\index.bdmv` → 蓝光/UHD 蓝光；
/// - `VIDEO_TS\VIDEO_TS.IFO` → DVD-Video；
/// - `AUDIO_TS` → DVD-Audio 伴随目录（**不是** Audio CD；Audio CD 无文件系统）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StructureMarkers {
    /// `X:\BDMV\index.bdmv` 存在（蓝光/UHD 蓝光索引文件）。
    pub has_bdmv_index: bool,
    /// `X:\VIDEO_TS\VIDEO_TS.IFO` 存在（DVD-Video 导航文件）。
    pub has_video_ts_ifo: bool,
    /// `X:\AUDIO_TS` 目录存在（DVD-Audio 伴随目录）。
    pub has_audio_ts: bool,
    pub(crate) play_station: Option<PlayStation>,
}

impl StructureMarkers {
    /// 显式构造（单测/诊断用）。
    pub fn new(has_bdmv_index: bool, has_video_ts_ifo: bool, has_audio_ts: bool) -> Self {
        Self {
            has_bdmv_index,
            has_video_ts_ifo,
            has_audio_ts,
            play_station: None,
        }
    }

    /// 仅 BDMV 结构（蓝光/UHD）。
    pub fn bdmv() -> Self {
        Self::new(true, false, false)
    }

    /// 仅 VIDEO_TS 结构（DVD-Video）。
    pub fn video_ts() -> Self {
        Self::new(false, true, false)
    }

    /// 是否有任何结构标记。
    pub fn any(self) -> bool {
        self.has_bdmv_index
            || self.has_video_ts_ifo
            || self.has_audio_ts
            || self.play_station.is_some()
    }
}

/// 卷/文件系统提示（文件系统回退路径用）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VolumeHint {
    /// 卷标（无文件系统/Audio CD 时为空串）。
    pub label: String,
    /// 卷容量（字节；无法获取为 `None`）。来自 `GetDiskFreeSpaceExW` 的
    /// `lpTotalNumberOfBytes`——光驱为只读介质，空闲字节恒为 0，不能用空闲空间判容量。
    pub size_bytes: Option<u64>,
    /// `GetVolumeInformationW` 返回的文件系统名（如 `UDF`/`CDFS`/`NTFS`）；无法获取为 `None`。
    pub file_system: Option<String>,
    /// 结构标记（仅文件系统可读时查询）。
    pub markers: StructureMarkers,
    /// R78：免提权 TOC/GET CONFIGURATION 回退链得到的介质类型提示
    /// （仅在 Windows 未挂载文件系统时有意义；`None` = 未探测/无法判定）。
    pub media_hint: Option<MediaHint>,
}

impl VolumeHint {
    /// 最小构造（卷标 + 容量）。
    pub fn new(label: impl Into<String>, size_bytes: Option<u64>) -> Self {
        Self {
            label: label.into(),
            size_bytes,
            file_system: None,
            markers: StructureMarkers::default(),
            media_hint: None,
        }
    }

    /// 附加免提权介质类型提示（R78：空白 CD-RW / Audio CD / 视频盘区分）。
    pub fn with_media_hint(mut self, hint: MediaHint) -> Self {
        self.media_hint = Some(hint);
        self
    }

    /// 附加文件系统名（空白串归一化为 `None`）。
    pub fn with_file_system(mut self, file_system: impl Into<String>) -> Self {
        let file_system = file_system.into();
        self.file_system = (!file_system.trim().is_empty()).then_some(file_system);
        self
    }

    /// 附加结构标记。
    pub fn with_markers(mut self, markers: StructureMarkers) -> Self {
        self.markers = markers;
        self
    }

    /// 标记为「含 BDMV 结构」。
    pub fn with_bdmv_index(mut self) -> Self {
        self.markers.has_bdmv_index = true;
        self
    }

    /// 标记为「含 VIDEO_TS 结构」。
    pub fn with_video_ts_ifo(mut self) -> Self {
        self.markers.has_video_ts_ifo = true;
        self
    }

    /// 是否有任何可用信号（卷标/容量/文件系统/结构标记）。
    pub fn has_signal(&self) -> bool {
        !self.label.trim().is_empty()
            || self.size_bytes.is_some_and(|size| size > 0)
            || self.file_system.is_some()
            || self.markers.any()
    }
}

/// 文件系统回退的**观测结果**（由 [`super::fs_backend`] 产生，分类决策在本模块）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeProbe {
    /// 文件系统可读：卷标/文件系统名/容量/结构标记均尽力获取。
    Readable(VolumeHint),
    /// 光驱有介质，但 Windows 未挂载可识别文件系统（Audio CD、未挂载 UDF 的蓝光/UHD）。
    /// 携带尽力获取的卷标/容量（通常为空）；只能作 Audio CD 启发式候选。
    NoFilesystem(VolumeHint),
    /// 无介质（空托盘/设备未就绪）。
    NoMedia,
    /// 查询失败（拒绝访问、非光驱盘符、无 Win32 等）。
    Failed(ProbeError),
}

impl VolumeProbe {
    /// 尽力获取的卷标/容量（`Readable`/`NoFilesystem` 才可能有）。
    pub fn hint(&self) -> Option<&VolumeHint> {
        match self {
            Self::Readable(hint) | Self::NoFilesystem(hint) => Some(hint),
            Self::NoMedia | Self::Failed(_) => None,
        }
    }

    /// 仅在文件系统可读时返回卷信息（SPTI profile 路径补 label/size 用）。
    pub fn readable_hint(&self) -> Option<&VolumeHint> {
        match self {
            Self::Readable(hint) => Some(hint),
            _ => None,
        }
    }
}

/// 设备探测错误（SPTI/文件系统回退；**失败必须降级，不得阻塞播放**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// 本任务未实现的入口（`PendingSptiBackend` 占位用）。
    Unsupported(&'static str),
    /// 提权 helper/SPTI 入口不可用（不是设备错误：分类层据此自动走文件系统回退）。
    ///
    /// R136：改为携带**动态原因**（helper 未运行/UAC 取消/超时/非光驱/本次调用未启用
    /// SPTI），让回退 detail 如实说明「为什么走文件系统回退」，不再固定文案
    /// 「当前 asInvoker 未接线」（该文案在 helper 接线后已不成立）。
    NotAvailable(String),
    /// 设备命令失败（无介质/权限/传输错误/非 SCSI 设备/非光驱盘符）。
    Device {
        operation: &'static str,
        message: String,
    },
    /// 盘符非法。
    InvalidDrive(char),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(message) => write!(formatter, "未实现: {message}"),
            Self::NotAvailable(message) => write!(formatter, "{message}"),
            Self::Device { operation, message } => write!(formatter, "{operation} 失败: {message}"),
            Self::InvalidDrive(letter) => write!(formatter, "非法盘符: {letter}"),
        }
    }
}

impl std::error::Error for ProbeError {}

/// 提权 helper `query_standard` 提供给判型层的**只读快照**（纯数据；不访问设备）。
///
/// 字段来自 helper 的只读 SCSI/MMC 查询：`GET CONFIGURATION` profile、`READ CAPACITY(10)`
/// 容量、`READ DISC STRUCTURE 0x00` 盘类型、`READ(10)` UDF VDS 卷标。命令层负责把
/// `StandardScsiInfo` 映射成本结构（避免判型层依赖 helper 协议 DTO），单测直接构造。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SptiProbeSnapshot {
    /// `GET CONFIGURATION` 当前 profile（`0x0000` = 空托盘；`None` = helper 未返回）。
    pub profile: Option<u16>,
    /// profile 名称（如 `BD-ROM`；诊断/日志用）。
    pub profile_name: Option<String>,
    /// `READ CAPACITY(10)` 计算容量 `(last_lba + 1) * block_length`。
    pub capacity_bytes: Option<u64>,
    /// UDF LVD 卷标（helper `READ(10)` LBA 32×16；文件系统未挂载时的卷标证据）。
    pub volume_label: Option<String>,
    /// BD DI 人类可读盘类型（如 `BD-ROM UHD`；诊断用）。
    pub disc_type: Option<String>,
    /// BD DI Disc Type 代码（`Data[16] & 0x0F`；**9 = BD-ROM UHD**，真机校准）。
    pub disc_type_code: Option<u8>,
    /// INQUIRY 展示名（厂商/型号/固件；detail/日志用）。
    pub inquiry_display: Option<String>,
    /// helper 进程 id（诊断用；不是安全凭据）。
    pub helper_pid: Option<u32>,
    /// helper 查询的降级 notes（最多截取前几条；诊断用）。
    pub diagnostics: Vec<String>,
}

impl SptiProbeSnapshot {
    /// helper BD DI 是否报告 UHD 盘（Disc Type=9 或名称含 `UHD`）。
    pub fn reports_uhd_bluray(&self) -> bool {
        self.disc_type_code == Some(9)
            || self
                .disc_type
                .as_deref()
                .is_some_and(|name| name.to_ascii_uppercase().contains("UHD"))
    }
}

/// SPTI 辅助的盘片元数据（文件系统不可读时补齐卷标/容量；**来源必须如实标注**）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaMetadata {
    /// 卷标（helper UDF LVD；可能为空）。
    pub label: Option<String>,
    /// 容量字节（helper `READ CAPACITY(10)`）。
    pub size_bytes: Option<u64>,
    /// BD DI 人类可读盘类型（诊断用）。
    pub disc_type: Option<String>,
    /// BD DI Disc Type 代码（9 = BD-ROM UHD）。
    pub disc_type_code: Option<u8>,
    /// 来源说明（detail 展示；如「提权 helper query_standard …」）。
    pub source: String,
}

impl MediaMetadata {
    /// 是否报告 UHD 盘（BD DI Disc Type=9 或名称含 `UHD`）。
    pub fn reports_uhd_bluray(&self) -> bool {
        self.disc_type_code == Some(9)
            || self
                .disc_type
                .as_deref()
                .is_some_and(|name| name.to_ascii_uppercase().contains("UHD"))
    }

    /// 是否有任何可用字段（卷标/容量/盘类型）。
    pub fn has_signal(&self) -> bool {
        self.label
            .as_deref()
            .is_some_and(|label| !label.trim().is_empty())
            || self.size_bytes.is_some_and(|bytes| bytes > 0)
            || self.disc_type.is_some()
            || self.disc_type_code.is_some()
    }
}

/// `READ TOC` 的介质判型结论（只有 CD 家族需要）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CdTocKind {
    /// 有轨道且**全部为音频轨** → 纯 CD-DA。
    AudioOnly,
    /// 含数据轨（纯数据 CD 或 Enhanced CD/CD-Extra）。
    WithDataTracks {
        /// 音频轨数量。
        audio_tracks: usize,
        /// 数据轨数量。
        data_tracks: usize,
    },
    /// TOC 没有任何轨道 → 空白可写介质/未写入音频（不是 Audio CD）。
    Blank,
}

impl CdTocKind {
    /// 由音频轨/数据轨数量构造判型结论（纯函数；0 轨 = 空白）。
    pub fn from_track_counts(audio_tracks: usize, data_tracks: usize) -> Self {
        if audio_tracks == 0 && data_tracks == 0 {
            Self::Blank
        } else if data_tracks == 0 {
            Self::AudioOnly
        } else {
            Self::WithDataTracks {
                audio_tracks,
                data_tracks,
            }
        }
    }

    /// 是否纯音频 CD（全部轨道 `(control & 0x04) == 0`）。
    pub fn is_audio_only(self) -> bool {
        matches!(self, Self::AudioOnly)
    }

    /// 中文摘要（detail 展示）。
    pub fn summary_zh(self) -> String {
        match self {
            Self::AudioOnly => "全音频轨".to_string(),
            Self::WithDataTracks {
                audio_tracks,
                data_tracks,
            } => format!("音频 {audio_tracks} 轨 / 数据 {data_tracks} 轨"),
            Self::Blank => "无任何轨道（空白可写介质）".to_string(),
        }
    }
}

/// 一次成功的 `READ TOC` 判型（含**实际读取来源**，detail 不得省略）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdTocProbe {
    /// 判型结论。
    pub kind: CdTocKind,
    /// 实际读取来源（如 `READ_TOC_EX(Format 0)` / `SCSI READ TOC(0x43) 回退`）。
    pub source: String,
}

impl CdTocProbe {
    /// 构造（来源必须非空；调用方负责选择真实来源标签）。
    pub fn new(kind: CdTocKind, source: impl Into<String>) -> Self {
        Self {
            kind,
            source: source.into(),
        }
    }
}

/// READ TOC 只读探测源（生产 = 免提权 `CDROM` IOCTL 回退链；单测 = Mock，不打开设备）。
///
/// helper `query_standard` 不含 READ TOC（协议未暴露该命令），因此 CD 家族的
/// Audio CD/数据 CD/空白介质判定由主进程以既有 `cd::probe_win32` 回退链完成。
pub trait TocProbe: Send + Sync {
    /// 读取一次标准 TOC 并给出判型结论（只读；不读扇区数据）。
    fn read_toc(&self, drive_letter: char) -> Result<CdTocProbe, ProbeError>;
}

/// 光盘探测后端：SPTI 实现见模块文档；R51 起文件系统回退用 [`RealFsBackend`]。
pub trait DiscProbeBackend: Send + Sync {
    /// `GET CONFIGURATION (0x46)` 读当前 profile（MMC profile 编号；空托盘返回 `0x0000`）。
    fn current_profile(&self, drive_letter: char) -> Result<u16, ProbeError>;

    /// `READ TOC (0x43)` 判断是否纯音频 CD（全部轨道 `(control & 0x04) == 0`）。
    fn is_audio_cd(&self, drive_letter: char) -> Result<bool, ProbeError>;

    /// 卷标/容量/文件系统/结构标记（SPTI 不可用时的只读回退）。
    ///
    /// 返回 [`VolumeProbe`] 以区分「可读」「有介质但无文件系统」「无介质」「查询失败」，
    /// 不再用 `None` 把不同原因混成一个未知。
    fn volume_hint(&self, drive_letter: char) -> VolumeProbe;

    /// `READ TOC` 判型（可选增强）。默认 `Ok(None)` = 该后端不提供 TOC，由
    /// [`Self::is_audio_cd`] 走旧布尔路径。
    fn read_toc(&self, _drive_letter: char) -> Result<Option<CdTocProbe>, ProbeError> {
        Ok(None)
    }

    /// SPTI 辅助的盘片元数据（`READ CAPACITY`/UDF/BD DI；文件系统不可读时补 label/size）。
    ///
    /// 默认 `None` = 该后端不提供补充元数据（文件系统回退后端即如此）。
    fn media_metadata(&self, _drive_letter: char) -> Option<MediaMetadata> {
        None
    }
}

/// 零设备访问占位后端（历史/测试用）：所有设备操作返回 `Unsupported`。
///
/// [`classify_drive`] 使用 [`RealFsBackend`]；生产 SPTI 路径用
/// [`super::fs_backend::HelperSptiBackend`]。本类型保留以验证「后端不实现 SPTI 时分类层
/// 安全降级、不猜测」的行为。
pub struct PendingSptiBackend;

impl DiscProbeBackend for PendingSptiBackend {
    fn current_profile(&self, _drive_letter: char) -> Result<u16, ProbeError> {
        Err(ProbeError::Unsupported(
            "SPTI GET CONFIGURATION 属 M1 光驱窗口（需管理员权限评估），本任务不执行",
        ))
    }

    fn is_audio_cd(&self, _drive_letter: char) -> Result<bool, ProbeError> {
        Err(ProbeError::Unsupported("SPTI READ TOC 属 M1 光驱窗口"))
    }

    fn volume_hint(&self, _drive_letter: char) -> VolumeProbe {
        VolumeProbe::Failed(ProbeError::Unsupported("卷标/容量查询在此占位后端中未启用"))
    }
}

/// 识别单个盘符（**文件系统回退入口；不启动提权 helper/UAC**）。
///
/// 生产命令 `disc_probe_drive` 的显式 SPTI 路径使用
/// [`super::fs_backend::HelperSptiBackend`]（helper `query_standard` + 本模块判型）；
/// 本函数只保留 R51 免管理员文件系统语义：卷标/容量/文件系统 + BDMV/VIDEO_TS/AUDIO_TS
/// 结构标记，并允许在调用方持有 `LeaseKind::Probe` 租约时做免提权 TOC 介质提示。
/// 空托盘/无介质返回 `Unknown` + 明确 detail（不猜测具体类型）。
///
/// 安全：不读扇区数据、不打开 SCSI、不运行外部程序、不弹 UAC。
pub fn classify_drive(letter: char) -> DiscInfo {
    classify_with_backend(&RealFsBackend::default(), letter)
}

/// 用给定后端识别盘符（测试注入 Mock；生产用
/// [`super::fs_backend::HelperSptiBackend`]（显式 SPTI）或 [`RealFsBackend`]（回退））。
///
/// 优先级（R19 审查 Major 修正后的调用顺序）：
/// 1. `GET CONFIGURATION` 当前 profile（**只读配置，先于任何文件系统查询**）；
/// 2. `profile == 0x0000` → `Unknown`（无介质），**不查询卷标/容量**；
/// 3. CD 家族先问后端 `read_toc`（能区分 Audio CD / 数据 CD / 空白可写介质）；
///    后端不提供 TOC 时退回 `is_audio_cd` 布尔路径（Audio CD **不查询卷标**；TOC 失败时结果
///    只能是 CD 家族或 `Unknown`，不得用通用卷标启发式把已确认的 CD 判成 BD/DVD）；
/// 4. DVD/BD（及未知 profile）才查卷标/容量补 label/size；UHD 只对 BD-ROM 用 BD DI 盘类型
///    （Disc Type=9）或容量细化；
/// 5. SPTI 不可用（`NotAvailable`/`Unsupported`/设备失败）→ 文件系统回退（R51）：
///    可读卷按结构标记/容量/卷标判型；无介质/无文件系统/查询失败给出明确 detail。
pub fn classify_with_backend(backend: &dyn DiscProbeBackend, letter: char) -> DiscInfo {
    // Windows：盘符统一大写；Linux：槽位保持小写/数字，大写字母是 Windows 盘符
    // （不能折叠成小写槽位，否则 'F' 会被误当成 sr15）。
    #[cfg(target_os = "linux")]
    let letter = crate::linux_hw::normalize_slot_char(letter).unwrap_or(letter);
    #[cfg(not(target_os = "linux"))]
    let letter = letter.to_ascii_uppercase();
    if drives::drive_root(letter).is_none() {
        return DiscInfo::new(letter, DiscKind::Unknown)
            .with_detection(DetectionSource::Unknown)
            .with_detail(format!(
                "非法盘符: {letter:?}（光盘识别只接受光驱盘符 A-Z；本地 ISO/目录请用播放页的本地媒体入口）"
            ));
    }

    match backend.current_profile(letter) {
        // 空托盘：GET CONFIGURATION 正常返回 0x0000；直接判无介质，绝不查卷标（会起转/弹窗）。
        Ok(profiles::NO_CURRENT_PROFILE) => DiscInfo::new(letter, DiscKind::Unknown)
            .with_detection(DetectionSource::Unknown)
            .with_detail("无介质（SPTI profile 0x0000，空托盘）；未查询卷标/容量"),
        Ok(profile) => classify_from_profile(backend, letter, profile),
        Err(error) => {
            // SPTI 不可用（提权 helper 未运行/UAC 取消/超时/无权限/设备错误/本次未启用 SPTI）
            // → R51 免管理员文件系统回退；reason 由后端给出真实原因（不再固定文案）。
            let probe = backend.volume_hint(letter);
            let reason = format!("SPTI 直通不可用（{error}；已改用免管理员文件系统回退）");
            fallback_from_volume(letter, probe, &reason)
        }
    }
}

/// Headless 复用同一次识别的 PS3 标记，无需重读光盘。
pub(crate) fn classify_with_ps3_marker(
    backend: &dyn DiscProbeBackend,
    letter: char,
) -> (DiscInfo, Option<Ps3Marker>) {
    let info = classify_with_backend(backend, letter);
    let marker = match info.play_station {
        Some(PlayStation::Ps3(marker)) => Some(marker),
        _ => None,
    };
    (info, marker)
}

/// SPTI profile 路径的卷标/容量/盘片证据。
///
/// 优先可读文件系统（卷标/容量 + 结构标记）；文件系统不可读时用后端 `media_metadata`
/// （提权 helper 的 `READ CAPACITY(10)` / UDF LVD / BD DI）补齐，并保留来源证据。
struct ProfileFields {
    /// 卷标（可能为空串）。
    label: String,
    /// 容量（字节；未知 `None`）。
    size: Option<u64>,
    /// 额外证据（detail 追加；如「容量 xx GB 来自提权 helper READ CAPACITY(10)」）。
    extras: Vec<String>,
    /// 后端是否报告 BD DI Disc Type=9（UHD 权威证据；仅 BD-ROM profile 使用）。
    bd_di_uhd: bool,
    play_station: Option<PlayStation>,
}

/// 汇总 profile 路径的 label/size：文件系统可读优先，缺项用后端 SPTI 元数据补齐（纯编排）。
fn profile_fields(backend: &dyn DiscProbeBackend, letter: char) -> ProfileFields {
    let probe = backend.volume_hint(letter);
    let (mut label, mut size) = hint_fields(&probe);
    let mut extras = Vec::new();
    let mut bd_di_uhd = false;
    if let Some(metadata) = backend
        .media_metadata(letter)
        .filter(MediaMetadata::has_signal)
    {
        let mut size_from_metadata = false;
        if size.is_none() {
            if let Some(bytes) = metadata.size_bytes.filter(|bytes| *bytes > 0) {
                size = Some(bytes);
                size_from_metadata = true;
            }
        }
        if label.trim().is_empty() {
            if let Some(metadata_label) = metadata
                .label
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                label = metadata_label.to_string();
                extras.push(format!("卷标「{metadata_label}」来自{}", metadata.source));
            }
        }
        if size_from_metadata {
            extras.push(format!(
                "容量 {} 来自{}",
                format_size_gb(size.unwrap_or(0)),
                metadata.source
            ));
        }
        bd_di_uhd = metadata.reports_uhd_bluray();
    }
    ProfileFields {
        label,
        size,
        extras,
        bd_di_uhd,
        play_station: probe.hint().and_then(|hint| hint.markers.play_station),
    }
}

/// 在 detail 末尾追加 `；证据` 片段（空证据不追加）。
fn push_evidence(detail: &mut String, extras: &[String]) {
    for extra in extras {
        detail.push_str("；");
        detail.push_str(extra);
    }
}

fn classify_from_profile(backend: &dyn DiscProbeBackend, letter: char, profile: u16) -> DiscInfo {
    let profile_text = format!("profile 0x{profile:04X}（SPTI GET CONFIGURATION）");

    match family_from_profile(profile) {
        ProfileFamily::NoMedia => DiscInfo::new(letter, DiscKind::Unknown)
            .with_detection(DetectionSource::Unknown)
            .with_detail(format!("{profile_text}（无介质，空托盘）")),
        ProfileFamily::Cd => classify_cd_profile(backend, letter, &profile_text),
        ProfileFamily::Dvd => {
            let fields = profile_fields(backend, letter);
            let mut detail = profile_text;
            push_evidence(&mut detail, &fields.extras);
            if let Some(game @ (PlayStation::Ps2 | PlayStation::Ps3(_))) = fields.play_station {
                return game_disc_info(letter, fields.label, fields.size, &detail, game);
            }
            DiscInfo::new(letter, DiscKind::Dvd)
                .with_label(fields.label)
                .with_size(fields.size)
                .with_detection(DetectionSource::Spti)
                .with_detail(detail)
        }
        ProfileFamily::BluRay => {
            let fields = profile_fields(backend, letter);
            let mut detail = profile_text;
            push_evidence(&mut detail, &fields.extras);
            if let Some(game @ PlayStation::Ps3(_)) = fields.play_station {
                return game_disc_info(letter, fields.label, fields.size, &detail, game);
            }
            let read_only_bd = profile == profiles::BD_ROM;
            // 只有 BD-ROM 可能是 UHD（零售蓝光/UHD 共用 profile）；BD-R/BD-RE 即使 100 GB
            // BDXL 也只是可录盘，不细化 UHD。
            // UHD 证据优先级：BD DI Disc Type=9（权威盘类型）> 容量启发式。
            let uhd_by_bd_di = read_only_bd && fields.bd_di_uhd;
            let kind = if uhd_by_bd_di {
                DiscKind::UhdBluRay
            } else if read_only_bd {
                refine_bluray(DiscKind::BluRay, fields.size)
            } else {
                DiscKind::BluRay
            };
            if uhd_by_bd_di {
                detail.push_str(
                    "；BD DI Disc Type=9（BD-ROM UHD，helper READ DISC STRUCTURE 0x00）→ UHD 蓝光",
                );
            } else if kind == DiscKind::UhdBluRay {
                detail.push_str(&format!(
                    "；容量 {} GB ≥ 阈值，判定为 UHD（profile 与 BD 相同，属启发式）",
                    fields.size.unwrap_or(0) / 1_000_000_000
                ));
            } else if !read_only_bd && fields.size.is_some_and(|size| size >= UHD_MIN_SIZE_BYTES) {
                detail.push_str(&format!(
                    "；BDXL 可录盘容量 {} GB，按 profile 不细化 UHD",
                    fields.size.unwrap_or(0) / 1_000_000_000
                ));
            }
            DiscInfo::new(letter, kind)
                .with_label(fields.label)
                .with_size(fields.size)
                .with_detection(DetectionSource::Spti)
                .with_detail(detail)
        }
        ProfileFamily::Unknown(unknown) => {
            let probe = backend.volume_hint(letter);
            let reason = format!("未收录的 profile 0x{unknown:04X}，已回退文件系统/卷标/容量");
            fallback_from_volume(letter, probe, &reason)
        }
    }
}

/// CD 家族：优先用后端 `read_toc` 判型（Audio CD / 数据 CD / 空白可写介质）；
/// 后端不提供 TOC 时退回 `is_audio_cd` 布尔路径。
///
/// Audio CD 与 TOC 失败都**不查卷标**（无文件系统，会起转/弹窗）。
fn classify_cd_profile(
    backend: &dyn DiscProbeBackend,
    letter: char,
    profile_text: &str,
) -> DiscInfo {
    match backend.read_toc(letter) {
        Ok(Some(toc)) => classify_cd_from_toc(backend, letter, profile_text, &toc),
        Ok(None) => classify_cd_without_toc(backend, letter, profile_text),
        Err(error) => cd_toc_failure(letter, profile_text, &error),
    }
}

/// 有 TOC 结论时的 CD 判型（detail 必须注明 TOC 实际读取来源）。
fn classify_cd_from_toc(
    backend: &dyn DiscProbeBackend,
    letter: char,
    profile_text: &str,
    toc: &CdTocProbe,
) -> DiscInfo {
    match toc.kind {
        CdTocKind::AudioOnly => DiscInfo::new(letter, DiscKind::AudioCd)
            .with_detection(DetectionSource::Spti)
            .with_detail(format!(
                "{profile_text} + READ TOC 全音频轨（来源：{}）→ Audio CD",
                toc.source
            )),
        CdTocKind::WithDataTracks {
            audio_tracks,
            data_tracks,
        } => {
            let detail = format!(
                "{profile_text} + READ TOC 含数据轨（音频 {audio_tracks} 轨 / 数据 {data_tracks} 轨；\
                 来源：{}）→ 数据 CD / Enhanced CD",
                toc.source
            );
            classify_data_cd(backend, letter, detail)
        }
        CdTocKind::Blank => DiscInfo::new(letter, DiscKind::BlankMedia)
            .with_detection(DetectionSource::Spti)
            .with_detail(format!(
                "{profile_text} + READ TOC 无任何轨道（来源：{}）→ 空白可写介质/未写入音频\
                 （不是 Audio CD）",
                toc.source
            )),
    }
}

/// 后端不提供 TOC 时的旧布尔路径（`is_audio_cd`；保持既有 detail 语义）。
fn classify_cd_without_toc(
    backend: &dyn DiscProbeBackend,
    letter: char,
    profile_text: &str,
) -> DiscInfo {
    match backend.is_audio_cd(letter) {
        Ok(true) => DiscInfo::new(letter, DiscKind::AudioCd)
            .with_detection(DetectionSource::Spti)
            .with_detail(format!("{profile_text} + READ TOC 全音频轨")),
        Ok(false) => classify_data_cd(
            backend,
            letter,
            format!("{profile_text} + READ TOC 含数据轨（数据 CD / Enhanced CD）"),
        ),
        // 已确认是 CD 家族：结果只能限定在 CD 家族或 Unknown，不得回退通用卷标分类
        // （否则卷标含 "BLU"/"DVD" 会把 CD 误判成 BluRay/Dvd）。
        Err(error) => cd_toc_failure(letter, profile_text, &error),
    }
}

/// 两条 TOC 路径都只在确认有数据轨后才查询一次可挂载卷。
fn classify_data_cd(backend: &dyn DiscProbeBackend, letter: char, mut detail: String) -> DiscInfo {
    let fields = profile_fields(backend, letter);
    push_evidence(&mut detail, &fields.extras);
    if let Some(game) = fields.play_station {
        return game_disc_info(letter, fields.label, fields.size, &detail, game);
    }
    DiscInfo::new(letter, DiscKind::Data)
        .with_label(fields.label)
        .with_size(fields.size)
        .with_detection(DetectionSource::Spti)
        .with_detail(detail)
}

/// TOC 读取失败：CD 家族内降级为 Unknown（不查卷标，避免 Audio CD 上起转/弹窗）。
fn cd_toc_failure(letter: char, profile_text: &str, error: &ProbeError) -> DiscInfo {
    DiscInfo::new(letter, DiscKind::Unknown)
        .with_detection(DetectionSource::Unknown)
        .with_detail(format!(
            "{profile_text} 为 CD 家族，但 READ TOC 失败（{error}）；不查询卷标以免在 Audio CD 上引发 I/O，Audio/数据无法判定"
        ))
}

fn game_disc_info(
    letter: char,
    label: String,
    size: Option<u64>,
    reason: &str,
    game: PlayStation,
) -> DiscInfo {
    let evidence = match game {
        PlayStation::Ps1 => "SYSTEM.CNF BOOT + PS-X EXE，识别为 PS1 游戏盘".to_string(),
        PlayStation::Ps2 => "SYSTEM.CNF BOOT2 + MIPS ELF32，识别为 PS2 游戏盘".to_string(),
        PlayStation::Ps3(marker) => format!("{}，识别为 PS3 游戏盘", marker.name()),
    };
    let mut info = DiscInfo::new(letter, DiscKind::Data)
        .with_label(label)
        .with_size(size)
        .with_detection(DetectionSource::VolumeFallback)
        .with_detail(format!("{reason}；检测到 {evidence}"));
    info.play_station = Some(game);
    info
}

/// 文件系统回退的统一入口：按观测结果给出 `DiscInfo`（每种情况都有明确 detail，不猜测）。
fn fallback_from_volume(letter: char, probe: VolumeProbe, reason: &str) -> DiscInfo {
    if let Some(hint) = probe.hint()
        && let Some(game) = hint.markers.play_station
    {
        return game_disc_info(letter, hint.label.clone(), hint.size_bytes, reason, game);
    }
    match probe {
        VolumeProbe::Readable(hint) => classify_from_volume_hint(letter, hint, reason),
        VolumeProbe::NoFilesystem(hint) => no_filesystem_result(letter, hint, reason),
        VolumeProbe::NoMedia => DiscInfo::new(letter, DiscKind::Unknown)
            .with_detection(DetectionSource::Unknown)
            .with_detail(format!(
                "{reason}；未检测到介质（空托盘或设备未就绪），请放入盘片后重新点「探测光盘」；文件系统回退无需管理员权限"
            )),
        VolumeProbe::Failed(error) => DiscInfo::new(letter, DiscKind::Unknown)
            .with_detection(DetectionSource::Unknown)
            .with_detail(format!(
                "{reason}；文件系统回退也失败（{error}）；文件系统回退无需管理员权限，请确认盘符为光驱且盘片已插入"
            )),
    }
}

/// 文件系统可读：按结构标记/容量/卷标判型（detail 带完整判定依据）。
fn classify_from_volume_hint(letter: char, hint: VolumeHint, reason: &str) -> DiscInfo {
    // Windows 对 Audio CD 会合成无容量 CDFS 卷；当显式探测已通过免提权 READ TOC 复核为
    // 纯音频轨时，优先采用 TOC 事实判定为 Audio CD，与 Linux 端保持一致。
    if matches!(hint.media_hint, Some(MediaHint::AudioCd)) {
        return DiscInfo::new(letter, DiscKind::AudioCd)
            .with_label(hint.label)
            .with_size(hint.size_bytes)
            .with_detection(DetectionSource::VolumeFallback)
            .with_detail(format!(
                "{reason}；免提权 READ TOC 探测到音频轨 → Audio CD（TOC 佐证，\
                 非容量/卷标启发式）；可在「CD 抓轨」页探测 TOC 后抓轨"
            ));
    }
    let verdict = classify_volume(&hint);
    let evidence = verdict.evidence.join(" + ");
    let detail = if verdict.kind == DiscKind::Unknown {
        format!("{reason}；{evidence}；无法判定光盘类型（不猜测；文件系统回退无需管理员权限）")
    } else if verdict.heuristic {
        format!(
            "{reason}；{evidence} → {}（文件系统回退启发式，可能误判）",
            verdict.kind.label_zh()
        )
    } else {
        format!(
            "{reason}；{evidence} → {}（文件系统结构标记，只读）",
            verdict.kind.label_zh()
        )
    };
    let detection = if verdict.kind == DiscKind::Unknown {
        DetectionSource::Unknown
    } else {
        DetectionSource::VolumeFallback
    };
    DiscInfo::new(letter, verdict.kind)
        .with_label(hint.label)
        .with_size(hint.size_bytes)
        .with_detection(detection)
        .with_detail(detail)
}

/// 有介质但 Windows 未挂载文件系统：先用免提权 TOC/GET CONFIGURATION 提示细化，
/// 再退回 Audio CD 启发式；R78 起空白 CD-RW/视频盘/Audio CD 分开给结论与可行动作。
///
/// - `MediaHint::AudioCd` → Audio CD（有 TOC 音频轨佐证，比容量/卷标启发式可靠）；
/// - `MediaHint::DataCd` → 数据 CD；
/// - `MediaHint::BlankWritable` → [`DiscKind::BlankMedia`]（「空白可写介质」，不是 Audio CD）；
/// - `MediaHint::VideoDisc` → 按 profile 家族给 BD/DVD（系统未挂载 UDF，detail 说明）；
/// - `Unknown`/未探测 → 原有 Audio CD 候选启发式；都没有则 Unknown + 可行动作。
fn no_filesystem_result(letter: char, hint: VolumeHint, reason: &str) -> DiscInfo {
    if let Some(media_hint) = hint.media_hint {
        let profile_text = |profile: Option<u16>| match profile {
            Some(profile) => format!("GET CONFIGURATION profile 0x{profile:04X}"),
            None => "profile 未知".to_string(),
        };
        match media_hint {
            MediaHint::AudioCd => {
                return DiscInfo::new(letter, DiscKind::AudioCd)
                    .with_label(hint.label)
                    .with_size(hint.size_bytes)
                    .with_detection(DetectionSource::VolumeFallback)
                    .with_detail(format!(
                        "{reason}；免提权 READ TOC 探测到音频轨 → Audio CD（TOC 佐证，\
                         非容量/卷标启发式）；可在「CD 抓轨」页探测 TOC 后抓轨"
                    ));
            }
            MediaHint::DataCd => {
                return DiscInfo::new(letter, DiscKind::Data)
                    .with_label(hint.label)
                    .with_size(hint.size_bytes)
                    .with_detection(DetectionSource::VolumeFallback)
                    .with_detail(format!(
                        "{reason}；免提权 READ TOC 探测：只有数据轨、没有音频轨 → 数据 CD（不是 Audio CD）"
                    ));
            }
            MediaHint::BlankWritable { profile } => {
                return DiscInfo::new(letter, DiscKind::BlankMedia)
                    .with_label(hint.label)
                    .with_size(hint.size_bytes)
                    .with_detection(DetectionSource::VolumeFallback)
                    .with_detail(format!(
                        "{reason}；TOC 没有任何轨道（{}）→ 空白可写介质（如空白 CD-RW），\
                         不是 Audio CD、不是视频盘；可写入音频 CD 内容后再抓轨，或换入音乐 CD",
                        profile_text(profile)
                    ));
            }
            MediaHint::VideoDisc { profile } => {
                let family = profile.map(family_from_profile);
                let kind = match family {
                    Some(ProfileFamily::Dvd) => DiscKind::Dvd,
                    _ => DiscKind::BluRay,
                };
                return DiscInfo::new(letter, kind)
                    .with_label(hint.label)
                    .with_size(hint.size_bytes)
                    .with_detection(DetectionSource::VolumeFallback)
                    .with_detail(format!(
                        "{reason}；{} → {} 视频盘（Windows 未挂载 UDF；播放器可能仍可直读，\
                         若播放失败请检查系统 UDF 挂载/换用抓取页）",
                        profile_text(profile),
                        kind.label_zh()
                    ));
            }
            MediaHint::Unknown => {}
        }
    }
    if let Some(evidence) = audio_cd_candidate_evidence(&hint) {
        return DiscInfo::new(letter, DiscKind::AudioCd)
            .with_label(hint.label)
            .with_size(hint.size_bytes)
            .with_detection(DetectionSource::VolumeFallback)
            .with_detail(format!(
                "{reason}；{} → Audio CD 候选（无 TOC 佐证，属启发式；若为视频盘请确认系统已挂载 UDF）",
                evidence.join(" + ")
            ));
    }
    DiscInfo::new(letter, DiscKind::Unknown)
        .with_label(hint.label)
        .with_size(hint.size_bytes)
        .with_detection(DetectionSource::Unknown)
        .with_detail(format!(
            "{reason}；光驱有介质但 Windows 未挂载可识别文件系统，且无法读取 TOC 判定类型\
             （可能是 Audio CD、空白可写 CD-RW、数据 CD 或未挂载 UDF 的蓝光/UHD 盘）；\
             可行动作：Audio CD 请到「CD 抓轨」页探测 TOC；空白 CD-RW 请先写入音频 CD；\
             蓝光/UHD 请确认系统 UDF 挂载后重试，或换一台支持 READ TOC 的光驱"
        ))
}

/// 文件系统判型结果（detail 用）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct VolumeVerdict {
    /// 判定类型。
    kind: DiscKind,
    /// 判定依据片段（如 `文件系统(UDF)`、`BDMV 结构(BDMV/index.bdmv)`、`容量 65.9 GB`）。
    evidence: Vec<String>,
    /// 是否含启发式成分（true 时 detail 标注「可能误判」）。
    heuristic: bool,
}

/// 文件系统卷 → 光盘类型（**纯函数**；结构标记优先于容量，容量优先于卷标）。
///
/// 设计要点：
/// - BDMV/VIDEO_TS 结构是文件系统可读时最可靠的信号，**优先于容量**（例如 VIDEO_TS 结构
///   的 66 GB 盘判 DVD 而不是蓝光）；
/// - 无 BDMV 结构的大容量（≥9 GB）只判 BluRay、**不升 UHD**：UHD 判定要求 BDMV 结构 +
///   ≥55 GB，避免 66/100 GB BDXL 数据盘/刻录盘误报 UHD；
/// - 可挂载文件系统的 CD 尺寸卷按数据盘（Audio CD 无文件系统，不会走到这里）。
fn classify_volume(hint: &VolumeHint) -> VolumeVerdict {
    let mut evidence = vec![match hint.file_system.as_deref() {
        Some(file_system) => format!("文件系统({file_system})"),
        None => "文件系统可读".to_string(),
    }];
    let size = hint.size_bytes.filter(|size| *size > 0);
    let size_text = size.map(|bytes| format!("容量 {}", format_size_gb(bytes)));
    let label = hint.label.trim();
    let label_text = (!label.is_empty()).then(|| format!("卷标「{label}」"));

    // 1) 结构标记（最可靠，优先于容量）。
    if hint.markers.has_bdmv_index {
        evidence.push("BDMV 结构(BDMV/index.bdmv)".to_string());
        if let Some(text) = &size_text {
            evidence.push(text.clone());
        }
        if let Some(text) = &label_text {
            evidence.push(text.clone());
        }
        let kind = refine_bluray(DiscKind::BluRay, size);
        let heuristic = kind == DiscKind::UhdBluRay || size.is_none();
        if kind == DiscKind::UhdBluRay {
            evidence.push(format!(
                "容量 ≥ UHD 阈值({} GB)",
                UHD_MIN_SIZE_BYTES / 1_000_000_000
            ));
        }
        return VolumeVerdict {
            kind,
            evidence,
            heuristic,
        };
    }
    if hint.markers.has_video_ts_ifo {
        evidence.push("VIDEO_TS 结构(VIDEO_TS/VIDEO_TS.IFO)".to_string());
        if let Some(text) = &size_text {
            evidence.push(text.clone());
        }
        if let Some(text) = &label_text {
            evidence.push(text.clone());
        }
        return VolumeVerdict {
            kind: DiscKind::Dvd,
            evidence,
            heuristic: false,
        };
    }
    if hint.markers.has_audio_ts {
        evidence.push("AUDIO_TS 目录（DVD-Audio/数据盘，无视频结构）".to_string());
        if let Some(text) = &size_text {
            evidence.push(text.clone());
        }
        return VolumeVerdict {
            kind: DiscKind::Data,
            evidence,
            heuristic: true,
        };
    }

    // 2) 无结构标记：容量优先（阈值与 classify_fallback 一致，但大容量不升 UHD）。
    if let Some(bytes) = size {
        if let Some(text) = size_text {
            evidence.push(text);
        }
        if let Some(text) = &label_text {
            evidence.push(text.clone());
        }
        evidence.push("未发现 BDMV/VIDEO_TS 结构".to_string());
        let kind = if bytes >= BLURAY_MIN_SIZE_BYTES {
            DiscKind::BluRay
        } else if bytes >= DVD_MIN_SIZE_BYTES {
            DiscKind::Dvd
        } else {
            // 能挂载文件系统 ⇒ 不是 Audio CD；CD 尺寸的数据卷按数据盘。
            DiscKind::Data
        };
        return VolumeVerdict {
            kind,
            evidence,
            heuristic: true,
        };
    }

    // 3) 无容量：卷标精确标记（与 SPTI 失败时的回退规则一致）。
    if let Some(text) = &label_text {
        evidence.push(text.clone());
    }
    let kind = classify_fallback(label, None);
    if kind != DiscKind::Unknown {
        return VolumeVerdict {
            kind,
            evidence,
            heuristic: true,
        };
    }

    // 4) 文件系统可读但无任何类型信号：能挂载卷说明是数据盘（Audio CD 无文件系统）。
    evidence.push("无容量/结构标记，按可挂载文件系统的数据盘处理".to_string());
    VolumeVerdict {
        kind: DiscKind::Data,
        evidence,
        heuristic: true,
    }
}

/// Audio CD 候选证据（Windows 未挂载文件系统时的启发式：CD 容量区间或卷标 `AUDIO CD`/`CD-DA`）。
fn audio_cd_candidate_evidence(hint: &VolumeHint) -> Option<Vec<String>> {
    let mut evidence = Vec::new();
    if let Some(bytes) = hint
        .size_bytes
        .filter(|bytes| (AUDIO_CD_MIN_SIZE_BYTES..=AUDIO_CD_MAX_SIZE_BYTES).contains(bytes))
    {
        evidence.push(format!(
            "无文件系统 + 容量 {}（CD 容量区间）",
            format_size_gb(bytes)
        ));
    }
    let tokens = tokenize_label(&hint.label);
    let label_marker = contains_token_phrase(&tokens, &["AUDIO", "CD"])
        || contains_token_phrase(&tokens, &["CD", "DA"])
        || tokens.iter().any(|token| token.as_str() == "CDDA")
        || tokens.iter().any(|token| token.as_str() == "CDRDA");
    if label_marker && !hint.label.trim().is_empty() {
        evidence.push(format!("无文件系统 + 卷标「{}」", hint.label.trim()));
    }
    (!evidence.is_empty()).then_some(evidence)
}

/// 字节 → 十进制 GB 文本（一位小数；detail/日志用）。
fn format_size_gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
}

/// 取卷标/容量字段（SPTI profile 路径补 label/size；只有可读卷才提供）。
fn hint_fields(probe: &VolumeProbe) -> (String, Option<u64>) {
    match probe.readable_hint() {
        Some(hint) => (hint.label.clone(), hint.size_bytes),
        None => (String::new(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 可配置的 Mock 后端：不触碰任何设备。
    struct MockBackend {
        profile: Result<u16, ProbeError>,
        audio: Result<bool, ProbeError>,
        volume: VolumeProbe,
        /// `read_toc` 增强结果（默认 `Ok(None)` = 走旧布尔路径）。
        toc: Result<Option<CdTocProbe>, ProbeError>,
        /// SPTI 辅助元数据（默认 `None`）。
        metadata: Option<MediaMetadata>,
        calls: Mutex<Vec<&'static str>>,
    }

    impl MockBackend {
        /// SPTI 不可用（helper 未运行/UAC 取消等）→ 走文件系统回退的 Mock。
        fn fs_only(volume: VolumeProbe) -> Self {
            Self {
                profile: Err(spti_not_available()),
                audio: Err(spti_not_available()),
                volume,
                toc: Ok(None),
                metadata: None,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn with_profile(profile: Result<u16, ProbeError>) -> Self {
            Self {
                profile,
                audio: Ok(false),
                volume: VolumeProbe::Failed(spti_not_available()),
                toc: Ok(None),
                metadata: None,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn with_audio(mut self, audio: Result<bool, ProbeError>) -> Self {
            self.audio = audio;
            self
        }

        fn with_volume(mut self, volume: VolumeProbe) -> Self {
            self.volume = volume;
            self
        }

        fn with_toc(mut self, toc: Result<Option<CdTocProbe>, ProbeError>) -> Self {
            self.toc = toc;
            self
        }

        fn with_metadata(mut self, metadata: MediaMetadata) -> Self {
            self.metadata = Some(metadata);
            self
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl DiscProbeBackend for MockBackend {
        fn current_profile(&self, _drive_letter: char) -> Result<u16, ProbeError> {
            self.calls.lock().unwrap().push("profile");
            self.profile.clone()
        }

        fn is_audio_cd(&self, _drive_letter: char) -> Result<bool, ProbeError> {
            self.calls.lock().unwrap().push("toc");
            self.audio.clone()
        }

        fn volume_hint(&self, _drive_letter: char) -> VolumeProbe {
            self.calls.lock().unwrap().push("volume");
            self.volume.clone()
        }

        fn read_toc(&self, _drive_letter: char) -> Result<Option<CdTocProbe>, ProbeError> {
            // 只在「确实提供了 TOC 结论/错误」时记录调用，保持旧布尔路径的 calls 断言不变。
            if self.toc.is_err() || self.toc.as_ref().is_ok_and(Option::is_some) {
                self.calls.lock().unwrap().push("read_toc");
            }
            self.toc.clone()
        }

        fn media_metadata(&self, _drive_letter: char) -> Option<MediaMetadata> {
            if self.metadata.is_some() {
                self.calls.lock().unwrap().push("metadata");
            }
            self.metadata.clone()
        }
    }

    fn spti_not_available() -> ProbeError {
        ProbeError::NotAvailable("测试注入：提权 helper 不可用（不访问设备）".to_string())
    }

    /// helper 查询失败时的真实错误文本（UAC 取消）。
    fn uac_cancelled_reason() -> String {
        "[UAC_CANCELLED] 已取消管理员权限请求（UAC）：驱动模式需要管理员权限；播放/识别不受影响"
            .to_string()
    }

    /// helper 查询失败时的真实错误文本（超时）。
    fn helper_timeout_reason() -> String {
        "[HELPER_TIMEOUT] 等待驱动模式助手响应超时（设备可能忙/无响应）".to_string()
    }

    fn device_error(message: &str) -> ProbeError {
        ProbeError::Device {
            operation: "GET CONFIGURATION",
            message: message.to_string(),
        }
    }

    /// 可读卷 + 文件系统名 + 卷标。
    fn readable(label: &str, file_system: &str, size: Option<u64>) -> VolumeHint {
        VolumeHint::new(label, size).with_file_system(file_system)
    }

    fn fs_probe(hint: VolumeHint) -> VolumeProbe {
        VolumeProbe::Readable(hint)
    }

    fn backend_calls(backend: &MockBackend) -> Vec<&'static str> {
        backend.calls()
    }

    // ─── 纯逻辑：profile 家族 / 容量阈值 / 卷标标记 ───────────────────────────────

    #[test]
    fn profile_family_mapping_covers_all_known_profiles() {
        for profile in profiles::ALL {
            assert!(
                !matches!(family_from_profile(*profile), ProfileFamily::Unknown(_)),
                "profile 0x{profile:04X} 未归类"
            );
        }
        assert_eq!(
            family_from_profile(profiles::NO_CURRENT_PROFILE),
            ProfileFamily::NoMedia
        );
        assert_eq!(family_from_profile(profiles::CD_ROM), ProfileFamily::Cd);
        assert_eq!(family_from_profile(profiles::CD_RW), ProfileFamily::Cd);
        assert_eq!(family_from_profile(profiles::DVD_ROM), ProfileFamily::Dvd);
        assert_eq!(family_from_profile(profiles::DVD_RW_DL), ProfileFamily::Dvd);
        assert_eq!(
            family_from_profile(profiles::DVD_PLUS_RW_DL),
            ProfileFamily::Dvd
        );
        assert_eq!(
            family_from_profile(profiles::DVD_PLUS_R_DL),
            ProfileFamily::Dvd
        );
        assert_eq!(family_from_profile(profiles::BD_ROM), ProfileFamily::BluRay);
        assert_eq!(family_from_profile(profiles::BD_RE), ProfileFamily::BluRay);
        assert_eq!(family_from_profile(0x1234), ProfileFamily::Unknown(0x1234));
        assert_eq!(ProfileFamily::NoMedia.base_kind(), DiscKind::Unknown);
        assert_eq!(ProfileFamily::Cd.base_kind(), DiscKind::Data);
        assert_eq!(ProfileFamily::Unknown(1).base_kind(), DiscKind::Unknown);
    }

    #[test]
    fn fallback_capacity_thresholds_are_documented() {
        assert_eq!(classify_fallback("MOVIE", None), DiscKind::Unknown);
        assert_eq!(classify_fallback("", Some(0)), DiscKind::Unknown);
        assert_eq!(classify_fallback("", Some(700_000_000)), DiscKind::Unknown);
        assert_eq!(classify_fallback("", Some(4_700_000_000)), DiscKind::Dvd);
        assert_eq!(classify_fallback("", Some(8_500_000_000)), DiscKind::Dvd);
        assert_eq!(
            classify_fallback("", Some(25_000_000_000)),
            DiscKind::BluRay
        );
        assert_eq!(
            classify_fallback("", Some(50_000_000_000)),
            DiscKind::BluRay
        );
        assert_eq!(
            classify_fallback("", Some(66_000_000_000)),
            DiscKind::UhdBluRay
        );
        assert_eq!(
            classify_fallback("", Some(100_000_000_000)),
            DiscKind::UhdBluRay
        );
    }

    #[test]
    fn fallback_capacity_wins_over_fuzzy_labels() {
        // 真实盘标回归（review 建议）：
        // "ACDC_LIVE"（45 GB 蓝光）不能因含 "CD" 被降级成 Data。
        assert_eq!(
            classify_fallback("ACDC_LIVE", Some(45_000_000_000)),
            DiscKind::BluRay
        );
        // "BLUE_PLANET"（4.7 GB DVD）不能因含 "BLU" 被升格成 BluRay。
        assert_eq!(
            classify_fallback("BLUE_PLANET", Some(4_700_000_000)),
            DiscKind::Dvd
        );
        // "PERFECT_BLUE"（CD 尺寸）不猜成 BluRay；容量优先时卷标标记也不升格。
        assert_eq!(classify_fallback("PERFECT_BLUE", None), DiscKind::Unknown);
        assert_eq!(
            classify_fallback("PERFECT_BLUE", Some(700_000_000)),
            DiscKind::Unknown
        );
        assert_eq!(
            classify_fallback("BLURAY", Some(4_700_000_000)),
            DiscKind::Dvd,
            "容量优先：4.7 GB 就是 DVD，卷标不能升格"
        );
        assert_eq!(
            classify_fallback("MOVIE", Some(700_000_000)),
            DiscKind::Unknown,
            "容量优先：CD 尺寸无法仅凭容量判定 Data/Audio"
        );
    }

    #[test]
    fn fallback_label_markers_only_when_capacity_unknown() {
        assert_eq!(classify_fallback("MY_UHD_DISC", None), DiscKind::UhdBluRay);
        assert_eq!(classify_fallback("BLU-RAY DISC", None), DiscKind::BluRay);
        assert_eq!(classify_fallback("BLURAY", None), DiscKind::BluRay);
        assert_eq!(classify_fallback("BDROM", None), DiscKind::BluRay);
        assert_eq!(classify_fallback("DVD_VIDEO", None), DiscKind::Dvd);
        assert_eq!(classify_fallback("movie", None), DiscKind::Unknown);
        // 宽泛子串/词不再是判据（移除 "BLU"/"CD" 模糊规则）。
        assert_eq!(classify_fallback("DATA_CD", None), DiscKind::Unknown);
        assert_eq!(classify_fallback("BLUE PLANET", None), DiscKind::Unknown);
        assert_eq!(classify_fallback("ACDC_LIVE", None), DiscKind::Unknown);
        assert_eq!(classify_fallback("VIDEO_TS", None), DiscKind::Unknown);
    }

    #[test]
    fn refine_bluray_only_touches_bluray() {
        assert_eq!(
            refine_bluray(DiscKind::BluRay, Some(66_000_000_000)),
            DiscKind::UhdBluRay
        );
        assert_eq!(
            refine_bluray(DiscKind::BluRay, Some(25_000_000_000)),
            DiscKind::BluRay
        );
        assert_eq!(refine_bluray(DiscKind::BluRay, None), DiscKind::BluRay);
        assert_eq!(
            refine_bluray(DiscKind::Dvd, Some(66_000_000_000)),
            DiscKind::Dvd
        );
    }

    #[test]
    fn audio_cd_capacity_range_covers_standard_cds() {
        // 650 MB（74 min）/ 700 MB（80 min）/ 870 MB（99 min）都应视为 CD 容量区间。
        for size in [650_000_000, 700_000_000, 870_000_000] {
            assert!(
                (AUDIO_CD_MIN_SIZE_BYTES..=AUDIO_CD_MAX_SIZE_BYTES).contains(&size),
                "{size} 应在 Audio CD 容量区间"
            );
        }
        assert!(AUDIO_CD_MIN_SIZE_BYTES < AUDIO_CD_MAX_SIZE_BYTES);
    }

    // ─── 文件系统回退（R51 核心）：RealFsBackend 路径的 Mock 覆盖 ──────────────────

    #[test]
    fn fs_uhd_bdmv_66gb_classifies_as_uhd_with_source_detail() {
        let backend = MockBackend::fs_only(fs_probe(
            readable(
                "DemoMedia concert presentation 2",
                "UDF",
                Some(66_000_000_000),
            )
            .with_bdmv_index(),
        ));
        let info = classify_with_backend(&backend, 'F');
        assert_eq!(info.drive_letter, 'F');
        assert_eq!(info.kind, DiscKind::UhdBluRay);
        assert_eq!(info.detection, DetectionSource::VolumeFallback);
        assert_eq!(info.label, "DemoMedia concert presentation 2");
        assert_eq!(info.size_bytes, Some(66_000_000_000));
        // detail 明确来源：文件系统 + BDMV 结构 + 容量 → UHD；不再出现「SPTI 未实现」阻断文案。
        assert!(info.detail.contains("UDF"), "{}", info.detail);
        assert!(info.detail.contains("BDMV"), "{}", info.detail);
        assert!(info.detail.contains("66.0 GB"), "{}", info.detail);
        assert!(info.detail.contains("UHD"), "{}", info.detail);
        assert!(!info.detail.contains("未实现"), "{}", info.detail);
        // profile 在文件系统查询之前；只查询一次卷信息。
        assert_eq!(backend_calls(&backend), vec!["profile", "volume"]);
    }

    #[test]
    fn fs_uhd_bdmv_100gb_classifies_as_uhd() {
        let backend = MockBackend::fs_only(fs_probe(
            readable("UHD_DISC", "UDF", Some(100_000_000_000)).with_bdmv_index(),
        ));
        let info = classify_with_backend(&backend, 'e');
        assert_eq!(info.kind, DiscKind::UhdBluRay);
        assert!(info.detail.contains("100.0 GB"), "{}", info.detail);
    }

    #[test]
    fn fs_bdmv_capacity_boundaries_50_vs_60gb() {
        // 50 GB：普通 BD-50 → BluRay；60 GB：≥55 GB 阈值 → UHD。
        let bd = MockBackend::fs_only(fs_probe(
            readable("BD50", "UDF", Some(50_000_000_000)).with_bdmv_index(),
        ));
        let info = classify_with_backend(&bd, 'f');
        assert_eq!(info.kind, DiscKind::BluRay);
        assert!(!info.detail.contains("UHD"), "{}", info.detail);

        let uhd = MockBackend::fs_only(fs_probe(
            readable("UHD60", "UDF", Some(60_000_000_000)).with_bdmv_index(),
        ));
        assert_eq!(classify_with_backend(&uhd, 'f').kind, DiscKind::UhdBluRay);

        // 阈值边界：恰为 55 GB → UHD；55 GB - 1 B → BluRay。
        let exact = MockBackend::fs_only(fs_probe(
            readable("BOUNDARY", "UDF", Some(UHD_MIN_SIZE_BYTES)).with_bdmv_index(),
        ));
        assert_eq!(classify_with_backend(&exact, 'f').kind, DiscKind::UhdBluRay);
        let below = MockBackend::fs_only(fs_probe(
            readable("BOUNDARY", "UDF", Some(UHD_MIN_SIZE_BYTES - 1)).with_bdmv_index(),
        ));
        assert_eq!(classify_with_backend(&below, 'f').kind, DiscKind::BluRay);
    }

    #[test]
    fn fs_bdmv_without_size_is_bluray_not_guessed_uhd() {
        // 容量未知时不升级 UHD（宁可保守，bd://menu 仍可用）。
        let backend = MockBackend::fs_only(fs_probe(
            readable("BD_NO_SIZE", "UDF", None).with_bdmv_index(),
        ));
        let info = classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, DiscKind::BluRay);
        assert!(info.detail.contains("可能误判"), "{}", info.detail);
    }

    #[test]
    fn fs_video_ts_classifies_as_dvd() {
        let backend = MockBackend::fs_only(fs_probe(
            readable("DVD_MOVIE", "UDF", Some(4_700_000_000)).with_video_ts_ifo(),
        ));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::Dvd);
        assert_eq!(info.detection, DetectionSource::VolumeFallback);
        assert!(info.detail.contains("VIDEO_TS"), "{}", info.detail);
        assert!(info.detail.contains("4.7 GB"), "{}", info.detail);
    }

    #[test]
    fn fs_structure_markers_beat_capacity() {
        // VIDEO_TS 结构 + 66 GB：结构优先 → DVD（不是 UHD/BD）。
        let dvd = MockBackend::fs_only(fs_probe(
            readable("ODD_DVD", "UDF", Some(66_000_000_000)).with_video_ts_ifo(),
        ));
        assert_eq!(classify_with_backend(&dvd, 'f').kind, DiscKind::Dvd);

        // BDMV 结构 + 4.7 GB：结构优先 → 蓝光（不是 DVD）。
        let bd = MockBackend::fs_only(fs_probe(
            readable("ODD_BD", "UDF", Some(4_700_000_000)).with_bdmv_index(),
        ));
        assert_eq!(classify_with_backend(&bd, 'f').kind, DiscKind::BluRay);
    }

    #[test]
    fn ps3_marker_takes_priority_over_video_structure_capacity_and_bd_profile() {
        for marker in [Ps3Marker::GameDirectory, Ps3Marker::DiscSfb] {
            let markers = StructureMarkers {
                play_station: Some(PlayStation::Ps3(marker)),
                ..StructureMarkers::bdmv()
            };
            let volume =
                fs_probe(readable("GAME", "UDF", Some(66_000_000_000)).with_markers(markers));
            for backend in [
                MockBackend::fs_only(volume.clone()),
                MockBackend::with_profile(Ok(profiles::CD_ROM)).with_volume(volume.clone()),
                MockBackend::with_profile(Ok(profiles::DVD_ROM)).with_volume(volume.clone()),
                MockBackend::with_profile(Ok(0xffff)).with_volume(volume.clone()),
                MockBackend::with_profile(Ok(profiles::BD_ROM)).with_volume(volume),
            ] {
                let (info, ps3) = classify_with_ps3_marker(&backend, 'F');
                assert_eq!(info.kind, DiscKind::Data);
                assert_eq!(info.size_bytes, Some(66_000_000_000));
                assert_eq!(ps3, Some(marker));
                assert_eq!(serde_json::to_value(&info).unwrap()["playStation"], "ps3");
                assert!(info.detail.contains(marker.name()));
            }
        }
    }

    #[test]
    fn fs_data_cd_capacity_classifies_as_data() {
        // 可挂载的 CD 尺寸数据卷（CDFS）→ 数据盘（不是 Unknown，也不是 Audio CD）。
        // 即使卷标像游戏目录名，也不能据此提示平台。
        let backend =
            MockBackend::fs_only(fs_probe(readable("PS3_GAME", "CDFS", Some(700_000_000))));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::Data);
        assert!(
            serde_json::to_value(&info)
                .unwrap()
                .get("playStation")
                .is_none()
        );
        assert_eq!(info.detection, DetectionSource::VolumeFallback);
        assert!(info.detail.contains("CDFS"), "{}", info.detail);
        assert!(
            info.detail.contains("未发现 BDMV/VIDEO_TS 结构"),
            "{}",
            info.detail
        );
    }

    #[test]
    fn fs_data_bluray_without_markers_is_not_reported_as_uhd() {
        // 100 GB BDXL 数据盘（无 BDMV 结构）：容量只给 BluRay，不升 UHD。
        let backend = MockBackend::fs_only(fs_probe(readable(
            "PS3_GAME_BDXL_DATA",
            "UDF",
            Some(100_000_000_000),
        )));
        let info = classify_with_backend(&backend, 'e');
        assert_eq!(info.kind, DiscKind::BluRay);
        assert!(!info.detail.contains("UHD"), "{}", info.detail);
        assert!(info.detail.contains("未发现 BDMV"), "{}", info.detail);
    }

    #[test]
    fn fs_dvd_size_without_markers_is_dvd_heuristic() {
        // 无 VIDEO_TS 结构但 4.7/8.5 GB：沿用容量启发式判 DVD（detail 标注可能误判）。
        for size in [4_700_000_000u64, 8_500_000_000] {
            let backend = MockBackend::fs_only(fs_probe(readable("DATA_DVD", "UDF", Some(size))));
            let info = classify_with_backend(&backend, 'd');
            assert_eq!(info.kind, DiscKind::Dvd);
            assert!(info.detail.contains("启发式"), "{}", info.detail);
        }
    }

    #[test]
    fn fs_audio_ts_only_is_data_not_audio_cd() {
        // AUDIO_TS 是 DVD-Audio 伴随目录；Audio CD 没有文件系统，绝不能据此判 AudioCd。
        let backend = MockBackend::fs_only(fs_probe(
            readable("DVD_AUDIO", "UDF", Some(4_700_000_000))
                .with_markers(StructureMarkers::new(false, false, true)),
        ));
        let info = classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, DiscKind::Data);
        assert!(info.detail.contains("AUDIO_TS"), "{}", info.detail);
        assert!(!info.detail.contains("Audio CD"), "{}", info.detail);
    }

    #[test]
    fn fs_no_filesystem_with_cd_capacity_is_audio_cd_candidate() {
        // Windows 未挂载文件系统 + CD 容量区间 → Audio CD 候选（启发式）。
        let backend = MockBackend::fs_only(VolumeProbe::NoFilesystem(VolumeHint::new(
            "",
            Some(700_000_000),
        )));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::AudioCd);
        assert_eq!(info.detection, DetectionSource::VolumeFallback);
        assert!(info.detail.contains("Audio CD"), "{}", info.detail);
        assert!(info.detail.contains("候选"), "{}", info.detail);
        assert_eq!(info.size_bytes, Some(700_000_000));
    }

    #[test]
    fn fs_no_filesystem_with_audio_label_is_audio_cd_candidate() {
        let backend =
            MockBackend::fs_only(VolumeProbe::NoFilesystem(VolumeHint::new("AUDIO_CD", None)));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::AudioCd);
        assert!(info.detail.contains("卷标"), "{}", info.detail);
    }

    #[test]
    fn fs_no_filesystem_without_evidence_is_unknown_with_reason() {
        // 真实 Audio CD/未挂载 UDF：无卷标无容量 + 无 TOC 提示 → Unknown + 明确可行动作。
        let backend = MockBackend::fs_only(VolumeProbe::NoFilesystem(VolumeHint::default()));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert_eq!(info.detection, DetectionSource::Unknown);
        assert!(info.detail.contains("Audio CD"), "{}", info.detail);
        assert!(info.detail.contains("未挂载"), "{}", info.detail);
        // R78：失败路径必须给可行动作，而不是笼统一句「无法区分」。
        assert!(info.detail.contains("可行动作"), "{}", info.detail);
        assert!(info.detail.contains("空白 CD-RW"), "{}", info.detail);
        assert!(info.detail.contains("READ TOC"), "{}", info.detail);
    }

    #[test]
    fn fs_no_filesystem_with_media_hints_separates_blank_audio_video_data() {
        use crate::cd::probe_win32::MediaHint;

        // 空白可写 CD-RW（真机 G: 场景）：明确 BlankMedia，而不是 Audio CD 候选。
        let blank = VolumeHint::default().with_media_hint(MediaHint::BlankWritable {
            profile: Some(0x000A),
        });
        let info =
            classify_with_backend(&MockBackend::fs_only(VolumeProbe::NoFilesystem(blank)), 'g');
        assert_eq!(info.kind, DiscKind::BlankMedia);
        assert!(info.kind.is_blank());
        assert_eq!(info.detection, DetectionSource::VolumeFallback);
        assert!(info.detail.contains("空白可写介质"), "{}", info.detail);
        assert!(info.detail.contains("0x000A"), "{}", info.detail);
        assert!(info.detail.contains("不是 Audio CD"), "{}", info.detail);

        // Audio CD（TOC 有音频轨佐证）。
        let audio = VolumeHint::default().with_media_hint(MediaHint::AudioCd);
        let info =
            classify_with_backend(&MockBackend::fs_only(VolumeProbe::NoFilesystem(audio)), 'g');
        assert_eq!(info.kind, DiscKind::AudioCd);
        assert!(info.detail.contains("TOC 佐证"), "{}", info.detail);

        // 数据 CD。
        let data = VolumeHint::default().with_media_hint(MediaHint::DataCd);
        let info =
            classify_with_backend(&MockBackend::fs_only(VolumeProbe::NoFilesystem(data)), 'g');
        assert_eq!(info.kind, DiscKind::Data);
        assert!(info.detail.contains("不是 Audio CD"), "{}", info.detail);

        // 未挂载 UDF 的蓝光视频盘：按 profile 家族给 BD（detail 说明未挂载）。
        let video = VolumeHint::default().with_media_hint(MediaHint::VideoDisc {
            profile: Some(0x0040),
        });
        let info =
            classify_with_backend(&MockBackend::fs_only(VolumeProbe::NoFilesystem(video)), 'f');
        assert_eq!(info.kind, DiscKind::BluRay);
        assert!(info.detail.contains("未挂载"), "{}", info.detail);

        // DVD 视频盘 profile 0x0010 → DVD。
        let dvd = VolumeHint::default().with_media_hint(MediaHint::VideoDisc {
            profile: Some(0x0010),
        });
        let info =
            classify_with_backend(&MockBackend::fs_only(VolumeProbe::NoFilesystem(dvd)), 'f');
        assert_eq!(info.kind, DiscKind::Dvd);
    }

    #[test]
    fn fs_empty_tray_is_unknown_without_guessing() {
        let backend = MockBackend::fs_only(VolumeProbe::NoMedia);
        let info = classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert_eq!(info.detection, DetectionSource::Unknown);
        assert!(info.detail.contains("空托盘"), "{}", info.detail);
        assert!(info.detail.contains("无需管理员权限"), "{}", info.detail);
        assert_eq!(info.label, "");
        assert_eq!(info.size_bytes, None);
        assert_eq!(backend_calls(&backend), vec!["profile", "volume"]);
    }

    #[test]
    fn fs_permission_failure_is_unknown_with_reason() {
        // 无权限/卷查询失败：Unknown + 失败原因 + 无需管理员权限说明（不猜测）。
        let backend = MockBackend::fs_only(VolumeProbe::Failed(ProbeError::Device {
            operation: "GetVolumeInformationW",
            message: "读取卷信息失败：Win32 错误码 5（ERROR_ACCESS_DENIED：拒绝访问）".to_string(),
        }));
        let info = classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert!(
            info.detail.contains("文件系统回退也失败"),
            "{}",
            info.detail
        );
        assert!(info.detail.contains("ACCESS_DENIED"), "{}", info.detail);
        assert!(info.detail.contains("无需管理员权限"), "{}", info.detail);
    }

    #[test]
    fn fs_non_cdrom_drive_is_unknown_with_reason() {
        let backend = MockBackend::fs_only(VolumeProbe::Failed(ProbeError::Device {
            operation: "GetDriveTypeW",
            message: "盘符 F: 不是光驱（GetDriveTypeW=3，DRIVE_CDROM=5）".to_string(),
        }));
        let info = classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert!(info.detail.contains("GetDriveTypeW"), "{}", info.detail);
    }

    #[test]
    fn fs_label_only_marker_is_last_resort() {
        // 文件系统可读但无容量/结构标记时，卷标精确标记仍可兜底（启发式）。
        let backend = MockBackend::fs_only(fs_probe(readable("BLU-RAY DISC", "UDF", None)));
        let info = classify_with_backend(&backend, 'e');
        assert_eq!(info.kind, DiscKind::BluRay);
        assert!(info.detail.contains("卷标"), "{}", info.detail);
    }

    #[test]
    fn fs_readable_without_any_signal_is_data() {
        // 可挂载文件系统（无卷标/容量/结构）→ 数据盘（Audio CD 无文件系统）。
        let backend = MockBackend::fs_only(fs_probe(VolumeHint::default()));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::Data);
    }

    // ─── SPTI profile 路径（Mock profile/TOC/元数据；真实设备只在显式探测时经 helper）───

    #[test]
    fn dvd_profile_classifies_as_dvd_with_spti_source() {
        let backend = MockBackend::with_profile(Ok(profiles::DVD_ROM))
            .with_volume(fs_probe(readable("MOVIE", "UDF", Some(4_700_000_000))));
        let info = classify_with_backend(&backend, 'F');
        assert_eq!(info.drive_letter, 'F');
        assert_eq!(info.kind, DiscKind::Dvd);
        assert_eq!(info.detection, DetectionSource::Spti);
        assert_eq!(info.label, "MOVIE");
        assert_eq!(info.size_bytes, Some(4_700_000_000));
        // profile 在卷标查询之前（Major #1：禁止先查文件系统）。
        assert_eq!(backend.calls(), vec!["profile", "volume"]);
    }

    #[test]
    fn cd_profile_requires_toc_for_audio_detection() {
        let audio_backend = MockBackend::with_profile(Ok(profiles::CD_ROM)).with_audio(Ok(true));
        let info = classify_with_backend(&audio_backend, 'd');
        assert_eq!(info.kind, DiscKind::AudioCd);
        assert_eq!(info.detection, DetectionSource::Spti);
        assert_eq!(backend_calls(&audio_backend), vec!["profile", "toc"]);

        let data_backend = MockBackend::with_profile(Ok(profiles::CD_ROM))
            .with_audio(Ok(false))
            .with_volume(fs_probe(readable("DATA_CD", "CDFS", Some(700_000_000))));
        let info = classify_with_backend(&data_backend, 'd');
        assert_eq!(info.kind, DiscKind::Data);
        assert_eq!(info.label, "DATA_CD");
        assert!(!info.detail.is_empty());
        // 数据 CD 在 READ TOC 之后才允许查卷标。
        assert_eq!(
            backend_calls(&data_backend),
            vec!["profile", "toc", "volume"]
        );
    }

    #[test]
    fn audio_cd_never_queries_volume_hint() {
        // Audio CD 无文件系统：volume_hint 会触发起转/弹窗，必须完全跳过。
        let backend = MockBackend::with_profile(Ok(profiles::CD_ROM))
            .with_audio(Ok(true))
            .with_volume(fs_probe(readable(
                "BLU-RAY_MOVIE",
                "UDF",
                Some(25_000_000_000),
            )));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::AudioCd);
        assert_eq!(info.label, "");
        assert_eq!(info.size_bytes, None);
        assert_eq!(backend_calls(&backend), vec!["profile", "toc"]);
    }

    #[test]
    fn empty_tray_profile_zero_is_unknown_without_volume_io() {
        // 空托盘：GET CONFIGURATION 正常返回 0x0000 → 直接 Unknown，不查卷标（Major #1）。
        let backend = MockBackend::with_profile(Ok(profiles::NO_CURRENT_PROFILE)).with_volume(
            fs_probe(readable("SHOULD_NOT_BE_READ", "UDF", Some(25_000_000_000))),
        );
        let info = classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert_eq!(info.detection, DetectionSource::Unknown);
        assert!(info.detail.contains("0x0000"), "{}", info.detail);
        assert!(info.detail.contains("无介质"), "{}", info.detail);
        assert_eq!(backend_calls(&backend), vec!["profile"]);
    }

    #[test]
    fn bluray_rom_with_uhd_size_is_refined_to_uhd() {
        let backend = MockBackend::with_profile(Ok(profiles::BD_ROM))
            .with_volume(fs_probe(readable("DISC", "UDF", Some(66_000_000_000))));
        let info = classify_with_backend(&backend, 'e');
        assert_eq!(info.kind, DiscKind::UhdBluRay);
        assert!(info.detail.contains("UHD"), "{}", info.detail);

        let backend = MockBackend::with_profile(Ok(profiles::BD_ROM))
            .with_volume(fs_probe(readable("DISC", "UDF", Some(25_000_000_000))));
        assert_eq!(classify_with_backend(&backend, 'e').kind, DiscKind::BluRay);
    }

    #[test]
    fn recordable_bdxl_is_not_refined_to_uhd() {
        // Major #3 回归：BD-R/BD-RE（含 100 GB BDXL）不是 UHD，detection 仍为 Spti。
        for profile in [profiles::BD_R_SRM, profiles::BD_R_RRM, profiles::BD_RE] {
            let backend = MockBackend::with_profile(Ok(profile)).with_volume(fs_probe(readable(
                "BDXL",
                "UDF",
                Some(100_000_000_000),
            )));
            let info = classify_with_backend(&backend, 'e');
            assert_eq!(
                info.kind,
                DiscKind::BluRay,
                "profile 0x{profile:04X} 不得细化 UHD"
            );
            assert_eq!(info.detection, DetectionSource::Spti);
            assert!(info.detail.contains("BDXL"), "{}", info.detail);
        }
    }

    #[test]
    fn profile_failure_falls_back_to_volume_hint() {
        // SPTI 不可用（helper 未运行/UAC 取消/超时）→ 文件系统回退：可读卷 → 蓝光。
        let backend =
            MockBackend::fs_only(fs_probe(readable("BLU-RAY", "UDF", Some(25_000_000_000))));
        let info = classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, DiscKind::BluRay);
        assert_eq!(info.detection, DetectionSource::VolumeFallback);
        assert!(info.detail.contains("SPTI 直通不可用"), "{}", info.detail);
        assert!(info.detail.contains("文件系统回退"), "{}", info.detail);
        assert_eq!(backend_calls(&backend), vec!["profile", "volume"]);
    }

    #[test]
    fn empty_tray_without_hint_is_unknown_not_guessed() {
        // 真实空托盘场景：SPTI 设备错误且文件系统无介质。
        let backend = MockBackend::with_profile(Err(device_error("打开光盘失败")))
            .with_volume(VolumeProbe::NoMedia);
        let info = classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert_eq!(info.detection, DetectionSource::Unknown);
        assert!(info.detail.contains("打开光盘失败"));
        assert!(info.detail.contains("空托盘"), "{}", info.detail);
    }

    #[test]
    fn unknown_profile_falls_back() {
        let backend = MockBackend::with_profile(Ok(0x7777))
            .with_volume(VolumeProbe::Readable(VolumeHint::default()));
        let info = classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, DiscKind::Data);
        assert!(info.detail.contains("0x7777"));
        assert_eq!(backend_calls(&backend), vec!["profile", "volume"]);
    }

    #[test]
    fn invalid_drive_letter_is_rejected_without_calls() {
        let backend = MockBackend::with_profile(Ok(profiles::BD_ROM));
        // '1' 在 Linux 是合法数字槽位（sr1）；用两平台都非法的字符做主断言。
        let info = classify_with_backend(&backend, '!');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert!(info.detail.contains("非法盘符"));
        #[cfg(not(target_os = "linux"))]
        {
            let info = classify_with_backend(&backend, '1');
            assert_eq!(info.kind, DiscKind::Unknown);
            assert!(info.detail.contains("非法盘符"));
        }
        assert!(backend.calls().is_empty());
    }

    #[test]
    fn non_letter_inputs_are_never_treated_as_drives() {
        // 本地 ISO/目录/路径不是盘符：不查询后端、不猜测（避免把 DVD ISO 当光驱）。
        let backend = MockBackend::with_profile(Ok(profiles::DVD_ROM));
        for invalid in ['\\', '/', ':', '中', 'f', '\0'] {
            // 'f' 是合法盘符，单独排除；其余一律拒绝且零调用。
            if invalid == 'f' {
                continue;
            }
            let info = classify_with_backend(&backend, invalid);
            assert_eq!(info.kind, DiscKind::Unknown, "输入 {invalid:?}");
            assert!(info.detail.contains("非法盘符"), "输入 {invalid:?}");
        }
        assert!(backend.calls().is_empty());
    }

    #[test]
    fn toc_failure_for_cd_stays_within_cd_family() {
        // CD 已确认（profile），TOC 失败时不得用通用卷标分类翻成 BluRay。
        let backend = MockBackend::with_profile(Ok(profiles::CD_ROM))
            .with_audio(Err(device_error("READ TOC 超时")))
            .with_volume(fs_probe(readable(
                "BLU-RAY_MOVIE",
                "UDF",
                Some(25_000_000_000),
            )));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert_eq!(info.detection, DetectionSource::Unknown);
        assert!(info.detail.contains("READ TOC 失败"), "{}", info.detail);
        assert!(info.detail.contains("CD 家族"), "{}", info.detail);
        assert_eq!(info.label, "");
        // 不查卷标（Audio CD 上会触发 I/O）。
        assert_eq!(backend_calls(&backend), vec!["profile", "toc"]);
    }

    #[test]
    fn pending_backend_safely_degrades_without_guessing() {
        // 历史零设备访问占位后端：不猜测、不 panic，detail 保留「未实现」诊断（仅该占位后端）。
        let info = classify_with_backend(&PendingSptiBackend, 'F');
        assert_eq!(info.drive_letter, 'F');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert_eq!(info.detection, DetectionSource::Unknown);
        assert!(info.detail.contains("未实现"), "{}", info.detail);
        assert!(
            info.detail.contains("文件系统回退也失败"),
            "{}",
            info.detail
        );
        // 非 Windows/无设备环境同样安全（不 panic）。
        assert_eq!(
            classify_with_backend(&PendingSptiBackend, '1').kind,
            DiscKind::Unknown
        );
    }

    #[test]
    fn volume_probe_hint_accessors() {
        let hint = readable("DISC", "UDF", Some(66_000_000_000)).with_bdmv_index();
        let readable_probe = VolumeProbe::Readable(hint.clone());
        assert_eq!(readable_probe.hint(), Some(&hint));
        assert_eq!(readable_probe.readable_hint(), Some(&hint));
        let no_fs = VolumeProbe::NoFilesystem(VolumeHint::default());
        assert!(no_fs.hint().is_some());
        assert!(no_fs.readable_hint().is_none());
        assert!(VolumeProbe::NoMedia.hint().is_none());
        assert!(VolumeProbe::NoMedia.readable_hint().is_none());
        assert!(VolumeProbe::Failed(spti_not_available()).hint().is_none());
    }

    #[test]
    fn structure_markers_helpers() {
        assert!(!StructureMarkers::default().any());
        assert!(StructureMarkers::bdmv().has_bdmv_index);
        assert!(StructureMarkers::bdmv().any());
        assert!(StructureMarkers::video_ts().has_video_ts_ifo);
        assert!(!StructureMarkers::video_ts().has_bdmv_index);
        assert!(StructureMarkers::new(false, false, true).any());
        assert!(
            !VolumeHint::new("", None).has_signal(),
            "空提示不应声称有信号"
        );
        assert!(VolumeHint::default().file_system.is_none());
        assert!(
            VolumeHint::new("X", None)
                .with_file_system("  ")
                .file_system
                .is_none()
        );
        assert_eq!(
            VolumeHint::new("X", None)
                .with_file_system("UDF")
                .file_system,
            Some("UDF".to_string())
        );
    }

    // ─── R136：SPTI helper 判型（Mock 快照/TOC/元数据；全部离线，不访问设备）────────

    /// 测试用 SPTI 元数据（helper READ CAPACITY / UDF / BD DI 的来源说明）。
    fn helper_metadata(label: Option<&str>, size: Option<u64>) -> MediaMetadata {
        MediaMetadata {
            label: label.map(str::to_string),
            size_bytes: size,
            disc_type: None,
            disc_type_code: None,
            source: "测试 helper query_standard".to_string(),
        }
    }

    #[test]
    fn toc_kind_from_track_counts_is_pure() {
        assert_eq!(CdTocKind::from_track_counts(3, 0), CdTocKind::AudioOnly);
        assert_eq!(
            CdTocKind::from_track_counts(2, 1),
            CdTocKind::WithDataTracks {
                audio_tracks: 2,
                data_tracks: 1,
            }
        );
        assert_eq!(
            CdTocKind::from_track_counts(0, 2),
            CdTocKind::WithDataTracks {
                audio_tracks: 0,
                data_tracks: 2,
            }
        );
        assert_eq!(CdTocKind::from_track_counts(0, 0), CdTocKind::Blank);
        assert!(CdTocKind::AudioOnly.is_audio_only());
        assert!(!CdTocKind::Blank.is_audio_only());
        assert!(CdTocKind::AudioOnly.summary_zh().contains("全音频轨"));
        assert!(CdTocKind::Blank.summary_zh().contains("无任何轨道"));
        assert!(
            CdTocKind::WithDataTracks {
                audio_tracks: 1,
                data_tracks: 2
            }
            .summary_zh()
            .contains("音频 1 轨 / 数据 2 轨")
        );
    }

    #[test]
    fn spti_snapshot_and_metadata_report_uhd_signal() {
        // BD DI Disc Type=9（真机校准）→ UHD 权威证据。
        let by_code = SptiProbeSnapshot {
            profile: Some(profiles::BD_ROM),
            disc_type_code: Some(9),
            ..SptiProbeSnapshot::default()
        };
        assert!(by_code.reports_uhd_bluray());
        assert!(!SptiProbeSnapshot::default().reports_uhd_bluray());
        let by_name = SptiProbeSnapshot {
            disc_type: Some("BD-ROM UHD".to_string()),
            ..SptiProbeSnapshot::default()
        };
        assert!(by_name.reports_uhd_bluray());

        assert!(!MediaMetadata::default().has_signal());
        assert!(helper_metadata(Some("MOVIE"), None).has_signal());
        assert!(helper_metadata(None, Some(66_000_000_000)).has_signal());
        let uhd_metadata = MediaMetadata {
            disc_type: Some("BD-ROM UHD".to_string()),
            ..MediaMetadata::default()
        };
        assert!(uhd_metadata.reports_uhd_bluray());
    }

    #[test]
    fn helper_profile_zero_is_no_media_without_volume_io() {
        // helper GET CONFIGURATION 返回 0x0000（空托盘）→ 直接 Unknown，不查卷标/TOC。
        let backend = MockBackend::with_profile(Ok(profiles::NO_CURRENT_PROFILE)).with_volume(
            fs_probe(readable("SHOULD_NOT_BE_READ", "UDF", Some(25_000_000_000))),
        );
        let info = classify_with_backend(&backend, 'f');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert_eq!(info.detection, DetectionSource::Unknown);
        assert!(info.detail.contains("0x0000"), "{}", info.detail);
        assert!(info.detail.contains("无介质"), "{}", info.detail);
        assert_eq!(backend_calls(&backend), vec!["profile"]);
    }

    #[test]
    fn helper_bd_di_disc_type_nine_is_authoritative_uhd() {
        // BD DI Disc Type=9（BD-ROM UHD）：即使没有容量/文件系统，也判 UHD（权威证据）。
        let metadata = MediaMetadata {
            disc_type: Some("BD-ROM UHD".to_string()),
            disc_type_code: Some(9),
            ..helper_metadata(None, None)
        };
        let backend = MockBackend::with_profile(Ok(profiles::BD_ROM))
            .with_volume(VolumeProbe::NoFilesystem(VolumeHint::default()))
            .with_metadata(metadata);
        let info = classify_with_backend(&backend, 'e');
        assert_eq!(info.kind, DiscKind::UhdBluRay);
        assert_eq!(info.detection, DetectionSource::Spti);
        assert!(info.detail.contains("BD DI Disc Type=9"), "{}", info.detail);
        assert!(
            info.detail.contains("READ DISC STRUCTURE"),
            "{}",
            info.detail
        );
    }

    #[test]
    fn helper_metadata_fills_label_and_capacity_when_filesystem_unreadable() {
        // 文件系统未挂载：卷标/容量由 helper READ CAPACITY/UDF 补齐，detail 标注来源。
        let backend = MockBackend::with_profile(Ok(profiles::BD_ROM))
            .with_volume(VolumeProbe::NoFilesystem(VolumeHint::default()))
            .with_metadata(helper_metadata(Some("UHD_MOVIE"), Some(66_000_000_000)));
        let info = classify_with_backend(&backend, 'e');
        assert_eq!(info.kind, DiscKind::UhdBluRay);
        assert_eq!(info.label, "UHD_MOVIE");
        assert_eq!(info.size_bytes, Some(66_000_000_000));
        assert!(
            info.detail.contains("测试 helper query_standard"),
            "{}",
            info.detail
        );
        assert!(info.detail.contains("66.0 GB"), "{}", info.detail);
    }

    #[test]
    fn cd_toc_audio_only_is_audio_cd_with_real_source() {
        // CD 家族 profile + TOC 全音频轨 → Audio CD；detail 必须标注 TOC 实际来源。
        let backend = MockBackend::with_profile(Ok(profiles::CD_ROM))
            .with_toc(Ok(Some(CdTocProbe::new(
                CdTocKind::AudioOnly,
                "READ_TOC_EX(Format 0)",
            ))))
            .with_volume(fs_probe(readable(
                "SHOULD_NOT_BE_READ",
                "CDFS",
                Some(700_000_000),
            )));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::AudioCd);
        assert_eq!(info.detection, DetectionSource::Spti);
        assert_eq!(info.label, "");
        assert_eq!(info.size_bytes, None);
        assert!(
            info.detail.contains("来源：READ_TOC_EX(Format 0)"),
            "{}",
            info.detail
        );
        assert!(info.detail.contains("全音频轨"), "{}", info.detail);
        // Audio CD 无文件系统：绝不查卷标（会起转/弹窗）。
        assert_eq!(backend_calls(&backend), vec!["profile", "read_toc"]);
    }

    #[test]
    fn cd_toc_data_tracks_is_data_cd() {
        let backend = MockBackend::with_profile(Ok(profiles::CD_ROM))
            .with_toc(Ok(Some(CdTocProbe::new(
                CdTocKind::WithDataTracks {
                    audio_tracks: 2,
                    data_tracks: 1,
                },
                "READ_TOC_EX(Format 0)",
            ))))
            .with_volume(fs_probe(readable("MIXED_CD", "CDFS", Some(700_000_000))));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::Data);
        assert_eq!(info.detection, DetectionSource::Spti);
        assert_eq!(info.label, "MIXED_CD");
        assert_eq!(info.size_bytes, Some(700_000_000));
        assert!(
            info.detail.contains("音频 2 轨 / 数据 1 轨"),
            "{}",
            info.detail
        );
        assert!(info.detail.contains("Enhanced CD"), "{}", info.detail);
        assert_eq!(
            backend_calls(&backend),
            vec!["profile", "read_toc", "volume"]
        );
    }

    #[test]
    fn cd_toc_blank_is_blank_writable_media() {
        // TOC 无任何轨道 → 空白可写介质（不是 Audio CD，也不是数据 CD）。
        let backend = MockBackend::with_profile(Ok(profiles::CD_RW)).with_toc(Ok(Some(
            CdTocProbe::new(CdTocKind::Blank, "READ_TOC_EX(Format 1)"),
        )));
        let info = classify_with_backend(&backend, 'g');
        assert_eq!(info.kind, DiscKind::BlankMedia);
        assert!(info.kind.is_blank());
        assert_eq!(info.detection, DetectionSource::Spti);
        assert!(info.detail.contains("空白可写介质"), "{}", info.detail);
        assert!(info.detail.contains("不是 Audio CD"), "{}", info.detail);
        assert_eq!(backend_calls(&backend), vec!["profile", "read_toc"]);
    }

    #[test]
    fn cd_toc_failure_stays_unknown_within_cd_family() {
        // TOC 读取失败（如 USB 桥不实现 READ TOC）：CD 家族内 Unknown + 原因，不猜卷标。
        let backend = MockBackend::with_profile(Ok(profiles::CD_ROM))
            .with_toc(Err(device_error("READ TOC 超时")))
            .with_volume(fs_probe(readable(
                "BLU-RAY_MOVIE",
                "UDF",
                Some(25_000_000_000),
            )));
        let info = classify_with_backend(&backend, 'd');
        assert_eq!(info.kind, DiscKind::Unknown);
        assert_eq!(info.detection, DetectionSource::Unknown);
        assert!(info.detail.contains("READ TOC 失败"), "{}", info.detail);
        assert!(info.detail.contains("CD 家族"), "{}", info.detail);
        assert_eq!(backend_calls(&backend), vec!["profile", "read_toc"]);
    }

    #[test]
    fn helper_unavailable_falls_back_without_device_probe() {
        // helper 不可用（UAC 取消/超时）：不查 TOC/元数据，直接文件系统回退 + 真实原因。
        for reason in [uac_cancelled_reason(), helper_timeout_reason()] {
            let mut backend = MockBackend::fs_only(fs_probe(
                readable("UHD_DISC", "UDF", Some(66_000_000_000)).with_bdmv_index(),
            ));
            backend.profile = Err(ProbeError::NotAvailable(reason.clone()));
            let info = classify_with_backend(&backend, 'f');
            assert_eq!(info.kind, DiscKind::UhdBluRay);
            assert_eq!(info.detection, DetectionSource::VolumeFallback);
            assert!(info.detail.contains("SPTI 直通不可用"), "{}", info.detail);
            assert!(info.detail.contains(&reason), "{}", info.detail);
            assert!(info.detail.contains("文件系统回退"), "{}", info.detail);
            // 只查 profile + volume；不碰 TOC/元数据（不打开设备）。
            assert_eq!(backend_calls(&backend), vec!["profile", "volume"]);
        }
    }
}
