//! 光盘识别与插盘事件（M1 骨架；**R51 起识别走免管理员只读文件系统回退**）。
//!
//! 实现要点：
//! - 盘符枚举：[`drives::enumerate_drives`] 用 `GetLogicalDrives` + `GetDriveType(DRIVE_CDROM)`，
//!   **只枚举盘符，不打开设备、不读盘**；测试/自动启动路径**不得调用**（用户可能正在抓盘）。
//! - 类型识别：R51 起默认用 [`fs_backend::RealFsBackend`]（`GetVolumeInformationW` +
//!   `GetDiskFreeSpaceExW` + `std::fs::metadata` 只 stat 结构标记）。`disc_probe_drive` 可在已挂载
//!   卷限长读取 PS1/PS2 的启动配置与文件头。SPTI `GET CONFIGURATION`（profile）等设备命令 R136 起经提权
//!   `blushift-drive-helper.exe` 的只读 `query_standard` 接线（仅用户显式识别且调用方允许
//!   SPTI 时）；CD-DA 的 `READ TOC` 仍走免提权 Win32 通道。判型细节：BDMV 结构 → BD/UHD（容量 ≥55 GB
//!   升 UHD）、VIDEO_TS 结构 → DVD、Audio CD 仅能在无文件系统 + 容量/卷标佐证时给候选。
//! - 插盘/弹盘：`WM_DEVICECHANGE`——**隐藏顶层窗口**（message-only 窗口收不到广播）接收
//!   `DBT_DEVTYP_VOLUME` 换盘广播，`RegisterDeviceNotificationW(GUID_DEVINTERFACE_CDROM)` 仅
//!   补充硬件拔插（`DBT_DEVTYP_VOLUME` 不能注册接口通知）；不用 WMI 轮询（慢且可能扰动光驱）。
//!   R56 起实际接线为廉价轮询 watcher（[`watcher::DiscWatcher`]，由 `lib.rs::setup` 启动，
//!   变化经 `disc://event` 推给前端）；上面的 `WM_DEVICECHANGE` 隐藏窗口方案保留为可选优化。
//! - 识别结果交给上层决定驱动模式与 UI 路由。
//! - 光驱身份：[`inquiry`] 提供 SCSI `INQUIRY` 响应解析（纯函数；复用 `scsi::pioneer` 的单一
//!   解析实现），用于诊断与 MakeMKV `DRV` 行「盘符 ↔ disc index」匹配的第二重校验。
//!
//! 安全边界：真实设备入口（盘符枚举 `enumerate_drives`、卷/文件系统查询
//! `fs_backend::RealFsBackend`）只在用户显式操作时调用；单元测试只用纯函数 /
//! `MockBackend` / Mock `FsVolumeQuery`，**不访问真实光驱**。

// M1 接线（commands.rs / disc_router）之前，本模块大量 API 在 crate 内尚无调用者；
// 逐项 allow 会淹没有用信息，暂时保留模块级 allow。**M1 接线完成后应收敛为逐项 allow 或移除。**
#![allow(dead_code)]

pub mod bdmt;
pub mod classify;
pub mod drives;
pub mod fs_backend;
pub mod inquiry;
/// R110：抓取页逐轨画面缩略图（单 mpv 会话抽帧 + 缓存 + 设备租约）。
pub mod thumbnail;
pub mod watcher;

use serde::{Serialize, Serializer};

// 对外重导出光盘识别所用的类型和函数。
#[allow(unused_imports)]
pub use classify::{
    DiscProbeBackend, PlayStation, ProbeError, StructureMarkers, VolumeHint, VolumeProbe,
    classify_drive, classify_with_backend,
};
#[allow(unused_imports)]
pub use drives::{drive_root, enumerate_drives};
#[allow(unused_imports)]
pub use fs_backend::{FsVolumeQuery, RealFsBackend, Win32FsVolumeQuery};
#[allow(unused_imports)]
pub use watcher::{DeviceWatcher, DiscEventSender, event_channel};

/// 光盘类型（扩展占位；M1 由 `classify` 填充）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DiscKind {
    /// 数据盘（数据 CD/DVD/BD 数据区；也可能是已录制盘）。
    Data,
    /// 纯音频 CD（CD-DA；只能由 TOC/SPTI 判定，容量启发式无法区分）。
    AudioCd,
    /// DVD-Video / DVD 数据盘。
    Dvd,
    /// 蓝光（BD-ROM / BD-J / HDMV）。
    BluRay,
    /// UHD 蓝光（AACS2；实时解密依赖 LibMMBD/LibreDrive）。
    UhdBluRay,
    /// 空白/未写入的可写介质（R78：空白 CD-RW 等；无音轨、非视频盘）。
    BlankMedia,
    /// 未知/无法判定（无介质、识别失败；不得猜测成具体类型）。
    Unknown,
}

