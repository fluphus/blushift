//! 插盘/弹盘事件（`WM_DEVICECHANGE`）——**骨架 + 纯逻辑**，M1 之前不启动监听。
//!
//! ## 为什么不用 WMI 轮询
//! WMI `Win32_CDROMDrive` 轮询慢、需要 COM、且可能触发设备 I/O；插盘事件用窗口消息
//! `WM_DEVICECHANGE`（设备到达/移除广播）即可，零轮询、零读盘。
//!
//! ## Win32 事实与三条设计约束（R19 审查 Blocking 修正）
//!
//! 1. **监听窗口必须是隐藏的顶层窗口，不能用 `HWND_MESSAGE`**：message-only 窗口不接收
//!    广播消息，而 SATA 光驱的托盘插/弹盘只在**顶层窗口**收到
//!    `WM_DEVICECHANGE`（`DBT_DEVTYP_VOLUME` + `DBTF_MEDIA`）→ 旧设计完全收不到插盘。
//!    改为 `CreateWindowExW(0, class, ..., parent = NULL, 不设 WS_VISIBLE)` 的隐藏顶层窗口
//!    （不显示、不抢焦点，但仍能收到广播）。
//! 2. **`RegisterDeviceNotificationW` 不支持 `DBT_DEVTYP_VOLUME`**（传入该 devicetype 会失败），
//!    且 `GUID_DEVINTERFACE_CDROM` 接口通知只在**光驱硬件热插拔**（SATA 控制器/USB 桥接盒
//!    接入/移除）时触发，**不会在换盘时触发**。因此两者职责分离：
//!    - 换盘/插弹盘：隐藏顶层窗口的 `WM_DEVICECHANGE` + `DBT_DEVTYP_VOLUME`（`DBTF_MEDIA`）；
//!    - 光驱硬件拔插：`RegisterDeviceNotificationW(GUID_DEVINTERFACE_CDROM)`（可选补充）。
//! 3. **禁止跨线程 `DestroyWindow`**：Win32 只允许创建窗口的线程销毁窗口；主线程 `Drop`
//!    调用会返回 `ERROR_ACCESS_DENIED(5)` → 窗口泄漏，且配合 `PostThreadMessageW(WM_QUIT)`
//!    容易死锁。清理必须 Post 到监听线程、由该线程的 `WndProc` 执行。
//!
//! ## M1 实现步骤（本任务只写设计，不引入 `windows` crate、不改 Cargo.toml）
//!
//! 1. 独立线程（`std::thread::spawn`）：`RegisterClassW` → `CreateWindowExW`（顶层、隐藏）→
//!    `RegisterDeviceNotificationW(hwnd, &DEV_BROADCAST_DEVICEINTERFACE_W{ dbcc_size,
//!    dbcc_devicetype = DBT_DEVTYP_DEVICEINTERFACE(5), dbcc_classguid = GUID_DEVINTERFACE_CDROM },
//!    DEVICE_NOTIFY_WINDOW_HANDLE(0))`（**仅**硬件拔插通知；不要传 `DBT_DEVTYP_VOLUME`）；
//! 2. `GetMessageW` 消息循环（不占用主线程/不阻塞 Tauri）；
//! 3. 收 `WM_DEVICECHANGE`（0x0219）：
//!    - `wParam` 是 `WPARAM`（x64 为 `usize`），必须经 [`parse_device_change`] 用 `usize`
//!      解析，**禁止截断成 u32**（高位非零的值可能被误当成 `0x8000`）；
//!    - `lParam` 可能为 NULL（`DBT_DEVNODES_CHANGED`/部分事件不带结构），**先判空**再按
//!      `DBT_DEVTYP_*` 分派；
//!    - `DBT_DEVTYP_VOLUME`（`DEV_BROADCAST_VOLUME`）：用 [`volume_change_letters`] 过滤——
//!      要求 `dbcv_flags & DBTF_MEDIA != 0`（真正的介质变化；排除设备挂载）、
//!      `dbcv_flags & DBTF_NET == 0`（排除网络盘，避免对 UNC 发起 SPTI 探测）、
//!      并把 `dbcv_unitmask` 经 `GetDriveTypeW` 过滤后只保留光驱盘符；
//!    - `DBT_DEVTYP_DEVICEINTERFACE`（`DEV_BROADCAST_DEVICEINTERFACE_W`）：用
//!      [`is_cdrom_interface`] 校验 `dbcc_classguid == GUID_DEVINTERFACE_CDROM`，只用于
//!      硬件到达/移除的补充信号（**不用于换盘**）；
//!    - `DBT_DEVICEARRIVAL(0x8000)`：等 500–1000 ms 让盘稳定 → 调
//!      [`super::classify::classify_drive`]（R51 起免管理员文件系统回退）→ [`DiscEvent::Inserted`]；
//!    - `DBT_DEVICEREMOVECOMPLETE(0x8004)`：对过滤后的盘符发 [`DiscEvent::Removed`]；
//!    - 其它 wParam/lParam 忽略；
//!    - 事件经 [`DiscEventSender`] 送到 Tauri 层（`app.emit(event.name(), event)`）。
//! 4. 线程清理协议（**必须同线程**，R19 审查 Blocking 修正）：
//!    - `Drop`（任意线程）只做 `PostMessageW(hwnd, WM_CLOSE, 0, 0)`，然后
//!      `JoinHandle::join()` 等监听线程退出；**不得**在 `Drop` 里调 `DestroyWindow`/
//!      `UnregisterDeviceNotificationW`；
//!    - 监听线程 `WndProc` 收到 `WM_CLOSE` 后**顺序**执行：
//!      `UnregisterDeviceNotificationW(hNotify)` → `DestroyWindow(hwnd)` → `PostQuitMessage(0)`；
//!    - `GetMessageW` 返回 0 → 线程退出；窗口已销毁时 `PostMessageW` 失败无害，`Drop` 仍 join。
//! 5. **不得在 App 启动时自动运行**：M1 光驱窗口验证后再接线，且用户抓盘期间禁用/延后。
//!
//! 本任务提供的可测部分：wParam 解析、`DBT_DEVTYP_VOLUME` 的介质/光驱过滤、
//! `GUID_DEVINTERFACE_CDROM` 校验、`unitmask → 盘符`、事件通道；**不创建窗口、不调用 Win32**。
//!
//! ## R56：`disc://event` 轮询 watcher 已接线（本文件后半部分）
//!
//! 真机验证前不引入 `WM_DEVICECHANGE` 窗口线程（上面的设计仍保留为 M1 之后的可选优化），
//! R56 改用**廉价轮询 + 变化时才完整识别**的接线方式，避免空托盘反复起转：
//!
//! 1. 后台线程每 [`WATCH_INTERVAL`]（2s）做一次**廉价快照**：`GetLogicalDrives` +
//!    `GetDriveTypeW` 找光驱盘符，再对每个光驱根做一次 `GetFileAttributesW("X:\\")`
//!    （只判断「有无介质/文件系统是否就绪」，**不读卷标/容量/结构**）；
//! 2. 只有介质状态发生变化（插入/弹出/盘符消失）或「类型未识别需要重试」时，才调用
//!    后台完整识别（R51 免管理员文件系统回退：卷标/容量/
//!    BDMV 结构；**不打开光驱设备**——R84 WARN1 起固定使用
//!    `fs_backend::RealFsBackend::volume_only()`，R78 的 TOC/profile 介质提示设备探测只
//!    保留给用户显式 `disc_probe_drive`（持有 Probe 租约）；后台路径不抢忙盘、不干扰播放/抓取）；
//! 3. 变化经 Tauri `emit("disc://event", DiscChangeEvent)` 推给前端（payload：
//!    `{kind:"inserted"|"ejected"|"updated", drive, discKind?, label?, at}`）；
//! 4. 启动时的首帧只建立基线（不补发「启动前已插入」事件，避免启动风暴）；空托盘/
//!    设备被播放/抓取独占导致的查询失败**不会**被当成弹出（见 [`MediaPresence`] 语义）。
//!
//! 全部判定逻辑（`DiscWatcherCore`）是**纯逻辑**，单测注入 `DiscProbe` Mock，不访问真实光驱；
//! 生产实现 [`Win32DiscProbe`] 只在应用启动时由 `lib.rs` 拉起一次，退出时停止。

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::drives;
use super::fs_backend::{ERROR_DEVICE_NOT_CONNECTED, ERROR_INVALID_FUNCTION, ERROR_NOT_READY};
use super::fs_backend::{ERROR_NOT_SUPPORTED, ERROR_UNRECOGNIZED_VOLUME};
use super::{DiscEvent, DiscInfo, DiscKind};
use crate::drive_lease::DriveLeaseManager;

/// 窗口消息 `WM_DEVICECHANGE`。
pub const WM_DEVICECHANGE: u32 = 0x0219;
/// 窗口消息 `WM_CLOSE`（Drop → 监听线程的同线程清理信号，见模块文档 §4）。
pub const WM_CLOSE: u32 = 0x0010;
/// 设备到达（插盘）事件码（`WM_DEVICECHANGE` 的 wParam）。
pub const DBT_DEVICEARRIVAL: usize = 0x8000;
/// 设备移除完成（弹盘）事件码（`WM_DEVICECHANGE` 的 wParam）。
pub const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;
/// 设备类型：卷（`DEV_BROADCAST_VOLUME`）。
pub const DBT_DEVTYP_VOLUME: u32 = 0x0002;
/// 设备类型：设备接口（`DEV_BROADCAST_DEVICEINTERFACE`）。
pub const DBT_DEVTYP_DEVICEINTERFACE: u32 = 0x0005;
/// 卷广播标志：介质变化（`DEV_BROADCAST_VOLUME.dbcv_flags: WORD`）。
pub const DBTF_MEDIA: u16 = 0x0001;
/// 卷广播标志：网络卷（必须排除，避免对网络盘发起探测）。
pub const DBTF_NET: u16 = 0x0002;
/// `RegisterDeviceNotificationW` 的通知模式：窗口句柄。
pub const DEVICE_NOTIFY_WINDOW_HANDLE: u32 = 0;
/// 光驱设备接口 GUID（`GUID_DEVINTERFACE_CDROM`）。
pub const GUID_DEVINTERFACE_CDROM: &str = "{53f56308-b6bf-11d0-94f2-00a0c91efb8b}";

/// `WM_DEVICECHANGE` 的 wParam 语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceChangeKind {
    /// 设备到达（DBT_DEVICEARRIVAL）。
    Arrival,
    /// 设备移除完成（DBT_DEVICEREMOVECOMPLETE）。
    RemoveComplete,
    /// 其它/我们不关心的事件（`DBT_DEVNODES_CHANGED`/`DBT_DEVICEQUERYREMOVE` 等）。
    Other(usize),
}

/// 解析 `WM_DEVICECHANGE` 的 wParam（纯函数）。
///
/// `wParam` 是 `WPARAM`：x64 为 64 位 `usize`。**禁止**先强转 `u32`（高位非零的值会误命中
/// `0x8000`）；比较一律按 `usize` 进行。
pub fn parse_device_change(wparam: usize) -> DeviceChangeKind {
    match wparam {
        DBT_DEVICEARRIVAL => DeviceChangeKind::Arrival,
        DBT_DEVICEREMOVECOMPLETE => DeviceChangeKind::RemoveComplete,
        other => DeviceChangeKind::Other(other),
    }
}

