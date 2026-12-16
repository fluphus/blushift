//! 平台适配层（统一实现位于 `blushift-core::platform`）。
//!
//! 本模块现在只是一层**再导出**：OS 识别、XDG/Windows 路径解析、系统工具发现、平台能力
//! 矩阵以及 `iso:` / `file:` 文件源探针都来自 `crates/blushift-core`，桌面 GUI、WebUI、CLI
//! 与 Linux headless daemon 共用同一份纯 `std` 实现，不再在 `app/src-tauri` 内重复维护。
//!
//! 历史文档（模块拆分与验证边界）保留在 `crates/blushift-core/src/platform/`：
//! - [`paths`]：OS 家族、可注入环境快照、XDG/Windows 目录、IPC 端点命名；
//! - [`tools`]：系统 mpv/makemkvcon/cyanrip/flac/java/mkvtoolnix 发现（仅文件元数据）；
//! - [`capabilities`]：平台能力矩阵（Linux 逐项标注支持/不支持/未验证）；
//! - [`file_source`]：`iso:` / `file:` 来源解析、探针与 MakeMKV 导出计划；
//! - 统一 CLI 在 `blushift_core::cli`（见 `src/bin/blushift-cli.rs`）。

pub use blushift_core::platform::*;

/// 平台层 schema/行为版本（CLI JSON 用；与 core 保持一致）。
pub const PLATFORM_SCHEMA_VERSION: u32 = blushift_core::platform::PLATFORM_SCHEMA_VERSION;
