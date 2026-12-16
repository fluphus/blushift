//! 光驱 SCSI 直通 + Pioneer 厂商模式（PureRead / Quiet / Performance）协议层。
//!
//! 本模块是**提权 helper 的协议实现**，分三层：
//!
//! | 文件 | 职责 | 设备访问 |
//! |---|---|---|
//! | [`spti`] | kernel32 raw FFI：`CreateFileW`/`DeviceIoControl`(`IOCTL_SCSI_PASS_THROUGH_DIRECT` 0x4D014 + `IOCTL_STORAGE_QUERY_PROPERTY`)/`CloseHandle`，`SCSI_PASS_THROUGH_DIRECT` 精确布局 + Sense 缓冲 + 错误映射 + **对齐 bounce buffer** | 传输层（真实 I/O 入口；`SptiTransport` trait 抽象出 mock） |
//! | [`pioneer`] | Pioneer 协议：INQUIRY / VPD 0x80 / F1 身份页 / F4 设置页解析；PureRead(`3B 01 FA`) / Quiet(`BB`) CDB 与 payload 构造；身份门禁 + readback-first 写 API + 写后读回校验 | 只读命令 + 受确认令牌约束的写命令 |
//! | [`probe`] | 只读能力探测 `probe_drive(盘符)` = INQUIRY → VPD 0x80 →（仅 Pioneer）F1 + F4；盘符 ↔ `\\.\X:` 路径 | 只读探测入口 |
//! | [`drive_self_test`] | R135 只读诊断自检：INQUIRY → SEND DIAGNOSTIC(6) default self-test（有界 120s）→ 必要时 REQUEST SENSE(6)/轮询；`ILLEGAL REQUEST` → 正常“不支持”分支，忙/超时绝不误报 | 只读诊断命令（不写 NV/固件；同步 SPTI，无子进程） |
//! | [`helper_protocol`] | 提权 helper 的命名管道 JSON 协议：请求/响应 DTO、op 白名单（`probe`/`query_standard`/`drive_self_test`/`read_settings`/`set_quiet`/`set_pure_read`）、盘符/请求 id/参数严格校验、NV 请求级门禁、尺寸/超时常量 | 无设备访问（纯数据 + 纯函数） |
//! | [`helper`] | helper 执行层：`ScsiBackend`（真实/Mock）+ 请求分发 + 同盘串行化 + 传输/客户端抽象 + NV 进程级门禁（启动 flag） | 经 [`probe`]/[`pioneer`] API（仅提权 helper 或 `#[ignore]` 门禁测试真正打开设备） |
//! | [`helper_pipe`] | R45 传输层：用户 SID 管道名 + SDDL、128-bit 会话 token 握手、NDJSON 分帧、`PipeServer`/`connect_pipe`、`HelperTransport` 真实实现（`PeekNamedPipe` 轮询超时） | 无设备访问（命名管道 I/O + 纯函数） |
//! | [`helper_process`] | R45 helper 进程侧：`--session-token`/`--parent-pid`/`--allow-nv-write` 严格解析、单实例互斥、父进程看门狗、滚动日志、`ShellExecuteExW runas` 启动、`HelperServer<RealScsiBackend>` 主循环与退出码 | 仅 helper 进程内调用（`run_helper` 才真正打开设备） |
//! | [`app_helper`] | R45 主程序侧会话管理器：懒启动/复用/受控重启、请求发送、场景计划（R115 起由 [`drive_mode_settings`] 的可配置设置生成：播放档 / 抓取档 / PureRead）、稳定错误码；`HelperLauncher`/`HelperConnector` 可注入 Mock | 经 helper 执行（从不直接 SPTI） |
//! | [`drive_mode_settings`] | R115 驱动模式设置（播放档/抓取档/PureRead 枚举 + `drive-mode-settings.json` 原子持久化/损坏回退/默认策略） | 无设备访问（纯文件 + 纯逻辑） |
//!
//! # 协议事实（字节级来源：用户实测 + 官方工具反汇编）
//!
//! - 读设置页：READ BUFFER(10) `3C 01 F4 …`（256B，mode 1）；写记录：WRITE BUFFER(10)
//!   `3B 01 FA …`（256B，mode 1），payload 前 5 字节 `01 80 <enable> <mode_lo> <mode_hi>`；
//! - PureRead 模式：Perfect=`0x01FE`、Master=`0x4008`、Off=`0x2000`（F4[5..7] LE16）；
//! - Quiet/Performance：MMC SET CD SPEED 的 Pioneer 扩展 `BB 04`（临时）`BB 0C`（持久），
//!   byte10 = `0x80|profile` / `0xC0|profile`；
//! - F1 不是能力页而是身份页（序列号/平台码/固件 ID）；PureRead 是否支持只能靠
//!   「写记录 + 读回 F4 校验」判断（BDR-UD04 会静默忽略）；
//! - **INQUIRY `[36..]` 是厂商自定义区（BDR-211M 返回固件日期 `" 20/08/03"`），不是序列号**；
//!   标准序列号用 VPD Page `0x80`（[`pioneer::read_serial_number`]），Pioneer 也可用 F1 serial。
//!
//! # 硬性风险策略
//!
//! - **身份门禁**：`probe_drive` 先校验 INQUIRY `is_optical()`（否则 [`SptiError::NotOpticalDrive`]）；
//!   F1/F4 只在 `is_pioneer()` 时读取（[`probe::DriveScsiInfo::capability`]/`settings` 为 `Option`）；
//!   PureRead/Quiet 写入口在发**任何**厂商写命令前强制校验光是 Pioneer 光驱
//!   （否则 [`SptiError::NotPioneerDrive`]）；
//! - **PureRead 的 `0x3B/0xFA` 写没有找到 Volatile 变体，写入即落光驱非易失配置（NV）**；
//!   因此采用 readback-first：目标已生效则零写入，确需变更必须用户明确确认
//!   （[`NvWriteToken`]）、由提权 `blushift-drive-helper.exe` 只写一次，写前备份 F4，
//!   写后读回强校验，成功返回 [`WriteOutcome::Changed { before, after }`]，不做自动回滚；
//! - **Quiet/Performance 使用 `BB 04` 临时生效**（不写 NV）；`persist=true` 的 NV 持久化
//!   走独立入口 [`pioneer::nv_persist_quiet_profile`]，同样需要 [`NvWriteToken`]；
//! - 写执行 API **不再标记 `unsafe`**（`unsafe` 只应表达内存安全契约），改为不可伪造的
//!   确认令牌参数 + 私有裸写函数；**当前没有上层调用者**——本任务不执行任何真实写入；
//! - [`spti::SptiDevice`] **不是 `Sync`**，且传输方法取 `&mut self`：write→readback 序列
//!   持有独占借用，不会被其它线程穿插；
//! - 单元测试不打开真实设备（用 [`mock`] 的脚本化传输）；`#[ignore]` 的
//!   `probe::tests::real_drive_readonly_probe` 只在环境变量
//!   `BLUSHIFT_SCSI_TEST_DRIVE` 存在时才打开设备且只读。
//!
//! # 进程模型
//!
//! 主程序 asInvoker；`blushift-drive-helper.exe`（UAC 管理员）通过按用户 SID 命名的
//! 命名管道接收有限命令白名单（见 [`helper_protocol::HelperOp`]），只发 SCSI 直通
//! （IOCTL_SCSI_PASS_THROUGH_DIRECT），抓轨/播放期间不持有设备句柄。
//!
//! R38 起命名管道 JSON 协议与执行层分别实现为 [`helper_protocol`]（DTO/白名单/校验）
//! 与 [`helper`]（设备后端/请求分发/传输抽象）；R45 补齐可执行文件接线：
//! [`helper_pipe`]（管道/握手/分帧 + UAC 启动的传输实现）、[`helper_process`]（helper
//! 进程侧参数/单实例/看门狗/日志/主循环）、[`app_helper`]（主程序侧会话管理与场景编排）
//! 与 `src/bin/blushift-drive-helper.rs`。旧占位枚举 [`DriveModeOp`] 已无调用者，
//! 后续可删除；当前保留仅为避免跨任务改动其他文件。