/// `DEV_BROADCAST_VOLUME.dbcv_unitmask` → 盘符列表（纯函数；bit0 = A:）。
pub fn volume_letters(unitmask: u32) -> Vec<char> {
    drives::letters_from_mask(unitmask)
}

/// 判断 `DEV_BROADCAST_*` 头里的设备类型是否与光驱相关（低层原始判断，纯函数）。
///
/// 注意：这是**必要非充分**条件；`DBT_DEVTYP_VOLUME` 还要校验 [`is_media_change`]，
/// 设备接口还要校验 [`is_cdrom_interface`] 的 GUID，不能单用本函数派发事件。
pub fn is_disc_device_type(devicetype: u32) -> bool {
    devicetype == DBT_DEVTYP_DEVICEINTERFACE || devicetype == DBT_DEVTYP_VOLUME
}

/// `DEV_BROADCAST_VOLUME` 是否是「光盘介质变化」事件（纯函数）。
///
/// 要求：volume 类型 + `DBTF_MEDIA`（真正的介质插入/弹出，而非设备挂载/卷变更）
/// 且不是 `DBTF_NET`（网络盘不触发光盘探测）。
pub fn is_media_change(devicetype: u32, dbcv_flags: u16) -> bool {
    devicetype == DBT_DEVTYP_VOLUME
        && (dbcv_flags & DBTF_MEDIA) != 0
        && (dbcv_flags & DBTF_NET) == 0
}

/// `DEV_BROADCAST_VOLUME` → 受影响的光驱盘符（纯函数，测试注入 `drive_type`）。
///
/// 过滤链：设备类型/介质标志（[`is_media_change`]）→ `unitmask` → 只保留光驱
/// （复用 [`drives::cdrom_letters_from_mask`]，生产路径传 `drives::real_drive_type`）。
/// 这样 U 盘/移动硬盘/网络盘（`DBTF_NET`）不会误触发光盘事件与 SPTI 探测。
pub fn volume_change_letters(
    devicetype: u32,
    dbcv_flags: u16,
    unitmask: u32,
    mut drive_type: impl FnMut(char) -> u32,
) -> Vec<char> {
    if !is_media_change(devicetype, dbcv_flags) {
        return Vec::new();
    }
    drives::cdrom_letters_from_mask(unitmask, &mut drive_type)
}

/// `DEV_BROADCAST_DEVICEINTERFACE_W` 是否指向光驱接口（GUID 校验，纯函数）。
///
/// 只接受 `DBT_DEVTYP_DEVICEINTERFACE` 且 `dbcc_classguid` 等于
/// [`GUID_DEVINTERFACE_CDROM`]（大小写不敏感；用于硬件拔插通知，不用于换盘）。
pub fn is_cdrom_interface(devicetype: u32, class_guid: &str) -> bool {
    devicetype == DBT_DEVTYP_DEVICEINTERFACE
        && class_guid
            .trim()
            .eq_ignore_ascii_case(GUID_DEVINTERFACE_CDROM)
}

/// 事件发送端（可克隆，交给监听线程；不依赖 Tauri 类型，便于单测）。
#[derive(Debug, Clone)]
pub struct DiscEventSender {
    sender: Sender<DiscEvent>,
}

impl DiscEventSender {
    /// 发送事件；接收端已 drop 时返回 `false`（监听线程据此停止）。
    pub fn send(&self, event: DiscEvent) -> bool {
        self.sender.send(event).is_ok()
    }

    /// 发送插盘事件。
    pub fn send_inserted(&self, info: super::DiscInfo) -> bool {
        self.send(DiscEvent::Inserted(info))
    }

    /// 发送弹盘事件（盘符统一规范化，避免前端收到 `"f"`/`"F"` 不一致；Linux 槽位
    /// 保持 `'0'..='9'`/`'a'..='z'`，Windows 统一大写）。
    pub fn send_removed(&self, drive_letter: char) -> bool {
        self.send(DiscEvent::Removed(normalize_event_drive(drive_letter)))
    }
}

/// 创建事件通道 `(sender, receiver)`（纯 std，可在无设备环境测试）。
pub fn event_channel() -> (DiscEventSender, Receiver<DiscEvent>) {
    let (sender, receiver) = mpsc::channel();
    (DiscEventSender { sender }, receiver)
}

/// Windows 设备事件监听器（**M1 骨架：不启动线程、不注册设备通知**）。
///
/// M1 实现后本结构持有监听线程 `JoinHandle` 与窗口句柄；`Drop` 按模块文档 §4 的
/// 同线程清理协议执行（`PostMessageW(WM_CLOSE)` + `join()`，不在 Drop 里跨线程
/// `DestroyWindow`/`UnregisterDeviceNotificationW`）。
#[derive(Debug)]
pub struct DeviceWatcher {
    _private: (),
}

impl DeviceWatcher {
    /// 启动监听线程（M1 光驱窗口实现；当前返回 `Unsupported`，**不会触碰任何设备**）。
    ///
    /// 实现要点见模块文档（隐藏顶层窗口 + 卷广播 + 仅 CDROM 接口通知 + 同线程清理）；
    /// 接线时必须由用户显式触发/光驱窗口验证后启用，不得自动启动。
    pub fn start(_events: DiscEventSender) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "WM_DEVICECHANGE watcher 尚未实现（M1 光驱窗口；见 disc/watcher.rs 模块文档）",
        ))
    }

    /// 是否正在监听（骨架恒为 `false`）。
    pub fn is_running(&self) -> bool {
        false
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// R56：`disc://event` 轮询 watcher（廉价探测 + 变化时才完整识别）
// ═══════════════════════════════════════════════════════════════════════════

/// 插/弹盘事件名（前端 `listen("disc://event")`；契约见 `docs/COMMAND-CONTRACT.md`）。
pub const DISC_WATCH_EVENT: &str = "disc://event";
/// 廉价轮询间隔（2s；只有廉价查询，完整识别仅在变化后执行）。
pub const WATCH_INTERVAL: Duration = Duration::from_secs(2);
/// 连续多少次「无介质」样本才确认弹出。
///
/// 2 次（约 4s）：播放/抓取通过 SPTI/libmmbd 独占设备时，根目录查询可能短暂失败；
/// 必须避免把「设备忙」误判成弹盘而中断正在进行的播放/抓取。
const CONFIRM_ABSENT_SAMPLES: u8 = 2;
/// 插入后「类型未识别」的重试间隔（tick 数；2s/tick → 8s）。
const UNKNOWN_RETRY_INTERVAL_TICKS: u64 = 4;
/// 插入后「类型未识别」最多重试次数（文件系统挂载/盘片稳定需要时间）。
const UNKNOWN_RETRY_LIMIT: u8 = 4;
/// Win32 `ERROR_INVALID_DRIVE`（盘符不存在）。
const ERROR_INVALID_DRIVE: u32 = 15;
/// Win32 `INVALID_FILE_ATTRIBUTES`（`GetFileAttributesW` 失败返回值）。
const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;

/// `disc://event` 的事件类型（serde 小写）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DiscChangeKind {
    /// 插入/换盘（已尽力识别；识别失败时 `discKind` 省略）。
    Inserted,
    /// 弹出/移除（盘符消失或介质不再就绪）。
    Ejected,
    /// 同一张盘识别结果更新（插入后文件系统稳定/未知类型重试成功）。
    Updated,
}

impl DiscChangeKind {
    /// 稳定字符串（日志/测试用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inserted => "inserted",
            Self::Ejected => "ejected",
            Self::Updated => "updated",
        }
    }
}

/// `disc://event` 事件载荷。
///
/// ```json
/// { "kind": "inserted", "drive": "F", "discKind": "uhdBluRay", "label": "DISC", "at": "…" }
/// { "kind": "ejected", "drive": "F", "at": "…" }
/// ```
///
/// `discKind`/`label` 仅在 inserted/updated 且识别到可用信号时出现（serde 省略 `None`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscChangeEvent {
    /// 事件类型（判别字段）。
    pub kind: DiscChangeKind,
    /// 光驱盘符/槽位。
    ///
    /// 内部：Windows 大写字母、Linux 小写槽位；对外 JSON：Windows `"F"` / Linux `"sr0"`。
    #[serde(serialize_with = "super::serialize_drive_letter")]
    pub drive: char,
    /// 光盘类型（识别失败/弹出事件省略）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc_kind: Option<DiscKind>,
    /// 卷标（无卷标/无文件系统省略）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// 事件时间（UTC ISO-8601）。
    pub at: String,
}

impl DiscChangeEvent {
    /// 插入事件。
    pub fn inserted(
        drive: char,
        disc_kind: Option<DiscKind>,
        label: Option<String>,
        at: String,
    ) -> Self {
        Self {
            kind: DiscChangeKind::Inserted,
            drive: normalize_event_drive(drive),
            disc_kind,
            label,
            at,
        }
    }

    /// 弹出事件（不带类型/卷标）。
    pub fn ejected(drive: char, at: String) -> Self {
        Self {
            kind: DiscChangeKind::Ejected,
            drive: normalize_event_drive(drive),
            disc_kind: None,
            label: None,
            at,
        }
    }

    /// 更新事件。
    pub fn updated(
        drive: char,
        disc_kind: Option<DiscKind>,
        label: Option<String>,
        at: String,
    ) -> Self {
        Self {
            kind: DiscChangeKind::Updated,
            drive: normalize_event_drive(drive),
            disc_kind,
            label,
            at,
        }
    }
}

/// 廉价探测得到的介质状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaPresence {
    /// 无介质（空托盘/盘符不存在）。
    Absent,
    /// 有介质（文件系统可读，或 Audio CD/未挂载 UDF 这类「有介质但无文件系统」）。
    Present,
    /// 查询失败/设备被独占等**无法判定**：保持上次已确认状态，不产生事件。
    Unknown,
}

/// 单次廉价快照中的一个光驱样本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrivePresence {
    /// 盘符（大小写均可，watcher 内部统一大写）。
    pub drive: char,
    /// 介质状态。
    pub presence: MediaPresence,
}

/// 一次廉价快照（只含光驱盘符 + 介质状态，不含卷标/容量/结构）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresenceSnapshot {
    /// 光驱样本（顺序不敏感）。
    pub drives: Vec<DrivePresence>,
}

/// 已识别的一盘光盘（事件载荷用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscMedia {
    /// 光盘类型。
    pub kind: DiscKind,
    /// 卷标（空串 = 无卷标/无文件系统）。
    pub label: String,
}

impl DiscMedia {
    /// 从分类结果提取事件所需字段（纯映射）。
    pub fn from_info(info: &DiscInfo) -> Self {
        Self {
            kind: info.kind,
            label: info.label.clone(),
        }
    }

    /// 卷标（空白串归一为 `None`，事件载荷省略该字段）。
    pub fn label_opt(&self) -> Option<String> {
        (!self.label.trim().is_empty()).then(|| self.label.clone())
    }
}

/// 状态迁移（emit 前的事件内容）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscTransition {
    /// 迁移类型。
    pub kind: DiscTransitionKind,
    /// 盘符（大写）。
    pub drive: char,
    /// 识别结果（ejected 为 `None`）。
    pub media: Option<DiscMedia>,
}