impl DiscKind {
    /// 稳定小写标识（日志/持久化用；serde 用 camelCase）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::AudioCd => "audio_cd",
            Self::Dvd => "dvd",
            Self::BluRay => "blu_ray",
            Self::UhdBluRay => "uhd_blu_ray",
            Self::BlankMedia => "blank_media",
            Self::Unknown => "unknown",
        }
    }

    /// 中文标签（UI 用）。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Data => "数据盘",
            Self::AudioCd => "Audio CD",
            Self::Dvd => "DVD",
            Self::BluRay => "蓝光",
            Self::UhdBluRay => "UHD 蓝光",
            Self::BlankMedia => "空白可写介质",
            Self::Unknown => "未知",
        }
    }

    /// 是否视频光盘（DVD/BD/UHD；决定「播放菜单/视频抓取」入口）。
    pub fn is_video_disc(self) -> bool {
        matches!(self, Self::Dvd | Self::BluRay | Self::UhdBluRay)
    }

    /// 是否蓝光家族（BD/UHD；决定 LibMMBD/AACS 相关提示）。
    pub fn is_bluray_family(self) -> bool {
        matches!(self, Self::BluRay | Self::UhdBluRay)
    }

    /// 是否空白/未写入的可写介质（R78；UI 应提示「先写入音频 CD 或换盘」）。
    pub fn is_blank(self) -> bool {
        matches!(self, Self::BlankMedia)
    }
}

impl Default for DiscKind {
    fn default() -> Self {
        Self::Unknown
    }
}

/// 识别依据（诊断/降级提示用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum DetectionSource {
    /// SPTI 设备命令判型（权威；`GET CONFIGURATION` 等经提权 helper，CD 家族辅以免提权
    /// `READ TOC`）。
    ///
    /// R136 起经提权 `blushift-drive-helper.exe` 的只读 `query_standard` 接线：仅用户
    /// 显式「识别盘片」且调用方允许 SPTI（`allowSpti=true`）时产生；helper 不可用/UAC
    /// 取消/超时/自动路径一律回退 [`DetectionSource::VolumeFallback`]。
    Spti,
    /// 免管理员文件系统回退（卷信息/结构标记/容量启发式，可能误判；R51 默认路径）。
    VolumeFallback,
    /// 未取得任何依据（默认值；`DiscInfo::kind` 通常为 Unknown）。
    #[default]
    Unknown,
}

impl DetectionSource {
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Spti => "SPTI",
            Self::VolumeFallback => "文件系统回退",
            Self::Unknown => "未识别",
        }
    }
}

/// 把内部盘符/槽位序列化为对外 IPC 字符串。
///
/// Windows：`'F'` → `"F"`（与桌面/既有 JSON 契约逐字一致）；
/// Linux：`'0'` → `"sr0"`、`'a'` → `"sr10"`（`blushift_core::linux_sys` 单一真值源）。
pub(super) fn serialize_drive_letter<S>(slot: &char, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    #[cfg(target_os = "linux")]
    {
        let slot = crate::linux_hw::normalize_slot_char(*slot).unwrap_or(*slot);
        serializer.serialize_str(&blushift_core::linux_sys::drive_id_for_slot(slot))
    }
    #[cfg(not(target_os = "linux"))]
    {
        serializer.serialize_char(*slot)
    }
}

/// 一张光盘的基本信息（不含内容解析；识别失败不阻塞其它功能）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscInfo {
    /// 内部盘符/槽位（Windows 大写 A-Z；Linux `'0'..='9'` / `'a'..='z'`）。
    ///
    /// 对外 JSON `driveLetter` 经 [`serialize_drive_letter`] 输出为 Windows `"F"` /
    /// Linux `"sr0"`（不改变内部 `char` 槽位，避免大小写/字母数字混淆）。
    #[serde(serialize_with = "serialize_drive_letter")]
    pub drive_letter: char,
    /// 光盘类型。
    pub kind: DiscKind,
    /// 仅在盘片结构可确认时附带平台提示；旧客户端仍按数据盘处理。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_station: Option<PlayStation>,
    /// 卷标（无文件系统/Audio CD 时为空串）。
    pub label: String,
    /// 容量（字节；未知/无介质为 `None`）。
    pub size_bytes: Option<u64>,
    /// 识别依据。
    pub detection: DetectionSource,
    /// 诊断详情（降级原因/profile 等，面向日志与 UI 提示）。
    pub detail: String,
}

impl DiscInfo {
    /// 构造最小结果（其余字段用默认值）。
    ///
    /// - Windows：盘符统一大写（前端 JSON 只应看到 `"F"`，不能出现 `"f"`/`"F"` 混用）；
    /// - Linux：槽位 `'0'..='9'` / `'a'..='z'` 原样保留；大写字母是 Windows 盘符，
    ///   同样原样保留（**绝不**把 `'F'` 折叠成 `'f'` = `sr15`）。
    pub fn new(drive_letter: char, kind: DiscKind) -> Self {
        #[cfg(target_os = "linux")]
        let drive_letter =
            crate::linux_hw::normalize_slot_char(drive_letter).unwrap_or(drive_letter);
        #[cfg(not(target_os = "linux"))]
        let drive_letter = drive_letter.to_ascii_uppercase();
        Self {
            drive_letter,
            kind,
            play_station: None,
            label: String::new(),
            size_bytes: None,
            detection: DetectionSource::Unknown,
            detail: String::new(),
        }
    }