#![allow(dead_code)] // 部分 scsi API 仅供 helper 可执行文件（独立 bin target）使用。

pub mod app_helper;
pub mod disc_meta;
pub mod drive_mode_settings;
pub mod drive_self_test;
pub mod helper;
pub mod helper_pipe;
pub mod helper_process;
pub mod helper_protocol;
pub mod pioneer;
pub mod probe;
pub mod spti;
pub mod standard;

/// 离线单测用脚本化 SPTI 传输 mock（`#[cfg(test)]`，不进入生产构建）。
#[cfg(test)]
pub(crate) mod mock;

// 重导出便捷路径（`scsi::probe_drive` 等）供后续提权 helper 使用；当前 crate 内
// 尚无调用者，私有模块下的 `pub use` 会被 unused_imports 误报，故显式 allow。
#[allow(unused_imports)]
pub use pioneer::{
    CapabilityPage, InquiryData, MIN_INQUIRY_LENGTH, NvWriteToken, PURE_READ_SUPPORTED_CODE,
    PURE_READ_UNSUPPORTED_CODE, PureReadSettings, PureReadSupport, RawMode, ReadbackError,
    WriteError, WriteOutcome, build_inquiry_cdb, build_pure_read_record_payload,
    build_pure_read_write_cdb, build_quiet_cdb, build_quiet_cdb_with_speed_limit,
    build_read_buffer_cdb, build_vpd_serial_cdb, inquiry, nv_persist_quiet_profile,
    nv_write_pure_read_mode, parse_capability_f1, parse_inquiry_response, parse_vpd_serial_number,
    pure_read_matches, pure_read_record, pure_read_support, quiet_matches, read_buffer_page,
    read_capability_f1, read_serial_number, read_settings_f4, set_quiet_profile,
    verify_pure_read_record, verify_quiet_profile,
};
#[allow(unused_imports)]
pub use probe::{
    DriveScsiInfo, drive_letter_to_device_path, open_drive, parse_drive_letter, probe_drive,
};
#[allow(unused_imports)]
pub use spti::{
    DEFAULT_TIMEOUT_SECONDS, DataDirection, IOCTL_SCSI_PASS_THROUGH_DIRECT,
    IOCTL_STORAGE_QUERY_PROPERTY, MIN_BUFFER_ALIGNMENT, SCSI_IOCTL_DATA_IN, SCSI_IOCTL_DATA_OUT,
    SCSI_IOCTL_DATA_UNSPECIFIED, SENSE_BUFFER_LENGTH, SenseData, SptiDevice, SptiError,
    SptiTransfer, SptiTransport, bad_status_error, map_win32_error, parse_sense,
};