/// 迁移类型（与 `DiscChangeKind` 一一对应，拆开便于纯逻辑测试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscTransitionKind {
    /// 插入。
    Inserted,
    /// 弹出。
    Ejected,
    /// 识别结果更新。
    Updated,
}

/// 需要完整识别的时机。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassifyReason {
    /// 刚插入（首次识别）。
    Inserted,
    /// 插入后的未知类型重试。
    Refresh,
}

/// 每轮廉价快照后 watcher 要执行的动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatcherAction {
    /// 对该盘做一次完整识别（调用方随后把结果交给
    /// [`DiscWatcherCore::apply_classified`]）。
    Classify {
        /// 盘符（大写）。
        drive: char,
        /// 识别原因（仅诊断/测试用）。
        reason: ClassifyReason,
    },
    /// 直接向前端发事件（弹出不需要识别）。
    Emit(DiscTransition),
}

/// 单个光驱的 watcher 状态。
#[derive(Debug, Clone)]
struct TrackedDrive {
    /// 已确认有介质（弹出需连续多次 Absent 才翻转）。
    confirmed_present: bool,
    /// 连续 Absent 样本计数。
    absent_streak: u8,
    /// 已识别结果（`None` = 本次插入尚未识别完成）。
    media: Option<DiscMedia>,
    /// 已请求识别、等待结果（避免每 tick 重复请求）。
    classify_in_flight: bool,
    /// 剩余重试次数（未知类型）。
    retries_left: u8,
    /// 下次重试的 tick（0 = 不重试）。
    next_retry_tick: u64,
}

impl TrackedDrive {
    fn primed(confirmed_present: bool) -> Self {
        Self {
            confirmed_present,
            absent_streak: 0,
            media: None,
            classify_in_flight: false,
            retries_left: 0,
            next_retry_tick: 0,
        }
    }
}

/// 插/弹盘 watcher 的**纯逻辑**核心（无 Win32/无线程；单测可直接喂快照）。
#[derive(Debug, Default)]
pub struct DiscWatcherCore {
    /// 盘符 → 状态。
    drives: BTreeMap<char, TrackedDrive>,
    /// 是否已收到首帧（首帧只建立基线，不发事件）。
    primed: bool,
}

impl DiscWatcherCore {
    /// 新建（首帧只建立基线）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 是否已经处理过首帧。
    pub fn is_primed(&self) -> bool {
        self.primed
    }

    /// 处理一轮廉价快照，返回本轮需要执行的动作。
    ///
    /// 语义：
    /// - 首帧只建立基线（启动前已插入的盘不发事件，避免启动风暴）；
    /// - `Present`：未确认有介质 → 请求插入识别；已确认且到重试时间 → 请求刷新识别；
    /// - `Absent`：连续 [`CONFIRM_ABSENT_SAMPLES`] 次才确认弹出（防设备忙误报）；
    /// - `Unknown`：保持已确认状态（不产生任何事件）；
    /// - 快照中消失的光驱盘符：有盘时发弹出事件。
    pub fn observe(&mut self, snapshot: &PresenceSnapshot, tick: u64) -> Vec<WatcherAction> {
        let mut actions = Vec::new();
        let mut seen: BTreeSet<char> = BTreeSet::new();
        for sample in &snapshot.drives {
            let Some(drive) = normalize_watch_drive(sample.drive) else {
                continue;
            };
            // R60 Minor 10：同一帧出现重复盘符样本（如 'f' 与 'F'）只处理第一次——旧实现会
            // 在同一帧把 `absent_streak` 累加两次，绕过「连续 2 次无介质才确认弹出」的防抖。
            if !seen.insert(drive) {
                continue;
            }
            if !self.drives.contains_key(&drive) {
                // 首帧（启动时已存在的光驱）：只建立基线，不补发「启动前已插入」。
                // 运行中新出现的光驱（USB 光驱热插拔）：有介质时按插入处理。
                let present = sample.presence == MediaPresence::Present;
                let first_frame = !self.primed;
                let mut tracked = TrackedDrive::primed(present);
                if present && !first_frame {
                    tracked.classify_in_flight = true;
                    actions.push(WatcherAction::Classify {
                        drive,
                        reason: ClassifyReason::Inserted,
                    });
                }
                self.drives.insert(drive, tracked);
                continue;
            }
            // 已确认存在于本帧（上面 just-checked）；用 `get_mut` 取代 `contains_key` + `expect`
            // （R60 Minor 10：生产路径不再残留可 panic 的 expect）。
            let Some(tracked) = self.drives.get_mut(&drive) else {
                continue;
            };
            match sample.presence {
                MediaPresence::Present => {
                    tracked.absent_streak = 0;
                    if !tracked.confirmed_present {
                        // 无介质 → 有介质：插入。清空旧识别结果并请求完整识别。
                        tracked.confirmed_present = true;
                        tracked.media = None;
                        tracked.retries_left = 0;
                        tracked.next_retry_tick = 0;
                        if !tracked.classify_in_flight {
                            tracked.classify_in_flight = true;
                            actions.push(WatcherAction::Classify {
                                drive,
                                reason: ClassifyReason::Inserted,
                            });
                        }
                    } else if !tracked.classify_in_flight
                        && tracked.next_retry_tick != 0
                        && tick >= tracked.next_retry_tick
                    {
                        tracked.classify_in_flight = true;
                        actions.push(WatcherAction::Classify {
                            drive,
                            reason: ClassifyReason::Refresh,
                        });
                    }
                }
                MediaPresence::Absent => {
                    tracked.absent_streak = tracked.absent_streak.saturating_add(1);
                    if tracked.confirmed_present && tracked.absent_streak >= CONFIRM_ABSENT_SAMPLES
                    {
                        tracked.confirmed_present = false;
                        tracked.media = None;
                        tracked.classify_in_flight = false;
                        tracked.retries_left = 0;
                        tracked.next_retry_tick = 0;
                        actions.push(WatcherAction::Emit(DiscTransition {
                            kind: DiscTransitionKind::Ejected,
                            drive,
                            media: None,
                        }));
                    }
                }
                MediaPresence::Unknown => {
                    // 设备忙/查询失败：保持已确认状态（关键：不得把播放中的设备当成空托盘）。
                    tracked.absent_streak = 0;
                }
            }
        }

        // 盘符消失（光驱硬件被移除/枚举不到）：有盘则视为弹出。
        let removed: Vec<char> = self
            .drives
            .keys()
            .copied()
            .filter(|drive| !seen.contains(drive))
            .collect();
        for drive in removed {
            if let Some(tracked) = self.drives.remove(&drive) {
                if tracked.confirmed_present {
                    actions.push(WatcherAction::Emit(DiscTransition {
                        kind: DiscTransitionKind::Ejected,
                        drive,
                        media: None,
                    }));
                }
            }
        }

        self.primed = true;
        actions
    }

    /// 把一次完整识别结果应用回状态机，返回要发给前端的迁移（无变化返回 `None`）。
    ///
    /// - 分类期间已弹出（`confirmed_present == false`）：丢弃迟到结果；
    /// - 首次识别 → `Inserted`；结果变化 → `Updated`；相同 → `None`；
    /// - `Unknown` 类型按 tick 计划重试（插入后文件系统/盘片可能尚未稳定）。
    pub fn apply_classified(
        &mut self,
        drive: char,
        info: &DiscInfo,
        tick: u64,
    ) -> Option<DiscTransition> {
        let drive = normalize_watch_drive(drive)?;
        let tracked = self.drives.get_mut(&drive)?;
        tracked.classify_in_flight = false;
        if !tracked.confirmed_present {
            return None;
        }
        let media = DiscMedia::from_info(info);
        let first_classification = tracked.media.is_none();
        let transition = match &tracked.media {
            None => Some(DiscTransition {
                kind: DiscTransitionKind::Inserted,
                drive,
                media: Some(media.clone()),
            }),
            Some(previous) if *previous != media => Some(DiscTransition {
                kind: DiscTransitionKind::Updated,
                drive,
                media: Some(media.clone()),
            }),
            Some(_) => None,
        };
        tracked.media = Some(media.clone());
        if media.kind == DiscKind::Unknown {
            if first_classification {
                tracked.retries_left = UNKNOWN_RETRY_LIMIT;
            }
            if tracked.retries_left > 0 {
                tracked.retries_left -= 1;
                tracked.next_retry_tick = tick.saturating_add(UNKNOWN_RETRY_INTERVAL_TICKS);
            } else {
                tracked.next_retry_tick = 0;
            }
        } else {
            tracked.retries_left = 0;
            tracked.next_retry_tick = 0;
        }
        transition
    }

    /// 因目标盘被设备租约占用（播放/抓取/探测中）而跳过本次完整识别：撤销在途标记并按
    /// [`UNKNOWN_RETRY_INTERVAL_TICKS`] 重新排队，稍后重试（R60 Major 6）。
    ///
    /// 关键：**不**对已租用的光驱调用 `classify_drive`（会做 `GetVolumeInformationW` 等
    /// 设备查询并干扰活动抓轨/播放）；返回 `false` = 盘符不在跟踪表（无需延后）。
    pub fn postpone_classify(&mut self, drive: char, tick: u64) -> bool {
        let Some(drive) = normalize_watch_drive(drive) else {
            return false;
        };
        let Some(tracked) = self.drives.get_mut(&drive) else {
            return false;
        };
        tracked.classify_in_flight = false;
        tracked.next_retry_tick = tick.saturating_add(UNKNOWN_RETRY_INTERVAL_TICKS);
        true
    }
}