    /// 附加卷标。
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// 附加容量。
    pub fn with_size(mut self, size_bytes: Option<u64>) -> Self {
        self.size_bytes = size_bytes;
        self
    }

    /// 附加识别依据。
    pub fn with_detection(mut self, detection: DetectionSource) -> Self {
        self.detection = detection;
        self
    }

    /// 附加诊断详情。
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    /// 盘符根路径（`'F'` → `"F:\\"`）。
    pub fn drive_root(&self) -> Option<String> {
        drives::drive_root(self.drive_letter)
    }
}

/// 插盘/弹盘事件（由 [`watcher`] 线程通过 Tauri event 推给前端；M1 接线）。
///
/// 序列化形如 `{"type":"inserted","data":{...}}`（事件名 [`DiscEvent::name`] 单独用于
/// `app.emit`，不进入载荷）；前端按 `type` 字段分支即可，两层标签均有单测锁定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "camelCase")]
pub enum DiscEvent {
    /// 插入/换盘（已尽力识别；识别失败时 `kind = Unknown` 并带 detail）。
    Inserted(DiscInfo),
    /// 弹出/移除（盘符）。
    Removed(char),
}

impl DiscEvent {
    /// 事件名称（Tauri `emit` 用）。
    pub fn name(&self) -> &'static str {
        match self {
            Self::Inserted(_) => "disc://inserted",
            Self::Removed(_) => "disc://removed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_kind_helpers_and_labels() {
        assert!(DiscKind::Dvd.is_video_disc());
        assert!(DiscKind::BluRay.is_video_disc());
        assert!(DiscKind::UhdBluRay.is_video_disc());
        assert!(!DiscKind::AudioCd.is_video_disc());
        assert!(!DiscKind::Data.is_video_disc());
        assert!(DiscKind::UhdBluRay.is_bluray_family());
        assert!(!DiscKind::Dvd.is_bluray_family());
        assert_eq!(DiscKind::default(), DiscKind::Unknown);
        assert_eq!(DiscKind::AudioCd.as_str(), "audio_cd");
        assert_eq!(DiscKind::UhdBluRay.label_zh(), "UHD 蓝光");
        assert_eq!(DetectionSource::default(), DetectionSource::Unknown);
        assert_eq!(DetectionSource::Spti.label_zh(), "SPTI");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn disc_info_builder_and_drive_root() {
        let info = DiscInfo::new('f', DiscKind::Dvd)
            .with_label("MOVIE")
            .with_size(Some(4_700_000_000))
            .with_detection(DetectionSource::Spti)
            .with_detail("profile 0x0010");
        // Minor：构造器统一大写，避免前端收到 "f"/"F" 不一致。
        assert_eq!(info.drive_letter, 'F');
        assert_eq!(info.drive_root(), Some(r"F:\".to_string()));
        assert_eq!(info.kind, DiscKind::Dvd);
        assert_eq!(info.label, "MOVIE");
        assert_eq!(info.size_bytes, Some(4_700_000_000));

        let invalid = DiscInfo::new('1', DiscKind::Unknown);
        assert_eq!(invalid.drive_root(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_disc_info_serializes_sr_drive_id() {
        // Linux 槽位：'a' = sr10，对外 JSON 为 "sr10"（不是单字符）。
        let info = DiscInfo::new('a', DiscKind::Dvd).with_label("MOVIE");
        assert_eq!(info.drive_letter, 'a');
        assert_eq!(info.drive_root(), Some("/dev/sr10".to_string()));
        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(value["driveLetter"], "sr10");

        // 大写 'A' 是 Windows 盘符：不得折叠成 'a' = sr10。
        let windows = DiscInfo::new('A', DiscKind::Dvd);
        assert_eq!(windows.drive_letter, 'A');
        assert_eq!(windows.drive_root(), Some(r"A:\".to_string()));
        let value = serde_json::to_value(&windows).unwrap();
        assert_eq!(value["driveLetter"], "A");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn disc_info_serializes_camel_case_and_char_as_string() {
        let info = DiscInfo::new('F', DiscKind::UhdBluRay)
            .with_label("MOVIE")
            .with_size(Some(66_000_000_000))
            .with_detection(DetectionSource::Spti)
            .with_detail("profile 0x0040");
        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(value["driveLetter"], "F");
        assert_eq!(value["kind"], "uhdBluRay");
        assert_eq!(value["detection"], "spti");
        assert_eq!(value["sizeBytes"], 66_000_000_000u64);
    }

    #[test]
    fn disc_event_serialization_shape_and_names() {
        let inserted = DiscEvent::Inserted(DiscInfo::new('F', DiscKind::BluRay));
        let value = serde_json::to_value(&inserted).unwrap();
        assert_eq!(value["type"], "inserted");
        assert_eq!(value["data"]["kind"], "bluRay");
        assert_eq!(inserted.name(), "disc://inserted");

        let removed = DiscEvent::Removed('F');
        let value = serde_json::to_value(&removed).unwrap();
        assert_eq!(value["type"], "removed");
        assert_eq!(value["data"], "F");
        assert_eq!(removed.name(), "disc://removed");
    }
}