/// 由 helper 执行的操作（白名单，命名管道协议用）。
#[derive(Debug, Clone)]
pub enum DriveModeOp {
    /// 查询光驱能力与当前模式（只读；helper 侧调用 [`probe_drive`]）。
    QueryCapabilities {
        /// 光驱盘符（A-Z）。
        drive_letter: char,
    },
    /// 设置 PureRead（**NV 写入**；身份门禁 + readback-first，写后读回校验）。
    SetPureRead {
        /// 光驱盘符（A-Z）。
        drive_letter: char,
        /// 目标模式。
        mode: PureReadMode,
    },
    /// 设置 Quiet/Performance（默认 transient，不写 NV）。
    SetPerformance {
        /// 光驱盘符（A-Z）。
        drive_letter: char,
        /// 目标 profile。
        profile: SpeedProfile,
    },
}

/// PureRead 模式（UI / helper 协议层枚举；协议字节见 [`RawMode`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PureReadMode {
    /// 关闭 PureRead。
    Off,
    /// Perfect Mode（`0x01FE`；需要连读/重读时最积极）。
    Perfect,
    /// Master Mode（`0x4008`；默认模式）。
    Master,
}

/// Quiet/Performance profile（QPxTool `silent` 0/1/2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedProfile {
    /// Standard（0）。
    Standard,
    /// Performance（1；最大化读速，抓轨用）。
    Performance,
    /// Quiet（2；降噪播放用）。
    Quiet,
}