/// 盘符规范化（纯函数；Windows 只用大写 A-Z，Linux 保持枚举得到的槽位字符）。
///
/// Linux 同时接受 `'0'..='9'`、`'a'..='z'`（真实槽位）与 `'A'..='Z'`（命令层历史
/// 大写形式，仅作为不透明 watcher id；设备路径解析会自行还原小写槽位）。
fn normalize_watch_drive(drive: char) -> Option<char> {
    #[cfg(target_os = "linux")]
    {
        if drive.is_ascii_digit() || drive.is_ascii_alphabetic() {
            Some(drive)
        } else {
            None
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let upper = drive.to_ascii_uppercase();
        upper.is_ascii_alphabetic().then_some(upper)
    }
}

/// 事件载荷里的盘符规范化（Windows 大写；Linux 归一为小写槽位，非法字符原样保留）。
fn normalize_event_drive(drive: char) -> char {
    #[cfg(target_os = "linux")]
    {
        crate::linux_hw::normalize_slot_char(drive).unwrap_or(drive)
    }
    #[cfg(not(target_os = "linux"))]
    {
        drive.to_ascii_uppercase()
    }
}

/// `GetFileAttributesW` 根目录查询结果 → 介质状态（纯函数）。
///
/// 错误码映射（见 [`MediaPresence`] 语义）：
/// - `ERROR_NOT_READY`/`ERROR_DEVICE_NOT_CONNECTED`/`ERROR_INVALID_DRIVE` → 无介质；
/// - `ERROR_INVALID_FUNCTION`/`ERROR_UNRECOGNIZED_VOLUME`/`ERROR_NOT_SUPPORTED`
///   → **有介质**但 Windows 无可挂载文件系统（Audio CD/未挂载 UDF）；
/// - 其它（`ERROR_ACCESS_DENIED` 等设备被独占场景）→ 无法判定（保持上次状态）。
fn media_presence_from_root_query(ok: bool, error_code: u32) -> MediaPresence {
    if ok {
        return MediaPresence::Present;
    }
    match error_code {
        ERROR_NOT_READY | ERROR_DEVICE_NOT_CONNECTED | ERROR_INVALID_DRIVE => MediaPresence::Absent,
        ERROR_INVALID_FUNCTION | ERROR_UNRECOGNIZED_VOLUME | ERROR_NOT_SUPPORTED => {
            MediaPresence::Present
        }
        _ => MediaPresence::Unknown,
    }
}

/// 廉价探测 + 完整识别抽象（生产 = [`Win32DiscProbe`]；单测 = Mock，不访问设备）。
pub trait DiscProbe: Send + Sync {
    /// 廉价快照：`GetLogicalDrives`/`GetDriveType` + 每光驱一次根目录就绪查询；
    /// **不读卷标/容量/结构**。返回 `Err` 时本轮跳过（查询失败绝不能当成弹出）。
    fn cheap_snapshot(&self) -> io::Result<PresenceSnapshot>;

    /// 完整识别（仅变化时调用）。
    ///
    /// **后台实现不得打开光驱设备**（R84 WARN1）：只用文件系统/卷信息分类。R78 的
    /// TOC/profile 介质提示会打开设备，只允许用户显式 `disc_probe_drive`（命令层持有
    /// `LeaseKind::Probe` 租约）通过 `classify_drive` 使用；后台请用
    /// [`background_classify_backend`]。
    fn classify(&self, drive: char) -> DiscInfo;
}

/// 后台完整识别使用的文件系统后端（R84 WARN1）。
///
/// 固定 [`super::fs_backend::RealFsBackend::volume_only`]：`NoFilesystem`（Audio CD/空白盘/
/// 未挂载 UDF）时也**绝不打开光驱设备**，只做卷信息/结构标记查询。这样 watcher 线程在播放/
/// 抓取期间不会因 R78 介质提示而发起无租约的设备 I/O（也不会抢忙盘）。
fn background_classify_backend() -> super::fs_backend::RealFsBackend {
    super::fs_backend::RealFsBackend::volume_only()
}

/// 生产探测实现（Win32；只在变化时做完整识别）。
#[derive(Debug, Default)]
pub struct Win32DiscProbe;

impl DiscProbe for Win32DiscProbe {
    fn cheap_snapshot(&self) -> io::Result<PresenceSnapshot> {
        let letters = drives::enumerate_drives()?;
        Ok(PresenceSnapshot {
            drives: letters
                .into_iter()
                .map(|drive| DrivePresence {
                    drive,
                    presence: win32_media_presence(drive),
                })
                .collect(),
        })
    }

    fn classify(&self, drive: char) -> DiscInfo {
        // R84 WARN1：后台识别不走 `classify_drive`（其 NoFilesystem 介质提示会打开设备，
        // 且只允许用户显式探测路径使用）；这里固定纯文件系统/卷信息分类。
        super::classify::classify_with_backend(&background_classify_backend(), drive)
    }
}

/// 查询单盘介质状态（廉价、只读；**测试不得调用**）。
///
/// `GetFileAttributesW("X:\\")` 只做一次根目录属性查询，不读卷标/容量/文件内容；用
/// `SEM_FAILCRITICALERRORS` 抑制空托盘上的系统关键错误弹窗。
///
/// R78：`pub(crate)` 供命令层「缺省盘符选择」在用户显式操作时判断哪台光驱有盘
/// （不抢占忙碌盘）；仍禁止测试/自动启动路径调用。
pub(crate) fn win32_media_presence(drive: char) -> MediaPresence {
    #[cfg(windows)]
    {
        let Some(root) = drives::drive_root(drive) else {
            return MediaPresence::Unknown;
        };
        let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        let _error_mode = CriticalErrorModeGuard::suppress();
        // SAFETY: wide 以 NUL 结尾且在本调用期间存活；GetFileAttributesW 不保留指针。
        let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attributes != INVALID_FILE_ATTRIBUTES {
            return MediaPresence::Present;
        }
        // SAFETY: GetLastError 无参数、只读当前线程错误码。
        let error_code = unsafe { GetLastError() };
        media_presence_from_root_query(false, error_code)
    }
    #[cfg(target_os = "linux")]
    {
        use blushift_core::linux_sys::{
            CDS_DISC_OK, CDS_DRIVE_NOT_READY, CDS_NO_DISC, CDS_TRAY_OPEN,
        };
        let Some(device) = crate::linux_hw::slot_device_path(drive) else {
            return MediaPresence::Unknown;
        };
        // `CDROM_DRIVE_STATUS` 只读、非阻塞；不读 TOC/卷标/扇区。
        match crate::linux_hw::query_drive_status(std::path::Path::new(&device)) {
            Ok(CDS_DISC_OK) => MediaPresence::Present,
            Ok(CDS_NO_DISC | CDS_TRAY_OPEN) => MediaPresence::Absent,
            // 起转/换盘/设备忙：保持上次已确认状态（绝不能误报弹出）。
            Ok(CDS_DRIVE_NOT_READY) => MediaPresence::Unknown,
            // 老内核/USB 桥的其它返回值：无法判定，保持上次状态。
            Ok(_) => MediaPresence::Unknown,
            Err(_) => MediaPresence::Unknown,
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = drive;
        MediaPresence::Unknown
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    /// 读取文件/目录属性；失败返回 `INVALID_FILE_ATTRIBUTES`（错误码用 `GetLastError`）。
    fn GetFileAttributesW(lp_file_name: *const u16) -> u32;
    /// 读取调用线程最近一次 Win32 错误码。
    fn GetLastError() -> u32;
    /// 设置当前线程 Win32 错误模式（抑制「驱动器中没有磁盘」系统对话框）。
    fn SetThreadErrorMode(new_mode: u32, old_mode: *mut u32) -> i32;
    /// 读取当前线程 Win32 错误模式。
    fn GetThreadErrorMode() -> u32;
}

/// `SEM_FAILCRITICALERRORS`：不让空光驱等关键错误弹出系统模态对话框。
#[cfg(windows)]
const SEM_FAILCRITICALERRORS: u32 = 0x0001;

/// 线程错误模式 RAII 守卫（仅 watcher 线程生效；Drop 恢复原值）。
#[cfg(windows)]
struct CriticalErrorModeGuard {
    previous: u32,
    active: bool,
}

#[cfg(windows)]
impl CriticalErrorModeGuard {
    fn suppress() -> Self {
        // SAFETY: GetThreadErrorMode 无参数、只读当前线程错误模式。
        let current = unsafe { GetThreadErrorMode() };
        let mut previous = 0u32;
        // SAFETY: previous 指向本函数栈上的 u32；SetThreadErrorMode 不保留该指针。
        let ok = unsafe { SetThreadErrorMode(current | SEM_FAILCRITICALERRORS, &mut previous) };
        Self {
            previous,
            active: ok != 0,
        }
    }
}

#[cfg(windows)]
impl Drop for CriticalErrorModeGuard {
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

/// 迁移 → 前端事件（纯函数；`at` 由调用方提供，便于测试）。
///
/// R60 Major 5：识别失败（[`DiscKind::Unknown`]）时**省略** `discKind`，与
/// `docs/COMMAND-CONTRACT.md` 及 [`DiscChangeEvent`] 契约一致（旧实现会把
/// `"discKind": "unknown"` 发给前端，前端按「有 discKind」误走已识别分支）。
fn event_from_transition(transition: DiscTransition, at: String) -> DiscChangeEvent {
    let DiscTransition { kind, drive, media } = transition;
    let (disc_kind, label) = match media {
        Some(media) => (
            (media.kind != DiscKind::Unknown).then_some(media.kind),
            media.label_opt(),
        ),
        None => (None, None),
    };
    match kind {
        DiscTransitionKind::Inserted => DiscChangeEvent::inserted(drive, disc_kind, label, at),
        DiscTransitionKind::Ejected => DiscChangeEvent::ejected(drive, at),
        DiscTransitionKind::Updated => DiscChangeEvent::updated(drive, disc_kind, label, at),
    }
}

/// 当前 UTC 时间 → ISO-8601（与其它事件 `at` 字段同格式）。
fn now_iso8601() -> String {
    crate::deps::manifest::system_time_to_iso8601(std::time::SystemTime::now())
}

/// watcher 线程共享控制块：停止标志 + `Condvar` 唤醒 + 运行态。
///
/// R60 Minor 11：旧实现用 `AtomicBool` + 100ms 切片轮询睡眠（`stop()` 要等一个切片、空闲时
/// 每 100ms 定时唤醒，线程 panic 后 `is_running()` 仍为 `true`）。改为 `Mutex<bool>` +
/// `Condvar::wait_timeout`：`stop()` 立即唤醒线程；线程内 [`RunningGuard`] 在正常返回/panic
/// unwind 时都会把运行态复位。
#[derive(Debug, Default)]
struct WatcherControl {
    /// 停止标志（与 `wake` 同锁，避免「置位后线程才进入等待」的丢失唤醒）。
    stop: Mutex<bool>,
    /// 停止/唤醒通知。
    wake: Condvar,
    /// 线程是否仍在运行（由线程内 `RunningGuard` 维护）。
    running: AtomicBool,
}

impl WatcherControl {
    fn is_stopped(&self) -> bool {
        *lock_unpoisoned(&self.stop)
    }

    fn request_stop(&self) {
        {
            let mut stop = lock_unpoisoned(&self.stop);
            *stop = true;
        }
        self.wake.notify_all();
    }
}

/// 取 `std::sync::Mutex`（中毒恢复：watcher 控制块不是安全边界，一次 panic 不应让
/// `stop()`/`is_running()` 永久失败）。
fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 线程运行态守卫：线程正常返回/panic unwind 都会把 `running` 置 false。
struct RunningGuard(Arc<WatcherControl>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::SeqCst);
    }
}

/// 生产路径的设备租约查询（watcher 不对已租用光驱做完整识别，避免干扰活动抓取/播放）。
fn global_drive_is_leased(drive: char) -> bool {
    DriveLeaseManager::global().is_leased(drive)
}

/// `DiscWatcher::stop()` 等待 watcher 线程退出的上限（R84 WARN3）。
///
/// 坏盘/驱动卡顿时 watcher 线程可能长时间阻塞在设备查询（`GetFileAttributesW`/卷/TOC）上；
/// Tauri 退出流程（`lib.rs` 的 `RunEvent::Exit`）不得被无界 `join` 卡死。超时后记录诊断并
/// detach：停止标志已置位，线程会在当前设备查询返回后自行退出。
pub(crate) const WATCHER_STOP_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// 有界等待 watcher 线程结束（`JoinHandle::is_finished` 轮询；`Instant::elapsed` 不 panic）。
fn wait_thread_exit_bounded(handle: &JoinHandle<()>, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        if handle.is_finished() {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// 可注入探测的 watcher 线程（Tauri managed state；`Drop`/`stop()` 停止线程）。
pub struct DiscWatcher {
    control: Arc<WatcherControl>,
    handle: Mutex<Option<JoinHandle<()>>>,
    /// `stop()` 有界 join 的上限（R84 WARN3；单测可调小，生产固定
    /// [`WATCHER_STOP_JOIN_TIMEOUT`]）。
    stop_join_timeout: Duration,
}

impl std::fmt::Debug for DiscWatcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DiscWatcher")
            .field("running", &self.is_running())
            .finish()
    }
}

impl DiscWatcher {
    /// 生产入口：启动后台轮询线程，事件经 `emit` 推给 Tauri（`disc://event`）。
    pub fn start<F>(emit: F) -> io::Result<Self>
    where
        F: Fn(DiscChangeEvent) + Send + Sync + 'static,
    {
        Self::start_with_probe_and_lease(
            Arc::new(Win32DiscProbe),
            WATCH_INTERVAL,
            Arc::new(global_drive_is_leased),
            emit,
        )
    }

    /// 可注入探测/间隔的入口（单测用 Mock；**不访问真实光驱**）。
    pub fn start_with_probe<P, F>(probe: Arc<P>, interval: Duration, emit: F) -> io::Result<Self>
    where
        P: DiscProbe + 'static,
        F: Fn(DiscChangeEvent) + Send + Sync + 'static,
    {
        Self::start_with_probe_and_lease(probe, interval, Arc::new(global_drive_is_leased), emit)
    }

    /// 可注入探测 + 设备租约查询的入口（单测用；避免依赖进程级租约表）。
    fn start_with_probe_and_lease<P, F>(
        probe: Arc<P>,
        interval: Duration,
        leased: Arc<dyn Fn(char) -> bool + Send + Sync>,
        emit: F,
    ) -> io::Result<Self>
    where
        P: DiscProbe + 'static,
        F: Fn(DiscChangeEvent) + Send + Sync + 'static,
    {
        let control = Arc::new(WatcherControl::default());
        // 先置运行态再 spawn：`start_with_probe` 返回后 `is_running()` 必须立即为 true；
        // `RunningGuard` 在 spawn 失败时由本函数复位（见下）。
        control.running.store(true, Ordering::SeqCst);
        let thread_control = Arc::clone(&control);
        let spawned = thread::Builder::new()
            .name("blushift-disc-watcher".to_string())
            .spawn(move || {
                let _running = RunningGuard(Arc::clone(&thread_control));
                watch_loop(probe, interval, thread_control, leased, emit)
            });
        match spawned {
            Ok(handle) => Ok(Self {
                control,
                handle: Mutex::new(Some(handle)),
                stop_join_timeout: WATCHER_STOP_JOIN_TIMEOUT,
            }),
            Err(error) => {
                control.running.store(false, Ordering::SeqCst);
                Err(error)
            }
        }
    }

    /// 禁用占位（启动失败时注册，保证 Tauri state 永远存在）。
    pub fn disabled() -> Self {
        let control = Arc::new(WatcherControl::default());
        control.request_stop();
        Self {
            control,
            handle: Mutex::new(None),
            stop_join_timeout: WATCHER_STOP_JOIN_TIMEOUT,
        }
    }

    /// 停止线程（幂等；立即唤醒睡眠中的线程，并**有界**等待其退出）。
    ///
    /// R84 WARN3：watcher 线程在坏盘/被占用/驱动卡顿时可能长时间阻塞在设备查询上；退出流程
    /// （Tauri `RunEvent::Exit`）不能被无界 `join` 卡死。实现最多等待
    /// [`WATCHER_STOP_JOIN_TIMEOUT`]（约 2s），超时后记录诊断并 **detach**（丢弃
    /// `JoinHandle`）：停止标志已置位，线程会在当前设备查询返回后自行退出；不 panic，退出
    /// 流程继续。
    pub fn stop(&self) {
        self.control.request_stop();
        let handle = lock_unpoisoned(&self.handle).take();
        let Some(handle) = handle else {
            return;
        };
        if wait_thread_exit_bounded(&handle, self.stop_join_timeout) {
            let _ = handle.join();
            return;
        }
        // 超时：线程仍卡在设备查询（如坏盘）。不阻塞退出流程，detach 交给停止标志收尾。
        let _ = writeln!(
            io::stderr().lock(),
            "DiscWatcher::stop 等待线程退出超时（>{}ms，可能卡在光驱设备查询）；已 detach 线程，退出流程继续",
            self.stop_join_timeout.as_millis()
        );
    }

    /// 线程是否仍在运行（诊断用；线程 panic 退出后也会变为 false）。
    pub fn is_running(&self) -> bool {
        self.control.running.load(Ordering::SeqCst)
    }
}

impl Drop for DiscWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// watcher 线程主循环（廉价快照 → 纯逻辑判定 → 变化时完整识别 → emit）。
///
/// R60 Major 6：
/// - 每个动作（以及 emit）前复检 `stop`：退出期间不再探测/识别/推送迟到事件；
/// - 目标盘已被设备租约占用（播放/抓取/探测中）时跳过完整识别并延后重试
///   （`classify_drive` 会做 `GetVolumeInformationW` 等设备查询，不能干扰活动任务）。
///
/// R84 WARN1：完整识别走 [`background_classify_backend`]（`volume_only`），**不打开光驱
/// 设备**；R78 的介质提示设备探测只在用户显式 `disc_probe_drive`（持 Probe 租约）启用。
fn watch_loop<P, F>(
    probe: Arc<P>,
    interval: Duration,
    control: Arc<WatcherControl>,
    leased: Arc<dyn Fn(char) -> bool + Send + Sync>,
    emit: F,
) where
    P: DiscProbe,
    F: Fn(DiscChangeEvent),
{
    let mut core = DiscWatcherCore::new();
    let mut tick: u64 = 0;
    while !control.is_stopped() {
        // 廉价查询失败（如枚举 API 失败）→ 跳过本轮：绝不能把失败当成「全部弹出」。
        if let Ok(snapshot) = probe.cheap_snapshot() {
            tick = tick.saturating_add(1);
            for action in core.observe(&snapshot, tick) {
                if control.is_stopped() {
                    break;
                }
                match action {
                    WatcherAction::Emit(transition) => {
                        if control.is_stopped() {
                            break;
                        }
                        emit(event_from_transition(transition, now_iso8601()));
                    }
                    WatcherAction::Classify { drive, .. } => {
                        if leased(drive) {
                            // 该盘正被播放/抓取/探测占用：不做设备查询，稍后重试。
                            core.postpone_classify(drive, tick);
                            continue;
                        }
                        let info = probe.classify(drive);
                        if control.is_stopped() {
                            break;
                        }
                        if let Some(transition) = core.apply_classified(drive, &info, tick) {
                            if control.is_stopped() {
                                break;
                            }
                            emit(event_from_transition(transition, now_iso8601()));
                        }
                    }
                }
            }
        }
        sleep_with_stop(&control, interval);
    }
}

/// 可被 `stop()` 立即唤醒的睡眠（R60 Minor 11：`Condvar` 取代 100ms 切片轮询）。
fn sleep_with_stop(control: &WatcherControl, interval: Duration) {
    // 超大 interval（`Instant` 无法表示）按 60s 分段等待，仍能被 stop 立即唤醒。
    let deadline = Instant::now().checked_add(interval);
    let mut stopped = lock_unpoisoned(&control.stop);
    loop {
        if *stopped {
            return;
        }
        let wait = match deadline {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return;
                }
                deadline.saturating_duration_since(now)
            }
            None => Duration::from_secs(60),
        };
        let (guard, _timed_out) = control
            .wake
            .wait_timeout(stopped, wait)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stopped = guard;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{DiscInfo, DiscKind};
    use super::*;

    #[test]
    fn parse_device_change_wparam_uses_usize_and_never_truncates() {
        assert_eq!(
            parse_device_change(DBT_DEVICEARRIVAL),
            DeviceChangeKind::Arrival
        );
        assert_eq!(
            parse_device_change(DBT_DEVICEREMOVECOMPLETE),
            DeviceChangeKind::RemoveComplete
        );
        assert_eq!(parse_device_change(0x0004), DeviceChangeKind::Other(0x0004));
        // 高位非零的 WPARAM 不得截断成 u32 后误命中 0x8000。
        #[cfg(target_pointer_width = "64")]
        {
            let high_bit_wparam = (1usize << 32) | DBT_DEVICEARRIVAL;
            assert_eq!(
                parse_device_change(high_bit_wparam),
                DeviceChangeKind::Other(high_bit_wparam)
            );
        }
    }

    #[test]
    fn volume_unitmask_maps_to_letters() {
        assert_eq!(volume_letters(0), Vec::<char>::new());
        assert_eq!(volume_letters(0b1000), vec!['D']);
        assert_eq!(volume_letters(0b100100), vec!['C', 'F']);
        assert_eq!(volume_letters(1 << 5), vec!['F']);
        // 高位不存在盘符的位被忽略。
        assert_eq!(volume_letters(1 << 31), Vec::<char>::new());
    }

    #[test]
    fn disc_device_type_filter() {
        assert!(is_disc_device_type(DBT_DEVTYP_DEVICEINTERFACE));
        assert!(is_disc_device_type(DBT_DEVTYP_VOLUME));
        assert!(!is_disc_device_type(0x0003)); // DBT_DEVTYP_PORT
        assert!(!is_disc_device_type(0));
    }

    #[test]
    fn volume_change_requires_media_flag_and_cdrom_letter() {
        let cdrom_mask = 0b1000; // D:
        // 真正换盘：光驱盘符 → ['D']。
        assert_eq!(
            volume_change_letters(DBT_DEVTYP_VOLUME, DBTF_MEDIA, cdrom_mask, |_| {
                drives::DRIVE_CDROM
            }),
            vec!['D']
        );
        // DBTF_MEDIA 缺失（设备挂载/卷挂载通知）→ 不派发光盘事件。
        assert!(
            volume_change_letters(DBT_DEVTYP_VOLUME, 0, cdrom_mask, |_| {
                drives::DRIVE_CDROM
            })
            .is_empty()
        );
        // 网络卷（DBTF_NET）即使带 DBTF_MEDIA 也排除。
        assert!(
            volume_change_letters(DBT_DEVTYP_VOLUME, DBTF_MEDIA | DBTF_NET, cdrom_mask, |_| {
                drives::DRIVE_CDROM
            })
            .is_empty()
        );
        // 非光驱盘符（U 盘/移动硬盘/固定盘）→ 空。
        assert!(
            volume_change_letters(DBT_DEVTYP_VOLUME, DBTF_MEDIA, cdrom_mask, |_| {
                drives::DRIVE_REMOVABLE
            })
            .is_empty()
        );
        assert!(
            volume_change_letters(DBT_DEVTYP_VOLUME, DBTF_MEDIA, cdrom_mask, |_| {
                drives::DRIVE_FIXED
            })
            .is_empty()
        );
        // 非 VOLUME 设备类型 → 空。
        assert!(
            volume_change_letters(DBT_DEVTYP_DEVICEINTERFACE, DBTF_MEDIA, cdrom_mask, |_| {
                drives::DRIVE_CDROM
            })
            .is_empty()
        );
    }

    #[test]
    fn volume_change_filters_mixed_letters() {
        // C: 固定盘、D: 光驱、E: 可移动盘、F: 光驱；只返回 D/F。
        let mask = 0b11_1100; // bit2=C, bit3=D, bit4=E, bit5=F
        let letters =
            volume_change_letters(DBT_DEVTYP_VOLUME, DBTF_MEDIA, mask, |letter| match letter {
                'D' | 'F' => drives::DRIVE_CDROM,
                'C' => drives::DRIVE_FIXED,
                _ => drives::DRIVE_REMOVABLE,
            });
        assert_eq!(letters, vec!['D', 'F']);
    }

    #[test]
    fn cdrom_interface_guid_is_validated() {
        assert!(is_cdrom_interface(
            DBT_DEVTYP_DEVICEINTERFACE,
            GUID_DEVINTERFACE_CDROM
        ));
        // 大小写不敏感 + 容忍首尾空白。
        assert!(is_cdrom_interface(
            DBT_DEVTYP_DEVICEINTERFACE,
            "  {53F56308-B6BF-11D0-94F2-00A0C91EFB8B}  "
        ));
        // 其它设备接口（如 disk GUID）不匹配。
        assert!(!is_cdrom_interface(
            DBT_DEVTYP_DEVICEINTERFACE,
            "{53f56307-b6bf-11d0-94f2-00a0c91efb8b}"
        ));
        // 设备类型不是 DEVICEINTERFACE 时不匹配。
        assert!(!is_cdrom_interface(
            DBT_DEVTYP_VOLUME,
            GUID_DEVINTERFACE_CDROM
        ));
        assert!(!is_cdrom_interface(DBT_DEVTYP_DEVICEINTERFACE, ""));
    }

    #[test]
    fn event_channel_roundtrip() {
        let (sender, receiver) = event_channel();
        let info = DiscInfo::new('F', DiscKind::BluRay).with_label("TEST");
        assert!(sender.send_inserted(info.clone()));
        assert!(sender.send_removed('F'));

        assert_eq!(receiver.recv().unwrap(), DiscEvent::Inserted(info));
        assert_eq!(receiver.recv().unwrap(), DiscEvent::Removed('F'));
        drop(receiver);
        // 接收端关闭后发送失败（监听线程据此退出）。
        assert!(!sender.send_removed('G'));
    }

    #[test]
    fn removed_event_normalizes_drive_slot() {
        let (sender, receiver) = event_channel();
        assert!(sender.send_removed('f'));
        // Windows: 盘符统一大写；Linux: 槽位保持小写（`sr15`）。
        let expected = if cfg!(target_os = "linux") { 'f' } else { 'F' };
        assert_eq!(receiver.recv().unwrap(), DiscEvent::Removed(expected));
    }

    #[test]
    fn watcher_skeleton_returns_unsupported_and_never_starts_device_io() {
        let (sender, receiver) = event_channel();
        let error = DeviceWatcher::start(sender).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        // 没有事件、没有线程/设备副作用。
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn constants_match_win32_values() {
        assert_eq!(WM_DEVICECHANGE, 0x0219);
        assert_eq!(WM_CLOSE, 0x0010);
        assert_eq!(DBT_DEVICEARRIVAL, 0x8000);
        assert_eq!(DBT_DEVICEREMOVECOMPLETE, 0x8004);
        assert_eq!(DBT_DEVTYP_VOLUME, 0x0002);
        assert_eq!(DBT_DEVTYP_DEVICEINTERFACE, 0x0005);
        assert_eq!(DBTF_MEDIA, 0x0001);
        assert_eq!(DBTF_NET, 0x0002);
        assert_eq!(
            GUID_DEVINTERFACE_CDROM,
            "{53f56308-b6bf-11d0-94f2-00a0c91efb8b}"
        );
        // R60 Blocking 2：`ERROR_UNRECOGNIZED_VOLUME` 必须是 1005（1001 是 STACK_OVERFLOW）。
        assert_eq!(ERROR_UNRECOGNIZED_VOLUME, 1005);
    }

    // ─── R56：`disc://event` 轮询 watcher（纯逻辑 / Mock，不访问真实光驱）──────

    fn snapshot(samples: &[(char, MediaPresence)]) -> PresenceSnapshot {
        PresenceSnapshot {
            drives: samples
                .iter()
                .map(|(drive, presence)| DrivePresence {
                    drive: *drive,
                    presence: *presence,
                })
                .collect(),
        }
    }

    fn uhd_info(drive: char, label: &str) -> DiscInfo {
        DiscInfo::new(drive, DiscKind::UhdBluRay)
            .with_label(label)
            .with_size(Some(66_000_000_000))
    }

    fn transitions(actions: &[WatcherAction]) -> Vec<DiscTransition> {
        actions
            .iter()
            .filter_map(|action| match action {
                WatcherAction::Emit(transition) => Some(transition.clone()),
                WatcherAction::Classify { .. } => None,
            })
            .collect()
    }

    fn classify_requests(actions: &[WatcherAction]) -> Vec<(char, ClassifyReason)> {
        actions
            .iter()
            .filter_map(|action| match action {
                WatcherAction::Classify { drive, reason } => Some((*drive, *reason)),
                WatcherAction::Emit(_) => None,
            })
            .collect()
    }

    #[test]
    fn root_query_presence_mapping_never_treats_busy_device_as_empty() {
        // 有介质且文件系统可读。
        assert_eq!(
            media_presence_from_root_query(true, 0),
            MediaPresence::Present
        );
        // 空托盘/设备未连接/盘符不存在 → 无介质。
        for code in [
            ERROR_NOT_READY,
            ERROR_DEVICE_NOT_CONNECTED,
            ERROR_INVALID_DRIVE,
        ] {
            assert_eq!(
                media_presence_from_root_query(false, code),
                MediaPresence::Absent,
                "code {code}"
            );
        }
        // 有介质但 Windows 无可挂载文件系统（Audio CD/未挂载 UDF）→ 仍算「有盘」。
        for code in [
            ERROR_INVALID_FUNCTION,
            ERROR_UNRECOGNIZED_VOLUME,
            ERROR_NOT_SUPPORTED,
        ] {
            assert_eq!(
                media_presence_from_root_query(false, code),
                MediaPresence::Present,
                "code {code}"
            );
        }
        // 设备被播放/抓取独占（ACCESS_DENIED 等）→ 无法判定，保持上次状态（关键）。
        for code in [5u32, 32, 31, 9999] {
            assert_eq!(
                media_presence_from_root_query(false, code),
                MediaPresence::Unknown,
                "code {code} 不得被当成空托盘"
            );
        }
        // R60 Blocking 2：未挂载 UDF 的真实错误码 1005 必须判为「有介质」（旧值 1001 漏报）。
        assert_eq!(
            ERROR_UNRECOGNIZED_VOLUME, 1005,
            "winerror.h: ERROR_UNRECOGNIZED_VOLUME = 1005"
        );
    }

    #[test]
    fn event_from_transition_omits_unknown_disc_kind() {
        // R60 Major 5：识别失败时省略 `discKind`（不得给前端 `"discKind":"unknown"`）。
        let unknown = DiscInfo::new('F', DiscKind::Unknown).with_detail("尚未挂载");
        let transition = DiscTransition {
            kind: DiscTransitionKind::Inserted,
            drive: 'F',
            media: Some(DiscMedia::from_info(&unknown)),
        };
        let event = event_from_transition(transition, "2026-11-28T06:00:00Z".to_string());
        assert!(event.disc_kind.is_none(), "Unknown 必须省略 discKind");
        let value = serde_json::to_value(&event).unwrap();
        assert!(value.get("discKind").is_none(), "{value}");

        // 已知类型仍然透出。
        let known = uhd_info('F', "UHD_TEST");
        let event = event_from_transition(
            DiscTransition {
                kind: DiscTransitionKind::Inserted,
                drive: 'F',
                media: Some(DiscMedia::from_info(&known)),
            },
            "2026-11-28T06:00:00Z".to_string(),
        );
        assert_eq!(event.disc_kind, Some(DiscKind::UhdBluRay));
    }

    #[test]
    fn core_same_frame_duplicate_letters_do_not_bypass_eject_debounce() {
        // R60 Minor 10：同帧 `f`/`F` 重复样本在旧实现里会把 absent_streak 累加两次 → 单帧
        // 就触发弹出；现在按盘符去重，仍需连续 2 帧无介质才确认弹出。
        let mut core = DiscWatcherCore::new();
        core.observe(&snapshot(&[('F', MediaPresence::Present)]), 1);
        core.apply_classified('F', &uhd_info('F', "DISC"), 1);
        let actions = core.observe(
            &snapshot(&[('f', MediaPresence::Absent), ('F', MediaPresence::Absent)]),
            2,
        );
        assert!(
            transitions(&actions).is_empty(),
            "同帧重复盘符不得绕过 2 次弹出防抖"
        );
        let actions = core.observe(&snapshot(&[('F', MediaPresence::Absent)]), 3);
        assert_eq!(transitions(&actions).len(), 1);
        assert_eq!(transitions(&actions)[0].kind, DiscTransitionKind::Ejected);
    }

    #[test]
    fn postponed_classify_is_retried_after_lease_window() {
        // R60 Major 6：被租约占用的插入识别不能丢弃，应延后重试（reason=Refresh）。
        let mut core = DiscWatcherCore::new();
        core.observe(&snapshot(&[('F', MediaPresence::Absent)]), 1);
        let actions = core.observe(&snapshot(&[('F', MediaPresence::Present)]), 2);
        assert_eq!(
            classify_requests(&actions),
            vec![('F', ClassifyReason::Inserted)]
        );
        assert!(core.postpone_classify('F', 2));
        // 延后窗口内保持安静。
        for tick in 3..=5 {
            assert!(
                core.observe(&snapshot(&[('F', MediaPresence::Present)]), tick)
                    .is_empty()
            );
        }
        let actions = core.observe(&snapshot(&[('F', MediaPresence::Present)]), 6);
        assert_eq!(
            classify_requests(&actions),
            vec![('F', ClassifyReason::Refresh)]
        );
        // 重试成功仍按首次识别发 inserted。
        let transition = core
            .apply_classified('F', &uhd_info('F', "LATE"), 6)
            .expect("延后重试成功应发插入事件");
        assert_eq!(transition.kind, DiscTransitionKind::Inserted);
    }

    /// 脚本化 Mock 探测（第 1 次廉价快照 = 空托盘建立基线，之后 = 有盘）。
    struct CountingProbe {
        snapshot_calls: std::sync::atomic::AtomicUsize,
        classify_calls: std::sync::atomic::AtomicUsize,
    }

    impl DiscProbe for CountingProbe {
        fn cheap_snapshot(&self) -> io::Result<PresenceSnapshot> {
            let call = self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
            let presence = if call == 0 {
                MediaPresence::Absent
            } else {
                MediaPresence::Present
            };
            Ok(snapshot(&[('Q', presence)]))
        }

        fn classify(&self, _drive: char) -> DiscInfo {
            self.classify_calls.fetch_add(1, Ordering::SeqCst);
            uhd_info('Q', "LEASED")
        }
    }

    #[test]
    fn watcher_thread_skips_classify_while_drive_is_leased() {
        // R60 Major 6：目标盘被设备租约占用时（播放/抓取中）不得做完整识别；
        // 用注入的租约查询模拟占用，释放后应自动重试并发出 inserted。
        let probe = Arc::new(CountingProbe {
            snapshot_calls: std::sync::atomic::AtomicUsize::new(0),
            classify_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let leased = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let leased_check = Arc::clone(&leased);
        let (sender, receiver) = mpsc::channel::<DiscChangeEvent>();
        let watcher = DiscWatcher::start_with_probe_and_lease(
            Arc::clone(&probe),
            Duration::from_millis(5),
            Arc::new(move |_drive| leased_check.load(Ordering::SeqCst)),
            move |event| {
                let _ = sender.send(event);
            },
        )
        .expect("启动 mock watcher（不访问设备）");
        // 第 1 帧建立「空托盘」基线，第 2 帧起「有盘」——但被租约占用：不识别。
        assert!(
            receiver.recv_timeout(Duration::from_millis(80)).is_err(),
            "租约占用期间不得识别/发事件"
        );
        assert_eq!(
            probe.classify_calls.load(Ordering::SeqCst),
            0,
            "租约占用期间不得调用 classify（避免干扰活动抓取/播放）"
        );
        // 释放租约 → 延后重试窗口结束后识别并发 inserted。
        leased.store(false, Ordering::SeqCst);
        let event = receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("租约释放后应重试识别并发出 inserted");
        assert_eq!(event.kind, DiscChangeKind::Inserted);
        assert_eq!(event.drive, 'Q');
        assert_eq!(event.disc_kind, Some(DiscKind::UhdBluRay));
        watcher.stop();
        assert!(!watcher.is_running());
    }

    #[test]
    fn core_primes_startup_snapshot_without_events_and_stays_quiet() {
        let mut core = DiscWatcherCore::new();
        // 首帧（启动前已插入的盘）：只建立基线，不发插入事件、不做完整识别。
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Present)]), 1)
                .is_empty()
        );
        assert!(core.is_primed());
        // 稳态：不重复 classify/emit（避免每 2s 读卷标/结构）。
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Present)]), 2)
                .is_empty()
        );
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Present)]), 3)
                .is_empty()
        );
    }

    #[test]
    fn core_emits_inserted_only_after_classification() {
        let mut core = DiscWatcherCore::new();
        // 先建立「空托盘」基线。
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Absent)]), 1)
                .is_empty()
        );
        // 插入 → 请求完整识别（此时还不发事件，等识别结果）。
        let actions = core.observe(&snapshot(&[('F', MediaPresence::Present)]), 2);
        assert_eq!(
            classify_requests(&actions),
            vec![('F', ClassifyReason::Inserted)]
        );
        assert!(transitions(&actions).is_empty());

        // 识别完成 → inserted 事件（带 discKind/label）。
        let transition = core
            .apply_classified('F', &uhd_info('F', "UHD_TEST"), 2)
            .expect("首次识别应产生插入事件");
        assert_eq!(transition.kind, DiscTransitionKind::Inserted);
        assert_eq!(transition.drive, 'F');
        let media = transition.media.expect("插入事件应带识别结果");
        assert_eq!(media.kind, DiscKind::UhdBluRay);
        assert_eq!(media.label, "UHD_TEST");
        assert_eq!(media.label_opt().as_deref(), Some("UHD_TEST"));
        // 稳态不再识别（已知类型无重试计划）。
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Present)]), 3)
                .is_empty()
        );
        // 同类结果的迟到重复回调不得重复发事件。
        assert!(
            core.apply_classified('F', &uhd_info('F', "UHD_TEST"), 3)
                .is_none()
        );
    }

    #[test]
    fn core_requires_confirmed_absent_samples_and_ignores_unknown() {
        let mut core = DiscWatcherCore::new();
        core.observe(&snapshot(&[('F', MediaPresence::Absent)]), 1);
        core.observe(&snapshot(&[('F', MediaPresence::Present)]), 2);
        core.apply_classified('F', &uhd_info('F', "DISC"), 2);

        // 设备忙/查询失败：保持已确认状态，不弹盘。
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Unknown)]), 3)
                .is_empty()
        );
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Unknown)]), 4)
                .is_empty()
        );
        // 单次 Absent 不立即弹（防播放/抓取独占时一次查询失败误报）。
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Absent)]), 5)
                .is_empty()
        );
        // 中间夹一次 Unknown 会重置连续计数 → 仍需重新累计 2 次。
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Unknown)]), 6)
                .is_empty()
        );
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Absent)]), 7)
                .is_empty()
        );
        // 连续第 2 次 Absent → 确认弹出。
        let actions = core.observe(&snapshot(&[('F', MediaPresence::Absent)]), 8);
        let emitted = transitions(&actions);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].kind, DiscTransitionKind::Ejected);
        assert_eq!(emitted[0].drive, 'F');
        assert!(emitted[0].media.is_none());
        // 弹出后分类迟到结果被丢弃。
        assert!(
            core.apply_classified('F', &uhd_info('F', "STALE"), 9)
                .is_none()
        );
    }

    #[test]
    fn core_retries_unknown_kind_and_emits_updated() {
        let mut core = DiscWatcherCore::new();
        core.observe(&snapshot(&[('F', MediaPresence::Absent)]), 1);
        core.observe(&snapshot(&[('F', MediaPresence::Present)]), 2);
        // 插入时文件系统尚未就绪 → Unknown 类型。
        let unknown = DiscInfo::new('F', DiscKind::Unknown).with_detail("尚未挂载");
        let inserted = core.apply_classified('F', &unknown, 2).expect("插入事件");
        assert_eq!(inserted.kind, DiscTransitionKind::Inserted);
        assert_eq!(inserted.media.expect("结果").kind, DiscKind::Unknown);

        // 计划在 tick 6 重试：之前保持安静。
        for tick in 3..=5 {
            assert!(
                core.observe(&snapshot(&[('F', MediaPresence::Present)]), tick)
                    .is_empty()
            );
        }
        let actions = core.observe(&snapshot(&[('F', MediaPresence::Present)]), 6);
        assert_eq!(
            classify_requests(&actions),
            vec![('F', ClassifyReason::Refresh)]
        );
        // 重试识别成功 → updated 事件（Unknown → UHD）。
        let updated = core
            .apply_classified('F', &uhd_info('F', "UHD_LATE"), 6)
            .expect("类型变化应发 updated");
        assert_eq!(updated.kind, DiscTransitionKind::Updated);
        assert_eq!(updated.media.expect("结果").kind, DiscKind::UhdBluRay);
        // 已知类型后不再重试。
        assert!(
            core.observe(&snapshot(&[('F', MediaPresence::Present)]), 10)
                .is_empty()
        );
    }

    #[test]
    fn core_reports_ejected_when_drive_disappears() {
        let mut core = DiscWatcherCore::new();
        // 首帧即有盘（基线，无事件），随后盘符消失 → 弹出事件。
        assert!(
            core.observe(&snapshot(&[('D', MediaPresence::Present)]), 1)
                .is_empty()
        );
        let actions = core.observe(&snapshot(&[]), 2);
        let emitted = transitions(&actions);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].kind, DiscTransitionKind::Ejected);
        assert_eq!(emitted[0].drive, 'D');
        // 无盘状态下盘符消失：不发事件。
        assert!(core.observe(&snapshot(&[]), 3).is_empty());
    }

    #[test]
    fn core_hotplugged_drive_with_media_is_treated_as_inserted() {
        let mut core = DiscWatcherCore::new();
        // 首帧无光驱；运行中出现 USB 光驱且已有盘 → 按插入处理（不是「启动前已插入」）。
        assert!(core.observe(&snapshot(&[]), 1).is_empty());
        let actions = core.observe(&snapshot(&[('G', MediaPresence::Present)]), 2);
        assert_eq!(
            classify_requests(&actions),
            vec![('G', ClassifyReason::Inserted)]
        );
        let transition = core
            .apply_classified('G', &uhd_info('G', "USB_DISC"), 2)
            .expect("热插拔光驱有盘应发插入事件");
        assert_eq!(transition.kind, DiscTransitionKind::Inserted);
        // 运行中出现但空托盘：只建基线，不请求识别；之后插盘才触发插入。
        let mut core = DiscWatcherCore::new();
        core.observe(&snapshot(&[]), 1);
        assert!(
            core.observe(&snapshot(&[('H', MediaPresence::Absent)]), 2)
                .is_empty()
        );
        let actions = core.observe(&snapshot(&[('H', MediaPresence::Present)]), 3);
        assert_eq!(
            classify_requests(&actions),
            vec![('H', ClassifyReason::Inserted)]
        );
    }

    #[test]
    fn disc_change_event_serializes_camel_case_with_optional_fields() {
        let inserted = DiscChangeEvent::inserted(
            'f',
            Some(DiscKind::UhdBluRay),
            Some("DISC_LABEL".to_string()),
            "2026-11-28T06:00:00Z".to_string(),
        );
        let value = serde_json::to_value(&inserted).unwrap();
        assert_eq!(value["kind"], "inserted");
        // Windows: 'f' 归一为 "F"；Linux: 'f' 是 sr15 槽位，对外稳定 id 为 "sr15"。
        assert_eq!(
            value["drive"],
            if cfg!(target_os = "linux") { "sr15" } else { "F" }
        );
        assert_eq!(value["discKind"], "uhdBluRay");
        assert_eq!(value["label"], "DISC_LABEL");
        assert_eq!(value["at"], "2026-11-28T06:00:00Z");

        // 弹出事件省略 discKind/label（前端按缺失处理）。
        let ejected = DiscChangeEvent::ejected('F', "2026-11-28T06:01:00Z".to_string());
        let value = serde_json::to_value(&ejected).unwrap();
        assert_eq!(value["kind"], "ejected");
        assert_eq!(value["drive"], "F");
        assert!(value.get("discKind").is_none(), "{value}");
        assert!(value.get("label").is_none(), "{value}");

        // 无法识别类型时 discKind 缺省（不是伪造 unknown 字符串）。
        let updated = DiscChangeEvent::updated('E', None, None, "2026-11-28T06:02:00Z".to_string());
        assert_eq!(updated.kind.as_str(), "updated");
        assert!(
            serde_json::to_value(&updated)
                .unwrap()
                .get("discKind")
                .is_none()
        );
    }

    /// 可脚本化的 Mock 探测（前两次「空托盘」，之后「有盘」；不访问任何设备）。
    struct ScriptedProbe {
        calls: std::sync::atomic::AtomicUsize,
        info: DiscInfo,
    }

    impl DiscProbe for ScriptedProbe {
        fn cheap_snapshot(&self) -> io::Result<PresenceSnapshot> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let presence = if call < 2 {
                MediaPresence::Absent
            } else {
                MediaPresence::Present
            };
            Ok(snapshot(&[('F', presence)]))
        }

        fn classify(&self, _drive: char) -> DiscInfo {
            self.info.clone()
        }
    }

    #[test]
    fn watcher_thread_emits_inserted_event_with_mock_probe() {
        let probe = Arc::new(ScriptedProbe {
            calls: std::sync::atomic::AtomicUsize::new(0),
            info: uhd_info('F', "UHD_TEST"),
        });
        let (sender, receiver) = mpsc::channel::<DiscChangeEvent>();
        let watcher =
            DiscWatcher::start_with_probe(probe, Duration::from_millis(5), move |event| {
                let _ = sender.send(event);
            })
            .expect("启动 mock watcher（不访问设备）");
        assert!(watcher.is_running());
        let event = receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("应收到插入事件");
        assert_eq!(event.kind, DiscChangeKind::Inserted);
        assert_eq!(event.drive, 'F');
        assert_eq!(event.disc_kind, Some(DiscKind::UhdBluRay));
        assert_eq!(event.label.as_deref(), Some("UHD_TEST"));
        assert!(event.at.contains('T'), "at 应为 ISO-8601：{}", event.at);
        watcher.stop();
        assert!(!watcher.is_running());
        // stop 后不再产生事件（线程已退出）。
        let _ = receiver.recv_timeout(Duration::from_millis(50));
    }

    /// 廉价快照直接 panic 的探测（验证线程异常退出后运行态复位）。
    struct PanickingProbe;

    impl DiscProbe for PanickingProbe {
        fn cheap_snapshot(&self) -> io::Result<PresenceSnapshot> {
            panic!("mock probe panic（验证 watcher 运行态重置）");
        }

        fn classify(&self, _drive: char) -> DiscInfo {
            unreachable!("不会走到 classify")
        }
    }

    #[test]
    fn watcher_is_running_false_after_thread_panic() {
        // R60 Minor 11：旧实现线程 panic 后 `is_running()` 仍为 true（`AtomicBool` 只由
        // `stop()` 置位）；现在由 `RunningGuard` 在 unwind 时复位。
        let watcher = DiscWatcher::start_with_probe(
            Arc::new(PanickingProbe),
            Duration::from_millis(1),
            |_event| {},
        )
        .expect("启动 mock watcher（不访问设备）");
        let deadline = Instant::now() + Duration::from_secs(2);
        while watcher.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !watcher.is_running(),
            "watcher 线程 panic 退出后 is_running() 必须复位"
        );
        // stop/join 幂等（线程已结束）。
        watcher.stop();
        assert!(!watcher.is_running());
    }

    // ─── R78：双光驱 per-letter 事件隔离 ─────────────────────────────

    #[test]
    fn core_dual_drive_insert_update_eject_are_isolated_per_letter() {
        // 真机双驱：F:（UHD，播放中）+ G:（空白 CD-RW）。任何事件都必须只影响对应盘符，
        // payload 带盘符/类型/卷标；一台盘弹出不得影响另一台。
        let mut core = DiscWatcherCore::new();
        // 首帧基线：F 有盘、G 空托盘（只建立基线，不发事件）。
        assert!(
            core.observe(
                &snapshot(&[('F', MediaPresence::Present), ('G', MediaPresence::Absent)]),
                1
            )
            .is_empty()
        );

        // G 插入 → 只请求识别 G。
        let actions = core.observe(
            &snapshot(&[('F', MediaPresence::Present), ('G', MediaPresence::Present)]),
            2,
        );
        assert_eq!(
            classify_requests(&actions),
            vec![('G', ClassifyReason::Inserted)]
        );
        // G 识别完成 → inserted(G, 空白可写) 事件。
        let inserted_g = core
            .apply_classified(
                'G',
                &DiscInfo::new('G', DiscKind::BlankMedia)
                    .with_label("")
                    .with_detail("空白 CD-RW"),
                2,
            )
            .expect("G 插入事件");
        assert_eq!(inserted_g.drive, 'G');
        assert_eq!(inserted_g.kind, DiscTransitionKind::Inserted);
        let event = event_from_transition(inserted_g, "2026-11-29T04:00:00Z".to_string());
        assert_eq!(event.drive, 'G');
        assert_eq!(event.disc_kind, Some(DiscKind::BlankMedia));
        assert!(event.label.is_none(), "无卷标不伪造 label");

        // F（启动前已插入的 UHD）识别结果迟到 → 只产生 F 的事件；G 状态不受影响。
        let inserted_f = core
            .apply_classified('F', &uhd_info('F', "UHD_ONE"), 2)
            .expect("F 首次识别");
        assert_eq!(inserted_f.drive, 'F');
        let event_f = event_from_transition(inserted_f, "2026-11-29T04:00:01Z".to_string());
        assert_eq!(event_f.disc_kind, Some(DiscKind::UhdBluRay));
        assert_eq!(event_f.label.as_deref(), Some("UHD_ONE"));

        // 换盘：G 从空白换成 Audio CD → 只有 G 的 updated 事件（F 不再发）。
        let updated_g = core
            .apply_classified('G', &DiscInfo::new('G', DiscKind::AudioCd), 3)
            .expect("G 换盘应发 updated");
        assert_eq!(updated_g.drive, 'G');
        assert_eq!(updated_g.kind, DiscTransitionKind::Updated);
        let event = event_from_transition(updated_g, "2026-11-29T04:00:02Z".to_string());
        assert_eq!(event.disc_kind, Some(DiscKind::AudioCd));

        // 弹出 G：连续 2 次无介质才确认，且只弹 G。
        assert!(
            core.observe(
                &snapshot(&[('F', MediaPresence::Present), ('G', MediaPresence::Absent)]),
                4
            )
            .is_empty()
        );
        let actions = core.observe(
            &snapshot(&[('F', MediaPresence::Present), ('G', MediaPresence::Absent)]),
            5,
        );
        let popped = transitions(&actions);
        assert_eq!(popped.len(), 1);
        assert_eq!(popped[0].kind, DiscTransitionKind::Ejected);
        assert_eq!(popped[0].drive, 'G');
        // G 弹出后迟到识别结果被丢弃；F 的 updated 仍正常。
        assert!(
            core.apply_classified('G', &DiscInfo::new('G', DiscKind::AudioCd), 6)
                .is_none()
        );
        let updated_f = core
            .apply_classified('F', &uhd_info('F', "UHD_TWO"), 6)
            .expect("F 换盘应发 updated");
        assert_eq!(updated_f.drive, 'F');
        assert_eq!(
            updated_f.media.expect("F 结果").label,
            "UHD_TWO",
            "F 的识别结果不得被 G 的事件覆盖"
        );

        // F 盘符消失才轮到 F 弹出。
        let actions = core.observe(&snapshot(&[('G', MediaPresence::Absent)]), 7);
        let popped = transitions(&actions);
        assert_eq!(popped.len(), 1);
        assert_eq!(popped[0].drive, 'F');
    }

    /// 双驱脚本化探测：首帧 F 有盘/G 空；之后 G 插入（只在 classify 时被调用）。
    struct DualDriveProbe {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl DiscProbe for DualDriveProbe {
        fn cheap_snapshot(&self) -> io::Result<PresenceSnapshot> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let g = if call == 0 {
                MediaPresence::Absent
            } else {
                MediaPresence::Present
            };
            Ok(snapshot(&[('F', MediaPresence::Present), ('G', g)]))
        }

        fn classify(&self, drive: char) -> DiscInfo {
            match drive {
                'F' => uhd_info('F', "UHD_ONE"),
                'G' => DiscInfo::new('G', DiscKind::BlankMedia).with_detail("空白 CD-RW"),
                _ => DiscInfo::new(drive, DiscKind::Unknown),
            }
        }
    }

    #[test]
    fn watcher_thread_dual_drive_insert_only_emits_the_changed_letter() {
        let probe = Arc::new(DualDriveProbe {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let (sender, receiver) = mpsc::channel::<DiscChangeEvent>();
        let watcher =
            DiscWatcher::start_with_probe(probe, Duration::from_millis(5), move |event| {
                let _ = sender.send(event);
            })
            .expect("启动双驱 mock watcher（不访问设备）");
        let event = receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("应收到 G 插入事件");
        assert_eq!(event.kind, DiscChangeKind::Inserted);
        assert_eq!(event.drive, 'G', "只有变化的 G: 应发事件，F: 不得重复插入");
        assert_eq!(event.disc_kind, Some(DiscKind::BlankMedia));
        assert!(event.label.is_none());
        // 事件窗口内不得冒出 F: 的事件（启动前已插入的盘只建立基线）。
        assert!(
            receiver.recv_timeout(Duration::from_millis(60)).is_err(),
            "F: 不得产生插入事件"
        );
        watcher.stop();
        assert!(!watcher.is_running());
    }

    // ─── R84 WARN1：后台识别不打开光驱设备（无租约设备 I/O 回归）──────

    #[test]
    fn background_classify_never_opens_device_for_media_hint() {
        // watcher 的后台识别后端必须是 `volume_only`：`NoFilesystem`（Audio CD/空白盘/
        // 未挂载 UDF）时也不得打开光驱设备做 TOC/profile 提示（R78 的设备提示只保留给
        // 用户显式 `disc_probe_drive`——命令层已持 Probe 租约）。
        assert_eq!(
            background_classify_backend()
                .query_backend()
                .media_hint_policy(),
            super::super::fs_backend::MediaHintPolicy::VolumeOnly,
            "watcher 后台识别必须使用 volume_only 后端（否则会无租约打开光驱设备）"
        );
    }

    // ─── R84 WARN3：stop 有界 join / detach ────────────────────────

    /// 完整识别阻塞在 `classify` 上的探测桩（模拟坏盘/驱动卡在设备查询）。
    struct BlockingClassifyProbe {
        snapshot_calls: std::sync::atomic::AtomicUsize,
        entered: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl DiscProbe for BlockingClassifyProbe {
        fn cheap_snapshot(&self) -> io::Result<PresenceSnapshot> {
            let call = self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
            let presence = if call == 0 {
                MediaPresence::Absent
            } else {
                MediaPresence::Present
            };
            Ok(snapshot(&[('Q', presence)]))
        }

        fn classify(&self, _drive: char) -> DiscInfo {
            if let Some(sender) = self
                .entered
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            {
                let _ = sender.send(());
            }
            // 阻塞到测试放行：期间 watcher 线程无法响应 stop 标志。
            let receiver = self.release.lock().unwrap_or_else(|p| p.into_inner());
            let _ = receiver.recv();
            uhd_info('Q', "BLOCKED")
        }
    }

    #[test]
    fn watcher_stop_is_bounded_and_detaches_blocked_probe() {
        // R84 WARN3：坏盘/驱动卡顿使 watcher 线程阻塞在设备查询时，`stop()` 不得无界 join
        // 阻塞退出流程：约 2s（测试调小为 120ms）后记录并 detach，线程在查询返回后自行退出。
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let probe = Arc::new(BlockingClassifyProbe {
            snapshot_calls: std::sync::atomic::AtomicUsize::new(0),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(release_rx),
        });
        let mut watcher =
            DiscWatcher::start_with_probe(probe, Duration::from_millis(5), |_event| {})
                .expect("启动阻塞 mock watcher（不访问设备）");
        watcher.stop_join_timeout = Duration::from_millis(120);
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("应进入 classify 并阻塞在设备查询");
        let started = Instant::now();
        watcher.stop();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(100),
            "stop 必须等满有界超时窗口（不能立即放弃正在跑的查询）: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "stop 必须有界返回（不得无界 join 卡死退出流程）: {elapsed:?}"
        );
        assert!(
            watcher.is_running(),
            "线程仍阻塞在设备查询（已被 detach，而不是被强杀）"
        );
        // 放行设备查询：detach 的线程应看到停止标志并自行退出（运行态复位）。
        release_tx.send(()).expect("放行阻塞的 classify");
        let deadline = Instant::now() + Duration::from_secs(2);
        while watcher.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !watcher.is_running(),
            "detach 的线程在设备查询返回后必须自行退出"
        );
        // 幂等：再次 stop() 安全（句柄已被取走/线程已退出）。
        watcher.stop();
        assert!(!watcher.is_running());
    }
}
